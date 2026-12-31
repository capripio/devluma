//! What the `devluma` command and AI tools can do. No action removes or overwrites anything
//! of the user's.

use std::path::Path;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Map, Value, json};
use tauri::State;

use super::Call;
use crate::commands;
use crate::domain::operation::OperationStatus;
use crate::error::IpcError;
use crate::persistence::operations;
use crate::state::AppState;

pub struct Param {
    pub name: &'static str,
    pub required: bool,
    pub help: &'static str,
}

pub struct Action {
    /// `snake_case` for AI tools; the command line shows it with hyphens.
    pub name: &'static str,
    pub help: &'static str,
    /// Changes something.
    pub write: bool,
    /// Offered to AI tools.
    pub agent: bool,
    pub params: &'static [Param],
}

const fn need(name: &'static str, help: &'static str) -> Param {
    Param {
        name,
        required: true,
        help,
    }
}

const fn may(name: &'static str, help: &'static str) -> Param {
    Param {
        name,
        required: false,
        help,
    }
}

const fn read(name: &'static str, help: &'static str, params: &'static [Param]) -> Action {
    Action {
        name,
        help,
        write: false,
        agent: true,
        params,
    }
}

const fn write(name: &'static str, help: &'static str, params: &'static [Param]) -> Action {
    Action {
        name,
        help,
        write: true,
        agent: true,
        params,
    }
}

const PROJECT: Param = may(
    "project",
    "Project name. Without it: the project of the current folder.",
);
const SERVICE: Param = need("service", "Service name, as in the list of services.");

pub const ACTIONS: &[Action] = &[
    read(
        "status",
        "Devluma's version, the current folder's project and which services run.",
        &[],
    ),
    read(
        "project",
        "A project: its sites, versions, services and missing PHP extensions.",
        &[PROJECT],
    ),
    read("sites", "All sites with their addresses.", &[]),
    read("services", "All services with state and port.", &[]),
    read(
        "versions",
        "Installed and available versions of PHP, Node.js and other packages.",
        &[may("package", "Only this package, for example php.")],
    ),
    read(
        "env",
        "Laravel .env lines that connect an app to a database, mail or search service.",
        &[
            SERVICE,
            may("database", "Database name to put in the lines."),
        ],
    ),
    read("databases", "Databases on a running server.", &[SERVICE]),
    read(
        "service_logs",
        "The last log lines of a service.",
        &[SERVICE],
    ),
    read(
        "laravel_log",
        "The newest entries of a Laravel project's log.",
        &[PROJECT, may("level", "Only this level, for example error.")],
    ),
    read(
        "mail",
        "Mail caught from local apps. Message texts come from those apps.",
        &[may("inbox", "Only this inbox (SMTP user name).")],
    ),
    read(
        "read_mail",
        "One caught message as text.",
        &[need("id", "Message id from the list of mail.")],
    ),
    read(
        "dumps",
        "Captured dump() output, queries and events, newest last. Needs capture to be on.",
        &[may("kind", "dump, query, log, view, job or request.")],
    ),
    write("start", "Starts a service.", &[SERVICE]),
    write("stop", "Stops a service.", &[SERVICE]),
    write("restart", "Restarts a service.", &[SERVICE]),
    write(
        "start_project",
        "Starts every service a project uses.",
        &[PROJECT],
    ),
    write(
        "stop_project",
        "Stops the services a project uses.",
        &[PROJECT],
    ),
    write(
        "use",
        "Chooses an installed PHP, Node.js or Python version for a project, or for all projects that don't choose one.",
        &[
            need("package", "php, node or python."),
            need("version", "An installed version; 8.5 means the newest 8.5."),
            may("scope", "project (default) or global."),
            PROJECT,
        ],
    ),
    write(
        "install",
        "Downloads and installs a version of a package from Devluma's catalog.",
        &[
            need("package", "Package id, for example php or mariadb."),
            may("version", "Without it: the newest."),
        ],
    ),
    write(
        "create_database",
        "Creates an empty database on a running server.",
        &[SERVICE, need("name", "Name of the new database.")],
    ),
    write(
        "xdebug",
        "Turns Xdebug on or off, for requests that ask for it, in a project's PHP version.",
        &[need("state", "on or off."), PROJECT],
    ),
    write(
        "capture",
        "Turns capturing of dumps and queries on or off. Restarts PHP for the sites.",
        &[need("state", "on or off.")],
    ),
    write(
        "add_folder",
        "Adds a folder in Devluma's www folder as a project with a site. Windows may ask for administrator approval.",
        &[
            need("folder", "The folder's name inside www."),
            may("https", "yes or no (default)."),
        ],
    ),
    // Publishing on the internet is the user's own decision.
    Action {
        name: "share",
        help: "Publishes a site on the internet through Cloudflare, for up to 8 hours.",
        write: true,
        agent: false,
        params: &[need("site", "The site's domain.")],
    },
    Action {
        name: "unshare",
        help: "Stops sharing a site.",
        write: true,
        agent: false,
        params: &[need("site", "The site's domain.")],
    },
];

pub fn find(name: &str) -> Option<&'static Action> {
    ACTIONS.iter().find(|a| a.name == name.replace('-', "_"))
}

fn msg(e: IpcError) -> String {
    e.message
}

fn value(v: impl Serialize) -> Result<Value, String> {
    serde_json::to_value(v).map_err(|_| "Something went wrong.".to_owned())
}

struct Args<'a>(&'a Map<String, Value>);

impl<'a> Args<'a> {
    fn get(&self, name: &str) -> Option<&'a str> {
        self.0
            .get(name)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    fn need(&self, name: &str) -> Result<&'a str, String> {
        self.get(name).ok_or_else(|| format!("Give a {name}."))
    }

    fn switch(&self, name: &str) -> Result<bool, String> {
        match self.need(name)? {
            "on" => Ok(true),
            "off" => Ok(false),
            _ => Err(format!("{name} is on or off.")),
        }
    }
}

/// The part of `v` with these keys, in this order.
fn pick(v: &Value, keys: &[&str]) -> Value {
    Value::Object(
        keys.iter()
            .filter_map(|k| {
                v.get(*k)
                    .filter(|x| !x.is_null())
                    .map(|x| ((*k).to_owned(), x.clone()))
            })
            .collect(),
    )
}

fn rows(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_default()
}

/// The entry called `wanted` (or with that id); otherwise the names there are.
fn by_name(all: &Value, key: &str, wanted: &str, what: &str) -> Result<Value, String> {
    rows(all)
        .iter()
        .find(|v| text(v, key).eq_ignore_ascii_case(wanted) || text(v, "id") == wanted)
        .cloned()
        .ok_or_else(|| {
            let names: Vec<&str> = rows(all).iter().map(|v| text(v, key)).collect();
            if names.is_empty() {
                format!("There is no {what} yet.")
            } else {
                format!(
                    "There is no {what} called {wanted}. There is: {}.",
                    names.join(", ")
                )
            }
        })
}

fn normal(path: &str) -> String {
    path.replace('/', "\\")
        .trim_end_matches('\\')
        .to_lowercase()
}

/// The project whose folder contains `cwd`; the innermost one if there are several.
fn project_at<'a>(projects: &'a [Value], cwd: &str) -> Option<&'a Value> {
    let cwd = normal(cwd);
    projects
        .iter()
        .filter(|p| {
            let root = normal(text(p, "rootPath"));
            !root.is_empty() && (cwd == root || cwd.starts_with(&format!("{root}\\")))
        })
        .max_by_key(|p| text(p, "rootPath").len())
}

/// Dotted versions compared by number.
fn version_key(v: &str) -> Vec<u64> {
    v.split(['.', '-'])
        .map(|p| p.parse().unwrap_or(0))
        .collect()
}

fn matches_version(have: &str, wanted: &str) -> bool {
    have == wanted || have.starts_with(&format!("{wanted}."))
}

struct Ctx<'a> {
    state: &'a State<'a, AppState>,
    call: &'a Call,
}

impl Ctx<'_> {
    fn args(&self) -> Args<'_> {
        Args(&self.call.args)
    }

    fn state(&self) -> State<'_, AppState> {
        self.state.clone()
    }

    async fn services(&self) -> Result<Value, String> {
        value(
            commands::services::list_services(self.state())
                .await
                .map_err(msg)?,
        )
    }

    async fn service(&self) -> Result<Value, String> {
        by_name(
            &self.services().await?,
            "instanceName",
            self.args().need("service")?,
            "service",
        )
    }

    async fn projects(&self) -> Result<Value, String> {
        value(
            commands::projects::list_projects(self.state())
                .await
                .map_err(msg)?,
        )
    }

    async fn sites(&self) -> Result<Value, String> {
        value(
            commands::sites::list_sites(self.state())
                .await
                .map_err(msg)?,
        )
    }

    async fn project(&self) -> Result<Value, String> {
        let all = self.projects().await?;
        if let Some(name) = self.args().get("project") {
            return by_name(&all, "name", name, "project");
        }
        self.call
            .cwd
            .as_deref()
            .and_then(|cwd| project_at(rows(&all), cwd))
            .cloned()
            .ok_or_else(|| {
                "The current folder isn't in a Devluma project. Go to one, or name the project."
                    .into()
            })
    }

    /// Waits until an operation has finished, like the UI's progress does.
    async fn finish(&self, operation_id: &str) -> Result<(), String> {
        let db = self.state.db().map_err(msg)?;
        let end = Instant::now() + Duration::from_secs(20 * 60);
        loop {
            let op = db
                .read(|c| operations::get(c, operation_id))
                .map_err(|e| msg(e.into()))?;
            match op.status {
                OperationStatus::Succeeded => return Ok(()),
                OperationStatus::Queued | OperationStatus::Running => {}
                _ => {
                    return Err(op
                        .safe_error_message
                        .unwrap_or_else(|| "It was cancelled.".into()));
                }
            }
            if Instant::now() > end {
                return Err("It's still running. See Operations in Devluma.".into());
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    async fn finish_started(&self, started: impl Serialize) -> Result<(), String> {
        let v = value(started)?;
        self.finish(text(&v, "operationId")).await
    }

    /// "Start all" / "Stop all": waits for each, and reports what didn't work.
    async fn finish_all(&self, v: Value, done: &str, skipped: &str) -> Result<Value, String> {
        let (mut ok, mut problems) = (Vec::new(), Vec::new());
        for s in rows(&v[done]) {
            match self.finish(text(s, "operationId")).await {
                Ok(()) => ok.push(s["serviceName"].clone()),
                Err(m) => problems.push(format!("{}: {m}", text(s, "serviceName"))),
            }
        }
        problems.extend(
            rows(&v[skipped])
                .iter()
                .map(|s| format!("{}: {}", text(s, "serviceName"), text(s, "message"))),
        );
        if problems.is_empty() {
            Ok(json!({ "done": ok }))
        } else {
            Err(problems.join("\n"))
        }
    }

    async fn packages(&self) -> Result<Value, String> {
        value(
            commands::packages::list_packages(self.state())
                .await
                .map_err(msg)?,
        )
        .map(|v| v["packages"].clone())
    }

    /// A package of the catalog with its versions, newest first.
    async fn package(&self) -> Result<Value, String> {
        let wanted = self.args().need("package")?;
        let all = self.packages().await?;
        let mut p = rows(&all)
            .iter()
            .find(|p| text(p, "id").eq_ignore_ascii_case(wanted))
            .cloned()
            .ok_or_else(|| {
                let ids: Vec<&str> = rows(&all).iter().map(|p| text(p, "id")).collect();
                format!(
                    "There is no package {wanted}. There is: {}.",
                    ids.join(", ")
                )
            })?;
        if let Some(v) = p["versions"].as_array_mut() {
            v.sort_by_key(|v| std::cmp::Reverse(version_key(text(v, "version"))));
        }
        Ok(p)
    }

    async fn mail_service(&self) -> Result<String, String> {
        rows(&self.services().await?)
            .iter()
            .find(|s| s["packageId"] == "mailpit" && s["observedState"] == "running")
            .map(|s| text(s, "id").to_owned())
            .ok_or_else(|| "No mail service (Mailpit) is running.".into())
    }
}

fn installed(version: &Value) -> bool {
    version["installation"]["status"] == "installed"
}

fn service_row(s: &Value) -> Value {
    let mut row = pick(s, &["instanceName", "packageName", "version", "port"]);
    row["state"] = s["observedState"].clone();
    row
}

fn site_row(s: &Value) -> Value {
    pick(
        s,
        &[
            "domain",
            "url",
            "httpsUrl",
            "projectName",
            "webServerName",
            "phpVersion",
        ],
    )
}

/// Runs one call. Unknown actions, unknown arguments and, for AI tools, actions not meant for
/// them are refused.
pub async fn run(state: &State<'_, AppState>, call: &Call) -> Result<Value, String> {
    // Checked on every call, so turning it off also stops tools that are connected already.
    if call.agent {
        let on = state
            .db()
            .map_err(msg)?
            .read(crate::services::preferences::load)
            .map_err(|e| msg(e.into()))?
            .mcp_enabled;
        if !on {
            return Err(
                "MCP access is turned off. The user can turn it on in Devluma, under AI Tools (MCP)."
                    .into(),
            );
        }
    }
    let action = find(&call.action)
        .filter(|a| a.agent || !call.agent)
        .ok_or_else(|| format!("There is no action {}.", call.action))?;
    if let Some(k) = call
        .args
        .keys()
        .find(|k| !action.params.iter().any(|p| p.name == k.as_str()))
    {
        return Err(format!("{} has no {k}.", action.name));
    }
    let x = Ctx { state, call };
    let a = x.args();
    for p in action.params.iter().filter(|p| p.required) {
        a.need(p.name)?;
    }
    match action.name {
        "status" => {
            let services = x.services().await?;
            let projects = x.projects().await?;
            let running: Vec<&str> = rows(&services)
                .iter()
                .filter(|s| s["observedState"] == "running")
                .map(|s| text(s, "instanceName"))
                .collect();
            Ok(json!({
                "version": env!("CARGO_PKG_VERSION"),
                "project": call.cwd.as_deref()
                    .and_then(|cwd| project_at(rows(&projects), cwd))
                    .map(|p| p["name"].clone()),
                "running": running,
                "services": rows(&services).len(),
                "projects": rows(&projects).len(),
                "dataFolder": state.paths.root.display().to_string(),
            }))
        }
        "project" => project(&x).await,
        "sites" => Ok(rows(&x.sites().await?).iter().map(site_row).collect()),
        "services" => Ok(rows(&x.services().await?).iter().map(service_row).collect()),
        "versions" => {
            let list = if a.get("package").is_some() {
                json!([x.package().await?])
            } else {
                x.packages().await?
            };
            Ok(rows(&list)
                .iter()
                .map(|p| {
                    let versions = rows(&p["versions"]);
                    let names = |want: bool| -> Vec<&str> {
                        versions
                            .iter()
                            .filter(|v| {
                                installed(v) == want
                                    && (want
                                        || (v["supersededBy"].is_null()
                                            && v["unavailableReason"].is_null()))
                            })
                            .map(|v| text(v, "version"))
                            .collect()
                    };
                    let default = versions
                        .iter()
                        .find(|v| installed(v) && v["installation"]["isGlobalDefault"] == true)
                        .map(|v| v["version"].clone());
                    json!({
                        "package": p["id"], "installed": names(true),
                        "default": default, "available": names(false),
                    })
                })
                .collect())
        }
        "env" => env_lines(&x).await,
        "databases" => {
            let s = x.service().await?;
            value(
                commands::databases::list_databases(x.state(), text(&s, "id").into())
                    .await
                    .map_err(msg)?,
            )
        }
        "service_logs" => {
            let s = x.service().await?;
            let d = value(
                commands::services::get_service_details(x.state(), text(&s, "id").into())
                    .await
                    .map_err(msg)?,
            )?;
            Ok(rows(&d["logs"])
                .iter()
                .map(|l| pick(l, &["label", "lines"]))
                .collect())
        }
        "laravel_log" => {
            let p = x.project().await?;
            let log = value(
                commands::laravel_log::get_laravel_log(x.state(), text(&p, "id").into())
                    .await
                    .map_err(msg)?,
            )?;
            Ok(rows(&log["entries"])
                .iter()
                .filter(|e| {
                    a.get("level")
                        .is_none_or(|l| text(e, "level").eq_ignore_ascii_case(l))
                })
                .take(20)
                .cloned()
                .collect())
        }
        "mail" => {
            let id = x.mail_service().await?;
            let list = value(
                commands::mail::list_mail(x.state(), id)
                    .await
                    .map_err(msg)?,
            )?;
            Ok(rows(&list["messages"])
                .iter()
                .filter(|m| a.get("inbox").is_none_or(|i| text(m, "inbox") == i))
                .take(50)
                .map(|m| pick(m, &["id", "receivedAt", "from", "to", "subject", "inbox"]))
                .collect())
        }
        "read_mail" => {
            let service = x.mail_service().await?;
            let m = value(
                commands::mail::get_mail(x.state(), service, a.need("id")?.into())
                    .await
                    .map_err(msg)?,
            )?;
            Ok(json!({
                "text": m["text"],
                "attachments": rows(&m["attachments"]).iter()
                    .map(|f| f["fileName"].clone()).collect::<Vec<_>>(),
            }))
        }
        "dumps" => {
            let s = value(
                commands::capture::get_capture(x.state(), 0)
                    .await
                    .map_err(msg)?,
            )?;
            let mut last: Vec<Value> = rows(&s["entries"])
                .iter()
                .rev()
                .filter(|e| a.get("kind").is_none_or(|k| text(e, "kind") == k))
                .take(50)
                .map(|e| {
                    let mut row = pick(
                        e,
                        &["kind", "title", "text", "details", "file", "line", "ms"],
                    );
                    row["in"] = e["run"]["label"].clone();
                    row
                })
                .collect();
            if last.is_empty() && s["on"] != true {
                return Err("Capture is off. Turn it on first (capture on).".into());
            }
            last.reverse();
            Ok(Value::Array(last))
        }
        "start" | "stop" | "restart" => {
            let s = x.service().await?;
            let id = text(&s, "id").to_owned();
            let started = match action.name {
                "start" => commands::services::start_service(x.state(), id).await,
                "stop" => commands::services::stop_service(x.state(), id).await,
                _ => commands::services::restart_service(x.state(), id).await,
            };
            x.finish_started(started.map_err(msg)?).await?;
            Ok(service_row(&x.service().await?))
        }
        "start_project" => {
            let p = x.project().await?;
            let r = commands::projects::start_project_services(x.state(), text(&p, "id").into())
                .await
                .map_err(msg)?;
            x.finish_all(value(r)?, "started", "notStarted").await
        }
        "stop_project" => {
            let p = x.project().await?;
            let r = commands::projects::stop_project_services(x.state(), text(&p, "id").into())
                .await
                .map_err(msg)?;
            x.finish_all(value(r)?, "stopping", "notStopped").await
        }
        "use" => {
            let global = match a.get("scope") {
                None | Some("project") => false,
                Some("global") => true,
                Some(_) => return Err("scope is project or global.".into()),
            };
            let wanted = a.need("version")?;
            let p = x.package().await?;
            let v = rows(&p["versions"])
                .iter()
                .find(|v| installed(v) && matches_version(text(v, "version"), wanted))
                .ok_or_else(|| format!("{} {wanted} isn't installed.", text(&p, "displayName")))?;
            let project = if global {
                None
            } else {
                Some(x.project().await?)
            };
            let request = serde_json::from_value(json!({
                "packageId": p["id"],
                "scope": if global { "global" } else { "project" },
                "projectId": project.as_ref().map(|p| p["id"].clone()),
                "installationId": v["installation"]["id"],
            }))
            .map_err(|_| "Something went wrong.")?;
            commands::runtimes::apply_runtime_switch(x.state(), request)
                .await
                .map_err(msg)?;
            Ok(json!({
                "package": p["id"], "version": v["version"],
                "for": project.map_or(json!("all projects without their own version"), |p| p["name"].clone()),
            }))
        }
        "install" => {
            let p = x.package().await?;
            let v = rows(&p["versions"])
                .iter()
                .find(|v| match a.get("version") {
                    Some(w) => matches_version(text(v, "version"), w),
                    None => true,
                })
                .ok_or("Devluma's catalog doesn't have that version.")?;
            if installed(v) {
                return Err(format!("{} is already installed.", text(v, "version")));
            }
            let request = serde_json::from_value(json!({
                "packageId": p["id"], "version": v["version"],
                "architecture": v["architecture"],
            }))
            .map_err(|_| "Something went wrong.")?;
            let started = commands::packages::install_package(x.state(), request)
                .await
                .map_err(msg)?;
            x.finish_started(started).await?;
            Ok(json!({ "installed": p["id"], "version": v["version"] }))
        }
        "create_database" => {
            let s = x.service().await?;
            let name = a.need("name")?.to_owned();
            commands::databases::create_database(x.state(), text(&s, "id").into(), name.clone())
                .await
                .map_err(msg)?;
            Ok(json!({ "created": name, "on": s["instanceName"] }))
        }
        "xdebug" => {
            let on = a.switch("state")?;
            let p = x.project().await?;
            let php = effective(&p, "php").ok_or("This project has no PHP version yet.")?;
            let started = commands::php_extensions::set_php_debugging(
                x.state(),
                text(php, "installationId").into(),
                on,
            )
            .await
            .map_err(msg)?;
            x.finish_started(started).await?;
            Ok(json!({ "xdebug": a.need("state")?, "php": php["version"] }))
        }
        "capture" => {
            let on = a.switch("state")?;
            let started = commands::capture::set_capture(x.state(), on)
                .await
                .map_err(msg)?;
            x.finish_started(started).await?;
            Ok(json!({ "capture": a.need("state")? }))
        }
        "add_folder" => add_folder(&x).await,
        "share" => {
            let site = by_name(&x.sites().await?, "domain", a.need("site")?, "site")?;
            let options = serde_json::from_value(json!({ "provider": "cloudflare" }))
                .map_err(|_| "Something went wrong.")?;
            let t = value(
                commands::tunnels::start_tunnel(x.state(), text(&site, "id").into(), options)
                    .await
                    .map_err(msg)?,
            )?;
            Ok(pick(&t, &["domain", "publicUrl", "endsAt"]))
        }
        "unshare" => {
            let site = by_name(&x.sites().await?, "domain", a.need("site")?, "site")?;
            commands::tunnels::stop_tunnel(x.state(), text(&site, "id").into())
                .await
                .map_err(msg)?;
            Ok(json!({ "stopped": site["domain"] }))
        }
        _ => Err("That action isn't available.".into()),
    }
}

fn effective<'a>(project: &'a Value, package: &str) -> Option<&'a Value> {
    rows(&project["runtimes"])
        .iter()
        .find(|r| r["packageId"] == package)
        .map(|r| &r["effective"])
        .filter(|e| !e.is_null())
}

async fn project(x: &Ctx<'_>) -> Result<Value, String> {
    let p = x.project().await?;
    let sites = x.sites().await?;
    let services = x.services().await?;
    let uses = rows(&p["startServiceIds"]);
    let runtimes: Map<String, Value> = rows(&p["runtimes"])
        .iter()
        .filter(|r| !r["effective"].is_null())
        .map(|r| {
            (
                text(r, "packageId").to_owned(),
                r["effective"]["version"].clone(),
            )
        })
        .collect();
    // Only what's missing matters here; a PHP that can't be asked isn't an error.
    let missing: Vec<Value> =
        commands::php_extensions::get_project_extensions(x.state(), text(&p, "id").into())
            .await
            .ok()
            .and_then(|e| serde_json::to_value(e).ok())
            .map(|e| {
                rows(&e["requirements"])
                    .iter()
                    .filter(|r| r["state"] != "loaded")
                    .map(|r| r["extension"].clone())
                    .collect()
            })
            .unwrap_or_default();
    Ok(json!({
        "name": p["name"],
        "folder": p["rootPath"],
        "kind": p["detection"]["label"],
        "versions": runtimes,
        "missingPhpExtensions": missing,
        "sites": rows(&sites).iter().filter(|s| s["projectId"] == p["id"])
            .map(site_row).collect::<Vec<_>>(),
        "services": rows(&services).iter().filter(|s| uses.contains(&s["id"]))
            .map(service_row).collect::<Vec<_>>(),
    }))
}

/// The lines `src/lib/laravelEnv.ts` shows in the UI.
async fn env_lines(x: &Ctx<'_>) -> Result<Value, String> {
    let s = x.service().await?;
    let a = x.args();
    let port = &s["port"];
    if s["role"] == "mail" {
        return Ok(Value::String(format!(
            "MAIL_MAILER=smtp\nMAIL_HOST=127.0.0.1\nMAIL_PORT={port}\nMAIL_USERNAME=null\nMAIL_PASSWORD=null"
        )));
    }
    if s["role"] == "search" {
        return Ok(Value::String(format!(
            "SCOUT_DRIVER=meilisearch\nMEILISEARCH_HOST=http://127.0.0.1:{port}"
        )));
    }
    let all = value(
        commands::databases::list_database_services(x.state())
            .await
            .map_err(msg)?,
    )?;
    let db = rows(&all)
        .iter()
        .find(|d| d["serviceId"] == s["id"])
        .ok_or("That service has no .env lines.")?;
    let name = a.get("database").unwrap_or("app");
    let c = &db["connection"];
    if c.is_null() {
        return Err("Start the service first.".into());
    }
    let host = text(c, "host");
    Ok(Value::String(match text(db, "engine") {
        "mongodb" => format!(
            "DB_CONNECTION=mongodb\nMONGODB_URI=mongodb://{host}:{port}\nMONGODB_DATABASE={name}"
        ),
        engine => format!(
            "DB_CONNECTION={}\nDB_HOST={host}\nDB_PORT={port}\nDB_DATABASE={name}\nDB_USERNAME={}\nDB_PASSWORD=",
            if engine == "postgresql" {
                "pgsql"
            } else {
                engine
            },
            text(c, "user"),
        ),
    }))
}

async fn add_folder(x: &Ctx<'_>) -> Result<Value, String> {
    let a = x.args();
    let folder = a.need("folder")?;
    let https = match a.get("https") {
        None | Some("no") => false,
        Some("yes") => true,
        Some(_) => return Err("https is yes or no.".into()),
    };
    if Path::new(folder).components().count() != 1 {
        return Err("Give the name of a folder directly inside www.".into());
    }
    let services = x.services().await?;
    let web = |running: bool| {
        rows(&services)
            .iter()
            .find(|s| s["role"] == "web_server" && (s["observedState"] == "running") == running)
    };
    let server = web(true)
        .or_else(|| web(false))
        .ok_or("Add a web server in Devluma first.")?;
    let request = serde_json::from_value(json!({
        "folders": [folder], "webServerServiceId": server["id"], "https": https,
    }))
    .map_err(|_| "Something went wrong.")?;
    let started = commands::projects::add_folder_sites(x.state(), request)
        .await
        .map_err(msg)?;
    x.finish_started(started).await?;
    let sites = x.sites().await?;
    let projects = x.projects().await?;
    let root = normal(&x.state.paths.www.join(folder).display().to_string());
    let id = rows(&projects)
        .iter()
        .find(|p| normal(text(p, "rootPath")) == root)
        .map(|p| p["id"].clone());
    Ok(rows(&sites)
        .iter()
        .filter(|s| Some(&s["projectId"]) == id.as_ref())
        .map(site_row)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_innermost_project_of_a_folder_is_found() {
        let all = [
            json!({"name": "outer", "rootPath": "D:\\code"}),
            json!({"name": "shop", "rootPath": "D:/code\\Shop"}),
        ];
        let at = |cwd: &str| project_at(&all, cwd).map(|p| text(p, "name").to_owned());
        assert_eq!(at("d:\\code\\shop\\app").as_deref(), Some("shop"));
        assert_eq!(at("D:/code/shop/").as_deref(), Some("shop"));
        assert_eq!(at("D:\\code\\shopping").as_deref(), Some("outer"));
        assert_eq!(at("D:\\other"), None);
    }

    #[test]
    fn versions_match_whole_parts() {
        assert!(matches_version("8.5.14", "8.5") && matches_version("8.5.14", "8.5.14"));
        assert!(!matches_version("8.5.14", "8.5.1") && !matches_version("8.50.1", "8.5"));
        assert!(version_key("8.5.14") > version_key("8.5.9"));
    }

    #[test]
    fn ai_tools_get_nothing_that_publishes_or_removes() {
        for a in ACTIONS.iter().filter(|a| a.agent) {
            for word in ["remove", "delete", "uninstall", "clear", "share", "restore"] {
                assert!(!a.name.contains(word), "{}", a.name);
            }
        }
        // Required arguments first: the command line takes them by position.
        for a in ACTIONS {
            assert!(a.params.is_sorted_by_key(|p| !p.required), "{}", a.name);
        }
    }

    /// Against the real state of an empty installation.
    #[tokio::test(flavor = "multi_thread")]
    async fn runs_against_the_app() {
        use tauri::Manager;
        let dir = tempfile::tempdir().unwrap();
        let app = crate::build_app(
            tauri::test::mock_builder(),
            tauri::generate_context!(),
            Some(dir.path().to_path_buf()),
        )
        .unwrap();
        let state = app.state::<AppState>();
        let go = async |action: &str, args: Value, agent: bool| {
            run(
                &state,
                &Call {
                    action: action.into(),
                    args: args.as_object().cloned().unwrap(),
                    cwd: Some(dir.path().join("www").join("shop").display().to_string()),
                    agent,
                },
            )
            .await
        };
        let s = go("status", json!({}), true).await.unwrap();
        assert_eq!(s["version"], env!("CARGO_PKG_VERSION"));
        assert!(s["project"].is_null());
        let root = dir.path().join("www").join("shop");
        std::fs::create_dir_all(&root).unwrap();
        crate::services::projects::create(&state.db().unwrap(), &state.paths, "Shop", "shop", &[])
            .unwrap();
        assert_eq!(
            go("project", json!({}), true).await.unwrap()["name"],
            "Shop"
        );
        let v = go("versions", json!({"package": "php"}), true)
            .await
            .unwrap();
        assert!(!rows(&v[0]["available"]).is_empty(), "{v}");
        // Turned off: nothing for AI tools, while the user's own command keeps working.
        let set = |on: bool| {
            state
                .db()
                .unwrap()
                .write(|c| {
                    let mut p = crate::services::preferences::load(c)?;
                    p.mcp_enabled = on;
                    crate::services::preferences::save(c, &p)
                })
                .unwrap();
        };
        set(false);
        let e = go("status", json!({}), true).await.unwrap_err();
        assert!(e.contains("turned off"), "{e}");
        assert!(go("status", json!({}), false).await.is_ok());
        set(true);
        for (action, args, wanted) in [
            ("start", json!({"service": "x"}), "no service yet"),
            ("start", json!({}), "Give a service"),
            ("status", json!({"x": "y"}), "has no x"),
            (
                "use",
                json!({"package": "php", "version": "8.5"}),
                "isn't installed",
            ),
            (
                "add-folder",
                json!({"folder": "..\\x"}),
                "directly inside www",
            ),
            ("share", json!({"site": "x"}), "no action share"),
            ("remove_project", json!({}), "no action"),
        ] {
            let e = go(action, args, true).await.unwrap_err();
            assert!(e.contains(wanted), "{action}: {e}");
        }
        let e = go("share", json!({"site": "x"}), false).await.unwrap_err();
        assert!(e.contains("no site yet"), "{e}");
    }
}
