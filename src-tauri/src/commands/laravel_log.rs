//! A Laravel project's own log (`services::laravel_log`).

use std::path::Path;

use tauri::State;

use super::blocking;
use crate::error::IpcResult;
use crate::persistence::projects;
use crate::services::laravel_log::{self, LaravelLog};
use crate::state::AppState;

/// The newest log file's entries. Read-only.
#[tauri::command]
pub async fn get_laravel_log(
    state: State<'_, AppState>,
    project_id: String,
) -> IpcResult<LaravelLog> {
    let db = state.db()?;
    blocking(move || {
        let root = db.read(|c| projects::get(c, &project_id))?.root_path;
        laravel_log::read(Path::new(&root))
    })
    .await
}

/// Empties one of the project's log files.
#[tauri::command]
pub async fn clear_laravel_log(
    state: State<'_, AppState>,
    project_id: String,
    file: String,
) -> IpcResult<()> {
    let db = state.db()?;
    blocking(move || {
        let root = db.read(|c| projects::get(c, &project_id))?.root_path;
        laravel_log::clear(Path::new(&root), &file)
    })
    .await
}
