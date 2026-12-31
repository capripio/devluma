//! Xdebug only for requests that ask for it (ADR 0032).
//!
//! Loading Xdebug slows every request down, so it stays out of php.ini. While debugging is on
//! for a PHP version, that version has a second php-cgi backend with Xdebug loaded
//! (`supervisor::backends`), and the web servers send it the requests that carry Xdebug's
//! cookie or parameter (`services::sites`). Turning it on or off applies the version's sites
//! again through the normal path. Visitors of a shared site never reach the debug backend.
//!
//! The switch is a file in the PHP version's folder, so it follows an upgrade together with
//! the extension itself (`php_extensions::carry`).

use std::path::Path;
use std::sync::{Arc, Mutex};

use serde::Serialize;

use super::journal::{Journal, ProgressSink};
use super::php_extensions::{DEBUGGING, has_dll};
use super::sites::SiteService;
use super::supervisor::backends::EDITOR_PORT;
use super::supervisor::behavior::{Failure, failure};
use crate::error::{ErrorCode, IpcError};
use crate::persistence::installations::{self, InstallStatus, Installation};
use crate::persistence::operations::{EventLevel, NewOperation};
use crate::persistence::{Database, DbError, sites};

pub const OPERATION: &str = "set_php_debugging";

/// Whether requests that ask for Xdebug are debugged with this PHP version.
pub fn is_on(install: &Path) -> bool {
    install.join(DEBUGGING).is_file() && has_dll(install, "xdebug")
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PhpDebugging {
    /// Xdebug is in this PHP version's folder.
    pub available: bool,
    pub enabled: bool,
    /// Where the editor has to listen.
    pub editor_port: u16,
    /// Sites this applies to.
    pub sites: Vec<String>,
    /// An editor (or anything else) is listening on that port now.
    pub editor_listening: bool,
}

pub struct DebuggingService {
    db: Arc<Database>,
    sink: Arc<dyn ProgressSink>,
    sites: Arc<SiteService>,
    /// One change at a time.
    busy: Mutex<()>,
}

fn internal(e: DbError) -> Failure {
    failure(ErrorCode::Internal, e.to_string())
}

impl DebuggingService {
    pub fn new(db: Arc<Database>, sink: Arc<dyn ProgressSink>, sites: Arc<SiteService>) -> Self {
        Self {
            db,
            sink,
            sites,
            busy: Mutex::new(()),
        }
    }

    fn php(&self, id: &str) -> Result<Installation, IpcError> {
        let inst = self.db.read(|c| installations::get(c, id))?;
        if inst.package_id != "php" || inst.status != InstallStatus::Installed {
            return Err(IpcError::new(
                ErrorCode::ValidationError,
                "That isn't an installed PHP version.",
                false,
            ));
        }
        Ok(inst)
    }

    fn sites_of(&self, installation_id: &str) -> Result<Vec<sites::Site>, DbError> {
        Ok(self
            .db
            .read(sites::list)?
            .into_iter()
            .filter(|s| s.php_installation_id.as_deref() == Some(installation_id))
            .collect())
    }

    pub fn status(&self, installation_id: &str) -> Result<PhpDebugging, IpcError> {
        let inst = self.php(installation_id)?;
        let dir = Path::new(&inst.install_path);
        Ok(PhpDebugging {
            available: has_dll(dir, "xdebug"),
            enabled: is_on(dir),
            editor_port: EDITOR_PORT,
            sites: self
                .sites_of(installation_id)?
                .into_iter()
                .map(|s| s.domain)
                .collect(),
            editor_listening: !crate::platform::ports::is_free(EDITOR_PORT),
        })
    }

    /// Turns debugging on or off for a PHP version, in the background. Returns the
    /// operation id.
    pub fn set(
        self: &Arc<Self>,
        installation_id: &str,
        on: bool,
    ) -> Result<(String, std::thread::JoinHandle<()>), IpcError> {
        let inst = self.php(installation_id)?;
        if on && !has_dll(Path::new(&inst.install_path), "xdebug") {
            return Err(IpcError::new(
                ErrorCode::ValidationError,
                "Install Xdebug for this PHP version first.",
                true,
            ));
        }
        let journal = Journal::new(&self.db, self.sink.as_ref());
        let op = journal.start(&NewOperation {
            operation_type: OPERATION,
            target_type: Some("installation"),
            target_id: Some(installation_id),
        })?;
        let (me, op_id) = (Arc::clone(self), op.id.clone());
        let handle = std::thread::spawn(move || {
            let _one = me.busy.lock().unwrap_or_else(|e| e.into_inner());
            let journal = Journal::new(&me.db, me.sink.as_ref());
            let _ = journal.running(&op_id);
            let _ = match me.apply(&journal, &op_id, &inst, on) {
                Ok(()) => journal.succeed(&op_id).map(|_| ()),
                Err(f) => journal.fail(&op_id, f.code, &f.message).map(|_| ()),
            };
        });
        Ok((op.id, handle))
    }

    fn apply(
        &self,
        journal: &Journal<'_>,
        op: &str,
        inst: &Installation,
        on: bool,
    ) -> Result<(), Failure> {
        let dir = Path::new(&inst.install_path);
        let was_on = is_on(dir);
        let supervisor = self.sites.supervisor();
        let mut affected = self.sites_of(&inst.id).map_err(internal)?;
        if on {
            for id in supervisor.free_editor_port(op)? {
                if id != inst.id {
                    affected.extend(self.sites_of(&id).map_err(internal)?);
                }
            }
        }
        write_switch(dir, on)?;
        let mut done = Vec::new();
        let mut result = Ok(());
        for site in &affected {
            let _ = journal.progress(op, &format!("Updating {}", site.domain), None, None);
            done.push(site);
            if let Err(f) = self.sites.reapply(op, &site.id) {
                result = Err(failure(f.code, format!("{}: {}", site.domain, f.message)));
                break;
            }
        }
        if result.is_err() {
            let _ = write_switch(dir, was_on);
            for site in done {
                if let Err(f) = self.sites.reapply(op, &site.id) {
                    let _ = journal.event(
                        op,
                        EventLevel::Warn,
                        &format!("{} couldn't be put back: {}", site.domain, f.message),
                        &serde_json::json!({}),
                    );
                }
            }
        }
        if !is_on(dir) {
            supervisor.drop_debug_backend(op, &inst.id)?;
        }
        result
    }
}

fn write_switch(dir: &Path, on: bool) -> Result<(), Failure> {
    let file = dir.join(DEBUGGING);
    let result = if on {
        file.parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(&file, "on"))
    } else if file.exists() {
        std::fs::remove_file(&file)
    } else {
        Ok(())
    };
    result.map_err(|e| {
        failure(
            ErrorCode::Internal,
            format!("Couldn't save the setting: {e}"),
        )
    })
}
