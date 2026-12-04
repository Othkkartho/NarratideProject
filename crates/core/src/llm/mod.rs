//! External LLM HTTP abstraction (`LlmProvider`), structured JSON retry logic,
//! and watchdog-guarded streaming helpers.

pub mod ollama;
pub mod openai_compat;
pub mod thinking;
pub mod watchdog;

use std::sync::Arc;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::config::{LlmProviderKind, SamplingPreset};
use crate::error::{CoreError, CoreResult};
use crate::llm::ollama::OllamaProvider;
use crate::llm::openai_compat::OpenAiCompatProvider;
use crate::llm::watchdog::{RepetitionWatchdog, WatchdogConfig, WatchdogVerdict};

const MAX_STRUCTURED_RETRIES: u32 = 2;
const MAX_REASONING_CHARS: usize = 6_000;

/// Chat message role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatRole {
    System,
    User,
    Assistant,
}

/// Single chat turn sent to an external LLM server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: ChatRole,
    pub content: String,
}

impl ChatMessage {
    /// Creates a system prompt message.
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::System,
            content: content.into(),
        }
    }

    /// Creates a user prompt message.
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::User,
            content: content.into(),
        }
    }

    /// Creates an assistant message.
    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::Assistant,
            content: content.into(),
        }
    }
}

/// Unified request payload accepted by all `LlmProvider` implementations.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LlmRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    pub sampling: SamplingPreset,
    pub num_ctx: Option<u32>,
    pub stop: Vec<String>,
}

/// Incremental text delta emitted while streaming.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamChunk {
    pub delta: String,
    pub is_reasoning: bool,
}

/// Token accounting reported by the external LLM server.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub total_tokens: u32,
}

/// Metadata collected once a streaming or structured generation call finishes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LlmResponseMeta {
    pub model: String,
    pub finish_reason: String,
    pub usage: Option<TokenUsage>,
    pub elapsed_ms: u64,
    pub reasoning_text: String,
}

/// Server connectivity check result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderHealth {
    pub ok: bool,
    pub provider: LlmProviderKind,
    pub base_url: String,
    pub available_models: Vec<String>,
    pub detail: String,
}

/// Basic metadata for an available model reported by the server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    pub owned_by: Option<String>,
    pub context_length: Option<u32>,
}

/// Object-safe asynchronous interface for external HTTP LLM servers.
#[async_trait]
pub trait LlmProvider: Send + Sync {
    /// Streams chat completion deltas into `tx` until completion or `cancel`.
    async fn generate_stream(
        &self,
        req: LlmRequest,
        tx: mpsc::Sender<StreamChunk>,
        cancel: CancellationToken,
    ) -> CoreResult<LlmResponseMeta>;

    /// Executes a non-streaming structured JSON completion constrained by `json_schema`.
    async fn generate_json_raw(
        &self,
        req: LlmRequest,
        schema_name: &str,
        json_schema: serde_json::Value,
    ) -> CoreResult<(String, LlmResponseMeta)>;

    /// Executes a cancellable structured JSON completion constrained by `json_schema`.
    async fn generate_json_raw_cancellable(
        &self,
        req: LlmRequest,
        schema_name: &str,
        json_schema: serde_json::Value,
        cancel: CancellationToken,
    ) -> CoreResult<(String, LlmResponseMeta)> {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled(
                "LLM structured request cancelled".to_string(),
            ));
        }
        self.generate_json_raw(req, schema_name, json_schema).await
    }

    /// Checks endpoint reachability and lists currently loaded/available models.
    async fn health_check(&self) -> CoreResult<ProviderHealth>;

    /// Lists available models exposed by the external LLM server.
    async fn list_models(&self) -> CoreResult<Vec<ModelInfo>>;
}

/// Generic structured-output extension trait implemented for all `LlmProvider`s.
#[async_trait]
pub trait LlmProviderExt: LlmProvider {
    /// Generates and deserializes a typed JSON value `T`, retrying up to 2 times with
    /// validation error feedback if schema/JSON parsing fails.
    async fn generate_structured<T: DeserializeOwned + JsonSchema + Send>(
        &self,
        req: LlmRequest,
        schema_name: &str,
    ) -> CoreResult<(T, LlmResponseMeta)> {
        self.generate_structured_cancellable(req, schema_name, CancellationToken::new())
            .await
    }

    /// Generates and deserializes a typed JSON value `T` with cooperative cancellation.
    async fn generate_structured_cancellable<T: DeserializeOwned + JsonSchema + Send>(
        &self,
        req: LlmRequest,
        schema_name: &str,
        cancel: CancellationToken,
    ) -> CoreResult<(T, LlmResponseMeta)>;
}

#[async_trait]
impl<P: LlmProvider + ?Sized> LlmProviderExt for P {
    async fn generate_structured_cancellable<T: DeserializeOwned + JsonSchema + Send>(
        &self,
        req: LlmRequest,
        schema_name: &str,
        cancel: CancellationToken,
    ) -> CoreResult<(T, LlmResponseMeta)> {
        let settings = schemars::gen::SchemaSettings::draft07().with(|s| {
            s.inline_subschemas = true;
        });
        let root_schema = settings.into_generator().into_root_schema_for::<T>();
        let schema_value = serde_json::to_value(&root_schema)?;
        let schema_keys: Vec<String> = schema_value
            .get("properties")
            .and_then(|v| v.as_object())
            .map(|obj| obj.keys().cloned().collect())
            .unwrap_or_default();
        let total_attempts = 1 + MAX_STRUCTURED_RETRIES;

        let mut working_req = req;
        let mut last_error = String::new();
        let mut last_raw = String::new();

        for attempt in 1..=total_attempts {
            if cancel.is_cancelled() {
                return Err(CoreError::Cancelled(
                    "LLM structured request cancelled".to_string(),
                ));
            }
            let (raw_text, meta) = self
                .generate_json_raw_cancellable(
                    working_req.clone(),
                    schema_name,
                    schema_value.clone(),
                    cancel.clone(),
                )
                .await?;

            let candidate = thinking::extract_json_payload(&raw_text);
            match serde_json::from_str::<T>(&candidate) {
                Ok(parsed) => return Ok((parsed, meta)),
                Err(err) => {
                    last_error = err.to_string();
                    last_raw = raw_text.clone();
                    tracing::warn!(
                        schema_name,
                        attempt,
                        finish_reason = %meta.finish_reason,
                        strict_json_schema = working_req.sampling.strict_json_schema,
                        error = %last_error,
                        "structured JSON parse failed"
                    );
                    if attempt < total_attempts {
                        let relax_strict = meta.finish_reason == "repetition_aborted"
                            || attempt + 1 == total_attempts;
                        if relax_strict {
                            working_req.sampling.strict_json_schema = false;
                            working_req.sampling.frequency_penalty =
                                (working_req.sampling.frequency_penalty + 0.20).min(1.0);
                            working_req.sampling.repeat_penalty =
                                (working_req.sampling.repeat_penalty + 0.06).min(1.25);
                        }

                        if meta.finish_reason == "repetition_aborted" {
                            working_req.messages.push(ChatMessage::user(format!(
                                "이전 응답이 반복 루프로 중단되었습니다. 최상위 키 [{}]를 사용해 각 필드를 간결한 1문장으로 채운 유효한 JSON 객체만 출력하세요.",
                                schema_keys.join(", ")
                            )));
                        } else if meta.finish_reason == "length" {
                            working_req.sampling.max_tokens =
                                (working_req.sampling.max_tokens * 3 / 2).min(4_096);
                            working_req.messages.push(ChatMessage::assistant(raw_text));
                            working_req.messages.push(ChatMessage::user(
                                "이전 JSON 응답이 길이 제한으로 잘렸습니다. 각 필드 값을 더 간결하게 요약해 완전한 JSON 객체만 출력하세요."
                                    .to_string(),
                            ));
                        } else {
                            working_req.messages.push(ChatMessage::assistant(raw_text));
                            working_req.messages.push(ChatMessage::user(format!(
                                "이전 응답이 JSON 스키마 파싱에 실패했습니다.\n오류: {last_error}\n마크다운 코드 펜스나 설명 없이 오직 유효한 JSON 객체만 다시 출력하세요."
                            )));
                        }
                    }
                }
            }
        }

        Err(CoreError::StructuredParseFailed {
            attempts: total_attempts,
            last_error,
            raw_output: last_raw,
        })
    }
}

/// Instantiates a concrete `LlmProvider` for the requested backend protocol.
pub fn create_provider(
    kind: LlmProviderKind,
    base_url: impl Into<String>,
    api_key: Option<String>,
) -> CoreResult<Arc<dyn LlmProvider>> {
    match kind {
        LlmProviderKind::OpenAiCompat => {
            Ok(Arc::new(OpenAiCompatProvider::new(base_url, api_key)?))
        }
        LlmProviderKind::Ollama => Ok(Arc::new(OllamaProvider::new(base_url)?)),
    }
}

/// Result of streaming prose through the real-time `RepetitionWatchdog`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchedStreamOutput {
    pub prose: String,
    pub reasoning: String,
    pub meta: LlmResponseMeta,
    pub repetition_aborted: bool,
    pub abort_reason: Option<String>,
}

/// Runs `provider.generate_stream` while feeding all non-reasoning chunks into
/// `RepetitionWatchdog`. If a repetition loop is detected, the HTTP stream is cancelled
/// immediately and the prose is rolled back to the last clean sentence boundary.
pub async fn stream_with_watchdog<F>(
    provider: &dyn LlmProvider,
    req: LlmRequest,
    watchdog_cfg: WatchdogConfig,
    external_cancel: CancellationToken,
    mut on_chunk: F,
) -> CoreResult<WatchedStreamOutput>
where
    F: FnMut(&StreamChunk) + Send,
{
    let child_cancel = external_cancel.child_token();
    let (tx, mut rx) = mpsc::channel::<StreamChunk>(64);

    let stream_fut = provider.generate_stream(req, tx, child_cancel.clone());
    let consume_fut = async {
        let mut watchdog = RepetitionWatchdog::new(watchdog_cfg.clone());
        let mut reasoning_watchdog = RepetitionWatchdog::new(watchdog_cfg);
        let mut reasoning = String::new();
        let mut reasoning_chars = 0_usize;
        let mut abort_reason: Option<String> = None;

        while let Some(chunk) = rx.recv().await {
            on_chunk(&chunk);
            if abort_reason.is_some() {
                continue;
            }
            if chunk.is_reasoning {
                reasoning.push_str(&chunk.delta);
                reasoning_chars += chunk.delta.chars().count();
                if reasoning_chars > MAX_REASONING_CHARS {
                    abort_reason = Some(format!(
                        "reasoning block exceeded {MAX_REASONING_CHARS} chars safety ceiling"
                    ));
                    child_cancel.cancel();
                } else if let WatchdogVerdict::RepetitionDetected { reason, .. } =
                    reasoning_watchdog.push(&chunk.delta)
                {
                    abort_reason = Some(format!("reasoning loop detected: {reason}"));
                    child_cancel.cancel();
                }
                continue;
            }

            if let WatchdogVerdict::RepetitionDetected { reason, .. } = watchdog.push(&chunk.delta)
            {
                abort_reason = Some(reason);
                child_cancel.cancel();
            }
        }

        (watchdog.clean_text().to_string(), reasoning, abort_reason)
    };

    let (stream_res, (prose, reasoning, abort_reason)) = tokio::join!(stream_fut, consume_fut);

    let mut meta = match stream_res {
        Ok(m) => m,
        Err(err) => {
            if external_cancel.is_cancelled() {
                return Err(CoreError::Cancelled(
                    "LLM stream cancelled by caller".to_string(),
                ));
            }
            return Err(err);
        }
    };

    if external_cancel.is_cancelled() && abort_reason.is_none() {
        return Err(CoreError::Cancelled(
            "LLM stream cancelled by caller".to_string(),
        ));
    }

    if meta.reasoning_text.is_empty() && !reasoning.is_empty() {
        meta.reasoning_text = reasoning.clone();
    }

    let repetition_aborted = abort_reason.is_some();
    if repetition_aborted {
        meta.finish_reason = "repetition_aborted".to_string();
    }

    Ok(WatchedStreamOutput {
        prose,
        reasoning,
        meta,
        repetition_aborted,
        abort_reason,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ReasoningLoopMock;

    #[async_trait]
    impl LlmProvider for ReasoningLoopMock {
        async fn generate_stream(
            &self,
            req: LlmRequest,
            tx: mpsc::Sender<StreamChunk>,
            cancel: CancellationToken,
        ) -> CoreResult<LlmResponseMeta> {
            for _ in 0..30 {
                if cancel.is_cancelled() {
                    return Ok(LlmResponseMeta {
                        model: req.model,
                        finish_reason: "cancelled".to_string(),
                        usage: None,
                        elapsed_ms: 5,
                        reasoning_text: String::new(),
                    });
                }
                let _ = tx
                    .send(StreamChunk {
                        delta: "반복되는 내부 추론 문장입니다. ".to_string(),
                        is_reasoning: true,
                    })
                    .await;
            }
            Ok(LlmResponseMeta {
                model: req.model,
                finish_reason: "stop".to_string(),
                usage: None,
                elapsed_ms: 5,
                reasoning_text: String::new(),
            })
        }

        async fn generate_json_raw(
            &self,
            _req: LlmRequest,
            _schema_name: &str,
            _json_schema: serde_json::Value,
        ) -> CoreResult<(String, LlmResponseMeta)> {
            unreachable!()
        }

        async fn health_check(&self) -> CoreResult<ProviderHealth> {
            unreachable!()
        }

        async fn list_models(&self) -> CoreResult<Vec<ModelInfo>> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn stream_with_watchdog_aborts_runaway_reasoning_loop() {
        let req = LlmRequest {
            model: "mock".to_string(),
            messages: vec![ChatMessage::user("테스트")],
            sampling: SamplingPreset::outline(512),
            num_ctx: None,
            stop: Vec::new(),
        };
        let out = stream_with_watchdog(
            &ReasoningLoopMock,
            req,
            WatchdogConfig::default(),
            CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();

        assert!(out.repetition_aborted);
        assert_eq!(out.meta.finish_reason, "repetition_aborted");
        assert!(out
            .abort_reason
            .as_deref()
            .unwrap_or("")
            .contains("reasoning"));
    }
}
