//! Which PHP extensions a project needs, and who needs them: `ext-*` in composer.json and
//! composer.lock, and the drivers a Laravel app names in `.env`. Files are only read; of
//! `.env`, only the few driver settings below.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;

use serde_json::Value;

/// composer.lock files are large, but not this large.
const MAX_FILE: u64 = 32 * 1024 * 1024;

fn read(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    (meta.is_file() && meta.len() <= MAX_FILE)
        .then(|| std::fs::read_to_string(path).ok())
        .flatten()
}

/// `php -m` and Composer spell some names differently ("Zend OPcache", "ext-zend-opcache").
pub fn normalize(name: &str) -> String {
    let n = name.trim().to_ascii_lowercase().replace(' ', "-");
    match n.as_str() {
        "zend-opcache" => "opcache".into(),
        _ => n,
    }
}

fn valid(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 40
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn extensions(links: &Value) -> impl Iterator<Item = String> + '_ {
    links
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(k, _)| k.strip_prefix("ext-"))
        .map(normalize)
        .filter(|n| valid(n))
}

/// Extension → what needs it, in reading order: the project itself, packages, `.env`.
pub fn of_project(root: &Path) -> BTreeMap<String, Vec<String>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut need = |ext: String, by: &str| {
        let list = out.entry(ext).or_default();
        if !list.iter().any(|b| b == by) {
            list.push(by.to_owned());
        }
    };
    let json =
        |name: &str| -> Option<Value> { serde_json::from_str(&read(&root.join(name))?).ok() };
    if let Some(c) = json("composer.json") {
        for key in ["require", "require-dev"] {
            for ext in extensions(&c[key]) {
                need(ext, "composer.json");
            }
        }
    }
    let mut packages = BTreeSet::new();
    if let Some(lock) = json("composer.lock") {
        let all: Vec<&Value> = ["packages", "packages-dev"]
            .iter()
            .filter_map(|k| lock[k].as_array())
            .flatten()
            .collect();
        // A polyfill stands in for the extension, for Composer too.
        let provided: HashSet<String> = all
            .iter()
            .flat_map(|p| extensions(&p["provide"]).chain(extensions(&p["replace"])))
            .collect();
        for p in &all {
            let name = p["name"].as_str().unwrap_or("a package");
            packages.insert(name.to_owned());
            for ext in extensions(&p["require"]).filter(|e| !provided.contains(e)) {
                need(ext, name);
            }
        }
    }
    if root.join("artisan").is_file()
        && let Some(env) = read(&root.join(".env"))
    {
        for (ext, setting) in laravel_drivers(&env, packages.contains("predis/predis")) {
            need(ext.to_owned(), &setting);
        }
    }
    out
}

/// Extensions the drivers in a Laravel `.env` use, with the setting that says so.
fn laravel_drivers(env: &str, has_predis: bool) -> Vec<(&'static str, String)> {
    let get = |key: &str| {
        env.lines()
            .filter_map(|l| l.trim().split_once('='))
            .filter(|(k, _)| k.trim() == key)
            .map(|(_, v)| v.trim().trim_matches(['"', '\'']).to_ascii_lowercase())
            .next_back()
    };
    let mut out = Vec::new();
    if let Some(ext) = match get("DB_CONNECTION").as_deref() {
        Some("mysql" | "mariadb") => Some("pdo_mysql"),
        Some("pgsql") => Some("pdo_pgsql"),
        Some("sqlite") => Some("pdo_sqlite"),
        Some("mongodb") => Some("mongodb"),
        _ => None,
    } {
        out.push((ext, ".env: DB_CONNECTION".to_owned()));
    }
    // Laravel's default Redis client is the extension; Predis is a package.
    let phpredis = match get("REDIS_CLIENT").as_deref() {
        Some("predis") => false,
        Some(_) => true,
        None => !has_predis,
    };
    for key in [
        "CACHE_STORE",
        "CACHE_DRIVER",
        "SESSION_DRIVER",
        "QUEUE_CONNECTION",
    ] {
        let ext = match get(key).as_deref() {
            Some("redis") if phpredis => "redis",
            Some("apc") => "apcu",
            Some("memcached") => "memcached",
            _ => continue,
        };
        out.push((ext, format!(".env: {key}")));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_composer_files_and_laravel_drivers() {
        let dir = tempfile::tempdir().unwrap();
        let put = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).unwrap();
        assert!(of_project(dir.path()).is_empty());
        put(
            "composer.json",
            r#"{"require":{"php":"^8.2","ext-Intl":"*","ext-zend-opcache":"*"},"require-dev":{"ext-pcov":"*"}}"#,
        );
        put(
            "composer.lock",
            r#"{"packages":[
                {"name":"laravel/framework","require":{"ext-mbstring":"*","ext-intl":"*","php":"^8.2"}},
                {"name":"symfony/polyfill-mbstring","provide":{"ext-mbstring":"*"}}],
              "packages-dev":[{"name":"x/images","require":{"ext-gd":"*","ext-bad name;":"*"}}]}"#,
        );
        put(
            ".env",
            "DB_CONNECTION=pgsql\nDB_PASSWORD=redis\nCACHE_STORE=\"redis\"\n#SESSION_DRIVER=memcached\n",
        );
        let needs = of_project(dir.path());
        assert_eq!(needs["intl"], ["composer.json", "laravel/framework"]);
        assert_eq!(needs["pcov"], ["composer.json"]);
        assert_eq!(needs["gd"], ["x/images"]);
        assert!(needs.contains_key("opcache"));
        assert!(!needs.contains_key("mbstring"), "a polyfill provides it");
        assert!(!needs.contains_key("redis"), "not a Laravel app");
        assert_eq!(needs.len(), 4, "{needs:?}");

        put("artisan", "");
        let needs = of_project(dir.path());
        assert_eq!(needs["pdo_pgsql"], [".env: DB_CONNECTION"]);
        assert_eq!(needs["redis"], [".env: CACHE_STORE"]);
        assert!(!needs.contains_key("memcached"), "commented out");
    }

    #[test]
    fn predis_needs_no_extension() {
        let redis = |env: &str, predis: bool| {
            laravel_drivers(env, predis)
                .iter()
                .any(|(e, _)| *e == "redis")
        };
        assert!(redis("QUEUE_CONNECTION=redis", false));
        assert!(!redis("QUEUE_CONNECTION=redis", true));
        assert!(!redis("QUEUE_CONNECTION=redis\nREDIS_CLIENT=predis", false));
        assert!(redis("QUEUE_CONNECTION=redis\nREDIS_CLIENT=phpredis", true));
    }
}
