//! WordPress releases (ADR 0020 amendment 2026-12-31): which versions the app installer
//! offers, and the verified download of one of them into staging.
//!
//! - `refresh` asks wordpress.org's version API for the releases it still maintains and
//!   keeps the newest of the latest `LINES` release lines (cached for `CHECK_TTL`). The API
//!   only supplies version numbers and the PHP they need: download addresses are built here,
//!   on the hosts the catalog allows for WordPress.
//! - A release that is also in Devluma's catalog keeps the catalog's reviewed SHA-256. Any
//!   other is checked against the SHA-1 wordpress.org publishes next to the file (it
//!   publishes no SHA-256). That proves the download is the file wordpress.org serves; it
//!   isn't independent of wordpress.org.
//! - While nothing could be read, the catalog's own releases are offered, and `source` says
//!   why.
//!
//! `offered`/`choose` never touch the network, so plans stay fast and tests stay offline.

use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::composer::version_key;
use super::download::{self, DownloadError, DownloadOptions};
use super::journal::Journal;
use crate::domain::adapter::AdapterId;
use crate::domain::catalog::{Catalog, VersionManifest};
use crate::error::{ErrorCode, IpcError};
use crate::persistence::operations::EventLevel;
use crate::security::archive::{self, ExtractError, ExtractLimits};

pub const PACKAGE_ID: &str = "wordpress";
const API: &str = "https://api.wordpress.org/core/version-check/1.7/";
const SITE: &str = "https://wordpress.org";
/// Release lines offered (7.2, 7.1, 7.0).
const LINES: usize = 3;
const CHECK_TTL: Duration = Duration::from_secs(6 * 60 * 60);
/// How soon a failed check is tried again (plans are refreshed while the user types).
const RETRY_AFTER: Duration = Duration::from_secs(60);
/// 7.2's zip is 42 MB.
const MAX_ZIP_BYTES: u64 = 256 * 1024 * 1024;
const MAX_ANSWER_BYTES: usize = 1024 * 1024;
/// What WordPress needs when the release doesn't say (the catalog's releases).
const DEFAULT_MIN_PHP: (u64, u64) = (7, 4);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Digest {
    /// Reviewed and pinned in Devluma's catalog.
    Sha256(String),
    /// Published by wordpress.org next to the zip.
    Sha1(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub version: String,
    pub min_php: (u64, u64),
    pub url: String,
    pub size_bytes: u64,
    pub strip_components: u8,
    pub digest: Digest,
}

impl Release {
    fn from_catalog(v: &VersionManifest, min_php: (u64, u64)) -> Self {
        Self {
            version: v.version.clone(),
            min_php,
            url: v.source.url.clone(),
            size_bytes: v.source.size_bytes,
            strip_components: v.source.strip_components,
            digest: Digest::Sha256(v.integrity.sha256.clone()),
        }
    }

    /// "WordPress 7.2 (43 MB)".
    pub fn label(&self) -> String {
        format!(
            "WordPress {} ({} MB)",
            self.version,
            self.size_bytes.div_ceil(1_048_576)
        )
    }

    /// How the download is checked, for the plan.
    pub fn check(&self) -> &'static str {
        match self.digest {
            Digest::Sha256(_) => "check its SHA-256",
            Digest::Sha1(_) => "check it against the SHA-1 wordpress.org publishes",
        }
    }
}

#[derive(Default)]
struct State {
    /// The last list that could be read; kept when a later check fails.
    releases: Option<Vec<Release>>,
    /// Why the last check failed.
    error: Option<String>,
    next_check: Option<Instant>,
}

pub struct WordpressReleases {
    catalog: Arc<Catalog>,
    api: String,
    site: String,
    hosts: Vec<String>,
    state: Mutex<State>,
    /// One check at a time: the form asks for the list and the plan together.
    checking: tokio::sync::Mutex<()>,
}

/// The newest release of each of the latest `max` lines in a version-check answer, with the
/// lowest PHP (major, minor) it accepts. Pre-releases and anything malformed are left out.
fn parse_offers(json: &str, max: usize) -> Vec<(String, (u64, u64))> {
    let Ok(doc) = serde_json::from_str::<serde_json::Value>(json) else {
        return Vec::new();
    };
    let mut all: Vec<(String, (u64, u64))> = doc["offers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|o| {
            let version = o["version"].as_str().filter(|v| is_version(v))?;
            let php = super::apps::min_php_of(o["php_version"].as_str()?)?;
            Some((version.to_owned(), php))
        })
        .collect();
    all.sort_by_key(|(v, _)| std::cmp::Reverse(version_key(v)));
    let line = |v: &str| v.split('.').take(2).collect::<Vec<_>>().join(".");
    all.dedup_by_key(|(v, _)| line(v));
    all.truncate(max);
    all
}

/// `X.Y` or `X.Y.Z`, digits only (it becomes part of a download address).
fn is_version(v: &str) -> bool {
    let parts: Vec<&str> = v.split('.').collect();
    (2..=3).contains(&parts.len())
        && parts
            .iter()
            .all(|p| (1..=3).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()))
}

fn failed(code: ErrorCode, msg: impl Into<String>) -> IpcError {
    IpcError::new(code, msg, true)
}

fn cancelled() -> IpcError {
    IpcError::new(ErrorCode::ValidationError, "Cancelled.", false)
}

async fn get_text(client: &reqwest::Client, url: &str) -> Result<String, String> {
    let short = |e: reqwest::Error| e.without_url().to_string();
    let mut r = client.get(url).send().await.map_err(short)?;
    if !r.status().is_success() {
        return Err(format!("it answered HTTP {}", r.status().as_u16()));
    }
    let mut body = Vec::new();
    while let Some(chunk) = r.chunk().await.map_err(short)? {
        body.extend_from_slice(&chunk);
        if body.len() > MAX_ANSWER_BYTES {
            return Err("the answer is too large".into());
        }
    }
    String::from_utf8(body).map_err(|_| "the answer isn't text".into())
}

/// Size and published SHA-1 of a release that isn't in the catalog.
async fn describe(
    client: reqwest::Client,
    url: String,
    version: String,
    min_php: (u64, u64),
) -> Result<Release, String> {
    let sha1_url = format!("{url}.sha1");
    let size = async {
        let r = client
            .head(&url)
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?;
        if !r.status().is_success() {
            return Err(format!(
                "it answered HTTP {} for WordPress {version}",
                r.status().as_u16()
            ));
        }
        r.headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
            .filter(|n| (1..=MAX_ZIP_BYTES).contains(n))
            .ok_or_else(|| format!("it gave no usable size for WordPress {version}"))
    };
    let (size_bytes, sha1) = tokio::try_join!(size, get_text(&client, &sha1_url))?;
    let sha1 = sha1.trim().to_ascii_lowercase();
    if sha1.len() != 40 || !sha1.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("it publishes no SHA-1 for WordPress {version}"));
    }
    Ok(Release {
        version,
        min_php,
        url,
        size_bytes,
        // One top-level `wordpress/` folder.
        strip_components: 1,
        digest: Digest::Sha1(sha1),
    })
}

fn sha1_of(path: &Path) -> std::io::Result<String> {
    use sha1::Digest as _;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = sha1::Sha1::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok(hex::encode(hasher.finalize()));
        }
        hasher.update(&buf[..n]);
    }
}

impl WordpressReleases {
    pub fn new(catalog: Arc<Catalog>) -> Self {
        let hosts = catalog
            .package(PACKAGE_ID)
            .map(|p| p.manifest.allowed_hosts.clone())
            .unwrap_or_default();
        Self {
            catalog,
            api: API.to_owned(),
            site: SITE.to_owned(),
            hosts,
            state: Mutex::default(),
            checking: tokio::sync::Mutex::default(),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Reads the current releases from wordpress.org unless that was done recently. A
    /// failure keeps the last list, else the catalog's releases are offered.
    pub async fn refresh(&self) {
        // Without the catalog entry WordPress isn't offered at all.
        if self.catalog.package(PACKAGE_ID).is_none() {
            return;
        }
        let _one = self.checking.lock().await;
        if self.state().next_check.is_some_and(|t| Instant::now() < t) {
            return;
        }
        let result = self.read().await;
        let mut state = self.state();
        let wait = match result {
            Ok(releases) => {
                state.releases = Some(releases);
                state.error = None;
                CHECK_TTL
            }
            Err(e) => {
                state.error = Some(e);
                RETRY_AFTER
            }
        };
        state.next_check = Some(Instant::now() + wait);
    }

    async fn read(&self) -> Result<Vec<Release>, String> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("Devluma/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| e.to_string())?;
        let offers = parse_offers(&get_text(&client, &self.api).await?, LINES);
        if offers.is_empty() {
            return Err("it listed no releases".into());
        }
        let mut releases = Vec::new();
        let mut lookups = tokio::task::JoinSet::new();
        for (version, min_php) in offers {
            let pinned = self.catalog.package(PACKAGE_ID).and_then(|p| {
                p.versions
                    .iter()
                    .find(|v| v.version == version && v.architecture.runs_on_host())
            });
            match pinned {
                Some(v) => releases.push(Release::from_catalog(v, min_php)),
                None => {
                    let url = format!("{}/wordpress-{version}.zip", self.site);
                    lookups.spawn(describe(client.clone(), url, version, min_php));
                }
            }
        }
        // All or nothing: a list without the newest release would quietly offer an old one.
        while let Some(r) = lookups.join_next().await {
            releases.push(r.map_err(|_| "the check was interrupted")??);
        }
        releases.sort_by_key(|r| std::cmp::Reverse(version_key(&r.version)));
        Ok(releases)
    }

    /// Releases to choose from, newest first.
    pub fn offered(&self) -> Vec<Release> {
        if let Some(live) = &self.state().releases {
            return live.clone();
        }
        let mut list: Vec<Release> = self
            .catalog
            .package(PACKAGE_ID)
            .into_iter()
            .flat_map(|p| &p.versions)
            .filter(|v| v.superseded_by.is_none() && v.architecture.runs_on_host())
            .map(|v| Release::from_catalog(v, DEFAULT_MIN_PHP))
            .collect();
        list.sort_by_key(|r| std::cmp::Reverse(version_key(&r.version)));
        list
    }

    /// Where `offered` comes from ("Releases from …").
    pub fn source(&self) -> String {
        let state = self.state();
        match (&state.releases, &state.error) {
            (Some(_), _) => "wordpress.org".into(),
            (None, Some(e)) => format!(
                "Devluma's catalog, which may be older: wordpress.org couldn't be read ({e})"
            ),
            (None, None) => "Devluma's catalog".into(),
        }
    }

    /// The release to install: `version`, else the newest one PHP `php` can run.
    pub fn choose(&self, version: Option<&str>, php: (u64, u64)) -> Result<Release, String> {
        let offered = self.offered();
        let needs = |r: &Release| {
            format!(
                "WordPress {} needs PHP {}.{} or newer; this project uses PHP {}.{}.",
                r.version, r.min_php.0, r.min_php.1, php.0, php.1
            )
        };
        match version {
            Some(v) => {
                let r = offered
                    .into_iter()
                    .find(|r| r.version == v)
                    .ok_or_else(|| format!("WordPress {v} isn't offered."))?;
                if php < r.min_php {
                    return Err(needs(&r));
                }
                Ok(r)
            }
            None => match offered.iter().find(|r| php >= r.min_php) {
                Some(r) => Ok(r.clone()),
                None => Err(offered
                    .last()
                    .map_or("This catalog doesn't offer WordPress.".into(), needs)),
            },
        }
    }

    /// Downloads `release` for one project only: into `staging`, checked against its digest,
    /// unpacked safely into `staging\app`, and its version read from
    /// `wp-includes/version.php`. Nothing is installed in `bin`; the caller removes staging.
    pub async fn fetch(
        &self,
        journal: &Journal<'_>,
        op_id: &str,
        staging: &Path,
        opts: &DownloadOptions,
        release: &Release,
        cancel: &Arc<AtomicBool>,
    ) -> Result<(), IpcError> {
        std::fs::create_dir_all(staging)
            .map_err(|_| failed(ErrorCode::Internal, "Couldn't prepare the staging folder."))?;
        let archive_path = staging.join("wordpress.zip");
        let label = format!("Downloading WordPress {}", release.version);
        journal.progress(op_id, &label, None, None)?;
        let token = tokio_util::sync::CancellationToken::new();
        let mut last = Instant::now() - Duration::from_secs(1);
        let download = download::download(
            &release.url,
            &self.hosts,
            release.size_bytes,
            &archive_path,
            opts,
            &token,
            |received, total| {
                if last.elapsed() >= Duration::from_millis(250) || received == total {
                    last = Instant::now();
                    let _ =
                        journal.progress(op_id, &label, Some(received as i64), Some(total as i64));
                }
            },
        );
        tokio::pin!(download);
        let downloaded = loop {
            tokio::select! {
                r = &mut download => break r,
                () = tokio::time::sleep(Duration::from_millis(200)) => {
                    if cancel.load(Ordering::SeqCst) {
                        token.cancel();
                    }
                }
            }
        };
        let downloaded = match downloaded {
            Ok(d) => d,
            Err(DownloadError::Cancelled) => return Err(cancelled()),
            Err(e) => {
                return Err(failed(
                    ErrorCode::NetworkError,
                    format!("Downloading WordPress failed: {e}."),
                ));
            }
        };

        journal.progress(op_id, "Checking the WordPress download", None, None)?;
        let (kind, expected, got) = match &release.digest {
            Digest::Sha256(x) => ("SHA-256", x, downloaded.sha256.clone()),
            Digest::Sha1(x) => {
                let zip = archive_path.clone();
                let got = tauri::async_runtime::spawn_blocking(move || sha1_of(&zip))
                    .await
                    .map_err(|_| IpcError::internal())?
                    .map_err(|_| failed(ErrorCode::Internal, "Couldn't read the download."))?;
                ("SHA-1", x, got)
            }
        };
        if &got != expected {
            return Err(failed(
                ErrorCode::IntegrityError,
                format!(
                    "Checksum mismatch: expected {kind} {expected}, got {got}. The download was discarded."
                ),
            ));
        }
        journal.event(
            op_id,
            EventLevel::Info,
            &format!("WordPress {}: {kind} matches.", release.version),
            &serde_json::json!({ "url": release.url, "sha256": downloaded.sha256 }),
        )?;

        journal.progress(op_id, "Unpacking WordPress", None, None)?;
        let app_dir = staging.join("app");
        let limits = ExtractLimits::for_archive(release.size_bytes, release.strip_components);
        let (zip, dest, flag) = (archive_path.clone(), app_dir.clone(), Arc::clone(cancel));
        tauri::async_runtime::spawn_blocking(move || {
            archive::extract_zip(&zip, &dest, limits, &flag)
        })
        .await
        .map_err(|_| IpcError::internal())?
        .map_err(|e| match e {
            ExtractError::Cancelled => cancelled(),
            other => failed(
                ErrorCode::IntegrityError,
                format!("The WordPress archive was rejected: {other}."),
            ),
        })?;
        let _ = std::fs::remove_file(&archive_path);
        let text =
            std::fs::read_to_string(app_dir.join(r"wp-includes\version.php")).unwrap_or_default();
        match AdapterId::Wordpress.parse_version(&text) {
            Some(found) if found == release.version => Ok(()),
            found => Err(failed(
                ErrorCode::IntegrityError,
                format!(
                    "The download says it's WordPress {}, expected {}.",
                    found.as_deref().unwrap_or("(unknown)"),
                    release.version
                ),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::operations::NewOperation;
    use crate::security::archive::test_zip;
    use crate::services::download::test_server::{Route, TestServer, serve};
    use crate::services::journal::test_support::RecordingSink;

    /// Shaped like api.wordpress.org's version-check 1.7 answer (2026-12-30).
    const OFFERS: &str = r#"{"offers":[
        {"response":"upgrade","version":"7.2","php_version":"7.4"},
        {"response":"autoupdate","version":"7.2","php_version":"7.4"},
        {"response":"development","version":"7.3-beta1","php_version":"8.0"},
        {"response":"autoupdate","version":"7.1.4","php_version":"7.4"},
        {"response":"autoupdate","version":"7.0.9","php_version":"7.2.24"},
        {"response":"autoupdate","version":"6.9.12","php_version":"7.2.24"},
        {"response":"autoupdate","version":"../evil","php_version":"7.4"}]}"#;

    fn zip(version: &str) -> Vec<u8> {
        let php = format!("<?php\n$wp_version = '{version}';\n");
        test_zip::build(&[("wordpress/wp-includes/version.php", php.as_bytes())])
    }

    fn sha1_hex(bytes: &[u8]) -> Vec<u8> {
        use sha1::Digest as _;
        hex::encode(sha1::Sha1::digest(bytes)).into_bytes()
    }

    /// wordpress.org with 7.2 (`body`, and the SHA-1 of `published`) and 7.0.9.
    fn server(body: Vec<u8>, published: &[u8]) -> TestServer {
        serve(vec![
            ("/check", Route::Bytes(OFFERS.into())),
            ("/wordpress-7.2.zip", Route::Bytes(body)),
            ("/wordpress-7.2.zip.sha1", Route::Bytes(sha1_hex(published))),
            ("/wordpress-7.0.9.zip", Route::Bytes(zip("7.0.9"))),
            (
                "/wordpress-7.0.9.zip.sha1",
                Route::Bytes(sha1_hex(&zip("7.0.9"))),
            ),
        ])
    }

    fn releases(base: &str) -> WordpressReleases {
        let mut r = WordpressReleases::new(Arc::new(crate::services::catalog::load()));
        r.api = format!("{base}/check");
        r.site = base.to_owned();
        r.hosts = vec!["127.0.0.1".into()];
        r
    }

    fn versions(r: &WordpressReleases) -> Vec<String> {
        r.offered().into_iter().map(|r| r.version).collect()
    }

    async fn fetch(r: &WordpressReleases, release: &Release) -> (tempfile::TempDir, IpcError) {
        let (dir, result) = try_fetch(r, release, false).await;
        (dir, result.unwrap_err())
    }

    async fn try_fetch(
        r: &WordpressReleases,
        release: &Release,
        cancel: bool,
    ) -> (tempfile::TempDir, Result<(), IpcError>) {
        let db = crate::persistence::test_support::db();
        let sink = RecordingSink::default();
        let journal = Journal::new(&db, &sink);
        let op = journal
            .start(&NewOperation {
                operation_type: "create_app_project",
                target_type: None,
                target_id: None,
            })
            .unwrap();
        journal.running(&op.id).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let opts = DownloadOptions {
            allow_loopback_http: true,
            ..DownloadOptions::default()
        };
        let flag = Arc::new(AtomicBool::new(cancel));
        let result = r
            .fetch(
                &journal,
                &op.id,
                &dir.path().join("op"),
                &opts,
                release,
                &flag,
            )
            .await;
        (dir, result)
    }

    #[test]
    fn offers_give_the_newest_of_each_line_without_prereleases() {
        let v = parse_offers(OFFERS, 3);
        assert_eq!(
            v,
            [
                ("7.2".to_owned(), (7, 4)),
                ("7.1.4".to_owned(), (7, 4)),
                ("7.0.9".to_owned(), (7, 2)),
            ]
        );
        assert!(parse_offers("<html>", 3).is_empty());
        for bad in ["7", "7.2-RC1", "7.2.1.1", "7..2", "7.2/../x", ""] {
            assert!(!is_version(bad), "{bad}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn live_releases_replace_the_catalogs_and_keep_its_pins() {
        let zip72 = zip("7.2");
        let s = server(zip72.clone(), &zip72);
        let r = releases(&s.base);
        // Nothing read yet: the catalog.
        assert_eq!(r.source(), "Devluma's catalog");
        r.refresh().await;
        assert_eq!(r.source(), "wordpress.org", "{:?}", r.state().error);
        assert_eq!(versions(&r), ["7.2", "7.1.4", "7.0.9"]);
        let list = r.offered();
        assert!(matches!(list[0].digest, Digest::Sha1(_)));
        assert_eq!(list[0].size_bytes, zip72.len() as u64);
        assert!(
            matches!(list[1].digest, Digest::Sha256(_)),
            "7.1.4 is reviewed in the catalog"
        );

        let (dir, result) = try_fetch(&r, &list[0], false).await;
        result.unwrap();
        assert!(dir.path().join(r"op\app\wp-includes\version.php").is_file());
        assert!(!dir.path().join(r"op\wordpress.zip").exists());
        let (_dir, result) = try_fetch(&r, &list[0], true).await;
        assert_eq!(result.unwrap_err().message, "Cancelled.");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_download_that_doesnt_match_is_refused() {
        // Same size, other bytes than the published SHA-1.
        let s = server(zip("7.2"), b"something else");
        let r = releases(&s.base);
        r.refresh().await;
        let (dir, e) = fetch(&r, &r.offered()[0]).await;
        assert_eq!(e.code, ErrorCode::IntegrityError);
        assert!(e.message.contains("expected SHA-1"), "{}", e.message);
        assert!(!dir.path().join(r"op\app").exists(), "never unpacked");

        // The right checksum, but another WordPress inside.
        let s = server(zip("7.1"), &zip("7.1"));
        let r = releases(&s.base);
        r.refresh().await;
        let (_dir, e) = fetch(&r, &r.offered()[0]).await;
        assert!(
            e.message.contains("says it's WordPress 7.1"),
            "{}",
            e.message
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_catalog_is_offered_when_wordpress_org_cant_be_read() {
        // The newest release has no checksum: the whole list is refused.
        let s = serve(vec![
            ("/check", Route::Bytes(OFFERS.into())),
            ("/wordpress-7.2.zip", Route::Bytes(zip("7.2"))),
        ]);
        let mut r = releases(&s.base);
        let catalog = versions(&r);
        r.refresh().await;
        assert!(!catalog.is_empty());
        assert_eq!(versions(&r), catalog);
        assert!(
            r.source().contains("wordpress.org couldn't be read"),
            "{}",
            r.source()
        );
        assert!(
            r.offered()
                .iter()
                .all(|x| matches!(x.digest, Digest::Sha256(_)))
        );

        // A list that was read stays when a later check fails.
        let zip72 = zip("7.2");
        let good = server(zip72.clone(), &zip72);
        (r.api, r.site) = (format!("{}/check", good.base), good.base.clone());
        r.state().next_check = None;
        r.refresh().await;
        r.api = format!("{}/gone", good.base);
        r.state().next_check = None;
        r.refresh().await;
        assert_eq!(versions(&r)[0], "7.2");
    }

    #[test]
    fn the_release_must_fit_the_php_version() {
        let r = releases("http://127.0.0.1:1");
        let release = |version: &str, min_php| Release {
            version: version.into(),
            min_php,
            url: String::new(),
            size_bytes: 1,
            strip_components: 1,
            digest: Digest::Sha1(String::new()),
        };
        r.state().releases = Some(vec![release("8.0", (8, 3)), release("7.2", (7, 4))]);
        assert_eq!(r.choose(None, (8, 4)).unwrap().version, "8.0");
        assert_eq!(r.choose(None, (8, 1)).unwrap().version, "7.2");
        assert!(
            r.choose(Some("8.0"), (8, 1))
                .unwrap_err()
                .contains("needs PHP 8.3")
        );
        assert!(
            r.choose(None, (7, 0))
                .unwrap_err()
                .contains("needs PHP 7.4")
        );
        assert!(
            r.choose(Some("6.0"), (8, 4))
                .unwrap_err()
                .contains("isn't offered")
        );
    }

    /// The newest release from the real wordpress.org, downloaded and verified (~45 MB).
    /// `cargo test live_wordpress_release -- --ignored`
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "uses the network"]
    async fn live_wordpress_release() {
        let r = WordpressReleases::new(Arc::new(crate::services::catalog::load()));
        r.refresh().await;
        assert_eq!(r.source(), "wordpress.org");
        let newest = r.choose(None, (8, 4)).unwrap();
        println!("offered: {:?}; newest: {newest:?}", versions(&r));
        let (dir, result) = try_fetch(&r, &newest, false).await;
        result.unwrap();
        assert!(dir.path().join(r"op\app\wp-config-sample.php").is_file());
    }
}
