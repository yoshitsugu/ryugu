//! Render only the supplied plain-text observations. A preview never runs
//! commands or advances the review state.
use super::{
    Panel, Value, Vertical, field, items, label, now_unix, receipt, section, status, time,
};
use crate::provider::{Provider, ProviderExt as _};
use gtk4::{Orientation::Horizontal, prelude::*};

fn pair(keys: &gtk4::SizeGroup, p: &Panel, key: &str, value: &str) {
    if value.is_empty() {
        return;
    }
    let row = Panel::new(Horizontal, 10);
    let key_label = gtk4::Label::new(Some(key));
    key_label.set_xalign(0.);
    keys.add_widget(&key_label);
    key_label.set_valign(gtk4::Align::Start);
    key_label.add_css_class("brief-note");
    row.append(&key_label);
    label(&row, value, "");
    p.append(&row);
}

pub(super) fn preview(parent: &Panel, value: &Value) {
    let steps = items(value);
    if steps.is_empty() {
        return;
    }
    let panel = Panel::new(Vertical, 0);
    panel.add_css_class("preview");
    let stack = gtk4::Stack::new();
    let controls = Panel::new(Horizontal, 4);
    let mut first = None;
    for (index, step) in steps.iter().enumerate() {
        let page = Panel::new(Vertical, 0);
        label(&page, field(step, "action"), "step-title");
        for cells in items(&step["rows"]) {
            let row = Panel::new(Horizontal, 10);
            row.set_homogeneous(true);
            row.add_css_class("preview-row");
            label(&row, cells[0].as_str().unwrap_or(""), "");
            label(&row, cells[1].as_str().unwrap_or(""), "dim-label");
            page.append(&row);
        }
        let name = index.to_string();
        stack.add_named(&page, Some(&name));
        if steps.len() > 1 {
            let b = gtk4::ToggleButton::with_label(&(index + 1).to_string());
            b.set_tooltip_text(Some(field(step, "action")));
            b.set_group(first.as_ref());
            if first.is_none() {
                first = Some(b.clone());
            }
            let stack = stack.clone();
            b.connect_toggled(move |b| {
                if b.is_active() {
                    stack.set_visible_child_name(&name);
                }
            });
            // Lead with the result. Earlier steps are available without
            // changing the answer or marking a review as complete.
            if index + 1 == steps.len() {
                b.set_active(true);
            }
            controls.append(&b);
        }
    }
    panel.append(&stack);
    if steps.len() > 1 {
        controls.prepend(&gtk4::Label::new(Some(tr!("手順", "Step"))));
        controls.add_css_class("steps");
        panel.append(&controls);
    }
    parent.append(&panel);
}

pub(super) fn overview(p: &Panel, s: &Value, page: usize) {
    let tasks = items(&s["tasks"]);
    let count = |key: &str| tasks.iter().filter(|t| t["status"] == key).count();
    let waiting = tasks
        .iter()
        .filter(|t| {
            t["status"] == "active"
                && matches!(
                    field(&t["attempt"], "agent_state"),
                    "waiting_question" | "waiting_permission"
                )
        })
        .count();
    let (head, note) = if page == 1 {
        let head = tr_format!(
            "稼働 {}件　うち回答待ち {}件",
            "Active: {} · Waiting: {}",
            count("active"),
            waiting
        );
        let note = tr_format!(
            "順番待ち {}件　要確認 {}件　完了 {}件",
            "Queued: {} · Check: {} · Done: {}",
            count("queued"),
            count("needs_attention"),
            count("done")
        );
        (head, note)
    } else {
        let n = s["workflow"]["unchecked"].as_u64().unwrap_or_default();
        let head = if n == 0 {
            tr!("未確認の報告はありません", "No unreviewed reports").into()
        } else {
            tr_format!("確認する報告が{n}件あります", "Reports to review: {n}")
        };
        let note = if n > 0 {
            tr!(
                "期待した結果と完了報告を照らし合わせてください。",
                "Compare the report with the expected result."
            )
        } else if count("active") > 0 {
            tr!(
                "作業が完了すると報告が届きます。",
                "Reports arrive when tasks finish."
            )
        } else {
            tr!(
                "確認した報告は引き継ぎに残ります。",
                "Reviewed reports remain in Handoff."
            )
        };
        (head, note.to_owned())
    };
    super::layout::summary(p, &head, &note);
}
pub(super) fn related<'a>(s: &'a Value, row: &Value) -> Vec<&'a Value> {
    items(&s["tasks"])
        .iter()
        .filter(|t| {
            t["task_id"] == row["task_id"]
                || (row["decision_id"].is_string() && row["decision_id"] == t["decision_id"])
        })
        .collect()
}

fn elapsed(t: &Value, now: i64) -> Option<i64> {
    let start = t["attempt"]["started_at"].as_i64()?;
    let end = t["attempt"]["ended_at"]
        .as_i64()
        .or_else(|| match field(t, "status") {
            "active" | "cancelling" => Some(now),
            "done" | "failed" | "cancelled" => t["updated_at"].as_i64(),
            _ => None,
        })?;
    Some(end.saturating_sub(start).max(0))
}

pub(super) fn work(p: &Panel, s: &Value, row: &Value) {
    let a = &row["attempt"];
    let worker = items(&s["workers"])
        .iter()
        .find(|w| w["worker_id"] == row["worker_id"]);
    let owner = worker.map_or_else(
        || tr!("未割り当て", "Unassigned").to_owned(),
        |w| {
            let name = field(w, "title");
            Provider::worker(w, s)
                .map_or_else(|| name.into(), |v| format!("{name}　/　{}", v.label()))
        },
    );
    let facts = Panel::new(Vertical, 6);
    facts.add_css_class("facts");
    let keys = gtk4::SizeGroup::new(gtk4::SizeGroupMode::Horizontal);
    let pair = |p: &Panel, key: &str, value: &str| pair(&keys, p, key, value);
    pair(&facts, tr!("担当", "Worker"), &owner);
    pair(&facts, tr!("選んだ仕様", "Selection"), field(row, "choice"));
    pair(&facts, tr!("確認する点", "Check"), field(row, "expected"));
    p.append(&facts);
    let now = now_unix();
    let tasks = related(s, row);
    let longest = tasks
        .iter()
        .filter_map(|t| elapsed(t, now))
        .max()
        .unwrap_or(0);
    if tasks.iter().any(|t| elapsed(t, now).is_some()) {
        label(p, tr!("作業時間", "Time spent"), "heading");
        label(
            p,
            tr!(
                "直近の実行で回答待ちを含めて経過した時間です。棒の長さは最長の作業を基準にしています。",
                "Latest run including wait time. The longest task sets the scale."
            ),
            "brief-note",
        );
        let chart = Panel::new(Vertical, 7);
        chart.add_css_class("comparison");
        let states = gtk4::SizeGroup::new(gtk4::SizeGroupMode::Horizontal);
        let durations = gtk4::SizeGroup::new(gtk4::SizeGroupMode::Horizontal);
        for task in tasks {
            let seconds = elapsed(task, now);
            let duration = seconds.map_or_else(String::new, |n| {
                tr_format!("{}分{:02}秒", "{}m {:02}s", n / 60, n % 60)
            });
            let line = Panel::new(Horizontal, 8);
            let title = gtk4::Label::new(Some(field(task, "title")));
            title.set_xalign(0.);
            title.set_hexpand(true);
            title.set_ellipsize(gtk4::pango::EllipsizeMode::End);
            line.append(&title);
            for (text, group) in [(status(task), &states), (duration.as_str(), &durations)] {
                let value = gtk4::Label::new(Some(text));
                value.set_xalign(1.);
                value.add_css_class("brief-note");
                group.add_widget(&value);
                line.append(&value);
            }
            chart.append(&line);
            let bar = gtk4::ProgressBar::new();
            bar.add_css_class("elapsed");
            if task["status"] == "done" {
                bar.add_css_class("complete");
            }
            let as_seconds = |n| f64::from(u32::try_from(n).unwrap_or(u32::MAX));
            let fraction = as_seconds(seconds.unwrap_or(0)) / as_seconds(longest.max(1));
            bar.set_fraction(fraction);
            chart.append(&bar);
        }
        p.append(&chart);
    }
    label(p, tr!("作業の記録", "Task history"), "heading");
    pair(p, &time(&row["created_at"]), tr!("キューに登録", "Queued"));
    if a["started_at"].is_number() {
        pair(p, &time(&a["started_at"]), tr!("実行開始", "Started"));
    }
    for answer in items(&s["workflow"]["answers"])
        .iter()
        .rev()
        .filter(|r| r["attempt_id"].is_string() && r["attempt_id"] == a["attempt_id"])
    {
        pair(
            p,
            &time(&answer["answered_at"]),
            &format!("{}　→　{}", field(answer, "summary"), field(answer, "text")),
        );
        for (key, text) in [
            ("received_at", tr!("回答を受取", "Answer received")),
            ("resumed_at", tr!("作業再開を確認", "Work resumed")),
        ] {
            if answer[key].is_number() {
                pair(p, &time(&answer[key]), text);
            }
        }
        if answer["received_at"].is_null() {
            label(p, &receipt(answer), "brief-note");
        }
    }
    if matches!(field(row, "status"), "done" | "failed" | "cancelled") {
        pair(p, &time(&row["updated_at"]), status(row));
    }
}

pub(super) fn review(p: &Panel, row: &Value) {
    let expected = field(row, "expected").trim();
    let summary = field(row, "summary");
    let planned = !items(&row["expected_preview"]).is_empty();
    let observed = !items(&row["reported_preview"]).is_empty();
    if !expected.is_empty() {
        label(p, tr!("選んだ案の期待結果", "Expected result"), "heading");
        label(p, expected, "");
    }
    let result = super::json!({
        "summary": summary,
        "tests_run": row["tests"],
        "changed_files": row["changed"],
        "open_issues": row["issues"],
    });
    super::report::render(p, &result, &row["digest"], row["digest_pending"] == true);
    if planned || observed {
        let comparison = Panel::new(Horizontal, 12);
        comparison.set_homogeneous(true);
        for (caption, key) in [
            (tr!("期待した表示", "Expected view"), "expected_preview"),
            (
                tr!("ワーカーが確認した表示", "Observed by worker"),
                "reported_preview",
            ),
        ] {
            if items(&row[key]).is_empty() {
                continue;
            }
            let side = Panel::new(Vertical, 7);
            label(&side, caption, "heading");
            preview(&side, &row[key]);
            comparison.append(&side);
        }
        p.append(&comparison);
        if !observed {
            label(
                p,
                tr!("実際の表示例は未報告です。", "No observed view reported."),
                "brief-note",
            );
        }
    }
    section(p, tr!("テスト", "Tests"), &row["tests"]);
    section(p, tr!("未解決", "Open issues"), &row["issues"]);
    section(p, tr!("変更", "Changes"), &row["changed"]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn elapsed_uses_latest_attempt_and_stops_at_exit() {
        assert_eq!(elapsed(&json!({"status":"queued"}), 99), None);
        let mut t = json!({"status":"active","attempt":{"started_at":40}});
        assert_eq!(elapsed(&t, 99), Some(59));
        t["attempt"]["ended_at"] = json!(60);
        assert_eq!(elapsed(&t, 99), Some(20));
    }
    #[test]
    fn unrelated_tasks_never_share_a_chart() {
        let s = json!({"tasks":[{"task_id":"a"},{"task_id":"b"},{"task_id":"c","decision_id":"x"},{"task_id":"d","decision_id":"x"}]});
        assert_eq!(related(&s, &s["tasks"][0]).len(), 1);
        assert_eq!(related(&s, &s["tasks"][2]).len(), 2);
    }
}
