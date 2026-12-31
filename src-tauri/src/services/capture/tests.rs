use std::io::Write;
use std::time::{Duration, Instant};

use super::*;

fn line(kind: &str, text: &str) -> String {
    serde_json::json!({
        "run": {"id": "r1", "kind": "request", "label": "GET shop.test/"},
        "kind": kind, "at": 1.5, "text": text, "file": "D:\\shop\\a.php", "line": 3
    })
    .to_string()
        + "\n"
}

fn wait_for(store: &Mutex<Store>, n: usize) {
    let end = Instant::now() + Duration::from_secs(5);
    while lock(store).entries.len() < n && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(lock(store).entries.len(), n);
}

#[test]
fn accepts_entries_only_with_the_token() {
    let store = Arc::new(Mutex::new(Store::default()));
    let c = Collector::start(Arc::clone(&store)).unwrap();
    let connect = || TcpStream::connect(("127.0.0.1", c.port)).unwrap();
    let mut stranger = connect();
    write!(stranger, "wrong\n{}", line("dump", "no")).unwrap();
    // A web page can make a browser send this, but not a first line of its own.
    let mut browser = connect();
    write!(browser, "POST / HTTP/1.1\r\n\r\n{}\n", c.token).unwrap();
    let mut ours = connect();
    write!(ours, "{}\nnot json\n{}", c.token, line("dump", "yes")).unwrap();
    wait_for(&store, 1);
    assert_eq!(lock(&store).entries[0].text, "yes");
    assert_eq!(lock(&store).entries[0].line, Some(3));

    c.stop();
    let _ = write!(ours, "{}", line("dump", "late"));
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(lock(&store).entries.len(), 1);
    assert!(TcpStream::connect(("127.0.0.1", c.port)).is_err(), "closed");
}

#[test]
fn keeps_only_the_newest_entries() {
    let entry =
        |kind: &str, text: &str| -> Entry { serde_json::from_str(&line(kind, text)).unwrap() };
    let mut s = Store::default();
    s.push(entry("query", "first"));
    for i in 0..MAX_DUMPS + 5 {
        s.push(entry("dump", &i.to_string()));
    }
    assert_eq!((s.dumps, s.entries.len()), (MAX_DUMPS, MAX_DUMPS + 1));
    assert_eq!(s.entries[1].text, "5", "the oldest dumps went first");
    for _ in 0..MAX_ENTRIES {
        s.push(entry("query", "q"));
    }
    assert_eq!((s.dumps, s.entries.len()), (0, MAX_ENTRIES));
    let big = "x".repeat(1_000_000);
    for _ in 0..40 {
        s.push(entry("log", &big));
    }
    assert!(s.bytes <= MAX_BYTES && s.entries.len() < 40);
    assert_eq!(s.bytes, s.entries.iter().map(Entry::size).sum::<usize>());
}

/// `cargo test live_capture -- --ignored`: the real extension and a real Laravel app.
/// `DEVLUMA_LIVE_PHP`: a PHP folder; `DEVLUMA_LARAVEL_PROJECT`: `composer create-project
/// laravel/laravel`. The project isn't changed.
#[test]
#[ignore = "uses the network, a real PHP and a real Laravel app"]
fn live_capture_of_a_laravel_app() {
    let php = PathBuf::from(std::env::var("DEVLUMA_LIVE_PHP").unwrap());
    let app = std::env::var("DEVLUMA_LARAVEL_PROJECT").unwrap();
    let ext = php_extensions::capture_extension().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let out = crate::platform::process::run_captured(
        &php.join("php.exe"),
        &["-n", "-r", "echo PHP_MAJOR_VERSION.'.'.PHP_MINOR_VERSION;"],
        Duration::from_secs(20),
    )
    .unwrap();
    let from = php_extensions::fetch(
        ext,
        &ext.builds[out.stdout.trim()],
        &Source::default(),
        tmp.path(),
        &|_, _, _| {},
    )
    .unwrap();
    let store = Arc::new(Mutex::new(Store::default()));
    let c = Collector::start(Arc::clone(&store)).unwrap();
    let agent = tmp.path().join("agent.php");
    std::fs::write(&agent, AGENT).unwrap();
    let endpoint = tmp.path().join("endpoint.json");
    std::fs::write(
        &endpoint,
        serde_json::json!({"port": c.port, "token": c.token}).to_string(),
    )
    .unwrap();
    let own = tmp.path().join("own.php");
    std::fs::write(&own, "<?php const OWN = 'own prepend;';").unwrap();
    let script = tmp.path().join("t.php");
    std::fs::write(
        &script,
        r#"<?php echo OWN;
        require getenv('APP').'/vendor/autoload.php';
        $app = require getenv('APP').'/bootstrap/app.php';
        $app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap();
        config(['database.connections.t' => ['driver' => 'sqlite', 'database' => ':memory:'], 'logging.default' => 'null', 'queue.default' => 'sync']);
        DB::connection('t')->select('select ? as n', [42]);
        Log::warning('Low stock');
        dump(['a' => 1], 'two');
        class Ship implements Illuminate\Contracts\Queue\ShouldQueue { use Illuminate\Foundation\Queue\Queueable; public function handle() { dump('in job'); } }
        Ship::dispatch();
        dd('end');"#,
    )
    .unwrap();
    let run = |exe: &str, target: &Path, env: &[(&str, &str)]| {
        let mut cmd = std::process::Command::new(php.join(exe));
        cmd.arg("-n");
        for d in [
            format!("extension={}", from.join(ext.dll()).display()),
            format!("auto_prepend_file={}", agent.display()),
            format!("extension_dir={}", php.join("ext").display()),
            "cgi.force_redirect=0".into(),
        ]
        .into_iter()
        .chain(["mbstring", "openssl", "pdo_sqlite", "fileinfo"].map(|e| format!("extension={e}")))
        {
            cmd.args(["-d", &d]);
        }
        if exe == "php.exe" {
            cmd.arg(target);
        }
        let out = cmd
            .env("APP", &app)
            .env("DEVLUMA_PREPEND", &own)
            // Nothing is written into the project's own database.
            .env("SESSION_DRIVER", "array")
            .env("CACHE_STORE", "array")
            .envs(env.iter().copied())
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr)
    };
    let shown = run("php.exe", &script, &[]);
    assert!(
        shown.contains("own prepend;") && shown.contains("in job") && shown.contains("end"),
        "the page still shows its dumps: {shown}"
    );
    wait_for_kind(&store, "end");
    let all: Vec<Entry> = lock(&store).entries.iter().cloned().collect();
    let find = |k: Kind, t: &str| {
        all.iter()
            .find(|e| e.kind == k && e.text.contains(t))
            .unwrap_or_else(|| panic!("no {k:?} {t}: {all:#?}"))
    };
    let q = find(Kind::Query, "select ? as n");
    assert_eq!((q.details.as_str(), q.title.as_str()), ("42", "t"));
    assert!(q.ms.is_some());
    assert_eq!(find(Kind::Log, "Low stock").title, "warning");
    let d = find(Kind::Dump, "\"a\" => 1");
    assert!(d.file.as_deref().unwrap().ends_with("t.php"), "{d:?}");
    assert_eq!(d.line, Some(8));
    find(Kind::Dump, "two");
    let in_job = find(Kind::Dump, "in job");
    assert_eq!(
        (in_job.run.kind.as_str(), in_job.run.label.as_str()),
        ("job", "Ship")
    );
    assert_eq!(
        find(Kind::Dump, "end").run.id,
        d.run.id,
        "back in the command"
    );
    assert_eq!(all.iter().filter(|e| e.kind == Kind::Job).count(), 2);

    let index = format!("{app}/public/index.php").replace('/', "\\");
    let web = [
        ("REQUEST_METHOD", "GET"),
        ("SCRIPT_FILENAME", index.as_str()),
        ("SCRIPT_NAME", "/index.php"),
        ("REQUEST_URI", "/?token=secret"),
        ("HTTP_HOST", "shop.test"),
        ("SERVER_PROTOCOL", "HTTP/1.1"),
    ];
    let page = run("php-cgi.exe", Path::new(&index), &web);
    assert!(page.contains("<html"), "{page}");
    wait_for_kind(&store, "GET shop.test/");
    let last = lock(&store).entries.back().cloned().unwrap();
    assert_eq!((last.kind, last.title.as_str()), (Kind::Request, "200"));
    assert_eq!(last.run.label, "GET shop.test/", "no query string");
    assert!(lock(&store).entries.iter().any(|e| e.kind == Kind::View));

    // Off: the script is still loaded by running services, and does nothing.
    let before = lock(&store).entries.len();
    std::fs::remove_file(&endpoint).unwrap();
    assert!(run("php-cgi.exe", Path::new(&index), &web).contains("<html"));
    // Devluma gone without cleaning up: the page works and isn't held up.
    std::fs::write(&endpoint, r#"{"port":9,"token":"x"}"#).unwrap();
    let start = Instant::now();
    assert!(run("php-cgi.exe", Path::new(&index), &web).contains("<html"));
    println!("without a listener: {:?}", start.elapsed());
    assert_eq!(lock(&store).entries.len(), before);
}

fn wait_for_kind(store: &Mutex<Store>, text: &str) {
    let end = Instant::now() + Duration::from_secs(10);
    while Instant::now() < end {
        if lock(store).entries.iter().any(|e| e.text.contains(text)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("nothing with {text:?}: {:#?}", lock(store).entries);
}
