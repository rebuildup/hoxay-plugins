//! Typed client for the herdr local socket API.
//!
//! Rust port of `packages/herdr-client` (TS), scoped to the surface the
//! inbox plugin needs: newline-delimited JSON over a Unix domain socket
//! (Windows named pipe `\\.\pipe\<path>` on win32), one request per
//! connection, `events.subscribe` long-lived stream, target resolution
//! (`resolveTarget`), session namespacing (`sessionKeyFor`), plugin
//! config/state dirs, and ambient pane identity.
//!
//! Semantics mirror the TS implementation exactly — contradictions fail
//! closed, mutations require an explicit/ambient target, and nothing is
//! fabricated.

pub mod commands;
pub mod dirs;
pub mod pluginroot;
pub mod snapshot;
pub mod socket;
pub mod target;

pub use commands::*;
pub use socket::*;
pub use target::*;

/// `capability`-envelope build provenance object (#316). Expands in the
/// caller's crate so `env!` binds *that* crate's build-script
/// environment (`PLUGIN_GIT_SHA` / `PLUGIN_RUSTC_VERSION`, emitted by
/// each plugin's `build.rs`).
#[macro_export]
macro_rules! plugin_build_info {
    () => {
        serde_json::json!({
            "git_sha": env!("PLUGIN_GIT_SHA"),
            "rustc": env!("PLUGIN_RUSTC_VERSION"),
        })
    };
}
