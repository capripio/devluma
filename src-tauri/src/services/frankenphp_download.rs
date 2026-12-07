//! One-click FrankenPHP (ADR 0019, amended 2026-11-15). FrankenPHP's Windows release asset
//! is rebuilt and replaced every day, so no SHA-256 can be pinned for it. Instead the
//! download is accepted only when GitHub's build attestation for its exact bytes verifies:
//! a Sigstore bundle (SLSA provenance) signed by a Fulcio certificate for
//! `php/frankenphp`'s `windows.yaml` workflow, issued to GitHub Actions, and recorded in
//! Rekor. Verification runs offline against Sigstore's production trust root (shipped with
//! `sigstore-trust-root`), so a stale or missing attestation means no install.
//!
//! Steps (one `install_frankenphp` operation): latest release (GitHub API) → download the
//! asset into staging → its SHA-256 must equal the digest GitHub reports → fetch and verify
//! the attestation for that digest → safe extraction → folder layout + `frankenphp version`
//! → one rename into `bin\frankenphp\<version>-<digest>` → recorded as the FrankenPHP
//! installation (updated in place, so its services keep working). Any failure leaves
//! nothing in `bin\` and an empty staging folder.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use serde::Serialize;
use tokio_util::sync::CancellationToken;

use super::download::{self, DownloadOptions};
use super::journal::{Journal, ProgressSink};
use crate::error::{ErrorCode, IpcError};
use crate::persistence::Database;
use crate::persistence::operations::{EventLevel, NewOperation};
use crate::security::archive::{self, ExtractLimits};
use crate::state::DataPaths;

pub const REPOSITORY: &str = "php/frankenphp";
pub const ASSET: &str = "frankenphp-windows-x86_64.zip";
/// The certificate identity (SAN) of the workflow that builds and uploads the Windows zip.
pub const SIGNER: &str =
    "https://github.com/php/frankenphp/.github/workflows/windows.yaml@refs/heads/main";
pub const ISSUER: &str = "https://token.actions.githubusercontent.com";
const API: &str = "https://api.github.com";
/// The release asset URL and the host GitHub redirects it to.
const DOWNLOAD_HOSTS: [&str; 2] = ["github.com", "release-assets.githubusercontent.com"];
/// The zip is ~60 MB; anything far bigger isn't the asset we reviewed the layout of.
const MAX_ASSET_BYTES: u64 = 400 * 1024 * 1024;
const OPERATION: &str = "install_frankenphp";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub tag: String,
    pub url: String,
    pub size: u64,
    /// Lower-case hex SHA-256, as GitHub reports it for the asset.
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadStarted {
    pub operation_id: String,
}

/// The Windows asset of a `releases/latest` response. Only an asset of this repository's
/// release downloads, with a SHA-256 digest, is accepted.
pub fn parse_release(json: &serde_json::Value) -> Result<Release, String> {
    let tag = json["tag_name"]
        .as_str()
        .filter(|t| !t.is_empty())
        .ok_or("The release has no tag.")?;
    let asset = json["assets"]
        .as_array()
        .and_then(|a| a.iter().find(|x| x["name"].as_str() == Some(ASSET)))
        .ok_or_else(|| format!("The latest release ({tag}) has no {ASSET}."))?;
    let url = asset["browser_download_url"]
        .as_str()
        .ok_or("The asset has no download address.")?;
    let expected_prefix = format!("https://github.com/{REPOSITORY}/releases/download/");
    if !url.starts_with(&expected_prefix) || !url.ends_with(&format!("/{ASSET}")) {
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
        url: url.to_owned(),
        size,
        sha256,
    })
}

/// Verifies the attestations GitHub returned for `sha256`: at least one Sigstore bundle must
/// verify for that digest, signed by `SIGNER` with a certificate from `ISSUER`, with its
/// transparency-log entry. Returns the verified signer identity.
pub fn verify_attestation(
    sha256: &str,
    attestations: &serde_json::Value,
) -> Result<String, String> {
    use sigstore_trust_root::{SIGSTORE_PRODUCTION_TRUSTED_ROOT, TrustedRoot};
    use sigstore_types::{Bundle, Sha256Hash};
    use sigstore_verify::{VerificationPolicy, verify};

    let digest = Sha256Hash::from_hex(sha256).map_err(|e| format!("Bad digest: {e}"))?;
    let root = TrustedRoot::from_json(SIGSTORE_PRODUCTION_TRUSTED_ROOT)
        .map_err(|e| format!("Sigstore's trust root couldn't be loaded: {e}"))?;
    let policy = VerificationPolicy::any_identity()
        .require_identity(SIGNER)
        .require_issuer(ISSUER);
    let bundles = attestations["attestations"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    if bundles.is_empty() {
        return Err("GitHub has no build attestation for this download.".into());
    }
    let mut last = String::new();
    for a in bundles {
        let bundle = match Bundle::from_json(&a["bundle"].to_string()) {
            Ok(b) => b,
            Err(e) => {
                last = format!("unreadable attestation: {e}");
                continue;
            }
        };
        match verify(digest, &bundle, &policy, &root) {
            Ok(_) => return Ok(SIGNER.to_owned()),
            Err(e) => last = e.to_string(),
        }
    }
    Err(format!("The build attestation didn't verify: {last}"))
}

/// Downloaded folder name: version plus the first digest characters, since the same version
/// is rebuilt with other bytes (and a running service may still use the previous folder).
pub fn folder_name(version: &str, sha256: &str) -> String {
    format!("{version}-{}", &sha256[..sha256.len().min(12)])
}

pub struct FrankenphpDownloader {
    db: Arc<Database>,
    paths: DataPaths,
    sink: Arc<dyn ProgressSink>,
    api: String,
    opts: DownloadOptions,
    hosts: Vec<String>,
    /// One download at a time.
    busy: Arc<AtomicBool>,
    /// Tests only: serve `https://github.com/…` asset URLs from this base instead.
    #[cfg(test)]
    download_base: Option<String>,
}

impl FrankenphpDownloader {
    pub fn new(db: Arc<Database>, paths: DataPaths, sink: Arc<dyn ProgressSink>) -> Self {
        Self {
            db,
            paths,
            sink,
            api: API.to_owned(),
            opts: DownloadOptions::default(),
            hosts: DOWNLOAD_HOSTS.iter().map(|h| (*h).to_owned()).collect(),
            busy: Arc::new(AtomicBool::new(false)),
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

    /// Starts the background download; returns its operation id.
    pub fn start(
        self: &Arc<Self>,
    ) -> Result<(String, tauri::async_runtime::JoinHandle<()>), IpcError> {
        use std::sync::atomic::Ordering;
        let journal = Journal::new(&self.db, self.sink.as_ref());
        if self.busy.swap(true, Ordering::SeqCst) {
            return Err(IpcError::new(
                ErrorCode::ValidationError,
                "FrankenPHP is already being downloaded.",
                true,
            ));
        }
        let op = match journal.start(&NewOperation {
            operation_type: OPERATION,
            target_type: Some("package"),
            target_id: Some(super::frankenphp::PACKAGE_ID),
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
            let result = me.run(&journal, &op_id, &staging).await;
            let _ = std::fs::remove_dir_all(&staging);
            let _ = match result {
                Ok(()) => journal.succeed(&op_id).map(|_| ()),
                Err((code, msg)) => journal.fail(&op_id, code, &msg).map(|_| ()),
            };
            me.busy.store(false, Ordering::SeqCst);
        });
        Ok((op.id, handle))
    }

    fn client(&self) -> Result<reqwest::Client, (ErrorCode, String)> {
        reqwest::Client::builder()
            .connect_timeout(self.opts.connect_timeout)
            .timeout(Duration::from_secs(60))
            .user_agent(concat!("Devluma/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| (ErrorCode::Internal, e.to_string()))
    }

    async fn api_json(&self, path: &str) -> Result<serde_json::Value, (ErrorCode, String)> {
        let url = format!("{}{path}", self.api);
        let resp = self
            .client()?
            .get(&url)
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

    async fn run(
        &self,
        journal: &Journal<'_>,
        op: &str,
        staging: &Path,
    ) -> Result<(), (ErrorCode, String)> {
        let integrity = |m: String| (ErrorCode::IntegrityError, m);
        let io =
            |what: &str, e: std::io::Error| (ErrorCode::Internal, format!("Couldn't {what}: {e}"));

        let _ = journal.progress(op, "Finding the latest release", None, None);
        let release = parse_release(
            &self
                .api_json(&format!("/repos/{REPOSITORY}/releases/latest"))
                .await?,
        )
        .map_err(integrity)?;
        let _ = journal.event(
            op,
            EventLevel::Info,
            &format!("Latest release: {}", release.tag),
            &serde_json::json!({ "url": release.url, "size": release.size, "sha256": release.sha256 }),
        );

        std::fs::create_dir_all(staging).map_err(|e| io("prepare the download folder", e))?;
        let zip = staging.join(ASSET);
        let _ = journal.progress(op, "Downloading", Some(0), i64::try_from(release.size).ok());
        let cancel = CancellationToken::new();
        let mut last_report = 0u64;
        let downloaded = download::download(
            &self.asset_url(&release),
            &self.hosts,
            release.size,
            &zip,
            &self.opts,
            &cancel,
            |got, total| {
                if got - last_report >= 2 * 1024 * 1024 || got == total {
                    last_report = got;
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

        let _ = journal.progress(op, "Checking the build attestation", None, None);
        let attestations = self
            .api_json(&format!(
                "/repos/{REPOSITORY}/attestations/sha256:{}",
                release.sha256
            ))
            .await?;
        let signer = verify_attestation(&release.sha256, &attestations).map_err(integrity)?;
        let _ = journal.event(
            op,
            EventLevel::Info,
            "Build attestation verified",
            &serde_json::json!({ "signer": signer, "issuer": ISSUER, "sha256": release.sha256 }),
        );

        let _ = journal.progress(op, "Extracting", None, None);
        let extracted = staging.join("frankenphp");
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

        let _ = journal.progress(op, "Checking frankenphp.exe", None, None);
        let exe = extracted.join("frankenphp.exe");
        super::frankenphp::check_folder(&extracted).map_err(integrity)?;
        let exe_c = exe.clone();
        let probed = tauri::async_runtime::spawn_blocking(move || super::frankenphp::probe(&exe_c))
            .await
            .map_err(|_| {
                (
                    ErrorCode::Internal,
                    "The version check stopped unexpectedly.".to_owned(),
                )
            })?
            .map_err(integrity)?;

        let parent = self.paths.packages.join("frankenphp");
        let target: PathBuf = parent.join(folder_name(&probed.version, &release.sha256));
        if !target.exists() {
            std::fs::create_dir_all(&parent).map_err(|e| io("create bin\\frankenphp", e))?;
            std::fs::rename(&extracted, &target).map_err(|e| io("move FrankenPHP into bin", e))?;
        }
        let provenance = super::frankenphp::Provenance {
            release_tag: release.tag.clone(),
            source_url: release.url.clone(),
            sha256: release.sha256.clone(),
            size_bytes: release.size,
            signer,
        };
        super::frankenphp::register(
            &self.db,
            &target.join("frankenphp.exe"),
            &probed,
            Some(&provenance),
        )
        .map_err(|e| (e.code, e.message))?;
        let _ = journal.event(
            op,
            EventLevel::Info,
            &format!(
                "FrankenPHP {} (PHP {}) is ready",
                probed.version, probed.php_version
            ),
            &serde_json::json!({ "path": target.display().to_string() }),
        );
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// `releases/latest` and `attestations/sha256:…` answers recorded from GitHub on
    /// 2026-11-15 for FrankenPHP v1.13.5 (`tests/fixtures/frankenphp/`).
    const RECORDED_SHA256: &str =
        "8a7b3013ca37614c644f487df1babd254032e22ea2130ee972e5c12971dc1310";

    pub(crate) fn recorded_attestations() -> serde_json::Value {
        serde_json::from_str(include_str!(
            "../../tests/fixtures/frankenphp/attestations.json"
        ))
        .unwrap()
    }

    fn release_json(over: impl FnOnce(&mut serde_json::Value)) -> serde_json::Value {
        let mut v = serde_json::json!({
            "tag_name": "v1.13.5",
            "assets": [
                { "name": "frankenphp-linux-x86_64", "browser_download_url": "https://github.com/php/frankenphp/releases/download/v1.13.5/frankenphp-linux-x86_64", "size": 1, "digest": "sha256:00" },
                {
                    "name": ASSET,
                    "browser_download_url": format!("https://github.com/php/frankenphp/releases/download/v1.13.5/{ASSET}"),
                    "size": 60_866_629,
                    "digest": format!("sha256:{RECORDED_SHA256}"),
                }
            ]
        });
        over(&mut v);
        v
    }

    #[test]
    fn picks_the_windows_asset_of_this_repository_only() {
        let r = parse_release(&release_json(|_| {})).unwrap();
        assert_eq!(r.tag, "v1.13.5");
        assert_eq!(r.size, 60_866_629);
        assert_eq!(r.sha256, RECORDED_SHA256);
        assert!(r.url.ends_with(ASSET));

        let bad = |f: fn(&mut serde_json::Value)| parse_release(&release_json(f)).unwrap_err();
        assert!(
            bad(|v| v["assets"][1]["browser_download_url"] =
                "https://evil.example/frankenphp-windows-x86_64.zip".into())
            .contains("Unexpected download address")
        );
        assert!(bad(|v| v["assets"][1]["browser_download_url"] = "https://github.com/evil/frankenphp/releases/download/v1/frankenphp-windows-x86_64.zip".into()).contains("Unexpected download address"));
        assert!(bad(|v| v["assets"][1]["digest"] = serde_json::Value::Null).contains("no SHA-256"));
        assert!(bad(|v| v["assets"][1]["digest"] = "sha512:abc".into()).contains("no SHA-256"));
        assert!(bad(|v| v["assets"][1]["size"] = 0.into()).contains("Unexpected size"));
        assert!(bad(|v| v["assets"].as_array_mut().unwrap().truncate(1)).contains("has no"));
        assert!(bad(|v| v["tag_name"] = "".into()).contains("no tag"));
    }

    #[test]
    fn the_recorded_attestation_verifies_for_its_digest_only() {
        let att = recorded_attestations();
        assert_eq!(verify_attestation(RECORDED_SHA256, &att).unwrap(), SIGNER);

        // Other bytes (one hex digit changed): the attestation doesn't cover them.
        let mut other = RECORDED_SHA256.to_owned();
        other.replace_range(0..1, "9");
        assert!(
            verify_attestation(&other, &att)
                .unwrap_err()
                .contains("didn't verify")
        );

        // A tampered envelope signature fails; no attestations at all fails.
        let mut tampered = att.clone();
        let sig = tampered["attestations"][0]["bundle"]["dsseEnvelope"]["signatures"][0]["sig"]
            .as_str()
            .unwrap()
            .to_owned();
        let flipped = if sig.starts_with('M') {
            sig.replacen('M', "N", 1)
        } else {
            format!("M{}", &sig[1..])
        };
        tampered["attestations"][0]["bundle"]["dsseEnvelope"]["signatures"][0]["sig"] =
            flipped.into();
        assert!(verify_attestation(RECORDED_SHA256, &tampered).is_err());
        assert!(
            verify_attestation(RECORDED_SHA256, &serde_json::json!({ "attestations": [] }))
                .unwrap_err()
                .contains("no build attestation")
        );
        assert!(verify_attestation("not-hex", &att).is_err());
    }

    mod pipeline {
        use super::*;
        use crate::domain::operation::OperationStatus;
        use crate::persistence::operations as ops;
        use crate::services::download::test_server::{Route, serve_owned};
        use sha2::Digest;

        struct Harness {
            _dir: tempfile::TempDir,
            db: Arc<Database>,
            paths: DataPaths,
        }

        fn harness() -> Harness {
            let dir = tempfile::tempdir().unwrap();
            let paths = DataPaths::under(dir.path());
            paths.create_all().unwrap();
            Harness {
                _dir: dir,
                db: Arc::new(crate::persistence::test_support::db()),
                paths,
            }
        }

        /// Runs one download against a local GitHub stand-in: `releases/latest` (claiming
        /// `claimed_sha256` for the asset), the asset bytes and the attestations answer.
        async fn run(
            h: &Harness,
            bytes: Vec<u8>,
            claimed_sha256: &str,
            attestations: serde_json::Value,
        ) -> ops::Operation {
            let size = bytes.len();
            let latest = serde_json::json!({
                "tag_name": "v1.13.5",
                "assets": [{
                    "name": ASSET,
                    "browser_download_url": format!("https://github.com/php/frankenphp/releases/download/v1.13.5/{ASSET}"),
                    "size": size,
                    "digest": format!("sha256:{claimed_sha256}"),
                }]
            });
            let server = serve_owned(vec![
                (
                    "/repos/php/frankenphp/releases/latest".into(),
                    Route::Bytes(latest.to_string().into_bytes()),
                ),
                (
                    format!("/php/frankenphp/releases/download/v1.13.5/{ASSET}"),
                    Route::Bytes(bytes),
                ),
                (
                    format!("/repos/php/frankenphp/attestations/sha256:{claimed_sha256}"),
                    Route::Bytes(attestations.to_string().into_bytes()),
                ),
            ]);
            let d = Arc::new(
                FrankenphpDownloader::new(
                    Arc::clone(&h.db),
                    h.paths.clone(),
                    Arc::new(crate::services::journal::NullSink),
                )
                .for_test_server(&server.base),
            );
            let (op, handle) = d.start().unwrap();
            handle.await.unwrap();
            h.db.read(|c| ops::get(c, &op)).unwrap()
        }

        fn assert_nothing_installed(h: &Harness) {
            assert!(
                !h.paths.packages.join("frankenphp").exists(),
                "nothing in bin"
            );
            assert_eq!(
                std::fs::read_dir(&h.paths.staging).unwrap().count(),
                0,
                "staging is empty"
            );
            let status = crate::services::frankenphp::status(&h.db).unwrap();
            assert_eq!(status.installation_id, None);
        }

        #[tokio::test]
        async fn bytes_that_differ_from_githubs_digest_are_never_installed() {
            let h = harness();
            let op = run(
                &h,
                b"not the zip".to_vec(),
                RECORDED_SHA256,
                recorded_attestations(),
            )
            .await;
            assert_eq!(op.status, OperationStatus::Failed);
            assert_eq!(op.error_code.as_deref(), Some("INTEGRITY_ERROR"));
            assert!(
                op.safe_error_message
                    .as_deref()
                    .unwrap_or_default()
                    .contains("isn't the one GitHub reports"),
                "{op:?}"
            );
            assert_nothing_installed(&h);
        }

        #[tokio::test]
        async fn a_download_without_a_valid_attestation_is_never_installed() {
            let h = harness();
            let bytes = b"PK\x05\x06 not really a zip".to_vec();
            let sha = hex::encode(sha2::Sha256::digest(&bytes));
            // GitHub's digest matches the bytes, but the attestation is for other bytes.
            let op = run(&h, bytes.clone(), &sha, recorded_attestations()).await;
            assert_eq!(op.status, OperationStatus::Failed);
            assert!(
                op.safe_error_message
                    .as_deref()
                    .unwrap_or_default()
                    .contains("didn't verify"),
                "{op:?}"
            );
            assert_nothing_installed(&h);
            // No attestation at all.
            let op = run(&h, bytes, &sha, serde_json::json!({ "attestations": [] })).await;
            assert!(
                op.safe_error_message
                    .as_deref()
                    .unwrap_or_default()
                    .contains("no build attestation"),
                "{op:?}"
            );
            assert_nothing_installed(&h);
        }
    }

    /// `cargo test live_frankenphp_download -- --ignored`: the real thing from GitHub (~60 MB):
    /// latest release, attestation verified, extracted into bin and registered.
    #[tokio::test]
    #[ignore = "downloads FrankenPHP from GitHub"]
    async fn live_frankenphp_download() {
        let dir = tempfile::tempdir().unwrap();
        let paths = DataPaths::under(dir.path());
        paths.create_all().unwrap();
        let db = Arc::new(crate::persistence::test_support::db());
        let d = Arc::new(FrankenphpDownloader::new(
            Arc::clone(&db),
            paths.clone(),
            Arc::new(crate::services::journal::NullSink),
        ));
        let (op, handle) = d.start().unwrap();
        handle.await.unwrap();
        let op = db
            .read(|c| crate::persistence::operations::get(c, &op))
            .unwrap();
        assert_eq!(
            op.status,
            crate::domain::operation::OperationStatus::Succeeded,
            "{op:?}"
        );
        let status = crate::services::frankenphp::status(&db).unwrap();
        assert!(status.verified_download, "{status:?}");
        assert!(status.problem.is_none(), "{status:?}");
        let path = status.path.unwrap();
        assert!(
            path.starts_with(&paths.packages.join("frankenphp").display().to_string()),
            "{path}"
        );
        assert!(status.php_version.is_some());
        assert_eq!(std::fs::read_dir(&paths.staging).unwrap().count(), 0);
    }

    #[test]
    fn folders_are_named_by_version_and_digest() {
        assert_eq!(
            folder_name("1.13.5", RECORDED_SHA256),
            "1.13.5-8a7b3013ca37"
        );
    }
}
