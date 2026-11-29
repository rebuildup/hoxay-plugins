//! Read model for rebuildup.projects v1: registry entries plus repo
//! discovery candidates derived from the herdr session snapshot — Rust
//! port of `plugins/projects/src/model.ts`.

use std::collections::HashMap;
use std::path::Path;

use crate::git::{git_ok, repo_remote_identity, resolve_repo, GitError, GitOptions};
use crate::state::ProjectsState;

#[derive(Debug, Clone)]
pub struct DiscoveredRepo {
    /// Pane cwd the repo was discovered from.
    pub cwd: String,
    /// Resolved worktree root.
    pub root: String,
    /// Normalized remote identity, null when the repo has no remote.
    pub remote: Option<String>,
    /// Registry project id already containing this repo root, if any.
    pub registered_project_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SkippedCwd {
    pub cwd: String,
    pub reason: String,
}

pub fn canonical_repo_root(root: &str) -> String {
    match std::fs::canonicalize(root) {
        Ok(p) => p.to_string_lossy().into_owned(),
        Err(_) => absolute_lexical(root),
    }
}

fn absolute_lexical(p: &str) -> String {
    let path = Path::new(p);
    if path.is_absolute() {
        p.to_string()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(p).to_string_lossy().into_owned())
            .unwrap_or_else(|_| p.to_string())
    }
}

/// Index of repo root → project id across the whole registry.
pub fn repo_index(state: &ProjectsState) -> HashMap<String, String> {
    let mut index = HashMap::new();
    for project in state.projects.values() {
        for repo in &project.repos {
            index.insert(canonical_repo_root(&repo.root), project.id.clone());
        }
    }
    index
}

///
/// Enumerate git repositories reachable from herdr pane cwds. Non-git,
/// bare, and unreachable cwds are reported in `skipped`, never
/// fabricated.
pub fn discover_repos(
    cwds: &[String],
    state: &ProjectsState,
    options: &GitOptions,
) -> Result<(Vec<DiscoveredRepo>, Vec<SkippedCwd>), GitError> {
    let index = repo_index(state);
    let mut by_root: indexmap::IndexMap<String, DiscoveredRepo> = indexmap::IndexMap::new();
    let mut skipped: Vec<SkippedCwd> = Vec::new();

    for cwd in cwds {
        let root = match resolve_repo(cwd, options) {
            Ok(info) => info.root,
            Err(err) => {
                skipped.push(SkippedCwd {
                    cwd: cwd.clone(),
                    reason: err.kind.as_str().to_string(),
                });
                continue;
            }
        };
        let key = canonical_repo_root(&root);
        if by_root.contains_key(&key) {
            continue;
        }
        let mut remote: Option<String> = None;
        match repo_remote_identity(&root, options) {
            Ok(r) => remote = r,
            Err(_) => {
                // A repo without a readable remote list still registers
                // by root.
            }
        }
        by_root.insert(
            key.clone(),
            DiscoveredRepo {
                cwd: cwd.clone(),
                root,
                remote,
                registered_project_id: index.get(&key).cloned(),
            },
        );
    }
    Ok((by_root.into_values().collect(), skipped))
}

/// Live per-repo inspection for `repos list`: current branch, dirty
/// flag, and submodule presence. Throws GitError when the repo is
/// unreachable.
#[derive(Debug, Clone)]
pub struct RepoLiveInfo {
    pub branch: String,
    pub dirty: bool,
    pub has_submodules: Option<bool>,
}

pub fn inspect_repo(root: &str, options: &GitOptions) -> Result<RepoLiveInfo, GitError> {
    let branch = git_ok(root, &["rev-parse", "--abbrev-ref", "HEAD"], options)?
        .trim()
        .to_string();
    let status = git_ok(root, &["status", "--porcelain"], options)?;
    // Best-effort submodule probe: non-zero exit or a probe failure
    // reports `has_submodules: null` (unknown), never a guessed false.
    let has_submodules = match crate::git::run_git(root, &["submodule", "status"], options) {
        Ok(r) => {
            if r.code != 0 {
                None
            } else {
                Some(!r.stdout.trim().is_empty())
            }
        }
        Err(_) => None,
    };
    Ok(RepoLiveInfo {
        branch,
        dirty: !status.trim().is_empty(),
        has_submodules,
    })
}

/// Derive a stable project id candidate from a repo root basename.
pub fn project_id_from_root(root: &str) -> String {
    let base = Path::new(root)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let lower = base.to_lowercase();
    let mut slug = String::new();
    let mut last_dash = true;
    for ch in lower.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch);
            last_dash = false;
        } else if !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        "project".to_string()
    } else {
        slug
    }
}

/// PathBuf helper kept for parity with TS `path.resolve` usage sites.
pub fn resolve_path(p: &str) -> String {
    let path = Path::new(p);
    if path.is_absolute() {
        p.to_string()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(p).to_string_lossy().into_owned())
            .unwrap_or_else(|_| p.to_string())
    }
}
