//! Project restore points (ADR 0022).

use tauri::State;

use super::blocking;
use super::sites::OperationStarted;
use crate::error::{IpcError, IpcResult};
use crate::services::project_backups::{
    CreateRestorePoint, DatabaseOption, RestorePointView, RestorePreview,
};
use crate::services::supervisor::behavior::Failure;
use crate::state::AppState;

fn ipc(f: Failure) -> IpcError {
    IpcError::new(f.code, f.message, true)
}

#[tauri::command]
pub async fn list_restore_points(
    state: State<'_, AppState>,
    project_id: String,
) -> IpcResult<Vec<RestorePointView>> {
    let s = state.project_backups()?;
    blocking(move || s.list(&project_id).map_err(ipc)).await
}

/// Database servers whose databases can go into a restore point (the project's first).
#[tauri::command]
pub async fn list_restore_point_databases(
    state: State<'_, AppState>,
    project_id: String,
) -> IpcResult<Vec<DatabaseOption>> {
    let s = state.project_backups()?;
    blocking(move || s.database_options(&project_id).map_err(ipc)).await
}

/// Makes a restore point in the background; returns the operation id.
#[tauri::command]
pub async fn create_restore_point(
    state: State<'_, AppState>,
    request: CreateRestorePoint,
) -> IpcResult<OperationStarted> {
    let s = state.project_backups()?;
    blocking(move || {
        s.create(request)
            .map(|(operation_id, _)| OperationStarted { operation_id })
    })
    .await
}

/// What restoring would do. Changes nothing.
#[tauri::command]
pub async fn preview_restore_point(
    state: State<'_, AppState>,
    restore_point_id: String,
) -> IpcResult<RestorePreview> {
    let s = state.project_backups()?;
    blocking(move || s.preview_restore(&restore_point_id).map_err(ipc)).await
}

/// Restores in the background; refused unless `confirm` is set.
#[tauri::command]
pub async fn restore_restore_point(
    state: State<'_, AppState>,
    restore_point_id: String,
    confirm: bool,
) -> IpcResult<OperationStarted> {
    let s = state.project_backups()?;
    blocking(move || {
        s.restore(&restore_point_id, confirm)
            .map(|(operation_id, _)| OperationStarted { operation_id })
    })
    .await
}

#[tauri::command]
pub async fn delete_restore_point(
    state: State<'_, AppState>,
    restore_point_id: String,
) -> IpcResult<()> {
    let s = state.project_backups()?;
    blocking(move || s.delete(&restore_point_id).map_err(ipc)).await
}
