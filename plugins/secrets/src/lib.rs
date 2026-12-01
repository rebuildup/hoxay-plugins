//! rebuildup.secrets — secret reference resolution and env injection
//! (contract `herdr-plugins.secrets/v1`, issue #160, boundary ADR-0027;
//! native Rust port for #327).
//!
//! - CLI (`secrets capability|resolve|run|inject|config`)
//! - interactive TUI (`secrets tui main|open`, contract
//!   herdr-plugins.tui/v1)
//!
//! Secret values are never persisted, logged, placed in argv, or emitted;
//! the only sinks are the wrapped child's environment (`run`) and herdr
//! surface-creation `env` params (`inject`).

pub mod cli;
pub mod config;
pub mod inject;
pub mod model;
pub mod provider;
pub mod tui;
