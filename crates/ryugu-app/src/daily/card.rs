//! A question and its optional supporting information, rendered as plain text.
use super::{
    Panel, Rc, Ui, Value, Vertical, action, action_in, briefing, button, field, items, json, label,
    section, select_row, set_status, submit, time, update_detail,
};
use gtk4::prelude::*;

fn expandable(p: &Panel, title: &str) -> Panel {
    let exp = gtk4::Expander::new(Some(title));
    let body = Panel::new(Vertical, 4);
    body.set_margin_start(16);
    body.set_margin_top(5);
    exp.set_child(Some(&body));
    p.append(&exp);
    body
}

// The same immutable choice controls the visible label, consequence and
// submitted answer. Never infer a recommendation by matching free text.
fn compare(ui: &Rc<Ui>, row: &Value, base: &Value) {
    let q = &row["payload"];
    let p = &ui.daily.detail;
    let plan = row["kind"] == "decision";
    let count = items(&q["work"]).len();
    for (pair_index, pair) in items(&q["choices"]).chunks(2).enumerate() {
        let columns = Panel::new(gtk4::Orientation::Horizontal, 6);
        columns.set_homogeneous(true);
        columns.set_vexpand(false);
        for (offset, choice) in pair.iter().enumerate() {
            let card = Panel::new(Vertical, 5);
            card.add_css_class("comparison");
            let name = field(choice, "label");
            label(&card, name, "heading");
            let effect = Panel::new(Vertical, 0);
            effect.set_vexpand(true);
            label(&effect, field(choice, "expected"), "");
            card.append(&effect);
            let mut args = base.clone();
            if plan {
                args["choice"] = json!(pair_index * 2 + offset);
                action_in(
                    ui,
                    &card,
                    &format!("{name} で{count}件を登録"),
                    "decide_plan",
                    args,
                );
            } else {
                args["answer"] = json!({"text":name});
                action_in(ui, &card, &format!("{name} と回答"), "answer_inbox", args);
            }
            columns.append(&card);
        }
        p.append(&columns);
    }
}
fn explain(p: &Panel, q: &Value) {
    let data = &q["explanation"];
    if let Some(why) = data["why_now"].as_str() {
        label(p, &format!("今決める理由　{why}"), "brief-head");
    }
    label(p, field(q, "decision_needed"), "heading");
    label(p, &format!("提案　{}", field(q, "recommendation")), "");
    label(p, &format!("影響　{}", field(q, "impact")), "brief-note");
    if let Some(example) = data["example"].as_str() {
        label(&expandable(p, "具体例で見る"), example, "");
    }
    if data["before"].is_string() && data["after"].is_string() {
        let diagram = expandable(p, "図で見る　変更前と提案後");
        let flow = Panel::new(gtk4::Orientation::Horizontal, 6);
        for key in ["before", "after"] {
            let col = Panel::new(Vertical, 4);
            col.set_hexpand(true);
            col.add_css_class("comparison");
            label(
                &col,
                if key == "before" {
                    "現在"
                } else {
                    "提案後"
                },
                "brief-head",
            );
            label(&col, field(data, key), "");
            flow.append(&col);
            if key == "before" {
                label(&flow, "→", "heading");
            }
        }
        diagram.append(&flow);
    }
    let more = expandable(
        p,
        if data["agreement"].is_string() {
            "背景と前回の合意"
        } else {
            "背景を詳しく見る"
        },
    );
    label(&more, field(q, "background"), "");
    section(&more, "前回の合意", &data["agreement"]);
}
pub(super) fn question(ui: &Rc<Ui>, row: &Value) {
    let p = &ui.daily.detail;
    let q = &row["payload"];
    label(p, field(q, "summary"), "title-3");
    if row["remind_at"].is_number() {
        label(
            p,
            &format!("保留中　{} に再通知", time(&row["remind_at"])),
            "dim-label",
        );
    }
    if matches!(
        field(row, "kind"),
        "decision" | "question" | "reception_question"
    ) {
        explain(p, q);
    } else if row["kind"] != "todo" {
        for (name, key) in [
            ("確認する操作", "decision_needed"),
            ("背景", "background"),
            ("影響", "impact"),
            ("提案", "recommendation"),
        ] {
            section(p, name, &q[key]);
        }
    }
    let base = json!({"request_id":row["request_id"],"expected_revision":row["revision"]});
    if row["kind"] == "decision" {
        let n = items(&q["work"]).len();
        label(
            p,
            &format!(
                "選択すると {n} 件を登録　{}　{}",
                field(q, "host"),
                q["repo_path"].as_str().unwrap_or("リポジトリなし")
            ),
            "heading",
        );
        for task in items(&q["work"]) {
            label(
                p,
                &format!("↳ {}　{}", field(task, "title"), field(task, "brief")),
                "",
            );
        }
        compare(ui, row, &base);
        let mut args = base.clone();
        args["dismiss"] = json!(true);
        action(ui, "仕事を登録せず取り下げる", "decide_plan", args);
    } else if matches!(field(row, "kind"), "question" | "reception_question") {
        compare(ui, row, &base);
        let entry = gtk4::Entry::new();
        entry.set_placeholder_text(Some("自由に回答…"));
        let id = field(row, "request_id").to_owned();
        if let Some(draft) = ui.daily.drafts.borrow().get(&id) {
            entry.set_text(draft);
        }
        let weak = Rc::downgrade(ui);
        entry.connect_changed(move |e| {
            if let Some(ui) = weak.upgrade() {
                ui.daily
                    .drafts
                    .borrow_mut()
                    .insert(id.clone(), e.text().to_string());
            }
        });
        p.append(&entry);
        let args = base.clone();
        button(ui, p, "回答を送る", true, move |ui| {
            let text = entry.text();
            if text.trim().is_empty() {
                entry.grab_focus();
                return;
            }
            let mut params = args.clone();
            params["answer"] = json!({"text":text.as_str()});
            params["space"] = ui.state.borrow().snapshot["space"]["space_id"].clone();
            submit(ui, "answer_inbox", params);
        });
    } else if row["kind"] == "todo" {
        let mut args = base.clone();
        args["answer"] = json!({"done":true});
        action(ui, "完了にする", "answer_inbox", args);
    } else {
        let id = field(row, "request_id").to_owned();
        button(ui, p, "INBOX で開く", true, move |ui| {
            ui.daily.toggle.set_active(false);
            ui.notebook.set_current_page(Some(0));
            ui.state.borrow_mut().selected_request = Some(id.clone());
            select_row(&ui.inbox_list, Some(&id));
            update_detail(ui);
        });
    }
    if matches!(
        field(row, "kind"),
        "question" | "decision" | "reception_question"
    ) {
        if briefing::waiting(&ui.state.borrow().snapshot, row) {
            label(p, "保留中もワーカーは実行枠を使います。", "dim-label");
        }
        let draft = format!(
            "「{}」の質問「{}」について、違いと影響を具体例で説明して。まだ回答や作業の開始はしないでください。",
            field(q, "summary"),
            field(q, "decision_needed")
        );
        button(ui, p, "Manager に聞く（下書き）", false, move |ui| {
            ui.daily.show_chat();
            if ui.chat_entry.text().is_empty() {
                ui.chat_entry.set_text(&draft);
            } else {
                set_status(ui, "入力中の下書きを残しました");
            }
            ui.chat_entry.grab_focus_without_selecting();
            ui.chat_entry.set_position(0);
        });
        if ui.state.borrow().snapshot["workflow_supported"] != true {
            return;
        }
        let mut args = base;
        let text = if row["remind_at"].is_number() {
            args["until"] = json!(0);
            "保留を解除"
        } else {
            "30分後に再通知"
        };
        action(ui, text, "set_reminder", args);
    }
}
