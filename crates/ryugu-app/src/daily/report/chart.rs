//! Render one small, complete comparison directly from the source table.
//! Never extract figures from prose or combine different metrics.
use super::{Links, Panel, label};
use gtk4::prelude::*;

fn pair(line: &str) -> Option<(&str, &str)> {
    let (key, value) = line
        .trim()
        .strip_prefix('|')?
        .strip_suffix('|')?
        .split_once('|')?;
    let (key, value) = (key.trim(), value.trim());
    (!key.is_empty() && !value.is_empty() && !value.contains('|')).then_some((key, value))
}

struct Chart<'a> {
    dimension: &'a str,
    metric: &'a str,
    rows: Vec<(&'a str, &'a str, f64)>,
    scale: f64,
}

fn parse(text: &str) -> Option<Chart<'_>> {
    let mut lines = text.lines().skip_while(|l| !l.trim().starts_with('|'));
    let (dimension, metric) = pair(lines.next()?)?;
    let (a, b) = pair(lines.next()?)?;
    for sep in [a, b] {
        let dashes = sep.trim_matches(':');
        if dashes.len() < 3 || !dashes.bytes().all(|c| c == b'-') {
            return None;
        }
    }
    let mut rows = vec![];
    let mut max = 0.0_f64;
    let mut unit = None;
    for line in lines.take_while(|l| l.trim().starts_with('|')) {
        let (key, raw) = pair(line)?;
        if rows.len() >= 10 || key.chars().count() > 32 || rows.iter().any(|(k, _, _)| *k == key) {
            return None;
        }
        let suffix = raw.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.');
        let value = raw.strip_suffix(suffix)?.parse::<f64>().ok()?;
        let suffix = suffix.trim();
        if !value.is_finite()
            || !matches!(
                suffix,
                "" | "%"
                    | "％"
                    | "件"
                    | "人"
                    | "回"
                    | "円"
                    | "秒"
                    | "分"
                    | "時間"
                    | "日"
                    | "ms"
                    | "s"
                    | "MB"
                    | "GB"
            )
            || unit.replace(suffix).is_some_and(|u| u != suffix)
        {
            return None;
        }
        max = max.max(value);
        rows.push((key, raw, value));
    }
    if rows.len() < 2 || max == 0.0 {
        return None;
    }
    let percent = matches!(unit, Some("%" | "％")) || metric.contains(['%', '％']);
    let scale = if percent && max <= 100.0 { 100.0 } else { max };
    Some(Chart {
        dimension,
        metric,
        rows,
        scale,
    })
}

pub(super) fn draw(p: &Panel, text: &str, links: &Links, inline: bool) -> bool {
    let Some(chart) = parse(text) else {
        return false;
    };
    let mut source = text.lines();
    if inline {
        let before = source
            .by_ref()
            .take_while(|line| !line.trim().starts_with('|'))
            .collect::<Vec<_>>()
            .join("\n");
        links.label(p, before.trim(), "", true);
    }
    label(
        p,
        &format!("{}　·　{}", chart.metric, chart.dimension),
        "brief-head",
    );
    let grid = gtk4::Grid::builder()
        .column_spacing(12)
        .row_spacing(4)
        .build();
    for (i, (name, raw, value)) in (0..).zip(chart.rows) {
        let key = gtk4::Label::new(None);
        key.set_markup(&links.markup(name, false));
        key.set_max_width_chars(18);
        key.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        key.set_tooltip_text(Some(name));
        key.set_xalign(0.);
        let bar = gtk4::ProgressBar::new();
        bar.add_css_class("usage-meter");
        bar.add_css_class("report-bar");
        bar.set_hexpand(true);
        bar.set_valign(gtk4::Align::Center);
        bar.set_fraction(value / chart.scale);
        let amount = gtk4::Label::new(Some(raw));
        amount.set_xalign(1.);
        amount.set_selectable(true);
        amount.add_css_class("numeric");
        grid.attach(&key, 0, i, 1, 1);
        grid.attach(&bar, 1, i, 1, 1);
        grid.attach(&amount, 2, i, 1, 1);
    }
    p.append(&grid);
    if inline {
        let after = source
            .skip_while(|line| line.trim().starts_with('|'))
            .collect::<Vec<_>>()
            .join("\n");
        links.label(p, after.trim(), "", true);
        links.label(
            &super::expandable(p, tr!("元の表と報告を見る", "Original table and report")),
            text,
            "",
            true,
        );
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scale_and_source_order() {
        let c = parse("結果\n|地域|割合|\n|---|---:|\n|東|4.5%|\n|西|10%|").unwrap();
        assert_eq!(c.rows[0], ("東", "4.5%", 4.5));
        assert_eq!(c.scale.to_string(), "100");
    }
    #[test]
    fn reject_partial_or_incomparable_data() {
        for bad in ["-3", "2s", "?", "1|2", "NaN", "1e9"] {
            assert!(
                parse(&format!(
                    "|項目|件数|\n|---|---|\n|a|10|\n|b|20|\n|c|{bad}|"
                ))
                .is_none()
            );
        }
    }
}
