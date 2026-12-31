use std::path::PathBuf;

use serde_json::json;
use sha2::{Digest, Sha256};

use super::*;
use crate::domain::catalog::{Catalog, ValidationOptions, fixtures, parse_and_validate};
use crate::domain::service::ServiceState;
use crate::persistence::services::NewService;
use crate::security::archive::test_zip;
use crate::services::config::ConfigService;
use crate::services::databases::DatabaseService;
use crate::services::download::DownloadOptions;
use crate::services::download::test_server::{Route, TestServer, serve};
use crate::services::install::{ExecutableProbe, InstallContext, InstallManager, ProcessProbe};
use crate::services::journal::ProgressSink;
use crate::services::journal::test_support::RecordingSink;
use crate::services::sites::SiteService;
use crate::services::supervisor::tests::RecordingStates;
use crate::services::supervisor::{StopAllOnDrop, Supervisor};
use crate::services::tasks::Tasks;

/// The fake executables hold their own `--version` output.
struct TextProbe;
impl ExecutableProbe for TextProbe {
    fn run(&self, exe: &Path, _: &[&str]) -> Result<String, String> {
        std::fs::read_to_string(exe).map_err(|e| e.to_string())
    }
}

struct Env {
    w: Wizard,
    db: Arc<Database>,
    paths: DataPaths,
    sink: Arc<RecordingSink>,
    hosts_file: PathBuf,
    _stop: StopAllOnDrop,
    _store: crate::services::certificates::test_support::TestStore,
    _dir: tempfile::TempDir,
}

fn env_with(catalog: Catalog, probe: Arc<dyn ExecutableProbe>) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let paths = DataPaths::under(dir.path());
    paths.create_all().unwrap();
    let db = Arc::new(crate::persistence::test_support::db());
    let recorder = Arc::new(RecordingSink::default());
    let sink: Arc<dyn ProgressSink> = recorder.clone();
    let catalog = Arc::new(catalog);
    let sup = Supervisor::new(
        Arc::clone(&db),
        Arc::clone(&catalog),
        paths.clone(),
        Arc::clone(&sink),
        Arc::new(RecordingStates::default()),
    );
    let (hosts, hosts_file) = crate::services::hosts::test_support::service(
        Arc::clone(&db),
        &paths,
        "127.0.0.1 localhost\r\n",
    );
    let (certs, store) =
        crate::services::certificates::test_support::service(Arc::clone(&db), &paths);
    let certs = Arc::new(certs);
    let sites = SiteService::new(
        Arc::clone(&db),
        paths.clone(),
        Arc::clone(&sup),
        Arc::new(hosts),
        Arc::clone(&certs),
        Arc::clone(&sink),
    );
    let installs = Arc::new(InstallManager::default());
    let apps = AppsService::new(
        Arc::clone(&db),
        Arc::clone(&catalog),
        paths.clone(),
        Arc::clone(&probe),
        Arc::clone(&sink),
        ConfigService::new(
            Arc::clone(&db),
            Arc::clone(&sup),
            Arc::clone(&probe),
            Arc::clone(&sink),
        ),
        DatabaseService::new(
            Arc::clone(&db),
            paths.clone(),
            Arc::clone(&sup),
            Arc::clone(&sink),
        ),
        sites,
        Arc::clone(&installs),
        Arc::new(Tasks::default()),
    );
    let deps = SetupDeps {
        db: Arc::clone(&db),
        catalog: Arc::clone(&catalog),
        install_ctx: InstallContext {
            db: Arc::clone(&db),
            catalog,
            paths: paths.clone(),
            probe: Arc::clone(&probe),
            sink: Arc::clone(&sink),
            download: DownloadOptions {
                allow_loopback_http: true,
                ..DownloadOptions::default()
            },
        },
        installs,
        supervisor: Arc::clone(&sup),
        probe,
        sink,
    };
    Env {
        w: Wizard {
            deps,
            apps,
            certificates: certs,
        },
        _store: store,
        db,
        paths,
        sink: recorder,
        hosts_file,
        _stop: StopAllOnDrop(sup),
        _dir: dir,
    }
}

/// The real catalog; nothing is downloaded by a preview.
fn env() -> Env {
    env_with(crate::services::catalog::load(), Arc::new(TextProbe))
}

fn request(kind: Kind, name: &str) -> WizardRequest {
    WizardRequest {
        name: name.into(),
        kind,
        folder: None,
        runtime_version: None,
        web_server: None,
        database: None,
        mail: None,
        domain: None,
        https: None,
        trust_certificate: false,
        database_manager: false,
        web_root: None,
        starter_page: None,
        app_version: None,
        laravel: LaravelOptions::default(),
        node_package_managers: Vec::new(),
    }
}

/// Over HTTP, for the live checks that fetch pages with `live_get`.
fn plain(kind: Kind, name: &str) -> WizardRequest {
    WizardRequest {
        https: Some(false),
        ..request(kind, name)
    }
}

impl Env {
    fn service(&self, inst: &str, adapter: &str, kind: &str, name: &str, live: bool) -> String {
        let port = setup::free_port(&self.db, 42_000).unwrap();
        self.db
            .write(|c| {
                let s = services::create(
                    c,
                    &NewService {
                        package_installation_id: inst,
                        instance_name: name,
                        service_type: kind,
                        lifecycle_adapter: adapter,
                        port: Some(port),
                        admin_port: None,
                        bind_address: Some("127.0.0.1"),
                        config_path: None,
                        data_path: None,
                    },
                )?;
                if live {
                    services::set_observed_state(c, &s.id, ServiceState::Running)?;
                }
                Ok(s.id)
            })
            .unwrap()
    }

    fn finished(&self, op: &str) -> ops::Operation {
        for _ in 0..300 {
            let o = self.db.read(|c| ops::get(c, op)).unwrap();
            // `finish` runs right after the final status is written.
            if o.status.is_terminal() {
                return o;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("the setup didn't finish");
    }

    fn projects(&self) -> Vec<crate::persistence::projects::Project> {
        self.db.read(crate::persistence::projects::list).unwrap()
    }
}

fn labels(p: &WizardPlan) -> Vec<&str> {
    p.steps.iter().map(|s| s.label.as_str()).collect()
}

// The shared fixtures use version ids like "php-8.4.29"; the version is read back from real
// ones ("php@8.4.29@x64").
fn installed_as_real(e: &Env, package: &str, version: &str, default: bool) -> Installation {
    use crate::persistence::packages;
    e.db.write(|c| {
        if packages::get(c, package).is_err() {
            packages::fixtures::seed(c, package, &[])?;
        }
        let id = format!("{package}@{version}@x64");
        packages::insert_version(c, &packages::fixtures::version(&id, package, version))?;
        let i = installations::begin(c, &id, &format!(r"C:\x\{package}\{version}"))?;
        let i = installations::mark_installed(c, &i.id, "sha256-ok")?;
        if default {
            installations::set_global_default(c, &i.id)?;
        }
        Ok(i)
    })
    .unwrap()
}

#[test]
fn an_empty_machine_gets_everything_a_laravel_project_needs() {
    let e = env();
    let p = e.w.preview(&request(Kind::Laravel, "My Shop"));
    assert_eq!(p.folder, "my-shop");
    assert_eq!(p.domain.as_deref(), Some("my-shop.test"));
    assert_eq!(p.folder_state, FolderState::New);
    let l = labels(&p);
    let at = |start: &str| {
        l.iter()
            .position(|s| s.starts_with(start))
            .unwrap_or_else(|| panic!("no step {start}: {l:?}"))
    };
    // In the order they depend on each other.
    assert!(at("Download PHP") < at("Download Composer"));
    assert!(at("Download Composer") < at("Download Laravel CLI"));
    assert!(at("Download Nginx") < at("Set up Nginx on port"));
    assert!(at("Turn on the PHP extensions") < at("Create the Laravel project at my-shop.test"));
    at("Download Node.js");
    // SQLite by default: no database server unless asked for.
    assert_eq!(p.database.as_ref().unwrap().value, "none");
    assert!(!l.iter().any(|s| s.contains("MariaDB")), "{l:?}");
    assert!(p.download_bytes > 50 * 1_048_576, "{}", p.download_bytes);
    // Nothing happened.
    assert!(e.projects().is_empty());
    assert!(!e.paths.www.join("my-shop").exists());
}

#[test]
fn what_is_there_already_is_reused() {
    let e = env();
    installed_as_real(&e, "php", "8.4.29", true);
    installed_as_real(&e, "composer", "2.11.2", true);
    let nginx = installed_as_real(&e, "nginx", "1.30.5", false);
    let caddy = installed_as_real(&e, "caddy", "2.11.9", false);
    let maria = installed_as_real(&e, "mariadb", "11.8.9", false);
    let stopped = e.service(&nginx.id, "nginx", "web_server", "web", false);
    let running = e.service(&caddy.id, "caddy", "web_server", "caddy", true);
    let db = e.service(&maria.id, "mariadb", "database", "db", false);

    let p = e.w.preview(&request(Kind::Php, "Shop"));
    assert_eq!(p.download_bytes, 0, "{:?}", labels(&p));
    assert_eq!(p.runtime.as_ref().unwrap().value, "8.4.29");
    // The running web server is preferred over the stopped one.
    let web = p.web_server.as_ref().unwrap();
    assert_eq!(web.value, format!("service:{running}"));
    assert!(p.url.as_deref().unwrap().contains("://shop.test"));
    assert_eq!(p.database.as_ref().unwrap().value, format!("service:{db}"));
    assert_eq!(
        p.database_info.as_ref().unwrap().name.as_deref(),
        Some("shop")
    );
    assert!(labels(&p).contains(&"Create the database shop"));
    assert!(labels(&p).contains(&"Start everything"));

    // The user's choices win, and "none" leaves the database out.
    let mut req = request(Kind::Php, "Shop");
    req.web_server = Some(format!("service:{stopped}"));
    req.database = Some("none".into());
    req.runtime_version = Some("8.3.38".into());
    let p = e.w.preview(&req);
    assert_eq!(p.web_server.unwrap().value, format!("service:{stopped}"));
    assert!(p.database_info.is_none());
    assert_eq!(p.steps[0].label, "Download PHP 8.3.38");
    // Something that isn't there is refused, not replaced by something else.
    req.web_server = Some("service:gone".into());
    let p = e.w.preview(&req);
    assert_eq!(p.problem.unwrap().field, "web_server");
}

#[test]
fn a_default_php_that_is_too_old_is_not_used() {
    let e = env();
    installed_as_real(&e, "php", "7.4.33", true);
    let p = e.w.preview(&request(Kind::Symfony, "Api"));
    let php = p.runtime.unwrap();
    assert!(apps::php_minor(&php.value) >= (8, 2), "{}", php.value);
    assert!(!php.options.iter().any(|o| o.value.starts_with("7.")));
    // Plain PHP keeps it.
    let p = e.w.preview(&request(Kind::Php, "Old"));
    assert_eq!(p.runtime.unwrap().value, "7.4.33");
}

#[test]
fn folders_are_checked_before_anything_is_downloaded() {
    let e = env();
    let code = e.paths.www.join("shop");
    std::fs::create_dir_all(code.join("public")).unwrap();
    std::fs::write(code.join("artisan"), "").unwrap();
    std::fs::write(code.join(r"public\index.php"), "").unwrap();
    std::fs::create_dir_all(e.paths.www.join("empty")).unwrap();
    std::fs::create_dir_all(e.paths.www.join("notes")).unwrap();
    std::fs::write(e.paths.www.join(r"notes\a.txt"), "").unwrap();

    // An app never goes into a folder with files.
    let p = e.w.preview(&request(Kind::Wordpress, "Shop"));
    let problem = p.problem.unwrap();
    assert_eq!(problem.field, "folder");
    assert!(problem.message.contains("already has files"), "{problem:?}");
    assert!(e.w.start(&request(Kind::Wordpress, "Shop")).is_err());

    // Existing code is taken as it is: no start page, its framework's extensions.
    let p = e.w.preview(&request(Kind::Php, "Shop"));
    assert_eq!(p.folder_state, FolderState::HasFiles);
    assert_eq!(p.detected.as_deref(), Some("Laravel"));
    assert_eq!(p.starter_page, None);
    assert!(labels(&p).contains(&"Add shop as a project"));
    assert!(p.steps.iter().any(|s| {
        s.detail
            .as_deref()
            .unwrap_or_default()
            .contains("pdo_sqlite")
    }));

    // Offered as code to add: with files, not a project yet, kind where it's clear.
    let folders = unadded_folders(&e.db, &e.paths).unwrap();
    let got: Vec<_> = folders
        .iter()
        .map(|f| (f.folder.as_str(), f.kind))
        .collect();
    assert_eq!(got, [("notes", None), ("shop", Some(Kind::Php))]);

    projects::create(&e.db, &e.paths, "Shop", "shop", &[]).unwrap();
    assert_eq!(unadded_folders(&e.db, &e.paths).unwrap().len(), 1);
    let p = e.w.preview(&request(Kind::Php, "Shop"));
    assert!(
        p.problem
            .unwrap()
            .message
            .contains("already the folder of Shop")
    );
    // Before a name is typed there's nothing to complain about.
    assert_eq!(e.w.preview(&request(Kind::Php, "")).problem, None);
    assert!(e.w.start(&request(Kind::Php, "")).is_err());
}

#[test]
fn node_and_python_projects_get_no_website() {
    let e = env();
    for kind in [Kind::Node, Kind::Python] {
        let p = e.w.preview(&request(kind, "Api"));
        assert!(p.domain.is_none() && p.web_server.is_none() && p.url.is_none());
        assert_eq!(p.database.unwrap().value, "none");
        assert_eq!(p.starter_page, None);
    }
    let p = e.w.preview(&request(Kind::Static, "Page"));
    assert!(p.runtime.is_none() && p.database.is_none() && p.mail.is_none());
    assert_eq!(p.domain.as_deref(), Some("page.test"));
}

#[test]
fn https_is_set_up_and_trusted_only_when_chosen() {
    let e = env();
    let nginx = installed_as_real(&e, "nginx", "1.30.5", false);
    e.service(&nginx.id, "nginx", "web_server", "web", true);
    let trust = "Trust Devluma's certificates on this computer";
    let mut req = request(Kind::Static, "Shop");
    // Trust without HTTPS does nothing.
    (req.https, req.trust_certificate) = (Some(false), true);
    let p = e.w.preview(&req);
    assert!(p.url.as_deref().unwrap().starts_with("http://") && !labels(&p).contains(&trust));
    // HTTPS is on by default, but on its own never trusts.
    (req.https, req.trust_certificate) = (None, false);
    let p = e.w.preview(&req);
    assert_eq!((p.https, p.https_note.as_ref()), (Some(true), None));
    assert_eq!(p.problem, None);
    assert!(p.url.as_deref().unwrap().starts_with("https://shop.test"));
    assert!(labels(&p).contains(&"Create the website shop.test with a local certificate"));
    assert!(!labels(&p).contains(&trust));
    req.trust_certificate = true;
    assert!(labels(&e.w.preview(&req)).contains(&trust));
    // A domain Devluma can't make a certificate for: without HTTPS by default (and says
    // why), a problem only when it was asked for.
    req.domain = Some("shop.dev".into());
    let p = e.w.preview(&req);
    assert_eq!((p.https, p.problem.as_ref()), (Some(false), None));
    assert!(p.https_note.is_some() && p.url.as_deref().unwrap().starts_with("http://"));
    req.https = Some(true);
    assert_eq!(e.w.preview(&req).problem.unwrap().field, "https");
    (req.domain, req.https) = (None, None);
    // Looking never creates or trusts anything.
    assert!(e.w.certificates.ca().unwrap().is_none());

    // Already trusted: said so, and not asked again.
    e.w.certificates.ensure_ca().unwrap();
    e.w.certificates.trust_ca().unwrap();
    let p = e.w.preview(&req);
    assert!(p.certificate_trusted && !labels(&p).contains(&trust));
}

#[test]
fn a_database_manager_is_offered_when_there_is_none() {
    let e = env();
    let mut req = request(Kind::Php, "Shop");
    let p = e.w.preview(&req);
    assert!(p.database_manager.is_some());
    assert!(!labels(&p).iter().any(|l| l.contains("Adminer")));
    req.database_manager = true;
    assert!(
        labels(&e.w.preview(&req))
            .iter()
            .any(|l| l.starts_with("Download Adminer"))
    );
    req.database = Some("none".into());
    assert!(e.w.preview(&req).database_manager.is_none());
    installed_as_real(&e, "heidisql", "12.22", false);
    assert!(
        e.w.preview(&request(Kind::Php, "Shop"))
            .database_manager
            .is_none()
    );
}

#[test]
fn names_become_folders_and_never_code() {
    assert_eq!(slug("  My Shop!  "), "my-shop");
    assert_eq!(slug("Магазин"), "my-project");
    let (file, text) = starter_page(Kind::Php, "<?php evil(); ?><script>").unwrap();
    assert_eq!(file, "index.php");
    assert_eq!(text.matches("<?").count(), 1, "only our own tag: {text}");
    assert!(!text.contains("<script>"));
    assert!(starter_page(Kind::Node, "x").is_none());
}

/// A catalog with one Node.js version served from this computer.
fn node_env(good_hash: bool) -> (Env, TestServer) {
    let zip = test_zip::build(&[("n/node.exe", b"v24.1.0\n")]);
    let server = serve(vec![("/node.zip", Route::Bytes(zip.clone()))]);
    let mut v = fixtures::version("24.1.0");
    v["source"] = json!({
        "url": format!("{}/node.zip", server.base),
        "archive": "zip", "sizeBytes": zip.len(), "stripComponents": 1
    });
    v["executables"] = json!([{ "path": "node.exe", "expectedVersion": "24.1.0" }]);
    if good_hash {
        v["integrity"]["sha256"] = json!(hex::encode(Sha256::digest(&zip)));
    }
    let mut p = fixtures::package("node", vec![v]);
    p["adapter"] = json!("node");
    p["category"] = json!("runtime");
    p["allowedHosts"] = json!(["127.0.0.1"]);
    let catalog = parse_and_validate(
        &fixtures::document(vec![p]),
        ValidationOptions {
            allow_loopback_http: true,
        },
    )
    .unwrap();
    assert!(catalog.issues.is_empty(), "{:?}", catalog.issues);
    (env_with(catalog, Arc::new(TextProbe)), server)
}

#[tokio::test(flavor = "multi_thread")]
async fn installs_what_is_missing_and_adds_the_project() {
    let (e, _server) = node_env(true);
    let started = e.w.start(&request(Kind::Node, "My Api")).unwrap();
    let op = e.finished(&started.operation_id);
    assert_eq!(
        op.status,
        OperationStatus::Succeeded,
        "{:?}",
        op.safe_error_message
    );
    let projects = e.projects();
    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0].id, started.project_id);
    assert_eq!(projects[0].project_type.as_deref(), Some("node"));
    assert!(e.paths.www.join("my-api").is_dir());
    // The new version is the default, so the project doesn't need a pin.
    let sel =
        e.db.read(|c| runtime::effective(c, Some(&started.project_id), "node"))
            .unwrap()
            .unwrap();
    assert_eq!(sel.version, "24.1.0");
    assert_eq!(sel.source, runtime::SelectionSource::GlobalDefault);
    // The step count the UI follows is there on every update.
    let seen = e.sink.0.lock().unwrap();
    let mine: Vec<_> = seen
        .iter()
        .filter(|p| p.operation_id == started.operation_id && p.phase.is_some())
        .collect();
    assert!(mine.iter().all(|p| p.total == Some(2)), "{mine:?}");
    assert_eq!(mine.first().unwrap().current, Some(0));
    assert_eq!(mine.last().unwrap().current, Some(1));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_download_adds_no_project_and_can_be_retried() {
    let (e, _server) = node_env(false);
    let started = e.w.start(&request(Kind::Node, "Api")).unwrap();
    let op = e.finished(&started.operation_id);
    assert_eq!(op.status, OperationStatus::Failed);
    let msg = op.safe_error_message.unwrap();
    assert!(
        msg.starts_with("Download NODE 24.1.0:") && msg.contains("No project was added"),
        "{msg}"
    );
    assert!(e.projects().is_empty());
    assert!(!e.paths.www.join("api").exists());
    // The folder isn't blocked by the failed run.
    for _ in 0..50 {
        if e.w.preview(&request(Kind::Node, "Api")).problem.is_none() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("{:?}", e.w.preview(&request(Kind::Node, "Api")).problem);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_version_that_is_not_the_default_is_pinned() {
    let (e, _server) = node_env(true);
    installed_as_real(&e, "node", "22.0.0", true);
    let mut req = request(Kind::Node, "Api");
    req.runtime_version = Some("24.1.0".into());
    let started = e.w.start(&req).unwrap();
    assert_eq!(
        e.finished(&started.operation_id).status,
        OperationStatus::Succeeded
    );
    let of = |pid: Option<&str>| {
        e.db.read(|c| runtime::effective(c, pid, "node"))
            .unwrap()
            .unwrap()
            .version
    };
    assert_eq!(of(Some(&started.project_id)), "24.1.0");
    assert_eq!(of(None), "22.0.0", "the default isn't touched");
}

fn live_run(e: &Env, req: &WizardRequest) -> (WizardPlan, String) {
    let plan = e.w.preview(req);
    assert_eq!(plan.problem, None);
    eprintln!("{:#?}", labels(&plan));
    let started = e.w.start(req).unwrap();
    for _ in 0..3000 {
        let o = e.db.read(|c| ops::get(c, &started.operation_id)).unwrap();
        if o.status.is_terminal() {
            assert_eq!(
                o.status,
                OperationStatus::Succeeded,
                "{:?}",
                o.safe_error_message
            );
            return (plan, started.project_id);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    panic!("not finished");
}

/// Status, redirect target and body of a site, without needing the real hosts file.
async fn live_get(url: &str) -> (u16, Option<String>, String) {
    let u: reqwest::Url = url.parse().unwrap();
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let r = client
        .get(format!(
            "http://127.0.0.1:{}/",
            u.port_or_known_default().unwrap()
        ))
        .header("Host", u.host_str().unwrap())
        .send()
        .await
        .unwrap();
    let location = r
        .headers()
        .get("location")
        .map(|v| v.to_str().unwrap_or_default().to_owned());
    (
        r.status().as_u16(),
        location,
        r.text().await.unwrap_or_default(),
    )
}

/// A static site on real Nginx, then code that was in `www` already on the same server.
/// `cargo test live_static_wizard -- --ignored` (~2 MB).
#[tokio::test(flavor = "multi_thread")]
#[ignore = "uses the network and real services"]
async fn live_static_wizard() {
    let mut catalog = crate::services::catalog::load();
    let _cache = crate::services::supervisor::tests::local_cache(&mut catalog);
    let e = env_with(catalog, Arc::new(ProcessProbe));
    let (plan, _) = tokio::task::block_in_place(|| live_run(&e, &plain(Kind::Static, "Landing")));
    let (status, _, body) = live_get(plan.url.as_deref().unwrap()).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("<h1>Landing</h1>"), "{body}");

    let code = e.paths.www.join("old-site");
    std::fs::create_dir_all(&code).unwrap();
    std::fs::write(code.join("index.html"), "mine").unwrap();
    let mut req = plain(Kind::Static, "Old site");
    req.folder = Some("old-site".into());
    let (plan, _) = tokio::task::block_in_place(|| live_run(&e, &req));
    assert_eq!(
        labels(&plan),
        [
            "Add old-site as a project",
            "Create the website old-site.test",
            "Start everything"
        ]
    );
    let (status, _, body) = live_get(plan.url.as_deref().unwrap()).await;
    assert_eq!((status, body.as_str()), (200, "mine"), "files untouched");

    // HTTPS from the wizard: certificate issued, CA trusted, page served over TLS.
    let mut req = request(Kind::Static, "Secure");
    (req.https, req.trust_certificate) = (Some(true), true);
    let (plan, _) = tokio::task::block_in_place(|| live_run(&e, &req));
    let ca = e.w.certificates.ca().unwrap().unwrap();
    assert!(e.w.certificates.ca_trusted_now(&ca));
    let url: reqwest::Url = plan.url.as_deref().unwrap().parse().unwrap();
    assert_eq!(url.scheme(), "https");
    let pem = std::fs::read(&ca.certificate_path).unwrap();
    let port = url.port_or_known_default().unwrap();
    let client = reqwest::Client::builder()
        .tls_certs_only([reqwest::Certificate::from_pem(&pem).unwrap()])
        .resolve(
            "secure.test",
            std::net::SocketAddr::from(([127, 0, 0, 1], port)),
        )
        .build()
        .unwrap();
    let r = client.get(url).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert!(r.text().await.unwrap().contains("<h1>Secure</h1>"));
}

/// From an empty folder to two running websites with the real tools: PHP + MariaDB, then
/// WordPress on the same stack. `cargo test live_project_wizard -- --ignored` (~200 MB).
#[tokio::test(flavor = "multi_thread")]
#[ignore = "uses the network and real services"]
async fn live_project_wizard() {
    live_wizard_on("mariadb").await;
}

/// The same on MySQL, chosen by the user (~480 MB). The WordPress project must reuse it.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "uses the network and real services"]
async fn live_project_wizard_mysql() {
    live_wizard_on("mysql").await;
}

async fn live_wizard_on(engine: &str) {
    let mut catalog = crate::services::catalog::load();
    let _cache = crate::services::supervisor::tests::local_cache(&mut catalog);
    let e = env_with(catalog, Arc::new(ProcessProbe));
    let mut req = plain(Kind::Php, "Shop <1>");
    req.mail = Some(true);
    req.database = Some(format!("package:{engine}"));
    let (plan, project) = tokio::task::block_in_place(|| live_run(&e, &req));
    let (status, _, body) = live_get(plan.url.as_deref().unwrap()).await;
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains("Shop &lt;1&gt;") && body.contains("is running"),
        "PHP ran: {body}"
    );
    let info = plan.database_info.unwrap();
    assert_eq!(info.name.as_deref(), Some("shop_1"));
    let ids =
        e.db.read(|c| crate::persistence::projects::service_ids(c, &project))
            .unwrap();
    assert_eq!(ids.len(), 3, "web server, database and mail");
    let db_service = ids
        .iter()
        .find(|id| {
            e.db.read(|c| services::get(c, id))
                .unwrap()
                .lifecycle_adapter
                == engine
        })
        .unwrap();
    assert!(
        tokio::task::block_in_place(|| e.w.apps.databases().databases(db_service))
            .unwrap()
            .contains(&"shop_1".to_owned())
    );
    assert!(
        std::fs::read_to_string(&e.hosts_file)
            .unwrap()
            .contains("shop-1.test")
    );

    // The second project reuses all of it.
    let (plan, _) = tokio::task::block_in_place(|| live_run(&e, &plain(Kind::Wordpress, "News")));
    assert_eq!(labels(&plan), ["Create the WordPress project at news.test"]);
    let (status, location, body) = live_get(plan.url.as_deref().unwrap()).await;
    assert_eq!(status, 302, "{}", &body[..body.len().min(300)]);
    assert!(location.unwrap().contains("wp-admin/install.php"));
}
