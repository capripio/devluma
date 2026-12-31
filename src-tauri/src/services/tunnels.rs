//! Sharing a site through a tunnel: Cloudflare quick tunnels (ADR 0030) or ngrok (ADR 0011).
//! `cloudflared` is a catalog tool and needs no account.
//!
//! Devluma never downloads ngrok. The user installs `ngrok.exe`; Devluma finds or is pointed at it, keeps the authtoken in Windows Credential
//! Manager, and runs one tunnel per site on request.
//!
//! - The token reaches ngrok only through `NGROK_AUTHTOKEN` in a cleared environment —
//!   never on the command line, in Devluma's database or in its logs.
//! - Devluma passes its own `--config`, so the user's own ngrok.yml (and any token in it)
//!   isn't used.
//! - Every share ends after `SHARE_LIMIT`.
//! - Each tunnel runs in a kill-on-close job: it ends when Devluma exits or crashes, so a
//!   site is never left public without Devluma showing it.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::journal::{Journal, ProgressSink};
use super::supervisor::behavior::{Failure, failure};
use crate::error::ErrorCode;
use crate::persistence::installations::{self, InstallStatus};
use crate::persistence::operations::NewOperation;
use crate::persistence::{Database, projects, settings, sites};
use crate::platform::{credential, job};
use crate::state::DataPaths;

/// Where older builds kept the token (Windows Credential Manager); moved into the folder on
/// first use (ADR 0014).
pub const TOKEN_TARGET: &str = "Devluma/ngrok/authtoken";
/// The token's file inside Devluma's folder, encrypted with DPAPI for the current Windows
/// account and readable only by it (ACL). Travels with a moved folder; another account or PC
/// can't decrypt it.
pub const TOKEN_FILE: &str = r"secrets\ngrok-authtoken.dpapi";
const PATH_SETTING: &str = "ngrok.path";
const START_TIMEOUT: Duration = Duration::from_secs(30);
/// A forgotten share must not stay public for days.
const SHARE_LIMIT: Duration = Duration::from_secs(8 * 60 * 60);
pub const CLOUDFLARED: &str = "cloudflared";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    Cloudflare,
    Ngrok,
}

impl Provider {
    fn program(self) -> &'static str {
        match self {
            Self::Cloudflare => "cloudflared",
            Self::Ngrok => "ngrok",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareOptions {
    pub provider: Provider,
    /// Only these visitors: e-mail addresses or `*@domain` (Cloudflare only). Empty: anyone
    /// with the address.
    #[serde(default)]
    pub allowed: Vec<String>,
    /// PHP error details for visitors (Laravel and Symfony).
    #[serde(default)]
    pub show_errors: bool,
}

/// What the share dialog needs to know about a site.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareInfo {
    /// The installed cloudflared version, if any.
    pub cloudflared: Option<String>,
    /// ngrok.exe was chosen and a token saved.
    pub ngrok_ready: bool,
    /// Things about this project that visitors will notice.
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NgrokStatus {
    /// The ngrok.exe Devluma uses, if one was chosen.
    pub path: Option<String>,
    pub version: Option<String>,
    /// Why the chosen ngrok.exe can't be used right now.
    pub problem: Option<String>,
    pub token_saved: bool,
    /// ngrok.exe files found in common places (PATH, winget, Scoop, Chocolatey, Laragon).
    pub detected: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TunnelView {
    pub site_id: String,
    pub domain: String,
    pub provider: Provider,
    pub allowed: Vec<String>,
    pub show_errors: bool,
    /// When Devluma stops the share by itself.
    pub ends_at: String,
    pub public_url: Option<String>,
    pub running: bool,
    pub started_at: String,
    /// The last thing the tunnel program reported if the tunnel stopped by itself.
    pub last_error: Option<String>,
}

struct Tunnel {
    job: Arc<job::Job>,
    domain: String,
    options: ShareOptions,
    ends_at: String,
    /// It reached `SHARE_LIMIT`.
    expired: Arc<AtomicBool>,
    started_at: String,
    url: Arc<Mutex<Option<String>>>,
    /// Recent log lines (redacted), newest last.
    tail: Arc<Mutex<VecDeque<String>>>,
}

/// How ngrok is invoked. Tests replace it with a fake process.
#[derive(Clone, Default)]
pub struct Launcher {
    /// Arguments placed before ngrok's own (tests: the test harness filter).
    pub prefix: Vec<String>,
    /// Extra environment (tests only).
    pub env: Vec<(String, String)>,
    /// Tests: pass ngrok's arguments in `DEVLUMA_FAKE_NGROK_ARGS` instead of the command
    /// line (the test harness would reject ngrok's flags).
    pub args_via_env: bool,
    /// Tests: used instead of the installed cloudflared.
    pub cloudflared: Option<PathBuf>,
    /// Tests: used instead of `SHARE_LIMIT`.
    pub limit: Option<Duration>,
}

pub struct TunnelService {
    db: Arc<Database>,
    paths: DataPaths,
    progress: Arc<dyn ProgressSink>,
    token_target: String,
    launcher: Launcher,
    live: Mutex<HashMap<String, Tunnel>>,
}

fn fail(code: ErrorCode, msg: impl Into<String>) -> Failure {
    failure(code, msg)
}

fn db_fail(e: crate::persistence::DbError) -> Failure {
    let i = crate::error::IpcError::from(e);
    failure(i.code, i.message)
}

/// `ngrok version` → "ngrok version 3.35.0".
pub fn parse_version(output: &str) -> Option<String> {
    let re = regex::Regex::new(r"(?m)^ngrok version (\d+\.\d+\.\d+)").ok()?;
    re.captures(output).map(|c| c[1].to_owned())
}

/// ngrok authtokens are long strings of letters, digits and `_`.
fn check_token(token: &str) -> Result<(), Failure> {
    let ok = (20..=200).contains(&token.len())
        && token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if ok {
        Ok(())
    } else {
        Err(fail(
            ErrorCode::ValidationError,
            "That doesn't look like an ngrok authtoken. Copy it from your ngrok dashboard (Your Authtoken).",
        ))
    }
}

/// The public URL from one line of ngrok's JSON log, if the line announces a tunnel.
fn url_from_log(line: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    let url = v.get("url")?.as_str()?;
    url.starts_with("https://").then(|| url.to_owned())
}

/// The address from cloudflared's announcement, a line of its own in a box:
/// `|  https://quiet-river-lamp.trycloudflare.com   |`. Other lines can name Cloudflare's own
/// addresses (`https://api.trycloudflare.com/tunnel` in errors), so the line must be nothing else.
fn cloudflare_url(line: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    let text = v.get("message")?.as_str()?.trim_matches(['|', ' ']);
    let host = text
        .strip_prefix("https://")?
        .strip_suffix(".trycloudflare.com")?;
    let ok = !host.is_empty()
        && !matches!(host, "api" | "login" | "www")
        && host.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    ok.then(|| text.to_owned())
}

/// E-mail addresses or `*@domain`, trimmed and lowercased, without repeats.
fn check_allowed(provider: Provider, allowed: &[String]) -> Result<Vec<String>, Failure> {
    let mut out: Vec<String> = Vec::new();
    for entry in allowed {
        let e = entry.trim().to_ascii_lowercase();
        if e.is_empty() || out.contains(&e) {
            continue;
        }
        let valid = e.len() <= 254
            && e.split_once('@').is_some_and(|(user, domain)| {
                let user_ok = user == "*"
                    || (!user.is_empty()
                        && user
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || "._%+-'".contains(c)));
                user_ok
                    && domain.contains('.')
                    && domain.split('.').all(|l| {
                        !l.is_empty() && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                    })
            });
        if !valid {
            return Err(fail(
                ErrorCode::ValidationError,
                format!("\"{e}\" isn't an e-mail address or *@domain."),
            ));
        }
        out.push(e);
    }
    if !out.is_empty() && provider != Provider::Cloudflare {
        return Err(fail(
            ErrorCode::ValidationError,
            "Only sharing through Cloudflare can be limited to certain people.",
        ));
    }
    if out.len() > 50 {
        return Err(fail(
            ErrorCode::ValidationError,
            "List at most 50 people. Use *@domain for a whole company.",
        ));
    }
    Ok(out)
}

/// What visitors of this site will run into, from the project's files (read only).
pub fn share_notes(root: &Path, site: &sites::Site) -> Vec<String> {
    if site.proxy_port.is_some() {
        return vec![
            "Visitors reach the app itself. If it's a development server, they also see its error pages, which can include your source code.".into(),
        ];
    }
    let mut notes = Vec::new();
    if site.php_installation_id.is_some() || root.join("artisan").is_file() {
        if root.join(r"bootstrap\cache\config.php").is_file() {
            notes.push("Laravel's config is cached, so Devluma can't turn debug mode off for visitors: they get the app's own setting. Run php artisan config:clear first.".into());
        }
        let vite = ["js", "ts", "mjs", "mts"]
            .iter()
            .any(|e| root.join(format!("vite.config.{e}")).is_file());
        if root.join(r"public\hot").is_file() {
            notes.push("npm run dev is running. Its files aren't shared, so visitors get the pages without styles and scripts. Stop it and run npm run build first.".into());
        } else if vite && root.join("artisan").is_file() && !root.join(r"public\build").is_dir() {
            notes.push(
                "There's no build of the styles and scripts yet. Run npm run build first.".into(),
            );
        }
    }
    notes
}

/// The most useful error in the recent log lines.
fn error_from_log(provider: Provider, lines: &VecDeque<String>) -> Option<String> {
    if provider == Provider::Cloudflare {
        return lines.iter().rev().find_map(|l| {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(l) else {
                // It ends with a plain line when it gives up.
                return l.starts_with("failed to ").then(|| l.trim().to_owned());
            };
            let text = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or_default();
            // It complains about any config file without a tunnel in it.
            (matches!(text("level"), "error" | "fatal")
                && !text("message").starts_with("Configuration file"))
            .then(|| {
                [text("message"), text("error")]
                    .into_iter()
                    .filter(|t| !t.is_empty())
                    .collect::<Vec<_>>()
                    .join(": ")
            })
        });
    }
    lines.iter().rev().find_map(|l| {
        let v: serde_json::Value = serde_json::from_str(l).ok()?;
        v.get("err")
            .and_then(|e| e.as_str())
            .filter(|e| !e.is_empty() && *e != "<nil>")
            .map(str::to_owned)
    })
}

impl TunnelService {
    pub fn new(db: Arc<Database>, paths: DataPaths, progress: Arc<dyn ProgressSink>) -> Arc<Self> {
        Arc::new(Self::with(
            db,
            paths,
            progress,
            TOKEN_TARGET.to_owned(),
            Launcher::default(),
        ))
    }

    pub fn with(
        db: Arc<Database>,
        paths: DataPaths,
        progress: Arc<dyn ProgressSink>,
        token_target: String,
        launcher: Launcher,
    ) -> Self {
        Self {
            db,
            paths,
            progress,
            token_target,
            launcher,
            live: Mutex::new(HashMap::new()),
        }
    }

    fn command(&self, exe: &Path, args: &[String]) -> Command {
        let mut cmd = Command::new(exe);
        cmd.args(&self.launcher.prefix);
        if !self.launcher.args_via_env {
            cmd.args(args);
        }
        cmd.env_clear();
        for key in [
            "SystemRoot",
            "SystemDrive",
            "WINDIR",
            "TEMP",
            "TMP",
            "USERPROFILE",
            "LOCALAPPDATA",
            "APPDATA",
        ] {
            if let Some(v) = std::env::var_os(key) {
                cmd.env(key, v);
            }
        }
        if let Some(root) = std::env::var_os("SystemRoot") {
            cmd.env("PATH", PathBuf::from(root).join("System32"));
        }
        for (k, v) in &self.launcher.env {
            cmd.env(k, v);
        }
        if self.launcher.args_via_env {
            cmd.env("DEVLUMA_FAKE_NGROK_ARGS", args.join("\u{1f}"));
        }
        cmd
    }

    /// Runs `ngrok version` (10 s limit) and checks it's ngrok 3.
    fn probe(&self, exe: &Path) -> Result<String, String> {
        let mut cmd = self.command(exe, &["version".to_owned()]);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        crate::platform::process::hide_window(&mut cmd);
        let mut child = cmd.spawn().map_err(|e| format!("Could not run it: {e}"))?;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50))
                }
                _ => {
                    let _ = child.kill();
                    return Err("It didn't answer `ngrok version` in time.".into());
                }
            }
        }
        let out = child.wait_with_output().map_err(|e| e.to_string())?;
        let text = String::from_utf8_lossy(&out.stdout);
        match parse_version(&text) {
            Some(v) if v.starts_with("3.") => Ok(v),
            Some(v) => Err(format!("ngrok {v} is too old; Devluma needs ngrok 3.")),
            None => Err("It doesn't report an ngrok version.".into()),
        }
    }

    fn saved_path(&self) -> Result<Option<PathBuf>, Failure> {
        Ok(self
            .db
            .read(|c| settings::get::<String>(c, PATH_SETTING))
            .map_err(db_fail)?
            .map(PathBuf::from))
    }

    /// ngrok.exe files in common install locations, for the user to pick from.
    pub fn detect() -> Vec<String> {
        let mut candidates: Vec<PathBuf> = std::env::var_os("PATH")
            .map(|p| {
                std::env::split_paths(&p)
                    .map(|d| d.join("ngrok.exe"))
                    .collect()
            })
            .unwrap_or_default();
        let env = |k: &str| std::env::var_os(k).map(PathBuf::from);
        if let Some(l) = env("LOCALAPPDATA") {
            candidates.push(l.join(r"Microsoft\WinGet\Links\ngrok.exe"));
            candidates.push(l.join(r"Microsoft\WindowsApps\ngrok.exe"));
        }
        if let Some(u) = env("USERPROFILE") {
            candidates.push(u.join(r"scoop\shims\ngrok.exe"));
        }
        if let Some(p) = env("ProgramData") {
            candidates.push(p.join(r"chocolatey\bin\ngrok.exe"));
        }
        for drive in ["C:", "D:"] {
            candidates.push(PathBuf::from(format!(
                r"{drive}\laragon\bin\ngrok\ngrok.exe"
            )));
        }
        let mut found: Vec<String> = Vec::new();
        for c in candidates {
            let s = c.display().to_string();
            if c.is_file() && !found.iter().any(|f| f.eq_ignore_ascii_case(&s)) {
                found.push(s);
            }
        }
        found
    }

    pub fn status(&self) -> Result<NgrokStatus, Failure> {
        let path = self.saved_path()?;
        let (version, problem) = match &path {
            None => (None, None),
            Some(p) if !p.is_file() => (None, Some(format!("{} no longer exists.", p.display()))),
            Some(p) => match self.probe(p) {
                Ok(v) => (Some(v), None),
                Err(e) => (None, Some(e)),
            },
        };
        Ok(NgrokStatus {
            path: path.map(|p| p.display().to_string()),
            version,
            problem,
            token_saved: self.read_token().is_some(),
            detected: Self::detect(),
        })
    }

    /// Uses `path` as ngrok.exe after checking it is one (by name and `ngrok version`).
    pub fn set_path(&self, path: &str) -> Result<NgrokStatus, Failure> {
        let p = PathBuf::from(path.trim());
        let named_ngrok = p
            .file_name()
            .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case("ngrok.exe"));
        if !p.is_absolute() || !named_ngrok || !p.is_file() {
            return Err(fail(
                ErrorCode::ValidationError,
                "Choose the full path of an existing ngrok.exe.",
            ));
        }
        self.probe(&p).map_err(|e| {
            fail(
                ErrorCode::ValidationError,
                format!("{} can't be used: {e}", p.display()),
            )
        })?;
        let s = p.display().to_string();
        self.db
            .write(|c| settings::set(c, PATH_SETTING, &s))
            .map_err(db_fail)?;
        self.status()
    }

    fn token_file(&self) -> PathBuf {
        self.paths.root.join(TOKEN_FILE)
    }

    /// Encrypts with DPAPI and writes the token file; the file is restricted to the current
    /// user before any secret bytes are written.
    fn write_token(&self, token: &str) -> Result<(), Failure> {
        let io = |e: std::io::Error| {
            fail(
                ErrorCode::Internal,
                format!("Could not store the token: {e}"),
            )
        };
        let sealed = crate::platform::dpapi::protect(token.as_bytes()).map_err(io)?;
        let file = self.token_file();
        std::fs::create_dir_all(file.parent().unwrap_or(&self.paths.root)).map_err(io)?;
        let tmp = file.with_extension("tmp");
        std::fs::write(&tmp, b"").map_err(io)?;
        crate::platform::acl::restrict_to_current_user(&tmp).map_err(io)?;
        std::fs::write(&tmp, sealed).map_err(io)?;
        std::fs::rename(&tmp, &file).map_err(io)?;
        self.db
            .write(|c| {
                crate::persistence::secrets::upsert(c, "dpapi_file", TOKEN_FILE, "ngrok authtoken")
            })
            .map_err(db_fail)
    }

    /// The saved token, if any. A token left in Credential Manager by an older build is
    /// moved into the folder first. Registered for redaction whenever it's read.
    fn read_token(&self) -> Option<String> {
        if !self.token_file().exists()
            && let Some(old) =
                credential::read(&self.token_target).and_then(|t| String::from_utf8(t).ok())
            && self.write_token(&old).is_ok()
        {
            credential::delete(&self.token_target);
            let target = self.token_target.clone();
            let _ = self
                .db
                .write(|c| crate::persistence::secrets::delete(c, &target));
        }
        let sealed = std::fs::read(self.token_file()).ok()?;
        let token = String::from_utf8(crate::platform::dpapi::unprotect(&sealed).ok()?).ok()?;
        crate::security::redact::register_secret(&token);
        Some(token)
    }

    /// Stores the authtoken in Devluma's folder, encrypted for this Windows account.
    pub fn set_token(&self, token: &str) -> Result<NgrokStatus, Failure> {
        let token = token.trim();
        check_token(token)?;
        crate::security::redact::register_secret(token);
        self.write_token(token)?;
        self.status()
    }

    pub fn remove_token(&self) -> Result<NgrokStatus, Failure> {
        let _ = std::fs::remove_file(self.token_file());
        credential::delete(&self.token_target);
        self.db
            .write(|c| crate::persistence::secrets::delete(c, TOKEN_FILE))
            .map_err(db_fail)?;
        self.status()
    }

    /// The installed cloudflared: its version and exe.
    fn cloudflared(&self) -> Result<Option<(String, PathBuf)>, Failure> {
        if let Some(exe) = &self.launcher.cloudflared {
            return Ok(Some(("test".into(), exe.clone())));
        }
        Ok(self
            .db
            .read(installations::list)
            .map_err(db_fail)?
            .into_iter()
            .filter(|i| i.package_id == CLOUDFLARED && i.status == InstallStatus::Installed)
            .map(|i| {
                let version = i.package_version_id.split('@').nth(1).unwrap_or_default();
                (
                    version.to_owned(),
                    PathBuf::from(&i.install_path).join("cloudflared.exe"),
                )
            })
            .find(|(_, exe)| exe.is_file()))
    }

    pub fn share_info(&self, site_id: &str) -> Result<ShareInfo, Failure> {
        let (site, project) = self
            .db
            .read(|c| {
                let site = sites::get(c, site_id)?;
                let project = projects::get(c, &site.project_id)?;
                Ok((site, project))
            })
            .map_err(db_fail)?;
        Ok(ShareInfo {
            cloudflared: self.cloudflared()?.map(|(version, _)| version),
            ngrok_ready: self.saved_path()?.is_some_and(|p| p.is_file())
                && self.read_token().is_some(),
            notes: share_notes(Path::new(&project.root_path), &site),
        })
    }

    /// Starts a tunnel for a site and waits (up to 30 s) for its public address. `prepare`
    /// gets the site ready within the same operation (`SiteService::prepare_sharing`).
    pub fn start(
        &self,
        site_id: &str,
        options: ShareOptions,
        prepare: impl FnOnce(&str) -> Result<(), Failure>,
    ) -> Result<TunnelView, Failure> {
        let options = ShareOptions {
            allowed: check_allowed(options.provider, &options.allowed)?,
            ..options
        };
        if let Some(v) = self.view(site_id).filter(|v| v.running) {
            return Ok(v);
        }
        let journal = Journal::new(&self.db, self.progress.as_ref());
        let op = journal
            .start(&NewOperation {
                operation_type: "start_tunnel",
                target_type: Some("site"),
                target_id: Some(site_id),
            })
            .map_err(db_fail)?;
        let _ = journal.running(&op.id);
        match self.do_start(site_id, options, || prepare(&op.id)) {
            Ok(v) => {
                let _ = journal.succeed(&op.id);
                Ok(v)
            }
            Err(f) => {
                let _ = journal.fail(&op.id, f.code, &f.message);
                Err(f)
            }
        }
    }

    /// ngrok's exe, arguments and token.
    fn ngrok(&self, site: &sites::Site) -> Result<(PathBuf, Vec<String>, String), Failure> {
        let exe = self.saved_path()?.filter(|p| p.is_file()).ok_or_else(|| {
            fail(
                ErrorCode::ValidationError,
                "Choose your ngrok.exe in Settings first.",
            )
        })?;
        let token = self.read_token().ok_or_else(|| {
            fail(
                ErrorCode::ValidationError,
                "Add your ngrok authtoken in Settings first.",
            )
        })?;
        // An almost empty config: keeps the user's own ngrok.yml (and its token) out of it.
        let config = self.write_config("ngrok.yml", "version: \"2\"\n")?;
        let args = vec![
            "http".to_owned(),
            format!("http://127.0.0.1:{}", site.http_port),
            // Name-based sites: forward with the site's own Host header.
            format!("--host-header={}", site.domain),
            "--log".to_owned(),
            "stdout".to_owned(),
            "--log-format".to_owned(),
            "json".to_owned(),
            "--config".to_owned(),
            config,
        ];
        Ok((exe, args, token))
    }

    /// cloudflared's exe and arguments for a quick tunnel.
    fn quick_tunnel(
        &self,
        site: &sites::Site,
        allowed: &[String],
    ) -> Result<(PathBuf, Vec<String>), Failure> {
        let (_, exe) = self.cloudflared()?.ok_or_else(|| {
            fail(
                ErrorCode::ValidationError,
                "Install cloudflared first (Runtimes → cloudflared).",
            )
        })?;
        // Keeps the user's own config.yml (and any tunnel in it) out of it.
        let config = self.write_config("cloudflared.yml", "no-autoupdate: true\n")?;
        let mut args = vec![
            "tunnel".to_owned(),
            "--config".to_owned(),
            config,
            "--no-autoupdate".to_owned(),
            "--output".to_owned(),
            "json".to_owned(),
            "--metrics".to_owned(),
            "127.0.0.1:0".to_owned(),
        ];
        args.extend(allowed.iter().map(|a| format!("--allowed-mail={a}")));
        args.extend([
            "--url".to_owned(),
            format!("http://127.0.0.1:{}", site.http_port),
            "--http-host-header".to_owned(),
            site.domain.clone(),
        ]);
        Ok((exe, args))
    }

    fn write_config(&self, name: &str, text: &str) -> Result<String, Failure> {
        let dir = self.paths.root.join("tunnels");
        let file = dir.join(name);
        std::fs::create_dir_all(&dir)
            .and_then(|()| std::fs::write(&file, text))
            .map_err(|e| fail(ErrorCode::Internal, e.to_string()))?;
        Ok(file.display().to_string())
    }

    fn do_start(
        &self,
        site_id: &str,
        options: ShareOptions,
        prepare: impl FnOnce() -> Result<(), Failure>,
    ) -> Result<TunnelView, Failure> {
        let site = self.db.read(|c| sites::get(c, site_id)).map_err(db_fail)?;
        let provider = options.provider;
        let program = provider.program();
        let (exe, args, token) = match provider {
            Provider::Ngrok => {
                let (exe, args, token) = self.ngrok(&site)?;
                (exe, args, Some(token))
            }
            Provider::Cloudflare => {
                let (exe, args) = self.quick_tunnel(&site, &options.allowed)?;
                (exe, args, None)
            }
        };
        prepare()?;

        let job = Arc::new(
            job::Job::create(&job::new_job_name(&format!("tunnel-{site_id}")))
                .and_then(|j| j.kill_on_close().map(|()| j))
                .map_err(|e| {
                    fail(
                        ErrorCode::Internal,
                        format!("Could not create a job object: {e}"),
                    )
                })?,
        );
        let mut cmd = self.command(&exe, &args);
        if let Some(token) = &token {
            cmd.env("NGROK_AUTHTOKEN", token);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = job.spawn(&mut cmd).map_err(|e| {
            fail(
                ErrorCode::ProcessExited,
                format!("Could not start {program}: {e}"),
            )
        })?;

        let url = Arc::new(Mutex::new(None::<String>));
        let tail = Arc::new(Mutex::new(VecDeque::<String>::new()));
        // cloudflared announces the address before its connection is up.
        let connected = Arc::new(AtomicBool::new(provider == Provider::Ngrok));
        let pipes: [Box<dyn std::io::Read + Send>; 2] = [
            Box::new(child.stdout.take().expect("piped")),
            Box::new(child.stderr.take().expect("piped")),
        ];
        for pipe in pipes {
            let (url, tail) = (Arc::clone(&url), Arc::clone(&tail));
            let connected = Arc::clone(&connected);
            std::thread::spawn(move || {
                for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                    let found = match provider {
                        Provider::Ngrok => url_from_log(&line),
                        Provider::Cloudflare => cloudflare_url(&line),
                    };
                    if line.contains("Registered tunnel connection") {
                        connected.store(true, Ordering::SeqCst);
                    }
                    if let Some(u) = found {
                        url.lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get_or_insert(u);
                    }
                    let mut t = tail.lock().unwrap_or_else(|e| e.into_inner());
                    t.push_back(crate::security::redact::redact(&line).into_owned());
                    if t.len() > 40 {
                        t.pop_front();
                    }
                }
            });
        }

        let deadline = Instant::now() + START_TIMEOUT;
        loop {
            if connected.load(Ordering::SeqCst)
                && url.lock().unwrap_or_else(|e| e.into_inner()).is_some()
            {
                break;
            }
            let exited = matches!(child.try_wait(), Ok(Some(_)));
            if exited || Instant::now() >= deadline {
                let _ = job.terminate(1);
                std::thread::sleep(Duration::from_millis(100)); // let the readers drain
                let why = error_from_log(provider, &tail.lock().unwrap_or_else(|e| e.into_inner()));
                return Err(fail(
                    ErrorCode::ProcessExited,
                    match (exited, why) {
                        (_, Some(e)) => format!("{program} couldn't start the tunnel: {e}"),
                        (true, None) => {
                            format!("{program} exited before the tunnel was ready.")
                        }
                        (false, None) => {
                            format!("{program} didn't report a public address within 30 seconds.")
                        }
                    },
                ));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        drop(child); // the job owns the process from here
        let limit = self.launcher.limit.unwrap_or(SHARE_LIMIT);
        let ends_at = chrono::Utc::now()
            + chrono::Duration::from_std(limit).unwrap_or_else(|_| chrono::Duration::zero());
        let expired = Arc::new(AtomicBool::new(false));
        // By the clock, so time asleep counts. The thread ends once the share does.
        let (weak, flag) = (Arc::downgrade(&job), Arc::clone(&expired));
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(15).min(limit));
                let Some(job) = weak.upgrade() else { return };
                if job.process_ids().is_ok_and(|p| p.is_empty()) {
                    return;
                }
                if chrono::Utc::now() >= ends_at {
                    flag.store(true, Ordering::SeqCst);
                    let _ = job.terminate(0);
                    return;
                }
            }
        });
        self.live.lock().unwrap_or_else(|e| e.into_inner()).insert(
            site_id.to_owned(),
            Tunnel {
                job,
                domain: site.domain.clone(),
                options,
                ends_at: ends_at.to_rfc3339(),
                expired,
                started_at: chrono::Utc::now().to_rfc3339(),
                url,
                tail,
            },
        );
        Ok(self.view(site_id).expect("just inserted"))
    }

    pub fn stop(&self, site_id: &str) -> Result<(), Failure> {
        let tunnel = self
            .live
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(site_id);
        if let Some(t) = tunnel {
            let _ = t.job.terminate(0);
            if !t.job.wait_empty(Duration::from_secs(5)) {
                return Err(fail(
                    ErrorCode::ProcessExited,
                    format!("{} didn't stop.", t.options.provider.program()),
                ));
            }
        }
        Ok(())
    }

    fn view(&self, site_id: &str) -> Option<TunnelView> {
        let live = self.live.lock().unwrap_or_else(|e| e.into_inner());
        let t = live.get(site_id)?;
        let running = t.job.process_ids().is_ok_and(|p| !p.is_empty());
        Some(TunnelView {
            site_id: site_id.to_owned(),
            domain: t.domain.clone(),
            provider: t.options.provider,
            allowed: t.options.allowed.clone(),
            show_errors: t.options.show_errors,
            ends_at: t.ends_at.clone(),
            public_url: t.url.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            running,
            started_at: t.started_at.clone(),
            last_error: if running {
                None
            } else if t.expired.load(Ordering::SeqCst) {
                Some("It ended after 8 hours. Share the site again for a new address.".to_owned())
            } else {
                error_from_log(
                    t.options.provider,
                    &t.tail.lock().unwrap_or_else(|e| e.into_inner()),
                )
                .or_else(|| Some(format!("{} stopped.", t.options.provider.program())))
            },
        })
    }

    pub fn list(&self) -> Vec<TunnelView> {
        let ids: Vec<String> = self
            .live
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned()
            .collect();
        let mut views: Vec<TunnelView> = ids.iter().filter_map(|id| self.view(id)).collect();
        views.sort_by(|a, b| a.domain.cmp(&b.domain));
        views
    }

    /// Sites that are public right now.
    pub fn running_sites(&self) -> Vec<String> {
        self.list()
            .into_iter()
            .filter(|t| t.running)
            .map(|t| t.site_id)
            .collect()
    }

    /// Stops every tunnel (app exit; jobs would also end them when Devluma's handles close).
    pub fn stop_all(&self) {
        let ids: Vec<String> = self
            .live
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned()
            .collect();
        for id in ids {
            let _ = self.stop(&id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::test_support::db;
    use crate::services::journal::test_support::RecordingSink;

    const FAKE_TOKEN: &str = "2abcDEFghiJKLmnoPQRstu_vwxYZ0123456789";

    /// Stand-in for ngrok.exe: the test binary re-run as this test. Its real arguments come
    /// through `DEVLUMA_FAKE_NGROK_ARGS` (the test harness would reject ngrok's flags).
    #[test]
    #[ignore = "fake ngrok process for tunnel tests"]
    fn fake_ngrok() {
        let Ok(args) = std::env::var("DEVLUMA_FAKE_NGROK_ARGS") else {
            return;
        };
        crate::platform::job::tests::exit_with_parent();
        let args: Vec<&str> = args.split('\u{1f}').collect();
        if args == ["version"] {
            println!("ngrok version 3.35.0");
            return;
        }
        if args[0] == "tunnel" {
            let say = |v: serde_json::Value| println!("{v}");
            say(serde_json::json!({"level": "error", "message": "Configuration file x was empty"}));
            say(
                serde_json::json!({"level": "info", "message": "fake", "args": args,
                "ngrok_env": std::env::var("NGROK_AUTHTOKEN").is_ok()}),
            );
            if args.contains(&"offline.test") {
                println!(
                    "failed to request quick Tunnel: Post \"https://api.trycloudflare.com/tunnel\": no such host"
                );
                std::process::exit(1);
            }
            say(
                serde_json::json!({"level": "info", "message": "|  https://quiet-river-lamp.trycloudflare.com   |"}),
            );
            say(serde_json::json!({"level": "info", "message": "Registered tunnel connection"}));
            std::thread::sleep(Duration::from_secs(120));
            return;
        }
        let token = std::env::var("NGROK_AUTHTOKEN").unwrap_or_default();
        // What the tests check: the token arrives only via the environment.
        println!(
            "{}",
            serde_json::json!({"lvl": "info", "msg": "fake", "args": args, "auth_from_env_ok": token == FAKE_TOKEN})
        );
        if token != FAKE_TOKEN {
            println!(
                "{}",
                serde_json::json!({"lvl": "eror", "msg": "failed to auth", "err": "authentication failed: Your authtoken is invalid."})
            );
            std::process::exit(1);
        }
        println!(
            "{}",
            serde_json::json!({"lvl": "info", "msg": "started tunnel", "name": "command_line", "addr": args[1], "url": "https://fake-devluma.ngrok-free.app"})
        );
        std::thread::sleep(Duration::from_secs(120));
    }

    struct Harness {
        _dir: tempfile::TempDir,
        svc: TunnelService,
        site_id: String,
        fake_exe: PathBuf,
        target: String,
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            self.svc.stop_all();
            credential::delete(&self.target);
        }
    }

    fn ngrok() -> ShareOptions {
        ShareOptions {
            provider: Provider::Ngrok,
            allowed: Vec::new(),
            show_errors: false,
        }
    }

    fn cloudflare(allowed: &[&str]) -> ShareOptions {
        ShareOptions {
            provider: Provider::Cloudflare,
            allowed: allowed.iter().map(|a| (*a).to_owned()).collect(),
            show_errors: false,
        }
    }

    fn harness() -> Harness {
        harness_for("shop.test", None)
    }

    fn harness_for(domain: &str, limit: Option<Duration>) -> Harness {
        let dir = tempfile::tempdir().unwrap();
        let paths = DataPaths::under(&dir.path().join("Devluma"));
        paths.create_all().unwrap();
        let db = Arc::new(db());
        let project = crate::services::projects::create(&db, &paths, "Shop", "shop", &[]).unwrap();
        let site_id =
            crate::persistence::sites::test_support::insert(&db, &project.id, domain, 8080);
        // The service checks the file is named ngrok.exe; a copy of the test binary is.
        let fake_exe = dir.path().join("ngrok.exe");
        std::fs::copy(std::env::current_exe().unwrap(), &fake_exe).unwrap();
        let target = format!("Devluma/test-ngrok/{}", ulid::Ulid::generate());
        let launcher = Launcher {
            prefix: vec![
                "--exact".into(),
                "services::tunnels::tests::fake_ngrok".into(),
                "--ignored".into(),
                "--nocapture".into(),
                "--quiet".into(),
            ],
            env: vec![("DEVLUMA_TEST_PARENT".into(), std::process::id().to_string())],
            args_via_env: true,
            cloudflared: Some(fake_exe.clone()),
            limit,
        };
        let svc = TunnelService::with(
            db,
            paths,
            Arc::new(RecordingSink::default()),
            target.clone(),
            launcher,
        );
        Harness {
            _dir: dir,
            svc,
            site_id,
            fake_exe,
            target,
        }
    }

    #[test]
    fn parses_versions_tokens_and_log_lines() {
        assert_eq!(
            parse_version("ngrok version 3.35.0\r\n").as_deref(),
            Some("3.35.0")
        );
        assert_eq!(parse_version("hello"), None);
        assert!(check_token(FAKE_TOKEN).is_ok());
        assert!(check_token("short").is_err());
        assert!(check_token("has spaces in it that are not allowed!!").is_err());
        assert_eq!(
            url_from_log(
                r#"{"lvl":"info","msg":"started tunnel","url":"https://a.ngrok-free.app"}"#
            )
            .as_deref(),
            Some("https://a.ngrok-free.app")
        );
        assert_eq!(url_from_log(r#"{"url":"tcp://0.tcp.ngrok.io:1"}"#), None);
        assert_eq!(url_from_log("not json"), None);
    }

    #[test]
    fn ngrok_path_must_be_a_working_ngrok_3() {
        let h = harness();
        assert!(
            h.svc.set_path(r"C:\Windows\System32\notepad.exe").is_err(),
            "wrong name"
        );
        assert!(h.svc.set_path("ngrok.exe").is_err(), "relative");
        let status = h.svc.set_path(&h.fake_exe.to_string_lossy()).unwrap();
        assert_eq!(status.version.as_deref(), Some("3.35.0"));
        assert_eq!(status.problem, None);
        assert!(!status.token_saved);
    }

    #[test]
    fn token_is_stored_encrypted_in_the_folder_and_never_in_plain_text() {
        let h = harness();
        assert!(h.svc.set_token("nope").is_err());
        let status = h.svc.set_token(&format!("  {FAKE_TOKEN}\n")).unwrap();
        assert!(status.token_saved);
        let file = h.svc.token_file();
        let bytes = std::fs::read(&file).unwrap();
        assert!(
            !bytes
                .windows(FAKE_TOKEN.len())
                .any(|w| w == FAKE_TOKEN.as_bytes()),
            "not plain text"
        );
        assert_eq!(
            crate::platform::acl::dacl_entry_count(&file).unwrap(),
            1,
            "current user only"
        );
        assert_eq!(h.svc.read_token().as_deref(), Some(FAKE_TOKEN));
        // The database holds only the reference.
        let dump: String = h
            .svc
            .db
            .read(|c| {
                let mut stmt =
                    c.prepare("SELECT provider || opaque_key || label FROM secret_references")?;
                let rows: Vec<String> = stmt
                    .query_map([], |r| r.get(0))?
                    .collect::<Result<_, _>>()?;
                Ok(rows.join("|"))
            })
            .unwrap();
        assert!(
            dump.contains("dpapi_file") && !dump.contains(FAKE_TOKEN),
            "{dump}"
        );
        assert!(!h.svc.remove_token().unwrap().token_saved);
        assert!(!file.exists());
    }

    #[test]
    fn a_token_left_in_credential_manager_moves_into_the_folder() {
        let h = harness();
        credential::write(&h.target, "ngrok", FAKE_TOKEN.as_bytes()).unwrap();
        assert!(h.svc.status().unwrap().token_saved);
        assert!(h.svc.token_file().is_file());
        assert_eq!(
            credential::read(&h.target),
            None,
            "removed from Credential Manager"
        );
    }

    #[test]
    fn starts_a_tunnel_with_the_token_in_the_environment_only() {
        let h = harness();
        h.svc.set_path(&h.fake_exe.to_string_lossy()).unwrap();
        assert!(
            h.svc
                .start(&h.site_id, ngrok(), |_| panic!("not ready to share"))
                .unwrap_err()
                .message
                .contains("authtoken"),
            "needs a token first"
        );
        h.svc.set_token(FAKE_TOKEN).unwrap();
        let view = h.svc.start(&h.site_id, ngrok(), |_| Ok(())).unwrap();
        assert_eq!(
            view.public_url.as_deref(),
            Some("https://fake-devluma.ngrok-free.app")
        );
        assert!(view.running);
        let log = h.svc.live.lock().unwrap()[&h.site_id]
            .tail
            .lock()
            .unwrap()
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");
        assert!(log.contains("\"auth_from_env_ok\":true"), "{log}");
        // The exact command line: loopback target, the site's Host header, Devluma's config.
        let config = h
            .svc
            .paths
            .root
            .join("tunnels")
            .join("ngrok.yml")
            .display()
            .to_string();
        let expected = serde_json::json!([
            "http",
            "http://127.0.0.1:8080",
            "--host-header=shop.test",
            "--log",
            "stdout",
            "--log-format",
            "json",
            "--config",
            config
        ]);
        assert!(log.contains(&format!("\"args\":{expected}")), "{log}");
        assert!(!log.contains(FAKE_TOKEN), "token never appears in logs");
        assert_eq!(h.svc.list().len(), 1);

        let pid_job = Arc::clone(&h.svc.live.lock().unwrap()[&h.site_id].job);
        h.svc.stop(&h.site_id).unwrap();
        assert!(pid_job.process_ids().unwrap().is_empty());
        assert!(h.svc.list().is_empty());
    }

    #[test]
    fn reports_ngrok_errors() {
        let h = harness();
        h.svc.set_path(&h.fake_exe.to_string_lossy()).unwrap();
        h.svc.set_token("wrong_token_value_1234567890").unwrap();
        let err = h.svc.start(&h.site_id, ngrok(), |_| Ok(())).unwrap_err();
        assert!(
            err.message.contains("authentication failed"),
            "{}",
            err.message
        );
        assert!(h.svc.list().is_empty());
    }

    fn log_of(h: &Harness) -> String {
        let live = h.svc.live.lock().unwrap();
        let tail = live[&h.site_id].tail.lock().unwrap();
        tail.iter().cloned().collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn cloudflare_needs_no_account_and_can_be_limited_to_people() {
        let h = harness();
        let mut prepared = false;
        let options = cloudflare(&[" Ann@Example.com ", "*@client.co.uk", "ann@example.com", ""]);
        let view = h
            .svc
            .start(&h.site_id, options, |op| {
                prepared = !op.is_empty();
                Ok(())
            })
            .unwrap();
        assert!(prepared && view.running);
        assert_eq!(
            view.public_url.as_deref(),
            Some("https://quiet-river-lamp.trycloudflare.com")
        );
        assert_eq!(view.allowed, ["ann@example.com", "*@client.co.uk"]);
        let config = h.svc.paths.root.join("tunnels").join("cloudflared.yml");
        let expected = serde_json::json!([
            "tunnel",
            "--config",
            config.display().to_string(),
            "--no-autoupdate",
            "--output",
            "json",
            "--metrics",
            "127.0.0.1:0",
            "--allowed-mail=ann@example.com",
            "--allowed-mail=*@client.co.uk",
            "--url",
            "http://127.0.0.1:8080",
            "--http-host-header",
            "shop.test"
        ]);
        let log = log_of(&h);
        assert!(log.contains(&format!("\"args\":{expected}")), "{log}");
        assert!(log.contains("\"ngrok_env\":false"), "{log}");
        h.svc.stop(&h.site_id).unwrap();
        assert!(h.svc.list().is_empty());
    }

    #[test]
    fn nothing_is_shared_when_the_site_cannot_be_prepared() {
        let h = harness();
        let err = h
            .svc
            .start(&h.site_id, cloudflare(&[]), |_| {
                Err(fail(ErrorCode::ConfigInvalid, "nginx said no"))
            })
            .unwrap_err();
        assert_eq!(err.message, "nginx said no");
        assert!(h.svc.list().is_empty());
    }

    #[test]
    fn a_share_ends_by_itself() {
        let h = harness_for("shop.test", Some(Duration::from_millis(300)));
        h.svc
            .start(&h.site_id, cloudflare(&[]), |_| Ok(()))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while h.svc.list()[0].running && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        let view = &h.svc.list()[0];
        assert!(!view.running);
        assert!(view.last_error.as_deref().unwrap().contains("8 hours"));
    }

    #[test]
    fn reports_cloudflare_errors() {
        let h = harness_for("offline.test", None);
        let err = h
            .svc
            .start(&h.site_id, cloudflare(&[]), |_| Ok(()))
            .unwrap_err();
        assert!(err.message.contains("no such host"), "{}", err.message);
    }

    #[test]
    fn reads_cloudflare_addresses_and_checks_people() {
        let line = |m: &str| serde_json::json!({"level": "info", "message": m}).to_string();
        assert_eq!(
            cloudflare_url(&line("|  https://a-b-c.trycloudflare.com      |")).as_deref(),
            Some("https://a-b-c.trycloudflare.com")
        );
        for other in [
            "https://api.trycloudflare.com",
            "Post \"https://api.trycloudflare.com/tunnel\": timeout",
            "https://a.trycloudflare.com.evil.example",
            "Requesting new quick Tunnel on trycloudflare.com...",
        ] {
            assert_eq!(cloudflare_url(&line(other)), None, "{other}");
        }
        let check = |p, a: &str| check_allowed(p, &[a.to_owned()]);
        for bad in [
            "ann",
            "@x.com",
            "a@b",
            "a b@x.com",
            "a@x.com,b@x.com",
            "*@*.com",
            "a\n@x.com",
        ] {
            assert!(check(Provider::Cloudflare, bad).is_err(), "{bad}");
        }
        assert!(
            check(Provider::Ngrok, "a@x.com").is_err(),
            "ngrok can't limit visitors"
        );
        assert!(check(Provider::Ngrok, "  ").unwrap().is_empty());
    }

    #[test]
    fn notes_say_what_visitors_will_notice() {
        let h = harness();
        let mut site = h.svc.db.read(|c| sites::get(c, &h.site_id)).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        site.php_installation_id = Some("php".into());
        assert!(share_notes(root, &site).is_empty());
        std::fs::create_dir_all(root.join(r"bootstrap\cache")).unwrap();
        std::fs::create_dir_all(root.join("public")).unwrap();
        for f in ["artisan", "vite.config.js", r"bootstrap\cache\config.php"] {
            std::fs::write(root.join(f), "").unwrap();
        }
        let notes = share_notes(root, &site);
        assert!(
            notes.len() == 2 && notes[0].contains("config:clear") && notes[1].contains("no build")
        );
        std::fs::write(root.join(r"public\hot"), "http://localhost:5173").unwrap();
        assert!(share_notes(root, &site)[1].contains("npm run dev is running"));
        site.proxy_port = Some(5173);
        let notes = share_notes(root, &site);
        assert!(notes.len() == 1 && notes[0].contains("source code"));
    }
}

/// A real Cloudflare quick tunnel in front of a real site: public for a few seconds.
/// `cargo test live_cloudflare_share -- --ignored` (~60 MB).
#[cfg(test)]
mod live {
    use super::*;
    use crate::services::sites::{SiteRequest, SiteService};
    use crate::services::supervisor::tests::{LiveEnv, free_port};

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "uses the network and real services"]
    async fn live_cloudflare_share() {
        let env = LiveEnv::install(&[("nginx", "1.30.5"), (CLOUDFLARED, "2026.12.2")]).await;
        let web = env.create("nginx", "web", free_port(), None).await;
        let www = env.paths.www.join("shop");
        std::fs::create_dir_all(&www).unwrap();
        std::fs::write(www.join("index.html"), "hello from devluma").unwrap();
        std::fs::write(www.join(".env"), "SECRET=1").unwrap();
        let project =
            crate::services::projects::create(&env.db, &env.paths, "Shop", "shop", &[]).unwrap();
        let (hosts, _file) = crate::services::hosts::test_support::service(
            Arc::clone(&env.db),
            &env.paths,
            "127.0.0.1 localhost\r\n",
        );
        let (certs, _store) =
            crate::services::certificates::test_support::service(Arc::clone(&env.db), &env.paths);
        let sink = Arc::new(crate::services::journal::test_support::RecordingSink::default());
        let sites = SiteService::new(
            Arc::clone(&env.db),
            env.paths.clone(),
            Arc::clone(&env.sup),
            Arc::new(hosts),
            Arc::new(certs),
            sink.clone(),
        );
        let req = SiteRequest {
            node_script: None,
            site_id: None,
            project_id: project.id.clone(),
            domain: "shop.test".into(),
            web_server_service_id: web.clone(),
            use_php: false,
            document_root: None,
            manage_hosts: true,
            expected_hosts_sha256: None,
            https: true,
            aliases: Vec::new(),
            proxy_port: None,
            reverb: false,
            octane: false,
            hosts_by_caller: false,
        };
        let (_, h) = sites.apply(req).unwrap();
        h.await.unwrap();
        let id = sites.list().unwrap()[0].site.id.clone();
        let tunnels = TunnelService::new(Arc::clone(&env.db), env.paths.clone(), sink);
        assert_eq!(
            tunnels.share_info(&id).unwrap().cloudflared.as_deref(),
            Some("2026.12.2")
        );
        let options = ShareOptions {
            provider: Provider::Cloudflare,
            allowed: Vec::new(),
            show_errors: false,
        };
        let start = || {
            tunnels.start(&id, options.clone(), |op| {
                sites.prepare_sharing(op, &id, false)
            })
        };
        let stopped = start().unwrap_err();
        assert!(
            stopped.message.contains("Start web first"),
            "{}",
            stopped.message
        );
        env.start(&web).await;
        let view = tokio::task::block_in_place(start).unwrap();
        let url = view.public_url.unwrap();
        // Asking for the name too early makes Windows remember that it doesn't exist.
        tokio::time::sleep(Duration::from_secs(10)).await;
        let get = async |path: &str| {
            reqwest::Client::new()
                .get(format!("{url}{path}"))
                .timeout(Duration::from_secs(10))
                .send()
                .await
        };
        let mut home = get("/").await;
        for _ in 0..12 {
            if home.as_ref().is_ok_and(|r| r.status() == 200) {
                break;
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
            home = get("/").await;
        }
        let env_file = get("/.env").await.map(|r| r.status().as_u16());
        tunnels.stop_all();
        let home = home.unwrap();
        assert!(home.headers().contains_key("x-robots-tag"));
        assert!(home.text().await.unwrap().contains("hello from devluma"));
        assert_eq!(env_file.unwrap(), 404);
        assert!(tunnels.list().is_empty());
    }
}
