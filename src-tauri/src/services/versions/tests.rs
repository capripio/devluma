use std::sync::Mutex;

use serde_json::json;
use sha2::{Digest, Sha256};

use super::*;
use crate::domain::catalog::{ValidationOptions, fixtures, parse_and_validate};
use crate::persistence::projects::ProjectFields;
use crate::persistence::services::NewService;
use crate::security::archive::test_zip;
use crate::services::download::DownloadOptions;
use crate::services::download::test_server::{Route, TestServer, serve_owned};
use crate::services::journal::NullSink;

/// The fake executables hold their own `--version` output.
struct TextProbe;
impl ExecutableProbe for TextProbe {
    fn run(&self, exe: &Path, _: &[&str]) -> Result<String, String> {
        std::fs::read_to_string(exe).map_err(|e| e.to_string())
    }
}

/// Records what would happen to services and sites; `fail_on` makes one call fail once.
#[derive(Default)]
struct FakeMover {
    calls: Mutex<Vec<String>>,
    fail_on: Mutex<Option<String>>,
}
impl FakeMover {
    fn call(&self, c: String) -> Result<(), Failure> {
        self.calls.lock().unwrap().push(c.clone());
        let mut f = self.fail_on.lock().unwrap();
        if f.as_ref() == Some(&c) {
            *f = None;
            return Err(failure(ErrorCode::ConfigInvalid, "it was rejected."));
        }
        Ok(())
    }
}
impl Mover for FakeMover {
    fn stop(&self, _: &str, id: &str) -> Result<(), Failure> {
        self.call(format!("stop {id}"))
    }
    fn start(&self, _: &str, id: &str) -> Result<(), Failure> {
        self.call(format!("start {id}"))
    }
    fn validate(&self, id: &str) -> Result<(), Failure> {
        self.call(format!("validate {id}"))
    }
    fn reapply_site(&self, _: &str, id: &str) -> Result<(), Failure> {
        self.call(format!("site {id}"))
    }
}

struct Harness {
    _dir: tempfile::TempDir,
    _server: TestServer,
    ctx: InstallContext,
    mover: Arc<FakeMover>,
    service: Arc<VersionService>,
}

fn zip(version: &str) -> Vec<u8> {
    test_zip::build(&[(
        "t/bin/tool.exe",
        format!("fixture-tool {version}").as_bytes(),
    )])
}

/// Package `tool` with versions 3.0.0, 2.0.0 and 1.0.0 (replaced by 2.0.0).
fn harness(category: &str) -> Harness {
    harness_with(
        category,
        &[("3.0.0", None), ("2.0.0", None), ("1.0.0", Some("2.0.0"))],
    )
}

/// Package `tool` with these versions and what replaces them.
fn harness_with(category: &str, versions: &[(&str, Option<&str>)]) -> Harness {
    let server = serve_owned(
        versions
            .iter()
            .map(|(v, _)| (format!("/{v}.zip"), Route::Bytes(zip(v))))
            .collect(),
    );
    let manifests = versions
        .iter()
        .map(|(v, replaced_by)| {
            let bytes = zip(v);
            let mut m = fixtures::version(v);
            m["source"] = json!({ "url": format!("{}/{v}.zip", server.base), "archive": "zip",
                "sizeBytes": bytes.len(), "stripComponents": 1 });
            m["integrity"]["sha256"] = json!(hex::encode(Sha256::digest(&bytes)));
            if let Some(by) = replaced_by {
                m["supersededBy"] = json!(by);
            }
            m
        })
        .collect();
    let mut p = fixtures::package("tool", manifests);
    p["category"] = json!(category);
    p["allowedHosts"] = json!(["127.0.0.1"]);
    let catalog = parse_and_validate(
        &fixtures::document(vec![p]),
        ValidationOptions {
            allow_loopback_http: true,
        },
    )
    .unwrap();
    assert!(catalog.issues.is_empty(), "{:?}", catalog.issues);
    let dir = tempfile::tempdir().unwrap();
    let paths = DataPaths::under(dir.path());
    paths.create_all().unwrap();
    let installs = Arc::new(InstallManager::default());
    let mover = Arc::new(FakeMover::default());
    Harness {
        ctx: InstallContext {
            db: Arc::new(crate::persistence::test_support::db()),
            catalog: Arc::new(catalog),
            paths,
            probe: Arc::new(TextProbe),
            sink: Arc::new(NullSink),
            download: DownloadOptions {
                allow_loopback_http: true,
                ..Default::default()
            },
        },
        service: VersionService::new(installs, mover.clone()),
        mover,
        _dir: dir,
        _server: server,
    }
}

impl Harness {
    /// An installed version, as the install pipeline leaves it (also a replaced one, which
    /// can't be newly installed).
    fn installed(&self, version: &str) -> String {
        let (pkg, v) = self
            .ctx
            .catalog
            .find_version("tool", version, Architecture::X64)
            .unwrap();
        let folder =
            super::super::install::install_dir(&self.ctx.paths, "tool", version, Architecture::X64);
        std::fs::create_dir_all(folder.join("bin")).unwrap();
        std::fs::write(
            folder.join("bin").join("tool.exe"),
            format!("fixture-tool {version}"),
        )
        .unwrap();
        self.ctx
            .db
            .write(|c| {
                super::super::install::persist_catalog_rows(c, "test", pkg, v)?;
                let key = version_row_id("tool", version, Architecture::X64);
                let i = installations::begin(c, &key, &folder.to_string_lossy())?;
                installations::mark_installed(c, &i.id, "ok")?;
                Ok(i.id)
            })
            .unwrap()
    }

    fn project(&self, name: &str) -> String {
        self.ctx
            .db
            .write(|c| {
                projects::create(
                    c,
                    &ProjectFields {
                        name: name.into(),
                        root_path: format!("C:\\www\\{name}"),
                        ..Default::default()
                    },
                )
            })
            .unwrap()
            .id
    }

    fn create_service(&self, installation: &str, name: &str, kind: &str) -> String {
        self.ctx
            .db
            .write(|c| {
                services::create(
                    c,
                    &NewService {
                        package_installation_id: installation,
                        instance_name: name,
                        service_type: kind,
                        lifecycle_adapter: "fixture",
                        port: Some(80),
                        ..Default::default()
                    },
                )
            })
            .unwrap()
            .id
    }

    fn site(&self, project: &str, web: &str, php: Option<&str>) -> String {
        self.ctx
            .db
            .write(|c| {
                sites::upsert(
                    c,
                    &sites::Site {
                        aliases: Vec::new(),
                        proxy_port: None,
                        id: crate::persistence::new_id(),
                        project_id: project.into(),
                        domain: "shop.test".into(),
                        document_root: String::new(),
                        web_server_service_id: web.into(),
                        php_installation_id: php.map(str::to_owned),
                        http_port: 80,
                        https_port: None,
                        ssl_enabled: false,
                        config_path: String::new(),
                        config_hash: None,
                        status: "active".into(),
                        hosts_managed: false,
                        created_at: String::new(),
                        updated_at: String::new(),
                    },
                )
            })
            .unwrap()
            .id
    }

    async fn change(&self, from: &str, to: &str, remove_old: bool) -> ops::Operation {
        let (started, handle) = self
            .service
            .start(
                self.ctx.clone(),
                ChangeRequest {
                    installation_id: from.into(),
                    version: to.into(),
                    architecture: Architecture::X64,
                    remove_old,
                },
            )
            .unwrap();
        handle.await.unwrap();
        self.ctx
            .db
            .read(|c| ops::get(c, &started.operation_id))
            .unwrap()
    }

    fn get(&self, id: &str) -> Installation {
        self.ctx.db.read(|c| installations::get(c, id)).unwrap()
    }

    fn by_version(&self, v: &str) -> Option<Installation> {
        self.ctx
            .db
            .read(installations::list)
            .unwrap()
            .into_iter()
            .find(|i| version_of(i) == v && i.status == InstallStatus::Installed)
    }

    fn pin(&self, project: &str) -> Option<String> {
        self.ctx
            .db
            .read(|c| projects::list_pins(c, project))
            .unwrap()
            .into_iter()
            .next()
            .map(|p| p.package_installation_id)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_upgrade_installs_the_target_moves_everything_and_removes_the_old_version() {
    let h = harness("web_server");
    let old = h.installed("1.0.0");
    let project = h.project("Shop");
    h.ctx
        .db
        .write(|c| {
            installations::set_global_default(c, &old)?;
            projects::pin_runtime(c, &project, &old)
        })
        .unwrap();
    let web = h.create_service(&old, "web", "web_server");
    let site = h.site(&project, &web, None);

    let plan = preview(&h.ctx.db, &h.ctx.catalog, &old).unwrap();
    assert_eq!(plan.movable_services, ["web"]);
    assert!(!plan.single_version && plan.database_services.is_empty());
    let offered: Vec<_> = plan
        .options
        .iter()
        .map(|o| (o.version.as_str(), o.newer, o.installed, o.recommended))
        .collect();
    assert_eq!(
        offered,
        [("3.0.0", true, false, false), ("2.0.0", true, false, true)],
        "the replacement is suggested"
    );

    let op = h.change(&old, "2.0.0", true).await;
    assert_eq!(op.status, OperationStatus::Succeeded, "{op:?}");
    let new = h.by_version("2.0.0").unwrap();
    assert!(new.is_global_default);
    assert_eq!(h.pin(&project), Some(new.id.clone()));
    let svc = h.ctx.db.read(|c| services::get(c, &web)).unwrap();
    assert_eq!(svc.package_installation_id, new.id);
    assert_eq!(
        *h.mover.calls.lock().unwrap(),
        [format!("validate {web}"), format!("site {site}")],
        "a stopped service isn't started"
    );
    let gone = h.get(&old);
    assert_eq!(gone.status, InstallStatus::Removed);
    assert!(!Path::new(&gone.install_path).exists());

    // And back down, keeping the newer version this time; the replaced one isn't offered.
    let plan = preview(&h.ctx.db, &h.ctx.catalog, &new.id).unwrap();
    assert!(plan.options.iter().all(|o| o.version != "1.0.0"));
    h.installed("3.0.0");
    let three = h.by_version("3.0.0").unwrap();
    let plan = preview(&h.ctx.db, &h.ctx.catalog, &three.id).unwrap();
    let down = plan.options.iter().find(|o| o.version == "2.0.0").unwrap();
    assert!(!down.newer && down.installed);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failing_site_puts_everything_back() {
    let h = harness("web_server");
    let old = h.installed("2.0.0");
    let new = h.installed("3.0.0");
    let project = h.project("Shop");
    h.ctx
        .db
        .write(|c| {
            installations::set_global_default(c, &old)?;
            projects::pin_runtime(c, &project, &old)
        })
        .unwrap();
    let web = h.create_service(&old, "web", "web_server");
    h.ctx
        .db
        .write(|c| {
            services::transition(c, &web, services::ServiceState::Starting)?;
            services::transition(c, &web, services::ServiceState::Running)
        })
        .unwrap();
    let site = h.site(&project, &web, None);
    *h.mover.fail_on.lock().unwrap() = Some(format!("site {site}"));

    let op = h.change(&old, "3.0.0", true).await;
    assert_eq!(op.status, OperationStatus::Failed);
    let msg = op.safe_error_message.unwrap();
    assert!(
        msg.contains("shop.test") && msg.contains("still uses 2.0.0"),
        "{msg}"
    );
    assert!(h.get(&old).is_global_default && !h.get(&new).is_global_default);
    assert_eq!(h.get(&old).status, InstallStatus::Installed);
    assert!(Path::new(&h.get(&old).install_path).is_dir());
    assert_eq!(h.pin(&project), Some(old.clone()));
    let svc = h.ctx.db.read(|c| services::get(c, &web)).unwrap();
    assert_eq!(svc.package_installation_id, old);
    let calls = h.mover.calls.lock().unwrap();
    assert_eq!(
        calls.last(),
        Some(&format!("start {web}")),
        "the server that was running runs again: {calls:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_change_puts_the_replaced_php_ini_back() {
    let mut h = harness("web_server");
    let mut catalog = (*h.ctx.catalog).clone();
    catalog.packages[0].adapter = AdapterId::Php;
    h.ctx.catalog = Arc::new(catalog);
    let old = h.installed("2.0.0");
    let new = h.installed("3.0.0");
    let folder = |id: &str| {
        let i = h.ctx.db.read(|c| installations::get(c, id)).unwrap();
        PathBuf::from(i.install_path)
    };
    let (old_dir, new_dir) = (folder(&old), folder(&new));
    for d in [&old_dir, &new_dir] {
        std::fs::write(d.join("php.exe"), "[PHP Modules]\nCore\n").unwrap();
    }
    std::fs::write(old_dir.join("php.ini"), "memory_limit = 1G\n").unwrap();
    std::fs::write(new_dir.join("php.ini-development"), "x = 1\n").unwrap();
    let default = php::render_ini("x = 1\n", &new_dir);
    std::fs::write(new_dir.join("php.ini"), &default).unwrap();
    let web = h.create_service(&old, "web", "web_server");
    *h.mover.fail_on.lock().unwrap() = Some(format!("validate {web}"));

    let ctx = &h.ctx;
    let get = |id: &str| ctx.db.read(|c| installations::get(c, id)).unwrap();
    let mut undo = Undo::default();
    let moved = h
        .service
        .move_everything(ctx, "op", &get(&old), &get(&new), false, &mut undo);
    assert!(moved.is_err());
    let ini = || std::fs::read_to_string(new_dir.join("php.ini")).unwrap();
    assert_eq!(ini(), "memory_limit = 1G\n", "the user's settings moved");

    let problems = h.service.put_back(ctx, "op", &get(&old), &undo);
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(ini(), default);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_install_changes_nothing() {
    let mut h = harness("runtime");
    let old = h.installed("2.0.0");
    h.ctx
        .db
        .write(|c| installations::set_global_default(c, &old))
        .unwrap();
    // The new version's program reports something else than the catalog says.
    struct Wrong;
    impl ExecutableProbe for Wrong {
        fn run(&self, _: &Path, _: &[&str]) -> Result<String, String> {
            Ok("fixture-tool 9.9.9".into())
        }
    }
    h.ctx.probe = Arc::new(Wrong);
    let op = h.change(&old, "3.0.0", true).await;
    assert_eq!(op.status, OperationStatus::Failed);
    assert!(
        op.safe_error_message
            .unwrap()
            .contains("nothing was changed")
    );
    assert!(h.get(&old).is_global_default);
    assert!(h.by_version("3.0.0").is_none());
    // The next change isn't blocked by the failed one.
    h.ctx.probe = Arc::new(TextProbe);
    let op = h.change(&old, "3.0.0", false).await;
    assert_eq!(op.status, OperationStatus::Succeeded, "{op:?}");
    assert_eq!(h.get(&old).status, InstallStatus::Installed, "kept");
}

#[tokio::test(flavor = "multi_thread")]
async fn databases_never_switch_to_another_version_line() {
    let h = harness("database");
    let old = h.installed("2.0.0");
    h.create_service(&old, "maria", "database");
    let plan = preview(&h.ctx.db, &h.ctx.catalog, &old).unwrap();
    assert_eq!(plan.database_services, ["maria"]);
    let err = h
        .service
        .start(
            h.ctx.clone(),
            ChangeRequest {
                installation_id: old,
                version: "3.0.0".into(),
                architecture: Architecture::X64,
                remove_old: true,
            },
        )
        .err()
        .unwrap();
    assert!(err.message.contains("maria"), "{}", err.message);
}

/// Tools have one version: a second install is refused, a change replaces it either way.
#[tokio::test(flavor = "multi_thread")]
async fn a_tool_keeps_one_version() {
    let h = harness("tool");
    let old = h.installed("2.0.0");
    let project = h.project("Shop");
    h.ctx
        .db
        .write(|c| projects::pin_runtime(c, &project, &old))
        .unwrap();
    let err = Arc::new(InstallManager::default())
        .start(
            h.ctx.clone(),
            InstallRequest {
                package_id: "tool".into(),
                version: "3.0.0".into(),
                architecture: Architecture::X64,
            },
        )
        .err()
        .unwrap();
    assert!(err.message.contains("only one version"), "{}", err.message);

    // `remove_old: false` doesn't keep two versions of a tool.
    let op = h.change(&old, "3.0.0", false).await;
    assert_eq!(op.status, OperationStatus::Succeeded, "{op:?}");
    let new = h.by_version("3.0.0").unwrap();
    assert!(new.is_global_default, "it becomes the version in use");
    assert_eq!(h.pin(&project), Some(new.id.clone()));
    assert_eq!(h.get(&old).status, InstallStatus::Removed);

    let op = h.change(&new.id, "2.0.0", false).await;
    assert_eq!(op.status, OperationStatus::Succeeded, "{op:?}");
    assert!(h.by_version("2.0.0").unwrap().is_global_default);
    assert!(h.by_version("3.0.0").is_none());
}

#[test]
fn php_ini_moves_to_the_new_folder_only_if_php_accepts_it() {
    struct Php(&'static str);
    impl ExecutableProbe for Php {
        fn run(&self, _: &Path, _: &[&str]) -> Result<String, String> {
            Ok(self.0.into())
        }
    }
    let ok = Php("[PHP Modules]\nCore\n");
    let bad = Php(
        "PHP:  syntax error, unexpected '=' in C:\\x\\php.ini on line 4\n[PHP Modules]\nCore\n",
    );
    let dir = tempfile::tempdir().unwrap();
    let (old, new) = (dir.path().join("8.4.1-x64"), dir.path().join("8.4.2-x64"));
    std::fs::create_dir_all(&old).unwrap();
    std::fs::create_dir_all(&new).unwrap();
    assert_eq!(
        carry_ini(&ok, &old, &new, &[]),
        Ok(None),
        "no php.ini to carry"
    );
    std::fs::write(
        old.join("php.ini"),
        format!(
            "extension_dir = \"{}\"\nmemory_limit = 1G\n",
            old.join("ext").display()
        ),
    )
    .unwrap();
    assert!(carry_ini(&bad, &old, &new, &[]).is_err());
    assert_eq!(std::fs::read_dir(&new).unwrap().count(), 0, "nothing left");

    let written = carry_ini(&ok, &old, &new, &[]).unwrap().unwrap();
    let text = std::fs::read_to_string(&written).unwrap();
    assert!(text.contains(&new.join("ext").display().to_string()));
    assert!(text.contains("memory_limit = 1G") && !text.contains("8.4.1"));

    // The php.ini the install created gives way to the user's settings, if PHP accepts them.
    std::fs::write(new.join("php.ini-development"), "memory_limit = 128M\n").unwrap();
    let default = php::render_ini("memory_limit = 128M\n", &new);
    std::fs::write(&written, &default).unwrap();
    assert!(carry_ini(&bad, &old, &new, &[]).is_err());
    assert_eq!(std::fs::read_to_string(&written).unwrap(), default);
    assert_eq!(carry_ini(&ok, &old, &new, &[]), Ok(Some(written.clone())));
    assert_eq!(std::fs::read_to_string(&written).unwrap(), text);

    // An unchanged one isn't copied over the new version's own.
    std::fs::write(&written, &default).unwrap();
    std::fs::write(old.join("php.ini-development"), "old = 1\n").unwrap();
    std::fs::write(old.join("php.ini"), php::render_ini("old = 1\n", &old)).unwrap();
    assert_eq!(carry_ini(&ok, &old, &new, &[]), Ok(None));
    assert_eq!(std::fs::read_to_string(&written).unwrap(), default);
    std::fs::write(old.join("php.ini"), "memory_limit = 1G\n").unwrap();

    // A php.ini the user changed is never replaced.
    std::fs::write(&written, "mine").unwrap();
    assert_eq!(carry_ini(&ok, &old, &new, &[]), Ok(None));
    assert_eq!(std::fs::read_to_string(&written).unwrap(), "mine");
}

/// A patch update keeps the data folder, so the service moves; "install all" does every
/// update it can, says why it leaves one out, and stops at a failure.
#[tokio::test(flavor = "multi_thread")]
async fn all_updates_are_installed_one_after_another() {
    use super::super::{tasks::Tasks, update_all};
    let versions = [
        ("3.0.0", None),
        ("2.2.0", None),
        ("2.1.0", Some("2.2.0")),
        ("2.0.0", Some("2.2.0")),
        ("1.0.0", Some("3.0.0")),
    ];
    let h = harness_with("database", &versions);
    let (a, b, blocked) = (
        h.installed("2.0.0"),
        h.installed("2.1.0"),
        h.installed("1.0.0"),
    );
    let maria = h.create_service(&a, "maria", "database");
    h.create_service(&blocked, "legacy", "database");
    let list = update_all::available(&h.ctx.db, &h.ctx.catalog).unwrap();
    assert_eq!(
        list.iter()
            .map(|u| (u.from.as_str(), u.to.as_str(), u.blocked.is_some()))
            .collect::<Vec<_>>(),
        [
            ("1.0.0", "3.0.0", true),
            ("2.0.0", "2.2.0", false),
            ("2.1.0", "2.2.0", false)
        ]
    );
    let run = || async {
        let tasks = Arc::new(Tasks::default());
        let (op, handle) = update_all::start(Arc::clone(&h.service), tasks, h.ctx.clone()).unwrap();
        handle.await.unwrap();
        h.ctx.db.read(|c| ops::get(c, &op)).unwrap()
    };

    *h.mover.fail_on.lock().unwrap() = Some(format!("validate {maria}"));
    let op = run().await;
    assert_eq!(op.status, OperationStatus::Failed);
    let why = op.safe_error_message.unwrap();
    assert!(why.starts_with("Installed 0 of 2"), "{why}");
    assert_eq!(h.get(&b).status, InstallStatus::Installed, "not started");

    let op = run().await;
    assert_eq!(op.status, OperationStatus::Succeeded, "{op:?}");
    let new = h.by_version("2.2.0").unwrap().id;
    let s = h.ctx.db.read(|c| services::get(c, &maria)).unwrap();
    assert_eq!(s.package_installation_id, new);
    assert!(h.by_version("2.0.0").is_none() && h.by_version("2.1.0").is_none());
    assert_eq!(h.get(&blocked).status, InstallStatus::Installed);
}
