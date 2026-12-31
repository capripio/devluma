//! Laravel Octane for a site (ADR 0036): a FrankenPHP of its own that keeps the app loaded
//! (worker mode). The site passes its requests to it, like a Node.js app's. It never shares a
//! server with other sites: FrankenPHP stops as a whole when a worker script can't boot.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rusqlite::Connection;

use super::behavior::{
    ConfigFile, FRANKENPHP, Failure, Launch, ServiceBehavior, ServiceCtx, failure, ng,
};
use super::node_app::{self, SETTING_SITE};
use crate::domain::adapter::AdapterId;
use crate::error::ErrorCode;
use crate::persistence::services::{self, NewService, ServiceInstance};
use crate::persistence::{DbResult, service_settings, sites};

pub const SERVICE_TYPE: &str = "octane";
const PORTS: std::ops::RangeInclusive<u16> = 8300..=8399;
/// Set by the site's web server on requests that came through a share.
pub const VISITOR_HEADER: &str = "X-Devluma-Visitor";
const WORKERS: u8 = 2;

fn stub(project_root: &Path) -> PathBuf {
    [
        "vendor",
        "laravel",
        "octane",
        "src",
        "Commands",
        "stubs",
        "frankenphp-worker.php",
    ]
    .iter()
    .fold(project_root.to_path_buf(), |p, part| p.join(part))
}

pub fn worker_file(project_root: &Path) -> PathBuf {
    project_root.join("public").join("frankenphp-worker.php")
}

/// Composer has installed Octane in this project.
pub fn installed_in(project_root: &Path) -> bool {
    project_root.join("artisan").is_file() && stub(project_root).is_file()
}

pub fn for_site(c: &Connection, site_id: &str) -> DbResult<Option<ServiceInstance>> {
    Ok(node_app::owned_by_site(c, site_id, SERVICE_TYPE)?.map(|(s, _)| s))
}

impl super::Supervisor {
    /// The port the site's Octane has, or would be given.
    pub fn octane_port(&self, site_id: &str) -> Result<u16, Failure> {
        let existing = self
            .db
            .read(|c| for_site(c, site_id))
            .map_err(super::db_fail)?;
        match existing
            .and_then(|s| s.port)
            .and_then(|p| u16::try_from(p).ok())
        {
            Some(p) => Ok(p),
            None => self.free_app_port(PORTS, "Laravel Octane"),
        }
    }

    /// Creates the site's Octane and starts it if it's new. Part of the operation `op`.
    pub fn set_octane(
        self: &Arc<Self>,
        op: &str,
        site: &sites::Site,
        installation_id: &str,
        port: u16,
    ) -> Result<(), Failure> {
        let name = format!("{} Octane", site.domain);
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
        let admin = self.free_app_port(port.saturating_add(1)..=*PORTS.end(), "Laravel Octane")?;
        let svc = self
            .db
            .write(|c| {
                let svc = services::create(
                    c,
                    &NewService {
                        package_installation_id: installation_id,
                        instance_name: &name,
                        service_type: SERVICE_TYPE,
                        lifecycle_adapter: AdapterId::Octane.as_str(),
                        port: Some(port),
                        admin_port: Some(admin),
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

    /// Stops and removes the site's Octane, if it has one. The project isn't touched.
    pub fn remove_octane(self: &Arc<Self>, op: &str, site_id: &str) -> Result<(), Failure> {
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

fn config_is_live(admin: u16) -> bool {
    use std::io::{Read, Write};
    let wait = Duration::from_millis(500);
    let ask = || -> std::io::Result<String> {
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], admin));
        let mut s = std::net::TcpStream::connect_timeout(&addr, wait)?;
        s.set_read_timeout(Some(wait))?;
        write!(
            s,
            "GET /config/ HTTP/1.1\r\nHost: 127.0.0.1:{admin}\r\nConnection: close\r\n\r\n"
        )?;
        let mut answer = String::new();
        s.read_to_string(&mut answer)?;
        Ok(answer)
    };
    ask().is_ok_and(|a| a.starts_with("HTTP/1.1 200") && a.contains("{\"admin\":"))
}

pub struct Octane;

/// Visitors of a share get a normal PHP request without error details; everyone else the
/// loaded app.
fn render(ctx: &ServiceCtx, project_root: &Path) -> String {
    format!(
        "# Managed by Devluma; regenerated before every start.\n\
         {{\n\
         \tadmin 127.0.0.1:{admin}\n\
         \tpersist_config off\n\
         \tauto_https off\n\
         \tskip_install_trust\n\
         \tdefault_bind 127.0.0.1\n\
         \tstorage file_system \"{data}\"\n\
         \tgrace_period 5s\n\
         }}\n\
         \n\
         http://:{port} {{\n\
         \troot * \"{public}\"\n\
         \t@devluma_visitor header {VISITOR_HEADER} *\n\
         \t@devluma_app not header {VISITOR_HEADER} *\n\
         \tmap {{header.X-Forwarded-Proto}} {{devluma_https}} {{\n\
         \t\t~https on\n\
         \t}}\n\
         \tphp_server @devluma_app {{\n\
         \t\tindex frankenphp-worker.php\n\
         \t\ttry_files {{path}} frankenphp-worker.php\n\
         \t\tenv HTTPS {{devluma_https}}\n\
         \t\tworker {{\n\
         \t\t\tfile \"{worker}\"\n\
         \t\t\tnum {WORKERS}\n\
         \t\t\tenv APP_BASE_PATH \"{root}\"\n\
         \t\t\tenv APP_PUBLIC_PATH \"{public}\"\n\
         \t\t\tenv LARAVEL_OCTANE 1\n\
         \t\t}}\n\
         \t}}\n\
         \tphp_server @devluma_visitor {{\n\
         \t\tenv HTTPS {{devluma_https}}\n\
         \t\tenv APP_DEBUG false\n\
         \t}}\n\
         }}\n",
        admin = ctx.admin_port.unwrap_or_default(),
        data = ng(&ctx.service_dir.join("data")),
        port = ctx.port,
        root = ng(project_root),
        public = ng(&project_root.join("public")),
        worker = ng(&worker_file(project_root)),
    )
}

impl ServiceBehavior for Octane {
    fn php_ini(&self, ctx: &ServiceCtx) -> Option<PathBuf> {
        FRANKENPHP.php_ini(ctx)
    }

    fn image(&self, ctx: &ServiceCtx) -> PathBuf {
        FRANKENPHP.image(ctx)
    }

    fn prepare(&self, ctx: &ServiceCtx) -> Result<(), Failure> {
        let invalid = |m: &str| Err(failure(ErrorCode::ValidationError, m));
        let Some(app) = &ctx.node_app else {
            return invalid("The site this Octane belongs to no longer exists.");
        };
        let root = &app.project_root;
        if !installed_in(root) {
            return invalid(
                "Laravel Octane isn't installed in this project. Run composer require laravel/octane (or composer install) in its terminal, then start it.",
            );
        }
        FRANKENPHP.prepare(ctx)?;
        let io = |e: std::io::Error| {
            failure(
                ErrorCode::Internal,
                format!("Could not prepare Octane's files: {e}"),
            )
        };
        // What `php artisan octane:install --server=frankenphp` does.
        let worker = worker_file(root);
        if !worker.exists() {
            std::fs::copy(stub(root), &worker).map_err(io)?;
        }
        std::fs::write(self.config_path(ctx), render(ctx, root)).map_err(io)
    }

    fn config_path(&self, ctx: &ServiceCtx) -> PathBuf {
        FRANKENPHP.config_path(ctx)
    }

    fn validate(&self, ctx: &ServiceCtx) -> Result<(), Failure> {
        FRANKENPHP.validate(ctx)
    }

    fn check_config(&self, ctx: &ServiceCtx) -> Result<Vec<String>, Failure> {
        FRANKENPHP.check_config(ctx)
    }

    fn launch(&self, ctx: &ServiceCtx) -> Launch {
        let mut launch = FRANKENPHP.launch(ctx);
        if let Some(app) = &ctx.node_app {
            launch.cwd.clone_from(&app.project_root);
        }
        launch
    }

    fn request_stop(&self, ctx: &ServiceCtx, pid: u32) -> bool {
        FRANKENPHP.request_stop(ctx, pid)
    }

    fn ready_timeout(&self) -> Duration {
        Duration::from_secs(45)
    }

    /// FrankenPHP opens its port before or after its workers, at random, and exits a few
    /// seconds later when they can't boot. The admin API gives out the configuration only
    /// once everything has started (a server without one answers `null`).
    fn is_ready(&self, ctx: &ServiceCtx) -> bool {
        ctx.admin_port.is_some_and(config_is_live)
    }

    fn log_files(&self, _ctx: &ServiceCtx) -> Vec<(String, PathBuf)> {
        Vec::new()
    }

    fn config_files(&self, ctx: &ServiceCtx) -> Vec<ConfigFile> {
        // Its custom.caddy isn't imported here.
        FRANKENPHP
            .config_files(ctx)
            .into_iter()
            .filter(|f| f.key == "php")
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_octane_and_keeps_visitors_out_of_the_loaded_app() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("my app");
        std::fs::create_dir_all(stub(&root).parent().unwrap()).unwrap();
        std::fs::write(root.join("artisan"), "").unwrap();
        assert!(!installed_in(&root));
        std::fs::write(stub(&root), "<?php").unwrap();
        assert!(installed_in(&root));

        let ctx = ServiceCtx {
            service_id: "o1".into(),
            install_dir: dir.path().join("frankenphp"),
            service_dir: dir.path().join("o1"),
            data_dir: None,
            port: 8300,
            admin_port: Some(8301),
            settings: BTreeMap::new(),
            web_tool: None,
            node_app: None,
        };
        let conf = render(&ctx, &root);
        assert!(conf.contains("\tadmin 127.0.0.1:8301\n") && conf.contains("http://:8300 {"));
        assert!(conf.contains("\tdefault_bind 127.0.0.1\n"));
        let (app, visitor) = conf.split_once("\tphp_server @devluma_visitor {").unwrap();
        assert!(
            app.contains("my app/public/frankenphp-worker.php\"\n"),
            "{conf}"
        );
        assert!(app.contains("\t@devluma_app not header X-Devluma-Visitor *\n"));
        assert!(!visitor.contains("worker") && visitor.contains("\t\tenv APP_DEBUG false\n"));
        assert!(!Octane.is_ready(&ServiceCtx {
            admin_port: None,
            ..ctx
        }));
    }
}
