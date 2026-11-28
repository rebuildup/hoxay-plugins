//! Checkpoint restore primitives for rebuildup.checkpoints (T2, #73) —
//! Rust port of `plugins/checkpoints/src/restore.ts`.
//!
//! Restore applies a checkpoint commit to the worktree as upstream T3
//! Code does (`GitVcsDriver.restoreCheckpoint`): `git restore --source
//! <oid> --worktree --staged -- .` synchronizes index+worktree to the
//! captured tree (paths absent from the checkpoint are removed), then
//! bounded `git clean -fd` passes delete untracked files — including
//! files a removed `.gitignore` newly exposes — until a pass reports
//! nothing. A post-verify (`git diff` worktree/index vs the checkpoint
//! commit plus a `git clean -dn` sweep) proves the result before
//! success is reported.
//!
//! Safety contract:
//! - The caller MUST capture and persist a `pre-restore` checkpoint
//!   before invoking [`restore_worktree`]; on any failure the repo stays
//!   recoverable through that ref.
//! - Shared-worktree isolation is enforced by the CLI layer via the
//!   herdr session snapshot ([`panes_sharing_repo`]); this module stays
//!   pure git + path math so it is unit-testable without a session.

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use hoxay_herdr_client::snapshot::PaneInfo;

use crate::capture::{CheckpointError, DomainError};
use crate::git::{git_ok, run_git, GitError, GitErrorKind, GitOptions, GitResult};

/// `git clean -fd` is repeated while it still prints `Removing ` lines.
pub const MAX_CLEAN_PASSES: usize = 4;

fn git_detail(result: &GitResult) -> String {
    let stderr = result.stderr.trim();
    if !stderr.is_empty() {
        return stderr.to_string();
    }
    let stdout = result.stdout.trim();
    if !stdout.is_empty() {
        return stdout.to_string();
    }
    format!("exit {}", result.code)
}

/// Count `Would remove ` entries in `git clean -dn` output.
pub fn count_would_remove(output: &str) -> usize {
    output
        .lines()
        .filter(|line| line.starts_with("Would remove "))
        .count()
}

///
/// Untracked files `git clean -fd` would actually delete after the index
/// is synced to `commit`. `git clean -dn` alone overcounts: a file that
/// is untracked *now* but present in the checkpoint tree becomes tracked
/// once `--staged` runs and survives. So the count is
/// `ls-files --others --exclude-standard` minus the commit's tree paths —
/// exact file granularity (a directory's files count individually).
fn untracked_deletions(
    repo_root: &str,
    commit: &str,
    options: &GitOptions,
) -> Result<usize, DomainError> {
    let others = git_ok(
        repo_root,
        &["ls-files", "--others", "--exclude-standard", "-z", "--", "."],
        options,
    )?;
    let tree = git_ok(
        repo_root,
        &["ls-tree", "-r", "--name-only", "-z", commit, "--", "."],
        options,
    )?;
    let in_tree: HashSet<&str> = tree.split('\0').filter(|e| !e.is_empty()).collect();
    let mut count = 0usize;
    for file in others.split('\0') {
        if !file.is_empty() && !in_tree.contains(file) {
            count += 1;
        }
    }
    Ok(count)
}

///
/// Paths (NUL-safe via `--name-only -z`) that differ between `commit` and
/// the current index or worktree — i.e. files a restore would touch.
/// The union of `git diff <commit>` (worktree side) and
/// `git diff --cached <commit>` (index side) is used so staged-only
/// deltas are not undercounted.
fn changed_paths(
    repo_root: &str,
    commit: &str,
    options: &GitOptions,
) -> Result<HashSet<String>, DomainError> {
    let worktree = git_ok(
        repo_root,
        &["diff", "--name-only", "-z", "--no-color", commit, "--", "."],
        options,
    )?;
    let index = git_ok(
        repo_root,
        &[
            "diff",
            "--cached",
            "--name-only",
            "-z",
            "--no-color",
            commit,
            "--",
            ".",
        ],
        options,
    )?;
    let mut paths = HashSet::new();
    for listing in [worktree, index] {
        for entry in listing.split('\0') {
            if !entry.is_empty() {
                paths.insert(entry.to_string());
            }
        }
    }
    Ok(paths)
}

#[derive(Debug, Clone)]
pub struct RestorePlan {
    /// Tracked paths whose index or worktree content differs from the checkpoint.
    pub files_to_change: usize,
    ///
    /// Untracked files absent from the checkpoint tree — exactly what the
    /// post-restore `git clean -fd` passes would delete (ignored files are
    /// excluded via `--exclude-standard`, matching `clean` without `-x`).
    pub untracked_to_delete: usize,
    /// True when restore would change nothing (still captures pre-restore).
    pub already_matches: bool,
}

///
/// Read-only preview of what [`restore_worktree`] would do. Never
/// mutates the repo; performs no session/isolation check (plan is safe
/// to run anywhere).
pub fn plan_restore(
    repo_root: &str,
    commit: &str,
    options: &GitOptions,
) -> Result<RestorePlan, DomainError> {
    let paths = changed_paths(repo_root, commit, options)?;
    let untracked = untracked_deletions(repo_root, commit, options)?;
    Ok(RestorePlan {
        files_to_change: paths.len(),
        untracked_to_delete: untracked,
        already_matches: paths.is_empty() && untracked == 0,
    })
}

///
/// True when `candidate` equals `root` or lives underneath it. Both sides
/// are expected canonical (realpath) already; the comparison uses
/// path-diff semantics so separators behave like upstream's `contains`.
pub fn path_contains(root: &str, candidate: &str) -> bool {
    let root = Path::new(root);
    let candidate = Path::new(candidate);
    if candidate == root {
        return true;
    }
    match candidate.strip_prefix(root) {
        Ok(rest) => !rest.as_os_str().is_empty(),
        Err(_) => false,
    }
}

fn canonicalize_existing(target: &str) -> String {
    fs::canonicalize(target)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| absolute_path(target))
}

fn absolute_path(target: &str) -> String {
    let path = Path::new(target);
    if path.is_absolute() {
        target.to_string()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path).to_string_lossy().into_owned())
            .unwrap_or_else(|_| target.to_string())
    }
}

///
/// Pane ids whose cwd is the target repo root or nested underneath it.
/// Containment (not repo resolution) is deliberate: a pane cwd inside the
/// worktree but outside every repo — e.g. a freshly created directory —
/// still shares the worktree and must count. cwds that cannot be
/// canonicalized fall back to an absolute-path resolution.
pub fn panes_sharing_repo(panes: &[PaneInfo], repo_root: &str) -> Vec<String> {
    let mut sharing: Vec<String> = Vec::new();
    for pane in panes {
        let cwd = pane
            .cwd
            .clone()
            .or_else(|| pane.extra.get("foreground_cwd").and_then(|v| v.as_str()).map(str::to_string));
        let Some(cwd) = cwd.filter(|c| !c.is_empty()) else {
            continue;
        };
        let canonical = canonicalize_existing(&cwd);
        if path_contains(repo_root, &canonical) && !sharing.contains(&pane.pane_id) {
            sharing.push(pane.pane_id.clone());
        }
    }
    sharing
}

///
/// Apply `commit` to the worktree+index of `repo_root`, then delete
/// untracked files and verify the result. Throws CheckpointError with a
/// structured `kind` on any failure; the caller is responsible for having
/// persisted a pre-restore checkpoint first.
pub fn restore_worktree(
    repo_root: &str,
    commit: &str,
    options: &GitOptions,
) -> Result<usize, DomainError> {
    // Sync index+worktree to the checkpoint tree. --ignore-skip-worktree-
    // bits mirrors upstream: v1 refuses sparse checkouts, so every
    // skip-worktree bit is manual and capture recorded the file anyway.
    let restore = run_git(
        repo_root,
        &[
            "restore",
            "--source",
            commit,
            "--worktree",
            "--staged",
            "--ignore-skip-worktree-bits",
            "--",
            ".",
        ],
        options,
    )?;
    if restore.code != 0 {
        return Err(DomainError::Checkpoint(CheckpointError::new(
            "restore_failed",
            format!("git restore --source {commit}: {}", git_detail(&restore)),
        )));
    }

    // `git clean -fd` is repeated because removing an untracked
    // .gitignore exposes files it previously hid; bounded like upstream.
    let mut clean_passes = 0usize;
    let mut still_removing = false;
    for _ in 0..MAX_CLEAN_PASSES {
        clean_passes += 1;
        let clean = run_git(repo_root, &["clean", "-fd", "--", "."], options)?;
        if clean.code != 0 {
            return Err(DomainError::Checkpoint(CheckpointError::new(
                "clean_failed",
                format!("git clean -fd (pass {clean_passes}): {}", git_detail(&clean)),
            )));
        }
        still_removing = clean.stdout.lines().any(|l| l.starts_with("Removing "));
        if !still_removing {
            break;
        }
    }
    if still_removing {
        let dry = run_git(repo_root, &["clean", "-dn", "--", "."], options)?;
        let remaining = count_would_remove(&dry.stdout);
        return Err(DomainError::Checkpoint(CheckpointError::new(
            "clean_incomplete",
            format!(
                "untracked files remain after {MAX_CLEAN_PASSES} git clean passes \
                 ({remaining} would still be removed); restore stopped before verify"
            ),
        )));
    }

    // Post-verify: worktree and index must both equal the checkpoint tree,
    // and no untracked (non-ignored) entries may remain. Any mismatch is a
    // structured failure — the pre-restore checkpoint still allows recovery.
    let worktree_diff = run_git(repo_root, &["diff", "--quiet", commit, "--", "."], options)?;
    if worktree_diff.code != 0 && worktree_diff.code != 1 {
        return Err(DomainError::Git(GitError::new(
            GitErrorKind::GitError,
            format!("git diff --quiet {commit}: {}", git_detail(&worktree_diff)),
        )));
    }
    let index_diff = run_git(
        repo_root,
        &["diff", "--cached", "--quiet", commit, "--", "."],
        options,
    )?;
    if index_diff.code != 0 && index_diff.code != 1 {
        return Err(DomainError::Git(GitError::new(
            GitErrorKind::GitError,
            format!(
                "git diff --cached --quiet {commit}: {}",
                git_detail(&index_diff)
            ),
        )));
    }
    let dry = run_git(repo_root, &["clean", "-dn", "--", "."], options)?;
    let remaining_untracked = count_would_remove(&dry.stdout);
    if worktree_diff.code == 1 || index_diff.code == 1 || remaining_untracked > 0 {
        let mut parts: Vec<String> = Vec::new();
        if worktree_diff.code == 1 {
            parts.push("worktree differs from checkpoint".to_string());
        }
        if index_diff.code == 1 {
            parts.push("index differs from checkpoint".to_string());
        }
        if remaining_untracked > 0 {
            parts.push(format!("{remaining_untracked} untracked entries remain"));
        }
        return Err(DomainError::Checkpoint(CheckpointError::new(
            "restore_verify_failed",
            format!("post-restore verification failed: {}", parts.join("; ")),
        )));
    }

    Ok(clean_passes)
}
