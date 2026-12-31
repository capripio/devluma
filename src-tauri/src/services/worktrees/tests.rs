use super::*;
use crate::persistence::operations as ops;
use crate::services::install::ProcessProbe;
use crate::services::journal::test_support::RecordingSink;
use crate::services::supervisor::tests::{LiveEnv, free_port};

#[test]
fn names_follow_the_branch() {
    assert_eq!(slug("feature/Login Page"), "feature-login-page");
    assert_eq!(slug("--"), "worktree");
    assert_eq!(slug("ünï"), "n");
    assert!(slug(&"long/".repeat(30)).len() <= 40);
    assert_eq!(database_name("shop", "feature-x"), "shop_feature_x");
    let long = database_name(&"d".repeat(63), "feature-x");
    assert!(long.len() == 63 && long.ends_with("_feature_x"));
}

#[test]
fn env_gets_its_own_addresses_and_prefixes() {
    let env = "APP_NAME=Shop\r\nAPP_URL=https://shop.test\r\nSESSION_DOMAIN=.shop.test\r\n\
               SANCTUM_STATEFUL_DOMAINS=\"shop.test,admin.shop.test,myshop.test:8080\"\r\n\
               # DB_DATABASE=old\r\nDB_DATABASE='shop' \r\nMAIL_FROM_ADDRESS=hi@shop.test\r\n";
    assert_eq!(env_get(env, "DB_DATABASE").as_deref(), Some("shop"));
    let out = worktree_env(
        env,
        "feature-x",
        Some(&Address {
            old_domain: "shop.test",
            new_domain: "feature-x.shop.test",
            url: "https://feature-x.shop.test",
        }),
        true,
    );
    assert_eq!(
        env_get(&out, "APP_URL").as_deref(),
        Some("https://feature-x.shop.test")
    );
    assert_eq!(
        env_get(&out, "SESSION_DOMAIN").as_deref(),
        Some(".feature-x.shop.test")
    );
    assert_eq!(
        env_get(&out, "SANCTUM_STATEFUL_DOMAINS").as_deref(),
        Some("feature-x.shop.test,admin.shop.test,myshop.test:8080")
    );
    assert_eq!(
        env_get(&out, "SESSION_COOKIE").as_deref(),
        Some("feature_x_session")
    );
    // Untouched: comments, other keys, line endings.
    assert!(out.contains("# DB_DATABASE=old\r\n"));
    assert!(out.contains("MAIL_FROM_ADDRESS=hi@shop.test\r\n"));
    let spaced = env_set(&out, "DB_DATABASE", "C:/my www/db.sqlite");
    assert!(spaced.contains("\r\nDB_DATABASE=\"C:/my www/db.sqlite\"\r\n"));
    assert_eq!(
        env_get(&spaced, "DB_DATABASE").as_deref(),
        Some("C:/my www/db.sqlite")
    );
}

/// A service on `env` whose repository is the project "shop" in `www`.
fn service(env: &LiveEnv) -> (Arc<WorktreeService>, Arc<SiteService>, PathBuf) {
    let sink = || Arc::new(RecordingSink::default());
    let (hosts, hosts_file) = crate::services::hosts::test_support::service(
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
        sink(),
    );
    let databases = DatabaseService::new(
        Arc::clone(&env.db),
        env.paths.clone(),
        Arc::clone(&env.sup),
        sink(),
    );
    (
        Arc::new(WorktreeService {
            db: Arc::clone(&env.db),
            paths: env.paths.clone(),
            sink: sink(),
            tasks: Arc::new(Tasks::default()),
            sites: Arc::clone(&sites),
            databases,
            probe: Arc::new(ProcessProbe),
        }),
        sites,
        hosts_file,
    )
}

fn repository(env: &LiveEnv, files: &[(&str, &str)]) -> (Git, Project) {
    let git = Git::find().expect("git is installed on development computers");
    let root = env.paths.www.join("shop");
    for (f, text) in files {
        let p = root.join(f);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
    git.raw(&root, &["init", "-q", "-b", "main"]);
    git.raw(&root, &["add", "-A"]);
    git.raw(&root, &["commit", "-q", "-m", "first"]);
    let project = projects::create(&env.db, &env.paths, "Shop", "shop", &[]).unwrap();
    (git, project)
}

fn request(project: &Project, branch: &str) -> WorktreeRequest {
    WorktreeRequest {
        project_id: project.id.clone(),
        branch: branch.into(),
        create_branch: true,
        path: None,
        database: DatabaseMode::Shared,
    }
}

async fn finish(
    s: &WorktreeService,
    started: Result<(String, tauri::async_runtime::JoinHandle<()>), IpcError>,
) -> (String, String) {
    let (op, handle) = started.unwrap();
    handle.await.unwrap();
    let op = s.db.read(|c| ops::get(c, &op)).unwrap();
    (
        op.status.as_str().to_owned(),
        op.safe_error_message.unwrap_or_default(),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn sets_up_and_removes_worktrees() {
    let env = LiveEnv::install(&[]).await;
    let (s, _sites, _) = service(&env);
    let (git, project) = repository(
        &env,
        &[("index.html", "main"), (".gitignore", ".env\n*.sqlite\n")],
    );
    let root = PathBuf::from(&project.root_path);
    std::fs::create_dir_all(root.join("database")).unwrap();
    let sqlite = root.join(r"database\database.sqlite");
    rusqlite::Connection::open(&sqlite)
        .unwrap()
        .execute_batch("CREATE TABLE t (x); INSERT INTO t VALUES (7);")
        .unwrap();
    std::fs::write(root.join(".env"), "APP_ENV=local\nDB_CONNECTION=sqlite\n").unwrap();

    // Refused before anything happens.
    for (branch, create, why) in [
        ("", true, "Enter a branch"),
        ("-x", true, "doesn't allow"),
        ("a..b", true, "doesn't allow"),
        ("main", true, "already a branch"),
        ("main", false, "already checked out"),
        ("nope", false, "no branch named"),
    ] {
        let mut r = request(&project, branch);
        r.create_branch = create;
        let plan = s.preview(&r).unwrap();
        assert!(
            plan.problems.iter().any(|p| p.contains(why)),
            "{branch}: {:?}",
            plan.problems
        );
        assert!(s.start(&r).is_err());
    }

    let mut r = request(&project, "feature/x");
    r.database = DatabaseMode::Copy;
    let plan = s.preview(&r).unwrap();
    assert_eq!(plan.database.as_deref(), Some("database.sqlite"));
    let folder = env.paths.www.join("shop-feature-x");
    assert!(!folder.exists(), "a preview changes nothing");
    assert_eq!(
        finish(&s, s.start(&r)).await,
        ("succeeded".into(), String::new())
    );
    assert!(folder.join("index.html").is_file());
    let text = std::fs::read_to_string(folder.join(".env")).unwrap();
    let copy = PathBuf::from(env_get(&text, "DB_DATABASE").unwrap());
    assert!(same_path(&copy, &folder.join(r"database\database.sqlite")));
    let x: i64 = rusqlite::Connection::open(&copy)
        .unwrap()
        .query_row("SELECT x FROM t", [], |r| r.get(0))
        .unwrap();
    assert_eq!(x, 7);

    let view = s.overview(&project.id).unwrap();
    assert!(view.repository && view.worktrees.len() == 1 && view.worktrees[0].managed);
    let child = view.worktrees[0].project_id.clone().unwrap();
    let inner = s.overview(&child).unwrap();
    assert_eq!(inner.parent_name.as_deref(), Some("Shop"));
    assert!(s.start(&request(&project, "feature/x")).is_err());

    // Uncommitted work needs an explicit choice.
    std::fs::write(folder.join("new.txt"), "x").unwrap();
    let plan = s.removal(&child).unwrap();
    assert_eq!((plan.changes, plan.needs_confirmation), (Some(1), true));
    assert!(s.remove(&child, false).is_err());
    assert!(folder.join("new.txt").is_file());
    // A link inside the worktree is removed, not what it points to.
    let outside = env.paths.root.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("keep.txt"), "x").unwrap();
    std::os::windows::fs::symlink_dir(&outside, folder.join("link")).ok();
    assert_eq!(finish(&s, s.remove(&child, true)).await.0, "succeeded");
    assert!(!folder.exists() && outside.join("keep.txt").is_file());
    let left: Vec<_> = std::fs::read_dir(&env.paths.www)
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .collect();
    assert_eq!(left, ["shop"]);
    assert_eq!(git.worktrees(&root).unwrap().len(), 1);
    assert!(
        git.branches(&root)
            .unwrap()
            .contains(&"feature/x".to_owned())
    );
    assert!(env.db.read(|c| project_rows::get(c, &child)).is_err());
    // The project it came from can't be "removed" this way.
    assert!(s.remove(&project.id, true).is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failure_before_the_project_exists_leaves_nothing() {
    let env = LiveEnv::install(&[]).await;
    let (s, _sites, _) = service(&env);
    let (git, project) = repository(&env, &[("index.html", "main")]);
    let root = PathBuf::from(&project.root_path);
    // Not a SQLite file, so copying it fails after the checkout.
    std::fs::create_dir_all(root.join("database")).unwrap();
    std::fs::write(root.join(r"database\database.sqlite"), "not a database").unwrap();
    std::fs::write(root.join(".env"), "DB_CONNECTION=sqlite\n").unwrap();
    let mut r = request(&project, "broken");
    r.database = DatabaseMode::Copy;
    let (status, message) = finish(&s, s.start(&r)).await;
    assert_eq!(status, "failed");
    assert!(message.contains("SQLite"), "{message}");
    assert!(!env.paths.www.join("shop-broken").exists());
    assert_eq!(git.worktrees(&root).unwrap().len(), 1);
    assert_eq!(git.branches(&root).unwrap(), ["main"]);
    assert_eq!(env.db.read(project_rows::list).unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worktree_made_outside_keeps_its_folder_and_env() {
    let env = LiveEnv::install(&[]).await;
    let (s, _sites, _) = service(&env);
    let (git, project) = repository(&env, &[("index.html", "main"), (".gitignore", ".env\n")]);
    let root = PathBuf::from(&project.root_path);
    let elsewhere = env.paths.root.join("elsewhere").join("wt");
    git.raw(
        &root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "side",
            &elsewhere.display().to_string(),
        ],
    );
    std::fs::write(root.join(".env"), "APP_ENV=local\n").unwrap();
    std::fs::write(elsewhere.join(".env"), "MINE=1\n").unwrap();
    let view = s.overview(&project.id).unwrap();
    assert!(!view.worktrees[0].managed);
    let mut r = request(&project, "");
    r.path = Some(view.worktrees[0].path.clone());
    assert_eq!(finish(&s, s.start(&r)).await.0, "succeeded");
    assert_eq!(
        std::fs::read_to_string(elsewhere.join(".env")).unwrap(),
        "MINE=1\n"
    );
    assert!(s.overview(&project.id).unwrap().worktrees[0].managed);
    // A folder that isn't a worktree is refused.
    r.path = Some(env.paths.root.display().to_string());
    assert!(s.preview(&r).is_err());
}

/// Real Nginx and MariaDB: own address, copied database, and all of it gone again.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "uses the network and real services"]
async fn live_worktree() {
    let env = LiveEnv::install(&[("nginx", "1.30.5"), ("mariadb", "11.8.9")]).await;
    let web = env.create("nginx", "web", free_port(), None).await;
    let port = free_port();
    let maria = env.create("mariadb", "db", port, None).await;
    env.start(&web).await;
    env.start(&maria).await;
    let (s, sites, hosts_file) = service(&env);
    let (_git, project) = repository(
        &env,
        &[("public/index.html", "main"), (".gitignore", ".env\n")],
    );
    let root = PathBuf::from(&project.root_path);
    std::fs::write(
        root.join(".env"),
        format!("APP_URL=http://a-shop-with-a-rather-long-name.test\nDB_CONNECTION=mariadb\nDB_HOST=127.0.0.1\nDB_PORT={port}\nDB_DATABASE=shop\n"),
    )
    .unwrap();
    s.databases.create_database(&maria, "shop").unwrap();
    s.databases
        .sql_for_tests(
            &maria,
            Some("shop"),
            "CREATE TABLE t (x INT); INSERT INTO t VALUES (7)",
        )
        .unwrap();
    let (_, h) = sites
        .apply(SiteRequest {
            site_id: None,
            project_id: project.id.clone(),
            domain: "a-shop-with-a-rather-long-name.test".into(),
            web_server_service_id: web.clone(),
            use_php: false,
            document_root: Some(root.join("public").display().to_string()),
            manage_hosts: true,
            expected_hosts_sha256: None,
            https: true,
            aliases: Vec::new(),
            proxy_port: None,
            node_script: None,
            reverb: false,
            octane: false,
            hosts_by_caller: false,
        })
        .unwrap();
    h.await.unwrap();

    let mut r = request(&project, "feature/x");
    r.database = DatabaseMode::Copy;
    let plan = s.preview(&r).unwrap();
    assert_eq!(
        plan.domain.as_deref(),
        Some("feature-x.a-shop-with-a-rather-long-name.test")
    );
    assert_eq!(plan.new_database.as_deref(), Some("shop_feature_x"));
    assert_eq!(
        finish(&s, s.start(&r)).await,
        ("succeeded".into(), String::new())
    );
    let folder = env.paths.www.join("shop-feature-x");
    std::fs::write(folder.join(r"public\index.html"), "feature").unwrap();
    let list = sites.list().unwrap();
    let site = list
        .iter()
        .find(|s| s.site.domain == "feature-x.a-shop-with-a-rather-long-name.test")
        .unwrap();
    assert!(site.site.ssl_enabled && site.site.hosts_managed);
    assert!(site.site.document_root.ends_with(r"shop-feature-x\public"));
    assert_eq!(sites.check_site(&site.site.id).status, Some(200));
    assert!(
        std::fs::read_to_string(&hosts_file)
            .unwrap()
            .contains("feature-x.a-shop-with-a-rather-long-name.test")
    );
    let text = std::fs::read_to_string(folder.join(".env")).unwrap();
    assert!(
        env_get(&text, "APP_URL")
            .unwrap()
            .starts_with("https://feature-x.a-shop-with-a-rather-long-name.test")
    );
    assert_eq!(
        env_get(&text, "DB_DATABASE").as_deref(),
        Some("shop_feature_x")
    );
    let rows = s
        .databases
        .sql_for_tests(&maria, Some("shop_feature_x"), "SELECT x FROM t")
        .unwrap();
    assert_eq!(rows, ["7"]);

    let child = site.site.project_id.clone();
    assert_eq!(s.removal(&child).unwrap().changes, Some(1));
    assert_eq!(
        finish(&s, s.remove(&child, true)).await,
        ("succeeded".into(), String::new())
    );
    assert!(!folder.exists());
    assert!(
        !std::fs::read_to_string(&hosts_file)
            .unwrap()
            .contains("feature-x")
    );
    assert_eq!(
        s.databases
            .database_exists(&maria, "shop_feature_x")
            .unwrap(),
        Some(false)
    );
    assert_eq!(
        s.databases.database_exists(&maria, "shop").unwrap(),
        Some(true)
    );
    // The dropped database has a backup.
    let backups = s.databases.backups().unwrap();
    assert!(
        backups
            .iter()
            .any(|b| b.database_name.as_deref() == Some("shop_feature_x"))
    );
    assert_eq!(sites.list().unwrap().len(), 1);
    env.stop_cleanly(&web, false).await;
    env.stop_cleanly(&maria, false).await;
}
