//! Laravel CLI updates (`services::laravel_cli`): whether a newer release exists, and
//! installing it into Devluma's folder.

use tauri::State;

use crate::error::IpcResult;
use crate::services::laravel_cli::{CliRelease, LaravelCliStatus, UpdateStarted};
use crate::state::AppState;

/// The Laravel CLI Devluma's terminals use and the latest release. GitHub is asked only
/// while one is installed, at most every few hours unless `refresh` is set.
#[tauri::command]
pub async fn get_laravel_cli_status(
    state: State<'_, AppState>,
    refresh: bool,
) -> IpcResult<LaravelCliStatus> {
    state.laravel_cli()?.status(refresh).await
}

/// Releases the Laravel CLI can be upgraded or downgraded to (asks GitHub).
#[tauri::command]
pub async fn list_laravel_cli_versions(state: State<'_, AppState>) -> IpcResult<Vec<CliRelease>> {
    state.laravel_cli()?.versions().await
}

/// Installs a Laravel CLI release into `bin` (the latest, or `version`), makes it the
/// default and removes the version it replaces. Runs in the background; returns the
/// operation id.
#[tauri::command]
pub async fn update_laravel_cli(
    state: State<'_, AppState>,
    version: Option<String>,
) -> IpcResult<UpdateStarted> {
    let updater = state.laravel_cli()?;
    updater
        .start(version)
        .map(|(operation_id, _)| UpdateStarted { operation_id })
}
