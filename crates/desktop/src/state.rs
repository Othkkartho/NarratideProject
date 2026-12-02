//! Shared Tauri application state for event broadcasting and cancellation.

use std::sync::Mutex;

use narratide_core::events::EventBus;
use tokio_util::sync::CancellationToken;

/// Managed Tauri state shared across IPC command invocations.
pub struct AppState {
    pub events: EventBus,
    active_cancel: Mutex<Option<CancellationToken>>,
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

impl AppState {
    /// Creates a fresh `AppState` with a default `EventBus`.
    pub fn new() -> Self {
        Self {
            events: EventBus::default(),
            active_cancel: Mutex::new(None),
        }
    }

    /// Starts an exclusive long-running operation, returning an RAII guard and cancellation token.
    pub fn begin_operation(&self) -> Result<(OperationGuard<'_>, CancellationToken), String> {
        let mut guard = self
            .active_cancel
            .lock()
            .map_err(|_| "internal state lock poisoned".to_string())?;
        if guard.is_some() {
            return Err("이미 실행 중인 작업이 있습니다. 중단 후 다시 시도하세요.".to_string());
        }
        let token = CancellationToken::new();
        *guard = Some(token.clone());
        Ok((OperationGuard { state: self }, token))
    }

    /// Cancels the currently running operation if any.
    pub fn cancel_active(&self) -> bool {
        if let Ok(guard) = self.active_cancel.lock() {
            if let Some(token) = guard.as_ref() {
                token.cancel();
                return true;
            }
        }
        false
    }

    fn clear_active(&self) {
        if let Ok(mut guard) = self.active_cancel.lock() {
            *guard = None;
        }
    }
}

/// Ensures the active operation slot is cleared when the command returns or errors.
pub struct OperationGuard<'a> {
    state: &'a AppState,
}

impl Drop for OperationGuard<'_> {
    fn drop(&mut self) {
        self.state.clear_active();
    }
}
