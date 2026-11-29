//! Provider native-resume capability table for `rebuildup.handoff` (#104)
//! — Rust port of `plugins/handoff/src/resume.ts`.
//!
//! This is the handoff-side seed of the provider capability surface that
//! `rebuildup.controls` T2 (#100) is expected to own long-term. Until
//! #100 lands, handoff keeps its own minimal, honest table: an entry
//! asserts ONLY what the provider CLI documents; everything unlisted
//! reports `unknown` and execute falls back to `portable_context` —
//! never a guessed resume.
//!
//! `resume_args_template` uses `{session_id}` as the placeholder; the
//! session id comes from `transfer.agent_session.value` (the fingerprint
//! herdr reports). Providers whose resume needs a session *path* rather
//! than an id are marked `session_id_source: "agent_session_path"` — a
//! known upstream gap — and are treated as not resumable until that
//! path is publicly reported.

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeResumeStatus {
    Supported,
    Unsupported,
    Unknown,
}

impl NativeResumeStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            NativeResumeStatus::Supported => "supported",
            NativeResumeStatus::Unsupported => "unsupported",
            NativeResumeStatus::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ProviderResumeInfo {
    /// herdr agent kind / provider hint stem (e.g. "claude").
    pub kind: String,
    pub native_resume: NativeResumeStatus,
    /// Where the resume session id is read from; null when not resumable.
    pub session_id_source: Option<&'static str>,
    /// argv template for `agent.start args`; `{session_id}` is substituted.
    pub resume_args_template: Option<Vec<&'static str>>,
    /// Provider flag used for `--model` mapping; null = no known flag.
    pub model_flag: Option<&'static str>,
    pub notes: &'static str,
}

fn table() -> Vec<ProviderResumeInfo> {
    vec![
        ProviderResumeInfo {
            kind: "claude".to_string(),
            native_resume: NativeResumeStatus::Supported,
            session_id_source: Some("agent_session.value"),
            resume_args_template: Some(vec!["--resume", "{session_id}"]),
            model_flag: Some("--model"),
            notes: "claude CLI accepts `--resume <session-id>`; the id is the agent_session.value herdr reports. `--continue` is the no-id variant and is intentionally not used (it resumes the *latest* session, which could cross generations).",
        },
        ProviderResumeInfo {
            kind: "codex".to_string(),
            native_resume: NativeResumeStatus::Supported,
            session_id_source: Some("agent_session.value"),
            resume_args_template: Some(vec!["resume", "{session_id}"]),
            model_flag: Some("--model"),
            notes: "codex CLI `resume <SESSION_ID>` subcommand (recent versions). Resume support depends on the installed codex version; failure surfaces as agent.start/prompt failure, never as fabricated resume.",
        },
    ]
}

/// Look up resume capability for a provider kind. Unlisted kinds return
/// `unknown` — honest non-support, not an error.
pub fn resume_info(kind: Option<&str>) -> ProviderResumeInfo {
    if let Some(kind) = kind {
        if !kind.is_empty() {
            if let Some(hit) = table().into_iter().find(|p| p.kind == kind) {
                return hit;
            }
        }
    }
    ProviderResumeInfo {
        kind: kind.unwrap_or("").to_string(),
        native_resume: NativeResumeStatus::Unknown,
        session_id_source: None,
        resume_args_template: None,
        model_flag: None,
        notes: "provider not in the handoff resume table; treated as not resumable",
    }
}

pub fn list_resume_providers() -> Vec<ProviderResumeInfo> {
    table()
}

/// Substitute `{session_id}` in a resume argv template.
pub fn build_resume_args(template: &[&str], session_id: &str) -> Vec<String> {
    template
        .iter()
        .map(|arg| arg.replace("{session_id}", session_id))
        .collect()
}
