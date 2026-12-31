//! Moving one service with a data folder to another installed version (ADR 0038).
//!
//! Versions of the same line (MariaDB 11.8.x) read each other's files, so they share a data
//! folder. Another line gets its own: the one it used before, or a new, empty one. The old
//! line's folder is never touched, so switching back brings its data back.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Serialize;

use super::behavior::{Failure, failure};
use super::{Started, Supervisor, db_fail, ipc};
use crate::domain::adapter::AdapterId;
use crate::error::{ErrorCode, IpcError};
use crate::persistence::installations::{self, InstallStatus, Installation};
use crate::persistence::service_data;
use crate::persistence::services::{self, ServiceInstance};
use crate::services::composer::version_key;

pub const OPERATION_TYPE: &str = "switch_service_version";

/// An installed version the service can run on.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceVersion {
    pub installation_id: String,
    pub version: String,
    pub current: bool,
    /// Keeps using the current data folder.
    pub same_data: bool,
    /// The service ran on this version line before; its data comes back.
    pub has_data: bool,
}

fn version_of(i: &Installation) -> &str {
    i.package_version_id.split('@').nth(1).unwrap_or_default()
}

fn invalid(m: impl Into<String>) -> Failure {
    failure(ErrorCode::ValidationError, m)
}

/// The version line of a service that keeps data; `None` for other services.
fn series_of(svc: &ServiceInstance, version: &str) -> Option<String> {
    svc.data_path.as_ref()?;
    AdapterId::parse(&svc.lifecycle_adapter)?.data_series(version)
}

impl Supervisor {
    /// The installed versions of a service's package, newest first. Empty for services
    /// without a data folder: those move with "Change version" (ADR 0023).
    pub fn service_versions(&self, id: &str) -> Result<Vec<ServiceVersion>, IpcError> {
        let svc = self.get(id).map_err(ipc)?;
        let (all, current) = self.db.read(|c| {
            Ok((
                installations::list(c)?,
                installations::get(c, &svc.package_installation_id)?,
            ))
        })?;
        let Some(series) = series_of(&svc, version_of(&current)) else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for i in all
            .iter()
            .filter(|i| i.package_id == current.package_id && i.status == InstallStatus::Installed)
        {
            let Some(other) = series_of(&svc, version_of(i)) else {
                continue;
            };
            let recorded = self.db.read(|c| service_data::get(c, id, &other))?;
            out.push(ServiceVersion {
                installation_id: i.id.clone(),
                version: version_of(i).to_owned(),
                current: i.id == current.id,
                same_data: other == series,
                has_data: other != series && recorded.is_some_and(|p| Path::new(&p).is_dir()),
            });
        }
        out.sort_by_key(|v| std::cmp::Reverse(version_key(&v.version)));
        Ok(out)
    }

    /// Switches the service, restarting it if it runs. A failure puts it back.
    pub fn switch_version(
        self: &Arc<Self>,
        id: &str,
        installation_id: &str,
    ) -> Result<Started, IpcError> {
        let versions = self.service_versions(id)?;
        let refuse = |m: &str| Err(ipc(invalid(m)));
        match versions
            .iter()
            .find(|v| v.installation_id == installation_id)
        {
            None => return refuse("This service can't run on that version."),
            Some(v) if v.current => return refuse("The service already uses that version."),
            Some(_) => {}
        }
        let (sid, to) = (id.to_owned(), installation_id.to_owned());
        self.run_op(id, OPERATION_TYPE, move |me, op| {
            me.do_switch(op, &sid, &to)
        })
    }

    fn do_switch(self: &Arc<Self>, op: &str, id: &str, to: &str) -> Result<(), Failure> {
        let before = self.get(id)?;
        let running = before.observed_state.is_live();
        if running {
            self.do_stop(op, id)?;
        }
        let mut made = None;
        let result = self.move_to(op, &before, to, &mut made).and_then(|()| {
            if running {
                self.do_start(op, id)
            } else {
                Ok(())
            }
        });
        let Err(f) = result else {
            self.emit(id);
            return Ok(());
        };
        let _ = self
            .journal()
            .progress(op, "Putting the service back", None, None);
        let back = self.put_back(op, &before, running, made);
        self.emit(id);
        Err(failure(
            f.code,
            match back {
                Ok(()) => format!("{} The service still uses its previous version.", f.message),
                Err(e) => format!(
                    "{} Putting the service back also failed: {}",
                    f.message, e.message
                ),
            },
        ))
    }

    /// `made` is set to (version line, folder) when a new data folder was created.
    fn move_to(
        &self,
        op: &str,
        before: &ServiceInstance,
        to: &str,
        made: &mut Option<(String, PathBuf)>,
    ) -> Result<(), Failure> {
        let id = &before.id;
        let (from, target) = self
            .db
            .read(|c| {
                Ok((
                    installations::get(c, &before.package_installation_id)?,
                    installations::get(c, to)?,
                ))
            })
            .map_err(db_fail)?;
        if target.package_id != from.package_id || target.status != InstallStatus::Installed {
            return Err(invalid("That version isn't installed anymore."));
        }
        let no_data = || invalid("This service has no data folder.");
        let old_data = before.data_path.clone().ok_or_else(no_data)?;
        let old_series = series_of(before, version_of(&from)).ok_or_else(no_data)?;
        let series = series_of(before, version_of(&target)).ok_or_else(no_data)?;
        let journal = self.journal();

        let data = if series == old_series {
            old_data.clone()
        } else {
            let recorded = self
                .db
                .read(|c| service_data::get(c, id, &series))
                .map_err(db_fail)?;
            let dir = match recorded {
                Some(p) => PathBuf::from(p),
                None => self.free_data_dir(&from.package_id, &before.instance_name, &series),
            };
            let (ctx, beh) = self.context(before)?;
            if !beh.is_data_initialized(&dir) {
                let _ = journal.progress(op, "Initializing the data folder", None, None);
                if !dir.exists() {
                    *made = Some((series.clone(), dir.clone()));
                }
                beh.initialize_data(Path::new(&target.install_path), &dir, ctx.port)?;
            }
            dir.display().to_string()
        };

        let _ = journal.progress(
            op,
            &format!("Switching to {}", version_of(&target)),
            None,
            None,
        );
        self.db
            .write(|c| {
                if series != old_series {
                    service_data::label_snapshots(c, id, &old_series)?;
                    service_data::set(c, id, &old_series, &old_data)?;
                    service_data::set(c, id, &series, &data)?;
                }
                services::set_installation(c, id, to)?;
                services::set_paths(c, id, before.config_path.as_deref(), Some(&data))
            })
            .map_err(db_fail)?;
        let (ctx, beh) = self.context(&self.get(id)?)?;
        beh.prepare(&ctx)?;
        beh.validate(&ctx)?;
        // PostgreSQL's and MySQL's settings live in the data folder, so the path changes too.
        let config = beh.config_path(&ctx).display().to_string();
        self.db
            .write(|c| services::set_paths(c, id, Some(&config), Some(&data)))
            .map_err(db_fail)
    }

    fn put_back(
        self: &Arc<Self>,
        op: &str,
        before: &ServiceInstance,
        running: bool,
        made: Option<(String, PathBuf)>,
    ) -> Result<(), Failure> {
        let id = &before.id;
        self.do_stop(op, id)?;
        self.db
            .write(|c| {
                services::set_installation(c, id, &before.package_installation_id)?;
                services::set_paths(
                    c,
                    id,
                    before.config_path.as_deref(),
                    before.data_path.as_deref(),
                )?;
                if let Some((series, _)) = &made {
                    service_data::remove(c, id, series)?;
                }
                Ok(())
            })
            .map_err(db_fail)?;
        // Only a folder this switch created itself; nobody has used it yet.
        if let Some((_, dir)) = made {
            let _ = std::fs::remove_dir_all(dir);
        }
        self.validate_config(id)?;
        if running {
            self.do_start(op, id)?;
        }
        Ok(())
    }

    /// `data\<package>\<name>-<line>`, or the next free name if something is already there.
    fn free_data_dir(&self, package: &str, name: &str, series: &str) -> PathBuf {
        let parent = self.paths.data.join(package);
        let base = format!("{name}-{series}");
        let mut dir = parent.join(&base);
        let mut n = 2;
        while dir.exists() {
            dir = parent.join(format!("{base}-{n}"));
            n += 1;
        }
        dir
    }
}
