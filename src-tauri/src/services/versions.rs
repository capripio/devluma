//! Changing versions (ADR 0023): moves everything that uses one installed version of a
//! package to another one — upgrade or downgrade — and then removes the old one if asked.
//!
//! One `change_version` operation:
//!
//! 1. install the target if it isn't installed (normal install path, its own operation);
//! 2. check that the target's executables run;
//! 3. carry over the settings kept in the package folder (php.ini, pnpm/Yarn, tool settings);
//! 4. move the default and project pins, then web server and mail services, then apply the
//!    affected sites again (backup → validate → reload);
//! 5. remove the old version, once nothing uses it.
//!
//! A failure in 2–4 puts back what was moved and keeps the old version. Database services
//! move only within a version line that reads the same data folder (ADR 0038).
//!
//! Tools (Composer, the Laravel CLI, Cmder, …) have one installed version at a time, so for
//! them step 5 always runs, for every other version.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

use super::composer::version_key;
use super::install::{
    ExecutableProbe, InstallContext, InstallManager, InstallRequest, missing_prerequisite,
};
use super::journal::Journal;
use super::sites::SiteService;
use super::supervisor::behavior::{Failure, failure};
use super::uninstall::{self, UninstallPlan, is_on_demand};
use super::{node_tools, php, php_extensions, runtime};
use crate::domain::adapter::AdapterId;
use crate::domain::catalog::{Architecture, Catalog, IntegrityPolicy, version_row_id};
use crate::domain::operation::OperationStatus;
use crate::error::{ErrorCode, IpcError};
use crate::persistence::installations::{self, InstallStatus, Installation};
use crate::persistence::operations::{self as ops, EventLevel, NewOperation};
use crate::persistence::{Database, DbResult, projects, service_settings, services, sites};
use crate::state::DataPaths;

pub const OPERATION_TYPE: &str = "change_version";

/// A version the package can be switched to.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionOption {
    pub version: String,
    pub architecture: Architecture,
    pub installed: bool,
    /// Newer than the version being changed (an upgrade).
    pub newer: bool,
    /// Database services can move too: this version reads their data folder.
    pub keeps_data: bool,
    /// Preselected in the UI.
    pub recommended: bool,
    pub size_bytes: u64,
}

/// What uses a version, what would move with a change, and where it can go.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionPlan {
    #[serde(flatten)]
    pub uninstall: UninstallPlan,
    pub package_name: String,
    /// Only one version is kept, so a change always removes this one.
    pub single_version: bool,
    /// Web server and mail services that move to the new version (restarted if running).
    pub movable_services: Vec<String>,
    /// Services with a data folder: they move only to a version that reads it
    /// (`VersionOption::keeps_data`) and block any other change.
    pub database_services: Vec<String>,
    /// Running database tools and PHP backends that are stopped before this version is removed.
    pub stops: Vec<String>,
    /// What isn't carried over.
    pub notes: Vec<String>,
    pub options: Vec<VersionOption>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeRequest {
    pub installation_id: String,
    pub version: String,
    pub architecture: Architecture,
    /// Remove the current version afterwards. Tools always do.
    pub remove_old: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeStarted {
    pub operation_id: String,
}

/// The services and sites part of a change (a test double in unit tests).
pub trait Mover: Send + Sync {
    fn stop(&self, op: &str, service_id: &str) -> Result<(), Failure>;
    fn start(&self, op: &str, service_id: &str) -> Result<(), Failure>;
    /// Writes the service's config for its current version and has that version check it.
    fn validate(&self, service_id: &str) -> Result<(), Failure>;
    fn reapply_site(&self, op: &str, site_id: &str) -> Result<(), Failure>;
}

pub struct LiveMover(pub Arc<SiteService>);

impl Mover for LiveMover {
    fn stop(&self, op: &str, id: &str) -> Result<(), Failure> {
        self.0.supervisor().stop_within(op, id)
    }
    fn start(&self, op: &str, id: &str) -> Result<(), Failure> {
        self.0.supervisor().start_within(op, id)
    }
    fn validate(&self, id: &str) -> Result<(), Failure> {
        self.0.supervisor().validate_config(id)
    }
    fn reapply_site(&self, op: &str, id: &str) -> Result<(), Failure> {
        self.0.reapply(op, id)
    }
}

fn invalid(m: impl Into<String>) -> IpcError {
    IpcError::new(ErrorCode::ValidationError, m, false)
}

fn fail(e: impl Into<IpcError>) -> Failure {
    let e = e.into();
    failure(e.code, e.message)
}

fn version_of(i: &Installation) -> &str {
    i.package_version_id.split('@').nth(1).unwrap_or_default()
}

fn moves_with_version(service_type: &str) -> bool {
    matches!(service_type, "web_server" | "mail" | "node_app" | "reverb")
}

/// Services whose data folder belongs to a version line (ADR 0038).
fn keeps_data_folder(service_type: &str) -> bool {
    matches!(service_type, "database" | "search")
}

/// Why this version can't be changed to `option`, if services' data stands in the way.
pub(crate) fn blocked_by_data(plan: &VersionPlan, option: &VersionOption) -> Option<String> {
    (!plan.database_services.is_empty() && !option.keeps_data).then(|| {
        format!(
            "{} {} can't read the data of {}. Install it next to {}, then switch the service on its page: each version keeps its own data.",
            plan.package_name,
            option.version,
            plan.database_services.join(", "),
            plan.uninstall.version
        )
    })
}

/// Running on-demand services that use this version: its own (PHP backends, a database
/// tool), and database tools served by this PHP.
fn on_demand_users(c: &rusqlite::Connection, id: &str) -> DbResult<Vec<services::ServiceInstance>> {
    let mut out = Vec::new();
    for s in services::list(c)? {
        if !is_on_demand(&s.service_type) || !s.observed_state.is_live() {
            continue;
        }
        let php =
            service_settings::get(c, &s.id)?.remove(super::supervisor::web_tools::SETTING_PHP);
        if s.package_installation_id == id
            || (s.service_type == "db_tool" && php.as_deref() == Some(id))
        {
            out.push(s);
        }
    }
    Ok(out)
}

pub fn preview(
    db: &Database,
    catalog: &Catalog,
    installation_id: &str,
) -> Result<VersionPlan, IpcError> {
    let plan = uninstall::preview(db, installation_id)?;
    let (all, svcs, stops) = db.read(|c| {
        Ok((
            installations::list(c)?,
            services::list(c)?,
            on_demand_users(c, installation_id)?,
        ))
    })?;
    let named = |pick: &dyn Fn(&str) -> bool| -> Vec<String> {
        svcs.iter()
            .filter(|s| s.package_installation_id == installation_id && pick(&s.service_type))
            .map(|s| s.instance_name.clone())
            .collect()
    };
    let pkg = catalog.package(&plan.package_id);
    let options = pkg.map_or_else(Vec::new, |p| {
        let current = version_key(&plan.version);
        let mut superseded_by = None;
        let mut options: Vec<VersionOption> = p
            .versions
            .iter()
            .filter_map(|v| {
                if v.version == plan.version {
                    superseded_by.clone_from(&v.superseded_by);
                    return None;
                }
                let key = version_row_id(&plan.package_id, &v.version, v.architecture);
                let installed = all
                    .iter()
                    .any(|i| i.package_version_id == key && i.status == InstallStatus::Installed);
                let installable = v.superseded_by.is_none()
                    && v.architecture.runs_on_host()
                    && v.integrity.policy != IntegrityPolicy::Sha256AndSignature
                    && missing_prerequisite(p.adapter).is_none();
                (installed || installable).then(|| VersionOption {
                    version: v.version.clone(),
                    architecture: v.architecture,
                    installed,
                    newer: version_key(&v.version) > current,
                    keeps_data: p.adapter.data_series(&v.version)
                        == p.adapter.data_series(&plan.version),
                    recommended: false,
                    size_bytes: v.source.size_bytes,
                })
            })
            .collect();
        options.sort_by_key(|o| std::cmp::Reverse(version_key(&o.version)));
        // The replacement of an outdated version, else the newest one already here.
        let pick = options
            .iter()
            .position(|o| Some(&o.version) == superseded_by.as_ref())
            .or_else(|| options.iter().position(|o| o.installed))
            .or(if options.is_empty() { None } else { Some(0) });
        if let Some(o) = pick.and_then(|i| options.get_mut(i)) {
            o.recommended = true;
        }
        options
    });
    let notes = match pkg.map(|p| p.adapter) {
        Some(AdapterId::Node) => vec![
            "Global npm packages belong to one Node.js version; install them again if you need them.".into(),
        ],
        Some(AdapterId::Python) => vec![
            "Packages installed with pip outside a .venv belong to one Python version, and a .venv made with this one has to be created again.".into(),
        ],
        _ => Vec::new(),
    };
    Ok(VersionPlan {
        package_name: pkg.map_or_else(
            || plan.package_id.clone(),
            |p| p.manifest.display_name.clone(),
        ),
        single_version: pkg.is_some_and(|p| p.manifest.category.single_version()),
        movable_services: named(&moves_with_version),
        database_services: named(&|t| !moves_with_version(t) && !is_on_demand(t)),
        stops: stops.into_iter().map(|s| s.instance_name).collect(),
        notes,
        options,
        uninstall: plan,
    })
}

/// Removes every other installed version of a one-version-only package. Their project pins
/// move to `keep`, which must already be the default.
pub(crate) fn retire_others(
    db: &Database,
    paths: &DataPaths,
    package_id: &str,
    keep: &str,
) -> Result<(), IpcError> {
    let others: Vec<Installation> = db
        .read(installations::list)?
        .into_iter()
        .filter(|i| {
            i.package_id == package_id
                && i.id != keep
                && matches!(i.status, InstallStatus::Installed | InstallStatus::Broken)
        })
        .collect();
    let mut problems = Vec::new();
    for old in &others {
        db.write(|c| move_pins(c, &old.id, keep).map(|_| ()))?;
        if let Err(e) = uninstall::remove_unused(db, &paths.packages, &paths.staging, &old.id) {
            problems.push(format!("{}: {}", version_of(old), e.message));
        }
    }
    if problems.is_empty() {
        return Ok(());
    }
    Err(IpcError::new(
        ErrorCode::Internal,
        format!(
            "The new version is in use, but the old one couldn't be removed ({}). Uninstall it from this page later.",
            problems.join(" ")
        ),
        true,
    ))
}

/// Pins `to` in every project that pins `from`; returns those projects.
fn move_pins(c: &rusqlite::Connection, from: &str, to: &str) -> DbResult<Vec<String>> {
    let mut moved = Vec::new();
    for p in projects::list(c)? {
        if projects::list_pins(c, &p.id)?
            .iter()
            .any(|pin| pin.package_installation_id == from)
        {
            projects::pin_runtime(c, &p.id, to)?;
            moved.push(p.id);
        }
    }
    Ok(moved)
}

/// What a switch has changed so far, so it can be put back.
#[derive(Default)]
struct Undo {
    default_moved: bool,
    previous_default: Option<String>,
    /// (project, package) pins that pointed at the old version.
    pins: Vec<String>,
    /// Pins added for projects whose site would have had no PHP.
    added_pins: Vec<String>,
    /// (service, was running).
    services: Vec<(String, bool)>,
    sites: Vec<String>,
    /// Files put into the target's folder.
    files: Vec<PathBuf>,
    /// Files replaced in the target's folder, with what they held.
    replaced: Vec<(PathBuf, Vec<u8>)>,
}

pub struct VersionService {
    installs: Arc<InstallManager>,
    mover: Arc<dyn Mover>,
    /// One change at a time.
    busy: AtomicBool,
}

impl VersionService {
    pub fn new(installs: Arc<InstallManager>, mover: Arc<dyn Mover>) -> Arc<Self> {
        Arc::new(Self {
            installs,
            mover,
            busy: AtomicBool::new(false),
        })
    }

    /// Starts the background change; returns its operation.
    pub fn start(
        self: &Arc<Self>,
        ctx: InstallContext,
        req: ChangeRequest,
    ) -> Result<(ChangeStarted, tauri::async_runtime::JoinHandle<()>), IpcError> {
        let plan = preview(&ctx.db, &ctx.catalog, &req.installation_id)?;
        let Some(option) = plan
            .options
            .iter()
            .find(|o| o.version == req.version && o.architecture == req.architecture)
        else {
            return Err(invalid(format!(
                "{} {} can't be switched to {}.",
                plan.package_name, plan.uninstall.version, req.version
            )));
        };
        if let Some(why) = blocked_by_data(&plan, option) {
            return Err(invalid(why));
        }
        if self.busy.swap(true, Ordering::SeqCst) {
            return Err(IpcError::new(
                ErrorCode::ValidationError,
                "Another version change is still running. Try again when it's done.",
                true,
            ));
        }
        let journal = Journal::new(&ctx.db, ctx.sink.as_ref());
        let op = match journal.start(&NewOperation {
            operation_type: OPERATION_TYPE,
            target_type: Some("package_installation"),
            target_id: Some(&req.installation_id),
        }) {
            Ok(op) => op,
            Err(e) => {
                self.busy.store(false, Ordering::SeqCst);
                return Err(e.into());
            }
        };
        let (me, op_id) = (Arc::clone(self), op.id.clone());
        let handle = tauri::async_runtime::spawn(async move {
            let result = me.run(&ctx, &op_id, &req, plan.single_version).await;
            let journal = Journal::new(&ctx.db, ctx.sink.as_ref());
            let _ = match result {
                Ok(()) => journal.succeed(&op_id).map(|_| ()),
                Err(f) => journal.fail(&op_id, f.code, &f.message).map(|_| ()),
            };
            me.busy.store(false, Ordering::SeqCst);
        });
        Ok((
            ChangeStarted {
                operation_id: op.id,
            },
            handle,
        ))
    }

    async fn run(
        self: &Arc<Self>,
        ctx: &InstallContext,
        op: &str,
        req: &ChangeRequest,
        single: bool,
    ) -> Result<(), Failure> {
        let journal = Journal::new(&ctx.db, ctx.sink.as_ref());
        let _ = journal.running(op);
        let from = ctx
            .db
            .read(|c| installations::get(c, &req.installation_id))
            .map_err(fail)?;
        let key = version_row_id(&from.package_id, &req.version, req.architecture);
        let find_target = || -> Result<Option<Installation>, Failure> {
            Ok(ctx
                .db
                .read(installations::list)
                .map_err(fail)?
                .into_iter()
                .find(|i| i.package_version_id == key && i.status == InstallStatus::Installed))
        };
        let mut fresh = false;
        let to = match find_target()? {
            Some(i) => i,
            None => {
                let _ = journal.progress(op, &format!("Installing {}", req.version), None, None);
                let (started, handle) = self
                    .installs
                    .start_replacing(
                        ctx.clone(),
                        InstallRequest {
                            package_id: from.package_id.clone(),
                            version: req.version.clone(),
                            architecture: req.architecture,
                        },
                    )
                    .map_err(fail)?;
                let _ = handle.await;
                let done = ctx
                    .db
                    .read(|c| ops::get(c, &started.operation_id))
                    .map_err(fail)?;
                if done.status != OperationStatus::Succeeded {
                    return Err(failure(
                        ErrorCode::NetworkError,
                        format!(
                            "{} couldn't be installed, so nothing was changed. {}",
                            req.version,
                            done.safe_error_message
                                .unwrap_or_else(|| "The installation was cancelled.".into())
                        ),
                    ));
                }
                fresh = true;
                find_target()?.ok_or_else(|| {
                    failure(ErrorCode::Internal, "The installed version wasn't found.")
                })?
            }
        };

        let (me, ctx, op) = (Arc::clone(self), ctx.clone(), op.to_owned());
        let remove = single || req.remove_old;
        tauri::async_runtime::spawn_blocking(move || {
            me.switch(&ctx, &op, &from, &to, single).inspect_err(|_| {
                // A tool's failed change doesn't leave two versions behind.
                if single && fresh {
                    let _ = uninstall::remove_unused(
                        &ctx.db,
                        &ctx.paths.packages,
                        &ctx.paths.staging,
                        &to.id,
                    );
                }
            })?;
            if remove {
                me.remove_old(&ctx, &op, &from, &to, single)?;
            }
            Ok(())
        })
        .await
        .map_err(|_| failure(ErrorCode::Internal, "The change stopped unexpectedly."))?
    }

    fn switch(
        &self,
        ctx: &InstallContext,
        op: &str,
        from: &Installation,
        to: &Installation,
        single: bool,
    ) -> Result<(), Failure> {
        let journal = Journal::new(&ctx.db, ctx.sink.as_ref());
        let _ = journal.progress(op, "Verifying executables", None, None);
        let target = runtime::Selection {
            installation_id: to.id.clone(),
            version: version_of(to).to_owned(),
            install_path: to.install_path.clone(),
            source: runtime::SelectionSource::GlobalDefault,
        };
        runtime::verify_installation(&ctx.db, &ctx.catalog, &ctx.probe, &from.package_id, &target)
            .map_err(|m| failure(ErrorCode::IntegrityError, m))?;

        let mut undo = Undo::default();
        let result = self.move_everything(ctx, op, from, to, single, &mut undo);
        if let Err(f) = result {
            let _ = journal.progress(op, "Putting everything back", None, None);
            let problems = self.put_back(ctx, op, from, &undo);
            let end = if problems.is_empty() {
                format!("Everything still uses {}.", version_of(from))
            } else {
                format!("Not everything could be put back: {}", problems.join(" "))
            };
            return Err(failure(f.code, format!("{} {end}", f.message)));
        }
        let _ = journal.event(
            op,
            EventLevel::Info,
            &format!("Switched from {} to {}", version_of(from), version_of(to)),
            &serde_json::json!({ "projects": undo.pins.len(), "sites": undo.sites.len(),
                "services": undo.services.len() }),
        );
        Ok(())
    }

    fn move_everything(
        &self,
        ctx: &InstallContext,
        op: &str,
        from: &Installation,
        to: &Installation,
        single: bool,
        undo: &mut Undo,
    ) -> Result<(), Failure> {
        let journal = Journal::new(&ctx.db, ctx.sink.as_ref());
        let warn = |m: &str| {
            let _ = journal.event(op, EventLevel::Warn, m, &serde_json::json!({}));
        };

        let _ = journal.progress(op, "Carrying over settings", None, None);
        let adapter = ctx.catalog.package(&from.package_id).map(|p| p.adapter);
        carry_settings(ctx, adapter, from, to, undo, &warn);

        // Default and pins, in one transaction.
        let _ = journal.progress(op, "Switching projects", None, None);
        let (svcs, all_sites) = ctx
            .db
            .read(|c| Ok((services::list(c)?, sites::list(c)?)))
            .map_err(fail)?;
        let php_sites: Vec<&sites::Site> = all_sites
            .iter()
            .filter(|s| s.php_installation_id.as_deref() == Some(from.id.as_str()))
            .collect();
        let is_php = adapter == Some(AdapterId::Php);
        let (default_moved, previous_default, pins, added) = ctx
            .db
            .write(|c| {
                // The default may have changed since the request; read it here.
                let was_default = installations::get(c, &from.id)?.is_global_default;
                let default_moved = was_default || single;
                let previous = if default_moved {
                    installations::set_global_default(c, &to.id)?
                } else {
                    None
                };
                let pins = move_pins(c, &from.id, &to.id)?;
                // A site keeps PHP even if its project has neither a pin nor a default, or a
                // version file that still resolves to the version going away.
                let mut added = Vec::new();
                for s in php_sites.iter().filter(|_| is_php) {
                    if runtime::effective(c, Some(&s.project_id), &from.package_id)?
                        .is_none_or(|now| now.installation_id == from.id)
                    {
                        projects::pin_runtime(c, &s.project_id, &to.id)?;
                        added.push(s.project_id.clone());
                    }
                }
                ops::set_recovery_data(
                    c,
                    op,
                    &serde_json::json!({ "from": from.id, "to": to.id,
                        "previousDefault": previous, "projects": pins }),
                )?;
                Ok((default_moved, previous, pins, added))
            })
            .map_err(fail)?;
        undo.default_moved = default_moved;
        undo.previous_default = previous_default;
        undo.pins = pins;
        undo.added_pins = added;

        // Web server and mail services, and databases (`start` made sure the target reads
        // their data): stop, point at the new version, check its config.
        let moving: Vec<&services::ServiceInstance> = svcs
            .iter()
            .filter(|s| {
                s.package_installation_id == from.id
                    && (moves_with_version(&s.service_type) || keeps_data_folder(&s.service_type))
            })
            .collect();
        for s in &moving {
            let _ = journal.progress(op, &format!("Switching {}", s.instance_name), None, None);
            let named = |f: Failure| failure(f.code, format!("{}: {}", s.instance_name, f.message));
            let running = s.observed_state.is_live();
            undo.services.push((s.id.clone(), running));
            if running {
                self.mover.stop(op, &s.id).map_err(named)?;
            }
            ctx.db
                .write(|c| services::set_installation(c, &s.id, &to.id))
                .map_err(fail)?;
            self.mover.validate(&s.id).map_err(named)?;
        }

        // Sites on this PHP version, and sites served by a moved web server.
        for s in all_sites.iter().filter(|s| {
            s.php_installation_id.as_deref() == Some(from.id.as_str())
                || moving.iter().any(|m| m.id == s.web_server_service_id)
        }) {
            let _ = journal.progress(op, &format!("Applying {}", s.domain), None, None);
            undo.sites.push(s.id.clone());
            self.mover
                .reapply_site(op, &s.id)
                .map_err(|f| failure(f.code, format!("{}: {}", s.domain, f.message)))?;
        }

        for (id, _) in undo.services.iter().filter(|(_, running)| *running) {
            self.mover.start(op, id)?;
        }
        Ok(())
    }

    /// Undoes a failed switch, newest step first. Returns what couldn't be put back.
    fn put_back(
        &self,
        ctx: &InstallContext,
        op: &str,
        from: &Installation,
        undo: &Undo,
    ) -> Vec<String> {
        let mut problems = Vec::new();
        for (id, running) in &undo.services {
            // The new version may be running by now.
            if *running && let Err(f) = self.mover.stop(op, id) {
                problems.push(f.message);
            }
        }
        let restored = ctx.db.write(|c| {
            for (id, _) in &undo.services {
                services::set_installation(c, id, &from.id)?;
            }
            for p in &undo.pins {
                projects::pin_runtime(c, p, &from.id)?;
            }
            for p in &undo.added_pins {
                projects::unpin_runtime(c, p, &from.package_id)?;
            }
            if undo.default_moved {
                match &undo.previous_default {
                    Some(id) => {
                        installations::set_global_default(c, id)?;
                    }
                    None => installations::clear_global_default(c, &from.package_id)?,
                }
            }
            Ok(())
        });
        if let Err(e) = restored {
            problems.push(IpcError::from(e).message);
        }
        for (id, _) in &undo.services {
            if let Err(f) = self.mover.validate(id) {
                problems.push(f.message);
            }
        }
        // A site without any PHP selection keeps its restored config file; nothing to apply.
        for id in &undo.sites {
            if let Err(f) = self.restore_site(ctx, op, from, id, undo) {
                problems.push(f.message);
            }
        }
        for (id, running) in &undo.services {
            if *running && let Err(f) = self.mover.start(op, id) {
                problems.push(f.message);
            }
        }
        for f in &undo.files {
            let _ = std::fs::remove_file(f);
        }
        for (f, bytes) in &undo.replaced {
            if let Err(e) = std::fs::write(f, bytes) {
                problems.push(format!("{} couldn't be put back: {e}", f.display()));
            }
        }
        problems
    }

    /// Applies a site again on the old version. A project that had no selection is pinned to
    /// it just for that, since that's what the site was applied with.
    fn restore_site(
        &self,
        ctx: &InstallContext,
        op: &str,
        from: &Installation,
        site_id: &str,
        undo: &Undo,
    ) -> Result<(), Failure> {
        let site = ctx.db.read(|c| sites::get(c, site_id)).map_err(fail)?;
        let temporary = undo.added_pins.contains(&site.project_id);
        if temporary {
            ctx.db
                .write(|c| projects::pin_runtime(c, &site.project_id, &from.id).map(|_| ()))
                .map_err(fail)?;
        }
        let result = self.mover.reapply_site(op, site_id);
        if temporary {
            ctx.db
                .write(|c| {
                    projects::unpin_runtime(c, &site.project_id, &from.package_id).map(|_| ())
                })
                .map_err(fail)?;
        }
        result
    }

    fn remove_old(
        &self,
        ctx: &InstallContext,
        op: &str,
        from: &Installation,
        to: &Installation,
        single: bool,
    ) -> Result<(), Failure> {
        let journal = Journal::new(&ctx.db, ctx.sink.as_ref());
        let _ = journal.progress(op, &format!("Removing {}", version_of(from)), None, None);
        let kept = |m: String| {
            failure(
                ErrorCode::Internal,
                format!(
                    "Everything uses {} now, but {} couldn't be removed: {m}",
                    version_of(to),
                    version_of(from)
                ),
            )
        };
        for s in ctx
            .db
            .read(|c| on_demand_users(c, &from.id))
            .map_err(fail)?
        {
            self.mover.stop(op, &s.id).map_err(|f| kept(f.message))?;
        }
        back_up_ini(&ctx.paths, from)
            .map_err(|e| kept(format!("its php.ini couldn't be backed up ({e}).")))?;
        if single {
            return retire_others(&ctx.db, &ctx.paths, &from.package_id, &to.id).map_err(fail);
        }
        uninstall::remove_unused(&ctx.db, &ctx.paths.packages, &ctx.paths.staging, &from.id)
            .map_err(|e| kept(e.message))
    }
}

/// `backups\php-ini\php-<version>-<time>.ini`: removing a version deletes its php.ini.
fn back_up_ini(paths: &DataPaths, from: &Installation) -> std::io::Result<()> {
    let ini = Path::new(&from.install_path).join(php::INI_FILE);
    if from.package_id != "php" || !ini.is_file() {
        return Ok(());
    }
    let dir = paths.backups.join("php-ini");
    std::fs::create_dir_all(&dir)?;
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%S%3fZ");
    std::fs::copy(
        ini,
        dir.join(format!("php-{}-{stamp}.ini", version_of(from))),
    )
    .map(|_| ())
}

/// Settings that live in the package folder. Never replaces a file the target already has,
/// except the php.ini its install created and nobody changed;
/// something that can't be carried over is reported, not fatal.
fn carry_settings(
    ctx: &InstallContext,
    adapter: Option<AdapterId>,
    from: &Installation,
    to: &Installation,
    undo: &mut Undo,
    warn: &dyn Fn(&str),
) {
    let created = &mut undo.files;
    let (old, new) = (Path::new(&from.install_path), Path::new(&to.install_path));
    match adapter {
        Some(AdapterId::Php) => {
            // Extensions from the pack first: php.ini may turn them on.
            let (files, missing) = php_extensions::carry(
                ctx.probe.as_ref(),
                &php_extensions::Source::default(),
                (old, version_of(from)),
                (new, version_of(to)),
                &ctx.paths.staging.join(format!("extensions-{}", to.id)),
            );
            created.extend(files);
            for (name, why) in &missing {
                warn(&format!(
                    "The {name} extension isn't available on PHP {}: {why}",
                    version_of(to)
                ));
            }
            let without: Vec<&str> = missing.iter().map(|(name, _)| name.as_str()).collect();
            let before = std::fs::read(new.join(php::INI_FILE)).ok();
            match carry_ini(ctx.probe.as_ref(), old, new, &without) {
                Ok(Some(f)) => match before {
                    Some(bytes) => undo.replaced.push((f, bytes)),
                    None => created.push(f),
                },
                Ok(None) => {}
                Err(m) => warn(&format!(
                    "Your php.ini settings weren't copied to PHP {}: {m} Check php.ini on that version's Details page.",
                    version_of(to)
                )),
            }
        }
        Some(AdapterId::Node) => {
            let wanted = node_tools::status_of(&from.id, old).enabled;
            let present = node_tools::status_of(&to.id, new).enabled;
            if !wanted.is_empty()
                && present.is_empty()
                && let Err(e) = node_tools::apply(&ctx.paths, new, &wanted)
            {
                warn(&format!("pnpm/Yarn weren't turned on: {}", e.message));
            }
        }
        // Portable tools keep the user's settings next to the program.
        Some(AdapterId::Heidisql) => {
            copy_missing(old, new, &["portable_settings.txt".into()], created, warn);
        }
        Some(AdapterId::Cmder) => {
            let (old, new) = (old.join("config"), new.join("config"));
            let names: Vec<String> = std::fs::read_dir(&old)
                .into_iter()
                .flatten()
                .flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            copy_missing(&old, &new, &names, created, warn);
        }
        _ => {}
    }
}

fn copy_missing(
    old: &Path,
    new: &Path,
    names: &[String],
    created: &mut Vec<PathBuf>,
    warn: &dyn Fn(&str),
) {
    for name in names {
        let (src, dst) = (old.join(name), new.join(name));
        if !src.is_file() || dst.exists() {
            continue;
        }
        let copied = std::fs::create_dir_all(new).and_then(|()| std::fs::copy(&src, &dst));
        match copied {
            Ok(_) => created.push(dst),
            Err(e) => warn(&format!("{name} wasn't copied: {e}")),
        }
    }
}

/// Copies php.ini to another PHP version: paths into the old folder point at the new one,
/// extensions it doesn't have (`without`) are turned off,
/// and that PHP has to accept it before it's put in place. Only a php.ini nobody changed is
/// replaced, and an unchanged one isn't copied: the new version's own template fits better.
fn carry_ini(
    probe: &dyn ExecutableProbe,
    old: &Path,
    new: &Path,
    without: &[&str],
) -> Result<Option<PathBuf>, String> {
    let (src, dst) = (old.join(php::INI_FILE), new.join(php::INI_FILE));
    if !src.is_file()
        || php::is_untouched_default(old)
        || (dst.exists() && !php::is_untouched_default(new))
    {
        return Ok(None);
    }
    let bytes = std::fs::read(&src).map_err(|e| e.to_string())?;
    let text = String::from_utf8(bytes).map_err(|_| "it isn't UTF-8 text.".to_owned())?;
    let (old_s, new_s) = (old.display().to_string(), new.display().to_string());
    let mut text = text
        .replace(&old_s, &new_s)
        .replace(&old_s.replace('\\', "/"), &new_s.replace('\\', "/"));
    for name in without {
        text = crate::domain::config_file::set_php_extension(&text, name, false);
    }
    let tmp = new.join("php.ini.devluma-new");
    std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
    let result = match php::ini_problems(probe, new, &tmp) {
        Ok(p) if p.is_empty() => std::fs::rename(&tmp, &dst).map_err(|e| e.to_string()),
        Ok(p) => Err(p.join(" ")),
        Err(e) => Err(e),
    };
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result.map(|()| Some(dst))
}

#[cfg(test)]
mod tests;
