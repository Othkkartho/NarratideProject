//! Asynchronous pipeline event stream shared across CLI, Desktop, and Web UIs.

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

/// Real-time lifecycle, streaming, and diagnostic events emitted by `crates/core`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PipelineEvent {
    StageStarted {
        project_id: i64,
        stage: String,
        message: String,
    },
    StreamToken {
        chapter_number: Option<u32>,
        beat_order: Option<u32>,
        delta: String,
        is_reasoning: bool,
    },
    RepetitionWarning {
        chapter_number: u32,
        beat_order: u32,
        reason: String,
        retry_attempt: u32,
    },
    ContinuationTriggered {
        chapter_number: u32,
        beat_order: u32,
        reason: String,
    },
    BeatCompleted {
        chapter_number: u32,
        beat_order: u32,
        char_count: usize,
        target_chars: usize,
    },
    ChapterMerged {
        chapter_number: u32,
        total_chars: usize,
        file_path: String,
    },
    OverlapAuditResult {
        check_mode: String,
        chapter_range: String,
        passed: bool,
        findings_count: usize,
    },
    ProofreadPatchEvaluated {
        chapter_number: u32,
        applied_count: usize,
        rejected_count: usize,
        retention_ratio: f32,
    },
    StageCompleted {
        project_id: i64,
        stage: String,
    },
    StageSkipped {
        project_id: i64,
        stage: String,
        reason: String,
    },
    Error {
        stage: String,
        recoverable: bool,
        message: String,
    },
}

/// Broadcast channel wrapper for distributing `PipelineEvent`s to subscribers.
#[derive(Debug, Clone)]
pub struct EventBus {
    sender: broadcast::Sender<PipelineEvent>,
}

impl EventBus {
    /// Creates a new `EventBus` with the specified ring-buffer capacity.
    pub fn new(capacity: usize) -> Self {
        let (sender, _) = broadcast::channel(capacity.max(16));
        Self { sender }
    }

    /// Emits an event to all active subscribers. Returns the number of receivers notified.
    pub fn emit(&self, event: PipelineEvent) -> usize {
        if let PipelineEvent::Error {
            stage,
            recoverable,
            message,
        } = &event
        {
            crate::logging::log_error(
                &format!("pipeline:{stage}"),
                &format!("recoverable={recoverable} {message}"),
            );
        }
        self.sender.send(event).unwrap_or(0)
    }

    /// Subscribes to future pipeline events.
    pub fn subscribe(&self) -> broadcast::Receiver<PipelineEvent> {
        self.sender.subscribe()
    }
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new(512)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn event_bus_delivers_and_serializes_tagged_events() {
        let bus = EventBus::new(32);
        let mut rx = bus.subscribe();

        let event = PipelineEvent::StreamToken {
            chapter_number: Some(1),
            beat_order: Some(2),
            delta: "바람이 불었다.".to_string(),
            is_reasoning: false,
        };

        assert_eq!(bus.emit(event.clone()), 1);
        let received = rx.recv().await.expect("should receive emitted event");
        assert_eq!(received, event);

        let json = serde_json::to_string(&received).expect("should serialize");
        assert!(json.contains(r#""type":"stream_token""#));
        assert!(json.contains(r#""is_reasoning":false"#));
    }
}
