//! rebuildup.mcp contract model — `herdr-plugins.mcp/v1` (stable).
//! Port of `plugins/mcp/src/model.ts`.

pub const CONTRACT: &str = "herdr-plugins.mcp/v1";
pub const PLUGIN_ID: &str = "rebuildup.mcp";
pub const PLUGIN_VERSION: &str = "0.7.0";

/// Contract lifecycle: stable since T4 (#140) completed the event surface.
pub const CONTRACT_STATUS: &str = "stable";

/// Per-surface stability map reported by `capability`.
pub fn surface_status() -> serde_json::Value {
    serde_json::json!({"read": "stable", "mutation": "stable", "events": "stable"})
}

pub const ACCESS_LEVELS: [&str; 3] = ["read-only", "supervised", "full"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessLevel {
    ReadOnly,
    Supervised,
    Full,
}

impl AccessLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            AccessLevel::ReadOnly => "read-only",
            AccessLevel::Supervised => "supervised",
            AccessLevel::Full => "full",
        }
    }
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "read-only" => Some(AccessLevel::ReadOnly),
            "supervised" => Some(AccessLevel::Supervised),
            "full" => Some(AccessLevel::Full),
            _ => None,
        }
    }
    /// Rank for comparisons: read-only < supervised < full.
    pub fn rank(self) -> u8 {
        match self {
            AccessLevel::ReadOnly => 0,
            AccessLevel::Supervised => 1,
            AccessLevel::Full => 2,
        }
    }
    pub fn allows(self, required: AccessLevel) -> bool {
        self.rank() >= required.rank()
    }
}

pub const DEFAULT_ACCESS_LEVEL: AccessLevel = AccessLevel::ReadOnly;

#[derive(Debug, Clone, Copy)]
pub struct ToolSpec {
    pub name: &'static str,
    pub access: AccessLevel,
    pub read_only: bool,
    pub status: &'static str,
    pub backs_onto: &'static str,
}

macro_rules! tool {
    ($name:literal, $access:expr, $ro:expr, $status:literal, $backs:literal) => {
        ToolSpec {
            name: $name,
            access: $access,
            read_only: $ro,
            status: $status,
            backs_onto: $backs,
        }
    };
}

/// Planned v1 tool surface; order groups discovery → reads → plugin
/// reads → mutations → events.
pub const TOOL_TABLE: &[ToolSpec] = &[
    tool!("herdr_capability", AccessLevel::ReadOnly, true, "implemented", "contract + session.snapshot liveness"),
    tool!("session_snapshot", AccessLevel::ReadOnly, true, "implemented", "session.snapshot (herdr-client)"),
    tool!("agent_list", AccessLevel::ReadOnly, true, "implemented", "agent.list (herdr-client)"),
    tool!("agent_get", AccessLevel::ReadOnly, true, "implemented", "agent.get (herdr-client)"),
    tool!("agent_read", AccessLevel::ReadOnly, true, "implemented", "agent.read scrollback (herdr-client)"),
    tool!("workspace_list", AccessLevel::ReadOnly, true, "implemented", "session.snapshot workspaces (herdr-client)"),
    tool!("pane_list", AccessLevel::ReadOnly, true, "implemented", "session.snapshot panes (herdr-client)"),
    tool!("conversations_search", AccessLevel::ReadOnly, true, "implemented", "rebuildup.conversations CLI (env-pinned spawn)"),
    tool!("conversations_show", AccessLevel::ReadOnly, true, "implemented", "rebuildup.conversations CLI (env-pinned spawn)"),
    tool!("git_status", AccessLevel::ReadOnly, true, "implemented", "rebuildup.git CLI (env-pinned spawn)"),
    tool!("git_files", AccessLevel::ReadOnly, true, "implemented", "rebuildup.git CLI (env-pinned spawn)"),
    tool!("git_log", AccessLevel::ReadOnly, true, "implemented", "rebuildup.git CLI (env-pinned spawn)"),
    tool!("projects_list", AccessLevel::ReadOnly, true, "implemented", "rebuildup.projects CLI (env-pinned spawn)"),
    tool!("usage_report", AccessLevel::ReadOnly, true, "implemented", "rebuildup.usage CLI (env-pinned spawn)"),
    tool!("agent_prompt", AccessLevel::Supervised, false, "implemented", "rebuildup.controls send (identity echo + --expect-* guards)"),
    tool!("agent_wait", AccessLevel::ReadOnly, true, "implemented", "rebuildup.controls wait (blocking observation)"),
    tool!("agent_interrupt", AccessLevel::Supervised, false, "implemented", "rebuildup.controls interrupt (PTY-level send_keys)"),
    tool!("agent_start", AccessLevel::Supervised, false, "implemented", "rebuildup.controls start; provider permission mode capped to the negotiated access level"),
    tool!("workspace_create", AccessLevel::Supervised, false, "implemented", "herdr workspace.create (herdr-client)"),
    tool!("handoff_invoke", AccessLevel::Supervised, false, "implemented", "rebuildup.handoff execute/delegate/merge-back CLI (ADR-0021 boundaries)"),
    tool!("events_subscribe", AccessLevel::ReadOnly, true, "implemented", "events.subscribe + session.snapshot baseline (tool-polling alternative to MCP notifications)"),
    tool!("events_poll", AccessLevel::ReadOnly, true, "implemented", "in-process subscription buffer (gap/resync notices)"),
    tool!("events_wait", AccessLevel::ReadOnly, true, "implemented", "in-process subscription buffer, bounded blocking wait"),
    tool!("events_unsubscribe", AccessLevel::ReadOnly, true, "implemented", "subscription teardown"),
];

pub const ERROR_CODES: &[&str] = &[
    "capability_denied",
    "not_found",
    "stale_generation",
    "session_unreachable",
    "unsupported",
    "plugin_unavailable",
    "invalid_params",
    "upstream_gap",
    "internal",
];

/// Structured error codes (contract "Error model").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpErrorCode {
    CapabilityDenied,
    NotFound,
    StaleGeneration,
    SessionUnreachable,
    Unsupported,
    PluginUnavailable,
    InvalidParams,
    UpstreamGap,
    Internal,
}

impl McpErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            McpErrorCode::CapabilityDenied => "capability_denied",
            McpErrorCode::NotFound => "not_found",
            McpErrorCode::StaleGeneration => "stale_generation",
            McpErrorCode::SessionUnreachable => "session_unreachable",
            McpErrorCode::Unsupported => "unsupported",
            McpErrorCode::PluginUnavailable => "plugin_unavailable",
            McpErrorCode::InvalidParams => "invalid_params",
            McpErrorCode::UpstreamGap => "upstream_gap",
            McpErrorCode::Internal => "internal",
        }
    }
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "capability_denied" => McpErrorCode::CapabilityDenied,
            "not_found" => McpErrorCode::NotFound,
            "stale_generation" => McpErrorCode::StaleGeneration,
            "session_unreachable" => McpErrorCode::SessionUnreachable,
            "unsupported" => McpErrorCode::Unsupported,
            "plugin_unavailable" => McpErrorCode::PluginUnavailable,
            "invalid_params" => McpErrorCode::InvalidParams,
            "upstream_gap" => McpErrorCode::UpstreamGap,
            "internal" => McpErrorCode::Internal,
            _ => return None,
        })
    }
}

/// Recorded upstream gaps (v1 exclusions with their tracking issue).
pub fn upstream_gaps() -> serde_json::Value {
    serde_json::json!([
        {
            "id": "remote-mcp-http-oauth",
            "summary": "herdr has no inbound HTTP server, tunnel, or OAuth/pairing mechanism; remote/hosted MCP clients cannot reach a session",
            "tracking": "herdrdev/herdr#6199",
            "v1": "excluded — local stdio only",
        },
        {
            "id": "saved-machine-mcp-targeting",
            "summary": "herdr --machine SSH bridge exists for CLI use; exposing remote sessions through MCP is deferred post-v1",
            "tracking": "hoxay-plugins#135 ADR-0025",
            "v1": "excluded",
        }
    ])
}

/// All implemented tools in contract order (what `tools/list` serves).
pub fn tool_definition_json() -> serde_json::Value {
    let tools: Vec<serde_json::Value> = TOOL_TABLE
        .iter()
        .map(|def| {
            serde_json::json!({
                "name": def.name,
                "access": def.access.as_str(),
                "read_only": def.read_only,
                "status": def.status,
                "backs_onto": def.backs_onto,
            })
        })
        .collect();
    serde_json::Value::Array(tools)
}
