//! rebuildup.projects — project registry + script runner.
//! Rust port of the plugins/projects TypeScript implementation.

pub mod cli;
#[path = "repos/git.rs"]
pub mod git;
pub mod hook;
pub mod model;
pub mod plugincli;
#[path = "run/runner.rs"]
pub mod runner;
#[path = "run/runs.rs"]
pub mod runs;
#[path = "run/scripts.rs"]
pub mod scripts;
pub mod state;
#[path = "repos/t3json.rs"]
pub mod t3json;
#[path = "screens/tui.rs"]
pub mod tui;
#[path = "screens/tui_scripts.rs"]
pub mod tui_scripts;
#[path = "screens/tui_support.rs"]
pub mod tui_support;
pub mod triggers;
#[path = "repos/worktrees.rs"]
pub mod worktrees;
