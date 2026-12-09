//! Repo ↔ worktree/diff read association for rebuildup.projects
//! (#184, design verdict ADR-0029 §2) — Rust port of
//! `plugins/projects/src/worktrees.ts`.
//!
//! For each registry member repo root the plugin asks herdr
//! `worktree.list` (`trust_repository: false`) and cross-checks
//! `source.repo_root` against the member root. Each returned checkout is
//! verified with the same `git rev-parse --git-common-dir` identity
//! primitive the #180 triggers use.
//!
//! Diff surface constraint: `herdr-plugins.git/v1` is pane-addressed.
//! A worktree with `open_workspace_id` resolves to panes via
//! `session.snapshot`, and each pane gets (a) pane-addressed git-v1
//! command pointers and (b) a live `status` summary fetched through the
//! sibling git plugin's public CLI (ADR-0013 env-pin spawn).

use std::path::Path;
use std::sync::Mutex;

use hoxay_herdr_client::commands::CallOptions;
use hoxay_herdr_client::snapshot::SessionSnapshot;
use hoxay_herdr_client::socket::{request, ClientError};
use hoxay_herdr_client::target::resolve_socket_path;
use serde_json::{json, Value};

use crate::git::{resolve_repo, GitOptions, RepoInfo};
use crate::model::{canonical_repo_root, inspect_repo, RepoLiveInfo};
use crate::plugincli::{
    run_git_plugin_cli, GitPluginCliCall, GitPluginCliResult, GitPluginRootResolution,
    GIT_CONTRACT,
};

/// Bound on sibling-CLI `status` spawns per member repo (all worktrees).
pub const MAX_GIT_STATUS_CALLS: usize = 8;

#[derive(Debug, Clone, serde::Serialize)]
pub struct WorktreeGitStatus {
    pub contract: &'static str,
    pub ok: bool,
    pub repo_root: Option<String>,
    pub branch: Option<String>,
    pub detached: bool,
    pub changes: Option<Changes>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Changes {
    pub staged: i64,
    pub unstaged: i64,
    pub untracked: i64,
    pub conflicted: i64,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct WorktreePaneRef {
    pub pane_id: String,
    pub workspace_id: Option<String>,
    pub cwd: Option<String>,
    pub commands: PaneCommands,
    pub status: Option<WorktreeGitStatus>,
    pub status_error: Option<StatusError>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct PaneCommands {
    pub status: String,
    pub diff: String,
    pub files: String,
    pub compare: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct StatusError {
    pub kind: String,
    pub message: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct AssociatedWorktree {
    pub path: String,
    pub branch: Option<String>,
    pub dirty: Option<bool>,
    pub has_submodules: Option<bool>,
    pub is_linked_worktree: bool,
    pub is_bare: bool,
    pub is_detached: bool,
    pub is_prunable: bool,
    pub label: Option<String>,
    pub open_workspace_id: Option<String>,
    pub panes: Vec<WorktreePaneRef>,
    pub panes_unavailable: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct WorktreeAssociationSkip {
    pub path: String,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(untagged)]
pub enum WorktreeAssociation {
    Ok {
        ok: bool,
        worktrees: Vec<AssociatedWorktree>,
        skipped: Vec<WorktreeAssociationSkip>,
    },
    Err {
        ok: bool,
        error: AssocError,
    },
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct AssocError {
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

fn str_field(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn bool_field(value: Option<&Value>) -> bool {
    value.map(|v| v == &Value::Bool(true)).unwrap_or(false)
}

/// True for socket-level failures (not RPC errors, not GitError).
fn is_connection_error(err: &ClientError) -> bool {
    !matches!(err, ClientError::Rpc(_))
}

fn pane_commands(pane_id: &str) -> PaneCommands {
    PaneCommands {
        status: format!("status {pane_id}"),
        diff: format!("diff {pane_id}"),
        files: format!("files {pane_id}"),
        compare: format!("compare {pane_id} <base> <head>"),
    }
}

fn change_count(value: Option<&Value>) -> Option<i64> {
    value.and_then(Value::as_i64).filter(|v| *v >= 0)
}

///
/// Fetch a compact `status` summary for one pane through the sibling
/// git plugin CLI. Returns a structured result — plugin absence, spawn
/// failure, non-zero exit, contract mismatch, and git-plugin errors all
/// degrade to `status: null` + `status_error`.
fn fetch_pane_git_status(
    git_root: Option<&Path>,
    git_root_error: Option<&str>,
    pane_id: &str,
    socket_path: &str,
    timeout_ms: u64,
) -> (Option<WorktreeGitStatus>, Option<StatusError>) {
    let root = match git_root {
        Some(r) => r,
        None => {
            return (
                None,
                Some(StatusError {
                    kind: "plugin_unavailable".to_string(),
                    message: git_root_error
                        .unwrap_or("git plugin unavailable")
                        .to_string(),
                }),
            )
        }
    };
    let args = vec!["status".to_string(), pane_id.to_string()];
    let run: GitPluginCliResult = match run_git_plugin_cli(
        root,
        &args,
        &GitPluginCliCall {
            socket_path: socket_path.to_string(),
            timeout_ms,
        },
    ) {
        Ok(r) => r,
        Err(err) => {
            return (
                None,
                Some(StatusError {
                    kind: "spawn_error".to_string(),
                    message: err.to_string(),
                }),
            )
        }
    };
    let json = match &run.json {
        Some(j) if run.status == 0 => j.clone(),
        _ => {
            let kind = run
                .error
                .as_ref()
                .map(|(k, _)| k.clone())
                .unwrap_or_else(|| "git_plugin_error".to_string());
            let message = run
                .error
                .as_ref()
                .map(|(_, m)| m.clone())
                .or_else(|| {
                    let t = run.stderr.trim();
                    if !t.is_empty() {
                        Some(t.chars().take(300).collect::<String>())
                    } else {
                        None
                    }
                })
                .unwrap_or_else(|| format!("git plugin status exited {}", run.status));
            return (
                None,
                Some(StatusError { kind, message }),
            )
        }
    };
    if json.get("contract").and_then(Value::as_str) != Some(GIT_CONTRACT) {
        let got = json
            .get("contract")
            .map(|v| match v {
                Value::String(s) => s.clone(),
                Value::Null => "null".to_string(),
                other => other.to_string(),
            })
            .unwrap_or_else(|| "undefined".to_string());
        return (
            None,
            Some(StatusError {
                kind: "contract_mismatch".to_string(),
                message: format!("expected {GIT_CONTRACT}, got {got}"),
            }),
        );
    }
    let changes = json.get("changes").filter(|c| c.is_object());
    let staged = change_count(changes.and_then(|c| c.get("staged")));
    let unstaged = change_count(changes.and_then(|c| c.get("unstaged")));
    let untracked = change_count(changes.and_then(|c| c.get("untracked")));
    let conflicted = change_count(changes.and_then(|c| c.get("conflicted")));
    let changes_out = match (staged, unstaged, untracked, conflicted) {
        (Some(s), Some(u), Some(t), Some(c)) => Some(Changes {
            staged: s,
            unstaged: u,
            untracked: t,
            conflicted: c,
        }),
        _ => None,
    };
    (
        Some(WorktreeGitStatus {
            contract: GIT_CONTRACT,
            ok: true,
            repo_root: json
                .get("repo")
                .and_then(|r| r.get("root"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            branch: json
                .get("branch")
                .and_then(|b| b.get("name"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            detached: json
                .get("branch")
                .and_then(|b| b.get("detached"))
                .map(|v| v == &Value::Bool(true))
                .unwrap_or(false),
            changes: changes_out,
        }),
        None,
    )
}

pub struct AssociateOptions<'a> {
    /// Socket/session targeting for `worktree.list` + `session.snapshot`.
    pub call: &'a CallOptions,
    pub timeout_ms: u64,
    /// Pre-fetched snapshot; None when unavailable.
    pub snapshot: Option<&'a SessionSnapshot>,
    ///
    /// Lazy git-plugin root resolver, invoked at most once per `repos
    /// list` call and only when at least one pane needs a status fetch.
    pub resolve_git_root: &'a dyn Fn() -> GitPluginRootResolution,
}

///
/// Associate one registry member repo with herdr worktrees.
/// `member_root` must already be a reachable git work tree.
pub fn associate_repo_worktrees(
    member_root: &str,
    options: &AssociateOptions,
) -> WorktreeAssociation {
    let git_options = GitOptions {
        timeout_ms: Some(options.timeout_ms),
        ..Default::default()
    };

    // Member identity: git-common-dir is the authoritative same-repo key.
    let member_info: RepoInfo = match resolve_repo(member_root, &git_options) {
        Ok(info) => info,
        Err(err) => {
            return WorktreeAssociation::Err {
                ok: false,
                error: AssocError {
                    reason: err.kind.as_str().to_string(),
                    detail: Some(err.message.clone()),
                },
            }
        }
    };
    let member_common_dir = canonical_repo_root(&member_info.git_common_dir);

    let listed = match worktree_list(member_root, options.call) {
        Ok(l) => l,
        Err(ClientError::Rpc(rpc)) => {
            return WorktreeAssociation::Err {
                ok: false,
                error: AssocError {
                    reason: rpc.code.clone(),
                    detail: Some(format!("{}: {}", rpc.code, rpc.message)),
                },
            }
        }
        Err(err) => {
            if is_connection_error(&err) {
                return WorktreeAssociation::Err {
                    ok: false,
                    error: AssocError {
                        reason: "session_unreachable".to_string(),
                        detail: Some(err.to_string()),
                    },
                };
            }
            // Non-RPC, non-connection errors still surface as
            // session_unreachable-shaped honest failures upstream; TS
            // rethrows, but every ClientError here is socket-level.
            return WorktreeAssociation::Err {
                ok: false,
                error: AssocError {
                    reason: "session_unreachable".to_string(),
                    detail: Some(err.to_string()),
                },
            };
        }
    };

    // Cross-check the reported source repo against the member root.
    if let Some(source_root) = listed
        .get("source")
        .and_then(|s| s.get("repo_root"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let canonical = canonical_repo_root(source_root);
        if canonical != canonical_repo_root(&member_info.root) {
            return WorktreeAssociation::Err {
                ok: false,
                error: AssocError {
                    reason: "repo_mismatch".to_string(),
                    detail: Some(format!(
                        "worktree.list source {source_root} does not match member {}",
                        member_info.root
                    )),
                },
            };
        }
    }

    let entries: Vec<Value> = listed
        .get("worktrees")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut worktrees: Vec<AssociatedWorktree> = Vec::new();
    let mut skipped: Vec<WorktreeAssociationSkip> = Vec::new();

    // Lazy git-plugin root: resolved at most once, only when a pane
    // needs a status fetch.
    let git_root_cell: Mutex<Option<GitPluginRootResolution>> = Mutex::new(None);
    let git_root = |resolve: &dyn Fn() -> GitPluginRootResolution| -> GitPluginRootResolution {
        let mut guard = git_root_cell.lock().unwrap();
        if guard.is_none() {
            *guard = Some(resolve());
        }
        guard.as_ref().unwrap().clone()
    };
    let mut status_budget = MAX_GIT_STATUS_CALLS;

    // Mirror commands.ts socketFor(): explicit socketPath wins, then
    // session/env resolution.
    let socket_path = match options.call.socket_path.clone() {
        Some(sp) if !sp.trim().is_empty() => sp,
        _ => match resolve_socket_path(&hoxay_herdr_client::target::ResolveTargetOptions {
            session: options.call.session.clone(),
            socket_path: None,
            mutation: false,
        }) {
            Ok(p) => p,
            Err(e) => {
                return WorktreeAssociation::Err {
                    ok: false,
                    error: AssocError {
                        reason: "session_unreachable".to_string(),
                        detail: Some(e.message),
                    },
                }
            }
        },
    };

    for entry in &entries {
        let wt_path = match str_field(entry.get("path")) {
            Some(p) => p,
            None => {
                skipped.push(WorktreeAssociationSkip {
                    path: "<unknown>".to_string(),
                    reason: "no_path".to_string(),
                    detail: None,
                });
                continue;
            }
        };
        if !Path::new(&wt_path).exists() {
            skipped.push(WorktreeAssociationSkip {
                path: wt_path,
                reason: "worktree_gone".to_string(),
                detail: None,
            });
            continue;
        }

        // Same-repo test: the checkout's git-common-dir must equal the
        // member's.
        let info: RepoInfo = match resolve_repo(&wt_path, &git_options) {
            Ok(i) => i,
            Err(err) => {
                skipped.push(WorktreeAssociationSkip {
                    path: wt_path,
                    reason: err.kind.as_str().to_string(),
                    detail: None,
                });
                continue;
            }
        };
        if canonical_repo_root(&info.git_common_dir) != member_common_dir {
            skipped.push(WorktreeAssociationSkip {
                path: wt_path,
                reason: "not_member_repo".to_string(),
                detail: None,
            });
            continue;
        }

        let live: RepoLiveInfo = match inspect_repo(&info.root, &git_options) {
            Ok(l) => l,
            Err(err) => {
                skipped.push(WorktreeAssociationSkip {
                    path: wt_path,
                    reason: err.kind.as_str().to_string(),
                    detail: None,
                });
                continue;
            }
        };

        let open_workspace_id = str_field(entry.get("open_workspace_id"));
        let snapshot_panes: Vec<_> = match (open_workspace_id.as_ref(), options.snapshot) {
            (Some(ws), Some(snap)) => snap
                .panes
                .iter()
                .filter(|p| p.workspace_id.as_deref() == Some(ws.as_str()))
                .collect(),
            _ => Vec::new(),
        };
        let panes_unavailable = open_workspace_id.is_some() && snapshot_panes.is_empty();

        let mut panes: Vec<WorktreePaneRef> = Vec::new();
        for pane in snapshot_panes {
            // PaneInfo.pane_id is a plain String in Rust (possibly empty);
            // fall back to the raw extra map like the TS `??` chain.
            let pane_id = if pane.pane_id.is_empty() {
                match str_field(pane.extra.get("pane_id")) {
                    Some(p) => p,
                    None => continue,
                }
            } else {
                pane.pane_id.clone()
            };
            let cwd = pane
                .cwd
                .clone()
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    pane.extra
                        .get("foreground_cwd")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                });
            let mut status: Option<WorktreeGitStatus> = None;
            let mut status_error: Option<StatusError> = None;
            if cwd.is_some() && status_budget > 0 {
                status_budget -= 1;
                let resolved = git_root(options.resolve_git_root);
                let (root_opt, err_opt) = match &resolved {
                    GitPluginRootResolution::Ok { root, .. } => (Some(root.clone()), None),
                    GitPluginRootResolution::Err { error } => (None, Some(error.clone())),
                };
                let (s, e) = fetch_pane_git_status(
                    root_opt.as_deref(),
                    err_opt.as_deref(),
                    &pane_id,
                    &socket_path,
                    options.timeout_ms,
                );
                status = s;
                status_error = e;
            } else if cwd.is_some() {
                status_error = Some(StatusError {
                    kind: "budget_exceeded".to_string(),
                    message: "git status budget exhausted".to_string(),
                });
            }
            panes.push(WorktreePaneRef {
                pane_id: pane_id.clone(),
                workspace_id: pane
                    .workspace_id
                    .clone()
                    .filter(|s| !s.is_empty())
                    .or_else(|| open_workspace_id.clone()),
                cwd,
                commands: pane_commands(&pane_id),
                status,
                status_error,
            });
        }

        worktrees.push(AssociatedWorktree {
            path: wt_path,
            branch: Some(live.branch),
            dirty: Some(live.dirty),
            has_submodules: live.has_submodules,
            is_linked_worktree: bool_field(entry.get("is_linked_worktree")),
            is_bare: bool_field(entry.get("is_bare")),
            is_detached: bool_field(entry.get("is_detached")),
            is_prunable: bool_field(entry.get("is_prunable")),
            label: str_field(entry.get("label")),
            open_workspace_id,
            panes,
            panes_unavailable,
        });
    }

    WorktreeAssociation::Ok {
        ok: true,
        worktrees,
        skipped,
    }
}

/// `worktree.list` socket call (`trust_repository: false` always).
fn worktree_list(cwd: &str, options: &CallOptions) -> Result<Value, ClientError> {
    let socket = resolve_socket_path(&hoxay_herdr_client::target::ResolveTargetOptions {
        session: options.session.clone(),
        socket_path: options.socket_path.clone(),
        mutation: options.mutation,
    })
    .map_err(|e| ClientError::Io(e.message))?;
    let timeout = options.timeout_ms.unwrap_or(10_000);
    request(
        &socket,
        "worktree.list",
        json!({"cwd": cwd, "trust_repository": false}),
        timeout,
    )
}
