//! Version files in a project's folder (ADR 0009 amendment): `php=8.5` lines in `.devlumarc`
//! or `.flockrc`, and Node.js' usual `.nvmrc` / `.node-version`. Read only; Devluma never
//! writes them. Only the project folder itself is looked at.

use std::io::Read;
use std::path::Path;

use serde::Serialize;

/// Files with `runtime=version` lines, the first that names the runtime wins.
const PROJECT_FILES: [&str; 2] = [".devlumarc", ".flockrc"];
const NODE_FILES: [&str; 2] = [".nvmrc", ".node-version"];
const RUNTIMES: [&str; 3] = ["php", "node", "python"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionRequest {
    /// The file's name, e.g. `.devlumarc`.
    pub file: String,
    /// The version as written, e.g. `8.5`.
    pub version: String,
}

/// These files are a line or two; a bigger one is something else.
fn read(path: &Path) -> Option<String> {
    let mut text = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(8 * 1024)
        .read_to_string(&mut text)
        .ok()?;
    Some(text)
}

fn clean(value: &str) -> Option<String> {
    let v = value
        .split('#')
        .next()?
        .trim()
        .trim_matches(['"', '\''])
        .trim();
    let ok = !v.is_empty()
        && v.len() <= 32
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '/' | '*' | '_'));
    ok.then(|| v.to_owned())
}

/// The version a project's files ask for, if any.
pub fn requested(root: &Path, package_id: &str) -> Option<VersionRequest> {
    if !RUNTIMES.contains(&package_id) {
        return None;
    }
    let found = |file: &str, version| VersionRequest {
        file: file.to_owned(),
        version,
    };
    for file in PROJECT_FILES {
        let version = read(&root.join(file)).and_then(|text| {
            text.lines()
                .filter_map(|l| l.split_once('='))
                .find(|(k, _)| k.trim().eq_ignore_ascii_case(package_id))
                .and_then(|(_, v)| clean(v))
        });
        if let Some(v) = version {
            return Some(found(file, v));
        }
    }
    if package_id != "node" {
        return None;
    }
    NODE_FILES.iter().find_map(|file| {
        let text = read(&root.join(file))?;
        text.lines().find_map(clean).map(|v| found(file, v))
    })
}

/// Whether `installed` (`8.5.14`) is what `wanted` asks for: `8.5` and `v8` match, `8.51` and
/// names such as `lts/*` don't.
pub fn matches(wanted: &str, installed: &str) -> bool {
    let wanted = wanted.strip_prefix(['v', 'V']).unwrap_or(wanted);
    let mut have = installed.split('.');
    !wanted.is_empty() && wanted.split('.').all(|part| have.next() == Some(part))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_files_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let put = |f: &str, t: &str| std::fs::write(dir.path().join(f), t).unwrap();
        let get = |p: &str| requested(dir.path(), p).map(|r| (r.file, r.version));
        let is = |f: &str, v: &str| Some((f.to_owned(), v.to_owned()));
        assert_eq!(get("php"), None);

        put(".nvmrc", "# team\r\nv22.3.1\r\n");
        assert_eq!(get("node"), is(".nvmrc", "v22.3.1"));
        assert_eq!(get("php"), None, ".nvmrc is for Node.js only");
        put(".flockrc", "# shared\nphp=8.4\nnode = \"24\" # LTS\n");
        assert_eq!(get("php"), is(".flockrc", "8.4"));
        assert_eq!(get("node"), is(".flockrc", "24"));
        put(".devlumarc", "PHP = 8.5\n");
        assert_eq!(get("php"), is(".devlumarc", "8.5"));
        assert_eq!(get("node"), is(".flockrc", "24"), "not named in .devlumarc");
        assert_eq!(get("mariadb"), None);

        put(".devlumarc", "php=<script>\n");
        assert_eq!(get("php"), is(".flockrc", "8.4"), "nonsense is ignored");
    }

    #[test]
    fn matches_whole_version_parts() {
        for (w, i) in [("8.5", "8.5.14"), ("v22", "22.3.1"), ("8.5.14", "8.5.14")] {
            assert!(matches(w, i), "{w} {i}");
        }
        for (w, i) in [
            ("8.5", "8.51.0"),
            ("8.5.1", "8.5.14"),
            ("lts/*", "22.3.1"),
            ("v", "8.5.1"),
        ] {
            assert!(!matches(w, i), "{w} {i}");
        }
    }
}
