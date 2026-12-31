//! Project registration. Projects live in `<root>\www\<folder>`; Devluma creates the folder
//! when it doesn't exist yet but never writes into it, and removing a project never deletes
//! its files.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::domain::adapter::AdapterId;
use crate::error::{ErrorCode, IpcError};
use crate::persistence::Database;
use crate::persistence::projects::{self, Project, ProjectFields};
use crate::persistence::services::{self, ServiceInstance};
use crate::persistence::sites;
use crate::services::supervisor::Supervisor;
use crate::state::DataPaths;

fn invalid(msg: impl Into<String>) -> IpcError {
    IpcError::new(ErrorCode::ValidationError, msg, false)
}

use crate::security::paths::simplify;

/// Resolves a folder relative to `www\` (for example `shop` or `clients\shop`). Absolute
/// paths, `..` and Windows-hostile names are rejected.
pub(crate) fn project_dir(folder: &str, paths: &DataPaths) -> Result<PathBuf, IpcError> {
    let folder = folder.trim();
    let example = "Enter a folder inside www, for example my-app.";
    let dir = crate::security::paths::join_relative(&paths.www, folder).map_err(|e| match e {
        crate::security::paths::PathError::Invalid(why) => invalid(format!("{example} ({why})")),
        crate::security::paths::PathError::Escapes => invalid(example),
    })?;
    if dir == paths.www {
        return Err(invalid(example));
    }
    Ok(dir)
}

/// Registers `www\<folder>` as a project, creating the folder if it doesn't exist yet. An
/// existing folder (for example a cloned repository) is used as it is. `service_ids` are the
/// services the project uses ("Start all").
pub fn create(
    db: &Database,
    paths: &DataPaths,
    name: &str,
    folder: &str,
    service_ids: &[String],
) -> Result<Project, IpcError> {
    create_as(
        db,
        paths,
        &crate::persistence::new_id(),
        name,
        folder,
        service_ids,
    )
}

/// `create` with an id chosen up front (the app installer reports it before it's done).
pub fn create_as(
    db: &Database,
    paths: &DataPaths,
    id: &str,
    name: &str,
    folder: &str,
    service_ids: &[String],
) -> Result<Project, IpcError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(invalid("Enter a project name."));
    }
    let dir = project_dir(folder, paths)?;
    if dir.exists() && !dir.is_dir() {
        return Err(invalid("That path is a file, not a folder."));
    }
    // Folders this call creates, deepest first, so a failure removes them again (only while
    // they are still empty).
    let created: Vec<PathBuf> = dir
        .ancestors()
        .take_while(|a| *a != paths.www && !a.exists())
        .map(Path::to_path_buf)
        .collect();
    let undo = || {
        for d in &created {
            let _ = std::fs::remove_dir(d);
        }
    };
    std::fs::create_dir_all(&dir)
        .map_err(|_| invalid("Devluma couldn't create that folder inside www."))?;
    // A junction inside www must not lead a project elsewhere.
    let canonical = match crate::security::paths::ensure_within(&paths.www, &dir) {
        Ok(c) => c,
        Err(_) => {
            undo();
            return Err(invalid("That folder leads outside www."));
        }
    };
    let root = simplify(&canonical).display().to_string();
    db.write(|c| {
        if projects::list(c)?
            .iter()
            .any(|p| p.root_path.eq_ignore_ascii_case(&root))
        {
            return Err(crate::persistence::DbError::Invariant(
                "That folder is already added as a project.".into(),
            ));
        }
        let project = projects::create_with_id(
            c,
            id,
            &ProjectFields {
                name: name.to_owned(),
                root_path: root.clone(),
                project_type: detect(Path::new(&root)).kind.map(str::to_owned),
                ..Default::default()
            },
        )?;
        projects::set_service_ids(c, &project.id, service_ids)?;
        Ok(project)
    })
    .map_err(|e| {
        undo();
        IpcError::from(e)
    })
}

/// A site created together with a new project (no separate review step: the Add project
/// form says what is created, ADR 0020). Everything else follows the project.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SiteOptions {
    pub domain: String,
    pub web_server_service_id: String,
    #[serde(default)]
    pub https: bool,
    /// Folder the site serves, relative to the project folder ("public"). Empty = detected
    /// from the files. Created if it doesn't exist yet.
    #[serde(default)]
    pub web_root: Option<String>,
    /// Set by the project wizard, which knows the kind of project. Otherwise detected.
    #[serde(skip)]
    pub use_php: Option<bool>,
}

/// `web_root` under `root`: relative, no `..`, no drive or root. Creates it if missing.
pub(crate) fn web_root_dir(root: &Path, web_root: &str) -> Result<Option<PathBuf>, IpcError> {
    use std::path::Component;
    let rel = web_root.trim().trim_end_matches(['\\', '/']);
    if rel.is_empty() || rel == "." {
        return Ok(None);
    }
    let rel = Path::new(rel);
    if !rel.components().all(|c| matches!(c, Component::Normal(_))) {
        return Err(IpcError::new(
            ErrorCode::ValidationError,
            "The web root must be a folder inside the project, such as public.",
            false,
        ));
    }
    let dir = root.join(rel);
    if !dir.exists() {
        std::fs::create_dir_all(&dir).map_err(|e| {
            IpcError::new(
                ErrorCode::Internal,
                format!("Couldn't create the web root {}: {e}", dir.display()),
                true,
            )
        })?;
    }
    Ok(Some(dir))
}

/// Starts `apply_site` for a new project: detected document root, hosts entry, and PHP
/// unless the project is clearly Node.js, Python or static (FrankenPHP has PHP built in;
/// other servers need a PHP version for the project). Returns the operation id.
pub fn create_site(
    db: &Database,
    sites: &Arc<crate::services::sites::SiteService>,
    project: &Project,
    opts: &SiteOptions,
) -> Result<String, IpcError> {
    let kind = detect(Path::new(&project.root_path)).kind;
    let (php, embedded) = db.read(|c| {
        let web = services::get(c, &opts.web_server_service_id)?;
        Ok((
            crate::services::runtime::effective(c, Some(&project.id), "php")?.is_some(),
            web.lifecycle_adapter == AdapterId::Frankenphp.as_str(),
        ))
    })?;
    let wanted = opts
        .use_php
        .unwrap_or(!matches!(kind, Some("node" | "python" | "static")));
    let use_php = wanted && (php || embedded);
    // Checked again (inside the project, no links out) by the site service.
    let document_root = match opts.web_root.as_deref() {
        Some(w) => web_root_dir(Path::new(&project.root_path), w)?.map(|d| d.display().to_string()),
        None => None,
    };
    sites
        .apply(crate::services::sites::SiteRequest {
            node_script: None,
            site_id: None,
            project_id: project.id.clone(),
            domain: opts.domain.trim().to_owned(),
            web_server_service_id: opts.web_server_service_id.clone(),
            use_php,
            document_root,
            manage_hosts: true,
            expected_hosts_sha256: None,
            https: opts.https,
            aliases: Vec::new(),
            proxy_port: None,
            reverb: false,
            octane: false,
            hosts_by_caller: false,
        })
        .map(|(id, _)| id)
}

/// Re-applies the project's sites that still serve the project folder itself when the files
/// now call for another web root (an app installed into an existing project: Laravel and
/// Symfony serve `public\`). Goes through the normal site apply (backup → validate →
/// rollback). Returns the started site operations.
pub fn retarget_sites(
    db: &Database,
    sites: &Arc<crate::services::sites::SiteService>,
    project: &Project,
) -> Result<Vec<String>, IpcError> {
    let root = Path::new(&project.root_path);
    let detection = detect(root);
    let suggested = Path::new(&detection.suggested_document_root);
    if suggested == root {
        return Ok(Vec::new());
    }
    let (rows, php) = db.read(|c| {
        Ok((
            crate::persistence::sites::list(c)?,
            crate::services::runtime::effective(c, Some(&project.id), "php")?.is_some(),
        ))
    })?;
    let mut ops = Vec::new();
    for site in rows.into_iter().filter(|s| {
        s.project_id == project.id && s.proxy_port.is_none() && Path::new(&s.document_root) == root
    }) {
        let embedded = db
            .read(|c| services::get(c, &site.web_server_service_id))
            .is_ok_and(|w| w.lifecycle_adapter == AdapterId::Frankenphp.as_str());
        let use_php = !matches!(detection.kind, Some("node" | "python" | "static"))
            && (php || embedded || site.php_installation_id.is_some());
        let (id, _) = sites.apply(crate::services::sites::SiteRequest {
            node_script: None,
            site_id: Some(site.id.clone()),
            project_id: project.id.clone(),
            domain: site.domain.clone(),
            web_server_service_id: site.web_server_service_id.clone(),
            use_php,
            document_root: Some(detection.suggested_document_root.clone()),
            manage_hosts: site.hosts_managed,
            expected_hosts_sha256: None,
            https: site.ssl_enabled,
            aliases: site.aliases.clone(),
            proxy_port: None,
            reverb: false,
            octane: false,
            hosts_by_caller: false,
        })?;
        ops.push(id);
    }
    Ok(ops)
}

/// Services "Start all" starts for a project: the ones the user chose, plus the web server
/// and PHP backend each of its sites needs. In order, without duplicates.
pub fn services_to_start(
    c: &rusqlite::Connection,
    project_id: &str,
) -> crate::persistence::DbResult<Vec<ServiceInstance>> {
    let all = services::list(c)?;
    let mut ids = projects::service_ids(c, project_id)?;
    for site in sites::list(c)?
        .iter()
        .filter(|s| s.project_id == project_id)
    {
        ids.push(site.web_server_service_id.clone());
        if let Some((app, _)) = super::supervisor::node_app::for_site(c, &site.id)? {
            ids.push(app.id);
        }
        if let Some(reverb) = super::supervisor::reverb::for_site(c, &site.id)? {
            ids.push(reverb.id);
        }
        if let Some(octane) = super::supervisor::octane::for_site(c, &site.id)? {
            ids.push(octane.id);
        }
        // Two while Xdebug is on for this PHP version (ADR 0032).
        ids.extend(
            all.iter()
                .filter(|s| {
                    Some(&s.package_installation_id) == site.php_installation_id.as_ref()
                        && s.lifecycle_adapter == AdapterId::Php.as_str()
                })
                .map(|s| s.id.clone()),
        );
    }
    let mut seen = std::collections::HashSet::new();
    ids.retain(|id| seen.insert(id.clone()));
    Ok(ids
        .iter()
        .filter_map(|id| all.iter().find(|s| &s.id == id).cloned())
        .collect())
}

/// What "Start all" did, per service.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StartAll {
    /// Starts that were begun (each finishes as its own operation).
    pub started: Vec<StartedService>,
    /// Restarts that were begun ("Restart all" only).
    pub restarted: Vec<StartedService>,
    pub already_running: Vec<String>,
    /// Not started, with the reason (port used by another program, wrong state, …).
    pub not_started: Vec<NotStarted>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StartedService {
    pub service_name: String,
    pub operation_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NotStarted {
    pub service_name: String,
    pub message: String,
}

/// Starts every service the project needs that isn't running yet. A service whose port is
/// taken by another program is not started; the message says which program has it.
pub fn start_all(
    db: &Database,
    supervisor: &Arc<Supervisor>,
    project_id: &str,
) -> Result<StartAll, IpcError> {
    Ok(start_each(supervisor, project_services(db, project_id)?))
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StopAll {
    /// Stops that were begun (each finishes as its own operation).
    pub stopping: Vec<StartedService>,
    pub already_stopped: Vec<String>,
    /// Not stopped, with the reason (busy with another operation, …).
    pub not_stopped: Vec<NotStarted>,
}

/// The services "Start all" covers for this project; an error if there are none.
fn project_services(db: &Database, project_id: &str) -> Result<Vec<ServiceInstance>, IpcError> {
    let todo = db.read(|c| {
        projects::get(c, project_id)?;
        services_to_start(c, project_id)
    })?;
    if todo.is_empty() {
        return Err(invalid(
            "This project has no services yet. Choose the services it uses first.",
        ));
    }
    Ok(todo)
}

/// Stops every running service "Start all" covers for this project (also when other projects
/// share them: the UI says so before asking). Only Devluma's own services are stopped.
pub fn stop_all(
    db: &Database,
    supervisor: &Arc<Supervisor>,
    project_id: &str,
) -> Result<StopAll, IpcError> {
    let mut out = StopAll::default();
    for svc in project_services(db, project_id)? {
        let name = svc.instance_name.clone();
        if !svc.observed_state.is_live() {
            out.already_stopped.push(name);
            continue;
        }
        match supervisor.stop(&svc.id) {
            Ok((operation_id, _)) => out.stopping.push(StartedService {
                service_name: name,
                operation_id,
            }),
            Err(e) => out.not_stopped.push(NotStarted {
                service_name: name,
                message: e.message,
            }),
        }
    }
    Ok(out)
}

/// Restarts the project's running services and starts the stopped ones (as "Start all":
/// one whose port another program holds is skipped and named).
pub fn restart_all(
    db: &Database,
    supervisor: &Arc<Supervisor>,
    project_id: &str,
) -> Result<StartAll, IpcError> {
    let (running, stopped): (Vec<_>, Vec<_>) = project_services(db, project_id)?
        .into_iter()
        .partition(|s| s.observed_state.can_stop());
    let mut out = start_each(supervisor, stopped);
    for svc in running {
        let name = svc.instance_name.clone();
        match supervisor.restart(&svc.id) {
            Ok((operation_id, _)) => out.restarted.push(StartedService {
                service_name: name,
                operation_id,
            }),
            Err(e) => out.not_started.push(NotStarted {
                service_name: name,
                message: e.message,
            }),
        }
    }
    Ok(out)
}

/// Starts each service that isn't running. One whose port another program holds is skipped;
/// the message names that program. Also used by the tray's "Start all services".
pub fn start_each(supervisor: &Arc<Supervisor>, services: Vec<ServiceInstance>) -> StartAll {
    let mut out = StartAll::default();
    for svc in services {
        let name = svc.instance_name.clone();
        if svc.observed_state.is_live() {
            out.already_running.push(name);
            continue;
        }
        if let Some((port, who)) = supervisor.port_conflicts(&svc).into_iter().next() {
            out.not_started.push(NotStarted {
                service_name: name,
                message: format!("Port {port} is already used by {who}."),
            });
            continue;
        }
        match supervisor.start(&svc.id) {
            Ok((operation_id, _)) => out.started.push(StartedService {
                service_name: name,
                operation_id,
            }),
            Err(e) => out.not_started.push(NotStarted {
                service_name: name,
                message: e.message,
            }),
        }
    }
    out
}

/// What a project folder looks like, judged only by which files exist (app_flow.md §6:
/// detection never runs or parses project code).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Detection {
    pub kind: Option<&'static str>,
    pub label: &'static str,
    /// Folder a web server should serve.
    pub suggested_document_root: String,
    /// `Scripts` folder of a Python virtual environment in the project (`.venv` or `venv`),
    /// put first on PATH in project terminals.
    pub virtual_env_scripts: Option<String>,
    /// The folder exists and has nothing in it (a web app can be installed into it).
    pub empty: bool,
    /// Laravel Reverb is installed (ADR 0035).
    pub reverb: bool,
    /// Laravel Octane is installed (ADR 0036).
    pub octane: bool,
    /// `package.json` scripts Devluma can run as a site's app (ADR 0028), with their commands.
    pub node_scripts: std::collections::BTreeMap<String, String>,
}

/// A Python virtual environment inside the project, found by its layout only.
fn virtual_env_scripts(root: &Path) -> Option<PathBuf> {
    [".venv", "venv"].iter().find_map(|name| {
        let scripts = root.join(name).join("Scripts");
        (scripts.join("python.exe").is_file() && root.join(name).join("pyvenv.cfg").is_file())
            .then_some(scripts)
    })
}

/// `detect`, falling back to the kind chosen when the project was added while its folder
/// doesn't show one yet (a new Node.js or Python project is empty).
pub fn detect_or(root: &Path, chosen: Option<&str>) -> Detection {
    let mut d = detect(root);
    if d.kind.is_none() {
        let (kind, label) = match chosen {
            Some("php") => ("php", "PHP"),
            Some("node") => ("node", "Node.js"),
            Some("python") => ("python", "Python"),
            Some("static") => ("static", "Static site"),
            _ => return d,
        };
        (d.kind, d.label) = (Some(kind), label);
    }
    d
}

pub fn detect(root: &Path) -> Detection {
    let has = |rel: &str| root.join(rel).exists();
    let public = root.join("public");
    let (kind, label, docroot): (Option<&'static str>, &'static str, PathBuf) =
        if has("artisan") && has("public/index.php") {
            (Some("laravel"), "Laravel", public)
        } else if has("bin/console") && has("public/index.php") {
            (Some("symfony"), "Symfony", public)
        } else if has("wp-config.php") || has("wp-load.php") {
            (Some("wordpress"), "WordPress", root.to_path_buf())
        } else if has("composer.json") || has("index.php") || has("public/index.php") {
            let docroot = if has("public/index.php") {
                public
            } else {
                root.to_path_buf()
            };
            (Some("php"), "PHP", docroot)
        } else if has("package.json") {
            (Some("node"), "Node.js", root.to_path_buf())
        } else if has("pyproject.toml") || has("requirements.txt") || has("manage.py") {
            (Some("python"), "Python", root.to_path_buf())
        } else if has("index.html") {
            (Some("static"), "Static site", root.to_path_buf())
        } else {
            (None, "Unknown", root.to_path_buf())
        };
    Detection {
        kind,
        label,
        suggested_document_root: docroot.display().to_string(),
        virtual_env_scripts: virtual_env_scripts(root).map(|p| p.display().to_string()),
        // Empty subfolders (an empty web root) still leave room for a web app.
        empty: crate::services::apps::only_empty_folders(root).is_some(),
        node_scripts: super::supervisor::node_app::scripts(root),
        reverb: super::supervisor::reverb::installed_in(root),
        octane: super::supervisor::octane::installed_in(root),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::test_support::db;

    #[test]
    fn detects_project_types_from_files_only() {
        let dir = tempfile::tempdir().unwrap();
        let touch = |rel: &str| {
            let p = dir.path().join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "").unwrap();
        };
        assert_eq!(detect(dir.path()).kind, None);
        assert!(detect(dir.path()).empty);
        touch("index.html");
        assert_eq!(detect(dir.path()).kind, Some("static"));
        assert!(!detect(dir.path()).empty);
        touch("composer.json");
        assert_eq!(detect(dir.path()).kind, Some("php"));
        touch("public/index.php");
        touch("artisan");
        let d = detect(dir.path());
        assert_eq!((d.kind, d.label), (Some("laravel"), "Laravel"));
        assert!(d.suggested_document_root.ends_with("public"));
        assert_eq!(d.virtual_env_scripts, None);
    }

    #[test]
    fn web_roots_stay_inside_the_project_and_are_created() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(web_root_dir(dir.path(), "  ").unwrap(), None);
        assert_eq!(web_root_dir(dir.path(), ".").unwrap(), None);
        let public = web_root_dir(dir.path(), r"public\").unwrap().unwrap();
        assert_eq!(public, dir.path().join("public"));
        assert!(public.is_dir());
        assert!(
            web_root_dir(dir.path(), "web/dist")
                .unwrap()
                .unwrap()
                .is_dir()
        );
        for bad in [
            r"..\other",
            r"C:\Windows",
            r"public\..\..",
            r"\\server\share",
        ] {
            assert!(web_root_dir(dir.path(), bad).is_err(), "{bad}");
        }
        // Only empty folders: still room for a web app.
        assert!(detect(dir.path()).empty);
        std::fs::write(public.join("index.php"), "").unwrap();
        assert!(!detect(dir.path()).empty);
    }

    #[test]
    fn finds_python_virtual_environments_by_layout() {
        let dir = tempfile::tempdir().unwrap();
        let touch = |rel: &str| {
            let p = dir.path().join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "").unwrap();
        };
        touch("pyproject.toml");
        touch(".venv/Scripts/python.exe");
        assert_eq!(
            detect(dir.path()).virtual_env_scripts,
            None,
            "needs pyvenv.cfg too"
        );
        touch(".venv/pyvenv.cfg");
        let d = detect(dir.path());
        assert_eq!(d.kind, Some("python"));
        assert!(d.virtual_env_scripts.unwrap().ends_with(r".venv\Scripts"));
    }

    fn paths() -> (tempfile::TempDir, DataPaths) {
        let dir = tempfile::tempdir().unwrap();
        let p = DataPaths::under(&dir.path().join("Devluma"));
        p.create_all().unwrap();
        (dir, p)
    }

    #[test]
    fn creates_projects_inside_www_only() {
        let (dir, paths) = paths();
        let db = db();

        // A missing folder is created.
        let p = create(&db, &paths, " Shop ", "shop", &[]).unwrap();
        assert_eq!(p.name, "Shop");
        assert!(paths.www.join("shop").is_dir());
        assert!(!p.root_path.starts_with(r"\\?\"), "{}", p.root_path);
        assert!(p.root_path.ends_with(r"www\shop"), "{}", p.root_path);

        // An existing folder is used as it is, and its type detected.
        std::fs::create_dir_all(paths.www.join(r"clients\blog")).unwrap();
        std::fs::write(paths.www.join(r"clients\blog\index.html"), "").unwrap();
        let blog = create(&db, &paths, "Blog", "clients/blog", &[]).unwrap();
        assert_eq!(blog.project_type.as_deref(), Some("static"));

        assert!(
            create(&db, &paths, "Again", "SHOP", &[])
                .unwrap_err()
                .message
                .contains("already added")
        );
        for bad in [
            "",
            ".",
            r"..\escape",
            r"shop\..\..\escape",
            &dir.path().join("abs").to_string_lossy(),
            r"C:\code\x",
            "con",
            "a:b",
        ] {
            assert!(create(&db, &paths, "x", bad, &[]).is_err(), "{bad}");
        }
        assert!(!dir.path().join("escape").exists());
        assert!(!dir.path().join("abs").exists());
        std::fs::write(paths.www.join("file.txt"), "").unwrap();
        assert!(create(&db, &paths, "x", "file.txt", &[]).is_err());
        assert!(create(&db, &paths, "  ", "other", &[]).is_err());
        assert!(!paths.www.join("other").exists());
    }

    #[test]
    fn a_failed_create_removes_only_the_folders_it_made() {
        let (_dir, paths) = paths();
        let db = db();
        create(&db, &paths, "Shop", "shop", &[]).unwrap();
        std::fs::write(paths.www.join(r"shop\keep.txt"), "").unwrap();
        // The same folder written differently: rejected as a duplicate, folder kept.
        assert!(create(&db, &paths, "Shop", r"shop\.", &[]).is_err());
        assert!(paths.www.join(r"shop\keep.txt").is_file());

        // A junction inside www that leads elsewhere is refused and the new folders removed.
        let outside = tempfile::tempdir().unwrap();
        let link = paths.www.join("linked");
        let system = std::env::var("SystemRoot").unwrap();
        let out = std::process::Command::new(format!(r"{system}\System32\cmd.exe"))
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&link)
            .arg(outside.path())
            .output()
            .unwrap();
        assert!(out.status.success());
        let err = create(&db, &paths, "x", r"linked\new\deep", &[]).unwrap_err();
        assert!(err.message.contains("outside www"), "{}", err.message);
        assert!(!outside.path().join("new").exists());
    }
}
