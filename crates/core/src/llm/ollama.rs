//! Ollama native `/api/chat` HTTP adapter supporting `options.num_ctx` and NDJSON streaming.

use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::StreamExt;
use reqwest::header::CONTENT_TYPE;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::config::LlmProviderKind;
use crate::error::{CoreError, CoreResult};
use crate::llm::thinking::{detect_json_runaway, strip_thinking_blocks, ThinkingStreamSplitter};
use crate::llm::{
    filter_loaded_models, resolve_effective_context_limit, resolve_param_billions_with_priority,
    ChatMessage, DetectedModelSpec, LlmProvider, LlmRequest, LlmResponseMeta, ModelInfo,
    ParameterSizeSource, ProviderHealth, StreamChunk, TokenUsage, NO_LOADED_MODEL_ERROR,
};

/// Ollama native HTTP API client.
#[derive(Debug, Clone)]
pub struct OllamaProvider {
    client: reqwest::Client,
    base_url: String,
}

const STREAM_CHUNK_IDLE_TIMEOUT: Duration = Duration::from_secs(180);

impl OllamaProvider {
    /// Creates an Ollama provider pointing at `base_url` (typically `http://127.0.0.1:11434`).
    pub fn new(base_url: impl Into<String>) -> CoreResult<Self> {
        let base_url = base_url.into().trim_end_matches('/').to_string();
        if base_url.is_empty() {
            return Err(CoreError::Validation(
                "Ollama base_url cannot be empty".to_string(),
            ));
        }

        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()?;

        Ok(Self { client, base_url })
    }

    async fn fetch_ps_models(&self) -> Option<Vec<OllamaPsModel>> {
        let url = format!("{}/api/ps", self.base_url);
        let resp = self
            .client
            .get(&url)
            .timeout(Duration::from_secs(3))
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let parsed: OllamaPsResponse = resp.json().await.ok()?;
        Some(parsed.models)
    }

    async fn fetch_running_context_length(&self, model: &str) -> Option<u32> {
        let models = self.fetch_ps_models().await?;
        let needle = model.trim();
        let needle_base = needle.strip_suffix(":latest").unwrap_or(needle);

        models
            .into_iter()
            .find(|m| {
                let cand = m.name.trim();
                let cand_base = cand.strip_suffix(":latest").unwrap_or(cand);
                cand.eq_ignore_ascii_case(needle) || cand_base.eq_ignore_ascii_case(needle_base)
            })
            .and_then(|m| m.context_length)
            .filter(|&n| n > 0)
    }

    async fn fetch_show_details(&self, model: &str) -> (Option<u32>, Option<f64>) {
        let url = format!("{}/api/show", self.base_url);
        let Ok(resp) = self
            .client
            .post(&url)
            .header(CONTENT_TYPE, "application/json")
            .json(&serde_json::json!({ "name": model }))
            .timeout(Duration::from_secs(3))
            .send()
            .await
        else {
            return (None, None);
        };
        if !resp.status().is_success() {
            return (None, None);
        }
        let Ok(parsed) = resp.json::<OllamaShowResponse>().await else {
            return (None, None);
        };

        let mut ctx = parsed
            .parameters
            .as_deref()
            .and_then(parse_num_ctx_from_parameters);
        let mut param_count: Option<u64> = None;

        if let Some(info) = parsed.model_info.as_object() {
            for (k, v) in info {
                if ctx.is_none() && (k.ends_with(".context_length") || k == "context_length") {
                    if let Some(c) = v.as_u64().and_then(|n| u32::try_from(n).ok()) {
                        if c > 0 {
                            ctx = Some(c);
                        }
                    }
                }
                if param_count.is_none()
                    && (k.ends_with(".parameter_count") || k == "general.parameter_count")
                {
                    param_count = v.as_u64();
                }
            }
        }

        let api_str = parsed
            .details
            .as_ref()
            .and_then(|d| d.parameter_size.as_deref());
        let (param_b, param_src) =
            resolve_param_billions_with_priority(api_str, param_count, model);
        let api_param_b = if param_src == Some(ParameterSizeSource::ApiReported) {
            param_b
        } else {
            None
        };

        (ctx, api_param_b)
    }

    async fn fetch_show_context_length(&self, model: &str) -> Option<u32> {
        self.fetch_show_details(model).await.0
    }

    async fn consume_ndjson_response(
        resp: reqwest::Response,
        default_model: String,
        started: Instant,
        tx: Option<mpsc::Sender<StreamChunk>>,
        max_json_reasoning_chars: usize,
        cancel: CancellationToken,
    ) -> CoreResult<(String, LlmResponseMeta)> {
        let mut byte_stream = resp.bytes_stream();
        let mut line_buf: Vec<u8> = Vec::new();
        let mut splitter = ThinkingStreamSplitter::new();
        let mut resolved_model = default_model;
        let mut finish_reason = String::from("stop");
        let mut usage: Option<TokenUsage> = None;
        let mut reasoning_acc = String::new();
        let mut prose_acc = String::new();
        let mut cancelled = false;
        let mut aborted_runaway = false;
        let mut last_delta_at = Instant::now();

        'outer: loop {
            let next_item = tokio::select! {
                _ = cancel.cancelled() => {
                    cancelled = true;
                    break 'outer;
                }
                timed = tokio::time::timeout(STREAM_CHUNK_IDLE_TIMEOUT, byte_stream.next()) => {
                    match timed {
                        Ok(item) => item,
                        Err(_) => {
                            return Err(CoreError::LlmStream(format!(
                                "Ollama NDJSON stream idle for {}s without receiving a chunk",
                                STREAM_CHUNK_IDLE_TIMEOUT.as_secs()
                            )));
                        }
                    }
                }
            };

            let Some(chunk_res) = next_item else {
                break;
            };
            let bytes = chunk_res?;
            line_buf.extend_from_slice(&bytes);

            while let Some(newline_pos) = line_buf.iter().position(|&b| b == b'\n') {
                let raw_line: Vec<u8> = line_buf.drain(..=newline_pos).collect();
                let line = String::from_utf8_lossy(&raw_line);
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }

                let frame: OllamaChatFrame = serde_json::from_str(trimmed).map_err(|e| {
                    CoreError::LlmStream(format!("invalid Ollama NDJSON frame: {e} ({trimmed})"))
                })?;

                if let Some(m) = frame.model {
                    if !m.is_empty() {
                        resolved_model = m;
                    }
                }

                if let Some(msg) = frame.message {
                    if let Some(t_delta) = msg.thinking {
                        if !t_delta.is_empty() {
                            last_delta_at = Instant::now();
                            reasoning_acc.push_str(&t_delta);
                            if let Some(sender) = &tx {
                                let _ = sender
                                    .send(StreamChunk {
                                        delta: t_delta,
                                        is_reasoning: true,
                                    })
                                    .await;
                            } else if reasoning_acc.chars().count() > max_json_reasoning_chars
                                || detect_json_runaway(&reasoning_acc).is_some()
                            {
                                tracing::warn!("aborting runaway reasoning in JSON NDJSON stream");
                                aborted_runaway = true;
                                break 'outer;
                            }
                        }
                    }
                    if let Some(c_delta) = msg.content {
                        if !c_delta.is_empty() {
                            last_delta_at = Instant::now();
                        }
                        for sc in splitter.push(&c_delta) {
                            if sc.is_reasoning {
                                reasoning_acc.push_str(&sc.delta);
                            } else {
                                prose_acc.push_str(&sc.delta);
                            }
                            if let Some(sender) = &tx {
                                if sender.send(sc).await.is_err() {
                                    cancelled = true;
                                    break 'outer;
                                }
                            } else if sc.is_reasoning {
                                if reasoning_acc.chars().count() > max_json_reasoning_chars
                                    || detect_json_runaway(&reasoning_acc).is_some()
                                {
                                    tracing::warn!(
                                        "aborting runaway inline reasoning in JSON NDJSON stream"
                                    );
                                    aborted_runaway = true;
                                    break 'outer;
                                }
                            } else if let Some(reason) = detect_json_runaway(&prose_acc) {
                                tracing::warn!(reason, "aborting runaway JSON NDJSON stream");
                                aborted_runaway = true;
                                break 'outer;
                            }
                        }
                    }
                }

                if frame.done {
                    if let Some(reason) = frame.done_reason {
                        if !reason.is_empty() {
                            finish_reason = reason;
                        }
                    }
                    let prompt_tokens = frame.prompt_eval_count.unwrap_or(0);
                    let completion_tokens = frame.eval_count.unwrap_or(0);
                    if prompt_tokens > 0 || completion_tokens > 0 {
                        usage = Some(TokenUsage {
                            prompt_tokens,
                            completion_tokens,
                            total_tokens: prompt_tokens + completion_tokens,
                        });
                    }
                    break 'outer;
                }
            }

            if last_delta_at.elapsed() >= STREAM_CHUNK_IDLE_TIMEOUT {
                return Err(CoreError::LlmStream(format!(
                    "Ollama NDJSON stream produced no content/done frame for {}s",
                    STREAM_CHUNK_IDLE_TIMEOUT.as_secs()
                )));
            }
        }

        if cancelled {
            finish_reason = "cancelled".to_string();
        } else if aborted_runaway {
            finish_reason = "repetition_aborted".to_string();
        } else {
            for sc in splitter.flush() {
                if sc.is_reasoning {
                    reasoning_acc.push_str(&sc.delta);
                } else {
                    prose_acc.push_str(&sc.delta);
                }
                if let Some(sender) = &tx {
                    let _ = sender.send(sc).await;
                }
            }
        }

        Ok((
            prose_acc,
            LlmResponseMeta {
                model: resolved_model,
                finish_reason,
                usage,
                elapsed_ms: started.elapsed().as_millis() as u64,
                reasoning_text: reasoning_acc,
            },
        ))
    }
}

#[derive(Debug, Serialize)]
struct OllamaChatRequest<'a> {
    model: &'a str,
    messages: &'a [ChatMessage],
    stream: bool,
    options: OllamaOptions<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    format: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    think: Option<bool>,
}

#[derive(Debug, Serialize)]
struct OllamaOptions<'a> {
    temperature: f32,
    top_p: f32,
    min_p: f32,
    repeat_penalty: f32,
    num_predict: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    num_ctx: Option<u32>,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    stop: &'a [String],
}

#[derive(Debug, Deserialize)]
struct OllamaTagsResponse {
    #[serde(default)]
    models: Vec<OllamaTagModel>,
}

#[derive(Debug, Deserialize)]
struct OllamaModelDetails {
    parameter_size: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OllamaTagModel {
    name: String,
    details: Option<OllamaModelDetails>,
    state: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OllamaPsResponse {
    #[serde(default)]
    models: Vec<OllamaPsModel>,
}

#[derive(Debug, Deserialize)]
struct OllamaPsModel {
    name: String,
    context_length: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct OllamaShowResponse {
    parameters: Option<String>,
    details: Option<OllamaModelDetails>,
    #[serde(default)]
    model_info: serde_json::Value,
}

fn parse_num_ctx_from_parameters(params: &str) -> Option<u32> {
    for line in params.lines() {
        let mut parts = line.split_whitespace();
        if let (Some(key), Some(val)) = (parts.next(), parts.next()) {
            if key == "num_ctx" {
                if let Ok(n) = val.parse::<u32>() {
                    if n > 0 {
                        return Some(n);
                    }
                }
            }
        }
    }
    None
}

#[derive(Debug, Deserialize)]
struct OllamaChatFrame {
    model: Option<String>,
    message: Option<OllamaChatMessage>,
    #[serde(default)]
    done: bool,
    done_reason: Option<String>,
    prompt_eval_count: Option<u32>,
    eval_count: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct OllamaChatMessage {
    content: Option<String>,
    thinking: Option<String>,
}

#[async_trait]
impl LlmProvider for OllamaProvider {
    async fn generate_stream(
        &self,
        req: LlmRequest,
        tx: mpsc::Sender<StreamChunk>,
        cancel: CancellationToken,
    ) -> CoreResult<LlmResponseMeta> {
        let started = Instant::now();
        let url = format!("{}/api/chat", self.base_url);

        let max_reasoning = req.sampling.max_reasoning_chars_ceiling();
        let num_predict = req.sampling.effective_completion_max_tokens(req.num_ctx);
        let body = OllamaChatRequest {
            model: &req.model,
            messages: &req.messages,
            stream: true,
            options: OllamaOptions {
                temperature: req.sampling.temperature,
                top_p: req.sampling.top_p,
                min_p: req.sampling.min_p,
                repeat_penalty: req.sampling.repeat_penalty,
                num_predict,
                num_ctx: req.num_ctx,
                stop: &req.stop,
            },
            format: None,
            think: Some(req.sampling.enable_thinking),
        };

        let request_builder = self
            .client
            .post(&url)
            .header(CONTENT_TYPE, "application/json")
            .json(&body);

        let resp = tokio::select! {
            _ = cancel.cancelled() => {
                return Ok(LlmResponseMeta {
                    model: req.model,
                    finish_reason: "cancelled".to_string(),
                    usage: None,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    reasoning_text: String::new(),
                });
            }
            res = request_builder.send() => res?,
        };

        let status = resp.status();
        if !status.is_success() {
            let err_body = resp.text().await.unwrap_or_default();
            return Err(CoreError::LlmApi {
                status: status.as_u16(),
                body: err_body,
            });
        }

        let (_, meta) = Self::consume_ndjson_response(
            resp,
            req.model,
            started,
            Some(tx),
            max_reasoning,
            cancel,
        )
        .await?;
        Ok(meta)
    }

    async fn generate_json_raw(
        &self,
        req: LlmRequest,
        schema_name: &str,
        json_schema: serde_json::Value,
    ) -> CoreResult<(String, LlmResponseMeta)> {
        self.generate_json_raw_cancellable(req, schema_name, json_schema, CancellationToken::new())
            .await
    }

    async fn generate_json_raw_cancellable(
        &self,
        req: LlmRequest,
        _schema_name: &str,
        json_schema: serde_json::Value,
        cancel: CancellationToken,
    ) -> CoreResult<(String, LlmResponseMeta)> {
        let started = Instant::now();
        let url = format!("{}/api/chat", self.base_url);

        let max_reasoning = req.sampling.max_reasoning_chars_ceiling();
        let num_predict = req.sampling.effective_completion_max_tokens(req.num_ctx);
        let body = OllamaChatRequest {
            model: &req.model,
            messages: &req.messages,
            stream: true,
            options: OllamaOptions {
                temperature: req.sampling.temperature,
                top_p: req.sampling.top_p,
                min_p: req.sampling.min_p,
                repeat_penalty: req.sampling.repeat_penalty,
                num_predict,
                num_ctx: req.num_ctx,
                stop: &req.stop,
            },
            format: req.sampling.strict_json_schema.then_some(json_schema),
            think: Some(req.sampling.enable_thinking),
        };

        let request_builder = self
            .client
            .post(&url)
            .header(CONTENT_TYPE, "application/json")
            .json(&body);

        let resp = tokio::select! {
            _ = cancel.cancelled() => {
                return Err(CoreError::Cancelled(
                    "LLM structured request cancelled".to_string(),
                ));
            }
            res = request_builder.send() => res?,
        };

        let status = resp.status();
        if !status.is_success() {
            let err_body = resp.text().await.unwrap_or_default();
            return Err(CoreError::LlmApi {
                status: status.as_u16(),
                body: err_body,
            });
        }

        let is_ndjson = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| {
                let lower = ct.to_ascii_lowercase();
                lower.contains("ndjson") || lower.contains("text/event-stream")
            });

        if is_ndjson {
            let (prose, meta) = Self::consume_ndjson_response(
                resp,
                req.model,
                started,
                None,
                max_reasoning,
                cancel,
            )
            .await?;
            if meta.finish_reason == "cancelled" {
                return Err(CoreError::Cancelled(
                    "LLM structured stream cancelled".to_string(),
                ));
            }
            return Ok((prose, meta));
        }

        let frame: OllamaChatFrame = tokio::select! {
            _ = cancel.cancelled() => {
                return Err(CoreError::Cancelled(
                    "LLM structured response cancelled".to_string(),
                ));
            }
            res = resp.json() => res?,
        };
        let msg = frame.message.ok_or_else(|| {
            CoreError::LlmStream("missing message in Ollama response".to_string())
        })?;

        let raw_content = msg.content.unwrap_or_default();
        let (prose, inline_reasoning) = strip_thinking_blocks(&raw_content);
        let mut reasoning = msg.thinking.unwrap_or_default();
        if !inline_reasoning.is_empty() {
            if !reasoning.is_empty() {
                reasoning.push('\n');
            }
            reasoning.push_str(&inline_reasoning);
        }

        let prompt_tokens = frame.prompt_eval_count.unwrap_or(0);
        let completion_tokens = frame.eval_count.unwrap_or(0);
        let usage = (prompt_tokens > 0 || completion_tokens > 0).then_some(TokenUsage {
            prompt_tokens,
            completion_tokens,
            total_tokens: prompt_tokens + completion_tokens,
        });

        let meta = LlmResponseMeta {
            model: frame.model.unwrap_or(req.model),
            finish_reason: frame.done_reason.unwrap_or_else(|| "stop".to_string()),
            usage,
            elapsed_ms: started.elapsed().as_millis() as u64,
            reasoning_text: reasoning,
        };

        Ok((prose, meta))
    }

    async fn health_check(&self) -> CoreResult<ProviderHealth> {
        let models = self.list_models().await?;
        let loaded = filter_loaded_models(&models)?;
        let ids: Vec<String> = loaded.iter().map(|m| m.id.clone()).collect();
        Ok(ProviderHealth {
            ok: true,
            provider: LlmProviderKind::Ollama,
            base_url: self.base_url.clone(),
            detail: format!("connected ({} models)", ids.len()),
            available_models: ids,
            models,
        })
    }

    async fn list_models(&self) -> CoreResult<Vec<ModelInfo>> {
        let url = format!("{}/api/tags", self.base_url);
        let resp = self.client.get(&url).send().await?;
        let status = resp.status();
        if !status.is_success() {
            let err_body = resp.text().await.unwrap_or_default();
            return Err(CoreError::LlmApi {
                status: status.as_u16(),
                body: err_body,
            });
        }

        let parsed: OllamaTagsResponse = resp.json().await?;
        Ok(parsed
            .models
            .into_iter()
            .map(|m| {
                let api_str = m.details.as_ref().and_then(|d| d.parameter_size.as_deref());
                let (parameter_billions, parameter_source) =
                    resolve_param_billions_with_priority(api_str, None, &m.name);
                let state = m
                    .state
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_ascii_lowercase());
                let is_loaded = state.as_deref() == Some("loaded");
                ModelInfo {
                    id: m.name,
                    owned_by: Some("ollama".to_string()),
                    context_length: None,
                    parameter_billions,
                    parameter_source,
                    state,
                    is_loaded,
                }
            })
            .collect())
    }

    async fn list_loaded_models(&self) -> CoreResult<Vec<ModelInfo>> {
        let tags = self.list_models().await?;
        if let Some(ps_models) = self.fetch_ps_models().await {
            if ps_models.is_empty() {
                return Err(CoreError::Validation(NO_LOADED_MODEL_ERROR.to_string()));
            }
            let loaded = ps_models
                .into_iter()
                .map(|ps| {
                    let cand = ps.name.trim();
                    let cand_base = cand.strip_suffix(":latest").unwrap_or(cand);
                    let tag_match = tags.iter().find(|t| {
                        let tid = t.id.trim();
                        let tid_base = tid.strip_suffix(":latest").unwrap_or(tid);
                        tid.eq_ignore_ascii_case(cand) || tid_base.eq_ignore_ascii_case(cand_base)
                    });
                    let (parameter_billions, parameter_source) = tag_match
                        .map(|t| (t.parameter_billions, t.parameter_source))
                        .filter(|(b, _)| b.is_some())
                        .unwrap_or_else(|| resolve_param_billions_with_priority(None, None, cand));
                    ModelInfo {
                        id: ps.name,
                        owned_by: Some("ollama".to_string()),
                        context_length: ps.context_length.filter(|&n| n > 0),
                        parameter_billions,
                        parameter_source,
                        state: Some("loaded".to_string()),
                        is_loaded: true,
                    }
                })
                .collect();
            return Ok(loaded);
        }
        filter_loaded_models(&tags)
    }

    async fn resolve_model_context_length(&self, model: &str) -> CoreResult<Option<u32>> {
        if let Some(ctx) = self.fetch_running_context_length(model).await {
            return Ok(Some(ctx));
        }
        Ok(self.fetch_show_context_length(model).await)
    }

    async fn resolve_model_spec(
        &self,
        model: &str,
        user_ctx_fallback: u32,
        min_required_ctx: u32,
    ) -> CoreResult<DetectedModelSpec> {
        let ctx =
            resolve_effective_context_limit(self, model, user_ctx_fallback, min_required_ctx).await;

        let tags = self.list_models().await.unwrap_or_default();
        let needle = model.trim();
        let matched = tags
            .iter()
            .find(|m| m.id == needle)
            .or_else(|| tags.iter().find(|m| m.id.eq_ignore_ascii_case(needle)));

        let mut parameter_billions = matched.and_then(|m| m.parameter_billions);
        let mut parameter_source = matched.and_then(|m| m.parameter_source);

        if parameter_source != Some(ParameterSizeSource::ApiReported) {
            let (_, show_param_b) = self.fetch_show_details(model).await;
            if let Some(b) = show_param_b {
                parameter_billions = Some(b);
                parameter_source = Some(ParameterSizeSource::ApiReported);
            }
        }
        if parameter_billions.is_none() {
            let (b, s) = resolve_param_billions_with_priority(None, None, needle);
            parameter_billions = b;
            parameter_source = s;
        }

        Ok(DetectedModelSpec {
            model_id: model.to_string(),
            context_limit: ctx.context_limit,
            context_source: ctx.source,
            parameter_billions,
            parameter_source,
        })
    }
}

#[cfg(test)]
mod tests {
    use schemars::JsonSchema;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::config::SamplingPreset;
    use crate::llm::LlmProviderExt;

    async fn read_http_request(stream: &mut tokio::net::TcpStream) -> (String, String) {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end;
        loop {
            let n = stream.read(&mut tmp).await.unwrap();
            if n == 0 {
                header_end = buf.len();
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = pos + 4;
                break;
            }
        }

        let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let content_len = headers
            .lines()
            .find_map(|line| {
                let lower = line.to_ascii_lowercase();
                lower
                    .strip_prefix("content-length:")
                    .and_then(|v| v.trim().parse::<usize>().ok())
            })
            .unwrap_or(0);

        while buf.len() < header_end + content_len {
            let n = stream.read(&mut tmp).await.unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }

        let first_line = headers.lines().next().unwrap_or("").to_string();
        let body = String::from_utf8_lossy(&buf[header_end..]).to_string();
        (first_line, body)
    }

    #[tokio::test]
    async fn ollama_tags_and_ndjson_stream_with_num_ctx() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            // 1. /api/tags
            let (mut sock, _) = listener.accept().await.unwrap();
            let (req_line, _) = read_http_request(&mut sock).await;
            assert!(req_line.starts_with("GET /api/tags"));
            let tags = r#"{"models":[{"name":"gemma4:31b"}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                tags.len(),
                tags
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            drop(sock);

            // 2. /api/chat stream
            let (mut sock, _) = listener.accept().await.unwrap();
            let (req_line, body) = read_http_request(&mut sock).await;
            assert!(req_line.starts_with("POST /api/chat"));
            let req_json: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(req_json["options"]["num_ctx"], 24576);
            assert_eq!(req_json["stream"], true);
            assert_eq!(req_json["think"], false);

            sock.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();

            let frames = concat!(
                "{\"model\":\"gemma4:31b\",\"message\":{\"thinking\":\"생각 중\"},\"done\":false}\n",
                "{\"model\":\"gemma4:31b\",\"message\":{\"content\":\"안개가 피어올랐다.\"},\"done\":false}\n",
                "{\"model\":\"gemma4:31b\",\"done\":true,\"done_reason\":\"stop\",\"prompt_eval_count\":210,\"eval_count\":34}\n"
            );
            sock.write_all(frames.as_bytes()).await.unwrap();
        });

        let provider = OllamaProvider::new(format!("http://{addr}")).unwrap();
        let health = provider.health_check().await.unwrap();
        assert_eq!(health.available_models, vec!["gemma4:31b"]);

        let req = LlmRequest {
            model: "gemma4:31b".to_string(),
            messages: vec![ChatMessage::user("시작")],
            sampling: SamplingPreset::prose(1024),
            num_ctx: Some(24_576),
            stop: Vec::new(),
        };
        let (tx, mut rx) = mpsc::channel(16);
        let meta = provider
            .generate_stream(req, tx, CancellationToken::new())
            .await
            .unwrap();

        let mut prose = String::new();
        let mut reasoning = String::new();
        while let Some(c) = rx.recv().await {
            if c.is_reasoning {
                reasoning.push_str(&c.delta);
            } else {
                prose.push_str(&c.delta);
            }
        }

        assert_eq!(prose, "안개가 피어올랐다.");
        assert_eq!(reasoning, "생각 중");
        assert_eq!(meta.finish_reason, "stop");
        assert_eq!(meta.usage.unwrap().completion_tokens, 34);
    }

    #[derive(Debug, Deserialize, JsonSchema, PartialEq)]
    struct OllamaStructOut {
        accepted: bool,
    }

    #[tokio::test]
    async fn ollama_structured_output_sends_format_schema() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let (_, body) = read_http_request(&mut sock).await;
            let req_json: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert!(req_json["format"]["properties"]["accepted"].is_object());
            assert_eq!(req_json["options"]["num_ctx"], 16384);

            let resp_body = serde_json::json!({
                "model": "gemma4:31b",
                "message": { "content": "{\"accepted\":true}" },
                "done": true,
                "done_reason": "stop",
                "prompt_eval_count": 88,
                "eval_count": 12
            })
            .to_string();

            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let provider = OllamaProvider::new(format!("http://{addr}")).unwrap();
        let req = LlmRequest {
            model: "gemma4:31b".to_string(),
            messages: vec![ChatMessage::user("검증")],
            sampling: SamplingPreset::extraction(256),
            num_ctx: Some(16_384),
            stop: Vec::new(),
        };

        let (out, meta) = provider
            .generate_structured::<OllamaStructOut>(req, "OllamaStructOut")
            .await
            .unwrap();
        assert_eq!(out, OllamaStructOut { accepted: true });
        assert_eq!(meta.usage.unwrap().prompt_tokens, 88);
    }

    #[tokio::test]
    async fn resolves_context_length_from_ollama_ps_and_show() {
        // Case 1: /api/ps reports active runtime context_length
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let (req_line, _) = read_http_request(&mut sock).await;
            assert!(req_line.starts_with("GET /api/ps"));
            let body = r#"{"models":[{"name":"gemma4:31b","context_length":24576}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });
        let p1 = OllamaProvider::new(format!("http://{addr}")).unwrap();
        assert_eq!(
            p1.resolve_model_context_length("gemma4:31b").await.unwrap(),
            Some(24_576)
        );

        // Case 2: /api/ps empty -> /api/show returns parameters num_ctx
        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut s1, _) = listener2.accept().await.unwrap();
            let _ = read_http_request(&mut s1).await;
            let b1 = r#"{"models":[]}"#;
            s1.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    b1.len(),
                    b1
                )
                .as_bytes(),
            )
            .await
            .unwrap();

            let (mut s2, _) = listener2.accept().await.unwrap();
            let (req2, req2_body) = read_http_request(&mut s2).await;
            assert!(req2.starts_with("POST /api/show"));
            assert!(req2_body.contains("qwen3:32b"));
            let b2 = r#"{"parameters":"temperature 0.7\nnum_ctx 32768","model_info":{"qwen3.context_length":40960}}"#;
            s2.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    b2.len(),
                    b2
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        });
        let p2 = OllamaProvider::new(format!("http://{addr2}")).unwrap();
        assert_eq!(
            p2.resolve_model_context_length("qwen3:32b").await.unwrap(),
            Some(32_768)
        );
    }

    #[tokio::test]
    async fn ollama_sends_think_true_and_parses_api_parameter_size() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut s1, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s1).await;
            let tags =
                r#"{"models":[{"name":"gemma4:latest","details":{"parameter_size":"26B"}}]}"#;
            s1.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    tags.len(),
                    tags
                )
                .as_bytes(),
            )
            .await
            .unwrap();
            drop(s1);

            let (mut s2, _) = listener.accept().await.unwrap();
            let (_, body) = read_http_request(&mut s2).await;
            let req_json: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(req_json["think"], true);
            let done = "{\"model\":\"gemma4:latest\",\"message\":{\"content\":\"완료.\"},\"done\":true,\"done_reason\":\"stop\"}\n";
            s2.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    done.len(),
                    done
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        });

        let provider = OllamaProvider::new(format!("http://{addr}")).unwrap();
        let models = provider.list_models().await.unwrap();
        assert_eq!(models[0].parameter_billions, Some(26.0));
        assert_eq!(
            models[0].parameter_source,
            Some(ParameterSizeSource::ApiReported)
        );

        let mut sampling = SamplingPreset::prose(1024);
        sampling.enable_thinking = true;
        sampling.think_budget_ratio = 0.5;
        let req = LlmRequest {
            model: "gemma4:latest".to_string(),
            messages: vec![ChatMessage::user("테스트")],
            sampling,
            num_ctx: Some(16_384),
            stop: Vec::new(),
        };
        let (tx, _rx) = mpsc::channel(8);
        let meta = provider
            .generate_stream(req, tx, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(meta.finish_reason, "stop");
    }
}
