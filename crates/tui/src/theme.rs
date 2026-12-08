//! Semantic color theme for `tui-visual-v2` surfaces (#533/#549/#578,
//! contract `docs/contracts/tui-visual-v2.md` §2.7).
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
    /// Status roles resolved for the `selected` surface. The base
    /// status colors fall below the 3:1 floor on the selection fill
    /// (#549 R3-02); `selected_row` promotes matching foregrounds to
    /// these variants so status stays distinguishable on selected
    /// rows. `current` shares `info`'s hue and promotes to
    /// `selected_info`.
    pub selected_success: Style,
    pub selected_warning: Style,
    pub selected_error: Style,
    pub selected_info: Style,
    pub border: Style,
    /// `true` when color is unavailable (`NO_COLOR`, `TERM=dumb`);
    /// components must then express emphasis via modifiers only.
    pub monochrome: bool,
}

/// WCAG relative luminance of an 8-bit sRGB channel triple.
pub(crate) fn luminance(rgb: (u8, u8, u8)) -> f64 {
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

/// WCAG contrast ratio between two sRGB triples.
pub(crate) fn contrast_ratio(a: (u8, u8, u8), b: (u8, u8, u8)) -> f64 {
    let la = luminance(a);
    let lb = luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// Resolve a theme `Color` to an sRGB triple for contrast math.
/// Returns `None` for colors that do not paint a determinate cell
/// (Reset, terminal default) — callers leave those spans alone.
pub(crate) fn color_rgb(color: Color) -> Option<(u8, u8, u8)> {
    fn cube(index: u8) -> (u8, u8, u8) {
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
    match color {
        Color::Indexed(i) => Some(cube(i)),
        Color::Rgb(r, g, b) => Some((r, g, b)),
        Color::White => Some((255, 255, 255)),
        Color::Black => Some((0, 0, 0)),
        _ => None,
    }
}

fn fg(color: Color) -> Style {
    Style::default().fg(color)
}

fn dark() -> Theme {
    Theme {
        foreground: fg(Color::White),
        muted: fg(Color::Indexed(249)),
        disabled: fg(Color::Indexed(246)).add_modifier(Modifier::DIM),
        selected: Style::default().bg(Color::Indexed(59)).fg(Color::White),
        selected_muted: fg(Color::Indexed(254)),
        raised: Style::default().bg(Color::Indexed(234)),
        raised_high: Style::default().bg(Color::Indexed(238)),
        primary: fg(Color::Indexed(45)).add_modifier(Modifier::BOLD),
        primary_bg: Color::Indexed(24),
        on_primary: Color::White,
        current: fg(Color::Indexed(39)),
        success: fg(Color::Indexed(34)),
        warning: fg(Color::Indexed(172)),
        error: fg(Color::Indexed(210)),
        info: fg(Color::Indexed(39)),
        // Diff roles: `diff_add`/`diff_del` color only the +/- gutter
        // marker; the code text stays near-neutral (`foreground`) on a
        // muted tinted row background (#549 R3-02 — saturated
        // green/red fills were unreadable noise).
        diff_add: fg(Color::Indexed(46)),
        diff_del: fg(Color::Indexed(174)),
        diff_add_bg: Style::default().bg(Color::Rgb(22, 46, 30)),
        diff_del_bg: Style::default().bg(Color::Rgb(48, 26, 30)),
        selected_success: fg(Color::Indexed(118)),
        selected_warning: fg(Color::Indexed(221)),
        selected_error: fg(Color::Indexed(217)),
        selected_info: fg(Color::Indexed(81)),
        border: fg(Color::Indexed(242)),
        monochrome: false,
    }
}

fn light() -> Theme {
    Theme {
        foreground: fg(Color::Black),
        muted: fg(Color::Indexed(240)),
        disabled: fg(Color::Indexed(242)).add_modifier(Modifier::DIM),
        selected: Style::default().bg(Color::Indexed(153)).fg(Color::Black),
        selected_muted: fg(Color::Indexed(239)),
        raised: Style::default().bg(Color::Indexed(255)),
        raised_high: Style::default().bg(Color::Indexed(254)),
        primary: fg(Color::Indexed(21)).add_modifier(Modifier::BOLD),
        primary_bg: Color::Indexed(153),
        on_primary: Color::Black,
        current: fg(Color::Indexed(25)),
        success: fg(Color::Indexed(28)),
        warning: fg(Color::Indexed(94)),
        error: fg(Color::Indexed(124)),
        info: fg(Color::Indexed(25)),
        // Same >=4.5:1 floor against the light diff row backgrounds.
        diff_add: fg(Color::Indexed(22)),
        diff_del: fg(Color::Indexed(52)),
        diff_add_bg: Style::default().bg(Color::Rgb(226, 244, 230)),
        diff_del_bg: Style::default().bg(Color::Rgb(248, 234, 236)),
        selected_success: fg(Color::Indexed(22)),
        selected_warning: fg(Color::Indexed(94)),
        selected_error: fg(Color::Indexed(52)),
        selected_info: fg(Color::Indexed(25)),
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
        selected_success: Style::default(),
        selected_warning: Style::default(),
        selected_error: Style::default(),
        selected_info: Style::default(),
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
    /// Contrast ratio between a theme `Color` and an RGB canvas.
    /// Panics on non-indexed/non-rgb colors — theme roles must resolve
    /// to concrete values for the floors to be testable.
    fn role_contrast(fg: Color, bg: (u8, u8, u8)) -> f64 {
        let rgb = color_rgb(fg)
            .unwrap_or_else(|| panic!("theme role must resolve to indexed/rgb, got {fg:?}"));
        contrast_ratio(rgb, bg)
    }

    fn bg_rgb(style: Style) -> (u8, u8, u8) {
        color_rgb(style.bg.expect("role must carry a background")).unwrap()
    }

    #[test]
    fn dark_theme_text_roles_meet_contrast_floors() {
        let t = Theme::dark();
        // Painted surfaces the text roles can appear on.
        let surfaces = [
            ("canvas", (30, 30, 46)),
            ("canvas-black", (0, 0, 0)),
            ("raised", bg_rgb(t.raised)),
            ("raised_high", bg_rgb(t.raised_high)),
            ("selected", bg_rgb(t.selected)),
        ];
        for (name, bg) in surfaces {
            let on_canvas = name.starts_with("canvas");
            // foreground: >=7 on canvas, >=4.5 on painted surfaces.
            let fg_floor = if on_canvas { 7.0 } else { 4.5 };
            assert!(
                role_contrast(t.foreground.fg.unwrap(), bg) >= fg_floor,
                "foreground on {name}"
            );
            // muted: >=4.5 everywhere it can appear. On `selected` the
            // promoted `selected_muted` role is used instead.
            let muted = if name == "selected" {
                t.selected_muted.fg.unwrap()
            } else {
                t.muted.fg.unwrap()
            };
            assert!(role_contrast(muted, bg) >= 4.5, "muted on {name}");
            // disabled: >=3 everywhere (selected promotes to
            // selected_muted via selected_row).
            let disabled = if name == "selected" {
                t.selected_muted.fg.unwrap()
            } else {
                t.disabled.fg.unwrap()
            };
            assert!(role_contrast(disabled, bg) >= 3.0, "disabled on {name}");
        }
        // primary accent: >=7 on canvas.
        for bg in [(30, 30, 46), (0, 0, 0)] {
            assert!(role_contrast(t.primary.fg.unwrap(), bg) >= 7.0);
        }
        // diff text on its own row background: >=4.5 (#597).
        let add_bg = bg_rgb(t.diff_add_bg);
        let del_bg = bg_rgb(t.diff_del_bg);
        assert!(
            role_contrast(t.diff_add.fg.unwrap(), add_bg) >= 4.5,
            "diff_add on diff_add_bg"
        );
        assert!(
            role_contrast(t.diff_del.fg.unwrap(), del_bg) >= 4.5,
            "diff_del on diff_del_bg"
        );
        // and on raised, where non-readable pagers paint diff lines.
        let raised_bg = bg_rgb(t.raised);
        assert!(role_contrast(t.diff_add.fg.unwrap(), raised_bg) >= 4.5);
        assert!(role_contrast(t.diff_del.fg.unwrap(), raised_bg) >= 4.5);
        // selected boundary vs canvas: >=1.5 or non-color cue.
        let sel_bg = bg_rgb(t.selected);
        assert!(
            contrast_ratio(sel_bg, (30, 30, 46)) >= 1.5 || contrast_ratio(sel_bg, (0, 0, 0)) >= 1.5
        );
    }

    #[test]
    fn light_theme_text_roles_meet_contrast_floors() {
        let t = Theme::light();
        let surfaces = [
            ("canvas", (255, 255, 255)),
            ("raised", bg_rgb(t.raised)),
            ("raised_high", bg_rgb(t.raised_high)),
            ("selected", bg_rgb(t.selected)),
        ];
        for (name, bg) in surfaces {
            let fg_floor = if name == "canvas" { 7.0 } else { 4.5 };
            assert!(
                role_contrast(t.foreground.fg.unwrap(), bg) >= fg_floor,
                "foreground on {name}"
            );
            let muted = if name == "selected" {
                t.selected_muted.fg.unwrap()
            } else {
                t.muted.fg.unwrap()
            };
            assert!(role_contrast(muted, bg) >= 4.5, "muted on {name}");
            let disabled = if name == "selected" {
                t.selected_muted.fg.unwrap()
            } else {
                t.disabled.fg.unwrap()
            };
            assert!(role_contrast(disabled, bg) >= 3.0, "disabled on {name}");
        }
        assert!(role_contrast(t.primary.fg.unwrap(), (255, 255, 255)) >= 7.0);
        let add_bg = bg_rgb(t.diff_add_bg);
        let del_bg = bg_rgb(t.diff_del_bg);
        assert!(
            role_contrast(t.diff_add.fg.unwrap(), add_bg) >= 4.5,
            "diff_add on diff_add_bg"
        );
        assert!(
            role_contrast(t.diff_del.fg.unwrap(), del_bg) >= 4.5,
            "diff_del on diff_del_bg"
        );
        let raised_bg = bg_rgb(t.raised);
        assert!(role_contrast(t.diff_add.fg.unwrap(), raised_bg) >= 4.5);
        assert!(role_contrast(t.diff_del.fg.unwrap(), raised_bg) >= 4.5);
        let sel_bg = bg_rgb(t.selected);
        assert!(contrast_ratio(sel_bg, (255, 255, 255)) >= 1.5);
    }

    #[test]
    fn selected_surfaces_keep_foreground_legible() {
        let dark = Theme::dark();
        let sel_bg = bg_rgb(dark.selected);
        // foreground on selected (theme.selected carries White fg).
        assert!(contrast_ratio((255, 255, 255), sel_bg) >= 4.5);
        assert!(contrast_ratio(color_rgb(dark.selected_muted.fg.unwrap()).unwrap(), sel_bg) >= 4.5);
        let light = Theme::light();
        let lsel_bg = bg_rgb(light.selected);
        assert!(contrast_ratio((0, 0, 0), lsel_bg) >= 4.5);
        assert!(
            contrast_ratio(
                color_rgb(light.selected_muted.fg.unwrap()).unwrap(),
                lsel_bg
            ) >= 4.5
        );
    }

    /// #549 R3-02: every status role must hold >=3:1 on the `selected`
    /// surface in its selected-context variant, and >=3:1 (disabled)
    /// / >=4.5 (normal text) on raised/dialog surfaces.
    #[test]
    fn status_roles_meet_floors_on_composed_surfaces() {
        for t in [Theme::dark(), Theme::light()] {
            let sel_bg = bg_rgb(t.selected);
            let raised_bg = bg_rgb(t.raised);
            let raised_high_bg = bg_rgb(t.raised_high);
            for (name, role) in [
                ("success", t.selected_success),
                ("warning", t.selected_warning),
                ("error", t.selected_error),
                ("info", t.selected_info),
            ] {
                let fg = role
                    .fg
                    .unwrap_or_else(|| panic!("selected_{name} must carry fg"));
                assert!(
                    role_contrast(fg, sel_bg) >= 3.0,
                    "selected_{name} on selected ({:?})",
                    t.selected.bg
                );
            }
            // Base status roles on raised surfaces (dialogs, overlays):
            // status floor is >=3:1.
            for (name, role) in [
                ("success", t.success),
                ("warning", t.warning),
                ("error", t.error),
                ("info", t.info),
            ] {
                let fg = role.fg.expect("status role fg");
                for (surface, bg) in [("raised", raised_bg), ("raised_high", raised_high_bg)] {
                    assert!(role_contrast(fg, bg) >= 3.0, "{name} on {surface}");
                }
            }
            // Normal/muted text on raised surfaces: >=4.5.
            for (surface, bg) in [("raised", raised_bg), ("raised_high", raised_high_bg)] {
                assert!(role_contrast(t.foreground.fg.unwrap(), bg) >= 4.5);
                assert!(role_contrast(t.muted.fg.unwrap(), bg) >= 4.5);
            }
        }
    }

    /// #549 R3-02: diff rows pair a muted tinted background with a
    /// near-neutral code foreground; the +/- gutter marker keeps a
    /// saturated role at >=3:1 on that background.
    #[test]
    fn diff_roles_pair_muted_fill_with_marker_contrast() {
        for t in [Theme::dark(), Theme::light()] {
            for (marker, bg_style) in [("diff_add", t.diff_add_bg), ("diff_del", t.diff_del_bg)] {
                let bg = bg_rgb(bg_style);
                let marker_role = if marker == "diff_add" {
                    t.diff_add
                } else {
                    t.diff_del
                };
                assert!(
                    role_contrast(marker_role.fg.unwrap(), bg) >= 3.0,
                    "{marker} gutter on its row bg"
                );
                // Code text is the neutral foreground: >=4.5.
                assert!(
                    role_contrast(t.foreground.fg.unwrap(), bg) >= 4.5,
                    "diff code text on {marker} bg"
                );
                // Muted fill must stay distinguishable from canvas —
                // a subtle tint, asserted channel-wise plus a small
                // luminance delta.
                let canvas = if t.monochrome {
                    continue;
                } else if bg.0 > 128 {
                    (255, 255, 255)
                } else {
                    (30, 30, 46)
                };
                let tinted = bg != canvas
                    && (bg.0 as i32 - canvas.0 as i32).abs()
                        + (bg.1 as i32 - canvas.1 as i32).abs()
                        + (bg.2 as i32 - canvas.2 as i32).abs()
                        >= 12;
                assert!(tinted, "{marker} bg should be a visible tint, got {bg:?}");
            }
        }
    }

    /// #549 R3-02: primary button cells keep >=4.5:1 on both themes.
    #[test]
    fn button_cells_meet_contrast_floors() {
        for t in [Theme::dark(), Theme::light()] {
            let on_bg = bg_rgb(Style::default().bg(t.primary_bg));
            assert!(
                role_contrast(t.on_primary, on_bg) >= 4.5,
                "on_primary on primary_bg"
            );
            let canvas = if t.selected.bg == Some(Color::Indexed(59)) {
                (30, 30, 46)
            } else {
                (255, 255, 255)
            };
            assert!(role_contrast(t.primary.fg.unwrap(), canvas) >= 4.5);
        }
    }
}
