//! Git/forge context adapter for rebuildup.textgen — native Rust
//! port of `gitcontext.ts`.
//!
//! The git-related tasks (`branch_name`, `commit_message`,
//! `pr_content`) need repository context: staged/unstaged diffs,
//! commit lists, forge PR state, and repository conventions. All of
//! it is gathered through the `rebuildup.git` plugin's public
//! read-only CLI contract (`herdr-plugins.git/v1`) — the same
//! cross-plugin consumption pattern as `rebuildup.usage` →
//! `rebuildup.conversations` (ADR-0013). Other plugins' state files
//! are never read, and git/forge mutations are never invoked —
//! generation stays strictly separated from execution (ADR-0017).
//!
//! Repository *content* convention files (AGENTS.md, commitlint
//! config, CONTRIBUTING.md) are read directly from the repo root
//! reported by git-v1 `status` — that is the target repository,
//! not plugin state.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::input::js_len;
use crate::model::{
    PipelineError, PipelineResult, TaskKind, TextgenError,
};
use crate::pluginroot::{
    resolve_plugin_root, run_plugin_cli, PluginCliCallOptions, PluginCliRunResult,
    PluginRootResolution,
};

pub const GIT_PLUGIN_ID: &str = "rebuildup.git";
pub const GIT_CONTRACT: &str = "herdr-plugins.git/v1";

/// Tasks that can source their input from a pane's repository.
pub fn is_git_task(kind: TaskKind) -> bool {
    matches!(
        kind,
        TaskKind::BranchName | TaskKind::CommitMessage | TaskKind::PrContent
    )
}

///
/// Resolve the rebuildup.git plugin root. Never panics — failures
/// are structured for the CLI error envelope.
pub fn resolve_git_plugin_root(explicit: Option<&str>) -> PluginRootResolution {
    let resolved = resolve_plugin_root(GIT_PLUGIN_ID, explicit);
    match resolved {
        PluginRootResolution::Err { .. } => {
            if let Some(explicit) = explicit {
                if !explicit.is_empty() {
                    return PluginRootResolution::Err {
                        error: format!(
                            "git plugin root {} is not a {} plugin",
                            js_path_resolve(explicit),
                            GIT_PLUGIN_ID
                        ),
                    };
                }
            }
            PluginRootResolution::Err {
                error: format!(
                    "{} plugin not found; install it or pass --git-root / set \
                     gitPluginRoot in config.json (resolution: override → sibling → herdr plugin list)",
                    GIT_PLUGIN_ID
                ),
            }
        }
        ok => ok,
    }
}

/// Node `path.resolve(p)` lexical equivalent: join with cwd when
/// relative, then normalize `.`/`..` segments without touching the
/// filesystem.
fn js_path_resolve(p: &str) -> String {
    let abs = if Path::new(p).is_absolute() {
        PathBuf::from(p)
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(p)
    };
    let mut absolute = false;
    let mut out: Vec<String> = Vec::new();
    for comp in abs.components() {
        use std::path::Component;
        match comp {
            Component::RootDir => absolute = true,
            Component::CurDir => {}
            Component::ParentDir => {
                if out.last().is_some_and(|s| !s.is_empty()) {
                    out.pop();
                }
            }
            Component::Normal(s) => out.push(s.to_string_lossy().to_string()),
            Component::Prefix(_) => {}
        }
    }
    let joined = out.join("/");
    if absolute {
        if joined.is_empty() {
            "/".to_string()
        } else {
            format!("/{joined}")
        }
    } else if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

// --- git CLI invocation ---------------------------------------------------------

fn git_fail(message: impl Into<String>, kind: &str) -> PipelineError {
    PipelineError::Textgen(TextgenError::simple("git_cli_failed", kind, message))
}

fn git_fail_details(
    code: &str,
    kind: &str,
    message: impl Into<String>,
    details: Map<String, Value>,
) -> PipelineError {
    PipelineError::Textgen(TextgenError::new(code, kind, message, details))
}

///
/// Invoke a git-plugin command and return its JSON payload. Verifies
/// the `herdr-plugins.git/v1` contract on every response — a plugin
/// that answers with a different contract is an error, never
/// silently trusted.
pub fn git_command(
    root: &Path,
    args: &[String],
    call: &PluginCliCallOptions,
) -> PipelineResult<Value> {
    let run: PluginCliRunResult = run_plugin_cli(root, GIT_PLUGIN_ID, args, call)
        .map_err(|e| PipelineError::Textgen(TextgenError::simple("git_cli_failed", "git_error", e.to_string())))?;

    if run.status != 0 || run.json.is_none() {
        let mut detail = run.stderr.trim().to_string();
        if let Ok(err_json) = serde_json::from_str::<Value>(run.stderr.trim()) {
            let err_obj = err_json.get("error").cloned().unwrap_or(Value::Null);
            if let Some(msg) = err_obj.get("message").and_then(|m| m.as_str()) {
                detail = msg.to_string();
            }
            if let Some(kind) = err_obj.get("kind").and_then(|k| k.as_str()) {
                return Err(git_fail(
                    format!(
                        "git plugin {} failed: {}",
                        args.first().map(|s| s.as_str()).unwrap_or(""),
                        detail
                    ),
                    kind,
                ));
            }
        }
        let fallback = if detail.is_empty() {
            run.stdout.chars().take(400).collect::<String>()
        } else {
            detail.clone()
        };
        return Err(git_fail(
            format!(
                "git plugin {} failed (exit {}): {}",
                args.first().map(|s| s.as_str()).unwrap_or(""),
                run.status,
                fallback
            ),
            "git_error",
        ));
    }
    let json = run.json.unwrap();
    if json.get("contract").and_then(|c| c.as_str()) != Some(GIT_CONTRACT) {
        let mut details = Map::new();
        details.insert("expected".into(), Value::String(GIT_CONTRACT.to_string()));
        return Err(git_fail_details(
            "git_contract_mismatch",
            "git_error",
            format!(
                "git plugin returned unexpected contract {}",
                js_string_value(json.get("contract").unwrap_or(&Value::Null))
            ),
            details,
        ));
    }
    Ok(json)
}

/// JS `String(value)` for the contract field (arbitrary JSON).
fn js_string_value(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => crate::input::js_string(&Value::Number(n.clone())),
        Value::Array(_) | Value::Object(_) => "[object Object]".to_string(),
    }
}

// --- context collection ---------------------------------------------------------

#[derive(Debug, Clone)]
pub struct GitContextOptions {
    pub task: TaskKind,
    pub pane: String,
    pub git_root: String,
    /// Byte cap forwarded to git diff/compare --max-bytes.
    pub diff_max_bytes: Option<u64>,
    pub session: Option<String>,
    pub socket_path: Option<String>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct GitContextResult {
    /// Collected task-input fields (subset of the task's
    /// inputFields).
    pub input: Map<String, Value>,
    /// Human-readable provenance, e.g. "git-v1:status".
    pub sources: Vec<String>,
    pub warnings: Vec<String>,
    pub repo_root: Option<String>,
    pub branch: Option<String>,
}

const DIFF_MAX_BYTES: u64 = 120_000;
const CONVENTION_FILE_MAX_CHARS: usize = 8_000;
const CONVENTION_TOTAL_MAX_CHARS: usize = 40_000;

///
/// Repository convention files probed at the repo root, in
/// priority order. Presence is detected by stat; content is
/// capped. These are repository files (the generation target),
/// not plugin state.
const CONVENTION_FILES: &[&str] = &[
    "AGENTS.md",
    "CONTRIBUTING.md",
    ".github/CONTRIBUTING.md",
    ".commitlintrc",
    ".commitlintrc.json",
    ".commitlintrc.yaml",
    ".commitlintrc.yml",
    "commitlint.config.js",
    "commitlint.config.cjs",
    "commitlint.config.mjs",
    "commitlint.config.ts",
];

fn read_conventions(repo_root: &str) -> (Option<String>, Vec<String>) {
    let mut warnings: Vec<String> = Vec::new();
    let mut sections: Vec<String> = Vec::new();
    let mut total = 0usize;
    for rel in CONVENTION_FILES {
        if total >= CONVENTION_TOTAL_MAX_CHARS {
            break;
        }
        let file = Path::new(repo_root).join(rel);
        // stat → isFile → read utf8; absent/unreadable is silent.
        let Ok(meta) = std::fs::metadata(&file) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&file) else {
            continue;
        };
        // JS `raw.slice(0, 8000)` / `.length` count UTF-16 code
        // units; char-counting is equivalent except for unpaired
        // surrogates (impossible in valid UTF-8 Rust strings) and
        // astral chars, where JS counts 2 — js_len keeps the total
        // budget honest.
        let capped: String = raw.chars().take(CONVENTION_FILE_MAX_CHARS).collect();
        total += js_len(&capped);
        sections.push(format!("### {rel}\n\n{capped}"));
    }
    if sections.is_empty() {
        return (None, warnings);
    }
    if total >= CONVENTION_TOTAL_MAX_CHARS {
        warnings.push("repository conventions truncated at conventions budget".to_string());
    }
    (Some(sections.join("\n\n")), warnings)
}

fn js_str(value: &Value) -> Option<String> {
    match value {
        Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
        _ => None,
    }
}

fn js_num(value: &Value) -> Option<f64> {
    value.as_f64().filter(|n| n.is_finite())
}

#[derive(Debug, Clone)]
struct StatusSummary {
    repo_root: Option<String>,
    branch: Option<String>,
    changes: Option<Changes>,
}

#[derive(Debug, Clone, Copy)]
struct Changes {
    staged: u64,
    unstaged: u64,
    untracked: u64,
    conflicted: u64,
}

fn collect_status(
    root: &Path,
    pane: &str,
    call: &PluginCliCallOptions,
) -> PipelineResult<StatusSummary> {
    let payload = git_command(root, &["status".into(), pane.to_string()], call)?;
    let empty = Value::Object(Map::new());
    let repo = payload.get("repo").filter(|v| v.is_object()).unwrap_or(&empty);
    let branch = payload.get("branch").filter(|v| v.is_object()).unwrap_or(&empty);
    let changes = payload.get("changes").filter(|v| v.is_object()).unwrap_or(&empty);
    if repo.get("bare").and_then(|b| b.as_bool()) == Some(true) {
        return Err(PipelineError::Textgen(TextgenError::simple(
            "git_bare_repo",
            "git_error",
            "pane repository is bare",
        )));
    }
    Ok(StatusSummary {
        repo_root: js_str(repo.get("root").unwrap_or(&Value::Null)),
        branch: js_str(branch.get("name").unwrap_or(&Value::Null)),
        changes: Some(Changes {
            staged: js_num(changes.get("staged").unwrap_or(&Value::Null))
                .unwrap_or(0.0)
                .max(0.0) as u64,
            unstaged: js_num(changes.get("unstaged").unwrap_or(&Value::Null))
                .unwrap_or(0.0)
                .max(0.0) as u64,
            untracked: js_num(changes.get("untracked").unwrap_or(&Value::Null))
                .unwrap_or(0.0)
                .max(0.0) as u64,
            conflicted: js_num(changes.get("conflicted").unwrap_or(&Value::Null))
                .unwrap_or(0.0)
                .max(0.0) as u64,
        }),
    })
}

fn changes_summary(changes: Option<&Changes>) -> String {
    let Some(c) = changes else {
        return String::new();
    };
    let total = c.staged + c.unstaged + c.untracked + c.conflicted;
    format!(
        "{} changed file{} (staged {}, unstaged {}, untracked {}, conflicted {})",
        total,
        if total == 1 { "" } else { "s" },
        c.staged,
        c.unstaged,
        c.untracked,
        c.conflicted
    )
}

fn call_options(options: &GitContextOptions) -> PluginCliCallOptions {
    PluginCliCallOptions {
        session: options.session.clone(),
        socket_path: options.socket_path.clone(),
        timeout_ms: options.timeout_ms,
    }
}

///
/// Collect the task input fields for a git task from a pane's
/// repository. Read-only by construction: only git-v1
/// `status`/`files`/`diff`/`log`/`compare`/`pr status` are invoked.
/// Per-source soft failures (e.g. `pr status` without gh) become
/// warnings so generation can still proceed.
pub fn collect_git_context(options: &GitContextOptions) -> PipelineResult<GitContextResult> {
    let task = options.task;
    if !is_git_task(task) {
        let mut details = Map::new();
        let mut git_tasks: Vec<Value> = ["branch_name", "commit_message", "pr_content"]
            .iter()
            .map(|s| Value::String((*s).to_string()))
            .collect();
        git_tasks.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
        details.insert("git_tasks".into(), Value::Array(git_tasks));
        return Err(git_fail_details(
            "git_task_unsupported",
            "bad_request",
            format!("task {} does not consume git context", task.as_str()),
            details,
        ));
    }
    let call = call_options(options);
    let root = PathBuf::from(&options.git_root);
    let mut sources: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut input: Map<String, Value> = Map::new();
    let diff_max = options.diff_max_bytes.unwrap_or(DIFF_MAX_BYTES);

    let status = collect_status(&root, &options.pane, &call)?;
    sources.push("git-v1:status".to_string());
    let repo_root = status.repo_root.clone();

    if task == TaskKind::BranchName {
        let summary = changes_summary(status.changes.as_ref());
        if !summary.is_empty() {
            input.insert(
                "change_summary".into(),
                Value::String(format!(
                    "Repository {} on branch {}: {}",
                    repo_root.as_deref().unwrap_or("?"),
                    status.branch.as_deref().unwrap_or("?"),
                    summary
                )),
            );
        }
        let diff = git_command(
            &root,
            &[
                "diff".into(),
                options.pane.clone(),
                "--stat".into(),
                "--max-bytes".into(),
                diff_max.to_string(),
            ],
            &call,
        )?;
        sources.push("git-v1:diff --stat".to_string());
        let mut text = js_str(diff.get("stat_output").unwrap_or(&Value::Null)).unwrap_or_default();
        if diff.get("truncated").and_then(|t| t.as_bool()) == Some(true) {
            text.push_str("\n[diff truncated by --max-bytes]");
        }
        if !text.trim().is_empty() {
            input.insert("diff".into(), Value::String(text));
        }
        return Ok(GitContextResult {
            input,
            sources,
            warnings,
            repo_root,
            branch: status.branch,
        });
    }

    if task == TaskKind::CommitMessage {
        // Staged diff is the commit candidate's subject; fall back
        // to the unstaged worktree diff with an explicit scope note
        // when nothing is staged (never silently mix scopes).
        let mut diff_payload = git_command(
            &root,
            &[
                "diff".into(),
                options.pane.clone(),
                "--staged".into(),
                "--max-bytes".into(),
                diff_max.to_string(),
            ],
            &call,
        )?;
        sources.push("git-v1:diff --staged".to_string());
        let mut patch =
            js_str(diff_payload.get("output").unwrap_or(&Value::Null)).unwrap_or_default();
        if patch.trim().is_empty() {
            diff_payload = git_command(
                &root,
                &[
                    "diff".into(),
                    options.pane.clone(),
                    "--max-bytes".into(),
                    diff_max.to_string(),
                ],
                &call,
            )?;
            sources.push("git-v1:diff (unstaged fallback)".to_string());
            patch = js_str(diff_payload.get("output").unwrap_or(&Value::Null))
                .unwrap_or_default();
            if !patch.trim().is_empty() {
                patch = format!(
                    "# scope: nothing staged; this is the unstaged worktree diff\n\n{patch}"
                );
            }
        }
        if diff_payload.get("truncated").and_then(|t| t.as_bool()) == Some(true) {
            patch.push_str("\n[diff truncated by --max-bytes]");
        }
        if !patch.trim().is_empty() {
            input.insert("diff".into(), Value::String(patch));
        }

        if let Some(root_str) = repo_root.clone() {
            let (conventions, conv_warnings) = read_conventions(&root_str);
            if let Some(text) = conventions {
                input.insert("conventions".into(), Value::String(text));
                sources.push("repo:convention-files".to_string());
            }
            warnings.extend(conv_warnings);
        }
        return Ok(GitContextResult {
            input,
            sources,
            warnings,
            repo_root,
            branch: status.branch,
        });
    }

    // pr_content
    let (mut patch, patch_truncated);
    match git_command(
        &root,
        &[
            "compare".into(),
            options.pane.clone(),
            "--max-bytes".into(),
            diff_max.to_string(),
        ],
        &call,
    ) {
        Ok(compare) => {
            sources.push("git-v1:compare".to_string());
            patch = js_str(compare.get("patch").unwrap_or(&Value::Null)).unwrap_or_default();
            patch_truncated =
                compare.get("patch_truncated").and_then(|t| t.as_bool()) == Some(true);
        }
        Err(err) => {
            // No upstream/base is a legitimate repo state, not a
            // generation blocker: fall back to the worktree diff and
            // say so.
            warnings.push(format!(
                "compare unavailable ({}); falling back to worktree diff",
                err.message()
            ));
            let diff = git_command(
                &root,
                &[
                    "diff".into(),
                    options.pane.clone(),
                    "--max-bytes".into(),
                    diff_max.to_string(),
                ],
                &call,
            )?;
            sources.push("git-v1:diff (compare fallback)".to_string());
            patch = js_str(diff.get("output").unwrap_or(&Value::Null)).unwrap_or_default();
            patch_truncated = diff.get("truncated").and_then(|t| t.as_bool()) == Some(true);
            if !patch.trim().is_empty() {
                patch = format!(
                    "# scope: worktree diff (no compare base available)\n\n{patch}"
                );
            }
        }
    }
    if patch_truncated {
        patch.push_str("\n[patch truncated by --max-bytes]");
    }
    if !patch.trim().is_empty() {
        input.insert("diff".into(), Value::String(patch));
    }

    let log = git_command(
        &root,
        &["log".into(), options.pane.clone(), "--limit".into(), "30".into()],
        &call,
    )?;
    sources.push("git-v1:log".to_string());
    let commits = log.get("commits").and_then(|c| c.as_array()).cloned().unwrap_or_default();
    let commit_lines: Vec<String> = commits
        .iter()
        .filter_map(|c| {
            if !c.is_object() {
                return None;
            }
            let sha = js_str(c.get("sha").unwrap_or(&Value::Null))?;
            let subject = js_str(c.get("subject").unwrap_or(&Value::Null))?;
            Some(format!("{} {}", sha.chars().take(10).collect::<String>(), subject))
        })
        .collect();
    if !commit_lines.is_empty() {
        input.insert("commits".into(), Value::String(commit_lines.join("\n")));
    }

    // Related issue/PR references mentioned in commit subjects and
    // the branch name (`#123`, `owner/repo#123`).
    let ref_re = regex::Regex::new(r"(?-u)(#\d+\b|[\w.-]+/[\w.-]+#\d+\b)").unwrap();
    let mut refs: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut haystacks: Vec<String> = Vec::new();
    haystacks.push(status.branch.clone().unwrap_or_default());
    haystacks.extend(commit_lines.iter().cloned());
    for text in &haystacks {
        for m in ref_re.find_iter(text) {
            refs.insert(m.as_str().to_string());
        }
    }
    if !refs.is_empty() {
        input.insert("issue_refs".into(), Value::String(refs.into_iter().collect::<Vec<_>>().join(", ")));
    }

    // Forge context: the open PR for this branch, when gh is
    // available. Soft-fail — a missing gh/auth must not block
    // generation.
    match git_command(
        &root,
        &["pr".into(), "status".into(), options.pane.clone()],
        &call,
    ) {
        Ok(pr_status) => {
            sources.push("git-v1:pr status".to_string());
            if let Some(pr) = pr_status.get("pr").filter(|v| v.is_object()) {
                let mut ctx = Map::new();
                ctx.insert(
                    "number".into(),
                    js_num(pr.get("number").unwrap_or(&Value::Null))
                        .map(crate::input::js_num_value)
                        .unwrap_or(Value::Null),
                );
                ctx.insert(
                    "title".into(),
                    js_str(pr.get("title").unwrap_or(&Value::Null))
                        .map(Value::String)
                        .unwrap_or(Value::Null),
                );
                ctx.insert(
                    "state".into(),
                    js_str(pr.get("state").unwrap_or(&Value::Null))
                        .map(Value::String)
                        .unwrap_or(Value::Null),
                );
                ctx.insert(
                    "isDraft".into(),
                    Value::Bool(
                        pr.get("isDraft").and_then(|b| b.as_bool()) == Some(true),
                    ),
                );
                ctx.insert(
                    "url".into(),
                    js_str(pr.get("url").unwrap_or(&Value::Null))
                        .map(Value::String)
                        .unwrap_or(Value::Null),
                );
                ctx.insert(
                    "headRefName".into(),
                    js_str(pr.get("headRefName").unwrap_or(&Value::Null))
                        .map(Value::String)
                        .unwrap_or(Value::Null),
                );
                ctx.insert(
                    "baseRefName".into(),
                    js_str(pr.get("baseRefName").unwrap_or(&Value::Null))
                        .map(Value::String)
                        .unwrap_or(Value::Null),
                );
                if let Some(body) = js_str(pr.get("body").unwrap_or(&Value::Null)) {
                    ctx.insert(
                        "body".into(),
                        Value::String(body.chars().take(4_000).collect()),
                    );
                }
                input.insert(
                    "pr_context".into(),
                    Value::String(
                        serde_json::to_string(&Value::Object(ctx)).unwrap_or_default(),
                    ),
                );
            }
        }
        Err(err) => {
            warnings.push(format!(
                "forge context unavailable: {}",
                err.message()
            ));
        }
    }

    Ok(GitContextResult {
        input,
        sources,
        warnings,
        repo_root,
        branch: status.branch,
    })
}
