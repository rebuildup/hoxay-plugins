//! Styled-cell assertion helpers for `tui-visual-v2` fixture tests
//! (#578, contract §4).
//!
//! The acceptance contract requires deterministic assertions against
//! the rendered **cell grid** — text, coordinates, foreground/
//! background, attributes — not text-only snapshots. Plugins render
//! their frame into `ratatui::backend::TestBackend` inside `#[cfg(test)]`
//! and assert through these helpers.
//!
//! Example:
//! ```ignore
//! let backend = TestBackend::new(80, 24);
//! let mut terminal = Terminal::new(backend).unwrap();
//! terminal.draw(|f| render(&mut app, f)).unwrap();
//! let buffer = terminal.backend().buffer();
//! assert_eq!(testkit::row_text(buffer, 0, 80), " inbox — …");
//! ```

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};

/// Text of one terminal row, `width` cells starting at `x`.
/// Wide chars occupy their first cell; continuation cells read as a
/// single space-free placeholder is NOT inserted — the string is the
/// concatenation of cell symbols.
pub fn row_text(buffer: &Buffer, y: u16, x: u16, width: u16) -> String {
    let mut out = String::new();
    for col in x..x.saturating_add(width).min(buffer.area.width) {
        if let Some(cell) = buffer.cell((col, y)) {
            out.push_str(cell.symbol());
        }
    }
    out
}

/// Text of a rectangle, one string per row.
pub fn area_text(buffer: &Buffer, area: Rect) -> Vec<String> {
    (area.y..area.y.saturating_add(area.height))
        .map(|y| row_text(buffer, y, area.x, area.width))
        .collect()
}

/// Style of the cell at `(x, y)`, or `None` when out of bounds.
pub fn cell_style(buffer: &Buffer, x: u16, y: u16) -> Option<Style> {
    buffer.cell((x, y)).map(|c| c.style())
}

/// Foreground color of the cell at `(x, y)`.
pub fn cell_fg(buffer: &Buffer, x: u16, y: u16) -> Option<Color> {
    cell_style(buffer, x, y).and_then(|s| s.fg)
}

/// Background color of the cell at `(x, y)`.
pub fn cell_bg(buffer: &Buffer, x: u16, y: u16) -> Option<Color> {
    cell_style(buffer, x, y).and_then(|s| s.bg)
}

/// Whether the cell at `(x, y)` carries `modifier`.
pub fn cell_has_modifier(buffer: &Buffer, x: u16, y: u16, modifier: Modifier) -> bool {
    cell_style(buffer, x, y)
        .map(|s| s.add_modifier.contains(modifier))
        .unwrap_or(false)
}

/// First `(x, y)` whose cell text starts with `needle`, scanning
/// row-major. Useful for "the badge appears right of the title"
/// assertions without hardcoding fragile columns.
pub fn find_text(buffer: &Buffer, needle: &str) -> Option<(u16, u16)> {
    for y in 0..buffer.area.height {
        let line = row_text(buffer, y, 0, buffer.area.width);
        if let Some(col) = line.find(needle) {
            // `str::find` returns a byte offset; cells are ASCII-safe
            // for the needles used in fixtures, and wide chars only
            // shift positions right — convert via char count.
            let x = line[..col].chars().count() as u16;
            return Some((x, y));
        }
    }
    None
}

/// Assert-style convenience: the exact text at `area` equals `expected`
/// (trailing padding trimmed per line).
pub fn assert_area_text(buffer: &Buffer, area: Rect, expected: &[&str]) {
    let rows = area_text(buffer, area);
    assert_eq!(rows.len(), expected.len(), "row count mismatch in {area:?}");
    for (i, (got, want)) in rows.iter().zip(expected.iter()).enumerate() {
        assert_eq!(
            got.trim_end(),
            want.trim_end(),
            "text mismatch at row {} of {area:?}",
            area.y + i as u16
        );
    }
}
