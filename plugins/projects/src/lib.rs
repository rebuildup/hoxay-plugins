//! rebuildup.projects — project registry + script runner.
//! Rust port of the plugins/projects TypeScript implementation.

pub mod cli;
pub mod git;
pub mod hook;
pub mod model;
pub mod plugincli;
pub mod runner;
pub mod runs;
pub mod scripts;
pub mod state;
pub mod t3json;
pub mod tui;
pub mod tui_scripts;
pub mod tui_support;
pub mod triggers;
pub mod worktrees;
