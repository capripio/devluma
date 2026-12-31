//! "Dumps & queries" (ADR 0033): shows what PHP projects `dump()`, and Laravel's queries, log
//! entries, views and jobs, without changing the projects.
//!
//! While capture is on, the PHP versions it covers load our script (`capture/agent.php`) and
//! the official `opentelemetry` extension through a generated settings file in
//! `PHP_INI_SCAN_DIR` (`ca_bundle::php_env`); php.ini isn't changed. The script sends entries
//! to a listener on 127.0.0.1 that only accepts this run's random token.
//!
//! Entries can hold private data, so they stay in memory: they're gone when Devluma closes,
//! and never reach the database, logs or the diagnostics export. Capture is off after a start.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use serde::{Deserialize, Serialize};

use super::install::ExecutableProbe;
use super::journal::{Journal, ProgressSink};
use super::php;
use super::php_extensions::{self, Extension, Source};
use super::supervisor::Supervisor;
use crate::domain::adapter::AdapterId;
use crate::domain::config_file;
use crate::error::{ErrorCode, IpcError};
use crate::persistence::installations::{self, InstallStatus, Installation};
use crate::persistence::operations::{EventLevel, NewOperation};
use crate::persistence::{Database, services};
use crate::security::redact;
use crate::state::DataPaths;

pub const OPERATION: &str = "set_capture";
const AGENT: &str = include_str!("capture/agent.php");
const MAX_ENTRIES: usize = 5000;
const MAX_DUMPS: usize = 500;
const MAX_BYTES: usize = 32 * 1024 * 1024;
const MAX_LINE: u64 = 1024 * 1024;
const MAX_CONNECTIONS: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Dump,
    Query,
    Log,
    View,
    Job,
    Request,
}

/// The request, command or job an entry belongs to.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Run {
    pub id: String,
    pub kind: String,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all(serialize = "camelCase"))]
pub struct Entry {
    /// Increases by one per entry.
    #[serde(default)]
    pub id: u64,
    pub run: Run,
    pub kind: Kind,
    /// Unix time in seconds.
    pub at: f64,
    #[serde(default)]
    pub text: String,
    /// Query: connection. Log: level. Job: state. Request: status. Dump: its label.
    #[serde(default)]
    pub title: String,
    /// Query: bindings. Failed job: the error.
    #[serde(default)]
    pub details: String,
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub line: Option<u32>,
    #[serde(default)]
    pub ms: Option<f64>,
}

impl Entry {
    fn size(&self) -> usize {
        self.text.len() + self.details.len() + self.title.len() + self.run.label.len() + 200
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureStatus {
    pub on: bool,
    /// PHP versions covered while on.
    pub php_versions: Vec<String>,
    /// Entries newer than the asked-for id, oldest first.
    pub entries: Vec<Entry>,
    /// Entries up to this id are gone (cleared, or pushed out by newer ones).
    pub gone_until: u64,
}

#[derive(Default)]
struct Store {
    entries: VecDeque<Entry>,
    bytes: usize,
    dumps: usize,
    last_id: u64,
}

impl Store {
    fn push(&mut self, mut e: Entry) {
        self.last_id += 1;
        e.id = self.last_id;
        self.bytes += e.size();
        self.dumps += usize::from(e.kind == Kind::Dump);
        self.entries.push_back(e);
        while self.entries.len() > MAX_ENTRIES || self.bytes > MAX_BYTES {
            self.drop_at(0);
        }
        if self.dumps > MAX_DUMPS
            && let Some(i) = self.entries.iter().position(|e| e.kind == Kind::Dump)
        {
            self.drop_at(i);
        }
    }

    fn drop_at(&mut self, i: usize) {
        if let Some(e) = self.entries.remove(i) {
            self.bytes -= e.size();
            self.dumps -= usize::from(e.kind == Kind::Dump);
        }
    }
}

/// The part connection threads share.
struct Collector {
    token: String,
    port: u16,
    open: AtomicBool,
    store: Arc<Mutex<Store>>,
    connections: Mutex<Vec<(u64, TcpStream)>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Collector {
    fn start(store: Arc<Mutex<Store>>) -> std::io::Result<Arc<Self>> {
        let mut secret = [0u8; 32];
        crate::platform::random::fill(&mut secret)?;
        let token = hex::encode(secret);
        redact::register_secret(&token);
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let me = Arc::new(Self {
            token,
            port: listener.local_addr()?.port(),
            open: AtomicBool::new(true),
            store,
            connections: Mutex::new(Vec::new()),
        });
        let shared = Arc::clone(&me);
        std::thread::spawn(move || shared.accept(&listener));
        Ok(me)
    }

    fn accept(self: &Arc<Self>, listener: &TcpListener) {
        for (n, stream) in (0u64..).zip(listener.incoming()) {
            if !self.open.load(Ordering::SeqCst) {
                return;
            }
            let Ok(stream) = stream else { continue };
            let Ok(copy) = stream.try_clone() else {
                continue;
            };
            {
                let mut all = lock(&self.connections);
                if all.len() >= MAX_CONNECTIONS {
                    continue;
                }
                all.push((n, copy));
            }
            let me = Arc::clone(self);
            std::thread::spawn(move || {
                me.read(stream);
                lock(&me.connections).retain(|(id, _)| *id != n);
            });
        }
    }

    fn read(&self, stream: TcpStream) {
        // A program that isn't our script says nothing useful; don't wait for it.
        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
        let mut reader = BufReader::new(stream);
        let next = |reader: &mut BufReader<TcpStream>| -> Option<Vec<u8>> {
            let mut line = Vec::new();
            reader
                .by_ref()
                .take(MAX_LINE)
                .read_until(b'\n', &mut line)
                .ok()?;
            (line.pop() == Some(b'\n')).then_some(line)
        };
        if next(&mut reader).is_none_or(|l| l != self.token.as_bytes()) {
            return;
        }
        // Queue workers stay connected and may be quiet for hours.
        let _ = reader.get_ref().set_read_timeout(None);
        while let Some(line) = next(&mut reader) {
            if !self.open.load(Ordering::SeqCst) {
                return;
            }
            if let Ok(mut e) = serde_json::from_slice::<Entry>(&line) {
                for text in [&mut e.text, &mut e.details, &mut e.run.label] {
                    if let std::borrow::Cow::Owned(clean) = redact::redact(text) {
                        *text = clean;
                    }
                }
                lock(&self.store).push(e);
            }
        }
    }

    fn stop(&self) {
        self.open.store(false, Ordering::SeqCst);
        // Wakes the accept loop so that it ends and frees the port.
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        for (_, s) in lock(&self.connections).drain(..) {
            let _ = s.shutdown(Shutdown::Both);
        }
    }
}

type Failure = (ErrorCode, String);

fn internal(e: impl std::fmt::Display) -> Failure {
    (ErrorCode::Internal, e.to_string())
}

fn dir(paths: &DataPaths) -> PathBuf {
    paths.root.join("capture")
}

/// Settings folder of one PHP installation, for `PHP_INI_SCAN_DIR`. It holds a file only while
/// capture is on, so terminals that are already open follow the switch.
pub fn scan_dir(paths: &DataPaths, php_install: &Path) -> Option<PathBuf> {
    php_install
        .file_name()
        .map(|n| dir(paths).join("php").join(n))
}

/// Turns capture off for every PHP, without touching running services: our script does nothing
/// once its endpoint file is gone. At startup and exit.
pub fn forget(paths: &DataPaths) {
    let _ = std::fs::remove_file(dir(paths).join("endpoint.json"));
    let _ = std::fs::remove_dir_all(dir(paths).join("php"));
}

struct Covered {
    inst: Installation,
    version: String,
    line: String,
}

struct Active {
    collector: Arc<Collector>,
    versions: Vec<String>,
}

pub struct CaptureService {
    db: Arc<Database>,
    paths: DataPaths,
    sink: Arc<dyn ProgressSink>,
    probe: Arc<dyn ExecutableProbe>,
    supervisor: Arc<Supervisor>,
    source: Source,
    store: Arc<Mutex<Store>>,
    active: Mutex<Option<Active>>,
    busy: AtomicBool,
}

impl CaptureService {
    pub fn new(
        db: Arc<Database>,
        paths: DataPaths,
        sink: Arc<dyn ProgressSink>,
        probe: Arc<dyn ExecutableProbe>,
        supervisor: Arc<Supervisor>,
    ) -> Self {
        forget(&paths);
        Self {
            db,
            paths,
            sink,
            probe,
            supervisor,
            source: Source::default(),
            store: Arc::default(),
            active: Mutex::new(None),
            busy: AtomicBool::new(false),
        }
    }

    pub fn status(&self, after: u64) -> CaptureStatus {
        let (on, php_versions) = match &*lock(&self.active) {
            Some(a) => (true, a.versions.clone()),
            None => (false, Vec::new()),
        };
        let s = lock(&self.store);
        CaptureStatus {
            on,
            php_versions,
            gone_until: s.entries.front().map_or(s.last_id, |e| e.id - 1),
            entries: s.entries.iter().filter(|e| e.id > after).cloned().collect(),
        }
    }

    pub fn clear(&self) {
        let mut s = lock(&self.store);
        s.entries.clear();
        (s.bytes, s.dumps) = (0, 0);
    }

    /// When Devluma exits.
    pub fn end(&self) {
        if let Some(a) = lock(&self.active).take() {
            a.collector.stop();
        }
        forget(&self.paths);
    }

    fn installed_php(&self) -> Result<Vec<Covered>, IpcError> {
        Ok(self
            .db
            .read(installations::list)?
            .into_iter()
            .filter(|i| i.package_id == "php" && i.status == InstallStatus::Installed)
            .map(|inst| {
                let version = inst
                    .package_version_id
                    .split('@')
                    .nth(1)
                    .unwrap_or_default()
                    .to_owned();
                Covered {
                    line: php_extensions::line(&version),
                    version,
                    inst,
                }
            })
            .collect())
    }

    /// Turns capture on or off in the background. Returns the operation id.
    pub fn set(
        self: &Arc<Self>,
        on: bool,
    ) -> Result<(String, std::thread::JoinHandle<()>), IpcError> {
        let invalid = |m: &str| IpcError::new(ErrorCode::ValidationError, m, true);
        let ext = php_extensions::capture_extension()
            .cloned()
            .ok_or_else(IpcError::internal)?;
        let php: Vec<Covered> = self
            .installed_php()?
            .into_iter()
            .filter(|p| ext.builds.contains_key(&p.line))
            .collect();
        if on && php.is_empty() {
            return Err(invalid("Install PHP 8.1 or newer first."));
        }
        if self.busy.swap(true, Ordering::SeqCst) {
            return Err(invalid("Capture is already being turned on or off."));
        }
        let journal = Journal::new(&self.db, self.sink.as_ref());
        let op = journal
            .start(&NewOperation {
                operation_type: OPERATION,
                target_type: None,
                target_id: None,
            })
            .inspect_err(|_| self.busy.store(false, Ordering::SeqCst))?;
        let (me, op_id) = (Arc::clone(self), op.id.clone());
        let handle = std::thread::spawn(move || {
            let journal = Journal::new(&me.db, me.sink.as_ref());
            let _ = journal.running(&op_id);
            let result = if on {
                me.turn_on(&journal, &op_id, &ext, &php)
            } else {
                me.end();
                me.restart(&journal, &op_id)
            };
            let _ = std::fs::remove_dir_all(me.paths.staging.join(&op_id));
            me.busy.store(false, Ordering::SeqCst);
            let _ = match result {
                Ok(()) => journal.succeed(&op_id).map(|_| ()),
                Err((code, m)) => journal.fail(&op_id, code, &m).map(|_| ()),
            };
        });
        Ok((op.id, handle))
    }

    fn turn_on(
        &self,
        journal: &Journal<'_>,
        op: &str,
        ext: &Extension,
        php: &[Covered],
    ) -> Result<(), Failure> {
        self.end();
        let home = dir(&self.paths);
        for p in php {
            self.ensure_extension(journal, op, ext, p)?;
        }
        let collector = Collector::start(Arc::clone(&self.store)).map_err(internal)?;
        let write = || -> std::io::Result<()> {
            std::fs::write(home.join("agent.php"), AGENT)?;
            std::fs::write(
                home.join("endpoint.json"),
                serde_json::json!({ "port": collector.port, "token": collector.token }).to_string(),
            )?;
            for p in php {
                let install = Path::new(&p.inst.install_path);
                let Some(folder) = scan_dir(&self.paths, install) else {
                    continue;
                };
                std::fs::create_dir_all(&folder)?;
                let own = std::fs::read_to_string(install.join(php::INI_FILE)).unwrap_or_default();
                let mut ini = String::from("; Generated by Devluma while capture is on.\n");
                if !config_file::php_extensions(&own).contains(&ext.id) {
                    ini.push_str(&format!(
                        "extension = \"{}\"\n",
                        self.dll(ext, &p.line).display()
                    ));
                }
                ini.push_str(&format!(
                    "auto_prepend_file = \"{}\"\n",
                    home.join("agent.php").display()
                ));
                std::fs::write(folder.join("devluma-capture.ini"), ini)?;
            }
            Ok(())
        };
        let written = write().map_err(|e| internal(format!("Couldn't set up capture: {e}")));
        *lock(&self.active) = Some(Active {
            collector: Arc::clone(&collector),
            versions: php.iter().map(|p| p.version.clone()).collect(),
        });
        let result = written.and_then(|()| self.restart(journal, op));
        if result.is_err() {
            self.end();
            let _ = self.restart(journal, op);
        }
        result
    }

    fn dll(&self, ext: &Extension, line: &str) -> PathBuf {
        dir(&self.paths)
            .join("ext")
            .join(format!("{}-{line}", ext.version))
            .join(ext.dll())
    }

    /// Downloads the extension for a PHP line once, and has that PHP load it.
    fn ensure_extension(
        &self,
        journal: &Journal<'_>,
        op: &str,
        ext: &Extension,
        p: &Covered,
    ) -> Result<(), Failure> {
        let target = self.dll(ext, &p.line);
        let mut fresh = false;
        if !target.is_file() {
            let build = ext
                .builds
                .get(&p.line)
                .ok_or_else(|| internal("There is no build for this PHP version."))?;
            let _ = journal.progress(
                op,
                &format!("Downloading the extension for PHP {}", p.line),
                None,
                None,
            );
            let staging = self.paths.staging.join(op).join(&p.line);
            let from = php_extensions::fetch(ext, build, &self.source, &staging, &|_, _, _| {})?;
            target
                .parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|()| std::fs::copy(from.join(ext.dll()), &target))
                .map_err(|e| internal(format!("Couldn't copy the extension: {e}")))?;
            fresh = true;
        }
        let load = format!("extension={}", target.display());
        let loaded = self
            .probe
            .run(
                &Path::new(&p.inst.install_path).join("php.exe"),
                &["-n", "-d", &load, "-m"],
            )
            .map(|out| php::parse_modules(&out));
        match loaded {
            Ok((modules, _)) if modules.contains(&ext.id) => Ok(()),
            other => {
                if fresh {
                    let _ = std::fs::remove_file(&target);
                }
                let why = match other {
                    Ok((_, warnings)) => warnings.join(" "),
                    Err(e) => e,
                };
                Err((
                    ErrorCode::IntegrityError,
                    format!("PHP {} couldn't load the extension. {why}", p.version),
                ))
            }
        }
    }

    /// Running PHP backends read their settings only when they start.
    fn restart(&self, journal: &Journal<'_>, op: &str) -> Result<(), Failure> {
        let live: Vec<_> = self
            .db
            .read(services::list)
            .map_err(internal)?
            .into_iter()
            .filter(|s| {
                s.lifecycle_adapter == AdapterId::Php.as_str() && s.observed_state.can_stop()
            })
            .collect();
        let mut result = Ok(());
        for s in live {
            let _ = journal.progress(op, &format!("Restarting {}", s.instance_name), None, None);
            if let Err(f) = self
                .supervisor
                .stop_within(op, &s.id)
                .and_then(|()| self.supervisor.start_within(op, &s.id))
            {
                let m = format!("{} didn't restart: {}", s.instance_name, f.message);
                let _ = journal.event(op, EventLevel::Warn, &m, &serde_json::json!({}));
                result = Err((f.code, m));
            }
        }
        result
    }
}

#[cfg(test)]
#[path = "capture/tests.rs"]
mod tests;
