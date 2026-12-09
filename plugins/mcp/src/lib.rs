//! rebuildup.mcp — stdio MCP server for herdr sessions (native Rust
//! port of the TypeScript implementation, #332).
//!
//! Modules mirror the TS layout: `model` (contract + tool table),
//! `session` (target resolution), `plugincli` (sibling-plugin CLI
//! bridge), `events` (in-process subscription hub), `tools` (registry +
//! handlers), `server` (stdio JSON-RPC), `cli`, `tui`.

pub mod cli;
pub mod events;
pub mod model;
pub mod plugincli;
#[path = "server/mod.rs"]
pub mod server;
#[path = "server/session.rs"]
pub mod session;
pub mod time;
#[path = "server/tools.rs"]
pub mod tools;
pub mod tui;
