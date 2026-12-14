//! The daily view reads the same space snapshot as the operator console.
//! Buttons bind the revision that was displayed, even while polling.
use super::{
    MUTATION_TIMEOUT, Rc, RefCell, Ui, Value, adw, attention, call_async, force_refresh, glib,
    json, mark_request_error, mark_selected_seen, now_unix, select_row, select_task, set_status,
    spaces, update_detail,
};
use gtk4::prelude::*;
use gtk4::{Box as Panel, Orientation::Vertical};

const PAGES: [&str; 4] = ["今日", "作業状況", "レビュー", "引き継ぎ"];
pub(super) struct Daily {
    pub stack: gtk4::Stack,
    pub toggle: gtk4::ToggleButton,
    nav: Panel,
    list: Panel,
    detail: Panel,
    page: std::cell::Cell<usize>,
    selected: RefCell<String>,
    rendered: RefCell<Value>,
    detail_key: RefCell<Value>,
    pending: std::cell::Cell<bool>,
    drafts: RefCell<std::collections::HashMap<String, String>>,
}
fn panel(parent: &Panel, width: i32) -> Panel {
    let content = Panel::new(Vertical, 8);
    for edge in ["margin-top", "margin-bottom", "margin-start", "margin-end"] {
        content.set_property(edge, 14i32);
    }
    let scroll = gtk4::ScrolledWindow::builder()
        .child(&content)
        .width_request(width)
        .hexpand(width == 0)
        .vexpand(true)
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .build();
    parent.append(&scroll);
    content
}
fn empty(p: &Panel) {
    while let Some(child) = p.first_child() {
        p.remove(&child);
    }
}
impl Daily {
    pub fn new(console: &gtk4::Paned, header: &adw::HeaderBar) -> Self {
        let toggle = gtk4::ToggleButton::with_label("今日");
        header.pack_start(&toggle);
        let stack = gtk4::Stack::new();
        stack.set_hexpand(true);
        stack.set_vexpand(true);
        stack.add_named(console, Some("console"));
        let row = Panel::new(gtk4::Orientation::Horizontal, 0);
        stack.add_named(&row, Some("daily"));
        let nav = panel(&row, 185);
        row.append(&gtk4::Separator::new(Vertical));
        let list = panel(&row, 300);
        row.append(&gtk4::Separator::new(Vertical));
        let detail = panel(&row, 0);
        Self {
            stack,
            toggle,
            nav,
            list,
            detail,
            page: std::cell::Cell::default(),
            selected: RefCell::default(),
            rendered: RefCell::default(),
            detail_key: RefCell::default(),
            pending: std::cell::Cell::new(false),
            drafts: RefCell::default(),
        }
    }
    pub fn visible(&self) -> bool {
        self.toggle.is_active()
    }
    pub fn clear(&self) {
        for p in [&self.nav, &self.list, &self.detail] {
            empty(p);
        }
        self.selected.borrow_mut().clear();
        self.rendered.replace(Value::Null);
        self.detail_key.replace(Value::Null);
        self.pending.set(false);
        self.detail.set_sensitive(true);
        self.drafts.borrow_mut().clear();
    }
}
pub fn connect(ui: &Rc<Ui>) {
    let weak = Rc::downgrade(ui);
    ui.daily.toggle.connect_toggled(move |btn| {
        let Some(ui) = weak.upgrade() else { return };
        if btn.is_active() {
            ui.daily.stack.set_visible_child_name("daily");
            let st = ui.state.borrow();
            if let Some(item) =
                attention::shown_request(&st.snapshot, st.selected_request.as_deref())
                && item["kind"] == "decision"
            {
                ui.daily.page.set(0);
                ui.daily.selected.replace(field(item, "request_id").into());
            }
            drop(st);
            refresh(&ui);
            force_refresh(&ui);
        } else {
            ui.daily.stack.set_visible_child_name("console");
            mark_selected_seen(&ui);
            spaces::mark_read_if_shown(&ui);
        }
    });
}
fn field<'a>(item: &'a Value, key: &str) -> &'a str {
    item[key].as_str().unwrap_or("")
}
fn items(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}
fn label(p: &Panel, text: &str, style: &str) {
    if text.is_empty() {
        return;
    }
    let l = gtk4::Label::new(Some(text));
    l.set_xalign(0.);
    l.set_wrap(true);
    l.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
    l.set_selectable(true);
    if !style.is_empty() {
        l.add_css_class(style);
    }
    p.append(&l);
}
fn section(p: &Panel, name: &str, v: &Value) {
    let text = if v.is_array() {
        items(v)
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        v.as_str().unwrap_or("").into()
    };
    if !text.is_empty() {
        label(p, name, "dim-label");
        label(p, &text, "");
    }
}
fn button(ui: &Rc<Ui>, p: &Panel, text: &str, active: bool, action: impl Fn(&Rc<Ui>) + 'static) {
    let b = gtk4::Button::new();
    let l = gtk4::Label::new(Some(text));
    l.set_wrap(true);
    l.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
    l.set_xalign(0.);
    l.set_max_width_chars(32);
    b.set_child(Some(&l));
    b.add_css_class(if active { "suggested-action" } else { "flat" });
    let weak = Rc::downgrade(ui);
    b.connect_clicked(move |_| {
        if let Some(ui) = weak.upgrade() {
            action(&ui);
        }
    });
    p.append(&b);
}
fn action(ui: &Rc<Ui>, text: &str, method: &'static str, mut args: Value) {
    args["space"] = ui.state.borrow().snapshot["space"]["space_id"].clone();
    button(ui, &ui.daily.detail, text, false, move |ui| {
        let mut params = args.clone();
        if method == "set_reminder" && params["until"].is_null() {
            params["until"] = json!(now_unix() + 1800);
        }
        submit(ui, method, params);
    });
}

fn submit(ui: &Rc<Ui>, method: &str, params: Value) {
    if ui.daily.pending.replace(true) {
        return;
    }
    ui.daily.toggle.grab_focus();
    ui.daily.detail.set_sensitive(false);
    let space = ui.state.borrow().space.clone();
    let target = Rc::clone(ui);
    call_async(ui, method, params, MUTATION_TIMEOUT, move |result| {
        if target.state.borrow().space != space {
            return;
        }
        target.daily.pending.set(false);
        target.daily.detail.set_sensitive(true);
        match result {
            Ok(_) => set_status(&target, "保存しました"),
            Err(e) => {
                mark_request_error(&target, &e);
                set_status(&target, &format!("保存結果を再確認します　{e}"));
            }
        }
        force_refresh(&target);
    });
}
fn receipt(a: &Value) -> String {
    if let Some(n) = a["queued"].as_u64() {
        return if n == 0 {
            "取り下げ".into()
        } else {
            format!("{n}件を登録済み")
        };
    }
    if a["completed"] == true {
        return "完了報告を受信".into();
    }
    if a["resumed_at"].is_number() {
        "作業再開を確認"
    } else if a["received_at"].is_number() {
        "ワーカーが受取済み"
    } else {
        "回答を保存済み"
    }
    .into()
}
fn status(v: &Value) -> &str {
    match field(v, "status") {
        "queued" => "順番待ち",
        "active" => match field(&v["attempt"], "agent_state") {
            "waiting_permission" => "権限確認待ち",
            "waiting_question" => "回答待ち",
            "unknown" => "状態確認中",
            _ => "実行中",
        },
        "held" => "保留中",
        "done" => "完了",
        "failed" => "失敗",
        "needs_attention" => "要確認",
        "cancelled" => "中止",
        other => other,
    }
}
fn time(v: &Value) -> String {
    v.as_i64()
        .and_then(|n| glib::DateTime::from_unix_local(n).ok())
        .and_then(|d| d.format("%m/%d %H:%M").ok())
        .map_or_else(String::new, |s| s.to_string())
}
pub fn refresh(ui: &Rc<Ui>) {
    let d = &ui.daily;
    if !d.visible() {
        return;
    }
    let st = ui.state.borrow();
    let s = &st.snapshot;
    let w = &s["workflow"];
    let page = d.page.get();
    let key = json!([
        page,
        *d.selected.borrow(),
        s["space"]["name"],
        s["space"]["space_id"],
        s["worker_limit"],
        s["inbox"],
        s["tasks"],
        s["workflow_supported"],
        w,
        s["reserved_slots"],
        s["paused"]
    ]);
    if *d.rendered.borrow() == key {
        return;
    }
    d.rendered.replace(key);
    let focus = gtk4::prelude::GtkWindowExt::focus(&ui.window);
    if focus.is_some_and(|f| f.is_ancestor(&d.nav) || f.is_ancestor(&d.list)) {
        d.toggle.grab_focus();
    }
    for p in [&d.nav, &d.list] {
        empty(p);
    }
    let mut inbox = items(&s["inbox"]).iter().collect::<Vec<_>>();
    inbox.sort_by_key(|i| {
        (
            i["remind_at"].is_number(),
            i["kind"] == "todo",
            i["kind"] != "permission",
        )
    });
    let mut reviews = items(&w["reviews"]).iter().collect::<Vec<_>>();
    reviews.sort_by_key(|r| !r["outcome"].is_null());
    let tasks = items(&s["tasks"]);
    let counts = [
        attention::needs_you_count(s),
        tasks
            .iter()
            .filter(|t| !matches!(field(t, "status"), "done" | "failed" | "cancelled"))
            .count(),
        w["unchecked"]
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or_default(),
        items(&w["changes"]).len(),
    ];
    navigation(ui, s, page, counts);
    label(&d.list, PAGES[page], "title-3");
    let p = &d.detail;
    if page == 2 && items(&w["reviews"]).len() == 100 {
        label(&d.list, "未確認を優先して100件まで表示", "dim-label");
    }
    if !w.is_object() && page >= 2 {
        empty(p);
        d.detail_key.replace(Value::Null);
        label(
            p,
            if s["workflow_supported"] == true {
                "読込中…"
            } else {
                "接続先でこの機能を利用できません。"
            },
            "heading",
        );
        return;
    }
    if page == 3 {
        handoff(ui, s, counts);
        return;
    }
    if page == 0 {
        for task in tasks.iter().filter(|t| t["status"] == "needs_attention") {
            let id = field(task, "task_id").to_owned();
            button(
                ui,
                &d.list,
                &format!("要確認　{}", field(task, "title")),
                false,
                move |ui| {
                    ui.daily.page.set(1);
                    ui.daily.selected.replace(id.clone());
                    refresh(ui);
                },
            );
        }
    }
    let rows = match page {
        0 => inbox,
        1 => {
            let mut work = tasks.iter().rev().collect::<Vec<_>>();
            work.sort_by_key(|t| match field(t, "status") {
                "needs_attention" => 0,
                "active" => 1,
                "queued" | "held" => 2,
                _ => 3,
            });
            work
        }
        _ => reviews,
    };
    let id_key = if page == 0 { "request_id" } else { "task_id" };
    if d.selected.borrow().is_empty()
        && let Some(first) = rows.first()
    {
        d.selected.replace(field(first, id_key).to_owned());
    }
    let current = rows
        .iter()
        .find(|r| field(r, id_key) == *d.selected.borrow());
    for row in &rows {
        let id = field(row, id_key).to_owned();
        let title = if page == 0 {
            field(&row["payload"], "summary")
        } else {
            field(row, "title")
        };
        let tag = match page {
            0 if row["remind_at"].is_number() => format!("保留　{}", time(&row["remind_at"])),
            0 => match field(row, "kind") {
                "decision" => "判断",
                "permission" => "権限の確認",
                "todo" => "TODO",
                _ => "質問",
            }
            .into(),
            1 => status(row).into(),
            _ => match field(row, "outcome") {
                "accepted" => "報告確認済み",
                "changes" => "要修正",
                _ => "未確認",
            }
            .into(),
        };
        button(
            ui,
            &d.list,
            &format!("{tag}　{}", title.lines().next().unwrap_or("")),
            current.is_some_and(|r| field(r, id_key) == id),
            move |ui| {
                ui.daily.selected.replace(id.clone());
                refresh(ui);
            },
        );
    }
    if page == 0
        && let Some(a) = items(&w["answers"]).first()
        && field(a, "request_id") != *d.selected.borrow()
    {
        label(&d.list, &receipt(a), "heading");
        label(&d.list, field(a, "summary"), "dim-label");
        label(&d.list, field(a, "text"), "");
    }
    d.drafts.borrow_mut().retain(|id, _| {
        items(&s["inbox"])
            .iter()
            .any(|i| field(i, "request_id") == id)
    });
    let detail_key = if page == 0 && current.is_some() {
        json!([page, current, s["workflow_supported"]])
    } else {
        Value::Null
    };
    if !detail_key.is_null() && *d.detail_key.borrow() == detail_key {
        return;
    }
    d.detail_key.replace(detail_key);
    if gtk4::prelude::GtkWindowExt::focus(&ui.window).is_some_and(|f| f.is_ancestor(p)) {
        d.toggle.grab_focus();
    }
    empty(p);
    let Some(row) = current else {
        if page == 0
            && let Some(answer) = items(&w["answers"])
                .iter()
                .find(|a| field(a, "request_id") == *d.selected.borrow())
        {
            label(p, &receipt(answer), "title-3");
            label(p, field(answer, "summary"), "heading");
            label(p, field(answer, "text"), "");
            for task in tasks
                .iter()
                .filter(|t| items(&answer["tasks"]).contains(&t["task_id"]))
            {
                let id = field(task, "task_id").to_owned();
                button(
                    ui,
                    p,
                    &format!("{}　{}", status(task), field(task, "title")),
                    false,
                    move |ui| {
                        ui.daily.page.set(1);
                        ui.daily.selected.replace(id.clone());
                        refresh(ui);
                    },
                );
            }
            if !rows.is_empty() {
                label(p, "左の一覧から次の項目を選んでください。", "dim-label");
            }
            return;
        }
        if !rows.is_empty() {
            label(p, "左の一覧から項目を選んでください。", "heading");
            return;
        }
        label(
            p,
            [
                "新しい質問や TODO はありません",
                "仕事はありません",
                "レビュー対象はありません",
            ][page],
            "title-3",
        );
        return;
    };
    if page == 0 {
        question(ui, row);
        return;
    }
    task_detail(ui, s, row, page);
}

fn navigation(ui: &Rc<Ui>, s: &Value, page: usize, counts: [usize; 4]) {
    let d = &ui.daily;
    label(&d.nav, field(&s["space"], "name"), "heading");
    for (n, title) in PAGES.iter().enumerate() {
        button(
            ui,
            &d.nav,
            &format!("{title}   {}", counts[n]),
            page == n,
            move |ui| {
                ui.daily.page.set(n);
                ui.daily.selected.borrow_mut().clear();
                refresh(ui);
            },
        );
    }
    label(
        &d.nav,
        &format!("実行枠   {} / {}", s["reserved_slots"], s["worker_limit"]),
        "dim-label",
    );
    if s["paused"] == true {
        label(&d.nav, "キュー停止中", "warning");
    }
    button(ui, &d.nav, "Manager を開く", false, |ui| {
        ui.daily.toggle.set_active(false);
        ui.notebook.set_current_page(Some(0));
    });
}

fn handoff(ui: &Rc<Ui>, s: &Value, counts: [usize; 4]) {
    let d = &ui.daily;
    let p = &d.detail;
    let w = &s["workflow"];
    empty(p);
    d.detail_key.replace(Value::Null);
    label(
        &d.list,
        if w["cursor"].is_null() {
            "最近の変更（最大50件）"
        } else {
            "前回の確認からの変更（最大50件）"
        },
        "dim-label",
    );
    for e in items(&w["changes"]) {
        let kind = match field(e, "kind") {
            "task_done" => "完了",
            "worker_exited" => status(e),
            "task_cancelled" => "中止",
            "task_enqueued" => "登録",
            "inbox_opened" => "新着",
            "answer_received" => "受取",
            "inbox_answered" => "回答",
            "result_checked" => "報告確認",
            "diff_checked" => "差分確認",
            k => k,
        };
        label(
            &d.list,
            &format!("{}  {kind}  {}", time(&e["at"]), field(e, "title")),
            "",
        );
    }
    label(
        p,
        &format!("要対応 {} 件　未レビュー {} 件", counts[0], counts[2]),
        "title-3",
    );
    if let Some(e) = items(&w["changes"]).last() {
        action(
            ui,
            "表示した変更を確認済みにする",
            "acknowledge_day",
            json!({"through_seq":e["seq"]}),
        );
    } else {
        label(&d.list, "新しい変更はありません", "");
    }
    for row in items(&s["inbox"]) {
        let id = field(row, "request_id").to_owned();
        let tag = if row["remind_at"].is_number() {
            "保留"
        } else if row["kind"] == "todo" {
            "TODO"
        } else {
            "要対応"
        };
        button(
            ui,
            p,
            &format!("{tag}　{}", field(&row["payload"], "summary")),
            false,
            move |ui| {
                ui.daily.page.set(0);
                ui.daily.selected.replace(id.clone());
                refresh(ui);
            },
        );
    }
    label(p, "最近の判断と回答", "heading");
    for a in items(&w["answers"]) {
        label(
            p,
            &format!("{}　{}", time(&a["answered_at"]), receipt(a)),
            "dim-label",
        );
        label(
            p,
            &format!("{}\n{}", field(a, "summary"), field(a, "text")),
            "",
        );
    }
}

fn task_detail(ui: &Rc<Ui>, s: &Value, row: &Value, page: usize) {
    let p = &ui.daily.detail;
    let w = &s["workflow"];
    label(p, field(row, "title"), "title-3");
    if page == 1 {
        label(p, status(row), "heading");
        label(
            p,
            &format!(
                "{}　更新 {}",
                attention::inbox_owner(s, row),
                time(&row["updated_at"])
            ),
            "dim-label",
        );
        if let Some(a) = items(&w["answers"]).iter().find(|a| {
            a["attempt_id"].is_string() && a["attempt_id"] == row["attempt"]["attempt_id"]
        }) {
            label(p, &receipt(a), "heading");
            section(p, "回答", &a["text"]);
        }
        for i in items(&s["inbox"])
            .iter()
            .filter(|i| i["task_id"] == row["task_id"])
        {
            let id = field(i, "request_id").to_owned();
            button(
                ui,
                p,
                &format!("確認待ち　{}", field(&i["payload"], "summary")),
                true,
                move |ui| {
                    ui.daily.page.set(0);
                    ui.daily.selected.replace(id.clone());
                    refresh(ui);
                },
            );
        }
        section(p, "依頼", &row["brief"]);
        section(p, "結果", &row["result"]["summary"]);
    } else {
        for (name, key) in [
            ("選んだ仕様", "choice"),
            ("期待した結果", "expected"),
            ("完了報告", "summary"),
            ("変更", "changed"),
            ("テスト", "tests"),
            ("未解決", "issues"),
        ] {
            section(p, name, &row[key]);
        }
        if row["diff_checked_at"].is_number() {
            label(
                p,
                &format!(
                    "{} に差分を確認。開くと現在の差分と照合します。",
                    time(&row["diff_checked_at"])
                ),
                "dim-label",
            );
        }
        if let Some(worker) = items(&s["workers"]).iter().find(|worker| {
            worker["worker_id"] == row["worker_id"] && worker["latest_task_id"] == row["task_id"]
        }) {
            let id = field(worker, "worker_id").to_owned();
            let name = field(worker, "title").to_owned();
            button(
                ui,
                p,
                "現在の作業ツリーの差分を開く",
                false,
                move |ui| {
                    ui.daily.toggle.set_active(false);
                    super::add_diff_tab(ui, &id, &name);
                },
            );
        }
        if row["outcome"].is_null() {
            label(
                p,
                "この完了報告への評価を記録します。再実行やマージは行いません。",
                "dim-label",
            );
            for (text, outcome) in [
                ("報告を確認済みにする", "accepted"),
                ("要修正として記録", "changes"),
            ] {
                action(
                    ui,
                    text,
                    "check_result",
                    json!({"task_id":row["task_id"],"expected_revision":row["revision"],"outcome":outcome}),
                );
            }
        }
    }
    if row["archived"] != true {
        let id = field(row, "task_id").to_owned();
        button(ui, p, "詳細を開く", false, move |ui| {
            ui.daily.toggle.set_active(false);
            select_task(ui, &id);
        });
    }
}
fn question(ui: &Rc<Ui>, row: &Value) {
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
    for (name, key) in [
        ("決めること", "decision_needed"),
        ("提案", "recommendation"),
        ("影響", "impact"),
        ("背景", "background"),
    ] {
        section(p, name, &q[key]);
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
            label(p, field(task, "title"), "heading");
            label(p, field(task, "brief"), "");
        }
        for (index, c) in items(&q["choices"]).iter().enumerate() {
            let mut args = base.clone();
            args["choice"] = json!(index);
            label(p, field(c, "expected"), "dim-label");
            action(
                ui,
                &format!("「{}」で {n} 件を登録", field(c, "label")),
                "decide_plan",
                args,
            );
        }
        let mut args = base.clone();
        args["dismiss"] = json!(true);
        action(ui, "仕事を登録せず取り下げる", "decide_plan", args);
    } else if matches!(field(row, "kind"), "question" | "reception_question") {
        for c in items(&q["choices"]) {
            let mut params = base.clone();
            params["answer"] = json!({"text":c["label"]});
            label(p, field(c, "expected"), "dim-label");
            action(
                ui,
                &format!("「{}」と回答", field(c, "label")),
                "answer_inbox",
                params,
            );
        }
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
        if row["kind"] == "question" {
            label(p, "保留中もワーカーは実行枠を使います。", "dim-label");
        }
        let draft = format!(
            "「{}」について、判断に必要な違いと影響を短く説明して。まだ作業は開始しないでください。",
            field(q, "summary")
        );
        button(ui, p, "Manager に聞く（下書き）", false, move |ui| {
            ui.daily.toggle.set_active(false);
            ui.notebook.set_current_page(Some(0));
            if ui.chat_entry.text().is_empty() {
                ui.chat_entry.set_text(&draft);
            } else {
                set_status(ui, "入力中の下書きを残しました");
            }
            ui.chat_entry.grab_focus();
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

// A reload replaces the entire bar. A late reply only changes the old
// button, never the button belonging to a newer diff.
pub fn diff_review_bar(ui: &Rc<Ui>, bar: &Panel, worker: &str, diff: &Value) {
    if diff["truncated"] == true {
        label(
            bar,
            "差分を一部省略しているため、確認を記録できません。",
            "warning",
        );
        return;
    }
    let review = &diff["review"];
    if !review.is_object() {
        return;
    }
    let title = gtk4::Label::new(Some(field(review, "title")));
    title.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    title.set_xalign(0.);
    title.set_hexpand(true);
    bar.append(&title);
    if review["matches"] == true {
        label(bar, "表示中の差分は確認済み", "heading");
        return;
    }
    if review["prior"] == true {
        label(bar, "確認後に差分が変わりました", "warning");
    }
    let params = json!({
        "space":review["space"], "task_id":review["task_id"],
        "worker_id":worker, "expected_revision":review["expected_revision"],
        "expected_attempt_id":diff["attempt_id"],"expected_fingerprint":diff["fingerprint"]
    });
    let check = gtk4::Button::with_label("表示した差分を確認済みにする");
    check.set_tooltip_text(Some(
        "表示した Git の差分だけを記録します。報告の評価やマージは行いません。",
    ));
    let weak = Rc::downgrade(ui);
    check.connect_clicked(move |btn| {
        let Some(ui) = weak.upgrade() else { return };
        if params["space"] != ui.state.borrow().snapshot["space"]["space_id"] {
            set_status(&ui, "元のスペースで差分を開き直してください。");
            return;
        }
        btn.set_sensitive(false);
        btn.set_label("差分を照合中…");
        let btn = btn.clone();
        let target = Rc::clone(&ui);
        call_async(
            &ui,
            "check_diff",
            params.clone(),
            MUTATION_TIMEOUT,
            move |result| {
                match result {
                    Ok(_) => btn.set_label("表示中の差分は確認済み"),
                    Err(e) => {
                        mark_request_error(&target, &e);
                        btn.set_label("差分を再読み込みしてください");
                        set_status(&target, &e.to_string());
                    }
                }
                force_refresh(&target);
            },
        );
    });
    bar.append(&check);
}
