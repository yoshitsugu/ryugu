//! Surface colors sampled from the Rex for Mac light and dark hero images
//! at <https://www.superlogical.com/rex>. Adjusted text and accents for small labels.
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
const COLORS: &[(&str, &str, &str)] = &[
    ("daily_frame", "#f5f1f9", "#100f17"),
    ("daily_panel", "#faf8fc", "#16151f"),
    ("daily_surface", "#ffffff", "#191821"),
    ("daily_header", "#f7f4fa", "#1c1a26"),
    ("daily_control", "#f2edf7", "#24212f"),
    ("daily_selected", "#ede2fc", "#37294d"),
    ("daily_rule", "#e3dfe6", "#34303f"),
    ("daily_border", "#d1cdd7", "#443e52"),
    ("daily_dim", "#655f72", "#aaa5bb"),
    ("daily_ink", "#ffffff", "#211332"),
    ("frame", "#f7f2f8", "#0b0e15"),
    ("panel", "#f9f7fa", "#15181f"),
    ("surface", "#ffffff", "#161920"),
    ("control", "#ffffff", "#1f222a"),
    ("hover", "#edeaf0", "#292d36"),
    ("rule", "#e3dfe6", "#252932"),
    ("border", "#d1cdd7", "#383e49"),
    ("track", "#dedce5", "#3b404b"),
    ("text", "#20232c", "#e5e9ef"),
    ("strong", "#10131a", "#f7f9fc"),
    ("secondary", "#454a56", "#c1c8d3"),
    ("muted", "#626875", "#9ba3b1"),
    ("disabled", "#888b96", "#737b89"),
    ("accent", "#7241bb", "#bd94f5"),
    ("cyan", "#007582", "#46c7d2"),
    ("blue", "#1b63b9", "#77baff"),
    ("green", "#12723a", "#69d987"),
    ("orange", "#a54b10", "#ff9f68"),
    ("red", "#b52940", "#ff8698"),
    ("added", "#e3f3e8", "#1b2b21"),
    ("removed", "#fce8eb", "#2f1e24"),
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
            assert!(result.contains(if dark { "#9ba3b1" } else { "#626875" }));
        }
    }
}
