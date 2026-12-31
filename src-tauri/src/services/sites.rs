//! Local sites (app_flow.md §8): a project folder served by an Nginx service at a local
//! domain, optionally with PHP through a FastCGI backend (ADR 0009).
//!
//! Apply: preview (exact config + hosts diff) → write the site config with a backup →
//! `nginx -t` → reload if running → hosts entry (may prompt for admin) → HTTP health check.
//! If validation or reload fails, the previous config is restored, so an invalid config never
//! replaces a working one. Removal takes the hosts entry out first, so a declined admin prompt
//! leaves the site exactly as it was.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::certificates::CertificateService;
use super::hosts::{HostsPlan, HostsService};
use super::journal::{Journal, ProgressSink};
use super::supervisor::Supervisor;
use super::supervisor::behavior::{Failure, failure};
use crate::domain::domain_name::{self, DomainCheck};
use crate::domain::hosts::ManagedEntry;
use crate::error::{ErrorCode, IpcError};
use crate::persistence::certificates as certs;
use crate::persistence::installations;
use crate::persistence::operations::{EventLevel, NewOperation};
use crate::persistence::projects;
use crate::persistence::services::ServiceInstance;
use crate::persistence::sites::{self, Site};
use crate::persistence::{Database, DbError, new_id};
use crate::security::paths as pathpolicy;
use crate::state::DataPaths;

const LOOPBACK: &str = "127.0.0.1";

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SiteRequest {
    /// Set when editing an existing site.
    #[serde(default)]
    pub site_id: Option<String>,
    pub project_id: String,
    pub domain: String,
    pub web_server_service_id: String,
    /// Serve PHP with the project's effective PHP version.
    pub use_php: bool,
    /// Absolute folder inside the project; defaults to the detected document root.
    #[serde(default)]
    pub document_root: Option<String>,
    pub manage_hosts: bool,
    /// SHA-256 of the hosts file shown in the preview; apply refuses if it changed.
    #[serde(default)]
    pub expected_hosts_sha256: Option<String>,
    /// Also serve over HTTPS with a certificate from Devluma's local CA.
    #[serde(default)]
    pub https: bool,
    /// Extra domains. A name without a dot is a subdomain: `admin` for `admin.shop.test`.
    #[serde(default)]
    pub aliases: Vec<String>,
    /// Pass requests to an app on this port of this computer (a dev server, a container)
    /// instead of serving the document root (ADR 0027).
    #[serde(default)]
    pub proxy_port: Option<u16>,
    /// Run this `package.json` script of the project as the site's app (ADR 0028). Devluma
    /// chooses the port, so `proxy_port` is ignored.
    #[serde(default)]
    pub node_script: Option<String>,
    /// Run Laravel Reverb for the site (ADR 0035).
    #[serde(default)]
    pub reverb: bool,
    /// Keep the app loaded with Laravel Octane (ADR 0036).
    #[serde(default)]
    pub octane: bool,
    /// Set by `change_suffix`, which makes one hosts change for all renamed sites itself.
    #[serde(skip)]
    pub hosts_by_caller: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpsPlan {
    pub port: u16,
    pub url: String,
    /// Existing certificate that will be used; `None` means one is issued on apply.
    pub certificate_id: Option<String>,
    pub ca_exists: bool,
    pub ca_trusted: bool,
}

impl PhpChoice {
    fn handler(&self) -> PhpHandler {
        if self.embedded {
            PhpHandler::Embedded
        } else {
            PhpHandler::FastCgi(self.port)
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PhpChoice {
    pub installation_id: String,
    pub version: String,
    /// Existing backend port, or the one that would be assigned (0 when embedded).
    pub port: u16,
    /// Port of the backend with Xdebug, while debugging is on for this PHP version.
    pub debug_port: Option<u16>,
    /// PHP built into the web server (FrankenPHP): no backend, and the project's PHP pin
    /// doesn't apply.
    pub embedded: bool,
}

/// A project script Devluma runs as a site's app.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeChoice {
    pub installation_id: String,
    pub version: String,
    pub script: String,
    /// What the script runs, from package.json.
    pub command: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OctaneChoice {
    pub installation_id: String,
    /// FrankenPHP's own PHP.
    pub php_version: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReverbChoice {
    pub php_installation_id: String,
    pub port: u16,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SitePlan {
    pub site_id: String,
    pub domain: DomainCheck,
    /// Extra domains, normalized.
    pub aliases: Vec<String>,
    pub proxy_port: Option<u16>,
    pub url: String,
    pub document_root: String,
    pub config_path: String,
    pub config_text: String,
    pub config_diff: String,
    pub php: Option<PhpChoice>,
    /// The Node.js app Devluma will run for the site.
    pub node: Option<NodeChoice>,
    pub reverb: Option<ReverbChoice>,
    pub octane: Option<OctaneChoice>,
    pub https: Option<HttpsPlan>,
    pub hosts: Option<HostsPlan>,
    pub web_server_running: bool,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SiteView {
    #[serde(flatten)]
    pub site: Site,
    pub project_name: String,
    pub web_server_name: String,
    pub web_server_running: bool,
    pub url: String,
    pub https_url: Option<String>,
    /// The php-cgi backend's PHP version (not set for PHP built into the web server).
    pub php_version: Option<String>,
    /// PHP built into the web server (FrankenPHP): its version.
    pub embedded_php: Option<String>,
    /// The project's effective PHP differs from the one this site was applied with.
    pub php_outdated: bool,
    pub config_present: bool,
    /// The Node.js app Devluma runs for this site.
    pub node_app: Option<NodeAppView>,
    pub reverb: Option<OwnedServiceView>,
    pub octane: Option<OwnedServiceView>,
}

/// A service of the site itself: Laravel Reverb or Octane.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnedServiceView {
    pub service_id: String,
    pub port: Option<i64>,
    pub state: crate::domain::service::ServiceState,
}

impl From<ServiceInstance> for OwnedServiceView {
    fn from(s: ServiceInstance) -> Self {
        Self {
            service_id: s.id,
            port: s.port,
            state: s.observed_state,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeAppView {
    pub service_id: String,
    pub script: String,
    pub state: crate::domain::service::ServiceState,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SiteCheck {
    pub url: String,
    pub status: Option<u16>,
    pub message: String,
}

pub struct SiteService {
    db: Arc<Database>,
    paths: DataPaths,
    supervisor: Arc<Supervisor>,
    hosts: Arc<HostsService>,
    certificates: Arc<CertificateService>,
    progress: Arc<dyn ProgressSink>,
}

fn ng(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

fn url_for(domain: &str, port: i64) -> String {
    if port == 80 {
        format!("http://{domain}/")
    } else {
        format!("http://{domain}:{port}/")
    }
}

pub(crate) fn https_url_for(domain: &str, port: i64) -> String {
    if port == 443 {
        format!("https://{domain}/")
    } else {
        format!("https://{domain}:{port}/")
    }
}

/// The address the site is opened at: HTTPS when it has it, else HTTP.
fn preferred_url(site: &sites::Site) -> String {
    match site.https_port.filter(|_| site.ssl_enabled) {
        Some(p) => https_url_for(&site.domain, p),
        None => url_for(&site.domain, site.http_port),
    }
}

fn version_of(package_version_id: &str) -> String {
    package_version_id
        .split('@')
        .nth(1)
        .unwrap_or_default()
        .to_owned()
}

/// Response header every site's server block adds, so a health check can prove the answer
/// came from *this* site's configuration (not the default server or a not-yet-reloaded worker).
pub const SITE_HEADER: &str = "X-Devluma-Site";

/// Minimal blocking HTTP/1.1 GET to 127.0.0.1:`port` with `Host: domain`. Returns the status
/// code and the `X-Devluma-Site` header, if any. No hosts entry or async runtime needed.
///
/// `past_redirect` sends what a tunnel sends, so a site with HTTPS answers itself instead of
/// redirecting (`https_redirect_target`).
fn http_probe(
    domain: &str,
    port: u16,
    past_redirect: bool,
    path: &str,
) -> std::io::Result<(u16, Option<String>)> {
    use std::io::{Read, Write};
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let host = if port == 80 {
        domain.to_owned()
    } else {
        format!("{domain}:{port}")
    };
    let forwarded = if past_redirect {
        format!("X-Forwarded-Host: {domain}\r\nX-Forwarded-Proto: https\r\n")
    } else {
        String::new()
    };
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {host}\r\n{forwarded}User-Agent: Devluma\r\nConnection: close\r\n\r\n"
    )?;
    // Read just the response head (bounded).
    let mut head = Vec::new();
    let mut buf = [0u8; 1024];
    while head.len() < 16 * 1024 && !head.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = stream.read(&mut buf)?;
        if n == 0 {
            break;
        }
        head.extend_from_slice(&buf[..n]);
    }
    let text = String::from_utf8_lossy(&head);
    let mut lines = text.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .filter(|_| status_line.starts_with("HTTP/"))
        .ok_or_else(|| std::io::Error::other("not an HTTP response"))?;
    let site = lines
        .take_while(|l| !l.is_empty())
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case(SITE_HEADER))
        .map(|(_, v)| v.trim().trim_matches('"').to_owned());
    Ok((status, site))
}

/// Which web server a site's config is written for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebServerKind {
    Nginx,
    Apache,
    Caddy,
    /// Caddy with PHP built in (ADR 0019): the same site blocks, PHP through `php_server`.
    Frankenphp,
}

impl WebServerKind {
    pub fn of(svc: &ServiceInstance) -> Option<Self> {
        match svc.lifecycle_adapter.as_str() {
            "nginx" => Some(Self::Nginx),
            "apache" => Some(Self::Apache),
            "caddy" => Some(Self::Caddy),
            "frankenphp" => Some(Self::Frankenphp),
            _ => None,
        }
    }
}

/// A site's server block (nginx) or virtual hosts (Apache). Every interpolated value is
/// validated beforehand (domain by `domain_name::check`, paths by `check_document_root`).
#[derive(Clone)]
pub struct SiteConfig<'a> {
    pub server: WebServerKind,
    pub site_id: &'a str,
    pub domain: &'a str,
    pub aliases: &'a [String],
    pub http_port: u16,
    pub document_root: &'a Path,
    /// The web server's install folder (nginx: `conf/fastcgi_params`).
    pub web_install: &'a Path,
    /// The web server service's folder (Apache: absolute log paths).
    pub service_dir: &'a Path,
    pub php: Option<PhpHandler>,
    /// The php-cgi backend with Xdebug, for requests that ask for it (ADR 0032).
    pub debug_port: Option<u16>,
    /// The site is a proxy to this port; `document_root` and `php` aren't used.
    pub proxy_port: Option<u16>,
    pub https: Option<HttpsConfig>,
    /// Visitors of the shared site see error details (ADR 0030).
    pub visitor_errors: bool,
    /// WebSocket connections under `/app/` go to Laravel Reverb on this port (ADR 0035).
    pub reverb_port: Option<u16>,
    /// `proxy_port` is Laravel Octane, which only listens on 127.0.0.1 (ADR 0036).
    pub octane: bool,
    /// The app behind `proxy_port` is one Devluma runs (ADR 0028).
    pub managed_app: bool,
}

/// Developer tools visitors of a shared site don't reach (404), at their default paths, also
/// written as `index.php/telescope`. The same pattern works in nginx, Apache and Caddy.
const DEV_TOOLS: &str = r"^/+(?:.*\.php/+)?(?:telescope|telescope-api|horizon|pulse|_debugbar|_ignition|__clockwork|clockwork|log-viewer|_boost|_profiler|_wdt)(?:/|$)";
/// Names starting with a dot, except `.well-known` (nginx and Apache).
const DOTFILES: &str = r"/\.(?!well-known(?:/|$))";
/// Caddy's regular expressions have no lookahead: this is the exception to `/\.`.
const WELL_KNOWN: &str = r"^/\.well-known(?:/[^./][^/]*)*/?$";
/// For apps behind a proxy site, which serve their own modules from folders such as
/// `node_modules/.vite`: only what is never meant for a browser.
const APP_DOTFILES: &str = r"/\.(?:env|git|svn|hg|aws|ssh|npmrc|yarnrc|netrc|pypirc|htaccess|htpasswd|docker|vscode|idea|devlumarc|flockrc)";
const ROBOTS: &str = "noindex, nofollow";
/// Requests that ask for Xdebug (ADR 0032): the cookie browser extensions set, or one of
/// Xdebug's own parameters. Visitors of a shared site never reach the debug backend.
const DEBUG_COOKIE: &str = r"(?:^|; *)XDEBUG_(?:SESSION|TRIGGER)=";
const DEBUG_QUERY: &str = r"(?:^|&)XDEBUG_(?:SESSION|SESSION_START|TRIGGER)(?:=|&|$)";

/// What the site does for visitors who arrive through a tunnel: requests with
/// `X-Forwarded-Host` (ADR 0030). Requests from this computer are unchanged.
fn visitor_rules(c: &SiteConfig<'_>) -> String {
    let dotfiles = if c.proxy_port.is_some() {
        APP_DOTFILES
    } else {
        DOTFILES
    };
    let debug = c.visitor_errors;
    match c.server {
        WebServerKind::Nginx => format!(
            "  set $devluma_visitor \"\";\n\
             \x20 set $devluma_robots \"\";\n\
             \x20 set $devluma_debug \"\";\n\
             \x20 if ($http_x_forwarded_host != \"\") {{\n\
             \x20   set $devluma_visitor visitor;\n\
             \x20   set $devluma_robots \"{ROBOTS}\";\n\
             \x20   set $devluma_debug {debug};\n\
             \x20 }}\n\
             \x20 if ($uri ~* \"{DEV_TOOLS}\") {{\n\
             \x20   set $devluma_visitor \"${{devluma_visitor}}-blocked\";\n\
             \x20 }}\n\
             \x20 if ($uri ~* \"{dotfiles}\") {{\n\
             \x20   set $devluma_visitor \"${{devluma_visitor}}-blocked\";\n\
             \x20 }}\n\
             \x20 if ($devluma_visitor ~ \"^visitor-blocked\") {{\n\
             \x20   return 404;\n\
             \x20 }}\n\
             \x20 add_header X-Robots-Tag $devluma_robots always;\n"
        ),
        WebServerKind::Apache => format!(
            "  RewriteEngine On\n\
             \x20 RewriteCond %{{HTTP:X-Forwarded-Host}} !^$\n\
             \x20 RewriteRule \"(?i){DEV_TOOLS}|{dotfiles}\" - [R=404,L]\n\
             \x20 Header always set X-Robots-Tag \"{ROBOTS}\" env=DEVLUMA_PUBLIC_HOST\n\
             \x20 SetEnvIf X-Forwarded-Host . APP_DEBUG={debug}\n"
        ),
        WebServerKind::Caddy | WebServerKind::Frankenphp => {
            let hidden = if c.proxy_port.is_some() {
                format!("\t\tpath_regexp (?i){APP_DOTFILES}\n")
            } else {
                format!("\t\tpath_regexp /\\.\n\t\tnot path_regexp {WELL_KNOWN}\n")
            };
            format!(
                "\tvars devluma_debug {debug}\n\
                 \t@devluma_visitor header X-Forwarded-Host *\n\
                 \theader @devluma_visitor X-Robots-Tag \"{ROBOTS}\"\n\
                 \t@devluma_dev_tools {{\n\
                 \t\theader X-Forwarded-Host *\n\
                 \t\tpath_regexp (?i){DEV_TOOLS}\n\
                 \t}}\n\
                 \trespond @devluma_dev_tools 404\n\
                 \t@devluma_dotfiles {{\n\
                 \t\theader X-Forwarded-Host *\n\
                 {hidden}\
                 \t}}\n\
                 \trespond @devluma_dotfiles 404\n"
            )
        }
    }
}

/// How a site runs PHP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhpHandler {
    /// A php-cgi backend on this loopback port (ADR 0009).
    FastCgi(u16),
    /// PHP built into the web server (FrankenPHP).
    Embedded,
}

impl PhpHandler {
    fn fastcgi_port(handler: Option<Self>) -> Option<u16> {
        match handler {
            Some(Self::FastCgi(p)) => Some(p),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct HttpsConfig {
    pub port: u16,
    pub certificate: PathBuf,
    pub key: PathBuf,
}

/// Where a site's plain HTTP address redirects to (no trailing slash), when it has HTTPS.
///
/// Requests with `X-Forwarded-Host` are served instead: tunnels (`services::tunnels`) reach
/// the site over HTTP and already give visitors HTTPS at their own address. The redirect is a
/// 307, not a 301: browsers remember permanent ones, which would break the site once HTTPS is
/// turned off. `host` is the server's variable for the requested name, used when the site has
/// extra domains, so each one stays on its own address.
fn https_redirect_target(c: &SiteConfig<'_>, host: &str) -> Option<String> {
    let h = c.https.as_ref()?;
    let host = if c.aliases.is_empty() { c.domain } else { host };
    let url = https_url_for(host, i64::from(h.port));
    Some(url.trim_end_matches('/').to_owned())
}

/// What visitors see while the app behind a proxy site doesn't answer. It goes inside quotes
/// in three config formats, so: ASCII only, and no `"`, `{`, `}`, `$`, `%` or backslash.
fn waiting_page(domain: &str, port: u16, managed: bool) -> String {
    let what = if managed {
        "<p>Devluma starts it on the first visit, which can take a minute. This page reloads by itself.</p>\
         <p>Still waiting? You stopped the app yourself, or it could not start: see Services in Devluma.</p>"
            .to_owned()
    } else {
        format!(
            "<p>{domain} passes requests to port {port} on this computer, and nothing answers there yet.</p>\
             <p>Start your app. This page reloads by itself.</p>"
        )
    };
    format!(
        "<!doctype html><html lang='en'><head><meta charset='utf-8'>\
         <meta http-equiv='refresh' content='3'><title>Waiting for {domain}</title></head>\
         <body style='font-family:system-ui,sans-serif;max-width:36em;margin:15vh auto;padding:0 1em'>\
         <h1>Waiting for your app</h1>{what}</body></html>"
    )
}

pub fn render_config(c: &SiteConfig<'_>) -> String {
    match c.server {
        WebServerKind::Nginx => render_nginx(c),
        WebServerKind::Apache => render_apache(c),
        WebServerKind::Caddy | WebServerKind::Frankenphp => render_caddy(c),
    }
}

/// Caddy site blocks (ADR 0019). The `http://`/`https://` scheme pins each block to one
/// protocol, and with `auto_https off` Caddy never issues certificates or adds redirects.
fn render_caddy(c: &SiteConfig<'_>) -> String {
    let (site_id, domain) = (c.site_id, c.domain);
    let addresses = |scheme: &str, port: u16| {
        std::iter::once(domain)
            .chain(c.aliases.iter().map(String::as_str))
            .map(|name| format!("{scheme}://{name}:{port}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    // `devluma_php` (defined in the generated Caddyfile) is Caddy's php_fastcgi with the
    // Settings tab's timeout: `try_files {path} {path}/index.php index.php` (front controllers
    // such as Laravel's) and SCRIPT_FILENAME from the document root. FrankenPHP's is
    // `php_server`, which also serves static files, so no `file_server` follows it.
    let (php, files) = match c.php {
        Some(PhpHandler::FastCgi(p)) => (
            match c.debug_port {
                // Of two `vars`, the one with a matcher counts.
                Some(d) => format!(
                    "\t@devluma_debug {{\n\
                     \t\tnot header X-Forwarded-Host *\n\
                     \t\texpression `{{header.Cookie}}.matches(\"{DEBUG_COOKIE}\") || {{query}}.matches(\"{DEBUG_QUERY}\")`\n\
                     \t}}\n\
                     \tvars devluma_backend {LOOPBACK}:{p}\n\
                     \tvars @devluma_debug devluma_backend {LOOPBACK}:{d}\n\
                     \timport devluma_php {{vars.devluma_backend}}\n"
                ),
                None => format!("\timport devluma_php {LOOPBACK}:{p}\n"),
            },
            "\tfile_server\n",
        ),
        Some(PhpHandler::Embedded) => ("\timport devluma_php\n".to_owned(), ""),
        None => (String::new(), "\tfile_server\n"),
    };
    // Caddy gives the app the original Host and X-Forwarded-* by itself. Behind a tunnel the
    // public host and scheme are passed on instead of this server's own. A refused address is
    // skipped for 10 seconds, so an app that only listens on [::1] isn't slow.
    let (root, php, files) = match c.proxy_port {
        Some(p) => {
            let upstream = |extra: &str| {
                if c.octane {
                    // One address: nothing to skip, so it's found as soon as it has started.
                    return format!("{LOOPBACK}:{p} {{\n{extra}\t}}\n");
                }
                format!(
                    "{LOOPBACK}:{p} [::1]:{p} {{\n\
                     \t\tlb_policy first\n\
                     \t\tlb_retries 1\n\
                     \t\tfail_duration 10s\n{extra}\t}}\n"
                )
            };
            (
                String::new(),
                format!(
                    "\t@devluma_tunnel header X-Forwarded-Host *\n\
                     \treverse_proxy @devluma_tunnel {}\treverse_proxy {}",
                    upstream(
                        "\t\theader_up X-Devluma-Visitor 1\n\
                         \t\theader_up Host {header.X-Forwarded-Host}\n\
                         \t\theader_up X-Forwarded-Host {header.X-Forwarded-Host}\n\
                         \t\theader_up X-Forwarded-Proto {header.X-Forwarded-Proto}\n"
                    ),
                    upstream(""),
                ),
                format!(
                    "\thandle_errors 502 503 504 {{\n\
                     \t\theader {SITE_HEADER} \"{site_id}\"\n\
                     \t\theader Content-Type \"text/html; charset=utf-8\"\n\
                     \t\trespond \"{}\" 502\n\
                     \t}}\n",
                    waiting_page(domain, p, c.managed_app)
                ),
            )
        }
        None => (
            format!("\troot * \"{}\"\n", ng(c.document_root)),
            php,
            files.to_owned(),
        ),
    };
    let body = format!(
        "\timport devluma_settings\n\
         {root}\
         \theader {SITE_HEADER} \"{site_id}\"\n\
         {visitors}\
         \tlog {{\n\
         \t\toutput file \"{logs}/site-{site_id}.access.log\"\n\
         \t}}\n\
         {reverb}{php}\
         {files}",
        reverb = c.reverb_port.map_or_else(String::new, |p| format!(
            "\t@devluma_reverb {{\n\
             \t\tpath /app/*\n\
             \t\theader Connection *pgrade*\n\
             \t\theader Upgrade websocket\n\
             \t}}\n\
             \treverse_proxy @devluma_reverb {LOOPBACK}:{p}\n"
        )),
        logs = ng(&c.service_dir.join("logs")),
        visitors = visitor_rules(c),
    );
    let mut out = format!(
        "# Managed by Devluma for {domain} (site {site_id}). Regenerated whenever the site is applied.\n\
         {http} {{\n{redirect}{body}}}\n",
        http = addresses("http", c.http_port),
        redirect = https_redirect_target(c, "{host}")
            .map(|to| format!(
                "\t@devluma_plain not header X-Forwarded-Host *\n\tredir @devluma_plain {to}{{uri}} 307\n"
            ))
            .unwrap_or_default(),
    );
    if let Some(h) = &c.https {
        out.push_str(&format!(
            "{https} {{\n\
             \ttls \"{cert}\" \"{key}\"\n{body}}}\n",
            https = addresses("https", h.port),
            cert = ng(&h.certificate),
            key = ng(&h.key),
        ));
    }
    out
}

fn render_apache(c: &SiteConfig<'_>) -> String {
    let (site_id, domain) = (c.site_id, c.domain);
    let root = ng(c.document_root);
    let logs = ng(&c.service_dir.join("logs"));
    let mut body = format!(
        "  ServerName {domain}\n{aliases}\
         {files}\
         \x20 ErrorLog \"{logs}/site-{site_id}.error.log\"\n\
         \x20 CustomLog \"{logs}/site-{site_id}.access.log\" common\n\
         \x20 Header always set {SITE_HEADER} \"{site_id}\"\n{visitors}{reverb}",
        // `visitor_rules` has turned the rewrite engine on.
        reverb = c.reverb_port.map_or_else(String::new, |p| format!(
            "  RewriteCond %{{HTTP:Upgrade}} ^websocket$ [NC]\n\
             \x20 RewriteRule ^/(app/.+)$ ws://{LOOPBACK}:{p}/$1 [P,L]\n"
        )),
        visitors = visitor_rules(c),
        files = if c.proxy_port.is_some() {
            String::new()
        } else {
            format!(
                "  DocumentRoot \"{root}\"\n\
                 \x20 <Directory \"{root}\">\n\
                 \x20   Options FollowSymLinks\n\
                 \x20   AllowOverride All\n\
                 \x20   Require all granted\n\
                 \x20 </Directory>\n"
            )
        },
        aliases = if c.aliases.is_empty() {
            String::new()
        } else {
            format!("  ServerAlias {}\n", c.aliases.join(" "))
        },
    );
    let proxy = |scheme: &str| match c.proxy_port {
        // `localhost` is both 127.0.0.1 and [::1]: mod_proxy tries each address. retry=0, so
        // an app that was just started is found at once. The app gets the visitor's host and
        // scheme, or the tunnel's when there is one (see `APACHE_TUNNEL`).
        Some(p) => format!(
            "  ProxyPreserveHost On\n\
             \x20 ProxyAddHeaders Off\n\
             \x20 RequestHeader set X-Devluma-Visitor 1 env=DEVLUMA_PUBLIC_HOST\n\
             \x20 RequestHeader set X-Forwarded-For \"expr=%{{REMOTE_ADDR}}\"\n\
             \x20 RequestHeader setifempty X-Forwarded-Host \"expr=%{{HTTP_HOST}}\"\n\
             \x20 RequestHeader setifempty X-Forwarded-Proto \"{scheme}\"\n\
             \x20 ProxyPass \"/\" \"http://localhost:{p}/\" upgrade=websocket retry=0 timeout=3600\n\
             \x20 ErrorDocument 502 \"{page}\"\n\
             \x20 ErrorDocument 503 \"{page}\"\n\
             \x20 ErrorDocument 504 \"{page}\"\n",
            page = waiting_page(domain, p, c.managed_app),
        ),
        None => String::new(),
    };
    match PhpHandler::fastcgi_port(c.php) {
        _ if c.proxy_port.is_some() => {}
        // Verified against Apache Lounge 2.4.69 + php-cgi on Windows:
        // - trailing slash: Apache appends the script path, and "…:9001C:/…" isn't an address;
        // - GENERIC: php-cgi isn't PHP-FPM;
        // - Apache then sends SCRIPT_FILENAME as "/C:/…", which PHP can't open ("No input
        //   file specified"), so the leading slash is removed.
        Some(p) => body.push_str(&format!(
            "  DirectoryIndex index.php index.html index.htm\n\
             \x20 <FilesMatch \"\\.php$\">\n\
             \x20   SetHandler \"proxy:fcgi://{LOOPBACK}:{p}/\"\n\
             {debug}  </FilesMatch>\n\
             \x20 ProxyFCGIBackendType GENERIC\n\
             \x20 ProxyFCGISetEnvIf \"reqenv('SCRIPT_FILENAME') =~ m#^/([A-Za-z]:/.*)$#\" SCRIPT_FILENAME \"$1\"\n",
            debug = c.debug_port.map_or_else(String::new, |d| format!(
                // Not the other way round: Apache ignores <FilesMatch> inside <If>.
                "    <If \"-z %{{HTTP:X-Forwarded-Host}} && (%{{HTTP_COOKIE}} =~ m#{DEBUG_COOKIE}# || %{{QUERY_STRING}} =~ m#{DEBUG_QUERY}#)\">\n\
                 \x20     SetHandler \"proxy:fcgi://{LOOPBACK}:{d}/\"\n\
                 \x20   </If>\n"
            )),
        )),
        None => body.push_str("  DirectoryIndex index.html index.htm\n"),
    }
    let mut out = format!(
        "# Managed by Devluma for {domain} (site {site_id}). Regenerated whenever the site is applied.\n\
         <VirtualHost {LOOPBACK}:{port}>\n{redirect}{body}{proxy}</VirtualHost>\n",
        port = c.http_port,
        proxy = proxy("http"),
        redirect = https_redirect_target(c, "%{SERVER_NAME}")
            .map(|to| format!(
                "  RewriteEngine On\n\
                 \x20 RewriteCond %{{HTTP:X-Forwarded-Host}} ^$\n\
                 \x20 RewriteRule ^ {to}%{{REQUEST_URI}} [R=307,L]\n"
            ))
            .unwrap_or_default(),
    );
    if let Some(h) = &c.https {
        // Every HTTPS site on this port declares the Listen; the Define makes only the first
        // one count (Apache refuses duplicate Listen directives).
        out.push_str(&format!(
            "<IfDefine !devluma_https_{port}>\n\
             \x20 Define devluma_https_{port}\n\
             \x20 Listen {LOOPBACK}:{port} https\n\
             </IfDefine>\n\
             <VirtualHost {LOOPBACK}:{port}>\n\
             \x20 SSLEngine on\n\
             \x20 SSLCertificateFile \"{cert}\"\n\
             \x20 SSLCertificateKeyFile \"{key}\"\n{body}{proxy}</VirtualHost>\n",
            proxy = proxy("https"),
            port = h.port,
            cert = ng(&h.certificate),
            key = ng(&h.key),
        ));
    }
    out
}

/// Passes a request on to the app of a proxy site.
fn nginx_pass(site_id: &str) -> String {
    format!(
        "    proxy_pass http://devluma_{site_id};\n\
         \x20   proxy_http_version 1.1;\n\
         \x20   proxy_set_header Host $devluma_host;\n\
         \x20   proxy_set_header Upgrade $http_upgrade;\n\
         \x20   proxy_set_header Connection $devluma_connection;\n\
         \x20   proxy_set_header X-Forwarded-For $remote_addr;\n\
         \x20   proxy_set_header X-Forwarded-Host $devluma_host;\n\
         \x20   proxy_set_header X-Devluma-Visitor $http_x_forwarded_host;\n\
         \x20   proxy_set_header X-Forwarded-Proto $devluma_proto;\n\
         \x20   proxy_buffering off;\n\
         \x20   proxy_read_timeout 3600s;\n\
         \x20   proxy_send_timeout 3600s;\n"
    )
}

/// The part of a proxy site's server block that passes requests on, WebSockets included (hot
/// reload), and shows Devluma's page while the app doesn't answer.
fn nginx_proxy(site_id: &str, page: &str) -> String {
    format!(
        "  set $devluma_host $http_host;\n\
         \x20 if ($http_x_forwarded_host != \"\") {{\n\
         \x20   set $devluma_host $http_x_forwarded_host;\n\
         \x20 }}\n\
         \x20 set $devluma_proto $scheme;\n\
         \x20 if ($http_x_forwarded_proto != \"\") {{\n\
         \x20   set $devluma_proto $http_x_forwarded_proto;\n\
         \x20 }}\n\
         \x20 set $devluma_connection \"\";\n\
         \x20 if ($http_upgrade != \"\") {{\n\
         \x20   set $devluma_connection upgrade;\n\
         \x20 }}\n\
         \x20 location / {{\n\
         {pass}\
         \x20 }}\n\
         \x20 error_page 502 503 504 @devluma_waiting;\n\
         \x20 location @devluma_waiting {{\n\
         \x20   default_type text/html;\n\
         \x20   return 502 \"{page}\";\n\
         \x20 }}\n",
        pass = nginx_pass(site_id),
    )
}

fn render_nginx(c: &SiteConfig<'_>) -> String {
    let (site_id, domain) = (c.site_id, c.domain);
    let mut body = format!(
        "  server_name {names};\n\
         {root}\
         \x20 access_log logs/site-{site_id}.access.log;\n\
         \x20 error_log logs/site-{site_id}.error.log;\n\
         \x20 add_header {SITE_HEADER} \"{site_id}\" always;\n{visitors}",
        visitors = visitor_rules(c),
        names = std::iter::once(domain)
            .chain(c.aliases.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" "),
        root = if c.proxy_port.is_some() {
            String::new()
        } else {
            format!("  root \"{}\";\n", ng(c.document_root))
        },
    );
    if let Some(p) = c.proxy_port {
        body.push_str(&nginx_proxy(
            site_id,
            &waiting_page(domain, p, c.managed_app),
        ));
    }
    if let Some(p) = c.reverb_port {
        // Other requests under /app/ are the app's own pages.
        body.push_str(&format!(
            "  location /app/ {{\n\
             \x20   error_page 418 = @devluma_reverb;\n\
             \x20   if ($http_upgrade ~* \"^websocket$\") {{\n\
             \x20     return 418;\n\
             \x20   }}\n\
              {pages}\
             \x20 }}\n\
             \x20 location @devluma_reverb {{\n\
             \x20   proxy_pass http://{LOOPBACK}:{p};\n\
             \x20   proxy_http_version 1.1;\n\
             \x20   proxy_set_header Host $http_host;\n\
             \x20   proxy_set_header Upgrade $http_upgrade;\n\
             \x20   proxy_set_header Connection upgrade;\n\
             \x20   proxy_read_timeout 3600s;\n\
             \x20   proxy_send_timeout 3600s;\n\
             \x20 }}\n",
            pages = if c.proxy_port.is_some() {
                nginx_pass(site_id)
            } else {
                "    try_files $uri $uri/ /index.php?$query_string;\n".to_owned()
            },
        ));
    }
    match PhpHandler::fastcgi_port(c.php) {
        _ if c.proxy_port.is_some() => {}
        // Tunnels (ngrok, `services::tunnels`) forward with this site's Host header and send the
        // public host and scheme as X-Forwarded-*; PHP gets those back so apps link to the
        // public URL. Requests without the headers are unchanged. The explicit HTTP_HOST param
        // replaces the one nginx would pass from the header; HTTPS comes after
        // fastcgi_params' `$https if_not_empty`, so the later value counts.
        Some(p) => body.push_str(&format!(
            "  set $devluma_host $http_host;\n\
             \x20 if ($http_x_forwarded_host != \"\") {{\n\
             \x20   set $devluma_host $http_x_forwarded_host;\n\
             \x20 }}\n\
             \x20 set $devluma_https $https;\n\
             \x20 if ($http_x_forwarded_proto = \"https\") {{\n\
             \x20   set $devluma_https on;\n\
             \x20 }}\n\
{debug}\
             \x20 index index.php index.html index.htm;\n\
             \x20 location / {{\n\
             \x20   try_files $uri $uri/ /index.php?$query_string;\n\
             \x20 }}\n\
             \x20 location ~ \\.php$ {{\n\
             \x20   try_files $uri =404;\n\
             \x20   fastcgi_pass {backend};\n\
             \x20   fastcgi_index index.php;\n\
             \x20   include \"{params}\";\n\
             \x20   fastcgi_param SCRIPT_FILENAME $document_root$fastcgi_script_name;\n\
             \x20   fastcgi_param HTTP_HOST $devluma_host;\n\
             \x20   fastcgi_param HTTPS $devluma_https if_not_empty;\n\
             \x20   fastcgi_param APP_DEBUG $devluma_debug if_not_empty;\n\
             \x20 }}\n",
            params = ng(&c.web_install.join("conf").join("fastcgi_params")),
            backend = match c.debug_port {
                Some(_) => "$devluma_backend".to_owned(),
                None => format!("{LOOPBACK}:{p}"),
            },
            debug = c.debug_port.map_or_else(String::new, |d| format!(
                "  set $devluma_backend {LOOPBACK}:{p};\n\
                 \x20 if ($http_cookie ~ \"{DEBUG_COOKIE}\") {{\n\
                 \x20   set $devluma_backend {LOOPBACK}:{d};\n\
                 \x20 }}\n\
                 \x20 if ($args ~ \"{DEBUG_QUERY}\") {{\n\
                 \x20   set $devluma_backend {LOOPBACK}:{d};\n\
                 \x20 }}\n\
                 \x20 if ($http_x_forwarded_host != \"\") {{\n\
                 \x20   set $devluma_backend {LOOPBACK}:{p};\n\
                 \x20 }}\n"
            )),
        )),
        None => body.push_str("  index index.html index.htm;\n"),
    }
    let mut out = format!(
        "# Managed by Devluma for {domain} (site {site_id}). Regenerated whenever the site is applied.\n\
         {upstream}server {{\n\
         \x20 listen {LOOPBACK}:{port};\n{redirect}{body}}}\n",
        port = c.http_port,
        // The app may listen on 127.0.0.1 or only on [::1] (Vite does). An address that refused
        // is skipped for 5 seconds, so it doesn't slow down every request.
        upstream = c
            .proxy_port
            .map(|p| format!(
                "upstream devluma_{site_id} {{\n\
                 {servers}\
                 }}\n",
                // nginx never skips the only server of a group.
                servers = if c.octane {
                    format!("  server {LOOPBACK}:{p};\n")
                } else {
                    format!(
                        "  server {LOOPBACK}:{p} fail_timeout=5s;\n\
                         \x20 server [::1]:{p} backup fail_timeout=5s;\n"
                    )
                }
            ))
            .unwrap_or_default(),
        redirect = https_redirect_target(c, "$host")
            .map(|to| format!(
                "  if ($http_x_forwarded_host = \"\") {{\n\
                 \x20   return 307 {to}$request_uri;\n\
                 \x20 }}\n"
            ))
            .unwrap_or_default(),
    );
    if let Some(h) = &c.https {
        out.push_str(&format!(
            "server {{\n\
             \x20 listen {LOOPBACK}:{port} ssl;\n\
             \x20 ssl_certificate \"{cert}\";\n\
             \x20 ssl_certificate_key \"{key}\";\n{body}}}\n",
            port = h.port,
            cert = ng(&h.certificate),
            key = ng(&h.key),
        ));
    }
    out
}

/// Document roots go into nginx config inside quotes: refuse anything that could escape them
/// or be interpreted as a variable.
fn check_document_root(project_root: &Path, input: &Path) -> Result<PathBuf, Failure> {
    let s = input.to_string_lossy();
    if s.chars()
        .any(|c| c.is_control() || matches!(c, '"' | '$' | '{' | '}' | ';'))
    {
        return Err(failure(
            ErrorCode::ValidationError,
            "The document root contains characters that can't be used in a web server config (\" $ { } ;).",
        ));
    }
    if !input.is_dir() {
        return Err(failure(
            ErrorCode::ValidationError,
            format!("{} isn't an existing folder.", input.display()),
        ));
    }
    pathpolicy::ensure_within(project_root, input).map_err(|_| {
        failure(
            ErrorCode::ValidationError,
            "The document root must be inside the project folder.",
        )
    })?;
    Ok(input.to_path_buf())
}

/// A proxy target must be an app's port, never the web server's own: that would loop.
fn check_proxy_port(target: u16, web: &ServiceInstance) -> Result<(), Failure> {
    let message = if target == 0 {
        "Choose the port your app listens on (1 to 65535).".to_owned()
    } else if [web.port, web.admin_port].contains(&Some(i64::from(target))) {
        format!(
            "Port {target} is {}'s own port. Choose the port your app listens on.",
            web.instance_name
        )
    } else {
        return Ok(());
    };
    Err(failure(ErrorCode::ValidationError, message))
}

impl SiteService {
    pub fn new(
        db: Arc<Database>,
        paths: DataPaths,
        supervisor: Arc<Supervisor>,
        hosts: Arc<HostsService>,
        certificates: Arc<CertificateService>,
        progress: Arc<dyn ProgressSink>,
    ) -> Arc<Self> {
        Arc::new(Self {
            db,
            paths,
            supervisor,
            hosts,
            certificates,
            progress,
        })
    }

    /// HTTPS port for a site on `web`: shared with the server's other HTTPS sites, else the
    /// one chosen in Settings, else 443 (when HTTP is on 80) or 8443. A new port must be free.
    fn https_port(&self, web: &ServiceInstance) -> Result<u16, Failure> {
        self.https_port_for(Some(&web.id), web.port)
    }

    /// `web_id` is `None` for a web server that will be created on `http_port`.
    pub(crate) fn https_port_for(
        &self,
        web_id: Option<&str>,
        http_port: Option<i64>,
    ) -> Result<u16, Failure> {
        let (all, preferred) = self
            .db
            .read(|c| Ok((sites::list(c)?, super::preferences::load(c)?.https_port)))
            .map_err(|e| failure(ErrorCode::Internal, e.to_string()))?;
        if let Some(p) = all
            .iter()
            .filter(|s| Some(s.web_server_service_id.as_str()) == web_id && s.ssl_enabled)
            .find_map(|s| s.https_port)
            .and_then(|p| u16::try_from(p).ok())
        {
            return Ok(p);
        }
        let port = preferred.unwrap_or(if http_port == Some(80) { 443 } else { 8443 });
        if http_port == Some(i64::from(port)) {
            return Err(failure(
                ErrorCode::ValidationError,
                format!(
                    "The HTTPS port in Settings ({port}) is the web server's HTTP port. Choose another HTTPS port."
                ),
            ));
        }
        // Another Devluma web server serving HTTPS on it is fine: the two take turns.
        if let Some(who) = self.supervisor.foreign_port_user(port) {
            return Err(failure(
                ErrorCode::PortInUse,
                format!(
                    "HTTPS port {port} is already used by {who}. Stop it or use a web server on another port."
                ),
            ));
        }
        Ok(port)
    }

    fn web_server(&self, id: &str) -> Result<ServiceInstance, Failure> {
        let svc = self.supervisor.service(id)?;
        if WebServerKind::of(&svc).is_none() {
            return Err(failure(
                ErrorCode::ValidationError,
                "Sites need a web server service (Nginx, Apache, Caddy or FrankenPHP).",
            ));
        }
        Ok(svc)
    }

    fn node_app(&self, site_id: &str) -> Option<(ServiceInstance, String)> {
        self.db
            .read(|c| super::supervisor::node_app::for_site(c, site_id))
            .ok()
            .flatten()
    }

    fn octane(&self, site_id: &str) -> Option<ServiceInstance> {
        self.db
            .read(|c| super::supervisor::octane::for_site(c, site_id))
            .ok()
            .flatten()
    }

    /// FrankenPHP for the project's Octane.
    fn octane_choice(&self, project: &projects::Project) -> Result<OctaneChoice, Failure> {
        let invalid = |m: String| failure(ErrorCode::ValidationError, m);
        if !super::supervisor::octane::installed_in(Path::new(&project.root_path)) {
            return Err(invalid(format!(
                "Laravel Octane isn't installed in {}. Run composer require laravel/octane in its terminal first.",
                project.name
            )));
        }
        let inst = self
            .db
            .read(installations::list)
            .map_err(|e| failure(ErrorCode::Internal, e.to_string()))?
            .into_iter()
            .find(|i| {
                i.package_id == "frankenphp" && i.status == installations::InstallStatus::Installed
            })
            .ok_or_else(|| {
                invalid(
                    "Octane runs on FrankenPHP. Add FrankenPHP on the Services page first.".into(),
                )
            })?;
        Ok(OctaneChoice {
            php_version: super::frankenphp::php_version(&inst).unwrap_or_default(),
            installation_id: inst.id,
        })
    }

    fn reverb(&self, site_id: &str) -> Option<ServiceInstance> {
        self.db
            .read(|c| super::supervisor::reverb::for_site(c, site_id))
            .ok()
            .flatten()
    }

    /// The project's Node.js and script for a site's app.
    fn node_choice(
        &self,
        project: &projects::Project,
        script: &str,
    ) -> Result<NodeChoice, Failure> {
        let invalid = |m: String| failure(ErrorCode::ValidationError, m);
        let command = super::supervisor::node_app::scripts(Path::new(&project.root_path))
            .remove(script)
            .ok_or_else(|| {
                invalid(format!(
                    "{}'s package.json has no \"{script}\" script.",
                    project.name
                ))
            })?;
        let sel = self
            .db
            .read(|c| super::runtime::effective(c, Some(&project.id), "node"))
            .map_err(|e| failure(ErrorCode::Internal, e.to_string()))?
            .ok_or_else(|| {
                invalid(format!(
                    "{} has no Node.js version: install one on the Runtimes page or choose one for the project.",
                    project.name
                ))
            })?;
        Ok(NodeChoice {
            installation_id: sel.installation_id,
            version: sel.version,
            script: script.to_owned(),
            command,
        })
    }

    fn config_path(&self, web_id: &str, site_id: &str) -> PathBuf {
        self.supervisor
            .service_dir(web_id)
            .join("sites")
            .join(format!("{site_id}.conf"))
    }

    /// Everything the apply would do, computed without changing anything.
    pub fn preview(&self, req: &SiteRequest) -> Result<SitePlan, Failure> {
        let db_fail = |e: DbError| {
            let i = IpcError::from(e);
            failure(i.code, i.message)
        };
        let project = self
            .db
            .read(|c| projects::get(c, &req.project_id))
            .map_err(db_fail)?;
        let domain =
            domain_name::check(&req.domain).map_err(|m| failure(ErrorCode::ValidationError, m))?;
        let site_id = req.site_id.clone().unwrap_or_else(new_id);
        if let Some(other) = self
            .db
            .read(|c| sites::find_by_domain(c, &domain.normalized))
            .map_err(db_fail)?
            && other.id != site_id
        {
            return Err(failure(
                ErrorCode::ValidationError,
                format!("{} is already used by another site.", domain.normalized),
            ));
        }

        let mut aliases: Vec<String> = Vec::new();
        let mut alias_warnings = Vec::new();
        for given in req
            .aliases
            .iter()
            .map(|a| a.trim())
            .filter(|a| !a.is_empty())
        {
            let full = if given.contains('.') {
                given.to_owned()
            } else {
                format!("{given}.{}", domain.normalized)
            };
            let check = domain_name::check(&full)
                .map_err(|m| failure(ErrorCode::ValidationError, format!("{given}: {m}")))?;
            let name = check.normalized;
            if name == domain.normalized || aliases.contains(&name) {
                continue;
            }
            if let Some(other) = self
                .db
                .read(|c| sites::find_by_domain(c, &name))
                .map_err(db_fail)?
                && other.id != site_id
            {
                return Err(failure(
                    ErrorCode::ValidationError,
                    format!("{name} is already used by another site ({}).", other.domain),
                ));
            }
            alias_warnings.extend(check.warnings);
            aliases.push(name);
        }
        let names: Vec<String> = std::iter::once(domain.normalized.clone())
            .chain(aliases.iter().cloned())
            .collect();

        let web = self.web_server(&req.web_server_service_id)?;
        let port = web
            .port
            .and_then(|p| u16::try_from(p).ok())
            .ok_or_else(|| failure(ErrorCode::ValidationError, "The web server has no port."))?;
        let server = WebServerKind::of(&web).unwrap_or(WebServerKind::Nginx);
        let service_dir = self.supervisor.service_dir(&web.id);
        let web_inst = self
            .db
            .read(|c| installations::get(c, &web.package_installation_id))
            .map_err(db_fail)?;
        let web_install = PathBuf::from(&web_inst.install_path);

        let project_root = PathBuf::from(&project.root_path);
        let node = match &req.node_script {
            Some(script) => Some(self.node_choice(&project, script)?),
            None => None,
        };
        let octane = if req.octane && node.is_none() {
            Some(self.octane_choice(&project)?)
        } else {
            None
        };
        let proxy_port = match (&node, &octane) {
            (Some(_), _) => Some(self.supervisor.node_app_port(&site_id)?),
            (_, Some(_)) => Some(self.supervisor.octane_port(&site_id)?),
            _ => req.proxy_port,
        };
        if let Some(target) = proxy_port {
            check_proxy_port(target, &web)?;
        }
        // A proxy site serves no files; its row keeps the project folder.
        let given = match proxy_port {
            Some(_) => Some(project.root_path.clone()),
            None => req.document_root.clone(),
        };
        let docroot_input = given
            .as_ref()
            .filter(|d| !d.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(super::projects::detect(&project_root).suggested_document_root)
            });
        let document_root = check_document_root(&project_root, &docroot_input)?;

        let php = if proxy_port.is_some() {
            None
        } else if req.use_php && server == WebServerKind::Frankenphp {
            // FrankenPHP runs its own PHP: no backend, no project pin.
            Some(PhpChoice {
                installation_id: web_inst.id.clone(),
                version: super::frankenphp::php_version(&web_inst).unwrap_or_default(),
                port: 0,
                debug_port: None,
                embedded: true,
            })
        } else if req.use_php {
            let sel = self
                .db
                .read(|c| super::runtime::effective(c, Some(&project.id), "php"))
                .map_err(db_fail)?
                .ok_or_else(|| {
                    failure(
                        ErrorCode::ValidationError,
                        format!(
                            "{} has no PHP version: pin one on the Projects page or make a version the default.",
                            project.name
                        ),
                    )
                })?;
            let port = self
                .supervisor
                .php_backend_port(&sel.installation_id, false)?;
            let debug_port = if super::debugging::is_on(Path::new(&sel.install_path)) {
                Some(
                    self.supervisor
                        .php_backend_port(&sel.installation_id, true)?,
                )
            } else {
                None
            };
            Some(PhpChoice {
                installation_id: sel.installation_id,
                version: sel.version,
                port,
                debug_port,
                embedded: false,
            })
        } else {
            None
        };

        let reverb = if req.reverb && (php.is_some() || octane.is_some()) {
            if !super::supervisor::reverb::installed_in(&project_root) {
                return Err(failure(
                    ErrorCode::ValidationError,
                    format!(
                        "Laravel Reverb isn't installed in {}. Run php artisan install:broadcasting --reverb in its terminal first.",
                        project.name
                    ),
                ));
            }
            // The project's own PHP, also when FrankenPHP serves the site.
            let sel = self
                .db
                .read(|c| super::runtime::effective(c, Some(&project.id), "php"))
                .map_err(db_fail)?
                .ok_or_else(|| {
                    failure(
                        ErrorCode::ValidationError,
                        "Reverb needs a PHP version for this project. Install or choose one first.",
                    )
                })?;
            Some(ReverbChoice {
                php_installation_id: sel.installation_id,
                port: self.supervisor.reverb_port(&site_id)?,
            })
        } else {
            None
        };

        let https = if req.https {
            CertificateService::check_domains(&names)?;
            let https_port = self.https_port(&web)?;
            let existing = self.certificates.find_for_domains(&names)?;
            let ca = self.certificates.ca()?;
            Some((
                HttpsPlan {
                    port: https_port,
                    url: if https_port == 443 {
                        format!("https://{}/", domain.normalized)
                    } else {
                        format!("https://{}:{https_port}/", domain.normalized)
                    },
                    certificate_id: existing.as_ref().map(|c| c.id.clone()),
                    ca_trusted: ca
                        .as_ref()
                        .is_some_and(|c| self.certificates.ca_trusted_now(c)),
                    ca_exists: ca.is_some(),
                },
                existing,
            ))
        } else {
            None
        };
        if let (Some(target), Some((h, _))) = (proxy_port, &https)
            && h.port == target
        {
            return Err(failure(
                ErrorCode::ValidationError,
                format!(
                    "Port {target} is the site's own HTTPS port. Choose the port your app listens on."
                ),
            ));
        }
        // Until a certificate exists, the preview shows where it will be written.
        let https_config = https.as_ref().map(|(h, existing)| {
            let (certificate, key) = match existing {
                Some(c) => (
                    PathBuf::from(&c.certificate_path),
                    PathBuf::from(&c.private_key_path),
                ),
                None => {
                    let dir = self
                        .paths
                        .root
                        .join("certificates")
                        .join("(issued on apply)");
                    (dir.join("cert.pem"), dir.join("key.pem"))
                }
            };
            HttpsConfig {
                port: h.port,
                certificate,
                key,
            }
        });

        let config_path = self.config_path(&web.id, &site_id);
        let config_text = render_config(&SiteConfig {
            site_id: &site_id,
            domain: &domain.normalized,
            aliases: &aliases,
            http_port: port,
            document_root: &document_root,
            server,
            web_install: &web_install,
            service_dir: &service_dir,
            php: php.as_ref().map(PhpChoice::handler),
            proxy_port,
            https: https_config,
            visitor_errors: self.visitor_errors(&site_id)?,
            debug_port: php.as_ref().and_then(|p| p.debug_port),
            managed_app: req.node_script.is_some(),
            reverb_port: reverb.as_ref().map(|r| r.port),
            octane: octane.is_some(),
        });
        let current = std::fs::read_to_string(&config_path).unwrap_or_default();
        let config_diff =
            crate::domain::hosts::diff(&current, &config_text, &config_path.display().to_string());

        // Entries of names the site no longer has go out in the same change.
        let previous = req
            .site_id
            .as_ref()
            .and_then(|id| self.db.read(|c| sites::get(c, id)).ok());
        let old_entry: Vec<String> = previous
            .as_ref()
            .filter(|p| p.hosts_managed && !req.hosts_by_caller)
            .map(Site::names)
            .unwrap_or_default()
            .into_iter()
            .filter(|old| !names.contains(old))
            .collect();
        let add: Vec<ManagedEntry> = if req.manage_hosts && !req.hosts_by_caller {
            names
                .iter()
                .map(|name| ManagedEntry {
                    ip: LOOPBACK.into(),
                    domain: name.clone(),
                })
                .collect()
        } else {
            Vec::new()
        };
        let hosts = if add.is_empty() && old_entry.is_empty() {
            None
        } else {
            Some(self.hosts.plan_change(&add, &old_entry)?)
        };

        let mut warnings = domain.warnings.clone();
        warnings.extend(alias_warnings);
        warnings.dedup();
        if let Some(p) = php.as_ref().filter(|p| p.embedded) {
            warnings.push(format!(
                "{} serves PHP {} itself; {}'s PHP version pin doesn't apply to this site.",
                web.instance_name, p.version, project.name
            ));
        }
        let running = matches!(
            web.observed_state,
            crate::domain::service::ServiceState::Running
                | crate::domain::service::ServiceState::Degraded
        );
        if !running {
            warnings.push(format!(
                "{} isn't running; start it to serve the site.",
                web.instance_name
            ));
        }
        if let Some(old) = previous.as_ref().filter(|p| p.domain != domain.normalized) {
            warnings.push(format!(
                "{} is renamed to {}; the old address stops working.",
                old.domain, domain.normalized
            ));
        }
        if !req.manage_hosts && !req.hosts_by_caller {
            warnings.push(format!(
                "Without a hosts entry, {} only resolves if you add it yourself.",
                names.join(", ")
            ));
        }
        Ok(SitePlan {
            url: url_for(&domain.normalized, i64::from(port)),
            site_id,
            domain,
            aliases,
            proxy_port,
            document_root: document_root.display().to_string(),
            config_path: config_path.display().to_string(),
            config_text,
            config_diff,
            php,
            node,
            reverb,
            octane,
            https: https.map(|(h, _)| h),
            hosts,
            web_server_running: running,
            warnings,
        })
    }

    /// Starts the journaled apply; returns the operation id.
    pub fn apply(
        self: &Arc<Self>,
        req: SiteRequest,
    ) -> Result<(String, tauri::async_runtime::JoinHandle<()>), IpcError> {
        let plan = self
            .preview(&req)
            .map_err(|f| IpcError::new(f.code, f.message, true))?;
        if let (Some(expected), Some(h)) = (&req.expected_hosts_sha256, &plan.hosts)
            && expected != &h.sha256_before
        {
            return Err(IpcError::new(
                ErrorCode::ValidationError,
                "The hosts file changed since the preview. Review the change again.",
                true,
            ));
        }
        let journal = Journal::new(&self.db, self.progress.as_ref());
        let op = journal.start(&NewOperation {
            operation_type: "apply_site",
            target_type: Some("site"),
            target_id: Some(&plan.site_id),
        })?;
        let (me, op_id) = (Arc::clone(self), op.id.clone());
        let handle = tauri::async_runtime::spawn_blocking(move || {
            let journal = Journal::new(&me.db, me.progress.as_ref());
            let _ = journal.running(&op_id);
            let _ = match me.do_apply(&op_id, &req, plan) {
                Ok(()) => journal.succeed(&op_id).map(|_| ()),
                Err(f) => journal.fail(&op_id, f.code, &f.message).map(|_| ()),
            };
        });
        Ok((op.id, handle))
    }

    fn do_apply(
        self: &Arc<Self>,
        op: &str,
        req: &SiteRequest,
        mut plan: SitePlan,
    ) -> Result<(), Failure> {
        let journal = Journal::new(&self.db, self.progress.as_ref());
        let db_fail = |e: DbError| {
            let i = IpcError::from(e);
            failure(i.code, i.message)
        };

        // 1. PHP backend and certificate (created on demand), then the final config.
        let web = self.web_server(&req.web_server_service_id)?;
        let server = WebServerKind::of(&web).unwrap_or(WebServerKind::Nginx);
        let service_dir = self.supervisor.service_dir(&web.id);
        let web_install = PathBuf::from(
            self.db
                .read(|c| installations::get(c, &web.package_installation_id))
                .map_err(db_fail)?
                .install_path,
        );
        if let Some(php) = plan.php.as_mut().filter(|p| !p.embedded) {
            let _ = journal.progress(op, "Starting the PHP backend", None, None);
            let backend = self
                .supervisor
                .ensure_php_backend(&php.installation_id, op, false)?;
            php.port = backend
                .port
                .and_then(|p| u16::try_from(p).ok())
                .unwrap_or(php.port);
            if php.debug_port.is_some() {
                php.debug_port = self
                    .supervisor
                    .ensure_php_backend(&php.installation_id, op, true)?
                    .port
                    .and_then(|p| u16::try_from(p).ok());
            }
        }
        let certificate = match &plan.https {
            Some(_) => {
                let _ = journal.progress(op, "Preparing the certificate", None, None);
                let names: Vec<String> = std::iter::once(&plan.domain.normalized)
                    .chain(&plan.aliases)
                    .cloned()
                    .collect();
                Some(self.certificates.for_domains(&names)?)
            }
            None => None,
        };
        plan.config_text = render_config(&SiteConfig {
            site_id: &plan.site_id,
            domain: &plan.domain.normalized,
            aliases: &plan.aliases,
            http_port: web.port.and_then(|p| u16::try_from(p).ok()).unwrap_or(80),
            document_root: Path::new(&plan.document_root),
            server,
            web_install: &web_install,
            service_dir: &service_dir,
            php: plan.php.as_ref().map(PhpChoice::handler),
            debug_port: plan.php.as_ref().and_then(|p| p.debug_port),
            proxy_port: plan.proxy_port,
            https: plan
                .https
                .as_ref()
                .zip(certificate.as_ref())
                .map(|(h, c)| HttpsConfig {
                    port: h.port,
                    certificate: PathBuf::from(&c.certificate_path),
                    key: PathBuf::from(&c.private_key_path),
                }),
            visitor_errors: self.visitor_errors(&plan.site_id)?,
            managed_app: plan.node.is_some(),
            reverb_port: plan.reverb.as_ref().map(|r| r.port),
            octane: plan.octane.is_some(),
        });

        // 2. Config: backup → write → nginx -t → reload; any failure restores the previous file.
        let _ = journal.progress(
            op,
            "Writing and validating the site configuration",
            None,
            None,
        );
        let config_path = PathBuf::from(&plan.config_path);
        let previous = std::fs::read_to_string(&config_path).ok();
        let restore = |prev: &Option<String>| match prev {
            Some(text) => {
                let _ = std::fs::write(&config_path, text);
            }
            None => {
                let _ = std::fs::remove_file(&config_path);
            }
        };
        if let Some(prev) = &previous
            && prev != &plan.config_text
        {
            let dir = self.paths.backups.join("sites");
            let _ = std::fs::create_dir_all(&dir);
            let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%S%3fZ");
            std::fs::write(dir.join(format!("{}-{stamp}.conf", plan.site_id)), prev).map_err(
                |e| {
                    failure(
                        ErrorCode::Internal,
                        format!("Could not back up the previous site config: {e}"),
                    )
                },
            )?;
        }
        if let Some(dir) = config_path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| failure(ErrorCode::Internal, e.to_string()))?;
        }
        // Devluma's files for sites that no longer exist (e.g. left by removing a project
        // in 0.6.14 and earlier) would clash with this domain: back them up and take them
        // out; a failure below puts them back.
        let orphans = self.take_orphaned_site_files(&config_path, &plan.site_id)?;
        let restore = |prev: &Option<String>| {
            restore(prev);
            for (path, text) in &orphans {
                let _ = std::fs::write(path, text);
            }
        };
        if !orphans.is_empty() {
            let _ = journal.event(
                op,
                EventLevel::Info,
                &format!(
                    "Removed {} leftover site configuration file(s) of removed sites (backed up)",
                    orphans.len()
                ),
                &serde_json::json!({}),
            );
        }
        // Temp name doesn't match `sites/*.conf`, so nginx never reads a half-written file.
        let tmp = config_path.with_extension("conf.devluma-tmp");
        std::fs::write(&tmp, &plan.config_text)
            .and_then(|_| std::fs::rename(&tmp, &config_path))
            .map_err(|e| {
                failure(
                    ErrorCode::Internal,
                    format!("Could not write the site config: {e}"),
                )
            })?;
        if let Err(f) = self.supervisor.validate_config(&req.web_server_service_id) {
            restore(&previous);
            return Err(failure(
                f.code,
                format!("{} The previous configuration was kept.", f.message),
            ));
        }
        match self
            .supervisor
            .reload_if_running(&req.web_server_service_id)
        {
            Ok(true) => {
                let _ = journal.event(
                    op,
                    EventLevel::Info,
                    "Web server reloaded",
                    &serde_json::json!({}),
                );
            }
            Ok(false) => {}
            Err(f) => {
                restore(&previous);
                let _ = self
                    .supervisor
                    .reload_if_running(&req.web_server_service_id);
                return Err(failure(
                    f.code,
                    format!("{} The previous configuration was restored.", f.message),
                ));
            }
        }

        // 3. Save the site (config is live from here on).
        let mut site = Site {
            id: plan.site_id.clone(),
            project_id: req.project_id.clone(),
            domain: plan.domain.normalized.clone(),
            document_root: plan.document_root.clone(),
            web_server_service_id: web.id.clone(),
            php_installation_id: plan.php.as_ref().map(|p| p.installation_id.clone()),
            http_port: web.port.unwrap_or(80),
            https_port: plan.https.as_ref().map(|h| i64::from(h.port)),
            ssl_enabled: plan.https.is_some(),
            config_path: plan.config_path.clone(),
            config_hash: Some(crate::platform::hosts_file::sha256_hex(
                plan.config_text.as_bytes(),
            )),
            status: "active".into(),
            hosts_managed: false,
            aliases: plan.aliases.clone(),
            proxy_port: plan.proxy_port.map(i64::from),
            created_at: String::new(),
            updated_at: String::new(),
        };
        let previous = self.db.read(|c| sites::get(c, &site.id)).ok();
        // After a rename, the new name is only in the hosts file once step 4 has put it there.
        let renamed = previous.as_ref().is_some_and(|p| p.domain != site.domain);
        site.hosts_managed = previous
            .as_ref()
            .is_some_and(|p| p.hosts_managed && (!renamed || req.hosts_by_caller));
        self.db
            .write(|c| {
                let saved = sites::upsert(c, &site)?;
                match &certificate {
                    Some(cert) => certs::bind(c, &saved.id, &cert.id)?,
                    None => certs::unbind_site(c, &saved.id)?,
                }
                Ok(saved)
            })
            .map_err(db_fail)?;

        // 4. Hosts entry (may show a Windows administrator prompt).
        if let Some(plan_hosts) = &plan.hosts {
            let _ = journal.progress(
                op,
                if plan_hosts.needs_elevation {
                    "Waiting for administrator approval (hosts file)"
                } else {
                    "Updating the hosts file"
                },
                None,
                None,
            );
            if let Err(f) = self
                .hosts
                .apply(plan_hosts, &format!("Site {}", site.domain), op)
            {
                return Err(failure(
                    f.code,
                    format!(
                        "The site configuration was applied, but the hosts file wasn't updated: {} You can retry from the site.",
                        f.message
                    ),
                ));
            }
            site.hosts_managed = req.manage_hosts;
            self.db
                .write(|c| sites::upsert(c, &site))
                .map_err(db_fail)?;
        }

        // 5. The site's Node.js app. The site is in place by now, whatever the app does.
        match (&plan.node, plan.proxy_port) {
            (Some(node), Some(port)) => {
                let _ = journal.progress(op, "Starting the app", None, None);
                let names_changed = previous.as_ref().is_some_and(|p| p.names() != site.names());
                self.supervisor
                    .set_node_app(
                        op,
                        &site,
                        &node.installation_id,
                        port,
                        &node.script,
                        names_changed,
                    )
                    .map_err(|f| {
                        failure(
                            f.code,
                            format!(
                                "The site is set up, but its app didn't start: {}",
                                f.message
                            ),
                        )
                    })?;
            }
            _ => self.supervisor.remove_node_app(op, &site.id)?,
        }
        match (&plan.octane, plan.proxy_port) {
            (Some(o), Some(port)) => self
                .supervisor
                .set_octane(op, &site, &o.installation_id, port)
                .map_err(|f| {
                    failure(
                        f.code,
                        format!("The site is set up, but Octane didn't start: {}", f.message),
                    )
                })?,
            _ => self.supervisor.remove_octane(op, &site.id)?,
        }
        match &plan.reverb {
            Some(r) => self
                .supervisor
                .set_reverb(op, &site, &r.php_installation_id, r.port)
                .map_err(|f| {
                    failure(
                        f.code,
                        format!("The site is set up, but Reverb didn't start: {}", f.message),
                    )
                })?,
            None => self.supervisor.remove_reverb(op, &site.id)?,
        }

        // 6. Health check (only meaningful if the web server is running).
        if self
            .supervisor
            .service(&web.id)
            .map(|s| s.observed_state.is_live())
            .unwrap_or(false)
        {
            let check = self.check_site(&site.id);
            let _ = journal.event(
                op,
                EventLevel::Info,
                &check.message,
                &serde_json::json!({ "status": check.status }),
            );
        }
        Ok(())
    }

    /// HTTP GET against the site through loopback with the site's Host header.
    /// Moves Devluma's site files that belong to no site any more (next to `config_path`;
    /// see `orphaned_site_files`) into `backups\sites`. Returns each file and its text so
    /// the caller can put them back.
    fn take_orphaned_site_files(
        &self,
        config_path: &Path,
        site_id: &str,
    ) -> Result<Vec<(PathBuf, String)>, Failure> {
        let Some(dir) = config_path.parent() else {
            return Ok(Vec::new());
        };
        let known = self
            .db
            .read(sites::list)
            .map_err(|e| failure(ErrorCode::Internal, e.to_string()))?;
        let mut taken = Vec::new();
        for (id, path, text) in orphaned_site_files(dir, &known, site_id) {
            self.back_up_site_config(&id, &text)?;
            std::fs::remove_file(&path).map_err(|e| {
                failure(
                    ErrorCode::Internal,
                    format!("Could not remove the leftover {}: {e}", path.display()),
                )
            })?;
            taken.push((path, text));
        }
        Ok(taken)
    }

    /// `backups\sites\<site>-<time>.conf`.
    fn back_up_site_config(&self, site_id: &str, text: &str) -> Result<(), Failure> {
        let dir = self.paths.backups.join("sites");
        let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%S%3fZ");
        std::fs::create_dir_all(&dir)
            .and_then(|_| std::fs::write(dir.join(format!("{site_id}-{stamp}.conf")), text))
            .map_err(|e| {
                failure(
                    ErrorCode::Internal,
                    format!("Could not back up a site config: {e}"),
                )
            })
    }

    pub fn check_site(&self, site_id: &str) -> SiteCheck {
        let Ok(site) = self.db.read(|c| sites::get(c, site_id)) else {
            return SiteCheck {
                url: String::new(),
                status: None,
                message: "Site not found.".into(),
            };
        };
        let url = url_for(&site.domain, site.http_port);
        let port = u16::try_from(site.http_port).unwrap_or(80);
        // Marked where an app starts on visits: this isn't one (`services::app_traffic`).
        let path = match site.proxy_port {
            Some(_) => format!("/?{}", super::app_traffic::OWN_CHECK),
            None => "/".to_owned(),
        };
        // A reload is asynchronous: give new workers a moment to pick up the config.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match http_probe(&site.domain, port, site.ssl_enabled, &path) {
                Ok((status, Some(id))) if id == site.id => {
                    return SiteCheck {
                        message: match site.proxy_port {
                            // Devluma's waiting page, or the app's own bad gateway.
                            Some(p) if matches!(status, 502..=504) => format!(
                                "{url} is set up, but no app answers on port {p} yet. Start your app."
                            ),
                            _ => format!("{url} answered with HTTP {status}."),
                        },
                        url,
                        status: Some(status),
                    };
                }
                Ok((status, _)) if std::time::Instant::now() >= deadline => {
                    return SiteCheck {
                        message: format!(
                            "{url} answered with HTTP {status}, but not from this site's configuration. Check that the web server is running and has been reloaded."
                        ),
                        url,
                        status: None,
                    };
                }
                Err(e) if std::time::Instant::now() >= deadline => {
                    return SiteCheck {
                        message: format!("{url} didn't answer: {e}"),
                        url,
                        status: None,
                    };
                }
                _ => std::thread::sleep(Duration::from_millis(200)),
            }
        }
    }

    /// Removes a site: hosts entry first (so a declined prompt changes nothing), then config.
    pub fn remove(
        self: &Arc<Self>,
        site_id: &str,
    ) -> Result<(String, tauri::async_runtime::JoinHandle<()>), IpcError> {
        let site = self.db.read(|c| sites::get(c, site_id))?;
        let journal = Journal::new(&self.db, self.progress.as_ref());
        let op = journal.start(&NewOperation {
            operation_type: "remove_site",
            target_type: Some("site"),
            target_id: Some(site_id),
        })?;
        let (me, op_id) = (Arc::clone(self), op.id.clone());
        let handle = tauri::async_runtime::spawn_blocking(move || {
            let journal = Journal::new(&me.db, me.progress.as_ref());
            let _ = journal.running(&op_id);
            let result = (|| -> Result<(), Failure> {
                if site.hosts_managed {
                    let plan = me.hosts.plan_change(&[], &site.names())?;
                    let _ = journal.progress(&op_id, "Removing the hosts entry", None, None);
                    me.hosts
                        .apply(&plan, &format!("Remove site {}", site.domain), &op_id)?;
                }
                let path = PathBuf::from(&site.config_path);
                let previous = std::fs::read_to_string(&path).ok();
                if let Some(prev) = &previous {
                    let dir = me.paths.backups.join("sites");
                    let _ = std::fs::create_dir_all(&dir);
                    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%S%3fZ");
                    let _ = std::fs::write(dir.join(format!("{}-{stamp}.conf", site.id)), prev);
                    let _ = std::fs::remove_file(&path);
                }
                let _ = me.supervisor.reload_if_running(&site.web_server_service_id);
                me.supervisor.remove_node_app(&op_id, &site.id)?;
                me.supervisor.remove_reverb(&op_id, &site.id)?;
                me.supervisor.remove_octane(&op_id, &site.id)?;
                me.db
                    .write(|c| sites::delete(c, &site.id))
                    .map_err(|e| failure(ErrorCode::Internal, e.to_string()))
            })();
            let _ = match result {
                Ok(()) => journal.succeed(&op_id).map(|_| ()),
                Err(f) => journal.fail(&op_id, f.code, &f.message).map(|_| ()),
            };
        });
        Ok((op.id, handle))
    }

    /// Removes a project from Devluma together with its sites: one hosts change for all their
    /// managed entries (at most one administrator prompt), each site file backed up and
    /// removed, the web servers reloaded, then the project's rows (pins, links, sites). The
    /// project folder is never touched. Runs to the end before returning (journaled as
    /// `remove_project`); a failed hosts change removes nothing.
    pub fn remove_project(&self, project_id: &str) -> Result<(), IpcError> {
        let (project, project_sites) = self.db.read(|c| {
            let project = projects::get(c, project_id)?;
            let list: Vec<Site> = sites::list(c)?
                .into_iter()
                .filter(|s| s.project_id == project_id)
                .collect();
            Ok((project, list))
        })?;
        let journal = Journal::new(&self.db, self.progress.as_ref());
        let op = journal.start(&NewOperation {
            operation_type: "remove_project",
            target_type: Some("project"),
            target_id: Some(project_id),
        })?;
        let _ = journal.running(&op.id);
        let result = (|| -> Result<(), Failure> {
            let domains: Vec<String> = project_sites
                .iter()
                .filter(|s| s.hosts_managed)
                .flat_map(Site::names)
                .collect();
            if !domains.is_empty() {
                let plan = self.hosts.plan_change(&[], &domains)?;
                let _ = journal.progress(&op.id, "Removing the hosts entries", None, None);
                self.hosts
                    .apply(&plan, &format!("Remove project {}", project.name), &op.id)?;
            }
            let mut servers: Vec<&str> = Vec::new();
            for site in &project_sites {
                let path = PathBuf::from(&site.config_path);
                if let Ok(text) = std::fs::read_to_string(&path) {
                    self.back_up_site_config(&site.id, &text)?;
                    std::fs::remove_file(&path).map_err(|e| {
                        failure(
                            ErrorCode::Internal,
                            format!("Could not remove {}: {e}", path.display()),
                        )
                    })?;
                }
                if !servers.contains(&site.web_server_service_id.as_str()) {
                    servers.push(&site.web_server_service_id);
                }
            }
            for id in servers {
                let _ = self.supervisor.reload_if_running(id);
            }
            for site in &project_sites {
                self.supervisor.remove_node_app(&op.id, &site.id)?;
                self.supervisor.remove_reverb(&op.id, &site.id)?;
                self.supervisor.remove_octane(&op.id, &site.id)?;
            }
            self.db
                .write(|c| projects::remove(c, project_id))
                .map_err(|e| failure(ErrorCode::Internal, e.to_string()))
        })();
        match result {
            Ok(()) => {
                journal.succeed(&op.id)?;
                Ok(())
            }
            Err(f) => {
                let _ = journal.fail(&op.id, f.code, &f.message);
                Err(IpcError::new(f.code, f.message, true))
            }
        }
    }

    pub fn supervisor(&self) -> &Arc<Supervisor> {
        &self.supervisor
    }

    pub fn list(&self) -> Result<Vec<SiteView>, IpcError> {
        let (all, projects, insts) = self
            .db
            .read(|c| Ok((sites::list(c)?, projects::list(c)?, installations::list(c)?)))?;
        Ok(all
            .into_iter()
            .map(|site| {
                let project_name = projects.iter().find(|p| p.id == site.project_id).map(|p| p.name.clone()).unwrap_or_default();
                let web = self.supervisor.service(&site.web_server_service_id).ok();
                let php_inst = site
                    .php_installation_id
                    .as_ref()
                    .and_then(|id| insts.iter().find(|i| &i.id == id));
                let embedded = php_inst.filter(|i| i.package_id == super::frankenphp::PACKAGE_ID);
                let embedded_php = embedded.map(|i| super::frankenphp::php_version(i).unwrap_or_default());
                let php_version = php_inst
                    .filter(|_| embedded.is_none())
                    .map(|i| version_of(&i.package_version_id));
                let effective = php_version.as_ref().and_then(|_| {
                    self.db
                        .read(|c| super::runtime::effective(c, Some(&site.project_id), "php"))
                        .ok()
                        .flatten()
                });
                SiteView {
                    url: url_for(&site.domain, site.http_port),
                    https_url: site
                        .https_port
                        .filter(|_| site.ssl_enabled)
                        .map(|p| https_url_for(&site.domain, p)),
                    php_outdated: matches!((&site.php_installation_id, &effective), (Some(a), Some(b)) if a != &b.installation_id),
                    config_present: Path::new(&site.config_path).is_file(),
                    web_server_name: web.as_ref().map(|w| w.instance_name.clone()).unwrap_or_default(),
                    web_server_running: web.as_ref().is_some_and(|w| w.observed_state.is_live()),
                    project_name,
                    php_version,
                    embedded_php,
                    node_app: self.node_app(&site.id).map(|(s, script)| NodeAppView {
                        service_id: s.id,
                        script,
                        state: s.observed_state,
                    }),
                    reverb: self.reverb(&site.id).map(OwnedServiceView::from),
                    octane: self.octane(&site.id).map(OwnedServiceView::from),
                    site,
                }
            })
            .collect())
    }

    /// Opens a site's URL in the default browser. Only URLs of existing sites can be opened.
    pub fn open(&self, site_id: &str) -> Result<String, IpcError> {
        let site = self.db.read(|c| sites::get(c, site_id))?;
        let url = preferred_url(&site);
        crate::platform::process::open_url(&url).map_err(|e| {
            IpcError::new(
                ErrorCode::Internal,
                format!("Could not open the browser: {e}"),
                true,
            )
        })?;
        Ok(url)
    }

    /// Re-applies `site` as it is, under another domain (hosts handled separately).
    fn rename_request(&self, site: &Site, domain: &str, aliases: Vec<String>) -> SiteRequest {
        SiteRequest {
            node_script: self.node_app(&site.id).map(|(_, script)| script),
            reverb: self.reverb(&site.id).is_some(),
            octane: self.octane(&site.id).is_some(),
            site_id: Some(site.id.clone()),
            project_id: site.project_id.clone(),
            domain: domain.to_owned(),
            web_server_service_id: site.web_server_service_id.clone(),
            use_php: site.php_installation_id.is_some(),
            document_root: Some(site.document_root.clone()),
            manage_hosts: false,
            expected_hosts_sha256: None,
            https: site.ssl_enabled,
            aliases,
            proxy_port: site.proxy_port.and_then(|p| u16::try_from(p).ok()),
            hosts_by_caller: true,
        }
    }

    /// Applies a site again with its current settings, as a step of the caller's operation:
    /// it picks up its project's PHP version and its web server's folder. Normal apply path
    /// (backup → validate → reload, rolled back on failure); the hosts file isn't touched.
    pub(crate) fn reapply(self: &Arc<Self>, op: &str, site_id: &str) -> Result<(), Failure> {
        let site = self
            .db
            .read(|c| sites::get(c, site_id))
            .map_err(|e| failure(ErrorCode::Internal, e.to_string()))?;
        let req = self.rename_request(&site, &site.domain, site.aliases.clone());
        let plan = self.preview(&req)?;
        self.do_apply(op, &req, plan)
    }

    fn visitor_errors(&self, site_id: &str) -> Result<bool, Failure> {
        self.db
            .read(|c| sites::share_errors(c, site_id))
            .map_err(|e| failure(ErrorCode::Internal, e.to_string()))
    }

    /// Gets a site ready to be shared, as a step of the caller's operation (ADR 0030). It is
    /// applied again, so a config written before the visitor rules existed is never shared,
    /// and its PHP backend or Node.js app is started.
    pub fn prepare_sharing(
        self: &Arc<Self>,
        op: &str,
        site_id: &str,
        show_errors: bool,
    ) -> Result<(), Failure> {
        let internal = |e: DbError| failure(ErrorCode::Internal, e.to_string());
        let site = self.db.read(|c| sites::get(c, site_id)).map_err(internal)?;
        let web = self.web_server(&site.web_server_service_id)?;
        if !web.observed_state.is_live() {
            return Err(failure(
                ErrorCode::ValidationError,
                format!(
                    "Start {} first: visitors can't open {} while it's stopped.",
                    web.instance_name, site.domain
                ),
            ));
        }
        self.db
            .write(|c| sites::set_share_errors(c, site_id, show_errors))
            .map_err(internal)?;
        self.reapply(op, site_id)?;
        let app = self
            .db
            .read(|c| super::supervisor::node_app::for_site(c, site_id))
            .map_err(internal)?;
        match app {
            Some((svc, _)) if !svc.observed_state.is_live() => {
                self.supervisor.start_within(op, &svc.id)
            }
            _ => Ok(()),
        }
    }

    /// Applies a site as a step of the caller's operation (normal apply path).
    pub(crate) fn apply_within(
        self: &Arc<Self>,
        op: &str,
        req: &SiteRequest,
    ) -> Result<(), Failure> {
        let plan = self.preview(req)?;
        self.do_apply(op, req, plan)
    }

    /// Adds the hosts entries of these sites in one change (at most one administrator prompt).
    pub(crate) fn add_hosts_entries(&self, op: &str, site_ids: &[String]) -> Result<(), Failure> {
        let internal = |e: DbError| failure(ErrorCode::Internal, e.to_string());
        let mut added = self
            .db
            .read(|c| {
                site_ids
                    .iter()
                    .map(|id| sites::get(c, id))
                    .collect::<Result<Vec<_>, _>>()
            })
            .map_err(internal)?;
        let entries: Vec<ManagedEntry> = added
            .iter()
            .flat_map(Site::names)
            .map(|domain| ManagedEntry {
                ip: LOOPBACK.into(),
                domain,
            })
            .collect();
        let plan = self.hosts.plan_change(&entries, &[])?;
        let journal = Journal::new(&self.db, self.progress.as_ref());
        let _ = journal.progress(
            op,
            if plan.needs_elevation {
                "Waiting for administrator approval (hosts file)"
            } else {
                "Updating the hosts file"
            },
            None,
            None,
        );
        self.hosts.apply(&plan, "Sites for www folders", op)?;
        self.db
            .write(|c| {
                for s in &mut added {
                    s.hosts_managed = true;
                    sites::upsert(c, s)?;
                }
                Ok(())
            })
            .map_err(internal)
    }

    /// What changing the domain suffix from `from` to `to` does to existing sites: every
    /// site under `.from` is renamed (each one checked like a normal site preview), the rest
    /// keep their domain. Changes nothing.
    pub fn plan_suffix_change(&self, from: &str, to: &str) -> Result<SuffixChangePlan, Failure> {
        let norm = |s: &str| {
            super::preferences::normalize_suffix(s)
                .map_err(|m| failure(ErrorCode::ValidationError, m))
        };
        let (from, to) = (norm(from)?, norm(to)?);
        let (all, projects) = self
            .db
            .read(|c| Ok((sites::list(c)?, projects::list(c)?)))
            .map_err(|e| failure(ErrorCode::Internal, e.to_string()))?;
        let project_name = |id: &str| {
            projects
                .iter()
                .find(|p| p.id == id)
                .map(|p| p.name.clone())
                .unwrap_or_default()
        };
        let (mut renames, mut skipped, mut kept) = (Vec::new(), Vec::new(), Vec::new());
        for site in &all {
            let Some(new_domain) = renamed_domain(&site.domain, &from, &to) else {
                kept.push(site.domain.clone());
                continue;
            };
            let aliases = renamed_aliases(&site.aliases, &from, &to);
            let entry = DomainRename {
                from_aliases: site.aliases.clone(),
                to_aliases: aliases.clone(),
                site_id: site.id.clone(),
                project_name: project_name(&site.project_id),
                from: site.domain.clone(),
                to: new_domain.clone(),
                https: site.ssl_enabled,
                hosts_managed: site.hosts_managed,
            };
            // The same checks as editing the site by hand (name taken, HTTPS possible, …).
            match self.preview(&self.rename_request(site, &new_domain, aliases)) {
                Ok(_) => renames.push(entry),
                Err(f) => skipped.push(SkippedRename {
                    rename: entry,
                    reason: f.message,
                }),
            }
        }
        let hosts = self.hosts_for_renames(&renames.iter().collect::<Vec<_>>())?;
        Ok(SuffixChangePlan {
            from,
            to,
            renames,
            skipped,
            kept,
            hosts,
        })
    }

    /// One hosts change for all renamed sites that have an entry: new names in, old ones out.
    fn hosts_for_renames(&self, renames: &[&DomainRename]) -> Result<Option<HostsPlan>, Failure> {
        let with_entry: Vec<_> = renames.iter().filter(|r| r.hosts_managed).collect();
        if with_entry.is_empty() {
            return Ok(None);
        }
        let add: Vec<ManagedEntry> = with_entry
            .iter()
            .flat_map(|r| std::iter::once(&r.to).chain(&r.to_aliases))
            .map(|name| ManagedEntry {
                ip: LOOPBACK.into(),
                domain: name.clone(),
            })
            .collect();
        let remove: Vec<String> = with_entry
            .iter()
            .flat_map(|r| std::iter::once(&r.from).chain(&r.from_aliases))
            .filter(|old| !add.iter().any(|a| &a.domain == *old))
            .cloned()
            .collect();
        self.hosts.plan_change(&add, &remove).map(Some)
    }

    /// Renames every site under `.from` to `.to` as one journaled operation; returns its id.
    /// Each site goes through the normal apply path (config backup → validate → reload, rolled
    /// back on failure), then the hosts file is changed once for all of them.
    pub fn change_suffix(
        self: &Arc<Self>,
        from: &str,
        to: &str,
        expected_hosts_sha256: Option<String>,
    ) -> Result<(String, tauri::async_runtime::JoinHandle<()>), IpcError> {
        let ipc = |f: Failure| IpcError::new(f.code, f.message, true);
        let plan = self.plan_suffix_change(from, to).map_err(ipc)?;
        if plan.renames.is_empty() {
            return Err(IpcError::new(
                ErrorCode::ValidationError,
                format!(
                    "No site can be renamed from .{} to .{}.",
                    plan.from, plan.to
                ),
                false,
            ));
        }
        if let (Some(expected), Some(h)) = (&expected_hosts_sha256, &plan.hosts)
            && expected != &h.sha256_before
        {
            return Err(IpcError::new(
                ErrorCode::ValidationError,
                "The hosts file changed since the preview. Review the change again.",
                true,
            ));
        }
        let journal = Journal::new(&self.db, self.progress.as_ref());
        let op = journal.start(&NewOperation {
            operation_type: "change_domain_suffix",
            target_type: Some("site"),
            target_id: None,
        })?;
        let (me, op_id) = (Arc::clone(self), op.id.clone());
        let handle = tauri::async_runtime::spawn_blocking(move || {
            let journal = Journal::new(&me.db, me.progress.as_ref());
            let _ = journal.running(&op_id);
            let _ = match me.do_change_suffix(&op_id, &plan) {
                Ok(()) => journal.succeed(&op_id).map(|_| ()),
                Err(f) => journal.fail(&op_id, f.code, &f.message).map(|_| ()),
            };
        });
        Ok((op.id, handle))
    }

    fn do_change_suffix(
        self: &Arc<Self>,
        op: &str,
        plan: &SuffixChangePlan,
    ) -> Result<(), Failure> {
        let journal = Journal::new(&self.db, self.progress.as_ref());
        let total = i64::try_from(plan.renames.len()).unwrap_or(i64::MAX);
        let (mut done, mut failed) = (Vec::new(), Vec::new());
        for (i, r) in plan.renames.iter().enumerate() {
            let _ = journal.progress(
                op,
                &format!("Renaming {} to {}", r.from, r.to),
                Some(i64::try_from(i).unwrap_or(0)),
                Some(total),
            );
            // Re-read: the site may have changed since the preview.
            let result = self
                .db
                .read(|c| sites::get(c, &r.site_id))
                .map_err(|e| failure(ErrorCode::Internal, e.to_string()))
                .and_then(|site| {
                    if site.domain != r.from {
                        return Err(failure(
                            ErrorCode::ValidationError,
                            "its domain changed in the meantime.",
                        ));
                    }
                    let aliases = renamed_aliases(&site.aliases, &plan.from, &plan.to);
                    let req = self.rename_request(&site, &r.to, aliases);
                    let site_plan = self.preview(&req)?;
                    self.do_apply(op, &req, site_plan)
                });
            match result {
                Ok(()) => {
                    let _ = journal.event(
                        op,
                        EventLevel::Info,
                        &format!("Renamed {} to {}", r.from, r.to),
                        &serde_json::json!({ "siteId": r.site_id }),
                    );
                    done.push(r);
                }
                Err(f) => {
                    let _ = journal.event(
                        op,
                        EventLevel::Warn,
                        &format!("{} wasn't renamed: {}", r.from, f.message),
                        &serde_json::json!({ "siteId": r.site_id }),
                    );
                    failed.push((r, f));
                }
            }
        }

        // One hosts change (at most one administrator prompt) for all renamed sites.
        let mut hosts_error = None;
        if let Some(hosts_plan) = self.hosts_for_renames(&done)? {
            let _ = journal.progress(
                op,
                if hosts_plan.needs_elevation {
                    "Waiting for administrator approval (hosts file)"
                } else {
                    "Updating the hosts file"
                },
                Some(total),
                Some(total),
            );
            let reason = format!("Domain suffix .{} to .{}", plan.from, plan.to);
            if let Err(f) = self.hosts.apply(&hosts_plan, &reason, op) {
                // The new names aren't in the hosts file: say so on each site, so applying
                // it again with "Add hosts entry" puts them in.
                let _ = self.db.write(|c| {
                    for r in done.iter().filter(|r| r.hosts_managed) {
                        let mut s = sites::get(c, &r.site_id)?;
                        s.hosts_managed = false;
                        sites::upsert(c, &s)?;
                    }
                    Ok(())
                });
                hosts_error = Some(f);
            }
        }

        if failed.is_empty() && hosts_error.is_none() {
            return Ok(());
        }
        let mut parts = vec![format!(
            "Renamed {} of {} sites.",
            done.len(),
            plan.renames.len()
        )];
        for (r, f) in &failed {
            parts.push(format!(
                "{} wasn't renamed and keeps its domain: {}",
                r.from, f.message
            ));
        }
        if let Some(f) = &hosts_error {
            parts.push(format!(
                "The hosts file wasn't updated: {} Apply each renamed site again with its hosts entry, and remove the old entries on the Hosts File page.",
                f.message
            ));
        }
        let code = failed
            .first()
            .map(|(_, f)| f.code)
            .or(hosts_error.as_ref().map(|f| f.code))
            .unwrap_or(ErrorCode::Internal);
        Err(failure(code, parts.join(" ")))
    }
}

/// `<site>.conf` files in `dir` that Devluma wrote (first line `# Managed by Devluma for …
/// (site <id>)`) for a site that isn't in `known` any more, other than `keep`. Anything else
/// in the folder is left alone. Returns (site id, path, text).
pub fn orphaned_site_files(
    dir: &Path,
    known: &[Site],
    keep: &str,
) -> Vec<(String, PathBuf, String)> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return found;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(id) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".conf"))
            .map(str::to_owned)
        else {
            continue;
        };
        let used = known
            .iter()
            .any(|s| s.id == id || Path::new(&s.config_path) == path.as_path());
        if id == keep || used || !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let ours = text.lines().next().is_some_and(|l| {
            l.starts_with("# Managed by Devluma for ") && l.contains(&format!("(site {id})"))
        });
        if ours {
            found.push((id, path, text));
        }
    }
    found
}

/// A site's extra domains after a suffix change; ones under another suffix are kept.
fn renamed_aliases(aliases: &[String], from: &str, to: &str) -> Vec<String> {
    aliases
        .iter()
        .map(|a| renamed_domain(a, from, to).unwrap_or_else(|| a.clone()))
        .collect()
}

/// The domain a site gets when the suffix changes from `from` to `to` (both normalized):
/// `None` when it isn't under `.from` (a custom domain is kept) or is already under `.to`.
pub fn renamed_domain(domain: &str, from: &str, to: &str) -> Option<String> {
    let name_under = |suffix: &str| {
        domain
            .strip_suffix(suffix)
            .and_then(|rest| rest.strip_suffix('.'))
            .filter(|name| !name.is_empty())
    };
    if from == to || (name_under(to).is_some() && to.len() >= from.len()) {
        return None;
    }
    name_under(from).map(|name| format!("{name}.{to}"))
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DomainRename {
    pub site_id: String,
    pub project_name: String,
    pub from: String,
    pub to: String,
    pub from_aliases: Vec<String>,
    pub to_aliases: Vec<String>,
    pub https: bool,
    pub hosts_managed: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkippedRename {
    #[serde(flatten)]
    pub rename: DomainRename,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SuffixChangePlan {
    /// Both normalized, without the dot.
    pub from: String,
    pub to: String,
    pub renames: Vec<DomainRename>,
    /// Sites under `.from` that can't be renamed (and why); they keep their domain.
    pub skipped: Vec<SkippedRename>,
    /// Domains of sites that aren't under `.from`.
    pub kept: Vec<String>,
    pub hosts: Option<HostsPlan>,
}

#[cfg(test)]
mod rename_tests {
    use super::renamed_domain;

    #[test]
    fn renames_only_sites_under_the_old_suffix() {
        assert_eq!(
            renamed_domain("shop.test", "test", "local").as_deref(),
            Some("shop.local")
        );
        assert_eq!(
            renamed_domain("api.shop.test", "test", "local").as_deref(),
            Some("api.shop.local")
        );
        assert_eq!(
            renamed_domain("shop.dev.test", "dev.test", "test").as_deref(),
            Some("shop.test")
        );
        // Custom domains, look-alikes and the bare suffix are kept.
        for (domain, from, to) in [
            ("shop.localhost", "test", "local"),
            ("shoptest", "test", "local"),
            ("mytest.com", "test", "local"),
            ("test", "test", "local"),
            ("shop.test", "test", "test"),
            // Already under the new, longer suffix.
            ("shop.dev.test", "test", "dev.test"),
        ] {
            assert_eq!(renamed_domain(domain, from, to), None, "{domain}");
        }
        assert_eq!(
            renamed_domain("shop.test", "test", "dev.test").as_deref(),
            Some("shop.dev.test")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_requests_go_to_their_own_backend() {
        let base = SiteConfig {
            visitor_errors: false,
            debug_port: None,
            managed_app: false,
            reverb_port: None,
            octane: false,
            server: WebServerKind::Nginx,
            service_dir: Path::new(r"C:\Devluma\services\w1"),
            site_id: "s1",
            domain: "shop.test",
            aliases: &[],
            proxy_port: None,
            http_port: 8080,
            document_root: Path::new(r"D:\code\shop\public"),
            web_install: Path::new(r"C:\Devluma\packages\nginx\1.30.5-x64"),
            php: Some(PhpHandler::FastCgi(9001)),
            https: None,
        };
        for server in [
            WebServerKind::Nginx,
            WebServerKind::Apache,
            WebServerKind::Caddy,
        ] {
            let off = render_config(&SiteConfig {
                server,
                ..base.clone()
            });
            assert!(!off.contains("XDEBUG") && off.contains("127.0.0.1:9001"));
            let on = render_config(&SiteConfig {
                server,
                debug_port: Some(9002),
                ..base.clone()
            });
            assert!(on.contains("127.0.0.1:9001") && on.contains("127.0.0.1:9002"));
            assert!(on.contains(DEBUG_COOKIE) && on.contains(DEBUG_QUERY));
        }
        // PHP built into the web server has no second backend.
        let embedded = render_config(&SiteConfig {
            server: WebServerKind::Frankenphp,
            php: Some(PhpHandler::Embedded),
            ..base
        });
        assert!(!embedded.contains("XDEBUG"));
    }

    #[test]
    fn renders_static_php_and_https_configs() {
        let base = SiteConfig {
            visitor_errors: false,
            debug_port: None,
            managed_app: false,
            reverb_port: None,
            octane: false,
            server: WebServerKind::Nginx,
            service_dir: Path::new(r"C:\Devluma\services\w1"),
            site_id: "s1",
            domain: "shop.test",
            aliases: &[],
            proxy_port: None,
            http_port: 8080,
            document_root: Path::new(r"D:\code\shop\public"),
            web_install: Path::new(r"C:\Devluma\packages\nginx\1.30.5-x64"),
            php: None,
            https: None,
        };
        let s = render_config(&base);
        assert!(s.contains("listen 127.0.0.1:8080;") && s.contains("server_name shop.test;"));
        assert!(s.contains("root \"D:/code/shop/public\";"));
        assert!(!s.contains("fastcgi_pass") && !s.contains("ssl"));
        assert!(!s.contains("return 307"), "no HTTPS, no redirect");

        let p = render_config(&SiteConfig {
            php: Some(PhpHandler::FastCgi(9001)),
            ..base
        });
        assert!(p.contains("fastcgi_pass 127.0.0.1:9001;"));
        // Tunnels: the public host and scheme reach PHP (see `tunnel_requests_see_the_public_url`).
        assert!(p.contains("set $devluma_host $http_x_forwarded_host;"));
        assert!(
            p.find("include \"").unwrap() < p.find("fastcgi_param HTTPS $devluma_https").unwrap()
        );
        assert!(
            p.contains("include \"C:/Devluma/packages/nginx/1.30.5-x64/conf/fastcgi_params\";")
        );
        assert!(p.contains("location ~ \\.php$"));

        let h = render_config(&SiteConfig {
            visitor_errors: false,
            debug_port: None,
            managed_app: false,
            reverb_port: None,
            octane: false,
            php: Some(PhpHandler::FastCgi(9001)),
            https: Some(HttpsConfig {
                port: 8443,
                certificate: PathBuf::from(r"C:\c\cert.pem"),
                key: PathBuf::from(r"C:\c\key.pem"),
            }),
            ..base
        });
        assert_eq!(h.matches("server {").count(), 2, "HTTP and HTTPS blocks");
        assert!(h.contains("listen 127.0.0.1:8443 ssl;"));
        assert!(
            h.contains("ssl_certificate \"C:/c/cert.pem\";")
                && h.contains("ssl_certificate_key \"C:/c/key.pem\";")
        );
        assert_eq!(
            h.matches("fastcgi_pass 127.0.0.1:9001;").count(),
            2,
            "PHP served on both"
        );
        // Plain HTTP goes to HTTPS, except for tunnels; the HTTPS block never redirects.
        assert_eq!(
            h.matches("return 307 https://shop.test:8443$request_uri;")
                .count(),
            1
        );
        assert!(h.find("return 307").unwrap() < h.find("listen 127.0.0.1:8443").unwrap());
        assert!(h.contains("if ($http_x_forwarded_host = \"\") {"));
    }

    #[test]
    fn proxy_sites_pass_requests_on_and_serve_no_files() {
        for server in [
            WebServerKind::Nginx,
            WebServerKind::Apache,
            WebServerKind::Caddy,
        ] {
            let conf = render_config(&SiteConfig {
                visitor_errors: false,
                debug_port: None,
                managed_app: false,
                reverb_port: None,
                octane: false,
                server,
                site_id: "01ABC",
                domain: "app.test",
                aliases: &[],
                proxy_port: Some(5173),
                http_port: 8080,
                document_root: Path::new(r"D:\secret\project"),
                web_install: Path::new(r"C:\web"),
                service_dir: Path::new(r"C:\svc"),
                php: None,
                https: None,
            });
            assert!(!conf.contains("secret"), "no folder is served: {conf}");
            assert!(conf.contains(":5173") && conf.contains("Waiting for your app"));
            assert!(conf.contains(SITE_HEADER));
            if server != WebServerKind::Apache {
                assert!(conf.contains("127.0.0.1:5173") && conf.contains("[::1]:5173"));
            }
        }
        // The page sits inside quotes in every config format.
        for managed in [true, false] {
            let page = waiting_page("app.test", 1, managed);
            assert!(page.is_ascii() && !page.contains(['"', '{', '}', '$', '%', '\\', '\n']));
        }
    }

    /// ADRs 0035, 0036: Octane has one address, so no server skips it after a refusal; Reverb
    /// gets WebSockets under /app/ only.
    #[test]
    fn octane_and_reverb_are_passed_the_right_requests() {
        let root = PathBuf::from(r"C:\Sites\chat");
        let render = |server, octane: bool, proxy_port| {
            render_config(&SiteConfig {
                site_id: "s1",
                domain: "chat.test",
                aliases: &[],
                http_port: 80,
                document_root: &root,
                server,
                web_install: Path::new(r"C:\web"),
                service_dir: Path::new(r"C:\svc\w1"),
                php: (!octane).then_some(PhpHandler::FastCgi(9001)),
                debug_port: None,
                proxy_port,
                https: None,
                visitor_errors: false,
                reverb_port: Some(8200),
                octane,
                managed_app: false,
            })
        };
        for server in [
            WebServerKind::Nginx,
            WebServerKind::Apache,
            WebServerKind::Caddy,
        ] {
            let conf = render(server, true, Some(8300));
            assert!(conf.contains("X-Devluma-Visitor"), "{conf}");
            assert!(!conf.contains("[::1]"), "{conf}");
            assert!(conf.contains("127.0.0.1:8200"), "{conf}");
            assert!(!conf.contains("/apps"), "{conf}");
            let php = render(server, false, None);
            assert!(
                php.contains("127.0.0.1:8200") && php.contains("9001"),
                "{php}"
            );
        }
        let nginx = render(WebServerKind::Nginx, false, None);
        assert!(
            nginx.contains("    try_files $uri $uri/ /index.php?$query_string;\n  }\n  location @devluma_reverb"),
            "{nginx}"
        );
        let nginx = render(WebServerKind::Nginx, true, Some(8300));
        assert!(!nginx.contains("index.php"), "{nginx}");
        assert!(nginx.contains("  server 127.0.0.1:8300;\n}"), "{nginx}");
    }

    #[test]
    fn extra_domains_are_served_and_redirected_to_themselves() {
        let aliases = ["admin.shop.test".to_owned(), "store.test".to_owned()];
        let render = |server| {
            render_config(&SiteConfig {
                visitor_errors: false,
                debug_port: None,
                managed_app: false,
                reverb_port: None,
                octane: false,
                server,
                service_dir: Path::new(r"C:\Devluma\services\w1"),
                site_id: "s1",
                domain: "shop.test",
                aliases: &aliases,
                proxy_port: None,
                http_port: 80,
                document_root: Path::new(r"D:\code\shop"),
                web_install: Path::new(r"C:\Devluma\bin\nginx"),
                php: None,
                https: Some(HttpsConfig {
                    port: 443,
                    certificate: PathBuf::from(r"C:\c\cert.pem"),
                    key: PathBuf::from(r"C:\c\key.pem"),
                }),
            })
        };
        let n = render(WebServerKind::Nginx);
        assert_eq!(
            n.matches("server_name shop.test admin.shop.test store.test;")
                .count(),
            2
        );
        assert!(n.contains("return 307 https://$host$request_uri;"));
        let a = render(WebServerKind::Apache);
        assert_eq!(
            a.matches("  ServerAlias admin.shop.test store.test\n")
                .count(),
            2
        );
        assert!(a.contains("RewriteRule ^ https://%{SERVER_NAME}%{REQUEST_URI} [R=307,L]"));
        let c = render(WebServerKind::Caddy);
        assert!(c.contains(
            "\nhttp://shop.test:80, http://admin.shop.test:80, http://store.test:80 {\n"
        ));
        assert!(c.contains(
            "\nhttps://shop.test:443, https://admin.shop.test:443, https://store.test:443 {\n"
        ));
        assert!(c.contains("redir @devluma_plain https://{host}{uri} 307"));
    }

    #[test]
    fn renders_apache_virtual_hosts() {
        let c = SiteConfig {
            visitor_errors: false,
            debug_port: None,
            managed_app: false,
            reverb_port: None,
            octane: false,
            server: WebServerKind::Apache,
            service_dir: Path::new(r"C:\Devluma\services\w2"),
            site_id: "s1",
            domain: "shop.test",
            aliases: &[],
            proxy_port: None,
            http_port: 8081,
            document_root: Path::new(r"D:\code\shop\public"),
            web_install: Path::new(r"C:\Devluma\packages\apache\2.4.69-x64"),
            php: Some(PhpHandler::FastCgi(9001)),
            https: Some(HttpsConfig {
                port: 8444,
                certificate: PathBuf::from(r"C:\c\cert.pem"),
                key: PathBuf::from(r"C:\c\key.pem"),
            }),
        };
        let a = render_config(&c);
        assert_eq!(a.matches("<VirtualHost 127.0.0.1:").count(), 2);
        assert!(a.contains("<VirtualHost 127.0.0.1:8081>") && a.contains("ServerName shop.test"));
        assert!(a.contains("DocumentRoot \"D:/code/shop/public\""));
        // Logs are absolute: relative paths would resolve against Apache's install folder.
        assert!(a.contains("ErrorLog \"C:/Devluma/services/w2/logs/site-s1.error.log\""));
        assert_eq!(
            a.matches("SetHandler \"proxy:fcgi://127.0.0.1:9001/\"")
                .count(),
            2
        );
        assert!(a.contains("Header always set X-Devluma-Site \"s1\""));
        assert!(
            a.contains("Listen 127.0.0.1:8444 https")
                && a.contains("<IfDefine !devluma_https_8444>")
        );
        assert!(a.contains("SSLCertificateKeyFile \"C:/c/key.pem\""));
        assert!(!a.contains("server {"), "no nginx syntax");
        assert_eq!(
            a.matches("RewriteRule ^ https://shop.test:8444%{REQUEST_URI} [R=307,L]")
                .count(),
            1
        );
        assert!(a.contains("RewriteCond %{HTTP:X-Forwarded-Host} ^$"));
    }

    #[test]
    fn renders_caddy_site_blocks() {
        let c = SiteConfig {
            visitor_errors: false,
            debug_port: None,
            managed_app: false,
            reverb_port: None,
            octane: false,
            server: WebServerKind::Caddy,
            service_dir: Path::new(r"C:\Devluma\services\w3"),
            site_id: "s1",
            domain: "shop.test",
            aliases: &[],
            proxy_port: None,
            http_port: 8082,
            document_root: Path::new(r"D:\code\shop\public"),
            web_install: Path::new(r"C:\Devluma\packages\caddy\2.11.9-x64"),
            php: Some(PhpHandler::FastCgi(9001)),
            https: Some(HttpsConfig {
                port: 8445,
                certificate: PathBuf::from(r"C:\c\cert.pem"),
                key: PathBuf::from(r"C:\c\key.pem"),
            }),
        };
        let s = render_config(&c);
        assert!(s.contains("http://shop.test:8082 {\n"));
        assert!(s.contains("https://shop.test:8445 {\n\ttls \"C:/c/cert.pem\" \"C:/c/key.pem\"\n"));
        assert_eq!(
            s.matches("\timport devluma_php 127.0.0.1:9001\n").count(),
            2
        );
        assert_eq!(s.matches("\timport devluma_settings\n").count(), 2);
        assert_eq!(s.matches("\theader X-Devluma-Site \"s1\"\n").count(), 2);
        assert!(s.contains("\troot * \"D:/code/shop/public\"\n"));
        assert!(s.contains("output file \"C:/Devluma/services/w3/logs/site-s1.access.log\""));
        assert!(!s.contains(":\\"), "forward slashes in paths");
        assert!(s.contains("\t@devluma_plain not header X-Forwarded-Host *\n"));
        assert_eq!(
            s.matches("\tredir @devluma_plain https://shop.test:8445{uri} 307\n")
                .count(),
            1
        );
        assert_eq!(s.matches('{').count(), s.matches('}').count());

        let plain = render_config(&SiteConfig {
            php: None,
            https: None,
            ..c
        });
        assert!(!plain.contains("devluma_php") && !plain.contains("https://"));
        assert!(!plain.contains("redir "));
        assert!(plain.contains("\tfile_server\n"));
        assert!(
            s.contains("\tfile_server\n"),
            "php_fastcgi needs file_server for static files"
        );

        // FrankenPHP: its own PHP through php_server, which also serves static files.
        let f = render_config(&SiteConfig {
            server: WebServerKind::Frankenphp,
            php: Some(PhpHandler::Embedded),
            ..c
        });
        assert_eq!(f.matches("\timport devluma_php\n").count(), 2);
        assert!(!f.contains("127.0.0.1:9001") && !f.contains("file_server"));
        assert!(f.contains("https://shop.test:8445 {\n\ttls "));

        // nginx and Apache never get an embedded handler; they'd render no PHP at all.
        let n = render_config(&SiteConfig {
            server: WebServerKind::Nginx,
            php: Some(PhpHandler::Embedded),
            https: None,
            ..c
        });
        assert!(!n.contains("fastcgi_pass"));
    }

    #[test]
    fn document_roots_must_be_safe_and_inside_the_project() {
        let dir = tempfile::tempdir().unwrap();
        let public = dir.path().join("public");
        std::fs::create_dir(&public).unwrap();
        assert!(check_document_root(dir.path(), &public).is_ok());
        let outside = tempfile::tempdir().unwrap();
        assert!(check_document_root(dir.path(), outside.path()).is_err());
        assert!(check_document_root(dir.path(), &dir.path().join("missing")).is_err());
        let evil = dir.path().join("a$b");
        std::fs::create_dir(&evil).unwrap();
        assert!(check_document_root(dir.path(), &evil).is_err());
    }

    #[test]
    fn finds_only_devluma_files_of_removed_sites() {
        let dir = tempfile::tempdir().unwrap();
        let header = |domain: &str, id: &str| {
            format!("# Managed by Devluma for {domain} (site {id}). Regenerated whenever the site is applied.
http://{domain}:80 {{
}}
")
        };
        let write = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).unwrap();
        write("LIVE.conf", &header("live.test", "LIVE"));
        write("GONE.conf", &header("gone.test", "GONE"));
        write("NEW.conf", &header("new.test", "NEW"));
        write(
            "mine.conf",
            "# my own site block
",
        );
        write("MOVED.conf", &header("moved.test", "OTHER"));
        write("GONE.conf.devluma-tmp", &header("gone.test", "GONE"));
        let live = Site {
            id: "LIVE".into(),
            project_id: "p".into(),
            domain: "live.test".into(),
            document_root: String::new(),
            web_server_service_id: "w".into(),
            php_installation_id: None,
            http_port: 80,
            https_port: None,
            ssl_enabled: false,
            config_path: dir.path().join("LIVE.conf").display().to_string(),
            config_hash: None,
            status: "active".into(),
            hosts_managed: false,
            aliases: Vec::new(),
            proxy_port: None,
            created_at: String::new(),
            updated_at: String::new(),
        };
        let found = orphaned_site_files(dir.path(), &[live], "NEW");
        let ids: Vec<_> = found.iter().map(|(id, _, _)| id.as_str()).collect();
        assert_eq!(ids, ["GONE"]);
        assert!(found[0].2.contains("gone.test"));
    }

    #[test]
    fn urls_omit_the_default_port() {
        assert_eq!(url_for("shop.test", 80), "http://shop.test/");
        assert_eq!(url_for("shop.test", 8080), "http://shop.test:8080/");
        assert_eq!(https_url_for("shop.test", 443), "https://shop.test/");
        assert_eq!(https_url_for("shop.test", 8443), "https://shop.test:8443/");
    }

    #[test]
    fn sites_with_https_open_at_their_https_address() {
        let mut site = sites::Site {
            aliases: Vec::new(),
            proxy_port: None,
            id: String::new(),
            project_id: String::new(),
            domain: "shop.test".into(),
            document_root: String::new(),
            web_server_service_id: String::new(),
            php_installation_id: None,
            http_port: 80,
            https_port: Some(443),
            ssl_enabled: true,
            config_path: String::new(),
            config_hash: None,
            status: "active".into(),
            hosts_managed: true,
            created_at: String::new(),
            updated_at: String::new(),
        };
        assert_eq!(preferred_url(&site), "https://shop.test/");
        site.ssl_enabled = false;
        assert_eq!(preferred_url(&site), "http://shop.test/");
        site.https_port = None;
        site.ssl_enabled = true;
        assert_eq!(preferred_url(&site), "http://shop.test/");
    }
}

#[cfg(test)]
mod live {
    use super::*;
    use crate::domain::catalog::Architecture;
    use crate::domain::operation::OperationStatus;
    use crate::persistence::operations as ops;
    use crate::persistence::services as svcs;
    use crate::services::download::DownloadOptions;
    use crate::services::install::{InstallContext, InstallManager, InstallRequest, ProcessProbe};
    use crate::services::journal::test_support::RecordingSink;
    use crate::services::supervisor::{CreateServiceRequest, ServiceStatus, StateSink};

    struct NoStates;
    impl StateSink for NoStates {
        fn emit_state(&self, _: &ServiceStatus) {}
    }

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    /// Raw HTTP/1.1 request to shop.test on loopback; returns the response head.
    fn raw_request(port: u16, request_line: &str, extra: &str, body: &[u8]) -> String {
        use std::io::{Read, Write};
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        write!(
            s,
            "{request_line} HTTP/1.1\r\nHost: shop.test:{port}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .unwrap();
        // The server may answer and close before reading a body it refuses. Windows then resets
        // the connection and drops an answer that wasn't read yet, so read while sending.
        let mut sender = s.try_clone().unwrap();
        let body = body.to_vec();
        let sending = std::thread::spawn(move || {
            let _ = sender.write_all(&body);
        });
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out);
        let _ = s.shutdown(std::net::Shutdown::Both);
        let _ = sending.join();
        let text = String::from_utf8_lossy(&out);
        text.split("\r\n\r\n").next().unwrap_or_default().to_owned()
    }

    /// Caddy's Settings tab against the real binary: values rendered into the Caddyfile are
    /// accepted by `caddy validate` + reload and enforced by the running server; then back to
    /// defaults.
    fn caddy_settings_take_effect(
        db: &Database,
        sup: &Arc<Supervisor>,
        web_id: &str,
        port: u16,
        project_dir: &Path,
    ) {
        // Over Caddy's encode minimum length (512 bytes), so it's worth compressing.
        std::fs::write(
            project_dir.join("public").join("big.txt"),
            "compress me ".repeat(500),
        )
        .unwrap();
        let set = |values: &[(&str, Option<&str>)]| {
            let changes = values
                .iter()
                .map(|(k, v)| ((*k).to_owned(), v.map(str::to_owned)))
                .collect();
            db.write(|c| crate::persistence::service_settings::update(c, web_id, &changes))
                .unwrap();
            sup.validate_config(web_id).unwrap();
            assert!(sup.reload_if_running(web_id).unwrap());
        };
        let gzip = "Accept-Encoding: gzip\r\n";
        let before = raw_request(port, "GET /big.txt", gzip, b"");
        assert!(before.starts_with("HTTP/1.1 200"), "{before}");
        assert!(!before.to_ascii_lowercase().contains("content-encoding"));

        set(&[
            ("max_size", Some("1")),
            ("php_read_timeout", Some("30")),
            ("idle_timeout", Some("600")),
            ("encode", Some("on")),
        ]);
        let conf = std::fs::read_to_string(sup.service_dir(web_id).join("conf").join("Caddyfile"))
            .unwrap();
        assert!(conf.contains("max_size 1MiB") && conf.contains("read_timeout 30s"));
        // A reload is asynchronous; poll briefly for the new config.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let compressed = loop {
            let head = raw_request(port, "GET /big.txt", gzip, b"");
            if head.to_ascii_lowercase().contains("content-encoding: gzip")
                || std::time::Instant::now() >= deadline
            {
                break head;
            }
            std::thread::sleep(Duration::from_millis(200));
        };
        assert!(
            compressed
                .to_ascii_lowercase()
                .contains("content-encoding: gzip"),
            "{compressed}"
        );
        let too_big = raw_request(port, "POST /", "", &vec![b'x'; 2 * 1024 * 1024]);
        assert!(too_big.starts_with("HTTP/1.1 413"), "{too_big}");
        let small = raw_request(port, "POST /", "", &vec![b'x'; 1024]);
        assert!(
            small.starts_with("HTTP/1.1 200"),
            "PHP through the devluma_php snippet with a read timeout: {small}"
        );

        set(&[
            ("max_size", None),
            ("php_read_timeout", None),
            ("idle_timeout", None),
            ("encode", None),
        ]);
    }

    /// What ngrok sends (`services::tunnels`): the site's own Host, the public host in
    /// `X-Forwarded-Host` and the public scheme in `X-Forwarded-Proto`. PHP must see the public
    /// host and scheme, so apps build links to the tunnel; local requests stay as they were.
    async fn tunnel_requests_see_the_public_url(port: u16, project_dir: &Path) {
        std::fs::write(
            project_dir.join("public").join("host.php"),
            "<?php echo $_SERVER['HTTP_HOST'], '|', $_SERVER['HTTPS'] ?? '', '|', \
             $_SERVER['HTTP_X_FORWARDED_PROTO'] ?? '';",
        )
        .unwrap();
        let get = |headers: &'static [(&'static str, &'static str)]| async move {
            let mut req = reqwest::Client::new().get(format!("http://127.0.0.1:{port}/host.php"));
            req = req.header("Host", "shop.test");
            for (k, v) in headers {
                req = req.header(*k, *v);
            }
            req.send().await.unwrap().text().await.unwrap()
        };
        // Caddy's php_fastcgi always adds X-Forwarded-Proto; the others pass none locally.
        let local = get(&[]).await;
        assert!(
            ["shop.test||", "shop.test||http"].contains(&local.as_str()),
            "{local}"
        );
        assert_eq!(
            get(&[
                ("X-Forwarded-Host", "abc.ngrok-free.app"),
                ("X-Forwarded-Proto", "https"),
            ])
            .await,
            "abc.ngrok-free.app|on|https"
        );
        assert_eq!(
            get(&[
                ("X-Forwarded-Host", "abc.ngrok-free.app"),
                ("X-Forwarded-Proto", "http"),
            ])
            .await,
            "abc.ngrok-free.app||http"
        );
    }

    /// ADR 0030: what a shared site's visitors can't reach, and that nothing changes locally.
    /// ADR 0032: Xdebug (really downloaded and loaded) sees only the requests that ask for it.
    async fn requests_that_ask_are_debugged(
        ctx: &InstallContext,
        sites: &Arc<SiteService>,
        php: &str,
        port: u16,
        project_dir: &Path,
    ) {
        use crate::services::config::ConfigService;
        use crate::services::debugging::DebuggingService;
        use crate::services::php_extensions::PhpExtensions;
        let sup = sites.supervisor();
        let config = ConfigService::new(
            Arc::clone(&ctx.db),
            Arc::clone(sup),
            Arc::clone(&ctx.probe),
            Arc::clone(&ctx.sink),
        );
        let extensions = Arc::new(PhpExtensions::new(
            Arc::clone(&ctx.db),
            ctx.paths.clone(),
            Arc::clone(&ctx.sink),
            Arc::clone(&ctx.probe),
            Arc::clone(sup),
            config,
        ));
        let debugging = Arc::new(DebuggingService::new(
            Arc::clone(&ctx.db),
            Arc::clone(&ctx.sink),
            Arc::clone(sites),
        ));
        let finish = async |started: Result<
            (String, std::thread::JoinHandle<()>),
            crate::error::IpcError,
        >| {
            let (id, handle) = started.unwrap();
            tokio::task::spawn_blocking(move || handle.join().unwrap())
                .await
                .unwrap();
            let op = ctx.db.read(|c| ops::get(c, &id)).unwrap();
            assert_eq!(op.status, OperationStatus::Succeeded, "{op:?}");
        };
        assert!(debugging.set(php, true).is_err(), "Xdebug isn't installed");
        finish(extensions.install(php, "xdebug")).await;
        finish(debugging.set(php, true)).await;
        assert!(extensions.remove(php, "xdebug").is_err(), "it's in use");

        let public = project_dir.join("public");
        let index = std::fs::read(public.join("index.php")).unwrap();
        let page = "<?php echo extension_loaded('xdebug') ? 'xdebug' : 'plain';";
        std::fs::write(public.join("index.php"), page).unwrap();
        std::fs::write(public.join("x.php"), page).unwrap();
        let get = async |path: &str, cookie: Option<&str>, visitor: bool| {
            let mut req = reqwest::Client::new()
                .get(format!("http://127.0.0.1:{port}{path}"))
                .header("Host", "shop.test");
            if let Some(c) = cookie {
                req = req.header("Cookie", c);
            }
            if visitor {
                req = req.header("X-Forwarded-Host", "abc.trycloudflare.com");
            }
            req.send().await.unwrap().text().await.unwrap()
        };
        // The front controller only takes over missing files on Apache with an .htaccess, so
        // a query on "/" stands for it there.
        for (path, cookie, visitor, wanted) in [
            ("/x.php", None, false, "plain"),
            ("/x.php?XDEBUG_TRIGGER=1", None, false, "xdebug"),
            ("/x.php?a=b&XDEBUG_SESSION_START=1", None, false, "xdebug"),
            ("/x.php?NOT_XDEBUG_TRIGGER=1", None, false, "plain"),
            ("/?XDEBUG_TRIGGER=1", None, false, "xdebug"),
            (
                "/x.php",
                Some("a=1; XDEBUG_SESSION=PHPSTORM"),
                false,
                "xdebug",
            ),
            ("/x.php", Some("XDEBUG_SESSION=1"), true, "plain"),
            ("/x.php?XDEBUG_TRIGGER=1", None, true, "plain"),
        ] {
            assert_eq!(
                get(path, cookie, visitor).await,
                wanted,
                "{path} {cookie:?} {visitor}"
            );
        }

        // An editor listening gets the connection for that request only.
        let editor = std::net::TcpListener::bind(("127.0.0.1", 9003)).unwrap();
        assert!(debugging.status(php).unwrap().editor_listening);
        let session = tokio::task::spawn_blocking(move || {
            use std::io::Read;
            let (mut s, _) = editor.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).unwrap();
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });
        assert_eq!(get("/x.php", None, false).await, "plain");
        assert_eq!(get("/x.php?XDEBUG_TRIGGER=1", None, false).await, "xdebug");
        let hello = session.await.unwrap();
        assert!(
            hello.contains("<init") && hello.contains("x.php"),
            "{hello}"
        );

        finish(debugging.set(php, false)).await;
        assert_eq!(get("/x.php?XDEBUG_TRIGGER=1", None, false).await, "plain");
        let backends = ctx.db.read(svcs::list).unwrap();
        assert_eq!(
            backends
                .iter()
                .filter(|s| s.lifecycle_adapter == "php")
                .count(),
            1,
            "the debug backend is gone"
        );
        // Left on: it has to survive the version change that follows.
        finish(debugging.set(php, true)).await;
        std::fs::write(public.join("index.php"), index).unwrap();
    }

    async fn visitors_are_kept_out_of_development(port: u16, project_dir: &Path) {
        let public = project_dir.join("public");
        std::fs::write(
            public.join("debug.php"),
            "<?php var_export(getenv('APP_DEBUG'));",
        )
        .unwrap();
        std::fs::write(public.join(".env"), "SECRET=1").unwrap();
        std::fs::create_dir_all(public.join(".well-known")).unwrap();
        std::fs::write(public.join(".well-known").join("x.txt"), "ok").unwrap();
        std::fs::create_dir_all(public.join("telescope")).unwrap();
        std::fs::write(public.join("telescope").join("x.txt"), "tool").unwrap();
        let get = async |path: &str, visitor: bool| {
            let mut req = reqwest::Client::new()
                .get(format!("http://127.0.0.1:{port}{path}"))
                .header("Host", "shop.test");
            if visitor {
                req = req
                    .header("X-Forwarded-Host", "abc.trycloudflare.com")
                    .header("X-Forwarded-Proto", "https");
            }
            let r = req.send().await.unwrap();
            let robots = r.headers().contains_key("x-robots-tag");
            assert_eq!(robots, visitor, "{path}: X-Robots-Tag");
            (r.status().as_u16(), r.text().await.unwrap())
        };
        for path in [
            "/telescope/x.txt",
            "/TELESCOPE/requests",
            "/%74elescope",
            "//telescope",
            "/index.php/telescope",
            "/index.php/%5Fdebugbar/open",
            "/_ignition/execute-solution",
            "/horizon",
            "/.env",
            "/%2Eenv",
            "/sub/.git/config",
            "/.well-known/.env",
        ] {
            assert_eq!(get(path, true).await.0, 404, "{path}");
        }
        assert_eq!(get("/telescope/x.txt", false).await, (200, "tool".into()));
        assert_eq!(get("/.well-known/x.txt", true).await, (200, "ok".into()));
        assert_eq!(
            get("/debug.php", false).await,
            (200, "false".into()),
            "not set"
        );
        assert_eq!(get("/debug.php", true).await, (200, "'false'".into()));
        for f in [".env", "telescope/x.txt"] {
            std::fs::remove_file(public.join(f)).unwrap();
        }
        std::fs::remove_dir(public.join("telescope")).unwrap();
    }

    /// A site with HTTPS redirects plain HTTP, keeping the path and query, but still answers
    /// tunnels (which forward over HTTP) itself.
    async fn plain_http_goes_to_https(port: u16, https_port: u16, project_dir: &Path) {
        assert!(project_dir.join("public").join("host.php").is_file());
        let head = raw_request(port, "GET /a%20b/c?x=1&y=%2F", "", b"");
        let line = |name: &str| {
            head.lines()
                .filter_map(|l| l.split_once(':'))
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.trim().to_owned())
        };
        assert!(head.starts_with("HTTP/1.1 307"), "{head}");
        assert_eq!(
            line("location").as_deref(),
            Some(format!("https://shop.test:{https_port}/a%20b/c?x=1&y=%2F").as_str()),
            "{head}"
        );
        assert!(line(SITE_HEADER).is_some(), "{head}");
        let post = raw_request(port, "POST /host.php", "", b"a=1");
        assert!(post.starts_with("HTTP/1.1 307"), "{post}");

        let through_tunnel = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{port}/host.php"))
            .header("Host", "shop.test")
            .header("X-Forwarded-Host", "abc.ngrok-free.app")
            .header("X-Forwarded-Proto", "https")
            .send()
            .await
            .unwrap();
        assert_eq!(through_tunnel.status(), 200);
        assert_eq!(
            through_tunnel.text().await.unwrap(),
            "abc.ngrok-free.app|on|https"
        );
    }

    /// Real PHP over cURL with the generated bundle: public sites work, and this site's
    /// certificate is accepted only while the local CA is trusted (here: in a private store).
    fn php_trusts_what_windows_trusts(
        paths: &DataPaths,
        certs: &CertificateService,
        php: &Path,
        https_port: u16,
    ) {
        let script = paths.root.join("tls.php");
        std::fs::write(
            &script,
            "<?php $c = curl_init($argv[1]); curl_setopt_array($c, [CURLOPT_RETURNTRANSFER => true, \
             CURLOPT_NOBODY => true, CURLOPT_RESOLVE => [\"shop.test:$argv[2]:127.0.0.1\"]]); \
             curl_exec($c); echo 'errno=', curl_errno($c);",
        )
        .unwrap();
        let get = |url: &str| {
            let out = crate::platform::process::run_captured_env(
                &php.join("php.exe"),
                &[
                    "-d",
                    "extension=curl",
                    &script.to_string_lossy(),
                    url,
                    &https_port.to_string(),
                ],
                &crate::services::ca_bundle::env(paths, Some(php)),
                Duration::from_secs(60),
            )
            .unwrap();
            format!("{out:?}")
        };
        let site = format!("https://shop.test:{https_port}/");
        certs.refresh_bundle();
        let untrusted = get(&site);
        assert!(untrusted.contains("errno=60"), "{untrusted}");
        let public = get("https://repo.packagist.org/packages.json");
        assert!(public.contains("errno=0"), "{public}");
        certs.trust_ca().unwrap();
        let trusted = get(&site);
        assert!(trusted.contains("errno=0"), "{trusted}");
        certs.untrust_ca().unwrap();
    }

    /// The web servers would pick the same HTTPS port (8443); run them one at a time.
    static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// `cargo test live_site -- --ignored` (downloads ~38 MB for Nginx, ~50 MB for Apache).
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "uses the network and real services"]
    async fn live_site_with_nginx_and_php() {
        live_site_with("nginx", "1.30.5").await;
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "uses the network and real services"]
    async fn live_site_with_apache_and_php() {
        live_site_with("apache", "2.4.72").await;
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "uses the network and real services"]
    async fn live_site_with_caddy_and_php() {
        live_site_with("caddy", "2.11.9").await;
    }

    /// `DEVLUMA_FRANKENPHP=<…rankenphp.exe> cargo test live_site_with_frankenphp -- --ignored`:
    /// the user's own FrankenPHP (unzipped from its Windows release), registered like a user
    /// would, serving the site with its built-in PHP.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "uses real services and a user-provided FrankenPHP"]
    async fn live_site_with_frankenphp() {
        live_site_with("frankenphp", "").await;
    }

    /// ADR 0023 on the real thing: PHP up and back down, then (Nginx) the web server, each
    /// time with the old version removed and the site answering from the new one.
    async fn versions_change_under_a_running_site(
        ctx: &InstallContext,
        manager: &Arc<InstallManager>,
        sites: &Arc<SiteService>,
        web: &ServiceInstance,
        web_port: u16,
    ) {
        use crate::services::versions::{ChangeRequest, LiveMover, VersionService};
        let service =
            VersionService::new(Arc::clone(manager), Arc::new(LiveMover(Arc::clone(sites))));
        let installed = |pkg: &str| -> Vec<installations::Installation> {
            ctx.db
                .read(installations::list)
                .unwrap()
                .into_iter()
                .filter(|i| {
                    i.package_id == pkg && i.status == installations::InstallStatus::Installed
                })
                .collect()
        };
        let change = async |pkg: &str, to: &str| {
            let old = installed(pkg).remove(0);
            let (started, h) = service
                .start(
                    ctx.clone(),
                    ChangeRequest {
                        installation_id: old.id.clone(),
                        version: to.into(),
                        architecture: Architecture::X64,
                        remove_old: true,
                    },
                )
                .unwrap();
            h.await.unwrap();
            let op = ctx.db.read(|c| ops::get(c, &started.operation_id)).unwrap();
            assert_eq!(
                op.status,
                OperationStatus::Succeeded,
                "{pkg} {to}: {:?}",
                op.safe_error_message
            );
            assert!(!Path::new(&old.install_path).exists(), "old {pkg} removed");
            let now = installed(pkg);
            assert_eq!(now.len(), 1);
            assert!(now[0].package_version_id.contains(&format!("@{to}")));
            now[0].clone()
        };
        let page = async || {
            reqwest::Client::builder()
                .resolve(
                    "shop.test",
                    std::net::SocketAddr::from(([127, 0, 0, 1], web_port)),
                )
                .build()
                .unwrap()
                .get(format!("http://shop.test:{web_port}/"))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap()
        };

        let php_dir = PathBuf::from(&installed("php")[0].install_path);
        // A setting of the user's, in the php.ini the install created, moves along.
        let ini = php_dir.join("php.ini");
        let text = std::fs::read_to_string(&ini).unwrap();
        std::fs::write(&ini, format!("{text}\nmemory_limit = 321M\n")).unwrap();
        let new = change("php", "8.5.14").await;
        assert!(new.is_global_default);
        let ini = std::fs::read_to_string(Path::new(&new.install_path).join("php.ini")).unwrap();
        assert!(ini.contains(&new.install_path) && !ini.contains("8.4.29"));
        assert!(ini.contains("memory_limit = 321M"));
        assert_eq!(page().await, "hello from PHP 8.5.14");
        // Debugging was on for the old version: Xdebug and the switch came along.
        let debugged = async || {
            reqwest::Client::new()
                .get(format!(
                    "http://127.0.0.1:{web_port}/x.php?XDEBUG_TRIGGER=1"
                ))
                .header("Host", "shop.test")
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap()
        };
        assert_eq!(debugged().await, "xdebug");
        change("php", "8.6.1").await;
        assert_eq!(page().await, "hello from PHP 8.6.1");
        change("php", "8.4.29").await;
        assert_eq!(page().await, "hello from PHP 8.4.29");

        if web.lifecycle_adapter == "nginx" {
            for version in ["1.31.6", "1.30.5"] {
                let new = change("nginx", version).await;
                let svc = ctx.db.read(|c| svcs::get(c, &web.id)).unwrap();
                assert_eq!(svc.package_installation_id, new.id);
                assert!(svc.observed_state.is_live(), "running again");
                assert_eq!(page().await, "hello from PHP 8.4.29");
            }
        }
    }

    /// Real web server + PHP from the bundled catalog: a PHP page served through FastCGI at a
    /// local domain, then over HTTPS with the local CA; an invalid config rejected with the
    /// previous one kept; and removal.
    async fn live_site_with(web_pkg: &str, web_version: &str) {
        let _serial = ONE_AT_A_TIME.lock().await;
        let catalog = Arc::new(crate::services::catalog::load());
        let dir = tempfile::tempdir().unwrap();
        let paths = DataPaths::under(&dir.path().join("Devluma"));
        paths.create_all().unwrap();
        let db = Arc::new(crate::persistence::test_support::db());
        let sink: Arc<dyn ProgressSink> = Arc::new(RecordingSink::default());
        let ctx = InstallContext {
            db: Arc::clone(&db),
            catalog: Arc::clone(&catalog),
            paths: paths.clone(),
            probe: Arc::new(ProcessProbe),
            sink: Arc::clone(&sink),
            download: DownloadOptions::default(),
        };
        let manager = Arc::new(InstallManager::default());
        let packages: &[(&str, &str)] = if web_pkg == "frankenphp" {
            &[("php", "8.4.29")]
        } else {
            &[(web_pkg, web_version), ("php", "8.4.29")]
        };
        // FrankenPHP is never downloaded: the user's own copy is registered (ADR 0019).
        let expected_php = if web_pkg == "frankenphp" {
            let exe = std::env::var("DEVLUMA_FRANKENPHP")
                .expect("set DEVLUMA_FRANKENPHP to frankenphp.exe from FrankenPHP's Windows zip");
            let status = crate::services::frankenphp::set_path(&db, &exe).unwrap();
            assert!(status.problem.is_none(), "{:?}", status.problem);
            status.php_version.unwrap()
        } else {
            "8.4.29".to_owned()
        };
        for &(pkg, version) in packages {
            let (started, h) = manager
                .start(
                    ctx.clone(),
                    InstallRequest {
                        package_id: pkg.into(),
                        version: version.into(),
                        architecture: Architecture::X64,
                    },
                )
                .unwrap();
            h.await.unwrap();
            let op = db.read(|c| ops::get(c, &started.operation_id)).unwrap();
            assert_eq!(
                op.status,
                OperationStatus::Succeeded,
                "{pkg}: {:?}",
                op.safe_error_message
            );
        }
        let insts = db.read(installations::list).unwrap();
        let inst = |p: &str| insts.iter().find(|i| i.package_id == p).unwrap().id.clone();
        db.write(|c| installations::set_global_default(c, &inst("php")))
            .unwrap();

        let sup = Supervisor::new(
            Arc::clone(&db),
            Arc::clone(&catalog),
            paths.clone(),
            Arc::clone(&sink),
            Arc::new(NoStates),
        );
        let _cleanup = crate::services::supervisor::StopAllOnDrop(Arc::clone(&sup));
        let web_port = free_port();
        let (op, h) = sup
            .create(CreateServiceRequest {
                installation_id: inst(web_pkg),
                name: "web".into(),
                port: web_port,
                // Caddy's admin API (graceful reload and stop go through it).
                admin_port: matches!(web_pkg, "caddy" | "frankenphp").then(free_port),
                data_path: None,
                use_existing_data: false,
            })
            .unwrap();
        h.await.unwrap();
        assert_eq!(
            db.read(|c| ops::get(c, &op)).unwrap().status,
            OperationStatus::Succeeded
        );
        let web = db
            .read(svcs::list)
            .unwrap()
            .into_iter()
            .find(|s| s.instance_name == "web")
            .unwrap();
        let (op, h) = sup.start(&web.id).unwrap();
        h.await.unwrap();
        assert_eq!(
            db.read(|c| ops::get(c, &op)).unwrap().status,
            OperationStatus::Succeeded
        );

        // A Laravel-shaped project whose front controller prints the PHP version.
        let project_dir = paths.www.join("shop");
        std::fs::create_dir_all(project_dir.join("public")).unwrap();
        std::fs::write(project_dir.join("artisan"), "").unwrap();
        std::fs::write(
            project_dir.join("public").join("index.php"),
            "<?php echo 'hello from PHP ', PHP_VERSION;",
        )
        .unwrap();
        let project = crate::services::projects::create(&db, &paths, "Shop", "shop", &[]).unwrap();
        assert_eq!(project.project_type.as_deref(), Some("laravel"));

        let (hosts_svc, hosts_file) = crate::services::hosts::test_support::service(
            Arc::clone(&db),
            &paths,
            "127.0.0.1 localhost\r\n",
        );
        let (cert_svc, _store) =
            crate::services::certificates::test_support::service(Arc::clone(&db), &paths);
        let cert_svc = Arc::new(cert_svc);
        let sites = SiteService::new(
            Arc::clone(&db),
            paths.clone(),
            Arc::clone(&sup),
            Arc::new(hosts_svc),
            Arc::clone(&cert_svc),
            Arc::clone(&sink),
        );
        let req = SiteRequest {
            node_script: None,
            site_id: None,
            project_id: project.id.clone(),
            domain: "Shop.Test".into(),
            web_server_service_id: web.id.clone(),
            use_php: true,
            document_root: None,
            manage_hosts: true,
            expected_hosts_sha256: None,
            https: false,
            aliases: Vec::new(),
            proxy_port: None,
            reverb: false,
            octane: false,
            hosts_by_caller: false,
        };
        let plan = sites.preview(&req).unwrap();
        let php_plan = plan.php.as_ref().unwrap();
        assert_eq!(php_plan.embedded, web_pkg == "frankenphp");
        if php_plan.embedded {
            assert_eq!(php_plan.version, expected_php);
            assert!(
                plan.warnings
                    .iter()
                    .any(|w| w.contains("pin doesn't apply")),
                "{:?}",
                plan.warnings
            );
        }
        assert_eq!(plan.domain.normalized, "shop.test");
        assert!(plan.document_root.ends_with("public"));
        assert!(
            plan.hosts
                .as_ref()
                .unwrap()
                .diff
                .contains("+127.0.0.1\tshop.test\t# managed by devluma")
        );

        let (op, h) = sites
            .apply(SiteRequest {
                node_script: None,
                site_id: Some(plan.site_id.clone()),
                ..req.clone()
            })
            .unwrap();
        h.await.unwrap();
        let op = db.read(|c| ops::get(c, &op)).unwrap();
        assert_eq!(
            op.status,
            OperationStatus::Succeeded,
            "{:?}",
            op.safe_error_message
        );
        assert!(
            std::fs::read_to_string(&hosts_file)
                .unwrap()
                .contains("127.0.0.1\tshop.test\t# managed by devluma")
        );

        let backends = db
            .read(svcs::list)
            .unwrap()
            .into_iter()
            .filter(|s| s.lifecycle_adapter == "php")
            .count();
        assert_eq!(
            backends,
            usize::from(web_pkg != "frankenphp"),
            "a php-cgi backend only when PHP isn't built in"
        );
        let check = sites.check_site(&plan.site_id);
        if check.status != Some(200) {
            // Show the web server's own explanation in the failure.
            let logs = sup.service_dir(&web.id).join("logs");
            let text: String = std::fs::read_dir(&logs)
                .into_iter()
                .flatten()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().contains("error"))
                .map(|e| {
                    let t = std::fs::read_to_string(e.path()).unwrap_or_default();
                    format!(
                        "--- {}\n{}",
                        e.path().display(),
                        t.lines().rev().take(15).collect::<Vec<_>>().join("\n")
                    )
                })
                .collect();
            panic!("{}\n{text}", check.message);
        }
        let body = reqwest::Client::builder()
            .resolve(
                "shop.test",
                std::net::SocketAddr::from(([127, 0, 0, 1], web_port)),
            )
            .build()
            .unwrap()
            .get(format!("http://shop.test:{web_port}/"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(body, format!("hello from PHP {expected_php}"));
        tunnel_requests_see_the_public_url(web_port, &project_dir).await;
        visitors_are_kept_out_of_development(web_port, &project_dir).await;
        if web_pkg != "frankenphp" {
            requests_that_ask_are_debugged(&ctx, &sites, &inst("php"), web_port, &project_dir)
                .await;
        }
        if web_pkg != "frankenphp" {
            versions_change_under_a_running_site(&ctx, &manager, &sites, &web, web_port).await;
        }

        if web_pkg == "frankenphp" {
            // FrankenPHP's PHP reads the php.ini Devluma keeps in the service folder (PHPRC),
            // with the bundled extensions it enabled.
            std::fs::write(
                project_dir.join("public").join("ini.php"),
                "<?php echo php_ini_loaded_file(), '|', extension_loaded('mbstring') ? 'mbstring' : '-';",
            )
            .unwrap();
            let ini = reqwest::Client::builder()
                .resolve(
                    "shop.test",
                    std::net::SocketAddr::from(([127, 0, 0, 1], web_port)),
                )
                .build()
                .unwrap()
                .get(format!("http://shop.test:{web_port}/ini.php"))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap();
            let expected = sup.service_dir(&web.id).join("php").join("php.ini");
            let (loaded, ext) = ini.split_once('|').unwrap_or_default();
            assert!(
                Path::new(loaded) == expected,
                "{ini} (expected {})",
                expected.display()
            );
            assert_eq!(ext, "mbstring");
        }

        if web_pkg == "caddy" {
            caddy_settings_take_effect(&db, &sup, &web.id, web_port, &project_dir);
        }

        // HTTPS with a certificate from the local CA, checked by a TLS client that trusts only
        // that CA (so the name-constrained chain must validate for real).
        let (op, h) = sites
            .apply(SiteRequest {
                node_script: None,
                site_id: Some(plan.site_id.clone()),
                https: true,
                aliases: vec!["Admin".into()],
                ..req.clone()
            })
            .unwrap();
        h.await.unwrap();
        let op = db.read(|c| ops::get(c, &op)).unwrap();
        assert_eq!(
            op.status,
            OperationStatus::Succeeded,
            "{:?}",
            op.safe_error_message
        );
        let site_row = db.read(|c| sites::get(c, &plan.site_id)).unwrap();
        assert!(site_row.ssl_enabled);
        let https_port = u16::try_from(site_row.https_port.unwrap()).unwrap();
        let ca = cert_svc.ca().unwrap().unwrap();
        assert!(
            !cert_svc.ca_trusted_now(&ca),
            "HTTPS setup never trusts the CA by itself"
        );
        let ca_pem = std::fs::read(&ca.certificate_path).unwrap();
        let tls = reqwest::Client::builder()
            .tls_certs_only([reqwest::Certificate::from_pem(&ca_pem).unwrap()])
            .resolve(
                "shop.test",
                std::net::SocketAddr::from(([127, 0, 0, 1], https_port)),
            )
            .build()
            .unwrap();
        let body = tls
            .get(format!("https://shop.test:{https_port}/"))
            .send()
            .await
            .expect("TLS handshake with the local CA's certificate")
            .text()
            .await
            .unwrap();
        assert_eq!(body, format!("hello from PHP {expected_php}"));
        plain_http_goes_to_https(web_port, https_port, &project_dir).await;
        // The extra domain: hosts entry, its own certificate name, and its own redirect.
        assert_eq!(site_row.aliases, ["admin.shop.test"]);
        assert!(
            std::fs::read_to_string(&hosts_file)
                .unwrap()
                .contains("127.0.0.1\tadmin.shop.test\t# managed by devluma")
        );
        let extra = reqwest::Client::builder()
            .tls_certs_only([reqwest::Certificate::from_pem(&ca_pem).unwrap()])
            .resolve(
                "admin.shop.test",
                std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
            )
            .build()
            .unwrap()
            .get(format!("http://admin.shop.test:{web_port}/"))
            .send()
            .await
            .expect("redirect and TLS for the extra domain");
        assert_eq!(
            extra.url().as_str(),
            format!("https://admin.shop.test:{https_port}/")
        );
        assert_eq!(extra.status(), 200);
        if web_pkg != "frankenphp" {
            let php = insts.iter().find(|i| i.package_id == "php").unwrap();
            php_trusts_what_windows_trusts(
                &paths,
                &cert_svc,
                Path::new(&php.install_path),
                https_port,
            );
        }
        let bound = db
            .read(|c| crate::persistence::certificates::for_site(c, &plan.site_id))
            .unwrap()
            .unwrap();
        assert!(
            cert_svc
                .delete(&bound.id)
                .unwrap_err()
                .message
                .contains("Turn off HTTPS"),
            "a certificate in use can't be deleted"
        );

        // An invalid config is rejected and the working one is kept (and still serving).
        let good_config = std::fs::read_to_string(&plan.config_path).unwrap();
        let custom = sup.service_dir(&web.id).join("conf").join(
            if matches!(web_pkg, "caddy" | "frankenphp") {
                "custom.caddy"
            } else {
                "custom.conf"
            },
        );
        std::fs::write(&custom, "this is not web server syntax {\n").unwrap();
        let (op, h) = sites
            .apply(SiteRequest {
                node_script: None,
                site_id: Some(plan.site_id.clone()),
                use_php: false,
                ..req.clone()
            })
            .unwrap();
        h.await.unwrap();
        let op = db.read(|c| ops::get(c, &op)).unwrap();
        assert_eq!(
            op.error_code.as_deref(),
            Some("CONFIG_INVALID"),
            "{:?}",
            op.safe_error_message
        );
        assert!(
            op.safe_error_message
                .unwrap()
                .contains("previous configuration was kept")
        );
        assert_eq!(
            std::fs::read_to_string(&plan.config_path).unwrap(),
            good_config
        );
        assert_eq!(sites.check_site(&plan.site_id).status, Some(200));
        std::fs::write(&custom, "").unwrap();

        // Changing the domain suffix renames the site: config, certificate and hosts entry.
        let rename = sites.plan_suffix_change(".TEST", "local").unwrap();
        assert_eq!(
            (rename.renames.len(), rename.skipped.len()),
            (1, 0),
            "{:?}",
            rename.skipped
        );
        assert_eq!(rename.renames[0].to, "shop.local");
        let hosts_diff = &rename.hosts.as_ref().unwrap().diff;
        assert!(hosts_diff.contains("+127.0.0.1\tshop.local\t# managed by devluma"));
        assert!(hosts_diff.contains("-127.0.0.1\tshop.test\t# managed by devluma"));
        let (op, h) = sites
            .change_suffix("test", "local", Some(rename.hosts.unwrap().sha256_before))
            .unwrap();
        h.await.unwrap();
        let op = db.read(|c| ops::get(c, &op)).unwrap();
        assert_eq!(
            op.status,
            OperationStatus::Succeeded,
            "{:?}",
            op.safe_error_message
        );
        let renamed = db.read(|c| sites::get(c, &plan.site_id)).unwrap();
        assert_eq!(renamed.domain, "shop.local");
        assert!(renamed.ssl_enabled && renamed.hosts_managed);
        let hosts_text = std::fs::read_to_string(&hosts_file).unwrap();
        assert!(hosts_text.contains("shop.local") && !hosts_text.contains("shop.test"));
        assert!(
            std::fs::read_to_string(&plan.config_path)
                .unwrap()
                .contains("shop.local")
        );
        assert_eq!(sites.check_site(&plan.site_id).status, Some(200));
        let renamed_cert = db
            .read(|c| crate::persistence::certificates::for_site(c, &plan.site_id))
            .unwrap()
            .unwrap();
        assert_ne!(renamed_cert.id, bound.id, "a certificate for the new name");
        let body = reqwest::Client::builder()
            .tls_certs_only([reqwest::Certificate::from_pem(&ca_pem).unwrap()])
            .resolve(
                "shop.local",
                std::net::SocketAddr::from(([127, 0, 0, 1], https_port)),
            )
            .build()
            .unwrap()
            .get(format!("https://shop.local:{https_port}/"))
            .send()
            .await
            .expect("TLS handshake for the renamed site")
            .text()
            .await
            .unwrap();
        assert_eq!(body, format!("hello from PHP {expected_php}"));
        assert!(
            sites
                .plan_suffix_change("test", "local")
                .unwrap()
                .renames
                .is_empty(),
            "nothing left under .test"
        );

        // Editing one site's domain moves its hosts entry: the old name goes out.
        let edit = SiteRequest {
            node_script: None,
            site_id: Some(plan.site_id.clone()),
            domain: "store.local".into(),
            https: true,
            ..req.clone()
        };
        let edit_plan = sites.preview(&edit).unwrap();
        let diff = &edit_plan.hosts.as_ref().unwrap().diff;
        assert!(
            diff.contains("+127.0.0.1	store.local") && diff.contains("-127.0.0.1	shop.local"),
            "{diff}"
        );
        assert!(
            edit_plan
                .warnings
                .iter()
                .any(|w| w.contains("is renamed to store.local"))
        );
        let (op, h) = sites.apply(edit).unwrap();
        h.await.unwrap();
        let op = db.read(|c| ops::get(c, &op)).unwrap();
        assert_eq!(
            op.status,
            OperationStatus::Succeeded,
            "{:?}",
            op.safe_error_message
        );
        let hosts_text = std::fs::read_to_string(&hosts_file).unwrap();
        assert!(
            hosts_text.contains("store.local") && !hosts_text.contains("shop.local"),
            "{hosts_text}"
        );
        let edited = db.read(|c| sites::get(c, &plan.site_id)).unwrap();
        assert_eq!(edited.domain, "store.local");
        assert!(edited.hosts_managed);
        assert_eq!(sites.check_site(&plan.site_id).status, Some(200));
        let store_cert = db
            .read(|c| crate::persistence::certificates::for_site(c, &plan.site_id))
            .unwrap()
            .unwrap();

        // Removal takes out the hosts entry and the config.
        let (op, h) = sites.remove(&plan.site_id).unwrap();
        h.await.unwrap();
        assert_eq!(
            db.read(|c| ops::get(c, &op)).unwrap().status,
            OperationStatus::Succeeded
        );
        assert_eq!(
            std::fs::read_to_string(&hosts_file).unwrap(),
            "127.0.0.1 localhost\r\n"
        );
        assert!(!Path::new(&plan.config_path).exists());
        cert_svc.delete(&bound.id).unwrap();
        cert_svc.delete(&renamed_cert.id).unwrap();
        cert_svc.delete(&store_cert.id).unwrap();
        cert_svc.delete(&ca.id).unwrap();

        // Removing a project takes its sites with it: hosts entry and config file.
        let apply_new = |project_id: String| {
            let req = SiteRequest {
                node_script: None,
                project_id,
                ..req.clone()
            };
            let plan = sites.preview(&req).unwrap();
            let (op, h) = sites
                .apply(SiteRequest {
                    node_script: None,
                    site_id: Some(plan.site_id.clone()),
                    ..req
                })
                .unwrap();
            (plan, op, h)
        };
        let (again, op, h) = apply_new(project.id.clone());
        h.await.unwrap();
        let op = db.read(|c| ops::get(c, &op)).unwrap();
        assert_eq!(
            op.status,
            OperationStatus::Succeeded,
            "{:?}",
            op.safe_error_message
        );
        let left_behind = std::fs::read_to_string(&again.config_path).unwrap();
        sites.remove_project(&project.id).unwrap();
        assert_eq!(
            std::fs::read_to_string(&hosts_file).unwrap(),
            "127.0.0.1 localhost\r\n"
        );
        assert!(!Path::new(&again.config_path).exists());
        assert!(db.read(|c| projects::get(c, &project.id)).is_err());
        assert!(project_dir.join("artisan").exists(), "the folder stays");

        // A file an earlier version left for a removed site with the same domain is backed
        // up and taken out instead of making the web server reject the new site.
        let orphan =
            Path::new(&again.config_path).with_file_name("01ORPHANEDSITE0000000000000.conf");
        std::fs::write(
            &orphan,
            left_behind.replace(&again.site_id, "01ORPHANEDSITE0000000000000"),
        )
        .unwrap();
        let readded = crate::services::projects::create(&db, &paths, "Shop", "shop", &[]).unwrap();
        let (fresh, op, h) = apply_new(readded.id.clone());
        h.await.unwrap();
        let op = db.read(|c| ops::get(c, &op)).unwrap();
        assert_eq!(
            op.status,
            OperationStatus::Succeeded,
            "{:?}",
            op.safe_error_message
        );
        assert!(!orphan.exists());
        assert!(
            std::fs::read_dir(paths.backups.join("sites"))
                .unwrap()
                .flatten()
                .any(|e| e
                    .file_name()
                    .to_string_lossy()
                    .starts_with("01ORPHANEDSITE0000000000000-"))
        );
        assert_eq!(sites.check_site(&fresh.site_id).status, Some(200));
        sites.remove_project(&readded.id).unwrap();

        // Stop everything Devluma started.
        let all = db.read(svcs::list).unwrap();
        for s in all.iter().filter(|s| s.observed_state.is_live()) {
            let (op, h) = sup.stop(&s.id).unwrap();
            h.await.unwrap();
            assert_eq!(
                db.read(|c| ops::get(c, &op)).unwrap().status,
                OperationStatus::Succeeded
            );
        }
    }
}

/// Proxy sites on the real web servers: `cargo test live_proxy_site -- --ignored` (~50 MB).
#[cfg(test)]
mod live_proxy {
    use super::*;
    use crate::persistence::operations as ops;
    use crate::services::supervisor::tests::{LiveEnv, free_port};
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};

    fn head(s: &mut TcpStream) -> String {
        let mut out = Vec::new();
        let mut b = [0u8; 1];
        while !out.ends_with(b"\r\n\r\n") && s.read(&mut b).unwrap_or(0) == 1 {
            out.push(b[0]);
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    /// An app that answers with the request it got, and echoes once after an upgrade.
    fn app(listener: TcpListener) {
        std::thread::spawn(move || {
            for s in listener.incoming().flatten() {
                std::thread::spawn(move || {
                    let mut s = s;
                    let request = head(&mut s);
                    if request.to_ascii_lowercase().contains("upgrade: websocket") {
                        let _ = s.write_all(
                            b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
                        );
                        let mut b = [0u8; 4];
                        if s.read_exact(&mut b).is_ok() {
                            let _ = s.write_all(&b);
                        }
                    } else {
                        let status = if request.contains(" /own-502 ") {
                            "502 Bad Gateway"
                        } else {
                            "200 OK"
                        };
                        let _ = write!(
                            s,
                            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{request}",
                            request.len()
                        );
                    }
                });
            }
        });
    }

    fn get(port: u16, path: &str, extra: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        write!(
            s,
            "GET {path} HTTP/1.1\r\nHost: app.test\r\n{extra}Connection: close\r\n\r\n"
        )
        .unwrap();
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out);
        String::from_utf8_lossy(&out).to_ascii_lowercase()
    }

    async fn proxy_on(package: &str, version: &str) {
        let env = LiveEnv::install(&[(package, version)]).await;
        let web_port = free_port();
        let web = env
            .create(
                package,
                "web",
                web_port,
                (package == "caddy").then(free_port),
            )
            .await;
        env.start(&web).await;
        std::fs::create_dir_all(env.paths.www.join("app")).unwrap();
        std::fs::write(env.paths.www.join("app").join("package.json"), "{}").unwrap();
        let project =
            crate::services::projects::create(&env.db, &env.paths, "App", "app", &[]).unwrap();
        let (hosts, _file) = crate::services::hosts::test_support::service(
            Arc::clone(&env.db),
            &env.paths,
            "127.0.0.1 localhost\r\n",
        );
        let (certs, _store) =
            crate::services::certificates::test_support::service(Arc::clone(&env.db), &env.paths);
        let certs = Arc::new(certs);
        let sites = SiteService::new(
            Arc::clone(&env.db),
            env.paths.clone(),
            Arc::clone(&env.sup),
            Arc::new(hosts),
            Arc::clone(&certs),
            Arc::new(crate::services::journal::test_support::RecordingSink::default()),
        );
        let app_port = free_port();
        let mut req = SiteRequest {
            node_script: None,
            site_id: None,
            project_id: project.id.clone(),
            domain: "app.test".into(),
            web_server_service_id: web.clone(),
            use_php: true,
            document_root: None,
            manage_hosts: true,
            expected_hosts_sha256: None,
            https: false,
            aliases: Vec::new(),
            proxy_port: Some(web_port),
            reverb: false,
            octane: false,
            hosts_by_caller: false,
        };
        let refused = sites.preview(&req).unwrap_err();
        assert!(refused.message.contains("own port"), "{}", refused.message);
        req.proxy_port = Some(app_port);
        let plan = sites.preview(&req).unwrap();
        assert!(plan.php.is_none());
        req.site_id = Some(plan.site_id.clone());
        let apply = async |req: &SiteRequest| {
            let (op, h) = sites.apply(req.clone()).unwrap();
            h.await.unwrap();
            let op = env.db.read(|c| ops::get(c, &op)).unwrap();
            assert_eq!(
                op.status,
                crate::domain::operation::OperationStatus::Succeeded,
                "{:?}",
                op.safe_error_message
            );
        };
        apply(&req).await;

        // Nothing listens yet: Devluma's page, not the web server's.
        let check = sites.check_site(&plan.site_id);
        assert!(
            check.message.contains("no app answers on port"),
            "{}",
            check.message
        );
        let page = get(web_port, "/", "");
        assert!(
            // Apache says 503 when it can't connect.
            (page.starts_with("http/1.1 502") || page.starts_with("http/1.1 503"))
                && page.contains("waiting for your app"),
            "{page}"
        );
        assert!(page.contains("content-type: text/html"), "{page}");

        // An app that only listens on [::1], like Vite; found within a few seconds.
        app(TcpListener::bind(("::1", app_port)).unwrap());
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let answer = loop {
            let a = get(web_port, "/a?b=1", "");
            if a.starts_with("http/1.1 200") || std::time::Instant::now() > deadline {
                break a;
            }
            std::thread::sleep(Duration::from_millis(300));
        };
        assert!(answer.starts_with("http/1.1 200"), "{answer}");
        assert!(answer.contains("get /a?b=1 http/1.1"), "{answer}");
        assert!(answer.contains("\r\nhost: app.test\r\n"), "{answer}");
        assert!(answer.contains("x-forwarded-proto: http\r\n"), "{answer}");
        assert!(answer.contains("x-forwarded-for: 127.0.0.1"), "{answer}");
        let own = get(web_port, "/own-502", "");
        assert!(
            own.starts_with("http/1.1 502") && own.contains("get /own-502"),
            "the app's own errors aren't replaced: {own}"
        );

        // A tunnel's visitor: the app sees the public address.
        let tunnel = get(
            web_port,
            "/",
            "X-Forwarded-Host: x.ngrok.app\r\nX-Forwarded-Proto: https\r\n",
        );
        assert!(tunnel.contains("\r\nhost: x.ngrok.app\r\n"), "{tunnel}");
        assert!(
            tunnel.contains("x-forwarded-host: x.ngrok.app\r\n"),
            "{tunnel}"
        );
        assert!(tunnel.contains("x-forwarded-proto: https\r\n"), "{tunnel}");
        assert!(tunnel.contains("x-robots-tag: noindex"), "{tunnel}");
        let visitor = "X-Forwarded-Host: x.ngrok.app\r\n";
        for path in [
            "/.env",
            "/@fs/c:/app/.env.local?raw",
            "/.git/config",
            "/_profiler",
        ] {
            let blocked = get(web_port, path, visitor);
            assert!(blocked.starts_with("http/1.1 404"), "{path}: {blocked}");
            assert!(
                get(web_port, path, "").starts_with("http/1.1 200"),
                "{path}"
            );
        }
        // Vite serves an app's modules from here.
        let module = get(web_port, "/node_modules/.vite/deps/vue.js", visitor);
        assert!(module.starts_with("http/1.1 200"), "{module}");

        // WebSocket: upgraded, then bytes both ways.
        let mut ws = TcpStream::connect(("127.0.0.1", web_port)).unwrap();
        ws.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        ws.write_all(
            b"GET /hmr HTTP/1.1\r\nHost: app.test\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
              Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
        )
        .unwrap();
        let upgraded = head(&mut ws);
        assert!(upgraded.starts_with("HTTP/1.1 101"), "{upgraded}");
        ws.write_all(b"ping").unwrap();
        let mut echo = [0u8; 4];
        ws.read_exact(&mut echo).unwrap();
        assert_eq!(&echo, b"ping");

        // HTTPS: the app hears about it, and http:// redirects.
        req.https = true;
        apply(&req).await;
        let site = env.db.read(|c| sites::get(c, &plan.site_id)).unwrap();
        let https_port = u16::try_from(site.https_port.unwrap()).unwrap();
        let ca = certs.ca().unwrap().unwrap();
        let pem = std::fs::read(&ca.certificate_path).unwrap();
        let body = reqwest::Client::builder()
            .tls_certs_only([reqwest::Certificate::from_pem(&pem).unwrap()])
            .resolve(
                "app.test",
                std::net::SocketAddr::from(([127, 0, 0, 1], https_port)),
            )
            .build()
            .unwrap()
            .get(format!("https://app.test:{https_port}/s"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
            .to_ascii_lowercase();
        assert!(body.contains("x-forwarded-proto: https"), "{body}");
        let plain = get(web_port, "/s", "");
        assert!(plain.starts_with("http/1.1 307"), "{plain}");

        env.stop_cleanly(&web, false).await;
    }

    /// Laravel Reverb behind a site (ADR 0035). `DEVLUMA_REVERB_PROJECT` is a Laravel app
    /// with laravel/reverb installed; a copy of it is used.
    async fn reverb_on(package: &str, version: &str) {
        let source = std::env::var("DEVLUMA_REVERB_PROJECT").expect("DEVLUMA_REVERB_PROJECT");
        let env = LiveEnv::install(&[(package, version), ("php", "8.5.14")]).await;
        let web_port = free_port();
        let web = env
            .create(
                package,
                "web",
                web_port,
                (package == "caddy").then(free_port),
            )
            .await;
        env.start(&web).await;
        let folder = env.paths.www.join("chat");
        let copied = std::process::Command::new("robocopy")
            .args([source.as_str(), &folder.display().to_string()])
            .args(["/E", "/NFL", "/NDL", "/NJH", "/NJS", "/MT:8"])
            .output()
            .unwrap();
        assert!(copied.status.code().unwrap_or(16) < 8, "robocopy");
        let dotenv = std::fs::read_to_string(folder.join(".env")).unwrap_or_default();
        std::fs::write(
            folder.join(".env"),
            format!(
                "{dotenv}\nREVERB_APP_ID=1\nREVERB_APP_KEY=livekey\nREVERB_APP_SECRET=livesecret\n"
            ),
        )
        .unwrap();
        // The app's own page under /app/ keeps working.
        std::fs::create_dir_all(folder.join("public").join("app")).unwrap();
        std::fs::write(
            folder.join("public").join("app").join("own.txt"),
            "own page",
        )
        .unwrap();
        let project =
            crate::services::projects::create(&env.db, &env.paths, "Chat", "chat", &[]).unwrap();
        let php = env.installation("php");
        env.db
            .write(|c| crate::persistence::projects::pin_runtime(c, &project.id, &php.id))
            .unwrap();
        let (hosts, _file) = crate::services::hosts::test_support::service(
            Arc::clone(&env.db),
            &env.paths,
            "127.0.0.1 localhost\r\n",
        );
        let (certs, _store) =
            crate::services::certificates::test_support::service(Arc::clone(&env.db), &env.paths);
        let sites = SiteService::new(
            Arc::clone(&env.db),
            env.paths.clone(),
            Arc::clone(&env.sup),
            Arc::new(hosts),
            Arc::new(certs),
            Arc::new(crate::services::journal::test_support::RecordingSink::default()),
        );
        let mut req = SiteRequest {
            node_script: None,
            site_id: None,
            project_id: project.id.clone(),
            domain: "app.test".into(),
            web_server_service_id: web.clone(),
            use_php: true,
            document_root: None,
            manage_hosts: false,
            expected_hosts_sha256: None,
            https: false,
            aliases: Vec::new(),
            proxy_port: None,
            reverb: true,
            octane: false,
            hosts_by_caller: false,
        };
        let plan = sites.preview(&req).unwrap();
        req.site_id = Some(plan.site_id.clone());
        let apply = async |req: &SiteRequest| {
            let (op, h) = sites.apply(req.clone()).unwrap();
            h.await.unwrap();
            let op = env.db.read(|c| ops::get(c, &op)).unwrap();
            assert_eq!(
                op.status,
                crate::domain::operation::OperationStatus::Succeeded,
                "{:?}",
                op.safe_error_message
            );
        };
        apply(&req).await;
        let view = sites.list().unwrap()[0].reverb.clone().unwrap();
        let port = plan.reverb.unwrap().port;
        assert_eq!(view.port, Some(i64::from(port)));

        // The Pusher protocol's greeting, through the site.
        let connect = |key: &str| {
            let mut ws = TcpStream::connect(("127.0.0.1", web_port)).unwrap();
            ws.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            write!(
                ws,
                "GET /app/{key}?protocol=7&client=js&version=8.4.0 HTTP/1.1\r\nHost: app.test\r\n\
                 Upgrade: websocket\r\nConnection: Upgrade\r\nOrigin: http://app.test\r\n\
                 Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
            )
            .unwrap();
            let upgraded = head(&mut ws);
            assert!(upgraded.starts_with("HTTP/1.1 101"), "{upgraded}");
            let mut frame = [0u8; 4096];
            let n = ws.read(&mut frame).unwrap();
            (ws, String::from_utf8_lossy(&frame[..n]).into_owned())
        };
        let (_ws, hello) = connect("livekey");
        assert!(hello.contains("pusher:connection_established"), "{hello:?}");
        assert!(!connect("wrong").1.contains("connection_established"));
        let own = get(web_port, "/app/own.txt", "");
        assert!(
            own.starts_with("http/1.1 200") && own.contains("own page"),
            "{own}"
        );
        let missing = get(web_port, "/app/nothing", "");
        assert!(
            missing.starts_with("http/1.1 404") && missing.contains("x-powered-by: php"),
            "Laravel answers: {missing}"
        );
        // Reverb's own API isn't part of the site.
        assert!(get(web_port, "/apps/1/channels", "").starts_with("http/1.1 404"));

        // Applied again, it keeps running; without it, it's gone.
        apply(&req).await;
        assert!(crate::platform::ports::accepts_connections(
            port,
            Duration::from_secs(1)
        ));
        assert!(
            env.sup.remove(&view.service_id).is_err(),
            "belongs to its site"
        );
        req.reverb = false;
        apply(&req).await;
        assert!(sites.list().unwrap()[0].reverb.is_none());
        assert!(!crate::platform::ports::accepts_connections(
            port,
            Duration::from_secs(1)
        ));
        env.stop_cleanly(&web, false).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "uses the network, real services and a real Laravel app"]
    async fn live_reverb_on_nginx() {
        reverb_on("nginx", "1.30.5").await;
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "uses the network, real services and a real Laravel app"]
    async fn live_reverb_on_apache() {
        reverb_on("apache", "2.4.72").await;
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "uses the network, real services and a real Laravel app"]
    async fn live_reverb_on_caddy() {
        reverb_on("caddy", "2.11.9").await;
    }

    /// Laravel Octane of a site, together with Reverb (ADR 0036). `DEVLUMA_OCTANE_PROJECT` is a
    /// Laravel app with laravel/octane and laravel/reverb, file sessions and the routes used
    /// here; `DEVLUMA_FRANKENPHP` is frankenphp.exe.
    async fn octane_on(package: &str, version: &str) {
        let source = std::env::var("DEVLUMA_OCTANE_PROJECT").expect("DEVLUMA_OCTANE_PROJECT");
        let env = LiveEnv::install(&[(package, version), ("php", "8.5.14")]).await;
        let web_port = free_port();
        let web = env
            .create(
                package,
                "web",
                web_port,
                (package == "caddy").then(free_port),
            )
            .await;
        env.start(&web).await;
        let folder = env.paths.www.join("chat");
        let copied = std::process::Command::new("robocopy")
            .args([source.as_str(), &folder.display().to_string()])
            .args(["/E", "/NFL", "/NDL", "/NJH", "/NJS", "/MT:8"])
            .output()
            .unwrap();
        assert!(copied.status.code().unwrap_or(16) < 8, "robocopy");
        let dotenv = std::fs::read_to_string(folder.join(".env")).unwrap_or_default();
        std::fs::write(
            folder.join(".env"),
            format!(
                "{dotenv}\nREVERB_APP_ID=1\nREVERB_APP_KEY=livekey\nREVERB_APP_SECRET=livesecret\n"
            ),
        )
        .unwrap();
        // The app's own page under /app/ keeps working.
        std::fs::create_dir_all(folder.join("public").join("app")).unwrap();
        std::fs::write(
            folder.join("public").join("app").join("own.txt"),
            "own page",
        )
        .unwrap();
        let project =
            crate::services::projects::create(&env.db, &env.paths, "Chat", "chat", &[]).unwrap();
        let php = env.installation("php");
        env.db
            .write(|c| crate::persistence::projects::pin_runtime(c, &project.id, &php.id))
            .unwrap();
        // What Laravel needs from php-cgi once Octane is off.
        let ini = Path::new(&php.install_path).join("php.ini");
        let mut text = std::fs::read_to_string(&ini).unwrap();
        for ext in ["fileinfo", "mbstring", "openssl"] {
            text = text.replacen(&format!(";extension={ext}"), &format!("extension={ext}"), 1);
        }
        std::fs::write(&ini, text).unwrap();
        let (hosts, _file) = crate::services::hosts::test_support::service(
            Arc::clone(&env.db),
            &env.paths,
            "127.0.0.1 localhost\r\n",
        );
        let (certs, _store) =
            crate::services::certificates::test_support::service(Arc::clone(&env.db), &env.paths);
        let sites = SiteService::new(
            Arc::clone(&env.db),
            env.paths.clone(),
            Arc::clone(&env.sup),
            Arc::new(hosts),
            Arc::new(certs),
            Arc::new(crate::services::journal::test_support::RecordingSink::default()),
        );
        let mut req = SiteRequest {
            node_script: None,
            site_id: None,
            project_id: project.id.clone(),
            domain: "app.test".into(),
            web_server_service_id: web.clone(),
            use_php: true,
            document_root: None,
            manage_hosts: false,
            expected_hosts_sha256: None,
            https: false,
            aliases: Vec::new(),
            proxy_port: None,
            reverb: true,
            octane: true,
            hosts_by_caller: false,
        };
        let refused = sites.preview(&req).unwrap_err();
        assert!(
            refused.message.contains("FrankenPHP"),
            "{}",
            refused.message
        );
        let exe = std::env::var("DEVLUMA_FRANKENPHP").expect("DEVLUMA_FRANKENPHP");
        let status = crate::services::frankenphp::set_path(&env.db, &exe).unwrap();
        assert!(status.problem.is_none(), "{:?}", status.problem);
        let plan = sites.preview(&req).unwrap();
        req.site_id = Some(plan.site_id.clone());
        let apply = async |req: &SiteRequest| {
            let (op, h) = sites.apply(req.clone()).unwrap();
            h.await.unwrap();
            let op = env.db.read(|c| ops::get(c, &op)).unwrap();
            assert_eq!(
                op.status,
                crate::domain::operation::OperationStatus::Succeeded,
                "{:?}",
                op.safe_error_message
            );
        };
        apply(&req).await;
        let view = sites.list().unwrap()[0].octane.clone().unwrap();
        assert!(
            crate::services::supervisor::octane::worker_file(&folder).is_file(),
            "Octane's worker file is in the project"
        );
        let count = |headers: &str| {
            let a = get(web_port, "/count", headers);
            assert!(a.starts_with("http/1.1 200"), "{a}");
            a.split("\r\n\r\n").nth(1).unwrap_or_default().to_owned()
        };
        // Loaded once and kept: two workers count up. A visitor gets a request of its own.
        let highest = (0..8)
            .filter_map(|_| {
                count("")
                    .split_whitespace()
                    .find_map(|w| w.parse::<u32>().ok())
            })
            .max()
            .unwrap();
        assert!(highest >= 4, "kept in memory: {highest}");
        let visitor = "X-Forwarded-Host: x.trycloudflare.com\r\nX-Forwarded-Proto: https\r\n";
        for _ in 0..3 {
            let a = count(visitor);
            assert!(
                a.contains("1 classic https://x.trycloudflare.com/count"),
                "{a}"
            );
        }
        assert!(get(web_port, "/boom", "").contains("secret detail"));
        let hidden = get(web_port, "/boom", visitor);
        assert!(
            hidden.starts_with("http/1.1 500") && !hidden.contains("secret detail"),
            "{hidden}"
        );
        assert!(get(web_port, "/robots.txt", "").contains("user-agent"));
        assert!(get(web_port, "/app/nothing", "").starts_with("http/1.1 404"));

        let mut ws = TcpStream::connect(("127.0.0.1", web_port)).unwrap();
        ws.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        ws.write_all(
            b"GET /app/livekey?protocol=7 HTTP/1.1\r\nHost: app.test\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
              Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
        )
        .unwrap();
        let upgraded = head(&mut ws);
        assert!(upgraded.starts_with("HTTP/1.1 101"), "{upgraded}");
        let mut frame = [0u8; 4096];
        let n = ws.read(&mut frame).unwrap();
        assert!(String::from_utf8_lossy(&frame[..n]).contains("connection_established"));

        // An app that can't boot stops only its own server.
        let boot = folder.join("bootstrap").join("app.php");
        let good = std::fs::read(&boot).unwrap();
        std::fs::write(&boot, "<?php throw new Exception('broken');").unwrap();
        for step in ["stop", "start"] {
            let (op, h) = if step == "stop" {
                env.sup.stop(&view.service_id).unwrap()
            } else {
                env.sup.start(&view.service_id).unwrap()
            };
            h.await.unwrap();
            let status = env.db.read(|c| ops::get(c, &op)).unwrap().status;
            assert_eq!(
                status == crate::domain::operation::OperationStatus::Succeeded,
                step == "stop",
                "{step}: {}",
                std::fs::read_to_string(
                    env.sup
                        .service_dir(&view.service_id)
                        .join("logs")
                        .join("service.log")
                )
                .unwrap_or_default()
            );
        }
        assert!(get(web_port, "/", "").contains("waiting for your app"));
        std::fs::write(&boot, good).unwrap();
        env.start(&view.service_id).await;
        assert!(count("").contains("http"));

        req.octane = false;
        req.reverb = false;
        apply(&req).await;
        let site = &sites.list().unwrap()[0];
        assert!(site.octane.is_none() && site.site.proxy_port.is_none());
        assert!(count("").contains('1'), "php-cgi again");
        env.stop_cleanly(&web, false).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "uses the network, real services and a real Laravel app"]
    async fn live_octane_on_nginx() {
        octane_on("nginx", "1.30.5").await;
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "uses the network, real services and a real Laravel app"]
    async fn live_octane_on_apache() {
        octane_on("apache", "2.4.72").await;
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "uses the network, real services and a real Laravel app"]
    async fn live_octane_on_caddy() {
        octane_on("caddy", "2.11.9").await;
    }

    /// A real Vite app that Devluma runs with the project's Node.js (ADR 0028).
    async fn node_app_on(package: &str, version: &str) {
        let env = LiveEnv::install(&[(package, version), ("node", "24.21.0")]).await;
        let web_port = free_port();
        let web = env
            .create(
                package,
                "web",
                web_port,
                (package == "caddy").then(free_port),
            )
            .await;
        env.start(&web).await;
        let folder = env.paths.www.join("app");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(
            folder.join("package.json"),
            r#"{"private":true,"scripts":{"dev":"vite"},"devDependencies":{"vite":"latest"}}"#,
        )
        .unwrap();
        std::fs::write(folder.join("index.html"), "<h1>hello from vite</h1>").unwrap();
        let project =
            crate::services::projects::create(&env.db, &env.paths, "App", "app", &[]).unwrap();
        let node = env.installation("node");
        env.db
            .write(|c| crate::persistence::projects::pin_runtime(c, &project.id, &node.id))
            .unwrap();
        let (hosts, _file) = crate::services::hosts::test_support::service(
            Arc::clone(&env.db),
            &env.paths,
            "127.0.0.1 localhost\r\n",
        );
        let (certs, _store) =
            crate::services::certificates::test_support::service(Arc::clone(&env.db), &env.paths);
        let sites = SiteService::new(
            Arc::clone(&env.db),
            env.paths.clone(),
            Arc::clone(&env.sup),
            Arc::new(hosts),
            Arc::new(certs),
            Arc::new(crate::services::journal::test_support::RecordingSink::default()),
        );
        let mut req = SiteRequest {
            node_script: Some("dev".into()),
            site_id: None,
            project_id: project.id.clone(),
            domain: "app.test".into(),
            web_server_service_id: web.clone(),
            use_php: false,
            document_root: None,
            manage_hosts: true,
            expected_hosts_sha256: None,
            https: false,
            aliases: vec!["admin".into()],
            proxy_port: None,
            reverb: false,
            octane: false,
            hosts_by_caller: false,
        };
        let plan = sites.preview(&req).unwrap();
        req.site_id = Some(plan.site_id.clone());
        let app_port = plan.proxy_port.unwrap();
        let (op, h) = sites.apply(req.clone()).unwrap();
        h.await.unwrap();
        // Packages aren't installed yet: the site is there and the message says what to do.
        let op = env.db.read(|c| ops::get(c, &op)).unwrap();
        let message = op.safe_error_message.unwrap_or_default();
        assert!(message.contains("site is set up"), "{message}");
        assert!(message.contains("npm install"), "{message}");
        assert!(get(web_port, "/", "").contains("waiting for your app"));

        let node_dir = PathBuf::from(&node.install_path);
        let system = std::env::var("SystemRoot").unwrap();
        let installed = std::process::Command::new(node_dir.join("node.exe"))
            .arg(node_dir.join(r"node_modules\npm\bin\npm-cli.js"))
            .args(["install", "--no-audit", "--no-fund"])
            .current_dir(&folder)
            .env("PATH", format!(r"{};{system}\System32", node_dir.display()))
            .env("npm_config_cache", env.paths.root.join("npm-cache"))
            .output()
            .unwrap();
        assert!(
            installed.status.success(),
            "{}",
            String::from_utf8_lossy(&installed.stderr)
        );
        let app = sites.list().unwrap()[0].node_app.clone().unwrap();
        assert_eq!(app.script, "dev");
        env.start(&app.service_id).await;
        assert!(
            crate::platform::ports::accepts_connections(app_port, Duration::from_secs(2)),
            "on the port and address Devluma asked for"
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let page = loop {
            let a = get(web_port, "/", "");
            if a.starts_with("http/1.1 200") || std::time::Instant::now() > deadline {
                break a;
            }
            std::thread::sleep(Duration::from_millis(300));
        };
        assert!(
            page.starts_with("http/1.1 200")
                && page.contains("hello from vite")
                && page.contains("/@vite/client"),
            "{page}"
        );
        // Vite refuses unknown names; the site's own subdomain isn't one.
        let mut s = TcpStream::connect(("127.0.0.1", web_port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        s.write_all(b"GET / HTTP/1.1\r\nHost: admin.app.test\r\nConnection: close\r\n\r\n")
            .unwrap();
        let answer = head(&mut s);
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");

        // Applying again leaves the running app alone; "Start all" covers it.
        let pid = |id: &str| {
            env.db
                .read(|c| crate::persistence::services::get(c, id))
                .unwrap()
                .pid
        };
        let before = pid(&app.service_id);
        let (op, h) = sites.apply(req.clone()).unwrap();
        h.await.unwrap();
        let op = env.db.read(|c| ops::get(c, &op)).unwrap();
        assert_eq!(op.safe_error_message, None);
        assert!(before.is_some() && pid(&app.service_id) == before);
        let all = env
            .db
            .read(|c| crate::services::projects::services_to_start(c, &project.id))
            .unwrap();
        assert!(all.iter().any(|s| s.id == app.service_id));

        // Nobody uses it: stopped. A visit starts it; Devluma's own check doesn't. The
        // user's Stop is final until the app is started again.
        let (app_id, tunnels) = (
            app.service_id.clone(),
            crate::services::tunnels::TunnelService::new(
                Arc::clone(&env.db),
                env.paths.clone(),
                Arc::new(crate::services::journal::test_support::RecordingSink::default()),
            ),
        );
        let traffic = crate::services::app_traffic::AppTraffic::with_idle(
            Arc::clone(&env.db),
            Arc::clone(&env.sup),
            tunnels,
            Duration::from_secs(6),
        );
        let until = |what: &str, done: &dyn Fn() -> bool| {
            let deadline = std::time::Instant::now() + Duration::from_secs(60);
            while !done() {
                assert!(std::time::Instant::now() < deadline, "{what}");
                std::thread::sleep(Duration::from_millis(500));
                traffic.tick();
            }
        };
        let state = || {
            env.db
                .read(|c| crate::persistence::services::get(c, &app_id))
                .unwrap()
                .observed_state
        };
        // An open hot-reload socket keeps it running.
        traffic.tick();
        let mut ws = TcpStream::connect(("127.0.0.1", web_port)).unwrap();
        ws.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        ws.write_all(
            b"GET / HTTP/1.1\r\nHost: app.test\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
              Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\
              Sec-WebSocket-Protocol: vite-ping\r\n\r\n",
        )
        .unwrap();
        assert!(head(&mut ws).starts_with("HTTP/1.1 101"));
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(500));
            traffic.tick();
        }
        assert!(state().is_live(), "in use for longer than the idle time");
        drop(ws);
        until("stops when idle", &|| !state().is_live());
        assert!(
            sites
                .check_site(&plan.site_id)
                .message
                .contains("no app answers")
        );
        for _ in 0..4 {
            std::thread::sleep(Duration::from_millis(500));
            traffic.tick();
        }
        assert!(!state().is_live(), "a check isn't a visit");
        assert!(get(web_port, "/", "").contains("on the first visit"));
        until("a visit starts it", &|| {
            state() == crate::domain::service::ServiceState::Running
        });
        env.stop_cleanly(&app_id, false).await;
        let _ = get(web_port, "/", "");
        for _ in 0..6 {
            std::thread::sleep(Duration::from_millis(500));
            traffic.tick();
        }
        assert!(!state().is_live(), "the user stopped it");
        env.start(&app_id).await;

        // Stopping leaves no process (npm, cmd, Vite, esbuild); removing the site removes it.
        env.stop_cleanly(&app.service_id, false).await;
        assert!(crate::platform::ports::is_free(app_port));
        env.start(&app.service_id).await;
        let (_, h) = sites.remove(&plan.site_id).unwrap();
        h.await.unwrap();
        assert!(crate::platform::ports::is_free(app_port));
        assert!(sites.list().unwrap().is_empty());
        assert!(
            env.db
                .read(|c| crate::persistence::services::get(c, &app.service_id))
                .is_err()
        );
        assert!(folder.join("package.json").is_file());
        env.stop_cleanly(&web, false).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "uses the network and real services"]
    async fn live_node_app_on_nginx() {
        node_app_on("nginx", "1.30.5").await;
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "uses the network and real services"]
    async fn live_node_app_on_apache() {
        node_app_on("apache", "2.4.72").await;
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "uses the network and real services"]
    async fn live_node_app_on_caddy() {
        node_app_on("caddy", "2.11.9").await;
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "uses the network and real services"]
    async fn live_proxy_site_on_nginx() {
        proxy_on("nginx", "1.30.5").await;
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "uses the network and real services"]
    async fn live_proxy_site_on_apache() {
        proxy_on("apache", "2.4.72").await;
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "uses the network and real services"]
    async fn live_proxy_site_on_caddy() {
        proxy_on("caddy", "2.11.9").await;
    }
}
