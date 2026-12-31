//! Mail caught by a Mailpit service (`services::mail`).

use tauri::{Manager, State};

use super::blocking;
use crate::error::{ErrorCode, IpcError, IpcResult};
use crate::services::mail::{MailList, MailMessage, Mailpit};
use crate::state::AppState;

async fn mailpit(state: &AppState, service_id: String) -> IpcResult<Mailpit> {
    let db = state.db()?;
    blocking(move || Mailpit::of_service(&db, &service_id)).await
}

/// The newest messages. Read-only.
#[tauri::command]
pub async fn list_mail(state: State<'_, AppState>, service_id: String) -> IpcResult<MailList> {
    mailpit(&state, service_id).await?.list().await
}

#[tauri::command]
pub async fn get_mail(
    state: State<'_, AppState>,
    service_id: String,
    message_id: String,
) -> IpcResult<MailMessage> {
    mailpit(&state, service_id)
        .await?
        .message(&message_id)
        .await
}

/// Deletes the given messages from Mailpit.
#[tauri::command]
pub async fn delete_mail(
    state: State<'_, AppState>,
    service_id: String,
    message_ids: Vec<String>,
) -> IpcResult<()> {
    mailpit(&state, service_id)
        .await?
        .delete(&message_ids)
        .await
}

/// Saves an attachment to the user's Downloads folder and returns its path.
#[tauri::command]
pub async fn save_mail_attachment<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
    service_id: String,
    message_id: String,
    part_id: String,
) -> IpcResult<String> {
    let folder = app.path().download_dir().map_err(|_| {
        IpcError::new(
            ErrorCode::ValidationError,
            "Windows didn't say where your Downloads folder is.",
            true,
        )
    })?;
    mailpit(&state, service_id)
        .await?
        .save_attachment(&message_id, &part_id, &folder)
        .await
        .map(|p| p.display().to_string())
}
