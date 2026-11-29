//! Prompt construction for rebuildup.textgen — native Rust port of
//! `prompts.ts`.
//!
//! Prompts carry only the validated task input — never ambient
//! repository content, credentials, or unrelated files (input
//! boundary, Issue #107).

use indexmap::IndexMap;
use serde_json::Value;

use crate::input::js_string;
use crate::model::{TaskKind, TaskSpec};

pub const SYSTEM_BASE: &str = "You are a text generation backend inside the herdr-plugins.textgen plugin. Produce exactly the requested artifact and nothing else: no preamble, no explanation, no markdown commentary around the answer.";

pub const MARKER_OPEN: &str = "<<<TEXTGEN_RESULT>>>";
pub const MARKER_CLOSE: &str = "<<<TEXTGEN_END>>>";

#[derive(Debug, Clone)]
pub struct BuiltPrompt {
    pub system: String,
    pub user: String,
}

fn field<'a>(input: &'a IndexMap<String, Value>, key: &str) -> Option<String> {
    input.get(key).map(js_string)
}

fn section(title: &str, body: Option<String>) -> String {
    match body {
        None => String::new(),
        Some(b) => format!("\n\n## {title}\n\n{b}"),
    }
}

fn task_instruction(spec: &TaskSpec, input: &IndexMap<String, Value>) -> String {
    match spec.kind {
        TaskKind::ThreadTitle => format!(
            "Generate a concise thread title (max 8 words, no trailing punctuation) for the conversation context below.{}",
            section("Context", field(input, "context"))
                + &section("Additional instruction", field(input, "instruction"))
        ),
        TaskKind::BranchName => format!(
            "Generate a git branch name slug (lowercase, hyphen-separated, no slashes, max 60 chars) describing the intended change. Output only the branch name.{}",
            section("Change summary", field(input, "change_summary"))
                + &section("Diff", field(input, "diff"))
                + &section("Additional instruction", field(input, "instruction"))
        ),
        TaskKind::CommitMessage => {
            // TS: `Number(candidates)` — unparseable input renders as
            // the literal "NaN" (input validation allows any string).
            let (count_str, is_one) = match field(input, "candidates") {
                None => ("3".to_string(), false),
                Some(c) => match c.trim().parse::<f64>() {
                    Ok(v) if v.fract() == 0.0 && v.abs() < 9.0e15 => {
                        let i = v as i64;
                        (i.to_string(), i == 1)
                    }
                    Ok(v) => (format!("{v}"), false),
                    Err(_) => ("NaN".to_string(), false),
                },
            };
            format!(
                "Generate {count_str} commit message candidate{} in Conventional Commits format (type(scope): subject, optional body). Separate candidates with a line containing only \"---\". Output only the candidates.{}",
                if is_one { "" } else { "s" },
                section("Staged diff", field(input, "diff"))
                    + &section("Repository conventions", field(input, "conventions"))
                    + &section("Additional instruction", field(input, "instruction"))
            )
        }
        TaskKind::PrContent => format!(
            "Generate a pull request title and body. Respond with a single JSON object {{\"title\": string, \"body\": string}} and nothing else. The body is markdown: summarize the change, list notable behavior, and mention test/verification notes when inferable.{}",
            section("Diff", field(input, "diff"))
                + &section("Commits", field(input, "commits"))
                + &section("Related issues/PRs", field(input, "issue_refs"))
                + &section("Existing PR context (JSON)", field(input, "pr_context"))
                + &section("Additional instruction", field(input, "instruction"))
        ),
        TaskKind::ReviewGuide => format!(
            "You are a read-only code reviewer. Investigate the target (a diff, pull request reference, or description) in the current working directory using read-only inspection only — do not modify files, do not run mutating commands. Produce a structured review guide: areas to inspect, risks, and suggested checks, as markdown.{}",
            section("Target", field(input, "target"))
                + &section("Working directory", field(input, "cwd"))
                + &section("Additional instructions", field(input, "instructions"))
        ),
        TaskKind::NextPrompt => format!(
            "Predict the single most likely next user prompt for the agent conversation context below. Output only the predicted prompt text, ready to submit to an empty composer — no quotes, no explanation.{}",
            section("Context", field(input, "context"))
                + &section("Additional instruction", field(input, "instruction"))
        ),
    }
}

///
/// Build the system+user prompt pair for a task. The agent path
/// wraps the user prompt with explicit result markers so the
/// executor can extract the generated artifact from noisy terminal
/// output.
pub fn build_prompt(spec: &TaskSpec, input: &IndexMap<String, Value>, marked: bool) -> BuiltPrompt {
    let instruction = task_instruction(spec, input);
    let marker_note = if marked {
        format!(
            "\n\nWrap your final answer between a line containing only {MARKER_OPEN} and a line containing only {MARKER_CLOSE}. Everything outside the marker lines is ignored; never mention the markers in your answer."
        )
    } else {
        String::new()
    };
    BuiltPrompt {
        system: SYSTEM_BASE.to_string(),
        user: format!("{instruction}{marker_note}"),
    }
}

/// Flatten a BuiltPrompt into one submission text for agent panes.
pub fn prompt_to_agent_text(prompt: &BuiltPrompt) -> String {
    format!("{}\n\n---\n\n{}", prompt.system, prompt.user)
}
