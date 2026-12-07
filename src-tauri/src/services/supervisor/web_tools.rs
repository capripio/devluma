//! Database tools that are PHP web apps — phpMyAdmin and Adminer — served by PHP's built-in
//! server (ADR 0021).
//!
//! `php.exe -c <service>\php.ini -S 127.0.0.1:<port> -t <docroot> <service>\router.php`.
//! Everything Devluma generates lives in the service folder and is rewritten on every start
//! (so a moved root keeps working without `storage::relocate`). The one exception is
//! phpMyAdmin's `config.inc.php`, which phpMyAdmin only reads from its own folder: a fixed
//! stub there loads the generated settings named by `DEVLUMA_PMA_CONFIG`.
//!
//! Both tools sign in to their target server automatically (owner decision, 2026-11-21), so
//! the router answers only requests addressed to this computer's loopback name and port, and
//! only the paths the tool needs.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::behavior::{ConfigFile, Failure, Launch, ServiceBehavior, ServiceCtx, failure};
use crate::domain::adapter::{AdapterId, DbEngine};
use crate::error::ErrorCode;

/// What a web tool service is pointed at: resolved from its settings before each start.
#[derive(Debug, Clone)]
pub struct WebToolCtx {
    /// The PHP installation that serves the tool.
    pub php_dir: PathBuf,
    pub engine: DbEngine,
    /// The database server's port (always on 127.0.0.1).
    pub db_port: u16,
    /// Shown in the tool, e.g. "mariadb (MariaDB)".
    pub server_label: String,
}

/// `service_settings` keys of a web tool service: the PHP installation and the database
/// service it opens. Values are ids, only ever used to look rows up.
pub const SETTING_PHP: &str = "php";
pub const SETTING_TARGET: &str = "target";

/// Environment variable phpMyAdmin's stub `config.inc.php` reads.
const PMA_CONFIG_ENV: &str = "DEVLUMA_PMA_CONFIG";
const PMA_SETTINGS_FILE: &str = "devluma-config.php";
const PMA_SECRET_FILE: &str = "blowfish.secret";
const ADMINER_FILE: &str = "adminer.php";
const ADMINER_WRAPPER: &str = "adminer-login.php";

pub const PMA_STUB: &str = "<?php\n\
// Written by Devluma: loads the settings Devluma generates for its phpMyAdmin service (ADR 0021).\n\
// Without that service (e.g. this folder used on its own) nothing is loaded.\n\
$devlumaConfig = getenv('DEVLUMA_PMA_CONFIG');\n\
if (is_string($devlumaConfig) && $devlumaConfig !== '' && is_file($devlumaConfig)) {\n\
    require $devlumaConfig;\n\
}\n";

pub struct PhpWebTool {
    tool: AdapterId,
}

pub static PHPMYADMIN: PhpWebTool = PhpWebTool {
    tool: AdapterId::Phpmyadmin,
};
pub static ADMINER: PhpWebTool = PhpWebTool {
    tool: AdapterId::Adminer,
};

/// The PHP folder and target server a web tool service's settings point at. `None` when
/// either is missing or no longer usable (the start then explains how to fix it).
pub(super) fn resolve(
    conn: &rusqlite::Connection,
    settings: &std::collections::BTreeMap<String, String>,
) -> Option<WebToolCtx> {
    use crate::persistence::installations::{self, InstallStatus};
    use crate::persistence::services;
    let php = installations::get(conn, settings.get(SETTING_PHP)?).ok()?;
    if php.package_id != "php" || php.status != InstallStatus::Installed {
        return None;
    }
    let target = services::get(conn, settings.get(SETTING_TARGET)?).ok()?;
    let engine = DbEngine::of(AdapterId::parse(&target.lifecycle_adapter)?)?;
    Some(WebToolCtx {
        php_dir: PathBuf::from(&php.install_path),
        engine,
        db_port: u16::try_from(target.port?).ok()?,
        server_label: format!("{} ({})", target.instance_name, engine.display_name()),
    })
}

/// Loopback ports web tool services are assigned from.
const TOOL_PORTS: std::ops::RangeInclusive<u16> = 8100..=8199;

/// What `Supervisor::open_web_tool` should serve.
pub struct WebToolRequest<'a> {
    pub tool: AdapterId,
    pub tool_installation_id: &'a str,
    pub php_installation_id: &'a str,
    pub target_service_id: &'a str,
}

impl super::Supervisor {
    /// The tool's service (one per tool, `service_type = db_tool`), pointed at the requested
    /// PHP and server and running. Created on first use; restarted when what it points at
    /// changed. Runs inline as part of the caller's operation `op`.
    pub fn open_web_tool(
        self: &std::sync::Arc<Self>,
        req: &WebToolRequest<'_>,
        op: &str,
    ) -> Result<crate::persistence::services::ServiceInstance, Failure> {
        use crate::persistence::service_settings;
        use crate::persistence::services::{self, NewService};
        use crate::platform::windows::ports;

        let all = self.db.read(services::list).map_err(super::db_fail)?;
        let mut existing = all
            .iter()
            .find(|s| s.lifecycle_adapter == req.tool.as_str())
            .cloned();
        // Another version of the tool was chosen: its old service goes (nothing in it is
        // the user's: everything is regenerated on start).
        if let Some(old) =
            existing.take_if(|s| s.package_installation_id != req.tool_installation_id)
        {
            let _guard = self
                .claim(&old.id)
                .map_err(|e| failure(e.code, e.message))?;
            self.do_stop(op, &old.id)?;
            self.db
                .write(|c| services::delete(c, &old.id))
                .map_err(super::db_fail)?;
        }
        let svc = match existing {
            Some(s) => s,
            None => {
                let port = TOOL_PORTS
                    .clone()
                    .find(|p| {
                        !all.iter().any(|s| s.port == Some(i64::from(*p))) && ports::is_free(*p)
                    })
                    .ok_or_else(|| {
                        failure(
                            ErrorCode::PortInUse,
                            "No free port is left in 8100–8199 for a database tool.",
                        )
                    })?;
                let svc = self
                    .db
                    .write(|c| {
                        services::create(
                            c,
                            &NewService {
                                package_installation_id: req.tool_installation_id,
                                instance_name: req.tool.as_str(),
                                service_type: "db_tool",
                                lifecycle_adapter: req.tool.as_str(),
                                port: Some(port),
                                admin_port: None,
                                bind_address: Some("127.0.0.1"),
                                config_path: None,
                                data_path: None,
                            },
                        )
                    })
                    .map_err(super::db_fail)?;
                self.emit(&svc.id);
                svc
            }
        };

        let _guard = self
            .claim(&svc.id)
            .map_err(|e| failure(e.code, e.message))?;
        let wanted = [
            (SETTING_PHP, req.php_installation_id),
            (SETTING_TARGET, req.target_service_id),
        ];
        let current = self
            .db
            .read(|c| service_settings::get(c, &svc.id))
            .map_err(super::db_fail)?;
        let unchanged = wanted
            .iter()
            .all(|(k, v)| current.get(*k).map(String::as_str) == Some(*v));
        let svc = self.get(&svc.id)?;
        let live = svc.observed_state.is_live();
        if live && unchanged {
            return Ok(svc);
        }
        if live {
            self.do_stop(op, &svc.id)?;
        }
        if !unchanged {
            let changes = wanted
                .iter()
                .map(|(k, v)| ((*k).to_owned(), Some((*v).to_owned())))
                .collect();
            self.db
                .write(|c| service_settings::update(c, &svc.id, &changes))
                .map_err(super::db_fail)?;
        }
        let svc = self.get(&svc.id)?;
        if !svc.observed_state.can_start() {
            return Err(failure(
                ErrorCode::ValidationError,
                format!(
                    "{} is {}; try again in a moment.",
                    svc.instance_name,
                    svc.observed_state.as_str()
                ),
            ));
        }
        self.do_start(op, &svc.id)?;
        self.get(&svc.id)
    }
}

fn io_fail(context: &str) -> impl FnOnce(std::io::Error) -> Failure + '_ {
    move |e| failure(ErrorCode::Internal, format!("Could not {context}: {e}"))
}

/// Forward slashes: PHP and php.ini accept them, and they need no escaping.
fn fw(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

/// A single-quoted PHP string literal.
fn php_str(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}

fn tool_ctx(ctx: &ServiceCtx) -> Result<&WebToolCtx, Failure> {
    ctx.web_tool.as_ref().ok_or_else(|| {
        failure(
            ErrorCode::ValidationError,
            "The PHP version or database server this tool uses is no longer available. Open the tool again from the Databases page.",
        )
    })
}

impl PhpWebTool {
    fn name(&self) -> &'static str {
        match self.tool {
            AdapterId::Phpmyadmin => "phpMyAdmin",
            _ => "Adminer",
        }
    }

    /// Extensions the tool needs for its target engine.
    pub fn extensions(&self, engine: DbEngine) -> &'static [&'static str] {
        match (self.tool, engine) {
            // phpMyAdmin's requirements (doc/html/require.html): mysqli, mbstring, openssl
            // and sodium for cookies, zip/bz2 for imports and exports, gd for charts.
            (AdapterId::Phpmyadmin, _) => &[
                "mysqli", "mbstring", "openssl", "sodium", "zip", "bz2", "gd",
            ],
            (_, DbEngine::Postgresql) => &["pgsql", "mbstring", "openssl"],
            _ => &["mysqli", "mbstring", "openssl"],
        }
    }

    fn docroot(&self, ctx: &ServiceCtx) -> PathBuf {
        match self.tool {
            AdapterId::Phpmyadmin => ctx.install_dir.clone(),
            // Nothing is served from disk: the router includes the wrapper.
            _ => ctx.service_dir.join("www"),
        }
    }

    fn ini_path(ctx: &ServiceCtx) -> PathBuf {
        ctx.service_dir.join("php.ini")
    }

    fn router_path(ctx: &ServiceCtx) -> PathBuf {
        ctx.service_dir.join("router.php")
    }

    pub fn render_ini(&self, ctx: &ServiceCtx, t: &WebToolCtx) -> String {
        let mut out = format!(
            "; Written by Devluma for {} (ADR 0021). Regenerated on every start.\n\
             extension_dir = \"{}\"\n",
            self.name(),
            fw(&t.php_dir.join("ext"))
        );
        for e in self.extensions(t.engine) {
            out.push_str(&format!("extension={e}\n"));
        }
        let tmp = fw(&ctx.service_dir.join("tmp"));
        out.push_str(&format!(
            "log_errors = On\n\
             display_errors = Off\n\
             error_reporting = E_ALL & ~E_DEPRECATED\n\
             memory_limit = 512M\n\
             upload_max_filesize = 256M\n\
             post_max_size = 256M\n\
             max_execution_time = 300\n\
             expose_php = Off\n\
             session.save_path = \"{}\"\n\
             upload_tmp_dir = \"{tmp}\"\n\
             sys_temp_dir = \"{tmp}\"\n",
            fw(&ctx.service_dir.join("sessions")),
        ));
        out
    }

    /// The router: host and origin checks, then an allowlist of paths. Anything else is 404.
    pub fn render_router(&self, ctx: &ServiceCtx) -> String {
        let allow = match self.tool {
            AdapterId::Phpmyadmin => {
                r"if ($path === '/' || $path === '/index.php' || $path === '/js/messages.php') {
    return false;
}
if ($path === '/favicon.ico' || $path === '/robots.txt') {
    return false;
}
// Static files only (never .php), in plain folder names (no '.', '..' or ':').
if (preg_match('~^/(?:js|themes|doc)/(?:[A-Za-z0-9_\-]+/)*[A-Za-z0-9_\-.]+\.(?:js|css|png|gif|svg|jpg|ico|woff2?|ttf|eot|map|html|txt)$~D', $path)) {
    return false;
}"
            }
            _ => {
                r"if ($path === '/' || $path === '/index.php') {
    require __DIR__ . '/adminer-login.php';
    return true;
}"
            }
        };
        format!(
            r#"<?php
// Written by Devluma for {name} (ADR 0021). Regenerated on every start.
// The tool signs in automatically, so only requests addressed to this computer are answered.
$port = '{port}';
$self = ['127.0.0.1:' . $port, 'localhost:' . $port];
$host = strtolower($_SERVER['HTTP_HOST'] ?? '');
$origin = strtolower($_SERVER['HTTP_ORIGIN'] ?? '');
$fetchSite = strtolower($_SERVER['HTTP_SEC_FETCH_SITE'] ?? '');
if (!in_array($host, $self, true)
    || ($origin !== '' && !in_array($origin, ['http://' . $self[0], 'http://' . $self[1]], true))
    || $fetchSite === 'cross-site') {{
    http_response_code(403);
    header('Content-Type: text/plain');
    echo "Forbidden: open {name} from Devluma.\n";
    return true;
}}
$path = parse_url($_SERVER['REQUEST_URI'] ?? '/', PHP_URL_PATH);
$path = is_string($path) ? rawurldecode($path) : '';
{allow}
http_response_code(404);
header('Content-Type: text/plain');
echo "Not found\n";
return true;
"#,
            name = self.name(),
            port = ctx.port,
        )
    }

    pub fn render_pma_settings(ctx: &ServiceCtx, t: &WebToolCtx, secret_hex: &str) -> String {
        format!(
            "<?php\n\
             // Written by Devluma for its phpMyAdmin service (ADR 0021). Regenerated on every start.\n\
             // Signs in as root without a password: the server accepts this computer only.\n\
             $cfg['blowfish_secret'] = hex2bin('{secret_hex}');\n\
             $cfg['Servers'][1]['verbose'] = {label};\n\
             $cfg['Servers'][1]['auth_type'] = 'config';\n\
             $cfg['Servers'][1]['host'] = '127.0.0.1';\n\
             $cfg['Servers'][1]['port'] = '{port}';\n\
             $cfg['Servers'][1]['user'] = 'root';\n\
             $cfg['Servers'][1]['password'] = '';\n\
             $cfg['Servers'][1]['AllowNoPassword'] = true;\n\
             $cfg['TempDir'] = {tmp};\n\
             $cfg['VersionCheck'] = false;\n\
             $cfg['SendErrorReports'] = 'never';\n\
             // Devluma doesn't set up phpMyAdmin's own storage database (bookmarks, history).\n\
             $cfg['PmaNoRelation_DisableWarning'] = true;\n",
            label = php_str(&t.server_label),
            port = t.db_port,
            tmp = php_str(&fw(&ctx.service_dir.join("tmp"))),
        )
    }

    pub fn render_adminer_wrapper(ctx: &ServiceCtx, t: &WebToolCtx) -> String {
        let driver = match t.engine {
            DbEngine::Postgresql => "pgsql",
            _ => "server",
        };
        let server = format!("127.0.0.1:{}", t.db_port);
        let user = t.engine.admin_user().unwrap_or("root");
        format!(
            r"<?php
// Written by Devluma for its Adminer service (ADR 0021). Regenerated on every start.
// Signs in to {label} automatically. credentials() pins the server, so a login form
// (or a forged request) can't point Adminer anywhere else.
namespace {{
    function adminer_object() {{
        return new class extends \Adminer\Adminer {{
            public function credentials() {{
                return [{server}, {user}, ''];
            }}
            public function login($login, $password) {{
                return true;
            }}
            public function verifyLoginToken() {{
                return false;
            }}
        }};
    }}
    unset($_POST['auth']);
    if (!isset($_GET['username'])) {{
        $_POST['auth'] = ['driver' => {driver}, 'server' => {server}, 'username' => {user}, 'password' => '', 'db' => ''];
    }}
    require {file};
}}
",
            label = t.server_label.replace(['\r', '\n'], " "),
            server = php_str(&server),
            user = php_str(user),
            driver = php_str(driver),
            file = php_str(&fw(&ctx.install_dir.join(ADMINER_FILE))),
        )
    }

    /// phpMyAdmin's cookie secret: 32 random bytes, created once per service.
    fn pma_secret(ctx: &ServiceCtx) -> Result<String, Failure> {
        let path = ctx.service_dir.join(PMA_SECRET_FILE);
        if let Ok(text) = std::fs::read_to_string(&path) {
            let text = text.trim().to_owned();
            if text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit()) {
                crate::security::redact::register_secret(&text);
                return Ok(text);
            }
        }
        let mut buf = [0u8; 32];
        random_bytes(&mut buf)?;
        let text = hex::encode(buf);
        write_if_changed(&path, &text)?;
        crate::security::redact::register_secret(&text);
        Ok(text)
    }
}

fn random_bytes(buf: &mut [u8]) -> Result<(), Failure> {
    use windows::Win32::Security::Cryptography::{
        BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
    };
    // SAFETY: `buf` is a valid, writable slice for the duration of the call.
    unsafe { BCryptGenRandom(None, buf, BCRYPT_USE_SYSTEM_PREFERRED_RNG) }
        .ok()
        .map_err(|e| {
            failure(
                ErrorCode::Internal,
                format!("Could not create a secret: {}", e.message()),
            )
        })
}

fn write_if_changed(path: &Path, text: &str) -> Result<(), Failure> {
    if std::fs::read_to_string(path).is_ok_and(|t| t == text) {
        return Ok(());
    }
    std::fs::write(path, text).map_err(io_fail("write the tool's configuration"))
}

impl ServiceBehavior for PhpWebTool {
    fn image(&self, ctx: &ServiceCtx) -> PathBuf {
        ctx.web_tool.as_ref().map_or_else(
            || ctx.install_dir.join("php.exe"),
            |t| t.php_dir.join("php.exe"),
        )
    }

    fn prepare(&self, ctx: &ServiceCtx) -> Result<(), Failure> {
        let t = tool_ctx(ctx)?;
        if !self.tool.db_tool_engines().contains(&t.engine) {
            return Err(failure(
                ErrorCode::ValidationError,
                format!(
                    "{} can't open {} servers.",
                    self.name(),
                    t.engine.display_name()
                ),
            ));
        }
        for dir in [
            ctx.log_dir(),
            ctx.service_dir.join("tmp"),
            ctx.service_dir.join("sessions"),
        ] {
            std::fs::create_dir_all(&dir).map_err(io_fail("create the service folders"))?;
        }
        write_if_changed(&Self::ini_path(ctx), &self.render_ini(ctx, t))?;
        write_if_changed(&Self::router_path(ctx), &self.render_router(ctx))?;
        match self.tool {
            AdapterId::Phpmyadmin => {
                let secret = Self::pma_secret(ctx)?;
                write_if_changed(
                    &ctx.service_dir.join(PMA_SETTINGS_FILE),
                    &Self::render_pma_settings(ctx, t, &secret),
                )?;
                // The fixed stub phpMyAdmin reads from its own folder (see the module docs).
                write_if_changed(&ctx.install_dir.join("config.inc.php"), PMA_STUB)?;
            }
            _ => {
                std::fs::create_dir_all(self.docroot(ctx))
                    .map_err(io_fail("create the service folders"))?;
                write_if_changed(
                    &ctx.service_dir.join(ADMINER_WRAPPER),
                    &Self::render_adminer_wrapper(ctx, t),
                )?;
            }
        }
        Ok(())
    }

    fn config_path(&self, ctx: &ServiceCtx) -> PathBuf {
        Self::ini_path(ctx)
    }

    /// PHP itself reads the generated php.ini: any startup warning (a missing extension)
    /// stops the start with PHP's own message.
    fn validate(&self, ctx: &ServiceCtx) -> Result<(), Failure> {
        let t = tool_ctx(ctx)?;
        let problems = crate::services::php::ini_problems(
            &crate::services::install::ProcessProbe,
            &t.php_dir,
            &Self::ini_path(ctx),
        )
        .map_err(|e| failure(ErrorCode::ValidationError, format!("PHP didn't start: {e}")))?;
        if problems.is_empty() {
            Ok(())
        } else {
            Err(failure(
                ErrorCode::ValidationError,
                format!(
                    "This PHP version can't run {}: {}",
                    self.name(),
                    problems.join(" ")
                ),
            ))
        }
    }

    fn launch(&self, ctx: &ServiceCtx) -> Launch {
        let docroot = self.docroot(ctx);
        let args: Vec<OsString> = vec![
            "-c".into(),
            Self::ini_path(ctx).into_os_string(),
            "-S".into(),
            format!("127.0.0.1:{}", ctx.port).into(),
            "-t".into(),
            docroot.clone().into_os_string(),
            Self::router_path(ctx).into_os_string(),
        ];
        let env = match self.tool {
            AdapterId::Phpmyadmin => vec![(
                PMA_CONFIG_ENV.to_owned(),
                ctx.service_dir
                    .join(PMA_SETTINGS_FILE)
                    .to_string_lossy()
                    .into_owned(),
            )],
            _ => Vec::new(),
        };
        Launch {
            exe: self.image(ctx),
            args,
            cwd: docroot,
            env,
        }
    }

    fn request_stop(&self, _ctx: &ServiceCtx, _pid: u32) -> bool {
        false // PHP's built-in server has no shutdown request: stopping the owned job is it
    }

    fn config_files(&self, ctx: &ServiceCtx) -> Vec<ConfigFile> {
        vec![ConfigFile {
            note: "Devluma writes this file on every start, from the PHP version and database chosen when the tool was opened.",
            ..ConfigFile::generated("main", "php.ini", Self::ini_path(ctx), "ini")
        }]
    }

    fn ready_timeout(&self) -> Duration {
        Duration::from_secs(15)
    }

    fn log_files(&self, _ctx: &ServiceCtx) -> Vec<(String, PathBuf)> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn ctx(dir: &Path, tool: AdapterId, engine: DbEngine) -> ServiceCtx {
        ServiceCtx {
            service_id: "svc".into(),
            install_dir: dir.join("packages").join(tool.as_str()),
            service_dir: dir.join("services").join("svc"),
            data_dir: None,
            port: 8100,
            admin_port: None,
            settings: BTreeMap::new(),
            web_tool: Some(WebToolCtx {
                php_dir: dir.join("packages").join("php"),
                engine,
                db_port: 3307,
                server_label: "main (MariaDB)".into(),
            }),
        }
    }

    #[test]
    fn router_answers_only_loopback_requests_and_known_paths() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path(), AdapterId::Phpmyadmin, DbEngine::Mariadb);
        let r = PHPMYADMIN.render_router(&c);
        assert!(r.contains("$port = '8100';"));
        assert!(r.contains("'127.0.0.1:' . $port, 'localhost:' . $port"));
        assert!(r.contains("$fetchSite === 'cross-site'"));
        assert!(r.contains("http_response_code(403)"));
        // phpMyAdmin's setup, libraries, vendor and config are never reachable: allowlist.
        for blocked in [
            "setup",
            "libraries",
            "vendor",
            "config.inc.php",
            "templates",
        ] {
            assert!(!r.contains(blocked), "{blocked} must not be allowed");
        }
        assert!(r.contains("'/js/messages.php'"));
        assert!(!r.contains(r"\.php)"), "static rules never serve PHP");

        let a = ADMINER.render_router(&ctx(dir.path(), AdapterId::Adminer, DbEngine::Mariadb));
        assert!(a.contains("require __DIR__ . '/adminer-login.php';"));
        assert!(
            !a.contains("return false;"),
            "Adminer serves nothing from disk"
        );
    }

    #[test]
    fn ini_loads_only_what_the_tool_needs_with_absolute_paths() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path(), AdapterId::Adminer, DbEngine::Postgresql);
        let ini = ADMINER.render_ini(&c, c.web_tool.as_ref().unwrap());
        let ext = fw(&dir.path().join("packages").join("php").join("ext"));
        assert!(ini.contains(&format!("extension_dir = \"{ext}\"")), "{ini}");
        assert!(ini.contains("extension=pgsql") && !ini.contains("extension=mysqli"));
        assert!(ini.contains("display_errors = Off"));
        assert!(!ini.contains('\\'), "forward slashes only: {ini}");
        let pma = ctx(dir.path(), AdapterId::Phpmyadmin, DbEngine::Mariadb);
        let ini = PHPMYADMIN.render_ini(&pma, pma.web_tool.as_ref().unwrap());
        assert!(ini.contains("extension=mysqli") && ini.contains("extension=sodium"));
    }

    #[test]
    fn phpmyadmin_signs_in_to_the_chosen_server_without_a_password() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = ctx(dir.path(), AdapterId::Phpmyadmin, DbEngine::Mariadb);
        c.web_tool.as_mut().unwrap().server_label = "it's main".into();
        let s = PhpWebTool::render_pma_settings(&c, c.web_tool.as_ref().unwrap(), &"ab".repeat(32));
        assert!(s.contains("$cfg['Servers'][1]['auth_type'] = 'config';"));
        assert!(s.contains("$cfg['Servers'][1]['host'] = '127.0.0.1';"));
        assert!(s.contains("$cfg['Servers'][1]['port'] = '3307';"));
        assert!(s.contains("$cfg['Servers'][1]['password'] = '';"));
        assert!(s.contains("$cfg['VersionCheck'] = false;"));
        assert!(
            s.contains(r"$cfg['Servers'][1]['verbose'] = 'it\'s main';"),
            "{s}"
        );
        assert!(PMA_STUB.contains("getenv('DEVLUMA_PMA_CONFIG')"));
        assert!(
            !PMA_STUB.contains(":/") && !PMA_STUB.contains(":\\"),
            "the stub in the package folder holds no absolute path"
        );
    }

    #[test]
    fn adminer_pins_the_server_and_ignores_posted_logins() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path(), AdapterId::Adminer, DbEngine::Postgresql);
        let w = PhpWebTool::render_adminer_wrapper(&c, c.web_tool.as_ref().unwrap());
        assert!(
            w.contains("return ['127.0.0.1:3307', 'postgres', ''];"),
            "{w}"
        );
        assert!(w.contains("unset($_POST['auth']);"));
        assert!(w.contains("'driver' => 'pgsql'"));
        assert!(w.contains("public function verifyLoginToken()"));
        let adminer = fw(&dir
            .path()
            .join("packages")
            .join("adminer")
            .join("adminer.php"));
        assert!(w.contains(&format!("require '{adminer}';")), "{w}");
    }

    #[test]
    fn prepare_writes_into_the_service_folder_and_refuses_other_engines() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path(), AdapterId::Phpmyadmin, DbEngine::Mariadb);
        std::fs::create_dir_all(&c.install_dir).unwrap();
        PHPMYADMIN.prepare(&c).unwrap();
        for f in [
            "php.ini",
            "router.php",
            "devluma-config.php",
            "blowfish.secret",
        ] {
            assert!(c.service_dir.join(f).is_file(), "{f}");
        }
        assert_eq!(
            std::fs::read_to_string(c.install_dir.join("config.inc.php")).unwrap(),
            PMA_STUB
        );
        // The secret is kept across starts (signed-in cookies stay valid).
        let secret = std::fs::read_to_string(c.service_dir.join("blowfish.secret")).unwrap();
        PHPMYADMIN.prepare(&c).unwrap();
        assert_eq!(
            std::fs::read_to_string(c.service_dir.join("blowfish.secret")).unwrap(),
            secret
        );
        let launch = PHPMYADMIN.launch(&c);
        assert_eq!(
            launch.exe,
            dir.path().join("packages").join("php").join("php.exe")
        );
        assert_eq!(launch.args[2], "-S");
        assert_eq!(launch.args[3], "127.0.0.1:8100");
        assert_eq!(launch.env[0].0, "DEVLUMA_PMA_CONFIG");

        let pg = ctx(dir.path(), AdapterId::Phpmyadmin, DbEngine::Postgresql);
        assert!(PHPMYADMIN.prepare(&pg).is_err());
        let mut none = ctx(dir.path(), AdapterId::Adminer, DbEngine::Mariadb);
        none.web_tool = None;
        assert!(ADMINER.prepare(&none).is_err());
    }
}
