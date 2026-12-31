//! The user's own git, for worktrees (ADR 0037). Always `git.exe` with an argument array;
//! no prompts, no hooks, no network commands.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::platform::process::run_captured_env;
use crate::security::redact;

const READ: Duration = Duration::from_secs(20);
/// Checking out a large repository takes a while.
const CHECKOUT: Duration = Duration::from_secs(15 * 60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worktree {
    pub path: PathBuf,
    /// `None` when no branch is checked out (detached HEAD).
    pub branch: Option<String>,
    pub bare: bool,
}

pub struct Git {
    exe: PathBuf,
}

/// Git for Windows in its usual places, else the first `git.exe` on PATH.
fn locate() -> Option<PathBuf> {
    let known = [
        ("ProgramFiles", r"Git\cmd"),
        ("LOCALAPPDATA", r"Programs\Git\cmd"),
    ]
    .into_iter()
    .filter_map(|(var, sub)| Some(PathBuf::from(std::env::var_os(var)?).join(sub)));
    let path = std::env::var_os("PATH").unwrap_or_default();
    known
        .chain(std::env::split_paths(&path))
        .filter(|d| d.is_absolute())
        .map(|d| d.join("git.exe"))
        .find(|p| p.is_file())
}

impl Git {
    pub fn find() -> Option<Self> {
        locate().map(|exe| Self { exe })
    }

    fn run(&self, root: &Path, args: &[&str], timeout: Duration) -> Result<String, String> {
        let root = root.display().to_string();
        let mut all = vec![
            "-C",
            &root,
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.quotePath=false",
        ];
        all.extend_from_slice(args);
        let mut env: Vec<(String, String)> = ["USERPROFILE", "HOME", "APPDATA", "LOCALAPPDATA"]
            .into_iter()
            .filter_map(|k| Some((k.to_owned(), std::env::var(k).ok()?)))
            .collect();
        env.push(("GIT_TERMINAL_PROMPT".into(), "0".into()));
        env.push(("GCM_INTERACTIVE".into(), "never".into()));
        env.push(("LC_ALL".into(), "C.UTF-8".into()));
        let out = run_captured_env(&self.exe, &all, &env, timeout)
            .map_err(|e| format!("Couldn't run git: {e}"))?;
        if out.exit_code == Some(0) {
            return Ok(out.stdout);
        }
        let text: Vec<&str> = out
            .stderr
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with("Preparing worktree"))
            .take(6)
            .collect();
        Err(redact::redact(&text.join(" ")).into_owned())
    }

    /// All worktrees of the repository `root` belongs to, the main one first.
    pub fn worktrees(&self, root: &Path) -> Result<Vec<Worktree>, String> {
        self.run(root, &["worktree", "list", "--porcelain"], READ)
            .map(|t| parse_worktrees(&t))
    }

    /// Local branches, then branches that only exist on a remote (by their short name).
    pub fn branches(&self, root: &Path) -> Result<Vec<String>, String> {
        let text = self.run(
            root,
            &[
                "for-each-ref",
                "--sort=-committerdate",
                "--format=%(refname)",
                "refs/heads",
                "refs/remotes",
            ],
            READ,
        )?;
        Ok(parse_branches(&text))
    }

    pub fn valid_branch_name(&self, root: &Path, name: &str) -> bool {
        !name.starts_with('-')
            && self
                .run(root, &["check-ref-format", "--branch", name], READ)
                .is_ok()
    }

    /// Checks out `branch` in a new folder, creating it from the project's current commit
    /// when `create` is set.
    pub fn add(
        &self,
        root: &Path,
        folder: &Path,
        branch: &str,
        create: bool,
    ) -> Result<(), String> {
        let folder = folder.display().to_string();
        let args: Vec<&str> = if create {
            vec!["worktree", "add", "-b", branch, &folder]
        } else {
            vec!["worktree", "add", &folder, branch]
        };
        self.run(root, &args, CHECKOUT).map(|_| ())
    }

    /// Changed and new files that aren't committed (ignored ones don't count).
    pub fn changes(&self, folder: &Path) -> Result<usize, String> {
        self.run(folder, &["status", "--porcelain"], CHECKOUT)
            .map(|t| t.lines().filter(|l| !l.is_empty()).count())
    }

    /// Forgets a worktree whose folder is already gone.
    pub fn forget(&self, root: &Path, folder: &Path) -> Result<(), String> {
        let folder = folder.display().to_string();
        self.run(root, &["worktree", "remove", "--force", &folder], READ)
            .map(|_| ())
    }

    /// Deletes a branch created moments ago (undo).
    pub fn delete_new_branch(&self, root: &Path, branch: &str) -> Result<(), String> {
        self.run(root, &["branch", "-D", branch], READ).map(|_| ())
    }
}

fn parse_worktrees(text: &str) -> Vec<Worktree> {
    let mut out: Vec<Worktree> = Vec::new();
    for line in text.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            out.push(Worktree {
                path: PathBuf::from(p.replace('/', "\\")),
                branch: None,
                bare: false,
            });
        } else if let Some(w) = out.last_mut() {
            if let Some(b) = line.strip_prefix("branch refs/heads/") {
                w.branch = Some(b.to_owned());
            } else if line == "bare" {
                w.bare = true;
            }
        }
    }
    out
}

fn parse_branches(text: &str) -> Vec<String> {
    let mut out: Vec<String> = text
        .lines()
        .filter_map(|l| l.strip_prefix("refs/heads/"))
        .map(str::to_owned)
        .collect();
    for name in text
        .lines()
        .filter_map(|l| l.strip_prefix("refs/remotes/")?.split_once('/'))
        .map(|(_, name)| name)
        .filter(|n| *n != "HEAD")
    {
        if !out.iter().any(|b| b == name) {
            out.push(name.to_owned());
        }
    }
    out
}

/// Runs git for tests that need a repository.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    impl Git {
        pub fn raw(&self, root: &Path, args: &[&str]) -> String {
            let mut all = vec!["-c", "user.name=Test", "-c", "user.email=test@example.test"];
            all.extend_from_slice(args);
            self.run(root, &all, CHECKOUT).unwrap()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_worktrees_and_branches() {
        let w = parse_worktrees(
            "worktree D:/www/shop\nHEAD abc\nbranch refs/heads/main\n\n\
             worktree D:/www/shop-x\nHEAD abc\nbranch refs/heads/feature/x\n\n\
             worktree D:/www/old\nHEAD abc\ndetached\n",
        );
        assert_eq!(w.len(), 3);
        assert_eq!(w[1].path, PathBuf::from(r"D:\www\shop-x"));
        assert_eq!(w[1].branch.as_deref(), Some("feature/x"));
        assert_eq!(w[2].branch, None);
        assert_eq!(
            parse_branches(
                "refs/heads/main\nrefs/remotes/origin/HEAD\nrefs/remotes/origin/main\nrefs/remotes/origin/feature/y\n"
            ),
            ["main", "feature/y"]
        );
    }
}
