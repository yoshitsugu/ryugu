//! Shared colors, built on the Digital Agency Design System (DADS) palette:
//! `@digital-go-jp/design-tokens`, <https://design.digital.go.jp/dads/foundations/color/>.
//! The theme color is its Light Blue, for the sea.
use gtk4::prelude::*;
use libadwaita::{ColorScheme, StyleManager};
use std::fmt::Write as _;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Theme {
    #[default]
    System,
    Light,
    Dark,
}

impl Theme {
    pub const ALL: [Self; 3] = [Self::System, Self::Light, Self::Dark];

    pub fn parse(value: Option<&str>) -> Self {
        Self::ALL
            .into_iter()
            .find(|t| Some(t.key()) == value)
            .unwrap_or_default()
    }

    pub const fn key(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    pub fn apply(self) {
        StyleManager::default().set_color_scheme(match self {
            Self::System => ColorScheme::Default,
            Self::Light => ColorScheme::ForceLight,
            Self::Dark => ColorScheme::ForceDark,
        });
    }
}

// Role, light, dark. GTK CSS and Pango spans share these values.
//
// Light values are DADS tokens; the trailing comments name them. DADS defines no
// dark scheme, so dark text and marks use the lighter steps of the same hues, and
// values marked "mixed" blend its grays or black with Light Blue 1200 (#00234b).
// The dark diff backgrounds tint the surface with Green 900 and Red 1100.
const COLORS: &[(&str, &str, &str)] = &[
    ("daily_frame", "#f0f9ff", "#0a1119"), // Light Blue 50 / mixed
    ("daily_panel", "#ffffff", "#0e1823"), // White / mixed
    ("daily_surface", "#ffffff", "#111d2b"), // White / mixed
    ("daily_header", "#ffffff", "#111d2b"), // White / mixed
    ("daily_control", "#f2f2f2", "#212d3b"), // Gray 50 / mixed
    ("daily_selected", "#dcf0ff", "#00316a"), // Light Blue 100 / 1100
    ("daily_rule", "#e6e6e6", "#2a3a4c"),  // Gray 100 / mixed
    ("daily_border", "#7f7f7f", "#767676"), // Gray 500 / 536
    ("daily_dim", "#666666", "#b3b3b3"),   // Gray 600 / 300
    ("daily_ink", "#ffffff", "#00234b"),   // White / Light Blue 1200
    ("frame", "#f0f9ff", "#0a1119"),       // Light Blue 50 / mixed
    ("panel", "#ffffff", "#0e1823"),       // White / mixed
    ("surface", "#ffffff", "#111d2b"),     // White / mixed
    ("control", "#ffffff", "#212d3b"),     // White / mixed
    ("hover", "#f2f2f2", "#1f344c"),       // Gray 50 / mixed
    ("rule", "#e6e6e6", "#2a3a4c"),        // Gray 100 / mixed
    ("border", "#7f7f7f", "#767676"),      // Gray 500 / 536
    ("track", "#cccccc", "#4d4d4d"),       // Gray 200 / 700
    ("text", "#333333", "#e6e6e6"),        // Gray 800 / 100
    ("strong", "#1a1a1a", "#ffffff"),      // Gray 900 / White
    ("secondary", "#4d4d4d", "#cccccc"),   // Gray 700 / 200
    ("muted", "#666666", "#b3b3b3"),       // Gray 600 / 300
    ("disabled", "#949494", "#7f7f7f"),    // Gray 420 / 500
    ("accent", "#0055ad", "#57b8ff"),      // Light Blue 900 / 400
    ("accent_hover", "#00428c", "#97d3ff"), // Light Blue 1000 / 300
    ("unseen", "#197a4b", "#71c598"),      // Green 800 / 300
    ("green", "#197a4b", "#71c598"),       // Green 800 / 300
    ("orange", "#ac3e00", "#ffa66d"),      // Orange 900 / 300
    ("red", "#ce0000", "#ff9696"),         // Red 900 / 300
    ("added", "#e6f5ec", "#11352f"),       // Green 50 / tinted
    ("removed", "#fdeeee", "#3a131c"),     // Red 50 / tinted
];

fn palette(dark: bool) -> impl Iterator<Item = (&'static str, &'static str)> {
    COLORS
        .iter()
        .map(move |&(role, light, night)| (role, if dark { night } else { light }))
}

pub fn definitions(dark: bool) -> String {
    let mut css = String::new();
    for (role, color) in palette(dark) {
        writeln!(css, "@define-color ryugu_{role} {color};").unwrap();
    }
    // What libadwaita draws itself: check marks, switches and selected text.
    css.push_str(
        "@define-color accent_bg_color @ryugu_accent;\n\
         @define-color accent_fg_color @ryugu_daily_ink;\n\
         @define-color accent_color @ryugu_accent;\n",
    );
    css
}

// Only translate attributes in literal markup. User text has already been escaped.
fn resolve(markup: &str, dark: bool) -> String {
    const PREFIX: &str = "<span foreground=\"@";
    let mut result = String::with_capacity(markup.len());
    let mut parts = markup.split(PREFIX);
    result.push_str(parts.next().unwrap_or_default());
    for part in parts {
        if let Some((name, rest)) = part.split_once('"')
            && let Some((_, color)) = palette(dark).find(|(role, _)| *role == name)
        {
            write!(result, "<span foreground=\"{color}\"{rest}").unwrap();
        } else {
            result.push_str(PREFIX);
            result.push_str(part);
        }
    }
    result
}

pub fn markup(template: &str) -> String {
    resolve(template, StyleManager::default().is_dark())
}

// Bind immutable row labels so a live theme change preserves selection and scroll.
pub fn bind_markup(label: &gtk4::Label, template: &str) {
    if !template.contains("<span foreground=\"@") {
        label.set_markup(template);
        return;
    }
    let template = template.to_owned();
    label.set_use_markup(true);
    StyleManager::default()
        .bind_property("dark", label, "label")
        .transform_to(move |_, dark: bool| Some(resolve(&template, dark)))
        .sync_create()
        .build();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferences_round_trip_and_unknown_values_follow_system() {
        for theme in Theme::ALL {
            assert_eq!(Theme::parse(Some(theme.key())), theme);
        }
        assert_eq!(Theme::parse(None), Theme::System);
        assert_eq!(Theme::parse(Some("other")), Theme::System);
    }

    #[test]
    fn markup_keeps_literal_user_content_in_both_schemes() {
        for dark in [false, true] {
            let text = r#"<span foreground="@muted">@muted #161920 &lt;span</span>"#;
            let result = resolve(text, dark);
            assert!(result.contains(">@muted #161920 &lt;span</span>"));
            assert!(result.contains(if dark { "#b3b3b3" } else { "#666666" }));
        }
    }

    fn color(role: &str, dark: bool) -> &'static str {
        palette(dark).find(|(name, _)| *name == role).unwrap().1
    }

    // Red, green and blue, each from 0 to 1.
    fn channels(role: &str, dark: bool) -> [f64; 3] {
        let hex = color(role, dark);
        [1, 3, 5].map(|at| f64::from(u8::from_str_radix(&hex[at..at + 2], 16).unwrap()) / 255.)
    }

    // What `alpha(@ryugu_tint, share)` looks like over a background.
    fn tinted(background: [f64; 3], tint: [f64; 3], share: f64) -> [f64; 3] {
        [0, 1, 2].map(|n| background[n] * (1. - share) + tint[n] * share)
    }

    // WCAG 2 relative luminance and contrast ratio.
    fn luminance(channels: [f64; 3]) -> f64 {
        let [red, green, blue] = channels.map(|value| {
            if value <= 0.04045 {
                value / 12.92
            } else {
                ((value + 0.055) / 1.055).powf(2.4)
            }
        });
        0.2126 * red + 0.7152 * green + 0.0722 * blue
    }

    fn contrast(foreground: [f64; 3], background: [f64; 3]) -> f64 {
        let a = luminance(foreground) + 0.05;
        let b = luminance(background) + 0.05;
        a.max(b) / a.min(b)
    }

    // `tint` is a color and its share, drawn over the backgrounds.
    fn assert_contrast(
        foregrounds: &[&str],
        backgrounds: &[&str],
        tint: Option<(&str, f64)>,
        least: f64,
    ) {
        for dark in [false, true] {
            for name in backgrounds {
                let ground = channels(name, dark);
                let background = tint.map_or(ground, |(role, share)| {
                    tinted(ground, channels(role, dark), share)
                });
                for foreground in foregrounds {
                    let ratio = contrast(channels(foreground, dark), background);
                    assert!(
                        ratio >= least,
                        "{foreground} on {name}, tint {tint:?} (dark: {dark}) is {ratio:.2}, \
                         below {least}"
                    );
                }
            }
        }
    }

    #[test]
    fn text_and_control_borders_meet_the_design_system_contrast() {
        let grounds = [
            "daily_frame",
            "daily_panel",
            "daily_surface",
            "daily_header",
            "daily_control",
            "frame",
            "panel",
            "surface",
            "control",
        ];
        let text = [
            "text",
            "strong",
            "secondary",
            "muted",
            "daily_dim",
            "accent",
            "unseen",
            "green",
            "orange",
            "red",
        ];
        assert_contrast(&text, &grounds, None, 4.5);
        assert_contrast(&text, &["daily_selected", "hover"], None, 4.5);
        assert_contrast(&["text", "strong"], &["rule"], None, 4.5);
        assert_contrast(&["daily_ink"], &["accent", "accent_hover"], None, 4.5);
        assert_contrast(&["green", "muted", "accent"], &["added"], None, 4.5);
        assert_contrast(&["red", "muted", "accent"], &["removed"], None, 4.5);
        assert_contrast(&["daily_border", "border"], &grounds, None, 3.);
    }

    // The tints the styles draw behind text, and the text on them.
    const TINTS: &[(&str, f64, &[&str])] = &[
        ("accent", 0.08, &["text", "secondary", "daily_dim", "red"]),
        (
            "accent",
            0.10,
            &["text", "secondary", "daily_dim", "accent"],
        ),
        ("accent", 0.14, &["accent"]),
        ("red", 0.05, &["red"]),
        ("red", 0.10, &["red"]),
    ];

    #[test]
    fn text_on_tints_meets_the_design_system_contrast() {
        let grounds = [
            "daily_frame",
            "daily_panel",
            "daily_surface",
            "frame",
            "panel",
            "surface",
        ];
        for &(tint, share, text) in TINTS {
            assert_contrast(text, &grounds, Some((tint, share)), 4.5);
        }
    }

    #[test]
    fn every_tint_in_the_styles_is_checked() {
        // The line inside a focused entry has no text on it.
        const WITHOUT_TEXT: (&str, f64) = ("accent", 0.55);
        for css in [crate::CSS, include_str!("daily/style.css")] {
            for other in ["mix(", "shade(", "rgba("] {
                assert!(!css.contains(other), "{other} is not checked, use alpha(");
            }
            for part in css.split("alpha(").skip(1) {
                let (tint, rest) = part.split_once(',').unwrap();
                let tint = tint.trim().strip_prefix("@ryugu_").expect(tint);
                let share: f64 = rest.split(')').next().unwrap().trim().parse().unwrap();
                let known = TINTS
                    .iter()
                    .map(|&(role, share, _)| (role, share))
                    .chain([WITHOUT_TEXT])
                    .any(|(role, known)| role == tint && (known - share).abs() < 1e-9);
                assert!(known, "add alpha(@ryugu_{tint}, {share}) to TINTS");
            }
        }
    }
}
