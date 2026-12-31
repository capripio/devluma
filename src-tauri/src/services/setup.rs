//! First-run setup (app_flow.md §2, ADR 0014): what the wizard shows, and the one background
//! operation that installs the chosen tools, makes runtimes the defaults and creates services.
//!
//! Every step goes through the normal paths (`InstallManager`, `runtime::apply`,
//! `Supervisor::create`) so it is verified and journaled the same way as when done by hand.
//! Steps are independent: one failure is reported and the rest continue; anything can be
//! retried later from the regular pages. Nothing here needs administrator rights.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::install::{InstallContext, InstallManager, InstallRequest};
use super::journal::{Journal, ProgressSink};
use super::runtime::{self, Scope, SwitchRequest};
use super::storage::{self, StorageChoice};
use super::supervisor::{CreateServiceRequest, Supervisor};
use crate::domain::adapter::{AdapterId, ServiceRole};
use crate::domain::catalog::{Architecture, Catalog};
use crate::domain::operation::OperationStatus;
use crate::error::{ErrorCode, IpcError};
use crate::persistence::installations::{self, InstallStatus, Installation};
use crate::persistence::operations::{self as ops, EventLevel, NewOperation};
use crate::persistence::{Database, services, settings};
use crate::platform::ports;

const COMPLETED: &str = "onboarding.completed";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupStatus {
    pub completed: bool,
    pub storage: StorageChoice,
    /// The folder can be changed from the wizard (release builds).
    pub can_change_storage: bool,
    pub free_bytes: Option<u64>,
    /// The Visual C++ runtime PHP and Apache need, if it's missing.
    pub missing_prerequisite: Option<String>,
    pub catalog_version: String,
    pub catalog_problems: usize,
    pub installed_packages: usize,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupItem {
    pub package_id: String,
    pub version: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupPlan {
    pub items: Vec<SetupItem>,
    /// pnpm / Yarn to turn on for the Node.js installed by this plan (ADR 0020).
    #[serde(default)]
    pub node_package_managers: Vec<super::node_tools::PackageManager>,
    /// Trust Devluma's local CA for this Windows account, so HTTPS sites open without a
    /// warning. Only ever the user's own choice; Windows asks to confirm.
    #[serde(default)]
    pub trust_certificate: bool,
}

pub fn status(
    db: &Database,
    catalog: &Catalog,
    storage: &StorageChoice,
    debug_build: bool,
) -> Result<SetupStatus, IpcError> {
    let (completed, installed) = db.read(|c| {
        Ok((
            settings::get::<bool>(c, COMPLETED)?.unwrap_or(false),
            installations::list(c)?
                .iter()
                .filter(|i| i.status == InstallStatus::Installed)
                .count(),
        ))
    })?;
    Ok(SetupStatus {
        completed,
        storage: storage.clone(),
        can_change_storage: !debug_build && storage.exe_dir_writable,
        free_bytes: crate::platform::disk::available_bytes(&storage.root).ok(),
        missing_prerequisite: crate::services::install::missing_prerequisite(AdapterId::Php)
            .map(str::to_owned),
        catalog_version: catalog.catalog_version.clone(),
        catalog_problems: catalog.issues.len(),
        installed_packages: installed,
    })
}

pub fn complete(db: &Database) -> Result<(), IpcError> {
    Ok(db.write(|c| settings::set(c, COMPLETED, &true))?)
}

/// Shows the wizard again on the next load (Settings → Run setup again).
pub fn reopen(db: &Database) -> Result<(), IpcError> {
    Ok(db.write(|c| settings::set(c, COMPLETED, &false))?)
}

/// Chooses the storage folder for the next start. `None` = next to devluma.exe (portable).
/// Existing data is not moved; the wizard says so.
pub fn choose_storage(
    storage: &StorageChoice,
    debug_build: bool,
    folder: Option<&str>,
) -> Result<bool, IpcError> {
    let invalid = |m: &str| IpcError::new(ErrorCode::ValidationError, m, false);
    if debug_build {
        return Err(invalid(
            "Development builds use the DEVLUMA_ROOT environment variable instead.",
        ));
    }
    let exe = storage
        .exe_dir
        .clone()
        .ok_or_else(|| invalid("Devluma's own folder is unknown."))?;
    if !storage.exe_dir_writable {
        return Err(invalid(
            "Devluma's folder can't be written to, so the choice can't be saved there.",
        ));
    }
    let target = match folder.map(str::trim).filter(|f| !f.is_empty()) {
        None => None,
        Some(f) => {
            let p = std::path::PathBuf::from(f);
            if !p.is_absolute() {
                return Err(invalid("Enter the full path of a folder."));
            }
            std::fs::create_dir_all(&p)
                .map_err(|e| invalid(&format!("Could not create that folder: {e}")))?;
            if !storage::is_writable(&p) {
                return Err(invalid("Devluma can't write to that folder."));
            }
            Some(p)
        }
    };
    let changes = target.as_deref() != Some(storage.root.as_path())
        && !(target.is_none() && storage.mode == storage::StorageMode::Portable);
    storage::write_pointer(&exe, target.as_deref()).map_err(|e| {
        IpcError::new(
            ErrorCode::Internal,
            format!("Could not save the choice: {e}"),
            true,
        )
    })?;
    Ok(changes)
}

/// First free port from `start`, not assigned to a service and not in use.
pub(crate) fn free_port(db: &Database, start: u16) -> Option<u16> {
    let taken: Vec<i64> = db
        .read(services::list)
        .ok()?
        .iter()
        .flat_map(|s| [s.port, s.admin_port])
        .flatten()
        .collect();
    (start..start.saturating_add(200))
        .find(|p| !taken.contains(&i64::from(*p)) && ports::is_free(*p))
}

/// Service name and ports (from Settings → default ports) for a service adapter.
pub(crate) fn defaults(
    db: &Database,
    adapter: AdapterId,
) -> Option<(&'static str, u16, Option<u16>)> {
    let name = match adapter {
        AdapterId::Nginx => "web",
        AdapterId::Apache => "apache",
        AdapterId::Caddy => "caddy",
        AdapterId::Mariadb => "db",
        AdapterId::Mysql => "mysql",
        AdapterId::Postgresql => "pg",
        AdapterId::Mongodb => "mongo",
        AdapterId::Mailpit => "mail",
        AdapterId::Meilisearch => "search",
        _ => return None,
    };
    let ports = db
        .read(super::preferences::load)
        .map(|p| p.default_ports)
        .unwrap_or_default();
    let (port, admin) = ports.for_adapter(adapter)?;
    Some((name, port, admin))
}

/// The request for a new service of `inst` with its default name and free ports. The name
/// gets a number (`db-2`) when a service has it or its data folder holds files already, so
/// existing data is never touched. `None` for packages that don't run as a service.
pub(crate) fn new_service(
    db: &Database,
    data: &std::path::Path,
    adapter: AdapterId,
    inst: &Installation,
) -> Option<Result<CreateServiceRequest, String>> {
    let (base, port, admin) = defaults(db, adapter)?;
    let names: Vec<String> = db
        .read(services::list)
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.instance_name.to_ascii_lowercase())
        .collect();
    let has_files = |name: &str| {
        std::fs::read_dir(data.join(&inst.package_id).join(name))
            .is_ok_and(|mut d| d.next().is_some())
    };
    let name = std::iter::once(base.to_owned())
        .chain((2..100).map(|n| format!("{base}-{n}")))
        .find(|n| !names.contains(n) && !has_files(n))?;
    let ports = free_port(db, port).zip(match admin {
        Some(a) => free_port(db, a).map(Some),
        None => Some(None),
    });
    Some(match ports {
        Some((port, admin_port)) => Ok(CreateServiceRequest {
            installation_id: inst.id.clone(),
            name,
            port,
            admin_port,
            data_path: None,
            use_existing_data: false,
        }),
        None => Err("no free port found".into()),
    })
}

/// The installed version `item` stands for: that version, or for a tool (one version at a
/// time) whichever is installed.
pub(crate) fn installed(
    db: &Database,
    catalog: &Catalog,
    item: &SetupItem,
) -> Option<Installation> {
    let one_version = catalog
        .package(&item.package_id)
        .is_some_and(|p| p.manifest.category.single_version());
    db.read(installations::list)
        .unwrap_or_default()
        .into_iter()
        .find(|i| {
            i.status == InstallStatus::Installed
                && i.package_id == item.package_id
                && (one_version
                    || i.package_version_id.split('@').nth(1) == Some(item.version.as_str()))
        })
}

/// Makes a runtime or tool the global default when its package has none yet. Blocking.
pub(crate) fn default_if_missing(
    deps: &SetupDeps,
    adapter: AdapterId,
    inst: &Installation,
) -> Result<(), IpcError> {
    // Cmder is a terminal, WordPress an app template and the database tools run on demand:
    // none becomes a "default".
    let is_runtime = matches!(adapter.service_role(), None | Some(ServiceRole::FastCgi))
        && !matches!(
            adapter,
            AdapterId::Cmder
                | AdapterId::Wordpress
                | AdapterId::Phpmyadmin
                | AdapterId::Adminer
                | AdapterId::Heidisql
        );
    if !is_runtime || !runtime::effective_default_missing(&deps.db, &inst.package_id) {
        return Ok(());
    }
    let req = SwitchRequest {
        package_id: inst.package_id.clone(),
        scope: Scope::Global,
        project_id: None,
        installation_id: Some(inst.id.clone()),
    };
    runtime::apply(
        &deps.db,
        &deps.catalog,
        &deps.probe,
        deps.sink.as_ref(),
        &req,
    )
    .map(|_| ())
}

#[derive(Clone)]
pub struct SetupDeps {
    pub db: Arc<Database>,
    pub catalog: Arc<Catalog>,
    pub install_ctx: InstallContext,
    pub installs: Arc<InstallManager>,
    pub supervisor: Arc<Supervisor>,
    pub probe: Arc<dyn super::install::ExecutableProbe>,
    pub sink: Arc<dyn ProgressSink>,
}

/// Starts the setup as one journaled operation; returns its id immediately.
pub fn start(
    deps: SetupDeps,
    certificates: Arc<super::certificates::CertificateService>,
    plan: SetupPlan,
) -> Result<(String, tauri::async_runtime::JoinHandle<()>), IpcError> {
    if plan.items.is_empty() && !plan.trust_certificate {
        return Err(IpcError::new(
            ErrorCode::ValidationError,
            "Choose at least one package.",
            false,
        ));
    }
    for item in &plan.items {
        deps.catalog
            .find_version(&item.package_id, &item.version, Architecture::X64)
            .ok_or_else(|| {
                IpcError::new(
                    ErrorCode::ValidationError,
                    format!("{} {} isn't in the catalog.", item.package_id, item.version),
                    false,
                )
            })?;
    }
    let journal = Journal::new(&deps.db, deps.sink.as_ref());
    let op = journal.start(&NewOperation {
        operation_type: "first_run_setup",
        target_type: None,
        target_id: None,
    })?;
    let op_id = op.id.clone();
    let handle = tauri::async_runtime::spawn(async move {
        let journal = Journal::new(&deps.db, deps.sink.as_ref());
        let _ = journal.running(&op_id);
        let first = i64::from(plan.trust_certificate);
        // The last step starts the services.
        let total = first + plan.items.len() as i64 + 1;
        let mut failures: Vec<String> = Vec::new();
        let mut to_start: Vec<String> = Vec::new();

        // First, while the user is still at the screen: Windows asks for confirmation. The
        // downloads after it need nobody.
        if plan.trust_certificate {
            let _ = journal.progress(
                &op_id,
                "Trusting the local certificate: choose Yes when Windows asks",
                Some(0),
                Some(total),
            );
            let sink = Arc::clone(&deps.sink);
            let r = tauri::async_runtime::spawn_blocking(move || {
                certificates.trust_for_setup(sink.as_ref())
            })
            .await;
            match r {
                Ok(Ok(())) => {}
                Ok(Err(f)) => failures.push(format!("Local certificate: {}", f.message)),
                Err(_) => failures.push("Local certificate: couldn't be trusted".into()),
            }
        }

        for (i, item) in plan.items.iter().enumerate() {
            let at = first + i as i64;
            let pkg = deps.catalog.package(&item.package_id);
            let name = pkg.map_or(item.package_id.clone(), |p| p.manifest.display_name.clone());
            let label = format!("{name} {}", item.version);
            let _ = journal.progress(
                &op_id,
                &format!("Installing {label}"),
                Some(at),
                Some(total),
            );

            // 1. Install (skipped if already installed).
            let already = installed(&deps.db, &deps.catalog, item);
            let installation = match already {
                Some(i) => Some(i),
                None => {
                    let req = InstallRequest {
                        package_id: item.package_id.clone(),
                        version: item.version.clone(),
                        architecture: Architecture::X64,
                    };
                    match deps.installs.start(deps.install_ctx.clone(), req) {
                        Ok((started, h)) => {
                            let _ = h.await;
                            let done = deps.db.read(|c| ops::get(c, &started.operation_id)).ok();
                            match done {
                                Some(o) if o.status == OperationStatus::Succeeded => {
                                    installed(&deps.db, &deps.catalog, item)
                                }
                                Some(o) => {
                                    failures.push(format!(
                                        "{label}: {}",
                                        o.safe_error_message
                                            .unwrap_or_else(|| "install failed".into())
                                    ));
                                    None
                                }
                                None => None,
                            }
                        }
                        Err(e) => {
                            failures.push(format!("{label}: {}", e.message));
                            None
                        }
                    }
                }
            };
            let Some(inst) = installation else { continue };
            let Some(adapter) = pkg.map(|p| p.adapter) else {
                continue;
            };

            // 2. Runtimes become the default if none is set yet.
            let (d2, i2) = (deps.clone(), inst.clone());
            let r =
                tauri::async_runtime::spawn_blocking(move || default_if_missing(&d2, adapter, &i2))
                    .await;
            if !matches!(r, Ok(Ok(()))) {
                failures.push(format!("{label}: couldn't make it the default"));
            }

            // pnpm / Yarn for Node.js, through its Corepack.
            if adapter == AdapterId::Node && !plan.node_package_managers.is_empty() {
                let (paths, dir, pms) = (
                    deps.install_ctx.paths.clone(),
                    std::path::PathBuf::from(&inst.install_path),
                    plan.node_package_managers.clone(),
                );
                let r = tauri::async_runtime::spawn_blocking(move || {
                    super::node_tools::apply(&paths, &dir, &pms)
                })
                .await;
                if !matches!(r, Ok(Ok(()))) {
                    failures.push(format!("{label}: couldn't add pnpm or Yarn"));
                }
            }

            // 3. Services get one instance on a free port, unless one exists already.
            let exists = deps
                .db
                .read(services::list)
                .unwrap_or_default()
                .iter()
                .any(|s| s.package_installation_id == inst.id);
            if !exists {
                let data = &deps.install_ctx.paths.data;
                if let Some(req) = new_service(&deps.db, data, adapter, &inst) {
                    let req = match req {
                        Ok(r) => r,
                        Err(e) => {
                            failures.push(format!("{label}: {e}"));
                            continue;
                        }
                    };
                    let _ = journal.progress(
                        &op_id,
                        &format!("Creating the {name} service on port {}", req.port),
                        Some(at),
                        Some(total),
                    );
                    match deps.supervisor.create(req) {
                        Ok((created, h)) => {
                            let _ = h.await;
                            if let Ok(o) = deps.db.read(|c| ops::get(c, &created))
                                && o.status != OperationStatus::Succeeded
                            {
                                failures.push(format!(
                                    "{label} service: {}",
                                    o.safe_error_message.unwrap_or_default()
                                ));
                            }
                        }
                        Err(e) => failures.push(format!("{label} service: {}", e.message)),
                    }
                }
            }
            // PHP's own services start with the sites that use them.
            if adapter != AdapterId::Php {
                to_start.extend(
                    deps.db
                        .read(services::list)
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|s| s.package_installation_id == inst.id)
                        .map(|s| s.id),
                );
            }
        }

        for id in to_start {
            let Ok(svc) = deps.db.read(|c| services::get(c, &id)) else {
                continue;
            };
            if svc.observed_state.is_live() {
                continue;
            }
            let name = svc.instance_name;
            let _ = journal.progress(
                &op_id,
                &format!("Starting {name}"),
                Some(total - 1),
                Some(total),
            );
            match deps.supervisor.start(&id) {
                Ok((started, h)) => {
                    let _ = h.await;
                    if let Ok(o) = deps.db.read(|c| ops::get(c, &started))
                        && o.status != OperationStatus::Succeeded
                    {
                        failures.push(format!(
                            "Starting {name}: {}",
                            o.safe_error_message.unwrap_or_default()
                        ));
                    }
                }
                Err(e) => failures.push(format!("Starting {name}: {}", e.message)),
            }
        }

        let _ = journal.progress(&op_id, "Done", Some(total), Some(total));
        if failures.is_empty() {
            let _ = journal.succeed(&op_id);
        } else {
            for f in &failures {
                let _ = journal.event(&op_id, EventLevel::Warn, f, &serde_json::json!({}));
            }
            let _ = journal.fail(
                &op_id,
                ErrorCode::Internal,
                &format!("{} step(s) didn't finish: {}. Everything else is set up; retry these from Runtimes & Packages, Services or SSL Certificates.", failures.len(), failures.join("; ")),
            );
        }
    });
    Ok((op.id, handle))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::test_support::db;

    #[test]
    fn storage_choice_is_refused_in_debug_and_for_relative_paths() {
        let dir = tempfile::tempdir().unwrap();
        let choice = storage::resolve_for(Some(dir.path().to_path_buf()), true);
        assert!(
            choose_storage(&choice, true, None).is_err(),
            "debug builds use DEVLUMA_ROOT"
        );
        assert!(choose_storage(&choice, false, Some(r"relative\x")).is_err());
        let other = dir.path().join("elsewhere");
        assert!(
            choose_storage(&choice, false, Some(&other.to_string_lossy())).unwrap(),
            "restart needed"
        );
        assert_eq!(storage::read_pointer(dir.path()), Some(other));
        assert!(
            !choose_storage(&choice, false, None).unwrap(),
            "back to portable: already there"
        );
        assert_eq!(storage::read_pointer(dir.path()), None);
    }

    #[test]
    fn completion_is_remembered() {
        let db = db();
        let choice = storage::resolve_for(None, false);
        let catalog = crate::services::catalog::load();
        assert!(!status(&db, &catalog, &choice, true).unwrap().completed);
        complete(&db).unwrap();
        assert!(status(&db, &catalog, &choice, true).unwrap().completed);
    }

    /// `cargo test live_first_run_setup -- --ignored` (set `DEVLUMA_LIVE_CACHE` to reuse
    /// downloads): certificate trust, Adminer, Nginx and MariaDB in one setup run.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "uses the network and real services"]
    async fn live_first_run_setup() {
        use crate::services::download::DownloadOptions;
        use crate::services::install::ProcessProbe;
        use crate::services::journal::test_support::RecordingSink;
        let mut catalog = crate::services::catalog::load();
        let cache = crate::services::supervisor::tests::local_cache(&mut catalog);
        let catalog = Arc::new(catalog);
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::state::DataPaths::under(dir.path());
        paths.create_all().unwrap();
        let db = Arc::new(db());
        let sink: Arc<dyn ProgressSink> = Arc::new(RecordingSink::default());
        let sup = Supervisor::new(
            Arc::clone(&db),
            Arc::clone(&catalog),
            paths.clone(),
            Arc::clone(&sink),
            Arc::new(crate::services::supervisor::tests::RecordingStates::default()),
        );
        let _cleanup = crate::services::supervisor::StopAllOnDrop(Arc::clone(&sup));
        let (certs, _store) =
            crate::services::certificates::test_support::service(Arc::clone(&db), &paths);
        let certs = Arc::new(certs);
        let deps = || SetupDeps {
            db: Arc::clone(&db),
            catalog: Arc::clone(&catalog),
            install_ctx: InstallContext {
                db: Arc::clone(&db),
                catalog: Arc::clone(&catalog),
                paths: paths.clone(),
                probe: Arc::new(ProcessProbe),
                sink: Arc::clone(&sink),
                download: DownloadOptions {
                    allow_loopback_http: cache.is_some(),
                    ..DownloadOptions::default()
                },
            },
            installs: Arc::new(InstallManager::default()),
            supervisor: Arc::clone(&sup),
            probe: Arc::new(ProcessProbe),
            sink: Arc::clone(&sink),
        };
        let plan = || SetupPlan {
            node_package_managers: Vec::new(),
            trust_certificate: true,
            items: vec![
                SetupItem {
                    package_id: "adminer".into(),
                    version: "6.3.1".into(),
                },
                SetupItem {
                    package_id: "nginx".into(),
                    version: "1.30.5".into(),
                },
                SetupItem {
                    package_id: "mariadb".into(),
                    version: "11.8.9".into(),
                },
            ],
        };
        let (op, h) = start(deps(), Arc::clone(&certs), plan()).unwrap();
        h.await.unwrap();
        let o = db.read(|c| ops::get(c, &op)).unwrap();
        assert_eq!(
            o.status,
            OperationStatus::Succeeded,
            "{:?}",
            o.safe_error_message
        );
        let ca = certs.ca().unwrap().unwrap();
        assert!(certs.ca_trusted_now(&ca));
        let svcs = db.read(services::list).unwrap();
        assert!(
            svcs.iter().all(|s| s.observed_state.is_live()),
            "everything is started"
        );
        let names: Vec<&str> = svcs.iter().map(|s| s.instance_name.as_str()).collect();
        assert!(names.contains(&"web") && names.contains(&"db"), "{names:?}");
        assert!(
            paths.data.join("mariadb").join("db").join("mysql").is_dir(),
            "database initialized"
        );

        // Running it again changes nothing (idempotent).
        let (op, h) = start(deps(), Arc::clone(&certs), plan()).unwrap();
        h.await.unwrap();
        assert_eq!(
            db.read(|c| ops::get(c, &op)).unwrap().status,
            OperationStatus::Succeeded
        );
        assert_eq!(db.read(services::list).unwrap().len(), svcs.len());
    }
}
