//! Sites for folders in `www` (ADR 0029). Devluma finds folders that aren't projects yet by
//! itself; adding them is always the user's click, because a site changes the hosts file and
//! that can ask for an administrator. One operation adds any number of folders with one
//! hosts change.

use std::path::Path;
use std::sync::Arc;

use serde::Deserialize;

use super::journal::{Journal, ProgressSink};
use super::project_wizard::{Kind, UnaddedFolder, unadded_folders};
use super::projects;
use super::sites::{SiteRequest, SiteService};
use super::supervisor::behavior::{Failure, failure};
use crate::domain::adapter::AdapterId;
use crate::domain::domain_name;
use crate::error::{ErrorCode, IpcError};
use crate::persistence::operations::{EventLevel, NewOperation};
use crate::persistence::projects::{self as project_rows, Project};
use crate::persistence::{Database, services, sites};
use crate::state::DataPaths;

pub const OPERATION_TYPE: &str = "add_folder_sites";

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddFolders {
    pub folders: Vec<String>,
    pub web_server_service_id: String,
    pub https: bool,
}

fn invalid(m: impl Into<String>) -> IpcError {
    IpcError::new(ErrorCode::ValidationError, m, false)
}

fn node_script(root: &Path) -> Option<String> {
    let mut scripts = super::supervisor::node_app::scripts(root);
    ["dev", "start"]
        .into_iter()
        .find(|s| scripts.remove(*s).is_some())
        .map(str::to_owned)
}

/// Fills in each folder's domain, and why Devluma can't make a site for it by itself.
pub(crate) fn describe(
    db: &Database,
    paths: &DataPaths,
    folders: &mut [UnaddedFolder],
) -> Result<(), IpcError> {
    let (mut taken, suffix) = db.read(|c| {
        let names: Vec<String> = sites::list(c)?
            .iter()
            .flat_map(sites::Site::names)
            .collect();
        Ok((names, super::preferences::load(c)?.domain_suffix))
    })?;
    for f in folders {
        f.domain = domain_name::suggest(&f.folder, &suffix);
        f.problem = if taken.contains(&f.domain) {
            Some(format!("{} is already used by another site.", f.domain))
        } else {
            match f.kind {
                Some(Kind::Node) if node_script(&paths.www.join(&f.folder)).is_none() => {
                    Some("Its package.json has no dev or start script to run.".to_owned())
                }
                Some(Kind::Python) => Some("Devluma doesn't run Python apps.".to_owned()),
                None => Some("Devluma doesn't recognize what's in it.".to_owned()),
                Some(_) => None,
            }
        };
        if f.problem.is_none() {
            taken.push(f.domain.clone());
        }
    }
    Ok(())
}

pub struct FolderSites {
    pub db: Arc<Database>,
    pub paths: DataPaths,
    pub sites: Arc<SiteService>,
    pub progress: Arc<dyn ProgressSink>,
}

impl FolderSites {
    /// Adds each folder as a project with a site. Runs in the background.
    pub fn start(
        self,
        req: AddFolders,
    ) -> Result<(String, tauri::async_runtime::JoinHandle<()>), IpcError> {
        let offered = unadded_folders(&self.db, &self.paths)?;
        let mut chosen: Vec<UnaddedFolder> = Vec::new();
        for name in &req.folders {
            let f = offered
                .iter()
                .find(|f| &f.folder == name)
                .ok_or_else(|| invalid(format!("{name} is no longer a new folder in www.")))?;
            if let Some(p) = &f.problem {
                return Err(invalid(format!("{name}: {p}")));
            }
            if !chosen.contains(f) {
                chosen.push(f.clone());
            }
        }
        if chosen.is_empty() {
            return Err(invalid("Choose at least one folder."));
        }
        let journal = Journal::new(&self.db, self.progress.as_ref());
        let op = journal.start(&NewOperation {
            operation_type: OPERATION_TYPE,
            target_type: Some("site"),
            target_id: None,
        })?;
        let op_id = op.id.clone();
        let handle = tauri::async_runtime::spawn_blocking(move || {
            let journal = Journal::new(&self.db, self.progress.as_ref());
            let _ = journal.running(&op_id);
            let _ = match self.run(&op_id, &req, &chosen) {
                Ok(()) => journal.succeed(&op_id).map(|_| ()),
                Err(f) => journal.fail(&op_id, f.code, &f.message).map(|_| ()),
            };
        });
        Ok((op.id, handle))
    }

    fn run(&self, op: &str, req: &AddFolders, chosen: &[UnaddedFolder]) -> Result<(), Failure> {
        let journal = Journal::new(&self.db, self.progress.as_ref());
        let total = i64::try_from(chosen.len()).unwrap_or(i64::MAX);
        let mut done: Vec<String> = Vec::new();
        let mut problems: Vec<(ErrorCode, String)> = Vec::new();
        for (i, f) in chosen.iter().enumerate() {
            let _ = journal.progress(
                op,
                &format!("Adding {}", f.folder),
                i64::try_from(i).ok(),
                Some(total),
            );
            let project = match projects::create(&self.db, &self.paths, &f.folder, &f.folder, &[]) {
                Ok(p) => p,
                Err(e) => {
                    problems.push((e.code, format!("{} wasn't added: {}", f.folder, e.message)));
                    continue;
                }
            };
            let site_id = crate::persistence::new_id();
            let result = self
                .request(req, f, &project, &site_id)
                .and_then(|r| self.sites.apply_within(op, &r));
            let exists = self.db.read(|c| sites::get(c, &site_id)).is_ok();
            if exists {
                done.push(site_id);
            } else {
                // The folder itself is never touched, so it's simply offered again.
                let _ = self.db.write(|c| project_rows::remove(c, &project.id));
            }
            match result {
                Ok(()) => {
                    let _ = journal.event(
                        op,
                        EventLevel::Info,
                        &format!("Added {}", f.domain),
                        &serde_json::json!({ "projectId": project.id }),
                    );
                }
                // The site is in place, for example without its app running yet.
                Err(e) if exists => problems.push((e.code, format!("{}: {}", f.folder, e.message))),
                Err(e) => {
                    problems.push((e.code, format!("{} wasn't added: {}", f.folder, e.message)));
                }
            }
        }
        if !done.is_empty()
            && let Err(e) = self.sites.add_hosts_entries(op, &done)
        {
            problems.push((
                e.code,
                format!(
                    "The hosts file wasn't updated: {} Edit each new site and apply it to try again.",
                    e.message
                ),
            ));
        }
        match problems.first() {
            None => Ok(()),
            Some((code, _)) => {
                let text: Vec<String> = problems.iter().map(|(_, m)| m.clone()).collect();
                Err(failure(
                    *code,
                    format!(
                        "Added {} of {} folders. {}",
                        done.len(),
                        chosen.len(),
                        text.join(" ")
                    ),
                ))
            }
        }
    }

    fn request(
        &self,
        req: &AddFolders,
        f: &UnaddedFolder,
        project: &Project,
        site_id: &str,
    ) -> Result<SiteRequest, Failure> {
        let root = Path::new(&project.root_path);
        let kind = projects::detect(root).kind;
        let use_php = match kind {
            Some("node" | "static") => false,
            _ => {
                let (php, embedded) = self
                    .db
                    .read(|c| {
                        let web = services::get(c, &req.web_server_service_id)?;
                        Ok((
                            super::runtime::effective(c, Some(&project.id), "php")?.is_some(),
                            web.lifecycle_adapter == AdapterId::Frankenphp.as_str(),
                        ))
                    })
                    .map_err(|e| {
                        let e = IpcError::from(e);
                        failure(e.code, e.message)
                    })?;
                // Without PHP the web server would hand out the source files as text.
                if !php && !embedded {
                    return Err(failure(
                        ErrorCode::ValidationError,
                        "It needs PHP. Install a PHP version on the Runtimes page first.",
                    ));
                }
                true
            }
        };
        Ok(SiteRequest {
            node_script: if kind == Some("node") {
                node_script(root)
            } else {
                None
            },
            site_id: Some(site_id.to_owned()),
            project_id: project.id.clone(),
            domain: f.domain.clone(),
            web_server_service_id: req.web_server_service_id.clone(),
            use_php,
            document_root: None,
            manage_hosts: true,
            expected_hosts_sha256: None,
            https: req.https,
            aliases: Vec::new(),
            proxy_port: None,
            reverb: false,
            octane: false,
            hosts_by_caller: true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::test_support::db;

    fn www(files: &[&str]) -> (tempfile::TempDir, DataPaths) {
        let dir = tempfile::tempdir().unwrap();
        let paths = DataPaths::under(dir.path());
        paths.create_all().unwrap();
        for f in files {
            let p = paths.www.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "{}").unwrap();
        }
        (dir, paths)
    }

    #[test]
    fn finds_only_folders_that_are_not_projects_yet() {
        let (_dir, paths) = www(&[
            "blog/index.php",
            "Docs/index.html",
            "docs!/index.html",
            "clients/shop/index.php",
            "known/index.php",
            ".cache/index.php",
            "notes/readme.txt",
            "app/package.json",
            "loose.php",
        ]);
        std::fs::create_dir_all(paths.www.join("empty").join("public")).unwrap();
        let db = db();
        for f in ["known", r"clients\shop"] {
            projects::create(&db, &paths, f, f, &[]).unwrap();
        }
        let found = unadded_folders(&db, &paths).unwrap();
        let names: Vec<_> = found.iter().map(|f| f.folder.as_str()).collect();
        assert_eq!(names, ["app", "blog", "Docs", "docs!", "notes"]);
        let of = |n: &str| found.iter().find(|f| f.folder == n).unwrap();
        assert_eq!(of("blog").domain, "blog.test");
        assert_eq!(of("blog").problem, None);
        assert!(of("app").problem.as_ref().unwrap().contains("no dev"));
        assert!(of("notes").problem.is_some());
        // Two folders can't share docs.test.
        assert_eq!(
            [of("Docs"), of("docs!")]
                .iter()
                .filter(|f| f.problem.is_some())
                .count(),
            1
        );
    }

    #[test]
    fn a_domain_in_use_is_reported() {
        let (_dir, paths) = www(&["blog/index.html", "other/index.html"]);
        let db = db();
        let p = projects::create(&db, &paths, "other", "other", &[]).unwrap();
        crate::persistence::sites::test_support::insert(&db, &p.id, "blog.test", 80);
        let found = unadded_folders(&db, &paths).unwrap();
        assert_eq!(found.len(), 1);
        assert!(found[0].problem.as_ref().unwrap().contains("already used"));
    }
}

#[cfg(test)]
mod live {
    use super::*;
    use crate::persistence::operations as ops;
    use crate::services::journal::test_support::RecordingSink;
    use crate::services::supervisor::tests::{LiveEnv, free_port};

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "uses the network and real services"]
    async fn live_folder_sites() {
        let env = LiveEnv::install(&[("nginx", "1.30.5")]).await;
        let port = free_port();
        let web = env.create("nginx", "web", port, None).await;
        env.start(&web).await;
        for f in ["one", "two", "needs-php"] {
            std::fs::create_dir_all(env.paths.www.join(f)).unwrap();
        }
        for f in ["one", "two"] {
            std::fs::write(
                env.paths.www.join(f).join("index.html"),
                format!("page {f}"),
            )
            .unwrap();
        }
        std::fs::write(env.paths.www.join("needs-php").join("index.php"), "<?php").unwrap();
        let (hosts, file) = crate::services::hosts::test_support::service(
            Arc::clone(&env.db),
            &env.paths,
            "127.0.0.1 localhost\r\n",
        );
        let (certs, _store) =
            crate::services::certificates::test_support::service(Arc::clone(&env.db), &env.paths);
        let sites = SiteService::new(
            Arc::clone(&env.db),
            env.paths.clone(),
            Arc::clone(&env.sup),
            Arc::new(hosts),
            Arc::new(certs),
            Arc::new(RecordingSink::default()),
        );
        let service = || FolderSites {
            db: Arc::clone(&env.db),
            paths: env.paths.clone(),
            sites: Arc::clone(&sites),
            progress: Arc::new(RecordingSink::default()),
        };
        let request = |folders: &[&str]| AddFolders {
            folders: folders.iter().map(|f| (*f).to_owned()).collect(),
            web_server_service_id: web.clone(),
            https: false,
        };
        assert!(service().start(request(&["missing"])).is_err());
        let (op, h) = service()
            .start(request(&["one", "two", "needs-php"]))
            .unwrap();
        h.await.unwrap();
        // The good ones are added; the bad one is explained and offered again.
        let op = env.db.read(|c| ops::get(c, &op)).unwrap();
        let message = op.safe_error_message.unwrap_or_default();
        assert!(message.contains("Added 2 of 3"), "{message}");
        assert!(message.contains("needs PHP"), "{message}");
        let left = unadded_folders(&env.db, &env.paths).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].folder, "needs-php");
        let list = sites.list().unwrap();
        assert_eq!(list.len(), 2);
        for s in &list {
            assert!(s.site.hosts_managed, "{}", s.site.domain);
            let check = sites.check_site(&s.site.id);
            assert_eq!(check.status, Some(200), "{}", check.message);
        }
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains("one.test") && text.contains("two.test"));
        assert!(!text.contains("needs-php"));
        env.stop_cleanly(&web, false).await;
    }
}
