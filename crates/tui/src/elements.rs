//! `tui-surfaces/v2` element primitives (ADR-0039, contract §3).
//!
//! The v2 surface model is an *element composition* inside whatever
//! rectangle herdr gives the pane — not a fixed frame. This module holds
//! the small shared pieces both reference implementations (git #430,
//! inbox #431) need:
//!
//! - [`HitMap`] / [`HitId`] — pointer hit-testing for buttons, rows,
//!   and menus. Plugins render elements, record their rects, and
//!   dispatch mouse events through the map; every hit keeps a keyboard
//!   equivalent (contract §5).
//! - [`FieldState`] — inline editable text field (filter box, commit
//!   message line, ref name) with char-based cursor and editing ops.
//!
//! The pre-`tui-visual-v1` `[ label ]` chip, arrow-only `MenuModel`
//! rows, and `state_badge` were removed once every consumer migrated
//! (#549); [`button`], [`dialog_header`], [`dialog_footer`],
//! [`pad_row`], and [`FieldState::render_line`] are the surviving
//! primitives.
//!
//! Deliberately immediate-mode like `shell`: no widget tree, no event
//! loop. Plugins own focus, scrolling, and overlay stacks.

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use crate::theme::{color_rgb, contrast_ratio, Theme};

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

// ---------------------------------------------------------------------------
// tui-visual-v1 themed components (#533).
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
/// Secondary text painted with `theme.muted` — and disabled text
/// painted with `theme.disabled` — is promoted to
/// `theme.selected_muted` so it stays legible on the selection fill
/// (`tui-visual-v2` §2.7 floors apply on `selected` too); modifiers
/// such as DIM are preserved.
///
/// Status roles get their selected-context variants
/// (`selected_success`/`selected_warning`/`selected_error`/
/// `selected_info`; `current` shares `info`'s hue): the base status
/// colors fall below the 3:1 floor on the selection fill (#549
/// R3-02). Any remaining foreground that still fails 3:1 against the
/// selection background is demoted to `selected_muted` — status
/// meaning survives through the glyph/label companion the contract
/// requires, never through unreadable color.
pub fn selected_row(line: Line<'static>, width: u16, theme: &Theme) -> Line<'static> {
    let promote = theme.muted.fg.is_some()
        && theme
            .selected_muted
            .fg
            .is_some_and(|c| Some(c) != theme.muted.fg);
    let line = if promote {
        Line::from(
            line.spans
                .into_iter()
                .map(|s| {
                    let demoted = s.style.fg == theme.muted.fg || s.style.fg == theme.disabled.fg;
                    if demoted {
                        Span::styled(s.content, s.style.fg(theme.selected_muted.fg.unwrap()))
                    } else {
                        s
                    }
                })
                .collect::<Vec<_>>(),
        )
    } else {
        line
    };
    let line = resolve_selected_status(line, theme);
    pad_row(line, width, theme.selected)
}

/// Remap foregrounds on the `selected` surface so every painted cell
/// meets the status floor (>=3:1). Spans carrying their own
/// background keep their pairing untouched; spans without a
/// determinate fg/bg (Reset, terminal default) are left alone.
fn resolve_selected_status(line: Line<'static>, theme: &Theme) -> Line<'static> {
    let (Some(sel_bg), false) = (theme.selected.bg, theme.monochrome) else {
        return line;
    };
    let Some(sel_bg_rgb) = color_rgb(sel_bg) else {
        return line;
    };
    let status_map: [(Option<ratatui::style::Color>, Option<ratatui::style::Color>); 5] = [
        (theme.success.fg, theme.selected_success.fg),
        (theme.warning.fg, theme.selected_warning.fg),
        (theme.error.fg, theme.selected_error.fg),
        (theme.info.fg, theme.selected_info.fg),
        (theme.current.fg, theme.selected_info.fg),
    ];
    Line::from(
        line.spans
            .into_iter()
            .map(|s| {
                if s.style.bg.is_some() {
                    return s;
                }
                let Some(fg) = s.style.fg else {
                    return s;
                };
                let mut resolved = fg;
                for (base, selected) in status_map {
                    if base == Some(fg) {
                        if let Some(c) = selected {
                            resolved = c;
                        }
                        break;
                    }
                }
                let compliant = color_rgb(resolved)
                    .map(|rgb| contrast_ratio(rgb, sel_bg_rgb) >= 3.0)
                    .unwrap_or(true);
                if !compliant {
                    if let Some(muted) = theme.selected_muted.fg {
                        resolved = muted;
                    }
                }
                if resolved == fg {
                    s
                } else {
                    Span::styled(s.content, s.style.fg(resolved))
                }
            })
            .collect::<Vec<_>>(),
    )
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

    #[test]
    fn hit_map_returns_topmost() {
        let mut m = HitMap::new();
        m.push(1, Rect::new(0, 0, 10, 1));
        m.push(2, Rect::new(2, 0, 4, 1));
        assert_eq!(m.hit(3, 0), Some(2));
        assert_eq!(m.hit(8, 0), Some(1));
        assert_eq!(m.hit(20, 0), None);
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

    /// #549 R3-02: status roles on a selected row resolve to their
    /// selected-context variants (>=3:1 on the selection fill), and
    /// any still-noncompliant foreground demotes to selected_muted.
    #[test]
    fn selected_row_resolves_status_roles_on_selection_fill() {
        for t in [Theme::dark(), Theme::light()] {
            let line = Line::from(vec![
                Span::styled("ok ", t.success),
                Span::styled("warn ", t.warning),
                Span::styled("err ", t.error),
                Span::styled("info ", t.info),
                Span::styled("cur ", t.current),
                Span::styled("muted-note", t.muted),
            ]);
            let out = selected_row(line, 40, &t);
            let sel_bg = crate::theme::color_rgb(t.selected.bg.unwrap()).unwrap();
            for s in &out.spans {
                // pad_row gives every content span the selection bg;
                // what matters is that each painted fg holds >=3:1.
                let Some(fg) = s.style.fg else { continue };
                let rgb = crate::theme::color_rgb(fg).unwrap();
                assert!(
                    crate::theme::contrast_ratio(rgb, sel_bg) >= 3.0,
                    "span {:?} fg {fg:?} fails 3:1 on selected",
                    s.content
                );
            }
            // Status hues are preserved via the selected variants,
            // not flattened to muted.
            let success_fg = out
                .spans
                .iter()
                .find(|s| s.content.contains("ok"))
                .and_then(|s| s.style.fg)
                .unwrap();
            assert_eq!(success_fg, t.selected_success.fg.unwrap());
        }
    }

    /// A status span carrying its own background keeps its pairing —
    /// the selection fill must not repaint badge surfaces.
    #[test]
    fn selected_row_preserves_spans_with_own_background() {
        let t = theme();
        let badge_bg = t.raised_high.bg;
        let line = Line::from(vec![Span::styled(
            "badge".to_string(),
            t.error.patch(Style::default().bg(badge_bg.unwrap())),
        )]);
        let out = selected_row(line, 20, &t);
        let badge = out
            .spans
            .iter()
            .find(|s| s.content.contains("badge"))
            .unwrap();
        assert_eq!(badge.style.bg, badge_bg);
        assert_eq!(badge.style.fg, t.error.fg);
    }
}
