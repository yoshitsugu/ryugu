//! The 作業ログ tab: what a worker said and ran, read from its tool's
//! transcript while the tab is shown, or what its last run printed when there
//! is none. Like terminal content, the transcript
//! may hold secrets, so it stays in this tab and never enters the snapshot
//! or Chief. One tab follows the worker last opened.
use super::{Ui, Value, attention, call_async, daily, language, mark_request_error, spaces};
use gtk4::glib;
use gtk4::prelude::*;
use ryugu_client::ClientError;
use ryugu_core::transcript;
use serde_json::json;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

// A little under the 1 s refresh that drives the polls, so a tick that
// comes a few milliseconds early is not skipped.
const LOCAL_POLL: Duration = Duration::from_millis(900);
// Each read of a remote transcript is an SSH round trip.
const REMOTE_POLL: Duration = Duration::from_millis(2900);
// A remote read can make four SSH reads of the transcript and one of the
// output, of up to 30 s each, as in the CLI.
pub(super) const TIMEOUT: Duration = Duration::from_secs(160);
// A long follow drops the oldest lines; scrolling back reads them again.
const KEEP: usize = 2000;
// Rows drawn at once; each redraw builds them all again.
const PAGE: usize = 300;
pub(super) const WORKER_PROMPT: &str = "You are a Ryugu worker. Task: ";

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
    // The standard output as drawn. Its text changes in place: a screen can
    // change with every read, and drawing the list again would drop the focus
    // and any selection in it.
    output: RefCell<Option<gtk4::Label>>,
    follow_up: gtk4::Button,
    follow_up_task: RefCell<Option<String>>,
    data: RefCell<Data>,
    // Tool rows shown other than the fold setting says, by tool call id.
    flipped: RefCell<HashSet<String>>,
    // Tasks whose result report is drawn, so it counts as seen.
    reported: RefCell<HashSet<String>>,
    position: Cell<spaces::ChatAt>,
    // Set while a redraw waits for layout, so the clamped scroll value of
    // the half-built list is not taken for the reader's position.
    rendering: Cell<bool>,
    // Distance from the bottom to keep after earlier lines are added above.
    anchor: Cell<Option<f64>>,
    shown: Cell<usize>,
    hidden: Cell<usize>,
    drawn: Cell<usize>,
    want_earlier: Cell<bool>,
    earlier_inflight: Cell<Gate>,
}

/// A read under way, by the connection it went out on. A reconnect drops
/// its reply, which would have released the gate, so the gate then no
/// longer holds the next read back.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(super) struct Gate(Option<u64>);

impl Gate {
    pub(super) fn sent_on(connection: u64) -> Self {
        Self(Some(connection))
    }

    pub(super) fn busy(self, connection: u64) -> bool {
        self.0 == Some(connection)
    }
}

#[derive(Default)]
pub(super) struct Data {
    pub(super) loaded: bool,
    // A failure that asking again will not fix, such as a daemon without
    // the method; polling waits for the tab to be opened again.
    pub(super) stopped: bool,
    last_poll: Option<Instant>,
    history_key: String,
    pub(super) available: Option<bool>,
    // What the last run printed, without a transcript or after it failed.
    output: String,
    // The run that printed it.
    output_run: Value,
    // Why the output could not be read.
    output_error: Option<String>,
    // The file the offsets count in, as the daemon named it.
    file: Value,
    // Seconds by which the clock of the worker's host is ahead, at least: a
    // read that took long says less.
    pub(super) clock_ahead: Option<i64>,
    start: u64,
    end: u64,
    pub(super) entries: Vec<Value>,
    // Calls that failed whose result is on a page not read yet.
    failed: Vec<Value>,
    tasks: Vec<Value>,
    requests: Vec<Value>,
    title: String,
    host: String,
    note: Option<String>,
    // What the daemon says of the history as of the last read.
    notice: Option<String>,
    pub(super) error: Option<String>,
    read_at: Option<i64>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Read {
    Tail,
    After,
    Before,
}

impl Data {
    /// The next read when one is due, and its parameters. The reply names the
    /// host; `remote`, from the snapshot, is only a guess before it and lacks
    /// workers of other spaces.
    pub(super) fn next_read(&mut self, worker: &str, remote: bool) -> Option<(Read, Value)> {
        let remote = if self.loaded {
            self.host != "local"
        } else {
            remote
        };
        let interval = if remote { REMOTE_POLL } else { LOCAL_POLL };
        if self.stopped || self.last_poll.is_some_and(|at| at.elapsed() < interval) {
            return None;
        }
        self.last_poll = Some(Instant::now());
        let mut params = json!({"worker_id": worker, "output": true});
        if self.loaded && self.available == Some(true) {
            params["after"] = json!(self.end);
            params["file"] = self.file.clone();
            Some((Read::After, params))
        } else {
            Some((Read::Tail, params))
        }
    }

    /// Takes a failed read in. Once loaded, a failure only waits for the next
    /// poll.
    pub(super) fn fail(&mut self, error: &ClientError) {
        self.error = Some(error.to_string());
        self.stopped = !self.loaded && permanent(error);
    }

    /// Takes a reply in; true when there is something new to draw.
    /// `following` is false while the reader is up in the history, which
    /// then must not be trimmed away.
    pub(super) fn absorb(
        &mut self,
        value: &Value,
        read: Read,
        history: Option<String>,
        following: bool,
        now: i64,
    ) -> bool {
        let mut changed = !self.loaded;
        self.loaded = true;
        self.error = None;
        self.read_at = Some(now);
        if let Some(title) = value["title"].as_str()
            && title != self.title
        {
            title.clone_into(&mut self.title);
            changed = true;
        }
        value["host"]
            .as_str()
            .unwrap_or_default()
            .clone_into(&mut self.host);
        if let Some(key) = history {
            let tasks = value["tasks"].as_array().cloned().unwrap_or_default();
            let requests = value["requests"].as_array().cloned().unwrap_or_default();
            // A new key alone redraws too: a request's revision is only in
            // the snapshot, and its block is drawn from there.
            changed |= tasks != self.tasks || requests != self.requests || key != self.history_key;
            self.tasks = tasks;
            self.requests = requests;
            self.history_key = key;
        }
        let available = value["available"] == true;
        changed |= self.available != Some(available);
        self.available = Some(available);
        // Reading back does not ask for the output.
        if read != Read::Before {
            let error = value["output_error"].as_str();
            changed |= error != self.output_error.as_deref();
            self.output_error = error.map(str::to_owned);
            let output = value["output"].as_str().unwrap_or_default().trim_end();
            // What another run printed is not this one's.
            let another = self.output_run != value["output_run"];
            if another && !self.output.is_empty() {
                changed = true;
                self.output.clear();
            }
            self.output_run = value["output_run"].clone();
            // What was read last stays when it cannot be read again.
            if error.is_none() && output != self.output {
                // New text goes into the label drawn already.
                changed |= output.is_empty() || self.output.is_empty();
                output.clone_into(&mut self.output);
            }
        }
        if read != Read::Before {
            let notice = value["notice"].as_str();
            changed |= notice != self.notice.as_deref();
            self.notice = notice.map(str::to_owned);
        }
        // A note on a skipped line comes once; the next reads say nothing.
        let note = value["note"].as_str().map(str::to_owned);
        if note.is_some() || read != Read::After || value["reset"] == true {
            changed |= note != self.note;
            self.note = note;
        }
        if !available {
            changed |= !self.entries.is_empty();
            self.entries.clear();
            self.failed.clear();
            return changed;
        }
        self.file = value["file"].clone();
        // What an earlier read said holds until the clock is set back.
        let most = value["clock_ahead_max"].as_i64();
        let known = self.clock_ahead;
        self.clock_ahead = known
            .filter(|known| most.is_none_or(|most| *known <= most))
            .max(value["clock_ahead"].as_i64());
        let entries = value["entries"].as_array().cloned().unwrap_or_default();
        let start = value["start"].as_u64().unwrap_or(0);
        let end = value["end"].as_u64().unwrap_or(0);
        let reset = value["reset"] == true;
        match read {
            Read::Before if reset => {
                // The file was replaced while scrolling back: read it anew.
                let old = std::mem::take(self);
                *self = Self {
                    title: old.title,
                    host: old.host,
                    output: old.output,
                    output_run: old.output_run,
                    output_error: old.output_error,
                    ..Self::default()
                };
                return true;
            }
            Read::Before => {
                self.entries.splice(0..0, entries);
                transcript::settle(&mut self.entries, &mut self.failed);
                self.start = start;
                return true;
            }
            Read::Tail => changed = true,
            Read::After if reset => changed = true,
            Read::After => {
                if !entries.is_empty() {
                    changed = true;
                    self.entries.extend(entries);
                    transcript::settle(&mut self.entries, &mut self.failed);
                }
                self.end = end;
                if following {
                    self.trim();
                }
                return changed;
            }
        }
        self.entries = entries;
        self.failed.clear();
        transcript::settle(&mut self.entries, &mut self.failed);
        self.start = start;
        self.end = end;
        changed
    }

    /// Drops the oldest lines past `KEEP`, whole lines only, so reading
    /// back from `start` brings every part of them again.
    fn trim(&mut self) {
        if self.entries.len() <= KEEP {
            return;
        }
        let mut cut = self.entries.len() - KEEP;
        let offset = |e: &Value| e["offset"].as_u64();
        while cut < self.entries.len()
            && offset(&self.entries[cut]) == offset(&self.entries[cut - 1])
        {
            cut += 1;
        }
        if cut == self.entries.len() {
            return;
        }
        self.entries.drain(..cut);
        self.start = offset(&self.entries[0]).unwrap_or(self.start);
    }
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
        // A read for the previous worker may still be under way. Its reply
        // is dropped, but the next read waits for it (see `request`).
        *view.data.borrow_mut() = Data::default();
        view.flipped.borrow_mut().clear();
        view.position.set(spaces::ChatAt::Bottom);
        view.anchor.set(None);
        view.want_earlier.set(false);
        view.earlier_inflight.set(Gate::default());
        view.shown.set(PAGE);
        view.drawn.set(0);
        let title = worker_title(ui, worker_id);
        view.tab_label.set_text(&tab_text(&title));
        view.data.borrow_mut().title = title;
        view.render(ui, false);
    }
    view.data.borrow_mut().stopped = false;
    if let Some(pos) = ui.notebook.page_num(&view.page) {
        ui.notebook.set_current_page(Some(pos));
    }
    poll(ui);
}

/// Closes the tab, as its × does.
pub(super) fn close(ui: &Ui) {
    // Released before the page goes: removing it switches pages, which
    // reads the tab again.
    let view = ui.conversation.borrow_mut().take();
    if let Some(view) = view
        && let Some(pos) = ui.notebook.page_num(&view.page)
    {
        ui.notebook.remove_page(Some(pos));
    }
}

/// Redraws the open tab from the data it holds, for reconnect cleanup:
/// the cleared callbacks would have turned the answer buttons back on,
/// and a read that changes nothing never re-renders.
pub(super) fn redraw(ui: &Rc<Ui>) {
    let Some(view) = ui.conversation.borrow().clone() else {
        return;
    };
    view.render(ui, false);
}

/// The worker whose conversation is on screen, if the tab is showing.
fn shown_worker(ui: &Ui) -> Option<String> {
    let view = ui.conversation.borrow().clone()?;
    (ui.daily.tools_visible() && ui.notebook.current_page() == ui.notebook.page_num(&view.page))
        .then(|| view.worker.borrow().clone())
}

/// The tasks whose result report the tab draws, while it is showing.
pub(super) fn shown_reports(ui: &Ui) -> Option<Vec<String>> {
    shown_worker(ui)?;
    let view = ui.conversation.borrow().clone()?;
    let reported = view.reported.borrow();
    Some(reported.iter().cloned().collect())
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
    let facts = {
        let state = ui.state.borrow();
        facts(&state.snapshot, &worker)
    };
    view.follow_up.set_visible(facts.follow_up.is_some());
    *view.follow_up_task.borrow_mut() = facts.follow_up;
    let connection = *ui.generation.borrow();
    let mut data = view.data.borrow_mut();
    if data.stopped {
        return;
    }
    if data.loaded && data.history_key != facts.history_key {
        // A report drawn before may be for an earlier finish of the task.
        view.reported.borrow_mut().clear();
    }
    if ui.state.borrow().transcript_read.busy(connection) {
        return;
    }
    let history = !data.loaded || data.history_key != facts.history_key;
    let Some((read, mut params)) = data.next_read(&worker, facts.remote) else {
        return;
    };
    params["history"] = json!(history);
    drop(data);
    request(
        ui,
        &view,
        params,
        read,
        history.then_some(facts.history_key),
    );
}

/// Sends one read. Only one is under way at a time, for whichever view or
/// worker: the gate is the app's, not the view's, so closing the tab or
/// moving it to another worker does not let reads pile up on the daemon
/// and in the client's few workers. Its reply releases the gate even when
/// it is dropped.
fn request(ui: &Rc<Ui>, view: &Rc<View>, params: Value, read: Read, history: Option<String>) {
    ui.state.borrow_mut().transcript_read = Gate::sent_on(*ui.generation.borrow());
    let generation = view.generation.get();
    let view2 = Rc::clone(view);
    let ui2 = Rc::clone(ui);
    call_async(ui, "worker_transcript", params, TIMEOUT, move |result| {
        ui2.state.borrow_mut().transcript_read = Gate::default();
        let open = ui2
            .conversation
            .borrow()
            .as_ref()
            .is_some_and(|view| Rc::ptr_eq(view, &view2));
        if !open || view2.generation.get() != generation {
            return;
        }
        if read == Read::Before {
            view2.earlier_inflight.set(Gate::default());
        }
        match result {
            Ok(value) => {
                if read == Read::Before {
                    // Keep the reader's place, as laid out when the lines come.
                    let adj = view2.scroll.vadjustment();
                    view2.anchor.set(Some(adj.upper() - adj.value()));
                }
                let following = matches!(view2.position.get(), spaces::ChatAt::Bottom);
                let changed = view2.data.borrow_mut().absorb(
                    &value,
                    read,
                    history,
                    following,
                    super::now_unix(),
                );
                if changed {
                    view2
                        .tab_label
                        .set_text(&tab_text(&view2.data.borrow().title));
                    view2.render(&ui2, read == Read::Before);
                } else {
                    view2.update_footer(&ui2);
                    if let Some(label) = &*view2.output.borrow() {
                        let output = plain(&view2.data.borrow().output).into_owned();
                        if label.text() != output {
                            label.set_text(&output);
                        }
                    }
                }
                if view2.want_earlier.take() {
                    let weak = Rc::downgrade(&view2);
                    let weak_ui = Rc::downgrade(&ui2);
                    after_layout(&view2.list, move || {
                        if let (Some(view), Some(ui)) = (weak.upgrade(), weak_ui.upgrade()) {
                            view.earlier(&ui);
                        }
                    });
                }
            }
            Err(error) => {
                mark_request_error(&ui2, &error);
                view2.want_earlier.set(false);
                let loaded = {
                    let mut data = view2.data.borrow_mut();
                    data.fail(&error);
                    data.loaded
                };
                if loaded {
                    view2.update_footer(&ui2);
                } else {
                    view2.render(&ui2, false);
                }
            }
        }
    });
}

/// Whether asking again cannot help: a daemon without the method, a worker
/// that is gone, a role that may not read. A failed read of the file, as
/// over SSH to a host that is briefly out of reach, comes back `internal`
/// and is asked again at the next poll.
fn permanent(error: &ClientError) -> bool {
    !error.is_transport() && error.code() != Some("internal")
}

/// Runs `f` once the widget's next frame is laid out.
fn after_layout(widget: &impl IsA<gtk4::Widget>, f: impl FnOnce() + 'static) {
    let f = RefCell::new(Some(f));
    widget.add_tick_callback(move |_, _| {
        if let Some(f) = f.take() {
            // The frame lays out after its tick callbacks; an idle added
            // now runs after that.
            glib::idle_add_local_once(f);
        }
        glib::ControlFlow::Break
    });
}

struct Facts {
    remote: bool,
    // Changes when the worker's tasks or requests do, so their history is
    // read again.
    history_key: String,
    // The worker's finished task, which can take a follow-up.
    follow_up: Option<String>,
}

fn facts(snap: &Value, worker_id: &str) -> Facts {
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
        .map(|i| json!([i["request_id"], i["status"], i["revision"]]))
        .collect();
    let history_key = json!([
        tasks
            .iter()
            .map(|t| json!([t["task_id"], t["status"], t["attempt"]["attempt_id"]]))
            .collect::<Vec<_>>(),
        requests
    ])
    .to_string();
    let follow_up = worker
        .and_then(|w| attention::worker_task_id(w))
        .filter(|id| {
            tasks
                .iter()
                .any(|t| t["task_id"] == *id && t["status"] == "done")
        })
        .map(str::to_owned);
    Facts {
        remote,
        history_key,
        follow_up,
    }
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
    tr_format!("作業ログ {short}", "Log {short}")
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
        // Drawn like the tab actions above them: same height, fill and
        // gap, so the two rows read as one block on the right.
        for toggle in [&fold, &thinking] {
            toggle.add_css_class("inline-action");
            toggle.add_css_class("conversation-toggle");
            toggle.set_height_request(28);
            toggle.set_valign(gtk4::Align::Center);
        }
        language::bind(&fold, |b| b.set_label(tr!("ツールを畳む", "Fold tools")));
        language::bind(&thinking, |b| {
            b.set_label(tr!("思考を表示", "Show thinking"));
        });
        let bar = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        bar.set_margin_top(8);
        // The tab strip's buttons sit 1 px in from the page edge.
        bar.set_margin_end(1);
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
            output: RefCell::default(),
            follow_up,
            follow_up_task: RefCell::default(),
            data: RefCell::default(),
            flipped: RefCell::default(),
            reported: RefCell::default(),
            position: Cell::new(spaces::ChatAt::Bottom),
            rendering: Cell::new(false),
            anchor: Cell::new(None),
            shown: Cell::new(PAGE),
            hidden: Cell::new(0),
            drawn: Cell::new(0),
            want_earlier: Cell::new(false),
            earlier_inflight: Cell::default(),
        });
        view.connect(ui, &close);
        view
    }

    fn connect(self: &Rc<Self>, ui: &Rc<Ui>, close: &gtk4::Button) {
        let weak_ui = Rc::downgrade(ui);
        close.connect_clicked(move |_| {
            if let Some(ui) = weak_ui.upgrade() {
                self::close(&ui);
            }
        });
        let weak = Rc::downgrade(self);
        let weak_ui = Rc::downgrade(ui);
        self.fold.connect_toggled(move |_| {
            if let (Some(view), Some(ui)) = (weak.upgrade(), weak_ui.upgrade()) {
                view.flipped.borrow_mut().clear();
                view.render(&ui, false);
            }
        });
        let weak = Rc::downgrade(self);
        let weak_ui = Rc::downgrade(ui);
        self.thinking.connect_toggled(move |_| {
            if let (Some(view), Some(ui)) = (weak.upgrade(), weak_ui.upgrade()) {
                view.render(&ui, false);
            }
        });
        let weak = Rc::downgrade(self);
        let weak_ui = Rc::downgrade(ui);
        // Runs inside the language switch, so render must not bind again.
        language::bind(&self.page, move |_| {
            if let (Some(view), Some(ui)) = (weak.upgrade(), weak_ui.upgrade()) {
                view.tab_label
                    .set_text(&tab_text(&view.data.borrow().title));
                view.render(&ui, false);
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
        // As in the chat: the range is known only after layout, so the
        // position is put back afterwards.
        let adj = self.scroll.vadjustment();
        let weak = Rc::downgrade(self);
        adj.connect_changed(move |adj| {
            let weak = weak.clone();
            let adj = adj.clone();
            glib::idle_add_local_once(move || {
                // A redraw puts the position back itself once laid out.
                if let Some(view) = weak.upgrade()
                    && !view.rendering.get()
                {
                    view.position.get().apply(&adj);
                }
            });
        });
        let weak = Rc::downgrade(self);
        adj.connect_value_changed(move |adj| {
            if let Some(view) = weak.upgrade()
                && !view.rendering.get()
            {
                view.position.set(spaces::ChatAt::read(adj));
            }
        });
    }

    fn earlier(self: &Rc<Self>, ui: &Rc<Ui>) {
        let connection = *ui.generation.borrow();
        if self.earlier_inflight.get().busy(connection) {
            return;
        }
        if self.hidden.get() > 0 {
            let adj = self.scroll.vadjustment();
            self.shown.set(self.shown.get() + PAGE);
            self.anchor.set(Some(adj.upper() - adj.value()));
            self.render(ui, false);
            return;
        }
        let data = self.data.borrow();
        if data.start == 0 {
            return;
        }
        if ui.state.borrow().transcript_read.busy(connection) {
            // Asked once a read of this view comes back.
            self.want_earlier.set(true);
            return;
        }
        let params = json!({
            "worker_id": *self.worker.borrow(),
            "before": data.start,
            "file": data.file,
            "history": false,
            "output": false,
        });
        drop(data);
        self.earlier_inflight.set(Gate::sent_on(connection));
        request(ui, self, params, Read::Before, None);
    }

    fn update_footer(&self, ui: &Ui) {
        let d = self.data.borrow();
        let worker = self.worker.borrow();
        let status = {
            let state = ui.state.borrow();
            let snap = &state.snapshot;
            snap["workers"]
                .as_array()
                .and_then(|workers| workers.iter().find(|w| w["worker_id"] == *worker))
                .and_then(attention::worker_task_id)
                .and_then(|id| {
                    snap["tasks"]
                        .as_array()
                        .and_then(|tasks| tasks.iter().find(|t| t["task_id"] == id))
                })
                .map(|task| daily::status(task).to_owned())
        };
        let mut parts: Vec<String> = status.into_iter().collect();
        if let Some(at) = d.read_at.and_then(|t| clock(t, "%H:%M:%S")) {
            parts.push(tr_format!("{at} に読み込み", "Read at {at}"));
        }
        let mut text = parts.join(" · ");
        if let Some(error) = &d.error {
            text = tr_format!(
                "{text}\n作業ログを読めませんでした: {error}",
                "{text}\nCould not read the work log: {error}"
            );
        }
        self.footer.set_text(text.trim());
    }

    /// Draws the list again. `before` says earlier lines were just read.
    fn render(self: &Rc<Self>, ui: &Rc<Ui>, before: bool) {
        self.rendering.set(true);
        // As in the chat, the range is known only after layout; this runs
        // then whether or not the height changed.
        let weak = Rc::downgrade(self);
        after_layout(&self.list, move || {
            let Some(view) = weak.upgrade() else { return };
            let adj = view.scroll.vadjustment();
            if let Some(from_bottom) = view.anchor.take() {
                adj.set_value(adj.upper() - from_bottom);
                view.position.set(spaces::ChatAt::read(&adj));
            } else {
                view.position.get().apply(&adj);
            }
            view.rendering.set(false);
        });
        while let Some(child) = self.list.first_child() {
            self.list.remove(&child);
        }
        self.reported.borrow_mut().clear();
        let d = self.data.borrow();
        let mut header = vec![d.title.clone()];
        if !d.host.is_empty() {
            header.push(d.host.clone());
        }
        if !d.tasks.is_empty() {
            header.push(tr_format!("タスク {} 件", "Tasks: {}", d.tasks.len()));
        }
        self.header.set_text(&header.join(" · "));
        if !d.loaded {
            match &d.error {
                Some(error) => self.note(&tr_format!(
                    "作業ログを読めませんでした: {error}",
                    "Could not read the work log: {error}"
                )),
                None => self.note(tr!("作業ログを読み込み中…", "Loading work log…")),
            }
        } else if d.available == Some(false) && d.notice.is_none() {
            self.note(d.note.as_deref().unwrap_or(if d.output.is_empty() {
                tr!(
                    "ワーカーの履歴はありません。作業を始める前か、履歴を読めない種類のワーカーです。Ryugu の記録だけを出します。",
                    "This worker has no history. The work has not started, or Ryugu cannot read this kind of worker's history. Only Ryugu's records are shown."
                )
            } else {
                tr!(
                    "ワーカーの履歴はありません。代わりに標準出力を表示しています。",
                    "This worker has no history. Its standard output is shown instead."
                )
            }));
        } else {
            for note in [&d.note, &d.notice].into_iter().flatten() {
                self.note(note);
            }
        }
        let mut items = timeline(&d.entries, &d.tasks, &d.requests, d.start > 0);
        if !self.thinking.is_active() {
            items.retain(|item| !matches!(item, Item::Entry(e) if e["kind"] == "thinking"));
        }
        let following = matches!(self.position.get(), spaces::ChatAt::Bottom);
        let (shown, hidden) = paging(
            items.len(),
            self.drawn.get(),
            self.shown.get(),
            following,
            before,
        );
        self.shown.set(shown);
        self.drawn.set(items.len());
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
        if d.loaded && items.is_empty() && d.available == Some(true) {
            self.note(tr!("まだ何も記録されていません。", "Nothing recorded yet."));
        }
        for item in items.into_iter().skip(hidden) {
            self.item(ui, &item);
        }
        *self.output.borrow_mut() = (!d.output.is_empty()).then(|| {
            self.text_block(
                tr!("標準出力", "Standard output"),
                &d.output,
                Some("command-text"),
            )
        });
        // Down here, where the output is and the view opens.
        if let Some(error) = &d.output_error {
            self.note(&tr_format!(
                "標準出力を読めませんでした: {error}",
                "Could not read the standard output: {error}"
            ));
        }
        drop(d);
        self.update_footer(ui);
        // A result report may be on screen now; the operator can leave the
        // tab before the next snapshot would notice. Only while the tab
        // shows: `open` draws before it switches to the tab, and the page
        // shown then is not this one.
        if shown_worker(ui).is_some() {
            super::mark_selected_seen(ui);
        }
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
                let at = daily::time(if task["started_at"].is_i64() {
                    &task["started_at"]
                } else {
                    &task["created_at"]
                });
                if !at.is_empty() {
                    parts.push(at);
                }
                // The snapshot also knows whether a running task waits.
                let status = {
                    let state = ui.state.borrow();
                    state.snapshot["tasks"]
                        .as_array()
                        .and_then(|tasks| tasks.iter().find(|t| t["task_id"] == task["task_id"]))
                        .map_or_else(
                            || daily::status(task).to_owned(),
                            |t| daily::status(t).to_owned(),
                        )
                };
                parts.push(status);
                let label = text_label(&format!("── {} ──", parts.join(" · ")));
                label.set_xalign(0.5);
                label.add_css_class("hint");
                label.set_margin_top(6);
                self.list.append(&label);
            }
            Item::Report(task) => {
                if let Some(id) = task["task_id"].as_str() {
                    self.reported.borrow_mut().insert(id.to_owned());
                }
                self.block(
                    tr!("完了報告", "Result"),
                    task["result_summary"].as_str().unwrap_or_default(),
                    None,
                );
            }
            Item::Request(request) => self.request_row(ui, request),
            Item::Tool(tool, result) => self.tool(tool, *result),
            Item::Entry(entry) => self.entry(entry),
        }
    }

    fn entry(self: &Rc<Self>, entry: &Value) {
        let at = time_of(entry).and_then(|t| clock(t, "%H:%M"));
        let with_time = |who: &str| match &at {
            Some(at) => format!("{who} · {at}"),
            None => who.to_owned(),
        };
        let text = entry["text"].as_str().unwrap_or_default();
        match entry["kind"].as_str() {
            Some("user") => match request_body(text) {
                Some(body) => self.block(&with_time(tr!("依頼", "Request")), body, None),
                None => self.block(&with_time(tr!("入力", "Input")), text, None),
            },
            Some("assistant") => self.block(&with_time(tr!("ワーカー", "Worker")), text, None),
            Some("thinking") if self.thinking.is_active() => {
                self.block(&with_time(tr!("思考", "Thinking")), text, Some("hint"));
            }
            Some("thinking") => {}
            Some("compact") => self.block(
                tr!(
                    "ここまでの会話の要約",
                    "Summary of the earlier conversation"
                ),
                text,
                Some("hint"),
            ),
            Some("tool_result") => self.tool(entry, None),
            _ => self.block(
                tr!("読めなかった行", "Unreadable line"),
                text,
                Some("command-text"),
            ),
        }
    }

    fn block(&self, who: &str, text: &str, class: Option<&str>) {
        self.text_block(who, text, class);
    }

    /// Adds a block and returns the label of its text.
    fn text_block(&self, who: &str, text: &str, class: Option<&str>) -> gtk4::Label {
        let head = text_label(who);
        head.add_css_class("brief-note");
        let body = text_label(text);
        body.set_selectable(true);
        if let Some(class) = class {
            body.add_css_class(class);
        }
        let block = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
        block.append(&head);
        block.append(&body);
        self.list.append(&block);
        body
    }

    /// One line per tool call; the result opens under it. Here every call
    /// without a result reads as running; `peek::steps` is stricter.
    fn tool(self: &Rc<Self>, tool: &Value, result: Option<&Value>) {
        let (head, result, key) = if tool["kind"] == "tool_use" {
            let name = tool["tool"].as_str().unwrap_or("?");
            let summary = tool["summary"].as_str().unwrap_or_default();
            (format!("{name}  {summary}"), result, &tool["id"])
        } else {
            (
                tr!("ツールの結果", "Tool result").to_owned(),
                Some(tool),
                &tool["tool_use_id"],
            )
        };
        // Several calls can share a line, so the call id tells them apart.
        let key = key
            .as_str()
            .map_or_else(|| format!("@{}", tool["offset"]), str::to_owned);
        let failed = result.is_some_and(|r| r["is_error"] == true);
        let mut head = head;
        if failed {
            head.push_str(tr!("  · 失敗", "  · failed"));
        } else if result.is_none() {
            head.push_str(tr!("  · 実行中", "  · running"));
        }
        let button = gtk4::Button::new();
        let label = gtk4::Label::new(None);
        label.set_xalign(0.);
        label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        label.add_css_class("command-text");
        button.set_child(Some(&label));
        button.add_css_class("flat");
        button.add_css_class("conversation-tool");
        if failed {
            button.add_css_class("failed");
        }
        let row = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
        row.append(&button);
        // Opening a row changes only that row, so focus and any selection
        // elsewhere stay.
        let show = {
            let row = row.downgrade();
            let result = result.cloned();
            move |open: bool| {
                let mark = if open { "▾" } else { "▸" };
                label.set_text(&plain(&format!("{mark} {head}")));
                let Some(row) = row.upgrade() else { return };
                if let Some(shown) = row.first_child().and_then(|b| b.next_sibling()) {
                    row.remove(&shown);
                }
                if open && let Some(result) = &result {
                    row.append(&result_label(result));
                }
            }
        };
        show(self.fold.is_active() == self.flipped.borrow().contains(&key));
        let weak = Rc::downgrade(self);
        button.connect_clicked(move |_| {
            let Some(view) = weak.upgrade() else { return };
            let mut flipped = view.flipped.borrow_mut();
            if !flipped.remove(&key) {
                flipped.insert(key.clone());
            }
            show(view.fold.is_active() == flipped.contains(&key));
        });
        self.list.append(&row);
    }

    /// A permission or question raised during the work. An open permission
    /// request of this space is answered here; other requests lead to Today.
    fn request_row(&self, ui: &Rc<Ui>, request: &Value) {
        let kind = match request["kind"].as_str() {
            Some("permission") => tr!("権限の確認", "Permission"),
            Some("question") => tr!("質問", "Question"),
            Some("todo") => "TODO",
            _ => tr!("確認", "Inbox item"),
        };
        let todo = request["kind"] == "todo";
        let state = match request["status"].as_str() {
            Some("answered") if todo => tr!("完了", "done"),
            Some("answered") => tr!("回答済み", "answered"),
            Some("expired") => tr!("期限切れ", "expired"),
            _ if todo => tr!("未完了", "open"),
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
        let open = request["status"] == "open" && !todo;
        let id = request["request_id"].as_str().unwrap_or_default();
        // The row as Today shows it now, with the revision the answer binds.
        let row = open
            .then(|| answerable(&ui.state.borrow().snapshot, id).cloned())
            .flatten();
        if let Some(row) = row {
            permission_block(ui, &block, &row);
            self.list.append(&block);
            return;
        }
        let summary = text_label(request["summary"].as_str().unwrap_or_default());
        block.append(&summary);
        if open && !id.is_empty() {
            let go = gtk4::Button::with_label(tr!("回答する", "Answer"));
            daily::compact_action(&go);
            go.add_css_class("edge-action");
            // Set off from the request text, which sits 2 px above it.
            go.set_margin_top(8);
            let weak = Rc::downgrade(ui);
            let id = id.to_owned();
            go.connect_clicked(move |_| {
                let Some(ui) = weak.upgrade() else { return };
                // Today shows only this space's open requests; the worker
                // may have moved to another space since this was drawn.
                if on_today(&ui.state.borrow().snapshot, &id) {
                    daily::answer_on_today(&ui, &id);
                } else {
                    super::set_status(
                        &ui,
                        tr!(
                            "この確認はこのスペースの「今日」にありません。回答済みか、ワーカーが別のスペースに移りました",
                            "This request is not on this space's Today: it was answered, or its worker moved to another space"
                        ),
                    );
                }
            });
            block.append(&go);
        }
        self.list.append(&block);
    }
}

/// An open permission request of this space, answered where it stands:
/// framed, the action and its context as Today shows them, then the
/// two answers. The answer is bound to the revision drawn.
fn permission_block(ui: &Rc<Ui>, block: &gtk4::Box, row: &Value) {
    block.add_css_class("pending-request");
    let payload = &row["payload"];
    let summary = text_label(payload["summary"].as_str().unwrap_or_default());
    summary.set_selectable(true);
    block.append(&summary);
    for (name, key) in [
        (tr!("操作", "Action"), "decision_needed"),
        (tr!("背景", "Background"), "background"),
        (tr!("影響", "Impact"), "impact"),
        (tr!("提案", "Proposal"), "recommendation"),
    ] {
        let Some(value) = payload[key].as_str().filter(|v| !v.is_empty()) else {
            continue;
        };
        let detail = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        let label = gtk4::Label::new(Some(name));
        label.add_css_class("brief-note");
        label.set_xalign(0.);
        label.set_valign(gtk4::Align::Start);
        let text = text_label(value);
        text.set_selectable(true);
        text.set_hexpand(true);
        // Only the background steps back; the rest is what is decided.
        if key == "background" {
            text.add_css_class("pending-detail");
        }
        detail.append(&label);
        detail.append(&text);
        block.append(&detail);
    }
    let note = text_label(tr!(
        "この依頼だけに適用します。操作と対象を確認してください。",
        "Applies only to this request. Check the action and its target."
    ));
    note.set_margin_top(4);
    block.append(&note);
    // Today's labels and order, from the left, neither one favoured.
    let answers = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    answers.set_halign(gtk4::Align::Start);
    for (decision, text) in [
        ("deny", tr!("拒否する", "Deny")),
        ("allow", tr!("今回の操作を許可する", "Allow once")),
    ] {
        // Today's answer buttons; allowing, usually the riskier answer, red
        // as in the detail pane.
        let button = gtk4::Button::with_label(text);
        daily::compact_action(&button);
        if decision == "allow" {
            button.add_css_class("allow-action");
        }
        let args = permission_answer(row, decision);
        let weak = Rc::downgrade(ui);
        let line = answers.downgrade();
        button.connect_clicked(move |_| {
            let Some(ui) = weak.upgrade() else { return };
            if !still_current(&ui.state.borrow().snapshot, &args) {
                super::set_status(
                    &ui,
                    tr!(
                        "この確認は表示後に変わりました。最新の表示を確認してください",
                        "This request changed after it was shown. Check the latest view"
                    ),
                );
                return;
            }
            let Some(answers) = line.upgrade() else {
                return;
            };
            // Off while it is sent, so a second press cannot land on
            // whatever comes next; back on if the daemon explicitly refused
            // or the request was never queued. An unknown outcome (reply
            // lost) stays off: if the daemon took the answer the row closes
            // on its own, and if it did not, the buttons stay off until the
            // tab is reopened or the space changes, since an unchanged
            // request does not redraw the row. A retry would be refused
            // anyway if the answer was taken.
            answers.set_sensitive(false);
            let back = line.clone();
            let sent = daily::answer_inbox(&ui, args.clone(), move |outcome| {
                if matches!(
                    outcome,
                    daily::SubmitOutcome::Rejected | daily::SubmitOutcome::Unsent
                ) && let Some(line) = back.upgrade()
                {
                    line.set_sensitive(true);
                }
            });
            if !sent {
                answers.set_sensitive(true);
            }
        });
        answers.append(&button);
    }
    block.append(&answers);
}

/// Whether the answer `args` was built for is still open, at the revision
/// it was drawn at, in the space shown.
fn still_current(snap: &Value, args: &Value) -> bool {
    let id = args["request_id"].as_str().unwrap_or_default();
    answerable(snap, id).is_some_and(|row| row["revision"] == args["expected_revision"])
}

/// The open request `request_id` as the snapshot's inbox holds it: the
/// open requests of the space shown, which Today lists.
fn inbox_row<'a>(snap: &'a Value, request_id: &str) -> Option<&'a Value> {
    snap["inbox"]
        .as_array()?
        .iter()
        .find(|i| i["request_id"] == request_id)
}

/// The open permission request `request_id` of the space shown, which is
/// answered in place. Other kinds take input that only Today has.
fn answerable<'a>(snap: &'a Value, request_id: &str) -> Option<&'a Value> {
    inbox_row(snap, request_id).filter(|row| row["kind"] == "permission")
}

/// The `answer_inbox` params for a permission decision, bound to the
/// revision of the row drawn, as Today's buttons are.
fn permission_answer(row: &Value, decision: &str) -> Value {
    json!({
        "request_id": row["request_id"],
        "expected_revision": row["revision"],
        "answer": {"decision": decision},
    })
}

/// Whether Today can show `request_id`: the snapshot's inbox holds the open
/// requests of the space shown.
fn on_today(snap: &Value, request_id: &str) -> bool {
    inbox_row(snap, request_id).is_some()
}

/// Transcript text can hold NUL, which GTK's C strings cannot.
pub(super) fn plain(text: &str) -> std::borrow::Cow<'_, str> {
    if text.contains('\0') {
        text.replace('\0', "\u{FFFD}").into()
    } else {
        text.into()
    }
}

fn text_label(text: &str) -> gtk4::Label {
    let label = gtk4::Label::new(Some(&plain(text)));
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
            "\n（{lines} 行の出力を一部省略）",
            "\n(part of {lines} lines left out)"
        ));
    }
    let label = text_label(&text);
    label.set_selectable(true);
    label.set_margin_start(16);
    label.add_css_class("command-text");
    label
}

pub(super) fn clock(unix: i64, format: &str) -> Option<String> {
    glib::DateTime::from_unix_local(unix)
        .ok()?
        .format(format)
        .ok()
        .map(|s| s.to_string())
}

pub(super) fn time_of(entry: &Value) -> Option<i64> {
    glib::DateTime::from_iso8601(entry["ts"].as_str()?, None)
        .ok()
        .map(|t| t.to_unix())
}

/// The request part of the prompt Ryugu starts a worker with, without the
/// rules Ryugu appends last.
fn request_body(text: &str) -> Option<&str> {
    let rest = text.strip_prefix(WORKER_PROMPT)?;
    let body = rest.split_once("\n\n").map_or("", |(_, body)| body);
    let body = body
        .rsplit_once("\n\nRules:\n")
        .map_or(body, |(b, _)| b)
        .trim();
    Some(if body.is_empty() {
        rest.lines().next().unwrap_or(rest)
    } else {
        body
    })
}

/// How many rows to draw and how many of them stay hidden above.
/// Following the bottom draws one page; up in the history, new lines
/// raise the count so nothing read is pushed out; lines just read back
/// add one page.
fn paging(len: usize, drawn: usize, shown: usize, following: bool, before: bool) -> (usize, usize) {
    let shown = if before {
        shown + PAGE
    } else if following {
        PAGE
    } else if drawn > 0 {
        shown + len.saturating_sub(drawn)
    } else {
        shown
    };
    (shown, len.saturating_sub(shown))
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
    // A task that never started sorts after everything.
    let starts: Vec<i64> = tasks
        .iter()
        .map(|t| t["started_at"].as_i64().unwrap_or(i64::MAX))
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
    // Tasks in the order they started, never-started ones last.
    let mut order: Vec<usize> = (0..tasks.len()).collect();
    order.sort_by_key(|&i| (starts[i], i));
    let first = if partial {
        order
            .iter()
            .position(|&i| !by_task[i].is_empty())
            .unwrap_or(0)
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
    for &index in order.iter().skip(first) {
        let task = &tasks[index];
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
            json!({"task_id":"d","created_at":T0+105,"status":"held"}),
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
                "task3",
                "task4"
            ]
        );
        // Without the earlier lines, the first task is left out.
        assert_eq!(
            kinds(&timeline(&entries[4..], &tasks, &requests, true)),
            [
                "task2",
                "two",
                "ask:may I",
                "orphan",
                "ask:later",
                "task3",
                "task4"
            ]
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
        let own_rules = "You are a Ryugu worker. Task: T\n\nAdd the section.\n\nRules:\n- the brief's own\n\nRules:\n- Keep all work inside";
        assert_eq!(
            request_body(own_rules),
            Some("Add the section.\n\nRules:\n- the brief's own")
        );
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
        let facts_w = facts(&snap, "w");
        let key = facts_w.history_key;
        assert!(facts_w.remote);
        assert_eq!(facts_w.follow_up.as_deref(), Some("b"));
        // An answered request leaves the inbox.
        let mut changed = snap.clone();
        changed["inbox"].as_array_mut().unwrap().remove(0);
        assert_ne!(facts(&changed, "w").history_key, key);
        let mut elsewhere = snap.clone();
        elsewhere["inbox"].as_array_mut().unwrap().remove(1);
        assert_eq!(facts(&elsewhere, "w").history_key, key);
        // Changed while open: its block is drawn again.
        let mut revised = snap.clone();
        revised["inbox"][0]["revision"] = json!(2);
        assert_ne!(facts(&revised, "w").history_key, key);
        let mut finished = snap.clone();
        finished["tasks"][0]["status"] = json!("failed");
        assert_ne!(facts(&finished, "w").history_key, key);
        let local = json!({"workers":[{"worker_id":"w","host":"local","active_task_id":"a"}],
            "tasks":[{"task_id":"a","worker_id":"w","status":"active"}]});
        assert!(!facts(&local, "w").remote);
        assert_eq!(facts(&local, "w").follow_up, None);
    }

    fn reply(entries: &[(u64, &str)], start: u64, end: u64, reset: bool) -> Value {
        json!({
            "title": "w", "host": "local", "available": true,
            "start": start, "end": end, "reset": reset,
            "entries": entries.iter().map(|(offset, text)| json!({"offset": offset, "kind": "assistant", "text": text})).collect::<Vec<_>>(),
        })
    }

    fn texts(d: &Data) -> Vec<&str> {
        d.entries
            .iter()
            .map(|e| e["text"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn what_one_page_says_of_another_counts() {
        let page = |entries: Value, start: u64, end: u64| json!({"available": true, "start": start, "end": end, "entries": entries});
        let says = json!({"offset": 10, "kind": "tool_failed", "tool_use_id": "a"});
        let result =
            json!({"offset": 20, "kind": "tool_result", "tool_use_id": "a", "is_error": false});
        let said = json!({"offset": 30, "kind": "assistant", "text": "Earlier work"});
        let summary = json!({"offset": 40, "kind": "compact", "text": "Earlier work"});
        let (says, result) = (page(json!([says]), 10, 20), page(json!([result]), 20, 30));
        let (said, summary) = (page(json!([said]), 30, 40), page(json!([summary]), 40, 50));
        let on = [&says, &result, &said, &summary];
        let back = [&summary, &said, &result, &says];
        for (pages, then) in [(on, Read::After), (back, Read::Before)] {
            let mut d = Data::default();
            for (i, page) in pages.into_iter().enumerate() {
                let read = if i == 0 { Read::Tail } else { then };
                d.absorb(page, read, None, true, 1);
            }
            let left: Vec<_> = d
                .entries
                .iter()
                .map(|e| (e["kind"].as_str().unwrap(), e["is_error"] == true))
                .collect();
            assert_eq!(left, [("tool_result", true), ("compact", false)]);
            assert_eq!(d.failed, Vec::<Value>::new());
        }
        // Not once the file is another one, or is gone.
        let mut replaced = says.clone();
        replaced["reset"] = json!(true);
        replaced["entries"] = json!([]);
        for gone in [replaced, json!({"available": false})] {
            let mut d = Data::default();
            d.absorb(&says, Read::Tail, None, true, 1);
            assert_eq!(d.failed.len(), 1);
            d.absorb(&gone, Read::After, None, true, 1);
            assert_eq!(d.failed, Vec::<Value>::new());
        }
    }

    #[test]
    fn replies_merge_by_how_they_were_read() {
        let mut d = Data::default();
        assert!(d.absorb(
            &reply(&[(10, "a"), (20, "b")], 10, 30, false),
            Read::Tail,
            Some("k".into()),
            true,
            1
        ));
        assert_eq!((d.start, d.end, texts(&d)), (10, 30, vec!["a", "b"]));
        assert!(!d.absorb(&reply(&[], 30, 30, false), Read::After, None, true, 2));
        assert!(d.absorb(
            &reply(&[(30, "c")], 30, 40, false),
            Read::After,
            None,
            true,
            3
        ));
        assert_eq!((d.start, d.end, texts(&d)), (10, 40, vec!["a", "b", "c"]));
        assert!(d.absorb(
            &reply(&[(0, "z")], 0, 10, false),
            Read::Before,
            None,
            false,
            4
        ));
        assert_eq!(
            (d.start, d.end, texts(&d)),
            (0, 40, vec!["z", "a", "b", "c"])
        );
        // A replaced file read while following starts the list over.
        assert!(d.absorb(
            &reply(&[(0, "new")], 0, 5, true),
            Read::After,
            None,
            true,
            5
        ));
        assert_eq!((d.start, d.end, texts(&d)), (0, 5, vec!["new"]));
        // Replaced while scrolling back: read anew, keeping the header.
        d.start = 3;
        assert!(d.absorb(
            &reply(&[(0, "x")], 0, 3, true),
            Read::Before,
            None,
            false,
            6
        ));
        assert!(!d.loaded && d.entries.is_empty());
        assert_eq!((d.title.as_str(), d.host.as_str()), ("w", "local"));
        // No transcript: the entries go, the history stays.
        let mut d = Data::default();
        d.absorb(&reply(&[(0, "a")], 0, 5, false), Read::Tail, None, true, 1);
        let gone = json!({"title":"w","host":"local","available":false,"tasks":[{"task_id":"t"}]});
        assert!(d.absorb(&gone, Read::After, Some("k2".into()), true, 2));
        assert_eq!(d.entries, Vec::<Value>::new());
        assert_eq!((d.tasks.len(), d.history_key.as_str()), (1, "k2"));
        // What the worker printed shows until there is a transcript.
        let mut printed = gone.clone();
        printed["output"] = json!("cannot exec pi\n");
        assert!(d.absorb(&printed, Read::Tail, None, true, 3));
        assert!(!d.absorb(&printed, Read::Tail, None, true, 4));
        assert_eq!(d.output, "cannot exec pi");
        printed["output"] = json!("cannot exec pi\nretrying");
        assert!(!d.absorb(&printed, Read::Tail, None, true, 4));
        assert_eq!(d.output, "cannot exec pi\nretrying");
        // Another run that cannot be read does not go by its words.
        let mut next = gone.clone();
        next["output_run"] = json!("att_2");
        next["output_error"] = json!("closed");
        assert!(d.absorb(&next, Read::Tail, None, true, 4));
        assert_eq!(d.output, "");
        assert!(d.absorb(&printed, Read::Tail, None, true, 4));
        // Neither a failed read of it nor reading back clears it.
        let mut unread = gone.clone();
        unread["output_error"] = json!("rex is gone");
        assert!(d.absorb(&unread, Read::Tail, None, true, 5));
        assert!(!d.absorb(&unread, Read::Tail, None, true, 5));
        assert_eq!(d.output_error.as_deref(), Some("rex is gone"));
        assert_eq!(d.output, "cannot exec pi\nretrying");
        let mut moved = reply(&[], 0, 0, false);
        moved["file"] = json!("b.jsonl");
        assert!(d.absorb(&moved, Read::Before, None, true, 6));
        assert_eq!(d.output, "cannot exec pi\nretrying");
        moved["reset"] = json!(true);
        assert!(d.absorb(&moved, Read::Before, None, true, 6));
        assert!(!d.loaded);
        assert_eq!(d.output, "cannot exec pi\nretrying");
        assert_eq!(d.output_error.as_deref(), Some("rex is gone"));
        assert!(d.absorb(&moved, Read::Tail, None, true, 7));
        assert_eq!((d.output.as_str(), &d.output_error), ("", &None));
        assert_eq!(d.file, "b.jsonl");
        // The quickest read tells the clock of the host best.
        // Once the clock is set back, not even that read holds.
        for (least, most, best) in [(-9, 1, -9), (-2, 0, -2), (-30, 1, -2), (-40, -38, -40)] {
            moved["clock_ahead"] = json!(least);
            moved["clock_ahead_max"] = json!(most);
            d.absorb(&moved, Read::Tail, None, true, 8);
            assert_eq!(d.clock_ahead, Some(best));
        }
        // The same history under a new key, as when only a request's
        // revision moved, is drawn again from the snapshot.
        let mut d = Data::default();
        let same = json!({"title":"w","host":"local","available":false,"tasks":[{"task_id":"t"}]});
        assert!(d.absorb(&same, Read::After, Some("k2".into()), true, 1));
        assert!(d.absorb(&same, Read::After, Some("k3".into()), true, 2));
        assert!(!d.absorb(&same, Read::After, Some("k3".into()), true, 3));
    }

    #[test]
    fn long_follows_drop_whole_old_lines_but_not_while_reading_back() {
        let many: Vec<(u64, String)> = (0..KEEP as u64 + 10)
            .map(|i| (i / 2 * 100, format!("{i}")))
            .collect();
        let refs: Vec<(u64, &str)> = many.iter().map(|(o, t)| (*o, t.as_str())).collect();
        let mut d = Data::default();
        d.absorb(&reply(&refs[..2], 0, 100, false), Read::Tail, None, true, 1);
        // Read back: nothing is trimmed while the reader is up there.
        d.absorb(
            &reply(&refs[2..], 100, 99_999, false),
            Read::After,
            None,
            false,
            2,
        );
        assert_eq!(d.entries.len(), KEEP + 10);
        assert_eq!(d.start, 0);
        // Following: the oldest whole lines go, and start is a line start.
        d.absorb(
            &reply(&[], 99_999, 99_999, false),
            Read::After,
            None,
            true,
            3,
        );
        d.absorb(
            &reply(&[(99_999, "last")], 99_999, 100_100, false),
            Read::After,
            None,
            true,
            4,
        );
        assert!(d.entries.len() <= KEEP);
        let first = d.entries[0]["offset"].as_u64().unwrap();
        assert_eq!(d.start, first);
        assert_eq!(d.entries.iter().filter(|e| e["offset"] == first).count(), 2);
    }

    #[test]
    fn tasks_show_in_the_order_they_started() {
        let entries = vec![
            json!({"offset":0,"ts":at(10),"kind":"assistant","text":"first"}),
            json!({"offset":1,"ts":at(60),"kind":"assistant","text":"second"}),
        ];
        // Queue order differs from start order, and a held task sits
        // between two that ran.
        let tasks = vec![
            json!({"task_id":"late","created_at":T0,"started_at":T0+50,"status":"done"}),
            json!({"task_id":"held","created_at":T0+1,"status":"held"}),
            json!({"task_id":"early","created_at":T0+2,"started_at":T0+5,"status":"done"}),
        ];
        assert_eq!(
            kinds(&timeline(&entries, &tasks, &[], false)),
            ["task3", "first", "task1", "second", "task2"]
        );
    }

    #[test]
    fn paging_keeps_what_is_read_in_place() {
        // Following: one page.
        assert_eq!(paging(500, 400, 900, true, false), (PAGE, 200));
        // Up in the history: new lines add to what is drawn.
        assert_eq!(paging(505, 500, 300, false, false), (305, 200));
        // Lines read back: one more page, not the whole window.
        assert_eq!(paging(1200, 500, 300, false, true), (600, 600));
        // Before anything was drawn.
        assert_eq!(paging(10, 0, PAGE, false, false), (PAGE, 0));
    }

    #[test]
    fn a_note_stays_until_a_read_says_otherwise() {
        let mut d = Data::default();
        d.absorb(&reply(&[(0, "a")], 0, 5, false), Read::Tail, None, true, 1);
        let mut noted = reply(&[], 5, 9, false);
        noted["note"] = json!("skipped a long line");
        assert!(d.absorb(&noted, Read::After, None, true, 2));
        assert!(!d.absorb(&reply(&[], 9, 9, false), Read::After, None, true, 3));
        assert_eq!(d.note.as_deref(), Some("skipped a long line"));
        // What holds as of now goes when it no longer does, but reading back
        // does not say.
        noted["notice"] = json!("a folder is closed");
        assert!(d.absorb(&noted, Read::After, None, true, 3));
        d.absorb(&reply(&[], 9, 9, false), Read::Before, None, true, 3);
        assert!(d.notice.is_some());
        noted["notice"] = Value::Null;
        noted["note"] = Value::Null;
        assert!(d.absorb(&noted, Read::After, None, true, 3));
        assert_eq!(d.notice, None);
        // A read of the tail starts the notes over.
        assert!(d.absorb(&reply(&[(0, "a")], 0, 9, false), Read::Tail, None, true, 4));
        assert_eq!(d.note, None);
    }

    #[test]
    fn a_read_holds_the_next_back_only_on_its_own_connection() {
        let gate = Gate::sent_on(3);
        assert!(gate.busy(3));
        // A reconnect dropped the reply that would have released it.
        assert!(!gate.busy(4));
        assert!(!Gate::default().busy(3));
    }

    #[test]
    fn only_failures_asking_again_cannot_fix_stop_the_first_read() {
        let daemon = |code: &str| ClientError::Daemon {
            code: code.to_owned(),
            message: String::new(),
        };
        // A transcript read over SSH that failed, or a database error.
        assert!(!permanent(&daemon("internal")));
        assert!(!permanent(&ClientError::Timeout));
        assert!(!permanent(&ClientError::Disconnected));
        // A daemon without the method, a worker that is gone.
        assert!(permanent(&daemon("invalid_argument")));
        assert!(permanent(&daemon("not_found")));
        assert!(permanent(&daemon("unauthorized")));
    }

    #[test]
    fn a_permission_answer_binds_the_revision_drawn() {
        let snap = json!({"inbox":[
            {"request_id":"p","kind":"permission","revision":3,"payload":{}},
            {"request_id":"q","kind":"question","revision":1},
        ]});
        let row = answerable(&snap, "p").unwrap();
        assert_eq!(
            permission_answer(row, "allow"),
            json!({"request_id":"p","expected_revision":3,"answer":{"decision":"allow"}})
        );
        assert_eq!(permission_answer(row, "deny")["answer"]["decision"], "deny");
        // A question takes input that only Today has.
        assert!(answerable(&snap, "q").is_none());
        assert!(answerable(&snap, "p").is_some());
    }

    #[test]
    fn an_answer_goes_only_to_the_request_as_drawn() {
        let drawn = permission_answer(
            &json!({"request_id":"p","kind":"permission","revision":3}),
            "allow",
        );
        let at = |revision: i64| json!({"inbox":[{"request_id":"p","kind":"permission","revision":revision}]});
        assert!(still_current(&at(3), &drawn));
        // Changed since it was drawn, or answered and gone.
        assert!(!still_current(&at(4), &drawn));
        assert!(!still_current(&json!({"inbox":[]}), &drawn));
    }

    #[test]
    fn today_answers_only_the_requests_of_the_space_shown() {
        let snap = json!({"inbox":[{"request_id":"r","task_id":"t","status":"open"}]});
        assert!(on_today(&snap, "r"));
        // Moved to another space with its worker, or answered.
        assert!(!on_today(&snap, "q"));
        assert!(!on_today(&json!({}), "r"));
    }
}
