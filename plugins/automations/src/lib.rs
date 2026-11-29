//! rebuildup.automations — native Rust port of the scheduled/triggers
//! agent-runs plugin (`herdr-plugins.automations/v1`).

pub mod cli;
pub mod events;
pub mod execute;
pub mod hook;
pub mod model;
pub mod registry;
pub mod scheduler;
pub mod state;
pub mod tui;
