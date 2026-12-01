//! `tui-surfaces/v2` element primitives (ADR-0039, contract §3).
//!
//! The v2 surface model is an *element composition* inside whatever
//! rectangle herdr gives the pane — not a fixed frame. This module holds
//! the small shared pieces both reference implementations (git #430,
//! inbox #431) need:
//!
//! - [`HitMap`] / [`HitId`] — pointer hit-testing for action chips,
//!   rows, and menus. Plugins render elements, record their rects, and
//!   dispatch mouse events through the map; every hit keeps a keyboard
//!   equivalent (contract §5).
//! - [`action_chip`] — the `[ Label ]` direct-action element with
//!   enabled/disabled rendering. Disabled chips stay visible and the
//!   caller surfaces the reason via status/detail (contract §3.2).
//! - [`MenuModel`] — transient option list (section picker, remote
//!   picker, filters, context menus) with cursor navigation, disabled
//!   options carrying reasons, and Esc/outside-close semantics left to
//!   the caller's overlay stack.
//! - [`state_badge`] — compact glyph+label state representation; color
//!   is never the sole carrier (contract §3.1 `state`).
//!
//! Deliberately immediate-mode like `shell`: no widget tree, no event
//! loop. Plugins own focus, scrolling, and overlay stacks.

use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

/// Stable identifier for a clickable region. Plugins define their own
/// `enum`/`u32` namespace; the map only stores the opaque id.
pub type HitId = u32;

/// One clickable region recorded during render.
#[derive(Debug, Clone, Copy)]
pub struct HitRegion {
    pub id: HitId,
    pub rect: Rect,
}

/// Hit regions collected during a frame, queried on mouse events.
/// `clear` at frame start; `push` while rendering; `hit` on click.
#[derive(Debug, Default)]
pub struct HitMap {
    regions: Vec<HitRegion>,
}

impl HitMap {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.regions.clear();
    }

    pub fn push(&mut self, id: HitId, rect: Rect) {
        if rect.width > 0 && rect.height > 0 {
            self.regions.push(HitRegion { id, rect });
        }
    }

    /// Topmost (last-pushed) region containing `(col, row)` in
    /// terminal-absolute coordinates.
    pub fn hit(&self, col: u16, row: u16) -> Option<HitId> {
        self.regions
            .iter()
            .rev()
            .find(|r| col >= r.rect.x && col < r.rect.x + r.rect.width && row >= r.rect.y && row < r.rect.y + r.rect.height)
            .map(|r| r.id)
    }
}

/// Render a direct-action chip: `[ Label ]` when enabled,
/// `[ Label ]` dimmed when disabled. Returns the spans and the chip's
/// width so the caller can record the hit rect. `accent` distinguishes
/// primary actions (commit/push) from secondary ones.
pub fn action_chip(label: &str, enabled: bool, primary: bool) -> (Vec<Span<'static>>, u16) {
    let text = format!("[ {} ]", label);
    let width = text.chars().count() as u16;
    let style = if !enabled {
        Style::default().add_modifier(Modifier::DIM)
    } else if primary {
        Style::default().add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    };
    (vec![Span::styled(text, style)], width)
}

/// One option in a [`MenuModel`]. `reason` is shown dimmed after the
/// label when disabled (contract: disabled states explain themselves).
#[derive(Debug, Clone)]
pub struct MenuOption {
    pub id: HitId,
    pub label: String,
    pub enabled: bool,
    pub reason: Option<String>,
}

/// Transient option-list state shared by section pickers, remote
/// pickers, filters, and row context menus.
#[derive(Debug)]
pub struct MenuModel {
    pub options: Vec<MenuOption>,
    pub cursor: usize,
}

impl MenuModel {
    pub fn new(options: Vec<MenuOption>) -> Self {
        Self { options, cursor: 0 }
    }

    pub fn len(&self) -> usize {
        self.options.len()
    }

    pub fn is_empty(&self) -> bool {
        self.options.is_empty()
    }

    fn enabled_indices(&self) -> impl Iterator<Item = usize> + '_ {
        self.options
            .iter()
            .enumerate()
            .filter(|(_, o)| o.enabled)
            .map(|(i, _)| i)
    }

    /// Move cursor skipping disabled options. No-op on empty menus.
    pub fn move_cursor(&mut self, delta: isize) {
        let enabled: Vec<usize> = self.enabled_indices().collect();
        if enabled.is_empty() {
            return;
        }
        let pos = enabled.iter().position(|&i| i >= self.cursor).unwrap_or(0);
        let next = ((pos as isize + delta).rem_euclid(enabled.len() as isize)) as usize;
        self.cursor = enabled[next];
    }

    /// First enabled option index (for initial cursor placement).
    pub fn first_enabled(&self) -> Option<usize> {
        self.enabled_indices().next()
    }

    /// The option under the cursor, if enabled.
    pub fn current(&self) -> Option<&MenuOption> {
        self.options.get(self.cursor).filter(|o| o.enabled)
    }

    /// Render options as lines for an overlay body. Returns the line
    /// count so the caller can size the overlay. `x_offset` is unused —
    /// overlays own their rect; lines are content only.
    pub fn render_lines(&self) -> Vec<Line<'static>> {
        self.options
            .iter()
            .enumerate()
            .map(|(i, o)| {
                let cursor = if i == self.cursor { "▸ " } else { "  " };
                let mut spans = vec![Span::raw(cursor.to_string())];
                let label_style = if o.enabled {
                    Style::default()
                } else {
                    Style::default().add_modifier(Modifier::DIM)
                };
                spans.push(Span::styled(o.label.clone(), label_style));
                if let Some(reason) = &o.reason {
                    if !o.enabled {
                        spans.push(Span::styled(
                            format!("  — {}", reason),
                            Style::default().add_modifier(Modifier::DIM),
                        ));
                    }
                }
                Line::from(spans)
            })
            .collect()
    }
}

/// Inline editable text field (contract §3.1 `field`): filter box,
/// commit message line, ref name, upstream spec. Char-based cursor;
/// callers own focus policy (which field is active) and key routing
/// while focused — this type only models the buffer and editing ops.
#[derive(Debug, Clone)]
pub struct FieldState {
    pub text: String,
    /// Char index of the insertion cursor (0..=chars).
    pub cursor: usize,
}

impl FieldState {
    pub fn new(text: impl Into<String>) -> Self {
        let text = text.into();
        let cursor = text.chars().count();
        Self { text, cursor }
    }

    pub fn empty() -> Self {
        Self::new("")
    }

    fn chars(&self) -> Vec<char> {
        self.text.chars().collect()
    }

    pub fn insert(&mut self, c: char) {
        let mut v = self.chars();
        let pos = self.cursor.min(v.len());
        v.insert(pos, c);
        self.text = v.into_iter().collect();
        self.cursor = pos + 1;
    }

    pub fn push_str(&mut self, s: &str) {
        for c in s.chars() {
            self.insert(c);
        }
    }

    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let mut v = self.chars();
        v.remove(self.cursor - 1);
        self.cursor -= 1;
        self.text = v.into_iter().collect();
    }

    pub fn delete(&mut self) {
        let mut v = self.chars();
        if self.cursor < v.len() {
            v.remove(self.cursor);
            self.text = v.into_iter().collect();
        }
    }

    pub fn move_left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn move_right(&mut self) {
        self.cursor = (self.cursor + 1).min(self.text.chars().count());
    }

    /// (before-cursor, at-cursor) char split for rendering.
    pub fn cursor_char_pos(&self) -> usize {
        self.cursor.min(self.text.chars().count())
    }
}

/// Compact state badge: glyph + short label. `color` is applied to the
/// glyph only as a redundant cue — the label always carries meaning
/// (contract §3.1: state is never color-only).
pub fn state_badge(glyph: &str, label: &str, color: ratatui::style::Color) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{} ", glyph), Style::default().fg(color)),
        Span::raw(label.to_string()),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opt(id: u32, label: &str, enabled: bool) -> MenuOption {
        MenuOption {
            id,
            label: label.into(),
            enabled,
            reason: None,
        }
    }

    #[test]
    fn hit_map_returns_topmost() {
        let mut m = HitMap::new();
        m.push(1, Rect::new(0, 0, 10, 1));
        m.push(2, Rect::new(2, 0, 4, 1));
        assert_eq!(m.hit(3, 0), Some(2));
        assert_eq!(m.hit(8, 0), Some(1));
        assert_eq!(m.hit(20, 0), None);
    }

    #[test]
    fn menu_skips_disabled() {
        let mut menu = MenuModel::new(vec![opt(1, "a", true), opt(2, "b", false), opt(3, "c", true)]);
        menu.move_cursor(1);
        assert_eq!(menu.cursor, 2);
        menu.move_cursor(1);
        assert_eq!(menu.cursor, 0);
        menu.move_cursor(-1);
        assert_eq!(menu.cursor, 2);
    }

    #[test]
    fn menu_current_none_when_disabled_under_cursor() {
        let mut menu = MenuModel::new(vec![opt(1, "a", false), opt(2, "b", true)]);
        menu.cursor = 0;
        assert!(menu.current().is_none());
    }

    #[test]
    fn action_chip_width_matches_text() {
        let (spans, w) = action_chip("stage", true, false);
        assert_eq!(w, "[ stage ]".len() as u16);
        assert_eq!(spans.len(), 1);
        let (_, w2) = action_chip("commit all changes", true, true);
        assert_eq!(w2, "[ commit all changes ]".len() as u16);
    }
}
