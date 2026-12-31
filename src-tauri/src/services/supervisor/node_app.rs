//! Node.js apps as sites (ADR 0028): `npm run <script>` of a project, on a port Devluma
//! assigns, behind a proxy site (ADR 0027).
//!
//! `node.exe <node>\node_modules\npm\bin\npm-cli.js run <script> [-- <port options>]`, in the
//! project folder with the project's Node.js first on PATH. The script is always one named in
//! the project's own `package.json`; Devluma never takes a typed command.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rusqlite::Connection;

use super::behavior::{ConfigFile, Failure, Launch, ServiceBehavior, ServiceCtx, failure};
use crate::domain::adapter::AdapterId;
use crate::error::ErrorCode;
use crate::persistence::services::{self, NewService, ServiceInstance};
use crate::persistence::{DbError, DbResult, projects, service_settings, sites};
use crate::platform::ports;

pub const SERVICE_TYPE: &str = "node_app";
/// `service_settings` keys: the site the app belongs to, and its `package.json` script.
pub(super) const SETTING_SITE: &str = "site";
const SETTING_SCRIPT: &str = "script";
const APP_PORTS: std::ops::RangeInclusive<u16> = 5200..=5299;
/// Larger than any real package.json; a bigger file isn't read.
const MAX_PACKAGE_JSON: u64 = 4 * 1024 * 1024;

/// What an app service runs: resolved from its site before each start.
#[derive(Debug, Clone)]
pub struct NodeAppCtx {
    pub project_root: PathBuf,
    pub script: String,
    /// The site's names, which the dev server must accept as `Host`.
    pub names: Vec<String>,
    /// Folders put first on PATH (the project's runtimes).
    pub path: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// npm would read a name starting with `-` as an option.
fn valid_script(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 100
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_:.".contains(c))
}

/// The scripts in the project's `package.json` that Devluma can run (read only).
pub fn scripts(project_root: &Path) -> BTreeMap<String, String> {
    let file = project_root.join("package.json");
    if !std::fs::metadata(&file).is_ok_and(|m| m.is_file() && m.len() <= MAX_PACKAGE_JSON) {
        return BTreeMap::new();
    }
    let text = std::fs::read_to_string(&file).unwrap_or_default();
    let json: serde_json::Value =
        serde_json::from_str(text.trim_start_matches('\u{feff}')).unwrap_or_default();
    json.get("scripts")
        .and_then(|s| s.as_object())
        .into_iter()
        .flatten()
        .filter(|(name, _)| valid_script(name))
        .filter_map(|(name, cmd)| Some((name.clone(), cmd.as_str()?.to_owned())))
        .collect()
}

/// Options that make a known dev server use our port, on this computer only. Anything else
/// has to follow the `PORT` environment variable.
fn port_options(command: &str, port: u16) -> Vec<String> {
    // Options added after a chain of commands would go to the last one.
    if command.contains(['&', '|', ';', '>', '<']) {
        return Vec::new();
    }
    let mut words = command.split_whitespace();
    let (tool, sub) = (words.next().unwrap_or_default(), words.next());
    let options: &[&str] = match (tool, sub) {
        ("vite", None | Some("dev" | "serve" | "preview")) => &["--strictPort", "--host"],
        ("vite", Some(o)) if o.starts_with('-') => &["--strictPort", "--host"],
        ("astro" | "nuxt" | "nuxi", Some("dev" | "preview")) => &["--host"],
        ("next", Some("dev" | "start")) => &["--hostname"],
        _ => return Vec::new(),
    };
    ["--port".to_owned(), port.to_string()]
        .into_iter()
        .chain(options.iter().map(|o| (*o).to_owned()))
        .chain(["127.0.0.1".to_owned()])
        .collect()
}

/// Services that belong to a site: created, renamed and removed with it, on its port.
pub fn belongs_to_site(service_type: &str) -> bool {
    matches!(
        service_type,
        SERVICE_TYPE | super::reverb::SERVICE_TYPE | super::octane::SERVICE_TYPE
    )
}

/// The site's service of this type, with its settings.
pub(super) fn owned_by_site(
    c: &Connection,
    site_id: &str,
    service_type: &str,
) -> DbResult<Option<(ServiceInstance, BTreeMap<String, String>)>> {
    for s in services::list(c)? {
        if s.service_type != service_type {
            continue;
        }
        let settings = service_settings::get(c, &s.id)?;
        if settings.get(SETTING_SITE).map(String::as_str) == Some(site_id) {
            return Ok(Some((s, settings)));
        }
    }
    Ok(None)
}

/// The app service of a site and its script.
pub fn for_site(c: &Connection, site_id: &str) -> DbResult<Option<(ServiceInstance, String)>> {
    Ok(owned_by_site(c, site_id, SERVICE_TYPE)?
        .map(|(s, mut settings)| (s, settings.remove(SETTING_SCRIPT).unwrap_or_default())))
}

/// Every app with its site.
pub fn all(c: &Connection) -> DbResult<Vec<(ServiceInstance, sites::Site)>> {
    let mut out = Vec::new();
    for s in services::list(c)? {
        if s.service_type != SERVICE_TYPE {
            continue;
        }
        let settings = service_settings::get(c, &s.id)?;
        let Some(site_id) = settings.get(SETTING_SITE) else {
            continue;
        };
        match sites::get(c, site_id) {
            Ok(site) => out.push((s, site)),
            Err(DbError::NotFound { .. }) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}

/// Points stopped apps at the Node.js (Reverb: the PHP) their project uses now, so a version
/// nothing uses any more can be uninstalled. Octane stays on FrankenPHP. A running app keeps its version until it's restarted.
pub fn follow_runtimes(c: &Connection) -> DbResult<()> {
    for s in services::list(c)? {
        if belongs_to_site(&s.service_type)
            && s.service_type != super::octane::SERVICE_TYPE
            && !s.observed_state.is_live()
        {
            follow_runtime(c, &s)?;
        }
    }
    Ok(())
}

fn follow_runtime(c: &Connection, svc: &ServiceInstance) -> DbResult<()> {
    let settings = service_settings::get(c, &svc.id)?;
    let Some(site_id) = settings.get(SETTING_SITE) else {
        return Ok(());
    };
    let site = match sites::get(c, site_id) {
        Ok(s) => s,
        Err(DbError::NotFound { .. }) => return Ok(()),
        Err(e) => return Err(e),
    };
    let runtime = if svc.service_type == SERVICE_TYPE {
        "node"
    } else {
        "php"
    };
    match crate::services::runtime::effective(c, Some(&site.project_id), runtime)? {
        Some(node) if node.installation_id != svc.package_installation_id => {
            services::set_installation(c, &svc.id, &node.installation_id)
        }
        _ => Ok(()),
    }
}

pub(super) fn resolve(
    c: &Connection,
    catalog: &crate::domain::catalog::Catalog,
    paths: &crate::state::DataPaths,
    settings: &BTreeMap<String, String>,
) -> DbResult<Option<NodeAppCtx>> {
    let Some(site_id) = settings.get(SETTING_SITE) else {
        return Ok(None);
    };
    let site = match sites::get(c, site_id) {
        Ok(s) => s,
        Err(DbError::NotFound { .. }) => return Ok(None),
        Err(e) => return Err(e),
    };
    let project = projects::get(c, &site.project_id)?;
    let mut env = crate::services::ca_bundle::node_env(paths);
    env.extend(crate::services::node_tools::env(paths));
    Ok(Some(NodeAppCtx {
        project_root: PathBuf::from(&project.root_path),
        // Reverb has none.
        script: settings.get(SETTING_SCRIPT).cloned().unwrap_or_default(),
        names: site.names(),
        path: crate::services::runtime::path_prefix_in(c, catalog, Some(&project.id))?,
        env,
    }))
}

impl super::Supervisor {
    /// The port the site's app has, or would be given.
    pub fn node_app_port(&self, site_id: &str) -> Result<u16, Failure> {
        let existing = self
            .db
            .read(|c| for_site(c, site_id))
            .map_err(super::db_fail)?;
        if let Some(p) = existing
            .and_then(|(s, _)| s.port)
            .and_then(|p| u16::try_from(p).ok())
        {
            return Ok(p);
        }
        self.free_app_port(APP_PORTS, "a Node.js app")
    }

    /// The first port in `range` nothing has or is assigned to.
    pub(super) fn free_app_port(
        &self,
        mut range: std::ops::RangeInclusive<u16>,
        what: &str,
    ) -> Result<u16, Failure> {
        let (first, last) = (*range.start(), *range.end());
        let (all, sites) = self
            .db
            .read(|c| Ok((services::list(c)?, sites::list(c)?)))
            .map_err(super::db_fail)?;
        range
            .find(|p| {
                let port = Some(i64::from(*p));
                !all.iter().any(|s| s.port == port || s.admin_port == port)
                    && !sites.iter().any(|s| s.proxy_port == port)
                    && ports::is_free(*p)
            })
            .ok_or_else(|| {
                failure(
                    ErrorCode::PortInUse,
                    format!("No free port is left in {first}-{last} for {what}."),
                )
            })
    }

    /// Creates or updates the site's app and starts it if it's new; one that was running is
    /// restarted when `changed` (script or names). Part of the caller's operation `op`.
    pub fn set_node_app(
        self: &Arc<Self>,
        op: &str,
        site: &sites::Site,
        node_installation_id: &str,
        port: u16,
        script: &str,
        names_changed: bool,
    ) -> Result<(), Failure> {
        let existing = self
            .db
            .read(|c| for_site(c, &site.id))
            .map_err(super::db_fail)?;
        let new = existing.is_none();
        let changed = names_changed || existing.as_ref().is_some_and(|(_, old)| old != script);
        let settings = BTreeMap::from([
            (SETTING_SITE.to_owned(), Some(site.id.clone())),
            (SETTING_SCRIPT.to_owned(), Some(script.to_owned())),
        ]);
        let svc = self
            .db
            .write(|c| {
                let svc = match existing {
                    Some((s, _)) => s,
                    None => services::create(
                        c,
                        &NewService {
                            package_installation_id: node_installation_id,
                            instance_name: &site.domain,
                            service_type: SERVICE_TYPE,
                            lifecycle_adapter: AdapterId::Node.as_str(),
                            port: Some(port),
                            admin_port: None,
                            bind_address: Some("127.0.0.1"),
                            config_path: None,
                            data_path: None,
                        },
                    )?,
                };
                service_settings::update(c, &svc.id, &settings)?;
                services::set_name(c, &svc.id, &site.domain)?;
                Ok(svc)
            })
            .map_err(super::db_fail)?;
        self.emit(&svc.id);
        if svc.observed_state.is_live() {
            if !changed {
                return Ok(());
            }
            self.stop_within(op, &svc.id)?;
        } else if !new {
            return Ok(());
        }
        self.start_within(op, &svc.id)
    }

    /// Stops and removes the site's app, if it has one. The project isn't touched.
    pub fn remove_node_app(self: &Arc<Self>, op: &str, site_id: &str) -> Result<(), Failure> {
        let found = self
            .db
            .read(|c| for_site(c, site_id))
            .map_err(super::db_fail)?;
        match found {
            Some((svc, _)) => self.remove_owned(op, &svc),
            None => Ok(()),
        }
    }

    pub(super) fn remove_owned(
        self: &Arc<Self>,
        op: &str,
        svc: &ServiceInstance,
    ) -> Result<(), Failure> {
        if svc.observed_state.is_live() {
            self.stop_within(op, &svc.id)?;
        }
        self.remove_record(&svc.id)
            .map(|_| ())
            .map_err(|e| failure(e.code, e.message))
    }
}

fn app(ctx: &ServiceCtx) -> Result<&NodeAppCtx, Failure> {
    ctx.node_app.as_ref().ok_or_else(|| {
        failure(
            ErrorCode::ValidationError,
            "The site this app belongs to no longer exists.",
        )
    })
}

pub struct NodeApp;

impl NodeApp {
    fn npm_cli(ctx: &ServiceCtx) -> PathBuf {
        ctx.install_dir
            .join("node_modules")
            .join("npm")
            .join("bin")
            .join("npm-cli.js")
    }

    fn package_json(ctx: &ServiceCtx) -> PathBuf {
        ctx.node_app.as_ref().map_or_else(
            || ctx.service_dir.join("package.json"),
            |a| a.project_root.join("package.json"),
        )
    }
}

impl ServiceBehavior for NodeApp {
    fn image(&self, ctx: &ServiceCtx) -> PathBuf {
        ctx.install_dir.join("node.exe")
    }

    /// Nothing is generated; this explains what's missing before anything runs.
    fn prepare(&self, ctx: &ServiceCtx) -> Result<(), Failure> {
        let a = app(ctx)?;
        let invalid = |m: String| Err(failure(ErrorCode::ValidationError, m));
        if !a.project_root.join("package.json").is_file() {
            return invalid(format!(
                "There is no package.json in {}.",
                a.project_root.display()
            ));
        }
        if !scripts(&a.project_root).contains_key(&a.script) {
            return invalid(format!(
                "package.json has no \"{}\" script any more. Edit the site to choose another one.",
                a.script
            ));
        }
        if !Self::npm_cli(ctx).is_file() {
            return invalid("This Node.js version has no npm. Reinstall it.".into());
        }
        // Yarn's Plug'n'Play has no node_modules.
        if !a.project_root.join("node_modules").is_dir()
            && !a.project_root.join(".pnp.cjs").is_file()
            && has_dependencies(&a.project_root)
        {
            return invalid(
                "The project's packages aren't installed (no node_modules folder). Open a terminal for the project, run its install command (for example npm install), then start the app."
                    .into(),
            );
        }
        Ok(())
    }

    fn config_path(&self, ctx: &ServiceCtx) -> PathBuf {
        Self::package_json(ctx)
    }

    fn validate(&self, _ctx: &ServiceCtx) -> Result<(), Failure> {
        Ok(()) // a dev server has no config check; npm reports problems in the log
    }

    fn launch(&self, ctx: &ServiceCtx) -> Launch {
        let empty = NodeAppCtx {
            project_root: ctx.service_dir.clone(),
            script: String::new(),
            names: Vec::new(),
            path: Vec::new(),
            env: Vec::new(),
        };
        let a = ctx.node_app.as_ref().unwrap_or(&empty);
        let mut args: Vec<OsString> = vec![
            Self::npm_cli(ctx).into_os_string(),
            "run".into(),
            a.script.clone().into(),
        ];
        let command = scripts(&a.project_root)
            .remove(&a.script)
            .unwrap_or_default();
        let options = port_options(&command, ctx.port);
        if !options.is_empty() {
            args.push("--".into());
            args.extend(options.into_iter().map(OsString::from));
        }
        let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_default());
        let system32 = system.join("System32");
        let mut path = vec![ctx.install_dir.display().to_string()];
        path.extend(a.path.iter().cloned());
        path.push(system32.display().to_string());
        path.push(system.display().to_string());
        let mut env = vec![
            ("PATH".to_owned(), path.join(";")),
            // npm runs the script with it.
            (
                "ComSpec".to_owned(),
                system32.join("cmd.exe").display().to_string(),
            ),
            ("PORT".to_owned(), ctx.port.to_string()),
            ("HOST".to_owned(), "127.0.0.1".to_owned()),
            ("BROWSER".to_owned(), "none".to_owned()),
            ("NO_UPDATE_NOTIFIER".to_owned(), "1".to_owned()),
            ("NO_COLOR".to_owned(), "1".to_owned()),
        ];
        // Vite answers only to names it knows and takes one more from here. The leading dot
        // means the domain and its subdomains.
        if let Some(name) = a.names.first() {
            env.push((
                "__VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS".to_owned(),
                format!(".{name}"),
            ));
        }
        env.extend(a.env.iter().cloned());
        Launch {
            exe: self.image(ctx),
            args,
            cwd: a.project_root.clone(),
            env,
        }
    }

    fn is_ready(&self, ctx: &ServiceCtx) -> bool {
        ports::accepts_connections(ctx.port, Duration::from_millis(300))
            || ports::accepts_connections_v6(ctx.port, Duration::from_millis(300))
    }

    fn request_stop(&self, _ctx: &ServiceCtx, _pid: u32) -> bool {
        false // no portable shutdown request on Windows: the owned job is stopped
    }

    fn ready_timeout(&self) -> Duration {
        Duration::from_secs(90) // the first start of a big app compiles a lot
    }

    fn log_files(&self, _ctx: &ServiceCtx) -> Vec<(String, PathBuf)> {
        Vec::new()
    }

    fn config_files(&self, _ctx: &ServiceCtx) -> Vec<ConfigFile> {
        Vec::new() // package.json is the project's, not Devluma's to edit
    }
}

fn has_dependencies(project_root: &Path) -> bool {
    let text = std::fs::read_to_string(project_root.join("package.json")).unwrap_or_default();
    let json: serde_json::Value =
        serde_json::from_str(text.trim_start_matches('\u{feff}')).unwrap_or_default();
    ["dependencies", "devDependencies"]
        .iter()
        .any(|k| json[k].as_object().is_some_and(|d| !d.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_dev_servers_get_the_port_and_stay_on_this_computer() {
        let joined = |cmd: &str| port_options(cmd, 5201).join(" ");
        assert_eq!(joined("vite"), "--port 5201 --strictPort --host 127.0.0.1");
        assert_eq!(
            joined("vite --open"),
            "--port 5201 --strictPort --host 127.0.0.1"
        );
        assert_eq!(joined("next dev"), "--port 5201 --hostname 127.0.0.1");
        assert_eq!(joined("astro dev"), "--port 5201 --host 127.0.0.1");
        for other in ["vite build", "node server.js", "vite & tsc -w", ""] {
            assert_eq!(joined(other), "", "{other}");
        }
    }

    #[test]
    fn only_plain_script_names_are_offered() {
        let dir = tempfile::tempdir().unwrap();
        assert!(scripts(dir.path()).is_empty());
        std::fs::write(
            dir.path().join("package.json"),
            "\u{feff}{\"scripts\":{\"dev\":\"vite\",\"dev:web\":\"next dev\",\"--x\":\"a\",\"a b\":\"c\",\"n\":1}}",
        )
        .unwrap();
        assert_eq!(
            scripts(dir.path()).into_keys().collect::<Vec<_>>(),
            ["dev", "dev:web"]
        );
        std::fs::write(dir.path().join("package.json"), "{ broken").unwrap();
        assert!(scripts(dir.path()).is_empty());
    }

    fn ctx(root: &Path) -> ServiceCtx {
        ServiceCtx {
            service_id: "s".into(),
            install_dir: root.join("node"),
            service_dir: root.join("svc"),
            data_dir: None,
            port: 5201,
            admin_port: None,
            settings: BTreeMap::new(),
            web_tool: None,
            node_app: Some(NodeAppCtx {
                project_root: root.join("app"),
                script: "dev".into(),
                names: vec!["app.test".into(), "admin.app.test".into()],
                path: vec![r"C:\pnpm".into()],
                env: Vec::new(),
            }),
        }
    }

    #[test]
    fn says_what_is_missing_then_runs_the_projects_script() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        let project = dir.path().join("app");
        std::fs::create_dir_all(&project).unwrap();
        let message = || NodeApp.prepare(&c).unwrap_err().message;
        assert!(message().contains("no package.json"));
        std::fs::write(project.join("package.json"), "{}").unwrap();
        assert!(message().contains("no \"dev\" script"));
        std::fs::write(
            project.join("package.json"),
            r#"{"scripts":{"dev":"vite"},"devDependencies":{"vite":"8"}}"#,
        )
        .unwrap();
        assert!(message().contains("no npm"));
        let npm = NodeApp::npm_cli(&c);
        std::fs::create_dir_all(npm.parent().unwrap()).unwrap();
        std::fs::write(&npm, "").unwrap();
        assert!(message().contains("npm install"));
        std::fs::create_dir_all(project.join("node_modules")).unwrap();
        NodeApp.prepare(&c).unwrap();

        let l = NodeApp.launch(&c);
        let args: Vec<_> = l.args.iter().map(|a| a.to_string_lossy()).collect();
        assert_eq!(
            args[1..],
            [
                "run",
                "dev",
                "--",
                "--port",
                "5201",
                "--strictPort",
                "--host",
                "127.0.0.1"
            ]
        );
        assert_eq!(l.cwd, project);
        let env: BTreeMap<_, _> = l.env.into_iter().collect();
        assert_eq!(env["PORT"], "5201");
        assert_eq!(env["__VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS"], ".app.test");
        assert!(env["PATH"].starts_with(&c.install_dir.display().to_string()));
        assert!(env["PATH"].contains(r"C:\pnpm"));
    }
}
