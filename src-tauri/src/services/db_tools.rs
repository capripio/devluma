//! Database tools (ADR 0021): phpMyAdmin and Adminer (PHP web apps served by PHP's built-in
//! server, signed in automatically), HeidiSQL (a desktop client opened already connected)
//! and the pgAdmin 4 that comes with Devluma's PostgreSQL package.
//!
//! Opening a tool starts the database server first if it's stopped. Web tools run as one
//! on-demand service per tool (`supervisor::web_tools`); desktop tools are launched like a
//! terminal window and belong to the user. No password is ever passed: Devluma's servers
//! have none and accept this computer only.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::journal::{Journal, ProgressSink};
use super::supervisor::Supervisor;
use super::supervisor::behavior::{Failure, failure};
use super::supervisor::web_tools::WebToolRequest;
use crate::domain::adapter::{AdapterId, DbEngine};
use crate::error::{ErrorCode, IpcError};
use crate::persistence::installations::{self, InstallStatus, Installation};
use crate::persistence::operations::NewOperation;
use crate::persistence::services::{self, ServiceInstance};
use crate::persistence::{Database, DbError};

pub const OPERATION_TYPE: &str = "open_db_tool";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DbTool {
    Phpmyadmin,
    Adminer,
    Heidisql,
    Pgadmin,
}

impl DbTool {
    pub const ALL: [DbTool; 4] = [
        DbTool::Phpmyadmin,
        DbTool::Adminer,
        DbTool::Heidisql,
        DbTool::Pgadmin,
    ];

    /// The catalog package that provides the tool (pgAdmin comes with PostgreSQL).
    fn adapter(self) -> Option<AdapterId> {
        match self {
            Self::Phpmyadmin => Some(AdapterId::Phpmyadmin),
            Self::Adminer => Some(AdapterId::Adminer),
            Self::Heidisql => Some(AdapterId::Heidisql),
            Self::Pgadmin => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Phpmyadmin => "phpMyAdmin",
            Self::Adminer => "Adminer",
            Self::Heidisql => "HeidiSQL",
            Self::Pgadmin => "pgAdmin 4",
        }
    }

    fn engines(self) -> &'static [DbEngine] {
        match self.adapter() {
            Some(a) => a.db_tool_engines(),
            None => &[DbEngine::Postgresql],
        }
    }

    fn web(self) -> bool {
        self.adapter().is_some_and(AdapterId::is_web_db_tool)
    }

    /// PHP the tool supports, from its publisher: minimum, and the first unsupported line.
    /// phpMyAdmin 5.2: ">=7.2,<8.4" (phpmyadmin.net version.json, 5.2.3). Adminer: ">=7.4"
    /// (composer.json, 6.3.1).
    fn php_range(self) -> ((u64, u64), Option<(u64, u64)>) {
        match self {
            Self::Phpmyadmin => ((7, 2), Some((8, 4))),
            _ => ((7, 4), None),
        }
    }
}

/// One tool for one database service, as the Databases page offers it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DbToolChoice {
    pub service_id: String,
    pub tool: DbTool,
    pub name: &'static str,
    /// Opens in the browser (true) or as a Windows program.
    pub web: bool,
    /// The account the tool signs in with (`root` / `postgres`).
    pub user: &'static str,
    pub available: bool,
    /// Why it can't be opened yet, in plain language.
    pub reason: Option<String>,
    /// The catalog package to install when that's what's missing.
    pub install_package_id: Option<String>,
    /// The tool's address when its service is already running for this server.
    pub url: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenedTool {
    pub tool: DbTool,
    pub operation_id: String,
    /// Web tools: the address that was opened in the browser.
    pub url: Option<String>,
    /// Something the user should know (e.g. an unsupported PHP version had to be used).
    pub note: Option<String>,
}

/// How tools reach the user: the browser for web tools, a new program window otherwise.
pub trait Opener: Send + Sync {
    fn open_url(&self, url: &str) -> std::io::Result<()>;
    fn launch(&self, exe: &Path, args: &[String]) -> std::io::Result<()>;
}

pub struct SystemOpener;

impl Opener for SystemOpener {
    fn open_url(&self, url: &str) -> std::io::Result<()> {
        crate::platform::process::open_url(url)
    }

    fn launch(&self, exe: &Path, args: &[String]) -> std::io::Result<()> {
        crate::platform::process::launch_app(exe, args)
    }
}

pub struct DbToolService {
    db: Arc<Database>,
    supervisor: Arc<Supervisor>,
    progress: Arc<dyn ProgressSink>,
    opener: Arc<dyn Opener>,
}

fn db_fail(e: DbError) -> Failure {
    let i = IpcError::from(e);
    failure(i.code, i.message)
}

fn invalid(msg: impl Into<String>) -> Failure {
    failure(ErrorCode::ValidationError, msg)
}

fn version_of(i: &Installation) -> &str {
    i.package_version_id.split('@').nth(1).unwrap_or_default()
}

/// The installed version of a tool Devluma uses: the default if one is set, else the newest.
fn tool_installation(
    c: &rusqlite::Connection,
    package: &str,
) -> Result<Option<Installation>, DbError> {
    let all: Vec<_> = installations::list(c)?
        .into_iter()
        .filter(|i| i.package_id == package && i.status == InstallStatus::Installed)
        .collect();
    if let Some(d) = all.iter().find(|i| i.is_global_default) {
        return Ok(Some(d.clone()));
    }
    super::composer::newest_installed(c, package)
}

/// A PHP installation for a web tool: the newest one the tool supports (the global default
/// first, if it's supported). When only newer, unsupported lines are installed, the newest
/// is used with a note; older than the minimum is refused.
pub fn choose_php<'a>(
    tool: DbTool,
    phps: &'a [Installation],
) -> Result<(&'a Installation, Option<String>), String> {
    let ((min_a, min_b), below) = tool.php_range();
    let line = |i: &Installation| {
        let k = super::composer::version_key(version_of(i));
        (
            k.first().copied().unwrap_or(0),
            k.get(1).copied().unwrap_or(0),
        )
    };
    let usable: Vec<&Installation> = phps
        .iter()
        .filter(|i| i.package_id == "php" && i.status == InstallStatus::Installed)
        .filter(|i| line(i) >= (min_a, min_b))
        .collect();
    let newest = |list: &[&'a Installation]| {
        list.iter()
            .copied()
            .max_by_key(|i| super::composer::version_key(version_of(i)))
    };
    let supported: Vec<&Installation> = usable
        .iter()
        .copied()
        .filter(|i| below.is_none_or(|b| line(i) < b))
        .collect();
    if let Some(d) = supported.iter().find(|i| i.is_global_default) {
        return Ok((d, None));
    }
    if let Some(i) = newest(&supported) {
        return Ok((i, None));
    }
    match (newest(&usable), below) {
        (Some(i), Some((a, b))) => Ok((
            i,
            Some(format!(
                "{} supports PHP {min_a}.{min_b} to {a}.{}; no such version is installed, so it runs on PHP {}. If something doesn't work, install PHP {a}.{} from Runtimes & Packages.",
                tool.name(),
                b.saturating_sub(1),
                version_of(i),
                b.saturating_sub(1),
            )),
        )),
        (Some(i), None) => Ok((i, None)),
        (None, _) => Err(format!(
            "{} needs PHP {min_a}.{min_b} or newer. Install PHP from Runtimes & Packages.",
            tool.name()
        )),
    }
}

/// HeidiSQL's command-line options (source/apphelpers.pas `ParseCommandLine`, v12.22).
/// Network types from `TNetType`: 0 = MariaDB/MySQL over TCP/IP, 8 = PostgreSQL over TCP/IP.
/// There's no password to pass.
pub fn heidisql_args(engine: DbEngine, port: u16) -> Option<Vec<String>> {
    let nettype = match engine {
        DbEngine::Mariadb | DbEngine::Mysql => 0,
        DbEngine::Postgresql => 8,
        DbEngine::Mongodb => return None,
    };
    Some(vec![
        format!("--nettype={nettype}"),
        "--host=127.0.0.1".into(),
        format!("--port={port}"),
        format!("--user={}", engine.admin_user()?),
    ])
}

/// pgAdmin 4 inside an EDB PostgreSQL package (`pgsql/pgAdmin 4/runtime/pgAdmin4.exe` in
/// the 18.6 archive; the catalog strips `pgsql/`).
pub fn pgadmin_exe(postgresql_install: &Path) -> PathBuf {
    postgresql_install
        .join("pgAdmin 4")
        .join("runtime")
        .join("pgAdmin4.exe")
}

/// What `open` needs for one tool and server, worked out before anything runs.
enum Plan {
    Web {
        tool_installation_id: String,
        php_installation_id: String,
        php_version: String,
        note: Option<String>,
    },
    Desktop {
        exe: PathBuf,
        args: Vec<String>,
    },
}

impl DbToolService {
    pub fn new(
        db: Arc<Database>,
        supervisor: Arc<Supervisor>,
        progress: Arc<dyn ProgressSink>,
    ) -> Arc<Self> {
        Self::with_opener(db, supervisor, progress, Arc::new(SystemOpener))
    }

    pub fn with_opener(
        db: Arc<Database>,
        supervisor: Arc<Supervisor>,
        progress: Arc<dyn ProgressSink>,
        opener: Arc<dyn Opener>,
    ) -> Arc<Self> {
        Arc::new(Self {
            db,
            supervisor,
            progress,
            opener,
        })
    }

    fn target(&self, id: &str) -> Result<(ServiceInstance, DbEngine), Failure> {
        let svc = self.db.read(|c| services::get(c, id)).map_err(db_fail)?;
        let engine = AdapterId::parse(&svc.lifecycle_adapter)
            .and_then(DbEngine::of)
            .ok_or_else(|| invalid("This service isn't a database server."))?;
        Ok((svc, engine))
    }

    /// Works out how `tool` opens `svc`, or why it can't: `Err((reason, package to install))`.
    fn plan(
        &self,
        c: &rusqlite::Connection,
        tool: DbTool,
        svc: &ServiceInstance,
        engine: DbEngine,
    ) -> Result<Result<Plan, (String, Option<String>)>, DbError> {
        if !tool.engines().contains(&engine) {
            return Ok(Err((
                format!(
                    "{} can't open {} servers.",
                    tool.name(),
                    engine.display_name()
                ),
                None,
            )));
        }
        let Some(adapter) = tool.adapter() else {
            // pgAdmin: inside the server's own package.
            let inst = installations::get(c, &svc.package_installation_id)?;
            let exe = pgadmin_exe(Path::new(&inst.install_path));
            return Ok(if exe.is_file() {
                Ok(Plan::Desktop {
                    exe,
                    args: Vec::new(),
                })
            } else {
                Err((
                    "This PostgreSQL package doesn't include pgAdmin 4.".into(),
                    None,
                ))
            });
        };
        let package = adapter.as_str();
        let Some(inst) = tool_installation(c, package)? else {
            return Ok(Err((
                format!("Install {} from Runtimes & Packages first.", tool.name()),
                Some(package.to_owned()),
            )));
        };
        if !tool.web() {
            let exe = Path::new(&inst.install_path).join("heidisql.exe");
            let port = svc.port.and_then(|p| u16::try_from(p).ok());
            return Ok(match (port, heidisql_args(engine, port.unwrap_or(0))) {
                (Some(_), Some(args)) => Ok(Plan::Desktop { exe, args }),
                _ => Err(("This server has no port.".into(), None)),
            });
        }
        let phps: Vec<Installation> = installations::list(c)?
            .into_iter()
            .filter(|i| i.package_id == "php")
            .collect();
        Ok(match choose_php(tool, &phps) {
            Ok((php, note)) => Ok(Plan::Web {
                tool_installation_id: inst.id,
                php_installation_id: php.id.clone(),
                php_version: version_of(php).to_owned(),
                note,
            }),
            Err(reason) => Err((reason, Some("php".into()))),
        })
    }

    /// Every tool for every MariaDB and PostgreSQL service, with what's missing.
    pub fn list(&self) -> Result<Vec<DbToolChoice>, Failure> {
        self.db
            .read(|c| {
                let all = services::list(c)?;
                let mut out = Vec::new();
                for svc in &all {
                    let Some(engine) =
                        AdapterId::parse(&svc.lifecycle_adapter).and_then(DbEngine::of)
                    else {
                        continue;
                    };
                    for tool in DbTool::ALL {
                        if !tool.engines().contains(&engine) {
                            continue;
                        }
                        let plan = self.plan(c, tool, svc, engine)?;
                        let url = tool.adapter().and_then(|a| {
                            let s = all.iter().find(|s| {
                                s.lifecycle_adapter == a.as_str() && s.observed_state.is_live()
                            })?;
                            let target = crate::persistence::service_settings::get(c, &s.id)
                                .ok()?
                                .remove(super::supervisor::web_tools::SETTING_TARGET)?;
                            let port = s.port?;
                            (target == svc.id).then(|| format!("http://127.0.0.1:{port}/"))
                        });
                        let (available, reason, install_package_id) = match plan {
                            Ok(_) => (true, None, None),
                            Err((reason, pkg)) => (false, Some(reason), pkg),
                        };
                        out.push(DbToolChoice {
                            service_id: svc.id.clone(),
                            tool,
                            name: tool.name(),
                            web: tool.web(),
                            user: engine.admin_user().unwrap_or_default(),
                            available,
                            reason,
                            install_package_id,
                            url,
                        });
                    }
                }
                Ok(out)
            })
            .map_err(db_fail)
    }

    /// Opens `tool` for the database service `service_id` (journaled as `open_db_tool`).
    /// Starts the server first if it's stopped; web tools are (re)started pointing at it
    /// and opened in the browser.
    pub fn open(&self, tool: DbTool, service_id: &str) -> Result<OpenedTool, Failure> {
        let (svc, engine) = self.target(service_id)?;
        let plan = self
            .db
            .read(|c| self.plan(c, tool, &svc, engine))
            .map_err(db_fail)?
            .map_err(|(reason, _)| invalid(reason))?;

        let journal = Journal::new(&self.db, self.progress.as_ref());
        let target = format!("service:{service_id}");
        let op = journal
            .start(&NewOperation {
                operation_type: OPERATION_TYPE,
                target_type: Some("service_instance"),
                target_id: Some(&target),
            })
            .map_err(|e| {
                let e = IpcError::from(e);
                failure(e.code, e.message)
            })?;
        let _ = journal.running(&op.id);
        let result = self.run(&op.id, tool, &svc, plan);
        match result {
            Ok((url, note)) => {
                let _ = journal.succeed(&op.id);
                Ok(OpenedTool {
                    tool,
                    operation_id: op.id,
                    url,
                    note,
                })
            }
            Err(f) => {
                let _ = journal.fail(&op.id, f.code, &f.message);
                Err(f)
            }
        }
    }

    fn run(
        &self,
        op: &str,
        tool: DbTool,
        svc: &ServiceInstance,
        plan: Plan,
    ) -> Result<(Option<String>, Option<String>), Failure> {
        let journal = Journal::new(&self.db, self.progress.as_ref());
        if !svc.observed_state.is_live() {
            let _ = journal.progress(op, &format!("Starting {}", svc.instance_name), None, None);
            self.start_and_wait(svc)?;
        }
        match plan {
            Plan::Desktop { exe, args } => {
                let _ = journal.progress(op, &format!("Opening {}", tool.name()), None, None);
                self.opener.launch(&exe, &args).map_err(|e| {
                    failure(
                        ErrorCode::Internal,
                        format!("Could not open {}: {e}", tool.name()),
                    )
                })?;
                Ok((None, None))
            }
            Plan::Web {
                tool_installation_id,
                php_installation_id,
                php_version,
                note,
            } => {
                let _ = journal.progress(
                    op,
                    &format!("Starting {} with PHP {php_version}", tool.name()),
                    None,
                    None,
                );
                let adapter = tool.adapter().expect("web tools have an adapter");
                let tool_svc = self.supervisor.open_web_tool(
                    &WebToolRequest {
                        tool: adapter,
                        tool_installation_id: &tool_installation_id,
                        php_installation_id: &php_installation_id,
                        target_service_id: &svc.id,
                    },
                    op,
                )?;
                let port = tool_svc
                    .port
                    .ok_or_else(|| failure(ErrorCode::Internal, "The tool has no port."))?;
                let url = format!("http://127.0.0.1:{port}/");
                self.opener.open_url(&url).map_err(|e| {
                    failure(
                        ErrorCode::Internal,
                        format!(
                            "{} is running at {url}, but the browser didn't open: {e}",
                            tool.name()
                        ),
                    )
                })?;
                Ok((Some(url), note))
            }
        }
    }

    /// Starts the database server through the supervisor (its own `start_service`
    /// operation) and waits until it runs.
    fn start_and_wait(&self, svc: &ServiceInstance) -> Result<(), Failure> {
        let (start_op, handle) = self
            .supervisor
            .start(&svc.id)
            .map_err(|e| failure(e.code, e.message))?;
        let _ = tauri::async_runtime::block_on(handle);
        let running = self
            .db
            .read(|c| services::get(c, &svc.id))
            .is_ok_and(|s| s.observed_state.is_live());
        if running {
            return Ok(());
        }
        let why = self
            .db
            .read(|c| crate::persistence::operations::get(c, &start_op))
            .ok()
            .and_then(|o| o.safe_error_message)
            .unwrap_or_else(|| "it didn't report running".into());
        Err(failure(
            ErrorCode::ProcessExited,
            format!("Couldn't start {}: {why}", svc.instance_name),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn php(id: &str, version: &str, default: bool) -> Installation {
        Installation {
            id: id.into(),
            package_version_id: format!("php@{version}@x64"),
            package_id: "php".into(),
            install_path: format!(r"C:\Devluma\packages\php\{version}-x64"),
            status: InstallStatus::Installed,
            verified_at: None,
            integrity_result: "ok".into(),
            installed_at: None,
            is_global_default: default,
            metadata: serde_json::Value::Null,
        }
    }

    #[test]
    fn web_tools_get_the_newest_supported_php() {
        let phps = [
            php("85", "8.5.12-1", true),
            php("83", "8.3.36-1", false),
            php("82", "8.2.35-1", false),
        ];
        // phpMyAdmin 5.2 supports up to 8.3: the default 8.5 is skipped.
        let (p, note) = choose_php(DbTool::Phpmyadmin, &phps).unwrap();
        assert_eq!((p.id.as_str(), note), ("83", None));
        // Adminer has no upper limit: the default wins.
        assert_eq!(choose_php(DbTool::Adminer, &phps).unwrap().0.id, "85");
        // A supported default comes first even when a newer supported one exists.
        let phps = [php("82", "8.2.35-1", true), php("83", "8.3.36-1", false)];
        assert_eq!(choose_php(DbTool::Phpmyadmin, &phps).unwrap().0.id, "82");
    }

    #[test]
    fn unsupported_php_is_used_with_a_note_and_too_old_php_is_refused() {
        let phps = [php("85", "8.5.12-1", false), php("84", "8.4.27-1", true)];
        let (p, note) = choose_php(DbTool::Phpmyadmin, &phps).unwrap();
        assert_eq!(p.id, "85");
        let note = note.unwrap();
        assert!(
            note.contains("PHP 7.2 to 8.3") && note.contains("8.5.12-1"),
            "{note}"
        );

        let old = [php("71", "7.1.33", true)];
        let err = choose_php(DbTool::Phpmyadmin, &old).unwrap_err();
        assert!(err.contains("PHP 7.2 or newer"), "{err}");
        assert!(choose_php(DbTool::Adminer, &[php("73", "7.3.33", true)]).is_err());
        assert!(choose_php(DbTool::Adminer, &[]).is_err());
        let mut broken = php("83", "8.3.36-1", true);
        broken.status = InstallStatus::Broken;
        assert!(choose_php(DbTool::Phpmyadmin, &[broken]).is_err());
    }

    #[test]
    fn heidisql_connects_without_a_password() {
        assert_eq!(
            heidisql_args(DbEngine::Mariadb, 3306).unwrap(),
            [
                "--nettype=0",
                "--host=127.0.0.1",
                "--port=3306",
                "--user=root"
            ]
        );
        assert_eq!(
            heidisql_args(DbEngine::Postgresql, 5432).unwrap(),
            [
                "--nettype=8",
                "--host=127.0.0.1",
                "--port=5432",
                "--user=postgres"
            ]
        );
        assert!(heidisql_args(DbEngine::Mongodb, 27017).is_none());
        for a in heidisql_args(DbEngine::Mariadb, 3306).unwrap() {
            assert!(!a.starts_with("--password") && !a.starts_with("-p"));
        }
        assert_eq!(
            pgadmin_exe(Path::new(r"C:\Devluma\packages\postgresql\18.6-x64")),
            Path::new(r"C:\Devluma\packages\postgresql\18.6-x64\pgAdmin 4\runtime\pgAdmin4.exe")
        );
    }

    #[test]
    fn tools_list_only_engines_they_support() {
        assert_eq!(
            DbTool::Phpmyadmin.engines(),
            &[DbEngine::Mariadb, DbEngine::Mysql]
        );
        assert_eq!(DbTool::Pgadmin.engines(), &[DbEngine::Postgresql]);
        assert!(DbTool::Adminer.web() && DbTool::Phpmyadmin.web());
        assert!(!DbTool::Heidisql.web() && !DbTool::Pgadmin.web());
        for t in DbTool::ALL {
            assert!(!t.engines().contains(&DbEngine::Mongodb), "{t:?}");
        }
    }

    /// Records what would have been opened, so live tests don't open windows.
    #[derive(Default)]
    pub(crate) struct RecordingOpener {
        pub urls: std::sync::Mutex<Vec<String>>,
        pub launched: std::sync::Mutex<Vec<(PathBuf, Vec<String>)>>,
    }

    impl Opener for RecordingOpener {
        fn open_url(&self, url: &str) -> std::io::Result<()> {
            self.urls.lock().unwrap().push(url.to_owned());
            Ok(())
        }

        fn launch(&self, exe: &Path, args: &[String]) -> std::io::Result<()> {
            self.launched
                .lock()
                .unwrap()
                .push((exe.to_path_buf(), args.to_vec()));
            Ok(())
        }
    }

    /// A response from a raw HTTP/1.0 request (no cookie jar or redirects: the test decides).
    struct Reply {
        status: u16,
        cookies: Vec<String>,
        location: Option<String>,
        body: String,
    }

    fn http(port: u16, method: &str, path: &str, headers: &[(&str, &str)]) -> Reply {
        use std::io::{Read, Write};
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(std::time::Duration::from_secs(30)))
            .unwrap();
        let mut req = format!("{method} {path} HTTP/1.0\r\n");
        if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")) {
            req.push_str(&format!("Host: 127.0.0.1:{port}\r\n"));
        }
        for (k, v) in headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        if method == "POST" {
            req.push_str(
                "Content-Type: application/x-www-form-urlencoded\r\nContent-Length: 0\r\n",
            );
        }
        req.push_str("\r\n");
        s.write_all(req.as_bytes()).unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).unwrap();
        let text = String::from_utf8_lossy(&raw).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let mut lines = head.lines();
        let status = lines
            .next()
            .and_then(|l| l.split(' ').nth(1))
            .and_then(|c| c.parse().ok())
            .unwrap_or(0);
        let (mut cookies, mut location) = (Vec::new(), None);
        for l in lines {
            let Some((k, v)) = l.split_once(':') else {
                continue;
            };
            if k.eq_ignore_ascii_case("set-cookie") {
                cookies.push(v.trim().split(';').next().unwrap_or_default().to_owned());
            } else if k.eq_ignore_ascii_case("location") {
                location = Some(v.trim().to_owned());
            }
        }
        Reply {
            status,
            cookies,
            location,
            body: body.to_owned(),
        }
    }

    /// `cargo test live_db_tools -- --ignored` (use `DEVLUMA_LIVE_CACHE`): PHP 8.3 and 8.5,
    /// MariaDB, phpMyAdmin, Adminer and HeidiSQL from the catalog. The tools open a stopped
    /// server (it's started), sign in by themselves, and refuse foreign hosts, origins and
    /// every path they don't need.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "uses the network and real services"]
    async fn live_db_tools() {
        live_tools_on(DbEngine::Mariadb, "mariadb", "11.8.9").await;
    }

    /// The same with MySQL, whose sign-in method (caching_sha2_password) differs.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "uses the network and real services"]
    async fn live_db_tools_mysql() {
        live_tools_on(DbEngine::Mysql, "mysql", "9.7.4.1").await;
    }

    async fn live_tools_on(engine: DbEngine, package: &str, version: &str) {
        use crate::persistence::service_settings;
        use crate::services::journal::test_support::RecordingSink;
        use crate::services::supervisor::tests::{LiveEnv, free_port};
        use crate::services::supervisor::web_tools::SETTING_PHP;

        let env = LiveEnv::install(&[
            ("php", "8.3.38"),
            ("php", "8.5.14"),
            (package, version),
            ("phpmyadmin", "5.2.3"),
            ("adminer", "6.3.1"),
            ("heidisql", "12.22"),
        ])
        .await;
        // The default PHP (8.5) is newer than phpMyAdmin 5.2 supports: 8.3 must be chosen.
        let all = env.db.read(installations::list).unwrap();
        let by_version = |v: &str| {
            all.iter()
                .find(|i| i.package_version_id.starts_with(&format!("php@{v}@")))
                .unwrap()
                .id
                .clone()
        };
        let (php83, php85) = (by_version("8.3.38"), by_version("8.5.14"));
        env.db
            .write(|c| installations::set_global_default(c, &php85))
            .unwrap();
        let db_port = free_port();
        let maria = env.create(package, "db", db_port, None).await;

        let opener = Arc::new(RecordingOpener::default());
        let tools = DbToolService::with_opener(
            Arc::clone(&env.db),
            Arc::clone(&env.sup),
            Arc::new(RecordingSink::default()),
            Arc::clone(&opener) as Arc<dyn Opener>,
        );
        let choices = tools.list().unwrap();
        let names: Vec<_> = choices
            .iter()
            .filter(|c| c.service_id == maria && c.available)
            .map(|c| c.tool)
            .collect();
        assert_eq!(
            names,
            [DbTool::Phpmyadmin, DbTool::Adminer, DbTool::Heidisql]
        );

        let open = |tool| {
            let (t, id) = (Arc::clone(&tools), maria.clone());
            tokio::task::spawn_blocking(move || t.open(tool, &id))
        };

        // phpMyAdmin: the stopped server is started, the tool signs in by itself.
        let pma = open(DbTool::Phpmyadmin).await.unwrap().unwrap();
        assert!(pma.note.is_none(), "{:?}", pma.note);
        let svc = env.db.read(|c| services::get(c, &maria)).unwrap();
        assert!(svc.observed_state.is_live(), "MariaDB was started");
        let url = pma.url.clone().unwrap();
        assert_eq!(
            opener.urls.lock().unwrap().as_slice(),
            std::slice::from_ref(&url)
        );
        let port: u16 = url
            .trim_start_matches("http://127.0.0.1:")
            .trim_end_matches('/')
            .parse()
            .unwrap();
        let pma_svc = env
            .db
            .read(services::list)
            .unwrap()
            .into_iter()
            .find(|s| s.service_type == "db_tool" && s.lifecycle_adapter == "phpmyadmin")
            .unwrap();
        let settings = env
            .db
            .read(|c| service_settings::get(c, &pma_svc.id))
            .unwrap();
        assert_eq!(settings.get(SETTING_PHP), Some(&php83));

        let home = http(port, "GET", "/", &[]);
        assert_eq!(home.status, 200, "{}", home.body);
        // Signed in: the server panel names the chosen server ("db (MariaDB):<port>").
        assert!(
            home.body
                .contains(&format!("db ({}):{db_port}", engine.display_name()))
                && home.body.contains("127.0.0.1 via TCP/IP"),
            "not signed in to the chosen server"
        );
        assert!(
            !home
                .body
                .contains("configuration storage is not completely configured")
        );
        let cookie = home.cookies.join("; ");
        let dbs = http(
            port,
            "GET",
            "/index.php?route=/server/databases",
            &[("Cookie", &cookie)],
        );
        assert!(
            dbs.body.contains(r#"data-filter-row="MYSQL""#),
            "{}",
            dbs.body
        );
        assert_eq!(
            http(port, "GET", "/js/messages.php?l=en", &[("Cookie", &cookie)]).status,
            200
        );
        assert_eq!(http(port, "GET", "/", &[("Host", "evil.test")]).status, 403);
        assert_eq!(
            http(
                port,
                "GET",
                "/",
                &[("Host", &format!("localhost.evil.test:{port}"))]
            )
            .status,
            403
        );
        assert_eq!(
            http(
                port,
                "POST",
                "/index.php",
                &[("Origin", "http://evil.test")]
            )
            .status,
            403
        );
        assert_eq!(
            http(port, "GET", "/", &[("Sec-Fetch-Site", "cross-site")]).status,
            403
        );
        for path in [
            "/setup/",
            "/SETUP/index.php",
            "/config.inc.php",
            "/libraries/vendor_config.php",
            "/vendor/autoload.php",
            "/show_config_errors.php",
            "/js/../index.php",
            "/index.php/x",
        ] {
            assert_eq!(http(port, "GET", path, &[]).status, 404, "{path}");
        }
        assert_eq!(
            http(port, "GET", "/themes/pmahomme/css/theme.css", &[]).status,
            200
        );

        // Opening it again with nothing changed keeps the same running service.
        let again = open(DbTool::Phpmyadmin).await.unwrap().unwrap();
        assert_eq!(again.url, pma.url);

        // Adminer: signs in on the first visit and stays on the pinned server.
        let adm = open(DbTool::Adminer).await.unwrap().unwrap();
        let aport: u16 = adm
            .url
            .unwrap()
            .trim_start_matches("http://127.0.0.1:")
            .trim_end_matches('/')
            .parse()
            .unwrap();
        let first = http(aport, "GET", "/", &[]);
        let location = first.location.clone().unwrap_or_default();
        assert!(
            location.contains(&format!("server=127.0.0.1:{db_port}"))
                && location.contains("username=root"),
            "{} {location}\n{}",
            first.status,
            first.body
        );
        let cookie = first.cookies.join("; ");
        // Adminer redirects to a relative "?server=…&username=root".
        let path = location.trim_start_matches(&format!("http://127.0.0.1:{aport}"));
        let path = if path.starts_with('/') {
            path.to_owned()
        } else {
            format!("/{path}")
        };
        let signed_in = http(aport, "GET", &path, &[("Cookie", &cookie)]);
        assert!(
            signed_in
                .body
                .contains(&format!("Select database - 127.0.0.1:{db_port}")),
            "{}",
            signed_in.body
        );
        assert!(signed_in.body.contains("information_schema"));
        assert_eq!(http(aport, "GET", "/adminer.php", &[]).status, 404);
        assert_eq!(
            http(aport, "GET", "/", &[("Host", "evil.test")]).status,
            403
        );

        // HeidiSQL: launched (recorded here) with the connection, never a password.
        let heidi = open(DbTool::Heidisql).await.unwrap().unwrap();
        assert!(heidi.url.is_none());
        let launched = opener.launched.lock().unwrap().clone();
        let (exe, args) = launched.last().unwrap();
        assert!(exe.ends_with("heidisql.exe") && exe.is_file(), "{exe:?}");
        assert_eq!(args, &heidisql_args(engine, db_port).unwrap());

        let listed = tools.list().unwrap();
        let url_of = |t| {
            listed
                .iter()
                .find(|c| c.tool == t && c.service_id == maria)
                .and_then(|c| c.url.clone())
        };
        assert_eq!(url_of(DbTool::Phpmyadmin), pma.url);
        assert!(url_of(DbTool::Heidisql).is_none());

        for s in env.db.read(services::list).unwrap() {
            if s.observed_state.is_live() {
                env.stop_cleanly(&s.id, s.service_type == "database").await;
            }
        }
    }

    /// `cargo test live_db_tools_postgresql -- --ignored` (~400 MB; use `DEVLUMA_LIVE_CACHE`):
    /// Adminer signs in to PostgreSQL through the pgsql driver, pgAdmin is found in the
    /// server's own package, and HeidiSQL says it isn't installed.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "uses the network and real services"]
    async fn live_db_tools_postgresql() {
        use crate::services::journal::test_support::RecordingSink;
        use crate::services::supervisor::tests::{LiveEnv, free_port};

        let env = LiveEnv::install(&[
            ("php", "8.3.38"),
            ("postgresql", "18.6"),
            ("adminer", "6.3.1"),
        ])
        .await;
        let db_port = free_port();
        let pg = env.create("postgresql", "pg", db_port, None).await;
        let opener = Arc::new(RecordingOpener::default());
        let tools = DbToolService::with_opener(
            Arc::clone(&env.db),
            Arc::clone(&env.sup),
            Arc::new(RecordingSink::default()),
            Arc::clone(&opener) as Arc<dyn Opener>,
        );
        let choices: Vec<_> = tools
            .list()
            .unwrap()
            .into_iter()
            .filter(|c| c.service_id == pg)
            .collect();
        let by_tool = |t| choices.iter().find(|c| c.tool == t).unwrap();
        assert!(by_tool(DbTool::Adminer).available && by_tool(DbTool::Pgadmin).available);
        assert!(choices.iter().all(|c| c.tool != DbTool::Phpmyadmin));
        let heidi = by_tool(DbTool::Heidisql);
        assert!(!heidi.available && heidi.install_package_id.as_deref() == Some("heidisql"));

        let open = |tool| {
            let (t, id) = (Arc::clone(&tools), pg.clone());
            tokio::task::spawn_blocking(move || t.open(tool, &id))
        };
        let adm = open(DbTool::Adminer).await.unwrap().unwrap();
        let aport: u16 = adm
            .url
            .unwrap()
            .trim_start_matches("http://127.0.0.1:")
            .trim_end_matches('/')
            .parse()
            .unwrap();
        let first = http(aport, "GET", "/", &[]);
        let location = first.location.clone().unwrap_or_default();
        assert!(
            location.contains("pgsql=") && location.contains("username=postgres"),
            "{} {location}\n{}",
            first.status,
            first.body
        );
        let path = format!("/{}", location.trim_start_matches('/'));
        let signed_in = http(
            aport,
            "GET",
            &path,
            &[("Cookie", &first.cookies.join("; "))],
        );
        assert!(
            signed_in
                .body
                .contains(&format!("Select database - 127.0.0.1:{db_port}")),
            "{}",
            signed_in.body
        );
        assert!(signed_in.body.contains("postgres"));

        let pga = open(DbTool::Pgadmin).await.unwrap().unwrap();
        assert!(pga.url.is_none());
        let launched = opener.launched.lock().unwrap().clone();
        let (exe, args) = launched.last().unwrap();
        assert!(
            exe.ends_with(r"pgAdmin 4\runtime\pgAdmin4.exe") && exe.is_file(),
            "{exe:?}"
        );
        assert!(args.is_empty());

        for s in env.db.read(services::list).unwrap() {
            if s.observed_state.is_live() {
                env.stop_cleanly(&s.id, s.service_type == "database").await;
            }
        }
    }
}
