//! Isolated git worktrees for subagents that edit in parallel (chat `Task` batches).
//!
//! The user's checkout, including uncommitted and untracked (not ignored) files, is
//! captured as a commit through a temporary index, so the user's index, branch and
//! files are untouched. Each writer gets a detached worktree of that commit outside
//! the repository. When the batch ends, each writer's changes become a commit on top
//! of the snapshot and are applied to the checkout one after another. A change that
//! no longer applies (another writer touched the same lines) is kept on a branch
//! `nova/<session>/<agent>` for the user to merge, and nothing of it is applied.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// What became of one writer's changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeOutcome {
    /// It changed nothing.
    Unchanged,
    /// Applied to the checkout; the changed paths.
    Applied(Vec<String>),
    /// Did not apply cleanly; kept on this branch.
    Kept { branch: String, reason: String },
}

pub struct Snapshot {
    repo: PathBuf,
    base: String,
    dir: PathBuf,
    session: String,
}

/// One writer's worktree.
pub struct Lane {
    pub path: PathBuf,
    label: String,
}

async fn git(
    cwd: &Path,
    args: &[&str],
    env: &[(&str, &Path)],
    stdin: Option<&[u8]>,
) -> Result<String, String> {
    let mut cmd = Command::new("git");
    cmd.args([
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.quotepath=off",
        "-c",
        "core.hooksPath=",
        "-c",
        "user.name=Nova",
        "-c",
        "user.email=nova@localhost",
    ])
    .args(args)
    .current_dir(cwd)
    .env("GIT_TERMINAL_PROMPT", "0")
    .stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
    for (name, value) in env {
        cmd.env(name, value);
    }
    let mut child = cmd.spawn().map_err(|e| format!("git: {e}"))?;
    if let (Some(data), Some(mut pipe)) = (stdin, child.stdin.take()) {
        pipe.write_all(data)
            .await
            .map_err(|e| format!("git: {e}"))?;
    }
    let out = child
        .wait_with_output()
        .await
        .map_err(|e| format!("git: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        Err(format!(
            "git {}: {}",
            args.first().unwrap_or(&""),
            err.lines().next().unwrap_or("failed")
        ))
    }
}

/// Branch-safe form of a label (`general#3` -> `general-3`).
fn slug(label: &str) -> String {
    label
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

impl Snapshot {
    /// Capture `repo`'s working state. `dir` (outside the repository) holds the
    /// worktrees. `None` when `repo` is not the top of a git work tree.
    pub async fn take(repo: &Path, dir: &Path, session: &str) -> Result<Option<Self>, String> {
        let Ok(top) = git(repo, &["rev-parse", "--show-toplevel"], &[], None).await else {
            return Ok(None);
        };
        let top = std::fs::canonicalize(&top).map_err(|e| e.to_string())?;
        let repo_real = std::fs::canonicalize(repo).map_err(|e| e.to_string())?;
        if top != repo_real {
            return Ok(None); // A subdirectory: merging back would be ambiguous.
        }
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let dir = std::fs::canonicalize(dir).map_err(|e| e.to_string())?;
        if dir.starts_with(&repo_real) {
            return Err("worktree directory must be outside the repository".into());
        }
        let index = dir.join(format!(".snapshot-{}.index", uuid::Uuid::new_v4()));
        let env = [("GIT_INDEX_FILE", index.as_path())];
        let head = git(repo, &["rev-parse", "--verify", "-q", "HEAD"], &[], None)
            .await
            .ok();
        let result = async {
            if head.is_some() {
                git(repo, &["read-tree", "HEAD"], &env, None).await?;
            }
            git(repo, &["add", "-A"], &env, None).await?;
            let tree = git(repo, &["write-tree"], &env, None).await?;
            let mut args = vec![
                "commit-tree",
                tree.as_str(),
                "-m",
                "nova: parallel snapshot",
            ];
            if let Some(head) = &head {
                args.extend(["-p", head.as_str()]);
            }
            git(repo, &args, &[], None).await
        }
        .await;
        let _ = std::fs::remove_file(&index);
        Ok(Some(Self {
            repo: repo_real,
            base: result?,
            dir,
            session: session.chars().take(8).collect(),
        }))
    }

    /// A detached worktree of the snapshot for `label`.
    pub async fn lane(&self, label: &str) -> Result<Lane, String> {
        let path = self.dir.join(slug(label));
        if path.exists() {
            let _ = git(
                &self.repo,
                &["worktree", "remove", "--force", &path.to_string_lossy()],
                &[],
                None,
            )
            .await;
            let _ = std::fs::remove_dir_all(&path);
        }
        git(
            &self.repo,
            &[
                "worktree",
                "add",
                "--detach",
                "-q",
                &path.to_string_lossy(),
                &self.base,
            ],
            &[],
            None,
        )
        .await?;
        let path = std::fs::canonicalize(&path).map_err(|e| e.to_string())?;
        Ok(Lane {
            path,
            label: label.to_owned(),
        })
    }

    /// Commit the lane's changes, apply them to the checkout, then remove the lane.
    pub async fn merge(&self, lane: Lane) -> Result<MergeOutcome, String> {
        let outcome = self.merge_inner(&lane).await;
        self.drop_lane(lane).await;
        outcome
    }

    async fn merge_inner(&self, lane: &Lane) -> Result<MergeOutcome, String> {
        git(&lane.path, &["add", "-A"], &[], None).await?;
        let tree = git(&lane.path, &["write-tree"], &[], None).await?;
        let base_tree = git(
            &lane.path,
            &["rev-parse", &format!("{}^{{tree}}", self.base)],
            &[],
            None,
        )
        .await?;
        if tree == base_tree {
            return Ok(MergeOutcome::Unchanged);
        }
        let message = format!("nova: changes by {}", lane.label);
        let commit = git(
            &lane.path,
            &["commit-tree", &tree, "-p", &self.base, "-m", &message],
            &[],
            None,
        )
        .await?;
        let names = git(
            &self.repo,
            &["diff", "--name-only", &self.base, &commit],
            &[],
            None,
        )
        .await?;
        let paths: Vec<String> = names.lines().map(str::to_owned).collect();
        let patch = git(
            &self.repo,
            &["diff", "--binary", "--full-index", &self.base, &commit],
            &[],
            None,
        )
        .await?;
        let mut patch = patch.into_bytes();
        patch.push(b'\n');
        let check = git(
            &self.repo,
            &["apply", "--check", "--whitespace=nowarn", "-"],
            &[],
            Some(&patch),
        )
        .await;
        let applied = match check {
            Ok(_) => {
                git(
                    &self.repo,
                    &["apply", "--whitespace=nowarn", "-"],
                    &[],
                    Some(&patch),
                )
                .await
            }
            Err(e) => Err(e),
        };
        match applied {
            Ok(_) => Ok(MergeOutcome::Applied(paths)),
            Err(reason) => {
                let branch = format!("nova/{}/{}", self.session, slug(&lane.label));
                git(&self.repo, &["branch", "-f", &branch, &commit], &[], None).await?;
                Ok(MergeOutcome::Kept { branch, reason })
            }
        }
    }

    /// Remove a lane without merging (the writer could not start).
    pub async fn drop_lane(&self, lane: Lane) {
        let _ = git(
            &self.repo,
            &[
                "worktree",
                "remove",
                "--force",
                &lane.path.to_string_lossy(),
            ],
            &[],
            None,
        )
        .await;
        let _ = std::fs::remove_dir_all(&lane.path);
    }

    /// Forget removed lanes in git's worktree list.
    pub async fn finish(&self) {
        let _ = git(&self.repo, &["worktree", "prune"], &[], None).await;
        let _ = std::fs::remove_dir(&self.dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(cwd: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?}");
    }

    #[tokio::test]
    async fn parallel_lanes_merge_back_and_conflicts_are_kept_on_a_branch() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        sh(&repo, &["init", "-q"]);
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        std::fs::write(repo.join("shared.txt"), "base\n").unwrap();
        sh(&repo, &["add", "-A"]);
        sh(&repo, &["commit", "-qm", "init"]);
        // Uncommitted and untracked work is part of the snapshot; the index is untouched.
        std::fs::write(repo.join("a.txt"), "one\nuncommitted\n").unwrap();
        std::fs::write(repo.join("new.txt"), "untracked\n").unwrap();
        let snap = Snapshot::take(&repo, &dir.path().join("lanes"), "session1")
            .await
            .unwrap()
            .unwrap();
        let first = snap.lane("general#1").await.unwrap();
        let second = snap.lane("general#2").await.unwrap();
        let idle = snap.lane("explore#3").await.unwrap();
        assert_eq!(
            std::fs::read_to_string(first.path.join("new.txt")).unwrap(),
            "untracked\n"
        );
        std::fs::write(first.path.join("b.txt"), "from first\n").unwrap();
        std::fs::write(first.path.join("shared.txt"), "first\n").unwrap();
        std::fs::write(second.path.join("shared.txt"), "second\n").unwrap();
        assert_eq!(
            snap.merge(first).await.unwrap(),
            MergeOutcome::Applied(vec!["b.txt".into(), "shared.txt".into()])
        );
        let kept = snap.merge(second).await.unwrap();
        assert!(
            matches!(&kept, MergeOutcome::Kept { branch, .. } if branch == "nova/session1/general-2"),
            "{kept:?}"
        );
        assert_eq!(snap.merge(idle).await.unwrap(), MergeOutcome::Unchanged);
        snap.finish().await;
        assert_eq!(
            std::fs::read_to_string(repo.join("b.txt")).unwrap(),
            "from first\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("shared.txt")).unwrap(),
            "first\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("a.txt")).unwrap(),
            "one\nuncommitted\n"
        );
        let staged = std::process::Command::new("git")
            .args(["diff", "--cached", "--name-only"])
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(staged.stdout.is_empty(), "the user's index is untouched");
        let list = std::process::Command::new("git")
            .args(["worktree", "list"])
            .current_dir(&repo)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&list.stdout).lines().count(), 1);
    }

    #[tokio::test]
    async fn a_directory_that_is_not_a_repository_top_has_no_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            Snapshot::take(dir.path(), &dir.path().join("../lanes-x"), "s")
                .await
                .unwrap()
                .is_none()
        );
    }
}
