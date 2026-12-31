//! Dumps, queries and other events of PHP projects (`services::capture`, ADR 0033).

use tauri::State;

use super::blocking;
use crate::error::IpcResult;
use crate::services::capture::CaptureStatus;
use crate::services::laravel_cli::UpdateStarted;
use crate::state::AppState;

/// Whether capture is on, and the entries newer than `after`. Read-only.
#[tauri::command]
pub async fn get_capture(state: State<'_, AppState>, after: u64) -> IpcResult<CaptureStatus> {
    Ok(state.capture()?.status(after))
}

/// Turns capture on or off. Runs in the background.
#[tauri::command]
pub async fn set_capture(state: State<'_, AppState>, enabled: bool) -> IpcResult<UpdateStarted> {
    let s = state.capture()?;
    blocking(move || s.set(enabled))
        .await
        .map(|(operation_id, _)| UpdateStarted { operation_id })
}

/// Forgets every captured entry.
#[tauri::command]
pub async fn clear_capture(state: State<'_, AppState>) -> IpcResult<()> {
    state.capture()?.clear();
    Ok(())
}
