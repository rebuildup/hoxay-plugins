//! rebuildup.checkpoints — hidden-ref worktree checkpoints (native
//! Rust port of the TypeScript implementation, #328).
//!
//! Modules mirror the TS layout: `git` (packages/git-core port),
//! `state`, `capture`, `restore`, `auto`, `hook`, `cli`, `tui`.

pub mod auto;
pub mod capture;
pub mod cli;
pub mod git;
pub mod hook;
pub mod restore;
pub mod state;
pub mod tui;
