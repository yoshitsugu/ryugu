//! The 会話 tab: what a worker said and ran, read from its Claude Code
//! transcript while the tab is shown. Like terminal content, the transcript
//! may hold secrets, so it stays in this tab and never enters the snapshot
//! or Chief. One tab follows the worker last opened.
use super::{Ui, Value, attention, call_async, daily, language, mark_request_error, spaces};
use gtk4::glib;
use gtk4::prelude::*;
use serde_json::json;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

const LOCAL_POLL: Duration = Duration::from_secs(1);
// Each read of a remote transcript is an SSH round trip.
const REMOTE_POLL: Duration = Duration::from_secs(3);
const TIMEOUT: Duration = Duration::from_secs(20);
// Long follows drop the oldest lines; scrolling back reads them again.
const KEEP: usize = 2000;
// Rows drawn at once; each redraw builds them all again.
const PAGE: usize = 300;
const WORKER_PROMPT: &str = "You are a Ryugu worker. Task: ";

pub(super) struct View {
    page: gtk4::Box,
    worker: RefCell<String>,
    // Bumped on every new worker so a late reply for the old one is dropped.
    generation: Cell<u64>,
    tab_label: gtk4::Label,
    header: gtk4::Label,
    fold: gtk4::ToggleButton,
    thinking: gtk4::ToggleButton,
    list: gtk4::Box,
    scroll: gtk4::ScrolledWindow,
    footer: gtk4::Label,
    follow_up: gtk4::Button,
    follow_up_task: RefCell<Option<String>>,
    data: RefCell<Data>,
    // Tool rows opened by hand while tools are folded, by line offset.
    opened: RefCell<HashSet<u64>>,
    follow: Cell<bool>,
    rendering: Cell<bool>,
    // Distance from the bottom to keep after earlier lines are added above.
    anchor: Cell<Option<f64>>,
    shown: Cell<usize>,
    hidden: Cell<usize>,
}

#[derive(Default)]
struct Data {
    loaded: bool,
    inflight: bool,
    last_poll: Option<Instant>,
    history_key: String,
    available: Option<bool>,
    start: u64,
    end: u64,
    entries: Vec<Value>,
    tasks: Vec<Value>,
    requests: Vec<Value>,
    title: String,
    host: String,
    note: Option<String>,
    error: Option<String>,
    read_at: Option<i64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Read {
    Tail,
    After,
    Before,
}

/// Opens the tab on `worker_id`, or moves the open tab to it.
pub(super) fn open(ui: &Rc<Ui>, worker_id: &str) {
    ui.daily.show_tools();
    let existing = ui.conversation.borrow().clone();
    let view = existing.unwrap_or_else(|| {
        let view = View::new(ui);
        *ui.conversation.borrow_mut() = Some(Rc::clone(&view));
        view
    });
    if *view.worker.borrow() != worker_id {
        view.generation.set(view.generation.get() + 1);
        worker_id.clone_into(&mut view.worker.borrow_mut());
        *view.data.borrow_mut() = Data::default();
        view.opened.borrow_mut().clear();
        view.follow.set(true);
        view.shown.set(PAGE);
        let title = worker_title(ui, worker_id);
        view.tab_label.set_text(&tab_text(&title));
        view.data.borrow_mut().title = title;
        view.render(ui);
    }
    if let Some(pos) = ui.notebook.page_num(&view.page) {
        ui.notebook.set_current_page(Some(pos));
    }
    poll(ui);
}

/// The worker whose conversation is on screen, if the tab is showing.
pub(super) fn shown_worker(ui: &Ui) -> Option<String> {
    let view = ui.conversation.borrow().clone()?;
    (ui.daily.tools_visible() && ui.notebook.current_page() == ui.notebook.page_num(&view.page))
        .then(|| view.worker.borrow().clone())
}

/// Reads what is new while the tab is showing: every second for a local
/// worker, every three seconds over SSH.
pub(super) fn poll(ui: &Rc<Ui>) {
    let Some(view) = ui.conversation.borrow().clone() else {
        return;
    };
    let Some(worker) = shown_worker(ui) else {
        return;
    };
    let (remote, history_key, done_task) = {
        let state = ui.state.borrow();
        facts(&state.snapshot, &worker)
    };
    view.follow_up.set_visible(done_task.is_some());
    *view.follow_up_task.borrow_mut() = done_task;
    let mut data = view.data.borrow_mut();
    let interval = if remote { REMOTE_POLL } else { LOCAL_POLL };
    if data.inflight || data.last_poll.is_some_and(|at| at.elapsed() < interval) {
        return;
    }
    let read = if data.loaded && data.available == Some(true) {
        Read::After
    } else {
        Read::Tail
    };
    let history = !data.loaded || data.history_key != history_key;
    let mut params = json!({"worker_id": worker, "history": history});
    if read == Read::After {
        params["after"] = json!(data.end);
    }
    data.inflight = true;
    data.last_poll = Some(Instant::now());
    drop(data);
    request(ui, &view, params, read, history.then_some(history_key));
}

fn request(ui: &Rc<Ui>, view: &Rc<View>, params: Value, read: Read, history: Option<String>) {
    let generation = view.generation.get();
    let view2 = Rc::clone(view);
    let ui2 = Rc::clone(ui);
    call_async(ui, "worker_transcript", params, TIMEOUT, move |result| {
        if view2.generation.get() != generation {
            return;
        }
        view2.data.borrow_mut().inflight = false;
        match result {
            Ok(value) => {
                if view2.absorb(&value, read, history) {
                    view2.render(&ui2);
                } else {
                    view2.update_footer(&ui2);
                }
            }
            Err(error) => {
                mark_request_error(&ui2, &error);
                view2.data.borrow_mut().error = Some(error.to_string());
                view2.update_footer(&ui2);
            }
        }
    });
}

/// Whether the worker runs over SSH, a key that changes when its tasks or
/// requests do (so their history is read again), and its finished task
/// that can take a follow-up.
fn facts(snap: &Value, worker_id: &str) -> (bool, String, Option<String>) {
    let worker = snap["workers"]
        .as_array()
        .and_then(|workers| workers.iter().find(|w| w["worker_id"] == worker_id));
    let remote = worker.is_some_and(|w| w["host"].as_str().is_some_and(|h| h != "local"));
    let tasks: Vec<&Value> = snap["tasks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| t["worker_id"] == worker_id)
        .collect();
    let ids: HashSet<&str> = tasks.iter().filter_map(|t| t["task_id"].as_str()).collect();
    let requests: Vec<Value> = snap["inbox"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|i| i["task_id"].as_str().is_some_and(|id| ids.contains(id)))
        .map(|i| json!([i["request_id"], i["status"]]))
        .collect();
    let key = json!([
        tasks
            .iter()
            .map(|t| json!([t["task_id"], t["status"], t["attempt"]["attempt_id"]]))
            .collect::<Vec<_>>(),
        requests
    ])
    .to_string();
    let done = worker
        .and_then(|w| attention::worker_task_id(w))
        .filter(|id| {
            tasks
                .iter()
                .any(|t| t["task_id"] == *id && t["status"] == "done")
        })
        .map(str::to_owned);
    (remote, key, done)
}

fn worker_title(ui: &Ui, worker_id: &str) -> String {
    ui.state.borrow().snapshot["workers"]
        .as_array()
        .and_then(|workers| workers.iter().find(|w| w["worker_id"] == worker_id))
        .and_then(|w| w["title"].as_str())
        .unwrap_or(worker_id)
        .to_owned()
}

fn tab_text(title: &str) -> String {
    let short: String = title.chars().take(18).collect();
    format!("{} {short}", tr!("会話", "Chat"))
}

impl View {
    fn new(ui: &Rc<Ui>) -> Rc<Self> {
        let header = gtk4::Label::new(None);
        header.set_xalign(0.);
        header.set_hexpand(true);
        header.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        header.add_css_class("pane-meta");
        let fold = gtk4::ToggleButton::new();
        fold.set_active(true);
        let thinking = gtk4::ToggleButton::new();
        for toggle in [&fold, &thinking] {
            toggle.add_css_class("flat");
            toggle.add_css_class("conversation-toggle");
        }
        language::bind(&fold, |b| b.set_label(tr!("ツールを畳む", "Fold tools")));
        language::bind(&thinking, |b| {
            b.set_label(tr!("思考を表示", "Show thinking"));
        });
        let bar = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        bar.append(&header);
        bar.append(&fold);
        bar.append(&thinking);
        let list = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
        list.set_margin_start(4);
        list.set_margin_end(8);
        list.set_margin_bottom(8);
        let scroll = gtk4::ScrolledWindow::new();
        scroll.set_vexpand(true);
        scroll.set_hscrollbar_policy(gtk4::PolicyType::Never);
        scroll.set_child(Some(&list));
        let footer = gtk4::Label::new(None);
        footer.set_xalign(0.);
        footer.set_wrap(true);
        footer.add_css_class("pane-meta");
        let follow_up = gtk4::Button::new();
        language::bind(&follow_up, |button| {
            button.set_label(tr!("同じワーカーに続きを頼む", "Continue with this worker"));
        });
        daily::compact_action(&follow_up);
        follow_up.set_visible(false);
        let page = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        page.append(&bar);
        page.append(&scroll);
        page.append(&footer);
        page.append(&follow_up);

        let tab_label = gtk4::Label::new(None);
        let close = gtk4::Button::with_label("×");
        close.add_css_class("tab-close");
        language::bind(&close, |b| {
            b.set_tooltip_text(Some(tr!("タブを閉じる", "Close tab")));
        });
        let tab = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
        tab.append(&tab_label);
        tab.append(&close);
        // Next to the details, as the tab a worker opens on.
        ui.notebook.insert_page(&page, Some(&tab), Some(1));

        let view = Rc::new(Self {
            page,
            worker: RefCell::default(),
            generation: Cell::new(0),
            tab_label,
            header,
            fold,
            thinking,
            list,
            scroll,
            footer,
            follow_up,
            follow_up_task: RefCell::default(),
            data: RefCell::default(),
            opened: RefCell::default(),
            follow: Cell::new(true),
            rendering: Cell::new(false),
            anchor: Cell::new(None),
            shown: Cell::new(PAGE),
            hidden: Cell::new(0),
        });
        view.connect(ui, &close);
        view
    }

    fn connect(self: &Rc<Self>, ui: &Rc<Ui>, close: &gtk4::Button) {
        let weak_ui = Rc::downgrade(ui);
        close.connect_clicked(move |_| {
            if let Some(ui) = weak_ui.upgrade()
                && let Some(view) = ui.conversation.borrow_mut().take()
                && let Some(pos) = ui.notebook.page_num(&view.page)
            {
                ui.notebook.remove_page(Some(pos));
            }
        });
        for toggle in [&self.fold, &self.thinking] {
            let weak = Rc::downgrade(self);
            let weak_ui = Rc::downgrade(ui);
            toggle.connect_toggled(move |_| {
                if let (Some(view), Some(ui)) = (weak.upgrade(), weak_ui.upgrade()) {
                    view.render(&ui);
                }
            });
        }
        let weak = Rc::downgrade(self);
        let weak_ui = Rc::downgrade(ui);
        language::bind(&self.page, move |_| {
            if let (Some(view), Some(ui)) = (weak.upgrade(), weak_ui.upgrade()) {
                let title = view.data.borrow().title.clone();
                view.tab_label.set_text(&tab_text(&title));
                view.render(&ui);
            }
        });
        let weak = Rc::downgrade(self);
        let weak_ui = Rc::downgrade(ui);
        self.follow_up.connect_clicked(move |_| {
            if let (Some(view), Some(ui)) = (weak.upgrade(), weak_ui.upgrade()) {
                let task = view.follow_up_task.borrow().clone();
                if let Some(task) = task {
                    daily::ask_worker(&ui, &task);
                }
            }
        });
        let adj = self.scroll.vadjustment();
        let weak = Rc::downgrade(self);
        adj.connect_value_changed(move |adj| {
            if let Some(view) = weak.upgrade()
                && !view.rendering.get()
            {
                view.follow
                    .set(matches!(spaces::ChatAt::read(adj), spaces::ChatAt::Bottom));
            }
        });
        let weak = Rc::downgrade(self);
        adj.connect_upper_notify(move |adj| {
            if let Some(view) = weak.upgrade()
                && !view.rendering.get()
                && view.follow.get()
            {
                adj.set_value(adj.upper() - adj.page_size());
            }
        });
    }

    /// Takes a reply in; true when there is something new to draw.
    fn absorb(&self, value: &Value, read: Read, history: Option<String>) -> bool {
        let mut d = self.data.borrow_mut();
        let mut changed = !d.loaded;
        d.loaded = true;
        d.error = None;
        d.read_at = glib::DateTime::now_local().ok().map(|t| t.to_unix());
        if let Some(title) = value["title"].as_str()
            && title != d.title
        {
            title.clone_into(&mut d.title);
            self.tab_label.set_text(&tab_text(title));
            changed = true;
        }
        value["host"]
            .as_str()
            .unwrap_or_default()
            .clone_into(&mut d.host);
        if let Some(key) = history {
            let tasks = value["tasks"].as_array().cloned().unwrap_or_default();
            let requests = value["requests"].as_array().cloned().unwrap_or_default();
            changed |= tasks != d.tasks || requests != d.requests;
            d.tasks = tasks;
            d.requests = requests;
            d.history_key = key;
        }
        let available = value["available"] == true;
        changed |= d.available != Some(available);
        d.available = Some(available);
        let note = value["note"].as_str().map(str::to_owned);
        changed |= note != d.note;
        d.note = note;
        if !available {
            changed |= !d.entries.is_empty();
            d.entries.clear();
            return changed;
        }
        let entries = value["entries"].as_array().cloned().unwrap_or_default();
        let start = value["start"].as_u64().unwrap_or(0);
        let end = value["end"].as_u64().unwrap_or(0);
        if value["reset"] == true && read == Read::Before {
            // The file was replaced while scrolling back: start over.
            *d = Data::default();
            return true;
        }
        match read {
            Read::Before => {
                d.entries.splice(0..0, entries);
                d.start = start;
                changed = true;
            }
            _ if read == Read::Tail || value["reset"] == true => {
                d.entries = entries;
                d.start = start;
                d.end = end;
                changed = true;
            }
            _ => {
                changed |= !entries.is_empty();
                d.entries.extend(entries);
                d.end = end;
                if d.entries.len() > KEEP {
                    let drop = d.entries.len() - KEEP;
                    d.entries.drain(..drop);
                    d.start = d.entries[0]["offset"].as_u64().unwrap_or(d.start);
                }
            }
        }
        changed
    }

    fn earlier(self: &Rc<Self>, ui: &Rc<Ui>) {
        let adj = self.scroll.vadjustment();
        self.shown.set(self.shown.get() + PAGE);
        if self.hidden.get() > 0 {
            self.anchor.set(Some(adj.upper() - adj.value()));
            self.render(ui);
            return;
        }
        let mut data = self.data.borrow_mut();
        if data.inflight || data.start == 0 {
            return;
        }
        data.inflight = true;
        let params = json!({
            "worker_id": *self.worker.borrow(),
            "before": data.start,
            "history": false,
        });
        drop(data);
        self.anchor.set(Some(adj.upper() - adj.value()));
        request(ui, self, params, Read::Before, None);
    }

    fn update_footer(&self, ui: &Ui) {
        let d = self.data.borrow();
        let worker = self.worker.borrow();
        let status = {
            let state = ui.state.borrow();
            state.snapshot["workers"]
                .as_array()
                .and_then(|workers| workers.iter().find(|w| w["worker_id"] == *worker))
                .map_or_else(String::new, |w| {
                    task_status(attention::worker_status(w)).to_owned()
                })
        };
        let mut parts = Vec::new();
        if !status.is_empty() {
            parts.push(status);
        }
        if let Some(at) = d.read_at.and_then(|t| clock(t, "%H:%M:%S")) {
            parts.push(tr_format!("{at} に読み込み", "Read at {at}"));
        }
        let mut text = parts.join(" · ");
        if let Some(error) = &d.error {
            text = tr_format!(
                "{text}\n会話記録を読めませんでした: {error}",
                "{text}\nCould not read the conversation: {error}"
            );
        }
        self.footer.set_text(text.trim());
    }

    fn render(self: &Rc<Self>, ui: &Rc<Ui>) {
        let adj = self.scroll.vadjustment();
        let saved = adj.value();
        self.rendering.set(true);
        while let Some(child) = self.list.first_child() {
            self.list.remove(&child);
        }
        {
            let d = self.data.borrow();
            let mut header = vec![d.title.clone()];
            if !d.host.is_empty() {
                header.push(d.host.clone());
            }
            if !d.tasks.is_empty() {
                header.push(tr_format!("タスク {} 件", "{} tasks", d.tasks.len()));
            }
            self.header.set_text(&header.join(" · "));
            if !d.loaded {
                self.note(tr!("会話記録を読み込み中…", "Loading conversation…"));
            } else if d.available == Some(false) {
                self.note(&d.note.clone().unwrap_or_else(|| {
                    tr!(
                        "会話記録が見つかりません。作業を始める前か、Codex・デモ・取り込んだセッションのワーカーです。Ryugu の記録だけを出します。",
                        "No conversation record found. The work has not started, or the worker is Codex, a demo or an adopted session. Only Ryugu's records are shown."
                    )
                    .to_owned()
                }));
            } else if let Some(note) = &d.note {
                self.note(note);
            }
            let items = timeline(&d.entries, &d.tasks, &d.requests, d.start > 0);
            let hidden = items.len().saturating_sub(self.shown.get());
            self.hidden.set(hidden);
            if hidden > 0 || (d.start > 0 && d.available == Some(true)) {
                let more = gtk4::Button::with_label(tr!("↑ さらに前を読む", "↑ Read earlier"));
                more.add_css_class("flat");
                more.set_halign(gtk4::Align::Center);
                let weak = Rc::downgrade(self);
                let weak_ui = Rc::downgrade(ui);
                more.connect_clicked(move |_| {
                    if let (Some(view), Some(ui)) = (weak.upgrade(), weak_ui.upgrade()) {
                        view.earlier(&ui);
                    }
                });
                self.list.append(&more);
            }
            if d.loaded && items.is_empty() {
                self.note(tr!("まだ会話はありません。", "No conversation yet."));
            }
            for item in items.into_iter().skip(hidden) {
                self.item(ui, &item);
            }
        }
        self.update_footer(ui);
        let weak = Rc::downgrade(self);
        // After layout, so the new height is known.
        glib::idle_add_local_once(move || {
            let Some(view) = weak.upgrade() else { return };
            let adj = view.scroll.vadjustment();
            if let Some(from_bottom) = view.anchor.take() {
                adj.set_value(adj.upper() - from_bottom);
            } else if view.follow.get() {
                adj.set_value(adj.upper() - adj.page_size());
            } else {
                adj.set_value(saved);
            }
            view.rendering.set(false);
        });
    }

    fn note(&self, text: &str) {
        let label = text_label(text);
        label.add_css_class("hint");
        self.list.append(&label);
    }

    fn item(self: &Rc<Self>, ui: &Rc<Ui>, item: &Item<'_>) {
        match item {
            Item::Task(index, task) => {
                let mut parts = vec![tr_format!("タスク {}", "Task {}", index + 1)];
                parts.push(task["title"].as_str().unwrap_or_default().to_owned());
                if let Some(at) = task["started_at"]
                    .as_i64()
                    .or_else(|| task["created_at"].as_i64())
                    .and_then(|t| clock(t, "%m/%d %H:%M"))
                {
                    parts.push(at);
                }
                parts.push(task_status(task["status"].as_str().unwrap_or_default()).to_owned());
                let label = text_label(&format!("── {} ──", parts.join(" · ")));
                label.set_xalign(0.5);
                label.add_css_class("hint");
                label.set_margin_top(6);
                self.list.append(&label);
            }
            Item::Report(task) => {
                self.block(
                    tr!("完了報告", "Result"),
                    task["result_summary"].as_str().unwrap_or_default(),
                    "message",
                );
            }
            Item::Request(request) => self.request_row(ui, request),
            Item::Tool(tool, result) => self.tool(ui, tool, *result),
            Item::Entry(entry) => self.entry(ui, entry),
        }
    }

    fn entry(self: &Rc<Self>, ui: &Rc<Ui>, entry: &Value) {
        let at = time_of(entry).and_then(|t| clock(t, "%H:%M"));
        let with_time = |who: &str| match &at {
            Some(at) => format!("{who} · {at}"),
            None => who.to_owned(),
        };
        let text = entry["text"].as_str().unwrap_or_default();
        match entry["kind"].as_str() {
            Some("user") => match request_body(text) {
                Some(body) => self.block(&with_time(tr!("依頼", "Request")), body, "message"),
                None => self.block(&with_time(tr!("入力", "Input")), text, "message"),
            },
            Some("assistant") => {
                self.block(&with_time(tr!("ワーカー", "Worker")), text, "message");
            }
            Some("thinking") if self.thinking.is_active() => {
                self.block(&with_time(tr!("思考", "Thinking")), text, "hint");
            }
            Some("thinking") => {}
            Some("compact") => self.block(
                tr!(
                    "ここまでの会話の要約",
                    "Summary of the earlier conversation"
                ),
                text,
                "hint",
            ),
            Some("tool_result") => self.tool(ui, entry, None),
            _ => self.block("?", text, "command-text"),
        }
    }

    fn block(&self, who: &str, text: &str, class: &str) {
        let head = text_label(who);
        head.add_css_class("brief-note");
        let body = text_label(text);
        body.set_selectable(true);
        body.add_css_class(class);
        let block = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
        block.append(&head);
        block.append(&body);
        self.list.append(&block);
    }

    /// One line per tool call; the result opens under it.
    fn tool(self: &Rc<Self>, ui: &Rc<Ui>, tool: &Value, result: Option<&Value>) {
        let (head, result) = if tool["kind"] == "tool_use" {
            let name = tool["tool"].as_str().unwrap_or("?");
            let summary = tool["summary"].as_str().unwrap_or_default();
            (format!("{name}  {summary}"), result)
        } else {
            (tr!("ツールの結果", "Tool result").to_owned(), Some(tool))
        };
        let failed = result.is_some_and(|r| r["is_error"] == true);
        let offset = tool["offset"].as_u64().unwrap_or(0);
        let open = !self.fold.is_active() || self.opened.borrow().contains(&offset);
        let mark = if open { "▾" } else { "▸" };
        let mut text = format!("{mark} {head}");
        if failed {
            text.push_str(tr!("  · 失敗", "  · failed"));
        }
        let button = gtk4::Button::new();
        let label = gtk4::Label::new(Some(&text));
        label.set_xalign(0.);
        label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        label.add_css_class("command-text");
        button.set_child(Some(&label));
        button.add_css_class("flat");
        button.add_css_class("conversation-tool");
        if failed {
            button.add_css_class("failed");
        }
        let weak = Rc::downgrade(self);
        let weak_ui = Rc::downgrade(ui);
        button.connect_clicked(move |_| {
            let (Some(view), Some(ui)) = (weak.upgrade(), weak_ui.upgrade()) else {
                return;
            };
            {
                let mut opened = view.opened.borrow_mut();
                if !opened.remove(&offset) {
                    opened.insert(offset);
                }
            }
            view.render(&ui);
        });
        let row = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
        row.append(&button);
        if open && let Some(result) = result {
            row.append(&result_label(result));
        }
        self.list.append(&row);
    }

    /// A permission or question raised during the work. Answers stay on
    /// Today, so this only leads there.
    fn request_row(&self, ui: &Rc<Ui>, request: &Value) {
        let kind = match request["kind"].as_str() {
            Some("permission") => tr!("権限の確認", "Permission"),
            Some("question") => tr!("質問", "Question"),
            Some("todo") => "TODO",
            _ => tr!("確認", "Request"),
        };
        let state = match request["status"].as_str() {
            Some("answered") => tr!("回答済み", "answered"),
            Some("expired") => tr!("期限切れ", "expired"),
            _ => tr!("回答待ち", "waiting"),
        };
        let mut head = format!("{kind} · {state}");
        if let Some(at) = request["created_at"]
            .as_i64()
            .and_then(|t| clock(t, "%H:%M"))
        {
            head = format!("{head} · {at}");
        }
        let block = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
        let title = text_label(&head);
        title.add_css_class("brief-note");
        block.append(&title);
        block.append(&text_label(request["summary"].as_str().unwrap_or_default()));
        if request["status"] == "open"
            && request["kind"] != "todo"
            && let Some(id) = request["request_id"].as_str()
        {
            let go = gtk4::Button::with_label(tr!("今日で答える →", "Answer on Today →"));
            daily::compact_action(&go);
            let weak = Rc::downgrade(ui);
            let id = id.to_owned();
            go.connect_clicked(move |_| {
                if let Some(ui) = weak.upgrade() {
                    daily::open_request(&ui, &id);
                }
            });
            block.append(&go);
        }
        block.add_css_class("conversation-request");
        self.list.append(&block);
    }
}

fn text_label(text: &str) -> gtk4::Label {
    let label = gtk4::Label::new(Some(text));
    label.set_xalign(0.);
    label.set_wrap(true);
    label.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
    label
}

fn result_label(result: &Value) -> gtk4::Label {
    let mut text = result["text"].as_str().unwrap_or_default().to_owned();
    if result["truncated"] == true {
        let lines = result["lines"].as_u64().unwrap_or(0);
        text.push_str(&tr_format!(
            "\n（全 {lines} 行のうち先頭と末尾だけ）",
            "\n(first and last lines of {lines})"
        ));
    }
    let label = text_label(&text);
    label.set_selectable(true);
    label.set_margin_start(16);
    label.add_css_class("command-text");
    label
}

fn task_status(status: &str) -> &str {
    match status {
        "active" => tr!("実行中", "running"),
        "done" => tr!("完了", "done"),
        "failed" => tr!("失敗", "failed"),
        "cancelled" => tr!("取り消し", "cancelled"),
        "queued" => tr!("待機中", "queued"),
        "held" => tr!("保留", "held"),
        other => other,
    }
}

fn clock(unix: i64, format: &str) -> Option<String> {
    glib::DateTime::from_unix_local(unix)
        .ok()?
        .format(format)
        .ok()
        .map(|s| s.to_string())
}

fn time_of(entry: &Value) -> Option<i64> {
    glib::DateTime::from_iso8601(entry["ts"].as_str()?, None)
        .ok()
        .map(|t| t.to_unix())
}

/// The request part of the prompt Ryugu starts a worker with, without the
/// rules every worker gets.
fn request_body(text: &str) -> Option<&str> {
    let rest = text.strip_prefix(WORKER_PROMPT)?;
    let body = rest.split_once("\n\n").map_or("", |(_, body)| body);
    let body = body.split("\n\nRules:\n").next().unwrap_or(body).trim();
    Some(if body.is_empty() {
        rest.lines().next().unwrap_or(rest)
    } else {
        body
    })
}

enum Item<'a> {
    Task(usize, &'a Value),
    Entry(&'a Value),
    Tool(&'a Value, Option<&'a Value>),
    Request(&'a Value),
    Report(&'a Value),
}

/// Orders the conversation under the task each part belongs to, by time,
/// with the requests raised and the result reported. When earlier lines
/// are not loaded, tasks that ended before them are left out too.
fn timeline<'a>(
    entries: &'a [Value],
    tasks: &'a [Value],
    requests: &'a [Value],
    partial: bool,
) -> Vec<Item<'a>> {
    // A line without a time belongs with the line before it.
    let mut last = None;
    let times: Vec<Option<i64>> = entries
        .iter()
        .map(|entry| {
            last = time_of(entry).or(last);
            last
        })
        .collect();
    // A task not started yet sorts after everything.
    let starts: Vec<i64> = tasks
        .iter()
        .map(|t| {
            t["started_at"]
                .as_i64()
                .unwrap_or(if t["status"] == "queued" {
                    i64::MAX
                } else {
                    t["created_at"].as_i64().unwrap_or(i64::MAX)
                })
        })
        .collect();
    let task_at = |time: Option<i64>| {
        let time = time?;
        starts
            .iter()
            .enumerate()
            .filter(|(_, start)| **start <= time)
            .max_by_key(|(i, start)| (**start, *i))
            .map(|(i, _)| i)
    };
    let results: HashMap<&str, usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, e)| e["kind"] == "tool_result")
        .filter_map(|(i, e)| Some((e["tool_use_id"].as_str()?, i)))
        .collect();
    let paired: HashSet<usize> = entries
        .iter()
        .filter(|e| e["kind"] == "tool_use")
        .filter_map(|e| results.get(e["id"].as_str()?).copied())
        .collect();
    let mut loose = Vec::new();
    let mut by_task: Vec<Vec<(Option<i64>, usize)>> = vec![Vec::new(); tasks.len()];
    for (i, time) in times.iter().enumerate() {
        if paired.contains(&i) {
            continue;
        }
        match task_at(*time) {
            Some(task) => by_task[task].push((*time, i)),
            None => loose.push(i),
        }
    }
    let first = if partial {
        by_task.iter().position(|e| !e.is_empty()).unwrap_or(0)
    } else {
        0
    };
    let item = |i: usize| -> Item<'a> {
        let entry = &entries[i];
        if entry["kind"] == "tool_use" {
            let result = entry["id"]
                .as_str()
                .and_then(|id| results.get(id))
                .map(|r| &entries[*r]);
            Item::Tool(entry, result)
        } else {
            Item::Entry(entry)
        }
    };
    let mut out: Vec<Item<'a>> = loose.into_iter().map(item).collect();
    for (index, task) in tasks.iter().enumerate().skip(first) {
        out.push(Item::Task(index, task));
        let mut asks: Vec<&Value> = requests
            .iter()
            .filter(|r| r["task_id"] == task["task_id"])
            .collect();
        asks.sort_by_key(|r| r["created_at"].as_i64().unwrap_or(0));
        let mut asks = asks.into_iter().peekable();
        for &(time, i) in &by_task[index] {
            while let Some(ask) =
                asks.next_if(|r| time.is_some_and(|t| r["created_at"].as_i64().unwrap_or(0) < t))
            {
                out.push(Item::Request(ask));
            }
            out.push(item(i));
        }
        out.extend(asks.map(Item::Request));
        if task["status"] == "done"
            && task["result_summary"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        {
            out.push(Item::Report(task));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(items: &[Item<'_>]) -> Vec<String> {
        items
            .iter()
            .map(|item| match item {
                Item::Task(i, _) => format!("task{}", i + 1),
                Item::Entry(e) => e["text"].as_str().unwrap_or_default().to_owned(),
                Item::Tool(t, r) => format!(
                    "{}:{}",
                    t["summary"].as_str().unwrap_or_default(),
                    r.map_or("-", |r| r["text"].as_str().unwrap_or_default())
                ),
                Item::Request(r) => format!("ask:{}", r["summary"].as_str().unwrap_or_default()),
                Item::Report(t) => format!(
                    "report:{}",
                    t["result_summary"].as_str().unwrap_or_default()
                ),
            })
            .collect()
    }

    // 2026-01-01T00:00:00Z is 1767225600.
    const T0: i64 = 1_767_225_600;

    fn at(secs: i64) -> String {
        glib::DateTime::from_unix_utc(T0 + secs)
            .unwrap()
            .format_iso8601()
            .unwrap()
            .to_string()
    }

    #[test]
    fn parts_go_under_their_task_with_requests_and_results() {
        let entries = vec![
            json!({"offset":0,"ts":at(10),"kind":"assistant","text":"one"}),
            json!({"offset":1,"ts":at(20),"kind":"tool_use","id":"t1","tool":"Bash","summary":"ls"}),
            json!({"offset":2,"ts":at(21),"kind":"tool_result","tool_use_id":"t1","text":"out"}),
            json!({"offset":3,"kind":"assistant","text":"no time"}),
            json!({"offset":4,"ts":at(110),"kind":"assistant","text":"two"}),
            json!({"offset":5,"ts":at(130),"kind":"tool_result","tool_use_id":"gone","text":"orphan"}),
        ];
        let tasks = vec![
            json!({"task_id":"a","created_at":T0,"started_at":T0+5,"status":"done","result_summary":"fixed"}),
            json!({"task_id":"b","created_at":T0+50,"started_at":T0+100,"status":"active"}),
            json!({"task_id":"c","created_at":T0+1,"status":"queued"}),
        ];
        let requests = vec![
            json!({"task_id":"b","summary":"later","created_at":T0+200}),
            json!({"task_id":"b","summary":"may I","created_at":T0+120}),
        ];
        assert_eq!(
            kinds(&timeline(&entries, &tasks, &requests, false)),
            [
                "task1",
                "one",
                "ls:out",
                "no time",
                "report:fixed",
                "task2",
                "two",
                "ask:may I",
                "orphan",
                "ask:later",
                "task3"
            ]
        );
        // Without the earlier lines, the first task is left out.
        assert_eq!(
            kinds(&timeline(&entries[4..], &tasks, &requests, true)),
            ["task2", "two", "ask:may I", "orphan", "ask:later", "task3"]
        );
        // Lines from before any task stay first.
        let early = vec![json!({"offset":0,"ts":at(1),"kind":"assistant","text":"early"})];
        assert_eq!(
            kinds(&timeline(&early, &tasks[..1], &[], false)),
            ["early", "task1", "report:fixed"]
        );
    }

    #[test]
    fn the_worker_prompt_shows_only_the_request() {
        let prompt = "You are a Ryugu worker. Task: Fix login\n\nMake expired tokens return 401.\n\nRules:\n- Keep all work inside";
        assert_eq!(
            request_body(prompt),
            Some("Make expired tokens return 401.")
        );
        assert_eq!(
            request_body("You are a Ryugu worker. Task: Title only\n\n\n\nRules:\n- x"),
            Some("Title only")
        );
        assert_eq!(request_body("please also run the tests"), None);
    }

    #[test]
    fn facts_follow_the_workers_tasks_and_requests() {
        let snap = json!({
            "workers":[{"worker_id":"w","host":"build","latest_task_id":"b"}],
            "tasks":[
                {"task_id":"a","worker_id":"w","status":"done"},
                {"task_id":"b","worker_id":"w","status":"done","attempt":{"attempt_id":"x"}},
                {"task_id":"z","worker_id":"other","status":"active"}
            ],
            "inbox":[{"request_id":"r","task_id":"b","status":"open"},{"request_id":"q","task_id":"z","status":"open"}]
        });
        let (remote, key, done) = facts(&snap, "w");
        assert!(remote);
        assert_eq!(done.as_deref(), Some("b"));
        let mut changed = snap.clone();
        changed["inbox"][0]["status"] = json!("answered");
        assert_ne!(facts(&changed, "w").1, key);
        let mut elsewhere = snap.clone();
        elsewhere["inbox"][1]["status"] = json!("answered");
        assert_eq!(facts(&elsewhere, "w").1, key);
        let local = json!({"workers":[{"worker_id":"w","host":"local","active_task_id":"a"}],
            "tasks":[{"task_id":"a","worker_id":"w","status":"active"}]});
        assert!(!facts(&local, "w").0);
        assert_eq!(facts(&local, "w").2, None);
    }
}
