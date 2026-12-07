//! OpenAI-compatible HTTP adapter targeting LM Studio (and compatible servers).

use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::StreamExt;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::config::LlmProviderKind;
use crate::error::{CoreError, CoreResult};
use crate::llm::thinking::{detect_json_runaway, strip_thinking_blocks, ThinkingStreamSplitter};
use crate::llm::{
    filter_loaded_models, resolve_effective_context_limit, resolve_param_billions_with_priority,
    ChatMessage, DetectedModelSpec, LlmProvider, LlmRequest, LlmResponseMeta, ModelInfo,
    ParameterSizeSource, ProviderHealth, StreamChunk, TokenUsage,
};

/// LM Studio / OpenAI-compatible HTTP client.
#[derive(Debug, Clone)]
pub struct OpenAiCompatProvider {
    client: reqwest::Client,
    base_url: String,
    api_key: Option<String>,
}

const STREAM_CHUNK_IDLE_TIMEOUT: Duration = Duration::from_secs(180);
const POST_FINISH_DONE_TIMEOUT: Duration = Duration::from_secs(3);

/// Returns `true` only for OpenAI reasoning-effort model families (`gpt-oss`, `o1`, `o3`, `o4`)
/// that support granular `"low"`/`"medium"`/`"high"`/`"none"` `reasoning_effort` values.
/// Most local GGUF models in LM Studio only accept binary `'on'`/`'off'` via
/// `chat_template_kwargs.enable_thinking` and emit warnings on granular `reasoning_effort`.
fn supports_granular_reasoning_effort(model_id: &str) -> bool {
    let lower = model_id.trim().to_ascii_lowercase();
    if lower.contains("gpt-oss") {
        return true;
    }
    lower
        .split(['/', ':', '-', '_', '@', ' '])
        .any(|tok| matches!(tok, "o1" | "o3" | "o4"))
}

impl OpenAiCompatProvider {
    /// Creates a provider pointing at `base_url` (typically `http://127.0.0.1:1234/v1`).
    pub fn new(base_url: impl Into<String>, api_key: Option<String>) -> CoreResult<Self> {
        let base_url = base_url.into().trim_end_matches('/').to_string();
        if base_url.is_empty() {
            return Err(CoreError::Validation(
                "OpenAiCompat base_url cannot be empty".to_string(),
            ));
        }

        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()?;

        Ok(Self {
            client,
            base_url,
            api_key: api_key.filter(|k| !k.trim().is_empty()),
        })
    }

    fn apply_auth(&self, builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.api_key {
            Some(key) => builder.header(AUTHORIZATION, format!("Bearer {key}")),
            None => builder,
        }
    }

    /// Strips trailing `/api/v0`, `/api/v1`, or `/v1` when probing native endpoints
    /// like LM Studio `/api/v0/models` or llama.cpp `/props`.
    fn server_origin(&self) -> &str {
        self.base_url
            .strip_suffix("/api/v0")
            .or_else(|| self.base_url.strip_suffix("/api/v1"))
            .or_else(|| self.base_url.strip_suffix("/v1"))
            .unwrap_or(&self.base_url)
    }

    async fn fetch_v1_models_only(&self) -> CoreResult<Vec<ModelEntry>> {
        let url = format!("{}/models", self.base_url);
        let resp = self.apply_auth(self.client.get(&url)).send().await?;
        let status = resp.status();
        if !status.is_success() {
            let err_body = resp.text().await.unwrap_or_default();
            return Err(CoreError::LlmApi {
                status: status.as_u16(),
                body: err_body,
            });
        }
        let parsed: ModelsListResponse = resp.json().await?;
        Ok(parsed.data)
    }

    async fn fetch_lmstudio_native_models(&self) -> Option<Vec<ModelEntry>> {
        let url = format!("{}/api/v0/models", self.server_origin());
        let resp = self
            .apply_auth(self.client.get(&url))
            .timeout(Duration::from_secs(3))
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let parsed: ModelsListResponse = resp.json().await.ok()?;
        Some(parsed.data)
    }

    async fn fetch_lmstudio_native_context(&self, model: &str) -> Option<u32> {
        let entries = self.fetch_lmstudio_native_models().await?;
        let needle = model.trim();
        let entry = entries
            .iter()
            .find(|m| m.id == needle && m.is_loaded_state() == Some(true))
            .or_else(|| {
                entries.iter().find(|m| {
                    m.id.eq_ignore_ascii_case(needle) && m.is_loaded_state() == Some(true)
                })
            })
            .or_else(|| {
                entries
                    .iter()
                    .find(|m| m.id == needle && m.is_loaded_state().is_none())
            })
            .or_else(|| {
                entries
                    .iter()
                    .find(|m| m.id.eq_ignore_ascii_case(needle) && m.is_loaded_state().is_none())
            })?;
        entry.effective_context_length()
    }

    async fn fetch_llamacpp_props_context(&self) -> Option<u32> {
        let url = format!("{}/props", self.server_origin());
        let resp = self
            .apply_auth(self.client.get(&url))
            .timeout(Duration::from_secs(3))
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let parsed: LlamaCppPropsResponse = resp.json().await.ok()?;
        parsed
            .default_generation_settings
            .and_then(|s| s.n_ctx)
            .filter(|&n| n > 0)
    }

    async fn consume_sse_response(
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
        let mut saw_finish_reason = false;
        let mut last_delta_at = Instant::now();

        'outer: loop {
            let wait_timeout = if saw_finish_reason {
                POST_FINISH_DONE_TIMEOUT
            } else {
                STREAM_CHUNK_IDLE_TIMEOUT
            };
            let next_item = tokio::select! {
                _ = cancel.cancelled() => {
                    cancelled = true;
                    break 'outer;
                }
                timed = tokio::time::timeout(wait_timeout, byte_stream.next()) => {
                    match timed {
                        Ok(item) => item,
                        Err(_) => {
                            if saw_finish_reason {
                                break 'outer;
                            }
                            return Err(CoreError::LlmStream(format!(
                                "OpenAI SSE stream idle for {}s without receiving a chunk",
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
                let trimmed = line.trim_end_matches(['\r', '\n']).trim();
                if trimmed.is_empty() || trimmed.starts_with(':') {
                    continue;
                }

                let Some(data) = trimmed.strip_prefix("data:") else {
                    continue;
                };
                let data = data.trim();
                if data == "[DONE]" {
                    break 'outer;
                }

                let parsed: SseChatChunk = serde_json::from_str(data).map_err(|e| {
                    CoreError::LlmStream(format!("invalid OpenAI SSE JSON chunk: {e} ({data})"))
                })?;

                if let Some(m) = parsed.model {
                    if !m.is_empty() {
                        resolved_model = m;
                    }
                }
                if let Some(u) = parsed.usage {
                    usage = Some(u.into());
                    last_delta_at = Instant::now();
                }

                for choice in parsed.choices {
                    if let Some(reason) = choice.finish_reason {
                        if !reason.is_empty() {
                            finish_reason = reason;
                            saw_finish_reason = true;
                            last_delta_at = Instant::now();
                        }
                    }
                    if let Some(delta) = choice.delta {
                        if let Some(r_delta) = delta.reasoning_content {
                            if !r_delta.is_empty() {
                                last_delta_at = Instant::now();
                                reasoning_acc.push_str(&r_delta);
                                if let Some(sender) = &tx {
                                    let _ = sender
                                        .send(StreamChunk {
                                            delta: r_delta,
                                            is_reasoning: true,
                                        })
                                        .await;
                                } else if reasoning_acc.chars().count() > max_json_reasoning_chars
                                    || detect_json_runaway(&reasoning_acc).is_some()
                                {
                                    tracing::warn!("aborting runaway reasoning in JSON SSE stream");
                                    aborted_runaway = true;
                                    break 'outer;
                                }
                            }
                        }
                        if let Some(c_delta) = delta.content {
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
                                            "aborting runaway inline reasoning in JSON SSE stream"
                                        );
                                        aborted_runaway = true;
                                        break 'outer;
                                    }
                                } else if let Some(reason) = detect_json_runaway(&prose_acc) {
                                    tracing::warn!(reason, "aborting runaway JSON SSE stream");
                                    aborted_runaway = true;
                                    break 'outer;
                                }
                            }
                        }
                    }
                }
            }

            if !saw_finish_reason && last_delta_at.elapsed() >= STREAM_CHUNK_IDLE_TIMEOUT {
                return Err(CoreError::LlmStream(format!(
                    "OpenAI SSE stream produced no content/finish delta for {}s",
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
struct OpenAiChatRequest<'a> {
    model: &'a str,
    messages: &'a [ChatMessage],
    stream: bool,
    temperature: f32,
    top_p: f32,
    min_p: f32,
    frequency_penalty: f32,
    presence_penalty: f32,
    repeat_penalty: f32,
    max_tokens: u32,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    stop: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<StreamOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_format: Option<ResponseFormat<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    chat_template_kwargs: Option<ChatTemplateKwargs>,
}

#[derive(Debug, Serialize)]
struct ChatTemplateKwargs {
    enable_thinking: bool,
}

#[derive(Debug, Serialize)]
struct StreamOptions {
    include_usage: bool,
}

#[derive(Debug, Serialize)]
struct ResponseFormat<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    json_schema: JsonSchemaSpec<'a>,
}

#[derive(Debug, Serialize)]
struct JsonSchemaSpec<'a> {
    name: &'a str,
    strict: bool,
    schema: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct ModelsListResponse {
    data: Vec<ModelEntry>,
}

#[derive(Debug, Deserialize)]
struct ModelEntry {
    id: String,
    owned_by: Option<String>,
    #[serde(rename = "type")]
    model_type: Option<String>,
    loaded_context_length: Option<u32>,
    context_length: Option<u32>,
    max_model_len: Option<u32>,
    max_context_length: Option<u32>,
    n_ctx: Option<u32>,
    state: Option<String>,
    params_string: Option<String>,
    parameter_size: Option<String>,
    n_params: Option<u64>,
    meta: Option<LlamaCppModelMeta>,
}

#[derive(Debug, Deserialize)]
struct LlamaCppModelMeta {
    n_params: Option<u64>,
}

impl ModelEntry {
    fn is_embedding_model(&self) -> bool {
        self.model_type.as_deref().map(str::trim).is_some_and(|t| {
            t.eq_ignore_ascii_case("embeddings") || t.eq_ignore_ascii_case("embedding")
        })
    }

    fn normalized_state(&self) -> Option<String> {
        self.state
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_lowercase())
    }

    fn is_loaded_state(&self) -> Option<bool> {
        self.normalized_state().map(|s| s == "loaded")
    }

    fn effective_context_length(&self) -> Option<u32> {
        if self.is_loaded_state() == Some(false) {
            return None;
        }
        [
            self.loaded_context_length,
            self.context_length,
            self.max_model_len,
            self.max_context_length,
            self.n_ctx,
        ]
        .into_iter()
        .flatten()
        .find(|&n| n > 0)
    }

    fn effective_param_billions(&self) -> (Option<f64>, Option<ParameterSizeSource>) {
        let api_str = self
            .params_string
            .as_deref()
            .or(self.parameter_size.as_deref());
        let n_params = self
            .n_params
            .or_else(|| self.meta.as_ref().and_then(|m| m.n_params));
        resolve_param_billions_with_priority(api_str, n_params, &self.id)
    }
}

#[derive(Debug, Deserialize)]
struct LlamaCppPropsResponse {
    default_generation_settings: Option<LlamaCppGenSettings>,
}

#[derive(Debug, Deserialize)]
struct LlamaCppGenSettings {
    n_ctx: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct SseChatChunk {
    model: Option<String>,
    #[serde(default)]
    choices: Vec<SseChoice>,
    usage: Option<OpenAiUsage>,
}

#[derive(Debug, Deserialize)]
struct SseChoice {
    delta: Option<SseDelta>,
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SseDelta {
    content: Option<String>,
    reasoning_content: Option<String>,
}

#[derive(Debug, Deserialize)]
struct NonStreamChatResponse {
    model: Option<String>,
    choices: Vec<NonStreamChoice>,
    usage: Option<OpenAiUsage>,
}

#[derive(Debug, Deserialize)]
struct NonStreamChoice {
    message: NonStreamMessage,
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct NonStreamMessage {
    content: Option<String>,
    reasoning_content: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OpenAiUsage {
    prompt_tokens: Option<u32>,
    completion_tokens: Option<u32>,
    total_tokens: Option<u32>,
}

impl From<OpenAiUsage> for TokenUsage {
    fn from(u: OpenAiUsage) -> Self {
        let prompt_tokens = u.prompt_tokens.unwrap_or(0);
        let completion_tokens = u.completion_tokens.unwrap_or(0);
        let total_tokens = u.total_tokens.unwrap_or(prompt_tokens + completion_tokens);
        Self {
            prompt_tokens,
            completion_tokens,
            total_tokens,
        }
    }
}

#[async_trait]
impl LlmProvider for OpenAiCompatProvider {
    async fn generate_stream(
        &self,
        req: LlmRequest,
        tx: mpsc::Sender<StreamChunk>,
        cancel: CancellationToken,
    ) -> CoreResult<LlmResponseMeta> {
        let started = Instant::now();
        let url = format!("{}/chat/completions", self.base_url);

        let reasoning_effort = if supports_granular_reasoning_effort(&req.model) {
            req.sampling.reasoning_effort_hint()
        } else {
            None
        };
        let chat_template_kwargs = Some(ChatTemplateKwargs {
            enable_thinking: req.sampling.enable_thinking,
        });
        let max_reasoning = req.sampling.max_reasoning_chars_ceiling();
        let completion_max_tokens = req.sampling.effective_completion_max_tokens(req.num_ctx);

        let body = OpenAiChatRequest {
            model: &req.model,
            messages: &req.messages,
            stream: true,
            temperature: req.sampling.temperature,
            top_p: req.sampling.top_p,
            min_p: req.sampling.min_p,
            frequency_penalty: req.sampling.frequency_penalty,
            presence_penalty: req.sampling.presence_penalty,
            repeat_penalty: req.sampling.repeat_penalty,
            max_tokens: completion_max_tokens,
            stop: &req.stop,
            stream_options: Some(StreamOptions {
                include_usage: true,
            }),
            response_format: None,
            reasoning_effort,
            chat_template_kwargs,
        };

        let request_builder = self
            .apply_auth(self.client.post(&url))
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

        let (_, meta) =
            Self::consume_sse_response(resp, req.model, started, Some(tx), max_reasoning, cancel)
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
        schema_name: &str,
        json_schema: serde_json::Value,
        cancel: CancellationToken,
    ) -> CoreResult<(String, LlmResponseMeta)> {
        let started = Instant::now();
        let url = format!("{}/chat/completions", self.base_url);

        let reasoning_effort = if supports_granular_reasoning_effort(&req.model) {
            req.sampling.reasoning_effort_hint()
        } else {
            None
        };
        let chat_template_kwargs = Some(ChatTemplateKwargs {
            enable_thinking: req.sampling.enable_thinking,
        });
        let max_reasoning = req.sampling.max_reasoning_chars_ceiling();
        let completion_max_tokens = req.sampling.effective_completion_max_tokens(req.num_ctx);

        let body = OpenAiChatRequest {
            model: &req.model,
            messages: &req.messages,
            stream: true,
            temperature: req.sampling.temperature,
            top_p: req.sampling.top_p,
            min_p: req.sampling.min_p,
            frequency_penalty: req.sampling.frequency_penalty,
            presence_penalty: req.sampling.presence_penalty,
            repeat_penalty: req.sampling.repeat_penalty,
            max_tokens: completion_max_tokens,
            stop: &req.stop,
            stream_options: Some(StreamOptions {
                include_usage: true,
            }),
            response_format: req.sampling.strict_json_schema.then_some(ResponseFormat {
                kind: "json_schema",
                json_schema: JsonSchemaSpec {
                    name: schema_name,
                    strict: true,
                    schema: json_schema,
                },
            }),
            reasoning_effort,
            chat_template_kwargs,
        };

        let request_builder = self
            .apply_auth(self.client.post(&url))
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

        let is_sse = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));

        if is_sse {
            let (prose, meta) =
                Self::consume_sse_response(resp, req.model, started, None, max_reasoning, cancel)
                    .await?;
            if meta.finish_reason == "cancelled" {
                return Err(CoreError::Cancelled(
                    "LLM structured stream cancelled".to_string(),
                ));
            }
            return Ok((prose, meta));
        }

        let parsed: NonStreamChatResponse = tokio::select! {
            _ = cancel.cancelled() => {
                return Err(CoreError::Cancelled(
                    "LLM structured response cancelled".to_string(),
                ));
            }
            res = resp.json() => res?,
        };
        let choice =
            parsed.choices.into_iter().next().ok_or_else(|| {
                CoreError::LlmStream("empty choices in OpenAI response".to_string())
            })?;

        let raw_content = choice.message.content.unwrap_or_default();
        let (prose, inline_reasoning) = strip_thinking_blocks(&raw_content);
        let mut reasoning = choice.message.reasoning_content.unwrap_or_default();
        if !inline_reasoning.is_empty() {
            if !reasoning.is_empty() {
                reasoning.push('\n');
            }
            reasoning.push_str(&inline_reasoning);
        }

        let meta = LlmResponseMeta {
            model: parsed.model.unwrap_or(req.model),
            finish_reason: choice.finish_reason.unwrap_or_else(|| "stop".to_string()),
            usage: parsed.usage.map(Into::into),
            elapsed_ms: started.elapsed().as_millis() as u64,
            reasoning_text: reasoning,
        };

        Ok((prose, meta))
    }

    async fn health_check(&self) -> CoreResult<ProviderHealth> {
        let models = self.list_models().await?;
        let loaded = filter_loaded_models(&models)?;
        let loaded_ids: Vec<String> = loaded.iter().map(|m| m.id.clone()).collect();
        let has_explicit_state = models.iter().any(|m| m.state.is_some());
        let detail = if has_explicit_state {
            format!(
                "connected ({} loaded / {} total models)",
                loaded_ids.len(),
                models.len()
            )
        } else {
            format!("connected ({} models)", loaded_ids.len())
        };
        Ok(ProviderHealth {
            ok: true,
            provider: LlmProviderKind::OpenAiCompat,
            base_url: self.base_url.clone(),
            available_models: loaded_ids,
            models,
            detail,
        })
    }

    async fn list_models(&self) -> CoreResult<Vec<ModelInfo>> {
        let v1_models = self.fetch_v1_models_only().await?;
        let native = self
            .fetch_lmstudio_native_models()
            .await
            .unwrap_or_default();

        let mut out: Vec<ModelInfo> = Vec::with_capacity(v1_models.len());
        for m in v1_models {
            let nat = native
                .iter()
                .find(|n| n.id == m.id && n.is_loaded_state() == Some(true))
                .or_else(|| {
                    native.iter().find(|n| {
                        n.id.eq_ignore_ascii_case(&m.id) && n.is_loaded_state() == Some(true)
                    })
                })
                .or_else(|| native.iter().find(|n| n.id == m.id))
                .or_else(|| native.iter().find(|n| n.id.eq_ignore_ascii_case(&m.id)));

            if m.is_embedding_model() || nat.is_some_and(ModelEntry::is_embedding_model) {
                continue;
            }

            let state = nat
                .and_then(ModelEntry::normalized_state)
                .or_else(|| m.normalized_state());
            let is_loaded = state.as_deref() == Some("loaded");
            let context_length = nat
                .and_then(ModelEntry::effective_context_length)
                .or_else(|| {
                    if state.as_deref().is_some_and(|s| s != "loaded") {
                        None
                    } else {
                        m.effective_context_length()
                    }
                });
            let (parameter_billions, parameter_source) = nat
                .map(ModelEntry::effective_param_billions)
                .filter(|(b, _)| b.is_some())
                .unwrap_or_else(|| m.effective_param_billions());

            out.push(ModelInfo {
                id: m.id,
                owned_by: m.owned_by,
                context_length,
                parameter_billions,
                parameter_source,
                state,
                is_loaded,
            });
        }

        for n in native {
            if n.is_embedding_model() || n.is_loaded_state() != Some(true) {
                continue;
            }
            if out
                .iter()
                .any(|existing| existing.id.eq_ignore_ascii_case(&n.id))
            {
                continue;
            }
            let state = n.normalized_state();
            let context_length = n.effective_context_length();
            let (parameter_billions, parameter_source) = n.effective_param_billions();
            out.push(ModelInfo {
                id: n.id,
                owned_by: n.owned_by,
                context_length,
                parameter_billions,
                parameter_source,
                state,
                is_loaded: true,
            });
        }

        Ok(out)
    }

    async fn resolve_model_context_length(&self, model: &str) -> CoreResult<Option<u32>> {
        // 1. Prefer LM Studio native `/api/v0/models` (`loaded_context_length`).
        if let Some(ctx) = self.fetch_lmstudio_native_context(model).await {
            return Ok(Some(ctx));
        }

        // 2. Fallback to standard `/v1/models` metadata (`context_length` / `max_model_len`).
        let models = self.fetch_v1_models_only().await?;
        let needle = model.trim();
        let matched = models
            .iter()
            .find(|m| m.id == needle)
            .or_else(|| models.iter().find(|m| m.id.eq_ignore_ascii_case(needle)))
            .and_then(ModelEntry::effective_context_length);
        if matched.is_some() {
            return Ok(matched);
        }

        // 3. Fallback to llama.cpp `/props` (`default_generation_settings.n_ctx`).
        Ok(self.fetch_llamacpp_props_context().await)
    }

    async fn resolve_model_spec(
        &self,
        model: &str,
        user_ctx_fallback: u32,
        min_required_ctx: u32,
    ) -> CoreResult<DetectedModelSpec> {
        let ctx =
            resolve_effective_context_limit(self, model, user_ctx_fallback, min_required_ctx).await;
        let models = self.list_models().await.unwrap_or_default();
        let needle = model.trim();
        let matched = models
            .iter()
            .find(|m| m.id == needle)
            .or_else(|| models.iter().find(|m| m.id.eq_ignore_ascii_case(needle)));

        let (parameter_billions, parameter_source) = matched
            .and_then(|m| m.parameter_billions.map(|b| (Some(b), m.parameter_source)))
            .unwrap_or_else(|| resolve_param_billions_with_priority(None, None, needle));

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
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use schemars::JsonSchema;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::config::SamplingPreset;
    use crate::llm::watchdog::WatchdogConfig;
    use crate::llm::{stream_with_watchdog, LlmProviderExt};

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
    async fn health_check_and_list_models() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let (req_line, _) = read_http_request(&mut sock).await;
            assert!(req_line.starts_with("GET /v1/models"));

            let payload =
                r#"{"data":[{"id":"gemma-4-31b","owned_by":"lmstudio","context_length":32768}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                payload.len(),
                payload
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let provider = OpenAiCompatProvider::new(format!("http://{addr}/v1"), None).unwrap();
        let health = provider.health_check().await.unwrap();
        assert!(health.ok);
        assert_eq!(health.available_models, vec!["gemma-4-31b"]);
    }

    #[tokio::test]
    async fn sse_streaming_handles_utf8_boundaries_reasoning_and_length_reason() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let (req_line, req_body) = read_http_request(&mut sock).await;
            assert!(req_line.starts_with("POST /v1/chat/completions"));
            let req_json: serde_json::Value = serde_json::from_str(&req_body).unwrap();
            assert!(req_json.get("reasoning_effort").is_none());
            assert_eq!(req_json["chat_template_kwargs"]["enable_thinking"], false);

            sock.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();

            // Mix reasoning_content, inline <think> tag, and split UTF-8 Korean line across TCP writes.
            let sse_payload = concat!(
                "data: {\"model\":\"gemma-4-31b\",\"choices\":[{\"delta\":{\"reasoning_content\":\"사고1\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"<think>사고2</think>차가운 바람이 불었\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"다.\"},\"finish_reason\":\"length\"}]}\n\n",
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":120,\"completion_tokens\":45,\"total_tokens\":165}}\n\n",
                "data: [DONE]\n\n"
            );
            let bytes = sse_payload.as_bytes();
            let split_at = bytes.len() / 2;
            sock.write_all(&bytes[..split_at]).await.unwrap();
            sock.flush().await.unwrap();
            tokio::time::sleep(Duration::from_millis(10)).await;
            sock.write_all(&bytes[split_at..]).await.unwrap();
        });

        let provider = OpenAiCompatProvider::new(format!("http://{addr}/v1"), None).unwrap();
        let req = LlmRequest {
            model: "gemma-4-31b".to_string(),
            messages: vec![ChatMessage::user("집필 시작")],
            sampling: SamplingPreset::prose(1024),
            num_ctx: None,
            stop: Vec::new(),
        };

        let (tx, mut rx) = mpsc::channel(32);
        let cancel = CancellationToken::new();
        let meta = provider.generate_stream(req, tx, cancel).await.unwrap();

        let mut prose = String::new();
        let mut reasoning = String::new();
        while let Some(c) = rx.recv().await {
            if c.is_reasoning {
                reasoning.push_str(&c.delta);
            } else {
                prose.push_str(&c.delta);
            }
        }

        assert_eq!(prose, "차가운 바람이 불었다.");
        assert_eq!(reasoning, "사고1사고2");
        assert_eq!(meta.finish_reason, "length");
        assert_eq!(meta.usage.unwrap().prompt_tokens, 120);
    }

    #[derive(Debug, Deserialize, JsonSchema, PartialEq)]
    struct SampleExtract {
        summary: String,
        score: i32,
    }

    #[tokio::test]
    async fn generate_structured_retries_with_feedback_and_fails_after_three_attempts() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_srv = Arc::clone(&calls);

        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let idx = calls_srv.fetch_add(1, Ordering::SeqCst);
                let (_, req_body) = read_http_request(&mut sock).await;

                let content = match idx {
                    // Attempt 1: malformed JSON
                    0 => r#"{"summary": "잘못된 JSON", "score": }"#.to_string(),
                    // Attempt 2: verify feedback message arrived, return valid fenced JSON
                    1 => {
                        assert!(req_body.contains("JSON 스키마 파싱에 실패"));
                        "```json\n{\"summary\":\"재시도 성공\",\"score\":95}\n```".to_string()
                    }
                    // Attempts 3..=5: always malformed for exhaustion test
                    _ => "not json at all".to_string(),
                };

                let payload = serde_json::json!({
                    "model": "gemma-4-31b",
                    "choices": [{
                        "message": { "content": content },
                        "finish_reason": "stop"
                    }],
                    "usage": { "prompt_tokens": 50, "completion_tokens": 20, "total_tokens": 70 }
                })
                .to_string();

                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    payload.len(),
                    payload
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let provider = OpenAiCompatProvider::new(format!("http://{addr}/v1"), None).unwrap();
        let req = LlmRequest {
            model: "gemma-4-31b".to_string(),
            messages: vec![ChatMessage::user("추출 요청")],
            sampling: SamplingPreset::extraction(512),
            num_ctx: None,
            stop: Vec::new(),
        };

        let (parsed, _) = provider
            .generate_structured::<SampleExtract>(req.clone(), "SampleExtract")
            .await
            .expect("should recover on 2nd attempt");
        assert_eq!(
            parsed,
            SampleExtract {
                summary: "재시도 성공".to_string(),
                score: 95
            }
        );

        let err = provider
            .generate_structured::<SampleExtract>(req, "SampleExtract")
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            CoreError::StructuredParseFailed { attempts: 3, .. }
        ));
    }

    #[tokio::test]
    async fn omits_response_format_when_strict_json_schema_is_false() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let (_, req_body) = read_http_request(&mut sock).await;
            let req_json: serde_json::Value = serde_json::from_str(&req_body).unwrap();
            assert!(req_json.get("response_format").is_none());

            let payload = serde_json::json!({
                "model": "gemma-4-31b",
                "choices": [{
                    "message": { "content": "{\"summary\":\"자유 JSON\",\"score\":88}" },
                    "finish_reason": "stop"
                }]
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                payload.len(),
                payload
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let provider = OpenAiCompatProvider::new(format!("http://{addr}/v1"), None).unwrap();
        let mut sampling = SamplingPreset::extraction(512);
        sampling.strict_json_schema = false;
        let req = LlmRequest {
            model: "gemma-4-31b".to_string(),
            messages: vec![ChatMessage::user("추출")],
            sampling,
            num_ctx: None,
            stop: Vec::new(),
        };

        let (parsed, _) = provider
            .generate_structured::<SampleExtract>(req, "SampleExtract")
            .await
            .unwrap();
        assert_eq!(parsed.score, 88);
    }

    #[tokio::test]
    async fn stream_with_watchdog_aborts_infinite_loop_and_rolls_back() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut sock).await;
            sock.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();

            let intro = "data: {\"choices\":[{\"delta\":{\"content\":\"붉은 달빛이 낡은 성탑 위를 조용히 비추고 있었다. \"}}]}\n\n";
            sock.write_all(intro.as_bytes()).await.unwrap();
            sock.flush().await.unwrap();

            let loop_line = "data: {\"choices\":[{\"delta\":{\"content\":\"그 순간 복도 저편에서 묵직한 발소리가 또다시 울려 퍼졌다. \"}}]}\n\n";
            for _ in 0..20 {
                if sock.write_all(loop_line.as_bytes()).await.is_err() {
                    break;
                }
                let _ = sock.flush().await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });

        let provider = OpenAiCompatProvider::new(format!("http://{addr}/v1"), None).unwrap();
        let req = LlmRequest {
            model: "gemma-4-31b".to_string(),
            messages: vec![ChatMessage::user("계속")],
            sampling: SamplingPreset::prose(1024),
            num_ctx: None,
            stop: Vec::new(),
        };

        let out = stream_with_watchdog(
            &provider,
            req,
            WatchdogConfig::default(),
            CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();

        assert!(out.repetition_aborted);
        assert_eq!(out.meta.finish_reason, "repetition_aborted");
        assert!(out.prose.starts_with("붉은 달빛이 낡은 성탑 위를"));
        // Verify consecutive duplicate did not remain in rolled-back prose.
        assert_eq!(
            out.prose
                .matches("그 순간 복도 저편에서 묵직한 발소리가 또다시 울려 퍼졌다.")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn resolves_context_length_from_lmstudio_native_v1_models_and_props() {
        // Case 1: LM Studio /api/v0/models returns loaded_context_length
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let (req_line, _) = read_http_request(&mut sock).await;
            assert!(req_line.starts_with("GET /api/v0/models"));
            let body = r#"{"data":[{"id":"gemma-4-31b","loaded_context_length":28672,"max_context_length":131072}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });
        let p1 = OpenAiCompatProvider::new(format!("http://{addr}/v1"), None).unwrap();
        assert_eq!(
            p1.resolve_model_context_length("gemma-4-31b")
                .await
                .unwrap(),
            Some(28_672)
        );

        // Case 2: /api/v0/models 404 -> falls back to /v1/models (max_model_len)
        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut s1, _) = listener2.accept().await.unwrap();
            let (req1, _) = read_http_request(&mut s1).await;
            assert!(req1.starts_with("GET /api/v0/models"));
            s1.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();

            let (mut s2, _) = listener2.accept().await.unwrap();
            let (req2, _) = read_http_request(&mut s2).await;
            assert!(req2.starts_with("GET /v1/models"));
            let body = r#"{"data":[{"id":"vllm-model","max_model_len":32768}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            s2.write_all(resp.as_bytes()).await.unwrap();
        });
        let p2 = OpenAiCompatProvider::new(format!("http://{addr2}/v1"), None).unwrap();
        assert_eq!(
            p2.resolve_model_context_length("vllm-model").await.unwrap(),
            Some(32_768)
        );

        // Case 3: /api/v0/models 404 + /v1/models without ctx -> falls back to llama.cpp /props
        let listener3 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr3 = listener3.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut s1, _) = listener3.accept().await.unwrap();
            let _ = read_http_request(&mut s1).await;
            s1.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();

            let (mut s2, _) = listener3.accept().await.unwrap();
            let _ = read_http_request(&mut s2).await;
            let body2 = r#"{"data":[{"id":"llama-model"}]}"#;
            let resp2 = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body2.len(),
                body2
            );
            s2.write_all(resp2.as_bytes()).await.unwrap();

            let (mut s3, _) = listener3.accept().await.unwrap();
            let (req3, _) = read_http_request(&mut s3).await;
            assert!(req3.starts_with("GET /props"));
            let body3 = r#"{"default_generation_settings":{"n_ctx":16384}}"#;
            let resp3 = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body3.len(),
                body3
            );
            s3.write_all(resp3.as_bytes()).await.unwrap();
        });
        let p3 = OpenAiCompatProvider::new(format!("http://{addr3}/v1"), None).unwrap();
        assert_eq!(
            p3.resolve_model_context_length("llama-model")
                .await
                .unwrap(),
            Some(16_384)
        );
    }

    #[tokio::test]
    async fn resolve_model_spec_prefers_api_param_size_then_model_id() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            // 1. /api/v0/models (context)
            let (mut s1, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s1).await;
            let native_body = r#"{"data":[{"id":"custom-gemma-31b","state":"loaded","loaded_context_length":24576,"params_string":"26B"}]}"#;
            s1.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    native_body.len(),
                    native_body
                )
                .as_bytes(),
            )
            .await
            .unwrap();
            drop(s1);

            // 2. /v1/models
            let (mut s2, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s2).await;
            let v1_body = r#"{"data":[{"id":"custom-gemma-31b","owned_by":"lmstudio"}]}"#;
            s2.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    v1_body.len(),
                    v1_body
                )
                .as_bytes(),
            )
            .await
            .unwrap();
            drop(s2);

            // 3. /api/v0/models (merge in list_models)
            let (mut s3, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s3).await;
            s3.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    native_body.len(),
                    native_body
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        });

        let provider = OpenAiCompatProvider::new(format!("http://{addr}/v1"), None).unwrap();
        let spec = provider
            .resolve_model_spec("custom-gemma-31b", 16_384, 512)
            .await
            .unwrap();
        assert_eq!(spec.context_limit, 24_576);
        assert_eq!(spec.parameter_billions, Some(26.0));
        assert_eq!(
            spec.parameter_source,
            Some(ParameterSizeSource::ApiReported)
        );
    }

    #[tokio::test]
    async fn list_loaded_models_filters_by_state_loaded_and_excludes_unloaded_and_embeddings() {
        // Case 1: /v1/models + /api/v0/models with unloaded, loaded, and embedding entries
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let (req_line, _) = read_http_request(&mut sock).await;
                let body = if req_line.starts_with("GET /v1/models") {
                    r#"{"data":[{"id":"gemma-4-31b-jang_4m-crack","owned_by":"lmstudio"},{"id":"qwen3-30b-a3b","owned_by":"lmstudio"},{"id":"text-embed","owned_by":"lmstudio"}]}"#
                } else {
                    r#"{"data":[{"id":"gemma-4-31b-jang_4m-crack","type":"llm","state":"not-loaded","max_context_length":131072},{"id":"qwen3-30b-a3b","type":"llm","state":"loaded","loaded_context_length":32768,"params_string":"30B"},{"id":"text-embed","type":"embeddings","state":"loaded"}]}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let provider = OpenAiCompatProvider::new(format!("http://{addr}/v1"), None).unwrap();
        let loaded = provider.list_loaded_models().await.unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, "qwen3-30b-a3b");
        assert_eq!(loaded[0].context_length, Some(32_768));
        assert_eq!(loaded[0].state.as_deref(), Some("loaded"));
        assert!(loaded[0].is_loaded);

        let all = provider.list_models().await.unwrap();
        assert_eq!(all.len(), 2); // embedding excluded
        let unloaded = all
            .iter()
            .find(|m| m.id == "gemma-4-31b-jang_4m-crack")
            .unwrap();
        assert!(!unloaded.is_loaded);
        assert_eq!(unloaded.context_length, None);

        // Case 2: All entries have state == "not-loaded" -> Validation error
        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((mut sock, _)) = listener2.accept().await else {
                    break;
                };
                let (req_line, _) = read_http_request(&mut sock).await;
                let body = if req_line.starts_with("GET /v1/models") {
                    r#"{"data":[{"id":"gemma-4-31b-jang_4m-crack"}]}"#
                } else {
                    r#"{"data":[{"id":"gemma-4-31b-jang_4m-crack","state":"not-loaded","max_context_length":131072}]}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let p2 = OpenAiCompatProvider::new(format!("http://{addr2}/v1"), None).unwrap();
        match p2.list_loaded_models().await {
            Err(CoreError::Validation(msg)) => assert!(msg.contains("로딩된 모델이 없습니다")),
            other => panic!("expected no-loaded-model error, got {other:?}"),
        }
        match p2.health_check().await {
            Err(CoreError::Validation(msg)) => assert!(msg.contains("로딩된 모델이 없습니다")),
            other => panic!("expected health_check no-loaded-model error, got {other:?}"),
        }

        // Case 3: /v1/models carries "state" directly while /api/v0/models returns 404
        let listener3 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr3 = listener3.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut sock, _)) = listener3.accept().await else {
                    break;
                };
                let (req_line, _) = read_http_request(&mut sock).await;
                if req_line.starts_with("GET /v1/models") {
                    let body = r#"{"data":[{"id":"unloaded-v1","state":"not-loaded"},{"id":"loaded-v1","state":"loaded","loaded_context_length":40960}]}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                } else {
                    sock.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await
                    .unwrap();
                }
            }
        });

        let p3 = OpenAiCompatProvider::new(format!("http://{addr3}/v1"), None).unwrap();
        let loaded3 = p3.list_loaded_models().await.unwrap();
        assert_eq!(loaded3.len(), 1);
        assert_eq!(loaded3[0].id, "loaded-v1");
        assert_eq!(loaded3[0].context_length, Some(40_960));
    }

    #[tokio::test]
    async fn omits_reasoning_effort_for_binary_thinking_models_and_includes_for_gpt_oss() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            // 1. Binary-thinking local GGUF model (e.g. ornith-1.5-35b-a3b-uncensored)
            let (mut s1, _) = listener.accept().await.unwrap();
            let (_, body1) = read_http_request(&mut s1).await;
            let json1: serde_json::Value = serde_json::from_str(&body1).unwrap();
            assert!(json1.get("reasoning_effort").is_none());
            assert_eq!(json1["chat_template_kwargs"]["enable_thinking"], true);
            assert!(json1["max_tokens"].as_u64().unwrap() > 1_800);
            let sse1 = "data: {\"choices\":[{\"delta\":{\"content\":\"완료.\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
            s1.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse1.len(),
                    sse1
                )
                .as_bytes(),
            )
            .await
            .unwrap();
            drop(s1);

            // 2. OpenAI gpt-oss model supports granular reasoning_effort
            let (mut s2, _) = listener.accept().await.unwrap();
            let (_, body2) = read_http_request(&mut s2).await;
            let json2: serde_json::Value = serde_json::from_str(&body2).unwrap();
            assert_eq!(json2["reasoning_effort"], "low");
            assert_eq!(json2["chat_template_kwargs"]["enable_thinking"], true);
            s2.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse1.len(),
                    sse1
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        });

        let provider = OpenAiCompatProvider::new(format!("http://{addr}/v1"), None).unwrap();
        let mut sampling = SamplingPreset::outline(1_800);
        sampling.enable_thinking = true;
        sampling.think_budget_ratio = 0.30;

        let req1 = LlmRequest {
            model:
                "dealignai/Ornith-1.5-35B-A3B-UNCENSORED-GGUF/Ornith-1.5-35B-A3B-CRACK-Q4_K_M.gguf"
                    .to_string(),
            messages: vec![ChatMessage::user("테스트")],
            sampling: sampling.clone(),
            num_ctx: Some(24_576),
            stop: Vec::new(),
        };
        let (tx1, _rx1) = mpsc::channel(8);
        let meta1 = provider
            .generate_stream(req1, tx1, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(meta1.finish_reason, "stop");

        let req2 = LlmRequest {
            model: "openai/gpt-oss-20b".to_string(),
            messages: vec![ChatMessage::user("테스트")],
            sampling,
            num_ctx: Some(24_576),
            stop: Vec::new(),
        };
        let (tx2, _rx2) = mpsc::channel(8);
        let meta2 = provider
            .generate_stream(req2, tx2, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(meta2.finish_reason, "stop");
    }
}
