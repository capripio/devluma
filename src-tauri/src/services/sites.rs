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
    /// PHP built into the web server (FrankenPHP): no backend, and the project's PHP pin
    /// doesn't apply.
    pub embedded: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SitePlan {
    pub site_id: String,
    pub domain: DomainCheck,
    pub url: String,
    pub document_root: String,
    pub config_path: String,
    pub config_text: String,
    pub config_diff: String,
    pub php: Option<PhpChoice>,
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
fn http_probe(domain: &str, port: u16) -> std::io::Result<(u16, Option<String>)> {
    use std::io::{Read, Write};
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let host = if port == 80 {
        domain.to_owned()
    } else {
        format!("{domain}:{port}")
    };
    write!(
        stream,
        "GET / HTTP/1.1\r\nHost: {host}\r\nUser-Agent: Devluma\r\nConnection: close\r\n\r\n"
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
pub struct SiteConfig<'a> {
    pub server: WebServerKind,
    pub site_id: &'a str,
    pub domain: &'a str,
    pub http_port: u16,
    pub document_root: &'a Path,
    /// The web server's install folder (nginx: `conf/fastcgi_params`).
    pub web_install: &'a Path,
    /// The web server service's folder (Apache: absolute log paths).
    pub service_dir: &'a Path,
    pub php: Option<PhpHandler>,
    pub https: Option<HttpsConfig>,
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
    // `devluma_php` (defined in the generated Caddyfile) is Caddy's php_fastcgi with the
    // Settings tab's timeout: `try_files {path} {path}/index.php index.php` (front controllers
    // such as Laravel's) and SCRIPT_FILENAME from the document root. FrankenPHP's is
    // `php_server`, which also serves static files, so no `file_server` follows it.
    let (php, files) = match c.php {
        Some(PhpHandler::FastCgi(p)) => (
            format!("\timport devluma_php {LOOPBACK}:{p}\n"),
            "\tfile_server\n",
        ),
        Some(PhpHandler::Embedded) => ("\timport devluma_php\n".to_owned(), ""),
        None => (String::new(), "\tfile_server\n"),
    };
    let body = format!(
        "\timport devluma_settings\n\
         \troot * \"{root}\"\n\
         \theader {SITE_HEADER} \"{site_id}\"\n\
         \tlog {{\n\
         \t\toutput file \"{logs}/site-{site_id}.access.log\"\n\
         \t}}\n\
         {php}\
         {files}",
        root = ng(c.document_root),
        logs = ng(&c.service_dir.join("logs")),
    );
    let mut out = format!(
        "# Managed by Devluma for {domain} (site {site_id}). Regenerated whenever the site is applied.\n\
         http://{domain}:{port} {{\n{body}}}\n",
        port = c.http_port,
    );
    if let Some(h) = &c.https {
        out.push_str(&format!(
            "https://{domain}:{port} {{\n\
             \ttls \"{cert}\" \"{key}\"\n{body}}}\n",
            port = h.port,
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
        "  ServerName {domain}\n\
         \x20 DocumentRoot \"{root}\"\n\
         \x20 ErrorLog \"{logs}/site-{site_id}.error.log\"\n\
         \x20 CustomLog \"{logs}/site-{site_id}.access.log\" common\n\
         \x20 Header always set {SITE_HEADER} \"{site_id}\"\n\
         \x20 <Directory \"{root}\">\n\
         \x20   Options FollowSymLinks\n\
         \x20   AllowOverride All\n\
         \x20   Require all granted\n\
         \x20 </Directory>\n",
    );
    match PhpHandler::fastcgi_port(c.php) {
        // Verified against Apache Lounge 2.4.69 + php-cgi on Windows:
        // - trailing slash: Apache appends the script path, and "…:9001C:/…" isn't an address;
        // - GENERIC: php-cgi isn't PHP-FPM;
        // - Apache then sends SCRIPT_FILENAME as "/C:/…", which PHP can't open ("No input
        //   file specified"), so the leading slash is removed.
        Some(p) => body.push_str(&format!(
            "  DirectoryIndex index.php index.html index.htm\n\
             \x20 <FilesMatch \"\\.php$\">\n\
             \x20   SetHandler \"proxy:fcgi://{LOOPBACK}:{p}/\"\n\
             \x20 </FilesMatch>\n\
             \x20 ProxyFCGIBackendType GENERIC\n\
             \x20 ProxyFCGISetEnvIf \"reqenv('SCRIPT_FILENAME') =~ m#^/([A-Za-z]:/.*)$#\" SCRIPT_FILENAME \"$1\"\n",
        )),
        None => body.push_str("  DirectoryIndex index.html index.htm\n"),
    }
    let mut out = format!(
        "# Managed by Devluma for {domain} (site {site_id}). Regenerated whenever the site is applied.\n\
         <VirtualHost {LOOPBACK}:{port}>\n{body}</VirtualHost>\n",
        port = c.http_port,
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
             \x20 SSLCertificateKeyFile \"{key}\"\n{body}</VirtualHost>\n",
            port = h.port,
            cert = ng(&h.certificate),
            key = ng(&h.key),
        ));
    }
    out
}

fn render_nginx(c: &SiteConfig<'_>) -> String {
    let (site_id, domain) = (c.site_id, c.domain);
    let mut body = format!(
        "  server_name {domain};\n\
         \x20 root \"{root}\";\n\
         \x20 access_log logs/site-{site_id}.access.log;\n\
         \x20 error_log logs/site-{site_id}.error.log;\n\
         \x20 add_header {SITE_HEADER} \"{site_id}\" always;\n",
        root = ng(c.document_root),
    );
    match PhpHandler::fastcgi_port(c.php) {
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
             \x20 index index.php index.html index.htm;\n\
             \x20 location / {{\n\
             \x20   try_files $uri $uri/ /index.php?$query_string;\n\
             \x20 }}\n\
             \x20 location ~ \\.php$ {{\n\
             \x20   try_files $uri =404;\n\
             \x20   fastcgi_pass {LOOPBACK}:{p};\n\
             \x20   fastcgi_index index.php;\n\
             \x20   include \"{params}\";\n\
             \x20   fastcgi_param SCRIPT_FILENAME $document_root$fastcgi_script_name;\n\
             \x20   fastcgi_param HTTP_HOST $devluma_host;\n\
             \x20   fastcgi_param HTTPS $devluma_https if_not_empty;\n\
             \x20 }}\n",
            params = ng(&c.web_install.join("conf").join("fastcgi_params")),
        )),
        None => body.push_str("  index index.html index.htm;\n"),
    }
    let mut out = format!(
        "# Managed by Devluma for {domain} (site {site_id}). Regenerated whenever the site is applied.\n\
         server {{\n\
         \x20 listen {LOOPBACK}:{port};\n{body}}}\n",
        port = c.http_port,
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
        let docroot_input = req
            .document_root
            .as_ref()
            .filter(|d| !d.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(super::projects::detect(&project_root).suggested_document_root)
            });
        let document_root = check_document_root(&project_root, &docroot_input)?;

        let php = if req.use_php && server == WebServerKind::Frankenphp {
            // FrankenPHP runs its own PHP: no backend, no project pin.
            Some(PhpChoice {
                installation_id: web_inst.id.clone(),
                version: super::frankenphp::php_version(&web_inst).unwrap_or_default(),
                port: 0,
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
            let port = self.supervisor.php_backend_port(&sel.installation_id)?;
            Some(PhpChoice {
                installation_id: sel.installation_id,
                version: sel.version,
                port,
                embedded: false,
            })
        } else {
            None
        };

        let https = if req.https {
            CertificateService::check_domains(std::slice::from_ref(&domain.normalized))?;
            let https_port = self.https_port(&web)?;
            let existing = self.certificates.find_for_domain(&domain.normalized)?;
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
            http_port: port,
            document_root: &document_root,
            server,
            web_install: &web_install,
            service_dir: &service_dir,
            php: php.as_ref().map(PhpChoice::handler),
            https: https_config,
        });
        let current = std::fs::read_to_string(&config_path).unwrap_or_default();
        let config_diff =
            crate::domain::hosts::diff(&current, &config_text, &config_path.display().to_string());

        // A renamed site's old hosts entry goes out in the same change.
        let previous = req
            .site_id
            .as_ref()
            .and_then(|id| self.db.read(|c| sites::get(c, id)).ok());
        let old_entry: Vec<String> = previous
            .as_ref()
            .filter(|p| p.hosts_managed && p.domain != domain.normalized && !req.hosts_by_caller)
            .map(|p| p.domain.clone())
            .into_iter()
            .collect();
        let add: Vec<ManagedEntry> = if req.manage_hosts && !req.hosts_by_caller {
            vec![ManagedEntry {
                ip: LOOPBACK.into(),
                domain: domain.normalized.clone(),
            }]
        } else {
            Vec::new()
        };
        let hosts = if add.is_empty() && old_entry.is_empty() {
            None
        } else {
            Some(self.hosts.plan_change(&add, &old_entry)?)
        };

        let mut warnings = domain.warnings.clone();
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
                domain.normalized
            ));
        }
        Ok(SitePlan {
            url: url_for(&domain.normalized, i64::from(port)),
            site_id,
            domain,
            document_root: document_root.display().to_string(),
            config_path: config_path.display().to_string(),
            config_text,
            config_diff,
            php,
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
                .ensure_php_backend(&php.installation_id, op)?;
            php.port = backend
                .port
                .and_then(|p| u16::try_from(p).ok())
                .unwrap_or(php.port);
        }
        let certificate = match &plan.https {
            Some(_) => {
                let _ = journal.progress(op, "Preparing the certificate", None, None);
                Some(self.certificates.for_domain(&plan.domain.normalized)?)
            }
            None => None,
        };
        plan.config_text = render_config(&SiteConfig {
            site_id: &plan.site_id,
            domain: &plan.domain.normalized,
            http_port: web.port.and_then(|p| u16::try_from(p).ok()).unwrap_or(80),
            document_root: Path::new(&plan.document_root),
            server,
            web_install: &web_install,
            service_dir: &service_dir,
            php: plan.php.as_ref().map(PhpChoice::handler),
            https: plan
                .https
                .as_ref()
                .zip(certificate.as_ref())
                .map(|(h, c)| HttpsConfig {
                    port: h.port,
                    certificate: PathBuf::from(&c.certificate_path),
                    key: PathBuf::from(&c.private_key_path),
                }),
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
            config_hash: Some(crate::platform::windows::hosts_file::sha256_hex(
                plan.config_text.as_bytes(),
            )),
            status: "active".into(),
            hosts_managed: false,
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

        // 5. Health check (only meaningful if the web server is running).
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
        // A reload is asynchronous: give new workers a moment to pick up the config.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match http_probe(&site.domain, port) {
                Ok((status, Some(id))) if id == site.id => {
                    return SiteCheck {
                        message: format!("{url} answered with HTTP {status}."),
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
                    let plan = me
                        .hosts
                        .plan_change(&[], std::slice::from_ref(&site.domain))?;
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
                .map(|s| s.domain.clone())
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
                    site,
                }
            })
            .collect())
    }

    /// Opens a site's URL in the default browser. Only URLs of existing sites can be opened.
    pub fn open(&self, site_id: &str) -> Result<String, IpcError> {
        let site = self.db.read(|c| sites::get(c, site_id))?;
        let url = preferred_url(&site);
        crate::platform::windows::process::open_url(&url).map_err(|e| {
            IpcError::new(
                ErrorCode::Internal,
                format!("Could not open the browser: {e}"),
                true,
            )
        })?;
        Ok(url)
    }

    /// Re-applies `site` as it is, under another domain (hosts handled separately).
    fn rename_request(site: &Site, domain: &str) -> SiteRequest {
        SiteRequest {
            site_id: Some(site.id.clone()),
            project_id: site.project_id.clone(),
            domain: domain.to_owned(),
            web_server_service_id: site.web_server_service_id.clone(),
            use_php: site.php_installation_id.is_some(),
            document_root: Some(site.document_root.clone()),
            manage_hosts: false,
            expected_hosts_sha256: None,
            https: site.ssl_enabled,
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
        let req = Self::rename_request(&site, &site.domain);
        let plan = self.preview(&req)?;
        self.do_apply(op, &req, plan)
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
            let entry = DomainRename {
                site_id: site.id.clone(),
                project_name: project_name(&site.project_id),
                from: site.domain.clone(),
                to: new_domain.clone(),
                https: site.ssl_enabled,
                hosts_managed: site.hosts_managed,
            };
            // The same checks as editing the site by hand (name taken, HTTPS possible, …).
            match self.preview(&Self::rename_request(site, &new_domain)) {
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
            .map(|r| ManagedEntry {
                ip: LOOPBACK.into(),
                domain: r.to.clone(),
            })
            .collect();
        let remove: Vec<String> = with_entry.iter().map(|r| r.from.clone()).collect();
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
                    let req = Self::rename_request(&site, &r.to);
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
    fn renders_static_php_and_https_configs() {
        let base = SiteConfig {
            server: WebServerKind::Nginx,
            service_dir: Path::new(r"C:\Devluma\services\w1"),
            site_id: "s1",
            domain: "shop.test",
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
    }

    #[test]
    fn renders_apache_virtual_hosts() {
        let c = SiteConfig {
            server: WebServerKind::Apache,
            service_dir: Path::new(r"C:\Devluma\services\w2"),
            site_id: "s1",
            domain: "shop.test",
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
    }

    #[test]
    fn renders_caddy_site_blocks() {
        let c = SiteConfig {
            server: WebServerKind::Caddy,
            service_dir: Path::new(r"C:\Devluma\services\w3"),
            site_id: "s1",
            domain: "shop.test",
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
        assert!(!s.contains('\\'), "forward slashes only");
        assert_eq!(s.matches('{').count(), s.matches('}').count());

        let plain = render_config(&SiteConfig {
            php: None,
            https: None,
            ..c
        });
        assert!(!plain.contains("devluma_php") && !plain.contains("https://"));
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
        // The server may answer (and close) before reading a body it refuses.
        let _ = s.write_all(body);
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out);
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
            site_id: None,
            project_id: project.id.clone(),
            domain: "Shop.Test".into(),
            web_server_service_id: web.id.clone(),
            use_php: true,
            document_root: None,
            manage_hosts: true,
            expected_hosts_sha256: None,
            https: false,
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
                site_id: Some(plan.site_id.clone()),
                https: true,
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
                project_id,
                ..req.clone()
            };
            let plan = sites.preview(&req).unwrap();
            let (op, h) = sites
                .apply(SiteRequest {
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
