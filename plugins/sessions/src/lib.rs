//! rebuildup.sessions — harness-independent logical session identity
//! (contract `herdr-plugins.session/v1`, ADR-0040, program #472).
//!
//! Modules: `model` (record types + id minting), `state` (single-writer
//! file state + caps), `cli` (the public command surface). The layer
//! owns identity/bindings/lineage only — no routing, no execution, no
//! daemon.

pub mod cli;
pub mod model;
pub mod state;
