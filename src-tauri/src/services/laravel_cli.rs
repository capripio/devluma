//! Laravel CLI (ADR 0020 amendment): Laravel's standalone installer, `laravel.exe`, as a
//! tool the user installs from Runtimes & Packages. It lives in `bin\laravel-cli\<version>-x64\`
//! like every package and is put on PATH only in Devluma's terminals (`services::terminal`),
//! never on the system or user PATH. `laravel new` runs the php.exe, Composer and Node.js
//! those terminals have.
//!
//! Its built-in updater would move `laravel.exe` aside and run Laravel's PowerShell
//! installer, which installs into `%USERPROFILE%\.laravel\bin` and edits the user PATH. That
//! is turned off in Devluma's terminals (`env`). Updates go through Devluma instead:
//!
//! - The catalog has a reviewed version (installed with the normal install path).
//! - `LaravelCliUpdater::status` compares the version terminals use with the latest release
//!   of `laravel/cli-releases` (GitHub API, cached for `CHECK_TTL`), so the Runtimes pages can
//!   say when it's out of date. Laravel ships CLI releases every few days, faster than catalog
//!   updates.
//! - `LaravelCliUpdater::start` (one `update_laravel_cli` operation): latest release → only
//!   from an *immutable* release (GitHub refuses to change its assets once published) → the
//!   download's SHA-256 must equal the digest GitHub reports → safe extraction →
//!   `laravel.exe --version` must report the release's version → one rename into
//!   `bin\laravel-cli\<version>-x64` → recorded like a catalog install
//!   (`integrity_result = FROM_RELEASE`) and made the default, and the version it replaces is
//!   removed (one version at a time, ADR 0023). Any failure before that leaves nothing new in
//!   `bin\` and an empty staging folder. `start` also takes a version, to go back to an
//!   older release (`versions` lists them); it's checked the same way.
//!
//! The CLI still keeps its once-a-day version check in `%USERPROFILE%\.laravel\latest-version`
//! (a few bytes; it reads the profile folder from `USERPROFILE`, which a terminal can't move
//! without moving git's and npm's settings too).

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio_util::sync::CancellationToken;

use super::download::{self, DownloadOptions};
use super::install::{ExecutableProbe, install_dir, persist_catalog_rows, probe_output};
use super::journal::{Journal, ProgressSink};
use super::runtime::Selection;
use crate::domain::adapter::AdapterId;
use crate::domain::catalog::{Architecture, Catalog, ExecutableManifest, version_row_id};
use crate::error::{ErrorCode, IpcError};
use crate::persistence::installations::{self, InstallStatus};
use crate::persistence::operations::{EventLevel, NewOperation};
use crate::persistence::{Database, DbResult};
use crate::security::archive::{self, ExtractLimits};
use crate::state::DataPaths;

pub const PACKAGE_ID: &str = "laravel-cli";
pub const REPOSITORY: &str = "laravel/cli-releases";
pub const ASSET: &str = "laravel-cli-x86_64-pc-windows-msvc.zip";
pub const EXE: &str = "laravel.exe";
/// `integrity_result` of a version installed from Laravel's releases rather than the catalog.
pub const FROM_RELEASE: &str = "github-release-digest";
pub const OPERATION: &str = "update_laravel_cli";

const API: &str = "https://api.github.com";
const DOWNLOAD_HOSTS: [&str; 3] = [
    "github.com",
    "release-assets.githubusercontent.com",
    "objects.githubusercontent.com",
];
/// 0.5.1's zip is under 1 MB.
const MAX_ASSET_BYTES: u64 = 64 * 1024 * 1024;
/// How long a release check is reused (GitHub allows 60 API calls an hour without signing in).
const CHECK_TTL: Duration = Duration::from_secs(6 * 60 * 60);

/// Environment for Devluma's terminals.
///
/// - `LARAVEL_CLI_UPDATE_ATTEMPTED=1`: what the CLI sets for itself after one update attempt;
///   with it, `laravel new` never offers to update and continues with the installed
///   version (checked with 0.5.0 when 0.5.1 was the latest release).
/// - `LARAVEL_CLI_NO_MODIFY_PATH` / `LARAVEL_CLI_DISABLE_UPDATE`: read by Laravel's
///   installer script, so if an update were started anyway it couldn't change the user PATH
///   or set up its updater.
pub fn env() -> Vec<(String, String)> {
    vec![
        ("LARAVEL_CLI_UPDATE_ATTEMPTED".into(), "1".into()),
        ("LARAVEL_CLI_NO_MODIFY_PATH".into(), "1".into()),
        ("LARAVEL_CLI_DISABLE_UPDATE".into(), "1".into()),
    ]
}

/// The Laravel CLI a terminal uses: the project's pin or the default, else the newest
/// installed version (it works as soon as it's installed, like Composer).
pub fn find(c: &rusqlite::Connection, project_id: Option<&str>) -> DbResult<Option<Selection>> {
    super::composer::find_package(c, project_id, PACKAGE_ID)
}

/// A Laravel CLI release for Windows x64.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub tag: String,
    /// The tag without its `v`: "0.5.1".
    pub version: String,
    pub url: String,
    pub size: u64,
    /// Lower-case hex SHA-256, as GitHub reports it for the asset.
    pub sha256: String,
    /// "2026-12-04" (from `published_at`).
    pub published: Option<String>,
}

/// A `releases/latest` answer from `laravel/cli-releases`. Accepted only for a published,
/// immutable, non-prerelease `vX.Y.Z` release whose Windows x64 asset comes from this
/// repository's release downloads with a SHA-256 digest.
pub fn parse_release(json: &serde_json::Value) -> Result<Release, String> {
    let tag = json["tag_name"]
        .as_str()
        .filter(|t| !t.is_empty())
        .ok_or("The release has no tag.")?;
    let version = tag
        .strip_prefix('v')
        .filter(|v| is_version(v))
        .ok_or_else(|| format!("Unexpected release tag {tag}."))?;
    if json["draft"].as_bool() == Some(true) || json["prerelease"].as_bool() == Some(true) {
        return Err(format!("{tag} is a draft or a pre-release."));
    }
    if json["immutable"].as_bool() != Some(true) {
        return Err(format!(
            "{tag} isn't an immutable release, so its files could still be replaced."
        ));
    }
    let asset = json["assets"]
        .as_array()
        .and_then(|a| a.iter().find(|x| x["name"].as_str() == Some(ASSET)))
        .ok_or_else(|| format!("The release {tag} has no {ASSET}."))?;
    let url = asset["browser_download_url"]
        .as_str()
        .ok_or("The asset has no download address.")?;
    if url != format!("https://github.com/{REPOSITORY}/releases/download/{tag}/{ASSET}") {
        return Err(format!("Unexpected download address for {ASSET}: {url}"));
    }
    let size = asset["size"].as_u64().ok_or("The asset has no size.")?;
    if size == 0 || size > MAX_ASSET_BYTES {
        return Err(format!("Unexpected size for {ASSET}: {size} bytes."));
    }
    let sha256 = asset["digest"]
        .as_str()
        .and_then(|d| d.strip_prefix("sha256:"))
        .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or("GitHub reports no SHA-256 digest for the asset.")?
        .to_ascii_lowercase();
    Ok(Release {
        tag: tag.to_owned(),
        version: version.to_owned(),
        url: url.to_owned(),
        size,
        sha256,
        published: json["published_at"]
            .as_str()
            .and_then(|p| p.get(..10))
            .map(str::to_owned),
    })
}

fn newer(a: &str, b: &str) -> bool {
    super::composer::version_key(a) > super::composer::version_key(b)
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct InstalledCli {
    pub installation_id: String,
    pub version: String,
    pub install_path: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LatestCli {
    pub version: String,
    pub published: Option<String>,
    pub release_url: String,
}

/// What Devluma's terminals use, and whether Laravel has published something newer.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LaravelCliStatus {
    /// The version `laravel` runs in Devluma's terminals (default, else newest installed).
    pub current: Option<InstalledCli>,
    pub latest: Option<LatestCli>,
    pub update_available: bool,
    /// The latest release is installed but isn't the one terminals use.
    pub latest_installed: bool,
    /// When the release check ran (RFC 3339), if it did.
    pub checked_at: Option<String>,
    /// Why the release check failed, if it did.
    pub check_error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStarted {
    pub operation_id: String,
}

/// A release the CLI can be switched to.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CliRelease {
    pub version: String,
    pub published: Option<String>,
    /// The version that's installed now.
    pub installed: bool,
}

/// `X.Y.Z`, digits only.
fn is_version(v: &str) -> bool {
    let parts: Vec<&str> = v.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.len() < 10 && p.bytes().all(|b| b.is_ascii_digit()))
}

struct Checked {
    at: Instant,
    checked_at: String,
    result: Result<Release, String>,
}

pub struct LaravelCliUpdater {
    db: Arc<Database>,
    catalog: Arc<Catalog>,
    paths: DataPaths,
    sink: Arc<dyn ProgressSink>,
    probe: Arc<dyn ExecutableProbe>,
    api: String,
    opts: DownloadOptions,
    hosts: Vec<String>,
    /// One update at a time.
    busy: Arc<AtomicBool>,
    last_check: Mutex<Option<Checked>>,
    /// Tests only: serve `https://github.com/…` asset URLs from this base instead.
    #[cfg(test)]
    download_base: Option<String>,
}

type Failure = (ErrorCode, String);

impl LaravelCliUpdater {
    pub fn new(
        db: Arc<Database>,
        catalog: Arc<Catalog>,
        paths: DataPaths,
        sink: Arc<dyn ProgressSink>,
        probe: Arc<dyn ExecutableProbe>,
    ) -> Self {
        Self {
            db,
            catalog,
            paths,
            sink,
            probe,
            api: API.to_owned(),
            opts: DownloadOptions::default(),
            hosts: DOWNLOAD_HOSTS.iter().map(|h| (*h).to_owned()).collect(),
            busy: Arc::new(AtomicBool::new(false)),
            last_check: Mutex::new(None),
            #[cfg(test)]
            download_base: None,
        }
    }

    /// Tests only: GitHub's API and the asset served by `download::test_server` over loopback.
    #[cfg(test)]
    pub(crate) fn for_test_server(mut self, base: &str) -> Self {
        self.api = base.to_owned();
        self.hosts = vec!["127.0.0.1".into()];
        self.opts.allow_loopback_http = true;
        self.download_base = Some(base.to_owned());
        self
    }

    fn asset_url(&self, release: &Release) -> String {
        #[cfg(test)]
        if let Some(base) = &self.download_base {
            return release.url.replacen("https://github.com", base, 1);
        }
        release.url.clone()
    }

    /// The version terminals use and the latest release. GitHub is asked only while a
    /// Laravel CLI is installed (or `refresh` is set), at most once per `CHECK_TTL` unless
    /// `refresh` is set.
    pub async fn status(&self, refresh: bool) -> Result<LaravelCliStatus, IpcError> {
        let (current, installed_versions) = self.db.read(|c| {
            let current = find(c, None)?;
            let versions: Vec<String> = installations::list(c)?
                .into_iter()
                .filter(|i| i.package_id == PACKAGE_ID && i.status == InstallStatus::Installed)
                .filter_map(|i| i.package_version_id.split('@').nth(1).map(str::to_owned))
                .collect();
            Ok((current, versions))
        })?;
        let current = current.map(|s| InstalledCli {
            installation_id: s.installation_id,
            version: s.version,
            install_path: s.install_path,
        });
        if current.is_none() && !refresh {
            return Ok(LaravelCliStatus {
                current,
                latest: None,
                update_available: false,
                latest_installed: false,
                checked_at: None,
                check_error: None,
            });
        }

        let cached = {
            let guard = self.last_check.lock().unwrap_or_else(|p| p.into_inner());
            guard
                .as_ref()
                .filter(|c| !refresh && c.at.elapsed() < CHECK_TTL)
                .map(|c| (c.checked_at.clone(), c.result.clone()))
        };
        let (checked_at, result) = match cached {
            Some(hit) => hit,
            None => {
                let result = self.latest_release().await.map_err(|(_, m)| m);
                let checked_at = crate::persistence::now();
                *self.last_check.lock().unwrap_or_else(|p| p.into_inner()) = Some(Checked {
                    at: Instant::now(),
                    checked_at: checked_at.clone(),
                    result: result.clone(),
                });
                (checked_at, result)
            }
        };
        Ok(match result {
            Ok(release) => {
                let update_available = current
                    .as_ref()
                    .is_some_and(|c| newer(&release.version, &c.version));
                let latest_installed =
                    update_available && installed_versions.contains(&release.version);
                LaravelCliStatus {
                    current,
                    latest: Some(LatestCli {
                        release_url: format!(
                            "https://github.com/{REPOSITORY}/releases/tag/{}",
                            release.tag
                        ),
                        version: release.version,
                        published: release.published,
                    }),
                    update_available,
                    latest_installed,
                    checked_at: Some(checked_at),
                    check_error: None,
                }
            }
            Err(message) => LaravelCliStatus {
                current,
                latest: None,
                update_available: false,
                latest_installed: false,
                checked_at: Some(checked_at),
                check_error: Some(message),
            },
        })
    }

    /// Releases the CLI can be switched to, newest first: the ones `parse_release` accepts
    /// among the 30 most recent.
    pub async fn versions(&self) -> Result<Vec<CliRelease>, IpcError> {
        let current = self.db.read(|c| find(c, None))?.map(|s| s.version);
        let json = self
            .api_get(&format!("/repos/{REPOSITORY}/releases?per_page=30"))
            .await
            .map_err(|(code, m)| IpcError::new(code, m, true))?;
        let mut releases: Vec<Release> = json
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|r| parse_release(r).ok())
            .collect();
        releases.sort_by_key(|r| std::cmp::Reverse(super::composer::version_key(&r.version)));
        Ok(releases
            .into_iter()
            .map(|r| CliRelease {
                installed: current.as_ref() == Some(&r.version),
                version: r.version,
                published: r.published,
            })
            .collect())
    }

    /// Starts the background change to `version`, or to the latest release; returns its
    /// operation id.
    pub fn start(
        self: &Arc<Self>,
        version: Option<String>,
    ) -> Result<(String, tauri::async_runtime::JoinHandle<()>), IpcError> {
        if version.as_deref().is_some_and(|v| !is_version(v)) {
            return Err(IpcError::new(
                ErrorCode::ValidationError,
                "That isn't a Laravel CLI version.",
                false,
            ));
        }
        if self.catalog.package(PACKAGE_ID).is_none() {
            return Err(IpcError::new(
                ErrorCode::ValidationError,
                "The Laravel CLI isn't in this catalog.",
                false,
            ));
        }
        let journal = Journal::new(&self.db, self.sink.as_ref());
        if self.busy.swap(true, Ordering::SeqCst) {
            return Err(IpcError::new(
                ErrorCode::ValidationError,
                "The Laravel CLI is already being updated.",
                true,
            ));
        }
        let op = match journal.start(&NewOperation {
            operation_type: OPERATION,
            target_type: Some("package"),
            target_id: Some(PACKAGE_ID),
        }) {
            Ok(op) => op,
            Err(e) => {
                self.busy.store(false, Ordering::SeqCst);
                return Err(e.into());
            }
        };
        let (me, op_id) = (Arc::clone(self), op.id.clone());
        let handle = tauri::async_runtime::spawn(async move {
            let journal = Journal::new(&me.db, me.sink.as_ref());
            let _ = journal.running(&op_id);
            let staging = me.paths.staging.join(&op_id);
            let result = me.run(&journal, &op_id, &staging, version.as_deref()).await;
            let _ = std::fs::remove_dir_all(&staging);
            let _ = match result {
                Ok(()) => journal.succeed(&op_id).map(|_| ()),
                Err((code, msg)) => journal.fail(&op_id, code, &msg).map(|_| ()),
            };
            // The next status check asks GitHub again.
            *me.last_check.lock().unwrap_or_else(|p| p.into_inner()) = None;
            me.busy.store(false, Ordering::SeqCst);
        });
        Ok((op.id, handle))
    }

    fn client(&self) -> Result<reqwest::Client, Failure> {
        reqwest::Client::builder()
            .connect_timeout(self.opts.connect_timeout)
            .timeout(Duration::from_secs(30))
            .user_agent(concat!("Devluma/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| (ErrorCode::Internal, e.to_string()))
    }

    async fn latest_release(&self) -> Result<Release, Failure> {
        let json = self
            .api_get(&format!("/repos/{REPOSITORY}/releases/latest"))
            .await?;
        parse_release(&json).map_err(|m| (ErrorCode::IntegrityError, m))
    }

    async fn release(&self, version: &str) -> Result<Release, Failure> {
        let json = self
            .api_get(&format!("/repos/{REPOSITORY}/releases/tags/v{version}"))
            .await?;
        let release = parse_release(&json).map_err(|m| (ErrorCode::IntegrityError, m))?;
        if release.version != version {
            return Err((
                ErrorCode::IntegrityError,
                format!(
                    "GitHub answered with {} instead of {version}.",
                    release.version
                ),
            ));
        }
        Ok(release)
    }

    async fn api_get(&self, path: &str) -> Result<serde_json::Value, Failure> {
        let resp = self
            .client()?
            .get(format!("{}{path}", self.api))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send()
            .await
            .map_err(|e| {
                (
                    ErrorCode::NetworkError,
                    format!("Couldn't reach GitHub: {e}"),
                )
            })?;
        let status = resp.status();
        if !status.is_success() {
            let hint = if status.as_u16() == 403 || status.as_u16() == 429 {
                " GitHub limits how often its API can be used without signing in; try again in an hour."
            } else {
                ""
            };
            return Err((
                ErrorCode::NetworkError,
                format!("GitHub answered HTTP {} for {path}.{hint}", status.as_u16()),
            ));
        }
        resp.json().await.map_err(|e| {
            (
                ErrorCode::NetworkError,
                format!("GitHub sent an unreadable answer: {e}"),
            )
        })
    }

    /// The new version is the default: remove the one it replaces.
    fn retire_others(&self, journal: &Journal<'_>, op: &str, keep: &str) -> Result<(), Failure> {
        let _ = journal.progress(op, "Removing the previous version", None, None);
        super::versions::retire_others(&self.db, &self.paths, PACKAGE_ID, keep)
            .map_err(|e| (e.code, e.message))
    }

    async fn run(
        &self,
        journal: &Journal<'_>,
        op: &str,
        staging: &Path,
        version: Option<&str>,
    ) -> Result<(), Failure> {
        let integrity = |m: String| (ErrorCode::IntegrityError, m);
        let io =
            |what: &str, e: std::io::Error| (ErrorCode::Internal, format!("Couldn't {what}: {e}"));

        let _ = journal.progress(op, "Finding the release", None, None);
        let release = match version {
            Some(v) => self.release(v).await?,
            None => self.latest_release().await?,
        };
        let _ = journal.event(
            op,
            EventLevel::Info,
            &format!("Release: {}", release.tag),
            &serde_json::json!({ "url": release.url, "size": release.size, "sha256": release.sha256 }),
        );

        // Already installed (from the catalog or an earlier update): just make it the default.
        let key = version_row_id(PACKAGE_ID, &release.version, Architecture::X64);
        let existing = self
            .db
            .read(|c| {
                Ok(installations::list(c)?
                    .into_iter()
                    .find(|i| i.package_version_id == key && i.status == InstallStatus::Installed))
            })
            .map_err(db_failure)?;
        if let Some(inst) = existing {
            self.db
                .write(|c| installations::set_global_default(c, &inst.id).map(|_| ()))
                .map_err(db_failure)?;
            let _ = journal.event(
                op,
                EventLevel::Info,
                &format!(
                    "Laravel CLI {} was already installed; it's now the default",
                    release.version
                ),
                &serde_json::json!({ "path": inst.install_path }),
            );
            return self.retire_others(journal, op, &inst.id);
        }

        let target = install_dir(&self.paths, PACKAGE_ID, &release.version, Architecture::X64);
        if target.exists() {
            return Err((
                ErrorCode::ValidationError,
                format!(
                    "{} already exists but isn't a recorded installation. Move it aside and try again.",
                    target.display()
                ),
            ));
        }

        std::fs::create_dir_all(staging).map_err(|e| io("prepare the download folder", e))?;
        let zip = staging.join(ASSET);
        let _ = journal.progress(op, "Downloading", Some(0), i64::try_from(release.size).ok());
        let cancel = CancellationToken::new();
        let downloaded = download::download(
            &self.asset_url(&release),
            &self.hosts,
            release.size,
            &zip,
            &self.opts,
            &cancel,
            |got, total| {
                if got == total {
                    let _ = journal.progress(
                        op,
                        "Downloading",
                        i64::try_from(got).ok(),
                        i64::try_from(total).ok(),
                    );
                }
            },
        )
        .await
        .map_err(|e| (ErrorCode::NetworkError, format!("The download failed: {e}")))?;
        if downloaded.sha256 != release.sha256 {
            return Err(integrity(format!(
                "The download's SHA-256 ({}) isn't the one GitHub reports ({}).",
                downloaded.sha256, release.sha256
            )));
        }

        let _ = journal.progress(op, "Extracting", None, None);
        let extracted = staging.join("laravel-cli");
        let (zip_c, dest_c) = (zip.clone(), extracted.clone());
        let limits = ExtractLimits::for_archive(release.size, 0);
        tauri::async_runtime::spawn_blocking(move || {
            archive::extract_zip(&zip_c, &dest_c, limits, &AtomicBool::new(false))
        })
        .await
        .map_err(|_| {
            (
                ErrorCode::Internal,
                "Extraction stopped unexpectedly.".to_owned(),
            )
        })?
        .map_err(|e| integrity(format!("The zip can't be extracted safely: {e}")))?;

        let _ = journal.progress(op, "Checking laravel.exe", None, None);
        let exe = extracted.join(EXE);
        if !exe.is_file() {
            return Err(integrity(format!("The zip has no {EXE}.")));
        }
        let probe = Arc::clone(&self.probe);
        let exe_c = exe.clone();
        let output = tauri::async_runtime::spawn_blocking(move || {
            probe_output(&*probe, AdapterId::LaravelCli, &exe_c)
        })
        .await
        .map_err(|_| {
            (
                ErrorCode::Internal,
                "The version check stopped unexpectedly.".to_owned(),
            )
        })?
        .map_err(|e| integrity(format!("Couldn't run {EXE}: {e}")))?;
        match AdapterId::LaravelCli.parse_version(&output) {
            Some(v) if v == release.version => {}
            Some(v) => {
                return Err(integrity(format!(
                    "{EXE} reported {v}, but the release is {}.",
                    release.version
                )));
            }
            None => {
                return Err(integrity(format!(
                    "{EXE} didn't report a Laravel CLI version."
                )));
            }
        }

        // Recorded like a catalog version: the catalog entry's layout with this release's
        // source, digest and version.
        let pkg = self.catalog.package(PACKAGE_ID).ok_or_else(|| {
            (
                ErrorCode::ValidationError,
                "The Laravel CLI isn't in this catalog.".to_owned(),
            )
        })?;
        let mut manifest = pkg.versions.first().cloned().ok_or_else(|| {
            (
                ErrorCode::ValidationError,
                "The catalog lists no Laravel CLI version.".to_owned(),
            )
        })?;
        manifest.version = release.version.clone();
        manifest.source.url = release.url.clone();
        manifest.source.size_bytes = release.size;
        manifest.integrity.sha256 = release.sha256.clone();
        manifest.release_date = release.published.clone();
        manifest.superseded_by = None;
        manifest.executables = vec![ExecutableManifest {
            path: EXE.into(),
            expected_version: release.version.clone(),
        }];

        let parent = target
            .parent()
            .unwrap_or(&self.paths.packages)
            .to_path_buf();
        std::fs::create_dir_all(&parent).map_err(|e| io("create bin\\laravel-cli", e))?;
        std::fs::rename(&extracted, &target).map_err(|e| io("move the Laravel CLI into bin", e))?;
        let metadata = serde_json::json!({
            "releaseTag": release.tag,
            "sourceUrl": release.url,
            "sha256": release.sha256,
            "sizeBytes": release.size,
            "published": release.published,
        });
        let target_text = target.display().to_string();
        let committed = self.db.write(|c| {
            persist_catalog_rows(c, &self.catalog.catalog_version, pkg, &manifest)?;
            let (inst, _) = installations::begin_or_resume(c, &key, &target_text)?;
            installations::mark_installed(c, &inst.id, FROM_RELEASE)?;
            installations::set_metadata(c, &inst.id, &metadata)?;
            installations::set_global_default(c, &inst.id)?;
            Ok(inst.id)
        });
        let new_id = match committed {
            Ok(id) => id,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&target);
                return Err(db_failure(e));
            }
        };
        let _ = journal.event(
            op,
            EventLevel::Info,
            &format!(
                "Laravel CLI {} is ready and is now the default",
                release.version
            ),
            &serde_json::json!({ "path": target_text }),
        );
        self.retire_others(journal, op, &new_id)
    }
}

fn db_failure(e: crate::persistence::DbError) -> Failure {
    let e = IpcError::from(e);
    (e.code, e.message)
}

/// A version installed from Laravel's releases (not in the catalog), as the Runtimes page
/// lists it.
pub struct ReleaseInstall {
    pub version: String,
    pub source_url: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub published: Option<String>,
}

pub fn release_install(i: &installations::Installation) -> Option<ReleaseInstall> {
    if i.package_id != PACKAGE_ID || i.integrity_result != FROM_RELEASE {
        return None;
    }
    let m = &i.metadata;
    Some(ReleaseInstall {
        version: i.package_version_id.split('@').nth(1)?.to_owned(),
        source_url: m["sourceUrl"].as_str().unwrap_or_default().to_owned(),
        sha256: m["sha256"].as_str().unwrap_or_default().to_owned(),
        size_bytes: m["sizeBytes"].as_u64().unwrap_or(0),
        published: m["published"].as_str().map(str::to_owned),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_cli_version() {
        let a = AdapterId::parse("laravel_cli").unwrap();
        assert_eq!(a, AdapterId::LaravelCli);
        assert_eq!(a.as_str(), "laravel_cli");
        assert_eq!(
            a.parse_version("Laravel CLI 0.5.1\n").as_deref(),
            Some("0.5.1")
        );
        assert_eq!(
            a.parse_version("Laravel CLI 0.5.1\r\n").as_deref(),
            Some("0.5.1")
        );
        // The Composer-installed `laravel/installer` is a different tool.
        assert_eq!(a.parse_version("Laravel Installer 5.33.0"), None);
        assert_eq!(a.path_dirs(), &[""]);
        assert!(a.service_role().is_none() && a.required_system_dlls().is_empty());
        assert!(!a.reads_file_text() && !a.reads_version_resource());
    }

    #[test]
    fn terminals_never_update_the_cli() {
        let env = env();
        for key in [
            "LARAVEL_CLI_UPDATE_ATTEMPTED",
            "LARAVEL_CLI_NO_MODIFY_PATH",
            "LARAVEL_CLI_DISABLE_UPDATE",
        ] {
            assert!(env.iter().any(|(k, v)| k == key && v == "1"), "{key}");
        }
    }

    const DIGEST: &str = "7d743d2c7b2ef23e155e48a532ef7fe06501b410458b5f15dba3732562940d29";

    /// Shaped like GitHub's answer for v0.5.1 (2026-12-04).
    fn latest(tag: &str, size: u64, digest: &str) -> serde_json::Value {
        serde_json::json!({
            "tag_name": tag,
            "draft": false,
            "prerelease": false,
            "immutable": true,
            "published_at": "2026-12-04T19:28:10Z",
            "assets": [
                {
                    "name": "laravel-cli-aarch64-pc-windows-msvc.zip",
                    "browser_download_url": format!("https://github.com/{REPOSITORY}/releases/download/{tag}/laravel-cli-aarch64-pc-windows-msvc.zip"),
                    "size": 910_700,
                    "digest": "sha256:dcc104582a72435afe9f3e4ed6915d73896d268eb8e45d890967b49c71f30096",
                },
                {
                    "name": ASSET,
                    "browser_download_url": format!("https://github.com/{REPOSITORY}/releases/download/{tag}/{ASSET}"),
                    "size": size,
                    "digest": format!("sha256:{digest}"),
                }
            ]
        })
    }

    #[test]
    fn accepts_only_immutable_stable_releases_from_the_repository() {
        let r = parse_release(&latest("v0.5.1", 995_874, DIGEST)).unwrap();
        assert_eq!(r.version, "0.5.1");
        assert_eq!(r.sha256, DIGEST);
        assert_eq!(r.size, 995_874);
        assert_eq!(r.published.as_deref(), Some("2026-12-04"));

        let mut j = latest("v0.5.1", 995_874, DIGEST);
        j["immutable"] = false.into();
        assert!(parse_release(&j).unwrap_err().contains("immutable"));
        let mut j = latest("v0.5.1", 995_874, DIGEST);
        j["prerelease"] = true.into();
        assert!(parse_release(&j).is_err());
        assert!(parse_release(&latest("v0.6.0-rc.1", 995_874, DIGEST)).is_err());
        assert!(parse_release(&latest("0.5.1", 995_874, DIGEST)).is_err());
        assert!(parse_release(&latest("v0.5.1", 0, DIGEST)).is_err());
        assert!(parse_release(&latest("v0.5.1", 995_874, "abc")).is_err());
        let mut j = latest("v0.5.1", 995_874, DIGEST);
        j["assets"][1]["browser_download_url"] =
            "https://example.com/laravel-cli-x86_64-pc-windows-msvc.zip".into();
        assert!(
            parse_release(&j)
                .unwrap_err()
                .contains("Unexpected download address")
        );
        let mut j = latest("v0.5.1", 995_874, DIGEST);
        j["assets"].as_array_mut().unwrap().remove(1);
        assert!(parse_release(&j).unwrap_err().contains("has no"));
    }

    #[test]
    fn compares_versions_numerically() {
        assert!(newer("0.10.0", "0.9.3"));
        assert!(newer("0.5.2", "0.5.1"));
        assert!(!newer("0.5.1", "0.5.1"));
        assert!(!newer("0.4.9", "0.5.0"));
    }

    /// The real update path against GitHub: latest release → digest → `laravel.exe --version`
    /// → `bin\laravel-cli\<version>-x64`, made the default.
    /// `cargo test live_laravel_cli_update -- --ignored` (downloads ~1 MB).
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "uses the network"]
    async fn live_laravel_cli_update_from_github() {
        let dir = tempfile::tempdir().unwrap();
        let paths = DataPaths::under(dir.path());
        paths.create_all().unwrap();
        let db = Arc::new(crate::persistence::test_support::db());
        let updater = Arc::new(LaravelCliUpdater::new(
            Arc::clone(&db),
            Arc::new(crate::services::catalog::load()),
            paths.clone(),
            Arc::new(crate::services::journal::NullSink),
            Arc::new(crate::services::install::ProcessProbe),
        ));
        let (op, handle) = updater.start(None).unwrap();
        handle.await.unwrap();
        let op = db
            .read(|c| crate::persistence::operations::get(c, &op))
            .unwrap();
        assert_eq!(
            op.status,
            crate::domain::operation::OperationStatus::Succeeded,
            "{:?}",
            op.safe_error_message
        );
        let sel = db.read(|c| find(c, None)).unwrap().unwrap();
        let exe = Path::new(&sel.install_path).join(EXE);
        assert!(exe.starts_with(dir.path()) && exe.is_file());
        let status = updater.status(true).await.unwrap();
        assert_eq!(status.current.unwrap().version, sel.version);
        assert!(!status.update_available, "{:?}", status.check_error);
        assert_eq!(status.latest.unwrap().version, sel.version);
    }

    mod pipeline {
        use super::*;
        use crate::domain::operation::OperationStatus;
        use crate::persistence::operations as ops;
        use crate::services::download::test_server::{Route, serve_owned};
        use sha2::Digest;
        use std::io::Write;

        /// Reports `Laravel CLI <version>` from the exe's text (the fake laravel.exe holds it).
        struct TextProbe;

        impl ExecutableProbe for TextProbe {
            fn run(&self, exe: &Path, _args: &[&str]) -> Result<String, String> {
                std::fs::read_to_string(exe).map_err(|e| e.to_string())
            }
        }

        struct Harness {
            dir: tempfile::TempDir,
            db: Arc<Database>,
            paths: DataPaths,
            catalog: Arc<Catalog>,
        }

        fn harness() -> Harness {
            let dir = tempfile::tempdir().unwrap();
            let paths = DataPaths::under(dir.path());
            paths.create_all().unwrap();
            let catalog = crate::services::catalog::load();
            assert!(catalog.package(PACKAGE_ID).is_some());
            Harness {
                dir,
                db: Arc::new(crate::persistence::test_support::db()),
                paths,
                catalog: Arc::new(catalog),
            }
        }

        fn zip_with(exe_text: &str) -> Vec<u8> {
            let mut buf = std::io::Cursor::new(Vec::new());
            {
                let mut w = zip::ZipWriter::new(&mut buf);
                let opts = zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Deflated);
                w.start_file(EXE, opts).unwrap();
                w.write_all(exe_text.as_bytes()).unwrap();
                w.start_file("LICENSE.md", opts).unwrap();
                w.write_all(b"MIT").unwrap();
                w.finish().unwrap();
            }
            buf.into_inner()
        }

        fn updater(h: &Harness, base: &str) -> Arc<LaravelCliUpdater> {
            Arc::new(
                LaravelCliUpdater::new(
                    Arc::clone(&h.db),
                    Arc::clone(&h.catalog),
                    h.paths.clone(),
                    Arc::new(crate::services::journal::NullSink),
                    Arc::new(TextProbe),
                )
                .for_test_server(base),
            )
        }

        /// One update against a local GitHub stand-in that claims `claimed` for the asset.
        async fn update(h: &Harness, tag: &str, bytes: Vec<u8>, claimed: &str) -> ops::Operation {
            let server = serve_owned(vec![
                (
                    format!("/repos/{REPOSITORY}/releases/latest"),
                    Route::Bytes(
                        latest(tag, bytes.len() as u64, claimed)
                            .to_string()
                            .into_bytes(),
                    ),
                ),
                (
                    format!("/{REPOSITORY}/releases/download/{tag}/{ASSET}"),
                    Route::Bytes(bytes),
                ),
            ]);
            let (op, handle) = updater(h, &server.base).start(None).unwrap();
            handle.await.unwrap();
            h.db.read(|c| ops::get(c, &op)).unwrap()
        }

        fn sha(bytes: &[u8]) -> String {
            hex::encode(sha2::Sha256::digest(bytes))
        }

        fn assert_nothing_installed(h: &Harness) {
            assert!(
                !h.paths.packages.join(PACKAGE_ID).exists(),
                "nothing in bin"
            );
            assert_eq!(std::fs::read_dir(&h.paths.staging).unwrap().count(), 0);
            assert!(h.db.read(|c| find(c, None)).unwrap().is_none());
        }

        #[tokio::test]
        async fn installs_the_latest_release_and_makes_it_the_default() {
            let h = harness();
            let bytes = zip_with("Laravel CLI 0.5.2\n");
            let op = update(&h, "v0.5.2", bytes.clone(), &sha(&bytes)).await;
            assert_eq!(op.status, OperationStatus::Succeeded, "{op:?}");

            let sel = h.db.read(|c| find(c, None)).unwrap().unwrap();
            assert_eq!(sel.version, "0.5.2");
            let folder = install_dir(&h.paths, PACKAGE_ID, "0.5.2", Architecture::X64);
            assert_eq!(Path::new(&sel.install_path), folder.as_path());
            assert!(folder.join(EXE).is_file());
            assert!(folder.starts_with(h.dir.path()));
            let inst =
                h.db.read(|c| installations::get(c, &sel.installation_id))
                    .unwrap();
            assert!(inst.is_global_default);
            assert_eq!(inst.integrity_result, FROM_RELEASE);
            let listed = release_install(&inst).unwrap();
            assert_eq!(listed.version, "0.5.2");
            assert_eq!(listed.sha256, sha(&bytes));
            assert_eq!(std::fs::read_dir(&h.paths.staging).unwrap().count(), 0);

            // Running it again changes nothing and still succeeds.
            let again = update(&h, "v0.5.2", bytes.clone(), &sha(&bytes)).await;
            assert_eq!(again.status, OperationStatus::Succeeded, "{again:?}");
        }

        fn installed_versions(h: &Harness) -> Vec<String> {
            h.db.read(installations::list)
                .unwrap()
                .into_iter()
                .filter(|i| i.status == InstallStatus::Installed)
                .map(|i| i.package_version_id.split('@').nth(1).unwrap().to_owned())
                .collect()
        }

        /// One version at a time: an update removes the old one, and a chosen older release
        /// replaces the newer one the same way.
        #[tokio::test]
        async fn a_change_replaces_the_installed_version_both_ways() {
            let h = harness();
            let (old, new) = (
                zip_with("Laravel CLI 0.5.1\n"),
                zip_with("Laravel CLI 0.5.2\n"),
            );
            for (tag, bytes) in [("v0.5.1", &old), ("v0.5.2", &new)] {
                let op = update(&h, tag, bytes.clone(), &sha(bytes)).await;
                assert_eq!(op.status, OperationStatus::Succeeded, "{op:?}");
            }
            assert_eq!(installed_versions(&h), ["0.5.2"]);
            let folder = |v: &str| install_dir(&h.paths, PACKAGE_ID, v, Architecture::X64).is_dir();
            assert!(folder("0.5.2") && !folder("0.5.1"));

            let mut unusable = latest("v0.5.0", 1000, DIGEST);
            unusable["immutable"] = false.into();
            let older = latest("v0.5.1", old.len() as u64, &sha(&old));
            let server = serve_owned(vec![
                (
                    format!("/repos/{REPOSITORY}/releases?per_page=30"),
                    Route::Bytes(
                        serde_json::json!([older, latest("v0.5.2", 1000, DIGEST), unusable])
                            .to_string()
                            .into_bytes(),
                    ),
                ),
                (
                    format!("/repos/{REPOSITORY}/releases/tags/v0.5.1"),
                    Route::Bytes(older.to_string().into_bytes()),
                ),
                (
                    format!("/{REPOSITORY}/releases/download/v0.5.1/{ASSET}"),
                    Route::Bytes(old.clone()),
                ),
            ]);
            let u = updater(&h, &server.base);
            let listed: Vec<_> = u
                .versions()
                .await
                .unwrap()
                .into_iter()
                .map(|r| (r.version, r.installed))
                .collect();
            assert_eq!(
                listed,
                [("0.5.2".to_owned(), true), ("0.5.1".to_owned(), false)],
                "newest first, without releases that can't be verified"
            );
            assert!(u.start(Some("../0.5".into())).is_err());
            let (op, handle) = u.start(Some("0.5.1".into())).unwrap();
            handle.await.unwrap();
            let op = h.db.read(|c| ops::get(c, &op)).unwrap();
            assert_eq!(op.status, OperationStatus::Succeeded, "{op:?}");
            assert_eq!(installed_versions(&h), ["0.5.1"]);
            assert_eq!(
                h.db.read(|c| find(c, None)).unwrap().unwrap().version,
                "0.5.1"
            );
        }

        #[tokio::test]
        async fn bytes_that_differ_from_githubs_digest_are_never_installed() {
            let h = harness();
            let bytes = zip_with("Laravel CLI 0.5.2\n");
            let op = update(&h, "v0.5.2", bytes, DIGEST).await;
            assert_eq!(op.status, OperationStatus::Failed);
            assert_eq!(op.error_code.as_deref(), Some("INTEGRITY_ERROR"));
            assert!(
                op.safe_error_message
                    .unwrap_or_default()
                    .contains("isn't the one GitHub reports")
            );
            assert_nothing_installed(&h);
        }

        #[tokio::test]
        async fn an_exe_reporting_another_version_is_never_installed() {
            let h = harness();
            let bytes = zip_with("Laravel CLI 0.5.1\n");
            let op = update(&h, "v0.5.2", bytes.clone(), &sha(&bytes)).await;
            assert_eq!(op.status, OperationStatus::Failed);
            assert!(
                op.safe_error_message
                    .unwrap_or_default()
                    .contains("reported 0.5.1")
            );
            assert_nothing_installed(&h);
        }

        #[tokio::test]
        async fn status_reports_an_update_only_when_a_newer_release_exists() {
            let h = harness();
            // Nothing installed: GitHub isn't asked.
            let u = updater(&h, "http://127.0.0.1:9");
            let s = u.status(false).await.unwrap();
            assert_eq!(s.current, None);
            assert_eq!(s.checked_at, None);

            // 0.5.1 installed (as the catalog would) and 0.5.2 published.
            let bytes = zip_with("Laravel CLI 0.5.1\n");
            assert_eq!(
                update(&h, "v0.5.1", bytes.clone(), &sha(&bytes))
                    .await
                    .status,
                OperationStatus::Succeeded
            );
            let server = serve_owned(vec![(
                format!("/repos/{REPOSITORY}/releases/latest"),
                Route::Bytes(latest("v0.5.2", 1000, DIGEST).to_string().into_bytes()),
            )]);
            let u = updater(&h, &server.base);
            let s = u.status(false).await.unwrap();
            assert_eq!(s.current.as_ref().unwrap().version, "0.5.1");
            assert_eq!(s.latest.as_ref().unwrap().version, "0.5.2");
            assert!(s.update_available && !s.latest_installed);
            assert!(s.check_error.is_none());

            // Up to date.
            let server = serve_owned(vec![(
                format!("/repos/{REPOSITORY}/releases/latest"),
                Route::Bytes(latest("v0.5.1", 1000, DIGEST).to_string().into_bytes()),
            )]);
            let s = updater(&h, &server.base).status(true).await.unwrap();
            assert!(!s.update_available);

            // GitHub unreachable: reported, not an error.
            let s = updater(&h, "http://127.0.0.1:9")
                .status(true)
                .await
                .unwrap();
            assert!(s.check_error.is_some() && !s.update_available);
        }
    }
}
