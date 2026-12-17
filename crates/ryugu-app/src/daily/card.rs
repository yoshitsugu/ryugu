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
        label(
            p,
            tr!(
                "操作後の表示例　·　手順の番号で切り替え",
                "Preview · Select a step"
            ),
            "brief-note",
        );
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
                tr_format!(
                    "{letter}　{name}　·　推奨",
                    "{letter}  {name} · Recommended"
                )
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
                    &tr_format!("{letter} で{count}件を登録", "{letter} · Queue {count}"),
                    "decide_plan",
                    args,
                )
            } else {
                args["answer"] = json!({"text":name});
                action_in(
                    ui,
                    &card,
                    &tr_format!("{letter} で回答", "Choose {letter}"),
                    "answer_inbox",
                    args,
                )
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
        (
            tr!("今決める理由", "Why now"),
            field(data, "why_now"),
            "dim-label",
        ),
        (
            tr!("おすすめ", "Suggested"),
            field(q, "recommendation"),
            "brief-head",
        ),
        (tr!("影響", "Impact"), field(q, "impact"), "warning"),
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
    section(p, tr!("前回の合意", "Prior agreement"), &data["agreement"]);
    if let Some(example) = data["example"].as_str() {
        label(&expandable(p, tr!("具体例で見る", "Example")), example, "");
    }
    if data["before"].is_string() && data["after"].is_string() {
        let diagram = expandable(
            p,
            tr!("図で見る　変更前と提案後", "Diagram: before and after"),
        );
        let flow = Panel::new(gtk4::Orientation::Horizontal, 6);
        for key in ["before", "after"] {
            let col = Panel::new(Vertical, 4);
            col.set_hexpand(true);
            col.add_css_class("comparison");
            label(
                &col,
                if key == "before" {
                    tr!("現在", "Current")
                } else {
                    tr!("提案後", "Proposed")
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
        "permission" => tr!("権限確認", "Permission"),
        "todo" => tr!("自分でやること", "Personal task"),
        _ => tr!("判断", "Decision"),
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
            &tr_format!(
                "保留中　{} に保留を解除",
                "Deferred until {}",
                time(&row["remind_at"])
            ),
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
            (tr!("確認する操作", "Action"), "decision_needed"),
            (tr!("背景", "Background"), "background"),
            (tr!("影響", "Impact"), "impact"),
            (tr!("提案", "Proposal"), "recommendation"),
        ] {
            section(p, name, &q[key]);
        }
    }
    let base = json!({"request_id":row["request_id"],"expected_revision":row["revision"]});
    if row["kind"] == "decision" {
        let n = items(&q["work"]).len();
        label(
            p,
            &tr_format!(
                "選択すると {n} 件を登録　{}　{}",
                "Queues {n} tasks · {} · {}",
                field(q, "host"),
                q["repo_path"]
                    .as_str()
                    .unwrap_or(tr!("リポジトリなし", "No repository"))
            ),
            "heading",
        );
        let work = expandable(p, tr!("登録する作業と依頼内容", "Tasks and instructions"));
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
        let entry = crate::multiline::MultilineInput::new();
        entry.set_placeholder_text(Some(tr!("自由に回答…", "Type your answer…")));
        let id = field(row, "request_id").to_owned();
        if let Some(draft) = ui.daily.drafts.borrow().get(&id) {
            entry.set_text(draft);
        }
        let weak = Rc::downgrade(ui);
        entry.connect_changed(move |e| {
            if let Some(ui) = weak.upgrade() {
                ui.daily.drafts.borrow_mut().insert(id.clone(), e.text());
            }
        });
        p.append(entry.widget());
        let args = base.clone();
        let input = entry.clone();
        let recommended = ui
            .daily
            .choices
            .borrow()
            .iter()
            .any(|b| b.has_css_class("suggested-action"));
        let send = button(
            ui,
            p,
            tr!("この質問に回答", "Send answer"),
            false,
            move |ui| {
                let entry = &input;
                let text = entry.text();
                if text.trim().is_empty() {
                    entry.grab_focus();
                    return;
                }
                let mut params = args.clone();
                params["answer"] = json!({"text":text});
                params["space"] = ui.state.borrow().snapshot["space"]["space_id"].clone();
                submit(ui, "answer_inbox", params);
            },
        );
        let send_button = send.clone();
        let update = move |entry: &crate::multiline::MultilineInput| {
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
        entry.connect_send(move || send_button.emit_clicked());
        batch(ui, row, &entry);
    } else if row["kind"] == "permission" {
        label(
            p,
            tr!(
                "この依頼だけに適用します。操作と対象を確認してください。",
                "Applies only to this request. Check the action and its target."
            ),
            "warning",
        );
        for (decision, title) in [
            ("deny", tr!("拒否する", "Deny")),
            ("allow", tr!("今回の操作を許可する", "Allow once")),
        ] {
            let mut args = base.clone();
            args["answer"] = json!({"decision":decision});
            action(ui, title, "answer_inbox", args);
        }
    } else if row["kind"] == "todo" {
        let mut args = base.clone();
        args["answer"] = json!({"done":true});
        let slot = super::action_group(p);
        action_in(
            ui,
            &slot(),
            tr!("完了にする", "Mark done"),
            "answer_inbox",
            args,
        );
        if st.snapshot["todo_reminders_supported"] == true {
            super::reminder::append(ui, &slot(), row, base.clone());
        }
    } else {
        let id = field(row, "request_id").to_owned();
        button(
            ui,
            p,
            tr!("INBOX で開く", "Open inbox"),
            true,
            move |ui| {
                ui.daily.show_tools();
                ui.notebook.set_current_page(Some(0));
                ui.state.borrow_mut().selected_request = Some(id.clone());
                select_row(&ui.inbox_list, Some(&id));
                update_detail(ui);
            },
        );
    }
    if matches!(
        field(row, "kind"),
        "question" | "decision" | "reception_question"
    ) {
        if briefing::waiting(&ui.state.borrow().snapshot, row) {
            label(
                p,
                tr!(
                    "保留中もワーカーは実行枠を使います。",
                    "Deferring this question keeps the worker slot in use."
                ),
                "dim-label",
            );
        }
        let draft = tr_format!(
            "「{}」の質問「{}」について、違いと影響を具体例で説明して。まだ回答や作業の開始はしないでください。",
            "For “{}”, explain the options and consequences of “{}” with examples. Do not answer or start work yet.",
            field(q, "summary"),
            field(q, "decision_needed")
        );
        let slot = super::action_group(p);
        if st.snapshot["workflow_supported"] == true {
            super::reminder::append(ui, &slot(), row, base.clone());
        }
        button(
            ui,
            &slot(),
            tr!("Chief に聞く", "Ask Chief"),
            false,
            move |ui| {
                super::draft(ui, &draft);
            },
        )
        .add_css_class("utility");
        if row["kind"] == "decision" {
            let mut args = base;
            args["dismiss"] = json!(true);
            action_in(
                ui,
                &slot(),
                tr!("登録せず取り下げる", "Dismiss plan"),
                "decide_plan",
                args,
            )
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
        label(
            &expandable(p, tr!("元の依頼", "Original request")),
            field(task, "brief"),
            "",
        );
    }
}

fn batch(ui: &Rc<Ui>, row: &Value, entry: &crate::multiline::MultilineInput) {
    let st = ui.state.borrow();
    let candidates = briefing::recipients(&st.snapshot, row);
    if candidates.is_empty() {
        return;
    }
    let space = st.snapshot["space"]["space_id"].clone();
    let body = expandable(
        &ui.daily.detail,
        tr!(
            "同じ回答をほかの作業にも送る",
            "Send the same answer to other tasks"
        ),
    );
    label(
        &body,
        tr!(
            "上の自由回答を共有します。同じ判断で進められる質問だけを追加してください。",
            "Only add questions that can use the same answer you typed above."
        ),
        "brief-note",
    );
    let target = |r: &Value| json!({"request_id":r["request_id"],"attempt_id":r["attempt_id"],"expected_revision":r["revision"]});
    let first = target(row);
    let send = gtk4::Button::with_label(tr!("追加の質問を選択", "Select more questions"));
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
        let more = expandable(&body, tr!("影響と背景", "Impact and background"));
        section(&more, tr!("影響", "Impact"), &q["impact"]);
        section(&more, tr!("背景", "Background"), &q["background"]);
        section(&more, tr!("提案", "Proposal"), &q["recommendation"]);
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
                1 => tr!("追加の質問を選択", "Select more questions").into(),
                2..=8 => tr_format!("この質問を含む{total}件に回答", "Answer {total} questions"),
                _ => tr!("一度に8件まで選べます", "Select up to 8").into(),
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
            set_status(
                &ui,
                tr!(
                    "上の自由回答に共通の回答を入力してください。",
                    "Type the shared answer above."
                ),
            );
            return;
        }
        let mut targets = vec![&first];
        targets.extend(checks.iter().filter(|(c, _)| c.is_active()).map(|(_, t)| t));
        submit(
            &ui,
            "answer_questions",
            json!({"space":space,"targets":targets,"text":text}),
        );
    });
    body.append(&send);
}
