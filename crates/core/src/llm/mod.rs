//! External LLM HTTP abstraction (`LlmProvider`), structured JSON retry logic,
//! and watchdog-guarded streaming helpers.

pub mod ollama;
pub mod openai_compat;
pub mod retry;
pub mod thinking;
pub mod watchdog;

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use regex::Regex;
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::config::{LlmProviderKind, SamplingPreset, MIN_CONTEXT_LIMIT};
use crate::error::{CoreError, CoreResult};
use crate::llm::ollama::OllamaProvider;
use crate::llm::openai_compat::OpenAiCompatProvider;
use crate::llm::retry::{is_retryable_llm_error, sleep_cancellable, RetryPolicy, RetryingProvider};
use crate::llm::watchdog::{RepetitionWatchdog, WatchdogConfig, WatchdogVerdict};

const MAX_STRUCTURED_RETRIES: u32 = 2;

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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderHealth {
    pub ok: bool,
    pub provider: LlmProviderKind,
    pub base_url: String,
    pub available_models: Vec<String>,
    #[serde(default)]
    pub models: Vec<ModelInfo>,
    pub detail: String,
}

/// Origin of the resolved effective model context limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextLimitSource {
    ApiDetected,
    UserFallback,
}

/// Result of resolving a model's context length from the LLM API with user fallback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedContextLimit {
    pub context_limit: u32,
    pub source: ContextLimitSource,
}

/// Origin of a detected model parameter count (Priority 1: API vs Priority 2: Model ID parsing).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParameterSizeSource {
    ApiReported,
    ModelIdParsed,
}

/// Basic metadata for an available model reported by the server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    pub owned_by: Option<String>,
    pub context_length: Option<u32>,
    #[serde(default)]
    pub parameter_billions: Option<f64>,
    #[serde(default)]
    pub parameter_source: Option<ParameterSizeSource>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub is_loaded: bool,
}

impl ModelInfo {
    /// Returns `true` when this model is currently loaded into memory.
    ///
    /// When the server exposes an explicit `state` string (e.g. LM Studio
    /// `"loaded"` vs `"not-loaded"`), only `"loaded"` (case-insensitive) counts
    /// as loaded; otherwise falls back to `is_loaded`.
    pub fn is_state_loaded(&self) -> bool {
        if let Some(raw) = self
            .state
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            raw.eq_ignore_ascii_case("loaded")
        } else {
            self.is_loaded
        }
    }
}

/// Error message returned when checking models finds zero currently loaded models.
pub const NO_LOADED_MODEL_ERROR: &str = "로딩된 모델이 없습니다. 모델을 로딩한 후 다시 시도해 주세요. (No loaded model found. Please load a model and try again.)";

/// Filters server-reported models down to those whose `state` is `"loaded"`.
///
/// - If any model has `is_state_loaded() == true`, only those models are returned.
/// - If `models` is empty or the server explicitly reported `state` values on any model
///   and none is `"loaded"`, returns a validation error instructing the user to load a model first.
/// - If no model carries a `state` string (stateless servers like `llama-server` / `vLLM`),
///   returns the full list unchanged.
pub fn filter_loaded_models(models: &[ModelInfo]) -> CoreResult<Vec<ModelInfo>> {
    if models.is_empty() {
        return Err(CoreError::Validation(NO_LOADED_MODEL_ERROR.to_string()));
    }

    let loaded: Vec<ModelInfo> = models
        .iter()
        .filter(|m| m.is_state_loaded())
        .cloned()
        .collect();
    if !loaded.is_empty() {
        return Ok(loaded);
    }

    let any_explicit_state = models.iter().any(|m| {
        m.state
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty())
    });
    if any_explicit_state {
        return Err(CoreError::Validation(NO_LOADED_MODEL_ERROR.to_string()));
    }

    Ok(models.to_vec())
}

/// Resolved context limit and parameter size metadata for a single model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DetectedModelSpec {
    pub model_id: String,
    pub context_limit: u32,
    pub context_source: ContextLimitSource,
    pub parameter_billions: Option<f64>,
    pub parameter_source: Option<ParameterSizeSource>,
}

/// Parses an API-reported parameter size string (e.g. `"31B"`, `"26.2B"`, `"8x7B"`, `"31000M"`).
pub fn parse_param_billions_from_api_str(raw: &str) -> Option<f64> {
    let clean = raw.trim();
    if clean.is_empty() {
        return None;
    }

    static RE_MOE: OnceLock<Regex> = OnceLock::new();
    static RE_B: OnceLock<Regex> = OnceLock::new();
    static RE_M: OnceLock<Regex> = OnceLock::new();

    let re_moe = RE_MOE.get_or_init(|| Regex::new(r"(?i)^(\d+)x(\d+(?:\.\d+)?)b$").unwrap());
    let re_b = RE_B.get_or_init(|| Regex::new(r"(?i)^(\d+(?:\.\d+)?)b$").unwrap());
    let re_m = RE_M.get_or_init(|| Regex::new(r"(?i)^(\d+(?:\.\d+)?)m$").unwrap());

    for token in clean.split([' ', '-', '_', ',', '(', ')']) {
        let tok = token.trim();
        if tok.is_empty() {
            continue;
        }
        if let Some(caps) = re_moe.captures(tok) {
            let experts: f64 = caps.get(1)?.as_str().parse().ok()?;
            let each_b: f64 = caps.get(2)?.as_str().parse().ok()?;
            let total = experts * each_b;
            if (0.1..=2_000.0).contains(&total) {
                return Some(total);
            }
        }
        if let Some(caps) = re_b.captures(tok) {
            let val: f64 = caps.get(1)?.as_str().parse().ok()?;
            if (0.1..=2_000.0).contains(&val) {
                return Some(val);
            }
        }
        if let Some(caps) = re_m.captures(tok) {
            let val_m: f64 = caps.get(1)?.as_str().parse().ok()?;
            let val_b = val_m / 1_000.0;
            if (0.1..=2_000.0).contains(&val_b) {
                return Some(val_b);
            }
        }
    }
    None
}

/// Priority-2 parser extracting parameter size in billions from a model ID string
/// (e.g. `gemma-4-31b-jang_4m-crack` -> `31.0`, `foo-26B-instruct` -> `26.0`, `qwen2.5-72b` -> `72.0`).
pub fn parse_param_billions_from_model_id(model_id: &str) -> Option<f64> {
    let trimmed = model_id.trim();
    if trimmed.is_empty() {
        return None;
    }

    let without_ext = trimmed
        .strip_suffix(".gguf")
        .or_else(|| trimmed.strip_suffix(".GGUF"))
        .or_else(|| trimmed.strip_suffix(".bin"))
        .unwrap_or(trimmed);

    static RE_MOE: OnceLock<Regex> = OnceLock::new();
    static RE_B: OnceLock<Regex> = OnceLock::new();

    let re_moe = RE_MOE.get_or_init(|| Regex::new(r"(?i)^(\d+)x(\d+(?:\.\d+)?)b$").unwrap());
    let re_b = RE_B.get_or_init(|| Regex::new(r"(?i)^(\d+(?:\.\d+)?)b$").unwrap());

    for token in without_ext.split(['-', '_', ':', '/', ' ', '@', '+']) {
        let tok = token.trim();
        if tok.is_empty() {
            continue;
        }
        if let Some(caps) = re_moe.captures(tok) {
            let experts: f64 = caps.get(1)?.as_str().parse().ok()?;
            let each_b: f64 = caps.get(2)?.as_str().parse().ok()?;
            let total = experts * each_b;
            if (0.1..=2_000.0).contains(&total) {
                return Some(total);
            }
        }
        if let Some(caps) = re_b.captures(tok) {
            let val: f64 = caps.get(1)?.as_str().parse().ok()?;
            if (0.1..=2_000.0).contains(&val) {
                return Some(val);
            }
        }
    }
    None
}

/// Resolves parameter size following strict priority:
/// 1) API-reported metadata (`api_str` or `n_params`), then
/// 2) Model ID string parsing (`*-31b-*`, `*-26B-*`, etc.).
pub fn resolve_param_billions_with_priority(
    api_str: Option<&str>,
    n_params: Option<u64>,
    model_id: &str,
) -> (Option<f64>, Option<ParameterSizeSource>) {
    if let Some(raw) = api_str {
        if let Some(b) = parse_param_billions_from_api_str(raw) {
            return (Some(b), Some(ParameterSizeSource::ApiReported));
        }
    }
    if let Some(count) = n_params.filter(|&c| c >= 100_000_000) {
        let b = (count as f64) / 1_000_000_000.0;
        if (0.1..=2_000.0).contains(&b) {
            return (
                Some((b * 10.0).round() / 10.0),
                Some(ParameterSizeSource::ApiReported),
            );
        }
    }
    if let Some(b) = parse_param_billions_from_model_id(model_id) {
        return (Some(b), Some(ParameterSizeSource::ModelIdParsed));
    }
    (None, None)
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

    /// Lists currently loaded models (`state == "loaded"` when reported by the server).
    async fn list_loaded_models(&self) -> CoreResult<Vec<ModelInfo>> {
        let models = self.list_models().await?;
        filter_loaded_models(&models)
    }

    /// Returns the active transient-error retry policy for this provider.
    fn retry_policy(&self) -> RetryPolicy {
        RetryPolicy::none()
    }

    /// Queries the server API for `model`'s loaded/configured context length if supported.
    async fn resolve_model_context_length(&self, model: &str) -> CoreResult<Option<u32>> {
        let models = self.list_models().await?;
        let needle = model.trim();
        let exact = models.iter().find(|m| m.id == needle);
        let ci = exact.or_else(|| models.iter().find(|m| m.id.eq_ignore_ascii_case(needle)));
        Ok(ci.and_then(|m| m.context_length))
    }

    /// Resolves both context length and parameter size using Priority 1 (API) -> Priority 2 (ID parsing).
    async fn resolve_model_spec(
        &self,
        model: &str,
        user_ctx_fallback: u32,
        min_required_ctx: u32,
    ) -> CoreResult<DetectedModelSpec> {
        let floor = MIN_CONTEXT_LIMIT.max(min_required_ctx);
        let (context_limit, context_source) = match self.resolve_model_context_length(model).await {
            Ok(Some(api_ctx)) if api_ctx >= floor => (api_ctx, ContextLimitSource::ApiDetected),
            _ => (user_ctx_fallback, ContextLimitSource::UserFallback),
        };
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
            context_limit,
            context_source,
            parameter_billions,
            parameter_source,
        })
    }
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

                        if meta.finish_reason == "repetition_aborted" || raw_text.trim().is_empty()
                        {
                            working_req.sampling.enable_thinking = false;
                        }

                        if meta.finish_reason == "repetition_aborted" {
                            working_req.messages.push(ChatMessage::user(format!(
                                "이전 응답이 반복 루프로 중단되었습니다. 내부 추론 없이 최상위 키 [{}]를 사용해 각 필드를 간결한 1문장으로 채운 유효한 JSON 객체만 출력하세요.",
                                schema_keys.join(", ")
                            )));
                        } else if meta.finish_reason == "length" {
                            working_req.sampling.max_tokens =
                                (working_req.sampling.max_tokens * 3 / 2).min(4_096);
                            if !raw_text.trim().is_empty() {
                                working_req.messages.push(ChatMessage::assistant(raw_text));
                            }
                            let msg = if last_raw.trim().is_empty() {
                                "이전 응답에서 추론(<think>)이 토큰 한도를 모두 소진해 JSON 본문이 비어 있었습니다. <think> 추론을 생략하고 즉시 완전한 JSON 객체만 출력하세요."
                            } else {
                                "이전 JSON 응답이 길이 제한으로 잘렸습니다. 각 필드 값을 더 간결하게 요약해 완전한 JSON 객체만 출력하세요."
                            };
                            working_req
                                .messages
                                .push(ChatMessage::user(msg.to_string()));
                        } else {
                            if !raw_text.trim().is_empty() {
                                working_req.messages.push(ChatMessage::assistant(raw_text));
                            }
                            let struct_hint = if last_error.contains("expected struct") {
                                "\n주의: 객체(struct)가 필요한 배열 필드에 일반 문자열을 직접 넣지 말고, 스키마에 정의된 키를 가진 JSON 객체({ ... })로 감싸서 출력하세요."
                            } else {
                                ""
                            };
                            working_req.messages.push(ChatMessage::user(format!(
                                "이전 응답이 JSON 스키마 파싱에 실패했습니다.\n오류: {last_error}{struct_hint}\n마크다운 코드 펜스나 설명 없이 오직 유효한 JSON 객체만 다시 출력하세요."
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

/// Resolves the effective context limit for `model` via the server API when available,
/// falling back to `user_fallback` when the server is unreachable or omits context metadata.
pub async fn resolve_effective_context_limit(
    provider: &dyn LlmProvider,
    model: &str,
    user_fallback: u32,
    min_required: u32,
) -> ResolvedContextLimit {
    let floor = MIN_CONTEXT_LIMIT.max(min_required);
    match provider.resolve_model_context_length(model).await {
        Ok(Some(api_ctx)) if api_ctx >= floor => ResolvedContextLimit {
            context_limit: api_ctx,
            source: ContextLimitSource::ApiDetected,
        },
        Ok(Some(api_ctx)) => {
            tracing::warn!(
                model,
                api_ctx,
                floor,
                user_fallback,
                "API-reported context length is below required minimum; using user fallback"
            );
            ResolvedContextLimit {
                context_limit: user_fallback,
                source: ContextLimitSource::UserFallback,
            }
        }
        Ok(None) => ResolvedContextLimit {
            context_limit: user_fallback,
            source: ContextLimitSource::UserFallback,
        },
        Err(err) => {
            tracing::warn!(
                model,
                user_fallback,
                error = %err,
                "failed to detect model context length via API; using user fallback"
            );
            ResolvedContextLimit {
                context_limit: user_fallback,
                source: ContextLimitSource::UserFallback,
            }
        }
    }
}

/// Instantiates a concrete `LlmProvider` with the default AI retry policy.
pub fn create_provider(
    kind: LlmProviderKind,
    base_url: impl Into<String>,
    api_key: Option<String>,
) -> CoreResult<Arc<dyn LlmProvider>> {
    create_provider_with_retry(kind, base_url, api_key, RetryPolicy::default())
}

/// Instantiates a concrete `LlmProvider` wrapped with `retry_policy` when `max_retries > 0`.
pub fn create_provider_with_retry(
    kind: LlmProviderKind,
    base_url: impl Into<String>,
    api_key: Option<String>,
    retry_policy: RetryPolicy,
) -> CoreResult<Arc<dyn LlmProvider>> {
    let inner: Arc<dyn LlmProvider> = match kind {
        LlmProviderKind::OpenAiCompat => Arc::new(OpenAiCompatProvider::new(base_url, api_key)?),
        LlmProviderKind::Ollama => Arc::new(OllamaProvider::new(base_url)?),
    };
    if retry_policy.max_retries > 0 {
        Ok(Arc::new(RetryingProvider::new(inner, retry_policy)))
    } else {
        Ok(inner)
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
/// `RepetitionWatchdog`. Retries transient stream failures up to `provider.retry_policy().max_retries`
/// with a fresh watchdog and cancellable exponential backoff.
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
    let policy = provider.retry_policy();
    let total_attempts = 1 + policy.max_retries;
    let max_reasoning_chars = req.sampling.max_reasoning_chars_ceiling();

    for attempt in 1..=total_attempts {
        if external_cancel.is_cancelled() {
            return Err(CoreError::Cancelled(
                "LLM stream cancelled by caller".to_string(),
            ));
        }

        let child_cancel = external_cancel.child_token();
        let (tx, mut rx) = mpsc::channel::<StreamChunk>(64);

        let stream_fut = provider.generate_stream(req.clone(), tx, child_cancel.clone());
        let consume_fut = async {
            let mut watchdog = RepetitionWatchdog::new(watchdog_cfg.clone());
            let mut reasoning_watchdog = RepetitionWatchdog::new(WatchdogConfig::for_reasoning());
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
                    if reasoning_chars > max_reasoning_chars {
                        abort_reason = Some(format!(
                            "reasoning block exceeded {max_reasoning_chars} chars safety ceiling"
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

                if let WatchdogVerdict::RepetitionDetected { reason, .. } =
                    watchdog.push(&chunk.delta)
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
                if is_retryable_llm_error(&err) && attempt < total_attempts {
                    let delay = policy.backoff_for_attempt(attempt);
                    tracing::warn!(
                        attempt,
                        total_attempts,
                        delay_ms = delay.as_millis() as u64,
                        error = %err,
                        "stream_with_watchdog transient failure; retrying"
                    );
                    sleep_cancellable(delay, &external_cancel).await?;
                    continue;
                }
                if policy.max_retries > 0 && is_retryable_llm_error(&err) {
                    tracing::error!(
                        attempt,
                        total_attempts,
                        error = %err,
                        "stream_with_watchdog failed after exhausting retries"
                    );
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

        return Ok(WatchedStreamOutput {
            prose,
            reasoning,
            meta,
            repetition_aborted,
            abort_reason,
        });
    }

    Err(CoreError::LlmStream(
        "stream_with_watchdog exhausted retry attempts".to_string(),
    ))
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

    #[tokio::test]
    async fn resolve_effective_context_limit_prefers_api_and_falls_back_cleanly() {
        struct MockCtxProvider {
            reported: Option<u32>,
            fail: bool,
        }

        #[async_trait]
        impl LlmProvider for MockCtxProvider {
            async fn generate_stream(
                &self,
                _req: LlmRequest,
                _tx: mpsc::Sender<StreamChunk>,
                _cancel: CancellationToken,
            ) -> CoreResult<LlmResponseMeta> {
                unreachable!()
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
                if self.fail {
                    return Err(CoreError::LlmStream("server offline".to_string()));
                }
                Ok(vec![ModelInfo {
                    id: "gemma-4-31b".to_string(),
                    owned_by: None,
                    context_length: self.reported,
                    parameter_billions: None,
                    parameter_source: None,
                    state: None,
                    is_loaded: false,
                }])
            }
        }

        let detected = resolve_effective_context_limit(
            &MockCtxProvider {
                reported: Some(32_768),
                fail: false,
            },
            "gemma-4-31b",
            24_576,
            2_500,
        )
        .await;
        assert_eq!(detected.context_limit, 32_768);
        assert_eq!(detected.source, ContextLimitSource::ApiDetected);

        let too_small = resolve_effective_context_limit(
            &MockCtxProvider {
                reported: Some(1_024),
                fail: false,
            },
            "gemma-4-31b",
            24_576,
            2_500,
        )
        .await;
        assert_eq!(too_small.context_limit, 24_576);
        assert_eq!(too_small.source, ContextLimitSource::UserFallback);

        let absent = resolve_effective_context_limit(
            &MockCtxProvider {
                reported: None,
                fail: false,
            },
            "gemma-4-31b",
            16_384,
            2_500,
        )
        .await;
        assert_eq!(absent.context_limit, 16_384);
        assert_eq!(absent.source, ContextLimitSource::UserFallback);

        let failed = resolve_effective_context_limit(
            &MockCtxProvider {
                reported: None,
                fail: true,
            },
            "gemma-4-31b",
            20_000,
            2_500,
        )
        .await;
        assert_eq!(failed.context_limit, 20_000);
        assert_eq!(failed.source, ContextLimitSource::UserFallback);
    }

    #[test]
    fn resolves_param_size_by_priority_api_then_model_id() {
        // 1st priority: API string overrides model ID
        let (b1, s1) =
            resolve_param_billions_with_priority(Some("26.2B"), None, "custom-model-31b");
        assert_eq!(b1, Some(26.2));
        assert_eq!(s1, Some(ParameterSizeSource::ApiReported));

        // 1st priority: n_params count
        let (b2, s2) = resolve_param_billions_with_priority(None, Some(31_000_000_000), "local");
        assert_eq!(b2, Some(31.0));
        assert_eq!(s2, Some(ParameterSizeSource::ApiReported));

        // 2nd priority: model ID patterns (*-31b-*, *-26B-*, qwen2.5-72b, MoE 8x7B)
        let (b3, s3) =
            resolve_param_billions_with_priority(None, None, "gemma-4-31b-jang_4m-crack");
        assert_eq!(b3, Some(31.0));
        assert_eq!(s3, Some(ParameterSizeSource::ModelIdParsed));

        let (b4, s4) = resolve_param_billions_with_priority(None, None, "my-model-26B-instruct");
        assert_eq!(b4, Some(26.0));
        assert_eq!(s4, Some(ParameterSizeSource::ModelIdParsed));

        let (b5, _) = resolve_param_billions_with_priority(None, None, "mixtral-8x7b-v0.1.gguf");
        assert_eq!(b5, Some(56.0));

        // Non-parameter tokens like 4m or hex must not match
        let (b6, s6) = resolve_param_billions_with_priority(None, None, "custom-jang_4m-a31b");
        assert_eq!(b6, None);
        assert_eq!(s6, None);
    }

    #[test]
    fn filter_loaded_models_selects_only_state_loaded_and_errors_when_none_loaded() {
        let mk = |id: &str, state: Option<&str>, is_loaded: bool| ModelInfo {
            id: id.to_string(),
            owned_by: Some("lmstudio".to_string()),
            context_length: Some(32_768),
            parameter_billions: Some(30.0),
            parameter_source: Some(ParameterSizeSource::ModelIdParsed),
            state: state.map(ToString::to_string),
            is_loaded,
        };

        // Mixed states: keeps only state == "loaded" (case-insensitive)
        let mixed = vec![
            mk("unloaded-model", Some("not-loaded"), false),
            mk("loaded-model", Some("Loaded"), true),
            mk("still-loading", Some("loading"), false),
        ];
        let filtered = filter_loaded_models(&mixed).unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].id, "loaded-model");

        // Empty list -> validation error
        match filter_loaded_models(&[]) {
            Err(CoreError::Validation(msg)) => assert!(msg.contains("로딩된 모델이 없습니다")),
            other => panic!("expected empty-models validation error, got {other:?}"),
        }

        // All explicitly not-loaded -> validation error
        let none_loaded = vec![
            mk("model-a", Some("not-loaded"), false),
            mk("model-b", Some("unloaded"), false),
        ];
        match filter_loaded_models(&none_loaded) {
            Err(CoreError::Validation(msg)) => assert!(msg.contains("로딩된 모델이 없습니다")),
            other => panic!("expected unloaded validation error, got {other:?}"),
        }

        // Stateless server (state == None) -> passes through
        let stateless = vec![mk("llama-cpp-model", None, false)];
        let passthrough = filter_loaded_models(&stateless).unwrap();
        assert_eq!(passthrough.len(), 1);
        assert_eq!(passthrough[0].id, "llama-cpp-model");
    }
}
