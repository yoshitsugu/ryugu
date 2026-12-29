//! A personal TODO: Markdown preview of its detail, and an editor whose
//! draft outlives redraws and space switches.
use super::{
    Panel, Rc, SubmitOutcome, Ui, Value, Vertical, action_in, button, field, items, json, label,
    redraw, submit_then,
};
use gtk4::prelude::*;

const PRIORITIES: [&str; 4] = ["", "A", "B", "C"];

/// The fields the editor changes.
#[derive(Clone, PartialEq)]
struct Fields {
    title: String,
    body: String,
    priority: String,
    waiting: bool,
}

impl Fields {
    fn of(row: &Value) -> Self {
        let q = &row["payload"];
        Self {
            title: field(q, "summary").to_owned(),
            body: field(q, "body").to_owned(),
            priority: field(q, "priority").to_owned(),
            waiting: q["state"] == "waiting",
        }
    }
}

/// Unsaved edits to one TODO. `revision` and `base` are what the edit
/// started from, so a save after someone else changed these fields is
/// rejected instead of overwriting their change.
pub(super) struct Draft {
    pub space: Value,
    revision: Value,
    base: Fields,
    now: Fields,
}

impl Draft {
    fn of(space: &Value, row: &Value) -> Self {
        Self {
            space: space.clone(),
            revision: row["revision"].clone(),
            base: Fields::of(row),
            now: Fields::of(row),
        }
    }

    /// Only the fields that differ, so history names what changed.
    fn changes(&self, row: &Value) -> serde_json::Map<String, Value> {
        let saved = Fields::of(row);
        let mut fields = serde_json::Map::new();
        let optional = |text: &str| {
            if text.is_empty() {
                Value::Null
            } else {
                json!(text)
            }
        };
        if self.now.title.trim() != saved.title {
            fields.insert("title".into(), json!(self.now.title.trim()));
        }
        if self.now.body != saved.body {
            fields.insert("body".into(), optional(&self.now.body));
        }
        if self.now.priority != saved.priority {
            fields.insert("priority".into(), optional(&self.now.priority));
        }
        if self.now.waiting != saved.waiting {
            let state = if self.now.waiting { "waiting" } else { "todo" };
            fields.insert("state".into(), json!(state));
        }
        fields
    }

    /// Follows a revision that moved without a real conflict. A snooze,
    /// a new link, or a task link advances the revision but leaves the
    /// edited fields alone, and a save whose reply was lost shows up as
    /// the TODO already holding the draft. Returns false when the draft
    /// has nothing left to save.
    fn follow(&mut self, row: &Value) -> bool {
        if self.revision == row["revision"] {
            return true;
        }
        let latest = Fields::of(row);
        if latest == self.now {
            return false;
        }
        if latest == self.base {
            self.revision = row["revision"].clone();
        }
        true
    }
}

fn edit(ui: &Rc<Ui>, id: &str, change: impl FnOnce(&mut Draft)) {
    if let Some(draft) = ui.daily.todo_edits.borrow_mut().get_mut(id) {
        change(draft);
    }
}

pub(super) fn detail(ui: &Rc<Ui>, row: &Value, base: &Value) {
    let id = field(row, "request_id");
    let editing = {
        let mut edits = ui.daily.todo_edits.borrow_mut();
        let keep = edits.get_mut(id).map(|draft| draft.follow(row));
        if keep == Some(false) {
            edits.remove(id);
        }
        keep == Some(true)
    };
    if editing {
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
        meta.push(match q["waiting_on"]["external_id"].as_str() {
            Some(thread) => tr_format!("返事待ち（{thread}）", "Waiting for a reply ({thread})"),
            None => tr!("返事待ち", "Waiting for a reply").to_owned(),
        });
    }
    label(p, &meta.join("　·　"), "brief-note");
    let closed = row["closed"] == true;
    if closed {
        let activity = match field(q, "reopen_candidate") {
            "" => tr!(
                "閉じたあとに、元の依頼に新しい動きがありました。",
                "The original item moved again after this TODO was closed."
            )
            .to_owned(),
            text => tr_format!(
                "閉じたあとの新しい動き: {text}",
                "New activity after this TODO was closed: {text}"
            ),
        };
        label(p, &activity, "warning");
    }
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

    // Tasks are archived a day after they finish, sooner than most
    // TODOs close, so an archived one is still listed, without a jump.
    let linked = items(&q["task_ids"]);
    let of = |key: &str| {
        items(&st.snapshot[key])
            .iter()
            .filter(|task| linked.contains(&task["task_id"]))
            .collect::<Vec<_>>()
    };
    let (tasks, archived) = (of("tasks"), of("archived_tasks"));
    if !tasks.is_empty() || !archived.is_empty() {
        label(p, tr!("依頼した作業", "Requested work"), "brief-note");
        for task in tasks {
            let title = format!("{}　{}", super::status(task), field(task, "title"));
            super::jump(ui, p, &title, 1, &task["task_id"]);
        }
        for task in archived {
            let title = field(task, "title");
            let title = tr_format!("アーカイブ済み　{title}", "Archived　{title}");
            label(p, &title, "dim-label");
        }
    }

    let slot = super::action_group(p);
    if closed {
        action_in(
            ui,
            &slot(),
            tr!("再開する", "Reopen"),
            "reopen_todo",
            base.clone(),
        );
        action_in(
            ui,
            &slot(),
            tr!("閉じたままにする", "Keep closed"),
            "dismiss_reopen_candidate",
            base.clone(),
        )
        .add_css_class("utility");
        return;
    }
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
    // Copied out so no borrow is held while widgets are built: a
    // signal that fires during construction may update the draft.
    let (stale, draft) = {
        let edits = ui.daily.todo_edits.borrow();
        let Some(draft) = edits.get(id) else { return };
        (draft.revision != row["revision"], draft.now.clone())
    };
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
    let selected = PRIORITIES.iter().position(|p| *p == draft.priority);
    priority.set_selected(selected.and_then(|i| u32::try_from(i).ok()).unwrap_or(0));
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
        let (fields, revision, space, sent_now) = {
            let edits = ui.daily.todo_edits.borrow();
            let Some(draft) = edits.get(&save_id) else {
                return;
            };
            (
                draft.changes(&source),
                draft.revision.clone(),
                draft.space.clone(),
                draft.now.clone(),
            )
        };
        let id = save_id.clone();
        if fields.is_empty() {
            ui.daily.todo_edits.borrow_mut().remove(&id);
            redraw(ui);
            return;
        }
        let submitted_revision = revision.clone();
        let ui_weak = Rc::downgrade(ui);
        submit_then(
            ui,
            "update_todo",
            json!({"request_id":save_id,"expected_revision":revision,"fields":fields,"space":space}),
            move |outcome| {
                if outcome != SubmitOutcome::Taken {
                    return;
                }
                if let Some(ui) = ui_weak.upgrade() {
                    let unchanged = ui
                        .daily
                        .todo_edits
                        .borrow()
                        .get(&id)
                        .is_some_and(|d| d.revision == submitted_revision && d.now == sent_now);
                    if unchanged {
                        ui.daily.todo_edits.borrow_mut().remove(&id);
                        redraw(&ui);
                    }
                }
            },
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
        changed(Box::new(move |draft| draft.now.title = text));
    });
    let changed = on_change.clone();
    priority.connect_selected_notify(move |dropdown| {
        if let Some(&value) = PRIORITIES.get(dropdown.selected() as usize) {
            changed(Box::new(move |draft| {
                value.clone_into(&mut draft.now.priority);
            }));
        }
    });
    let changed = on_change.clone();
    waiting.connect_toggled(move |check| {
        let active = check.is_active();
        changed(Box::new(move |draft| draft.now.waiting = active));
    });
    body.buffer().connect_changed(move |buffer| {
        let text = buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), false)
            .to_string();
        on_change(Box::new(move |draft| draft.now.body = text));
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
        draft.now.title = " Call back ".into();
        draft.now.body.clear();
        draft.now.priority.clear();
        draft.now.waiting = false;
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

    #[test]
    fn a_moved_revision_conflicts_only_when_edited_fields_changed() {
        let row = |revision: i64, body: &str, links: Value| json!({"revision":revision,"payload":{"summary":"Call","body":body,"links":links}});
        let mut draft = Draft::of(&json!("space"), &row(1, "old", json!([])));
        draft.now.body = "mine".into();

        // A link added elsewhere: keep editing on the new revision.
        assert!(draft.follow(&row(2, "old", json!(["https://example.com"]))));
        assert_eq!(draft.revision, json!(2));
        // The body changed elsewhere: a conflict, the revision stays.
        assert!(draft.follow(&row(3, "theirs", json!([]))));
        assert_eq!(draft.revision, json!(2));
        // The TODO already holds the draft, as after a lost reply.
        assert!(!draft.follow(&row(4, "mine", json!([]))));
    }
}
