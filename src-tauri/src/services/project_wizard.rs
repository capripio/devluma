//! The Add project wizard (ADR 0025): one request ("a Laravel project called Shop") becomes
//! one plan and one journaled operation (`set_up_project`) that installs what's missing,
//! creates the services, adds the project with its database and site, and starts it all.
//!
//! The backend owns every default, so the UI only sends what the user changed. Each step
//! goes through the normal path (`InstallManager`, `runtime::apply`, `Supervisor::create`,
//! `AppsService`, `projects`, `SiteService`), with that path's checks, journal and rollback.
//!
//! Until the project is registered, a failure adds no project (tools and services finished
//! by then stay: they're ordinary ones, and a retry reuses them). After that, a failed step
//! is reported and the others go on; everything can be retried from the project's page.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::apps::{self, App, AppProjectRequest, AppsService, LaravelOptions, Preset};
use super::certificates::CertificateService;
use super::composer;
use super::install::{InstallRequest, missing_prerequisite};
use super::journal::Journal;
use super::node_tools::{self, PackageManager};
use super::projects::{self, SiteOptions};
use super::runtime;
use super::setup::{self, SetupDeps, SetupItem};
use crate::domain::adapter::{AdapterId, DbEngine, ServiceRole};
use crate::domain::catalog::VersionManifest;
use crate::domain::domain_name;
use crate::domain::operation::OperationStatus;
use crate::error::{ErrorCode, IpcError};
use crate::persistence::installations::{self, InstallStatus, Installation};
use crate::persistence::operations::{self as ops, NewOperation};
use crate::persistence::services::{self, ServiceInstance};
use crate::persistence::{Database, new_id};
use crate::state::DataPaths;

pub const OPERATION_TYPE: &str = "set_up_project";

/// The `none` value of a choice that can be left out (the database).
const NONE: &str = "none";

/// Small, and works with every PHP line Devluma offers (phpMyAdmin doesn't).
const DATABASE_MANAGER: &str = "adminer";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Wordpress,
    Laravel,
    Symfony,
    Php,
    Node,
    Python,
    Static,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Self::Wordpress => "WordPress",
            Self::Laravel => "Laravel",
            Self::Symfony => "Symfony",
            Self::Php => "PHP",
            Self::Node => "Node.js",
            Self::Python => "Python",
            Self::Static => "Static site",
        }
    }

    /// Created by the app installer.
    fn app(self) -> Option<App> {
        match self {
            Self::Wordpress => Some(App::Wordpress),
            Self::Laravel => Some(App::Laravel),
            Self::Symfony => Some(App::Symfony),
            _ => None,
        }
    }

    fn uses_php(self) -> bool {
        self.app().is_some() || self == Self::Php
    }

    /// Node.js and Python apps run their own server; Devluma doesn't proxy to it, and a site
    /// over their folder would publish the source code.
    fn has_site(self) -> bool {
        self.uses_php() || self == Self::Static
    }

    fn runtime_package(self) -> Option<&'static str> {
        match self {
            Self::Node => Some("node"),
            Self::Python => Some("python"),
            Self::Static => None,
            _ => Some("php"),
        }
    }

    fn project_type(self) -> &'static str {
        match self {
            Self::Wordpress => "wordpress",
            Self::Laravel => "laravel",
            Self::Symfony => "symfony",
            Self::Php => "php",
            Self::Node => "node",
            Self::Python => "python",
            Self::Static => "static",
        }
    }
}

/// What the user chose. `None` means "you decide": the plan says what was picked.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WizardRequest {
    pub name: String,
    pub kind: Kind,
    /// Relative to `www`; follows the name.
    #[serde(default)]
    pub folder: Option<String>,
    /// Version of the project's language ("8.4.29").
    #[serde(default)]
    pub runtime_version: Option<String>,
    /// A `ChoiceOption::value`.
    #[serde(default)]
    pub web_server: Option<String>,
    /// A `ChoiceOption::value`, or `none`.
    #[serde(default)]
    pub database: Option<String>,
    #[serde(default)]
    pub mail: Option<bool>,
    #[serde(default)]
    pub domain: Option<String>,
    /// On unless turned off; left out quietly when it can't work here (`WizardPlan::https_note`).
    #[serde(default)]
    pub https: Option<bool>,
    /// With `https`: also trust Devluma's local CA for this Windows account. Never assumed:
    /// only the user's own choice sets it, and Windows asks to confirm.
    #[serde(default)]
    pub trust_certificate: bool,
    /// Install Adminer, to look into the database from the browser.
    #[serde(default)]
    pub database_manager: bool,
    /// Folder the site serves, relative to the project. Empty = detected.
    #[serde(default)]
    pub web_root: Option<String>,
    /// Put a small start page into a new, empty folder (PHP and static projects).
    #[serde(default)]
    pub starter_page: Option<bool>,
    #[serde(default)]
    pub app_version: Option<String>,
    #[serde(default)]
    pub laravel: LaravelOptions,
    #[serde(default)]
    pub node_package_managers: Vec<PackageManager>,
}

/// What an option costs the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Need {
    /// There already (a running service, an installed version).
    Ready,
    /// A stopped service that will be started.
    Start,
    /// Installed; a service is created.
    Create,
    Download,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChoiceOption {
    pub value: String,
    pub label: String,
    pub need: Need,
    pub download_bytes: u64,
    /// Port of the service, now or once created.
    pub port: Option<u16>,
    /// Why it can't be used now.
    pub problem: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Choice {
    pub label: String,
    /// The option in effect: the user's, or Devluma's pick.
    pub value: String,
    pub options: Vec<ChoiceOption>,
    /// `none` is allowed.
    pub optional: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Problem {
    /// `folder`, `domain`, `runtime`, `web_server`, `database`, `mail` or `general`.
    pub field: &'static str,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FolderState {
    New,
    Empty,
    HasFiles,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanStep {
    pub label: String,
    pub detail: Option<String>,
    pub download_bytes: u64,
}

/// How the project's code connects to its new database.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseInfo {
    pub engine: String,
    pub host: String,
    pub port: Option<u16>,
    pub user: Option<String>,
    /// The empty database that is created; MongoDB creates its own on first use.
    pub name: Option<String>,
}

/// Everything the form shows. Changes nothing.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WizardPlan {
    pub kind: Kind,
    pub folder: String,
    pub target_path: String,
    pub folder_state: FolderState,
    /// What the files already in the folder look like ("Laravel").
    pub detected: Option<String>,
    pub domain: Option<String>,
    pub url: Option<String>,
    pub starter_page: Option<bool>,
    pub runtime: Option<Choice>,
    pub web_server: Option<Choice>,
    pub database: Option<Choice>,
    pub mail: Option<Choice>,
    pub database_info: Option<DatabaseInfo>,
    /// The site gets HTTPS; `None` without a site.
    pub https: Option<bool>,
    /// Why HTTPS is off although nobody turned it off.
    pub https_note: Option<String>,
    /// Browsers on this computer accept Devluma's certificates already.
    pub certificate_trusted: bool,
    /// Offered when the project has a database and no tool to open it is installed.
    pub database_manager: Option<ChoiceOption>,
    pub steps: Vec<PlanStep>,
    pub download_bytes: u64,
    pub problem: Option<Problem>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WizardStarted {
    pub operation_id: String,
    pub project_id: String,
}

/// A folder in `www` that isn't a project yet (code the user copied or cloned there).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnaddedFolder {
    pub folder: String,
    pub label: String,
    /// The kind to set it up as; `None` when the files don't tell.
    pub kind: Option<Kind>,
    /// The domain its site would get.
    pub domain: String,
    /// Why Devluma can't make a site for it by itself (ADR 0029).
    pub problem: Option<String>,
}

/// Which service a step creates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    Web,
    Database,
    Mail,
}

#[derive(Debug, Clone)]
enum Action {
    Install(SetupItem),
    NodeManagers(Vec<PackageManager>),
    CreateService(Slot, SetupItem),
    Extensions(Vec<&'static str>),
    CreateApp(App),
    CreateProject,
    CreateDatabase(String),
    CreateSite,
    TrustCertificate,
    Start,
}

#[derive(Debug, Clone)]
struct Step {
    action: Action,
    label: String,
    detail: Option<String>,
    bytes: u64,
}

/// A service the project will use.
#[derive(Debug, Clone)]
enum Picked {
    Existing(Box<ServiceInstance>),
    /// One is created from this package version (installed first if needed).
    New(SetupItem, AdapterId),
}

impl Picked {
    fn adapter(&self) -> Option<AdapterId> {
        match self {
            Self::Existing(s) => AdapterId::parse(&s.lifecycle_adapter),
            Self::New(_, a) => Some(*a),
        }
    }
}

struct Resolved {
    req: WizardRequest,
    plan: WizardPlan,
    steps: Vec<Step>,
    runtime: Option<SetupItem>,
    web: Option<Picked>,
    database: Option<Picked>,
    mail: Option<Picked>,
}

fn invalid(msg: impl Into<String>) -> IpcError {
    IpcError::new(ErrorCode::ValidationError, msg, false)
}

fn mb(bytes: u64) -> u64 {
    bytes.div_ceil(1_048_576)
}

fn version_of(i: &Installation) -> &str {
    i.package_version_id.split('@').nth(1).unwrap_or_default()
}

/// "My Shop" → "my-shop"; a name without any latin letter or digit gets "my-project".
fn slug(name: &str) -> String {
    let s = domain_name::suggest(name, "");
    let s = s.trim_end_matches('.');
    if name.chars().any(|c| c.is_ascii_alphanumeric()) {
        s.to_owned()
    } else {
        "my-project".into()
    }
}

/// PHP's drivers for the project's database.
fn database_extensions(adapter: AdapterId) -> &'static [&'static str] {
    match adapter {
        AdapterId::Mariadb | AdapterId::Mysql => &["mysqli", "pdo_mysql"],
        AdapterId::Postgresql => &["pgsql", "pdo_pgsql"],
        _ => &[],
    }
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The start page for a new, empty project: file name and contents. The project's name goes
/// into HTML only, escaped, and never into PHP code.
fn starter_page(kind: Kind, name: &str) -> Option<(&'static str, String)> {
    let (file, line) = match kind {
        Kind::Php => ("index.php", "<p>PHP <?= PHP_VERSION ?> is running.</p>"),
        Kind::Static => ("index.html", "<p>This site is running.</p>"),
        _ => return None,
    };
    // `<?` in a name can't open a PHP tag: `<` is escaped.
    let title = escape_html(name.trim());
    Some((
        file,
        format!(
            "<!doctype html>\n<html lang=\"en\">\n<head>\n  <meta charset=\"utf-8\">\n  \
             <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n  \
             <title>{title}</title>\n</head>\n<body>\n  <h1>{title}</h1>\n  {line}\n  \
             <p>Edit {file} to get started.</p>\n</body>\n</html>\n"
        ),
    ))
}

/// Folders directly in `www` that hold files and aren't projects yet.
pub fn unadded_folders(db: &Database, paths: &DataPaths) -> Result<Vec<UnaddedFolder>, IpcError> {
    let known = db.read(crate::persistence::projects::list)?;
    let mut out = Vec::new();
    for entry in std::fs::read_dir(&paths.www)
        .into_iter()
        .flatten()
        .flatten()
    {
        let (path, name) = (entry.path(), entry.file_name());
        let Some(folder) = name.to_str() else {
            continue;
        };
        let plain = std::fs::symlink_metadata(&path)
            .is_ok_and(|m| m.is_dir() && !crate::platform::files::is_link(&m));
        if !plain || folder.starts_with('.') {
            continue;
        }
        // The folder itself, or a parent of nested projects (`clients\shop`).
        let root = path.display().to_string().to_lowercase();
        let taken = known.iter().any(|p| {
            let p = p.root_path.to_lowercase();
            p == root || p.starts_with(&format!("{root}\\"))
        });
        let detection = projects::detect(&path);
        if taken || detection.empty {
            continue;
        }
        out.push(UnaddedFolder {
            folder: folder.to_owned(),
            label: detection.label.to_owned(),
            kind: match detection.kind {
                Some("node") => Some(Kind::Node),
                Some("python") => Some(Kind::Python),
                Some("static") => Some(Kind::Static),
                // The app is there already: it's set up as a PHP project.
                Some(_) => Some(Kind::Php),
                None => None,
            },
            domain: String::new(),
            problem: None,
        });
    }
    out.sort_by_key(|f| f.folder.to_lowercase());
    super::folder_sites::describe(db, paths, &mut out)?;
    Ok(out)
}

#[derive(Clone)]
pub struct Wizard {
    pub deps: SetupDeps,
    pub apps: Arc<AppsService>,
    pub certificates: Arc<CertificateService>,
}

impl Wizard {
    fn paths(&self) -> &DataPaths {
        &self.deps.install_ctx.paths
    }

    fn installations(&self, package_id: &str) -> Vec<Installation> {
        let mut v: Vec<_> = self
            .deps
            .db
            .read(installations::list)
            .unwrap_or_default()
            .into_iter()
            .filter(|i| i.package_id == package_id && i.status == InstallStatus::Installed)
            .collect();
        v.sort_by_key(|i| std::cmp::Reverse(composer::version_key(version_of(i))));
        v
    }

    /// Versions a new install may use, in the catalog's order (the recommended one first).
    fn offered(&self, package_id: &str) -> Vec<&VersionManifest> {
        self.deps
            .catalog
            .package(package_id)
            .map(|p| {
                p.versions
                    .iter()
                    .filter(|v| v.superseded_by.is_none() && v.architecture.runs_on_host())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn package_name(&self, id: &str) -> String {
        self.deps
            .catalog
            .package(id)
            .map_or(id.to_owned(), |p| p.manifest.display_name.clone())
    }

    /// The language version to use: the user's; else the default, the newest installed, or
    /// the recommended download, whichever first meets `min`.
    fn runtime_choice(
        &self,
        package_id: &str,
        min: (u64, u64),
        wanted: Option<&str>,
    ) -> Result<(Choice, SetupItem), Problem> {
        let fits = |v: &str| apps::php_minor(v) >= min;
        let have = self.installations(package_id);
        let mut options: Vec<ChoiceOption> = self
            .offered(package_id)
            .iter()
            .map(|v| (v.version.clone(), v.source.size_bytes))
            .chain(have.iter().map(|i| (version_of(i).to_owned(), 0)))
            .filter(|(v, _)| fits(v))
            .map(|(version, bytes)| {
                let ready = have.iter().any(|i| version_of(i) == version);
                ChoiceOption {
                    label: version.clone(),
                    need: if ready { Need::Ready } else { Need::Download },
                    download_bytes: if ready { 0 } else { bytes },
                    value: version,
                    port: None,
                    problem: None,
                }
            })
            .collect();
        let recommended = options.first().map(|o| o.value.clone());
        options.sort_by_key(|o| std::cmp::Reverse(composer::version_key(&o.value)));
        options.dedup_by(|a, b| a.value == b.value);

        let name = self.package_name(package_id);
        let problem = |message: String| Problem {
            field: "runtime",
            message,
        };
        let default = self
            .deps
            .db
            .read(|c| runtime::effective(c, None, package_id))
            .ok()
            .flatten()
            .map(|s| s.version);
        let value = match wanted {
            Some(w) => options
                .iter()
                .find(|o| o.value == w)
                .map(|o| o.value.clone())
                .ok_or_else(|| problem(format!("{name} {w} can't be used for this project.")))?,
            None => default
                .filter(|v| fits(v))
                .or_else(|| {
                    options
                        .iter()
                        .find(|o| o.need == Need::Ready)
                        .map(|o| o.value.clone())
                })
                .or(recommended)
                .ok_or_else(|| problem(format!("This catalog doesn't offer {name}.")))?,
        };
        let item = SetupItem {
            package_id: package_id.to_owned(),
            version: value.clone(),
        };
        Ok((
            Choice {
                label: name,
                value,
                options,
                optional: false,
            },
            item,
        ))
    }

    /// Services of one role: the existing ones, then packages that don't have one yet.
    /// Picks the user's; else a running one, a stopped one whose ports are free, or
    /// `preferred` as a new service. `None` stands for "none".
    fn service_choice(
        &self,
        role: ServiceRole,
        packages: &[&str],
        preferred: Option<&str>,
        wanted: Option<&str>,
        optional: bool,
    ) -> Result<(Choice, Option<Picked>), Problem> {
        let (label, field) = match role {
            ServiceRole::WebServer => ("Web server", "web_server"),
            ServiceRole::Database => ("Database", "database"),
            _ => ("Email catcher", "mail"),
        };
        let sup = &self.deps.supervisor;
        let mut found: Vec<(ChoiceOption, Picked)> = Vec::new();
        let mut with_service: Vec<String> = Vec::new();
        for svc in self.deps.db.read(services::list).unwrap_or_default() {
            let Some(adapter) = AdapterId::parse(&svc.lifecycle_adapter) else {
                continue;
            };
            // Database tools run a web server role of their own type; never offered.
            if adapter.service_role() != Some(role)
                || svc.service_type == "db_tool"
                || (role == ServiceRole::Database && !packages.contains(&adapter.as_str()))
            {
                continue;
            }
            with_service.push(adapter.as_str().to_owned());
            let live = svc.observed_state.is_live();
            let problem = if live {
                None
            } else {
                apps::port_free(sup, &svc).err().map(|e| e.message)
            };
            let name = if adapter == AdapterId::Frankenphp {
                "FrankenPHP".to_owned()
            } else {
                self.package_name(adapter.as_str())
            };
            found.push((
                ChoiceOption {
                    value: format!("service:{}", svc.id),
                    label: format!("{name} ({})", svc.instance_name),
                    need: if live { Need::Ready } else { Need::Start },
                    download_bytes: 0,
                    port: svc.port.and_then(|p| u16::try_from(p).ok()),
                    problem,
                },
                Picked::Existing(Box::new(svc)),
            ));
        }
        for id in packages {
            let Some(pkg) = self.deps.catalog.package(id) else {
                continue;
            };
            if with_service.iter().any(|w| w == pkg.adapter.as_str()) {
                continue;
            }
            let installed = self.installations(id).into_iter().next();
            let (version, need, bytes) = match (&installed, self.offered(id).first()) {
                (Some(i), _) => (version_of(i).to_owned(), Need::Create, 0),
                (None, Some(v)) => (v.version.clone(), Need::Download, v.source.size_bytes),
                (None, None) => continue,
            };
            let port = setup::defaults(&self.deps.db, pkg.adapter)
                .and_then(|(_, p, _)| setup::free_port(&self.deps.db, p));
            found.push((
                ChoiceOption {
                    value: format!("package:{id}"),
                    label: format!("{} {version}", pkg.manifest.display_name),
                    need,
                    download_bytes: bytes,
                    port,
                    problem: None,
                },
                Picked::New(
                    SetupItem {
                        package_id: (*id).to_owned(),
                        version,
                    },
                    pkg.adapter,
                ),
            ));
        }
        // A document database is never picked for the user, only chosen.
        let by_default = |p: &Picked| p.adapter() != Some(AdapterId::Mongodb);
        let picked = match wanted {
            Some(NONE) if optional => None,
            Some(w) => Some(
                found
                    .iter()
                    .position(|(o, _)| o.value == w)
                    .ok_or_else(|| Problem {
                        field,
                        message: format!("That {} isn't available any more.", label.to_lowercase()),
                    })?,
            ),
            None => found
                .iter()
                .position(|(o, p)| o.need == Need::Ready && by_default(p))
                .or_else(|| {
                    found.iter().position(|(o, p)| {
                        o.need == Need::Start && o.problem.is_none() && by_default(p)
                    })
                })
                .or_else(|| {
                    preferred.and_then(|p| {
                        found
                            .iter()
                            .position(|(o, _)| o.value == format!("package:{p}"))
                    })
                })
                // Only services whose ports another program holds: show that one's problem.
                .or(if preferred.is_some() && !found.is_empty() {
                    Some(0)
                } else {
                    None
                }),
        };
        if picked.is_none() && !optional {
            return Err(Problem {
                field,
                message: format!("This catalog doesn't offer a {}.", label.to_lowercase()),
            });
        }
        let chosen = picked.map(|i| found[i].clone());
        Ok((
            Choice {
                label: label.into(),
                value: chosen
                    .as_ref()
                    .map_or(NONE.to_owned(), |(o, _)| o.value.clone()),
                options: found.into_iter().map(|(o, _)| o).collect(),
                optional,
            },
            chosen.map(|(_, p)| p),
        ))
    }

    /// The site's domain, or why it can't be used.
    fn domain(&self, req: &WizardRequest, folder: &str) -> Result<String, Problem> {
        let problem = |message: String| Problem {
            field: "domain",
            message,
        };
        let suffix = self
            .deps
            .db
            .read(super::preferences::load)
            .map(|p| p.domain_suffix)
            .unwrap_or_else(|_| "test".into());
        let given = req.domain.as_deref().map(str::trim).unwrap_or_default();
        let domain = if given.is_empty() {
            let last = folder.rsplit(['\\', '/']).next().unwrap_or(folder);
            domain_name::suggest(last, &suffix)
        } else {
            given.to_owned()
        };
        let domain = domain_name::check(&domain).map_err(problem)?.normalized;
        if self
            .deps
            .db
            .read(|c| crate::persistence::sites::find_by_domain(c, &domain))
            .ok()
            .flatten()
            .is_some()
        {
            return Err(problem(format!(
                "{domain} is already used by another site."
            )));
        }
        Ok(domain)
    }

    fn folder(&self, req: &WizardRequest, plan: &mut WizardPlan) -> Result<(), Problem> {
        let problem = |message: String| Problem {
            field: "folder",
            message,
        };
        let dir =
            projects::project_dir(&plan.folder, self.paths()).map_err(|e| problem(e.message))?;
        plan.target_path = dir.display().to_string();
        if dir.is_file() {
            return Err(problem("That path is a file, not a folder.".into()));
        }
        if dir.is_dir() {
            let detection = projects::detect(&dir);
            if detection.empty {
                plan.folder_state = FolderState::Empty;
            } else {
                plan.folder_state = FolderState::HasFiles;
                plan.detected = detection.kind.map(|_| detection.label.to_owned());
            }
        }
        let taken = self
            .deps
            .db
            .read(crate::persistence::projects::list)
            .unwrap_or_default()
            .into_iter()
            .find(|p| p.root_path.eq_ignore_ascii_case(&plan.target_path));
        if let Some(p) = taken {
            return Err(problem(format!(
                "{} is already the folder of {}. Choose another name or folder.",
                plan.folder, p.name
            )));
        }
        if plan.folder_state == FolderState::HasFiles && req.kind.app().is_some() {
            return Err(problem(format!(
                "{} already has files in it. {} needs a new or empty folder, so nothing is overwritten.",
                plan.target_path,
                req.kind.label()
            )));
        }
        if self.apps.tasks().busy(&task_key(&plan.target_path)) {
            return Err(problem(
                "A project is already being set up in that folder.".into(),
            ));
        }
        Ok(())
    }

    /// Works out every choice and step. The first thing in the way is `plan.problem`; the
    /// rest is still filled in, so the form stays usable.
    fn resolve(&self, req: &WizardRequest) -> Resolved {
        let kind = req.kind;
        let given = req.folder.as_deref().map(str::trim).unwrap_or_default();
        let folder = if given.is_empty() {
            slug(&req.name)
        } else {
            given.to_owned()
        };
        let mut plan = WizardPlan {
            kind,
            target_path: self.paths().www.join(&folder).display().to_string(),
            folder,
            folder_state: FolderState::New,
            detected: None,
            domain: None,
            url: None,
            starter_page: None,
            runtime: None,
            web_server: None,
            database: None,
            mail: None,
            database_info: None,
            https: None,
            https_note: None,
            certificate_trusted: self
                .certificates
                .ca()
                .ok()
                .flatten()
                .is_some_and(|ca| self.certificates.ca_trusted_now(&ca)),
            database_manager: None,
            steps: Vec::new(),
            download_bytes: 0,
            problem: None,
        };
        let mut problems: Vec<Problem> = Vec::new();
        // The folder follows the name: nothing to complain about before one is typed.
        if !(req.name.trim().is_empty() && given.is_empty())
            && let Err(p) = self.folder(req, &mut plan)
        {
            problems.push(p);
        }
        if matches!(kind, Kind::Php | Kind::Static) && plan.folder_state != FolderState::HasFiles {
            plan.starter_page = Some(req.starter_page.unwrap_or(true));
        }

        // ---- choices ----
        let mut runtime_item = None;
        if let Some(package) = kind.runtime_package() {
            let min = kind.app().map_or((0, 0), App::min_php);
            match self.runtime_choice(package, min, req.runtime_version.as_deref()) {
                Ok((choice, item)) => {
                    if kind == Kind::Wordpress
                        && let Err(message) = self.wordpress_release(req, &choice.value)
                    {
                        problems.push(Problem {
                            field: "runtime",
                            message,
                        });
                    }
                    plan.runtime = Some(choice);
                    runtime_item = Some(item);
                }
                Err(p) => problems.push(p),
            }
        }
        let mut slot =
            |role, packages: &[&str], preferred, wanted: Option<&str>, optional| match self
                .service_choice(role, packages, preferred, wanted, optional)
            {
                Ok((choice, picked)) => {
                    let field = match role {
                        ServiceRole::WebServer => "web_server",
                        ServiceRole::Database => "database",
                        _ => "mail",
                    };
                    if let Some(message) = choice
                        .options
                        .iter()
                        .find(|o| o.value == choice.value)
                        .and_then(|o| o.problem.clone())
                    {
                        problems.push(Problem { field, message });
                    }
                    (Some(choice), picked)
                }
                Err(p) => {
                    problems.push(p);
                    (None, None)
                }
            };
        let mut web = None;
        if kind.has_site() {
            (plan.web_server, web) = slot(
                ServiceRole::WebServer,
                &["nginx", "apache", "caddy"],
                Some("nginx"),
                req.web_server.as_deref(),
                false,
            );
        }
        let (mut database, mut mail) = (None, None);
        if kind != Kind::Static {
            // WordPress runs on MariaDB or MySQL. It and plain PHP get a database unless the user
            // says no; the others work without one (Laravel starts on SQLite).
            let engines: &[&str] = if kind == Kind::Wordpress {
                &["mariadb", "mysql"]
            } else {
                &["mariadb", "mysql", "postgresql", "mongodb"]
            };
            let wants = matches!(kind, Kind::Wordpress | Kind::Php);
            let wanted = req.database.as_deref().or((!wants).then_some(NONE));
            (plan.database, database) = slot(
                ServiceRole::Database,
                engines,
                Some("mariadb"),
                wanted,
                true,
            );
            // On when there's a mail catcher already; otherwise the user turns it on.
            let wanted = match req.mail {
                Some(true) => None,
                Some(false) => Some(NONE),
                None if kind.uses_php() => None,
                None => Some(NONE),
            };
            (plan.mail, mail) = slot(
                ServiceRole::Mail,
                &["mailpit"],
                (req.mail == Some(true)).then_some("mailpit"),
                wanted,
                true,
            );
        }

        // ---- the site ----
        if kind.has_site() {
            match self.domain(req, &plan.folder) {
                Ok(domain) => {
                    let port = plan
                        .web_server
                        .as_ref()
                        .and_then(|c| c.options.iter().find(|o| o.value == c.value))
                        .and_then(|o| o.port);
                    plan.url = Some(match port {
                        Some(p) if p != 80 => format!("http://{domain}:{p}/"),
                        _ => format!("http://{domain}/"),
                    });
                    plan.https = Some(false);
                    if req.https.unwrap_or(true) {
                        let web_id = existing_id(&web);
                        let checked =
                            CertificateService::check_domains(std::slice::from_ref(&domain))
                                .and_then(|_| {
                                    self.apps
                                        .sites()
                                        .https_port_for(web_id.as_deref(), port.map(i64::from))
                                });
                        match (checked, req.https) {
                            (Ok(p), _) => {
                                plan.https = Some(true);
                                plan.url = Some(super::sites::https_url_for(&domain, i64::from(p)));
                            }
                            // Asked for: say what's in the way. By default: go without it.
                            (Err(f), Some(_)) => {
                                plan.https = Some(true);
                                problems.push(Problem {
                                    field: "https",
                                    message: f.message,
                                });
                            }
                            (Err(f), None) => plan.https_note = Some(f.message),
                        }
                    }
                    plan.domain = Some(domain);
                }
                Err(p) => problems.push(p),
            }
        }

        // ---- the database ----
        let db_name = apps::database_name(&plan.folder);
        if let Some(adapter) = database.as_ref().and_then(Picked::adapter)
            && let Some(engine) = DbEngine::of(adapter)
        {
            plan.database_info = Some(DatabaseInfo {
                engine: engine.display_name().into(),
                host: "127.0.0.1".into(),
                port: plan
                    .database
                    .as_ref()
                    .and_then(|c| c.options.iter().find(|o| o.value == c.value))
                    .and_then(|o| o.port),
                user: engine.admin_user().map(str::to_owned),
                name: (adapter != AdapterId::Mongodb).then(|| db_name.clone()),
            });
            // WordPress never moves into an existing database: say so before downloading.
            if let (Kind::Wordpress, Some(Picked::Existing(svc))) = (kind, &database)
                && svc.observed_state.as_str() == "running"
                && self
                    .apps
                    .databases()
                    .databases(&svc.id)
                    .is_ok_and(|d| d.iter().any(|d| d.eq_ignore_ascii_case(&db_name)))
            {
                problems.push(Problem {
                    field: "folder",
                    message: format!(
                        "{} already has a database named {db_name}. Choose another name.",
                        svc.instance_name
                    ),
                });
            }
        }

        if kind.uses_php()
            && matches!(
                database.as_ref().and_then(Picked::adapter),
                Some(AdapterId::Mariadb | AdapterId::Mysql | AdapterId::Postgresql)
            )
            && ["adminer", "phpmyadmin", "heidisql"]
                .iter()
                .all(|id| self.installations(id).is_empty())
            && let Some(v) = self.offered(DATABASE_MANAGER).first()
        {
            plan.database_manager = Some(ChoiceOption {
                value: v.version.clone(),
                label: format!("{} {}", self.package_name(DATABASE_MANAGER), v.version),
                need: Need::Download,
                download_bytes: v.source.size_bytes,
                port: None,
                problem: None,
            });
        }

        let steps = self.steps(
            req,
            &plan,
            runtime_item.as_ref(),
            web.as_ref(),
            database.as_ref(),
            mail.as_ref(),
        );
        for s in &steps {
            if let Action::Install(item) = &s.action
                && let Some(pkg) = self.deps.catalog.package(&item.package_id)
                && let Some(product) = missing_prerequisite(pkg.adapter)
            {
                problems.push(Problem {
                    field: "general",
                    message: format!(
                        "{} needs the {product}, which isn't installed on this computer. Install it from Microsoft (https://aka.ms/vs/17/release/vc_redist.x64.exe), then come back.",
                        pkg.manifest.display_name
                    ),
                });
                break;
            }
        }
        plan.download_bytes = steps.iter().map(|s| s.bytes).sum();
        // Downloads are unpacked next to the archive before it's removed.
        if let Ok(free) = crate::platform::disk::available_bytes(&self.paths().root)
            && plan.download_bytes.saturating_mul(4) > free
        {
            problems.push(Problem {
                field: "general",
                message: format!(
                    "Not enough free disk space: setting this up needs about {} MB, and {} MB is free.",
                    mb(plan.download_bytes * 4),
                    mb(free)
                ),
            });
        }
        plan.steps = steps
            .iter()
            .map(|s| PlanStep {
                label: s.label.clone(),
                detail: s.detail.clone(),
                download_bytes: s.bytes,
            })
            .collect();
        plan.problem = problems.into_iter().next();
        Resolved {
            req: req.clone(),
            plan,
            steps,
            runtime: runtime_item,
            web,
            database,
            mail,
        }
    }

    fn install_step(&self, item: SetupItem) -> Option<Step> {
        if setup::installed(&self.deps.db, &self.deps.catalog, &item).is_some() {
            return None;
        }
        let bytes = self
            .offered(&item.package_id)
            .iter()
            .find(|v| v.version == item.version)
            .map_or(0, |v| v.source.size_bytes);
        Some(Step {
            label: format!(
                "Download {} {}",
                self.package_name(&item.package_id),
                item.version
            ),
            detail: None,
            bytes,
            action: Action::Install(item),
        })
    }

    /// The recommended version of a tool the project needs, as an install step if missing.
    fn tool_step(&self, package_id: &str) -> Option<Step> {
        if !self.installations(package_id).is_empty() {
            return None;
        }
        let version = self.offered(package_id).first()?.version.clone();
        self.install_step(SetupItem {
            package_id: package_id.into(),
            version,
        })
    }

    fn steps(
        &self,
        req: &WizardRequest,
        plan: &WizardPlan,
        runtime: Option<&SetupItem>,
        web: Option<&Picked>,
        database: Option<&Picked>,
        mail: Option<&Picked>,
    ) -> Vec<Step> {
        let kind = req.kind;
        let step = |action, label: String, detail: Option<String>| Step {
            action,
            label,
            detail,
            bytes: 0,
        };
        let https = plan.https == Some(true);
        let mut out: Vec<Step> = Vec::new();
        out.extend(runtime.cloned().and_then(|i| self.install_step(i)));
        if kind.uses_php() && kind != Kind::Wordpress {
            out.extend(self.tool_step(composer::PACKAGE_ID));
        }
        if kind == Kind::Laravel {
            out.extend(self.tool_step(super::laravel_cli::PACKAGE_ID));
            // Builds the front-end assets.
            out.extend(self.tool_step("node"));
        }
        if kind == Kind::Node && !req.node_package_managers.is_empty() {
            let names: Vec<_> = req
                .node_package_managers
                .iter()
                .map(|p| p.as_str())
                .collect();
            out.push(step(
                Action::NodeManagers(req.node_package_managers.clone()),
                format!("Add {} to Node.js", names.join(" and ")),
                Some("Through Node.js's Corepack.".into()),
            ));
        }
        for (slot, picked, choice) in [
            (Slot::Web, web, &plan.web_server),
            (Slot::Database, database, &plan.database),
            (Slot::Mail, mail, &plan.mail),
        ] {
            let Some(Picked::New(item, _)) = picked else {
                continue;
            };
            out.extend(self.install_step(item.clone()));
            let port = choice
                .as_ref()
                .and_then(|c| c.options.iter().find(|o| o.value == c.value))
                .and_then(|o| o.port);
            let name = self.package_name(&item.package_id);
            out.push(step(
                Action::CreateService(slot, item.clone()),
                match port {
                    Some(p) => format!("Set up {name} on port {p}"),
                    None => format!("Set up {name}"),
                },
                Some("Only this computer can connect to it.".into()),
            ));
        }
        if req.database_manager && plan.database_manager.is_some() {
            out.extend(self.tool_step(DATABASE_MANAGER));
        }
        if kind.uses_php() && kind != Kind::Wordpress {
            let mut names: Vec<&'static str> = composer::EXTENSIONS.to_vec();
            names.push("fileinfo");
            // Code that's there already gets what its framework needs.
            match plan.detected.as_deref() {
                Some("Laravel") => names.extend(App::Laravel.php_extensions()),
                Some("WordPress") => names.extend(App::Wordpress.php_extensions()),
                _ => {}
            }
            if let Some(a) = database.and_then(Picked::adapter) {
                names.extend(database_extensions(a));
            }
            let mut seen = std::collections::HashSet::new();
            names.retain(|n| seen.insert(*n));
            out.push(step(
                Action::Extensions(names.clone()),
                "Turn on the PHP extensions it needs".into(),
                Some(format!(
                    "{} (php.ini is backed up first).",
                    names.join(", ")
                )),
            ));
        }

        let site_text = plan
            .domain
            .as_ref()
            .map(|d| format!("Windows may ask for permission to add {d} to its hosts file."));
        if let Some(app) = kind.app() {
            let mut s = step(
                Action::CreateApp(app),
                match &plan.domain {
                    Some(d) => format!(
                        "Create the {} project at {d}{}",
                        app.label(),
                        if https {
                            " with a local certificate"
                        } else {
                            ""
                        }
                    ),
                    None => format!("Create the {} project", app.label()),
                },
                site_text,
            );
            if app == App::Wordpress {
                // Without a PHP version the plan has a problem already.
                s.bytes = plan
                    .runtime
                    .as_ref()
                    .and_then(|php| self.wordpress_release(req, &php.value).ok())
                    .map_or(0, |r| r.size_bytes);
            }
            out.push(s);
        } else {
            out.push(match plan.folder_state {
                FolderState::HasFiles => step(
                    Action::CreateProject,
                    format!("Add {} as a project", plan.folder),
                    Some("Your files stay as they are.".into()),
                ),
                _ => step(
                    Action::CreateProject,
                    format!("Create the project folder {}", plan.folder),
                    plan.starter_page
                        .filter(|on| *on)
                        .and_then(|_| starter_page(kind, ""))
                        .map(|(file, _)| format!("With a small start page, {file}.")),
                ),
            });
        }
        if kind != Kind::Wordpress
            && let Some(name) = plan.database_info.as_ref().and_then(|d| d.name.clone())
        {
            out.push(step(
                Action::CreateDatabase(name.clone()),
                format!("Create the database {name}"),
                match kind {
                    Kind::Laravel => Some(
                        "Empty. Laravel itself starts on SQLite; change the DB_ lines in .env to use this one."
                            .into(),
                    ),
                    Kind::Symfony => {
                        Some("Empty. Set DATABASE_URL in .env to use it.".into())
                    }
                    _ => Some("Empty, or left as it is if it exists.".into()),
                },
            ));
        }
        if kind.app().is_none()
            && let Some(d) = &plan.domain
        {
            out.push(step(
                Action::CreateSite,
                format!(
                    "Create the website {d}{}",
                    if https {
                        " with a local certificate"
                    } else {
                        ""
                    }
                ),
                Some(format!(
                    "Windows may ask for permission to add {d} to its hosts file."
                )),
            ));
        }
        if https && req.trust_certificate && !plan.certificate_trusted {
            out.push(step(
                Action::TrustCertificate,
                "Trust Devluma's certificates on this computer".into(),
                Some("Windows asks you to confirm: choose Yes.".into()),
            ));
        }
        if kind.app().is_none() && (web.is_some() || database.is_some() || mail.is_some()) {
            out.push(step(Action::Start, "Start everything".into(), None));
        }
        out
    }

    fn wordpress_release(
        &self,
        req: &WizardRequest,
        php: &str,
    ) -> Result<super::wordpress_releases::Release, String> {
        self.apps
            .wordpress_release(req.app_version.as_deref(), apps::php_minor(php))
    }

    /// Reads the app's current releases, so the plan shows what will be installed. Call it
    /// before `preview`.
    pub async fn refresh_releases(&self, kind: Kind) {
        if let Some(app) = kind.app() {
            self.apps.refresh_releases(app).await;
        }
    }

    /// What setting the project up would do. Changes nothing.
    pub fn preview(&self, req: &WizardRequest) -> WizardPlan {
        self.resolve(req).plan
    }

    /// Starts the operation; returns its id and the new project's id.
    pub fn start(&self, req: &WizardRequest) -> Result<WizardStarted, IpcError> {
        if req.name.trim().is_empty() {
            return Err(invalid("Enter a project name."));
        }
        let r = self.resolve(req);
        if let Some(p) = &r.plan.problem {
            return Err(invalid(p.message.clone()));
        }
        let project_id = new_id();
        let journal = Journal::new(&self.deps.db, self.deps.sink.as_ref());
        let op = journal.start(&NewOperation {
            operation_type: OPERATION_TYPE,
            target_type: Some("project"),
            target_id: Some(&project_id),
        })?;
        let Some(cancel) = self
            .apps
            .tasks()
            .register(&op.id, &task_key(&r.plan.target_path))
        else {
            let _ = journal.fail(&op.id, ErrorCode::ValidationError, "Already running.");
            return Err(invalid("A project is already being set up in that folder."));
        };
        let (me, op_id, pid) = (self.clone(), op.id.clone(), project_id.clone());
        tauri::async_runtime::spawn_blocking(move || {
            let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                Run {
                    w: &me,
                    op_id: &op_id,
                    project_id: &pid,
                    r: &r,
                    cancel: &cancel,
                    index: 0,
                    created: false,
                    problems: Vec::new(),
                    web: existing_id(&r.web),
                    database: existing_id(&r.database),
                    mail: existing_id(&r.mail),
                }
                .run();
            }));
            if run.is_err() {
                let journal = Journal::new(&me.deps.db, me.deps.sink.as_ref());
                let _ = journal.fail(&op_id, ErrorCode::Internal, &IpcError::internal().message);
            }
            me.apps.tasks().finish(&op_id);
        });
        Ok(WizardStarted {
            operation_id: op.id,
            project_id,
        })
    }
}

/// The app installer registers the folder itself for its own task, so this one differs.
fn task_key(target: &str) -> String {
    format!("set up {target}")
}

fn existing_id(p: &Option<Picked>) -> Option<String> {
    match p {
        Some(Picked::Existing(s)) => Some(s.id.clone()),
        _ => None,
    }
}

/// One running setup. Lives on a blocking thread.
struct Run<'a> {
    w: &'a Wizard,
    op_id: &'a str,
    project_id: &'a str,
    r: &'a Resolved,
    cancel: &'a AtomicBool,
    index: usize,
    /// The project is registered: from here on failures are reported, not undone.
    created: bool,
    problems: Vec<String>,
    web: Option<String>,
    database: Option<String>,
    mail: Option<String>,
}

impl Run<'_> {
    fn db(&self) -> &Database {
        &self.w.deps.db
    }

    fn journal(&self) -> Journal<'_> {
        Journal::new(self.db(), self.w.deps.sink.as_ref())
    }

    /// `current` is the index of the running step; the UI matches it with the plan's steps.
    fn progress(&self, phase: &str) {
        let _ = self.journal().progress(
            self.op_id,
            phase,
            Some(self.index as i64),
            Some(self.r.steps.len() as i64),
        );
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    fn run(mut self) {
        let _ = self.journal().running(self.op_id);
        let r = self.r;
        for (i, step) in r.steps.iter().enumerate() {
            if self.cancelled() {
                break;
            }
            self.index = i;
            self.progress(&step.label);
            if let Err(e) = self.step(&step.action) {
                if self.created {
                    self.problems.push(e.message);
                } else if self.cancelled() {
                    break;
                } else {
                    let _ = self.journal().fail(
                        self.op_id,
                        e.code,
                        &format!(
                            "{}: {} No project was added. Anything already downloaded is kept, so trying again picks up from here.",
                            step.label, e.message
                        ),
                    );
                    return;
                }
            }
        }
        if !self.created {
            let _ = self.journal().cancel(self.op_id);
            return;
        }
        if self.cancelled() {
            self.problems
                .push("You cancelled the remaining steps.".into());
        } else {
            self.check_running();
        }
        if self.problems.is_empty() {
            let _ = self.journal().succeed(self.op_id);
        } else {
            let _ = self.journal().fail(
                self.op_id,
                ErrorCode::Internal,
                &format!(
                    "{} was added, but not everything is ready: {}",
                    self.r.req.name.trim(),
                    self.problems.join(" ")
                ),
            );
        }
    }

    fn step(&mut self, action: &Action) -> Result<(), IpcError> {
        match action {
            Action::Install(item) => self.install(item),
            Action::NodeManagers(pms) => self.node_managers(pms),
            Action::CreateService(slot, item) => self.create_service(*slot, item),
            Action::Extensions(names) => self.extensions(names),
            Action::CreateApp(app) => self.create_app(*app),
            Action::CreateProject => self.create_project(),
            Action::CreateDatabase(name) => self.create_database(name),
            Action::CreateSite => self.create_site(),
            Action::TrustCertificate => self.trust_certificate(),
            Action::Start => self.start(),
        }
    }

    /// Follows an operation this one started, showing its phase here. Cancelling this one
    /// cancels it.
    fn follow(
        &self,
        child: &str,
        handle: Option<&tauri::async_runtime::JoinHandle<()>>,
        cancel: impl Fn(),
    ) -> Result<(), IpcError> {
        let mut shown = String::new();
        let mut asked = false;
        loop {
            // Read before the status, so a task that just ended has written its result.
            let ended = handle.is_some_and(|h| h.inner().is_finished());
            let o = self.db().read(|c| ops::get(c, child))?;
            if o.status.is_terminal() {
                return match o.status {
                    OperationStatus::Succeeded => Ok(()),
                    OperationStatus::Cancelled => Err(invalid("Cancelled.")),
                    _ => Err(IpcError::new(
                        ErrorCode::Internal,
                        o.safe_error_message
                            .unwrap_or_else(|| "It didn't finish.".into()),
                        true,
                    )),
                };
            }
            if ended {
                return Err(IpcError::internal());
            }
            if self.cancelled() && !asked {
                asked = true;
                cancel();
            }
            if let Some(phase) = &o.phase {
                const MIB: i64 = 1_048_576;
                let text = match (o.progress_current, o.progress_total) {
                    (Some(done), Some(all)) if all >= MIB => {
                        format!("{phase}: {} of {} MB", done / MIB, (all + MIB - 1) / MIB)
                    }
                    _ => phase.clone(),
                };
                if text != shown {
                    self.progress(&text);
                    shown = text;
                }
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn installed(&self, item: &SetupItem) -> Result<Installation, IpcError> {
        setup::installed(self.db(), &self.w.deps.catalog, item).ok_or_else(|| {
            invalid(format!(
                "{} {} isn't installed.",
                self.w.package_name(&item.package_id),
                item.version
            ))
        })
    }

    fn make_default(&self, inst: &Installation) -> Result<(), IpcError> {
        match self.w.deps.catalog.package(&inst.package_id) {
            Some(p) => setup::default_if_missing(&self.w.deps, p.adapter, inst),
            None => Ok(()),
        }
    }

    fn install(&self, item: &SetupItem) -> Result<(), IpcError> {
        let deps = &self.w.deps;
        // Installed in the meantime, or by an earlier step.
        if setup::installed(&deps.db, &deps.catalog, item).is_none() {
            let architecture = self
                .w
                .offered(&item.package_id)
                .iter()
                .find(|v| v.version == item.version)
                .map(|v| v.architecture)
                .ok_or_else(|| invalid("That version isn't offered any more."))?;
            let (started, handle) = deps.installs.start(
                deps.install_ctx.clone(),
                InstallRequest {
                    package_id: item.package_id.clone(),
                    version: item.version.clone(),
                    architecture,
                },
            )?;
            self.follow(&started.operation_id, Some(&handle), || {
                deps.installs.cancel(&started.operation_id);
            })?;
        }
        self.make_default(&self.installed(item)?)
    }

    fn node_managers(&self, pms: &[PackageManager]) -> Result<(), IpcError> {
        let Some(item) = &self.r.runtime else {
            return Ok(());
        };
        let inst = self.installed(item)?;
        let dir = Path::new(&inst.install_path);
        // `apply` turns off what isn't listed: keep what's on already.
        let mut all = node_tools::status_of(&inst.id, dir).enabled;
        all.extend(pms.iter().filter(|p| !all.contains(p)).collect::<Vec<_>>());
        node_tools::apply(self.w.paths(), dir, &all)
    }

    fn create_service(&mut self, slot: Slot, item: &SetupItem) -> Result<(), IpcError> {
        let deps = &self.w.deps;
        let inst = self.installed(item)?;
        let adapter = deps
            .catalog
            .package(&item.package_id)
            .map(|p| p.adapter)
            .ok_or_else(IpcError::internal)?;
        let req = setup::new_service(&deps.db, &self.w.paths().data, adapter, &inst)
            .ok_or_else(IpcError::internal)?
            .map_err(invalid)?;
        let name = req.name.clone();
        let (op, handle) = deps.supervisor.create(req)?;
        self.follow(&op, Some(&handle), || {})?;
        let id = deps
            .db
            .read(services::list)?
            .into_iter()
            .find(|s| s.instance_name == name && s.package_installation_id == inst.id)
            .map(|s| s.id)
            .ok_or_else(IpcError::internal)?;
        match slot {
            Slot::Web => self.web = Some(id),
            Slot::Database => self.database = Some(id),
            Slot::Mail => self.mail = Some(id),
        }
        Ok(())
    }

    fn extensions(&self, names: &[&str]) -> Result<(), IpcError> {
        let Some(item) = &self.r.runtime else {
            return Ok(());
        };
        let inst = self.installed(item)?;
        let missing =
            composer::missing_extensions(&*self.w.deps.probe, Path::new(&inst.install_path), names)
                .map_err(|e| invalid(format!("Couldn't check PHP {}: {e}", item.version)))?;
        if missing.is_empty() {
            return Ok(());
        }
        let php = self.db().read(|c| runtime::selection_of(c, &inst.id))?;
        self.w.apps.turn_on_extensions(self.op_id, &php, &missing)
    }

    /// The installation the project pins: only when it isn't what the default gives it.
    fn pin(&self) -> Result<Option<String>, IpcError> {
        let Some(item) = &self.r.runtime else {
            return Ok(None);
        };
        let inst = self.installed(item)?;
        self.make_default(&inst)?;
        let default = self
            .db()
            .read(|c| runtime::effective(c, None, &item.package_id))?;
        Ok((default.map(|d| d.installation_id).as_deref() != Some(&inst.id)).then_some(inst.id))
    }

    fn service_ids(&self) -> Vec<String> {
        [&self.web, &self.database, &self.mail]
            .into_iter()
            .flatten()
            .cloned()
            .collect()
    }

    fn site_options(&self) -> Option<SiteOptions> {
        Some(SiteOptions {
            domain: self.r.plan.domain.clone()?,
            web_server_service_id: self.web.clone()?,
            https: self.r.plan.https == Some(true),
            web_root: self.r.req.web_root.clone(),
            use_php: Some(self.r.req.kind.uses_php()),
        })
    }

    fn create_app(&mut self, app: App) -> Result<(), IpcError> {
        let req = AppProjectRequest {
            name: self.r.req.name.clone(),
            folder: self.r.plan.folder.clone(),
            app,
            service_ids: self.service_ids(),
            site: self.site_options(),
            database_service_id: (app == App::Wordpress)
                .then(|| self.database.clone())
                .flatten(),
            version: self.r.req.app_version.clone(),
            project_id: None,
            laravel: self.r.req.laravel.clone(),
            preset: Preset {
                project_id: Some(self.project_id.to_owned()),
                php_pin: self.pin()?,
            },
        };
        let apps = &self.w.apps;
        let started = apps.start(self.w.deps.install_ctx.clone(), &req)?;
        let result = self.follow(&started.operation_id, None, || {
            apps.tasks().cancel(&started.operation_id);
        });
        self.created = self
            .db()
            .read(|c| crate::persistence::projects::get(c, self.project_id))
            .is_ok();
        // The installer notes what went wrong after the project was added in its log.
        for event in self
            .db()
            .read(|c| ops::list_events(c, &started.operation_id))
            .unwrap_or_default()
        {
            if let Some(site_op) = event.details["siteOperationId"].as_str() {
                self.site_result(site_op);
            } else if event.level == "warn"
                && event.event_type == "log"
                // Reported with the reason by `check_running`.
                && !event.message.contains(" wasn't started: ")
            {
                self.problems.push(event.message);
            }
        }
        result
    }

    /// Waits for a site's `apply_site`; Windows may be asking for permission meanwhile.
    fn site_result(&mut self, site_op: &str) {
        self.w.apps.wait_for(site_op, Duration::from_secs(300));
        let domain = self.r.plan.domain.clone().unwrap_or_default();
        match self.db().read(|c| ops::get(c, site_op)) {
            Ok(o) if o.status == OperationStatus::Succeeded => {}
            Ok(o) if o.status.is_terminal() => self.problems.push(format!(
                "The website {domain} wasn't created: {}",
                o.safe_error_message.unwrap_or_default()
            )),
            _ => self
                .problems
                .push(format!("The website {domain} is still being created.")),
        }
    }

    fn create_project(&mut self) -> Result<(), IpcError> {
        let (req, plan) = (&self.r.req, &self.r.plan);
        let pin = self.pin()?;
        let ids = self.service_ids();
        let project = projects::create_as(
            self.db(),
            self.w.paths(),
            self.project_id,
            &req.name,
            &plan.folder,
            &ids,
        )?;
        self.created = true;
        self.db().write(|c| {
            use crate::persistence::projects as store;
            if let Some(id) = &pin {
                store::pin_runtime(c, &project.id, id)?;
            }
            if project.project_type.is_none() {
                store::update(
                    c,
                    &project.id,
                    &store::ProjectFields {
                        name: project.name.clone(),
                        root_path: project.root_path.clone(),
                        project_type: Some(req.kind.project_type().into()),
                        ..Default::default()
                    },
                )?;
            }
            Ok(())
        })?;
        if plan.starter_page == Some(true)
            && let Some((file, text)) = starter_page(req.kind, &req.name)
        {
            use std::io::Write;
            let root = Path::new(&project.root_path);
            let dir = projects::web_root_dir(root, req.web_root.as_deref().unwrap_or_default())?
                .unwrap_or_else(|| root.to_path_buf());
            // `create_new`: a file that's there is never overwritten.
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(dir.join(file))
                .and_then(|mut f| f.write_all(text.as_bytes()))
                .map_err(|e| {
                    IpcError::new(
                        ErrorCode::Internal,
                        format!("The start page {file} couldn't be written: {e}."),
                        true,
                    )
                })?;
        }
        Ok(())
    }

    /// Starts a service unless it runs already.
    fn ensure_running(&self, id: &str) -> Result<(), IpcError> {
        let svc = self.db().read(|c| services::get(c, id))?;
        if svc.observed_state.is_live() {
            return Ok(());
        }
        self.w
            .apps
            .start_and_wait(self.op_id, id, &svc.instance_name)
    }

    fn create_database(&self, name: &str) -> Result<(), IpcError> {
        let Some(id) = &self.database else {
            return Ok(());
        };
        self.ensure_running(id)?;
        self.progress(&format!("Creating the database {name}"));
        let dbs = self.w.apps.databases();
        let fail = |f: super::supervisor::behavior::Failure| {
            IpcError::new(
                f.code,
                format!("The database {name} wasn't created: {}", f.message),
                true,
            )
        };
        if dbs
            .databases(id)
            .map_err(fail)?
            .iter()
            .any(|d| d.eq_ignore_ascii_case(name))
        {
            return Ok(());
        }
        dbs.create_database(id, name).map_err(fail)
    }

    fn create_site(&mut self) -> Result<(), IpcError> {
        let Some(site) = self.site_options() else {
            return Ok(());
        };
        // Running first, so the site's own check can fetch it. If it won't start, the site is
        // still created and `check_running` says why the server isn't up.
        let _ = self.ensure_running(&site.web_server_service_id);
        self.progress(&format!("Creating the website {}", site.domain));
        let project = self
            .db()
            .read(|c| crate::persistence::projects::get(c, self.project_id))?;
        let op = projects::create_site(self.db(), self.w.apps.sites(), &project, &site).map_err(
            |e| {
                IpcError::new(
                    e.code,
                    format!("The website {} wasn't created: {}", site.domain, e.message),
                    true,
                )
            },
        )?;
        self.site_result(&op);
        Ok(())
    }

    fn trust_certificate(&self) -> Result<(), IpcError> {
        self.w
            .certificates
            .trust_for_setup(self.w.deps.sink.as_ref())
            .map_err(|f| {
                IpcError::new(
                    f.code,
                    format!(
                        "HTTPS works, but browsers will warn about it: {} You can trust it later on the SSL Certificates page.",
                        f.message
                    ),
                    true,
                )
            })
    }

    fn start(&self) -> Result<(), IpcError> {
        let todo = self
            .db()
            .read(|c| projects::services_to_start(c, self.project_id))?;
        for s in projects::start_each(&self.w.deps.supervisor, todo).started {
            self.w
                .apps
                .wait_for(&s.operation_id, Duration::from_secs(60));
        }
        Ok(())
    }

    /// Names every service of the project that isn't running, with the reason if known.
    fn check_running(&mut self) {
        let all = self
            .db()
            .read(|c| projects::services_to_start(c, self.project_id))
            .unwrap_or_default();
        for s in all.iter().filter(|s| !s.observed_state.is_live()) {
            let why = match self.w.deps.supervisor.port_conflicts(s).into_iter().next() {
                Some((port, who)) => format!("port {port} is used by {who}."),
                None => "its log on the Services page says why.".into(),
            };
            self.problems
                .push(format!("{} isn't running: {why}", s.instance_name));
        }
    }
}

#[cfg(test)]
mod tests;
