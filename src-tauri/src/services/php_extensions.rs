//! PHP extensions the official Windows builds don't include (ADR 0031): Redis, APCu,
//! igbinary, MongoDB, PCOV, Imagick and Xdebug.
//!
//! `catalog/php-extensions.json` is compiled into the app: one version per extension, one
//! official build per PHP line, each with its reviewed size and SHA-256. Installing one
//! (`install_php_extension`): download → SHA-256 → safe extraction → PHP itself must load it
//! (`php -n -d extension=…`) → php.ini through the config service (backup, check, rollback) →
//! running PHP backends restarted. A failure takes the new files out again.
//!
//! `php_<name>.dll` goes into the version's `ext\`; other DLLs (ImageMagick's) go next to
//! `php.exe`, the only place Windows finds them without changing PATH. What was placed is
//! recorded in `devluma-extensions\<name>.json` in the PHP folder, so removing one deletes
//! exactly those files, and the PHP folder stays self-contained.
//!
//! Xdebug is `onRequest`: it's installed but not turned on in php.ini, because it slows down
//! every request (`services::supervisor::backends` loads it only for requests that ask).

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, LazyLock, Mutex};

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::config::{ConfigChange, ConfigService, ConfigTarget};
use super::download::{self, DownloadOptions};
use super::install::ExecutableProbe;
use super::journal::{Journal, ProgressSink};
use super::php;
use super::runtime::{Selection, SelectionSource};
use super::supervisor::Supervisor;
use crate::domain::adapter::AdapterId;
use crate::domain::config_file;
use crate::error::{ErrorCode, IpcError};
use crate::persistence::installations::{self, InstallStatus, Installation};
use crate::persistence::operations::{EventLevel, NewOperation};
use crate::persistence::{Database, services};
use crate::security::archive::{self, ExtractLimits};
use crate::state::DataPaths;

pub const INSTALL: &str = "install_php_extension";
pub const REMOVE: &str = "remove_php_extension";
pub const ENABLE: &str = "enable_php_extension";
/// Records of what was placed, inside the PHP version's folder.
const RECORDS: &str = "devluma-extensions";
/// Exists while Xdebug is on for requests that ask (`services::debugging`).
pub const DEBUGGING: &str = "devluma-extensions/debugging";
const HOSTS: [&str; 2] = ["downloads.php.net", "xdebug.org"];

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Build {
    pub url: String,
    pub size_bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Extension {
    /// The module's name: `php_<id>.dll`, `extension=<id>`.
    pub id: String,
    pub display_name: String,
    pub description: String,
    pub version: String,
    pub license: String,
    pub homepage_url: String,
    /// Not turned on in php.ini by installing it (Xdebug).
    #[serde(default)]
    pub on_request: bool,
    /// By PHP line ("8.5"): x64, non-thread-safe, like Devluma's PHP.
    pub builds: BTreeMap<String, Build>,
}

impl Extension {
    pub fn dll(&self) -> String {
        format!("php_{}.dll", self.id)
    }

    fn ini_key(&self) -> &'static str {
        if config_file::is_zend_extension(&self.id) {
            "zend_extension"
        } else {
            "extension"
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PackFile {
    extensions: Vec<Extension>,
    /// Used by Devluma itself (`services::capture`), never placed in a PHP folder.
    capture: Extension,
}

static PACK: LazyLock<Option<PackFile>> =
    LazyLock::new(|| serde_json::from_str(include_str!("../../catalog/php-extensions.json")).ok());

pub fn pack() -> &'static [Extension] {
    PACK.as_ref().map_or(&[], |p| &p.extensions)
}

pub fn capture_extension() -> Option<&'static Extension> {
    PACK.as_ref().map(|p| &p.capture)
}

/// What Devluma placed into a PHP version's folder.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    version: String,
    /// Relative to the PHP folder, `/`-separated.
    files: Vec<String>,
}

pub fn has_dll(install: &Path, id: &str) -> bool {
    install.join("ext").join(format!("php_{id}.dll")).is_file()
}

fn record_path(install: &Path, id: &str) -> PathBuf {
    install.join(RECORDS).join(format!("{id}.json"))
}

fn record(install: &Path, id: &str) -> Option<Record> {
    let text = std::fs::read_to_string(record_path(install, id)).ok()?;
    serde_json::from_str(&text).ok()
}

/// "8.5" of "8.5.14".
pub fn line(version: &str) -> String {
    version.split('.').take(2).collect::<Vec<_>>().join(".")
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PhpExtensionView {
    pub id: String,
    pub display_name: String,
    pub description: String,
    pub version: String,
    pub license: String,
    pub homepage_url: String,
    pub on_request: bool,
    /// `None`: there is no official build for this PHP line.
    pub size_bytes: Option<u64>,
    pub source_host: Option<String>,
    /// The DLL is in `ext\`.
    pub installed: bool,
    /// `None` when Devluma didn't install it.
    pub installed_version: Option<String>,
    pub enabled: bool,
    pub update_available: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RequirementState {
    Loaded,
    /// Its DLL is there; php.ini doesn't turn it on.
    Off,
    /// In the extension pack, for this PHP line.
    Installable,
    Unavailable,
}

/// An extension a project needs.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Requirement {
    pub extension: String,
    pub needed_by: Vec<String>,
    pub state: RequirementState,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectRequirements {
    /// The project's PHP; `None` without one (nothing is checked then).
    pub php_version: Option<String>,
    pub php_installation_id: Option<String>,
    pub requirements: Vec<Requirement>,
}

type Failure = (ErrorCode, String);
/// Phase, bytes received, bytes in total.
type Progress<'a> = &'a dyn Fn(&str, Option<u64>, Option<u64>);

fn invalid(m: impl Into<String>) -> IpcError {
    IpcError::new(ErrorCode::ValidationError, m, true)
}

fn internal(m: impl Into<String>) -> Failure {
    (ErrorCode::Internal, m.into())
}

/// Where builds are downloaded from; tests point it at a local server.
#[derive(Clone)]
pub struct Source {
    pub opts: DownloadOptions,
    pub hosts: Vec<String>,
}

impl Default for Source {
    fn default() -> Self {
        Self {
            opts: DownloadOptions::default(),
            hosts: HOSTS.iter().map(|h| (*h).to_owned()).collect(),
        }
    }
}

/// Downloads, checks and unpacks a build into `staging`. Returns the folder with its DLLs.
/// Blocking.
pub fn fetch(
    ext: &Extension,
    build: &Build,
    source: &Source,
    staging: &Path,
    progress: Progress<'_>,
) -> Result<PathBuf, Failure> {
    std::fs::create_dir_all(staging)
        .map_err(|e| internal(format!("Couldn't prepare the download folder: {e}")))?;
    let name = build.url.rsplit('/').next().unwrap_or("extension.zip");
    let file = staging.join(name);
    progress("Downloading", Some(0), Some(build.size_bytes));
    let got = tauri::async_runtime::block_on(download::download(
        &build.url,
        &source.hosts,
        build.size_bytes,
        &file,
        &source.opts,
        &CancellationToken::new(),
        |got, total| {
            if got == total {
                progress("Downloading", Some(got), Some(total));
            }
        },
    ))
    .map_err(|e| (ErrorCode::NetworkError, format!("The download failed: {e}")))?;
    if !got.sha256.eq_ignore_ascii_case(&build.sha256) {
        return Err((
            ErrorCode::IntegrityError,
            format!(
                "The download's SHA-256 ({}) isn't the reviewed one ({}).",
                got.sha256, build.sha256
            ),
        ));
    }
    let dir = staging.join("extension");
    if name.ends_with(".dll") {
        std::fs::create_dir_all(&dir)
            .and_then(|()| std::fs::rename(&file, dir.join(ext.dll())))
            .map_err(|e| internal(format!("Couldn't unpack the download: {e}")))?;
    } else {
        archive::extract_zip(
            &file,
            &dir,
            ExtractLimits::for_archive(build.size_bytes, 0),
            &AtomicBool::new(false),
        )
        .map_err(|e| {
            (
                ErrorCode::IntegrityError,
                format!("The zip can't be extracted safely: {e}"),
            )
        })?;
    }
    Ok(dir)
}

/// Downloads and checks a build, places it into `install` and has PHP load it once. Returns
/// the files it created; on failure nothing new is left. Blocking.
fn fetch_and_place(
    ext: &Extension,
    build: &Build,
    source: &Source,
    probe: &dyn ExecutableProbe,
    install: &Path,
    staging: &Path,
    progress: Progress<'_>,
) -> Result<Vec<PathBuf>, Failure> {
    let dir = fetch(ext, build, source, staging, progress)?;
    progress("Checking the extension", None, None);
    let placed = place(ext, &dir, install)?;
    if let Err(m) = loads(ext, probe, install) {
        take_out(&placed);
        return Err((
            ErrorCode::IntegrityError,
            format!("PHP couldn't load {}: {m}", ext.display_name),
        ));
    }
    Ok(placed)
}

/// Copies the DLLs and writes the record. Never replaces a file that's already there.
fn place(ext: &Extension, dir: &Path, install: &Path) -> Result<Vec<PathBuf>, Failure> {
    if !dir.join(ext.dll()).is_file() {
        return Err((
            ErrorCode::IntegrityError,
            format!("The download has no {}.", ext.dll()),
        ));
    }
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map_err(|e| internal(e.to_string()))?
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.to_ascii_lowercase().ends_with(".dll"))
        .collect();
    names.sort();
    let files: Vec<String> = names
        .iter()
        .map(|n| {
            if n.eq_ignore_ascii_case(&ext.dll()) {
                format!("ext/{n}")
            } else {
                n.clone()
            }
        })
        .collect();
    if let Some(f) = files.iter().find(|f| install.join(f).exists()) {
        return Err((
            ErrorCode::ValidationError,
            format!(
                "{} is already there and Devluma didn't put it there. Move it aside first.",
                install.join(f).display()
            ),
        ));
    }
    let mut created = Vec::new();
    let write = |created: &mut Vec<PathBuf>| -> std::io::Result<()> {
        for (name, rel) in names.iter().zip(&files) {
            let target = install.join(rel);
            created.push(target.clone());
            std::fs::copy(dir.join(name), target)?;
        }
        let path = record_path(install, &ext.id);
        std::fs::create_dir_all(install.join(RECORDS))?;
        created.push(path.clone());
        let text = serde_json::to_string_pretty(&Record {
            version: ext.version.clone(),
            files: files.clone(),
        })?;
        std::fs::write(path, text)
    };
    if let Err(e) = write(&mut created) {
        take_out(&created);
        return Err(internal(format!("Couldn't copy the extension: {e}")));
    }
    Ok(created)
}

fn take_out(files: &[PathBuf]) {
    for f in files {
        let _ = std::fs::remove_file(f);
    }
}

/// PHP loads only this extension, without php.ini.
fn loads(ext: &Extension, probe: &dyn ExecutableProbe, install: &Path) -> Result<(), String> {
    let dir = format!("extension_dir=\"{}\"", install.join("ext").display());
    let load = format!("{}={}", ext.ini_key(), ext.id);
    let out = probe.run(
        &install.join("php.exe"),
        &["-n", "-d", &dir, "-d", &load, "-m"],
    )?;
    let (modules, warnings) = php::parse_modules(&out);
    if modules.iter().any(|m| m.eq_ignore_ascii_case(&ext.id)) {
        Ok(())
    } else if warnings.is_empty() {
        Err("it isn't among PHP's modules.".into())
    } else {
        Err(warnings.join(" "))
    }
}

/// The user moves from one PHP version to another (`services::versions`): the pack
/// extensions installed in `old` are placed into `new` too, copied within a PHP line and
/// downloaded for another one. Returns the files created and the names that couldn't follow.
pub fn carry(
    probe: &dyn ExecutableProbe,
    source: &Source,
    (old, old_version): (&Path, &str),
    (new, new_version): (&Path, &str),
    staging: &Path,
) -> (Vec<PathBuf>, Vec<(String, String)>) {
    let (mut created, mut missing) = (Vec::new(), Vec::new());
    for ext in pack() {
        let Some(rec) = record(old, &ext.id) else {
            continue;
        };
        if new.join("ext").join(ext.dll()).exists() {
            continue;
        }
        let result = if line(old_version) == line(new_version) {
            copy_from(ext, &rec, old, new).and_then(|files| {
                loads(ext, probe, new).inspect_err(|_| take_out(&files))?;
                Ok(files)
            })
        } else {
            match ext.builds.get(&line(new_version)) {
                None => Err(format!("there is no build for PHP {}.", line(new_version))),
                Some(b) => fetch_and_place(
                    ext,
                    b,
                    source,
                    probe,
                    new,
                    &staging.join(&ext.id),
                    &|_, _, _| {},
                )
                .map_err(|(_, m)| m),
            }
        };
        let _ = std::fs::remove_dir_all(staging.join(&ext.id));
        if result.is_ok() && ext.on_request && old.join(DEBUGGING).is_file() {
            let switch = new.join(DEBUGGING);
            if std::fs::write(&switch, "on").is_ok() {
                created.push(switch);
            }
        }
        match result {
            Ok(files) => created.extend(files),
            Err(m) => missing.push((ext.id.clone(), m)),
        }
    }
    (created, missing)
}

fn copy_from(
    ext: &Extension,
    rec: &Record,
    old: &Path,
    new: &Path,
) -> Result<Vec<PathBuf>, String> {
    let mut created = Vec::new();
    let record_file = format!("{RECORDS}/{}.json", ext.id);
    for rel in rec.files.iter().chain([&record_file]) {
        let step = crate::security::paths::join_relative(old, rel)
            .and_then(|from| Ok((from, crate::security::paths::join_relative(new, rel)?)))
            .map_err(|e| e.to_string())
            .and_then(|(from, to)| {
                if to.exists() {
                    return Err(format!("{} already exists.", to.display()));
                }
                if let Some(parent) = to.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
                created.push(to.clone());
                std::fs::copy(from, to).map_err(|e| e.to_string())
            });
        if let Err(m) = step {
            take_out(&created);
            return Err(m);
        }
    }
    Ok(created)
}

pub struct PhpExtensions {
    db: Arc<Database>,
    paths: DataPaths,
    sink: Arc<dyn ProgressSink>,
    probe: Arc<dyn ExecutableProbe>,
    supervisor: Arc<Supervisor>,
    config: Arc<ConfigService>,
    source: Source,
    pack: Vec<Extension>,
    /// PHP installations with an install or removal in progress.
    busy: Mutex<HashSet<String>>,
}

struct Target {
    inst: Installation,
    dir: PathBuf,
    version: String,
}

impl PhpExtensions {
    pub fn new(
        db: Arc<Database>,
        paths: DataPaths,
        sink: Arc<dyn ProgressSink>,
        probe: Arc<dyn ExecutableProbe>,
        supervisor: Arc<Supervisor>,
        config: Arc<ConfigService>,
    ) -> Self {
        Self {
            db,
            paths,
            sink,
            probe,
            supervisor,
            config,
            source: Source::default(),
            pack: pack().to_vec(),
            busy: Mutex::new(HashSet::new()),
        }
    }

    fn target(&self, installation_id: &str) -> Result<Target, IpcError> {
        let inst = self.db.read(|c| installations::get(c, installation_id))?;
        if inst.package_id != "php" || inst.status != InstallStatus::Installed {
            return Err(invalid("That isn't an installed PHP version."));
        }
        let dir = crate::security::paths::ensure_within(
            &self.paths.packages,
            Path::new(&inst.install_path),
        )
        .map_err(|_| invalid("This PHP version's folder is missing."))?;
        let version = inst
            .package_version_id
            .split('@')
            .nth(1)
            .unwrap_or_default()
            .to_owned();
        Ok(Target { inst, dir, version })
    }

    fn extension(&self, id: &str) -> Result<&Extension, IpcError> {
        self.pack
            .iter()
            .find(|e| e.id == id)
            .ok_or_else(|| invalid("Devluma doesn't offer that extension."))
    }

    pub fn list(&self, installation_id: &str) -> Result<Vec<PhpExtensionView>, IpcError> {
        let t = self.target(installation_id)?;
        let enabled: Vec<String> = std::fs::read_to_string(t.dir.join(php::INI_FILE))
            .map(|ini| config_file::php_extensions(&ini))
            .unwrap_or_default();
        Ok(self
            .pack
            .iter()
            .map(|e| {
                let build = e.builds.get(&line(&t.version));
                let installed = t.dir.join("ext").join(e.dll()).is_file();
                let installed_version = record(&t.dir, &e.id)
                    .filter(|_| installed)
                    .map(|r| r.version);
                PhpExtensionView {
                    id: e.id.clone(),
                    display_name: e.display_name.clone(),
                    description: e.description.clone(),
                    version: e.version.clone(),
                    license: e.license.clone(),
                    homepage_url: e.homepage_url.clone(),
                    on_request: e.on_request,
                    size_bytes: build.map(|b| b.size_bytes),
                    source_host: build
                        .and_then(|b| url::Url::parse(&b.url).ok())
                        .and_then(|u| u.host_str().map(str::to_owned)),
                    installed,
                    update_available: build.is_some()
                        && installed_version.as_ref().is_some_and(|v| *v != e.version),
                    installed_version,
                    enabled: enabled.contains(&e.id),
                }
            })
            .collect())
    }

    /// The extensions a project needs and whether its PHP has them.
    pub fn requirements(&self, project_id: &str) -> Result<ProjectRequirements, IpcError> {
        let (root, php) = self.db.read(|c| {
            Ok((
                crate::persistence::projects::get(c, project_id)?.root_path,
                super::runtime::effective(c, Some(project_id), "php")?,
            ))
        })?;
        let Some(sel) = php else {
            return Ok(ProjectRequirements {
                php_version: None,
                php_installation_id: None,
                requirements: Vec::new(),
            });
        };
        let needs = super::ext_requirements::of_project(Path::new(&root));
        let mut requirements = Vec::new();
        if !needs.is_empty() {
            let dir = Path::new(&sel.install_path);
            let loaded: HashSet<String> = php::inspect(self.probe.as_ref(), dir)
                .map_err(|e| invalid(format!("Couldn't check PHP {}: {e}", sel.version)))?
                .loaded_modules
                .iter()
                .map(|m| super::ext_requirements::normalize(m))
                .collect();
            for (extension, needed_by) in needs {
                let state = if loaded.contains(&extension) {
                    RequirementState::Loaded
                } else if has_dll(dir, &extension) {
                    RequirementState::Off
                } else if self
                    .pack
                    .iter()
                    .any(|e| e.id == extension && e.builds.contains_key(&line(&sel.version)))
                {
                    RequirementState::Installable
                } else {
                    RequirementState::Unavailable
                };
                requirements.push(Requirement {
                    extension,
                    needed_by,
                    state,
                });
            }
        }
        Ok(ProjectRequirements {
            php_version: Some(sel.version),
            php_installation_id: Some(sel.installation_id),
            requirements,
        })
    }

    /// Turns on an extension whose DLL is already there, and restarts PHP for the sites.
    pub fn turn_on(
        self: &Arc<Self>,
        installation_id: &str,
        name: &str,
    ) -> Result<(String, std::thread::JoinHandle<()>), IpcError> {
        let t = self.target(installation_id)?;
        let name = super::ext_requirements::normalize(name);
        if !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') || !has_dll(&t.dir, &name)
        {
            return Err(invalid("This PHP version doesn't include that extension."));
        }
        self.start(ENABLE, t, move |me, journal, op, t| {
            let _ = journal.progress(op, "Turning it on in php.ini", None, None);
            me.enable(t, &name)?;
            me.with_backends_stopped(journal, op, t, || Ok(()))
        })
    }

    /// Installs (or updates) an extension in the background. Returns the operation id.
    pub fn install(
        self: &Arc<Self>,
        installation_id: &str,
        id: &str,
    ) -> Result<(String, std::thread::JoinHandle<()>), IpcError> {
        let t = self.target(installation_id)?;
        let ext = self.extension(id)?.clone();
        let build = ext.builds.get(&line(&t.version)).cloned().ok_or_else(|| {
            invalid(format!(
                "There is no official {} build for PHP {}.",
                ext.display_name,
                line(&t.version)
            ))
        })?;
        match record(&t.dir, id) {
            Some(r) if r.version == ext.version && t.dir.join("ext").join(ext.dll()).is_file() => {
                return Err(invalid(format!(
                    "{} {} is already installed.",
                    ext.display_name, ext.version
                )));
            }
            None if t.dir.join("ext").join(ext.dll()).exists() => {
                return Err(invalid(format!(
                    "{} is already in this PHP version's ext folder. Turn it on under Extensions.",
                    ext.dll()
                )));
            }
            _ => {}
        }
        self.start(INSTALL, t, move |me, journal, op, t| {
            me.run_install(journal, op, t, &ext, &build)
        })
    }

    /// Turns an extension off and deletes the files Devluma placed.
    pub fn remove(
        self: &Arc<Self>,
        installation_id: &str,
        id: &str,
    ) -> Result<(String, std::thread::JoinHandle<()>), IpcError> {
        let t = self.target(installation_id)?;
        let ext = self.extension(id)?.clone();
        if record(&t.dir, id).is_none() {
            return Err(invalid(format!(
                "Devluma didn't install {} here.",
                ext.display_name
            )));
        }
        if ext.on_request && super::debugging::is_on(&t.dir) {
            return Err(invalid(
                "Debugging is on for this PHP version. Turn it off first.",
            ));
        }
        self.start(REMOVE, t, move |me, journal, op, t| {
            me.run_remove(journal, op, t, &ext)
        })
    }

    fn start(
        self: &Arc<Self>,
        operation: &str,
        t: Target,
        work: impl FnOnce(&Self, &Journal<'_>, &str, &Target) -> Result<(), Failure> + Send + 'static,
    ) -> Result<(String, std::thread::JoinHandle<()>), IpcError> {
        let id = t.inst.id.clone();
        if !self.lock_busy().insert(id.clone()) {
            return Err(invalid(
                "Another extension is being installed or removed for this PHP version.",
            ));
        }
        let journal = Journal::new(&self.db, self.sink.as_ref());
        let op = match journal.start(&NewOperation {
            operation_type: operation,
            target_type: Some("installation"),
            target_id: Some(&id),
        }) {
            Ok(op) => op,
            Err(e) => {
                self.lock_busy().remove(&id);
                return Err(e.into());
            }
        };
        let (me, op_id) = (Arc::clone(self), op.id.clone());
        let handle = std::thread::spawn(move || {
            let journal = Journal::new(&me.db, me.sink.as_ref());
            let _ = journal.running(&op_id);
            let result = work(&me, &journal, &op_id, &t);
            let _ = std::fs::remove_dir_all(me.paths.staging.join(&op_id));
            me.lock_busy().remove(&id);
            let _ = match result {
                Ok(()) => journal.succeed(&op_id).map(|_| ()),
                Err((code, m)) => journal.fail(&op_id, code, &m).map(|_| ()),
            };
        });
        Ok((op.id, handle))
    }

    fn lock_busy(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.busy.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn run_install(
        &self,
        journal: &Journal<'_>,
        op: &str,
        t: &Target,
        ext: &Extension,
        build: &Build,
    ) -> Result<(), Failure> {
        let staging = self.paths.staging.join(op);
        let old = record(&t.dir, &ext.id);
        let progress = |phase: &str, got: Option<u64>, total: Option<u64>| {
            let _ = journal.progress(
                op,
                phase,
                got.and_then(|n| i64::try_from(n).ok()),
                total.and_then(|n| i64::try_from(n).ok()),
            );
        };
        let install = || -> Result<(), Failure> {
            // An update: the old files go aside until the new ones work.
            let aside = match &old {
                Some(rec) => Some(Aside::take(&t.dir, ext, rec, &staging.join("old"))?),
                None => None,
            };
            let result = fetch_and_place(
                ext,
                build,
                &self.source,
                self.probe.as_ref(),
                &t.dir,
                &staging,
                &progress,
            )
            .and_then(|placed| {
                if ext.on_request || old.is_some() {
                    return Ok(());
                }
                progress("Turning it on in php.ini", None, None);
                self.enable(t, &ext.id).inspect_err(|_| take_out(&placed))
            });
            if result.is_err()
                && let Some(a) = aside
            {
                a.put_back();
            }
            result
        };
        if old.is_some() {
            // PHP backends keep the DLL open.
            self.with_backends_stopped(journal, op, t, install)
        } else {
            install()?;
            if !ext.on_request {
                self.with_backends_stopped(journal, op, t, || Ok(()))?;
            }
            Ok(())
        }
    }

    fn enable(&self, t: &Target, id: &str) -> Result<(), Failure> {
        let php = Selection {
            installation_id: t.inst.id.clone(),
            version: t.version.clone(),
            install_path: t.dir.display().to_string(),
            source: SelectionSource::GlobalDefault,
        };
        super::composer::enable_extensions(
            &self.config,
            self.probe.as_ref(),
            &php,
            &[id.to_owned()],
        )
        .map(|_| ())
        .map_err(|e| (e.code, e.message))
    }

    fn run_remove(
        &self,
        journal: &Journal<'_>,
        op: &str,
        t: &Target,
        ext: &Extension,
    ) -> Result<(), Failure> {
        let rec = record(&t.dir, &ext.id)
            .ok_or_else(|| internal("Its record is missing; nothing was removed."))?;
        let ini = std::fs::read_to_string(t.dir.join(php::INI_FILE)).unwrap_or_default();
        if config_file::php_extensions(&ini).contains(&ext.id) {
            let _ = journal.progress(op, "Turning it off in php.ini", None, None);
            self.config
                .apply(
                    &ConfigTarget::Php {
                        installation_id: t.inst.id.clone(),
                    },
                    &ConfigChange::Settings {
                        values: BTreeMap::new(),
                        extensions: [(ext.id.clone(), false)].into(),
                    },
                )
                .map_err(|e| (e.code, e.message))?;
        }
        self.with_backends_stopped(journal, op, t, || {
            // Moved into staging first: all of them or none (one may be in use by a terminal).
            Aside::take(&t.dir, ext, &rec, &self.paths.staging.join(op).join("old")).map(|_| ())
        })
    }

    /// Runs `work` with this PHP version's running backends stopped, and starts them again
    /// either way.
    fn with_backends_stopped(
        &self,
        journal: &Journal<'_>,
        op: &str,
        t: &Target,
        work: impl FnOnce() -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        let live: Vec<services::ServiceInstance> = self
            .db
            .read(services::list)
            .map_err(|e| internal(e.to_string()))?
            .into_iter()
            .filter(|s| {
                s.package_installation_id == t.inst.id
                    && s.lifecycle_adapter == AdapterId::Php.as_str()
                    && s.observed_state.can_stop()
            })
            .collect();
        let mut stopped = Vec::new();
        let mut result = Ok(());
        for s in &live {
            let _ = journal.progress(op, &format!("Restarting {}", s.instance_name), None, None);
            match self.supervisor.stop_within(op, &s.id) {
                Ok(()) => stopped.push(s),
                Err(f) => {
                    result = Err((f.code, f.message));
                    break;
                }
            }
        }
        if result.is_ok() {
            result = work();
        }
        for s in stopped {
            if let Err(f) = self.supervisor.start_within(op, &s.id) {
                let m = format!("{} didn't start again: {}", s.instance_name, f.message);
                let _ = journal.event(op, EventLevel::Warn, &m, &serde_json::json!({}));
                if result.is_ok() {
                    result = Err((f.code, m));
                }
            }
        }
        result
    }
}

/// An extension's files moved out of the PHP folder.
struct Aside {
    moved: Vec<(PathBuf, PathBuf)>,
}

impl Aside {
    fn take(install: &Path, ext: &Extension, rec: &Record, to: &Path) -> Result<Self, Failure> {
        let mut out = Self { moved: Vec::new() };
        let record_file = format!("{RECORDS}/{}.json", ext.id);
        for rel in rec.files.iter().chain([&record_file]) {
            let paths = crate::security::paths::join_relative(install, rel)
                .and_then(|from| Ok((from, crate::security::paths::join_relative(to, rel)?)));
            let step = match paths {
                Err(e) => Err(e.to_string()),
                Ok((from, _)) if !from.exists() => Ok(()),
                Ok((from, target)) => target
                    .parent()
                    .map_or(Ok(()), std::fs::create_dir_all)
                    .and_then(|()| std::fs::rename(&from, &target))
                    .map(|()| out.moved.push((from.clone(), target)))
                    .map_err(|e| {
                        format!(
                            "{} is in use ({e}). Close terminals and programs that run this PHP version and try again.",
                            from.display()
                        )
                    }),
            };
            if let Err(m) = step {
                out.put_back();
                return Err(internal(m));
            }
        }
        Ok(out)
    }

    fn put_back(self) {
        for (from, to) in self.moved {
            let _ = std::fs::rename(to, from);
        }
    }
}

#[cfg(test)]
mod tests;
