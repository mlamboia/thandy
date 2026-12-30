use iced::{Color, theme::Palette};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    Dark,
    Light,
}

impl ThemeMode {
    #[allow(dead_code)]
    pub const ALL: [Self; 2] = [Self::Dark, Self::Light];

    pub const fn code(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }

    pub fn parse(value: &str) -> Self {
        if value.eq_ignore_ascii_case(Self::Light.code()) {
            Self::Light
        } else {
            Self::Dark
        }
    }

    #[allow(dead_code)]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Dark => "Dark",
            Self::Light => "Light",
        }
    }

    #[allow(dead_code)]
    pub const fn toggled(self) -> Self {
        match self {
            Self::Dark => Self::Light,
            Self::Light => Self::Dark,
        }
    }
}

pub struct Tokens {
    pub canvas: Color,
    pub surface: Color,
    pub panel: Color,
    pub panel_raised: Color,
    pub input: Color,
    pub border: Color,
    pub text: Color,
    pub muted: Color,
    pub accent: Color,
    pub accent_dark: Color,
    pub accent_surface: Color,
    pub accent_surface_hover: Color,
    pub accent_border: Color,
    pub accent_border_hover: Color,
    pub accent_text: Color,
    pub success: Color,
    pub danger: Color,
    pub warning: Color,
    pub selection: Color,
    pub shadow: Color,
    pub modal_card: Color,
    pub modal_scrim: Color,
    pub subtle_rule: Color,
    pub selected_hover: Color,
    pub accent_button_hover_text: Color,
    pub accent_button_pressed: Color,
    pub primary_button: Color,
    pub primary_button_hover: Color,
    pub primary_button_pressed: Color,
    pub primary_text: Color,
    pub danger_button_bg: Color,
    pub danger_button_hover_bg: Color,
    pub status_success_bg: Color,
    pub status_danger_bg: Color,
    pub status_warning_bg: Color,
}

pub const DARK: Tokens = Tokens {
    canvas: Color::from_rgba8(12, 16, 22, 0.86),
    surface: Color::from_rgba8(19, 25, 33, 0.90),
    panel: Color::from_rgba8(23, 31, 41, 0.90),
    panel_raised: Color::from_rgba8(30, 40, 52, 0.94),
    input: Color::from_rgba8(14, 20, 27, 0.91),
    border: Color::from_rgba8(75, 90, 112, 0.34),
    text: Color::from_rgb8(232, 239, 246),
    muted: Color::from_rgb8(143, 158, 174),
    accent: Color::from_rgb8(162, 140, 255),
    accent_dark: Color::from_rgba8(44, 34, 72, 0.92),
    accent_surface: Color::from_rgb8(46, 38, 72),
    accent_surface_hover: Color::from_rgb8(56, 46, 88),
    accent_border: Color::from_rgba8(162, 140, 255, 0.30),
    accent_border_hover: Color::from_rgba8(162, 140, 255, 0.55),
    accent_text: Color::from_rgb8(219, 210, 255),
    success: Color::from_rgb8(83, 221, 184),
    danger: Color::from_rgb8(255, 112, 120),
    warning: Color::from_rgb8(246, 188, 96),
    selection: Color::from_rgb8(91, 33, 182),
    shadow: Color::from_rgba8(3, 5, 10, 0.45),
    modal_card: Color::from_rgb8(27, 31, 42),
    modal_scrim: Color::from_rgba8(3, 5, 10, 0.72),
    subtle_rule: Color::from_rgba8(75, 90, 112, 0.35),
    selected_hover: Color::from_rgba8(58, 46, 92, 0.95),
    accent_button_hover_text: Color::from_rgb8(238, 233, 255),
    accent_button_pressed: Color::from_rgb8(62, 51, 96),
    primary_button: Color::from_rgb8(60, 50, 100),
    primary_button_hover: Color::from_rgb8(78, 65, 122),
    primary_button_pressed: Color::from_rgb8(64, 53, 104),
    primary_text: Color::from_rgb8(240, 236, 255),
    danger_button_bg: Color::from_rgb8(56, 31, 38),
    danger_button_hover_bg: Color::from_rgb8(95, 39, 47),
    status_success_bg: Color::from_rgb8(17, 49, 44),
    status_danger_bg: Color::from_rgb8(56, 31, 38),
    status_warning_bg: Color::from_rgb8(61, 48, 30),
};

pub const LIGHT: Tokens = Tokens {
    canvas: Color::from_rgb8(235, 235, 244),
    surface: Color::from_rgb8(247, 247, 252),
    panel: Color::from_rgb8(241, 241, 248),
    panel_raised: Color::from_rgb8(227, 227, 240),
    input: Color::WHITE,
    border: Color::from_rgba8(77, 74, 112, 0.30),
    text: Color::from_rgb8(31, 29, 46),
    muted: Color::from_rgb8(84, 82, 108),
    accent: Color::from_rgb8(86, 48, 170),
    accent_dark: Color::from_rgb8(228, 219, 251),
    accent_surface: Color::from_rgb8(237, 230, 253),
    accent_surface_hover: Color::from_rgb8(226, 215, 251),
    accent_border: Color::from_rgba8(86, 48, 170, 0.36),
    accent_border_hover: Color::from_rgba8(86, 48, 170, 0.60),
    accent_text: Color::from_rgb8(74, 40, 151),
    success: Color::from_rgb8(12, 102, 78),
    danger: Color::from_rgb8(158, 39, 57),
    warning: Color::from_rgb8(119, 71, 12),
    selection: Color::from_rgb8(210, 195, 248),
    shadow: Color::from_rgba8(31, 24, 58, 0.22),
    modal_card: Color::WHITE,
    modal_scrim: Color::from_rgba8(31, 24, 58, 0.48),
    subtle_rule: Color::from_rgba8(77, 74, 112, 0.25),
    selected_hover: Color::from_rgb8(217, 204, 248),
    accent_button_hover_text: Color::from_rgb8(61, 31, 129),
    accent_button_pressed: Color::from_rgb8(211, 195, 246),
    primary_button: Color::from_rgb8(96, 55, 180),
    primary_button_hover: Color::from_rgb8(82, 44, 160),
    primary_button_pressed: Color::from_rgb8(69, 36, 140),
    primary_text: Color::WHITE,
    danger_button_bg: Color::from_rgb8(253, 228, 233),
    danger_button_hover_bg: Color::from_rgb8(250, 212, 220),
    status_success_bg: Color::from_rgb8(221, 245, 235),
    status_danger_bg: Color::from_rgb8(253, 228, 233),
    status_warning_bg: Color::from_rgb8(252, 238, 211),
};

pub fn tokens(mode: ThemeMode) -> &'static Tokens {
    match mode {
        ThemeMode::Dark => &DARK,
        ThemeMode::Light => &LIGHT,
    }
}

static LIGHT_ACTIVE: AtomicBool = AtomicBool::new(false);

pub fn active() -> ThemeMode {
    if LIGHT_ACTIVE.load(Ordering::Relaxed) {
        ThemeMode::Light
    } else {
        ThemeMode::Dark
    }
}

pub fn set_active(mode: ThemeMode) {
    LIGHT_ACTIVE.store(mode == ThemeMode::Light, Ordering::Relaxed);
}

pub fn active_tokens() -> &'static Tokens {
    tokens(active())
}

macro_rules! color_accessors {
    ($($accessor:ident => $field:ident),+ $(,)?) => {
        $(
            pub fn $accessor() -> Color {
                active_tokens().$field
            }
        )+
    };
}

color_accessors! {
    canvas => canvas,
    surface => surface,
    panel => panel,
    panel_raised => panel_raised,
    input => input,
    border => border,
    text_color => text,
    muted => muted,
    accent => accent,
    accent_dark => accent_dark,
    accent_surface => accent_surface,
    accent_surface_hover => accent_surface_hover,
    accent_border => accent_border,
    accent_border_hover => accent_border_hover,
    accent_text => accent_text,
    success => success,
    danger => danger,
    subtle_rule => subtle_rule,
    selection => selection,
    scrim => modal_scrim,
    modal_card => modal_card,
}

pub fn palette(mode: ThemeMode) -> Palette {
    let colors = tokens(mode);
    Palette {
        background: colors.canvas,
        text: colors.text,
        primary: colors.accent,
        success: colors.success,
        warning: colors.warning,
        danger: colors.danger,
    }
}

/// Computes WCAG contrast using each color's sRGB channels. Translucent
/// colors are composited over the other color's opaque RGB as a backdrop.
#[cfg_attr(not(test), allow(dead_code))]
pub fn contrast_ratio(a: Color, b: Color) -> f64 {
    fn luminance(color: Color, backdrop: Color) -> f64 {
        let alpha = f64::from(color.a);
        let linearize = |channel: f32, backdrop_channel: f32| {
            let srgb = f64::from(channel) * alpha + f64::from(backdrop_channel) * (1.0 - alpha);
            if srgb <= 0.04045 {
                srgb / 12.92
            } else {
                ((srgb + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linearize(color.r, backdrop.r)
            + 0.7152 * linearize(color.g, backdrop.g)
            + 0.0722 * linearize(color.b, backdrop.b)
    }

    let a_luminance = luminance(a, b);
    let b_luminance = luminance(b, a);
    (a_luminance.max(b_luminance) + 0.05) / (a_luminance.min(b_luminance) + 0.05)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dark_retains_existing_colors() {
        let colors = tokens(ThemeMode::Dark);
        assert_eq!(colors.canvas, Color::from_rgba8(12, 16, 22, 0.86));
        assert_eq!(colors.surface, Color::from_rgba8(19, 25, 33, 0.90));
        assert_eq!(colors.panel, Color::from_rgba8(23, 31, 41, 0.90));
        assert_eq!(colors.text, Color::from_rgb8(232, 239, 246));
        assert_eq!(colors.muted, Color::from_rgb8(143, 158, 174));
        assert_eq!(colors.accent, Color::from_rgb8(162, 140, 255));
        assert_eq!(colors.selection, Color::from_rgb8(91, 33, 182));
        assert_eq!(colors.modal_scrim, Color::from_rgba8(3, 5, 10, 0.72));
    }

    #[test]
    fn light_has_light_backgrounds_and_a_distinct_accent() {
        let colors = tokens(ThemeMode::Light);
        for background in [colors.canvas, colors.surface, colors.panel] {
            assert!(background.r > 0.85 && background.g > 0.85 && background.b > 0.85);
        }
        assert_ne!(colors.canvas, DARK.canvas);
        assert_ne!(colors.accent, DARK.accent);
        assert!(colors.accent.b > colors.accent.r && colors.accent.r > colors.accent.g);
    }

    #[test]
    fn text_and_muted_meet_wcag_aa_on_each_main_background() {
        for mode in ThemeMode::ALL {
            let colors = tokens(mode);
            for (name, background) in [
                ("canvas", colors.canvas),
                ("surface", colors.surface),
                ("panel", colors.panel),
            ] {
                for (role, foreground) in [("text", colors.text), ("muted", colors.muted)] {
                    let ratio = contrast_ratio(foreground, background);
                    assert!(ratio >= 4.5, "{mode:?} {role} on {name}: {ratio:.2}:1");
                }
            }
        }
    }

    #[test]
    fn light_status_and_action_colors_meet_wcag_aa() {
        for (name, foreground, background) in [
            ("success badge", LIGHT.success, LIGHT.status_success_bg),
            ("danger badge", LIGHT.danger, LIGHT.status_danger_bg),
            ("warning badge", LIGHT.warning, LIGHT.status_warning_bg),
            ("danger button", LIGHT.danger, LIGHT.danger_button_bg),
            (
                "hovered danger button",
                LIGHT.danger,
                LIGHT.danger_button_hover_bg,
            ),
            ("primary button", LIGHT.primary_text, LIGHT.primary_button),
            (
                "hovered primary button",
                LIGHT.primary_text,
                LIGHT.primary_button_hover,
            ),
            (
                "pressed primary button",
                LIGHT.primary_text,
                LIGHT.primary_button_pressed,
            ),
        ] {
            let ratio = contrast_ratio(foreground, background);
            assert!(ratio >= 4.5, "Light {name}: {ratio:.2}:1");
        }
    }

    #[test]
    fn mode_uses_lowercase_codes_and_toggles() {
        for (mode, code, label) in [
            (ThemeMode::Dark, "dark", "Dark"),
            (ThemeMode::Light, "light", "Light"),
        ] {
            assert_eq!(mode.code(), code);
            assert_eq!(mode.label(), label);
            assert_eq!(ThemeMode::parse(&code.to_ascii_uppercase()), mode);
            assert_ne!(mode.toggled(), mode);
            assert_eq!(mode.toggled().toggled(), mode);

            let json = serde_json::to_string(&mode).unwrap();
            assert_eq!(json, format!("\"{code}\""));
            assert_eq!(serde_json::from_str::<ThemeMode>(&json).unwrap(), mode);
        }
        assert_eq!(ThemeMode::parse("LiGhT"), ThemeMode::Light);
        assert_eq!(ThemeMode::parse("unknown"), ThemeMode::Dark);
    }

    #[test]
    fn active_mode_drives_color_accessors() {
        set_active(ThemeMode::Light);
        let light = (active(), active_tokens().text, canvas(), text_color());
        set_active(ThemeMode::Dark);
        assert_eq!(
            light,
            (ThemeMode::Light, LIGHT.text, LIGHT.canvas, LIGHT.text)
        );
        assert_eq!(active(), ThemeMode::Dark);
        assert_eq!(active_tokens().canvas, DARK.canvas);
    }

    #[test]
    fn palette_maps_primary_to_accent() {
        for mode in ThemeMode::ALL {
            let colors = tokens(mode);
            let palette = palette(mode);
            assert_eq!(palette.primary, colors.accent);
            assert_eq!(palette.background, colors.canvas);
            assert_eq!(palette.text, colors.text);
            assert_eq!(palette.success, colors.success);
            assert_eq!(palette.warning, colors.warning);
            assert_eq!(palette.danger, colors.danger);
        }
    }

    #[test]
    fn contrast_accounts_for_translucency() {
        assert!((contrast_ratio(Color::BLACK, Color::WHITE) - 21.0).abs() < 1e-10);
        let half_black = Color::from_rgba8(0, 0, 0, 0.5);
        let ratio = contrast_ratio(half_black, Color::WHITE);
        assert!((ratio - 3.9767).abs() < 0.0001);
        assert_eq!(ratio, contrast_ratio(Color::WHITE, half_black));
    }
}
