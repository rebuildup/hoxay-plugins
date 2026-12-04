//! Semantic color theme for `tui-visual-v1` surfaces (#533, contract
//! `docs/contracts/tui-visual-v1.md` §"Visual system").
//!
//! One [`Theme`] value carries every role a surface needs; plugins never
//! hardcode `Color::` for visual meaning. Roles, not palette entries:
//!
//! - `foreground` / `muted` / `disabled` — text hierarchy. `disabled`
//!   is always paired with a discoverable reason by the caller.
//! - `selected` — full-row selection background + legible foreground.
//!   Selection is a surface, not a glyph (the `▸`-only cursor is
//!   rejected by the contract).
//! - `raised` / `raised_high` — overlay surfaces (menus, palettes,
//!   dialogs) and their footer bands.
//! - `primary` / `primary_bg` — the primary action accent and the fill
//!   used for the active/primary button.
//! - `current` — marker for the current (non-selected) value; distinct
//!   from `selected`.
//! - `success` / `warning` / `error` / `info` — status roles. Color is
//!   never the sole carrier; every role has a glyph/label companion.
//! - `diff_add` / `diff_del` (+ `_bg`) — diff line roles.
//! - `border` — boundaries that are semantically required.
//!
//! Capability fallback ([`Theme::for_terminal`]): `NO_COLOR` or
//! `TERM=dumb` yields the attributes-only [`Theme::ascii`]; a light
//! terminal (`COLORFGBG` background ≥ 7) yields [`Theme::light`];
//! everything else defaults to [`Theme::dark`]. `monochrome` tells
//! components to carry emphasis with modifiers instead of color.

use ratatui::style::{Color, Modifier, Style};

/// Semantic roles resolved to concrete styles. Fields are `Style` so a
/// role can carry foreground, background, and modifiers together.
#[derive(Debug, Clone)]
pub struct Theme {
    pub foreground: Style,
    pub muted: Style,
    pub disabled: Style,
    pub selected: Style,
    /// Legible secondary text on the `selected` fill. `muted` alone is
    /// too dim against the selection background; components promoting
    /// rows through [`crate::elements::selected_row`] get this role.
    pub selected_muted: Style,
    pub raised: Style,
    pub raised_high: Style,
    pub primary: Style,
    pub primary_bg: Color,
    /// Foreground used on `primary_bg` fills (active button, confirm).
    pub on_primary: Color,
    pub current: Style,
    pub success: Style,
    pub warning: Style,
    pub error: Style,
    pub info: Style,
    pub diff_add: Style,
    pub diff_del: Style,
    pub diff_add_bg: Style,
    pub diff_del_bg: Style,
    pub border: Style,
    /// `true` when color is unavailable (`NO_COLOR`, `TERM=dumb`);
    /// components must then express emphasis via modifiers only.
    pub monochrome: bool,
}

fn fg(color: Color) -> Style {
    Style::default().fg(color)
}

fn dark() -> Theme {
    Theme {
        foreground: fg(Color::White),
        muted: fg(Color::DarkGray),
        disabled: fg(Color::DarkGray).add_modifier(Modifier::DIM),
        selected: Style::default().bg(Color::Indexed(59)).fg(Color::White),
        selected_muted: fg(Color::Gray),
        raised: Style::default().bg(Color::Indexed(234)),
        raised_high: Style::default().bg(Color::Indexed(238)),
        primary: fg(Color::Cyan).add_modifier(Modifier::BOLD),
        primary_bg: Color::Indexed(24),
        on_primary: Color::White,
        current: fg(Color::Blue),
        success: fg(Color::Green),
        warning: fg(Color::Yellow),
        error: fg(Color::Red),
        info: fg(Color::Blue),
        diff_add: fg(Color::Green),
        diff_del: fg(Color::Red),
        diff_add_bg: Style::default().bg(Color::Indexed(22)),
        diff_del_bg: Style::default().bg(Color::Indexed(52)),
        border: fg(Color::DarkGray),
        monochrome: false,
    }
}

fn light() -> Theme {
    Theme {
        foreground: fg(Color::Black),
        muted: fg(Color::DarkGray),
        disabled: fg(Color::Gray).add_modifier(Modifier::DIM),
        selected: Style::default().bg(Color::Indexed(153)).fg(Color::Black),
        selected_muted: fg(Color::DarkGray),
        raised: Style::default().bg(Color::Indexed(255)),
        raised_high: Style::default().bg(Color::Indexed(254)),
        primary: fg(Color::Blue).add_modifier(Modifier::BOLD),
        primary_bg: Color::Indexed(153),
        on_primary: Color::Black,
        current: fg(Color::Blue),
        success: fg(Color::Green),
        warning: fg(Color::Yellow),
        error: fg(Color::Red),
        info: fg(Color::Blue),
        diff_add: fg(Color::Green),
        diff_del: fg(Color::Red),
        diff_add_bg: Style::default().bg(Color::Indexed(194)),
        diff_del_bg: Style::default().bg(Color::Indexed(209)),
        border: fg(Color::Gray),
        monochrome: false,
    }
}

/// Attributes-only theme for `NO_COLOR` / `dumb` terminals. Roles map
/// to modifiers: selection → reverse, primary → bold+reverse, status →
/// bold, disabled → dim. Callers still render glyphs/labels, so meaning
/// survives without color.
fn ascii() -> Theme {
    let base = |m: Modifier| Style::default().add_modifier(m);
    Theme {
        foreground: Style::default(),
        muted: base(Modifier::DIM),
        disabled: base(Modifier::DIM),
        selected: base(Modifier::REVERSED),
        selected_muted: Style::default(),
        raised: Style::default(),
        raised_high: base(Modifier::REVERSED),
        primary: base(Modifier::BOLD | Modifier::REVERSED),
        primary_bg: Color::Reset,
        on_primary: Color::Reset,
        current: base(Modifier::BOLD),
        success: base(Modifier::BOLD),
        warning: base(Modifier::BOLD),
        error: base(Modifier::BOLD),
        info: base(Modifier::BOLD),
        diff_add: Style::default(),
        diff_del: Style::default(),
        diff_add_bg: Style::default(),
        diff_del_bg: Style::default(),
        border: base(Modifier::DIM),
        monochrome: true,
    }
}

impl Theme {
    pub fn dark() -> Self {
        dark()
    }

    pub fn light() -> Self {
        light()
    }

    pub fn ascii() -> Self {
        ascii()
    }

    /// Resolve the theme for the current process environment.
    pub fn for_terminal() -> Self {
        Self::from_env(|k| std::env::var(k).ok())
    }

    /// Environment-driven resolution, testable without touching the
    /// process env. `get` returns the variable's value (`Some("")` counts
    /// as set for `NO_COLOR`).
    pub fn from_env(get: impl Fn(&str) -> Option<String>) -> Self {
        if get("NO_COLOR").is_some() || get("TERM").as_deref() == Some("dumb") {
            return ascii();
        }
        // COLORFGBG is "fg;bg" with bg 0-6 dark, 7-15 light (xterm
        // convention). Absent or unparseable → dark.
        let light_terminal = get("COLORFGBG")
            .and_then(|v| v.rsplit(';').next()?.parse::<u8>().ok())
            .map(|bg| bg >= 7)
            .unwrap_or(false);
        if light_terminal {
            light()
        } else {
            dark()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| {
            pairs
                .iter()
                .find(|(name, _)| *name == k)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn no_color_forces_monochrome() {
        let t = Theme::from_env(env(&[("NO_COLOR", "1"), ("TERM", "xterm-256color")]));
        assert!(t.monochrome);
        assert!(t.selected.add_modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn empty_no_color_still_disables() {
        let t = Theme::from_env(env(&[("NO_COLOR", "")]));
        assert!(t.monochrome);
    }

    #[test]
    fn dumb_term_forces_monochrome() {
        let t = Theme::from_env(env(&[("TERM", "dumb")]));
        assert!(t.monochrome);
    }

    #[test]
    fn colorfgbg_selects_light() {
        let t = Theme::from_env(env(&[("COLORFGBG", "0;15")]));
        assert!(!t.monochrome);
        assert_eq!(t.selected.bg, Some(Color::Indexed(153)));
    }

    #[test]
    fn defaults_to_dark() {
        let t = Theme::from_env(env(&[]));
        assert!(!t.monochrome);
        assert_eq!(t.selected.bg, Some(Color::Indexed(59)));
    }
}
