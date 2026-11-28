//! rebuildup.secrets interactive TUI — `herdr-plugins.tui/v1`
//! (ADR-0031/0032/0033 + ADR-0027 secret boundary, issue #247).
//!
//! TODO(#327): port of `src/tui.ts` + `src/tui-support.ts` +
//! `src/tui-views.ts` to ratatui. Interim placeholder so the crate
//! builds; replaced before the ticket lands.

pub fn run(args: &[String]) -> i32 {
    let _ = args;
    eprintln!("secrets tui: native TUI port pending (#327)");
    2
}
