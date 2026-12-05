//! Semantic color theme for `tui-visual-v2` surfaces (#533/#549,
//! contract `docs/contracts/tui-visual-v2.md` §2.6).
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
        muted: fg(Color::Indexed(245)),
        disabled: fg(Color::Indexed(242)).add_modifier(Modifier::DIM),
        selected: Style::default().bg(Color::Indexed(59)).fg(Color::White),
        selected_muted: fg(Color::Indexed(250)),
        raised: Style::default().bg(Color::Indexed(234)),
        raised_high: Style::default().bg(Color::Indexed(238)),
        primary: fg(Color::Indexed(38)).add_modifier(Modifier::BOLD),
        primary_bg: Color::Indexed(24),
        on_primary: Color::White,
        current: fg(Color::Indexed(32)),
        success: fg(Color::Indexed(34)),
        warning: fg(Color::Indexed(172)),
        error: fg(Color::Indexed(167)),
        info: fg(Color::Indexed(32)),
        diff_add: fg(Color::Indexed(34)),
        diff_del: fg(Color::Indexed(167)),
        diff_add_bg: Style::default().bg(Color::Indexed(22)),
        diff_del_bg: Style::default().bg(Color::Indexed(52)),
        border: fg(Color::Indexed(242)),
        monochrome: false,
    }
}

fn light() -> Theme {
    Theme {
        foreground: fg(Color::Black),
        muted: fg(Color::Indexed(240)),
        disabled: fg(Color::Indexed(244)).add_modifier(Modifier::DIM),
        selected: Style::default().bg(Color::Indexed(153)).fg(Color::Black),
        selected_muted: fg(Color::Indexed(240)),
        raised: Style::default().bg(Color::Indexed(255)),
        raised_high: Style::default().bg(Color::Indexed(254)),
        primary: fg(Color::Indexed(25)).add_modifier(Modifier::BOLD),
        primary_bg: Color::Indexed(153),
        on_primary: Color::Black,
        current: fg(Color::Indexed(25)),
        success: fg(Color::Indexed(28)),
        warning: fg(Color::Indexed(94)),
        error: fg(Color::Indexed(124)),
        info: fg(Color::Indexed(25)),
        diff_add: fg(Color::Indexed(28)),
        diff_del: fg(Color::Indexed(124)),
        diff_add_bg: Style::default().bg(Color::Indexed(194)),
        diff_del_bg: Style::default().bg(Color::Indexed(209)),
        border: fg(Color::Indexed(244)),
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
    fn indexed_rgb(index: u8) -> (u8, u8, u8) {
        if index >= 232 {
            let level = 8 + 10 * (index - 232);
            return (level, level, level);
        }
        let levels = [0, 95, 135, 175, 215, 255];
        let n = index - 16;
        (
            levels[(n / 36) as usize],
            levels[((n / 6) % 6) as usize],
            levels[(n % 6) as usize],
        )
    }

    fn luminance(rgb: (u8, u8, u8)) -> f64 {
        fn channel(v: u8) -> f64 {
            let c = v as f64 / 255.0;
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        }
        0.2126 * channel(rgb.0) + 0.7152 * channel(rgb.1) + 0.0722 * channel(rgb.2)
    }

    fn contrast(a: (u8, u8, u8), b: (u8, u8, u8)) -> f64 {
        let la = luminance(a);
        let lb = luminance(b);
        let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
        (hi + 0.05) / (lo + 0.05)
    }

    fn indexed(color: Color) -> u8 {
        match color {
            Color::Indexed(i) => i,
            other => panic!("expected indexed color, got {other:?}"),
        }
    }

    #[test]
    fn dark_theme_text_roles_meet_contrast_floors() {
        let t = Theme::dark();
        // The clean dark reference canvas used for capture is #1e1e2e;
        // black is the harder conservative case for most dark palettes.
        for canvas in [(30, 30, 46), (0, 0, 0)] {
            assert!(contrast(indexed_rgb(indexed(t.muted.fg.unwrap())), canvas) >= 4.5);
            assert!(contrast(indexed_rgb(indexed(t.disabled.fg.unwrap())), canvas) >= 3.0);
            for role in [t.success, t.warning, t.error, t.info] {
                assert!(contrast(indexed_rgb(indexed(role.fg.unwrap())), canvas) >= 3.0);
            }
        }
    }

    #[test]
    fn light_theme_text_roles_meet_contrast_floors() {
        let t = Theme::light();
        let canvas = (255, 255, 255);
        assert!(contrast(indexed_rgb(indexed(t.muted.fg.unwrap())), canvas) >= 4.5);
        assert!(contrast(indexed_rgb(indexed(t.disabled.fg.unwrap())), canvas) >= 3.0);
        for role in [t.success, t.warning, t.error, t.info] {
            assert!(contrast(indexed_rgb(indexed(role.fg.unwrap())), canvas) >= 3.0);
        }
    }

    #[test]
    fn selected_surfaces_keep_foreground_legible() {
        let dark = Theme::dark();
        assert!(
            contrast(
                (255, 255, 255),
                indexed_rgb(indexed(dark.selected.bg.unwrap()))
            ) >= 4.5
        );
        let light = Theme::light();
        assert!(contrast((0, 0, 0), indexed_rgb(indexed(light.selected.bg.unwrap()))) >= 4.5);
    }
}
