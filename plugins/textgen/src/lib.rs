//! rebuildup.textgen — text generation contract (native Rust port
//! of the TypeScript implementation, #331).
//!
//! Modules mirror the TS layout: `model` (contract + task registry +
//! errors), `config`, `input` (boundary + secret guard), `output`
//! (result validation + marker extraction), `prompts`, `providers`,
//! `pluginroot` (sibling CLI bridge), `quota`, `guards`, `agent`
//! (agent-pane path), `api` (opt-in HTTPS path), `generate`,
//! `gitcontext`, `watch`, `cli`, `tui`.

#[path = "exec/agent.rs"]
pub mod agent;
#[path = "exec/api.rs"]
pub mod api;
pub mod config;
#[path = "boundary/gitcontext.rs"]
pub mod gitcontext;
#[path = "boundary/guards.rs"]
pub mod guards;
#[path = "boundary/input.rs"]
pub mod input;
pub mod model;
#[path = "boundary/output.rs"]
pub mod output;
pub mod pluginroot;
pub mod prompts;
#[path = "providers/mod.rs"]
pub mod providers;
#[path = "providers/quota.rs"]
pub mod quota;

pub mod cli;
#[path = "exec/generate.rs"]
pub mod generate;
pub mod tui;
pub mod watch;
