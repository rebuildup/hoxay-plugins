//! `tui-visual-v2` console primitives.
//!
//! This module is the shared rendering foundation for interactive
//! surfaces: width modes, boundary-safe status hints, row anatomy,
//! group headers, context-strip actions, honest meters, and opt-in
//! layout helpers (`console_bands`, `master_detail`). `tui-visual-v2`
//! v2.1 removed the mandatory four-band skeleton — composition belongs
//! to each surface — so `console_bands` is one available header/body/
//! footer composition, not a requirement. It is deliberately
//! immediate-mode like the rest of this crate: plugins own state and
//! input routing, while these functions make the visual contract hard
//! to accidentally reimplement differently in fifteen places.

use std::collections::HashSet;

use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use crate::elements::{button, selected_row, ButtonKind};
use crate::safety::sanitize_display;
use crate::text::ellipsize;
use crate::theme::Theme;

/// Width modes from `tui-visual-v2` §2.7.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum WidthMode {
    Wide,
    Standard,
    Narrow,
    Minimal,
}

impl WidthMode {
    pub fn for_width(width: u16) -> Self {
        match width {
            92.. => WidthMode::Wide,
            56..=91 => WidthMode::Standard,
            40..=55 => WidthMode::Narrow,
            _ => WidthMode::Minimal,
        }
    }

    /// Whether trailing row buttons may be painted. They are the first
    /// row element to disappear in narrow mode; direct keys remain
    /// available and are advertised in the persistent hint line.
    pub fn trailing_row_actions(self) -> bool {
        matches!(self, WidthMode::Wide | WidthMode::Standard)
    }

    /// Whether secondary/detail columns may use body width.
    pub fn detail_columns(self) -> bool {
        matches!(self, WidthMode::Wide)
    }

    /// Whether the master/detail composition may be used (`>=92`).
    pub fn master_detail(self) -> bool {
        matches!(self, WidthMode::Wide)
    }
}

/// One valid console composition — header row, body, footer row —
/// for surfaces that choose the stacked single-column layout. This is
/// NOT mandatory under `tui-visual-v2` v2.1; surfaces may compose
/// master/detail or domain-specific arrangements instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConsoleBands {
    pub context: Rect,
    pub scope: Rect,
    pub body: Rect,
    pub status: Rect,
}

/// Split `area` into header/body/footer bands. `context` and `scope`
/// are one-row header bands; `status` is the one-row footer;
/// `body` receives all remaining rows. Returns `None` when the
/// rectangle cannot honestly materialize the composition and the
/// caller must show a resize hint instead.
pub fn console_bands(area: Rect) -> Option<ConsoleBands> {
    if area.width < 4 || area.height < 4 {
        return None;
    }
    Some(ConsoleBands {
        context: Rect::new(area.x, area.y, area.width, 1),
        scope: Rect::new(area.x, area.y + 1, area.width, 1),
        body: Rect::new(area.x, area.y + 2, area.width, area.height - 3),
        status: Rect::new(area.x, area.y + area.height - 1, area.width, 1),
    })
}

/// Split `area` into a master list pane and a detail pane with a
/// 2-cell gap (`tui-visual-v2` §2.1/§2.3 — the list/detail gutter must
/// stay >= 2 cells so pane content never touches). `list_width` is the
/// master pane's cell width; the detail pane takes the remainder.
/// Returns `None` when either pane would be unusable — callers fall
/// back to the stacked composition below `WidthMode::Wide`.
pub fn master_detail(area: Rect, list_width: u16) -> Option<(Rect, Rect)> {
    const MIN_PANE: u16 = 20;
    const GAP: u16 = 2;
    if area.width < MIN_PANE + GAP + MIN_PANE || list_width < MIN_PANE {
        return None;
    }
    let list = Rect::new(area.x, area.y, list_width.min(area.width), area.height);
    let detail_x = area.x + list.width + GAP;
    let detail_w = area.width.saturating_sub(list.width + GAP);
    if detail_w < MIN_PANE {
        return None;
    }
    Some((list, Rect::new(detail_x, area.y, detail_w, area.height)))
}

/// Minimal-mode fallback for rectangles too small for a console.
pub fn resize_hint(area: Rect, theme: &Theme) -> Line<'static> {
    let text = if area.width < 24 {
        "resize".to_string()
    } else {
        "resize terminal — surface unavailable".to_string()
    };
    Line::from(Span::styled(
        ellipsize(&text, area.width as usize),
        theme.muted,
    ))
}

/// Join key-hint groups while `width` permits, dropping whole
/// `·`-separated groups from the right. Never cuts a key or label in
/// the middle. Groups are supplied in left-to-right priority order.
pub fn fit_hint_groups(groups: &[&str], width: u16) -> String {
    let width = width as usize;
    let mut out = String::new();
    for group in groups {
        let group = group.trim();
        if group.is_empty() {
            continue;
        }
        let candidate = if out.is_empty() {
            group.to_string()
        } else {
            format!("{out} · {group}")
        };
        if UnicodeWidthStr::width(candidate.as_str()) <= width {
            out = candidate;
        } else {
            break;
        }
    }
    out
}

/// Boundary-safe variant for existing `a · b · c` hint strings. Groups
/// are separated by a *spaced* middle dot (` · `); a compact
/// `stage·unstage` inside one group is preserved verbatim. When groups
/// are dropped, the row explicitly says more help exists by ending in
/// `…`; a group is still never cut in the middle.
pub fn fit_hint_text(hints: &str, width: u16) -> String {
    let groups: Vec<&str> = hints
        .split(" · ")
        .map(str::trim)
        .filter(|g| !g.is_empty())
        .collect();
    let width = width as usize;
    let full = groups.join(" · ");
    if UnicodeWidthStr::width(full.as_str()) <= width {
        return full;
    }
    for count in (1..groups.len()).rev() {
        let head = groups[..count].join(" · ");
        if UnicodeWidthStr::width(head.as_str()) < width {
            return format!("{head}…");
        }
    }
    if width >= 1 {
        "…".to_string()
    } else {
        String::new()
    }
}

/// One persistent-footer key/action token. `key` is the discoverable
/// binding (`j/k`, `enter`, `?`); `action` is what it does. Tokens are
/// composed by the surface in left-to-right priority order — the
/// renderer deduplicates by key and sheds whole groups, never legacy
/// prose fragments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyHint {
    pub key: String,
    pub action: String,
}

impl KeyHint {
    pub fn new(key: impl Into<String>, action: impl Into<String>) -> Self {
        Self {
            key: sanitize_display(&key.into()),
            action: sanitize_display(&action.into()),
        }
    }

    pub fn label(&self) -> String {
        match (self.key.is_empty(), self.action.is_empty()) {
            (true, true) => String::new(),
            (true, false) => self.action.clone(),
            (false, true) => self.key.clone(),
            (false, false) => format!("{} {}", self.key, self.action),
        }
    }
}

fn key_hint_labels(hints: &[KeyHint]) -> Vec<String> {
    let mut seen_keys = HashSet::new();
    let mut labels = Vec::new();
    for hint in hints {
        if hint.key.is_empty() || !seen_keys.insert(hint.key.clone()) {
            continue;
        }
        let label = hint.label();
        if !label.is_empty() {
            labels.push(label);
        }
    }
    labels
}

fn fit_hint_label_list(labels: &[String], width: u16) -> String {
    let width = width as usize;
    let full = labels.join(" · ");
    if UnicodeWidthStr::width(full.as_str()) <= width {
        return full;
    }
    for count in (1..labels.len()).rev() {
        let head = labels[..count].join(" · ");
        if UnicodeWidthStr::width(head.as_str()) < width {
            return format!("{head}…");
        }
    }
    if width >= 1 {
        "…".to_string()
    } else {
        String::new()
    }
}

/// Fit structured footer tokens into `width` display cells. Duplicate
/// keys keep their first occurrence; overflow drops whole `·` groups
/// from the right and marks the cut with `…`.
pub fn fit_key_hints(hints: &[KeyHint], width: u16) -> String {
    fit_hint_label_list(&key_hint_labels(hints), width)
}

/// Compose one footer line from optional status prose plus ordered key
/// hints. The status keeps at least enough room for the first hint
/// token so discoverable help/actions are not squeezed out by a long
/// transient message; hints still shed whole groups left-to-right.
pub fn footer_text(status: &str, hints: &[KeyHint], width: u16) -> String {
    let width = width as usize;
    let status = sanitize_display(status).trim().to_string();
    let labels = key_hint_labels(hints);
    if labels.is_empty() {
        return ellipsize(&status, width);
    }

    let first_hint_w = UnicodeWidthStr::width(labels[0].as_str());
    let status_budget = width.saturating_sub(first_hint_w + 4);
    let mut status = status;
    if !status.is_empty() {
        status = if status_budget == 0 {
            String::new()
        } else {
            ellipsize(&status, status_budget)
        };
    }
    let status_w = UnicodeWidthStr::width(status.as_str());
    let sep = usize::from(!status.is_empty());
    let hint_budget = width.saturating_sub(status_w + sep * 3);
    let hints = fit_hint_label_list(&labels, hint_budget as u16);

    match (status.is_empty(), hints.is_empty()) {
        (true, true) => String::new(),
        (true, false) => hints,
        (false, true) => status,
        (false, false) => format!("{status} · {hints}"),
    }
}

/// A compact glyph+label status badge. Lower `priority` values are
/// semantically more important and are the last to shed at narrow
/// widths; counts and ages should therefore use larger values.
#[derive(Debug, Clone)]
pub struct Badge {
    pub text: String,
    pub style: Style,
    pub priority: u8,
}

impl Badge {
    pub fn new(glyph: &str, label: &str, style: Style, priority: u8) -> Self {
        let text = if glyph.is_empty() {
            sanitize_display(label)
        } else {
            format!("{} {}", glyph, sanitize_display(label))
        };
        Self {
            text,
            style,
            priority,
        }
    }

    pub fn plain(text: &str, style: Style, priority: u8) -> Self {
        Self {
            text: sanitize_display(text),
            style,
            priority,
        }
    }

    fn width(&self) -> usize {
        UnicodeWidthStr::width(self.text.as_str())
    }
}

/// One composed action affordance. `render_list_row` accepts at most
/// one per row by construction; context strips use a slice for
/// surface-level actions.
#[derive(Debug, Clone)]
pub struct RowAction {
    pub label: String,
    pub kind: ButtonKind,
    pub enabled: bool,
    pub focused: bool,
}

impl RowAction {
    pub fn new(label: &str, kind: ButtonKind, enabled: bool) -> Self {
        Self {
            label: sanitize_display(label),
            kind,
            enabled,
            focused: false,
        }
    }

    pub fn secondary(label: &str, enabled: bool) -> Self {
        Self::new(label, ButtonKind::Secondary, enabled)
    }

    pub fn primary(label: &str, enabled: bool) -> Self {
        Self::new(label, ButtonKind::Primary, enabled)
    }

    fn render(&self, theme: &Theme) -> (Vec<Span<'static>>, u16) {
        button(&self.label, self.kind, self.enabled, self.focused, theme)
    }
}

/// A proportional meter embedded in a row. Width is part of the
/// specification because the caller chooses the width-mode-appropriate
/// size; the renderer never invents space for it at the expense of the
/// right-side cluster.
#[derive(Debug, Clone, Copy)]
pub struct MeterSpec {
    pub width: u16,
    pub ratio: f64,
    pub fill: Style,
    pub empty: Style,
}

/// Bound for sparse list regions on very wide terminals (#549 R3-02):
/// at >=120 cells a standalone list's content region (rows, trailing
/// badges/actions, selection fill) is capped at 100 cells so the
/// right-edge cluster stays near the title. Surfaces whose primary
/// content is a real table/reading layout opt out via
/// [`ListRow::unbounded`]; master/detail panes are already narrower
/// than the cap and unaffected.
pub fn list_region_width(width: u16) -> u16 {
    if width >= 120 {
        width.min(100)
    } else {
        width
    }
}

/// Input for the canonical list-row anatomy. `prefix` is for fixed
/// leading semantics such as git's two-cell state tag; `primary` is the
/// human label; `metadata` is one muted trailing span. Badges are
/// sorted by priority before placement.
#[derive(Debug, Clone)]
pub struct ListRow {
    pub marker: Option<(String, Style)>,
    pub prefix: Vec<(String, Style)>,
    pub primary: String,
    pub primary_style: Option<Style>,
    pub metadata: String,
    pub meter: Option<MeterSpec>,
    pub badges: Vec<Badge>,
    pub action: Option<RowAction>,
    pub selected: bool,
    /// Opt out of [`list_region_width`] bounding for rows that are
    /// themselves tabular/reading content needing the full width.
    pub unbounded: bool,
}

impl ListRow {
    pub fn new(primary: &str) -> Self {
        Self {
            marker: None,
            prefix: Vec::new(),
            primary: primary.to_string(),
            primary_style: None,
            metadata: String::new(),
            meter: None,
            badges: Vec::new(),
            action: None,
            selected: false,
            unbounded: false,
        }
    }
}

/// Result of row composition. `action_rect` is `(x, width)` relative
/// to the row's left edge; callers translate it into their hit map.
#[derive(Debug, Clone)]
pub struct ComposedRow {
    pub line: Line<'static>,
    pub action_rect: Option<(u16, u16)>,
    pub dropped_badges: usize,
    pub action_visible: bool,
}

fn fixed_spans_width(spans: &[(String, Style)]) -> usize {
    spans
        .iter()
        .map(|(text, _)| UnicodeWidthStr::width(text.as_str()))
        .sum()
}

fn right_cluster_width(badges: &[Badge], action_width: u16) -> usize {
    let badges_width =
        badges.iter().map(Badge::width).sum::<usize>() + badges.len().saturating_sub(1) * 2;
    let action_width = action_width as usize;
    match (badges_width, action_width) {
        (0, 0) => 0,
        (b, 0) => b,
        (0, a) => a,
        (b, a) => b + 1 + a,
    }
}

/// Compose the canonical row anatomy in terminal cells. The function
/// preserves the following contract even with wide Unicode input:
///
/// - at most one trailing action, hidden entirely in narrow/minimal
///   width modes;
/// - low-priority badges shed before the human label is squeezed;
/// - metadata yields before the primary label;
/// - the right cluster never collides with or clips the primary text;
/// - selection is a full-row surface.
pub fn render_list_row(row: &ListRow, width: u16, theme: &Theme) -> ComposedRow {
    render_list_row_with_mode(row, width, theme, WidthMode::for_width(width))
}

/// `render_list_row` with an explicit width mode. Master/detail panes
/// are narrower than the terminal, but shedding decisions follow the
/// *terminal* width mode (`tui-visual-v2` §2.8) — a 45%-wide list
/// pane at 120 cols is still `Wide`, not `Narrow`.
pub fn render_list_row_with_mode(
    row: &ListRow,
    width: u16,
    theme: &Theme,
    mode: WidthMode,
) -> ComposedRow {
    let width = if row.unbounded {
        width
    } else {
        list_region_width(width)
    };
    if width == 0 {
        return ComposedRow {
            line: Line::from(""),
            action_rect: None,
            dropped_badges: row.badges.len(),
            action_visible: false,
        };
    }
    let mut badges = row.badges.clone();
    badges.sort_by_key(|b| b.priority);
    let mut action = if mode.trailing_row_actions() {
        row.action.clone()
    } else {
        None
    };
    let original_badges = badges.len();

    let marker_width = row
        .marker
        .as_ref()
        .map(|(text, _)| UnicodeWidthStr::width(text.as_str()))
        .unwrap_or(0);
    let fixed_width = marker_width + fixed_spans_width(&row.prefix);
    let minimum_primary = 8usize;
    let mut action_width = action.as_ref().map(|a| a.render(theme).1).unwrap_or(0);

    // Direct keys outlive the painted affordance, so the action sheds
    // first when the row is overfull; badges then shed lowest-priority
    // last-in-order. The primary label is never reduced below the
    // minimum merely to keep decorative right-side information.
    loop {
        let right = right_cluster_width(&badges, action_width);
        let required = fixed_width + minimum_primary + usize::from(right > 0) + right;
        if required <= width as usize || (action.is_none() && badges.is_empty()) {
            break;
        }
        if action.is_some() {
            action = None;
            action_width = 0;
        } else {
            badges.pop();
        }
    }

    let action_rendered = action.as_ref().map(|a| a.render(theme));
    let action_width = action_rendered.as_ref().map(|(_, w)| *w).unwrap_or(0);
    let right_width = right_cluster_width(&badges, action_width);
    let gap_before_right = usize::from(right_width > 0);
    let meter_width = row
        .meter
        .filter(|m| m.width > 0)
        .map(|m| m.width as usize + 2)
        .unwrap_or(0);
    let available =
        (width as usize).saturating_sub(fixed_width + meter_width + right_width + gap_before_right);

    let mut metadata = sanitize_display(&row.metadata);
    let mut metadata_width = 0usize;
    // Narrow/Minimal: the human title outranks secondary metadata —
    // metadata renders only in the cells left over after the full
    // primary, and drops entirely rather than clipping the title
    // (tui-visual-v2 §2.7/§3.3.1).
    let title_first = matches!(mode, WidthMode::Narrow | WidthMode::Minimal);
    let primary_full = UnicodeWidthStr::width(row.primary.as_str());
    if !metadata.is_empty() && available > minimum_primary + 4 {
        // Metadata is subordinate: it may use at most half of the
        // remaining row and never pushes the primary below eight cells.
        let budget = if title_first {
            available.saturating_sub(primary_full + 2)
        } else {
            (available / 2).min(available - minimum_primary)
        };
        if budget >= 4 {
            metadata = ellipsize(&metadata, budget);
            metadata_width = UnicodeWidthStr::width(metadata.as_str()) + 2;
        } else {
            metadata.clear();
        }
    } else {
        metadata.clear();
    }

    let primary_budget = available.saturating_sub(metadata_width);
    let primary = ellipsize(&row.primary, primary_budget);
    let primary_style = row.primary_style.unwrap_or(theme.foreground);

    let mut spans: Vec<Span<'static>> = Vec::new();
    if let Some((marker, style)) = &row.marker {
        spans.push(Span::styled(sanitize_display(marker), *style));
    }
    for (text, style) in &row.prefix {
        spans.push(Span::styled(sanitize_display(text), *style));
    }
    spans.push(Span::styled(primary, primary_style));
    if let Some(meter) = row.meter.filter(|m| m.width > 0) {
        spans.push(Span::raw("  "));
        spans.extend(meter_cells(
            meter.width,
            meter.ratio,
            meter.fill,
            meter.empty,
        ));
    }
    if !metadata.is_empty() {
        spans.push(Span::styled(format!("  {metadata}"), theme.muted));
    }

    let left_width: usize = spans
        .iter()
        .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
        .sum();
    let right_x = (width as usize).saturating_sub(right_width);
    let gap = right_x.saturating_sub(left_width);
    spans.push(Span::raw(" ".repeat(gap)));

    let mut cx = right_x as u16;
    let mut action_rect = None;
    for (i, badge) in badges.iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw("  "));
            cx += 2;
        }
        let bw = badge.width() as u16;
        spans.push(Span::styled(badge.text.clone(), badge.style));
        cx += bw;
    }
    if let Some((action_spans, aw)) = action_rendered {
        if !badges.is_empty() {
            spans.push(Span::raw(" "));
            cx += 1;
        }
        action_rect = Some((cx, aw));
        spans.extend(action_spans);
    }

    let mut line = Line::from(spans);
    if row.selected {
        line = selected_row(line, width, theme);
    }
    ComposedRow {
        line,
        action_rect,
        dropped_badges: original_badges - badges.len(),
        action_visible: action.is_some(),
    }
}

/// Canonical non-selectable group header: ` label (n) ` with one
/// optional bulk action right-aligned. Returns the line plus the bulk
/// action's relative `(x, width)` when visible.
pub fn group_header(
    label: &str,
    count: usize,
    style: Style,
    bulk: Option<&RowAction>,
    width: u16,
    theme: &Theme,
) -> (Line<'static>, Option<(u16, u16)>) {
    let text = format!(" {} ({})", sanitize_display(label), count);
    let text_width = UnicodeWidthStr::width(text.as_str());
    let mut action_rect = None;
    let mut spans = vec![Span::styled(text, style)];
    if let Some(action) = bulk {
        let (action_spans, aw) = action.render(theme);
        if text_width + aw as usize + 2 <= width as usize {
            let x = width.saturating_sub(aw);
            let pad = x as usize - text_width;
            spans.push(Span::raw(" ".repeat(pad)));
            action_rect = Some((x, aw));
            spans.extend(action_spans);
        }
    }
    (Line::from(spans), action_rect)
}

/// Compose a context strip from caller-owned left spans and
/// right-aligned surface actions. Actions are supplied in visual
/// left-to-right order; the rightmost sheds first at narrow widths.
/// Returns action hit rectangles relative to the strip left edge in
/// the same order as the input actions that remain visible.
pub fn context_strip(
    left: Vec<Span<'static>>,
    actions: &[RowAction],
    width: u16,
    theme: &Theme,
) -> (Line<'static>, Vec<(u16, u16)>) {
    let mut visible: Vec<&RowAction> = actions.iter().collect();
    let left_width: usize = left
        .iter()
        .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
        .sum();
    loop {
        let right_width = visible
            .iter()
            .map(|a| a.render(theme).1 as usize)
            .sum::<usize>()
            + visible.len().saturating_sub(1);
        if visible.is_empty() || left_width + right_width + 2 <= width as usize {
            break;
        }
        visible.pop();
    }

    let rendered: Vec<(Vec<Span<'static>>, u16)> =
        visible.iter().map(|a| a.render(theme)).collect();
    let right_width =
        rendered.iter().map(|(_, w)| *w as usize).sum::<usize>() + rendered.len().saturating_sub(1);
    let mut spans = left;
    let pad = (width as usize).saturating_sub(left_width + right_width);
    spans.push(Span::raw(" ".repeat(pad)));
    let mut x = (width as usize).saturating_sub(right_width) as u16;
    let mut rects = Vec::new();
    for (i, (action_spans, aw)) in rendered.into_iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw(" "));
            x += 1;
        }
        rects.push((x, aw));
        x += aw;
        spans.extend(action_spans);
    }
    (Line::from(spans), rects)
}

/// Honest proportional meter cells. The filled cell count is floored
/// so the visualization never overstates the measured ratio. `ratio`
/// is clamped to `0.0..=1.0`; callers render unsupported/unmeasured
/// states explicitly instead of inventing a bar.
pub fn meter_cells(width: u16, ratio: f64, fill: Style, empty: Style) -> Vec<Span<'static>> {
    if width == 0 {
        return Vec::new();
    }
    let ratio = if ratio.is_finite() {
        ratio.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let filled = ((width as f64) * ratio).floor() as u16;
    let empty_cells = width - filled;
    vec![
        Span::styled("█".repeat(filled as usize), fill),
        Span::styled("░".repeat(empty_cells as usize), empty),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Modifier;

    fn theme() -> Theme {
        Theme::dark()
    }

    fn line_text(line: &Line<'static>) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    fn line_width(line: &Line<'static>) -> usize {
        line.spans
            .iter()
            .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
            .sum()
    }

    #[test]
    fn width_modes_match_contract_boundaries() {
        assert_eq!(WidthMode::for_width(92), WidthMode::Wide);
        assert_eq!(WidthMode::for_width(91), WidthMode::Standard);
        assert_eq!(WidthMode::for_width(56), WidthMode::Standard);
        assert_eq!(WidthMode::for_width(55), WidthMode::Narrow);
        assert_eq!(WidthMode::for_width(40), WidthMode::Narrow);
        assert_eq!(WidthMode::for_width(39), WidthMode::Minimal);
    }

    #[test]
    fn master_detail_splits_with_two_cell_gap() {
        let area = Rect::new(0, 0, 100, 20);
        let (list, detail) = master_detail(area, 40).unwrap();
        assert_eq!(list, Rect::new(0, 0, 40, 20));
        assert_eq!(detail, Rect::new(42, 0, 58, 20));
        // 20 + 2 + 20 = 42 is the narrowest honest split.
        assert!(master_detail(Rect::new(0, 0, 41, 20), 20).is_none());
        assert!(master_detail(Rect::new(0, 0, 42, 20), 20).is_some());
        assert!(master_detail(area, 10).is_none());
        assert!(WidthMode::Wide.master_detail());
        assert!(!WidthMode::Standard.master_detail());
    }

    #[test]
    fn console_bands_are_ordered_and_cover_area() {
        let area = Rect::new(2, 3, 80, 24);
        let bands = console_bands(area).unwrap();
        assert_eq!(bands.context.y, 3);
        assert_eq!(bands.scope.y, 4);
        assert_eq!(bands.body.y, 5);
        assert_eq!(bands.status.y, 26);
        assert_eq!(bands.body.height, 21);
        assert!(console_bands(Rect::new(0, 0, 80, 3)).is_none());
    }

    #[test]
    fn hints_drop_whole_groups_never_mid_label() {
        let out = fit_hint_groups(&["↑↓ select", "enter diff", "s stage", "c commit"], 24);
        assert_eq!(out, "↑↓ select · enter diff");
        assert!(!out.ends_with('s'));
        let none = fit_hint_groups(&["enter detail"], 5);
        assert_eq!(none, "");
    }

    #[test]
    fn legacy_hint_text_splits_at_dot_boundaries() {
        let out = fit_hint_text("j/k move · enter detail · ? help", 18);
        assert_eq!(out, "j/k move…");
    }

    #[test]
    fn compact_intra_group_dots_stay_in_one_group() {
        // `stage·unstage` is one hint unit; only spaced ` · ` separates
        // groups, so the pair is never split when truncating.
        let out = fit_hint_text("s/u stage·unstage · S/U all · a actions", 20);
        assert_eq!(out, "s/u stage·unstage…");
    }

    #[test]
    fn key_hints_dedup_keys_and_shed_whole_groups() {
        let hints = vec![
            KeyHint::new("j/k", "move"),
            KeyHint::new("enter", "detail"),
            KeyHint::new("enter", "run/diff"),
            KeyHint::new("?", "help"),
            KeyHint::new("m", "actions"),
        ];
        let out = fit_key_hints(&hints, 24);
        assert_eq!(out, "j/k move · enter detail…");
        assert!(!out.contains("run/diff"));
    }

    #[test]
    fn footer_text_keeps_first_hint_when_status_is_long() {
        let hints = vec![KeyHint::new("?", "help"), KeyHint::new("m", "actions")];
        let out = footer_text(
            "a very long transient status that would otherwise eat the row",
            &hints,
            24,
        );
        assert!(out.contains("? help"), "{out}");
        assert!(UnicodeWidthStr::width(out.as_str()) <= 24);
    }

    #[test]
    fn row_places_single_action_without_unicode_drift() {
        let theme = theme();
        let mut row = ListRow::new("src/認証/セッション.ts");
        row.prefix.push(("M  ".to_string(), theme.warning));
        row.metadata = "src/auth".to_string();
        row.badges.push(Badge::plain("+12 −3", theme.muted, 20));
        row.action = Some(RowAction::secondary("diff", true));
        let composed = render_list_row(&row, 72, &theme);
        let (x, w) = composed.action_rect.unwrap();
        let text = line_text(&composed.line);
        assert!(x + w <= 72);
        assert!(w >= " diff ".len() as u16);
        assert!(line_width(&composed.line) <= 72);
        assert!(text.contains("diff"));
    }

    #[test]
    fn narrow_rows_drop_trailing_action_but_keep_keys_available() {
        let theme = theme();
        let mut row = ListRow::new("file.rs");
        row.action = Some(RowAction::secondary("diff", true));
        let composed = render_list_row(&row, 55, &theme);
        assert!(!composed.action_visible);
        assert_eq!(composed.action_rect, None);
        assert!(!line_text(&composed.line).contains(" diff "));
    }

    #[test]
    fn low_priority_badges_shed_before_primary_is_squeezed() {
        let theme = theme();
        let mut row = ListRow::new("a very long human readable title that must remain visible");
        row.badges
            .push(Badge::new("!", "blocked", theme.warning, 0));
        row.badges.push(Badge::plain("links:2", theme.muted, 30));
        let composed = render_list_row(&row, 24, &theme);
        let text = line_text(&composed.line);
        assert!(text.contains("blocked"));
        assert!(!text.contains("links:2"));
        assert_eq!(composed.dropped_badges, 1);
    }

    #[test]
    fn selected_row_is_full_width_surface() {
        let theme = theme();
        let mut row = ListRow::new("selected item");
        row.selected = true;
        let composed = render_list_row(&row, 40, &theme);
        assert_eq!(line_width(&composed.line), 40);
        assert!(composed
            .line
            .spans
            .iter()
            .any(|s| s.style.bg == theme.selected.bg));
    }

    #[test]
    fn group_header_aligns_bulk_action() {
        let theme = theme();
        let action = RowAction::secondary("stage all", true);
        let (line, rect) = group_header("unstaged", 4, theme.foreground, Some(&action), 60, &theme);
        assert_eq!(rect.unwrap().0, 60 - rect.unwrap().1);
        assert!(line_text(&line).contains("unstaged (4)"));
    }

    #[test]
    fn context_strip_drops_rightmost_action_first() {
        let theme = theme();
        let actions = vec![
            RowAction::secondary("capture", true),
            RowAction::secondary("refresh", true),
        ];
        let left = vec![Span::styled("context".to_string(), theme.foreground)];
        let (_, rects) = context_strip(left, &actions, 24, &theme);
        assert_eq!(rects.len(), 1);
    }

    #[test]
    fn row_meter_uses_exact_cells_and_honest_ratio() {
        let theme = theme();
        let mut row = ListRow::new("claude");
        row.meter = Some(MeterSpec {
            width: 10,
            ratio: 0.31,
            fill: theme.success,
            empty: theme.muted,
        });
        row.metadata = "31% · resets 1h".to_string();
        let composed = render_list_row(&row, 72, &theme);
        let text = line_text(&composed.line);
        assert!(text.contains("███░░░░░░░"));
        assert!(text.contains("31%"));
    }

    #[test]
    fn meter_floors_fill_and_preserves_width() {
        let theme = theme();
        let spans = meter_cells(10, 0.99, theme.success, theme.muted);
        let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text.chars().filter(|c| *c == '█').count(), 9);
        assert_eq!(UnicodeWidthStr::width(text.as_str()), 10);
    }

    #[test]
    fn monospace_mode_keeps_modifier_emphasis() {
        let theme = Theme::ascii();
        let action = RowAction::primary("commit", true);
        let (spans, _) = action.render(&theme);
        assert!(spans[0].style.add_modifier.contains(Modifier::REVERSED));
    }

    /// #549 R3-02: sparse lists bound their content region to 100
    /// cells at >=120 cols — including the selection fill — while
    /// narrower widths and unbounded rows keep full width.
    #[test]
    fn list_rows_bound_region_at_wide_widths() {
        let theme = theme();
        // A right-side cluster is what makes the region width visible;
        // without badges/action the row is only as wide as its text.
        let mut row = ListRow::new("a sparse item");
        row.badges.push(Badge::plain("3", theme.muted, 20));
        row.action = Some(RowAction::secondary("open", true));
        for w in [40u16, 91, 119] {
            let composed = render_list_row(&row, w, &theme);
            let width = UnicodeWidthStr::width(line_text(&composed.line).as_str());
            assert!(width <= w as usize, "width {w}: {width}");
        }
        let wide = render_list_row(&row, 160, &theme);
        let wide_w = UnicodeWidthStr::width(line_text(&wide.line).as_str());
        assert!(wide_w <= 100, "160-col row must bound to 100, got {wide_w}");
        let mut selected = ListRow {
            selected: true,
            ..ListRow::new("selected sparse item")
        };
        selected.badges.push(Badge::plain("3", theme.muted, 20));
        selected.action = Some(RowAction::secondary("open", true));
        let sel = render_list_row(&selected, 160, &theme);
        let sel_w = UnicodeWidthStr::width(line_text(&sel.line).as_str());
        assert!(sel_w <= 100, "selection fill must bound too, got {sel_w}");
        // Opt-out for genuine table/reading content.
        let mut table = ListRow {
            unbounded: true,
            ..ListRow::new("a wide table row")
        };
        table.badges.push(Badge::plain("3", theme.muted, 20));
        table.action = Some(RowAction::secondary("open", true));
        let tbl = render_list_row(&table, 160, &theme);
        let tbl_w = UnicodeWidthStr::width(line_text(&tbl.line).as_str());
        assert!(
            tbl_w > 100,
            "unbounded row should use full width, got {tbl_w}"
        );
    }
}
