//! The `devluma` command: `devluma <action> [arguments] [--name value] [--json]`.

use std::path::PathBuf;

use serde_json::{Map, Value};

use super::actions::{self, ACTIONS, Action};
use super::{Call, Endpoint, mcp, read_endpoint};

fn shown(name: &str) -> String {
    name.replace('_', "-")
}

fn usage(a: &Action) -> String {
    let params: Vec<String> = a
        .params
        .iter()
        .map(|p| {
            if p.required {
                format!("<{}>", p.name)
            } else {
                format!("[--{} …]", p.name)
            }
        })
        .collect();
    format!("{} {}", shown(a.name), params.join(" "))
        .trim_end()
        .to_owned()
}

fn help() -> String {
    let mut out = format!(
        "Devluma {} command line. Devluma has to be open.\n\nUsage: devluma <command> [--json]\n\n",
        env!("CARGO_PKG_VERSION")
    );
    for (title, write) in [("Look", false), ("Change", true)] {
        out.push_str(&format!("{title}:\n"));
        for a in ACTIONS.iter().filter(|a| a.write == write) {
            out.push_str(&format!("  {}\n      {}\n", usage(a), a.help));
        }
        out.push('\n');
    }
    out.push_str("AI tools:\n  mcp\n      Runs the MCP server that Claude Code, Cursor and others start.\n\nMore: devluma help <command>\n");
    out
}

fn help_for(a: &Action) -> String {
    let mut out = format!("devluma {}\n{}\n", usage(a), a.help);
    for p in a.params {
        out.push_str(&format!("  {}: {}\n", p.name, p.help));
    }
    out
}

/// Required arguments by position, optional ones too once those are filled; any by name.
fn parse(a: &Action, args: &[String]) -> Result<(Map<String, Value>, bool), String> {
    let (mut out, mut json) = (Map::new(), false);
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let (name, value) = if arg == "--json" {
            json = true;
            continue;
        } else if let Some(name) = arg.strip_prefix("--") {
            let (name, value) = match name.split_once('=') {
                Some((n, v)) => (n, Some(v.to_owned())),
                None => (name, args.next().cloned()),
            };
            let p = a
                .params
                .iter()
                .find(|p| p.name == name)
                .ok_or_else(|| format!("There is no --{name}.\n\n{}", help_for(a)))?;
            (
                p.name,
                value.ok_or_else(|| format!("--{name} needs a value."))?,
            )
        } else {
            let p = a
                .params
                .iter()
                .find(|p| !out.contains_key(p.name))
                .ok_or_else(|| format!("Too many arguments.\n\n{}", help_for(a)))?;
            (p.name, arg.clone())
        };
        out.insert(name.to_owned(), Value::String(value));
    }
    if let Some(p) = a
        .params
        .iter()
        .find(|p| p.required && !out.contains_key(p.name))
    {
        return Err(format!("{} is missing.\n\n{}", p.name, help_for(a)));
    }
    Ok((out, json))
}

fn cell(v: &Value) -> String {
    match v {
        Value::Null => "-".into(),
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(cell).collect::<Vec<_>>().join(", "),
        other => other.to_string(),
    }
}

/// "webServerName" → "Web server name".
fn heading(key: &str) -> String {
    let mut out = String::new();
    for (i, c) in key.chars().enumerate() {
        if i == 0 {
            out.extend(c.to_uppercase());
        } else if c.is_uppercase() {
            out.push(' ');
            out.extend(c.to_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// What identifies a row comes first; the rest stays in alphabetical order.
fn rank(key: &str) -> usize {
    const FIRST: [&str; 9] = [
        "instanceName",
        "name",
        "domain",
        "package",
        "id",
        "time",
        "in",
        "kind",
        "level",
    ];
    FIRST.iter().position(|k| *k == key).unwrap_or(FIRST.len())
}

fn fields(o: &Map<String, Value>) -> Vec<(&String, &Value)> {
    let mut all: Vec<_> = o.iter().collect();
    all.sort_by_key(|(k, _)| rank(k));
    all
}

fn render(v: &Value) -> String {
    match v {
        Value::Array(a) if a.is_empty() => "Nothing to show.\n".into(),
        Value::Array(a) if a.iter().all(Value::is_object) => {
            let mut keys: Vec<&String> = Vec::new();
            for k in a.iter().filter_map(Value::as_object).flat_map(Map::keys) {
                if !keys.contains(&k) {
                    keys.push(k);
                }
            }
            keys.sort_by_key(|k| rank(k));
            let rows: Vec<Vec<String>> = a
                .iter()
                .map(|r| keys.iter().map(|k| cell(&r[k.as_str()])).collect())
                .collect();
            // Long or many-line values don't fit a table.
            if rows
                .iter()
                .flatten()
                .any(|c| c.contains('\n') || c.len() > 60)
            {
                return a.iter().map(render).collect::<Vec<_>>().join("\n");
            }
            let heads: Vec<String> = keys.iter().map(|k| heading(k)).collect();
            let widths: Vec<usize> = (0..keys.len())
                .map(|i| {
                    rows.iter()
                        .map(|r| r[i].chars().count())
                        .chain([heads[i].chars().count()])
                        .max()
                        .unwrap_or(0)
                })
                .collect();
            [&heads]
                .into_iter()
                .chain(&rows)
                .map(|r| {
                    let line: Vec<String> = r
                        .iter()
                        .zip(&widths)
                        .map(|(c, w)| format!("{c:<w$}", w = *w))
                        .collect();
                    line.join("  ").trim_end().to_owned() + "\n"
                })
                .collect()
        }
        Value::Array(a) => a.iter().map(|x| cell(x) + "\n").collect(),
        Value::Object(o) => fields(o)
            .into_iter()
            .map(|(k, v)| match v {
                Value::Array(a) if a.iter().any(Value::is_object) => {
                    let body = render(v).replace('\n', "\n  ");
                    format!("{}:\n  {}\n", heading(k), body.trim_end())
                }
                Value::Object(inner) => {
                    let parts: Vec<String> = inner
                        .iter()
                        .map(|(k, v)| format!("{k} {}", cell(v)))
                        .collect();
                    format!("{}: {}\n", heading(k), parts.join(", "))
                }
                Value::Array(a) if a.is_empty() => format!("{}: none\n", heading(k)),
                // Log lines and the like.
                Value::Array(a) if a.iter().any(|x| cell(x).len() > 40) => {
                    format!("{}:\n{}", heading(k), render(v))
                }
                _ => {
                    let c = cell(v);
                    let gap = if c.contains('\n') { "\n" } else { " " };
                    format!("{}:{gap}{c}\n", heading(k))
                }
            })
            .collect(),
        other => cell(other) + "\n",
    }
}

/// The running app of this copy of Devluma.
fn endpoint() -> Result<Endpoint, String> {
    let root: PathBuf = crate::services::storage::resolve(cfg!(debug_assertions)).root;
    read_endpoint(&root.join("cli"))
        .ok_or_else(|| "Devluma isn't running. Open it and try again.".into())
}

fn send(action: &str, args: Map<String, Value>, agent: bool) -> Result<Value, String> {
    super::call(
        &endpoint()?,
        &Call {
            action: action.to_owned(),
            args,
            cwd: std::env::current_dir()
                .ok()
                .map(|d| d.display().to_string()),
            agent,
        },
    )
}

/// Returns the exit code.
pub fn main(args: &[String]) -> i32 {
    let (first, rest) = args
        .split_first()
        .map_or(("help", &[][..]), |(f, r)| (f.as_str(), r));
    let result = match first {
        "help" | "--help" | "-h" | "/?" => {
            print!(
                "{}",
                rest.first()
                    .and_then(|n| actions::find(n))
                    .map_or_else(help, help_for)
            );
            return 0;
        }
        "--version" | "-V" => {
            println!("{}", env!("CARGO_PKG_VERSION"));
            return 0;
        }
        "mcp" => {
            let done = mcp::serve(
                std::io::stdin().lock(),
                std::io::stdout().lock(),
                &|n, a| send(n, a, true),
            );
            return i32::from(done.is_err());
        }
        name => actions::find(name)
            .ok_or_else(|| format!("There is no command {name}. See: devluma help"))
            .and_then(|a| {
                let (args, json) = parse(a, rest)?;
                let v = send(a.name, args, false)?;
                Ok(if json {
                    serde_json::to_string_pretty(&v).unwrap_or_default() + "\n"
                } else {
                    render(&v)
                })
            }),
    };
    match result {
        Ok(text) => {
            print!("{text}");
            0
        }
        Err(m) => {
            eprintln!("{m}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn args(a: &str) -> Vec<String> {
        a.split(' ').map(str::to_owned).collect()
    }

    #[test]
    fn arguments_go_by_position_or_name() {
        let a = actions::find("use").unwrap();
        let (m, js) = parse(a, &args("php 8.5 --scope global --json")).unwrap();
        assert_eq!(
            Value::Object(m),
            json!({"package":"php","version":"8.5","scope":"global"})
        );
        assert!(js);
        let (m, _) = parse(a, &args("--version=8.5 php")).unwrap();
        assert_eq!(
            (m["package"].clone(), m["version"].clone()),
            (json!("php"), json!("8.5"))
        );
        assert!(
            parse(a, &args("php"))
                .unwrap_err()
                .contains("version is missing")
        );
        assert!(
            parse(a, &args("php 8 --nope x"))
                .unwrap_err()
                .contains("no --nope")
        );
        assert!(
            parse(a, &args("php 8 project shop extra"))
                .unwrap_err()
                .contains("Too many")
        );
        assert!(
            parse(a, &args("php 8 --scope"))
                .unwrap_err()
                .contains("needs a value")
        );
    }

    #[test]
    fn shows_tables_and_details() {
        let t = render(&json!([{"instanceName":"web","port":80},{"instanceName":"db"}]));
        assert_eq!(
            t,
            "Instance name  Port\nweb            80\ndb             -\n"
        );
        let d = render(
            &json!({"name":"Shop","versions":{"php":"8.5.14"},"sites":[{"url":"x"}],"missing":[]}),
        );
        assert!(
            d.contains("Versions: php 8.5.14") && d.contains("Sites:\n  Url\n  x"),
            "{d}"
        );
        assert!(d.contains("Missing: none"));
        let long = "x".repeat(41);
        assert_eq!(
            render(&json!({"lines":[long, "b"]})),
            format!("Lines:\n{long}\nb\n")
        );
        assert!(help().contains("create-database <service> <name>"));
    }
}
