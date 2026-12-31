//! Supervisor support for sites: on-demand PHP FastCGI backends, config validation and
//! reloads of a web server.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::behavior::{Failure, failure};
use super::{Supervisor, db_fail};
use crate::domain::adapter::AdapterId;
use crate::domain::service::ServiceState;
use crate::error::ErrorCode;
use crate::persistence::installations::{self, InstallStatus};
use crate::persistence::services::{self, NewService, ServiceInstance};
use crate::persistence::{DbResult, service_settings};
use crate::platform::ports;

/// Range PHP backends are assigned from (loopback only).
const FASTCGI_PORTS: std::ops::RangeInclusive<u16> = 9000..=9999;
/// Where editors wait for Xdebug by default (ADR 0032): never given to a backend.
pub const EDITOR_PORT: u16 = 9003;
/// `service_settings` key of the backend that has Xdebug loaded: "on".
pub const SETTING_DEBUG: &str = "debug";

/// The backend of a PHP installation: the normal one, or the one with Xdebug.
pub fn find_php_backend(
    c: &rusqlite::Connection,
    installation_id: &str,
    debug: bool,
) -> DbResult<Option<ServiceInstance>> {
    for s in services::list(c)? {
        if s.package_installation_id == installation_id
            && s.lifecycle_adapter == AdapterId::Php.as_str()
            && service_settings::get(c, &s.id)?.contains_key(SETTING_DEBUG) == debug
        {
            return Ok(Some(s));
        }
    }
    Ok(None)
}

fn free_fastcgi_port(all: &[ServiceInstance]) -> Result<u16, Failure> {
    FASTCGI_PORTS
        .clone()
        .find(|p| {
            *p != EDITOR_PORT
                && !all.iter().any(|s| s.port == Some(i64::from(*p)))
                && ports::is_free(*p)
        })
        .ok_or_else(|| {
            failure(
                ErrorCode::PortInUse,
                "No free port is left in 9000–9999 for a PHP backend.",
            )
        })
}

/// How long a reload waits for old workers; one with a long request may outlive it.
const WORKERS_EXIT: Duration = Duration::from_secs(10);

impl Supervisor {
    pub fn service(&self, id: &str) -> Result<ServiceInstance, Failure> {
        self.get(id)
    }

    /// `services/<id>` — the service's Devluma-managed folder.
    pub fn service_dir(&self, id: &str) -> PathBuf {
        self.paths.services.join(id)
    }

    /// The FastCGI backend for a PHP installation: created if missing, started if not
    /// running. `debug`: the one with Xdebug loaded (ADR 0032). Runs inline (blocking) as
    /// part of the caller's operation.
    pub fn ensure_php_backend(
        self: &Arc<Self>,
        installation_id: &str,
        op: &str,
        debug: bool,
    ) -> Result<ServiceInstance, Failure> {
        let inst = self
            .db
            .read(|c| installations::get(c, installation_id))
            .map_err(db_fail)?;
        if inst.package_id != "php" || inst.status != InstallStatus::Installed {
            return Err(failure(
                ErrorCode::ValidationError,
                "The selected PHP version isn't installed.",
            ));
        }
        let all = self.db.read(services::list).map_err(db_fail)?;
        let existing = self
            .db
            .read(|c| find_php_backend(c, installation_id, debug))
            .map_err(db_fail)?;
        let svc = match existing {
            Some(s) => s,
            None => {
                let port = free_fastcgi_port(&all)?;
                let version = inst
                    .package_version_id
                    .split('@')
                    .nth(1)
                    .unwrap_or("php")
                    .replace('.', "-");
                let name = format!("php-{version}{}", if debug { "-xdebug" } else { "" });
                let svc = self
                    .db
                    .write(|c| {
                        let svc = services::create(
                            c,
                            &NewService {
                                package_installation_id: installation_id,
                                instance_name: &name,
                                service_type: "fastcgi",
                                lifecycle_adapter: AdapterId::Php.as_str(),
                                port: Some(port),
                                admin_port: None,
                                bind_address: Some("127.0.0.1"),
                                config_path: None,
                                data_path: None,
                            },
                        )?;
                        if debug {
                            service_settings::update(
                                c,
                                &svc.id,
                                &[(SETTING_DEBUG.to_owned(), Some("on".to_owned()))].into(),
                            )?;
                        }
                        Ok(svc)
                    })
                    .map_err(db_fail)?;
                self.emit(&svc.id);
                svc
            }
        };
        if matches!(
            svc.observed_state,
            ServiceState::Running | ServiceState::Degraded
        ) {
            return Ok(svc);
        }
        if !svc.observed_state.can_start() {
            return Err(failure(
                ErrorCode::ValidationError,
                format!(
                    "The PHP backend {} is {}; try again in a moment.",
                    svc.instance_name,
                    svc.observed_state.as_str()
                ),
            ));
        }
        let _guard = self
            .claim(&svc.id)
            .map_err(|e| failure(e.code, e.message))?;
        self.do_start(op, &svc.id)?;
        self.get(&svc.id)
    }

    /// The port a PHP installation's backend uses, or would be given (for previews).
    pub fn php_backend_port(&self, installation_id: &str, debug: bool) -> Result<u16, Failure> {
        let (all, existing) = self
            .db
            .read(|c| {
                Ok((
                    services::list(c)?,
                    find_php_backend(c, installation_id, debug)?,
                ))
            })
            .map_err(db_fail)?;
        if let Some(port) = existing
            .and_then(|s| s.port)
            .and_then(|p| u16::try_from(p).ok())
        {
            return Ok(port);
        }
        free_fastcgi_port(&all)
    }

    /// Moves PHP backends off the port editors wait for Xdebug on. Returns the PHP
    /// installations whose sites have to be applied again; that starts the backends.
    pub(crate) fn free_editor_port(self: &Arc<Self>, op: &str) -> Result<Vec<String>, Failure> {
        let all = self.db.read(services::list).map_err(db_fail)?;
        let mut moved = Vec::new();
        for s in all.iter().filter(|s| {
            s.lifecycle_adapter == AdapterId::Php.as_str() && s.port == Some(i64::from(EDITOR_PORT))
        }) {
            if s.observed_state.can_stop() {
                self.stop_within(op, &s.id)?;
            }
            let port = free_fastcgi_port(&all)?;
            self.db
                .write(|c| services::set_ports(c, &s.id, port, None))
                .map_err(db_fail)?;
            self.emit(&s.id);
            moved.push(s.package_installation_id.clone());
        }
        Ok(moved)
    }

    /// Stops and forgets a PHP installation's Xdebug backend, if it has one.
    pub(crate) fn drop_debug_backend(
        self: &Arc<Self>,
        op: &str,
        installation_id: &str,
    ) -> Result<(), Failure> {
        let Some(svc) = self
            .db
            .read(|c| find_php_backend(c, installation_id, true))
            .map_err(db_fail)?
        else {
            return Ok(());
        };
        if svc.observed_state.can_stop() {
            self.stop_within(op, &svc.id)?;
        }
        self.remove(&svc.id)
            .map(|_| ())
            .map_err(|e| failure(e.code, e.message))
    }

    /// Stops a service as a step of the caller's operation (nothing to do if it isn't running).
    pub(crate) fn stop_within(self: &Arc<Self>, op: &str, id: &str) -> Result<(), Failure> {
        let _guard = self.claim(id).map_err(|e| failure(e.code, e.message))?;
        self.do_stop(op, id)
    }

    /// Starts a stopped service as a step of the caller's operation.
    pub(crate) fn start_within(self: &Arc<Self>, op: &str, id: &str) -> Result<(), Failure> {
        let _guard = self.claim(id).map_err(|e| failure(e.code, e.message))?;
        self.do_start(op, id)
    }

    /// Regenerates a web server's managed config and runs its native validator.
    pub fn validate_config(&self, id: &str) -> Result<(), Failure> {
        let svc = self.get(id)?;
        let (ctx, beh) = self.context(&svc)?;
        beh.prepare(&ctx)?;
        beh.validate(&ctx)
    }

    /// Reloads a running service's configuration. Returns false if it isn't running. For
    /// Nginx and Apache it also waits (up to `WORKERS_EXIT`) until the workers that still
    /// serve the old configuration are gone: they'd answer 502 once an old PHP backend stops.
    pub fn reload_if_running(&self, id: &str) -> Result<bool, Failure> {
        let svc = self.get(id)?;
        if !matches!(
            svc.observed_state,
            ServiceState::Running | ServiceState::Degraded
        ) {
            return Ok(false);
        }
        let (ctx, beh) = self.context(&svc)?;
        let workers = self.worker_pids(&svc);
        beh.reload(&ctx)?;
        let deadline = Instant::now() + WORKERS_EXIT;
        while !workers.is_empty()
            && self.worker_pids(&svc).iter().any(|p| workers.contains(p))
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(true)
    }

    /// Worker processes of a web server that replaces them when it reloads: everything in
    /// its job except the main process. Empty for servers that reload in place (Caddy).
    fn worker_pids(&self, svc: &ServiceInstance) -> Vec<u32> {
        if !matches!(
            AdapterId::parse(&svc.lifecycle_adapter),
            Some(AdapterId::Nginx | AdapterId::Apache)
        ) {
            return Vec::new();
        }
        let main = svc.pid.and_then(|p| u32::try_from(p).ok());
        self.live
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&svc.id)
            .and_then(|l| l.job.process_ids().ok())
            .unwrap_or_default()
            .into_iter()
            .filter(|p| Some(*p) != main)
            .collect()
    }
}
