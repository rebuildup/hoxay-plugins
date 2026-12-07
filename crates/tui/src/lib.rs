//! Shared TUI helpers for native (Rust) plugin surfaces.
//!
//! Scope per ADR-0036: this crate mirrors the *safety* module of
//! `packages/tui` (`safety.ts`) — the pieces every `tui-v1` surface must
//! have before untrusted text can reach the renderer:
//!
//! - `safety::sanitize_display` — strip CSI/OSC/DCS and control
//!   characters from untrusted text (contract `tui-v1` §5 item 8).
//! - `safety::bound_text` / `BoundedBuffer` — bounded output and log
//!   surfaces (contract item 10).
//!
//! `shell` (added for #394/ADR-0038) holds the minimal panel-layout
//! helpers `tui-surfaces/v1` needs — bands, primary/context split with
//! narrow-width sheet fallback, centered overlays. It is intentionally
//! rectangles-only: plugins keep owning their widget trees, and richer
//! shared components are extracted only when a second consumer proves
//! them (AGENTS.md "only genuinely shared code" rule).
//!
//! Deliberately NOT here yet (recorded boundary, ADR-0036 §1):
//! - screen stacks / component toolkit — each plugin owns its ratatui
//!   widget tree; `shell` computes layout, it does not render widgets.
//! - `openExternal` / `createThrottle` — no current native consumer;
//!   port on demand with the same argv-array + scrubbed-env semantics.
//!
//! The implementations are line-for-line ports of `packages/tui/src/
//! safety.ts` so TS and Rust surfaces sanitize identically during
//! coexistence.

pub mod console;
pub mod elements;
pub mod safety;
pub mod shell;
pub mod testkit;
pub mod text;
pub mod theme;
