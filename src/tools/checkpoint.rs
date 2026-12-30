//! Checkpoints / Undo system for OpenShield
//!
//! Git-based checkpoints that save the working tree state before agent edits.
//! Users can manually save checkpoints with `/checkpoint`, undo with `/undo`,
//! and redo with `/redo`.
//!
//! Implementation uses git stash for lightweight snapshots and temp branches
//! for named checkpoints that need to persist across undo/redo.

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::process::Command;

/// Metadata for a single checkpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Checkpoint {
    pub name: String,
    pub created_at: DateTime<Utc>,
    /// Git stash ref (e.g. "stash@{0}") or temp branch name.
    pub git_ref: String,
    /// Whether this is a stash (true) or temp branch (false).
    pub is_stash: bool,
    /// Optional description.
    pub description: Option<String>,
}

impl Checkpoint {
    pub fn new(name: impl Into<String>, git_ref: impl Into<String>, is_stash: bool) -> Self {
        Self {
            name: name.into(),
            created_at: Utc::now(),
            git_ref: git_ref.into(),
            is_stash,
            description: None,
        }
    }
}

/// Per-session checkpoint stack with undo/redo support.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CheckpointStack {
    /// Checkpoints that can be undone (newest at end).
    pub undo_stack: Vec<Checkpoint>,
    /// Checkpoints that can be redone (newest at end).
    pub redo_stack: Vec<Checkpoint>,
    /// Session ID this stack belongs to.
    pub session_id: String,
}

impl CheckpointStack {
    pub fn new(session_id: impl Into<String>) -> Self {
        Self {
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            session_id: session_id.into(),
        }
    }

    /// Push a new checkpoint onto the undo stack, clearing redo.
    pub fn push(&mut self, checkpoint: Checkpoint) {
        self.undo_stack.push(checkpoint);
        self.redo_stack.clear();
    }

    /// Pop the latest checkpoint for undo.
    #[allow(dead_code)]
    pub fn pop_undo(&mut self) -> Option<Checkpoint> {
        self.undo_stack.pop()
    }

    /// Pop the latest checkpoint for redo.
    #[allow(dead_code)]
    pub fn pop_redo(&mut self) -> Option<Checkpoint> {
        self.redo_stack.pop()
    }

    /// Length of undo stack.
    #[allow(dead_code)]
    pub fn undo_len(&self) -> usize {
        self.undo_stack.len()
    }

    /// Length of redo stack.
    #[allow(dead_code)]
    pub fn redo_len(&self) -> usize {
        self.redo_stack.len()
    }

    /// Peek at the top undo checkpoint without removing.
    #[allow(dead_code)]
    pub fn peek_undo(&self) -> Option<&Checkpoint> {
        self.undo_stack.last()
    }

    /// Undo: pop from undo, restore via git, push to redo.
    pub fn undo(&mut self) -> Result<String> {
        let cp = self
            .undo_stack
            .pop()
            .ok_or_else(|| anyhow::anyhow!("No checkpoints to undo"))?;
        restore_checkpoint(&cp)?;
        self.redo_stack.push(cp.clone());
        Ok(cp.name)
    }

    /// Redo: pop from redo, restore via git, push back to undo.
    pub fn redo(&mut self) -> Result<String> {
        let cp = self
            .redo_stack
            .pop()
            .ok_or_else(|| anyhow::anyhow!("No checkpoints to redo"))?;
        restore_checkpoint(&cp)?;
        self.undo_stack.push(cp.clone());
        Ok(cp.name)
    }

    /// Save a new checkpoint: create via git, push to undo, clear redo.
    pub fn save(&mut self, name: &str) -> Result<()> {
        let cp = save_checkpoint(name)?;
        self.undo_stack.push(cp);
        self.redo_stack.clear();
        Ok(())
    }

    /// Push a checkpoint onto the redo stack.
    pub fn push_redo(&mut self, checkpoint: Checkpoint) {
        self.redo_stack.push(checkpoint);
    }
}

fn git(args: &[&str]) -> Result<std::process::Output> {
    Command::new("git")
        .args(args)
        .output()
        .with_context(|| format!("Failed to run git {}", args.join(" ")))
}

/// The newest stash entry. Whether `stash push` took anything is told by this
/// changing, not by what git prints, which depends on the user's language.
fn newest_stash() -> Result<Option<String>> {
    let rev = git(&["rev-parse", "-q", "--verify", "refs/stash"])?;
    let commit = String::from_utf8_lossy(&rev.stdout).trim().to_string();
    Ok((rev.status.success() && !commit.is_empty()).then_some(commit))
}

/// `text` with something of its own behind it. Two stashes of the same changes
/// within one second would otherwise be the same commit, and the second would
/// look as if nothing had been taken out of the tree.
fn stash_message(text: &str) -> String {
    let id = uuid::Uuid::new_v4().simple().to_string();
    format!("{text} [{}]", &id[..8])
}

/// Create a git stash checkpoint and leave the working tree as it was.
/// Returns the stash commit (stable while other stashes come and go), or
/// "clean" when there was nothing to save.
pub fn stash_checkpoint(name: &str) -> Result<String> {
    let msg = stash_message(&format!("openshield-checkpoint: {name}"));
    let before = newest_stash()?;
    let output = git(&["stash", "push", "-m", &msg, "--include-untracked"])?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("git stash failed: {}", stderr);
    }

    let commit = match newest_stash()? {
        Some(commit) if before.as_ref() != Some(&commit) => commit,
        // Success without a new entry: there was nothing to save.
        _ => return Ok("clean".to_string()),
    };

    // `stash push` also took the changes out of the tree. A checkpoint is a
    // snapshot, so put them straight back; the stash entry stays as the copy.
    let mut applied = git(&["stash", "apply", "--index", &commit])?;
    if !applied.status.success() {
        applied = git(&["stash", "apply", &commit])?;
    }
    if !applied.status.success() {
        anyhow::bail!(
            "checkpoint saved, but your changes could not be put back: {}\n\
             They are safe in the stash; run `git stash pop` to restore them.",
            String::from_utf8_lossy(&applied.stderr).trim()
        );
    }
    Ok(commit)
}

/// Restore from a checkpoint. Whatever is in the tree now is stashed first
/// ("openshield-before-restore"), never thrown away.
pub fn restore_stash(stash_ref: &str) -> Result<String> {
    let before = newest_stash()?;
    let aside = git(&[
        "stash",
        "push",
        "-m",
        &stash_message("openshield-before-restore"),
        "--include-untracked",
    ])?;
    if !aside.status.success() {
        anyhow::bail!(
            "could not set the current changes aside, nothing was restored: {}",
            String::from_utf8_lossy(&aside.stderr).trim()
        );
    }
    let had_changes = newest_stash()? != before;
    let note = if had_changes {
        " (what was in the tree is in `git stash list` as openshield-before-restore)"
    } else {
        ""
    };

    if stash_ref == "clean" {
        return Ok(format!("Restored clean state{note}"));
    }

    let mut output = git(&["stash", "apply", "--index", stash_ref])?;
    if !output.status.success() {
        output = git(&["stash", "apply", stash_ref])?;
    }
    if !output.status.success() {
        // Put the tree back the way it was before giving up.
        let _ = git(&["reset", "--hard", "HEAD"]);
        let _ = git(&["clean", "-fd"]);
        if had_changes {
            let _ = git(&["stash", "pop", "--index"]);
        }
        anyhow::bail!(
            "git stash apply failed, the tree is as it was: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    Ok(format!("Restored from {}{}", stash_ref, note))
}

/// Create a named checkpoint using a temp branch.
/// This is more durable than stash for long-lived checkpoints.
pub fn branch_checkpoint(name: &str) -> Result<String> {
    let branch_name = format!("openshield-checkpoint/{}", name);
    let output = Command::new("git")
        .args(["checkout", "-b", &branch_name])
        .output()
        .context("Failed to create checkpoint branch")?;

    if !output.status.success() {
        anyhow::bail!(
            "git checkout -b failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Commit current changes
    let stage = Command::new("git")
        .args(["add", "-A"])
        .output()
        .context("Failed to stage changes")?;
    let _ = stage;

    let commit = Command::new("git")
        .args([
            "commit",
            "-m",
            &format!("openshield checkpoint: {}", name),
            "--no-verify",
        ])
        .output()
        .context("Failed to commit checkpoint")?;

    if !commit.status.success() {
        // Might be nothing to commit — that's fine
        let stderr = String::from_utf8_lossy(&commit.stderr);
        if !stderr.contains("nothing to commit") && !stderr.contains("no changes added") {
            // Try to go back to original branch
            let _ = Command::new("git").args(["checkout", "-"]).output();
            anyhow::bail!("git commit failed: {}", stderr);
        }
    }

    // Go back to original branch
    let back = Command::new("git")
        .args(["checkout", "-"])
        .output()
        .context("Failed to switch back to original branch")?;

    if !back.status.success() {
        anyhow::bail!(
            "git checkout - failed: {}",
            String::from_utf8_lossy(&back.stderr)
        );
    }

    Ok(branch_name)
}

/// Restore from a checkpoint branch.
pub fn restore_branch(branch_name: &str) -> Result<String> {
    // Get current branch name first
    let current = Command::new("git")
        .args(["branch", "--show-current"])
        .output()
        .context("Failed to get current branch")?;
    let current_branch = String::from_utf8_lossy(&current.stdout).trim().to_string();

    // Reset hard
    let _ = Command::new("git")
        .args(["reset", "--hard", "HEAD"])
        .output();

    // Merge the checkpoint branch
    let output = Command::new("git")
        .args(["merge", "--ff-only", branch_name])
        .output()
        .context("Failed to merge checkpoint branch")?;

    if !output.status.success() {
        // Try reset to the branch instead
        let reset = Command::new("git")
            .args(["reset", "--hard", branch_name])
            .output()
            .context("Failed to reset to checkpoint branch")?;
        if !reset.status.success() {
            // Go back to original branch if we switched somehow
            let _ = Command::new("git")
                .args(["checkout", &current_branch])
                .output();
            anyhow::bail!(
                "Failed to restore checkpoint branch {}: {}",
                branch_name,
                String::from_utf8_lossy(&reset.stderr)
            );
        }
    }

    Ok(format!("Restored from branch {}", branch_name))
}

/// Check if we're inside a git repo.
pub fn in_git_repo() -> bool {
    Command::new("git")
        .args(["rev-parse", "--git-dir"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Save a checkpoint — prefers stash for speed, falls back to branch.
pub fn save_checkpoint(name: &str) -> Result<Checkpoint> {
    if !in_git_repo() {
        anyhow::bail!("Not in a git repository — checkpoints require git");
    }

    // Try stash first (fast, lightweight)
    let before = newest_stash()?;
    match stash_checkpoint(name) {
        Ok(git_ref) => Ok(Checkpoint::new(name, git_ref, true)),
        // The changes are in the stash and not in the tree: say so. A branch
        // made now would be a checkpoint without them.
        Err(error) if newest_stash()? != before => Err(error),
        Err(_) => {
            // Fall back to branch checkpoint
            let branch_name = branch_checkpoint(name)?;
            Ok(Checkpoint::new(name, branch_name, false))
        }
    }
}

/// Restore a checkpoint by its git ref.
pub fn restore_checkpoint(checkpoint: &Checkpoint) -> Result<String> {
    if checkpoint.is_stash {
        restore_stash(&checkpoint.git_ref)
    } else {
        restore_branch(&checkpoint.git_ref)
    }
}

/// Drop a stash ref.
#[allow(dead_code)]
pub fn drop_stash(stash_ref: &str) -> Result<()> {
    if stash_ref == "clean" {
        return Ok(());
    }
    let output = Command::new("git")
        .args(["stash", "drop", stash_ref])
        .output()
        .context("Failed to drop stash")?;
    if !output.status.success() {
        anyhow::bail!(
            "git stash drop failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(())
}

/// Drop a checkpoint branch.
#[allow(dead_code)]
pub fn drop_branch(branch_name: &str) -> Result<()> {
    let output = Command::new("git")
        .args(["branch", "-D", branch_name])
        .output()
        .context("Failed to delete checkpoint branch")?;
    if !output.status.success() {
        anyhow::bail!(
            "git branch -D failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(())
}

/// Delete a checkpoint's git ref.
#[allow(dead_code)]
pub fn delete_checkpoint(checkpoint: &Checkpoint) -> Result<()> {
    if checkpoint.is_stash {
        drop_stash(&checkpoint.git_ref)
    } else {
        drop_branch(&checkpoint.git_ref)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;
    use std::sync::Mutex;

    // Serialize checkpoint tests — they mutate process-global cwd and git stash state.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn temp_git_repo() -> String {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let count = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = format!("/tmp/openshield_cp_test_{}_{}", std::process::id(), count);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Command::new("git")
            .args(["init"])
            .current_dir(&dir)
            .output()
            .expect("git init failed");
        Command::new("git")
            .args(["config", "user.email", "test@test.com"])
            .current_dir(&dir)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "Test"])
            .current_dir(&dir)
            .output()
            .unwrap();
        // Create initial commit so we have a HEAD
        fs::write(format!("{}/init.txt", dir), "init").unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(&dir)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "init", "--no-verify"])
            .current_dir(&dir)
            .output()
            .unwrap();
        dir
    }

    fn cleanup(dir: &str) {
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn test_checkpoint_stack() {
        let _guard = TEST_LOCK.lock().unwrap();
        let mut stack = CheckpointStack::new("test-session");
        assert_eq!(stack.undo_len(), 0);
        assert_eq!(stack.redo_len(), 0);

        stack.push(Checkpoint::new("cp1", "stash@{0}", true));
        assert_eq!(stack.undo_len(), 1);

        let cp = stack.pop_undo().unwrap();
        assert_eq!(cp.name, "cp1");
        stack.push_redo(cp);
        assert_eq!(stack.redo_len(), 1);
    }

    #[test]
    fn test_in_git_repo() {
        let _guard = TEST_LOCK.lock().unwrap();
        let dir = temp_git_repo();
        let original = std::env::current_dir().unwrap();
        std::env::set_current_dir(&dir).unwrap();
        assert!(in_git_repo());
        std::env::set_current_dir(original).unwrap();
        cleanup(&dir);
    }

    #[test]
    fn test_stash_checkpoint_clean_repo() {
        let _guard = TEST_LOCK.lock().unwrap();
        let dir = temp_git_repo();
        let original = std::env::current_dir().unwrap();
        std::env::set_current_dir(&dir).unwrap();

        // Clean repo — stash should return "clean"
        let result = stash_checkpoint("test-clean");
        assert!(result.is_ok());
        let git_ref = result.unwrap();
        assert_eq!(git_ref, "clean");

        std::env::set_current_dir(original).unwrap();
        cleanup(&dir);
    }

    #[test]
    fn saving_twice_within_a_second_keeps_the_changes_in_the_tree() {
        let _guard = TEST_LOCK.lock().unwrap();
        let dir = temp_git_repo();
        let original = std::env::current_dir().unwrap();
        std::env::set_current_dir(&dir).unwrap();
        fs::write("work.txt", "unsaved work").unwrap();
        for _ in 0..6 {
            let saved = stash_checkpoint("same name").unwrap();
            assert_ne!(saved, "clean");
            assert_eq!(fs::read_to_string("work.txt").unwrap(), "unsaved work");
        }
        std::env::set_current_dir(original).unwrap();
        cleanup(&dir);
    }

    /// With a git that answers in another language, a clean tree must not
    /// bring back the work that was already parked in the stash. Runs itself
    /// again with that git first in PATH, which only the child may have.
    #[cfg(unix)]
    #[test]
    fn a_parked_stash_stays_parked_whatever_language_git_speaks() {
        use std::os::unix::fs::PermissionsExt;
        const REPO: &str = "OPENSHIELD_TEST_GERMAN_GIT_REPO";
        if let Ok(repo) = std::env::var(REPO) {
            std::env::set_current_dir(&repo).unwrap();
            assert_eq!(stash_checkpoint("clean").unwrap(), "clean");
            assert!(!std::path::Path::new("parked.txt").exists());
            let restored = restore_stash("clean").unwrap();
            assert_eq!(restored, "Restored clean state");
            return;
        }
        let dir = temp_git_repo();
        fs::write(format!("{dir}/parked.txt"), "parked").unwrap();
        let run = |args: &[&str]| Command::new("git").args(args).current_dir(&dir).output();
        assert!(
            run(&["stash", "push", "--include-untracked"])
                .unwrap()
                .status
                .success()
        );

        let bin = tempfile::tempdir().unwrap();
        let path = std::env::var("PATH").unwrap();
        let wrapper = bin.path().join("git");
        fs::write(
            &wrapper,
            "#!/bin/sh\nPATH=\"$REAL_PATH\" git \"$@\" > \"$0.out\"; code=$?\n\
             sed 's/No local changes to save/Keine lokalen Aenderungen/' \"$0.out\"\nexit $code\n",
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tools::checkpoint::tests::a_parked_stash_stays_parked_whatever_language_git_speaks",
            ])
            .env(REPO, &dir)
            .env("REAL_PATH", &path)
            .env("PATH", format!("{}:{path}", bin.path().display()))
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "{}",
            String::from_utf8_lossy(&child.stdout)
        );
        cleanup(&dir);
    }

    #[test]
    fn test_stash_checkpoint_with_changes() {
        let _guard = TEST_LOCK.lock().unwrap();
        let dir = temp_git_repo();
        let original = std::env::current_dir().unwrap();
        std::env::set_current_dir(&dir).unwrap();

        fs::write(format!("{}/changed.txt", dir), "new content").unwrap();
        let result = stash_checkpoint("test-changes");
        assert!(result.is_ok());

        // Saving a checkpoint leaves the work where it was.
        let changed = format!("{}/changed.txt", dir);
        assert_eq!(fs::read_to_string(&changed).unwrap(), "new content");

        // Later edits are set aside, not destroyed, when the checkpoint
        // comes back.
        fs::write(&changed, "later edit").unwrap();
        fs::write(format!("{}/extra.txt", dir), "x").unwrap();
        let git_ref = result.unwrap();
        let restore_result = restore_stash(&git_ref);
        assert!(restore_result.is_ok(), "{restore_result:?}");
        assert_eq!(fs::read_to_string(&changed).unwrap(), "new content");
        assert!(!std::path::Path::new(&format!("{}/extra.txt", dir)).exists());
        let stashes = String::from_utf8_lossy(&git(&["stash", "list"]).unwrap().stdout).to_string();
        assert!(stashes.contains("openshield-before-restore"), "{stashes}");

        std::env::set_current_dir(original).unwrap();
        cleanup(&dir);
    }
}
