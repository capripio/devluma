//! FrankenPHP (ADR 0019): downloaded with a verified build attestation
//! (`services::frankenphp_download`) or the user's own frankenphp.exe (`services::frankenphp`).

use tauri::State;

use super::blocking;
use crate::error::IpcResult;
use crate::services::frankenphp::{self, FrankenphpStatus};
use crate::state::AppState;

/// Which frankenphp.exe is used, its FrankenPHP and PHP versions, the services using it and
/// any frankenphp.exe found in common places.
#[tauri::command]
pub async fn get_frankenphp_status(state: State<'_, AppState>) -> IpcResult<FrankenphpStatus> {
    let db = state.db()?;
    blocking(move || frankenphp::status(&db)).await
}

/// Checks and records the user's frankenphp.exe (never downloaded or modified by Devluma).
#[tauri::command]
pub async fn set_frankenphp_path(
    state: State<'_, AppState>,
    path: String,
) -> IpcResult<FrankenphpStatus> {
    let db = state.db()?;
    blocking(move || frankenphp::set_path(&db, &path)).await
}

#[tauri::command]
pub async fn remove_frankenphp(state: State<'_, AppState>) -> IpcResult<FrankenphpStatus> {
    let db = state.db()?;
    blocking(move || frankenphp::remove(&db)).await
}

/// Downloads the latest FrankenPHP release into `bin`, accepted only when its GitHub build
/// attestation verifies. Runs in the background; returns the operation id.
#[tauri::command]
pub async fn download_frankenphp(
    state: State<'_, AppState>,
) -> IpcResult<crate::services::frankenphp_download::DownloadStarted> {
    let d = state.frankenphp_download()?;
    d.start().map(
        |(operation_id, _)| crate::services::frankenphp_download::DownloadStarted { operation_id },
    )
}
