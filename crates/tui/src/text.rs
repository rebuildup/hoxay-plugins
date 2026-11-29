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
            // Hard-split words longer than the width.
            while UnicodeWidthStr::width(rest) > width.saturating_sub(w) && w > 0 {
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
