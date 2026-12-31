//! Git worktrees as projects with their own site (ADR 0037): one `setup_worktree` operation
//! with fixed steps, and `remove_worktree` to take it all back.
//!
//! Until the project is registered a failure undoes everything; after that, problems are
//! collected and the other steps still run.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::composer::{self, RunError};
use super::databases::{DatabaseService, Engine};
use super::git::{Git, Worktree};
use super::install::ExecutableProbe;
use super::journal::{Journal, ProgressSink};
use super::node_tools::{self, PackageManager};
use super::sites::{SiteRequest, SiteService, SiteView};
use super::supervisor::behavior::{Failure, failure};
use super::tasks::Tasks;
use super::{ca_bundle, projects, runtime};
use crate::domain::domain_name;
use crate::error::{ErrorCode, IpcError};
use crate::persistence::operations::{EventLevel, NewOperation};
use crate::persistence::projects::{self as project_rows, Project, ProjectFields};
use crate::persistence::worktrees::{self as rows, WorktreeRow};
use crate::persistence::{Database, new_id, services};
use crate::security::paths::simplify;
use crate::state::DataPaths;

pub const SETUP: &str = "setup_worktree";
pub const REMOVE: &str = "remove_worktree";

const STEP_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// `.env` files are small; anything larger isn't one.
const MAX_ENV: u64 = 1024 * 1024;

fn invalid(m: impl Into<String>) -> Failure {
    failure(ErrorCode::ValidationError, m)
}

fn internal(e: impl std::fmt::Display) -> Failure {
    failure(ErrorCode::Internal, e.to_string())
}

fn db_fail(e: crate::persistence::DbError) -> Failure {
    let e = IpcError::from(e);
    failure(e.code, e.message)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DatabaseMode {
    #[default]
    Shared,
    Copy,
    Fresh,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeRequest {
    pub project_id: String,
    /// A branch name; with `path`, ignored (the worktree's own branch counts).
    #[serde(default)]
    pub branch: String,
    /// Create the branch from the project's current commit.
    #[serde(default)]
    pub create_branch: bool,
    /// Set up this worktree, made outside Devluma, instead of adding one.
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub database: DatabaseMode,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreePlan {
    pub folder: String,
    pub branch: String,
    /// `None` when the project has no site to copy.
    pub domain: Option<String>,
    /// "shop on MariaDB": the database `.env` names, when Devluma can copy it.
    pub database: Option<String>,
    /// What the worktree would use with the chosen mode.
    pub new_database: Option<String>,
    pub steps: Vec<String>,
    pub notes: Vec<String>,
    pub problems: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeView {
    pub path: String,
    pub branch: Option<String>,
    /// Its folder is gone.
    pub missing: bool,
    /// Set when it's a Devluma project.
    pub project_id: Option<String>,
    pub project_name: Option<String>,
    pub url: Option<String>,
    /// Set up as a worktree by Devluma (so Devluma can remove it).
    pub managed: bool,
    pub own_database: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeOverview {
    pub git_installed: bool,
    /// The project folder is the top of a git repository (or one of its worktrees).
    pub repository: bool,
    /// Set when this project is itself a worktree Devluma set up.
    pub parent_id: Option<String>,
    pub parent_name: Option<String>,
    pub worktrees: Vec<WorktreeView>,
    /// Branches that aren't checked out anywhere, newest first.
    pub branches: Vec<String>,
    pub problem: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemovalPlan {
    pub folder: String,
    pub branch: Option<String>,
    /// Uncommitted changes, new files included. `None` when git couldn't tell.
    pub changes: Option<usize>,
    /// Commits made without a branch may be lost.
    pub detached: bool,
    pub database: Option<String>,
    pub needs_confirmation: bool,
}

// ---- names ------------------------------------------------------------------------------

/// "feature/Login Page" → "feature-login-page"; short enough for a part of a domain name.
pub fn slug(branch: &str) -> String {
    let mut s = String::new();
    for c in branch.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            s.push(c);
        } else if !s.is_empty() && !s.ends_with('-') {
            s.push('-');
        }
    }
    s.truncate(40);
    let s = s.trim_end_matches('-');
    if s.is_empty() {
        "worktree".into()
    } else {
        s.into()
    }
}

fn database_name(base: &str, slug: &str) -> String {
    let tail = slug.replace('-', "_");
    let keep = 63usize.saturating_sub(tail.len() + 1);
    let base: String = base.chars().take(keep).collect();
    format!("{base}_{tail}")
}

fn same_path(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        let p = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        simplify(&p)
            .display()
            .to_string()
            .trim_end_matches('\\')
            .to_lowercase()
    };
    norm(a) == norm(b)
}

// ---- .env -------------------------------------------------------------------------------

/// The value of `key`: the last assignment that isn't commented out, without quotes.
fn env_get(text: &str, key: &str) -> Option<String> {
    text.lines()
        .filter_map(|l| assignment(l, key))
        .next_back()
        .map(|v| {
            let v = v.trim();
            for q in ['"', '\''] {
                if let Some(rest) = v.strip_prefix(q)
                    && let Some((inner, _)) = rest.split_once(q)
                {
                    return inner.to_owned();
                }
            }
            v.split(" #").next().unwrap_or(v).trim().to_owned()
        })
}

fn assignment<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let l = line.trim_start();
    let l = l.strip_prefix("export ").unwrap_or(l);
    let (k, v) = l.split_once('=')?;
    (k.trim() == key).then_some(v)
}

/// Replaces every assignment of `key`, or adds one at the end. Other lines stay as they are.
fn env_set(text: &str, key: &str, value: &str) -> String {
    let plain = value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"_-./:,".contains(&b));
    let line = if plain {
        format!("{key}={value}")
    } else {
        format!("{key}=\"{value}\"")
    };
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut found = false;
    let mut out: Vec<String> = text
        .lines()
        .map(|l| {
            if assignment(l, key).is_some() {
                found = true;
                line.clone()
            } else {
                l.to_owned()
            }
        })
        .collect();
    if !found {
        out.push(line);
    }
    out.join(eol) + eol
}

/// Replaces `from` where it stands as a whole host name (`shop.test`, `.shop.test`, with a
/// port or path after it), not inside another name.
fn replace_host(value: &str, from: &str, to: &str) -> String {
    let part = |c: char| c.is_ascii_alphanumeric() || c == '-';
    let mut out = String::new();
    let mut rest = value;
    while let Some(i) = rest.find(from) {
        let (before, after) = (&rest[..i], &rest[i + from.len()..]);
        // `admin.shop.test` is another address; a lone leading dot is a cookie domain.
        let head = before.chars().next_back();
        let sub = head == Some('.') && before.trim_end_matches('.').ends_with(part);
        let whole = !head.is_some_and(part)
            && !sub
            && !after.starts_with(part)
            && !(after.starts_with('.') && after[1..].starts_with(part));
        out.push_str(before);
        out.push_str(if whole { to } else { from });
        rest = after;
    }
    out + rest
}

struct Address<'a> {
    old_domain: &'a str,
    new_domain: &'a str,
    url: &'a str,
}

/// The project's `.env` for a worktree: its own addresses and prefixes, so two checkouts
/// don't share sessions, cache or queues. Everything else stays the same.
fn worktree_env(text: &str, slug: &str, address: Option<&Address<'_>>, laravel: bool) -> String {
    let mut out = text.to_owned();
    if let Some(a) = address {
        for key in [
            "APP_URL",
            "ASSET_URL",
            "SESSION_DOMAIN",
            "SANCTUM_STATEFUL_DOMAINS",
            "REVERB_HOST",
            "VITE_REVERB_HOST",
            "VITE_APP_URL",
        ] {
            if let Some(old) = env_get(&out, key) {
                let new = replace_host(&old, a.old_domain, a.new_domain);
                if new != old {
                    out = env_set(&out, key, &new);
                }
            }
        }
        // `http://localhost`, or another port or scheme than the new site has.
        if env_get(&out, "APP_URL").is_some() {
            out = env_set(&out, "APP_URL", a.url);
        }
    }
    if laravel {
        let id = slug.replace('-', "_");
        for (key, value) in [
            ("SESSION_COOKIE", format!("{id}_session")),
            ("CACHE_PREFIX", format!("{id}_cache_")),
            ("REDIS_PREFIX", format!("{id}_database_")),
            ("HORIZON_PREFIX", format!("{id}_horizon:")),
        ] {
            out = env_set(&out, key, &value);
        }
    }
    out
}

/// The database `.env` names, when Devluma can copy it or make another.
#[derive(Debug, Clone, PartialEq, Eq)]
enum EnvDatabase {
    Server {
        service_id: String,
        service_name: String,
        name: String,
    },
    /// Laravel's SQLite file (absolute).
    Sqlite(PathBuf),
}

impl EnvDatabase {
    fn label(&self) -> String {
        match self {
            Self::Server {
                service_name, name, ..
            } => format!("{name} on {service_name}"),
            Self::Sqlite(p) => p
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
        }
    }
}

fn env_database(db: &Database, root: &Path, env: &str) -> Option<EnvDatabase> {
    let set = |k: &str| env_get(env, k).filter(|v| !v.is_empty());
    // A URL overrides the separate settings; Devluma doesn't rewrite it.
    if set("DB_URL").is_some() || set("DATABASE_URL").is_some() {
        return None;
    }
    let connection = set("DB_CONNECTION")?;
    let engines: &[Engine] = match connection.as_str() {
        "sqlite" => {
            let file = match set("DB_DATABASE") {
                Some(p) if Path::new(&p).is_absolute() => PathBuf::from(p),
                Some(_) => return None,
                None => root.join("database").join("database.sqlite"),
            };
            return file.is_file().then_some(EnvDatabase::Sqlite(file));
        }
        "mysql" | "mariadb" => &[Engine::Mariadb, Engine::Mysql],
        "pgsql" => &[Engine::Postgresql],
        _ => return None,
    };
    let host = set("DB_HOST").unwrap_or_else(|| "127.0.0.1".into());
    if host != "127.0.0.1" && host != "localhost" {
        return None;
    }
    let port: i64 = match set("DB_PORT") {
        Some(p) => p.parse().ok()?,
        None if connection == "pgsql" => 5432,
        None => 3306,
    };
    let name = set("DB_DATABASE")?;
    super::databases::check_db_name(&name).ok()?;
    let svc =
        db.read(services::list).ok()?.into_iter().find(|s| {
            s.port == Some(port) && Engine::of(s).is_some_and(|e| engines.contains(&e))
        })?;
    Some(EnvDatabase::Server {
        service_id: svc.id,
        service_name: svc.instance_name,
        name,
    })
}

fn read_env(root: &Path) -> Option<String> {
    let file = root.join(".env");
    let meta = std::fs::metadata(&file).ok()?;
    (meta.is_file() && meta.len() <= MAX_ENV)
        .then(|| std::fs::read_to_string(&file).ok())
        .flatten()
}

// ---- service ----------------------------------------------------------------------------

pub struct WorktreeService {
    pub db: Arc<Database>,
    pub paths: DataPaths,
    pub sink: Arc<dyn ProgressSink>,
    pub tasks: Arc<Tasks>,
    pub sites: Arc<SiteService>,
    pub databases: Arc<DatabaseService>,
    pub probe: Arc<dyn ExecutableProbe>,
}

/// Everything the operation needs, decided up front; the preview shows the same.
struct Resolved {
    plan: WorktreePlan,
    parent: Project,
    folder: PathBuf,
    slug: String,
    create_branch: bool,
    /// The worktree exists already (made outside Devluma).
    adopt: bool,
    site: Option<SiteView>,
    /// `.env` to write; `None` when the project has none or the worktree has its own.
    env: Option<String>,
    database: Option<EnvDatabase>,
    mode: DatabaseMode,
    laravel: bool,
}

/// What a run made before the project was registered, so a failure can take it back.
#[derive(Default)]
struct Made {
    folder: bool,
    branch: bool,
    env: bool,
    database: Option<(String, String)>,
    sqlite: Option<PathBuf>,
}

impl WorktreeService {
    fn project(&self, id: &str) -> Result<Project, Failure> {
        self.db.read(|c| project_rows::get(c, id)).map_err(db_fail)
    }

    fn git() -> Result<Git, Failure> {
        Git::find()
            .ok_or_else(|| invalid("Git isn't installed. Install Git for Windows, then try again."))
    }

    /// The worktrees of the repository whose top folder (or worktree) `root` is.
    fn repository(git: &Git, root: &Path) -> Option<Vec<Worktree>> {
        let list = git.worktrees(root).ok()?;
        list.iter()
            .any(|w| same_path(&w.path, root))
            .then_some(list)
    }

    pub fn overview(&self, project_id: &str) -> Result<WorktreeOverview, IpcError> {
        let project = self.db.read(|c| project_rows::get(c, project_id))?;
        let (parent, all, own) = self.db.read(|c| {
            let own = rows::find(c, project_id)?;
            let parent = match &own {
                Some(w) => Some(project_rows::get(c, &w.parent_project_id)?),
                None => None,
            };
            Ok((parent, project_rows::list(c)?, own.is_some()))
        })?;
        let mut view = WorktreeOverview {
            git_installed: true,
            repository: false,
            parent_id: parent.as_ref().map(|p| p.id.clone()),
            parent_name: parent.map(|p| p.name),
            worktrees: Vec::new(),
            branches: Vec::new(),
            problem: None,
        };
        let root = Path::new(&project.root_path);
        // `.git` is a folder, or a file in a worktree.
        if !root.join(".git").exists() {
            return Ok(view);
        }
        let Some(git) = Git::find() else {
            view.git_installed = false;
            return Ok(view);
        };
        let list = match git.worktrees(root) {
            Ok(l) => l,
            Err(e) => {
                view.repository = true;
                view.problem = Some(e);
                return Ok(view);
            }
        };
        view.repository = list.iter().any(|w| same_path(&w.path, root));
        if !view.repository || own {
            return Ok(view);
        }
        let used: Vec<String> = list.iter().filter_map(|w| w.branch.clone()).collect();
        view.branches = git.branches(root).unwrap_or_default();
        view.branches.retain(|b| !used.contains(b));
        let sites = self.sites.list()?;
        for w in list.iter().filter(|w| !w.bare && !same_path(&w.path, root)) {
            let project = all
                .iter()
                .find(|p| same_path(Path::new(&p.root_path), &w.path));
            let row = match project {
                Some(p) => self.db.read(|c| rows::find(c, &p.id))?,
                None => None,
            };
            let site = project.and_then(|p| sites.iter().find(|s| s.site.project_id == p.id));
            view.worktrees.push(WorktreeView {
                path: w.path.display().to_string(),
                branch: w.branch.clone(),
                missing: !w.path.is_dir(),
                project_id: project.map(|p| p.id.clone()),
                project_name: project.map(|p| p.name.clone()),
                url: site.map(|s| s.https_url.clone().unwrap_or_else(|| s.url.clone())),
                managed: row.is_some(),
                own_database: row.and_then(|r| r.database_name),
            });
        }
        Ok(view)
    }

    fn resolve(&self, req: &WorktreeRequest) -> Result<Resolved, Failure> {
        let parent = self.project(&req.project_id)?;
        let root = PathBuf::from(&parent.root_path);
        let git = Self::git()?;
        let list = Self::repository(&git, &root)
            .ok_or_else(|| invalid("This project's folder isn't the top of a git repository."))?;
        if self
            .db
            .read(|c| rows::find(c, &parent.id))
            .map_err(db_fail)?
            .is_some()
        {
            return Err(invalid(
                "This project is a worktree itself. Add worktrees from the project it came from.",
            ));
        }
        let mut problems: Vec<String> = Vec::new();
        let mut notes: Vec<String> = Vec::new();
        let (branch, folder, adopt) = match &req.path {
            Some(path) => {
                let w = list
                    .iter()
                    .skip(1)
                    .find(|w| same_path(&w.path, Path::new(path)))
                    .ok_or_else(|| invalid("Git doesn't list a worktree in that folder."))?;
                if !w.path.is_dir() {
                    return Err(invalid("That worktree's folder is gone."));
                }
                let name = w.branch.clone().unwrap_or_else(|| {
                    w.path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned()
                });
                (name, w.path.clone(), true)
            }
            None => {
                let branch = req.branch.trim().to_owned();
                if branch.is_empty() {
                    problems.push("Enter a branch name.".into());
                } else if !git.valid_branch_name(&root, &branch) {
                    problems.push(format!("Git doesn't allow \"{branch}\" as a branch name."));
                } else {
                    let known = git.branches(&root).map_err(internal)?;
                    let exists = known.contains(&branch);
                    if req.create_branch && exists {
                        problems.push(format!("There is already a branch named {branch}."));
                    } else if !req.create_branch && !exists {
                        problems.push(format!("There's no branch named {branch}."));
                    } else if list.iter().any(|w| w.branch.as_ref() == Some(&branch)) {
                        problems.push(format!("{branch} is already checked out."));
                    }
                }
                let base = root.file_name().unwrap_or_default().to_string_lossy();
                let folder = self.paths.www.join(format!("{base}-{}", slug(&branch)));
                if !branch.is_empty() && folder.exists() {
                    problems.push(format!("{} exists already.", folder.display()));
                }
                (branch, folder, false)
            }
        };
        if adopt
            && self
                .db
                .read(project_rows::list)
                .map_err(db_fail)?
                .iter()
                .any(|p| same_path(Path::new(&p.root_path), &folder))
        {
            problems.push("That folder is already a project.".into());
        }

        let slug = slug(&branch);
        let detected = projects::detect(&root);
        let laravel = detected.kind == Some("laravel");
        let site = self
            .sites
            .list()
            .map_err(|e| failure(e.code, e.message))?
            .into_iter()
            .filter(|s| s.site.project_id == parent.id)
            .min_by(|a, b| a.site.created_at.cmp(&b.site.created_at));
        let site = match site {
            Some(s)
                if s.site.proxy_port.is_some() && s.node_app.is_none() && s.octane.is_none() =>
            {
                notes.push(format!(
                    "No site: {} passes requests to an app you start yourself, so a second address would show the same app.",
                    s.site.domain
                ));
                None
            }
            None => {
                notes.push("No site: this project has none to copy.".into());
                None
            }
            s => s,
        };
        let domain = site.as_ref().map(|s| format!("{slug}.{}", s.site.domain));
        if let Some(d) = &domain {
            if let Err(e) = domain_name::check(d) {
                problems.push(e);
            } else if self
                .db
                .read(crate::persistence::sites::list)
                .map_err(db_fail)?
                .iter()
                .any(|s| s.names().contains(d))
            {
                problems.push(format!("{d} is already used by another site."));
            }
        }

        let own_env = adopt && folder.join(".env").exists();
        let env = if own_env {
            notes.push("Its .env stays as it is, so check the address and database in it.".into());
            None
        } else {
            read_env(&root)
        };
        let database = env
            .as_deref()
            .and_then(|e| env_database(&self.db, &root, e));
        let mode = match &database {
            Some(_) => req.database,
            None => {
                if req.database != DatabaseMode::Shared {
                    problems.push(
                        "Devluma can't make a database here: .env doesn't name one on a Devluma server or a SQLite file."
                            .into(),
                    );
                }
                DatabaseMode::Shared
            }
        };
        let new_database = match (&database, mode) {
            (Some(EnvDatabase::Server { name, .. }), DatabaseMode::Copy | DatabaseMode::Fresh) => {
                Some(database_name(name, &slug))
            }
            _ => None,
        };
        if root.join("wp-config.php").is_file() || root.join("wp-includes").is_dir() {
            notes.push(
                "WordPress keeps its address in the database, so this copy will send you to the project's own site until you change that."
                    .into(),
            );
        }

        let at = |f: &str| root.join(f).is_file();
        let mut steps = Vec::new();
        if !adopt {
            steps.push(if req.create_branch {
                format!("Create the branch {branch} and check it out")
            } else {
                format!("Check out {branch}")
            });
        }
        if env.is_some() {
            steps.push("Copy .env with its own addresses and prefixes".into());
        }
        match mode {
            DatabaseMode::Shared => {}
            DatabaseMode::Copy => steps.push("Copy the database".into()),
            DatabaseMode::Fresh => steps.push("Create an empty database".into()),
        }
        if at("composer.json") {
            // Known now, and without its packages the copy wouldn't open.
            if let Err(f) = self.composer_tool(&parent) {
                problems.push(f.message);
            }
            steps.push("Install Composer packages".into());
        }
        if at("package.json") {
            if let Err(f) = self.node_dir(&parent) {
                notes.push(format!(
                    "Node.js packages won't be installed: {}",
                    f.message
                ));
            }
            steps.push("Install Node.js packages".into());
        }
        if laravel && mode != DatabaseMode::Shared {
            steps.push("Run migrations".into());
        }
        if let Some(d) = &domain {
            steps.push(format!("Create the site {d}"));
        }
        Ok(Resolved {
            plan: WorktreePlan {
                folder: folder.display().to_string(),
                branch,
                domain,
                database: database.as_ref().map(EnvDatabase::label),
                new_database,
                steps,
                notes,
                problems,
            },
            parent,
            folder,
            slug,
            create_branch: req.create_branch && !adopt,
            adopt,
            site,
            env,
            database,
            mode,
            laravel,
        })
    }

    pub fn preview(&self, req: &WorktreeRequest) -> Result<WorktreePlan, IpcError> {
        self.resolve(req)
            .map(|r| r.plan)
            .map_err(|e| IpcError::new(e.code, e.message, false))
    }

    /// Runs `work` in the background as a cancellable operation on `target`.
    fn spawn(
        self: &Arc<Self>,
        kind: &'static str,
        project_id: &str,
        target: &str,
        work: impl FnOnce(&Self, &str, &AtomicBool) -> Result<(), Failure> + Send + 'static,
    ) -> Result<(String, tauri::async_runtime::JoinHandle<()>), IpcError> {
        let busy = || {
            IpcError::new(
                ErrorCode::ValidationError,
                "Something is already running for this folder.",
                false,
            )
        };
        if self.tasks.busy(target) {
            return Err(busy());
        }
        let journal = Journal::new(&self.db, self.sink.as_ref());
        let op = journal.start(&NewOperation {
            operation_type: kind,
            target_type: Some("project"),
            target_id: Some(project_id),
        })?;
        let Some(cancel) = self.tasks.register(&op.id, target) else {
            let _ = journal.fail(&op.id, ErrorCode::ValidationError, "Already running.");
            return Err(busy());
        };
        let (me, id) = (Arc::clone(self), op.id.clone());
        let handle = tauri::async_runtime::spawn_blocking(move || {
            let journal = Journal::new(&me.db, me.sink.as_ref());
            let _ = journal.running(&id);
            let result = work(&me, &id, &cancel);
            let _ = match result {
                Ok(()) => journal.succeed(&id),
                Err(_) if cancel.load(Ordering::SeqCst) => journal.cancel(&id),
                Err(f) => journal.fail(&id, f.code, &f.message),
            };
            me.tasks.finish(&id);
        });
        Ok((op.id, handle))
    }

    /// Sets the worktree up in the background.
    pub fn start(
        self: &Arc<Self>,
        req: &WorktreeRequest,
    ) -> Result<(String, tauri::async_runtime::JoinHandle<()>), IpcError> {
        let r = self
            .resolve(req)
            .map_err(|e| IpcError::new(e.code, e.message, false))?;
        if !r.plan.problems.is_empty() {
            return Err(IpcError::new(
                ErrorCode::ValidationError,
                r.plan.problems.join(" "),
                false,
            ));
        }
        let (project, target) = (r.parent.id.clone(), r.plan.folder.clone());
        self.spawn(SETUP, &project, &target, move |me, op, cancel| {
            me.set_up(op, &r, cancel)
        })
    }

    fn set_up(&self, op: &str, r: &Resolved, cancel: &AtomicBool) -> Result<(), Failure> {
        let git = Self::git()?;
        let mut made = Made::default();
        let project = match self.create(op, &git, r, cancel, &mut made) {
            Ok(p) => p,
            Err(f) => {
                self.undo(op, &git, r, &made);
                return Err(f);
            }
        };
        self.finish(op, r, &project, cancel)
    }

    fn step(&self, op: &str, text: &str, cancel: &AtomicBool) -> Result<(), Failure> {
        if cancel.load(Ordering::SeqCst) {
            return Err(invalid("Cancelled."));
        }
        let _ = Journal::new(&self.db, self.sink.as_ref()).progress(op, text, None, None);
        Ok(())
    }

    /// Checkout, `.env`, database and project: all or nothing.
    fn create(
        &self,
        op: &str,
        git: &Git,
        r: &Resolved,
        cancel: &AtomicBool,
        made: &mut Made,
    ) -> Result<Project, Failure> {
        let root = Path::new(&r.parent.root_path);
        if !r.adopt {
            self.step(op, &format!("Checking out {}", r.plan.branch), cancel)?;
            // Set first: git may fail halfway. Both were free when this was planned.
            made.folder = true;
            made.branch = r.create_branch;
            if r.folder.exists() {
                *made = Made::default();
                return Err(invalid(format!("{} exists already.", r.folder.display())));
            }
            git.add(root, &r.folder, &r.plan.branch, r.create_branch)
                .map_err(|e| failure(ErrorCode::ProcessExited, format!("Git said: {e}")))?;
        }
        let mut row = WorktreeRow {
            project_id: new_id(),
            parent_project_id: r.parent.id.clone(),
            database_service_id: None,
            database_name: None,
        };
        // A repository that tracks its .env already has one here; that one counts.
        let target = r.folder.join(".env");
        if let Some(text) = r.env.as_ref().filter(|_| !target.exists()) {
            self.step(op, "Preparing .env", cancel)?;
            let mut env = {
                let url = r.site.as_ref().zip(r.plan.domain.as_ref()).map(|(s, d)| {
                    let old = s.https_url.as_deref().unwrap_or(&s.url);
                    (
                        s.site.domain.as_str(),
                        d.as_str(),
                        replace_host(old, &s.site.domain, d)
                            .trim_end_matches('/')
                            .to_owned(),
                    )
                });
                worktree_env(
                    text,
                    &r.slug,
                    url.as_ref()
                        .map(|(old, new, url)| Address {
                            old_domain: old,
                            new_domain: new,
                            url,
                        })
                        .as_ref(),
                    r.laravel,
                )
            };
            match (&r.database, r.mode) {
                (
                    Some(EnvDatabase::Server {
                        service_id, name, ..
                    }),
                    DatabaseMode::Copy | DatabaseMode::Fresh,
                ) => {
                    let new = r.plan.new_database.clone().unwrap_or_default();
                    self.databases.ensure_running(service_id)?;
                    if r.mode == DatabaseMode::Copy {
                        self.step(op, &format!("Copying the database {name}"), cancel)?;
                        self.databases.copy_database(service_id, name, &new)?;
                    } else {
                        self.step(op, &format!("Creating the database {new}"), cancel)?;
                        self.databases.create_database(service_id, &new)?;
                    }
                    made.database = Some((service_id.clone(), new.clone()));
                    row.database_service_id = Some(service_id.clone());
                    row.database_name = Some(new.clone());
                    env = env_set(&env, "DB_DATABASE", &new);
                }
                (Some(EnvDatabase::Sqlite(from)), mode) => {
                    let file = match mode {
                        // Without this, the worktree would look for a file of its own.
                        DatabaseMode::Shared => from.clone(),
                        _ => r.folder.join("database").join("database.sqlite"),
                    };
                    if mode != DatabaseMode::Shared {
                        self.step(op, "Preparing the SQLite database", cancel)?;
                        if file.exists() {
                            return Err(invalid(format!("{} exists already.", file.display())));
                        }
                        made.sqlite = Some(file.clone());
                        sqlite_file(from, &file, mode == DatabaseMode::Copy)?;
                    }
                    let path = file.display().to_string().replace('\\', "/");
                    env = env_set(&env, "DB_DATABASE", &path);
                }
                _ => {}
            }
            made.env = true;
            std::fs::write(&target, env).map_err(internal)?;
        }
        self.step(op, "Adding the project", cancel)?;
        self.register(r, &row)
    }

    /// The project, with its parent's version pins and services.
    fn register(&self, r: &Resolved, row: &WorktreeRow) -> Result<Project, Failure> {
        let root = simplify(&std::fs::canonicalize(&r.folder).map_err(internal)?)
            .display()
            .to_string();
        self.db
            .write(|c| {
                let project = project_rows::create_with_id(
                    c,
                    &row.project_id,
                    &ProjectFields {
                        name: format!("{} ({})", r.parent.name, r.plan.branch),
                        root_path: root,
                        project_type: r.parent.project_type.clone(),
                        ..Default::default()
                    },
                )?;
                for pin in project_rows::list_pins(c, &r.parent.id)? {
                    project_rows::pin_runtime(c, &project.id, &pin.package_installation_id)?;
                }
                let services = project_rows::service_ids(c, &r.parent.id)?;
                project_rows::set_service_ids(c, &project.id, &services)?;
                rows::insert(c, row)?;
                Ok(project)
            })
            .map_err(db_fail)
    }

    fn undo(&self, op: &str, git: &Git, r: &Resolved, made: &Made) {
        let mut left: Vec<String> = Vec::new();
        if let Some((service, name)) = &made.database
            && self.databases.drop_new_database(service, name).is_err()
        {
            left.push(format!("the database {name}"));
        }
        let root = Path::new(&r.parent.root_path);
        if made.folder {
            if r.folder.exists() && std::fs::remove_dir_all(&r.folder).is_err() {
                left.push(r.folder.display().to_string());
            }
            // Fails when git never got as far as adding it, which is fine.
            let _ = git.forget(root, &r.folder);
            if made.branch {
                let _ = git.delete_new_branch(root, &r.plan.branch);
            }
        } else {
            if let Some(f) = &made.sqlite {
                let _ = std::fs::remove_file(f);
            }
            if made.env {
                let _ = std::fs::remove_file(r.folder.join(".env"));
            }
        }
        if !left.is_empty() {
            let _ = Journal::new(&self.db, self.sink.as_ref()).event(
                op,
                EventLevel::Warn,
                &format!("Couldn't take back {}", left.join(" and ")),
                &serde_json::json!({}),
            );
        }
    }

    /// Packages, migrations and the site. The project stays whatever happens here.
    fn finish(
        &self,
        op: &str,
        r: &Resolved,
        project: &Project,
        cancel: &AtomicBool,
    ) -> Result<(), Failure> {
        let mut problems: Vec<String> = Vec::new();
        let mut note = |what: &str, result: Result<(), Failure>| {
            if let Err(f) = result {
                problems.push(format!("{what}: {}", f.message));
            }
        };
        let root = &r.folder;
        let has = |f: &str| root.join(f).is_file();
        let mut packages = true;
        if has("composer.json") {
            self.step(op, "Installing Composer packages", cancel)?;
            let result = self.composer_install(op, project, cancel);
            packages = result.is_ok();
            note("Composer packages", result);
        }
        if has("package.json") {
            self.step(op, "Installing Node.js packages", cancel)?;
            let result = self.node_install(op, project, cancel);
            let ok = result.is_ok();
            note("Node.js packages", result);
            // A Laravel page without its built assets is an error page.
            let builds = super::supervisor::node_app::scripts(root).contains_key("build");
            if ok && r.laravel && builds {
                self.step(op, "Building assets", cancel)?;
                note(
                    "npm run build",
                    self.npm(op, project, &["run", "build"], cancel),
                );
            }
        }
        if r.laravel && packages && has("artisan") {
            if r.mode != DatabaseMode::Shared && r.database.is_some() {
                self.step(op, "Running migrations", cancel)?;
                note(
                    "Migrations",
                    self.artisan(op, project, &["migrate", "--force"], cancel),
                );
            }
            if Path::new(&r.parent.root_path)
                .join(r"public\storage")
                .exists()
            {
                self.step(op, "Linking the storage folder", cancel)?;
                note(
                    "Storage link",
                    self.artisan(op, project, &["storage:link"], cancel),
                );
            }
        }
        if let (Some(site), Some(domain)) = (&r.site, &r.plan.domain) {
            self.step(op, &format!("Creating the site {domain}"), cancel)?;
            let result = if packages || site.octane.is_none() {
                self.create_site(op, r, site, domain, project)
            } else {
                Err(invalid("Laravel Octane needs the Composer packages first."))
            };
            note("Site", result);
        }
        if cancel.load(Ordering::SeqCst) {
            return Err(invalid("Cancelled."));
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(failure(
                ErrorCode::ProcessExited,
                format!(
                    "{} was added, but not everything worked. {}",
                    project.name,
                    problems.join(" ")
                ),
            ))
        }
    }

    fn create_site(
        &self,
        op: &str,
        r: &Resolved,
        site: &SiteView,
        domain: &str,
        project: &Project,
    ) -> Result<(), Failure> {
        // The same folder inside the worktree ("public"); detected again when it's elsewhere.
        let document_root = Path::new(&site.site.document_root)
            .strip_prefix(&r.parent.root_path)
            .ok()
            .map(|sub| Path::new(&project.root_path).join(sub))
            .filter(|p| p.is_dir())
            .map(|p| p.display().to_string().trim_end_matches('\\').to_owned());
        self.sites.apply_within(
            op,
            &SiteRequest {
                site_id: None,
                project_id: project.id.clone(),
                domain: domain.to_owned(),
                web_server_service_id: site.site.web_server_service_id.clone(),
                use_php: site.php_version.is_some()
                    || site.embedded_php.is_some()
                    || site.octane.is_some(),
                document_root,
                manage_hosts: site.site.hosts_managed,
                expected_hosts_sha256: None,
                https: site.site.ssl_enabled,
                aliases: Vec::new(),
                proxy_port: None,
                node_script: site.node_app.as_ref().map(|n| n.script.clone()),
                reverb: site.reverb.is_some(),
                octane: site.octane.is_some(),
                hosts_by_caller: false,
            },
        )
    }

    // ---- commands in the worktree ----

    /// Runs one fixed command in the project folder, with its PHP and Node.js on PATH.
    #[allow(clippy::too_many_arguments)]
    fn command(
        &self,
        op: &str,
        project: &Project,
        label: &'static str,
        program: Option<&Path>,
        script: &Path,
        args: Vec<OsString>,
        cancel: &AtomicBool,
    ) -> Result<(), Failure> {
        let (php, node) = self
            .db
            .read(|c| {
                Ok((
                    runtime::effective(c, Some(&project.id), "php")?,
                    runtime::effective(c, Some(&project.id), "node")?,
                ))
            })
            .map_err(db_fail)?;
        let php_exe = php
            .as_ref()
            .map(|p| Path::new(&p.install_path).join("php.exe"));
        let interpreter = program
            .map(Path::to_path_buf)
            .or_else(|| php_exe.clone())
            .ok_or_else(|| invalid("This project has no PHP version."))?;
        let mut env = composer::env(&self.paths);
        env.extend(node_tools::env(&self.paths));
        // Their output is shown as plain text.
        env.push(("NO_COLOR".into(), "1".into()));
        env.extend(ca_bundle::env(
            &self.paths,
            php.as_ref().map(|p| Path::new(&p.install_path)),
        ));
        let mut full = args;
        if program.is_some() {
            full.insert(0, script.into());
        }
        let journal = Journal::new(&self.db, self.sink.as_ref());
        let id = new_id();
        composer::run(
            composer::Run {
                php_exe: php_exe.as_deref().unwrap_or(&interpreter),
                phar: script,
                args: full,
                cwd: Path::new(&project.root_path),
                // One log per command, next to Composer's own.
                log: &composer::log_path(&self.paths, &id),
                timeout: STEP_TIMEOUT,
                cancel,
                env,
                program,
                label: Some(label),
                extra_path: node
                    .iter()
                    .map(|n| PathBuf::from(n.install_path.trim_end_matches('\\')))
                    .collect(),
            },
            |line| {
                let _ = journal.progress(op, line, None, None);
            },
        )
        .map_err(|e| match e {
            RunError::Cancelled => invalid("Cancelled."),
            RunError::Failed(m) => failure(ErrorCode::ProcessExited, m),
        })
    }

    /// Composer for a project, checked: installed, with a PHP version it can run on.
    fn composer_tool(&self, project: &Project) -> Result<PathBuf, Failure> {
        let (tool, php) = self
            .db
            .read(|c| {
                Ok((
                    composer::find(c, Some(&project.id))?,
                    runtime::effective(c, Some(&project.id), "php")?,
                ))
            })
            .map_err(db_fail)?;
        let php = php.ok_or_else(|| invalid("This project has no PHP version."))?;
        let tool = tool.ok_or_else(|| {
            invalid("Composer isn't installed. Install it on the Runtimes & Packages page.")
        })?;
        // What Composer needs itself, and what it would refuse to install the packages without.
        let needed = super::ext_requirements::of_project(Path::new(&project.root_path));
        let mut wanted: Vec<&str> = composer::EXTENSIONS.to_vec();
        wanted.extend(needed.keys().map(String::as_str));
        wanted.sort_unstable();
        wanted.dedup();
        let missing =
            composer::missing_extensions(&*self.probe, Path::new(&php.install_path), &wanted)
                .map_err(internal)?;
        if !missing.is_empty() {
            return Err(invalid(format!(
                "Turn on these PHP {} extensions first: {}.",
                php.version,
                missing.join(", ")
            )));
        }
        Ok(Path::new(&tool.install_path).join(composer::PHAR))
    }

    fn composer_install(
        &self,
        op: &str,
        project: &Project,
        cancel: &AtomicBool,
    ) -> Result<(), Failure> {
        self.command(
            op,
            project,
            "Composer",
            None,
            &self.composer_tool(project)?,
            ["install", "--no-interaction", "--no-ansi"]
                .map(OsString::from)
                .into(),
            cancel,
        )
    }

    fn artisan(
        &self,
        op: &str,
        project: &Project,
        args: &[&str],
        cancel: &AtomicBool,
    ) -> Result<(), Failure> {
        let mut all: Vec<OsString> = args.iter().map(Into::into).collect();
        all.extend(["--no-interaction".into(), "--no-ansi".into()]);
        self.command(
            op,
            project,
            "Artisan",
            None,
            &Path::new(&project.root_path).join("artisan"),
            all,
            cancel,
        )
    }

    fn node_dir(&self, project: &Project) -> Result<(String, PathBuf), Failure> {
        self.db
            .read(|c| runtime::effective(c, Some(&project.id), "node"))
            .map_err(db_fail)?
            .map(|n| (n.installation_id, PathBuf::from(n.install_path)))
            .ok_or_else(|| invalid("This project has no Node.js version."))
    }

    fn npm(
        &self,
        op: &str,
        project: &Project,
        args: &[&str],
        cancel: &AtomicBool,
    ) -> Result<(), Failure> {
        let (_, dir) = self.node_dir(project)?;
        self.command(
            op,
            project,
            "npm",
            Some(&dir.join("node.exe")),
            &dir.join(r"node_modules\npm\bin\npm-cli.js"),
            args.iter().map(Into::into).collect(),
            cancel,
        )
    }

    /// With the package manager whose lock file the project has.
    fn node_install(
        &self,
        op: &str,
        project: &Project,
        cancel: &AtomicBool,
    ) -> Result<(), Failure> {
        let root = Path::new(&project.root_path);
        let (id, dir) = self.node_dir(project)?;
        let other = if root.join("pnpm-lock.yaml").is_file() {
            Some((PackageManager::Pnpm, "pnpm", "pnpm.js"))
        } else if root.join("yarn.lock").is_file() {
            Some((PackageManager::Yarn, "Yarn", "yarn.js"))
        } else {
            None
        };
        let Some((manager, label, script)) = other else {
            // Without a lock file in the project, don't leave a new one behind as a change.
            let args: &[&str] = if root.join("package-lock.json").is_file() {
                &["ci", "--no-audit", "--no-fund"]
            } else {
                &["install", "--no-package-lock", "--no-audit", "--no-fund"]
            };
            return self.npm(op, project, args, cancel);
        };
        if !node_tools::status_of(&id, &dir).enabled.contains(&manager) {
            return Err(invalid(format!(
                "This project uses {label}, which isn't turned on for its Node.js version. Turn it on on the Runtimes & Packages page, then run {} install in the project's terminal.",
                manager.as_str()
            )));
        }
        self.command(
            op,
            project,
            label,
            Some(&dir.join("node.exe")),
            &dir.join(r"node_modules\corepack\dist").join(script),
            vec!["install".into()],
            cancel,
        )
    }

    // ---- removing ----

    fn managed(&self, project_id: &str) -> Result<(Project, Project, WorktreeRow), Failure> {
        self.db
            .read(|c| {
                let project = project_rows::get(c, project_id)?;
                let row = rows::find(c, project_id)?;
                let parent = match &row {
                    Some(r) => Some(project_rows::get(c, &r.parent_project_id)?),
                    None => None,
                };
                Ok((project, parent, row))
            })
            .map_err(db_fail)
            .and_then(|(p, parent, row)| {
                parent
                    .zip(row)
                    .map(|(parent, row)| (p, parent, row))
                    .ok_or_else(|| invalid("Devluma didn't set this project up as a worktree."))
            })
    }

    pub fn removal(&self, project_id: &str) -> Result<RemovalPlan, IpcError> {
        self.removal_plan(project_id)
            .map_err(|e| IpcError::new(e.code, e.message, false))
    }

    fn removal_plan(&self, project_id: &str) -> Result<RemovalPlan, Failure> {
        let (project, parent, row) = self.managed(project_id)?;
        let git = Self::git()?;
        let folder = PathBuf::from(&project.root_path);
        let list = git
            .worktrees(Path::new(&parent.root_path))
            .map_err(|e| failure(ErrorCode::ProcessExited, format!("Git said: {e}")))?;
        // Never delete a folder git doesn't know as an extra worktree of this repository.
        let known = list
            .iter()
            .skip(1)
            .find(|w| same_path(&w.path, &folder))
            .ok_or_else(|| {
                invalid(
                    "Git no longer lists this folder as a worktree, so Devluma won't delete it. Remove the project instead; its files stay.",
                )
            })?;
        let changes = if folder.is_dir() {
            git.changes(&folder).ok()
        } else {
            Some(0)
        };
        let detached = known.branch.is_none();
        Ok(RemovalPlan {
            folder: project.root_path,
            branch: known.branch.clone(),
            changes,
            detached,
            database: row.database_name,
            needs_confirmation: detached || changes != Some(0),
        })
    }

    /// Removes the worktree's site, own database, project and folder. The branch stays.
    pub fn remove(
        self: &Arc<Self>,
        project_id: &str,
        discard_changes: bool,
    ) -> Result<(String, tauri::async_runtime::JoinHandle<()>), IpcError> {
        let plan = self.removal(project_id)?;
        if plan.needs_confirmation && !discard_changes {
            return Err(IpcError::new(
                ErrorCode::ValidationError,
                "This worktree has changes that aren't committed to a branch. Confirm that they can be deleted.",
                false,
            ));
        }
        let (_, parent, _) = self
            .managed(project_id)
            .map_err(|e| IpcError::new(e.code, e.message, false))?;
        let id = project_id.to_owned();
        self.spawn(REMOVE, &parent.id, &plan.folder, move |me, op, cancel| {
            me.take_down(op, &id, discard_changes, cancel)
        })
    }

    fn take_down(
        &self,
        op: &str,
        project_id: &str,
        discard_changes: bool,
        cancel: &AtomicBool,
    ) -> Result<(), Failure> {
        let (_, parent, row) = self.managed(project_id)?;
        // Checked again: files may have changed since the dialog.
        let plan = self.removal_plan(project_id)?;
        if plan.needs_confirmation && !discard_changes {
            return Err(invalid("The worktree changed in the meantime. Try again."));
        }
        let git = Self::git()?;
        if let (Some(service), Some(name)) = (&row.database_service_id, &row.database_name) {
            self.step(op, &format!("Backing up the database {name}"), cancel)?;
            self.databases.ensure_running(service)?;
            if self.databases.database_exists(service, name)? == Some(true) {
                let label = format!("Before removing the worktree {}", plan.folder);
                self.databases.backup_within(service, name, &label, op)?;
            }
        }
        self.step(op, "Removing the site and project", cancel)?;
        self.sites
            .remove_project(project_id)
            .map_err(|e| failure(e.code, e.message))?;
        // From here on everything is attempted; what's left is named.
        let mut problems: Vec<String> = Vec::new();
        if let (Some(service), Some(name)) = (&row.database_service_id, &row.database_name)
            && self.databases.database_exists(service, name)? == Some(true)
            && let Err(f) = self.databases.drop_new_database(service, name)
        {
            problems.push(format!("The database {name} is still there: {}", f.message));
        }
        let _ = Journal::new(&self.db, self.sink.as_ref()).progress(
            op,
            "Deleting the folder",
            None,
            None,
        );
        let folder = PathBuf::from(&plan.folder);
        match delete_folder(&folder) {
            Ok(()) => {
                if let Err(e) = git.forget(Path::new(&parent.root_path), &folder) {
                    problems.push(format!("Git still lists the worktree: {e}"));
                }
            }
            Err(e) => problems.push(format!(
                "The project is gone, but {} couldn't be deleted ({e}). Close the programs that use it, then run git worktree remove.",
                folder.display()
            )),
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(failure(ErrorCode::Internal, problems.join(" ")))
        }
    }
}

/// Renames first, so a file in use leaves the whole folder as it was. `remove_dir_all`
/// deletes links, never what they point to.
fn delete_folder(folder: &Path) -> std::io::Result<()> {
    if !folder.exists() {
        return Ok(());
    }
    let mut name = folder.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".removing-{}", new_id()));
    let aside = folder.with_file_name(name);
    // A web server or app that was just stopped lets go of its files a moment later.
    let mut tries = 0;
    loop {
        match std::fs::rename(folder, &aside) {
            Ok(()) => break,
            Err(e) if tries >= 10 => return Err(e),
            Err(_) => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(300));
            }
        }
    }
    std::fs::remove_dir_all(&aside)
}

/// A consistent copy (also while the app writes to it), or an empty file.
fn sqlite_file(from: &Path, to: &Path, copy: bool) -> Result<(), Failure> {
    if let Some(dir) = to.parent() {
        std::fs::create_dir_all(dir).map_err(internal)?;
    }
    if !copy {
        return std::fs::write(to, b"").map_err(internal);
    }
    let conn = rusqlite::Connection::open_with_flags(
        from,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(internal)?;
    conn.execute("VACUUM INTO ?1", [to.display().to_string()])
        .map_err(|e| {
            failure(
                ErrorCode::Internal,
                format!("Couldn't copy the SQLite database: {e}"),
            )
        })?;
    Ok(())
}

#[cfg(test)]
mod tests;
