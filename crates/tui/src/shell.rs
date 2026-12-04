//! Minimal panel-shell layout helpers for `tui-surfaces/v1` surfaces
//! (ADR-0038, program #392). These are the pieces the inbox proof (#394)
//! actually needs: vertical bands, primary/context splitting with a
//! narrow-width sheet fallback, and centered overlay placement.
//!
//! Deliberately small — no widget toolkit, no retained state. Plugins
//! keep owning their ratatui widget trees; this module only computes
//! rectangles so every surface degrades the same way.

use ratatui::layout::{Constraint, Direction, Layout, Rect};

/// Vertical bands of a surface: header / body / status. Heights are in
/// terminal rows; the body always gets `Min(1)` so bands never collapse
/// a scrollable region to zero on short terminals.
pub fn bands(area: Rect, header_rows: u16, status_rows: u16) -> [Rect; 3] {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(header_rows),
            Constraint::Min(1),
            Constraint::Length(status_rows),
        ])
        .split(area);
    [chunks[0], chunks[1], chunks[2]]
}

/// Horizontal body layout for a `primary` panel plus an optional
/// docked `context` panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelLayout {
    /// Wide terminal: context panel docked beside primary.
    Docked { primary: Rect, context: Rect },
    /// Narrow terminal: context collapses to an on-demand sheet
    /// (`sheet_rect`) over the primary panel.
    Narrow { primary: Rect },
}

/// Split `body` into primary + context. `breakpoint_cols` is the plugin's
/// declared collapse threshold (contract §6): below it, or when the
/// context panel could not keep `MIN_PRIMARY_COLS` for the primary
/// panel, the layout is `Narrow`.
///
/// `context_cols` is the desired docked/sheet width in columns.
pub fn context_layout(body: Rect, breakpoint_cols: u16, context_cols: u16) -> PanelLayout {
    const MIN_PRIMARY_COLS: u16 = 24;
    let wide =
        body.width >= breakpoint_cols && body.width > context_cols.saturating_add(MIN_PRIMARY_COLS);
    if !wide {
        return PanelLayout::Narrow { primary: body };
    }
    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Min(MIN_PRIMARY_COLS),
            Constraint::Length(context_cols),
        ])
        .split(body);
    PanelLayout::Docked {
        primary: chunks[0],
        context: chunks[1],
    }
}

/// Rect for the narrow-width context **sheet**: docked to the right edge
/// of `body`, `width` columns wide, inset by 1 column on each side so it
/// reads as an overlay rather than a splice. Returns `None` when the
/// body is too narrow to show anything useful.
pub fn sheet_rect(body: Rect, width: u16) -> Option<Rect> {
    const MIN_SHEET_COLS: u16 = 20;
    let w = width.min(body.width.saturating_sub(2));
    if w < MIN_SHEET_COLS || body.height < 3 {
        return None;
    }
    Some(Rect {
        x: body.x + body.width - w - 1,
        y: body.y + 1,
        width: w,
        height: body.height.saturating_sub(2),
    })
}

/// Bounded dialog width tiers (`tui-visual-v1` §4.3), in columns.
/// Values follow the OpenCode reference structure (60/88/116) and are
/// clamped to the body by [`overlay_rect`], so narrow splits degrade
/// gracefully.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogWidth {
    Medium,
    Large,
    XLarge,
}

impl DialogWidth {
    pub fn cols(self) -> u16 {
        match self {
            DialogWidth::Medium => 60,
            DialogWidth::Large => 88,
            DialogWidth::XLarge => 116,
        }
    }
}

/// Centered rect for modal overlays (confirm/prompt/help/command/menu).
/// `width` is a desired column count — pass [`DialogWidth::cols`] for
/// the standard tiers — and is clamped so a 1-cell side margin always
/// remains. Height may use the full body so content-sized overlays are
/// never clipped.
pub fn overlay_rect(body: Rect, width: u16, height: u16) -> Rect {
    let w = width.min(body.width.saturating_sub(2)).max(1);
    let h = height.min(body.height).max(1);
    let x = body.x + (body.width.saturating_sub(w)) / 2;
    let y = body.y + (body.height.saturating_sub(h)) / 2;
    Rect {
        x,
        y,
        width: w,
        height: h,
    }
}

/// [`overlay_rect`] with a standard [`DialogWidth`] tier.
pub fn dialog_rect(body: Rect, width: DialogWidth, height: u16) -> Rect {
    overlay_rect(body, width.cols(), height)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bands_split_vertically() {
        let area = Rect::new(0, 0, 80, 24);
        let [h, b, s] = bands(area, 1, 1);
        assert_eq!(h.height, 1);
        assert_eq!(s.height, 1);
        assert_eq!(b.height, 22);
        assert_eq!(b.y, 1);
    }

    #[test]
    fn context_layout_docks_when_wide() {
        let body = Rect::new(0, 1, 120, 20);
        match context_layout(body, 92, 36) {
            PanelLayout::Docked { primary, context } => {
                assert_eq!(primary.width + context.width, 120);
                assert_eq!(context.width, 36);
            }
            PanelLayout::Narrow { .. } => panic!("expected docked"),
        }
    }

    #[test]
    fn context_layout_narrows_below_breakpoint() {
        let body = Rect::new(0, 1, 80, 20);
        assert!(matches!(
            context_layout(body, 92, 36),
            PanelLayout::Narrow { .. }
        ));
    }

    #[test]
    fn sheet_rect_docks_right_with_inset() {
        let body = Rect::new(0, 1, 80, 20);
        let r = sheet_rect(body, 36).unwrap();
        assert_eq!(r.width, 36);
        assert_eq!(r.x + r.width, body.x + body.width - 1);
        assert_eq!(r.y, body.y + 1);
        assert_eq!(r.height, body.height - 2);
    }

    #[test]
    fn sheet_rect_none_when_too_small() {
        assert!(sheet_rect(Rect::new(0, 0, 21, 10), 36).is_none());
        assert!(sheet_rect(Rect::new(0, 0, 80, 2), 36).is_none());
    }

    #[test]
    fn overlay_rect_centers_and_clamps() {
        let body = Rect::new(0, 0, 100, 30);
        let r = overlay_rect(body, 50, 10);
        assert_eq!(r.width, 50);
        assert_eq!(r.height, 10);
        assert_eq!(r.x, 25);
        assert_eq!(r.y, 10);
        // oversized request clamps to body (width keeps side margin)
        let r2 = overlay_rect(body, 200, 100);
        assert_eq!(r2.width, 98);
        assert_eq!(r2.height, 30);
    }
}
