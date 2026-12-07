//! Column-aware plain-text shaping shared by native `tui-v1` surfaces.
//!
//! Line-for-line ports of the helpers each plugin TUI grew
//! independently (`clip`/`ellipsize`/`pad_end`/`pad_start`/`wrap_text`),
//! extracted under #334 so every surface clips, pads, and wraps by
//! display width identically. All functions sanitize untrusted input
//! where the contract requires it (`ellipsize`).

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::safety::sanitize_display;

/// Truncate `s` to `width` display columns (no ellipsis).
pub fn clip(s: &str, width: usize) -> String {
    if UnicodeWidthStr::width(s) <= width {
        return s.to_string();
    }
    let mut out = String::new();
    let mut w = 0usize;
    for ch in s.chars() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if w + cw > width {
            break;
        }
        w += cw;
        out.push(ch);
    }
    out
}

/// Sanitize then truncate to `width` columns with a trailing `…`.
pub fn ellipsize(s: &str, width: usize) -> String {
    let clean = sanitize_display(s);
    if UnicodeWidthStr::width(clean.as_str()) <= width {
        return clean;
    }
    if width <= 1 {
        return "…".to_string();
    }
    let mut out = String::new();
    let mut w = 0usize;
    for ch in clean.chars() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if w + cw > width.saturating_sub(1) {
            break;
        }
        w += cw;
        out.push(ch);
    }
    out.push('…');
    out
}

/// Pad `s` with trailing spaces to `width` display columns.
pub fn pad_end(s: &str, width: usize) -> String {
    let w = UnicodeWidthStr::width(s);
    if w >= width {
        return s.to_string();
    }
    format!("{s}{}", " ".repeat(width - w))
}

/// Pad `s` with leading spaces to `width` display columns.
pub fn pad_start(s: &str, width: usize) -> String {
    let w = UnicodeWidthStr::width(s);
    if w >= width {
        return s.to_string();
    }
    format!("{}{s}", " ".repeat(width - w))
}

/// Word-wrap `text` to `width` display columns, preserving explicit
/// newlines; words longer than the width are hard-split.
pub fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    for raw in text.split('\n') {
        let mut line = String::new();
        let mut w = 0usize;
        for word in raw.split(' ') {
            let ww = UnicodeWidthStr::width(word);
            if w > 0 && w + 1 + ww > width {
                out.push(std::mem::take(&mut line));
                w = 0;
            }
            if w > 0 {
                line.push(' ');
                w += 1;
            }
            let mut rest = word;
            // Hard-split words longer than the width. Runs at line
            // start too (w == 0): an unbroken word wider than the
            // terminal must still be split, not pushed whole.
            while UnicodeWidthStr::width(rest) > width.saturating_sub(w) {
                let mut cut = 0usize;
                let mut cw = 0usize;
                for ch in rest.chars() {
                    let c = UnicodeWidthChar::width(ch).unwrap_or(0);
                    if cw + c > width - w {
                        break;
                    }
                    cw += c;
                    cut += ch.len_utf8();
                }
                if cut == 0 {
                    break;
                }
                line.push_str(&rest[..cut]);
                out.push(std::mem::take(&mut line));
                rest = &rest[cut..];
                w = 0;
            }
            line.push_str(rest);
            w += UnicodeWidthStr::width(rest);
        }
        out.push(line);
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_width::UnicodeWidthStr;

    const WIDTHS: [usize; 5] = [40, 56, 60, 92, 120];

    #[test]
    fn cjk_and_long_names_clip_on_cell_boundaries() {
        let cases = [
            "日本語のとても長いプロジェクト名でタイトルが餓死しないか確認する",
            "界面标题测试用的超长字符串应当被截断而不是撑破行宽",
            "a-very-long-kebab-case-project-name-that-never-ends.example.com",
            "mixed 日本語 and ascii 🚀 emoji title with combining marks",
        ];
        for width in WIDTHS {
            for case in cases {
                let clipped = clip(case, width);
                assert!(
                    UnicodeWidthStr::width(clipped.as_str()) <= width,
                    "clip({case:?}, {width}) overflowed: {clipped:?}"
                );
                // A wide char must never be split: output stays valid
                // UTF-8 and ends on a char boundary by construction.
                let ell = ellipsize(case, width);
                assert!(
                    UnicodeWidthStr::width(ell.as_str()) <= width,
                    "ellipsize({case:?}, {width}) overflowed: {ell:?}"
                );
                if UnicodeWidthStr::width(case) > width {
                    assert!(ell.ends_with('…'), "no ellipsis at width {width}");
                }
                for line in wrap_text(case, width) {
                    assert!(
                        UnicodeWidthStr::width(line.as_str()) <= width,
                        "wrap_text({case:?}, {width}) line overflowed: {line:?}"
                    );
                }
                assert_eq!(
                    UnicodeWidthStr::width(pad_end(case, width).as_str()),
                    width.max(UnicodeWidthStr::width(case))
                );
            }
        }
    }

    #[test]
    fn cjk_clip_never_returns_dangling_wide_char() {
        // A 2-cell char at the boundary must be dropped whole, not
        // halved — the result width can be width-1 but never width+1.
        let s = "ab界cd";
        let out = clip(s, 3);
        assert_eq!(out, "ab");
        assert_eq!(UnicodeWidthStr::width(out.as_str()), 2);
        let out = clip(s, 4);
        assert_eq!(out, "ab界");
        assert_eq!(UnicodeWidthStr::width(out.as_str()), 4);
    }
}
