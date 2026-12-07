//! Configurable retry policy and wrapper provider for transient AI/LLM errors.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::error::{CoreError, CoreResult};
use crate::llm::{
    DetectedModelSpec, LlmProvider, LlmRequest, LlmResponseMeta, ModelInfo, ProviderHealth,
    StreamChunk,
};

/// Exponential backoff retry policy applied to transient LLM API/stream errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetryPolicy {
    pub max_retries: u32,
    pub initial_backoff_ms: u64,
    pub max_backoff_ms: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 3,
            initial_backoff_ms: 1_500,
            max_backoff_ms: 15_000,
        }
    }
}

impl RetryPolicy {
    /// Disables automatic retries.
    pub fn none() -> Self {
        Self {
            max_retries: 0,
            initial_backoff_ms: 0,
            max_backoff_ms: 0,
        }
    }

    /// Creates a policy with `max_retries` and `initial_backoff_ms`, capping backoff at 15s.
    pub fn new(max_retries: u32, initial_backoff_ms: u64) -> Self {
        let base = initial_backoff_ms.clamp(50, 60_000);
        Self {
            max_retries,
            initial_backoff_ms: base,
            max_backoff_ms: (base * 8).max(15_000),
        }
    }

    /// Computes exponential backoff duration for 1-based retry index `retry_attempt`.
    pub fn backoff_for_attempt(&self, retry_attempt: u32) -> Duration {
        if self.initial_backoff_ms == 0 {
            return Duration::from_millis(0);
        }
        let exp = retry_attempt.saturating_sub(1).min(6);
        let scaled = self.initial_backoff_ms.saturating_mul(1_u64 << exp);
        Duration::from_millis(scaled.min(self.max_backoff_ms.max(self.initial_backoff_ms)))
    }
}

/// Returns `true` when `err` represents a transient transport, stream, or HTTP 429/5xx failure.
pub fn is_retryable_llm_error(err: &CoreError) -> bool {
    match err {
        CoreError::Http(_) | CoreError::LlmStream(_) => true,
        CoreError::LlmApi { status, .. } => {
            matches!(status, 408 | 409 | 425 | 429 | 500..=599)
        }
        CoreError::Cancelled(_) => false,
        _ => false,
    }
}

/// Sleeps for `delay` unless `cancel` triggers first.
pub async fn sleep_cancellable(delay: Duration, cancel: &CancellationToken) -> CoreResult<()> {
    if delay.is_zero() {
        return if cancel.is_cancelled() {
            Err(CoreError::Cancelled(
                "LLM retry cancelled during backoff".to_string(),
            ))
        } else {
            Ok(())
        };
    }

    tokio::select! {
        _ = cancel.cancelled() => Err(CoreError::Cancelled(
            "LLM retry cancelled during backoff".to_string(),
        )),
        _ = tokio::time::sleep(delay) => Ok(()),
    }
}

/// `LlmProvider` decorator that retries transient AI errors according to [`RetryPolicy`].
pub struct RetryingProvider {
    inner: Arc<dyn LlmProvider>,
    policy: RetryPolicy,
}

impl RetryingProvider {
    /// Wraps `inner` with `policy`.
    pub fn new(inner: Arc<dyn LlmProvider>, policy: RetryPolicy) -> Self {
        Self { inner, policy }
    }
}

#[async_trait]
impl LlmProvider for RetryingProvider {
    async fn generate_stream(
        &self,
        req: LlmRequest,
        tx: mpsc::Sender<StreamChunk>,
        cancel: CancellationToken,
    ) -> CoreResult<LlmResponseMeta> {
        let total_attempts = 1 + self.policy.max_retries;
        let mut last_err: Option<CoreError> = None;

        for attempt in 1..=total_attempts {
            if cancel.is_cancelled() {
                return Err(CoreError::Cancelled(
                    "LLM stream cancelled before attempt".to_string(),
                ));
            }

            let sent_any = Arc::new(AtomicBool::new(false));
            let sent_flag = Arc::clone(&sent_any);
            let (inner_tx, mut inner_rx) = mpsc::channel::<StreamChunk>(64);
            let outer_tx = tx.clone();

            let forward_handle = tokio::spawn(async move {
                while let Some(chunk) = inner_rx.recv().await {
                    sent_flag.store(true, Ordering::SeqCst);
                    if outer_tx.send(chunk).await.is_err() {
                        break;
                    }
                }
            });

            let res = self
                .inner
                .generate_stream(req.clone(), inner_tx, cancel.clone())
                .await;
            let _ = forward_handle.await;

            match res {
                Ok(meta) => return Ok(meta),
                Err(err) => {
                    let already_streamed = sent_any.load(Ordering::SeqCst);
                    if already_streamed
                        || !is_retryable_llm_error(&err)
                        || attempt >= total_attempts
                        || cancel.is_cancelled()
                    {
                        if !already_streamed
                            && attempt >= total_attempts
                            && self.policy.max_retries > 0
                        {
                            tracing::error!(
                                attempt,
                                total_attempts,
                                error = %err,
                                "LLM stream failed after exhausting retries"
                            );
                        }
                        return Err(err);
                    }

                    let delay = self.policy.backoff_for_attempt(attempt);
                    tracing::warn!(
                        attempt,
                        total_attempts,
                        delay_ms = delay.as_millis() as u64,
                        error = %err,
                        "transient LLM stream failure before first token; retrying"
                    );
                    last_err = Some(err);
                    sleep_cancellable(delay, &cancel).await?;
                }
            }
        }

        Err(last_err.unwrap_or_else(|| CoreError::LlmStream("retry loop exhausted".to_string())))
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
        let total_attempts = 1 + self.policy.max_retries;
        let mut last_err: Option<CoreError> = None;

        for attempt in 1..=total_attempts {
            if cancel.is_cancelled() {
                return Err(CoreError::Cancelled(
                    "LLM structured request cancelled".to_string(),
                ));
            }

            match self
                .inner
                .generate_json_raw_cancellable(
                    req.clone(),
                    schema_name,
                    json_schema.clone(),
                    cancel.clone(),
                )
                .await
            {
                Ok(res) => return Ok(res),
                Err(err) => {
                    if !is_retryable_llm_error(&err)
                        || attempt >= total_attempts
                        || cancel.is_cancelled()
                    {
                        if self.policy.max_retries > 0 && is_retryable_llm_error(&err) {
                            tracing::error!(
                                schema_name,
                                attempt,
                                total_attempts,
                                error = %err,
                                "LLM structured call failed after exhausting retries"
                            );
                        }
                        return Err(err);
                    }

                    let delay = self.policy.backoff_for_attempt(attempt);
                    tracing::warn!(
                        schema_name,
                        attempt,
                        total_attempts,
                        delay_ms = delay.as_millis() as u64,
                        error = %err,
                        "transient LLM structured error; retrying"
                    );
                    last_err = Some(err);
                    sleep_cancellable(delay, &cancel).await?;
                }
            }
        }

        Err(last_err.unwrap_or_else(|| CoreError::LlmStream("retry loop exhausted".to_string())))
    }

    async fn health_check(&self) -> CoreResult<ProviderHealth> {
        self.inner.health_check().await
    }

    async fn list_models(&self) -> CoreResult<Vec<ModelInfo>> {
        self.inner.list_models().await
    }

    async fn list_loaded_models(&self) -> CoreResult<Vec<ModelInfo>> {
        self.inner.list_loaded_models().await
    }

    fn retry_policy(&self) -> RetryPolicy {
        self.policy
    }

    async fn resolve_model_context_length(&self, model: &str) -> CoreResult<Option<u32>> {
        self.inner.resolve_model_context_length(model).await
    }

    async fn resolve_model_spec(
        &self,
        model: &str,
        user_ctx_fallback: u32,
        min_required_ctx: u32,
    ) -> CoreResult<DetectedModelSpec> {
        self.inner
            .resolve_model_spec(model, user_ctx_fallback, min_required_ctx)
            .await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;
    use crate::config::{LlmProviderKind, SamplingPreset};
    use crate::llm::watchdog::WatchdogConfig;
    use crate::llm::{stream_with_watchdog, ChatMessage};

    struct FlakyMockProvider {
        json_attempts: AtomicUsize,
        stream_attempts: AtomicUsize,
        fail_with_status: u16,
        mid_stream_fail_once: bool,
    }

    #[async_trait]
    impl LlmProvider for FlakyMockProvider {
        async fn generate_stream(
            &self,
            req: LlmRequest,
            tx: mpsc::Sender<StreamChunk>,
            _cancel: CancellationToken,
        ) -> CoreResult<LlmResponseMeta> {
            let attempt = self.stream_attempts.fetch_add(1, Ordering::SeqCst) + 1;
            if attempt == 1 && self.mid_stream_fail_once {
                let _ = tx
                    .send(StreamChunk {
                        delta: "끊기기 전 부분 텍스트".to_string(),
                        is_reasoning: false,
                    })
                    .await;
                return Err(CoreError::LlmStream("unexpected EOF".to_string()));
            }
            let _ = tx
                .send(StreamChunk {
                    delta: "완전한 응답 본문입니다.".to_string(),
                    is_reasoning: false,
                })
                .await;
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
            req: LlmRequest,
            _schema_name: &str,
            _json_schema: serde_json::Value,
        ) -> CoreResult<(String, LlmResponseMeta)> {
            let attempt = self.json_attempts.fetch_add(1, Ordering::SeqCst) + 1;
            if attempt <= 2 {
                return Err(CoreError::LlmApi {
                    status: self.fail_with_status,
                    body: "temporary overload".to_string(),
                });
            }
            Ok((
                r#"{"ok":true}"#.to_string(),
                LlmResponseMeta {
                    model: req.model,
                    finish_reason: "stop".to_string(),
                    usage: None,
                    elapsed_ms: 10,
                    reasoning_text: String::new(),
                },
            ))
        }

        async fn health_check(&self) -> CoreResult<ProviderHealth> {
            Ok(ProviderHealth {
                ok: true,
                provider: LlmProviderKind::OpenAiCompat,
                base_url: "http://mock".to_string(),
                available_models: vec!["mock".to_string()],
                models: vec![],
                detail: "ok".to_string(),
            })
        }

        async fn list_models(&self) -> CoreResult<Vec<ModelInfo>> {
            Ok(vec![])
        }
    }

    fn sample_req() -> LlmRequest {
        LlmRequest {
            model: "mock".to_string(),
            messages: vec![ChatMessage::user("테스트")],
            sampling: SamplingPreset::extraction(128),
            num_ctx: None,
            stop: vec![],
        }
    }

    #[tokio::test]
    async fn retries_transient_503_and_succeeds_on_third_attempt() {
        let inner = Arc::new(FlakyMockProvider {
            json_attempts: AtomicUsize::new(0),
            stream_attempts: AtomicUsize::new(0),
            fail_with_status: 503,
            mid_stream_fail_once: false,
        });
        let provider = RetryingProvider::new(inner.clone(), RetryPolicy::new(3, 1));

        let (raw, _) = provider
            .generate_json_raw(sample_req(), "Test", serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(raw, r#"{"ok":true}"#);
        assert_eq!(inner.json_attempts.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn does_not_retry_non_retryable_400() {
        let inner = Arc::new(FlakyMockProvider {
            json_attempts: AtomicUsize::new(0),
            stream_attempts: AtomicUsize::new(0),
            fail_with_status: 400,
            mid_stream_fail_once: false,
        });
        let provider = RetryingProvider::new(inner.clone(), RetryPolicy::new(3, 1));

        let err = provider
            .generate_json_raw(sample_req(), "Test", serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(matches!(err, CoreError::LlmApi { status: 400, .. }));
        assert_eq!(inner.json_attempts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn mid_stream_failure_recovers_cleanly_in_stream_with_watchdog() {
        let inner = Arc::new(FlakyMockProvider {
            json_attempts: AtomicUsize::new(0),
            stream_attempts: AtomicUsize::new(0),
            fail_with_status: 503,
            mid_stream_fail_once: true,
        });
        let provider = RetryingProvider::new(inner.clone(), RetryPolicy::new(2, 1));

        let out = stream_with_watchdog(
            &provider,
            sample_req(),
            WatchdogConfig::default(),
            CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();

        assert_eq!(out.prose, "완전한 응답 본문입니다.");
        assert_eq!(inner.stream_attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn cancellation_aborts_retry_backoff_immediately() {
        let inner = Arc::new(FlakyMockProvider {
            json_attempts: AtomicUsize::new(0),
            stream_attempts: AtomicUsize::new(0),
            fail_with_status: 503,
            mid_stream_fail_once: false,
        });
        let provider = RetryingProvider::new(inner, RetryPolicy::new(5, 5_000));
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            cancel_clone.cancel();
        });

        let err = provider
            .generate_json_raw_cancellable(sample_req(), "Test", serde_json::json!({}), cancel)
            .await
            .unwrap_err();
        assert!(matches!(err, CoreError::Cancelled(_)));
    }
}
