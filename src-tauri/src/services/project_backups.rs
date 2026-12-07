//! Project restore points (ADR 0022): a copy of the project folder plus logical backups of
//! the databases the user picks, taken together and restored together.
//!
//! Create: database dumps (servers started if needed) → copy of the folder into
//! `<root>\backups\projects\<project>\<time>\files` → record. Any failure removes what this
//! run made, so a half-made restore point never appears.
//!
//! Restore is all or nothing, and never deletes the current state:
//! 1. each database is replaced (an automatic backup of it is taken first);
//! 2. the project folder is moved aside to `<folder>.before-restore-<time>` (kept) and the
//!    copy is put in its place.
//!
//! If any step fails, the steps before it are undone: the folder is moved back and the
//! databases are reloaded from their automatic backups (or dropped if they were new).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::databases::{DatabaseService, Engine, Replaced, check_db_name};
use super::journal::{Journal, ProgressSink};
use super::supervisor::behavior::{Failure, failure};
use crate::error::{ErrorCode, IpcError};
use crate::persistence::backups::BackupRecord;
use crate::persistence::operations::{EventLevel, NewOperation};
use crate::persistence::project_backups::{self as repo, NewProjectBackup, ProjectBackup};
use crate::persistence::{Database, DbError, projects};
use crate::security::paths as pathpolicy;
use crate::state::DataPaths;

/// Folders left out when "skip dependencies" is chosen: `node_modules` anywhere, `vendor` at
/// the top. They can be reinstalled from the lock files, and pnpm's are full of links.
const DEPENDENCY_DIRS: [&str; 2] = ["node_modules", "vendor"];
const MAX_NAME: usize = 80;

fn db_fail(e: DbError) -> Failure {
    let i = IpcError::from(e);
    failure(i.code, i.message)
}

fn invalid(msg: impl Into<String>) -> Failure {
    failure(ErrorCode::ValidationError, msg)
}

fn io_fail(context: &str, e: impl std::fmt::Display) -> Failure {
    failure(ErrorCode::Internal, format!("{context}: {e}"))
}

fn stamp() -> String {
    chrono::Local::now().format("%Y%m%d-%H%M%S").to_string()
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseChoice {
    pub service_id: String,
    pub database: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateRestorePoint {
    pub project_id: String,
    /// Label; a dated default is used when empty.
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub databases: Vec<DatabaseChoice>,
    /// Leave out `node_modules` and `vendor` (they're kept as they are on restore).
    #[serde(default)]
    pub skip_dependencies: bool,
}

/// A database server shown in the Create restore point form.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseOption {
    pub service_id: String,
    pub service_name: String,
    pub engine: Engine,
    pub running: bool,
    /// The project uses this server (chosen in its services).
    pub used_by_project: bool,
    /// Its databases, when it's running.
    pub databases: Vec<String>,
    /// Why its databases can't be included, if they can't.
    pub unavailable: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestorePointView {
    #[serde(flatten)]
    pub backup: ProjectBackup,
    /// The copied files are still there.
    pub files_present: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestorePreview {
    pub restore_point: ProjectBackup,
    pub project_folder: String,
    /// Plain-language list of what happens, in order.
    pub effects: Vec<String>,
    /// Why it can't run, if it can't.
    pub blocked: Option<String>,
}

#[derive(Debug, Default)]
struct CopyStats {
    files: u64,
    bytes: u64,
}

/// Whether `rel` (relative to the project folder) is a left-out dependency folder.
fn is_dependency_dir(rel: &Path) -> bool {
    let name = rel.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    let [anywhere, top] = DEPENDENCY_DIRS;
    name.eq_ignore_ascii_case(anywhere)
        || (rel.components().count() == 1 && name.eq_ignore_ascii_case(top))
}

/// Walks the project folder the way the copy will, calling `f` for each file. Links
/// (symbolic links and junctions) are refused: following one could copy, and later replace,
/// something outside the project.
fn walk(
    root: &Path,
    rel: &Path,
    skip_dependencies: bool,
    f: &mut dyn FnMut(&Path, &Path, bool) -> Result<(), Failure>,
) -> Result<(), Failure> {
    let dir = root.join(rel);
    let entries = std::fs::read_dir(&dir)
        .map_err(|e| io_fail(&format!("Could not read {}", dir.display()), e))?;
    for entry in entries {
        let entry = entry.map_err(|e| io_fail("Could not read the project folder", e))?;
        let child = rel.join(entry.file_name());
        let kind = entry
            .file_type()
            .map_err(|e| io_fail("Could not read the project folder", e))?;
        if kind.is_dir() && skip_dependencies && is_dependency_dir(&child) {
            continue;
        }
        if kind.is_symlink() {
            return Err(invalid(format!(
                "{} is a link (a symbolic link or junction). Devluma doesn't copy links, so it can't make this restore point{}.",
                root.join(&child).display(),
                if skip_dependencies {
                    ""
                } else {
                    "; leaving out node_modules and vendor may help"
                }
            )));
        }
        if kind.is_dir() {
            f(&entry.path(), &child, true)?;
            walk(root, &child, skip_dependencies, f)?;
        } else {
            f(&entry.path(), &child, false)?;
        }
    }
    Ok(())
}

/// Copies a folder tree written by `walk` (no links in it); returns files and bytes.
fn copy_files(from: &Path, to: &Path) -> std::io::Result<CopyStats> {
    let mut stats = CopyStats::default();
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let dest = to.join(entry.file_name());
        if kind.is_symlink() {
            return Err(std::io::Error::other(format!(
                "{} is a link; restore points never contain links",
                entry.path().display()
            )));
        } else if kind.is_dir() {
            let s = copy_files(&entry.path(), &dest)?;
            stats.files += s.files;
            stats.bytes += s.bytes;
        } else {
            stats.bytes += std::fs::copy(entry.path(), dest)?;
            stats.files += 1;
        }
    }
    Ok(stats)
}

/// Renames a folder, retrying briefly (antivirus and indexers hold files for a moment).
fn rename_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut last = None;
    for _ in 0..5 {
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) => last = Some(e),
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("rename failed")))
}

/// Dependency folders in `aside` (the folder as it was) to carry into the restored folder.
fn dependency_dirs(root: &Path, rel: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root.join(rel)) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if !kind.is_dir() || kind.is_symlink() {
            continue;
        }
        let child = rel.join(entry.file_name());
        if is_dependency_dir(&child) {
            out.push(child);
        } else {
            dependency_dirs(root, &child, out);
        }
    }
}

pub struct ProjectBackupService {
    db: Arc<Database>,
    paths: DataPaths,
    databases: Arc<DatabaseService>,
    progress: Arc<dyn ProgressSink>,
}

impl ProjectBackupService {
    pub fn new(
        db: Arc<Database>,
        paths: DataPaths,
        databases: Arc<DatabaseService>,
        progress: Arc<dyn ProgressSink>,
    ) -> Arc<Self> {
        Arc::new(Self {
            db,
            paths,
            databases,
            progress,
        })
    }

    fn backups_root(&self) -> PathBuf {
        self.paths.backups.join("projects")
    }

    pub fn list(&self, project_id: &str) -> Result<Vec<RestorePointView>, Failure> {
        let all = self
            .db
            .read(|c| repo::list_for_project(c, project_id))
            .map_err(db_fail)?;
        Ok(all
            .into_iter()
            .map(|b| RestorePointView {
                files_present: Path::new(&b.path).join("files").is_dir(),
                backup: b,
            })
            .collect())
    }

    /// Database servers for the form: the project's own first, then the others.
    pub fn database_options(&self, project_id: &str) -> Result<Vec<DatabaseOption>, Failure> {
        let chosen = self
            .db
            .read(|c| projects::service_ids(c, project_id))
            .map_err(db_fail)?;
        let mut out: Vec<DatabaseOption> = self
            .databases
            .list()?
            .into_iter()
            .map(|s| {
                let running = s.observed_state == "running";
                let (databases, unavailable) = if !s.logical_backups {
                    (
                        Vec::new(),
                        Some("MongoDB can't be included: it only has data folder snapshots (Databases page).".to_owned()),
                    )
                } else if !running {
                    (Vec::new(), Some(format!("Start {} to choose its databases.", s.name)))
                } else {
                    match self.databases.databases(&s.service_id) {
                        Ok(d) => (d, None),
                        Err(f) => (Vec::new(), Some(f.message)),
                    }
                };
                DatabaseOption {
                    used_by_project: chosen.contains(&s.service_id),
                    service_id: s.service_id,
                    service_name: s.name,
                    engine: s.engine,
                    running,
                    databases,
                    unavailable,
                }
            })
            .collect();
        out.sort_by_key(|o| !o.used_by_project);
        Ok(out)
    }

    /// Checks the request; returns the project and the label to use.
    fn check_create(
        &self,
        req: &CreateRestorePoint,
    ) -> Result<(projects::Project, String), Failure> {
        let project = self
            .db
            .read(|c| projects::get(c, &req.project_id))
            .map_err(db_fail)?;
        let root = PathBuf::from(&project.root_path);
        if !root.is_dir() {
            return Err(invalid(format!(
                "The project folder {} doesn't exist.",
                root.display()
            )));
        }
        // A restore point must never be copied into itself.
        if pathpolicy::ensure_within(&root, &self.backups_root()).is_ok() {
            return Err(invalid(
                "Devluma's backups folder is inside this project folder, so it can't be copied.",
            ));
        }
        let name = req.name.trim();
        if name.chars().count() > MAX_NAME {
            return Err(invalid(format!(
                "Use at most {MAX_NAME} characters for the name."
            )));
        }
        if name.chars().any(char::is_control) {
            return Err(invalid("The name can't contain control characters."));
        }
        let mut seen = Vec::new();
        for d in &req.databases {
            check_db_name(&d.database)?;
            if seen.contains(&d) {
                return Err(invalid(format!("{} is chosen twice.", d.database)));
            }
            seen.push(d);
        }
        let label = if name.is_empty() {
            format!(
                "Restore point {}",
                chrono::Local::now().format("%Y-%m-%d %H:%M")
            )
        } else {
            name.to_owned()
        };
        Ok((project, label))
    }

    /// Starts the journaled `create_restore_point` operation; returns its id.
    pub fn create(
        self: &Arc<Self>,
        req: CreateRestorePoint,
    ) -> Result<(String, tauri::async_runtime::JoinHandle<()>), IpcError> {
        let ipc = |f: Failure| IpcError::new(f.code, f.message, true);
        let (project, label) = self.check_create(&req).map_err(ipc)?;
        let journal = Journal::new(&self.db, self.progress.as_ref());
        let op = journal.start(&NewOperation {
            operation_type: "create_restore_point",
            target_type: Some("project"),
            target_id: Some(&project.id),
        })?;
        let (me, op_id) = (Arc::clone(self), op.id.clone());
        let handle = tauri::async_runtime::spawn_blocking(move || {
            let journal = Journal::new(&me.db, me.progress.as_ref());
            let _ = journal.running(&op_id);
            let _ = match me.do_create(&op_id, &project, &label, &req) {
                Ok(_) => journal.succeed(&op_id).map(|_| ()),
                Err(f) => journal.fail(&op_id, f.code, &f.message).map(|_| ()),
            };
        });
        Ok((op.id, handle))
    }

    fn do_create(
        &self,
        op: &str,
        project: &projects::Project,
        label: &str,
        req: &CreateRestorePoint,
    ) -> Result<ProjectBackup, Failure> {
        let journal = Journal::new(&self.db, self.progress.as_ref());
        let dir = self.backups_root().join(&project.id).join(stamp());
        let mut dumps: Vec<BackupRecord> = Vec::new();
        let result = (|| {
            // 1. Databases (servers started if they're stopped).
            for d in &req.databases {
                let _ = journal.progress(
                    op,
                    &format!("Backing up the database {}", d.database),
                    None,
                    None,
                );
                self.databases.ensure_running(&d.service_id)?;
                let note = format!("Restore point \"{label}\" of {}", project.name);
                dumps.push(
                    self.databases
                        .backup_within(&d.service_id, &d.database, &note, op)?,
                );
            }
            // 2. Files: count first (also finds links before anything is copied), then copy.
            let root = PathBuf::from(&project.root_path);
            let mut total: i64 = 0;
            walk(
                &root,
                Path::new(""),
                req.skip_dependencies,
                &mut |_, _, is_dir| {
                    if !is_dir {
                        total += 1;
                    }
                    Ok(())
                },
            )?;
            let files = dir.join("files");
            let mut stats = CopyStats::default();
            walk(
                &root,
                Path::new(""),
                req.skip_dependencies,
                &mut |src, rel, is_dir| {
                    let dest = files.join(rel);
                    if is_dir {
                        // Empty folders are part of the project too.
                        return std::fs::create_dir_all(&dest)
                            .map_err(|e| io_fail("Could not create the restore point", e));
                    }
                    if let Some(parent) = dest.parent() {
                        std::fs::create_dir_all(parent)
                            .map_err(|e| io_fail("Could not create the restore point", e))?;
                    }
                    stats.bytes += std::fs::copy(src, &dest)
                        .map_err(|e| io_fail(&format!("Could not copy {}", src.display()), e))?;
                    stats.files += 1;
                    if stats.files % 200 == 0 {
                        let _ = journal.progress(
                            op,
                            "Copying the project folder",
                            Some(i64::try_from(stats.files).unwrap_or(i64::MAX)),
                            Some(total),
                        );
                    }
                    Ok(())
                },
            )?;
            std::fs::create_dir_all(&files)
                .map_err(|e| io_fail("Could not create the restore point", e))?;
            let path = dir.display().to_string();
            let ids: Vec<String> = dumps.iter().map(|d| d.id.clone()).collect();
            self.db
                .write(|c| {
                    repo::insert(
                        c,
                        &NewProjectBackup {
                            project_id: &project.id,
                            project_name: &project.name,
                            name: label,
                            path: &path,
                            file_count: stats.files,
                            size_bytes: stats.bytes
                                + dumps
                                    .iter()
                                    .map(|d| u64::try_from(d.size_bytes).unwrap_or(0))
                                    .sum::<u64>(),
                            skipped_dependencies: req.skip_dependencies,
                            operation_id: Some(op),
                            database_backup_ids: &ids,
                        },
                    )
                })
                .map_err(db_fail)
        })();
        if result.is_err() {
            // Remove only what this run made.
            let _ = std::fs::remove_dir_all(&dir);
            for d in &dumps {
                let _ = std::fs::remove_file(&d.path);
                let _ = self
                    .db
                    .write(|c| crate::persistence::backups::delete(c, &d.id));
            }
        }
        result
    }

    /// The sibling folder the current project folder is moved to.
    fn aside_for(root: &Path) -> PathBuf {
        PathBuf::from(format!("{}.before-restore-{}", root.display(), stamp()))
    }

    pub fn preview_restore(&self, restore_point_id: &str) -> Result<RestorePreview, Failure> {
        let point = self
            .db
            .read(|c| repo::get(c, restore_point_id))
            .map_err(db_fail)?;
        let project = self
            .db
            .read(|c| projects::get(c, &point.project_id))
            .map_err(|_| invalid("The project of this restore point isn't in Devluma any more."))?;
        let root = PathBuf::from(&project.root_path);
        let mut blocked = None;
        let mut effects = Vec::new();
        if !Path::new(&point.path).join("files").is_dir() {
            blocked = Some(format!(
                "The restore point's files ({}) no longer exist.",
                point.path
            ));
        }
        for d in &point.databases {
            let name = d.database_name.clone().unwrap_or_default();
            if !Path::new(&d.path).is_file() {
                blocked.get_or_insert_with(|| {
                    format!("The backup of {name} ({}) no longer exists.", d.path)
                });
                continue;
            }
            let Some(service_id) = &d.service_instance_id else {
                blocked.get_or_insert_with(|| {
                    format!("The backup of {name} isn't linked to a database service.")
                });
                continue;
            };
            match self.databases.database_exists(service_id, &name) {
                Err(_) => {
                    blocked.get_or_insert_with(|| {
                        format!("{}, which {name} was backed up from, isn't in Devluma any more.", d.service_name)
                    });
                }
                Ok(None) => {
                    effects.push(format!("{} is started.", d.service_name));
                    effects.push(format!(
                        "The database {name} on {} is replaced by the backup (if it exists, it's backed up automatically first).",
                        d.service_name
                    ));
                }
                Ok(Some(true)) => effects.push(format!(
                    "The database {name} on {} is replaced by the backup. It's backed up automatically first.",
                    d.service_name
                )),
                Ok(Some(false)) => effects.push(format!(
                    "The database {name} is created on {} from the backup.",
                    d.service_name
                )),
            }
        }
        if root.exists() {
            effects.push(format!(
                "The current project folder is moved to {} and kept; Devluma never deletes it.",
                Self::aside_for(&root).display()
            ));
        }
        effects.push(format!(
            "The project folder as it was on {} is put back at {}.",
            point.created_at,
            root.display()
        ));
        if point.skipped_dependencies {
            effects.push(
                "node_modules and vendor aren't in this restore point: the current ones are kept. Run composer install or npm install if your lock files changed."
                    .into(),
            );
        }
        effects.push(
            "If any step fails, everything is put back as it is now. Devluma's settings for the project (sites, runtimes, services) don't change."
                .into(),
        );
        Ok(RestorePreview {
            restore_point: point,
            project_folder: root.display().to_string(),
            effects,
            blocked,
        })
    }

    /// Starts the journaled `restore_restore_point` operation; refused unless `confirm`.
    pub fn restore(
        self: &Arc<Self>,
        restore_point_id: &str,
        confirm: bool,
    ) -> Result<(String, tauri::async_runtime::JoinHandle<()>), IpcError> {
        let ipc = |f: Failure| IpcError::new(f.code, f.message, true);
        let preview = self.preview_restore(restore_point_id).map_err(ipc)?;
        if let Some(b) = &preview.blocked {
            return Err(IpcError::new(ErrorCode::ValidationError, b.clone(), true));
        }
        if !confirm {
            return Err(IpcError::new(
                ErrorCode::ValidationError,
                "Restoring replaces the project folder and databases. Review the preview and confirm.",
                true,
            ));
        }
        let journal = Journal::new(&self.db, self.progress.as_ref());
        let op = journal.start(&NewOperation {
            operation_type: "restore_restore_point",
            target_type: Some("project"),
            target_id: Some(&preview.restore_point.project_id),
        })?;
        let (me, op_id) = (Arc::clone(self), op.id.clone());
        let handle = tauri::async_runtime::spawn_blocking(move || {
            let journal = Journal::new(&me.db, me.progress.as_ref());
            let _ = journal.running(&op_id);
            let _ = match me.do_restore(&op_id, &preview) {
                Ok(()) => journal.succeed(&op_id).map(|_| ()),
                Err(f) => journal.fail(&op_id, f.code, &f.message).map(|_| ()),
            };
        });
        Ok((op.id, handle))
    }

    /// Undoes database replacements, newest first; returns what couldn't be undone.
    fn undo_databases(&self, replaced: &[Replaced]) -> Vec<String> {
        replaced
            .iter()
            .rev()
            .filter_map(|r| {
                self.databases.undo_replace(r).err().map(|f| {
                    format!(
                        "{} couldn't be put back ({}){}.",
                        r.database,
                        f.message,
                        r.safety
                            .as_ref()
                            .map(|s| format!("; its automatic backup is {}", s.path))
                            .unwrap_or_default()
                    )
                })
            })
            .collect()
    }

    fn fail_undone(&self, f: Failure, replaced: &[Replaced], files_note: &str) -> Failure {
        let problems = self.undo_databases(replaced);
        let mut message = format!("{} {files_note}", f.message);
        if !replaced.is_empty() {
            if problems.is_empty() {
                message.push_str(" The databases were put back as they were.");
            } else {
                message.push(' ');
                message.push_str(&problems.join(" "));
            }
        }
        failure(f.code, message.trim().to_owned())
    }

    fn do_restore(&self, op: &str, preview: &RestorePreview) -> Result<(), Failure> {
        let journal = Journal::new(&self.db, self.progress.as_ref());
        let point = &preview.restore_point;
        let root = PathBuf::from(&preview.project_folder);

        // 1. Databases.
        let mut replaced: Vec<Replaced> = Vec::new();
        for d in &point.databases {
            let name = d.database_name.clone().unwrap_or_default();
            let _ = journal.progress(op, &format!("Restoring the database {name}"), None, None);
            let step = d
                .service_instance_id
                .as_deref()
                .ok_or_else(|| invalid("A database backup isn't linked to a service."))
                .and_then(|id| self.databases.ensure_running(id))
                .and_then(|()| self.databases.replace_within(d, &journal, op));
            match step {
                Ok(r) => replaced.push(r),
                Err(f) => {
                    return Err(self.fail_undone(
                        f,
                        &replaced,
                        "The project folder wasn't changed.",
                    ));
                }
            }
        }

        // 2. Files: move the current folder aside (kept), then copy the restore point in.
        let aside = Self::aside_for(&root);
        let had_folder = root.exists();
        if had_folder {
            let _ = journal.progress(op, "Moving the current project folder aside", None, None);
            if let Err(e) = rename_dir(&root, &aside) {
                return Err(self.fail_undone(
                    failure(
                        ErrorCode::PermissionDenied,
                        format!(
                            "Could not move the project folder aside ({e}). Close programs that use it (editors, terminals, dev servers) and try again."
                        ),
                    ),
                    &replaced,
                    "The project folder wasn't changed.",
                ));
            }
            let _ = journal.event(
                op,
                EventLevel::Info,
                &format!("The previous project folder is kept at {}", aside.display()),
                &serde_json::json!({ "path": aside.display().to_string() }),
            );
        }
        let _ = journal.progress(op, "Copying the project folder back", None, None);
        if let Err(e) = copy_files(&Path::new(&point.path).join("files"), &root) {
            // Only Devluma's partial copy is removed; the original comes back.
            let _ = std::fs::remove_dir_all(&root);
            let back = if had_folder {
                rename_dir(&aside, &root)
            } else {
                Ok(())
            };
            let note = match back {
                Ok(()) => "The project folder was put back as it was.".to_owned(),
                Err(e2) => format!(
                    "Moving the project folder back also failed ({e2}); it's at {}.",
                    aside.display()
                ),
            };
            return Err(self.fail_undone(
                io_fail("Could not copy the restore point's files", e),
                &replaced,
                &note,
            ));
        }

        // 3. Left-out dependency folders: carry the current ones over.
        if point.skipped_dependencies && had_folder {
            let mut deps = Vec::new();
            dependency_dirs(&aside, Path::new(""), &mut deps);
            for rel in deps {
                let dest = root.join(&rel);
                if dest.exists() {
                    continue;
                }
                if let Some(parent) = dest.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                if let Err(e) = rename_dir(&aside.join(&rel), &dest) {
                    let _ = journal.event(
                        op,
                        EventLevel::Warn,
                        &format!(
                            "{} stayed in {} ({e}); move it back or reinstall the dependencies.",
                            rel.display(),
                            aside.display()
                        ),
                        &serde_json::json!({}),
                    );
                }
            }
        }
        Ok(())
    }

    /// Deletes a restore point: its copied files and the database backups taken with it.
    /// Only files inside Devluma's backups folder are removed.
    pub fn delete(&self, restore_point_id: &str) -> Result<(), Failure> {
        let point = self
            .db
            .read(|c| repo::get(c, restore_point_id))
            .map_err(db_fail)?;
        let journal = Journal::new(&self.db, self.progress.as_ref());
        let op = journal
            .start(&NewOperation {
                operation_type: "delete_restore_point",
                target_type: Some("project"),
                target_id: Some(&point.project_id),
            })
            .map_err(db_fail)?;
        let _ = journal.running(&op.id);
        let result = (|| {
            let removed = self
                .db
                .write(|c| repo::delete(c, restore_point_id))
                .map_err(db_fail)?;
            let mut problems = Vec::new();
            let inside = |base: &Path, p: &Path| pathpolicy::ensure_within(base, p).is_ok();
            let dir = PathBuf::from(&point.path);
            if dir.exists() {
                if inside(&self.backups_root(), &dir) {
                    if let Err(e) = std::fs::remove_dir_all(&dir) {
                        problems.push(format!("{} ({e})", dir.display()));
                    }
                } else {
                    problems.push(format!(
                        "{} (outside Devluma's backups folder)",
                        dir.display()
                    ));
                }
            }
            for d in removed {
                let file = PathBuf::from(&d.path);
                if !file.exists() {
                    continue;
                }
                if inside(&self.paths.backups.join("databases"), &file) {
                    if let Err(e) = std::fs::remove_file(&file) {
                        problems.push(format!("{} ({e})", file.display()));
                    }
                } else {
                    problems.push(format!(
                        "{} (outside Devluma's backups folder)",
                        file.display()
                    ));
                }
            }
            if problems.is_empty() {
                Ok(())
            } else {
                Err(failure(
                    ErrorCode::Internal,
                    format!(
                        "The restore point was removed, but these files weren't deleted: {}.",
                        problems.join(", ")
                    ),
                ))
            }
        })();
        match &result {
            Ok(()) => {
                let _ = journal.succeed(&op.id);
            }
            Err(f) => {
                let _ = journal.fail(&op.id, f.code, &f.message);
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::operation::OperationStatus;
    use crate::persistence::operations as ops;
    use crate::services::journal::test_support::RecordingSink;
    use crate::services::supervisor::{ServiceStatus, StateSink, Supervisor};

    struct NoStates;
    impl StateSink for NoStates {
        fn emit_state(&self, _: &ServiceStatus) {}
    }

    struct Env {
        _dir: tempfile::TempDir,
        db: Arc<Database>,
        paths: DataPaths,
        svc: Arc<ProjectBackupService>,
        project: projects::Project,
    }

    fn env() -> Env {
        let dir = tempfile::tempdir().unwrap();
        let paths = DataPaths::under(&dir.path().join("Devluma"));
        paths.create_all().unwrap();
        let db = Arc::new(crate::persistence::test_support::db());
        let sink: Arc<dyn ProgressSink> = Arc::new(RecordingSink::default());
        let sup = Supervisor::new(
            Arc::clone(&db),
            Arc::new(crate::services::catalog::load()),
            paths.clone(),
            Arc::clone(&sink),
            Arc::new(NoStates),
        );
        let dbs = DatabaseService::new(Arc::clone(&db), paths.clone(), sup, Arc::clone(&sink));
        let svc = ProjectBackupService::new(Arc::clone(&db), paths.clone(), dbs, sink);
        let root = paths.www.join("shop");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("vendor").join("pkg")).unwrap();
        std::fs::create_dir_all(root.join("web").join("node_modules").join("x")).unwrap();
        std::fs::write(root.join("index.php"), "v1").unwrap();
        std::fs::write(root.join("src").join("app.php"), "app v1").unwrap();
        std::fs::write(root.join("vendor").join("pkg").join("lib.php"), "lib v1").unwrap();
        std::fs::write(
            root.join("web").join("node_modules").join("x").join("i.js"),
            "dep v1",
        )
        .unwrap();
        let project = crate::services::projects::create(&db, &paths, "Shop", "shop", &[]).unwrap();
        Env {
            _dir: dir,
            db,
            paths,
            svc,
            project,
        }
    }

    async fn run(
        env: &Env,
        started: (String, tauri::async_runtime::JoinHandle<()>),
    ) -> ops::Operation {
        started.1.await.unwrap();
        env.db.read(|c| ops::get(c, &started.0)).unwrap()
    }

    fn create(env: &Env, name: &str, skip: bool) -> (String, tauri::async_runtime::JoinHandle<()>) {
        env.svc
            .create(CreateRestorePoint {
                project_id: env.project.id.clone(),
                name: name.into(),
                databases: vec![],
                skip_dependencies: skip,
            })
            .unwrap()
    }

    fn junction(link: &Path, target: &Path) {
        let system = std::env::var("SystemRoot").unwrap();
        let out = std::process::Command::new(format!(r"{system}\System32\cmd.exe"))
            .args(["/d", "/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .unwrap();
        assert!(out.status.success());
    }

    fn read(p: PathBuf) -> String {
        std::fs::read_to_string(p).unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn restores_the_folder_and_keeps_the_current_one() {
        let env = env();
        let root = PathBuf::from(&env.project.root_path);
        let op = run(&env, create(&env, "  Before upgrade ", false)).await;
        assert_eq!(
            op.status,
            OperationStatus::Succeeded,
            "{:?}",
            op.safe_error_message
        );
        let points = env.svc.list(&env.project.id).unwrap();
        assert_eq!(points.len(), 1);
        assert_eq!(points[0].backup.name, "Before upgrade");
        assert_eq!(points[0].backup.file_count, 4);
        assert!(points[0].files_present);

        // The user breaks things.
        std::fs::write(root.join("index.php"), "broken").unwrap();
        std::fs::remove_file(root.join("src").join("app.php")).unwrap();
        std::fs::write(root.join("new.txt"), "added later").unwrap();

        let preview = env.svc.preview_restore(&points[0].backup.id).unwrap();
        assert!(preview.blocked.is_none());
        assert!(
            preview
                .effects
                .iter()
                .any(|e| e.contains("moved to") && e.contains("kept"))
        );
        assert!(
            env.svc.restore(&points[0].backup.id, false).is_err(),
            "needs confirmation"
        );

        let op = run(&env, env.svc.restore(&points[0].backup.id, true).unwrap()).await;
        assert_eq!(
            op.status,
            OperationStatus::Succeeded,
            "{:?}",
            op.safe_error_message
        );
        assert_eq!(read(root.join("index.php")), "v1");
        assert_eq!(read(root.join("src").join("app.php")), "app v1");
        assert!(!root.join("new.txt").exists());
        // The folder as it was before the restore is kept next to it.
        let aside: Vec<_> = std::fs::read_dir(&env.paths.www)
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("shop.before-restore-")
            })
            .collect();
        assert_eq!(aside.len(), 1);
        assert_eq!(read(aside[0].path().join("new.txt")), "added later");
        assert_eq!(read(aside[0].path().join("index.php")), "broken");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn left_out_dependencies_are_carried_over_on_restore() {
        let env = env();
        let root = PathBuf::from(&env.project.root_path);
        let op = run(&env, create(&env, "", true)).await;
        assert_eq!(
            op.status,
            OperationStatus::Succeeded,
            "{:?}",
            op.safe_error_message
        );
        let point = env.svc.list(&env.project.id).unwrap().remove(0);
        assert!(point.backup.name.starts_with("Restore point "));
        assert_eq!(
            point.backup.file_count, 2,
            "vendor and node_modules left out"
        );
        let files = PathBuf::from(&point.backup.path).join("files");
        assert!(!files.join("vendor").exists() && !files.join("web").join("node_modules").exists());

        std::fs::write(root.join("vendor").join("pkg").join("lib.php"), "lib v2").unwrap();
        std::fs::write(root.join("index.php"), "v2").unwrap();
        let op = run(&env, env.svc.restore(&point.backup.id, true).unwrap()).await;
        assert_eq!(
            op.status,
            OperationStatus::Succeeded,
            "{:?}",
            op.safe_error_message
        );
        assert_eq!(read(root.join("index.php")), "v1");
        // The current dependencies stay as they are.
        assert_eq!(
            read(root.join("vendor").join("pkg").join("lib.php")),
            "lib v2"
        );
        assert_eq!(
            read(root.join("web").join("node_modules").join("x").join("i.js")),
            "dep v1"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_restore_puts_the_folder_back() {
        let env = env();
        let root = PathBuf::from(&env.project.root_path);
        run(&env, create(&env, "x", false)).await;
        let point = env.svc.list(&env.project.id).unwrap().remove(0);
        std::fs::write(root.join("index.php"), "current").unwrap();
        // A file that can't be copied: replace one in the restore point with a folder link.
        let files = PathBuf::from(&point.backup.path).join("files");
        std::fs::remove_dir_all(files.join("src")).unwrap();
        std::fs::create_dir_all(env.paths.root.join("elsewhere")).unwrap();
        junction(&files.join("src"), &env.paths.root.join("elsewhere"));
        let op = run(&env, env.svc.restore(&point.backup.id, true).unwrap()).await;
        assert_eq!(op.status, OperationStatus::Failed);
        assert!(
            op.safe_error_message
                .as_deref()
                .unwrap_or_default()
                .contains("put back as it was"),
            "{:?}",
            op.safe_error_message
        );
        assert_eq!(read(root.join("index.php")), "current");
        assert!(
            !std::fs::read_dir(&env.paths.www)
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().contains("before-restore"))
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn links_in_the_project_are_refused_and_nothing_is_left_behind() {
        let env = env();
        let root = PathBuf::from(&env.project.root_path);
        let target = env.paths.root.join("outside");
        std::fs::create_dir_all(&target).unwrap();
        let link = root.join("linked");
        junction(&link, &target);
        assert!(link.exists());
        let op = run(&env, create(&env, "x", false)).await;
        assert_eq!(op.status, OperationStatus::Failed);
        assert!(op.safe_error_message.unwrap().contains("is a link"));
        assert!(env.svc.list(&env.project.id).unwrap().is_empty());
        let made = env.paths.backups.join("projects").join(&env.project.id);
        assert!(!made.exists() || std::fs::read_dir(&made).unwrap().next().is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn deleting_removes_the_files() {
        let env = env();
        run(&env, create(&env, "x", false)).await;
        let point = env.svc.list(&env.project.id).unwrap().remove(0);
        env.svc.delete(&point.backup.id).unwrap();
        assert!(env.svc.list(&env.project.id).unwrap().is_empty());
        assert!(!Path::new(&point.backup.path).exists());
    }

    #[test]
    fn dependency_folders_are_node_modules_anywhere_and_vendor_at_the_top() {
        assert!(is_dependency_dir(Path::new("node_modules")));
        assert!(is_dependency_dir(Path::new(r"packages\web\node_modules")));
        assert!(is_dependency_dir(Path::new("vendor")));
        assert!(!is_dependency_dir(Path::new(r"public\vendor")));
        assert!(!is_dependency_dir(Path::new("src")));
        assert_eq!(DEPENDENCY_DIRS.len(), 2);
    }

    #[test]
    fn names_are_checked() {
        let env = env();
        let req = |name: &str, dbs: Vec<DatabaseChoice>| CreateRestorePoint {
            project_id: env.project.id.clone(),
            name: name.into(),
            databases: dbs,
            skip_dependencies: false,
        };
        assert!(env.svc.check_create(&req(&"x".repeat(81), vec![])).is_err());
        assert!(env.svc.check_create(&req("a\u{7}b", vec![])).is_err());
        let bad_db = DatabaseChoice {
            service_id: "s".into(),
            database: "x; DROP".into(),
        };
        assert!(env.svc.check_create(&req("ok", vec![bad_db])).is_err());
        assert!(env.svc.check_create(&req("ok", vec![])).is_ok());
    }
}

#[cfg(test)]
mod live {
    use super::*;
    use crate::domain::operation::OperationStatus;
    use crate::persistence::operations as ops;
    use crate::services::journal::test_support::RecordingSink;
    use crate::services::supervisor::tests::{LiveEnv, free_port};

    async fn finish(
        db: &Database,
        started: (String, tauri::async_runtime::JoinHandle<()>),
    ) -> ops::Operation {
        started.1.await.unwrap();
        db.read(|c| ops::get(c, &started.0)).unwrap()
    }

    /// `cargo test live_restore_point -- --ignored` (MariaDB, ~100 MB; use DEVLUMA_LIVE_CACHE):
    /// folder + database restored together; a stopped server is started for the restore; a
    /// restore whose file step fails puts the database back too.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "uses the network and real services"]
    async fn live_restore_point_with_mariadb() {
        let env = LiveEnv::install(&[("mariadb", "11.8.9")]).await;
        let id = env.create("mariadb", "db", free_port(), None).await;
        env.start(&id).await;
        let sink: Arc<dyn ProgressSink> = Arc::new(RecordingSink::default());
        let dbs = DatabaseService::new(
            Arc::clone(&env.db),
            env.paths.clone(),
            Arc::clone(&env.sup),
            Arc::clone(&sink),
        );
        let svc = ProjectBackupService::new(
            Arc::clone(&env.db),
            env.paths.clone(),
            Arc::clone(&dbs),
            sink,
        );
        let sql = |db: Option<&str>, q: &str| dbs.sql_for_tests(&id, db, q).unwrap();
        sql(None, "CREATE DATABASE shop");
        sql(Some("shop"), "CREATE TABLE notes (body VARCHAR(50))");
        sql(Some("shop"), "INSERT INTO notes VALUES ('original')");
        let notes = || sql(Some("shop"), "SELECT body FROM notes ORDER BY body");

        std::fs::create_dir_all(env.paths.www.join("shop")).unwrap();
        let root = env.paths.www.join("shop");
        std::fs::write(root.join("index.php"), "v1").unwrap();
        let project =
            crate::services::projects::create(&env.db, &env.paths, "Shop", "shop", &[]).unwrap();
        let options = svc.database_options(&project.id).unwrap();
        assert!(
            options[0].databases.contains(&"shop".to_owned()),
            "{options:?}"
        );

        let create = |name: &str| {
            svc.create(CreateRestorePoint {
                project_id: project.id.clone(),
                name: name.into(),
                databases: vec![DatabaseChoice {
                    service_id: id.clone(),
                    database: "shop".into(),
                }],
                skip_dependencies: false,
            })
            .unwrap()
        };
        let op = finish(&env.db, create("first")).await;
        assert_eq!(
            op.status,
            OperationStatus::Succeeded,
            "{:?}",
            op.safe_error_message
        );
        let first = svc.list(&project.id).unwrap().remove(0);
        assert_eq!(first.backup.databases.len(), 1);

        // Change both, stop the server: restoring starts it and brings both back.
        sql(Some("shop"), "UPDATE notes SET body = 'changed'");
        std::fs::write(root.join("index.php"), "v2").unwrap();
        env.stop_cleanly(&id, true).await;
        let preview = svc.preview_restore(&first.backup.id).unwrap();
        assert!(
            preview.effects.iter().any(|e| e.contains("is started")),
            "{:?}",
            preview.effects
        );
        let op = finish(&env.db, svc.restore(&first.backup.id, true).unwrap()).await;
        assert_eq!(
            op.status,
            OperationStatus::Succeeded,
            "{:?}",
            op.safe_error_message
        );
        assert_eq!(notes(), ["original"]);
        assert_eq!(
            std::fs::read_to_string(root.join("index.php")).unwrap(),
            "v1"
        );

        // A restore whose files can't be copied leaves the database as it is now.
        let op = finish(&env.db, create("second")).await;
        assert_eq!(
            op.status,
            OperationStatus::Succeeded,
            "{:?}",
            op.safe_error_message
        );
        let second = svc.list(&project.id).unwrap().remove(0);
        assert_eq!(second.backup.name, "second");
        let files = PathBuf::from(&second.backup.path).join("files");
        std::fs::remove_file(files.join("index.php")).unwrap();
        std::fs::create_dir_all(env.paths.root.join("elsewhere")).unwrap();
        let system = std::env::var("SystemRoot").unwrap();
        assert!(
            std::process::Command::new(format!(r"{system}\System32\cmd.exe"))
                .args(["/d", "/c", "mklink", "/J"])
                .arg(files.join("index.php"))
                .arg(env.paths.root.join("elsewhere"))
                .output()
                .unwrap()
                .status
                .success()
        );
        sql(Some("shop"), "UPDATE notes SET body = 'now'");
        let op = finish(&env.db, svc.restore(&second.backup.id, true).unwrap()).await;
        assert_eq!(op.status, OperationStatus::Failed);
        let msg = op.safe_error_message.unwrap();
        assert!(msg.contains("databases were put back"), "{msg}");
        assert_eq!(notes(), ["now"]);
        assert_eq!(
            std::fs::read_to_string(root.join("index.php")).unwrap(),
            "v1"
        );

        // Deleting removes the restore point's dump too.
        let dump = PathBuf::from(&first.backup.databases[0].path);
        assert!(dump.is_file());
        svc.delete(&first.backup.id).unwrap();
        assert!(!dump.exists());
        env.stop_cleanly(&id, true).await;
    }
}
