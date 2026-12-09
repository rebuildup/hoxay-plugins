//! rebuildup.handoff — handoff/delegation records (native Rust port of
//! the TypeScript implementation, #330).
//!
//! Modules mirror the TS layout: `model` (contract + validation),
//! `state` (locked JSON persistence), `resume` (provider capability
//! table), `refs` (sibling-plugin ref resolution), `remote` (remote
//! probe bridge), `execute`, `lineage`, `cli`, `tui`.

pub mod cli;
#[path = "execution/execute.rs"]
pub mod execute;
pub mod lineage;
pub mod model;
pub mod refs;
#[path = "execution/remote.rs"]
pub mod remote;
#[path = "execution/resume.rs"]
pub mod resume;
pub mod state;
pub mod tui;
