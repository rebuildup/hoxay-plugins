//! rebuildup.textgen contract model (`herdr-plugins.textgen/v1`, Issue
//! #107 / parent #29 T1) — native Rust port of `model.ts`.
//!
//! Six generation tasks ported from T3 Code
//! `apps/server/src/textGeneration/`. The plugin generates text only:
//! adopting the result (git branch/commit, forge PR create, composer
//! insertion) is always the caller's job, and a manual path must keep
//! working when generation is unavailable.

use serde_json::{Map, Value};
use std::fmt;

pub const CONTRACT: &str = "herdr-plugins.textgen/v1";
pub const PLUGIN_ID: &str = "rebuildup.textgen";
pub const PLUGIN_VERSION: &str = "0.8.0";

/// Execution paths a task/provider pair can use. `cli` is reserved
/// (ADR-0017).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GenerationPath {
    Agent,
    Api,
    Cli,
}

impl GenerationPath {
    pub fn as_str(&self) -> &'static str {
        match self {
            GenerationPath::Agent => "agent",
            GenerationPath::Api => "api",
            GenerationPath::Cli => "cli",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskKind {
    ThreadTitle,
    BranchName,
    CommitMessage,
    PrContent,
    ReviewGuide,
    NextPrompt,
}

impl TaskKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            TaskKind::ThreadTitle => "thread_title",
            TaskKind::BranchName => "branch_name",
            TaskKind::CommitMessage => "commit_message",
            TaskKind::PrContent => "pr_content",
            TaskKind::ReviewGuide => "review_guide",
            TaskKind::NextPrompt => "next_prompt",
        }
    }

    pub fn parse(value: &str) -> Option<TaskKind> {
        Some(match value {
            "thread_title" => TaskKind::ThreadTitle,
            "branch_name" => TaskKind::BranchName,
            "commit_message" => TaskKind::CommitMessage,
            "pr_content" => TaskKind::PrContent,
            "review_guide" => TaskKind::ReviewGuide,
            "next_prompt" => TaskKind::NextPrompt,
            _ => return None,
        })
    }

    pub fn all() -> &'static [TaskKind] {
        &[
            TaskKind::ThreadTitle,
            TaskKind::BranchName,
            TaskKind::CommitMessage,
            TaskKind::PrContent,
            TaskKind::ReviewGuide,
            TaskKind::NextPrompt,
        ]
    }
}

/// Shape the validated generation result takes on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputShape {
    Text,
    TextList,
    PrContent,
}

#[derive(Debug, Clone)]
pub struct TaskSpec {
    pub kind: TaskKind,
    pub description: &'static str,
    /// Execution paths allowed for this task.
    pub paths: &'static [GenerationPath],
    /// Allowed top-level input keys (strict allowlist — see input.rs).
    pub input_fields: &'static [&'static str],
    /// Input keys that must be present and non-empty.
    pub required_input: &'static [&'static str],
    pub output: OutputShape,
    /// Hard cap on a single validated output string, in characters.
    pub max_output_chars: usize,
    /// Cap on list outputs (text_list); ignored otherwise.
    pub max_list_items: usize,
    /// Per-task default timeout for provider execution, milliseconds.
    pub default_timeout_ms: u64,
    /// When true, generation requires explicit opt-in
    /// (`guards.expensiveTaskOptIn` config or `--allow-expensive`).
    pub requires_opt_in: bool,
}

const AGENT_AND_API: &[GenerationPath] = &[GenerationPath::Agent, GenerationPath::Api];
const AGENT_ONLY: &[GenerationPath] = &[GenerationPath::Agent];

///
/// Task registry. `review_guide` and `next_prompt` are agent-only,
/// matching upstream: review guide needs read-only multi-step
/// repository investigation, and next-prompt prediction runs against
/// live agent context — neither fits a single-shot text-generator API
/// call.
pub fn tasks() -> &'static [TaskSpec] {
    static TASKS: &[TaskSpec] = &[
        TaskSpec {
            kind: TaskKind::ThreadTitle,
            description: "Short title summarizing a conversation/thread context.",
            paths: AGENT_AND_API,
            input_fields: &["context", "instruction"],
            required_input: &["context"],
            output: OutputShape::Text,
            max_output_chars: 200,
            max_list_items: 1,
            default_timeout_ms: 120_000,
            requires_opt_in: false,
        },
        TaskSpec {
            kind: TaskKind::BranchName,
            description: "Slug-style git branch name for a change.",
            paths: AGENT_AND_API,
            input_fields: &["change_summary", "diff", "instruction"],
            required_input: &[],
            output: OutputShape::Text,
            max_output_chars: 100,
            max_list_items: 1,
            default_timeout_ms: 120_000,
            requires_opt_in: false,
        },
        TaskSpec {
            kind: TaskKind::CommitMessage,
            description:
                "Conventional-commit-style message candidates for staged changes.",
            paths: AGENT_AND_API,
            input_fields: &["diff", "conventions", "instruction", "candidates"],
            required_input: &["diff"],
            output: OutputShape::TextList,
            max_output_chars: 2_000,
            max_list_items: 5,
            default_timeout_ms: 120_000,
            requires_opt_in: false,
        },
        TaskSpec {
            kind: TaskKind::PrContent,
            description: "Pull request title + body for a set of changes.",
            paths: AGENT_AND_API,
            input_fields: &["diff", "commits", "issue_refs", "pr_context", "instruction"],
            required_input: &[],
            output: OutputShape::PrContent,
            max_output_chars: 20_000,
            max_list_items: 1,
            default_timeout_ms: 180_000,
            requires_opt_in: false,
        },
        TaskSpec {
            kind: TaskKind::ReviewGuide,
            description:
                "Read-only multi-step review guide for a checkout/PR (agent providers only).",
            paths: AGENT_ONLY,
            input_fields: &["target", "instructions", "cwd"],
            required_input: &["target"],
            output: OutputShape::Text,
            max_output_chars: 20_000,
            max_list_items: 1,
            default_timeout_ms: 600_000,
            requires_opt_in: true,
        },
        TaskSpec {
            kind: TaskKind::NextPrompt,
            description:
                "Predicted next user prompt for a finished agent turn (agent providers only).",
            paths: AGENT_ONLY,
            input_fields: &["context", "instruction"],
            required_input: &["context"],
            output: OutputShape::Text,
            max_output_chars: 2_000,
            max_list_items: 1,
            default_timeout_ms: 120_000,
            requires_opt_in: false,
        },
    ];
    TASKS
}

pub fn task_spec(kind: TaskKind) -> &'static TaskSpec {
    tasks()
        .iter()
        .find(|t| t.kind == kind)
        .expect("task kind always has a spec")
}

/// Validated `pr_content` result shape.
#[derive(Debug, Clone)]
pub struct PrContentResult {
    pub title: String,
    pub body: String,
}

/// Typed generation result per output shape.
#[derive(Debug, Clone)]
pub enum GenerationResult {
    Text(String),
    TextList(Vec<String>),
    PrContent(PrContentResult),
}

impl GenerationResult {
    /// Serialize to the wire shape the TS implementation emits:
    /// `string` for text, `string[]` for text_list, `{title, body}` for
    /// pr_content.
    pub fn to_value(&self) -> Value {
        match self {
            GenerationResult::Text(s) => Value::String(s.clone()),
            GenerationResult::TextList(list) => {
                Value::Array(list.iter().map(|s| Value::String(s.clone())).collect())
            }
            GenerationResult::PrContent(pr) => {
                let mut m = Map::new();
                m.insert("title".into(), Value::String(pr.title.clone()));
                m.insert("body".into(), Value::String(pr.body.clone()));
                Value::Object(m)
            }
        }
    }
}

/// Structured error thrown anywhere in the pipeline; mapped to CLI
/// stderr. Mirrors `TextgenError` (code/kind/message/details).
#[derive(Debug, Clone)]
pub struct TextgenError {
    pub code: String,
    pub kind: String,
    pub message: String,
    pub details: Map<String, Value>,
}

impl TextgenError {
    pub fn new(
        code: &str,
        kind: &str,
        message: impl Into<String>,
        details: Map<String, Value>,
    ) -> Self {
        TextgenError {
            code: code.to_string(),
            kind: kind.to_string(),
            message: message.into(),
            details,
        }
    }

    pub fn simple(code: &str, kind: &str, message: impl Into<String>) -> Self {
        Self::new(code, kind, message, Map::new())
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::simple("input_invalid", "bad_request", message)
    }
}

impl fmt::Display for TextgenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for TextgenError {}

pub type Result<T> = std::result::Result<T, TextgenError>;

/// Pipeline error channel mirroring the TS throw surface: structured
/// `TextgenError`s map to the `{code, kind, message, ...details}`
/// envelope, while plain JS `Error`s (e.g. a rejected socket
/// transport call that the TS code does not wrap) surface as
/// `{code: "error", message}` with no kind/details.
#[derive(Debug)]
pub enum PipelineError {
    Textgen(TextgenError),
    Raw(String),
}

impl PipelineError {
    pub fn message(&self) -> &str {
        match self {
            PipelineError::Textgen(e) => &e.message,
            PipelineError::Raw(m) => m,
        }
    }
}

impl From<TextgenError> for PipelineError {
    fn from(e: TextgenError) -> Self {
        PipelineError::Textgen(e)
    }
}

impl std::fmt::Display for PipelineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message())
    }
}

impl std::error::Error for PipelineError {}

pub type PipelineResult<T> = std::result::Result<T, PipelineError>;
