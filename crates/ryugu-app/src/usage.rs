//! Account usage recorded by the local CLIs. Never start an agent or request credentials.
use crate::{
    Ui,
    provider::{Provider, ProviderExt as _},
};
use gtk4::{gio, glib, prelude::*};
use ryugu_client::ConnectionKind;
use serde_json::Value;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant, UNIX_EPOCH};

#[derive(Clone, Debug, PartialEq, Eq)]
struct Activity {
    providers: Vec<Provider>,
    attempts: Vec<String>,
    running: bool,
}

fn activity(snapshot: &Value) -> Activity {
    let mut result = Activity {
        providers: vec![],
        attempts: vec![],
        running: false,
    };
    let workers = snapshot["workers"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let tasks: HashMap<_, _> = snapshot["tasks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| Some((t["task_id"].as_str()?, t)))
        .collect();
    let active = |w: &Value| {
        w["active_task_id"].is_string()
            || matches!(
                w["latest_task_status"].as_str(),
                Some("active" | "cancelling")
            )
    };
    result.running = workers.iter().any(active);
    let mut latest = 0;
    for w in workers {
        if active(w) != result.running {
            continue;
        }
        let Some(id) = crate::attention::worker_task_id(w) else {
            continue;
        };
        let Some(task) = tasks.get(id) else {
            continue;
        };
        let Some(attempt) = task["attempt"]["attempt_id"].as_str() else {
            continue;
        };
        if !result.running {
            let updated = task["updated_at"].as_i64().unwrap_or_default();
            if updated < latest {
                continue;
            }
            if updated > latest {
                result.providers.clear();
                result.attempts.clear();
                latest = updated;
            }
        }
        if w["host"] != "local" {
            continue;
        }
        // The others leave no usage record Ryugu can read.
        if let Some(provider) = Provider::worker(w, snapshot)
            .filter(|provider| matches!(provider, Provider::Claude | Provider::Codex))
        {
            if !result.providers.contains(&provider) {
                result.providers.push(provider);
            }
            result.attempts.push(attempt.to_owned());
        }
    }
    result.attempts.sort();
    result.providers.sort_by_key(|p| p.label());
    result
}

#[derive(Default)]
pub struct Usage {
    activity: Option<Activity>,
    last_read: Option<Instant>,
    redraw_at: i64,
    compact: bool,
    show_resets: bool,
    data: Vec<(Provider, Option<UsageReport>)>,
}

#[derive(Debug, Clone, Copy)]
struct Window {
    used: f64,
    reset: i64,
}

#[derive(Debug)]
struct UsageReport {
    updated: i64,
    windows: [Option<Window>; 2],
}

fn timestamp(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| {
        glib::DateTime::from_iso8601(value.as_str()?, None)
            .ok()
            .map(|d| d.to_unix())
    })
}

fn window(value: &Value, key: &str) -> Option<Window> {
    let used = value[key].as_f64()?;
    if !(0.0..=100.0).contains(&used) {
        return None;
    }
    Some(Window {
        used,
        reset: timestamp(&value["resets_at"])?,
    })
}

fn claude(path: &Path) -> Option<UsageReport> {
    let file = File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > 128 * 1024 {
        return None;
    }
    let updated = i64::try_from(
        metadata
            .modified()
            .ok()?
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_secs(),
    )
    .ok()?;
    let value: Value = serde_json::from_reader(file.take(128 * 1024)).ok()?;
    let windows = [("five_hour", "session"), ("seven_day", "weekly_all")].map(|(key, kind)| {
        window(&value[key], "utilization").or_else(|| {
            let limit = value["limits"]
                .as_array()?
                .iter()
                .find(|limit| limit["kind"] == kind)?;
            window(limit, "percent")
        })
    });
    Some(UsageReport { updated, windows })
}

fn codex_event(line: &[u8]) -> Option<UsageReport> {
    if !line.windows(13).any(|s| s == b"\"rate_limits\"") {
        return None;
    }
    let event: Value = serde_json::from_slice(line).ok()?;
    let p = &event["payload"];
    let limits = &p["rate_limits"];
    if event["type"] != "event_msg"
        || p["type"] != "token_count"
        || !(limits["limit_id"].is_null() || limits["limit_id"] == "codex")
    {
        return None;
    }
    let mut windows = [None, None];
    for key in ["primary", "secondary"] {
        let item = &limits[key];
        let index = match item["window_minutes"].as_u64() {
            Some(300) => 0,
            Some(10080) => 1,
            _ => continue,
        };
        windows[index] = window(item, "used_percent");
    }
    if windows.iter().all(Option::is_none) {
        return None;
    }
    Some(UsageReport {
        updated: timestamp(&event["timestamp"])?,
        windows,
    })
}

fn codex_tail(path: &Path) -> Option<UsageReport> {
    const LIMIT: u64 = 512 * 1024;
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(LIMIT))).ok()?;
    let mut buf = Vec::new();
    file.take(LIMIT).read_to_end(&mut buf).ok()?;
    buf.rsplit(|&b| b == b'\n').find_map(codex_event)
}

fn codex(root: &Path) -> Option<UsageReport> {
    let today = glib::DateTime::now_local().ok()?;
    let mut files = vec![];
    for days in 0..=7 {
        let day = today.add_days(-days).ok()?.format("%Y/%m/%d").ok()?;
        let Ok(entries) = fs::read_dir(root.join(day.as_str())) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "jsonl")
                && let Ok(meta) = entry.metadata()
                && meta.is_file()
                && let Ok(time) = meta.modified()
            {
                files.push((time, path));
            }
        }
    }
    files.sort_unstable_by_key(|(time, _)| std::cmp::Reverse(*time));
    files
        .iter()
        .take(8)
        .filter_map(|(_, path)| codex_tail(path))
        .max_by_key(|r| r.updated)
}

fn read(provider: Provider) -> Option<UsageReport> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    let dir = |key: &str, default: &str| {
        std::env::var_os(key)
            .filter(|s| !s.is_empty())
            .map_or_else(|| home.join(default), PathBuf::from)
    };
    match provider {
        Provider::Claude => {
            claude(&dir("XDG_CACHE_HOME", ".cache").join("claude-statusline/usage-api.json"))
        }
        Provider::Codex => codex(&dir("CODEX_HOME", ".codex").join("sessions")),
        // Neither leaves a usage record Ryugu can read.
        Provider::Pi | Provider::Vibe => None,
    }
}

fn local_time(t: i64, format: &str) -> String {
    glib::DateTime::from_unix_local(t)
        .and_then(|d| d.format(format))
        .map_or_else(|_| "—".to_string(), |s| s.to_string())
}

fn meter(key: &str, used: f64) -> gtk4::ProgressBar {
    let bar = gtk4::ProgressBar::new();
    bar.add_css_class("usage-meter");
    bar.set_valign(gtk4::Align::Center);
    bar.set_fraction(used / 100.0);
    bar.update_property(&[gtk4::accessible::Property::Label(key)]);
    if used >= 95.0 {
        bar.add_css_class("critical");
    } else if used >= 80.0 {
        bar.add_css_class("high");
    }
    bar
}

fn remaining(seconds: i64) -> String {
    let minutes = seconds.saturating_add(59) / 60;
    match minutes {
        ..=0 => tr!("リセット予定", "Reset due").into(),
        1..60 => tr_format!("あと{minutes}分", "in {minutes}m"),
        60..1440 => tr_format!("あと{}時間{}分", "in {}h {}m", minutes / 60, minutes % 60),
        _ => tr_format!(
            "あと{}日{}時間",
            "in {}d {}h",
            minutes / 1440,
            minutes / 60 % 24
        ),
    }
}

fn attach_tooltip(group: &gtk4::Box, provider: Provider, report: Option<&UsageReport>, now: i64) {
    let card = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    card.add_css_class("usage-card");
    let header = gtk4::Box::new(gtk4::Orientation::Horizontal, 7);
    if let Some(texture) = provider.icon() {
        header.append(&provider.image(&texture));
    }
    let title = gtk4::Label::new(Some(&tr_format!(
        "{} の使用量",
        "{} usage",
        provider.label()
    )));
    title.add_css_class("usage-heading");
    header.append(&title);
    card.append(&header);
    let mut countdowns = Vec::new();
    let pair = |left: &str, right: &str, class: &str| {
        let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
        row.add_css_class(class);
        let label = gtk4::Label::new(Some(left));
        label.set_hexpand(true);
        label.set_xalign(0.0);
        row.append(&label);
        let value = gtk4::Label::new(Some(right));
        row.append(&value);
        card.append(&row);
        value
    };
    if let Some(report) = report {
        for (key, window) in [tr!("5時間", "5 hours"), tr!("7日", "7 days")]
            .into_iter()
            .zip(report.windows)
        {
            let Some(w) = window.filter(|w| w.reset > now) else {
                continue;
            };
            let used = w.used.round();
            let row = tr_format!(
                "使用 {used:.0}%  ·  残り {:.0}%",
                "{used:.0}% used  ·  {:.0}% left",
                100.0 - used
            );
            pair(key, &row, "usage-values");
            card.append(&meter(key, w.used));
            let reset = tr_format!(
                "リセット {}",
                "Resets {}",
                local_time(w.reset, "%m/%d %H:%M")
            );
            countdowns.push((w.reset, pair(&reset, "", "usage-reset")));
        }
        let footer = if countdowns.is_empty() {
            tr!("更新待ち", "Awaiting update")
        } else if now.saturating_sub(report.updated) > 900 {
            tr!("古い記録", "Stale cache")
        } else {
            tr!("ローカルの記録", "Local cache")
        };
        pair(
            footer,
            &local_time(report.updated, "%m/%d %H:%M"),
            "usage-footer",
        );
    } else {
        card.append(&gtk4::Label::new(Some(tr!(
            "ローカルの使用記録なし",
            "No local usage data"
        ))));
    }
    group.set_has_tooltip(true);
    group.connect_query_tooltip(move |_, _, _, _, tooltip| {
        let now = crate::now_unix();
        for (reset, label) in &countdowns {
            label.set_text(&remaining(reset.saturating_sub(now)));
        }
        tooltip.set_custom(Some(&card));
        true
    });
}

pub(super) fn render(ui: &Ui) {
    let mut usage = ui.usage.borrow_mut();
    let now = crate::now_unix();
    let width = ui.window.width();
    let multiple = usage.data.len() > 1;
    let compact = multiple && width < 980;
    let show_resets = width >= if multiple { 1150 } else { 760 };
    if now < usage.redraw_at && usage.compact == compact && usage.show_resets == show_resets {
        return;
    }
    let strip = &ui.usage_strip;
    while let Some(child) = strip.first_child() {
        strip.remove(&child);
    }
    strip.set_visible(!usage.data.is_empty());
    let label = |text: &str| strip.append(&gtk4::Label::new(Some(text)));
    let mut redraw_at = i64::MAX;
    if !usage.data.is_empty() {
        label(tr!("使用量", "Used"));
    }
    for (i, (provider, report)) in usage.data.iter().enumerate() {
        if i > 0 {
            label(" · ");
        }
        let name = provider.label();
        let group = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
        strip.append(&group);
        let add = |text: &str| group.append(&gtk4::Label::new(Some(text)));
        attach_tooltip(&group, *provider, report.as_ref(), now);
        let Some(report) = report else {
            add(&format!("{name} —"));
            continue;
        };
        let stale_at = report.updated.saturating_add(901);
        if stale_at > now {
            redraw_at = redraw_at.min(stale_at);
            add(name);
        } else {
            add(&format!("{name} ~"));
        }
        let mut valid = false;
        for (key, w) in ["5h", "7d"].into_iter().zip(report.windows) {
            if let Some(w) = w.filter(|w| w.reset > now) {
                redraw_at = redraw_at.min(w.reset);
                add(key);
                if !compact {
                    group.append(&meter(key, w.used));
                }
                let percent = gtk4::Label::new(Some(&format!("{:.0}%", w.used)));
                percent.add_css_class("usage-percent");
                group.append(&percent);
                valid = true;
                if show_resets {
                    let format = if key == "5h" { "%H:%M" } else { "%m/%d %H:%M" };
                    add(&format!("↻ {}", local_time(w.reset, format)));
                }
            }
        }
        if !valid {
            add("—");
        }
    }
    usage.redraw_at = redraw_at;
    usage.compact = compact;
    usage.show_resets = show_resets;
}

pub fn update(ui: &Rc<Ui>, snap: &Value) {
    if ui.profile.borrow().kind != ConnectionKind::Local {
        return;
    }
    let mut usage = ui.usage.borrow_mut();
    let current = activity(snap);
    let changed = usage.activity.as_ref() != Some(&current);
    let due = usage
        .last_read
        .is_none_or(|time| time.elapsed() >= Duration::from_secs(30));
    if !changed && (!current.running || !due) {
        drop(usage);
        render(ui);
        return;
    }
    usage.activity = Some(current.clone());
    usage.last_read = Some(Instant::now());
    usage.redraw_at = 0;
    usage.data.retain(|(p, _)| current.providers.contains(p));
    drop(usage);
    render(ui);
    if current.providers.is_empty() {
        return;
    }
    let ui = Rc::downgrade(ui);
    glib::spawn_future_local(async move {
        let providers = current.providers.clone();
        let Ok(data) = gio::spawn_blocking(move || {
            providers
                .into_iter()
                .map(|p| (p, read(p)))
                .collect::<Vec<_>>()
        })
        .await
        else {
            return;
        };
        if let Some(ui) = ui.upgrade() {
            let mut usage = ui.usage.borrow_mut();
            if usage.activity.as_ref() != Some(&current) {
                return;
            }
            usage.redraw_at = 0;
            usage.data = data;
            drop(usage);
            render(&ui);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reset_countdown_rounds_partial_minutes_up() {
        crate::Language::English.activate();
        assert_eq!(remaining(0), "Reset due");
        assert_eq!(remaining(1), "in 1m");
        assert_eq!(remaining(3599), "in 1h 0m");
        assert_eq!(remaining(3660), "in 1h 1m");
        assert_eq!(remaining(90_000), "in 1d 1h");
    }

    #[test]
    fn use_running_providers_once_then_last_finished() {
        let mut snap = json!({
            "workers":[
                {"host":"local","provider":"codex","latest_task_id":"a","active_task_id":"a"},
                {"host":"local","provider":"claude","latest_task_id":"b","active_task_id":"b"},
                {"host":"local","provider":"claude","latest_task_id":"c","active_task_id":"c"}
            ],
            "tasks":[
                {"task_id":"a","updated_at":4,"attempt":{"attempt_id":"aa"}},
                {"task_id":"b","updated_at":2,"attempt":{"attempt_id":"bb"}},
                {"task_id":"c","updated_at":3,"attempt":{"attempt_id":"cc"}}
            ]
        });
        assert_eq!(
            activity(&snap).providers,
            [Provider::Claude, Provider::Codex]
        );
        snap["workers"][0]["active_task_id"] = Value::Null;
        assert_eq!(activity(&snap).providers, [Provider::Claude]);
        for w in snap["workers"].as_array_mut().unwrap() {
            w["active_task_id"] = Value::Null;
        }
        assert_eq!(activity(&snap).providers, [Provider::Codex]);
        snap["workers"][0]["host"] = json!("remote");
        assert_eq!(activity(&snap).providers, Vec::<Provider>::new());
    }

    #[test]
    fn codex_uses_window_durations_and_ignores_non_account_events() {
        let mut event = json!({"timestamp":"2026-12-13T00:00:00Z","type":"event_msg",
            "payload":{"type":"token_count","rate_limits":{"limit_id":"codex",
            "primary":{"window_minutes":10080,"used_percent":81,"resets_at":200},
            "secondary":{"window_minutes":300,"used_percent":19,"resets_at":100}}}});
        let parse = |v: &Value| codex_event(v.to_string().as_bytes());
        let report = parse(&event).unwrap();
        assert_eq!(report.windows[0].unwrap().reset, 100);
        assert_eq!(report.windows[1].unwrap().reset, 200);
        event["payload"]["rate_limits"]["secondary"] = Value::Null;
        assert!(parse(&event).unwrap().windows[0].is_none());
        event["payload"]["rate_limits"]["limit_id"] = json!("review");
        assert!(parse(&event).is_none());
        assert!(codex_event(b"unfinished").is_none());
    }

    #[test]
    fn claude_parses_local_time_offsets_and_rejects_bad_values() {
        let mut value = json!({"utilization":44.0,"resets_at":"1970-01-01T09:01:00.123456+09:00"});
        assert_eq!(window(&value, "utilization").unwrap().reset, 60);
        value["utilization"] = json!(101);
        assert!(window(&value, "utilization").is_none());
        assert!(window(&Value::Null, "utilization").is_none());
    }
}
