//! The newest file in a Laravel project's `storage\logs`, split into entries. Read-only,
//! except `clear`, which empties one file the user confirmed.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde::Serialize;

use crate::error::{ErrorCode, IpcError};
use crate::security::{paths, redact};

/// Only the end of a large file is read.
const TAIL: u64 = 2 * 1024 * 1024;
const MAX_ENTRIES: usize = 500;
/// Stack traces with large contexts are cut in the view, not in the file.
const MAX_DETAILS: usize = 20_000;

static HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\[(\d{4}-\d{2}-\d{2}[T ][0-9:.+\-Z]{5,30})\] ([\w\-.]+)\.([A-Za-z]+): ?(.*)$")
        .expect("static pattern")
});

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LogEntry {
    /// As written in the file (the app's own time zone).
    pub time: String,
    pub environment: String,
    /// Lower case: `error`, `warning`, …
    pub level: String,
    pub message: String,
    /// Stack trace and anything else on the following lines.
    pub details: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LaravelLog {
    /// `None` when there is no log file yet.
    pub file: Option<String>,
    pub path: Option<String>,
    pub size_bytes: u64,
    /// Older entries were left out.
    pub truncated: bool,
    /// Newest first.
    pub entries: Vec<LogEntry>,
}

fn invalid(msg: impl Into<String>) -> IpcError {
    IpcError::new(ErrorCode::ValidationError, msg, true)
}

/// The project's log files, newest first. Only regular files that really are in the project.
fn files(root: &Path) -> Vec<PathBuf> {
    let Ok(dir) = paths::ensure_within(root, &root.join("storage").join("logs")) else {
        return Vec::new();
    };
    let mut found: Vec<_> = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            e.path()
                .extension()
                .is_some_and(|x| x.eq_ignore_ascii_case("log"))
                && e.file_type().is_ok_and(|t| t.is_file())
        })
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    found.sort_by(|a, b| b.cmp(a));
    found.into_iter().map(|(_, p)| p).collect()
}

fn parse(text: &str) -> Vec<LogEntry> {
    let mut out: Vec<LogEntry> = Vec::new();
    for line in text.lines() {
        if let Some(c) = HEADER.captures(line) {
            out.push(LogEntry {
                time: c[1].to_owned(),
                environment: c[2].to_owned(),
                level: c[3].to_ascii_lowercase(),
                message: c[4].to_owned(),
                details: String::new(),
            });
        } else if let Some(last) = out.last_mut()
            && last.details.len() < MAX_DETAILS
        {
            last.details.push_str(line);
            last.details.push('\n');
        }
        // Lines before the first header belong to an entry that was cut off.
    }
    for e in &mut out {
        e.details.truncate(e.details.trim_end().len());
    }
    out
}

pub fn read(root: &Path) -> Result<LaravelLog, IpcError> {
    let Some(path) = files(root).into_iter().next() else {
        return Ok(LaravelLog {
            file: None,
            path: None,
            size_bytes: 0,
            truncated: false,
            entries: Vec::new(),
        });
    };
    let fail = |e: std::io::Error| invalid(format!("Couldn't read the log file: {e}"));
    let mut f = std::fs::File::open(&path).map_err(fail)?;
    let size = f.metadata().map_err(fail)?.len();
    if size > TAIL {
        f.seek(SeekFrom::Start(size - TAIL)).map_err(fail)?;
    }
    let mut bytes = Vec::new();
    f.take(TAIL).read_to_end(&mut bytes).map_err(fail)?;
    let text = String::from_utf8_lossy(&bytes);
    // Redacted as a whole: a secret can span the header and the lines below it.
    let mut entries = parse(&redact::redact(&text));
    let truncated = size > TAIL || entries.len() > MAX_ENTRIES;
    entries.reverse();
    entries.truncate(MAX_ENTRIES);
    Ok(LaravelLog {
        file: path.file_name().map(|n| n.to_string_lossy().into_owned()),
        path: Some(path.display().to_string()),
        size_bytes: size,
        truncated,
        entries,
    })
}

/// Empties a log file the user confirmed by name. The file itself stays.
pub fn clear(root: &Path, file: &str) -> Result<(), IpcError> {
    let path = files(root)
        .into_iter()
        .find(|p| p.file_name().is_some_and(|n| n == file))
        .ok_or_else(|| invalid("That log file isn't there any more."))?;
    std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)
        .map(|_| ())
        .map_err(|e| invalid(format!("Couldn't clear the log file: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOG: &str = "#9 the end of a cut-off trace\n\
        [2026-12-31 10:00:00] local.INFO: Started {\"id\":1}\n\
        [2026-12-31T10:00:01.123456+00:00] production.ERROR: Boom {\"exception\":\"[object] (Error: x)\n\
        [stacktrace]\n\
        #0 C:\\\\app\\\\x.php(3): y()\n\
        \"}\n";

    #[test]
    fn splits_a_log_into_entries_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read(dir.path()).unwrap().file.is_none());
        let logs = dir.path().join("storage").join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(logs.join("laravel.log"), LOG).unwrap();
        std::fs::write(logs.join("notes.txt"), "no").unwrap();
        let log = read(dir.path()).unwrap();
        assert_eq!(log.file.as_deref(), Some("laravel.log"));
        assert!(!log.truncated);
        assert_eq!(log.entries.len(), 2);
        assert_eq!(log.entries[0].level, "error");
        assert_eq!(log.entries[0].environment, "production");
        assert!(log.entries[0].details.contains("[stacktrace]"));
        assert_eq!(log.entries[1].message, "Started {\"id\":1}");
        assert!(log.entries[1].details.is_empty());
    }

    #[test]
    fn a_large_log_is_read_from_its_end() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("storage").join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let line = format!("[2026-12-31 10:00:00] local.DEBUG: {}\n", "ö".repeat(400));
        let mut text = line.repeat(3000);
        text.push_str("[2026-12-31 10:00:09] local.DEBUG: last\n");
        std::fs::write(logs.join("laravel.log"), &text).unwrap();
        let log = read(dir.path()).unwrap();
        assert!(log.truncated);
        assert_eq!(log.entries.len(), MAX_ENTRIES);
        assert_eq!(log.entries[0].message, "last");
    }

    #[test]
    fn clearing_empties_only_a_log_of_the_project() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("storage").join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(logs.join("laravel.log"), LOG).unwrap();
        std::fs::write(dir.path().join("other.log"), "keep").unwrap();
        for bad in ["..\\..\\other.log", "../../other.log", "missing.log", ""] {
            assert!(clear(dir.path(), bad).is_err(), "{bad}");
        }
        clear(dir.path(), "laravel.log").unwrap();
        assert_eq!(std::fs::read(logs.join("laravel.log")).unwrap(), b"");
        assert_eq!(
            std::fs::read(dir.path().join("other.log")).unwrap(),
            b"keep"
        );
        assert!(read(dir.path()).unwrap().entries.is_empty());
    }
}
