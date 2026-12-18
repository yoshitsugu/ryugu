//! A personal TODO: Markdown preview of its detail, and an editor whose
//! draft outlives redraws and space switches.
use super::{
    Panel, Rc, Ui, Value, Vertical, action_in, button, field, items, json, label, redraw,
    submit_then,
};
use gtk4::prelude::*;

/// Unsaved edits to one TODO. `revision` is the revision the edit
/// started from, so a save after someone else changed the TODO is
/// rejected instead of overwriting their change.
pub(super) struct Draft {
    pub space: Value,
    revision: Value,
    title: String,
    body: String,
    priority: String,
    waiting: bool,
}

impl Draft {
    fn of(space: &Value, row: &Value) -> Self {
        let q = &row["payload"];
        Self {
            space: space.clone(),
            revision: row["revision"].clone(),
            title: field(q, "summary").to_owned(),
            body: field(q, "body").to_owned(),
            priority: field(q, "priority").to_owned(),
            waiting: q["state"] == "waiting",
        }
    }

    /// Only the fields that differ, so history names what changed.
    fn changes(&self, row: &Value) -> serde_json::Map<String, Value> {
        let saved = Self::of(&self.space, row);
        let mut fields = serde_json::Map::new();
        let optional = |text: &str| {
            if text.is_empty() {
                Value::Null
            } else {
                json!(text)
            }
        };
        if self.title.trim() != saved.title {
            fields.insert("title".into(), json!(self.title.trim()));
        }
        if self.body != saved.body {
            fields.insert("body".into(), optional(&self.body));
        }
        if self.priority != saved.priority {
            fields.insert("priority".into(), optional(&self.priority));
        }
        if self.waiting != saved.waiting {
            let state = if self.waiting { "waiting" } else { "todo" };
            fields.insert("state".into(), json!(state));
        }
        fields
    }
}

fn edit(ui: &Rc<Ui>, id: &str, change: impl FnOnce(&mut Draft)) {
    if let Some(draft) = ui.daily.todo_edits.borrow_mut().get_mut(id) {
        change(draft);
    }
}

pub(super) fn detail(ui: &Rc<Ui>, row: &Value, base: &Value) {
    let id = field(row, "request_id");
    if ui.daily.todo_edits.borrow().contains_key(id) {
        editor(ui, row, id);
    } else {
        preview(ui, row, base, id);
    }
}

fn preview(ui: &Rc<Ui>, row: &Value, base: &Value, id: &str) {
    let p = &ui.daily.detail;
    let q = &row["payload"];
    let st = ui.state.borrow();
    let mut meta = vec![];
    if let Some(priority) = q["priority"].as_str() {
        meta.push(tr_format!("優先度 {priority}", "Priority {priority}"));
    }
    if q["state"] == "waiting" {
        meta.push(tr!("返事待ち", "Waiting for a reply").to_owned());
    }
    label(p, &meta.join("　·　"), "brief-note");
    if let Some(body) = q["body"].as_str() {
        let text = crate::markdown::label(body);
        text.add_css_class("todo-body");
        p.append(&text);
    }
    let links = items(&q["links"])
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>();
    if !links.is_empty() {
        let block = Panel::new(Vertical, 4);
        block.add_css_class("section");
        label(&block, tr!("関連リンク", "Links"), "brief-note");
        block.append(&crate::markdown::links(&links));
        p.append(&block);
    }

    let tasks = items(&st.snapshot["tasks"])
        .iter()
        .filter(|task| items(&q["task_ids"]).contains(&task["task_id"]))
        .collect::<Vec<_>>();
    if !tasks.is_empty() {
        label(p, tr!("依頼した作業", "Requested work"), "brief-note");
        for task in tasks {
            let title = format!("{}　{}", super::status(task), field(task, "title"));
            super::jump(ui, p, &title, 1, &task["task_id"]);
        }
    }

    let slot = super::action_group(p);
    let mut done = base.clone();
    done["answer"] = json!({"done":true});
    action_in(
        ui,
        &slot(),
        tr!("完了にする", "Mark done"),
        "answer_inbox",
        done,
    );
    if st.snapshot["todo_reminders_supported"] == true {
        super::reminder::append(ui, &slot(), row, base.clone());
    }
    if st.snapshot["todo_edit_supported"] == true {
        let draft_id = id.to_owned();
        let space = st.snapshot["space"]["space_id"].clone();
        let source = row.clone();
        button(ui, &slot(), tr!("編集", "Edit"), false, move |ui| {
            ui.daily
                .todo_edits
                .borrow_mut()
                .insert(draft_id.clone(), Draft::of(&space, &source));
            redraw(ui);
        })
        .add_css_class("utility");
        let mut cancel = base.clone();
        cancel["answer"] = json!({"outcome":"canceled"});
        action_in(
            ui,
            &slot(),
            tr!("やらないことにする", "Cancel TODO"),
            "answer_inbox",
            cancel,
        )
        .add_css_class("utility");
    }
}

fn editor(ui: &Rc<Ui>, row: &Value, id: &str) {
    let p = &ui.daily.detail;
    let edits = ui.daily.todo_edits.borrow();
    let Some(draft) = edits.get(id) else { return };
    let stale = draft.revision != row["revision"];
    if stale {
        label(
            p,
            tr!(
                "編集中にほかで更新されました。このままでは保存できません。残したい内容をコピーしてから最新を読み込んでください。",
                "This TODO changed elsewhere while you were editing, so it cannot be saved. Copy what you want to keep, then load the latest."
            ),
            "warning",
        );
    }

    let title = gtk4::Entry::new();
    title.set_text(&draft.title);
    title.set_placeholder_text(Some(tr!("タイトル", "Title")));
    p.append(&title);

    let options = Panel::new(gtk4::Orientation::Horizontal, 12);
    let priority_names = [tr!("優先度なし", "No priority"), "A", "B", "C"];
    let priority = gtk4::DropDown::from_strings(&priority_names);
    priority.set_selected(match draft.priority.as_str() {
        "A" => 1,
        "B" => 2,
        "C" => 3,
        _ => 0,
    });
    options.append(&priority);
    let waiting = gtk4::CheckButton::with_label(tr!("返事待ち", "Waiting for a reply"));
    waiting.set_active(draft.waiting);
    options.append(&waiting);
    p.append(&options);

    let body = gtk4::TextView::new();
    body.set_wrap_mode(gtk4::WrapMode::WordChar);
    body.set_top_margin(6);
    body.set_bottom_margin(6);
    body.set_left_margin(8);
    body.set_right_margin(8);
    body.buffer().set_text(&draft.body);
    let scroll = gtk4::ScrolledWindow::builder()
        .child(&body)
        .min_content_height(260)
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .build();
    scroll.add_css_class("text-area");
    p.append(&scroll);
    label(
        p,
        tr!(
            "Markdown で書けます(見出し・箇条書き・チェックボックス・リンク・コード)。",
            "Markdown: headings, lists, checkboxes, links, and code."
        ),
        "brief-note",
    );

    let slot = super::action_group(p);
    let save_id = id.to_owned();
    let source = row.clone();
    let save = button(ui, &slot(), tr!("保存", "Save"), true, move |ui| {
        let (fields, revision, space) = {
            let edits = ui.daily.todo_edits.borrow();
            let Some(draft) = edits.get(&save_id) else {
                return;
            };
            (
                draft.changes(&source),
                draft.revision.clone(),
                draft.space.clone(),
            )
        };
        let id = save_id.clone();
        let close = move |ui: &Rc<Ui>| {
            ui.daily.todo_edits.borrow_mut().remove(&id);
            redraw(ui);
        };
        if fields.is_empty() {
            close(ui);
            return;
        }
        submit_then(
            ui,
            "update_todo",
            json!({"request_id":save_id,"expected_revision":revision,"fields":fields,"space":space}),
            close,
        );
    });
    save.set_sensitive(!stale && !draft.title.trim().is_empty());
    if stale {
        let reload_id = id.to_owned();
        let latest = row.clone();
        button(
            ui,
            &slot(),
            tr!("最新を読み込む", "Load latest"),
            false,
            move |ui| {
                edit(ui, &reload_id, |draft| {
                    *draft = Draft::of(&draft.space, &latest);
                });
                redraw(ui);
            },
        );
    }
    let cancel_id = id.to_owned();
    button(
        ui,
        &slot(),
        tr!("編集をやめる", "Discard edits"),
        false,
        move |ui| {
            ui.daily.todo_edits.borrow_mut().remove(&cancel_id);
            redraw(ui);
        },
    )
    .add_css_class("utility");

    let weak = Rc::downgrade(ui);
    let edit_id = id.to_owned();
    let on_change = move |change: Box<dyn FnOnce(&mut Draft)>| {
        if let Some(ui) = weak.upgrade() {
            edit(&ui, &edit_id, change);
        }
    };
    let changed = on_change.clone();
    title.connect_changed(move |entry| {
        let text = entry.text().to_string();
        save.set_sensitive(!stale && !text.trim().is_empty());
        changed(Box::new(move |draft| draft.title = text));
    });
    let changed = on_change.clone();
    priority.connect_selected_notify(move |dropdown| {
        let value = ["", "A", "B", "C"][dropdown.selected().min(3) as usize];
        changed(Box::new(move |draft| value.clone_into(&mut draft.priority)));
    });
    let changed = on_change.clone();
    waiting.connect_toggled(move |check| {
        let active = check.is_active();
        changed(Box::new(move |draft| draft.waiting = active));
    });
    body.buffer().connect_changed(move |buffer| {
        let text = buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), false)
            .to_string();
        on_change(Box::new(move |draft| draft.body = text));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_sends_only_changed_fields_and_clears_emptied_ones() {
        let row = json!({"revision":3,"payload":{
            "summary":"Call","body":"old","priority":"A","state":"waiting"}});
        let mut draft = Draft::of(&json!("space"), &row);
        assert!(draft.changes(&row).is_empty());
        draft.title = " Call back ".into();
        draft.body.clear();
        draft.priority.clear();
        draft.waiting = false;
        assert_eq!(
            Value::Object(draft.changes(&row)),
            json!({"title":"Call back","body":null,"priority":null,"state":"todo"})
        );
        let plain = json!({"revision":1,"payload":{"summary":"Call"}});
        assert!(
            Draft::of(&json!("space"), &plain)
                .changes(&plain)
                .is_empty()
        );
    }
}
