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
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use crate::theme::Theme;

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
            .find(|r| {
                col >= r.rect.x
                    && col < r.rect.x + r.rect.width
                    && row >= r.rect.y
                    && row < r.rect.y + r.rect.height
            })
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

// ---------------------------------------------------------------------------
// tui-visual-v1 themed components (#533). These supersede the literal
// `[ label ]` chip and arrow-only rendering; unmigrated consumers keep the
// legacy helpers above until their migration tickets land.
// ---------------------------------------------------------------------------

/// Pad `line` to `width` cells with `bg` applied to every span that has
/// no background of its own, then fill the remainder. This is how a
/// selected row or a diff row gets a true full-width surface instead of
/// a floating highlight.
pub fn pad_row(line: Line<'static>, width: u16, bg: Style) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = line
        .spans
        .into_iter()
        .map(|s| match (s.style.bg, bg.bg) {
            (None, Some(bg_color)) => Span::styled(s.content, s.style.bg(bg_color)),
            _ => s,
        })
        .collect();
    let used = spans
        .iter()
        .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
        .sum::<usize>();
    let w = width as usize;
    if used < w {
        spans.push(Span::styled(" ".repeat(w - used), bg));
    }
    Line::from(spans)
}

/// Selected-row treatment: full-width `theme.selected` surface.
pub fn selected_row(line: Line<'static>, width: u16, theme: &Theme) -> Line<'static> {
    pad_row(line, width, theme.selected)
}

/// Button variant — the contract's primary/secondary distinction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonKind {
    Primary,
    Secondary,
}

/// Render a composed button affordance (`tui-visual-v1` §4.1): a padded
/// ` label ` cell region, never literal `[ label ]`. Returns spans and
/// the exact cell width for hit-region recording.
///
/// - `Primary` + enabled: `primary_bg` fill with `on_primary` text.
/// - `Secondary`: muted label; `focused` promotes to `raised_high` fill
///   with foreground text.
/// - Disabled (either kind): `theme.disabled`, no fill — the caller
///   surfaces the reason via status/detail.
/// - `theme.monochrome`: emphasis via modifiers (bold/reverse), no bg.
pub fn button(
    label: &str,
    kind: ButtonKind,
    enabled: bool,
    focused: bool,
    theme: &Theme,
) -> (Vec<Span<'static>>, u16) {
    let text = format!(" {} ", label);
    let width = UnicodeWidthStr::width(text.as_str()) as u16;
    let style = if !enabled {
        theme.disabled
    } else if theme.monochrome {
        match (kind, focused) {
            (ButtonKind::Primary, _) => theme.primary,
            (ButtonKind::Secondary, true) => {
                Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
            }
            (ButtonKind::Secondary, false) => theme.muted,
        }
    } else {
        match (kind, focused) {
            (ButtonKind::Primary, _) => Style::default().fg(theme.on_primary).bg(theme.primary_bg),
            (ButtonKind::Secondary, true) => theme
                .raised_high
                .patch(Style::default().fg(theme.foreground.fg.unwrap_or(Color::Reset))),
            (ButtonKind::Secondary, false) => theme.muted,
        }
    };
    (vec![Span::styled(text, style)], width)
}

impl MenuModel {
    /// Themed menu/palette rows (`tui-visual-v1` §4.2). The cursor row is
    /// a full-width `theme.selected` surface with a `▌` marker; disabled
    /// rows stay dimmed with their `— reason`. Rows are padded to `width`
    /// on `theme.raised` so the overlay surface is uniform.
    pub fn render_styled(&self, theme: &Theme, width: u16) -> Vec<Line<'static>> {
        self.options
            .iter()
            .enumerate()
            .map(|(i, o)| {
                let selected = i == self.cursor;
                let marker = if selected { "▌" } else { " " };
                let marker_style = if selected { theme.primary } else { theme.muted };
                let label_style = if o.enabled {
                    theme.foreground
                } else {
                    theme.disabled
                };
                let mut spans = vec![
                    Span::styled(marker.to_string(), marker_style),
                    Span::raw(" ".to_string()),
                    Span::styled(o.label.clone(), label_style),
                ];
                if let Some(reason) = &o.reason {
                    if !o.enabled {
                        spans.push(Span::styled(format!("  — {}", reason), theme.muted));
                    }
                }
                let line = Line::from(spans);
                let bg = if selected {
                    theme.selected
                } else {
                    theme.raised
                };
                pad_row(line, width, bg)
            })
            .collect()
    }
}

impl FieldState {
    /// Themed field row (`tui-visual-v1` §4.4): `label: value▏` with the
    /// cursor visible while focused, `placeholder` shown muted when the
    /// buffer is empty, clipped to `width` cells.
    pub fn render_line(
        &self,
        label: &str,
        focused: bool,
        placeholder: &str,
        theme: &Theme,
        width: u16,
    ) -> Line<'static> {
        let prefix = format!("{}: ", label);
        let prefix_w = UnicodeWidthStr::width(prefix.as_str());
        let budget = (width as usize).saturating_sub(prefix_w + 1);
        let mut content = String::new();
        if self.text.is_empty() {
            if focused {
                content.push('▏');
            }
            content.push_str(if placeholder.is_empty() {
                " "
            } else {
                placeholder
            });
        } else {
            let chars: Vec<char> = self.text.chars().collect();
            let cur = self.cursor.min(chars.len());
            for (i, c) in chars.iter().enumerate() {
                if focused && i == cur {
                    content.push('▏');
                }
                content.push(*c);
            }
            if focused && cur == chars.len() {
                content.push('▏');
            }
        }
        // Clip content to the column budget (the cursor marker counts).
        let mut clipped = String::new();
        let mut w = 0usize;
        for c in content.chars() {
            let cw = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
            if w + cw > budget {
                break;
            }
            w += cw;
            clipped.push(c);
        }
        let content_style = if self.text.is_empty() {
            theme.muted
        } else {
            theme.foreground
        };
        let prefix_span = Span::styled(prefix, theme.muted);
        // Focused empty field: cursor glyph in foreground, placeholder muted.
        if self.text.is_empty() && focused && !placeholder.is_empty() {
            return Line::from(vec![
                prefix_span,
                Span::styled("▏".to_string(), theme.foreground),
                Span::styled(placeholder.to_string(), theme.muted),
            ]);
        }
        Line::from(vec![prefix_span, Span::styled(clipped, content_style)])
    }
}

/// Dialog header row (`tui-visual-v1` §4.3): bold title left, close
/// hint (`esc`) right-aligned muted. Returns `None`-free content — the
/// caller renders it inside a `theme.raised` surface.
pub fn dialog_header(title: &str, close_hint: &str, theme: &Theme, width: u16) -> Line<'static> {
    let title = crate::text::ellipsize(title, (width as usize).saturating_sub(8));
    let title_w = UnicodeWidthStr::width(title.as_str());
    let hint_w = UnicodeWidthStr::width(close_hint);
    let gap = (width as usize).saturating_sub(title_w + hint_w);
    Line::from(vec![
        Span::styled(title, theme.foreground.add_modifier(Modifier::BOLD)),
        Span::raw(" ".repeat(gap)),
        Span::styled(close_hint.to_string(), theme.muted),
    ])
}

/// Dialog footer band content (`tui-visual-v1` §4.3): `secondary`
/// `key label` hints grouped left, `primary` grouped right, all muted
/// subordinate text. Pairs are `(key, label)`; empty groups collapse.
pub fn dialog_footer(
    secondary: &[(&str, &str)],
    primary: &[(&str, &str)],
    theme: &Theme,
    width: u16,
) -> Line<'static> {
    fn group(items: &[(&str, &str)]) -> (String, usize) {
        let mut text = String::new();
        for (i, (key, label)) in items.iter().enumerate() {
            if i > 0 {
                text.push_str("  ");
            }
            text.push_str(&format!("{} {}", key, label));
        }
        let w = UnicodeWidthStr::width(text.as_str());
        (text, w)
    }
    let (sec, sec_w) = group(secondary);
    let (pri, pri_w) = group(primary);
    let gap = (width as usize).saturating_sub(sec_w + pri_w + 1);
    let mut spans = vec![Span::styled(sec, theme.muted)];
    if !pri.is_empty() {
        spans.push(Span::raw(" ".repeat(gap)));
        spans.push(Span::styled(pri, theme.primary));
    }
    Line::from(spans)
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
        let mut menu = MenuModel::new(vec![
            opt(1, "a", true),
            opt(2, "b", false),
            opt(3, "c", true),
        ]);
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

    // ---- tui-visual-v1 themed components ----

    use crate::theme::Theme;

    fn theme() -> Theme {
        Theme::dark()
    }

    #[test]
    fn button_primary_has_fill_and_on_primary_fg() {
        let t = theme();
        let (spans, w) = button("commit", ButtonKind::Primary, true, false, &t);
        assert_eq!(w, " commit ".len() as u16);
        assert_eq!(spans[0].style.bg, Some(t.primary_bg));
        assert_eq!(spans[0].style.fg, Some(t.on_primary));
    }

    #[test]
    fn button_disabled_has_no_fill() {
        let t = theme();
        let (spans, _) = button("commit", ButtonKind::Primary, false, false, &t);
        assert_eq!(spans[0].style, t.disabled);
        assert!(spans[0].style.bg.is_none());
    }

    #[test]
    fn button_secondary_focus_uses_raised_high() {
        let t = theme();
        let (spans, _) = button("stage", ButtonKind::Secondary, true, true, &t);
        assert_eq!(spans[0].style.bg, t.raised_high.bg);
    }

    #[test]
    fn button_monochrome_uses_modifiers() {
        let t = Theme::ascii();
        let (spans, _) = button("commit", ButtonKind::Primary, true, false, &t);
        assert!(spans[0].style.add_modifier.contains(Modifier::REVERSED));
        assert!(spans[0].style.bg.is_none());
    }

    #[test]
    fn pad_row_fills_width_and_bg() {
        let t = theme();
        let line = Line::from(vec![Span::raw("abc")]);
        let out = pad_row(line, 10, t.selected);
        let total: usize = out
            .spans
            .iter()
            .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
            .sum();
        assert_eq!(total, 10);
        // first span gained the selection bg
        assert_eq!(out.spans[0].style.bg, t.selected.bg);
        // trailing fill span
        assert_eq!(out.spans.last().unwrap().content.as_ref(), "       ");
    }

    #[test]
    fn menu_render_styled_marks_cursor_row() {
        let t = theme();
        let menu = MenuModel::new(vec![opt(1, "alpha", true), opt(2, "beta", false)]);
        let lines = menu.render_styled(&t, 20);
        assert_eq!(lines.len(), 2);
        // cursor row carries selected bg on every span
        assert!(lines[0].spans.iter().all(|s| s.style.bg == t.selected.bg));
        assert_eq!(lines[0].spans[0].content.as_ref(), "▌");
        // disabled row keeps raised bg and dimmed label
        assert!(lines[1].spans.iter().all(|s| s.style.bg == t.raised.bg));
        let label = lines[1]
            .spans
            .iter()
            .find(|s| s.content.as_ref() == "beta")
            .unwrap();
        // pad_row adds the raised bg but keeps the disabled fg/dim.
        assert_eq!(label.style.fg, t.disabled.fg);
        assert!(label.style.add_modifier.contains(Modifier::DIM));
    }

    #[test]
    fn field_render_shows_cursor_and_placeholder() {
        let t = theme();
        let f = FieldState::new("hi");
        let line = f.render_line("filter", true, "type here", &t, 40);
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "filter: hi▏");
        let empty = FieldState::empty();
        let line2 = empty.render_line("filter", false, "type here", &t, 40);
        let text2: String = line2.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text2, "filter: type here");
    }

    #[test]
    fn dialog_header_places_close_hint_right() {
        let t = theme();
        let line = dialog_header("Confirm", "esc", &t, 40);
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(text.starts_with("Confirm"));
        assert!(text.ends_with("esc"));
        assert_eq!(UnicodeWidthStr::width(text.as_str()), 40);
    }

    #[test]
    fn dialog_footer_splits_groups() {
        let t = theme();
        let line = dialog_footer(&[("?", "help")], &[("enter", "confirm")], &t, 60);
        let spans = &line.spans;
        assert_eq!(spans[0].content.as_ref(), "? help");
        assert_eq!(spans.last().unwrap().content.as_ref(), "enter confirm");
    }
}
