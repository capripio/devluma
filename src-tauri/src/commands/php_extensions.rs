//! PHP extensions the official builds don't include (`services::php_extensions`, ADR 0031).

use tauri::State;

use super::blocking;
use crate::error::IpcResult;
use crate::services::debugging::PhpDebugging;
use crate::services::laravel_cli::UpdateStarted;
use crate::services::php_extensions::{PhpExtensionView, ProjectRequirements};
use crate::state::AppState;

/// What Devluma offers for a PHP version, and what's installed. Read-only.
#[tauri::command]
pub async fn list_php_extensions(
    state: State<'_, AppState>,
    installation_id: String,
) -> IpcResult<Vec<PhpExtensionView>> {
    let s = state.php_extensions()?;
    blocking(move || s.list(&installation_id)).await
}

/// Downloads, checks and turns on an extension. Runs in the background.
#[tauri::command]
pub async fn install_php_extension(
    state: State<'_, AppState>,
    installation_id: String,
    extension: String,
) -> IpcResult<UpdateStarted> {
    let s = state.php_extensions()?;
    blocking(move || s.install(&installation_id, &extension))
        .await
        .map(|(operation_id, _)| UpdateStarted { operation_id })
}

/// Turns an extension off and deletes the files Devluma added for it. Runs in the background.
#[tauri::command]
pub async fn remove_php_extension(
    state: State<'_, AppState>,
    installation_id: String,
    extension: String,
) -> IpcResult<UpdateStarted> {
    let s = state.php_extensions()?;
    blocking(move || s.remove(&installation_id, &extension))
        .await
        .map(|(operation_id, _)| UpdateStarted { operation_id })
}

/// Whether requests that ask for Xdebug are debugged with a PHP version. Read-only.
#[tauri::command]
pub async fn get_php_debugging(
    state: State<'_, AppState>,
    installation_id: String,
) -> IpcResult<PhpDebugging> {
    let s = state.debugging()?;
    blocking(move || s.status(&installation_id)).await
}

/// Turns Xdebug on or off for requests that ask for it. Runs in the background.
#[tauri::command]
pub async fn set_php_debugging(
    state: State<'_, AppState>,
    installation_id: String,
    enabled: bool,
) -> IpcResult<UpdateStarted> {
    let s = state.debugging()?;
    blocking(move || s.set(&installation_id, enabled))
        .await
        .map(|(operation_id, _)| UpdateStarted { operation_id })
}

/// The PHP extensions a project needs and whether its PHP has them. Read-only.
#[tauri::command]
pub async fn get_project_extensions(
    state: State<'_, AppState>,
    project_id: String,
) -> IpcResult<ProjectRequirements> {
    let s = state.php_extensions()?;
    blocking(move || s.requirements(&project_id)).await
}

/// Turns on an extension that comes with a PHP version. Runs in the background.
#[tauri::command]
pub async fn enable_php_extension(
    state: State<'_, AppState>,
    installation_id: String,
    extension: String,
) -> IpcResult<UpdateStarted> {
    let s = state.php_extensions()?;
    blocking(move || s.turn_on(&installation_id, &extension))
        .await
        .map(|(operation_id, _)| UpdateStarted { operation_id })
}
