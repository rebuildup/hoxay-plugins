//! Checkpoint capture/read/delete primitives for rebuildup.checkpoints —
//! Rust port of `plugins/checkpoints/src/capture.ts`.
//!
//! A checkpoint is a synthetic commit parented to the repo's HEAD whose
//! tree was built through a *temporary* index (`GIT_INDEX_FILE` under the
//! git common dir): seeded from HEAD, refreshed with `git add -A`, then
//! `write-tree` → `commit-tree -p HEAD` → `update-ref`. The user's real
//! index, staging area, and worktree are never touched (ADR-0011).
//!
//! v1 writes objects to the repository's shared object store directly —
//! upstream T3 Code's private object dir + quarantine is deferred
//! hardening. Submodule gitlinks are recorded but submodule worktree
//! contents are not captured (record-and-warn, see spec).

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use chrono::{DateTime, Utc};
use rand::Rng;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::git::{
    self, run_git, run_git_bounded, BoundedResult, GitError, GitErrorKind, GitOptions, RepoInfo,
};
use crate::state::CheckpointEntry;

pub const CHECKPOINT_REFS_PREFIX: &str = "refs/herdr-plugins/checkpoints";

/// Fixed author/committer identity for synthetic checkpoint commits.
const COMMIT_IDENTITY: [(&str, &str); 4] = [
    ("GIT_AUTHOR_NAME", "herdr checkpoints"),
    ("GIT_AUTHOR_EMAIL", "checkpoints@hoxay-plugins.invalid"),
    ("GIT_COMMITTER_NAME", "herdr checkpoints"),
    ("GIT_COMMITTER_EMAIL", "checkpoints@hoxay-plugins.invalid"),
];

/// Index hardening flags mirroring upstream's capture preamble: no
/// fsmonitor or split-index side effects on the scratch index.
const INDEX_CONFIG: [&str; 6] = [
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.splitIndex=false",
    "-c",
    "splitIndex.sharedIndexExpire=never",
];

const FILES_SUMMARY_MAX_BYTES: usize = 32 * 1024;
const LS_FILES_MAX_BYTES: usize = 64 * 1024 * 1024;

/// Domain errors that are not git failures (structured `kind` on stderr).
#[derive(Debug)]
pub struct CheckpointError {
    pub kind: String,
    pub message: String,
    /// Optional structured detail merged into the CLI error payload.
    pub extra: Option<Map<String, Value>>,
}

impl CheckpointError {
    pub fn new(kind: impl Into<String>, message: impl Into<String>) -> Self {
        CheckpointError {
            kind: kind.into(),
            message: message.into(),
            extra: None,
        }
    }

    pub fn with_extra(mut self, extra: Map<String, Value>) -> Self {
        self.extra = Some(extra);
        self
    }
}

impl std::fmt::Display for CheckpointError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}
impl std::error::Error for CheckpointError {}

/// Errors the CLI layer maps to `fail(message, 1, kind[, extra])`.
#[derive(Debug)]
pub enum DomainError {
    Git(GitError),
    Checkpoint(CheckpointError),
}

impl DomainError {
    pub fn kind(&self) -> &str {
        match self {
            DomainError::Git(e) => e.kind.as_str(),
            DomainError::Checkpoint(e) => &e.kind,
        }
    }
    pub fn message(&self) -> &str {
        match self {
            DomainError::Git(e) => &e.message,
            DomainError::Checkpoint(e) => &e.message,
        }
    }
}

impl std::fmt::Display for DomainError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message())
    }
}
impl std::error::Error for DomainError {}

impl From<GitError> for DomainError {
    fn from(e: GitError) -> Self {
        DomainError::Git(e)
    }
}
impl From<CheckpointError> for DomainError {
    fn from(e: CheckpointError) -> Self {
        DomainError::Checkpoint(e)
    }
}

/// Deterministic repo key: first 16 hex chars of sha256 over the
/// canonical (realpath) repository root. Stable across path aliases
/// that resolve to the same directory; different worktrees of one
/// repository get distinct keys because their roots differ.
pub fn repo_key_for(canonical_root: &str) -> String {
    let hash = Sha256::digest(canonical_root.as_bytes());
    hash.iter().take(8).map(|b| format!("{:02x}", b)).collect()
}

pub fn checkpoint_ref(repo_key: &str, id: &str) -> String {
    format!("{CHECKPOINT_REFS_PREFIX}/{repo_key}/{id}")
}

/// URL/base36-safe unique id; also the final ref path component.
/// `${now.getTime().toString(36)}-${randomBytes(4).toString("hex")}`
pub fn new_checkpoint_id(now: DateTime<Utc>) -> String {
    let bytes: [u8; 4] = rand::thread_rng().gen();
    let hex = bytes.iter().map(|b| format!("{:02x}", b)).collect::<String>();
    format!("{}-{}", base36_ms(now), hex)
}

/// Group id shared by every checkpoint captured in one `save` call —
/// the unit `restore-group` operates on. Same shape as checkpoint ids
/// with a `grp-` prefix so the namespaces can never collide.
pub fn new_group_id(now: DateTime<Utc>) -> String {
    format!("grp-{}", new_checkpoint_id(now))
}

/// Canonicalize a repo root so state keys and ref namespaces are stable.
pub fn canonical_repo_root(root: &str) -> Result<String, DomainError> {
    fs::canonicalize(root)
        .map(|p| p.to_string_lossy().into_owned())
        .map_err(|e| DomainError::Git(GitError::new(GitErrorKind::GitError, e.to_string())))
}

pub struct ResolvedRepo {
    pub info: RepoInfo,
    /// Canonical (realpath) worktree root — the value stored in state.
    pub root: String,
    pub repo_key: String,
}

///
/// Resolve `cwd` (a path inside the work tree) to a capturable repo.
/// Throws GitError for not_a_repo / bare_repo and CheckpointError for
/// conditions v1 refuses to capture (unborn HEAD, sparse checkout).
pub fn resolve_checkpoint_repo(
    cwd: &str,
    options: &GitOptions,
) -> Result<ResolvedRepo, DomainError> {
    let info = match git::resolve_repo(cwd, options) {
        Ok(info) => info,
        Err(err) => {
            // `--show-toplevel` fails inside a bare repo with a generic
            // git_error; probe explicitly so callers get the structured
            // bare_repo kind.
            if matches!(err.kind, GitErrorKind::GitError) {
                let bare = run_git(cwd, &["rev-parse", "--is-bare-repository"], options);
                if let Ok(result) = bare {
                    if result.code == 0 && result.stdout.trim() == "true" {
                        return Err(DomainError::Git(GitError::new(
                            GitErrorKind::BareRepo,
                            format!("bare repository has no work tree: {cwd}"),
                        )));
                    }
                }
            }
            return Err(DomainError::Git(err));
        }
    };
    let root = canonical_repo_root(&info.root)?;
    assert_capturable(&root, options)?;
    Ok(ResolvedRepo {
        repo_key: repo_key_for(&root),
        info,
        root,
    })
}

fn assert_capturable(root: &str, options: &GitOptions) -> Result<(), DomainError> {
    // Unborn HEAD: `rev-parse --verify HEAD^{commit}` fails. In a valid
    // non-bare repo the only routine cause is "no commits yet".
    let head = run_git(root, &["rev-parse", "--verify", "HEAD^{commit}"], options)?;
    if head.code != 0 {
        return Err(DomainError::Checkpoint(CheckpointError::new(
            "empty_repo",
            format!("repository has no commits yet (unborn HEAD): {root}"),
        )));
    }
    // A fresh scratch index loses skip-worktree bits, so `add -A` would
    // stage deletions for every path outside the sparse cone. Refuse
    // rather than publish a false tree (upstream rebuilds the index;
    // deferred hardening).
    // `git config --bool` exits 1 when the key is unset; only "true" matters.
    let sparse = run_git(root, &["config", "--bool", "core.sparseCheckout"], options)?;
    if sparse.code == 0 && sparse.stdout.trim() == "true" {
        return Err(DomainError::Checkpoint(CheckpointError::new(
            "sparse_checkout",
            format!("sparse checkout is not supported by checkpoints v1: {root}"),
        )));
    }
    Ok(())
}

fn sanitize_label(label: Option<&str>) -> Option<String> {
    let label = label?;
    let clean: String = label
        .replace(['\r', '\n'], " ")
        .trim()
        .chars()
        .take(200)
        .collect();
    if clean.is_empty() {
        None
    } else {
        Some(clean)
    }
}

fn commit_message(id: &str, ref_: &str, head_sha: &str, label: Option<&str>) -> String {
    let mut lines = vec![
        format!("herdr checkpoint {id}"),
        String::new(),
        format!("ref={ref_}"),
        format!("head={head_sha}"),
    ];
    if let Some(label) = label {
        lines.push(format!("label={label}"));
    }
    format!("{}\n", lines.join("\n"))
}

/// Paths of gitlink (submodule) entries in the scratch index, `-z` parsed.
fn submodule_paths(
    root: &str,
    env: &HashMap<String, String>,
    options: &GitOptions,
) -> Result<Vec<String>, DomainError> {
    let mut git_options = options.clone();
    git_options.env = Some(env.clone());
    git_options.max_buffer = Some(LS_FILES_MAX_BYTES);
    let mut args: Vec<&str> = INDEX_CONFIG.to_vec();
    args.extend(["ls-files", "-s", "-z"]);
    let result = run_git(root, &args, &git_options)?;
    if result.code != 0 {
        let detail = {
            let stderr = result.stderr.trim();
            if !stderr.is_empty() {
                stderr.to_string()
            } else {
                format!("exit {}", result.code)
            }
        };
        return Err(DomainError::Git(GitError::new(
            GitErrorKind::GitError,
            format!("git ls-files: {detail}"),
        )));
    }
    let mut paths = Vec::new();
    for record in result.stdout.split('\0') {
        if record.is_empty() {
            continue;
        }
        let Some(tab) = record.find('\t') else {
            continue;
        };
        if record[..tab].starts_with("160000 ") {
            paths.push(record[tab + 1..].to_string());
        }
    }
    Ok(paths)
}

#[derive(Default)]
pub struct CaptureOptions {
    pub timeout_ms: Option<u64>,
    pub label: Option<String>,
    /// Capture provenance recorded on the state entry: `manual` for
    /// explicit `create`, `auto` for lazy work-unit captures,
    /// `pre_restore` for the mandatory pre-restore safety capture.
    /// Defaults to `manual`.
    pub kind: Option<String>,
    /// Injected for tests; defaults to wall clock + random.
    pub id: Option<String>,
    pub now: Option<DateTime<Utc>>,
}

impl CaptureOptions {
    fn git_options(&self) -> GitOptions {
        GitOptions {
            timeout_ms: self.timeout_ms,
            ..Default::default()
        }
    }
}

///
/// Capture the worktree state of `repo` into a hidden ref. Returns the
/// state entry; persisting it is the caller's job (state.rs update_state).
/// Never mutates the user's index, staging area, or worktree files.
pub fn capture_checkpoint(
    repo: &ResolvedRepo,
    options: &CaptureOptions,
) -> Result<CheckpointEntry, DomainError> {
    let git_options = options.git_options();
    let root = &repo.root;
    let info = &repo.info;

    let head_result = run_git(
        root,
        &["rev-parse", "--verify", "HEAD^{commit}"],
        &git_options,
    )?;
    if head_result.code != 0 {
        return Err(DomainError::Checkpoint(CheckpointError::new(
            "empty_repo",
            format!("repository has no commits yet: {root}"),
        )));
    }
    let head_sha = head_result.stdout.trim().to_string();
    let branch_raw = git::git_ok(root, &["rev-parse", "--abbrev-ref", "HEAD"], &git_options)?
        .trim()
        .to_string();
    let branch = if branch_raw == "HEAD" {
        None
    } else {
        Some(branch_raw)
    };

    let now = options.now.unwrap_or_else(Utc::now);
    let id = options
        .id
        .clone()
        .unwrap_or_else(|| new_checkpoint_id(now));
    let ref_ = checkpoint_ref(&repo.repo_key, &id);
    let label = sanitize_label(options.label.as_deref());

    let temp_index = Path::new(&info.git_common_dir)
        .join(format!("herdr-checkpoint-index-{}", uuid::Uuid::new_v4()));
    let temp_index_str = temp_index.to_string_lossy().into_owned();

    let mut env: HashMap<String, String> = COMMIT_IDENTITY
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    env.insert("GIT_INDEX_FILE".to_string(), temp_index_str.clone());

    let result = (|| -> Result<CheckpointEntry, DomainError> {
        // Seed the scratch index from HEAD, then stage the full worktree
        // state (tracked modifications + staged content + untracked
        // files, .gitignore respected) without touching the real index.
        let mut args: Vec<&str> = INDEX_CONFIG.to_vec();
        args.extend(["read-tree", "HEAD"]);
        let mut opts = git_options.clone();
        opts.env = Some(env.clone());
        git::git_ok(root, &args, &opts)?;

        let mut args: Vec<&str> = INDEX_CONFIG.to_vec();
        args.extend(["-c", "core.safecrlf=false", "add", "-A", "--", "."]);
        git::git_ok(root, &args, &opts)?;

        let mut args: Vec<&str> = INDEX_CONFIG.to_vec();
        args.push("write-tree");
        let tree_oid = git::git_ok(root, &args, &opts)?.trim().to_string();
        if tree_oid.is_empty() {
            return Err(DomainError::Git(GitError::new(
                GitErrorKind::GitError,
                "git write-tree returned an empty tree oid",
            )));
        }

        let submodules = submodule_paths(root, &env, &git_options)?;

        let message = commit_message(&id, &ref_, &head_sha, label.as_deref());
        let mut args: Vec<&str> = INDEX_CONFIG.to_vec();
        args.extend([
            "commit-tree",
            &tree_oid,
            "-p",
            &head_sha,
            "-m",
            &message,
        ]);
        let commit_oid = git::git_ok(root, &args, &opts)?.trim().to_string();
        if commit_oid.is_empty() {
            return Err(DomainError::Git(GitError::new(
                GitErrorKind::GitError,
                "git commit-tree returned an empty commit oid",
            )));
        }

        git::git_ok(root, &["update-ref", &ref_, &commit_oid], &git_options)?;

        let mut summary_options = git_options.clone();
        summary_options.max_bytes = Some(FILES_SUMMARY_MAX_BYTES);
        let summary = run_git_bounded(
            root,
            &[
                "diff",
                "--no-color",
                "--no-ext-diff",
                "--name-status",
                &head_sha,
                &commit_oid,
            ],
            &summary_options,
        )?;

        let mut entry = CheckpointEntry {
            id: id.clone(),
            repo_root: root.clone(),
            repo_key: repo.repo_key.clone(),
            ref_: ref_.clone(),
            commit: commit_oid,
            head_sha,
            branch,
            created_at: now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            label: None,
            files_summary: None,
            files_summary_truncated: None,
            submodules: None,
            kind: None,
            group_id: None,
            extra: Default::default(),
        };
        if let Some(label) = label {
            entry.label = Some(label);
        }
        entry.kind = Some(options.kind.clone().unwrap_or_else(|| "manual".to_string()));
        entry.files_summary = Some(summary.stdout);
        entry.files_summary_truncated = Some(summary.truncated);
        if !submodules.is_empty() {
            entry.submodules = Some(submodules);
        }
        Ok(entry)
    })();

    let _ = fs::remove_file(&temp_index);
    let _ = fs::remove_file(format!("{temp_index_str}.lock"));
    result
}

/// OID the ref currently points at, or null when the ref does not exist.
/// Used to detect refs deleted out-of-band or moved by other tools.
pub fn verify_ref(
    repo_root: &str,
    ref_: &str,
    options: &GitOptions,
) -> Result<Option<String>, DomainError> {
    let mut opts = options.clone();
    opts.max_buffer = Some(1024);
    let result = run_git(
        repo_root,
        &["rev-parse", "--verify", "--quiet", &format!("{ref_}^{{commit}}")],
        &opts,
    )?;
    if result.code != 0 {
        return Ok(None);
    }
    let oid = result.stdout.trim().to_string();
    Ok(if oid.is_empty() { None } else { Some(oid) })
}

/// Delete a checkpoint ref; missing refs are a no-op (idempotent).
pub fn delete_ref(
    repo_root: &str,
    ref_: &str,
    options: &GitOptions,
) -> Result<bool, DomainError> {
    let oid = verify_ref(repo_root, ref_, options)?;
    if oid.is_none() {
        return Ok(false);
    }
    // --no-deref mirrors prune: delete the checkpoint ref itself, never a
    // symbolic ref's target.
    git::git_ok(repo_root, &["update-ref", "--no-deref", "-d", ref_], options)?;
    Ok(true)
}

///
/// Full ref names under `refs/herdr-plugins/checkpoints/` visible from
/// `repo_root` (shared across linked worktrees of one repository).
/// Used by `prune` to find refs the state index no longer references.
pub fn list_checkpoint_refs(
    repo_root: &str,
    options: &GitOptions,
) -> Result<Vec<String>, DomainError> {
    let mut opts = options.clone();
    opts.max_buffer = Some(16 * 1024 * 1024);
    let result = run_git(
        repo_root,
        &[
            "for-each-ref",
            "--format=%(refname)",
            &format!("{CHECKPOINT_REFS_PREFIX}/"),
        ],
        &opts,
    )?;
    if result.code != 0 {
        let detail = {
            let stderr = result.stderr.trim();
            if !stderr.is_empty() {
                stderr.to_string()
            } else {
                format!("exit {}", result.code)
            }
        };
        return Err(DomainError::Git(GitError::new(
            GitErrorKind::GitError,
            format!("git for-each-ref: {detail}"),
        )));
    }
    Ok(result
        .stdout
        .split('\n')
        .map(|line| line.trim().to_string())
        .filter(|line| line.starts_with(&format!("{CHECKPOINT_REFS_PREFIX}/")))
        .collect())
}

/// Bounded `git diff <revA> <revB>` between two resolved revisions.
pub fn diff_revs(
    repo_root: &str,
    rev_a: &str,
    rev_b: &str,
    options: &GitOptions,
) -> Result<BoundedResult, DomainError> {
    let mut opts = options.clone();
    if opts.max_bytes.is_none() {
        opts.max_bytes = Some(256 * 1024);
    }
    run_git_bounded(
        repo_root,
        &["diff", "--no-color", "--no-ext-diff", rev_a, rev_b],
        &opts,
    )
    .map_err(DomainError::from)
}

/// Bounded `git show --stat` summary for one checkpoint commit.
pub fn show_commit(
    repo_root: &str,
    commit: &str,
    options: &GitOptions,
) -> Result<BoundedResult, DomainError> {
    run_git_bounded(
        repo_root,
        &["show", "--no-color", "--stat", commit],
        options,
    )
    .map_err(DomainError::from)
}

/// `now.getTime().toString(36)` — ms timestamp in base36.
pub fn base36_ms(now: DateTime<Utc>) -> String {
    let mut n = now.timestamp_millis().max(0) as u64;
    let mut digits = Vec::new();
    loop {
        digits.push(std::char::from_digit((n % 36) as u32, 36).unwrap());
        n /= 36;
        if n == 0 {
            break;
        }
    }
    digits.iter().rev().collect()
}
