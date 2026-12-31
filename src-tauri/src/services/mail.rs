//! Reads the mail caught by a running Mailpit service, through its HTTP API (v1) on
//! 127.0.0.1. Messages stay in Mailpit; Devluma keeps no copy.

use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::domain::adapter::AdapterId;
use crate::error::{ErrorCode, IpcError};
use crate::persistence::{Database, services};

/// Newest messages shown (and the most one delete can cover).
const LIST: usize = 500;
const MAX_ANSWER: usize = 64 * 1024 * 1024;
/// Pictures put into the HTML view, in total.
const MAX_INLINE: usize = 8 * 1024 * 1024;
const MAX_RAW: usize = 1024 * 1024;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MailSummary {
    pub id: String,
    pub from: String,
    /// Everyone it was sent to: To, Cc and Bcc.
    pub to: Vec<String>,
    pub subject: String,
    pub snippet: String,
    pub received_at: String,
    pub read: bool,
    pub attachments: u64,
    /// The user name the app signed in to SMTP with, which tells apps apart.
    pub inbox: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MailList {
    /// Messages in Mailpit; `messages` has at most the newest 500.
    pub total: u64,
    pub messages: Vec<MailSummary>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MailAttachment {
    pub part_id: String,
    pub file_name: String,
    pub content_type: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MailMessage {
    /// Untrusted: shown only in a sandboxed frame.
    pub html: String,
    pub text: String,
    /// Headers and source as sent, cut after 1 MB.
    pub raw: String,
    pub attachments: Vec<MailAttachment>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct Address {
    name: String,
    address: String,
}

impl Address {
    fn show(&self) -> String {
        if self.name.is_empty() {
            self.address.clone()
        } else {
            format!("{} <{}>", self.name, self.address)
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct Summary {
    #[serde(rename = "ID")]
    id: String,
    from: Option<Address>,
    to: Option<Vec<Address>>,
    cc: Option<Vec<Address>>,
    /// Also recipients the message's headers don't name.
    bcc: Option<Vec<Address>>,
    subject: String,
    snippet: String,
    created: String,
    read: bool,
    attachments: u64,
    username: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Summaries {
    total: u64,
    messages: Option<Vec<Summary>>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct Part {
    #[serde(rename = "PartID")]
    part_id: String,
    file_name: String,
    content_type: String,
    #[serde(rename = "ContentID")]
    content_id: String,
    size: u64,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct Message {
    #[serde(rename = "HTML")]
    html: String,
    text: String,
    attachments: Option<Vec<Part>>,
    inline: Option<Vec<Part>>,
}

fn invalid(msg: impl Into<String>) -> IpcError {
    IpcError::new(ErrorCode::ValidationError, msg, true)
}

/// Ids become part of the request path.
fn check_id(id: &str) -> Result<&str, IpcError> {
    let ok = !id.is_empty()
        && id.len() <= 64
        && id != "."
        && id != ".."
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    ok.then_some(id)
        .ok_or_else(|| invalid("That isn't a message id."))
}

/// Mailpit's API of one running service.
pub struct Mailpit {
    base: String,
    client: reqwest::Client,
}

impl Mailpit {
    /// Blocking (reads the database).
    pub fn of_service(db: &Database, service_id: &str) -> Result<Self, IpcError> {
        let svc = db.read(|c| services::get(c, service_id))?;
        if svc.lifecycle_adapter != AdapterId::Mailpit.as_str() {
            return Err(invalid("That service doesn't catch mail."));
        }
        if !svc.observed_state.is_live() {
            return Err(invalid("Start this mail service to read its messages."));
        }
        let port = svc
            .admin_port
            .and_then(|p| u16::try_from(p).ok())
            .ok_or_else(IpcError::internal)?;
        Self::at(port)
    }

    fn at(port: u16) -> Result<Self, IpcError> {
        Ok(Self {
            base: format!("http://127.0.0.1:{port}/api/v1"),
            client: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(15))
                .build()
                .map_err(|_| IpcError::internal())?,
        })
    }

    async fn send(&self, req: reqwest::RequestBuilder) -> Result<Vec<u8>, IpcError> {
        let fail =
            |e: reqwest::Error| invalid(format!("Couldn't reach Mailpit: {}", e.without_url()));
        let mut r = req.send().await.map_err(fail)?;
        if r.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(invalid("That message isn't in Mailpit any more."));
        }
        if !r.status().is_success() {
            return Err(invalid(format!(
                "Mailpit answered HTTP {}.",
                r.status().as_u16()
            )));
        }
        let mut body = Vec::new();
        while let Some(chunk) = r.chunk().await.map_err(fail)? {
            body.extend_from_slice(&chunk);
            if body.len() > MAX_ANSWER {
                return Err(invalid(
                    "That message is too large to show here. Open it in Mailpit.",
                ));
            }
        }
        Ok(body)
    }

    async fn get(&self, path: &str) -> Result<Vec<u8>, IpcError> {
        self.send(self.client.get(format!("{}{path}", self.base)))
            .await
    }

    async fn json<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T, IpcError> {
        serde_json::from_slice(&self.get(path).await?)
            .map_err(|_| invalid("Mailpit's answer wasn't understood."))
    }

    pub async fn list(&self) -> Result<MailList, IpcError> {
        let all: Summaries = self.json(&format!("/messages?limit={LIST}")).await?;
        Ok(MailList {
            total: all.total,
            messages: all
                .messages
                .unwrap_or_default()
                .into_iter()
                .map(|m| MailSummary {
                    from: m.from.unwrap_or_default().show(),
                    to: m
                        .to
                        .iter()
                        .chain(&m.cc)
                        .chain(&m.bcc)
                        .flatten()
                        .map(Address::show)
                        .collect(),
                    id: m.id,
                    subject: m.subject,
                    snippet: m.snippet,
                    received_at: m.created,
                    read: m.read,
                    attachments: m.attachments,
                    inbox: (!m.username.is_empty()).then_some(m.username),
                })
                .collect(),
        })
    }

    /// Opening a message marks it as read in Mailpit.
    pub async fn message(&self, id: &str) -> Result<MailMessage, IpcError> {
        let id = check_id(id)?;
        let m: Message = self.json(&format!("/message/{id}")).await?;
        let mut raw = self.get(&format!("/message/{id}/raw")).await?;
        raw.truncate(MAX_RAW);
        let mut html = m.html;
        let mut room = MAX_INLINE;
        for p in m.inline.iter().flatten() {
            let size = usize::try_from(p.size).unwrap_or(usize::MAX);
            let cid = format!("cid:{}", p.content_id);
            if p.content_id.is_empty()
                || !is_picture(&p.content_type)
                || size > room
                || !html.contains(&cid)
                || check_id(&p.part_id).is_err()
            {
                continue;
            }
            room -= size;
            let bytes = self
                .get(&format!("/message/{id}/part/{}", p.part_id))
                .await?;
            let data = base64::engine::general_purpose::STANDARD.encode(bytes);
            html = html.replace(&cid, &format!("data:{};base64,{data}", p.content_type));
        }
        Ok(MailMessage {
            html,
            text: m.text,
            raw: String::from_utf8_lossy(&raw).into_owned(),
            attachments: m
                .attachments
                .into_iter()
                .chain(m.inline)
                .flatten()
                .map(|p| MailAttachment {
                    part_id: p.part_id,
                    file_name: p.file_name,
                    content_type: p.content_type,
                    size_bytes: p.size,
                })
                .collect(),
        })
    }

    /// Deletes exactly these messages. Mailpit reads an empty list as "everything", so that
    /// is refused.
    pub async fn delete(&self, ids: &[String]) -> Result<(), IpcError> {
        if ids.is_empty() || ids.len() > LIST {
            return Err(invalid("Choose the messages to delete."));
        }
        for id in ids {
            check_id(id)?;
        }
        let body: Value = serde_json::json!({ "IDs": ids });
        self.send(
            self.client
                .delete(format!("{}/messages", self.base))
                .header("Content-Type", "application/json")
                .body(body.to_string()),
        )
        .await
        .map(|_| ())
    }

    /// Saves an attachment into `folder` under a new name; nothing is overwritten or opened.
    pub async fn save_attachment(
        &self,
        id: &str,
        part_id: &str,
        folder: &Path,
    ) -> Result<PathBuf, IpcError> {
        let (id, part_id) = (check_id(id)?, check_id(part_id)?);
        let m: Message = self.json(&format!("/message/{id}")).await?;
        let part = m
            .attachments
            .into_iter()
            .chain(m.inline)
            .flatten()
            .find(|p| p.part_id == part_id)
            .ok_or_else(|| invalid("That message has no such attachment."))?;
        let bytes = self.get(&format!("/message/{id}/part/{part_id}")).await?;
        save_new(folder, &file_name(&part.file_name), &bytes)
            .map_err(|e| invalid(format!("Couldn't save the attachment: {e}")))
    }
}

/// SVG is left out: it's a document, not just a picture.
fn is_picture(content_type: &str) -> bool {
    matches!(
        content_type,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    )
}

/// The name comes from the message, so it's reduced to a plain Windows file name.
fn file_name(name: &str) -> String {
    let clean: String = name
        .chars()
        .map(|c| match c {
            '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .take(120)
        .collect();
    let clean = clean.trim_matches([' ', '.']);
    let stem = clean.split('.').next().unwrap_or("").trim().to_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.chars().count() == 4 && (stem.starts_with("COM") || stem.starts_with("LPT")));
    if clean.is_empty() {
        "attachment".into()
    } else if reserved {
        format!("_{clean}")
    } else {
        clean.to_owned()
    }
}

fn save_new(folder: &Path, name: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
    use std::io::Write;
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, format!(".{e}")),
        _ => (name, String::new()),
    };
    for n in 1..1000 {
        let path = folder.join(if n == 1 {
            name.to_owned()
        } else {
            format!("{stem} ({n}){ext}")
        });
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut f) => return f.write_all(bytes).map(|()| path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(std::io::ErrorKind::AlreadyExists.into())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn attachment_names_are_plain_file_names() {
        for (given, wanted) in [
            ("invoice.pdf", "invoice.pdf"),
            ("..\\..\\x.exe", "_.._x.exe"),
            ("C:/Windows/x", "C__Windows_x"),
            ("con.txt", "_con.txt"),
            ("LPT1", "_LPT1"),
            ("a\u{0}b. ", "a_b"),
            ("...", "attachment"),
            ("", "attachment"),
        ] {
            assert_eq!(file_name(given), wanted, "{given:?}");
        }
        let dir = tempfile::tempdir().unwrap();
        let a = save_new(dir.path(), "x.pdf", b"1").unwrap();
        let b = save_new(dir.path(), "x.pdf", b"2").unwrap();
        assert_eq!(std::fs::read(a).unwrap(), b"1", "never overwritten");
        assert!(b.ends_with("x (2).pdf"));
    }

    #[tokio::test]
    async fn an_empty_delete_or_odd_id_never_reaches_mailpit() {
        // Port 1: a request would fail with "Couldn't reach Mailpit".
        let m = Mailpit::at(1).unwrap();
        let bad = |e: IpcError| assert!(!e.message.contains("reach"), "{}", e.message);
        bad(m.delete(&[]).await.unwrap_err());
        bad(m.delete(&["a/b".into()]).await.unwrap_err());
        for id in ["", "..", "../messages", "a?b"] {
            bad(m.message(id).await.unwrap_err());
        }
        assert!(m.list().await.unwrap_err().message.contains("reach"));
    }

    /// Used by `live_mailpit_catches_mail`: one message with an inline picture and an
    /// attachment, one without, both from the SMTP user `user`.
    pub(crate) async fn check_real_mailpit(db: &Database, service_id: &str) {
        let m = Mailpit::of_service(db, service_id).unwrap();
        let list = m.list().await.unwrap();
        assert_eq!((list.total, list.messages.len()), (2, 2));
        let rich = list
            .messages
            .iter()
            .find(|x| x.subject == "With files")
            .unwrap();
        assert_eq!(rich.inbox.as_deref(), Some("user"));
        assert_eq!(rich.to, ["customer@example.com"]);
        let msg = m.message(&rich.id).await.unwrap();
        assert!(
            msg.html.contains("src=\"data:image/png;base64,iVBORw0KGgo"),
            "{}",
            msg.html
        );
        assert!(msg.raw.contains("Subject: With files"));
        let file = msg
            .attachments
            .iter()
            .find(|a| a.file_name == "note.txt")
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let saved = m
            .save_attachment(&rich.id, &file.part_id, dir.path())
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(saved).unwrap().trim(), "hello");
        m.delete(std::slice::from_ref(&rich.id)).await.unwrap();
        let left = m.list().await.unwrap();
        assert_eq!(left.total, 1, "only the chosen message is gone");
        assert_eq!(left.messages[0].subject, "Order shipped");
        assert!(m.message(&rich.id).await.is_err());
    }
}
