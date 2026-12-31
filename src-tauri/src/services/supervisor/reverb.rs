//! Laravel Reverb for a site (ADR 0035): `php artisan reverb:start` in the project's folder,
//! on a loopback port Devluma assigns. The site passes only WebSocket connections under
//! `/app/` to it; Laravel itself talks to the port directly.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rusqlite::Connection;

use super::behavior::{ConfigFile, Failure, Launch, ServiceBehavior, ServiceCtx, failure};
use super::node_app::{self, SETTING_SITE};
use crate::domain::adapter::AdapterId;
use crate::error::ErrorCode;
use crate::persistence::services::{self, NewService, ServiceInstance};
use crate::persistence::{DbResult, service_settings, sites};

pub const SERVICE_TYPE: &str = "reverb";
const PORTS: std::ops::RangeInclusive<u16> = 8200..=8299;

/// Composer has installed Reverb in this project.
pub fn installed_in(project_root: &Path) -> bool {
    project_root.join("artisan").is_file()
        && project_root
            .join("vendor")
            .join("laravel")
            .join("reverb")
            .is_dir()
}

pub fn for_site(c: &Connection, site_id: &str) -> DbResult<Option<ServiceInstance>> {
    Ok(node_app::owned_by_site(c, site_id, SERVICE_TYPE)?.map(|(s, _)| s))
}

impl super::Supervisor {
    /// The port the site's Reverb has, or would be given.
    pub fn reverb_port(&self, site_id: &str) -> Result<u16, Failure> {
        let existing = self
            .db
            .read(|c| for_site(c, site_id))
            .map_err(super::db_fail)?;
        match existing
            .and_then(|s| s.port)
            .and_then(|p| u16::try_from(p).ok())
        {
            Some(p) => Ok(p),
            None => self.free_app_port(PORTS, "Reverb"),
        }
    }

    /// Creates the site's Reverb and starts it if it's new. Part of the operation `op`.
    pub fn set_reverb(
        self: &Arc<Self>,
        op: &str,
        site: &sites::Site,
        php_installation_id: &str,
        port: u16,
    ) -> Result<(), Failure> {
        let name = format!("{} Reverb", site.domain);
        let existing = self
            .db
            .read(|c| for_site(c, &site.id))
            .map_err(super::db_fail)?;
        if let Some(svc) = existing {
            self.db
                .write(|c| services::set_name(c, &svc.id, &name))
                .map_err(super::db_fail)?;
            self.emit(&svc.id);
            return Ok(());
        }
        let svc = self
            .db
            .write(|c| {
                let svc = services::create(
                    c,
                    &NewService {
                        package_installation_id: php_installation_id,
                        instance_name: &name,
                        service_type: SERVICE_TYPE,
                        lifecycle_adapter: AdapterId::Reverb.as_str(),
                        port: Some(port),
                        admin_port: None,
                        bind_address: Some("127.0.0.1"),
                        config_path: None,
                        data_path: None,
                    },
                )?;
                let site_id = BTreeMap::from([(SETTING_SITE.to_owned(), Some(site.id.clone()))]);
                service_settings::update(c, &svc.id, &site_id)?;
                Ok(svc)
            })
            .map_err(super::db_fail)?;
        self.emit(&svc.id);
        self.start_within(op, &svc.id)
    }

    /// Stops and removes the site's Reverb, if it has one. The project isn't touched.
    pub fn remove_reverb(self: &Arc<Self>, op: &str, site_id: &str) -> Result<(), Failure> {
        let found = self
            .db
            .read(|c| for_site(c, site_id))
            .map_err(super::db_fail)?;
        match found {
            Some(svc) => self.remove_owned(op, &svc),
            None => Ok(()),
        }
    }
}

pub struct Reverb;

impl ServiceBehavior for Reverb {
    fn php_ini(&self, ctx: &ServiceCtx) -> Option<PathBuf> {
        Some(ctx.install_dir.join(crate::services::php::INI_FILE))
    }

    fn image(&self, ctx: &ServiceCtx) -> PathBuf {
        ctx.install_dir.join("php.exe")
    }

    fn prepare(&self, ctx: &ServiceCtx) -> Result<(), Failure> {
        let invalid = |m: &str| Err(failure(ErrorCode::ValidationError, m));
        match &ctx.node_app {
            None => invalid("The site this Reverb belongs to no longer exists."),
            Some(a) if !installed_in(&a.project_root) => invalid(
                "Laravel Reverb isn't installed in this project. Run php artisan install:broadcasting --reverb (or composer install) in its terminal, then start it.",
            ),
            Some(_) => Ok(()),
        }
    }

    fn config_path(&self, ctx: &ServiceCtx) -> PathBuf {
        ctx.node_app
            .as_ref()
            .map_or(&ctx.service_dir, |a| &a.project_root)
            .join("config")
            .join("reverb.php")
    }

    fn validate(&self, _ctx: &ServiceCtx) -> Result<(), Failure> {
        Ok(()) // Reverb reports problems with the app's settings in its log
    }

    fn launch(&self, ctx: &ServiceCtx) -> Launch {
        let args: Vec<OsString> = vec![
            "artisan".into(),
            "reverb:start".into(),
            "--host=127.0.0.1".into(),
            format!("--port={}", ctx.port).into(),
            "--no-interaction".into(),
            "--no-ansi".into(),
        ];
        let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_default());
        let mut path = vec![ctx.install_dir.display().to_string()];
        let mut cwd = ctx.service_dir.clone();
        if let Some(a) = &ctx.node_app {
            cwd.clone_from(&a.project_root);
            path.extend(a.path.iter().cloned());
        }
        path.push(system.join("System32").display().to_string());
        Launch {
            exe: self.image(ctx),
            args,
            cwd,
            env: vec![("PATH".to_owned(), path.join(";"))],
        }
    }

    fn request_stop(&self, _ctx: &ServiceCtx, _pid: u32) -> bool {
        false // PHP on Windows gets no signals: the owned job is stopped
    }

    fn ready_timeout(&self) -> Duration {
        Duration::from_secs(30)
    }

    fn log_files(&self, _ctx: &ServiceCtx) -> Vec<(String, PathBuf)> {
        Vec::new()
    }

    fn config_files(&self, _ctx: &ServiceCtx) -> Vec<ConfigFile> {
        Vec::new() // config/reverb.php and .env are the project's
    }
}
