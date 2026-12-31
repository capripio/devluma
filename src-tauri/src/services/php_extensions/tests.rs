use super::*;
use crate::domain::catalog::{ValidationOptions, fixtures, parse_and_validate};
use crate::domain::operation::OperationStatus;
use crate::persistence::operations as ops;
use crate::security::archive::test_zip;
use crate::services::download::test_server::{Route, serve};
use crate::services::journal::test_support::RecordingSink;
use crate::services::supervisor::tests::RecordingStates;

/// A php.exe that loads what it's told to, from the DLLs that are in `ext\`. A DLL that
/// contains `BROKEN` doesn't load.
struct FakePhp;

impl ExecutableProbe for FakePhp {
    fn run(&self, exe: &Path, args: &[&str]) -> Result<String, String> {
        let install = exe.parent().unwrap();
        let mut wanted: Vec<String> = args
            .iter()
            .filter_map(|a| a.split_once("extension="))
            .map(|(_, n)| n.to_owned())
            .collect();
        if let Some(i) = args.iter().position(|a| *a == "-c") {
            wanted = config_file::php_extensions(&std::fs::read_to_string(args[i + 1]).unwrap());
        }
        let mut out = "[PHP Modules]\nCore\n".to_owned();
        for name in wanted {
            match std::fs::read_to_string(install.join("ext").join(format!("php_{name}.dll"))) {
                Ok(t) if !t.contains("BROKEN") => out.push_str(&format!("{name}\n")),
                _ => out.push_str(&format!(
                    "Warning: PHP Startup: Unable to load dynamic library '{name}' in Unknown on line 0\n"
                )),
            }
        }
        Ok(out)
    }
}

struct World {
    _dir: tempfile::TempDir,
    db: Arc<Database>,
    paths: DataPaths,
    php: String,
    php_dir: PathBuf,
    service: Arc<PhpExtensions>,
}

fn extension(id: &str, version: &str, on_request: bool, build: Option<Build>) -> Extension {
    Extension {
        id: id.into(),
        display_name: id.to_uppercase(),
        description: String::new(),
        version: version.into(),
        license: "PHP-3.01".into(),
        homepage_url: "https://example.com".into(),
        on_request,
        builds: build.map(|b| ("8.5".to_owned(), b)).into_iter().collect(),
    }
}

fn world(pack: Vec<Extension>) -> World {
    let dir = tempfile::tempdir().unwrap();
    let paths = DataPaths::under(dir.path());
    paths.create_all().unwrap();
    let db = Arc::new(crate::persistence::test_support::db());
    let php_dir = paths.packages.join("php").join("8.5.14-x64");
    std::fs::create_dir_all(php_dir.join("ext")).unwrap();
    std::fs::write(php_dir.join("php.ini"), "[PHP]\nmemory_limit = 1G\n").unwrap();
    let php = db
        .write(|c| {
            use crate::persistence::packages;
            packages::fixtures::seed(c, "php", &[])?;
            let key = "php@8.5.14@x64";
            packages::insert_version(c, &packages::fixtures::version(key, "php", "8.5.14"))?;
            let i = installations::begin(c, key, &php_dir.to_string_lossy())?;
            installations::mark_installed(c, &i.id, "sha256-ok")
        })
        .unwrap()
        .id;
    let catalog = Arc::new(
        parse_and_validate(&fixtures::document(vec![]), ValidationOptions::default()).unwrap(),
    );
    let sink: Arc<dyn ProgressSink> = Arc::new(RecordingSink::default());
    let supervisor = Supervisor::new(
        Arc::clone(&db),
        catalog,
        paths.clone(),
        Arc::clone(&sink),
        Arc::new(RecordingStates::default()),
    );
    let probe: Arc<dyn ExecutableProbe> = Arc::new(FakePhp);
    let config = ConfigService::new(
        Arc::clone(&db),
        Arc::clone(&supervisor),
        Arc::clone(&probe),
        Arc::clone(&sink),
    );
    let mut service = PhpExtensions::new(
        Arc::clone(&db),
        paths.clone(),
        sink,
        probe,
        supervisor,
        config,
    );
    service.pack = pack;
    service.source = Source {
        opts: DownloadOptions {
            allow_loopback_http: true,
            ..Default::default()
        },
        hosts: vec!["127.0.0.1".into()],
    };
    World {
        _dir: dir,
        db,
        paths,
        php,
        php_dir,
        service: Arc::new(service),
    }
}

fn build(url: String, bytes: &[u8]) -> Build {
    use sha2::Digest;
    Build {
        url,
        size_bytes: bytes.len() as u64,
        sha256: sha2::Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
    }
}

impl World {
    fn finish(
        &self,
        started: Result<(String, std::thread::JoinHandle<()>), IpcError>,
    ) -> ops::Operation {
        let (id, handle) = started.unwrap();
        handle.join().unwrap();
        self.db.read(|c| ops::get(c, &id)).unwrap()
    }

    fn view(&self, id: &str) -> PhpExtensionView {
        self.service
            .list(&self.php)
            .unwrap()
            .into_iter()
            .find(|e| e.id == id)
            .unwrap()
    }

    fn ini(&self) -> String {
        std::fs::read_to_string(self.php_dir.join("php.ini")).unwrap()
    }

    /// Nothing of an extension is left in the PHP folder or in staging.
    fn assert_clean(&self) {
        assert_eq!(
            std::fs::read_dir(self.php_dir.join("ext")).unwrap().count(),
            0
        );
        let records = std::fs::read_dir(self.php_dir.join(RECORDS)).map_or(0, |d| d.count());
        assert_eq!(records, 0);
        assert!(!self.php_dir.join("CORE_x.dll").exists());
        assert_eq!(std::fs::read_dir(&self.paths.staging).unwrap().count(), 0);
    }
}

#[test]
fn the_bundled_pack_is_valid() {
    let pack = pack();
    let ids: Vec<&str> = pack.iter().map(|e| e.id.as_str()).collect();
    for id in [
        "redis", "imagick", "apcu", "igbinary", "mongodb", "pcov", "xdebug",
    ] {
        assert!(ids.contains(&id), "{id}");
    }
    for e in pack {
        assert_eq!(e.on_request, e.id == "xdebug");
        assert!(!e.builds.is_empty() && !e.description.is_empty());
        for (line, b) in &e.builds {
            let url = url::Url::parse(&b.url).unwrap();
            assert_eq!(url.scheme(), "https");
            assert!(HOSTS.contains(&url.host_str().unwrap()), "{url}");
            let file = url.path().rsplit('/').next().unwrap();
            assert!(
                file.starts_with(&format!("php_{}-{}-{line}-nts-", e.id, e.version)),
                "{file}"
            );
            assert!(b.size_bytes > 0 && b.sha256.len() == 64);
        }
    }
}

#[test]
fn installs_turns_on_and_removes() {
    let zip = test_zip::build(&[
        ("php_imagick.dll", b"dll"),
        ("CORE_x.dll", b"lib"),
        ("LICENSE", b"text"),
        ("tests/evil.dll", b"no"),
    ]);
    let server = serve(vec![("/php_imagick.zip", Route::Bytes(zip.clone()))]);
    let w = world(vec![extension(
        "imagick",
        "3.8.1",
        false,
        Some(build(
            format!("{}{}", server.base, "/php_imagick.zip"),
            &zip,
        )),
    )]);
    assert!(!w.view("imagick").installed);
    let op = w.finish(w.service.install(&w.php, "imagick"));
    assert_eq!(op.status, OperationStatus::Succeeded, "{op:?}");
    let v = w.view("imagick");
    assert!(v.installed && v.enabled && !v.update_available);
    assert_eq!(v.installed_version.as_deref(), Some("3.8.1"));
    assert!(w.ini().contains("extension=imagick") && w.ini().contains("memory_limit = 1G"));
    assert!(w.php_dir.join("CORE_x.dll").is_file(), "next to php.exe");
    assert!(!w.php_dir.join("LICENSE").exists() && !w.php_dir.join("evil.dll").exists());
    assert!(
        w.service.install(&w.php, "imagick").is_err(),
        "already there"
    );

    let op = w.finish(w.service.remove(&w.php, "imagick"));
    assert_eq!(op.status, OperationStatus::Succeeded, "{op:?}");
    assert!(!w.view("imagick").enabled);
    w.assert_clean();
    assert!(w.service.remove(&w.php, "imagick").is_err());
}

#[test]
fn xdebug_is_installed_but_not_turned_on() {
    let dll = b"plain dll".to_vec();
    let server = serve(vec![("/php_xdebug-3.5.3.dll", Route::Bytes(dll.clone()))]);
    let w = world(vec![extension(
        "xdebug",
        "3.5.3",
        true,
        Some(build(
            format!("{}{}", server.base, "/php_xdebug-3.5.3.dll"),
            &dll,
        )),
    )]);
    let before = w.ini();
    let op = w.finish(w.service.install(&w.php, "xdebug"));
    assert_eq!(op.status, OperationStatus::Succeeded, "{op:?}");
    assert!(w.php_dir.join("ext").join("php_xdebug.dll").is_file());
    assert_eq!(w.ini(), before);
    assert!(!w.view("xdebug").enabled);
}

#[test]
fn a_bad_download_or_a_dll_php_refuses_changes_nothing() {
    let good = test_zip::build(&[("php_redis.dll", b"dll")]);
    let broken = test_zip::build(&[("php_redis.dll", b"BROKEN"), ("CORE_x.dll", b"lib")]);
    let empty = test_zip::build(&[("readme.txt", b"no dll")]);
    for (bytes, reviewed, code) in [
        (good.clone(), vec![1u8; good.len()], "INTEGRITY_ERROR"),
        (broken.clone(), broken, "INTEGRITY_ERROR"),
        (empty.clone(), empty, "INTEGRITY_ERROR"),
    ] {
        let server = serve(vec![("/r.zip", Route::Bytes(bytes))]);
        let w = world(vec![extension(
            "redis",
            "6.4.0",
            false,
            Some(build(format!("{}{}", server.base, "/r.zip"), &reviewed)),
        )]);
        let before = w.ini();
        let op = w.finish(w.service.install(&w.php, "redis"));
        assert_eq!(op.status, OperationStatus::Failed);
        assert_eq!(op.error_code.as_deref(), Some(code));
        assert_eq!(w.ini(), before);
        w.assert_clean();
    }
}

#[test]
fn a_failed_update_keeps_the_old_version() {
    let old = test_zip::build(&[("php_redis.dll", b"old")]);
    let bad = test_zip::build(&[("php_redis.dll", b"BROKEN")]);
    let new = test_zip::build(&[("php_redis.dll", b"new")]);
    let server = serve(vec![
        ("/old.zip", Route::Bytes(old.clone())),
        ("/bad.zip", Route::Bytes(bad.clone())),
        ("/new.zip", Route::Bytes(new.clone())),
    ]);
    let ext = |v: &str, path: &str, b: &[u8]| {
        vec![extension(
            "redis",
            v,
            false,
            Some(build(format!("{}{}", server.base, path), b)),
        )]
    };
    let mut w = world(ext("6.3.0", "/old.zip", &old));
    w.finish(w.service.install(&w.php, "redis"));
    let dll = w.php_dir.join("ext").join("php_redis.dll");

    Arc::get_mut(&mut w.service).unwrap().pack = ext("6.4.0", "/bad.zip", &bad);
    assert!(w.view("redis").update_available);
    let op = w.finish(w.service.install(&w.php, "redis"));
    assert_eq!(op.status, OperationStatus::Failed);
    assert_eq!(std::fs::read(&dll).unwrap(), b"old");
    assert_eq!(w.view("redis").installed_version.as_deref(), Some("6.3.0"));

    Arc::get_mut(&mut w.service).unwrap().pack = ext("6.4.0", "/new.zip", &new);
    let op = w.finish(w.service.install(&w.php, "redis"));
    assert_eq!(op.status, OperationStatus::Succeeded, "{op:?}");
    assert_eq!(std::fs::read(&dll).unwrap(), b"new");
    assert!(w.view("redis").enabled && !w.view("redis").update_available);
}

#[test]
fn never_touches_a_dll_the_user_added() {
    let w = world(vec![
        extension(
            "redis",
            "6.4.0",
            false,
            Some(build("https://downloads.php.net/r.zip".into(), b"x")),
        ),
        extension("igbinary", "3.2.16", false, None),
    ]);
    let dll = w.php_dir.join("ext").join("php_redis.dll");
    std::fs::write(&dll, b"mine").unwrap();
    let v = w.view("redis");
    assert!(v.installed && v.installed_version.is_none());
    assert!(w.service.install(&w.php, "redis").is_err());
    assert!(w.service.remove(&w.php, "redis").is_err());
    assert_eq!(std::fs::read(&dll).unwrap(), b"mine");
    // No build for this PHP line.
    assert!(w.view("igbinary").size_bytes.is_none());
    let err = w.service.install(&w.php, "igbinary").unwrap_err();
    assert!(err.message.contains("PHP 8.5"), "{}", err.message);
}

#[test]
fn extensions_follow_to_a_patch_release() {
    let dir = tempfile::tempdir().unwrap();
    let (old, new) = (dir.path().join("old"), dir.path().join("new"));
    for d in [&old, &new] {
        std::fs::create_dir_all(d.join("ext")).unwrap();
    }
    let unpacked = dir.path().join("x");
    std::fs::create_dir_all(&unpacked).unwrap();
    for f in ["php_imagick.dll", "CORE_x.dll"] {
        std::fs::write(unpacked.join(f), b"dll").unwrap();
    }
    place(&extension("imagick", "3.8.1", false, None), &unpacked, &old).unwrap();
    let run = |to: &str| {
        carry(
            &FakePhp,
            &Source::default(),
            (&old, "8.5.13"),
            (&new, to),
            &dir.path().join("staging"),
        )
    };
    // No build for that line: reported, nothing placed.
    let (files, missing) = run("7.4.33");
    assert!(files.is_empty() && missing[0].0 == "imagick", "{missing:?}");
    let (files, missing) = run("8.5.14");
    assert!(missing.is_empty(), "{missing:?}");
    assert_eq!(files.len(), 3, "both DLLs and the record");
    assert!(new.join("CORE_x.dll").is_file() && record(&new, "imagick").is_some());
    assert!(run("8.5.14").0.is_empty(), "already there");
}

/// Real PHP 8.5 and the real pack: every extension with a build is installed, loads, and is
/// removed again. Needs `DEVLUMA_LIVE_PHP=<unpacked php-8.5.x-nts folder>`; ~40 MB download.
#[test]
#[ignore = "downloads the extension pack"]
fn live_php_extensions() {
    let Some(src) = std::env::var_os("DEVLUMA_LIVE_PHP").map(PathBuf::from) else {
        panic!("set DEVLUMA_LIVE_PHP");
    };
    let mut w = world(pack().to_vec());
    let s = Arc::get_mut(&mut w.service).unwrap();
    s.source = Source::default();
    let probe: Arc<dyn ExecutableProbe> = Arc::new(crate::services::install::ProcessProbe);
    s.probe = Arc::clone(&probe);
    s.config = ConfigService::new(
        Arc::clone(&s.db),
        Arc::clone(&s.supervisor),
        Arc::clone(&probe),
        Arc::clone(&s.sink),
    );
    std::fs::remove_dir_all(&w.php_dir).unwrap();
    copy_dir(&src, &w.php_dir);
    php::create_ini(probe.as_ref(), &w.php_dir, php::IniTemplate::Development).unwrap();
    let files = || walk(&w.php_dir);
    let before = files();
    for e in pack() {
        let op = w.finish(w.service.install(&w.php, &e.id));
        assert_eq!(op.status, OperationStatus::Succeeded, "{}: {op:?}", e.id);
    }
    let d = php::inspect(probe.as_ref(), &w.php_dir).unwrap();
    assert!(d.startup_warnings.is_empty(), "{:?}", d.startup_warnings);
    for e in pack() {
        let loaded = d
            .loaded_modules
            .iter()
            .any(|m| m.eq_ignore_ascii_case(&e.id));
        assert_eq!(loaded, !e.on_request, "{}", e.id);
    }
    for e in pack() {
        let op = w.finish(w.service.remove(&w.php, &e.id));
        assert_eq!(op.status, OperationStatus::Succeeded, "{}: {op:?}", e.id);
    }
    assert_eq!(files(), before);
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let target = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &target);
        } else {
            std::fs::copy(e.path(), target).unwrap();
        }
    }
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        if e.file_type().unwrap().is_dir() {
            out.extend(walk(&e.path()));
        } else {
            out.push(e.path());
        }
    }
    out.sort();
    out
}

#[test]
fn says_what_a_project_is_missing_and_turns_it_on() {
    let w = world(vec![extension(
        "redis",
        "6.4.0",
        false,
        Some(build("https://downloads.php.net/r.zip".into(), b"x")),
    )]);
    std::fs::write(w.php_dir.join("ext").join("php_intl.dll"), b"dll").unwrap();
    let root = w.paths.www.join("shop");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("composer.json"),
        r#"{"require":{"ext-core":"*","ext-intl":"*","ext-redis":"*","ext-swoole":"*"}}"#,
    )
    .unwrap();
    let project = crate::services::projects::create(&w.db, &w.paths, "Shop", "shop", &[]).unwrap();
    let state = |name: &str| {
        w.service
            .requirements(&project.id)
            .unwrap()
            .requirements
            .into_iter()
            .find(|r| r.extension == name)
            .map(|r| r.state)
    };
    assert_eq!(state("intl"), None, "no PHP version, nothing to check");
    w.db.write(|c| installations::set_global_default(c, &w.php))
        .unwrap();
    assert_eq!(state("core"), Some(RequirementState::Loaded));
    assert_eq!(state("intl"), Some(RequirementState::Off));
    assert_eq!(state("redis"), Some(RequirementState::Installable));
    assert_eq!(state("swoole"), Some(RequirementState::Unavailable));

    let op = w.finish(w.service.turn_on(&w.php, "intl"));
    assert_eq!(op.status, OperationStatus::Succeeded, "{op:?}");
    assert!(w.ini().contains("extension=intl"));
    assert!(w.service.turn_on(&w.php, "swoole").is_err());
    assert!(w.service.turn_on(&w.php, "../x").is_err());
}
