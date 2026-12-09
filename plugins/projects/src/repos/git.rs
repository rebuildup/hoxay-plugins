//! Shared git primitives — Rust port of `packages/git-core/src/index.ts`
//! (+ `git-env.ts`), scoped to what rebuildup.projects needs.
//!
//! Every repository query is a `git` binary invocation via argv spawn —
//! no shell, no string interpolation of paths or revisions into command
//! text (ADR-0006). Ambient `GIT_*` variables are stripped before the
//! child sees them (#96); callers re-introduce trusted overrides
//! (e.g. `GIT_INDEX_FILE` for the scratch capture index) explicitly.

use std::collections::HashMap;
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const DEFAULT_TIMEOUT_MS: u64 = 10_000;

#[derive(Debug)]
pub enum GitErrorKind {
    GitMissing,
    Timeout,
    GitError,
    NotARepo,
    BareRepo,
}

impl GitErrorKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            GitErrorKind::GitMissing => "git_missing",
            GitErrorKind::Timeout => "timeout",
            GitErrorKind::GitError => "git_error",
            GitErrorKind::NotARepo => "not_a_repo",
            GitErrorKind::BareRepo => "bare_repo",
        }
    }
}

#[derive(Debug)]
pub struct GitError {
    pub kind: GitErrorKind,
    pub message: String,
}

impl GitError {
    pub fn new(kind: GitErrorKind, message: impl Into<String>) -> Self {
        GitError {
            kind,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for GitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}
impl std::error::Error for GitError {}

#[derive(Debug, Clone, Default)]
pub struct GitResult {
    pub stdout: String,
    pub stderr: String,
    pub code: i32,
}

#[derive(Debug, Clone, Default)]
pub struct BoundedResult {
    pub stdout: String,
    /// True when output hit `max_bytes` and the child was killed early.
    pub truncated: bool,
    /// UTF-8 byte length of the (possibly truncated) returned stdout.
    pub bytes: usize,
}

#[derive(Debug, Clone)]
pub struct RepoInfo {
    pub root: String,
    pub git_dir: String,
    pub git_common_dir: String,
    pub bare: bool,
}

#[derive(Debug, Clone, Default)]
pub struct GitOptions {
    pub timeout_ms: Option<u64>,
    /// `runGit` only: hard cap on accumulated stdout bytes.
    pub max_buffer: Option<usize>,
    /// `runGitBounded` only: byte cap; exceeding it truncates output.
    pub max_bytes: Option<usize>,
    /// Trusted internal env overrides (land before the safety pins).
    pub env: Option<HashMap<String, String>>,
}

// --- sanitized child env (port of git-env.ts) ---------------------------------

/// Exact `GIT_*` names removed from the inherited environment.
const STRIPPED_ENV_VARS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_INDEX_VERSION",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
    "GIT_QUARANTINE_PATH",
    "GIT_SHALLOW_FILE",
    "GIT_GRAFT_FILE",
    "GIT_CEILING_DIRECTORIES",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_LITERAL_PATHSPECS",
    "GIT_GLOB_PATHSPECS",
    "GIT_NOGLOB_PATHSPECS",
    "GIT_ICASE_PATHSPECS",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_NO_LAZY_FETCH",
    "GIT_DEFAULT_HASH",
    "GIT_DEFAULT_REF_FORMAT",
    "GIT_REFERENCE_BACKEND",
    "GIT_ATTR_SOURCE",
    "GIT_ATTR_NOSYSTEM",
    "GIT_EXEC_PATH",
    "GIT_EXTERNAL_DIFF",
    "GIT_EXTERNAL_DIFF_TRUST_EXIT_CODE",
    "GIT_DIFF_OPTS",
    "GIT_DIFF_PATH_COUNTER",
    "GIT_DIFF_PATH_TOTAL",
    "GIT_EDITOR",
    "GIT_SEQUENCE_EDITOR",
    "GIT_PAGER",
    "GIT_TEMPLATE_DIR",
    "GIT_REFLOG_ACTION",
    "GIT_REF_PARANOIA",
    "GIT_COMMIT_GRAPH_PARANOIA",
    "GIT_PROTOCOL",
    "GIT_PROTOCOL_FROM_USER",
    "GIT_REDIRECT_STDIN",
    "GIT_REDIRECT_STDOUT",
    "GIT_REDIRECT_STDERR",
    "GIT_CURL_VERBOSE",
];

const STRIPPED_ENV_PREFIXES: &[&str] = &[
    "GIT_TRACE",
    "GIT_CONFIG_KEY_",
    "GIT_CONFIG_VALUE_",
    "GIT_TEST_",
];

static EMPTY_ENV: std::sync::LazyLock<HashMap<String, String>> =
    std::sync::LazyLock::new(HashMap::new);

fn is_stripped(key: &str) -> bool {
    STRIPPED_ENV_VARS.contains(&key)
        || STRIPPED_ENV_PREFIXES
            .iter()
            .any(|prefix| key.starts_with(prefix))
}

/// Build the environment for a git child: `process.env` minus every
/// repo/index/object/config-redirecting `GIT_*` variable, with the
/// safety pins and caller `overrides` applied last.
fn sanitized_child_env(overrides: &HashMap<String, String>) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = Vec::new();
    for (key, value) in std::env::vars() {
        if is_stripped(&key) {
            continue;
        }
        env.push((key, value));
    }
    // Caller-supplied vars are trusted internal overrides; they land
    // before the safety pins so they cannot disable them.
    for (key, value) in overrides {
        env.retain(|(k, _)| k != key);
        env.push((key.clone(), value.clone()));
    }
    for (key, value) in [
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GIT_OPTIONAL_LOCKS", "0"),
        ("LC_ALL", "C"),
    ] {
        env.retain(|(k, _)| k != key);
        env.push((key.to_string(), value.to_string()));
    }
    env
}

// --- process plumbing -----------------------------------------------------------

struct ChildOutput {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// Read a pipe to EOF into a byte buffer. When `cap` is set and the
/// stream exceeds it, keep the capped prefix, signal `exceeded`, and
/// best-effort kill the child (mirrors the TS maxBuffer/maxBytes kill).
fn read_pipe<R: Read + Send + 'static>(
    mut reader: R,
    cap: Option<usize>,
    exceeded: Arc<AtomicBool>,
    child: Arc<Mutex<Child>>,
    truncate: bool,
) -> Vec<u8> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if let Some(limit) = cap {
                    let remaining = limit.saturating_sub(buf.len());
                    if n > remaining {
                        exceeded.store(true, Ordering::SeqCst);
                        if truncate {
                            buf.extend_from_slice(&chunk[..remaining]);
                        } else {
                            buf.extend_from_slice(&chunk[..n]);
                        }
                        let _ = child.lock().map(|mut c| c.kill());
                        // Drain nothing further; the child is dead.
                        break;
                    }
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            Err(_) => break,
        }
    }
    buf
}

/// Spawn `git <args>` in `cwd` with the sanitized env, bounded by
/// `timeout_ms`, collecting stdout/stderr. `stdout_cap`/`truncate`
/// implement the runGit maxBuffer and runGitBounded maxBytes semantics
/// respectively.
fn spawn_git(
    cwd: &str,
    args: &[&str],
    options: &GitOptions,
    stdout_cap: Option<usize>,
    truncate: bool,
) -> Result<(i32, ChildOutput, bool), GitError> {
    let timeout_ms = options.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS);

    let env = sanitized_child_env(options.env.as_ref().unwrap_or(&EMPTY_ENV));

    let mut command = Command::new("git");
    command
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW (windowsHide)
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            return Err(if err.kind() == std::io::ErrorKind::NotFound {
                GitError::new(GitErrorKind::GitMissing, "git executable not found on PATH")
            } else {
                GitError::new(GitErrorKind::GitError, err.to_string())
            });
        }
    };

    let stdout_pipe = child.stdout.take().expect("stdout piped");
    let stderr_pipe = child.stderr.take().expect("stderr piped");
    let child = Arc::new(Mutex::new(child));
    let exceeded = Arc::new(AtomicBool::new(false));

    let out_exceeded = exceeded.clone();
    let out_child = child.clone();
    let out_handle = thread::spawn(move || {
        read_pipe(stdout_pipe, stdout_cap, out_exceeded, out_child, truncate)
    });
    let err_child = child.clone();
    let err_handle = thread::spawn(move || {
        read_pipe(stderr_pipe, None, Arc::new(AtomicBool::new(false)), err_child, false)
    });

    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut timed_out = false;
    let code: i32;
    loop {
        {
            let mut guard = child.lock().unwrap();
            match guard.try_wait() {
                Ok(Some(status)) => {
                    code = status.code().unwrap_or(-1);
                    break;
                }
                Ok(None) => {}
                Err(_) => {
                    code = -1;
                    break;
                }
            }
        }
        if Instant::now() >= deadline {
            timed_out = true;
            let _ = child.lock().map(|mut c| c.kill());
            // Reap.
            let _ = child.lock().map(|mut c| c.wait());
            code = -1;
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }

    let stdout_bytes = out_handle.join().unwrap_or_default();
    let stderr_bytes = err_handle.join().unwrap_or_default();

    if timed_out {
        return Err(GitError::new(
            GitErrorKind::Timeout,
            format!(
                "git {} timed out after {}ms",
                args.first().copied().unwrap_or(""),
                timeout_ms
            ),
        ));
    }
    if exceeded.load(Ordering::SeqCst) && !truncate {
        return Err(GitError::new(
            GitErrorKind::GitError,
            "git output exceeded buffer limit",
        ));
    }

    Ok((
        code,
        ChildOutput {
            stdout: stdout_bytes,
            stderr: stderr_bytes,
        },
        exceeded.load(Ordering::SeqCst),
    ))
}

fn bytes_to_string(bytes: Vec<u8>) -> String {
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Run `git <args>` with `cwd` as the working directory. Resolves on any
/// exit code; callers inspect `code`. Rejects on spawn failure, timeout,
/// or stdout exceeding `max_buffer`.
pub fn run_git(cwd: &str, args: &[&str], options: &GitOptions) -> Result<GitResult, GitError> {
    let max_buffer = options.max_buffer.unwrap_or(16 * 1024 * 1024);
    let (code, output, _) = spawn_git(cwd, args, options, Some(max_buffer), false)?;
    Ok(GitResult {
        stdout: bytes_to_string(output.stdout),
        stderr: bytes_to_string(output.stderr),
        code,
    })
}

/// Run git and require exit code 0; map failures to GitError.
pub fn git_ok(cwd: &str, args: &[&str], options: &GitOptions) -> Result<String, GitError> {
    let result = run_git(cwd, args, options)?;
    if result.code != 0 {
        let detail = {
            let stderr = result.stderr.trim();
            if !stderr.is_empty() {
                stderr.to_string()
            } else {
                let stdout = result.stdout.trim();
                if !stdout.is_empty() {
                    stdout.to_string()
                } else {
                    format!("exit {}", result.code)
                }
            }
        };
        return Err(GitError::new(
            GitErrorKind::GitError,
            format!("git {}: {}", args.join(" "), detail),
        ));
    }
    Ok(result.stdout)
}

/// Run `git <args>` streaming stdout with a hard byte cap. When the cap
/// is exceeded the child is killed and the result resolves with
/// `truncated: true` and the capped prefix. Non-zero exit without
/// truncation rejects as GitError.
pub fn run_git_bounded(
    cwd: &str,
    args: &[&str],
    options: &GitOptions,
) -> Result<BoundedResult, GitError> {
    let max_bytes = options.max_bytes.unwrap_or(256 * 1024);
    let (code, output, truncated) = spawn_git(cwd, args, options, Some(max_bytes), true)?;
    if !truncated && code != 0 {
        let detail = {
            let stderr = output.stderr;
            let stderr = bytes_to_string(stderr);
            let stderr = stderr.trim();
            if !stderr.is_empty() {
                stderr.to_string()
            } else {
                format!("exit {}", code)
            }
        };
        return Err(GitError::new(
            GitErrorKind::GitError,
            format!("git {}: {}", args.join(" "), detail),
        ));
    }
    let stdout = bytes_to_string(output.stdout);
    Ok(BoundedResult {
        bytes: stdout.len(),
        stdout,
        truncated,
    })
}

/// Resolve the repository containing `cwd`. Throws `not_a_repo` when
/// cwd is outside every work tree and `bare_repo` for bare repositories.
pub fn resolve_repo(cwd: &str, options: &GitOptions) -> Result<RepoInfo, GitError> {
    let top = match git_ok(cwd, &["rev-parse", "--show-toplevel"], options) {
        Ok(top) => top.trim().to_string(),
        Err(err) => {
            if matches!(err.kind, GitErrorKind::GitError)
                && err.message.to_lowercase().contains("not a git repository")
            {
                return Err(GitError::new(
                    GitErrorKind::NotARepo,
                    format!("no git work tree contains: {cwd}"),
                ));
            }
            return Err(err);
        }
    };
    let git_dir = git_ok(&top, &["rev-parse", "--absolute-git-dir"], options)?
        .trim()
        .to_string();
    let git_common_dir = git_ok(
        &top,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        options,
    )?
    .trim()
    .to_string();
    let bare = git_ok(&top, &["rev-parse", "--is-bare-repository"], options)?
        .trim()
        == "true";
    if bare {
        return Err(GitError::new(
            GitErrorKind::BareRepo,
            format!("bare repository has no work tree: {top}"),
        ));
    }
    Ok(RepoInfo {
        root: top,
        git_dir,
        git_common_dir,
        bare,
    })
}

///
/// Repository identity for cross-checkout grouping: the normalized
/// `origin` remote URL when present, else the repo root path.
/// Normalizes scp-like (`git@host:org/repo.git`) and https forms plus
/// host casing, a non-default port, and a trailing `.git`/`/` so clones
/// of the same repository compare equal. Path case is preserved
/// verbatim. Port of `normalizeRemoteUrl` in packages/git-core.
pub fn normalize_remote_url(url: &str) -> String {
    let trimmed = url.trim();
    // Try the scheme-URL form first (mirrors `new URL` + host/pathname).
    if let Some((host, path_part)) = parse_url_identity(trimmed) {
        let host = host.to_lowercase();
        let path_part = strip_trailing_git_and_slashes(&path_part);
        return format!("{host}{path_part}");
    }
    // scp-like `user@host:path` form — scheme'd URLs must never reach
    // this branch.
    if let Some((host, path_part)) = parse_scp_like(trimmed) {
        let host = host.to_lowercase();
        let path_part = strip_trailing_git_and_slashes(&path_part);
        return format!("{host}/{path_part}");
    }
    strip_trailing_git_and_slashes(trimmed)
}

/// Parse `scheme://...` into (host-with-nondefault-port, pathname).
/// Returns None when the string is not a scheme URL (mirrors the TS
/// `new URL` try/catch — only strings with `://` and a host parse).
fn parse_url_identity(s: &str) -> Option<(String, String)> {
    let rest = s.split_once("://")?.1;
    if rest.is_empty() {
        return None;
    }
    // Strip userinfo.
    let after_userinfo = match rest.rfind('@') {
        Some(i) => &rest[i + 1..],
        None => rest,
    };
    let (authority, path) = match after_userinfo.find('/') {
        Some(i) => (&after_userinfo[..i], &after_userinfo[i..]),
        None => (after_userinfo, ""),
    };
    if authority.is_empty() {
        return None;
    }
    // host = hostname[:port] lowercased; IPv6 brackets preserved.
    Some((authority.to_lowercase(), path.to_string()))
}

/// scp-like `user@host:path` — mirrors the TS regex
/// `^([^@\s]+)@([^:\s]+):(.+)$`: user is everything before the first
/// `@` (no `@`/whitespace), host is everything up to the first `:`
/// (no `:`/whitespace — `@` IS allowed), path is the non-empty rest.
fn parse_scp_like(s: &str) -> Option<(String, String)> {
    let at = s.find('@')?;
    let user = &s[..at];
    let rest = &s[at + 1..];
    if user.is_empty() || user.chars().any(char::is_whitespace) {
        return None;
    }
    let colon = rest.find(':')?;
    let host = &rest[..colon];
    let path = &rest[colon + 1..];
    if host.is_empty()
        || host.chars().any(char::is_whitespace)
        || path.is_empty()
        || s.chars().any(char::is_whitespace)
    {
        return None;
    }
    Some((host.to_string(), path.to_string()))
}

fn strip_trailing_git_and_slashes(s: &str) -> String {
    let mut out = s.to_string();
    // `.git` suffix (case-insensitive) then trailing slashes — TS does
    // `.replace(/\.git$/i, "").replace(/\/+$/, "")` in that order.
    if out.len() >= 4 && out[out.len() - 4..].eq_ignore_ascii_case(".git") {
        out.truncate(out.len() - 4);
    }
    while out.ends_with('/') {
        out.pop();
    }
    out
}

/// Fetch URL of `origin` (falling back to the first remote), normalized.
/// Port of `repoRemoteIdentity` in packages/git-core.
pub fn repo_remote_identity(
    repo_root: &str,
    options: &GitOptions,
) -> Result<Option<String>, GitError> {
    let names_raw = git_ok(repo_root, &["remote"], options)?;
    let names: Vec<&str> = names_raw
        .split('\n')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let preferred = if names.contains(&"origin") {
        Some("origin")
    } else {
        names.first().copied()
    };
    let preferred = match preferred {
        Some(p) => p,
        None => return Ok(None),
    };
    let url = git_ok(repo_root, &["remote", "get-url", preferred], options)?;
    Ok(Some(normalize_remote_url(url.trim())))
}
