//! A question and its optional supporting information, rendered as plain text.
use super::{
    Panel, Rc, Ui, Value, Vertical, action, action_in, briefing, button, field, items, json, label,
    section, select_row, set_status, submit, time, update_detail,
};
use gtk4::prelude::*;

pub(super) fn expandable(p: &Panel, title: &str) -> Panel {
    let exp = gtk4::Expander::new(Some(title));
    exp.add_css_class("section");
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
    if items(&q["choices"]).iter().any(|c| c["preview"].is_array()) {
        label(p, "操作後の表示例　·　手順の番号で切り替え", "brief-note");
    }
    for (pair_index, pair) in items(&q["choices"]).chunks(2).enumerate() {
        let columns = Panel::new(gtk4::Orientation::Horizontal, 16);
        columns.set_homogeneous(true);
        columns.set_vexpand(false);
        for (offset, choice) in pair.iter().enumerate() {
            let card = Panel::new(Vertical, 5);

            let name = field(choice, "label");
            let letter = ["A", "B", "C", "D"]
                .get(pair_index * 2 + offset)
                .unwrap_or(&"–");
            let recommended = choice["recommended"] == true;
            let title = if recommended {
                format!("{letter}　{name}　·　推奨")
            } else {
                format!("{letter}　{name}")
            };
            label(
                &card,
                &title,
                if recommended { "brief-head" } else { "heading" },
            );
            super::evidence::preview(&card, &choice["preview"]);
            let effect = Panel::new(Vertical, 0);
            if !choice["preview"].is_array() {
                effect.add_css_class("comparison");
            }
            effect.set_vexpand(true);
            label(&effect, field(choice, "expected"), "");
            card.append(&effect);
            let mut args = base.clone();
            let select = if plan {
                args["choice"] = json!(pair_index * 2 + offset);
                action_in(
                    ui,
                    &card,
                    &format!("{letter} で{count}件を登録"),
                    "decide_plan",
                    args,
                )
            } else {
                args["answer"] = json!({"text":name});
                action_in(ui, &card, &format!("{letter} で回答"), "answer_inbox", args)
            };
            ui.daily.choices.borrow_mut().push(select.clone());
            select.set_tooltip_text(Some(name));
            if let Some(l) = select.child().and_downcast::<gtk4::Label>() {
                l.set_xalign(0.5);
            }
            if recommended {
                select.remove_css_class("flat");
                select.add_css_class("suggested-action");
            }
            columns.append(&card);
        }
        p.append(&columns);
    }
}
fn explain(p: &Panel, q: &Value) {
    let data = &q["explanation"];
    label(p, field(q, "decision_needed"), "title-3");
    label(p, field(q, "background"), "dim-label");
    let facts = Panel::new(Vertical, 7);
    facts.add_css_class("facts");
    let keys = gtk4::SizeGroup::new(gtk4::SizeGroupMode::Horizontal);
    for (caption, value, style) in [
        ("今決める理由", field(data, "why_now"), "dim-label"),
        ("おすすめ", field(q, "recommendation"), "brief-head"),
        ("影響", field(q, "impact"), "warning"),
    ] {
        if value.is_empty() {
            continue;
        }
        let row = Panel::new(gtk4::Orientation::Horizontal, 12);
        let key = gtk4::Label::new(Some(caption));
        keys.add_widget(&key);
        key.set_xalign(0.);
        key.set_valign(gtk4::Align::Start);
        key.add_css_class(style);
        row.append(&key);
        label(&row, value, "");
        facts.append(&row);
    }
    p.append(&facts);
}
fn context(p: &Panel, q: &Value) {
    let data = &q["explanation"];
    section(p, "前回の合意", &data["agreement"]);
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
}
pub(super) fn question(ui: &Rc<Ui>, row: &Value) {
    let p = &ui.daily.detail;
    let q = &row["payload"];
    let kind = match field(row, "kind") {
        "permission" => "権限確認",
        "todo" => "自分でやること",
        _ => "判断",
    };
    let st = ui.state.borrow();
    let owner = briefing::owner(&st.snapshot, row);
    let subject = if owner.is_empty() {
        field(q, "summary")
    } else {
        owner
    };
    super::layout::bar(
        p,
        &format!("{kind}    /    {subject}"),
        &time(&row["created_at"]),
    );
    if !matches!(
        field(row, "kind"),
        "question" | "reception_question" | "decision"
    ) {
        label(p, field(q, "summary"), "title-3");
    }
    if row["remind_at"].is_number() {
        label(
            p,
            &format!("保留中　{} に保留を解除", time(&row["remind_at"])),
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
        let work = expandable(p, "登録する作業と依頼内容");
        for task in items(&q["work"]) {
            label(
                &work,
                &format!("↳ {}　{}", field(task, "title"), field(task, "brief")),
                "",
            );
        }
        compare(ui, row, &base);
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
        let input = entry.clone();
        let recommended = ui
            .daily
            .choices
            .borrow()
            .iter()
            .any(|b| b.has_css_class("suggested-action"));
        let send = button(ui, p, "この質問に回答", false, move |ui| {
            let entry = &input;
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
        let update = move |entry: &gtk4::Entry| {
            let ready = !entry.text().trim().is_empty();
            send.set_sensitive(ready);
            if ready && !recommended {
                send.add_css_class("suggested-action");
            } else {
                send.remove_css_class("suggested-action");
            }
        };
        update(&entry);
        entry.connect_changed(update);
        batch(ui, row, &entry);
    } else if row["kind"] == "permission" {
        label(
            p,
            "この依頼だけに適用します。操作と対象を確認してください。",
            "warning",
        );
        for (decision, title) in [("deny", "拒否する"), ("allow", "今回の操作を許可する")]
        {
            let mut args = base.clone();
            args["answer"] = json!({"decision":decision});
            action(ui, title, "answer_inbox", args);
        }
    } else if row["kind"] == "todo" {
        let mut args = base.clone();
        args["answer"] = json!({"done":true});
        let slot = super::action_group(p);
        action_in(ui, &slot(), "完了にする", "answer_inbox", args);
        if st.snapshot["todo_reminders_supported"] == true {
            super::reminder::append(ui, &slot(), row, base.clone());
        }
    } else {
        let id = field(row, "request_id").to_owned();
        button(ui, p, "INBOX で開く", true, move |ui| {
            ui.daily.show_tools();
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
        let slot = super::action_group(p);
        if st.snapshot["workflow_supported"] == true {
            super::reminder::append(ui, &slot(), row, base.clone());
        }
        button(ui, &slot(), "Manager に聞く", false, move |ui| {
            super::draft(ui, &draft);
        })
        .add_css_class("utility");
        if row["kind"] == "decision" {
            let mut args = base;
            args["dismiss"] = json!(true);
            action_in(ui, &slot(), "登録せず取り下げる", "decide_plan", args)
                .add_css_class("utility");
        }
        original(p, &st.snapshot, row);
        context(p, q);
    }
}

pub(super) fn original(p: &Panel, s: &Value, row: &Value) {
    if let Some(id) = row["task_id"].as_str()
        && let Some(task) = items(&s["tasks"]).iter().find(|t| t["task_id"] == id)
        && !field(task, "brief").trim().is_empty()
    {
        label(&expandable(p, "元の依頼"), field(task, "brief"), "");
    }
}

fn batch(ui: &Rc<Ui>, row: &Value, entry: &gtk4::Entry) {
    let st = ui.state.borrow();
    let candidates = briefing::recipients(&st.snapshot, row);
    if candidates.is_empty() {
        return;
    }
    let space = st.snapshot["space"]["space_id"].clone();
    let body = expandable(&ui.daily.detail, "同じ回答をほかの作業にも送る");
    label(
        &body,
        "上の自由回答を共有します。同じ判断で進められる質問だけを追加してください。",
        "brief-note",
    );
    let target = |r: &Value| json!({"request_id":r["request_id"],"attempt_id":r["attempt_id"],"expected_revision":r["revision"]});
    let first = target(row);
    let send = gtk4::Button::with_label("追加の質問を選択");
    super::compact_action(&send);
    send.set_sensitive(false);
    let count = Rc::new(std::cell::Cell::new(1usize));
    let mut checks = vec![];
    for candidate in candidates {
        let r = &candidate["row"];
        let q = &r["payload"];
        let choice = gtk4::CheckButton::new();
        let name = gtk4::Label::new(Some(&format!(
            "{}　{}",
            field(&candidate, "title"),
            field(q, "summary")
        )));
        name.set_wrap(true);
        name.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
        name.set_xalign(0.);
        choice.set_child(Some(&name));
        body.append(&choice);
        label(&body, field(q, "decision_needed"), "");
        let more = expandable(&body, "影響と背景");
        section(&more, "影響", &q["impact"]);
        section(&more, "背景", &q["background"]);
        section(&more, "提案", &q["recommendation"]);
        let n = count.clone();
        let btn = send.downgrade();
        choice.connect_toggled(move |c| {
            let Some(btn) = btn.upgrade() else {
                return;
            };
            let total = if c.is_active() {
                n.get() + 1
            } else {
                n.get() - 1
            };
            n.set(total);
            btn.set_sensitive((2..=8).contains(&total));
            btn.set_label(&match total {
                1 => "追加の質問を選択".into(),
                2..=8 => format!("この質問を含む{total}件に回答"),
                _ => "一度に8件まで選べます".into(),
            });
        });
        checks.push((choice, target(r)));
    }
    let input = entry.clone();
    let weak = Rc::downgrade(ui);
    send.connect_clicked(move |_| {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        let text = input.text();
        if text.trim().is_empty() {
            input.grab_focus();
            set_status(&ui, "上の自由回答に共通の回答を入力してください。");
            return;
        }
        let mut targets = vec![&first];
        targets.extend(checks.iter().filter(|(c, _)| c.is_active()).map(|(_, t)| t));
        submit(
            &ui,
            "answer_questions",
            json!({"space":space,"targets":targets,"text":text.as_str()}),
        );
    });
    body.append(&send);
}
