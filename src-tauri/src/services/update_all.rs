//! "Install all updates" (ADR 0038): every installed version the catalog has a replacement
//! for, one after another through `services::versions`, stopping at the first failure.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use serde::Serialize;

use super::install::InstallContext;
use super::journal::Journal;
use super::tasks::Tasks;
use super::versions::{self, ChangeRequest, VersionService};
use crate::domain::catalog::{Architecture, Catalog, version_row_id};
use crate::domain::operation::OperationStatus;
use crate::error::{ErrorCode, IpcError};
use crate::persistence::installations::{self, InstallStatus};
use crate::persistence::operations::{self as ops, NewOperation};
use crate::persistence::{Database, DbResult};

pub const OPERATION_TYPE: &str = "install_updates";
const TASK: &str = "install_updates";

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Update {
    pub installation_id: String,
    pub package_id: String,
    pub package_name: String,
    pub from: String,
    pub to: String,
    pub architecture: Architecture,
    /// Why it can't be installed automatically. "Install all" skips these.
    pub blocked: Option<String>,
}

/// Installed versions with a replacement in this catalog. Reads only what's on this computer.
pub fn available(db: &Database, catalog: &Catalog) -> Result<Vec<Update>, IpcError> {
    let mut out = Vec::new();
    for i in db.read(installations::list)? {
        if i.status != InstallStatus::Installed {
            continue;
        }
        let Some(pkg) = catalog.package(&i.package_id) else {
            continue;
        };
        let Some((from, to, architecture)) = pkg
            .versions
            .iter()
            .find(|v| {
                version_row_id(&i.package_id, &v.version, v.architecture) == i.package_version_id
            })
            .and_then(|v| Some((v.version.clone(), v.superseded_by.clone()?, v.architecture)))
        else {
            continue;
        };
        let plan = versions::preview(db, catalog, &i.id)?;
        let Some(option) = plan
            .options
            .iter()
            .find(|o| o.version == to && o.architecture == architecture)
        else {
            continue; // not for this computer
        };
        out.push(Update {
            blocked: versions::blocked_by_data(&plan, option),
            installation_id: i.id,
            package_id: i.package_id,
            package_name: plan.package_name,
            from,
            to,
            architecture,
        });
    }
    out.sort_by(|a, b| (&a.package_name, &a.from).cmp(&(&b.package_name, &b.from)));
    Ok(out)
}

/// Starts installing every update that isn't blocked; returns its operation. Cancelling
/// takes effect between two updates.
pub fn start(
    versions: Arc<VersionService>,
    tasks: Arc<Tasks>,
    ctx: InstallContext,
) -> Result<(String, tauri::async_runtime::JoinHandle<()>), IpcError> {
    let updates: Vec<Update> = available(&ctx.db, &ctx.catalog)?
        .into_iter()
        .filter(|u| u.blocked.is_none())
        .collect();
    let refuse = |m: &str| Err(IpcError::new(ErrorCode::ValidationError, m, false));
    if updates.is_empty() {
        return refuse("There are no updates to install.");
    }
    if tasks.busy(TASK) {
        return refuse("Updates are already being installed.");
    }
    let op = Journal::new(&ctx.db, ctx.sink.as_ref())
        .start(&NewOperation {
            operation_type: OPERATION_TYPE,
            target_type: None,
            target_id: None,
        })?
        .id;
    let Some(cancel) = tasks.register(&op, TASK) else {
        let _ = Journal::new(&ctx.db, ctx.sink.as_ref()).cancel(&op);
        return refuse("Updates are already being installed.");
    };
    let id = op.clone();
    let handle = tauri::async_runtime::spawn(async move {
        let total = updates.len();
        let journal = Journal::new(&ctx.db, ctx.sink.as_ref());
        let _ = journal.running(&op);
        for (n, u) in updates.iter().enumerate() {
            if cancel.load(Ordering::SeqCst) {
                let _ = journal.cancel(&op);
                tasks.finish(&op);
                return;
            }
            let label = format!("{} {} to {}", u.package_name, u.from, u.to);
            let _ = journal.progress(
                &op,
                &format!("Updating {label}"),
                Some(n as i64),
                Some(total as i64),
            );
            if let Err(why) = one(&versions, &ctx, u).await {
                let _ = journal.fail(
                    &op,
                    ErrorCode::Internal,
                    &format!(
                        "Installed {n} of {total} updates, then {label} failed. {why} The remaining updates weren't started."
                    ),
                );
                tasks.finish(&op);
                return;
            }
        }
        let _ = journal.succeed(&op);
        tasks.finish(&op);
    });
    Ok((id, handle))
}

async fn one(
    versions: &Arc<VersionService>,
    ctx: &InstallContext,
    u: &Update,
) -> Result<(), String> {
    let (started, handle) = versions
        .start(
            ctx.clone(),
            ChangeRequest {
                installation_id: u.installation_id.clone(),
                version: u.to.clone(),
                architecture: u.architecture,
                remove_old: true,
            },
        )
        .map_err(|e| e.message)?;
    let _ = handle.await;
    let done: DbResult<_> = ctx.db.read(|c| ops::get(c, &started.operation_id));
    match done {
        Ok(o) if o.status == OperationStatus::Succeeded => Ok(()),
        Ok(o) => Err(o
            .safe_error_message
            .unwrap_or_else(|| "It didn't finish.".into())),
        Err(e) => Err(IpcError::from(e).message),
    }
}
