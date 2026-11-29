//! rebuildup.textgen — text generation contract (native Rust port
//! of the TypeScript implementation, #331).
//!
//! Modules mirror the TS layout: `model` (contract + task registry +
//! errors), `config`, `input` (boundary + secret guard), `output`
//! (result validation + marker extraction), `prompts`, `providers`,
//! `pluginroot` (sibling CLI bridge), `quota`, `guards`, `agent`
//! (agent-pane path), `api` (opt-in HTTPS path), `generate`,
//! `gitcontext`, `watch`, `cli`, `tui`.

pub mod agent;
pub mod api;
pub mod config;
pub mod gitcontext;
pub mod guards;
pub mod input;
pub mod model;
pub mod output;
pub mod pluginroot;
pub mod prompts;
pub mod providers;
pub mod quota;

pub mod cli;
pub mod generate;
pub mod tui;
pub mod watch;
