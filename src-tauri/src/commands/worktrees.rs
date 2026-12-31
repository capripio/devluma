//! Git worktrees with their own site (ADR 0037).

use tauri::State;

use super::blocking;
use super::sites::OperationStarted;
use crate::error::IpcResult;
use crate::services::worktrees::{RemovalPlan, WorktreeOverview, WorktreePlan, WorktreeRequest};
use crate::state::AppState;

#[tauri::command]
pub async fn list_worktrees(
    state: State<'_, AppState>,
    project_id: String,
) -> IpcResult<WorktreeOverview> {
    let service = state.worktrees()?;
    blocking(move || service.overview(&project_id)).await
}

/// What setting a worktree up would do. Changes nothing.
#[tauri::command]
pub async fn preview_worktree(
    state: State<'_, AppState>,
    request: WorktreeRequest,
) -> IpcResult<WorktreePlan> {
    let service = state.worktrees()?;
    blocking(move || service.preview(&request)).await
}

#[tauri::command]
pub async fn setup_worktree(
    state: State<'_, AppState>,
    request: WorktreeRequest,
) -> IpcResult<OperationStarted> {
    let service = state.worktrees()?;
    blocking(move || {
        service
            .start(&request)
            .map(|(operation_id, _)| OperationStarted { operation_id })
    })
    .await
}

#[tauri::command]
pub async fn preview_worktree_removal(
    state: State<'_, AppState>,
    project_id: String,
) -> IpcResult<RemovalPlan> {
    let service = state.worktrees()?;
    blocking(move || service.removal(&project_id)).await
}

/// Deletes the worktree's folder, site and own database. The branch stays.
#[tauri::command]
pub async fn remove_worktree(
    state: State<'_, AppState>,
    project_id: String,
    discard_changes: bool,
) -> IpcResult<OperationStarted> {
    let (db, service, tunnels) = (state.db()?, state.worktrees()?, state.tunnels()?);
    blocking(move || {
        let (operation_id, _) = service.remove(&project_id, discard_changes)?;
        for site in db.read(crate::persistence::sites::list)? {
            if site.project_id == project_id {
                let _ = tunnels.stop(&site.id);
            }
        }
        Ok(OperationStarted { operation_id })
    })
    .await
}
