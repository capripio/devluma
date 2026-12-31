//! The `devluma` command and AI tools (ADR 0034): both talk to the running app over
//! 127.0.0.1 and can only call the actions listed in `actions::ACTIONS`, which go through the
//! same command handlers, checks and journal as the UI.
//!
//! The port and this run's random token are in `<root>\cli\endpoint.json`, readable only by
//! the current user. One connection carries one call: the token, then a JSON line, then a
//! JSON line back.

pub mod actions;
pub mod cli;
pub mod mcp;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::{AppHandle, Manager, Runtime};

use crate::security::redact;
use crate::state::{AppState, DataPaths};

pub const CLI_EXE: &str = "devluma-cli.exe";
const MAX_REQUEST: u64 = 256 * 1024;
const MAX_CONNECTIONS: usize = 16;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Endpoint {
    pub port: u16,
    pub token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Call {
    pub action: String,
    #[serde(default)]
    pub args: serde_json::Map<String, Value>,
    /// The caller's folder, which says which project it's about.
    #[serde(default)]
    pub cwd: Option<String>,
    /// An AI tool: only actions open to those.
    #[serde(default)]
    pub agent: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Reply {
    pub ok: bool,
    pub result: Value,
}

/// Holds the `devluma` command for Devluma's terminals, and the endpoint while it runs.
pub fn dir(paths: &DataPaths) -> PathBuf {
    paths.root.join("cli")
}

fn endpoint_file(dir: &Path) -> PathBuf {
    dir.join("endpoint.json")
}

pub fn read_endpoint(dir: &Path) -> Option<Endpoint> {
    serde_json::from_str(&std::fs::read_to_string(endpoint_file(dir)).ok()?).ok()
}

/// The command-line program next to `devluma.exe`.
pub fn cli_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?.with_file_name(CLI_EXE);
    exe.is_file().then_some(exe)
}

/// `devluma.cmd`, so that "devluma" in a terminal isn't the app itself.
fn write_shim(dir: &Path, exe: &Path) -> std::io::Result<()> {
    let root = dir.parent().unwrap_or(dir);
    // Relative inside the root: a moved folder keeps working.
    let target = match exe.strip_prefix(root) {
        Ok(rel) => format!("%~dp0..\\{}", rel.display()),
        Err(_) => exe.display().to_string().replace('%', "%%"),
    };
    std::fs::write(
        dir.join("devluma.cmd"),
        format!("@rem Written by Devluma.\r\n@\"{target}\" %*\r\n"),
    )
}

/// Starts answering the `devluma` command. Called once, by the real app only.
pub fn start<R: Runtime>(app: &AppHandle<R>) -> std::io::Result<()> {
    let folder = dir(&app.state::<AppState>().paths);
    std::fs::create_dir_all(&folder)?;
    if let Some(exe) = cli_exe() {
        write_shim(&folder, &exe)?;
    }
    let app = app.clone();
    let endpoint = listen(move |call| {
        tauri::async_runtime::block_on(actions::run(&app.state::<AppState>(), &call))
    })?;
    write_endpoint(&folder, &endpoint)
}

fn write_endpoint(dir: &Path, endpoint: &Endpoint) -> std::io::Result<()> {
    let path = endpoint_file(dir);
    // A new file, restricted before the token goes in.
    match std::fs::remove_file(&path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut f = std::fs::File::create_new(&path)?;
    crate::platform::acl::restrict_to_current_user(&path)?;
    f.write_all(serde_json::to_string(endpoint)?.as_bytes())
}

/// At exit: the `devluma` command then says that Devluma isn't running.
pub fn end(paths: &DataPaths) {
    let _ = std::fs::remove_file(endpoint_file(&dir(paths)));
}

type Handler = dyn Fn(Call) -> Result<Value, String> + Send + Sync;

/// Listens on a random loopback port with a new token.
fn listen(
    handler: impl Fn(Call) -> Result<Value, String> + Send + Sync + 'static,
) -> std::io::Result<Endpoint> {
    let mut secret = [0u8; 32];
    crate::platform::random::fill(&mut secret)?;
    let token = hex::encode(secret);
    redact::register_secret(&token);
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let endpoint = Endpoint {
        port: listener.local_addr()?.port(),
        token: token.clone(),
    };
    let handler: Arc<Handler> = Arc::new(handler);
    let open = Arc::new(AtomicUsize::new(0));
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            if open.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
                open.fetch_sub(1, Ordering::SeqCst);
                continue;
            }
            let (handler, open, token) = (Arc::clone(&handler), Arc::clone(&open), token.clone());
            std::thread::spawn(move || {
                let _ = serve(stream, &token, handler.as_ref());
                open.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });
    Ok(endpoint)
}

fn read_line(reader: &mut BufReader<TcpStream>, max: u64) -> std::io::Result<Vec<u8>> {
    let mut line = Vec::new();
    reader.by_ref().take(max).read_until(b'\n', &mut line)?;
    if line.pop() == Some(b'\n') {
        Ok(line)
    } else {
        Err(std::io::ErrorKind::UnexpectedEof.into())
    }
}

fn serve(stream: TcpStream, token: &str, handler: &Handler) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut out = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    if read_line(&mut reader, 256)? != token.as_bytes() {
        return Ok(());
    }
    let line = read_line(&mut reader, MAX_REQUEST)?;
    let result = match serde_json::from_slice::<Call>(&line) {
        Ok(call) => {
            // Lines Devluma writes itself, such as `DB_PASSWORD=`; there is no secret in them.
            let own_text = call.action == "env";
            handler(call).map(|v| if own_text { v } else { redacted(v) })
        }
        Err(_) => Err("The request wasn't understood.".into()),
    };
    let reply = match result {
        Ok(result) => Reply { ok: true, result },
        Err(m) => Reply {
            ok: false,
            result: redacted(Value::String(m)),
        },
    };
    let mut text = serde_json::to_string(&reply)?;
    text.push('\n');
    out.write_all(text.as_bytes())
}

fn redacted(v: Value) -> Value {
    match v {
        Value::String(s) => Value::String(redact::redact(&s).into_owned()),
        Value::Array(a) => Value::Array(a.into_iter().map(redacted).collect()),
        Value::Object(o) => Value::Object(o.into_iter().map(|(k, v)| (k, redacted(v))).collect()),
        other => other,
    }
}

/// The other side: sends one call to the running app. Blocking; actions can take minutes.
pub fn call(endpoint: &Endpoint, call: &Call) -> Result<Value, String> {
    const GONE: &str = "Devluma isn't running. Open it and try again.";
    let send = || -> std::io::Result<Vec<u8>> {
        let mut s = TcpStream::connect_timeout(
            &([127, 0, 0, 1], endpoint.port).into(),
            Duration::from_secs(3),
        )?;
        s.write_all(format!("{}\n{}\n", endpoint.token, serde_json::to_string(call)?).as_bytes())?;
        read_line(&mut BufReader::new(s), u64::MAX)
    };
    let line = send().map_err(|_| GONE.to_owned())?;
    let reply: Reply = serde_json::from_slice(&line)
        .map_err(|_| "Devluma's answer wasn't understood.".to_owned())?;
    if reply.ok {
        Ok(reply.result)
    } else {
        Err(reply
            .result
            .as_str()
            .unwrap_or("Something went wrong.")
            .to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(action: &str) -> Call {
        Call {
            action: action.into(),
            args: serde_json::Map::new(),
            cwd: None,
            agent: false,
        }
    }

    #[test]
    fn answers_only_callers_with_the_token() {
        let e = listen(|c| match c.action.as_str() {
            "fail" => Err("No.".into()),
            a => Ok(serde_json::json!({ "action": a, "note": "password=hunter22" })),
        })
        .unwrap();
        let ok = call(&e, &request("status")).unwrap();
        assert_eq!(ok["action"], "status");
        assert!(!ok.to_string().contains("hunter22"), "{ok}");
        assert_eq!(call(&e, &request("fail")).unwrap_err(), "No.");
        let env = call(&e, &request("env")).unwrap();
        assert_eq!(env["note"], "password=hunter22");
        let stranger = Endpoint {
            port: e.port,
            token: "0".repeat(64),
        };
        assert!(call(&stranger, &request("status")).is_err());
        // What a web page could make a browser send.
        let mut s = TcpStream::connect(("127.0.0.1", e.port)).unwrap();
        write!(s, "POST / HTTP/1.1\r\n\r\n{}\n{{}}\n", e.token).unwrap();
        let mut answer = String::new();
        let _ = s.read_to_string(&mut answer);
        assert!(answer.is_empty(), "{answer}");
    }

    #[test]
    fn the_endpoint_file_is_only_for_this_user() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_endpoint(dir.path()).is_none());
        let e = Endpoint {
            port: 5,
            token: "t".into(),
        };
        write_endpoint(dir.path(), &e).unwrap();
        write_endpoint(dir.path(), &e).unwrap();
        assert_eq!(read_endpoint(dir.path()).unwrap().port, 5);
        let file = endpoint_file(dir.path());
        assert_eq!(crate::platform::acl::dacl_entry_count(&file).unwrap(), 1);
    }

    #[test]
    fn the_shim_is_relative_inside_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let cli = dir.path().join("cli");
        std::fs::create_dir_all(&cli).unwrap();
        let text = || std::fs::read_to_string(cli.join("devluma.cmd")).unwrap();
        write_shim(&cli, &dir.path().join(CLI_EXE)).unwrap();
        assert!(text().contains(r#""%~dp0..\devluma-cli.exe" %*"#));
        write_shim(&cli, Path::new(r"D:\100%\devluma-cli.exe")).unwrap();
        assert!(text().contains(r#""D:\100%%\devluma-cli.exe" %*"#));
    }
}
