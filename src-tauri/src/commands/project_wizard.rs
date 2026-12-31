//! The Add project wizard (ADR 0025).

use tauri::State;

use super::blocking;
use crate::error::IpcResult;
use crate::services::project_wizard::{
    self, UnaddedFolder, Wizard, WizardPlan, WizardRequest, WizardStarted,
};
use crate::state::AppState;

fn wizard(state: &AppState) -> IpcResult<Wizard> {
    Ok(Wizard {
        deps: super::setup::deps(state)?,
        apps: state.apps()?,
        certificates: state.certificates()?,
    })
}

/// What setting the project up would do, with Devluma's pick for every choice the user
/// didn't make. Changes nothing.
#[tauri::command]
pub async fn preview_project_setup(
    state: State<'_, AppState>,
    request: WizardRequest,
) -> IpcResult<WizardPlan> {
    let w = wizard(&state)?;
    w.refresh_releases(request.kind).await;
    blocking(move || Ok(w.preview(&request))).await
}

/// Sets the project up in the background. Returns the operation and project ids.
#[tauri::command]
pub async fn start_project_setup(
    state: State<'_, AppState>,
    request: WizardRequest,
) -> IpcResult<WizardStarted> {
    let w = wizard(&state)?;
    blocking(move || w.start(&request)).await
}

/// Folders in `www` that aren't projects yet.
#[tauri::command]
pub async fn list_unadded_folders(state: State<'_, AppState>) -> IpcResult<Vec<UnaddedFolder>> {
    let (db, paths) = (state.db()?, state.paths.clone());
    blocking(move || project_wizard::unadded_folders(&db, &paths)).await
}
