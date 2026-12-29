//! Ryugu GTK4/libadwaita UI (Operational MVP, first cut).
//!
//! One workspace for decisions, workers, reviews and manager chat.
//! Polls the daemon snapshot once a second and rebuilds
//! only when it changed. Permission answers require an explicit
//! button click (no keyboard shortcut, no voice) by design.

#[macro_use]
mod language;
mod markdown;
mod multiline;
use language::Language;
mod attention;
mod conversation;
mod daily;
mod peek;
mod provider;
mod spaces;
mod terminal;
mod theme;
mod usage;
use theme::Theme;

use attention::Notice;
use gtk4::prelude::*;
use gtk4::{gio, glib};
use libadwaita as adw;
use libadwaita::prelude::*;
use provider::ProviderExt as _;
use ryugu_client::{
    AsyncClient, ClientError, Connection, ConnectionKind, ConnectionProfile, new_operation_id,
};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, sync_channel};
use std::time::{Duration, Instant};

const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(5);
const READ_TIMEOUT: Duration = Duration::from_secs(15);
const MUTATION_TIMEOUT: Duration = Duration::from_secs(20);
const FRESH_FOR: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ConnectionState {
    Connecting,
    Connected,
    Stale,
    Disconnected,
}

impl ConnectionState {
    fn label(self) -> &'static str {
        match self {
            Self::Connecting => tr!("◌ 接続中", "◌ Connecting"),
            Self::Connected => tr!("● 接続済み", "● Connected"),
            Self::Stale => tr!("◐ 更新遅延", "◐ Stale"),
            Self::Disconnected => tr!("○ 未接続", "○ Disconnected"),
        }
    }
}

type Callback = Box<dyn FnOnce(Result<Value, ClientError>)>;
type DiffMeta = Rc<RefCell<Option<(Option<String>, Option<String>)>>>;

// ---- UI state --------------------------------------------------------

#[derive(Default)]
struct State {
    snapshot: Value,
    last_json: String,
    last_chat: Value,
    last_manager: Option<(Option<provider::Provider>, String)>,
    selected_request: Option<String>,
    selected_task: Option<String>,
    selected_worker: Option<String>,
    show_archive: bool,
    rebuilding: bool,
    editing_worker: Option<String>,
    open_worker_popovers: usize,
    manager_operation_id: Option<String>,
    placement_hosts: Vec<String>,
    placement_host: String,
    capture_inflight: HashSet<String>,
    detail_log_attempt: Option<String>,
    detail_log_text: Option<String>,
    detail_log_loading: bool,
    /// Tasks with a `mark_task_seen` call in flight.
    seen_inflight: HashSet<(String, i64)>,
    watch: attention::Watch,
    /// Workers that finished while the window was in the background; they
    /// share one notification until the window is focused again.
    pending_finished: Vec<String>,
    /// Ids of failure notifications that are still shown.
    failure_notices: HashSet<String>,
    /// Minute of the clock the inbox waiting times were drawn at.
    inbox_minute: i64,
    /// The space shown, by id: the one last shown on this connection until
    /// the daemon answers, `None` with a daemon without spaces, whose
    /// requests then name no space.
    space: Option<String>,
    /// What each space showed when the operator last left it.
    space_views: HashMap<String, spaces::SpaceView>,
    /// Where the chat goes after the next rebuild, once a space is shown
    /// again.
    chat_restore: Option<spaces::ChatAt>,
    /// The space and message of a `mark_space_read` call in flight.
    read_inflight: Option<(String, i64)>,
    /// The `worker_transcript` read in flight. The work log tab and the last
    /// steps in the work detail send one at a time between them, also across
    /// closing and reopening the tab.
    transcript_read: conversation::Gate,
    /// The space whose default host the placement selector was set from.
    placement_space: Option<String>,
    /// What the rail was last drawn from.
    last_rail: String,
}

struct TerminalTab {
    input: gtk4::Box,
    follow_up: gtk4::Button,
    kind: &'static str, // task | block | log (keyed by attempt)
    id: String,
    attempt_id: Option<String>,
    label: gtk4::Label,
    page: gtk4::Box,
}

struct Ui {
    daily: daily::Daily,
    window: adw::ApplicationWindow,
    header_title: gtk4::Label,
    inbox_title: gtk4::Label,
    todo_add: gtk4::Button,
    todo_done: gtk4::Button,
    answer_row: gtk4::Box,
    state: Rc<RefCell<State>>,
    client: RefCell<AsyncClient>,
    connection: RefCell<Option<Connection>>,
    connection_rx: RefCell<Option<Receiver<Result<Connection, String>>>>,
    profile: RefCell<ConnectionProfile>,
    generation: RefCell<u64>,
    connection_state: RefCell<ConnectionState>,
    last_success: RefCell<Option<Instant>>,
    last_success_clock: RefCell<Option<String>>,
    last_error: RefCell<Option<String>>,
    snapshot_inflight: RefCell<bool>,
    chat_activity: gtk4::Box,
    chat_activity_label: gtk4::Label,
    chat_sending: std::cell::Cell<bool>,
    chat_revision: std::cell::Cell<u64>,
    chat_position: Rc<std::cell::Cell<spaces::ChatAt>>,
    callbacks: RefCell<HashMap<u64, Callback>>,
    chat_list: gtk4::ListBox,
    chat_scroll: gtk4::ScrolledWindow,
    chat_entry: multiline::MultilineInput,
    placement_dropdown: gtk4::DropDown,
    chat_send: gtk4::Button,
    inbox_list: gtk4::ListBox,
    schedules_list: gtk4::ListBox,
    task_list: gtk4::ListBox,
    detail: gtk4::Label,
    connection_label: gtk4::Button,
    status: gtk4::Label,
    usage_strip: gtk4::Box,
    usage: RefCell<usage::Usage>,
    reconnect_btn: gtk4::Button,
    local_btn: gtk4::Button,
    allow_btn: gtk4::Button,
    deny_btn: gtk4::Button,
    answer_entry: gtk4::Entry,
    send_btn: gtk4::Button,
    schedules_pane: gtk4::Box,
    notebook: gtk4::Notebook,
    terminal_tabs: RefCell<Vec<TerminalTab>>,
    conversation: RefCell<Option<Rc<conversation::View>>>,
    /// The running worker's last steps in the work detail.
    peek: peek::Peek,
    queue_list: gtk4::ListBox,
    wq_notebook: gtk4::Notebook,
    workers_page: gtk4::Box,
    show_all_workers: gtk4::CheckButton,
    /// The space rail and the column of buttons inside it.
    rail: gtk4::ScrolledWindow,
    rail_box: gtk4::Box,
    /// MANAGER's title; with spaces it names the space and opens their menu.
    chat_title: gtk4::Button,
    /// The space's default repository and placement, under the title.
    chat_meta: gtk4::Label,
}

const CSS: &str = r"
/* Semantic colors come from theme.rs.
   Chrome uses the system sans; monospace is reserved for content. */
window { background-color: @ryugu_frame; color: @ryugu_text; }
headerbar {
    background-color: @ryugu_frame; color: @ryugu_text;
    border-bottom: none; box-shadow: none;
    min-height: 0; padding: 0;
}
headerbar button {
    background-color: transparent; color: @ryugu_secondary;
    border: none; box-shadow: none; outline: none;
    min-height: 24px; min-width: 24px; padding: 2px 4px; margin: 0;
}
headerbar button:hover { background-color: @ryugu_hover; color: @ryugu_strong; }
.header-title {
    color: @ryugu_secondary; font-family: sans-serif; font-size: 13px; font-weight: 600;
}
.pane { background-color: @ryugu_panel; }
.daily label { color: @ryugu_text; font-size: FONT_SIZEpx; line-height: LINE_HEIGHTpx; }
.daily label.title-3 { font-size: 16px; color: @ryugu_strong; margin-bottom: 4px; }
.daily label.brief-head { color: @ryugu_accent; font-weight: bold; }
.daily label.brief-note, .daily label.dim-label { color: @ryugu_secondary; opacity: 1; }
.daily label.brief-note { font-size: 12px; }
.daily label.pane-title { font-size: 11px; margin-top: 4px; color: @ryugu_muted; }
.pane-detail { background-color: @ryugu_surface; }
.pane-title {
    color: @ryugu_muted; font-size: 10px; font-weight: 600;
    letter-spacing: 0.8px; font-family: sans-serif;
}
list { background-color: transparent; }
row {
    border-radius: 4px; margin: 0; padding: 0;
    border-left: 2px solid transparent;
    color: @ryugu_text;
}
row:hover { background-color: @ryugu_hover; }
@keyframes reply-pulse {
    0%, 70%, 100% { opacity: 0.3; }
    30% { opacity: 1; }
}
.reply-activity { margin: 4px 8px; color: @ryugu_secondary; }
.reply-activity .reply-dot {
    min-width: 5px; min-height: 5px; border-radius: 50%;
    background: @ryugu_accent;
    animation: reply-pulse 1.2s ease-in-out infinite;
}
.reply-activity .reply-dot:nth-child(2) { animation-delay: 150ms; }
.reply-activity .reply-dot:nth-child(3) { animation-delay: 300ms; }
spinner.working { -gtk-icon-size: 12px; color: @ryugu_secondary; }
.status-dot { min-width: 6px; min-height: 6px; border-radius: 50%; background: @ryugu_muted; }
.status-dot.done { background: @ryugu_green; }
.status-dot.waiting { background: @ryugu_orange; }
.status-dot.failed { background: @ryugu_red; border-radius: 1px; }
.status-dot.pending { background: transparent; box-shadow: inset 0 0 0 1px @ryugu_muted; }
.status-dot.held { background: @ryugu_muted; border-radius: 1px; }
row.needs-you { border-left: 2px solid @ryugu_orange; }
row.seen-finished:not(:selected) { opacity: 0.62; }
row:selected {
    background-color: @ryugu_daily_selected;
    border-left: 2px solid @ryugu_accent;
}
row label, .detail, .diff-code {
    font-family: FONT_FAMILY; font-size: FONT_SIZEpx; line-height: LINE_HEIGHTpx;
}
.detail { color: @ryugu_text; }
entry {
    background-color: @ryugu_control; color: @ryugu_text;
    border: 1px solid @ryugu_border; border-radius: 4px; box-shadow: none;
    min-height: 22px; padding: 2px 8px; font-family: sans-serif; font-size: 13px;
}
entry:focus-within {
    border-color: @ryugu_accent; outline: none;
    box-shadow: inset 0 0 0 1px alpha(@ryugu_accent, 0.55);
}
label.dim-label, row label.subtitle, entry > text > placeholder { color: @ryugu_muted; opacity: 1; }
button {
    background-color: @ryugu_control; color: @ryugu_secondary;
    border: 1px solid @ryugu_border; border-radius: 4px; box-shadow: none;
    min-height: 22px; padding: 2px 8px; font-family: sans-serif; font-size: 13px;
}
button:hover { background-color: @ryugu_rule; color: @ryugu_strong; }
button:disabled { color: @ryugu_disabled; background-color: @ryugu_panel; }
button.suggested-action {
    background-color: @ryugu_accent; color: @ryugu_daily_ink; border-color: @ryugu_accent;
}
button.suggested-action:hover { background-color: @ryugu_accent_hover; }
button.destructive-action {
    background-color: alpha(@ryugu_red, 0.05); color: @ryugu_red;
    border-color: @ryugu_red;
}
button.destructive-action:hover { background-color: alpha(@ryugu_red, 0.1); }
paned > separator { background-color: @ryugu_rule; min-width: 1px; }
scrollbar { background-color: transparent; }
scrollbar slider { background-color: @ryugu_track; border-radius: 4px; min-width: 5px; }
.reception { background-color: @ryugu_panel; border-top: 1px solid @ryugu_rule; }
.status-bar {
    color: @ryugu_muted; font-family: sans-serif; font-size: 11px;
    background-color: @ryugu_frame;
}
progressbar.usage-meter, progressbar.usage-meter trough {
    min-width: 36px; min-height: 4px;
}
progressbar.usage-meter trough, progressbar.usage-meter progress {
    min-height: 4px; border-radius: 2px; border: none; box-shadow: none;
    background-image: none;
}
progressbar.usage-meter trough { background-color: @ryugu_track; }
progressbar.usage-meter progress { background-color: @ryugu_accent; min-width: 0; }
.daily progressbar.report-bar trough, .daily progressbar.report-bar progress { min-height: 8px; border-radius: 3px; }
.daily label link { color: @ryugu_accent; }
progressbar.usage-meter.high progress { background-color: @ryugu_orange; }
progressbar.usage-meter.critical progress { background-color: @ryugu_red; }
tooltip { background-color: @ryugu_control; color: @ryugu_text; border: 1px solid @ryugu_border; }
tooltip label { color: @ryugu_text; }
.usage-percent { color: @ryugu_secondary; }
.usage-card {
    min-width: 244px; padding: 7px 9px; font-family: sans-serif;
}
.usage-card label { color: @ryugu_secondary; font-size: 11px; }
.usage-card .usage-heading { color: @ryugu_strong; font-size: 13px; font-weight: 700; }
.usage-card .usage-values { margin-top: 6px; }
.usage-card .usage-values label { color: @ryugu_text; font-size: 12px; font-weight: 600; }
.usage-card .usage-reset label:last-child { color: @ryugu_accent; }
.usage-card .usage-footer { border-top: 1px solid @ryugu_rule; padding-top: 8px; margin-top: 6px; }
.usage-card progressbar.usage-meter trough, .usage-card progressbar.usage-meter progress {
    min-height: 6px; border-radius: 3px;
}
button.connection-status {
    background-color: transparent; border: none; box-shadow: none;
    color: @ryugu_secondary; font-size: 11px; padding: 0 4px;
    min-height: 24px;
}
button.connection-status:hover { background-color: @ryugu_hover; color: @ryugu_strong; }
button.status-action {
    font-size: 11px; padding: 0 8px; min-height: 24px;
}
notebook { background-color: transparent; border: none; }
/* Only the pages: worker rows hold a stack too, and show the selection color. */
notebook > stack { background-color: @ryugu_surface; border: none; }
notebook header { background-color: transparent; border: none; }
notebook tab {
    background-color: transparent; color: @ryugu_muted; border: none;
    border-bottom: 2px solid transparent; border-radius: 4px 4px 0 0;
    min-height: 22px; padding: 2px 8px; margin-right: 2px;
    font-family: sans-serif; font-size: 13px;
    box-shadow: none;
}
notebook tab:hover { background-color: @ryugu_control; color: @ryugu_secondary; }
notebook tab:checked {
    background-color: @ryugu_control; color: @ryugu_strong;
    border-bottom: 2px solid @ryugu_accent;
    box-shadow: inset 0 -2px @ryugu_accent;
}
button.inline-action {
    background-color: transparent; border: none; box-shadow: none;
    padding: 0 4px; min-height: 24px; min-width: 24px; font-size: 11px;
    color: @ryugu_muted;
}
button.inline-action:hover { color: @ryugu_strong; background-color: @ryugu_hover; }
button.worker-menu {
    background-color: transparent; border: none; box-shadow: none;
    padding: 0; min-height: 28px; min-width: 28px; font-size: 16px;
    color: @ryugu_muted;
}
button.worker-menu:hover { color: @ryugu_strong; background-color: @ryugu_hover; }
button.menu-item {
    background-color: transparent; border: none; box-shadow: none;
    padding: 2px 8px; min-height: 28px; color: @ryugu_text;
}
button.menu-item:hover { background-color: @ryugu_rule; color: @ryugu_strong; }
button.menu-item:disabled { background-color: transparent; color: @ryugu_disabled; }
popover contents {
    background-color: @ryugu_control; color: @ryugu_text;
    border: 1px solid @ryugu_border; border-radius: 4px;
}
.diff-list row { margin: 0; padding: 1px 0; border-radius: 0; }
.diff-list row.diff-file {
    background-color: @ryugu_control; margin-top: 8px; padding: 5px 0;
}
.diff-list row.diff-add { background-color: @ryugu_added; }
.diff-list row.diff-del { background-color: @ryugu_removed; }
.diff-list row:selected { background-color: @ryugu_daily_selected; }
.diff-code.added { color: @ryugu_green; }
.diff-code.removed { color: @ryugu_red; }
.diff-code.hunk { color: @ryugu_accent; }
.diff-code.filename { color: @ryugu_strong; font-weight: bold; }
.diff-code.context { color: @ryugu_secondary; }
.diff-code.meta { color: @ryugu_muted; }
.diff-gutter {
    color: @ryugu_muted; font-family: FONT_FAMILY; font-size: 11px;
}
.diff-anchor { color: @ryugu_accent; font-family: FONT_FAMILY; font-size: 11px; }
button.linklike {
    background-color: transparent; border: none; box-shadow: none;
    color: @ryugu_muted; font-size: 11px; padding: 2px 4px; min-height: 24px;
}
button.tab-close {
    background-color: transparent; border: none; box-shadow: none;
    padding: 0 2px; min-height: 20px; min-width: 20px; font-size: 10px;
    color: @ryugu_muted;
}
button.tab-close:hover { color: @ryugu_strong; background-color: transparent; }
button.linklike:hover { color: @ryugu_accent; background-color: transparent; }
spinbutton {
    background-color: @ryugu_control; color: @ryugu_secondary;
    border: 1px solid @ryugu_border; border-radius: 4px; min-height: 22px; padding: 2px 8px;
}
spinbutton > button { background-color: transparent; border: none; }
dropdown > button {
    background-color: @ryugu_control; color: @ryugu_text;
    border: 1px solid @ryugu_border; border-radius: 4px; box-shadow: none;
    min-height: 22px; padding: 2px 8px; font-family: sans-serif; font-size: 13px;
}
dropdown > button:hover { background-color: @ryugu_hover; color: @ryugu_strong; }
/* Spaces: the rail at the far left, one 36px button per space. */
.space-rail { background-color: @ryugu_frame; border-right: 1px solid @ryugu_hover; }
.space-sel { border-radius: 0 2px 2px 0; background-color: transparent; }
.space-sel.selected { background-color: @ryugu_strong; }
button.space-btn {
    min-height: 36px; min-width: 36px; padding: 0; border: none;
    border-radius: 8px; box-shadow: none; color: #ffffff;
    font-family: sans-serif; font-size: 13px; font-weight: 600;
}
button.space-btn:hover { filter: brightness(1.15); }
/* A muted space fades back; its needs-you count stays bright. */
button.space-btn.muted { opacity: 0.45; }
button.space-btn.muted:hover { opacity: 0.7; }
button.space-blue { background-color: #2f5f9a; }
button.space-teal { background-color: #2f6f5e; }
button.space-green { background-color: #3d6e3a; }
button.space-amber { background-color: #a0662f; }
button.space-coral { background-color: #9a5546; }
button.space-red { background-color: #8f3f4a; }
button.space-pink { background-color: #8a4f7d; }
button.space-purple { background-color: #6f5fe0; }
button.space-gray { background-color: #2a2d38; color: #9aa0ad; }
button.space-add {
    background-color: transparent; color: @ryugu_muted;
    border: 1px dashed @ryugu_border; font-weight: 400; font-size: 13px;
}
button.space-add:hover { color: @ryugu_strong; border-color: @ryugu_muted; }
.space-rule { background-color: @ryugu_rule; }
.space-count {
    background-color: @ryugu_orange; color: @ryugu_frame;
    border: 2px solid @ryugu_frame; border-radius: 8px;
    min-width: 12px; min-height: 12px; padding: 0;
    font-family: sans-serif; font-size: 10px; font-weight: 700;
}
.space-dot {
    background-color: @ryugu_unseen; border: 2px solid @ryugu_frame; border-radius: 6px;
    min-width: 6px; min-height: 6px;
}
button.space-swatch {
    min-height: 24px; min-width: 24px; padding: 0; border: none;
    border-radius: 4px; box-shadow: none;
}
button.space-swatch:checked { box-shadow: 0 0 0 2px @ryugu_strong; }
button.pane-title-button {
    background-color: transparent; border: none; box-shadow: none;
    color: @ryugu_muted; font-size: 10px; font-weight: 600; letter-spacing: 0.8px;
    padding: 0; min-height: 20px;
}
button.pane-title-button:hover { color: @ryugu_strong; background-color: @ryugu_hover; }
button.pane-title-button:disabled { color: @ryugu_muted; background-color: transparent; }
.pane-meta { color: @ryugu_muted; font-family: sans-serif; font-size: 11px; }
.field-label { color: @ryugu_secondary; font-family: sans-serif; font-size: 11px; font-weight: 600; }
.hint { color: @ryugu_muted; font-family: sans-serif; font-size: 11px; }
.command-text { color: @ryugu_secondary; font-family: monospace; font-size: 11px; }
.error-text { color: @ryugu_red; font-family: sans-serif; font-size: 13px; }
.text-area { border: 1px solid @ryugu_border; border-radius: 4px; }
.text-area:focus-within { border-color: @ryugu_accent; }
.text-area textview, .text-area text { background-color: @ryugu_control; color: @ryugu_text; }
.daily button.flat.conversation-tool {
    background-color: transparent; border-color: transparent; box-shadow: none;
    padding: 1px 6px; min-height: 22px;
}
.daily button.flat.conversation-tool:hover { background-color: alpha(@ryugu_accent, 0.08); }
.daily button.flat.conversation-tool.failed label { color: @ryugu_red; }
.daily button.inline-action.conversation-toggle { padding: 0 10px; font-size: 12px; }
.daily button.inline-action.conversation-toggle:checked {
    background-color: alpha(@ryugu_accent, 0.14); color: @ryugu_accent;
}
/* Waits on the operator: amber, as the needs-you bar on a row. */
.daily box.pending-request {
    border: 1px solid @ryugu_orange; border-radius: 4px; padding: 8px 12px;
}
.daily label.pending-detail { color: @ryugu_muted; }
";

const MIN_LINE_HEIGHT: f64 = 1.1;
const MAX_LINE_HEIGHT: f64 = 2.0;

#[derive(Clone)]
struct AppSettings {
    language: Language,
    theme: Theme,
    font_family: String,
    font_size: u32,
    line_height: f64,
    /// Whether the space rail is shown.
    show_spaces: bool,
    chat_width: f64,
    /// The space last shown on each connection profile, by profile name.
    last_spaces: HashMap<String, String>,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            language: Language::default(),
            theme: Theme::System,
            font_family: "monospace".into(),
            font_size: 13,
            line_height: 1.30,
            show_spaces: true,
            chat_width: daily::resize::DEFAULT,
            last_spaces: HashMap::new(),
        }
    }
}

fn settings_path() -> std::path::PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    std::path::PathBuf::from(home).join(".config/ryugu/app.json")
}

fn load_settings() -> AppSettings {
    let mut st = AppSettings::default();
    if let Ok(body) = std::fs::read_to_string(settings_path())
        && let Ok(v) = serde_json::from_str::<Value>(&body)
    {
        st.language = Language::parse(v["language"].as_str());
        st.theme = Theme::parse(v["theme"].as_str());
        if let Some(f) = v["font_family"].as_str() {
            st.font_family = f.to_string();
        }
        if let Some(n) = v["font_size"].as_u64() {
            st.font_size = u32::try_from(n).unwrap_or(u32::MAX).clamp(9, 24);
        }
        if let Some(height) = v["line_height"].as_f64() {
            st.line_height = height.clamp(MIN_LINE_HEIGHT, MAX_LINE_HEIGHT);
        }
        if let Some(show) = v["show_spaces"].as_bool() {
            st.show_spaces = show;
        }
        if let Some(width) = v["chat_width"].as_f64() {
            st.chat_width = width.clamp(daily::resize::MIN, 16384.);
        }
        if let Some(last) = v["last_spaces"].as_object() {
            st.last_spaces = last
                .iter()
                .filter_map(|(profile, space)| Some((profile.clone(), space.as_str()?.to_owned())))
                .collect();
        }
    }
    st
}

fn save_settings(st: &AppSettings) {
    let path = settings_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(
        path,
        json!({
            "language": st.language.key(),
            "theme": st.theme.key(),
            "font_family": st.font_family,
            "font_size": st.font_size,
            "line_height": st.line_height,
            "show_spaces": st.show_spaces,
            "chat_width":st.chat_width,
            "last_spaces": st.last_spaces,
        })
        .to_string(),
    );
}

fn current_settings() -> AppSettings {
    SETTINGS.with(|s| s.borrow().clone()).unwrap_or_default()
}

/// Changes the settings in memory and on disk.
fn update_settings(change: impl FnOnce(&mut AppSettings)) -> AppSettings {
    let mut st = current_settings();
    change(&mut st);
    SETTINGS.with(|s| *s.borrow_mut() = Some(st.clone()));
    save_settings(&st);
    st
}

thread_local! {
    static CSS_PROVIDER: std::cell::RefCell<Option<gtk4::CssProvider>> =
        const { std::cell::RefCell::new(None) };
    static SETTINGS: std::cell::RefCell<Option<AppSettings>> =
        const { std::cell::RefCell::new(None) };
}

// A unitless GTK line height scales the font's natural line box. Use
// pixels so the setting is relative to the configured font size.
fn line_height_px(st: &AppSettings) -> f64 {
    (f64::from(st.font_size) * st.line_height).round()
}

#[test]
fn content_line_height_tracks_font_size() {
    let mut st = AppSettings {
        font_size: 14,
        ..AppSettings::default()
    };
    assert_eq!(line_height_px(&st), 18.0);
    st.line_height = 1.5;
    assert_eq!(line_height_px(&st), 21.0);
    st.font_size = 16;
    assert_eq!(line_height_px(&st), 24.0);
}

fn apply_css(st: &AppSettings) {
    let family = if st.font_family == "monospace" {
        "\"JetBrains Mono\", \"Cascadia Code\", \"Fira Code\", \"DejaVu Sans Mono\", \"Noto Sans Mono\", monospace".to_string()
    } else {
        format!("\"{}\", monospace", st.font_family.replace('"', ""))
    };
    let css = theme::definitions(adw::StyleManager::default().is_dark())
        + &CSS
            .replace("LINE_HEIGHT", &line_height_px(st).to_string())
            .replace("FONT_FAMILY", &family)
            .replace("FONT_SIZE", &st.font_size.to_string())
        + include_str!("daily/style.css");
    CSS_PROVIDER.with(|p| {
        if let Some(provider) = p.borrow().as_ref() {
            provider.load_from_string(&css);
        }
    });
}

const GTK_FONT_RENDERING_MANUAL: i32 = 1;

// Automatic rendering can mix unhinted metrics with hinted glyph outlines,
// clipping CJK ink. Use matching hinted metrics when manual rendering is
// available; older GTK versions keep their defaults.
fn use_consistent_font_rendering() {
    let Some(settings) = gtk4::Settings::default() else {
        return;
    };
    let Some(property) = settings.find_property("gtk-font-rendering") else {
        return;
    };
    let Ok(rendering) = GTK_FONT_RENDERING_MANUAL
        .to_value()
        .transform_with_type(property.value_type())
    else {
        return;
    };
    settings.set_property("gtk-font-rendering", &rendering);
    settings.set_property("gtk-hint-font-metrics", true);
}

fn load_css() {
    let provider = gtk4::CssProvider::new();
    let st = load_settings();
    st.language.activate();
    st.theme.apply();
    SETTINGS.with(|s| *s.borrow_mut() = Some(st.clone()));
    CSS_PROVIDER.with(|p| *p.borrow_mut() = Some(provider.clone()));
    apply_css(&st);
    if let Some(display) = gtk4::gdk::Display::default() {
        gtk4::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}

fn main() {
    let app = adw::Application::builder()
        .application_id("dev.ryugu.Ryugu")
        .build();
    app.connect_activate(|app| {
        // Clicking a notification activates the running app; show its
        // window instead of building a second one.
        if let Some(window) = app.active_window() {
            window.present();
        } else {
            build_ui(app);
        }
    });
    app.run();
}

fn pane(
    title: &str,
    child: &impl IsA<gtk4::Widget>,
    action: Option<&gtk4::Button>,
) -> (gtk4::Box, gtk4::Label) {
    let b = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    let label = gtk4::Label::new(Some(title));
    label.set_selectable(true);
    label.set_halign(gtk4::Align::Start);
    label.add_css_class("pane-title");
    label.set_margin_start(8);
    let heading = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    label.set_hexpand(true);
    heading.append(&label);
    if let Some(action) = action {
        heading.append(action);
    }
    b.append(&heading);
    let scroll = gtk4::ScrolledWindow::new();
    scroll.set_vexpand(true);
    scroll.set_child(Some(child));
    b.append(&scroll);
    b.set_margin_start(8);
    b.set_margin_end(8);
    b.set_margin_top(8);
    b.set_margin_bottom(8);
    b.add_css_class("pane");
    (b, label)
}

fn initial_profile() -> (ConnectionProfile, Option<String>) {
    let mut args = std::env::args().skip(1);
    let mut requested = std::env::var("RYUGU_PROFILE").ok();
    let mut parse_error = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--local" => requested = Some("local".to_owned()),
            "--profile" => match args.next() {
                Some(name) => requested = Some(name),
                None => {
                    parse_error = Some(
                        tr!(
                            "--profile にプロファイル名が必要です",
                            "--profile requires a profile name"
                        )
                        .to_owned(),
                    );
                }
            },
            _ => {
                if let Some(name) = arg.strip_prefix("--profile=") {
                    requested = Some(name.to_owned());
                }
            }
        }
    }
    if let Some(error) = parse_error {
        return (ConnectionProfile::local(), Some(error));
    }
    match requested.as_deref() {
        None => (ConnectionProfile::local(), None),
        Some(name) => match ConnectionProfile::load(name) {
            Ok(profile) => (profile, None),
            Err(error) => (
                ConnectionProfile::local(),
                Some(tr_format!(
                    "プロファイル {name:?} を読み込めません。接続先を選択してください。{error}",
                    "Could not load profile {name:?}: {error}. Choose a profile to connect."
                )),
            ),
        },
    }
}

fn now_clock() -> String {
    glib::DateTime::now_local()
        .and_then(|time| time.format("%H:%M:%S"))
        .map_or_else(|_| "--:--:--".to_owned(), |text| text.to_string())
}

fn render_connection(ui: &Ui) {
    let profile = ui.profile.borrow();
    let state = *ui.connection_state.borrow();
    let updated = ui.last_success_clock.borrow().clone();
    let suffix = match (state, updated.as_deref()) {
        (ConnectionState::Connected, Some(time)) => {
            tr_format!(" · {time} 更新", " · updated {time}")
        }
        (ConnectionState::Stale | ConnectionState::Disconnected, Some(time)) => {
            tr_format!(" · 最終更新 {time}", " · last updated {time}")
        }
        _ => String::new(),
    };
    ui.connection_label
        .set_label(&format!("{} {}{suffix}", profile.label(), state.label()));
    let tooltip = ui.last_error.borrow().clone().map_or_else(
        || tr!("接続プロファイル", "Connection profile").to_owned(),
        |error| tr_format!("接続プロファイル\n{error}", "Connection profile\n{error}"),
    );
    ui.connection_label.set_tooltip_text(Some(&tooltip));
    let show_actions = state == ConnectionState::Disconnected;
    ui.reconnect_btn.set_visible(show_actions);
    ui.local_btn
        .set_visible(show_actions && profile.kind == ConnectionKind::Remote);
    let can_mutate = can_mutate(ui);
    ui.chat_send.set_sensitive(can_mutate);
    ui.todo_add.set_sensitive(can_mutate);
    ui.daily.todo.set_sensitive(can_mutate);
    ui.todo_done.set_sensitive(can_mutate);
    if !can_mutate {
        ui.send_btn.set_sensitive(false);
    }
    if !can_mutate {
        ui.allow_btn.set_sensitive(false);
        ui.deny_btn.set_sensitive(false);
    }
}

fn can_mutate(ui: &Ui) -> bool {
    *ui.connection_state.borrow() == ConnectionState::Connected
        && ui
            .last_success
            .borrow()
            .is_some_and(|time| time.elapsed() <= FRESH_FOR)
}

fn set_connection_state(ui: &Ui, state: ConnectionState, error: Option<String>) {
    *ui.connection_state.borrow_mut() = state;
    if error.is_some() {
        *ui.last_error.borrow_mut() = error;
    }
    render_connection(ui);
}

fn mark_connected(ui: &Ui) {
    *ui.last_success.borrow_mut() = Some(Instant::now());
    *ui.last_success_clock.borrow_mut() = Some(now_clock());
    *ui.last_error.borrow_mut() = None;
    set_connection_state(ui, ConnectionState::Connected, None);
}

fn mark_request_error(ui: &Ui, error: &ClientError) {
    if !error.is_transport() {
        return;
    }
    let tunnel_dead = ui
        .connection
        .borrow_mut()
        .as_mut()
        .is_some_and(|connection| !connection.is_alive());
    let long_stale = ui
        .last_success
        .borrow()
        .is_none_or(|time| time.elapsed() > Duration::from_secs(15));
    let state = if tunnel_dead || long_stale {
        ConnectionState::Disconnected
    } else {
        ConnectionState::Stale
    };
    set_connection_state(ui, state, Some(error.to_string()));
}

fn is_mutation(method: &str) -> bool {
    !matches!(
        method,
        "hello"
            | "ping"
            | "snapshot"
            | "worker_diff"
            | "handoff_info"
            | "list_rex_sessions"
            | "capture_block"
            | "capture_worker"
            | "attempt_log_tail"
            | "worker_transcript"
            | "inbox_answer_status"
            | "operation_status"
            | "events_since"
            | "list_schedules"
    )
}

fn call_async(
    ui: &Rc<Ui>,
    method: &str,
    params: Value,
    timeout: Duration,
    callback: impl FnOnce(Result<Value, ClientError>) + 'static,
) {
    if is_mutation(method) && !can_mutate(ui) {
        set_status(
            ui,
            tr!(
                "変更するには再接続してください",
                "Disconnected or stale; reconnect before making changes"
            ),
        );
        callback(Err(ClientError::Disconnected));
        return;
    }
    let endpoint = ui.connection.borrow().as_ref().map(Connection::endpoint);
    let Some(endpoint) = endpoint else {
        callback(Err(ClientError::Disconnected));
        return;
    };
    let generation = *ui.generation.borrow();
    // Bound first, so the client is no longer borrowed when the callback
    // runs; a callback that refreshes would borrow it again.
    let submitted = ui
        .client
        .borrow_mut()
        .submit(endpoint, generation, method, params, timeout);
    match submitted {
        Ok(id) => {
            ui.callbacks.borrow_mut().insert(id, Box::new(callback));
        }
        Err(error) => callback(Err(error)),
    }
}

fn poll_client(ui: &Rc<Ui>) {
    poll_connection(ui);
    let responses = ui.client.borrow().drain();
    for response in responses {
        if response.generation != *ui.generation.borrow() {
            continue;
        }
        let callback = ui.callbacks.borrow_mut().remove(&response.id);
        if let Some(callback) = callback {
            callback(response.result);
        }
    }
    if *ui.connection_state.borrow() == ConnectionState::Connected && !can_mutate(ui) {
        set_connection_state(
            ui,
            ConnectionState::Stale,
            Some(tr!("データが更新されていません", "snapshot is stale").to_owned()),
        );
    } else {
        render_connection(ui);
    }
}

fn start_connection(ui: &Rc<Ui>) {
    *ui.generation.borrow_mut() += 1;
    ui.callbacks.borrow_mut().clear();
    *ui.snapshot_inflight.borrow_mut() = false;
    // The cleared callbacks would have released these.
    ui.state.borrow_mut().seen_inflight.clear();
    ui.state.borrow_mut().read_inflight = None;
    ui.daily.release_pending();
    conversation::redraw(ui);
    // The notification watch is kept: reconnecting to the same daemon
    // notifies what changed while it was out of reach.
    *ui.connection.borrow_mut() = None;
    set_connection_state(ui, ConnectionState::Connecting, None);
    let profile = ui.profile.borrow().clone();
    let (sender, receiver) = sync_channel(1);
    *ui.connection_rx.borrow_mut() = Some(receiver);
    std::thread::spawn(move || {
        let result = Connection::open(profile).map_err(|error| error.to_string());
        let _ = sender.send(result);
    });
}

fn poll_connection(ui: &Rc<Ui>) {
    let result = ui
        .connection_rx
        .borrow()
        .as_ref()
        .and_then(|receiver| receiver.try_recv().ok());
    let Some(result) = result else {
        return;
    };
    *ui.connection_rx.borrow_mut() = None;
    match result {
        Ok(connection) => {
            *ui.connection.borrow_mut() = Some(connection);
            *ui.last_error.borrow_mut() = None;
            refresh(ui, None);
        }
        Err(error) => {
            set_status(ui, &error);
            set_connection_state(ui, ConnectionState::Disconnected, Some(error));
        }
    }
}

fn clear_connection_view(ui: &Rc<Ui>) {
    ui.daily.clear();
    ui.daily.set_manager(None);
    withdraw_all_notices(ui);
    *ui.state.borrow_mut() = State::default();
    // Each connection has its own spaces; its rail comes with its first
    // snapshot.
    spaces::forget_rail(ui);
    spaces::restore_last_space(ui);
    update_attention_titles(ui, 0);
    ui.usage_strip.set_visible(false);
    ui.usage.replace(usage::Usage::default());
    ui.inbox_title.set_text(tr!("受信箱", "INBOX"));
    ui.todo_done.set_visible(false);
    ui.answer_row.set_visible(true);
    ui.wq_notebook
        .set_tab_label_text(&ui.workers_page, tr!("ワーカー", "WORKERS"));
    show_manager_busy(ui, false);
    ui.chat_position.set(spaces::ChatAt::Bottom);
    clear_list(&ui.chat_list);
    clear_list(&ui.inbox_list);
    clear_list(&ui.schedules_list);
    clear_list(&ui.task_list);
    clear_list(&ui.queue_list);
    ui.detail
        .set_text(tr!("項目を選択してください", "Select an item"));
    ui.chat_entry.set_text("");
    ui.chat_entry
        .set_placeholder_text(Some(tr!("Chief に相談…", "Ask Chief…")));
    ui.placement_dropdown
        .set_model(Some(&gtk4::StringList::new(&["⌂ local"])));
    ui.placement_dropdown.set_selected(0);
    ui.answer_entry.set_text("");
    ui.terminal_tabs.borrow_mut().clear();
    *ui.conversation.borrow_mut() = None;
    while ui.notebook.n_pages() > 1 {
        ui.notebook.remove_page(Some(1));
    }
    ui.notebook.set_current_page(Some(0));
    *ui.last_success.borrow_mut() = None;
    *ui.last_success_clock.borrow_mut() = None;
}

fn switch_profile(ui: &Rc<Ui>, profile: ConnectionProfile) {
    *ui.profile.borrow_mut() = profile;
    clear_connection_view(ui);
    start_connection(ui);
}

fn show_connection_popover(ui: &Rc<Ui>, anchor: &gtk4::Button) {
    let popover = gtk4::Popover::new();
    popover.set_parent(anchor);
    popover.connect_closed(gtk4::prelude::WidgetExt::unparent);
    let content = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
    content.set_margin_start(4);
    content.set_margin_end(4);
    content.set_margin_top(4);
    content.set_margin_bottom(4);
    content.set_width_request(240);
    let current = ui.profile.borrow().name.clone();
    for profile in ConnectionProfile::list() {
        let marker = if profile.name == current {
            "● "
        } else {
            "○ "
        };
        let button = gtk4::Button::with_label(&format!("{marker}{}", profile.label()));
        button.add_css_class("menu-item");
        button.set_height_request(28);
        if let Some(child) = button.child()
            && let Ok(label) = child.downcast::<gtk4::Label>()
        {
            label.set_xalign(0.0);
        }
        content.append(&button);
        let ui2 = Rc::clone(ui);
        let popover2 = popover.clone();
        button.connect_clicked(move |_| {
            popover2.popdown();
            switch_profile(&ui2, profile.clone());
        });
    }
    content.append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));
    let reconnect = gtk4::Button::with_label(tr!("↻ 再接続", "↻ Reconnect"));
    reconnect.add_css_class("menu-item");
    reconnect.set_height_request(28);
    content.append(&reconnect);
    let ui2 = Rc::clone(ui);
    let popover2 = popover.clone();
    reconnect.connect_clicked(move |_| {
        popover2.popdown();
        start_connection(&ui2);
    });
    popover.set_child(Some(&content));
    popover.popup();
}

// Capture motion once, including rows rebuilt by snapshot updates. Leave
// selectable text, links, text fields and resize handles to GTK.
fn interactive_pointers(window: &impl IsA<gtk4::Widget>) {
    let motion = gtk4::EventControllerMotion::new();
    motion.set_propagation_phase(gtk4::PropagationPhase::Capture);
    motion.connect_motion(|controller, x, y| {
        let Some(root) = controller.widget() else {
            return;
        };
        let mut hit = root.pick(x, y, gtk4::PickFlags::INSENSITIVE);
        let mut pointer = false;
        while let Some(w) = hit {
            if !w.is_sensitive() || w.is::<gtk4::Text>() || w.is::<gtk4::TextView>() {
                break;
            }
            if w.is::<gtk4::Button>()
                || w.is::<gtk4::MenuButton>()
                || w.is::<gtk4::Switch>()
                || w.is::<gtk4::DropDown>()
                || w.is::<gtk4::CheckButton>()
                || w.is::<adw::SwitchRow>()
                || w.downcast_ref::<gtk4::ListBoxRow>()
                    .is_some_and(gtk4::prelude::ListBoxRowExt::is_activatable)
                || (w.css_name() == "title" && w.parent().is_some_and(|p| p.is::<gtk4::Expander>()))
                || w.css_name() == "modelbutton"
                || w.css_name() == "tab"
            {
                pointer = true;
                break;
            }
            hit = w.parent();
        }
        if root.cursor().is_some() != pointer {
            root.set_cursor_from_name(pointer.then_some("pointer"));
        }
    });
    motion.connect_leave(|controller| {
        if let Some(root) = controller.widget() {
            root.set_cursor(None);
        }
    });
    window.add_controller(motion);
}

fn build_ui(app: &adw::Application) {
    use_consistent_font_rendering();
    load_css();
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("Ryugu")
        .default_width(1360)
        .default_height(800)
        .build();

    interactive_pointers(&window);
    // Slim title bar only for window drag / controls; worker
    // controls live in the Workers pane.
    let header = adw::HeaderBar::new();
    let header_title = gtk4::Label::new(None);
    header_title.add_css_class("header-title");
    header.set_title_widget(Some(&header_title));
    header.add_css_class("flat");
    let menu = gio::Menu::new();
    crate::language::bind(&menu, |menu| {
        menu.remove_all();

        menu.append(Some(tr!("TODOを追加…", "Add TODO…")), Some("win.new-todo"));
        menu.append(Some(tr!("設定…", "Settings…")), Some("win.preferences"));
    });
    let settings_btn = gtk4::MenuButton::builder()
        .icon_name("open-menu-symbolic")
        .menu_model(&menu)
        .build();
    header.pack_end(&settings_btn);
    crate::language::bind(&settings_btn, |b| {
        b.set_tooltip_text(Some(tr!("メニュー", "Menu")));
    });

    // Reception chat pane
    let chat_list = gtk4::ListBox::new();
    chat_list.set_selection_mode(gtk4::SelectionMode::None);
    let chat_scroll = gtk4::ScrolledWindow::new();
    chat_scroll.set_vexpand(true);
    chat_scroll.set_child(Some(&chat_list));
    // GTK recalculates the scroll range during layout, after rows are added.
    let chat_position = Rc::new(std::cell::Cell::new(spaces::ChatAt::Bottom));
    let position = Rc::clone(&chat_position);
    chat_scroll.vadjustment().connect_changed(move |adj| {
        // The viewport is still allocating its child during "changed".
        // Move it afterwards using the latest position, including user scrolls.
        let position = Rc::clone(&position);
        let adj = adj.clone();
        glib::idle_add_local_once(move || position.get().apply(&adj));
    });
    let position = Rc::clone(&chat_position);
    chat_scroll.vadjustment().connect_value_changed(move |adj| {
        position.set(spaces::ChatAt::read(adj));
    });
    let chat_entry = multiline::MultilineInput::new();
    chat_entry.set_placeholder_text(Some(tr!("Chief に相談…", "Ask Chief…")));
    let placement_dropdown = gtk4::DropDown::from_strings(&["⌂ local"]);
    placement_dropdown.set_width_request(112);
    crate::language::bind(&placement_dropdown, |w| {
        w.set_tooltip_text(Some(tr!("新しいワーカーの実行先", "New worker placement")));
    });
    let chat_send = gtk4::Button::with_label("➤");
    chat_send.add_css_class("suggested-action");
    chat_send.set_width_request(28);
    let chat_input_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    placement_dropdown.set_valign(gtk4::Align::End);
    chat_send.set_valign(gtk4::Align::End);
    chat_input_row.append(&placement_dropdown);
    chat_input_row.append(chat_entry.widget());
    chat_input_row.append(&chat_send);
    let chat_pane = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    // A button only so that, with spaces, it can open their menu; a daemon
    // without spaces leaves it insensitive.
    // An explicit label: the one a button makes from set_label() does not
    // keep its ellipsis, and a long space name would widen the column.
    // The arrow sits apart so that the ellipsis never hides it.
    let chat_title_label = gtk4::Label::new(Some("Chief"));
    chat_title_label.set_width_chars(10);
    chat_title_label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    let chat_title_arrow = gtk4::Label::new(Some("▾"));
    chat_title_arrow.set_visible(false);
    let chat_title_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
    chat_title_box.append(&chat_title_label);
    chat_title_box.append(&chat_title_arrow);
    let chat_title = gtk4::Button::new();
    chat_title.set_child(Some(&chat_title_box));
    chat_title.add_css_class("pane-title-button");
    chat_title.set_halign(gtk4::Align::Start);
    chat_title.set_sensitive(false);
    let chat_meta = gtk4::Label::new(None);
    chat_meta.add_css_class("pane-meta");
    chat_meta.set_halign(gtk4::Align::Start);
    chat_meta.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
    chat_meta.set_visible(false);
    let chat_head = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
    // Pane titles start 16px from the column edge.
    chat_head.set_margin_start(8);
    let chat_activity = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
    chat_activity.add_css_class("reply-activity");
    chat_activity.set_visible(false);
    for _ in 0..3 {
        let dot = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        dot.set_valign(gtk4::Align::Center);
        dot.add_css_class("reply-dot");
        chat_activity.append(&dot);
    }
    let chat_activity_label = gtk4::Label::new(None);
    chat_activity_label.set_margin_start(4);
    chat_activity_label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    chat_activity.append(&chat_activity_label);
    chat_head.append(&chat_title);
    chat_head.append(&chat_meta);
    chat_pane.append(&chat_head);
    chat_pane.append(&chat_scroll);
    chat_pane.append(&chat_activity);
    chat_pane.append(&chat_input_row);
    chat_pane.set_margin_start(8);
    chat_pane.set_margin_end(8);
    chat_pane.set_margin_top(8);
    chat_pane.set_margin_bottom(8);
    chat_pane.add_css_class("pane");

    // Panes
    let inbox_list = gtk4::ListBox::new();
    inbox_list.set_selection_mode(gtk4::SelectionMode::Single);
    let schedules_list = gtk4::ListBox::new();
    schedules_list.set_selection_mode(gtk4::SelectionMode::None);
    let queue_list = gtk4::ListBox::new();
    queue_list.set_selection_mode(gtk4::SelectionMode::Single);
    let task_list = gtk4::ListBox::new();
    task_list.set_selection_mode(gtk4::SelectionMode::Single);

    let detail = gtk4::Label::new(Some(tr!("項目を選択してください", "Select an item")));
    detail.set_wrap(true);
    detail.set_xalign(0.0);
    detail.set_yalign(0.0);
    detail.set_selectable(true);
    detail.set_use_markup(true);
    detail.add_css_class("detail");
    detail.set_margin_start(8);
    detail.set_margin_end(8);
    detail.set_margin_top(8);

    let allow_btn = gtk4::Button::new();
    crate::language::bind(&allow_btn, |b| b.set_label(tr!("✓ 許可", "✓ Allow")));
    allow_btn.set_height_request(28);
    allow_btn.set_width_request(96);
    allow_btn.set_sensitive(false);
    let deny_btn = gtk4::Button::new();
    crate::language::bind(&deny_btn, |b| b.set_label(tr!("✕ 拒否", "✕ Deny")));
    deny_btn.set_height_request(28);
    deny_btn.set_width_request(96);
    deny_btn.set_sensitive(false);
    let answer_entry = gtk4::Entry::new();
    crate::language::bind(&answer_entry, |w| {
        w.set_placeholder_text(Some(tr!("回答…", "Answer…")));
    });
    answer_entry.set_hexpand(true);
    answer_entry.set_height_request(28);
    let send_btn = gtk4::Button::new();
    crate::language::bind(&send_btn, |b| b.set_label(tr!("➤ 送信", "➤ Send")));
    send_btn.set_height_request(28);
    send_btn.set_width_request(80);

    let answer_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    answer_row.append(&allow_btn);
    answer_row.append(&deny_btn);
    answer_row.append(&answer_entry);
    answer_row.append(&send_btn);

    let detail_box = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    let detail_scroll = gtk4::ScrolledWindow::new();
    detail_scroll.set_vexpand(true);
    detail_scroll.set_child(Some(&detail));
    detail_box.append(&detail_scroll);
    detail_box.append(&answer_row);
    let todo_done = gtk4::Button::new();
    crate::language::bind(&todo_done, |b| {
        b.set_label(tr!("✓ 完了にする", "✓ Mark done"));
    });
    todo_done.add_css_class("suggested-action");
    todo_done.set_halign(gtk4::Align::Start);
    todo_done.set_visible(false);
    detail_box.append(&todo_done);
    let notebook = gtk4::Notebook::new();
    notebook.set_vexpand(true);
    notebook.append_page(&detail_box, Some(&crate::language::tab("詳細", "Details")));
    let add_tab_btn = gtk4::Button::with_label("＋");
    add_tab_btn.add_css_class("inline-action");
    add_tab_btn.set_height_request(28);
    add_tab_btn.set_width_request(28);
    crate::language::bind(&add_tab_btn, |w| {
        w.set_tooltip_text(Some(tr!(
            "選択した作業の端末または標準出力を開く",
            "Open the terminal or output for this task"
        )));
    });
    let diff_btn = gtk4::Button::with_label("±");
    diff_btn.add_css_class("inline-action");
    diff_btn.set_height_request(28);
    diff_btn.set_width_request(28);
    crate::language::bind(&diff_btn, |w| {
        w.set_tooltip_text(Some(tr!(
            "選択中のワーカーの差分を開く",
            "Add diff tab for selected worker"
        )));
    });
    let sidecar_btn = gtk4::Button::with_label("▦");
    sidecar_btn.add_css_class("inline-action");
    sidecar_btn.set_height_request(28);
    sidecar_btn.set_width_request(28);
    crate::language::bind(&sidecar_btn, |w| {
        w.set_tooltip_text(Some(tr!(
            "選択中のワーカーのサイドカー",
            "Sidecar blocks in selected worker session"
        )));
    });
    let tab_actions = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    let adopt_btn = gtk4::Button::with_label("⇲");
    adopt_btn.add_css_class("inline-action");
    adopt_btn.set_height_request(28);
    adopt_btn.set_width_request(28);
    crate::language::bind(&adopt_btn, |w| {
        w.set_tooltip_text(Some(tr!(
            "既存の Rex セッションを取り込む",
            "Adopt an existing Rex session"
        )));
    });
    let handoff_btn = gtk4::Button::from_icon_name("phone-symbolic");
    handoff_btn.add_css_class("inline-action");
    handoff_btn.set_height_request(28);
    handoff_btn.set_width_request(28);
    crate::language::bind(&handoff_btn, |w| {
        w.set_tooltip_text(Some(tr!(
            "選択中のワーカーの作業を別の端末で続ける",
            "Continue selected worker on another device"
        )));
    });
    tab_actions.append(&diff_btn);
    tab_actions.append(&handoff_btn);
    tab_actions.append(&adopt_btn);
    tab_actions.append(&sidecar_btn);
    tab_actions.append(&add_tab_btn);
    // Centred at the buttons' own height, as the conversation's toggles
    // under them are, rather than stretched to the tab strip.
    tab_actions.set_valign(gtk4::Align::Center);
    notebook.set_action_widget(&tab_actions, gtk4::PackType::End);
    let detail_pane = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    detail_pane.append(&notebook);
    detail_pane.set_margin_start(8);
    detail_pane.set_margin_end(8);
    detail_pane.set_margin_top(8);
    detail_pane.set_margin_bottom(8);
    detail_pane.add_css_class("pane");
    detail_pane.add_css_class("pane-detail");

    // Additional management lists share the workspace index column.
    let show_all_workers = gtk4::CheckButton::new();
    crate::language::bind(&show_all_workers, |b| {
        b.set_label(Some(tr!("終了したワーカーも表示", "Show finished workers")));
    });
    let (operations_pane, wq_notebook, workers_page, archive_check) = {
        let b = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        let scroll = gtk4::ScrolledWindow::new();
        scroll.set_vexpand(true);
        scroll.set_child(Some(&task_list));
        let queue_scroll = gtk4::ScrolledWindow::new();
        queue_scroll.set_vexpand(true);
        queue_scroll.set_child(Some(&queue_list));
        let wq_notebook = gtk4::Notebook::new();
        wq_notebook.set_vexpand(true);
        let workers_page = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        workers_page.append(&scroll);
        workers_page.append(&show_all_workers);
        wq_notebook.append_page(
            &workers_page,
            Some(&crate::language::tab("ワーカー", "Workers")),
        );
        let queue_page = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        let archive_check = gtk4::CheckButton::new();
        crate::language::bind(&archive_check, |b| {
            b.set_label(Some(tr!("アーカイブを表示", "Show archived")));
        });
        queue_page.append(&archive_check);
        queue_page.append(&queue_scroll);
        wq_notebook.append_page(&queue_page, Some(&crate::language::tab("キュー", "Queue")));
        b.append(&wq_notebook);
        b.set_margin_start(8);
        b.set_margin_end(8);
        b.set_margin_top(8);
        b.set_margin_bottom(8);
        b.add_css_class("pane");
        (b, wq_notebook, workers_page, archive_check)
    };

    let todo_add = gtk4::Button::with_label("+ TODO");
    todo_add.add_css_class("inline-action");
    crate::language::bind(&todo_add, |w| {
        w.set_tooltip_text(Some(tr!(
            "ワーカーを起動せずに TODO を追加",
            "Add a TODO without starting a worker"
        )));
    });
    let (inbox_pane, inbox_title) = pane(tr!("受信箱", "INBOX"), &inbox_list, Some(&todo_add));
    let (schedules_pane, schedules_title) = pane("", &schedules_list, None);
    crate::language::bind(&schedules_title, |l| {
        l.set_text(tr!("定期実行", "Schedules"));
    });
    schedules_pane.set_visible(false);
    wq_notebook.set_scrollable(true);
    wq_notebook.append_page(&inbox_pane, Some(&crate::language::tab("受信箱", "Inbox")));
    wq_notebook.append_page(
        &schedules_pane,
        Some(&crate::language::tab("定期実行", "Schedules")),
    );
    operations_pane.set_width_request(315);
    notebook.set_scrollable(true);

    // Connection state shares the existing one-line status bar; it must not
    // add a banner or change the main panes' height when state changes.
    let connection_label = gtk4::Button::new();
    crate::language::bind(&connection_label, |b| {
        b.set_label(tr!("⌂ ローカル ◌ 接続中", "⌂ Local ◌ Connecting"));
    });
    connection_label.add_css_class("connection-status");
    connection_label.set_height_request(24);
    crate::language::bind(&connection_label, |w| {
        w.set_tooltip_text(Some(tr!("接続プロファイル", "Connection profile")));
    });
    let status = gtk4::Label::new(Some(""));
    status.set_selectable(true);
    status.set_halign(gtk4::Align::Start);
    status.set_hexpand(true);
    status.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    status.add_css_class("status-bar");
    let reconnect_btn = gtk4::Button::new();
    crate::language::bind(&reconnect_btn, |b| {
        b.set_label(tr!("↻ 再接続", "↻ Reconnect"));
    });
    reconnect_btn.add_css_class("status-action");
    reconnect_btn.set_height_request(24);
    reconnect_btn.set_visible(false);
    let local_btn = gtk4::Button::new();
    crate::language::bind(&local_btn, |b| b.set_label(tr!("⌂ ローカル", "⌂ Local")));
    local_btn.add_css_class("status-action");
    local_btn.set_height_request(24);
    local_btn.set_visible(false);
    let status_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    status_row.set_height_request(28);
    status_row.set_margin_start(12);
    status_row.set_margin_end(8);
    status_row.set_margin_top(2);
    status_row.set_margin_bottom(2);
    status_row.add_css_class("status-bar");
    status_row.append(&connection_label);
    status_row.append(&status);
    let usage_strip = gtk4::Box::new(gtk4::Orientation::Horizontal, 5);
    usage_strip.add_css_class("status-bar");
    usage_strip.set_visible(false);
    status_row.append(&usage_strip);
    status_row.append(&reconnect_btn);
    status_row.append(&local_btn);

    let (rail, rail_box) = spaces::build_rail();
    let body = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
    body.append(&rail);
    let daily = daily::Daily::new(&header, &chat_pane, &operations_pane, &detail_pane);
    body.append(&daily.root);

    let root = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
    root.append(&header);
    root.append(&body);
    root.append(&status_row);
    window.set_content(Some(&root));

    let (initial_profile, initial_profile_error) = initial_profile();
    let ui = Rc::new(Ui {
        daily,
        window: window.clone(),
        header_title,
        inbox_title,
        todo_add,
        todo_done,
        answer_row,
        state: Rc::new(RefCell::new(State::default())),
        client: RefCell::new(AsyncClient::new()),
        connection: RefCell::new(None),
        connection_rx: RefCell::new(None),
        profile: RefCell::new(initial_profile),
        generation: RefCell::new(0),
        connection_state: RefCell::new(ConnectionState::Connecting),
        last_success: RefCell::new(None),
        last_success_clock: RefCell::new(None),
        last_error: RefCell::new(None),
        snapshot_inflight: RefCell::new(false),
        chat_activity,
        chat_activity_label,
        chat_sending: std::cell::Cell::default(),
        chat_revision: std::cell::Cell::default(),
        chat_position,
        callbacks: RefCell::new(HashMap::new()),
        chat_list,
        chat_scroll,
        chat_entry: chat_entry.clone(),
        placement_dropdown: placement_dropdown.clone(),
        chat_send: chat_send.clone(),
        inbox_list,
        schedules_list,
        task_list,
        detail,
        connection_label,
        status,
        usage_strip,
        usage: RefCell::default(),
        reconnect_btn,
        local_btn,
        allow_btn,
        deny_btn,
        answer_entry,
        send_btn,
        schedules_pane: schedules_pane.clone(),
        notebook: notebook.clone(),
        terminal_tabs: RefCell::new(Vec::new()),
        conversation: RefCell::new(None),
        peek: peek::Peek::default(),
        queue_list,
        wq_notebook,
        workers_page,
        show_all_workers,
        rail,
        rail_box,
        chat_title,
        chat_meta,
    });
    daily::connect(&ui, app);
    spaces::connect(&ui, app);
    let weak = Rc::downgrade(&ui);
    adw::StyleManager::default().connect_dark_notify(move |_| {
        if let Some(ui) = weak.upgrade() {
            apply_css(&current_settings());
            update_detail(&ui);
        }
    });

    {
        let ui2 = Rc::clone(&ui);
        ui.show_all_workers
            .connect_toggled(move |_| force_refresh(&ui2));
    }
    // Selection handlers
    {
        let ui2 = Rc::clone(&ui);
        ui.inbox_list.connect_row_selected(move |_, row| {
            if ui2.state.borrow().rebuilding {
                return;
            }
            let id = row.map(|r| r.widget_name().to_string());
            if id.is_some() {
                ui2.daily.show_tools();
                ui2.notebook.set_current_page(Some(0));
            }
            ui2.state.borrow_mut().selected_request = id;
            update_detail(&ui2);
        });
    }
    {
        let ui2 = Rc::clone(&ui);
        ui.task_list.connect_row_selected(move |_, row| {
            if ui2.state.borrow().rebuilding {
                return;
            }
            let id = row.map(|r| r.widget_name().to_string());
            if id.is_some() {
                ui2.daily.show_tools();
                // A selected inbox item would keep the detail pane, so the
                // clicked worker would neither show nor become seen.
                ui2.inbox_list.unselect_all();
                ui2.state.borrow_mut().selected_request = None;
            }
            let latest = id.as_ref().and_then(|wid| {
                ui2.state.borrow().snapshot["workers"]
                    .as_array()
                    .and_then(|ws| {
                        ws.iter()
                            .find(|w| w["worker_id"] == wid.as_str())
                            .and_then(|w| {
                                attention::worker_task_id(w).map(std::string::ToString::to_string)
                            })
                    })
            });
            {
                let mut st = ui2.state.borrow_mut();
                st.selected_worker.clone_from(&id);
                st.selected_task = latest;
            }
            update_detail(&ui2);
            // A worker opens on its work log; the details stay a tab away.
            if let Some(id) = id {
                conversation::open(&ui2, &id);
            }
            mark_selected_seen(&ui2);
        });
    }

    {
        let ui2 = Rc::clone(&ui);
        ui.queue_list.connect_row_selected(move |_, row| {
            if ui2.state.borrow().rebuilding {
                return;
            }
            let task_id = row.map(|r| r.widget_name().to_string());
            if task_id.is_some() {
                ui2.daily.show_tools();
                ui2.notebook.set_current_page(Some(0));
                ui2.inbox_list.unselect_all();
                ui2.state.borrow_mut().selected_request = None;
            }
            let worker_id = task_id.as_ref().and_then(|tid| {
                let st = ui2.state.borrow();
                let tasks = if st.show_archive {
                    &st.snapshot["archived_tasks"]
                } else {
                    &st.snapshot["tasks"]
                };
                tasks
                    .as_array()
                    .and_then(|items| items.iter().find(|t| t["task_id"] == tid.as_str()))
                    .and_then(|t| t["worker_id"].as_str().map(str::to_string))
            });
            {
                let mut st = ui2.state.borrow_mut();
                st.selected_task = task_id;
                st.selected_worker = worker_id;
            }
            update_detail(&ui2);
            mark_selected_seen(&ui2);
        });
    }
    {
        let ui2 = Rc::clone(&ui);
        window.connect_is_active_notify(move |window| {
            if window.is_active() {
                withdraw_background_notices(&ui2);
                mark_selected_seen(&ui2);
            }
        });
        // Coming back from a terminal or diff tab shows the detail again.
        let ui2 = Rc::clone(&ui);
        ui.notebook
            .connect_page_notify(move |_| mark_selected_seen(&ui2));
        // GNotification can outlive the app; a notification left behind
        // could not open its item, so close them with the window.
        let ui2 = Rc::clone(&ui);
        window.connect_close_request(move |_| {
            withdraw_all_notices(&ui2);
            glib::Propagation::Proceed
        });
    }
    {
        // The target is the item's space (empty from a daemon without
        // spaces) and its id; an item in another space switches to it.
        let target_ty = glib::VariantTy::new("(ss)").expect("valid variant type");
        let open_request = gio::SimpleAction::new("open-request", Some(target_ty));
        let ui2 = Rc::clone(&ui);
        open_request.connect_activate(move |_, target| {
            ui2.window.present();
            let Some((space, request_id)) = target.and_then(glib::Variant::get::<(String, String)>)
            else {
                return;
            };
            // Another space keeps its open tab for later and opens on the
            // first page.
            if spaces::open_in_space(&ui2, &space, spaces::Opened::Request(request_id.clone())) {
                ui2.daily.show_tools();
                return;
            }
            ui2.daily.show_tools();
            ui2.notebook.set_current_page(Some(0));
            ui2.state.borrow_mut().selected_request = Some(request_id.clone());
            select_row(&ui2.inbox_list, Some(&request_id));
            update_detail(&ui2);
        });
        app.add_action(&open_request);
        let open_task = gio::SimpleAction::new("open-task", Some(target_ty));
        let ui2 = Rc::clone(&ui);
        open_task.connect_activate(move |_, target| {
            ui2.window.present();
            let Some((space, task_id)) = target.and_then(glib::Variant::get::<(String, String)>)
            else {
                return;
            };
            if spaces::open_in_space(&ui2, &space, spaces::Opened::Task(task_id.clone())) {
                ui2.daily.show_tools();
                return;
            }
            ui2.daily.show_tools();
            ui2.notebook.set_current_page(Some(0));
            select_task(&ui2, &task_id);
        });
        app.add_action(&open_task);
    }

    // Actions
    {
        let ui2 = Rc::clone(&ui);
        ui.todo_add
            .connect_clicked(move |anchor| show_todo_entry(&ui2, anchor));
        let ui2 = Rc::clone(&ui);
        ui.todo_done
            .connect_clicked(move |_| answer_selected(&ui2, &json!({"done": true})));
    }
    for (btn, decision) in [(&ui.allow_btn, "allow"), (&ui.deny_btn, "deny")] {
        let ui2 = Rc::clone(&ui);
        let decision = decision.to_string();
        btn.connect_clicked(move |_| {
            answer_selected(&ui2, &json!({"decision": decision}));
        });
    }
    {
        let ui2 = Rc::clone(&ui);
        ui.send_btn.connect_clicked(move |_| {
            let text = ui2.answer_entry.text().to_string();
            if text.trim().is_empty() {
                set_status(&ui2, tr!("回答を入力してください", "Answer is empty"));
                return;
            }
            answer_selected(&ui2, &json!({"text": text}));
            ui2.answer_entry.set_text("");
        });
    }
    {
        let ui2 = Rc::clone(&ui);
        diff_btn.connect_clicked(move |_| {
            let (worker_id, name) = {
                let st = ui2.state.borrow();
                let wid = st.selected_worker.clone();
                let name = wid.as_ref().and_then(|id| {
                    st.snapshot["workers"].as_array().and_then(|ws| {
                        ws.iter()
                            .find(|w| w["worker_id"] == id.as_str())
                            .and_then(|w| w["title"].as_str().map(std::string::ToString::to_string))
                    })
                });
                (wid, name)
            };
            match worker_id {
                Some(id) => add_diff_tab(&ui2, &id, name.as_deref().unwrap_or("worker")),
                None => set_status(
                    &ui2,
                    tr!("ワーカーを選択してください", "Select a worker first"),
                ),
            }
        });
    }
    {
        let ui2 = Rc::clone(&ui);
        add_tab_btn.connect_clicked(move |_| {
            let (task_id, title) = {
                let st = ui2.state.borrow();
                let task_id = st.selected_task.clone();
                let title = task_id.as_ref().and_then(|id| {
                    st.snapshot["tasks"].as_array().and_then(|tasks| {
                        tasks
                            .iter()
                            .find(|t| t["task_id"] == id.as_str())
                            .and_then(|t| t["title"].as_str().map(std::string::ToString::to_string))
                    })
                });
                (task_id, title)
            };
            match task_id {
                Some(id) => add_terminal_tab(&ui2, &id, title.as_deref().unwrap_or("worker")),
                None => set_status(&ui2, tr!("作業を選択してください", "Select a task first")),
            }
        });
    }
    {
        let ui2 = Rc::clone(&ui);
        let btn = sidecar_btn.clone();
        sidecar_btn.connect_clicked(move |_| {
            show_sidecar_popover(&ui2, &btn, None);
        });
    }
    {
        let ui2 = Rc::clone(&ui);
        let btn = handoff_btn.clone();
        handoff_btn.connect_clicked(move |_| {
            show_handoff_popover(&ui2, &btn, None);
        });
    }
    {
        let ui2 = Rc::clone(&ui);
        let btn = adopt_btn.clone();
        adopt_btn.connect_clicked(move |_| {
            show_adopt_popover(&ui2, &btn);
        });
    }
    {
        let ui2 = Rc::clone(&ui);
        archive_check.connect_toggled(move |check| {
            ui2.state.borrow_mut().show_archive = check.is_active();
            force_refresh(&ui2);
        });
    }
    {
        let ui2 = Rc::clone(&ui);
        placement_dropdown.connect_selected_notify(move |dropdown| {
            {
                let mut state = ui2.state.borrow_mut();
                let host = state
                    .placement_hosts
                    .get(dropdown.selected() as usize)
                    .cloned()
                    .unwrap_or_else(|| "local".into());
                state.placement_host = host;
            }
            update_chat_placeholder(&ui2);
        });
    }
    {
        let ui2 = Rc::clone(&ui);
        let entry = chat_entry.clone();
        let send = move || {
            let text = entry.text();
            if text.trim().is_empty() || ui2.chat_sending.get() {
                return;
            }
            let operation_id = {
                let mut state = ui2.state.borrow_mut();
                state
                    .manager_operation_id
                    .get_or_insert_with(new_operation_id)
                    .clone()
            };
            let ui3 = Rc::clone(&ui2);
            let entry2 = entry.clone();
            // The answer may come back after the operator moved to another
            // space; it then belongs to the space the text was typed in.
            let sent_in = ui2.state.borrow().space.clone();
            ui2.chat_sending.set(true);
            ui2.chat_activity_label.set_text(tr!("送信中", "Sending"));
            ui2.chat_activity.set_visible(true);
            call_async(
                &ui2,
                "reception_send",
                spaces::with_space(
                    &ui2,
                    json!({
                        "body": text,
                        "operation_id": operation_id,
                        "placement_host": selected_placement_host(&ui2),
                    }),
                ),
                MUTATION_TIMEOUT,
                move |result| match result {
                    Ok(_) => {
                        if spaces::sent_elsewhere(&ui3, sent_in.as_deref(), true) {
                            return;
                        }
                        ui3.state.borrow_mut().manager_operation_id = None;

                        show_manager_busy(&ui3, true);
                        if entry2.text() == text {
                            entry2.set_text("");
                        }
                        force_refresh(&ui3);
                    }
                    Err(error) => {
                        if ui3.state.borrow().space == sent_in {
                            show_manager_busy(
                                &ui3,
                                ui3.state.borrow().snapshot["reception_busy"] == true,
                            );
                        }
                        mark_request_error(&ui3, &error);
                        if error.is_transport() {
                            set_status(
                                &ui3,
                                tr!(
                                    "送信結果が不明です。再試行時は同じ操作として送信します",
                                    "Delivery to Chief is unconfirmed. Retrying will reuse this operation."
                                ),
                            );
                        } else {
                            if error.code() == Some("operation_conflict")
                                && !spaces::sent_elsewhere(&ui3, sent_in.as_deref(), false)
                            {
                                ui3.state.borrow_mut().manager_operation_id = None;
                            }
                            set_status(&ui3, &error.to_string());
                        }
                    }
                },
            );
        };
        let send2 = send.clone();
        chat_send.connect_clicked(move |_| send2());
        chat_entry.connect_send(send);
    }
    {
        let ui2 = Rc::clone(&ui);
        let anchor = ui.connection_label.clone();
        ui.connection_label.connect_clicked(move |_| {
            show_connection_popover(&ui2, &anchor);
        });
    }
    {
        let ui2 = Rc::clone(&ui);
        ui.reconnect_btn.connect_clicked(move |_| {
            start_connection(&ui2);
        });
    }
    {
        let ui2 = Rc::clone(&ui);
        ui.local_btn.connect_clicked(move |_| {
            switch_profile(&ui2, ConnectionProfile::local());
        });
    }

    render_connection(&ui);
    if let Some(error) = initial_profile_error {
        set_status(&ui, &error);
        set_connection_state(&ui, ConnectionState::Disconnected, Some(error));
    } else {
        start_connection(&ui);
    }
    {
        let ui2 = Rc::clone(&ui);
        glib::timeout_add_local(Duration::from_millis(50), move || {
            poll_client(&ui2);
            glib::ControlFlow::Continue
        });
    }
    {
        let ui2 = Rc::clone(&ui);
        glib::timeout_add_local(Duration::from_secs(1), move || {
            refresh(&ui2, None);
            glib::ControlFlow::Continue
        });
    }

    window.present();
}

fn set_status(ui: &Ui, msg: &str) {
    ui.status.set_text(msg);
}

fn force_refresh(ui: &Rc<Ui>) {
    ui.state.borrow_mut().last_json.clear();
    refresh(ui, None);
}

fn show_todo_entry(ui: &Rc<Ui>, anchor: &gtk4::Button) {
    let (popover, content) = spaces::popover_box(anchor);
    let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    let entry = gtk4::Entry::new();
    entry.set_placeholder_text(Some(tr!("自分でやること…", "Personal task…")));
    entry.set_hexpand(true);
    let add = gtk4::Button::with_label(tr!("追加", "Add"));
    add.add_css_class("suggested-action");
    add.set_sensitive(false);
    row.append(&entry);
    row.append(&add);
    content.append(&row);
    let error = gtk4::Label::new(None);
    error.add_css_class("error-text");
    error.set_wrap(true);
    error.set_max_width_chars(32);
    error.set_visible(false);
    content.append(&error);
    let add_button = add.clone();
    entry.connect_changed(move |entry| add_button.set_sensitive(!entry.text().trim().is_empty()));
    let add_button = add.clone();
    entry.connect_activate(move |_| {
        if add_button.is_sensitive() {
            add_button.emit_clicked();
        }
    });
    let ui = Rc::clone(ui);
    let popup = popover.downgrade();
    let input = entry.downgrade();
    add.connect_clicked(move |button| {
        let Some(entry) = input.upgrade() else { return };
        let params = spaces::with_space(&ui, json!({"title":entry.text().trim()}));
        button.set_sensitive(false);
        entry.set_sensitive(false);
        let ui2 = Rc::clone(&ui);
        let popup = popup.clone();
        let button = button.clone();
        let error = error.clone();
        call_async(
            &ui,
            "add_todo",
            params,
            MUTATION_TIMEOUT,
            move |result| match result {
                Ok(_) => {
                    if let Some(popup) = popup.upgrade() {
                        popup.popdown();
                    }
                    force_refresh(&ui2);
                }
                Err(e) => {
                    mark_request_error(&ui2, &e);
                    error.set_text(&e.to_string());
                    error.set_visible(true);
                    button.set_sensitive(true);
                    entry.set_sensitive(true);
                    entry.grab_focus();
                    set_status(
                        &ui2,
                        &tr_format!(
                            "TODO を追加できませんでした。{e}",
                            "Could not add TODO: {e}"
                        ),
                    );
                }
            },
        );
    });
    popover.popup();
    entry.grab_focus();
}

fn answer_selected(ui: &Rc<Ui>, answer: &Value) {
    let (request_id, revision) = {
        let st = ui.state.borrow();
        let Some(req) = st.selected_request.clone() else {
            set_status(
                ui,
                tr!("受信箱の項目を選択してください", "No inbox item selected"),
            );
            return;
        };
        let revision = st.snapshot["inbox"]
            .as_array()
            .and_then(|items| items.iter().find(|i| i["request_id"] == req.as_str()))
            .and_then(|i| i["revision"].as_i64())
            .unwrap_or(0);
        (req, revision)
    };
    let ui2 = Rc::clone(ui);
    call_async(
        ui,
        "answer_inbox",
        json!({"request_id": request_id, "expected_revision": revision, "answer": answer}),
        MUTATION_TIMEOUT,
        move |result| match result {
            Ok(_) => {
                // Another item, or another space, may be shown by now.
                let mut st = ui2.state.borrow_mut();
                if st.selected_request.as_deref() == Some(request_id.as_str()) {
                    st.selected_request = None;
                }
                drop(st);
                force_refresh(&ui2);
            }
            Err(error) => {
                mark_request_error(&ui2, &error);
                if error.is_transport() {
                    set_status(
                        &ui2,
                        tr!(
                            "回答の送信結果が不明です。再試行の前に更新します",
                            "Answer result unknown; refreshing before any retry"
                        ),
                    );
                    force_refresh(&ui2);
                } else {
                    set_status(
                        &ui2,
                        &tr_format!("回答できませんでした。{error}", "Could not answer: {error}"),
                    );
                }
            }
        },
    );
}

fn placement_label(host: &str) -> String {
    if host == "local" {
        "⌂ local".into()
    } else {
        format!("🖥 {host}")
    }
}

fn selected_placement_host(ui: &Ui) -> String {
    let state = ui.state.borrow();
    if state.placement_host.is_empty() {
        "local".into()
    } else {
        state.placement_host.clone()
    }
}

fn update_placement_selector(ui: &Rc<Ui>, snap: &Value) {
    let mut hosts: Vec<String> = snap["diagnostics"]["hosts"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|h| h.as_str().map(std::string::ToString::to_string))
        .collect();
    if !hosts.iter().any(|h| h == "local") {
        hosts.insert(0, "local".into());
    }
    hosts.dedup();
    let selected = {
        let mut state = ui.state.borrow_mut();
        if state.placement_hosts == hosts {
            return;
        }
        if !hosts.iter().any(|h| h == &state.placement_host) {
            state.placement_host = "local".into();
        }
        state.placement_hosts.clone_from(&hosts);
        state.placement_host.clone()
    };
    let labels: Vec<String> = hosts.iter().map(|h| placement_label(h)).collect();
    let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    ui.placement_dropdown
        .set_model(Some(&gtk4::StringList::new(&label_refs)));
    let index = hosts.iter().position(|h| h == &selected).unwrap_or(0);
    ui.placement_dropdown
        .set_selected(u32::try_from(index).unwrap_or(0));
}

fn refresh(ui: &Rc<Ui>, _limit_spin: Option<&gtk4::SpinButton>) {
    if ui.connection.borrow().is_none() || *ui.snapshot_inflight.borrow() {
        return;
    }
    *ui.snapshot_inflight.borrow_mut() = true;
    let ui2 = Rc::clone(ui);
    let asked = ui.state.borrow().space.clone();
    let revision = ui.chat_revision.get();
    let params = spaces::with_space(ui, json!({"workflow":true}));
    call_async(ui, "snapshot", params, SNAPSHOT_TIMEOUT, move |result| {
        *ui2.snapshot_inflight.borrow_mut() = false;
        let snap = match result {
            Ok(snap) => snap,
            Err(error) => {
                mark_request_error(&ui2, &error);
                // The operator moved to another space meanwhile.
                if ui2.state.borrow().space != asked {
                    refresh(&ui2, None);
                    return;
                }
                if asked.is_some() && error.code() == Some("not_found") {
                    // The space was archived or the daemon lost it.
                    spaces::fall_back_to_default(&ui2);
                    return;
                }
                set_status(&ui2, &error.to_string());
                return;
            }
        };
        mark_connected(&ui2);
        // The operator switched spaces while this one was on its way.
        if ui2.state.borrow().space != asked {
            refresh(&ui2, None);
            return;
        }
        spaces::take_shown_space(&ui2, &snap);
        usage::update(&ui2, &snap);
        // Ignore polls started before acknowledgement, even when the
        // operation ID has already returned to None.
        if !ui2.chat_sending.get() && revision == ui2.chat_revision.get() {
            show_manager_busy(&ui2, snap["reception_busy"] == true);
        }
        let text = snap.to_string();
        {
            let mut st = ui2.state.borrow_mut();
            if st.last_json == text {
                // Waiting times in the inbox age without a snapshot change.
                let redraw_inbox = st.inbox_minute != now_unix() / 60;
                drop(st);
                if redraw_inbox {
                    rebuild_inbox(&ui2, &snap);
                }
                update_terminal_tabs(&ui2);
                // Sends a mark again after one was lost; nothing changes in
                // the snapshot until it arrives.
                mark_selected_seen(&ui2);
                spaces::mark_read_if_shown(&ui2);
                return;
            }
            st.last_json = text;
            st.snapshot = snap.clone();
        }
        daily::refresh(&ui2);
        update_placement_selector(&ui2, &snap);
        spaces::show_space(&ui2, &snap);
        let unseen = attention::unseen_count(&snap);
        let queue = if unseen == 0 {
            tr!("キュー", "Queue").to_string()
        } else {
            tr_format!("キュー · 未読{unseen}", "Queue · {unseen} unread")
        };
        if let Some(page) = ui2.wq_notebook.nth_page(Some(1)) {
            ui2.wq_notebook.set_tab_label_text(&page, &queue);
        }
        ui2.wq_notebook.set_tab_label_text(
            &ui2.workers_page,
            &tr_format!(
                "ワーカー ({}/{})",
                "Workers ({}/{})",
                snap["reserved_slots"].as_i64().unwrap_or(0),
                snap["worker_limit"].as_i64().unwrap_or(0)
            ),
        );
        // The window title and the status bar count every space; the panes
        // count the one shown.
        let needs_you = attention::needs_you_total(&snap);
        let mut needs_you_text = if needs_you > 0 {
            tr_format!(" · 要対応{needs_you}件", " · Needs you: {needs_you}")
        } else {
            String::new()
        };
        let elsewhere = attention::needs_you_elsewhere(&snap);
        if elsewhere > 0 && !ui2.rail.is_visible() {
            needs_you_text.push_str(&tr_format!(
                "（他のスペースに{elsewhere}件）",
                " ({elsewhere} in other spaces)"
            ));
        }
        let unseen_total = attention::unseen_total(&snap);
        let unseen_total_text = if unseen_total > 0 {
            tr_format!(" · 未読{unseen_total}件", " · {unseen_total} unseen")
        } else {
            String::new()
        };
        update_attention_titles(&ui2, needs_you);
        notify_changes(&ui2, &snap);
        if ui2.state.borrow().editing_worker.is_none()
            && ui2.state.borrow().open_worker_popovers == 0
        {
            rebuild_lists(&ui2, &snap);
            // After the chat has its new rows and its scroll position; a
            // chat left as it was may not show the newest reply.
            let ui3 = Rc::clone(&ui2);
            glib::idle_add_local_once(move || spaces::mark_read_if_shown(&ui3));
        }
        update_detail(&ui2);
        update_terminal_tabs(&ui2);
        mark_selected_seen(&ui2);
        let unknown = snap["unknown_attempts"].as_u64().unwrap_or(0);
        let busy = if snap["reception_busy"] == true {
            tr!(" · Chief が応答中…", " · Chief is thinking…")
        } else {
            ""
        };
        let unknown_text = if unknown > 0 {
            tr_format!(
                " · ⚠ 状態不明{unknown}件、割り当て停止中",
                " · ⚠ {unknown} unknown attempt(s), dispatch paused"
            )
        } else {
            String::new()
        };
        set_status(
            &ui2,
            &tr_format!(
                "実行枠 {}/{}{busy}{unknown_text}{needs_you_text}{unseen_total_text}",
                "workers {}/{} reserved{busy}{unknown_text}{needs_you_text}{unseen_total_text}",
                snap["reserved_slots"],
                snap["worker_limit"]
            ),
        );
    });
}

fn clear_list(list: &gtk4::ListBox) {
    while let Some(row) = list.row_at_index(0) {
        list.remove(&row);
    }
}

fn esc(text: &str) -> String {
    glib::markup_escape_text(text).to_string()
}

#[derive(Clone, Copy)]
struct StatusMark {
    name: &'static str,
    style: &'static str,
}

impl StatusMark {
    fn task(status: &str, agent: &str) -> Self {
        let (name, style) = match (status, agent) {
            ("done", _) => (tr!("完了", "done"), "done"),
            ("failed", _) => (tr!("失敗", "failed"), "failed"),
            ("cancelled", _) => (tr!("中止", "cancelled"), "held"),
            ("held", _) => (tr!("保留中", "held"), "held"),
            ("needs_attention", _) => (tr!("要確認", "needs attention"), "waiting"),
            ("cancelling", _) => (tr!("中止中", "cancelling"), "waiting"),
            ("active", "waiting_permission") => (tr!("権限確認", "permission"), "waiting"),
            ("active", "waiting_question") => (tr!("質問", "question"), "waiting"),
            ("active", "idle") => (tr!("待機", "idle"), "pending"),
            ("active", _) => (tr!("実行中", "running"), "working"),
            ("queued", _) => (tr!("順番待ち", "queued"), "pending"),
            _ => (tr!("不明", "unknown"), "pending"),
        };
        Self { name, style }
    }

    fn widget(self) -> gtk4::Box {
        let slot = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        slot.set_width_request(12);
        slot.set_hexpand(false);
        slot.set_tooltip_text(Some(self.name));
        if self.style == "working" {
            let spinner = gtk4::Spinner::new();
            spinner.add_css_class("working");
            spinner.start();
            slot.append(&spinner);
        } else {
            let dot = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
            dot.add_css_class("status-dot");
            dot.add_css_class(self.style);
            dot.set_valign(gtk4::Align::Center);
            dot.set_halign(gtk4::Align::Center);
            dot.set_hexpand(true);
            slot.append(&dot);
        }
        slot
    }
}

fn clipped_lines(
    markup: &str,
    max_lines: i32,
    mark: StatusMark,
    icon: Option<&gtk4::Image>,
) -> gtk4::Box {
    // One label per line: Pango ellipsizes each paragraph separately,
    // so a single multi-line label cannot enforce a fixed row height.
    let lines = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
    for line in markup
        .lines()
        .take(usize::try_from(max_lines.max(1)).unwrap_or(1))
    {
        let label = gtk4::Label::new(None);
        theme::bind_markup(&label, line);
        label.set_selectable(true);
        label.set_xalign(0.0);
        label.set_wrap(false);
        label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        label.set_hexpand(true);
        if lines.first_child().is_none() {
            let heading = gtk4::Box::new(gtk4::Orientation::Horizontal, 5);
            heading.append(&mark.widget());
            if let Some(image) = icon {
                heading.append(image);
            }
            heading.append(&label);
            lines.append(&heading);
        } else {
            label.set_margin_start(if icon.is_some() { 36 } else { 17 });
            lines.append(&label);
        }
    }
    lines.set_margin_start(8);
    lines.set_margin_end(8);
    lines.set_margin_top(5);
    lines.set_margin_bottom(5);
    lines
}

/// Selects a clicked row. GTK emits row-selected only when the selection
/// changes, so a click on the row that is already selected emits it here:
/// the row must still show, for example after an inbox item took the
/// detail pane, or after a newer task finished on the selected worker.
fn press_row(list: &gtk4::ListBox, row: &gtk4::ListBoxRow) {
    if row.is_selected() {
        list.emit_by_name::<()>("row-selected", &[&Some(row.clone())]);
    } else {
        list.select_row(Some(row));
    }
}

fn add_row(
    list: &gtk4::ListBox,
    id: &str,
    markup: &str,
    max_lines: i32,
    mark: StatusMark,
) -> gtk4::ListBoxRow {
    let row = gtk4::ListBoxRow::new();
    row.set_widget_name(id);
    row.set_child(Some(&clipped_lines(markup, max_lines, mark, None)));
    // Selectable label text would otherwise swallow the row click;
    // select the row on press (capture phase), text drag still works.
    let gesture = gtk4::GestureClick::new();
    gesture.set_propagation_phase(gtk4::PropagationPhase::Capture);
    {
        let list = list.clone();
        let row2 = row.clone();
        gesture.connect_pressed(move |_, _, _, _| {
            press_row(&list, &row2);
        });
    }
    row.add_controller(gesture);
    list.append(&row);
    row
}

fn track_worker_popover(ui: &Rc<Ui>, popover: &gtk4::Popover) {
    ui.state.borrow_mut().open_worker_popovers += 1;
    let state = Rc::clone(&ui.state);
    popover.connect_closed(move |popover| {
        popover.unparent();
        let mut st = state.borrow_mut();
        st.open_worker_popovers = st.open_worker_popovers.saturating_sub(1);
        // The worker list was not rebuilt while this popover was
        // anchored to a row; resync on the next poll.
        st.last_json.clear();
    });
}

fn add_worker_row(
    ui: &Rc<Ui>,
    worker: &Value,
    icon: Option<&gtk4::Image>,
    markup: &str,
) -> gtk4::ListBoxRow {
    let worker_id = worker["worker_id"].as_str().unwrap_or("");
    let title = worker["title"].as_str().unwrap_or("");
    let latest_task_id = attention::worker_task_id(worker).map(std::string::ToString::to_string);
    let mark = if worker["standby"] == true {
        StatusMark {
            name: tr!("追加依頼を待機中", "Waiting for follow-up"),
            style: "pending",
        }
    } else {
        StatusMark::task(
            attention::worker_status(worker),
            worker["agent_state"].as_str().unwrap_or(""),
        )
    };
    let label = clipped_lines(markup, 2, mark, icon);
    label.set_hexpand(true);
    let menu_btn = gtk4::Button::with_label("⋮");
    menu_btn.add_css_class("worker-menu");
    menu_btn.set_width_request(28);
    menu_btn.set_height_request(28);
    menu_btn.set_valign(gtk4::Align::Center);
    menu_btn.set_margin_end(4);
    menu_btn.set_tooltip_text(Some(tr!("ワーカーの操作", "Worker actions")));
    let view_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
    view_box.append(&label);
    view_box.append(&menu_btn);

    let entry = gtk4::Entry::new();
    entry.set_text(title);
    entry.set_hexpand(true);
    entry.set_height_request(28);
    entry.set_tooltip_text(Some(tr!(
        "ワーカー名（Enter で保存、Esc で取消）",
        "Worker name (Enter to save, Esc to cancel)"
    )));
    let save_btn = gtk4::Button::with_label("✓");
    save_btn.add_css_class("inline-action");
    save_btn.set_tooltip_text(Some(tr!("名前を保存", "Save name")));
    let cancel_btn = gtk4::Button::with_label("×");
    cancel_btn.add_css_class("inline-action");
    cancel_btn.set_tooltip_text(Some(tr!("名前の変更を取り消す", "Cancel rename")));
    let edit_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
    edit_box.set_margin_start(0);
    edit_box.set_margin_end(0);
    edit_box.set_margin_top(2);
    edit_box.set_margin_bottom(2);
    edit_box.append(&entry);
    edit_box.append(&save_btn);
    edit_box.append(&cancel_btn);

    let stack = gtk4::Stack::new();
    stack.set_transition_type(gtk4::StackTransitionType::None);
    stack.add_named(&view_box, Some("view"));
    stack.add_named(&edit_box, Some("edit"));
    stack.set_visible_child_name("view");

    let row = gtk4::ListBoxRow::new();
    row.set_widget_name(worker_id);
    row.set_child(Some(&stack));
    row.set_tooltip_text(Some(tr!(
        "ダブルクリックで名前を変更、⋮ で操作",
        "Double-click to rename; ⋮ for worker actions"
    )));

    let state = Rc::clone(&ui.state);
    let status = ui.status.clone();
    let finish: Rc<dyn Fn()> = {
        let stack = stack.clone();
        let state = Rc::clone(&state);
        Rc::new(move || {
            stack.set_visible_child_name("view");
            let mut st = state.borrow_mut();
            st.editing_worker = None;
            // Resync on the next poll; list rebuilds were deferred
            // while the inline form was open.
            st.last_json.clear();
        })
    };
    let save: Rc<dyn Fn()> = {
        let entry = entry.clone();
        let finish = Rc::clone(&finish);
        let worker_id = worker_id.to_string();
        let ui = Rc::clone(ui);
        Rc::new(move || {
            let name = entry.text().trim().to_string();
            if name.is_empty() {
                status.set_text(tr!("ワーカー名を入力してください", "Worker name is empty"));
                entry.grab_focus();
                return;
            }
            let finish = Rc::clone(&finish);
            let entry = entry.clone();
            let status = status.clone();
            let ui2 = Rc::clone(&ui);
            call_async(
                &ui,
                "rename_worker",
                json!({"worker_id": worker_id, "name": name}),
                MUTATION_TIMEOUT,
                move |result| match result {
                    Ok(_) => finish(),
                    Err(error) => {
                        mark_request_error(&ui2, &error);
                        status.set_text(&error.to_string());
                        entry.grab_focus();
                    }
                },
            );
        })
    };
    {
        let save = Rc::clone(&save);
        entry.connect_activate(move |_| save());
    }
    {
        let save = Rc::clone(&save);
        save_btn.connect_clicked(move |_| save());
    }
    {
        let finish = Rc::clone(&finish);
        cancel_btn.connect_clicked(move |_| finish());
    }
    {
        let finish = Rc::clone(&finish);
        let keys = gtk4::EventControllerKey::new();
        keys.connect_key_pressed(move |_, key, _, _| {
            if key == gtk4::gdk::Key::Escape {
                finish();
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        entry.add_controller(keys);
    }

    let start_rename: Rc<dyn Fn()> = {
        let stack = stack.clone();
        let entry = entry.clone();
        let state = Rc::clone(&state);
        let worker_id = worker_id.to_string();
        let title = title.to_string();
        Rc::new(move || {
            {
                let mut st = state.borrow_mut();
                if st.editing_worker.is_some()
                    && st.editing_worker.as_deref() != Some(worker_id.as_str())
                {
                    return;
                }
                st.editing_worker = Some(worker_id.clone());
            }
            entry.set_text(&title);
            stack.set_visible_child_name("edit");
            entry.grab_focus();
            entry.select_region(0, -1);
        })
    };
    {
        let ui2 = Rc::clone(ui);
        let anchor = menu_btn.clone();
        let worker_id = worker_id.to_string();
        let title = title.to_string();
        let start_rename = Rc::clone(&start_rename);
        menu_btn.connect_clicked(move |_| {
            show_worker_menu(
                &ui2,
                &anchor,
                &worker_id,
                &title,
                latest_task_id.as_deref(),
                Rc::clone(&start_rename),
            );
        });
    }

    let gesture = gtk4::GestureClick::new();
    gesture.set_propagation_phase(gtk4::PropagationPhase::Capture);
    {
        let list = ui.task_list.clone();
        let row2 = row.clone();
        let start_rename = Rc::clone(&start_rename);
        gesture.connect_pressed(move |_, n_press, x, _| {
            press_row(&list, &row2);
            // The ⋮ button occupies the right edge; double-clicking
            // it should open the menu, not rename.
            if n_press == 2 && x < f64::from(row2.width() - 36) {
                start_rename();
            }
        });
    }
    row.add_controller(gesture);
    ui.task_list.append(&row);
    row
}

fn select_row(list: &gtk4::ListBox, id: Option<&String>) {
    let mut i = 0;
    while let Some(row) = list.row_at_index(i) {
        if Some(row.widget_name().to_string()).as_ref() == id {
            list.select_row(Some(&row));
            return;
        }
        i += 1;
    }
    list.select_row(None::<&gtk4::ListBoxRow>);
}

/// The list of inbox items, workers or tasks that has the keyboard focus.
fn focused_list(ui: &Ui) -> Option<gtk4::ListBox> {
    let focus = gtk4::prelude::GtkWindowExt::focus(&ui.window)?;
    [&ui.inbox_list, &ui.task_list, &ui.queue_list]
        .into_iter()
        .find(|list| focus.is_ancestor(*list))
        .cloned()
}

/// Gives the focus back to a list whose rows were replaced, while selections
/// are still ignored. Left to itself, GTK focuses a row later, and selects it:
/// that would open the row over the current tab, or in place of an item that
/// left the list.
fn focus_selected(list: &gtk4::ListBox) {
    let selected = list.selected_row();
    if let Some(row) = selected.clone().or_else(|| list.row_at_index(0)) {
        row.grab_focus();
        // The focus selects the row, also the first one when none was selected.
        list.select_row(selected.as_ref());
    }
}

fn show_manager_busy(ui: &Ui, busy: bool) {
    if ui.chat_sending.replace(false) {
        ui.chat_revision.set(ui.chat_revision.get() + 1);
    }
    if busy {
        ui.chat_activity_label
            .set_text(tr!("受付済み・返信待ち", "Received · Awaiting reply"));
    }
    ui.chat_activity.set_visible(busy);
}

fn rebuild_chat(ui: &Rc<Ui>, snap: &Value) {
    let adj = ui.chat_scroll.vadjustment();
    let messages = snap["reception_messages"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let restore = ui.state.borrow_mut().chat_restore.take();
    clear_list(&ui.chat_list);
    let provider = provider::Provider::identify(snap);
    let icon = provider.and_then(|p| p.icon().map(|texture| (p, texture)));
    for m in messages {
        let is_manager = m["role"] == "reception";
        let (who, color) = match m["role"].as_str() {
            Some("user") => (tr!("❯ あなた", "❯ you"), "@secondary"),
            Some("reception") => (
                provider::chief_label(snap["reception_label"].as_str()),
                "@accent",
            ),
            _ => (tr!("システム", "system"), "@orange"),
        };
        let message = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        message.set_margin_start(8);
        message.set_margin_end(8);
        message.set_margin_top(5);
        message.set_margin_bottom(5);
        let heading = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
        let author = gtk4::Label::new(None);
        author.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        theme::bind_markup(
            &author,
            &format!(
                r#"<span foreground="{color}" size="small">{}</span>"#,
                esc(who)
            ),
        );
        heading.append(&author);
        if is_manager && let Some((provider, texture)) = &icon {
            let image = provider.image(texture);
            heading.append(&image);
        }
        message.append(&heading);
        let body = gtk4::Label::new(m["body"].as_str());
        body.set_selectable(true);
        body.set_xalign(0.0);
        body.set_wrap(true);
        body.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
        message.append(&body);
        ui.chat_list.append(&message);
    }
    if let Some(position) = restore {
        position.apply(&adj);
        ui.chat_position.set(position);
    }
}

fn rebuild_lists(ui: &Rc<Ui>, snap: &Value) {
    ui.state.borrow_mut().rebuilding = true;
    let focused = focused_list(ui);
    // Rebuild the chat only when its messages changed, so that other state
    // updates don't move a reader who scrolled up to older messages.
    let chat = &snap["reception_messages"];
    let manager = (
        provider::Provider::identify(snap),
        snap["reception_label"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
    );
    let manager_changed = ui.state.borrow().last_manager.as_ref() != Some(&manager);
    if manager_changed {
        ui.daily.set_manager(manager.0);
    }
    if ui.state.borrow().last_chat != *chat || manager_changed {
        ui.state.borrow_mut().last_manager = Some(manager);
        ui.state.borrow_mut().last_chat = chat.clone();
        rebuild_chat(ui, snap);
    }
    fill_inbox(ui, snap);
    clear_list(&ui.schedules_list);
    let schedules = snap["schedules"].as_array().cloned().unwrap_or_default();
    ui.schedules_pane.set_visible(!schedules.is_empty());
    for sc in schedules {
        let when = if sc["kind"] == "daily" {
            tr_format!(
                "毎日 {}",
                "daily {}",
                sc["daily_hhmm"].as_str().unwrap_or("")
            )
        } else {
            let secs = sc["interval_secs"].as_i64().unwrap_or(0);
            if secs % 3600 == 0 {
                tr_format!("{}時間ごと", "every {}h", secs / 3600)
            } else {
                tr_format!("{}分ごと", "every {}m", secs / 60)
            }
        };
        add_row(
            &ui.schedules_list,
            sc["schedule_id"].as_str().unwrap_or(""),
            &format!(
                "{} <span foreground=\"@muted\" size=\"small\">{when}</span>",
                esc(sc["title"].as_str().unwrap_or(""))
            ),
            1,
            if sc["enabled"] == true {
                StatusMark {
                    name: tr!("有効", "enabled"),
                    style: "done",
                }
            } else {
                StatusMark {
                    name: tr!("無効", "disabled"),
                    style: "pending",
                }
            },
        );
    }
    clear_list(&ui.queue_list);
    // QUEUE is the request/task list. WORKERS below is the agent list;
    // one worker may own several requests over time.
    let mut queue_source = if ui.state.borrow().show_archive {
        snap["archived_tasks"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    } else {
        snap["tasks"].as_array().cloned().unwrap_or_default()
    };
    queue_source.sort_by(|a, b| {
        let rank = |task: &Value| match task["status"].as_str().unwrap_or("") {
            "needs_attention" => 0,
            "active" | "cancelling" => 1,
            "queued" => 2,
            "held" => 3,
            _ => 4,
        };
        if a["status"] == "queued" && b["status"] == "queued" {
            return b["priority"]
                .as_i64()
                .cmp(&a["priority"].as_i64())
                .then_with(|| a["enqueue_seq"].as_i64().cmp(&b["enqueue_seq"].as_i64()));
        }
        rank(a).cmp(&rank(b)).then_with(|| {
            b["enqueue_seq"]
                .as_i64()
                .unwrap_or(0)
                .cmp(&a["enqueue_seq"].as_i64().unwrap_or(0))
        })
    });
    let worker_names: HashMap<String, String> =
        snap["workers"].as_array().map_or_default(|workers| {
            workers
                .iter()
                .filter_map(|worker| {
                    Some((
                        worker["worker_id"].as_str()?.to_string(),
                        worker["title"].as_str()?.to_string(),
                    ))
                })
                .collect()
        });
    for t in &queue_source {
        let worker_name = t["worker_id"]
            .as_str()
            .and_then(|worker_id| worker_names.get(worker_id))
            .map_or("unassigned", String::as_str);
        let mut title = esc(t["title"].as_str().unwrap_or(""));
        // Bold alone says unseen: a dot here would sit next to the status mark.
        if attention::task_unseen(t) {
            title = format!("<b>{title}</b>");
        }
        let status = if t["status"] == "queued" {
            tr_format!(
                "順番待ち · 優先度 {}",
                "queued · priority {}",
                t["priority"]
            )
        } else {
            esc(t["status"].as_str().unwrap_or(""))
        };
        add_row(
            &ui.queue_list,
            t["task_id"].as_str().unwrap_or(""),
            &format!(
                "{title}\n<span foreground=\"@muted\" size=\"small\">{} · {}</span>",
                esc(worker_name),
                status
            ),
            2,
            StatusMark::task(
                t["status"].as_str().unwrap_or(""),
                t["attempt"]["agent_state"].as_str().unwrap_or(""),
            ),
        );
    }
    clear_list(&ui.task_list);
    {
        let icons: [std::cell::OnceCell<_>; provider::Provider::ALL.len()] = Default::default();
        for w in snap["workers"].as_array().cloned().unwrap_or_default() {
            if !ui.show_all_workers.is_active() && !attention::visible_worker(&w) {
                continue;
            }
            let queued_n = w["queued"].as_i64().unwrap_or(0);
            let sidecar_n = w["blocks"].as_array().map_or(0, |blocks| {
                blocks.iter().filter(|b| b["kind"] == "sidecar").count()
            });
            let host = w["host"].as_str().unwrap_or("local");
            let blocked_n = w["blocks"].as_array().map_or(0, |blocks| {
                blocks
                    .iter()
                    .filter(|b| b["program_state"] == "blocked")
                    .count()
            });
            let mut badges = String::new();
            if queued_n > 0 {
                badges.push_str(&tr_format!(" · 待ち{queued_n}件", " · {queued_n} queued"));
            }
            if host != "local" {
                let _ = write!(badges, " · @{}", esc(host));
            }
            if sidecar_n > 0 {
                let _ = write!(badges, " · ▦{sidecar_n}");
            }
            if blocked_n > 0 {
                badges.push_str(&tr_format!(
                    " · 停止中{blocked_n}件",
                    " · {blocked_n} blocked"
                ));
            }
            let unseen = attention::worker_unseen(&w);
            let mut title = esc(w["title"].as_str().unwrap_or(""));
            if w["standby"] == true {
                title.push_str(r#" <span foreground="@accent" size="small">standby</span>"#);
            }
            let icon = provider::Provider::worker(&w, snap).and_then(|provider| {
                icons[provider as usize]
                    .get_or_init(|| provider.icon())
                    .as_ref()
                    .map(|texture| provider.image(texture))
            });
            let row = add_worker_row(
                ui,
                &w,
                icon.as_ref(),
                &format!(
                    "{}
<span foreground=\"@muted\" size=\"small\">{}{badges}</span>",
                    if unseen {
                        format!("<b>{title}</b>")
                    } else {
                        title
                    },
                    esc(w["active_task_title"]
                        .as_str()
                        .or_else(|| w["latest_task_title"].as_str())
                        .unwrap_or(""))
                ),
            );
            if attention::worker_needs_you(&w) {
                row.add_css_class("needs-you");
            } else if w["standby"] != true && attention::worker_seen(&w) {
                row.add_css_class("seen-finished");
            }
        }
    }
    let (req, worker, task) = {
        let st = ui.state.borrow();
        (
            st.selected_request.clone(),
            st.selected_worker.clone(),
            st.selected_task.clone(),
        )
    };
    select_row(&ui.inbox_list, req.as_ref());
    select_row(&ui.task_list, worker.as_ref());
    select_row(&ui.queue_list, task.as_ref());
    if let Some(list) = focused {
        focus_selected(&list);
    }
    ui.state.borrow_mut().rebuilding = false;
}

/// The GUI's clock. Waiting times compare it with the daemon's clock, so a
/// remote host with a skewed clock shifts them; minutes hide small skews.
fn now_unix() -> i64 {
    glib::real_time() / 1_000_000
}

/// Fills the inbox rows. Every inbox item waits on the operator, so each
/// row is marked as needing them and shows who waits and for how long.
fn fill_inbox(ui: &Rc<Ui>, snap: &Value) {
    let now = now_unix();
    ui.state.borrow_mut().inbox_minute = now / 60;
    clear_list(&ui.inbox_list);
    let items = snap["inbox"].as_array().cloned().unwrap_or_default();
    ui.inbox_title.set_text(&if items.is_empty() {
        tr!("受信箱", "INBOX").to_owned()
    } else {
        tr_format!("受信箱 ({})", "INBOX ({})", items.len())
    });
    for item in &items {
        if item["kind"] == "todo" {
            let title = item["payload"]["summary"].as_str().unwrap_or("");
            add_row(
                &ui.inbox_list,
                item["request_id"].as_str().unwrap_or(""),
                &format!(
                    "<span foreground=\"@accent\" size=\"small\">TODO</span>  {}",
                    esc(title.lines().next().unwrap_or(""))
                ),
                1,
                StatusMark {
                    name: "TODO",
                    style: "pending",
                },
            );
            continue;
        }
        let kind = match item["kind"].as_str() {
            Some("decision") => tr!("判断", "decision"),
            Some("permission") => tr!("権限確認", "permission"),
            Some("question") => tr!("質問", "question"),
            _ => tr!("受付", "reception"),
        };
        let waited = item["created_at"]
            .as_i64()
            .map_or_else(String::new, |created| {
                tr_format!(
                    " · <span foreground=\"@orange\">待ち時間 {}</span>",
                    " · <span foreground=\"@orange\">waiting {}</span>",
                    esc(&attention::format_wait(now - created))
                )
            });
        let waited = if item["remind_at"].is_number() {
            tr!(" · 保留中", " · Deferred").to_string()
        } else {
            waited
        };
        let row = add_row(
            &ui.inbox_list,
            item["request_id"].as_str().unwrap_or(""),
            &format!(
                "{}\n<span foreground=\"@muted\" size=\"small\"><span foreground=\"@secondary\">{}</span>{waited} · {kind}</span>",
                // First line only: the row shows two lines, and the
                // second one carries the owner and the waiting time.
                esc(item["payload"]["summary"]
                    .as_str()
                    .and_then(|s| s.lines().next())
                    .unwrap_or("")),
                esc(&attention::inbox_owner(snap, item)),
            ),
            2,
            StatusMark {
                name: kind,
                style: "waiting",
            },
        );
        row.add_css_class("needs-you");
    }
}

/// Redraws only the inbox, keeping its selection, so waiting times stay
/// current while the snapshot does not change.
fn rebuild_inbox(ui: &Rc<Ui>, snap: &Value) {
    ui.state.borrow_mut().rebuilding = true;
    let focused = focused_list(ui).filter(|list| *list == ui.inbox_list);
    fill_inbox(ui, snap);
    let selected = ui.state.borrow().selected_request.clone();
    select_row(&ui.inbox_list, selected.as_ref());
    if let Some(list) = focused {
        focus_selected(&list);
    }
    ui.state.borrow_mut().rebuilding = false;
}

fn update_attention_titles(ui: &Ui, needs_you: usize) {
    if needs_you > 0 {
        let title = tr_format!(
            "Ryugu — 要対応{needs_you}件",
            "Ryugu — Needs you: {needs_you}"
        );
        ui.header_title.set_text(&title);
        ui.window.set_title(Some(&title));
    } else {
        ui.header_title.set_text("");
        ui.window.set_title(Some("Ryugu"));
    }
}

const FINISHED_NOTICE: &str = "finished";

/// Sends desktop notifications for what changed since the last snapshot.
/// Items that wait on the operator get one notification each; finished
/// tasks share one. Nothing is sent while the window is focused, and the
/// notifications only open the app: answering stays in the window.
fn notify_changes(ui: &Rc<Ui>, snap: &Value) {
    let (notices, gone) = ui.state.borrow_mut().watch.update(snap);
    let Some(app) = ui.window.application() else {
        return;
    };
    for request_id in gone {
        app.withdraw_notification(&format!("request-{request_id}"));
    }
    if ui.window.is_active() {
        return;
    }
    let mut finished = false;
    for notice in notices {
        match notice {
            Notice::Request {
                space_id,
                request_id,
                title,
                body,
            } => {
                let notification = gio::Notification::new(&title);
                notification.set_body(Some(&body));
                notification.set_priority(gio::NotificationPriority::High);
                notification.set_default_action_and_target_value(
                    "app.open-request",
                    Some(&(space_id.unwrap_or_default(), request_id.clone()).to_variant()),
                );
                app.send_notification(Some(&format!("request-{request_id}")), &notification);
            }
            Notice::Attention {
                space_id,
                task_id,
                title,
                body,
            } => {
                let notification = gio::Notification::new(&title);
                notification.set_body(Some(&body));
                notification.set_priority(gio::NotificationPriority::High);
                notification.set_default_action_and_target_value(
                    "app.open-task",
                    Some(&(space_id.unwrap_or_default(), task_id.clone()).to_variant()),
                );
                let id = format!("failed-{task_id}");
                app.send_notification(Some(&id), &notification);
                ui.state.borrow_mut().failure_notices.insert(id);
            }
            Notice::Done { label } => {
                let mut st = ui.state.borrow_mut();
                if !st.pending_finished.contains(&label) {
                    st.pending_finished.push(label);
                }
                finished = true;
            }
        }
    }
    if finished {
        let (title, body) = attention::finished_text(&ui.state.borrow().pending_finished);
        let notification = gio::Notification::new(&title);
        notification.set_body(Some(&body));
        // Replaces the earlier finished notification under the same id.
        app.send_notification(Some(FINISHED_NOTICE), &notification);
    }
}

/// The operator is back at the window: the finished and failed tasks are
/// on screen now, so their notifications are no longer needed. Inbox
/// notifications stay until the item is answered.
fn withdraw_background_notices(ui: &Ui) {
    let failures: Vec<String> = {
        let mut st = ui.state.borrow_mut();
        st.pending_finished.clear();
        st.failure_notices.drain().collect()
    };
    if let Some(app) = ui.window.application() {
        app.withdraw_notification(FINISHED_NOTICE);
        for id in failures {
            app.withdraw_notification(&id);
        }
    }
}

/// Withdraws every notification about the current daemon, before the view
/// switches to another one.
fn withdraw_all_notices(ui: &Ui) {
    withdraw_background_notices(ui);
    let requests = attention::open_request_ids(&ui.state.borrow().snapshot);
    if let Some(app) = ui.window.application() {
        for request_id in requests {
            app.withdraw_notification(&format!("request-{request_id}"));
        }
    }
}

/// Records that the operator has seen the results on screen while the
/// window is focused: the selected task's in the detail pane, or those
/// whose reports the conversation draws.
fn mark_selected_seen(ui: &Rc<Ui>) {
    if !ui.daily.tools_visible() {
        return;
    }
    if !ui.window.is_active() || !can_mutate(ui) {
        return;
    }
    // The detail pane is page 0; a terminal or diff tab hides it.
    let details = ui.notebook.current_page() == Some(0);
    let reports = if details {
        None
    } else {
        let Some(reports) = conversation::shown_reports(ui) else {
            return;
        };
        Some(reports)
    };
    let keys: Vec<(String, i64)> = {
        let st = ui.state.borrow();
        let keys = match &reports {
            None => attention::unseen_shown_task(
                &st.snapshot,
                st.selected_request.as_deref(),
                st.selected_task.as_deref(),
            )
            .into_iter()
            .collect(),
            Some(reports) => attention::unseen_reports(&st.snapshot, reports),
        };
        keys.into_iter()
            .filter(|key| !st.seen_inflight.contains(key))
            .collect()
    };
    for key in keys {
        mark_seen(ui, key);
    }
}

fn mark_seen(ui: &Rc<Ui>, key: (String, i64)) {
    ui.state.borrow_mut().seen_inflight.insert(key.clone());
    let (task_id, revision) = key.clone();
    let ui2 = Rc::clone(ui);
    call_async(
        ui,
        "mark_task_seen",
        json!({"task_id": task_id, "revision": revision}),
        MUTATION_TIMEOUT,
        move |result| match result {
            Ok(_) => {
                ui2.state.borrow_mut().seen_inflight.remove(&key);
                force_refresh(&ui2);
            }
            Err(error) => {
                mark_request_error(&ui2, &error);
                // A rejected call stays in flight so the next poll does not
                // repeat it. A lost one is sent again once a fresh snapshot
                // still shows the result unseen: unlike other mutations,
                // marking is idempotent (it never lowers seen_revision), so
                // resending it cannot do anything twice.
                if error.is_transport() {
                    ui2.state.borrow_mut().seen_inflight.remove(&key);
                }
            }
        },
    );
}

/// Shows `task_id` in the detail pane, as if its rows had been clicked.
fn select_task(ui: &Rc<Ui>, task_id: &str) {
    let worker_id = ui.state.borrow().snapshot["tasks"]
        .as_array()
        .and_then(|tasks| tasks.iter().find(|t| t["task_id"] == task_id))
        .and_then(|t| t["worker_id"].as_str().map(str::to_owned));
    {
        let mut st = ui.state.borrow_mut();
        st.selected_request = None;
        st.selected_task = Some(task_id.to_owned());
        st.selected_worker.clone_from(&worker_id);
        st.rebuilding = true;
    }
    ui.inbox_list.unselect_all();
    select_row(&ui.task_list, worker_id.as_ref());
    select_row(&ui.queue_list, Some(&task_id.to_owned()));
    ui.state.borrow_mut().rebuilding = false;
    update_detail(ui);
    mark_selected_seen(ui);
}

#[derive(Clone, Debug, PartialEq)]
struct DiffLine {
    file: Option<String>,
    old_no: Option<usize>,
    new_no: Option<usize>,
    text: String,
    selectable: bool,
}

fn parse_hunk_starts(line: &str) -> Option<(usize, usize)> {
    let mut old_start = None;
    let mut new_start = None;
    for token in line.split_whitespace() {
        if let Some(rest) = token.strip_prefix('-') {
            old_start = rest.split(',').next().and_then(|n| n.parse().ok());
        } else if let Some(rest) = token.strip_prefix('+') {
            new_start = rest.split(',').next().and_then(|n| n.parse().ok());
        }
    }
    match (old_start, new_start) {
        (Some(old), Some(new)) => Some((old, new)),
        _ => None,
    }
}

fn diff_path(raw: &str) -> Option<String> {
    let path = raw.trim().trim_matches('"');
    if path == "/dev/null" {
        return None;
    }
    Some(
        path.strip_prefix("a/")
            .or_else(|| path.strip_prefix("b/"))
            .unwrap_or(path)
            .to_string(),
    )
}

fn parse_diff_lines(status: &str, diff: &str) -> Vec<DiffLine> {
    let mut lines = Vec::new();
    for line in status.lines() {
        lines.push(DiffLine {
            file: None,
            old_no: None,
            new_no: None,
            text: line.to_string(),
            selectable: false,
        });
    }
    let mut file: Option<String> = None;
    let mut old_no = 0usize;
    let mut new_no = 0usize;
    let mut in_hunk = false;
    for line in diff.lines().take(2000) {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            in_hunk = false;
            file = rest
                .split(" b/")
                .nth(1)
                .and_then(|path| diff_path(&format!("b/{path}")));
        } else if let Some(rest) = line.strip_prefix("--- ") {
            in_hunk = false;
            if file.is_none() {
                file = diff_path(rest);
            }
        } else if let Some(rest) = line.strip_prefix("+++ ") {
            in_hunk = false;
            if let Some(path) = diff_path(rest) {
                file = Some(path);
            }
        } else if line.starts_with("@@")
            && let Some((old_start, new_start)) = parse_hunk_starts(line)
        {
            old_no = old_start;
            new_no = new_start;
            in_hunk = true;
        }
        let (line_old, line_new, selectable) = if in_hunk && line.starts_with('+') {
            let n = new_no;
            new_no += 1;
            (None, Some(n), true)
        } else if in_hunk && line.starts_with('-') {
            let n = old_no;
            old_no += 1;
            (Some(n), None, true)
        } else if in_hunk && (line.starts_with(' ') || line.is_empty()) {
            let pair = (Some(old_no), Some(new_no), true);
            old_no += 1;
            new_no += 1;
            pair
        } else {
            (None, None, false)
        };
        lines.push(DiffLine {
            file: file.clone(),
            old_no: line_old,
            new_no: line_new,
            text: line.to_string(),
            selectable,
        });
    }
    lines
}

fn diff_line_class(line: &DiffLine) -> &'static str {
    let text = &line.text;
    if line.selectable && text.starts_with('+') {
        "added"
    } else if line.selectable && text.starts_with('-') {
        "removed"
    } else if text.starts_with("@@") {
        "hunk"
    } else if text.starts_with("diff ") {
        "filename"
    } else if line.selectable {
        "context"
    } else {
        "meta"
    }
}

fn diff_anchor_text(lines: &[DiffLine], selected: &[usize]) -> Option<String> {
    let first = lines.get(*selected.first()?)?;
    let last = lines.get(*selected.last()?)?;
    let file = first
        .file
        .as_deref()
        .unwrap_or(tr!("（不明なファイル）", "(unknown file)"));
    let all_new = selected
        .iter()
        .all(|i| lines.get(*i).is_some_and(|l| l.new_no.is_some()));
    let all_old_only = selected.iter().all(|i| {
        lines
            .get(*i)
            .is_some_and(|l| l.old_no.is_some() && l.new_no.is_none())
    });
    let start = if all_new {
        first.new_no
    } else {
        first.new_no.or(first.old_no)
    }?;
    let end = if all_new {
        last.new_no
    } else {
        last.new_no.or(last.old_no)
    }?;
    let range = if start == end {
        format!("{file}:{start}")
    } else {
        format!("{file}:{start}-{end}")
    };
    Some(if all_old_only {
        tr_format!("{range}（削除）", "{range} (deleted)")
    } else {
        range
    })
}

fn diff_comment_body(lines: &[DiffLine], selected: &[usize], comment: &str) -> String {
    match diff_anchor_text(lines, selected) {
        Some(anchor) => {
            let snippet = selected
                .iter()
                .filter_map(|i| lines.get(*i))
                .map(|l| l.text.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            format!("Review comment on `{anchor}`:\n\n```diff\n{snippet}\n```\n\n{comment}")
        }
        None => comment.to_string(),
    }
}

fn add_diff_tab(ui: &Rc<Ui>, worker_id: &str, name: &str) {
    ui.daily.show_tools();
    let list = gtk4::ListBox::new();
    list.set_selection_mode(gtk4::SelectionMode::Multiple);
    list.add_css_class("diff-list");
    let scroll = gtk4::ScrolledWindow::new();
    scroll.set_vexpand(true);
    scroll.set_child(Some(&list));

    let anchor_label = gtk4::Label::new(None);
    anchor_label.set_xalign(0.0);
    anchor_label.set_width_request(128);
    anchor_label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    anchor_label.add_css_class("diff-anchor");
    let entry = gtk4::Entry::new();
    entry.set_hexpand(true);
    entry.set_height_request(28);
    let send_btn = gtk4::Button::new();
    language::bind(&send_btn, |b| b.set_label(tr!("コメント", "Comment")));
    send_btn.set_height_request(28);
    send_btn.set_width_request(80);
    let refresh_btn = gtk4::Button::with_label("↻");
    refresh_btn.set_height_request(28);
    refresh_btn.set_width_request(28);
    language::bind(&refresh_btn, |b| {
        b.set_tooltip_text(Some(tr!("差分を再読み込み", "Reload diff")));
    });
    let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    row.append(&refresh_btn);
    row.append(&anchor_label);
    row.append(&entry);
    row.append(&send_btn);
    let page = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    let review_bar = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    page.append(&review_bar);
    page.append(&scroll);
    page.append(&row);

    let short: String = name.chars().take(18).collect();
    let tab_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
    tab_box.append(&gtk4::Label::new(Some(&format!("± {short}"))));
    let close_btn = gtk4::Button::with_label("×");
    close_btn.add_css_class("tab-close");
    tab_box.append(&close_btn);
    let idx = ui.notebook.append_page(&page, Some(&tab_box));
    ui.notebook.set_current_page(Some(idx));

    let lines: Rc<RefCell<Vec<DiffLine>>> = Rc::new(RefCell::new(Vec::new()));
    let selected: Rc<RefCell<Vec<usize>>> = Rc::new(RefCell::new(Vec::new()));
    let anchor_idx: Rc<RefCell<Option<usize>>> = Rc::new(RefCell::new(None));
    let anchor = anchor_idx.clone();
    language::bind(&anchor_label, move |l| {
        if anchor.borrow().is_none() {
            l.set_text(tr!(
                "クリックで行を選択 · Shift+クリックで範囲選択",
                "Click a line · Shift-click for range"
            ));
        }
    });
    let anchor = anchor_idx.clone();
    language::bind(&entry, move |e| {
        e.set_placeholder_text(Some(if anchor.borrow().is_none() {
            tr!("ワーカーにコメント…", "Comment to worker…")
        } else {
            tr!("選択した行にコメント…", "Comment on selected line…")
        }));
    });
    let diff_meta: DiffMeta = Rc::new(RefCell::new(None));
    let diff_loading = Rc::new(RefCell::new(false));
    let comment_operation: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));

    let load: Rc<dyn Fn()> = {
        let list = list.clone();
        let lines = Rc::clone(&lines);
        let selected = Rc::clone(&selected);
        let anchor_idx = Rc::clone(&anchor_idx);
        let anchor_label = anchor_label.clone();
        let entry = entry.clone();
        let worker_id = worker_id.to_string();
        let ui = Rc::clone(ui);
        let diff_meta = Rc::clone(&diff_meta);
        let diff_loading = Rc::clone(&diff_loading);
        Rc::new(move || {
            if *diff_loading.borrow() {
                return;
            }
            let review_bar = review_bar.clone();
            while let Some(child) = review_bar.first_child() {
                review_bar.remove(&child);
            }
            let target_worker = worker_id.clone();
            *diff_loading.borrow_mut() = true;
            let list = list.clone();
            let lines = Rc::clone(&lines);
            let selected = Rc::clone(&selected);
            let anchor_idx = Rc::clone(&anchor_idx);
            let anchor_label = anchor_label.clone();
            let entry = entry.clone();
            let diff_meta = Rc::clone(&diff_meta);
            let diff_loading = Rc::clone(&diff_loading);
            let ui2 = Rc::clone(&ui);
            call_async(
                &ui,
                "worker_diff",
                json!({"worker_id": worker_id}),
                READ_TIMEOUT,
                move |result| {
                    *diff_loading.borrow_mut() = false;
                    let v = match result {
                        Ok(v) => v,
                        Err(error) => {
                            mark_request_error(&ui2, &error);
                            set_status(&ui2, &error.to_string());
                            return;
                        }
                    };
                    daily::diff_review_bar(&ui2, &review_bar, &target_worker, &v);
                    *diff_meta.borrow_mut() = Some((
                        v["attempt_id"].as_str().map(str::to_owned),
                        v["fingerprint"].as_str().map(str::to_owned),
                    ));
                    let parsed = parse_diff_lines(
                        v["status"].as_str().unwrap_or(""),
                        v["diff"].as_str().unwrap_or(""),
                    );
                    lines.borrow_mut().clone_from(&parsed);
                    selected.borrow_mut().clear();
                    *anchor_idx.borrow_mut() = None;
                    anchor_label.set_text(tr!(
                        "クリックで行を選択 · Shift+クリックで範囲選択",
                        "Click a line · Shift-click for range"
                    ));
                    entry.set_placeholder_text(Some(tr!(
                        "ワーカーにコメント…",
                        "Comment to worker…"
                    )));
                    clear_list(&list);
                    if parsed.is_empty() {
                        let label =
                            gtk4::Label::new(Some(tr!("変更はありません。", "No changes.")));
                        label.set_xalign(0.0);
                        label.add_css_class("detail");
                        let row = gtk4::ListBoxRow::new();
                        row.set_selectable(false);
                        row.set_activatable(false);
                        row.set_child(Some(&label));
                        list.append(&row);
                        return;
                    }
                    let has_selectable = parsed.iter().any(|l| l.selectable);
                    // Size the gutter to the largest line number actually shown,
                    // so short files give the width back to the code.
                    let max_no = parsed
                        .iter()
                        .filter_map(|l| l.old_no.max(l.new_no))
                        .max()
                        .unwrap_or(0);
                    let digits = max_no.to_string().len().max(1);
                    let gutter_width =
                        i32::try_from(((digits * 2 + 1) * 7 + 8).clamp(32, 64)).unwrap_or(64);
                    for (i, line) in parsed.iter().enumerate() {
                        let gutter = gtk4::Label::new(Some(&format!(
                            "{:>digits$} {:>digits$}",
                            line.old_no.map_or_default(|n| n.to_string()),
                            line.new_no.map_or_default(|n| n.to_string()),
                            digits = digits
                        )));
                        gutter.set_xalign(1.0);
                        gutter.set_width_request(gutter_width);
                        gutter.add_css_class("diff-gutter");
                        let is_file_header = line.text.starts_with("diff --git ");
                        let display_text = if is_file_header {
                            line.file.clone().unwrap_or_else(|| line.text.clone())
                        } else {
                            line.text.clone()
                        };
                        let code = gtk4::Label::new(None);
                        code.set_text(&display_text);
                        code.add_css_class(diff_line_class(line));
                        code.set_selectable(true);
                        code.set_xalign(0.0);
                        code.set_wrap(false);
                        code.set_hexpand(true);
                        code.add_css_class("diff-code");
                        let row_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
                        row_box.append(&gutter);
                        row_box.append(&code);
                        let row = gtk4::ListBoxRow::new();
                        row.set_child(Some(&row_box));
                        if is_file_header {
                            row.add_css_class("diff-file");
                        } else if line.selectable && line.text.starts_with('+') {
                            row.add_css_class("diff-add");
                        } else if line.selectable && line.text.starts_with('-') {
                            row.add_css_class("diff-del");
                        }
                        // Raw git metadata adds noise without aiding review;
                        // keep the rows (indices map to parsed lines) hidden.
                        let is_metadata = [
                            "index ",
                            "--- ",
                            "+++ ",
                            "new file mode",
                            "deleted file mode",
                            "old mode",
                            "new mode",
                            "similarity index",
                            "rename from",
                            "rename to",
                        ]
                        .iter()
                        .any(|prefix| line.text.starts_with(prefix));
                        let is_status = has_selectable
                            && line.file.is_none()
                            && !line.selectable
                            && line.text.chars().nth(2) == Some(' ');
                        row.set_visible(!is_metadata && !is_status);
                        row.set_selectable(line.selectable);
                        row.set_activatable(line.selectable);
                        if line.selectable {
                            row.set_tooltip_text(Some(tr!(
                                "この行にコメント",
                                "Click to comment on this line"
                            )));
                            let gesture = gtk4::GestureClick::new();
                            gesture.set_propagation_phase(gtk4::PropagationPhase::Capture);
                            let list2 = list.clone();
                            let lines2 = Rc::clone(&lines);
                            let selected2 = Rc::clone(&selected);
                            let anchor_idx2 = Rc::clone(&anchor_idx);
                            let anchor_label2 = anchor_label.clone();
                            let entry2 = entry.clone();
                            gesture.connect_pressed(move |gesture, _, _, _| {
                                let shift = gesture
                                    .current_event_state()
                                    .contains(gtk4::gdk::ModifierType::SHIFT_MASK);
                                let indices: Vec<usize> = {
                                    let all = lines2.borrow();
                                    let anchor = *anchor_idx2.borrow();
                                    if shift {
                                        if let Some(anchor) = anchor {
                                            let (lo, hi) = if anchor <= i {
                                                (anchor, i)
                                            } else {
                                                (i, anchor)
                                            };
                                            let file = all.get(i).and_then(|l| l.file.clone());
                                            (lo..=hi)
                                                .filter(|j| {
                                                    all.get(*j).is_some_and(|l| {
                                                        l.selectable && l.file == file
                                                    })
                                                })
                                                .collect()
                                        } else {
                                            vec![i]
                                        }
                                    } else {
                                        vec![i]
                                    }
                                };
                                if !shift {
                                    *anchor_idx2.borrow_mut() = Some(i);
                                }
                                selected2.borrow_mut().clone_from(&indices);
                                list2.unselect_all();
                                for j in &indices {
                                    if let Some(r) = i32::try_from(*j)
                                        .ok()
                                        .and_then(|idx| list2.row_at_index(idx))
                                    {
                                        list2.select_row(Some(&r));
                                    }
                                }
                                if let Some(anchor) = diff_anchor_text(&lines2.borrow(), &indices) {
                                    anchor_label2.set_text(&anchor);
                                    anchor_label2.set_tooltip_text(Some(&anchor));
                                    entry2.set_placeholder_text(Some(tr!(
                                        "選択した行にコメント…",
                                        "Comment on selected line…"
                                    )));
                                }
                                let entry3 = entry2.clone();
                                glib::idle_add_local_once(move || {
                                    entry3.grab_focus();
                                });
                            });
                            row.add_controller(gesture);
                        }
                        list.append(&row);
                    }
                },
            );
        })
    };
    load();
    {
        let load2 = Rc::clone(&load);
        refresh_btn.connect_clicked(move |_| load2());
    }
    {
        let ui2 = Rc::clone(ui);
        let page2 = page.clone();
        close_btn.connect_clicked(move |_| {
            if let Some(pos) = ui2.notebook.page_num(&page2) {
                ui2.notebook.remove_page(Some(pos));
            }
        });
    }
    let send: Rc<dyn Fn()> = {
        let ui2 = Rc::clone(ui);
        let entry2 = entry.clone();
        let lines2 = Rc::clone(&lines);
        let selected2 = Rc::clone(&selected);
        let worker_id = worker_id.to_string();
        let diff_meta = Rc::clone(&diff_meta);
        let comment_operation = Rc::clone(&comment_operation);
        let load = Rc::clone(&load);
        Rc::new(move || {
            let text = entry2.text().trim().to_string();
            if text.is_empty() {
                return;
            }
            let body = diff_comment_body(&lines2.borrow(), &selected2.borrow(), &text);
            let operation_id = comment_operation
                .borrow_mut()
                .get_or_insert_with(new_operation_id)
                .clone();
            let (attempt_id, fingerprint) = diff_meta.borrow().clone().unwrap_or((None, None));
            let ui3 = Rc::clone(&ui2);
            let entry3 = entry2.clone();
            let comment_operation = Rc::clone(&comment_operation);
            let load = Rc::clone(&load);
            call_async(
                &ui2,
                "comment_worker",
                json!({
                    "worker_id": worker_id,
                    "body": body,
                    "operation_id": operation_id,
                    "expected_attempt_id": attempt_id,
                    "expected_fingerprint": fingerprint,
                }),
                MUTATION_TIMEOUT,
                move |result| match result {
                    Ok(_) => {
                        *comment_operation.borrow_mut() = None;
                        entry3.set_text("");
                        set_status(
                            &ui3,
                            tr!(
                                "コメントをワーカーのキューに追加しました",
                                "Comment queued for worker"
                            ),
                        );
                        force_refresh(&ui3);
                    }
                    Err(error) => {
                        mark_request_error(&ui3, &error);
                        if error.code() == Some("stale_diff") {
                            *comment_operation.borrow_mut() = None;
                            set_status(
                                &ui3,
                                tr!(
                                    "差分が変わったため再読み込みします",
                                    "Diff changed; reloading before commenting"
                                ),
                            );
                            load();
                        } else if error.is_transport() {
                            set_status(
                                &ui3,
                                tr!(
                                    "コメントの送信結果が不明です。再試行時は同じ操作として送信します",
                                    "Comment result unknown; retry will reuse the same operation"
                                ),
                            );
                        } else {
                            if error.code() == Some("operation_conflict") {
                                *comment_operation.borrow_mut() = None;
                            }
                            set_status(&ui3, &error.to_string());
                        }
                    }
                },
            );
        })
    };
    {
        let send2 = Rc::clone(&send);
        send_btn.connect_clicked(move |_| send2());
    }
    entry.connect_activate(move |_| send());
}

// Process workers have no PTY. A previous process attempt stays a log
// even after switching the daemon to Rex. Older snapshots omit the flag.
fn has_worker_terminal(snap: &Value, task: &Value) -> bool {
    snap["diagnostics"]["backend"] == "rex" && task["attempt"]["rex_terminal"] != false
}

/// Whether the task's worker takes input in its terminal now. One that runs
/// its prompt and exits only prints there. An older daemon does not say which
/// it is.
fn takes_input(snap: &Value, task: &Value) -> bool {
    has_worker_terminal(snap, task)
        && task["status"] == "active"
        && task["attempt"]["state"] == "running"
        && task["attempt"]["interactive"] != false
}

#[test]
fn worker_output_uses_attempt_backend_and_current_capabilities() {
    let rex = json!({"diagnostics":{"backend":"rex"}});
    let process = json!({"diagnostics":{"backend":"process"}});
    let old = json!({"attempt":{}});
    assert!(has_worker_terminal(&rex, &old));
    assert!(!has_worker_terminal(&process, &old));
    assert!(!has_worker_terminal(
        &rex,
        &json!({"attempt":{"rex_terminal":false}})
    ));
    assert!(has_worker_terminal(
        &rex,
        &json!({"attempt":{"rex_terminal":true}})
    ));
    let run = |interactive: Value| json!({"status":"active","attempt":{"state":"running","interactive":interactive}});
    assert!(takes_input(&rex, &run(json!(true))));
    assert!(takes_input(&rex, &run(Value::Null)));
    assert!(!takes_input(&rex, &run(json!(false))));
    assert!(!takes_input(&process, &run(json!(true))));
    let mut done = run(json!(true));
    done["status"] = json!("done");
    assert!(!takes_input(&rex, &done));
    assert!(!takes_input(
        &rex,
        &json!({"status":"queued","attempt":null})
    ));
}

fn add_terminal_tab(ui: &Rc<Ui>, task_id: &str, title: &str) {
    let log_id = {
        let state = ui.state.borrow();
        let snap = &state.snapshot;
        let task = snap["tasks"]
            .as_array()
            .and_then(|ts| ts.iter().find(|t| t["task_id"] == task_id))
            .unwrap_or(&Value::Null);
        if task["attempt"]["attempt_id"].is_string() && has_worker_terminal(snap, task) {
            None
        } else if let Some(id) = task["attempt"]["attempt_id"].as_str() {
            Some(id.to_owned())
        } else {
            drop(state);
            set_status(
                ui,
                tr!(
                    "標準出力は作業開始後に開けます。",
                    "The output will be available when work starts."
                ),
            );
            return;
        }
    };
    if let Some(id) = log_id {
        add_capture_tab(ui, "log", &id, title);
    } else {
        add_capture_tab(ui, "task", task_id, title);
    }
}

fn add_block_tab(ui: &Rc<Ui>, block_id: &str, title: &str) {
    add_capture_tab(ui, "block", block_id, title);
}

fn add_capture_tab(ui: &Rc<Ui>, kind: &'static str, id: &str, title: &str) {
    let attempt_id = (kind == "task")
        .then(|| {
            ui.state.borrow().snapshot["tasks"]
                .as_array()
                .and_then(|tasks| tasks.iter().find(|task| task["task_id"] == id))
                .and_then(|task| task["attempt"]["attempt_id"].as_str().map(str::to_owned))
        })
        .flatten();
    ui.daily.show_tools();
    if let Some(tab) = ui
        .terminal_tabs
        .borrow()
        .iter()
        .find(|tab| tab.kind == kind && tab.id == id && tab.attempt_id == attempt_id)
    {
        if let Some(pos) = ui.notebook.page_num(&tab.page) {
            ui.notebook.set_current_page(Some(pos));
        }
        return;
    }
    let label = gtk4::Label::new(Some(tr!("端末を取得中…", "Loading terminal…")));
    label.set_xalign(0.0);
    label.set_yalign(0.0);
    label.set_selectable(true);
    label.set_wrap(kind == "log");
    label.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
    label.add_css_class("detail");
    let scroll = gtk4::ScrolledWindow::new();
    scroll.set_vexpand(true);
    scroll.set_child(Some(&label));
    let entry = gtk4::Entry::new();
    language::bind(&entry, move |entry| {
        entry.set_placeholder_text(Some(if kind == "block" {
            tr!("サイドカーに送信…", "Send to sidecar…")
        } else {
            tr!("ワーカーにメッセージを送る…", "Message worker…")
        }));
    });
    entry.set_hexpand(true);
    entry.set_height_request(28);
    let send_btn = gtk4::Button::with_label("➤");
    send_btn.set_height_request(28);
    send_btn.set_width_request(28);
    let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    row.append(&entry);
    row.append(&send_btn);
    let page = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    let output_only = kind == "log"
        || (kind == "task"
            && ui.state.borrow().snapshot["tasks"]
                .as_array()
                .and_then(|tasks| tasks.iter().find(|task| task["task_id"] == id))
                .is_some_and(|task| task["attempt"]["interactive"] == false));
    if output_only {
        let note = language::tab(
            "標準出力（読み取り専用）　このワーカーは端末で操作できません。",
            "Read-only output · This worker takes no input.",
        );
        note.set_xalign(0.);
        note.set_wrap(true);
        note.add_css_class("dim-label");
        page.append(&note);
        label.set_text(tr!("標準出力を取得中…", "Loading output…"));
    }
    {
        let follow = Rc::new(std::cell::Cell::new(true));
        let position = follow.clone();
        scroll.vadjustment().connect_value_changed(move |adj| {
            position.set(matches!(spaces::ChatAt::read(adj), spaces::ChatAt::Bottom));
        });
        scroll.vadjustment().connect_upper_notify(move |adj| {
            if follow.get() {
                adj.set_value(adj.upper() - adj.page_size());
            }
        });
    }
    page.append(&scroll);
    let controls = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    if kind != "log" {
        if let Some(attempt) = attempt_id.as_deref() {
            controls.append(&terminal::controls(
                ui, id, attempt, &scroll, &label, &entry,
            ));
        }
        controls.append(&row);
        page.append(&controls);
    }
    let follow_up = gtk4::Button::new();
    language::bind(&follow_up, |button| {
        button.set_label(tr!("同じワーカーに続きを頼む", "Continue with this worker"));
    });
    daily::compact_action(&follow_up);
    if kind == "task" {
        controls.set_visible(false);
        follow_up.set_visible(false);
        page.append(&follow_up);
        let weak = Rc::downgrade(ui);
        let task = id.to_owned();
        follow_up.connect_clicked(move |_| {
            if let Some(ui) = weak.upgrade() {
                daily::ask_worker(&ui, &task);
            }
        });
    }
    let short: String = title.chars().take(18).collect();
    let tab_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
    let tab_label = gtk4::Label::new(None);
    language::bind(&tab_label, move |l| {
        let prefix = match kind {
            _ if output_only => tr!("標準出力", "Output"),
            "block" => "▦",
            _ => "⌨",
        };
        l.set_text(&format!("{prefix} {short}"));
    });
    tab_box.append(&tab_label);
    let close_btn = gtk4::Button::with_label("×");
    close_btn.add_css_class("tab-close");
    language::bind(&close_btn, |b| {
        b.set_tooltip_text(Some(tr!("タブを閉じる", "Close tab")));
    });
    tab_box.append(&close_btn);
    let idx = ui.notebook.append_page(&page, Some(&tab_box));
    ui.notebook.set_current_page(Some(idx));
    ui.terminal_tabs.borrow_mut().push(TerminalTab {
        input: controls,
        follow_up,
        kind,
        id: id.to_string(),
        attempt_id: attempt_id.clone(),
        label,
        page: page.clone(),
    });
    {
        let ui2 = Rc::clone(ui);
        let page2 = page.clone();
        close_btn.connect_clicked(move |_| {
            if let Some(pos) = ui2.notebook.page_num(&page2) {
                ui2.notebook.remove_page(Some(pos));
            }
            ui2.terminal_tabs
                .borrow_mut()
                .retain(|tab| tab.page != page2);
        });
    }
    if kind != "log" {
        let ui2 = Rc::clone(ui);
        let entry2 = entry.clone();
        let id2 = id.to_string();
        let send = move || {
            let text = entry2.text().to_string();
            if text.trim().is_empty() {
                return;
            }
            let (method, params) = if kind == "block" {
                ("send_block_input", json!({"block_id": id2, "text": text}))
            } else {
                (
                    "send_worker_input",
                    json!({
                        "task_id": id2,
                        "attempt_id": attempt_id,
                        "text": text,
                    }),
                )
            };
            let ui3 = Rc::clone(&ui2);
            let entry3 = entry2.clone();
            call_async(
                &ui2,
                method,
                params,
                MUTATION_TIMEOUT,
                move |result| match result {
                    Ok(_) => entry3.set_text(""),
                    Err(error) => {
                        mark_request_error(&ui3, &error);
                        if error.is_transport() {
                            set_status(
                                &ui3,
                                tr!(
                                    "端末への送信結果が不明です。再送していません",
                                    "Terminal input result unknown; not resent"
                                ),
                            );
                        } else {
                            set_status(&ui3, &error.to_string());
                        }
                    }
                },
            );
        };
        let send2 = send.clone();
        send_btn.connect_clicked(move |_| send2());
        entry.connect_activate(move |_| send());
    }
    update_terminal_tabs(ui);
}

fn worker_by_id(ui: &Ui, worker_id: Option<&str>) -> Option<Value> {
    let st = ui.state.borrow();
    let worker_id = match worker_id {
        Some(id) => id.to_string(),
        None => st.selected_worker.clone()?,
    };
    st.snapshot["workers"]
        .as_array()?
        .iter()
        .find(|w| w["worker_id"] == worker_id.as_str())
        .cloned()
}

fn start_sidecar_from_ui(ui: &Rc<Ui>, worker_id: &str, name: &str, command: &str) {
    let ui2 = Rc::clone(ui);
    let name = name.to_owned();
    call_async(
        ui,
        "start_sidecar",
        json!({"worker_id": worker_id, "name": name, "command": command}),
        MUTATION_TIMEOUT,
        move |result| match result {
            Ok(block) => {
                let block_id = block["block_id"].as_str().unwrap_or_default().to_owned();
                let block_name = block["name"].as_str().unwrap_or(&name).to_owned();
                force_refresh(&ui2);
                if !block_id.is_empty() {
                    add_block_tab(&ui2, &block_id, &block_name);
                }
            }
            Err(error) => {
                mark_request_error(&ui2, &error);
                if error.is_transport() {
                    set_status(
                        &ui2,
                        tr!(
                            "サイドカーの起動結果が不明です。更新します",
                            "Sidecar start result unknown; refreshing"
                        ),
                    );
                    force_refresh(&ui2);
                } else {
                    set_status(&ui2, &error.to_string());
                }
            }
        },
    );
}

fn show_popover_after_worker_menu<F>(ui: &Rc<Ui>, menu: &gtk4::Popover, show: F)
where
    F: FnOnce() + 'static,
{
    // GtkPopover grabs input while shown. Opening the next popover
    // before closing the worker menu can leave the grab with the
    // dismissed menu and make the whole window look frozen. Close
    // the menu first, then open the next popover on the next idle
    // turn. Reserve the row against list rebuilds in between; the
    // next popover's own tracking replaces this reservation.
    ui.state.borrow_mut().open_worker_popovers += 1;
    menu.popdown();
    let state = Rc::clone(&ui.state);
    glib::idle_add_local_once(move || {
        show();
        let mut st = state.borrow_mut();
        st.open_worker_popovers = st.open_worker_popovers.saturating_sub(1);
    });
}

fn show_worker_menu(
    ui: &Rc<Ui>,
    anchor: &gtk4::Button,
    worker_id: &str,
    title: &str,
    latest_task_id: Option<&str>,
    start_rename: Rc<dyn Fn()>,
) {
    let popover = gtk4::Popover::new();
    popover.set_parent(anchor);
    track_worker_popover(ui, &popover);
    let content = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
    content.set_margin_start(4);
    content.set_margin_end(4);
    content.set_margin_top(4);
    content.set_margin_bottom(4);
    content.set_width_request(220);

    let (rex_enabled, operable) = {
        let state = ui.state.borrow();
        let snap = &state.snapshot;
        let task = snap["tasks"].as_array().and_then(|tasks| {
            tasks
                .iter()
                .find(|t| t["task_id"].as_str() == latest_task_id)
        });
        (
            snap["diagnostics"]["backend"] == "rex",
            takes_input(snap, task.unwrap_or(&Value::Null)),
        )
    };
    let add_item = |label: &str, sensitive: bool| {
        let btn = gtk4::Button::with_label(label);
        btn.add_css_class("menu-item");
        btn.set_height_request(28);
        btn.set_sensitive(sensitive);
        if let Some(child) = btn.child()
            && let Ok(label) = child.downcast::<gtk4::Label>()
        {
            label.set_xalign(0.0);
        }
        content.append(&btn);
        btn
    };

    let handoff = add_item(tr!("📱 引き継ぎ…", "📱 Handoff…"), rex_enabled);
    {
        let ui2 = Rc::clone(ui);
        let anchor2 = anchor.clone();
        let popover2 = popover.clone();
        let worker_id = worker_id.to_string();
        handoff.connect_clicked(move |_| {
            let ui3 = Rc::clone(&ui2);
            let anchor3 = anchor2.clone();
            let worker_id = worker_id.clone();
            show_popover_after_worker_menu(&ui2, &popover2, move || {
                show_handoff_popover(&ui3, &anchor3, Some(&worker_id));
            });
        });
    }
    let sidecars = add_item(tr!("▦ サイドカー…", "▦ Sidecars…"), rex_enabled);
    {
        let ui2 = Rc::clone(ui);
        let anchor2 = anchor.clone();
        let popover2 = popover.clone();
        let worker_id = worker_id.to_string();
        sidecars.connect_clicked(move |_| {
            let ui3 = Rc::clone(&ui2);
            let anchor3 = anchor2.clone();
            let worker_id = worker_id.clone();
            show_popover_after_worker_menu(&ui2, &popover2, move || {
                show_sidecar_popover(&ui3, &anchor3, Some(&worker_id));
            });
        });
    }
    // Also reopens the work log after its tab was closed: clicking the row
    // that is still selected does not.
    let chat = add_item(tr!("≡ 作業ログ", "≡ Work log"), true);
    {
        let ui2 = Rc::clone(ui);
        let popover2 = popover.clone();
        let worker_id = worker_id.to_string();
        chat.connect_clicked(move |_| {
            popover2.popdown();
            conversation::open(&ui2, &worker_id);
        });
    }
    let diff = add_item(tr!("± 差分", "± Diff"), true);
    {
        let ui2 = Rc::clone(ui);
        let popover2 = popover.clone();
        let worker_id = worker_id.to_string();
        let title = title.to_string();
        diff.connect_clicked(move |_| {
            popover2.popdown();
            add_diff_tab(&ui2, &worker_id, &title);
        });
    }
    let terminal = add_item(
        if operable {
            tr!("⌨ 端末で操作", "⌨ Use terminal")
        } else {
            tr!("▤ 標準出力", "▤ Standard output")
        },
        latest_task_id.is_some(),
    );
    {
        let ui2 = Rc::clone(ui);
        let popover2 = popover.clone();
        let task_id = latest_task_id.unwrap_or_default().to_string();
        let title = title.to_string();
        terminal.connect_clicked(move |_| {
            popover2.popdown();
            add_terminal_tab(&ui2, &task_id, &title);
        });
    }
    content.append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));
    let rename = add_item(tr!("✎ 名前を変更", "✎ Rename"), true);
    {
        let popover2 = popover.clone();
        rename.connect_clicked(move |_| {
            start_rename();
            popover2.popdown();
        });
    }
    let other_spaces = ui.state.borrow().snapshot["spaces"]
        .as_array()
        .is_some_and(|spaces| spaces.len() > 1);
    let move_to = add_item(tr!("⇄ スペースへ移動…", "⇄ Move to space…"), other_spaces);
    if !other_spaces {
        move_to.set_tooltip_text(Some(tr!(
            "別のスペースを追加してください",
            "Add another space first"
        )));
    }
    {
        let ui2 = Rc::clone(ui);
        let anchor2 = anchor.clone();
        let popover2 = popover.clone();
        let worker_id = worker_id.to_string();
        let title = title.to_string();
        move_to.connect_clicked(move |_| {
            let ui3 = Rc::clone(&ui2);
            let anchor3 = anchor2.clone();
            let worker_id = worker_id.clone();
            let title = title.clone();
            show_popover_after_worker_menu(&ui2, &popover2, move || {
                spaces::show_move_worker(&ui3, &anchor3, &worker_id, &title);
            });
        });
    }

    if let Some(task_id) = latest_task_id
        && worker_by_id(ui, Some(worker_id)).is_some_and(|w| w["standby"] == true)
    {
        let end = add_item(tr!("待機を終了", "End standby"), can_mutate(ui));
        let ui = Rc::clone(ui);
        let task_id = task_id.to_owned();
        let menu = popover.clone();
        end.connect_clicked(move |_| {
            menu.popdown();
            let ui2 = Rc::clone(&ui);
            call_async(
                &ui,
                "end_standby",
                json!({"task_id":task_id}),
                MUTATION_TIMEOUT,
                move |result| {
                    if let Err(error) = result {
                        mark_request_error(&ui2, &error);
                        set_status(&ui2, &error.to_string());
                    }
                    force_refresh(&ui2);
                },
            );
        });
    }
    popover.set_child(Some(&content));
    popover.popup();
}

fn show_handoff_popover(ui: &Rc<Ui>, anchor: &gtk4::Button, worker_id: Option<&str>) {
    let from_worker_row = worker_id.is_some();
    let Some(worker) = worker_by_id(ui, worker_id) else {
        set_status(
            ui,
            tr!("ワーカーを選択してください", "Select a worker first"),
        );
        return;
    };
    let worker_id = worker["worker_id"].as_str().unwrap_or("").to_string();
    let popover = gtk4::Popover::new();
    popover.set_parent(anchor);
    if from_worker_row {
        track_worker_popover(ui, &popover);
    } else {
        popover.connect_closed(gtk4::prelude::WidgetExt::unparent);
    }
    let content = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    content.set_margin_start(8);
    content.set_margin_end(8);
    content.set_margin_top(8);
    content.set_margin_bottom(8);
    content.set_width_request(340);
    let title = gtk4::Label::new(Some(tr!(
        "📱 別の端末で続ける",
        "📱 CONTINUE ON ANOTHER DEVICE"
    )));
    title.set_xalign(0.0);
    title.add_css_class("pane-title");
    content.append(&title);
    let label = gtk4::Label::new(Some(tr!("読込中…", "Loading…")));
    label.set_xalign(0.0);
    label.set_wrap(true);
    label.set_selectable(true);
    label.set_width_request(324);
    label.set_max_width_chars(42);
    content.append(&label);
    let copy = gtk4::Button::with_label(tr!("セッション名をコピー", "Copy session label"));
    copy.set_height_request(28);
    copy.set_sensitive(false);
    content.append(&copy);
    {
        let ui2 = Rc::clone(ui);
        let label = label.clone();
        let copy = copy.clone();
        call_async(
            ui,
            "handoff_info",
            json!({"worker_id": worker_id}),
            READ_TIMEOUT,
            move |result| match result {
                Ok(info) => {
                    let body = tr_format!(
                        "{}\n\nデーモン　{}\n実行先　{}\nセッション　{}\n状態　{} · 接続数 {}",
                        "{}\n\ndaemon: {}\nworker host: {}\nsession: {}\nstate: {} · {} client(s)",
                        info["instruction"].as_str().unwrap_or_default(),
                        info["daemon_id"].as_str().unwrap_or("local"),
                        info["host"].as_str().unwrap_or("local"),
                        info["session_label"].as_str().unwrap_or_default(),
                        info["rex_state"].as_str().unwrap_or("unknown"),
                        info["client_count"].as_i64().unwrap_or(0)
                    );
                    label.set_text(&body);
                    let session = info["session_label"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned();
                    copy.set_sensitive(!session.is_empty());
                    copy.connect_clicked(move |button| {
                        button.clipboard().set_text(&session);
                    });
                }
                Err(error) => {
                    mark_request_error(&ui2, &error);
                    label.set_text(&error.to_string());
                }
            },
        );
    }
    popover.set_child(Some(&content));
    popover.popup();
}

fn show_adopt_popover(ui: &Rc<Ui>, anchor: &gtk4::Button) {
    let popover = gtk4::Popover::new();
    popover.set_parent(anchor);
    popover.connect_closed(gtk4::prelude::WidgetExt::unparent);
    let content = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    content.set_margin_start(8);
    content.set_margin_end(8);
    content.set_margin_top(8);
    content.set_margin_bottom(8);
    content.set_width_request(320);
    let title = gtk4::Label::new(Some(tr!(
        "⇲ Rex セッションを取り込む",
        "⇲ ADOPT REX SESSION"
    )));
    title.set_xalign(0.0);
    title.add_css_class("pane-title");
    content.append(&title);

    let mut hosts: Vec<String> = ui.state.borrow().snapshot["diagnostics"]["hosts"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|h| h.as_str().map(std::string::ToString::to_string))
        .collect();
    if !hosts.iter().any(|h| h == "local") {
        hosts.insert(0, "local".into());
    }
    hosts.dedup();
    let host_refs: Vec<&str> = hosts.iter().map(std::string::String::as_str).collect();
    let host_dropdown = gtk4::DropDown::from_strings(&host_refs);
    host_dropdown.set_height_request(28);
    host_dropdown.set_tooltip_text(Some(tr!("Rex ホスト", "Rex host")));
    content.append(&host_dropdown);

    let sessions_box = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    content.append(&sessions_box);

    let load_sessions: Rc<dyn Fn(String)> = {
        let ui = Rc::clone(ui);
        let popover = popover.clone();
        let sessions_box = sessions_box.clone();
        Rc::new(move |host: String| {
            while let Some(child) = sessions_box.first_child() {
                sessions_box.remove(&child);
            }
            let known: Vec<String> = ui.state.borrow().snapshot["workers"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .filter(|w| w["host"].as_str().unwrap_or("local") == host)
                .filter_map(|w| {
                    w["rex_session_label"]
                        .as_str()
                        .map(std::string::ToString::to_string)
                })
                .collect();
            let sessions_box2 = sessions_box.clone();
            let popover2 = popover.clone();
            let ui3 = Rc::clone(&ui);
            let callback_host = host.clone();
            call_async(
                &ui,
                "list_rex_sessions",
                json!({"host": host}),
                READ_TIMEOUT,
                move |result| {
                    let sessions_box = sessions_box2;
                    let popover = popover2;
                    let ui = ui3;
                    let host = callback_host;
                    match result {
                        Ok(v) => {
                            let mut shown = 0;
                            for session in v["sessions"].as_array().cloned().unwrap_or_default() {
                                let label = session["label"].as_str().unwrap_or("").to_string();
                                if label.is_empty() || known.contains(&label) {
                                    continue;
                                }
                                shown += 1;
                                let btn = gtk4::Button::with_label(&label);
                                btn.set_height_request(28);
                                sessions_box.append(&btn);
                                let ui2 = Rc::clone(&ui);
                                let popover2 = popover.clone();
                                let adopt_host = host.clone();
                                btn.connect_clicked(move |_| {
                                    let ui3 = Rc::clone(&ui2);
                                    let popover3 = popover2.clone();
                                    call_async(
                                        &ui2,
                                        "adopt_rex_session",
                                        spaces::with_space(
                                            &ui2,
                                            json!({"session": label, "host": adopt_host}),
                                        ),
                                        MUTATION_TIMEOUT,
                                        move |result| match result {
                                            Ok(_) => {
                                                popover3.popdown();
                                                force_refresh(&ui3);
                                            }
                                            Err(error) => {
                                                mark_request_error(&ui3, &error);
                                                if error.is_transport() {
                                                    set_status(
                                                        &ui3,
                                                        tr!(
                                                            "取り込み結果が不明です。更新します",
                                                            "Adopt result unknown; refreshing"
                                                        ),
                                                    );
                                                    force_refresh(&ui3);
                                                } else {
                                                    set_status(&ui3, &error.to_string());
                                                }
                                            }
                                        },
                                    );
                                });
                            }
                            if shown == 0 {
                                let note = gtk4::Label::new(Some(&tr_format!(
                                    "{host} に未登録の Rex セッションはありません。",
                                    "No unadopted Rex sessions on {host}."
                                )));
                                note.set_xalign(0.0);
                                note.set_wrap(true);
                                sessions_box.append(&note);
                            }
                        }
                        Err(error) => {
                            mark_request_error(&ui, &error);
                            let note = gtk4::Label::new(Some(&error.to_string()));
                            note.set_xalign(0.0);
                            note.set_wrap(true);
                            sessions_box.append(&note);
                        }
                    }
                },
            );
        })
    };
    {
        let load_sessions = Rc::clone(&load_sessions);
        let hosts = hosts.clone();
        host_dropdown.connect_selected_notify(move |dropdown| {
            if let Some(host) = hosts.get(dropdown.selected() as usize) {
                load_sessions(host.clone());
            }
        });
    }
    load_sessions(hosts.first().cloned().unwrap_or_else(|| "local".into()));

    popover.set_child(Some(&content));
    popover.popup();
}

fn show_sidecar_popover(ui: &Rc<Ui>, anchor: &gtk4::Button, worker_id: Option<&str>) {
    let from_worker_row = worker_id.is_some();
    let Some(worker) = worker_by_id(ui, worker_id) else {
        set_status(
            ui,
            tr!("ワーカーを選択してください", "Select a worker first"),
        );
        return;
    };
    let worker_id = worker["worker_id"].as_str().unwrap_or("").to_string();
    let popover = gtk4::Popover::new();
    popover.set_parent(anchor);
    if from_worker_row {
        track_worker_popover(ui, &popover);
    } else {
        popover.connect_closed(gtk4::prelude::WidgetExt::unparent);
    }
    let content = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    content.set_margin_start(8);
    content.set_margin_end(8);
    content.set_margin_top(8);
    content.set_margin_bottom(8);
    content.set_width_request(320);

    let title = gtk4::Label::new(Some(&format!(
        "▦ {}",
        worker["rex_session_label"]
            .as_str()
            .unwrap_or(tr!("ワーカーセッション", "worker session"))
    )));
    title.set_xalign(0.0);
    title.add_css_class("pane-title");
    content.append(&title);
    let rex_enabled = ui.state.borrow().snapshot["diagnostics"]["backend"] == "rex";
    if !rex_enabled {
        let note = gtk4::Label::new(Some(tr!(
            "サイドカーには Rex が必要です。",
            "Sidecars require the Rex backend."
        )));
        note.set_xalign(0.0);
        content.append(&note);
    }

    let sidecars: Vec<Value> = worker["blocks"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|b| b["kind"] == "sidecar")
        .collect();
    for block in sidecars {
        let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        let open = gtk4::Button::with_label(&format!(
            "▦ {}",
            block["name"].as_str().unwrap_or("sidecar")
        ));
        open.set_hexpand(true);
        open.set_height_request(28);
        let close = gtk4::Button::with_label("×");
        close.set_height_request(28);
        close.set_width_request(28);
        close.set_tooltip_text(Some(tr!("サイドカーを閉じる", "Close sidecar block")));
        row.append(&open);
        row.append(&close);
        content.append(&row);
        let block_id = block["block_id"].as_str().unwrap_or("").to_string();
        let name = block["name"].as_str().unwrap_or("sidecar").to_string();
        {
            let ui2 = Rc::clone(ui);
            let popover2 = popover.clone();
            let block_id2 = block_id.clone();
            open.connect_clicked(move |_| {
                popover2.popdown();
                add_block_tab(&ui2, &block_id2, &name);
            });
        }
        {
            let ui2 = Rc::clone(ui);
            let popover2 = popover.clone();
            close.connect_clicked(move |_| {
                let ui3 = Rc::clone(&ui2);
                let popover3 = popover2.clone();
                let block_id2 = block_id.clone();
                call_async(
                    &ui2,
                    "close_block",
                    json!({"block_id": block_id}),
                    MUTATION_TIMEOUT,
                    move |result| match result {
                        Ok(_) => {
                            if let Some(tab) = ui3
                                .terminal_tabs
                                .borrow()
                                .iter()
                                .find(|tab| tab.kind == "block" && tab.id == block_id2)
                                && let Some(pos) = ui3.notebook.page_num(&tab.page)
                            {
                                ui3.notebook.remove_page(Some(pos));
                            }
                            ui3.terminal_tabs
                                .borrow_mut()
                                .retain(|tab| !(tab.kind == "block" && tab.id == block_id2));
                            popover3.popdown();
                            force_refresh(&ui3);
                        }
                        Err(error) => {
                            mark_request_error(&ui3, &error);
                            if error.is_transport() {
                                set_status(
                                    &ui3,
                                    tr!(
                                        "サイドカーの終了を確認できません。更新します",
                                        "Sidecar close result unknown; refreshing"
                                    ),
                                );
                                force_refresh(&ui3);
                            } else {
                                set_status(&ui3, &error.to_string());
                            }
                        }
                    },
                );
            });
        }
    }

    let presets = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    for (name, command) in [
        ("shell", "exec sh -l"),
        ("git", "git status --short --branch; exec sh"),
    ] {
        let btn = gtk4::Button::with_label(name);
        btn.set_hexpand(true);
        btn.set_height_request(28);
        btn.set_sensitive(rex_enabled);
        presets.append(&btn);
        let ui2 = Rc::clone(ui);
        let popover2 = popover.clone();
        let worker_id2 = worker_id.clone();
        btn.connect_clicked(move |_| {
            popover2.popdown();
            start_sidecar_from_ui(&ui2, &worker_id2, name, command);
        });
    }
    content.append(&presets);

    let name_entry = gtk4::Entry::new();
    name_entry.set_placeholder_text(Some(tr!("名前（テスト、ログなど）", "Name (tests, logs…)")));
    name_entry.set_height_request(28);
    name_entry.set_sensitive(rex_enabled);
    let command_entry = gtk4::Entry::new();
    command_entry.set_placeholder_text(Some(tr!("コマンド…", "Command…")));
    command_entry.set_hexpand(true);
    command_entry.set_height_request(28);
    command_entry.set_sensitive(rex_enabled);
    let start = gtk4::Button::with_label(tr!("開始", "Start"));
    start.set_height_request(28);
    start.set_width_request(80);
    start.set_sensitive(rex_enabled);
    let custom = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    custom.append(&command_entry);
    custom.append(&start);
    content.append(&name_entry);
    content.append(&custom);
    {
        let ui2 = Rc::clone(ui);
        let popover2 = popover.clone();
        let command_entry2 = command_entry.clone();
        let name_entry2 = name_entry.clone();
        let start_sidecar = move || {
            let command = command_entry2.text().to_string();
            if command.trim().is_empty() {
                return;
            }
            let name = name_entry2.text().to_string();
            let name = if name.trim().is_empty() {
                command
                    .split_whitespace()
                    .next()
                    .unwrap_or("sidecar")
                    .to_string()
            } else {
                name
            };
            popover2.popdown();
            start_sidecar_from_ui(&ui2, &worker_id, &name, &command);
        };
        let start2 = start_sidecar.clone();
        start.connect_clicked(move |_| start2());
        command_entry.connect_activate(move |_| start_sidecar());
    }

    popover.set_child(Some(&content));
    popover.popup();
}

fn update_terminal_tabs(ui: &Rc<Ui>) {
    // The peek and the work log share one read at a time. They are never on
    // screen together, or the first of them would take every turn.
    peek::poll(ui);
    if !ui.daily.tools_visible() {
        return;
    }
    conversation::poll(ui);
    // Only capture the visible tab. Hidden tabs do not need a one-second
    // stream of daemon/Rex work, especially over SSH.
    let Some(current) = ui.notebook.current_page() else {
        return;
    };
    let Some(tab) = ui
        .terminal_tabs
        .borrow()
        .iter()
        .find(|tab| ui.notebook.page_num(&tab.page) == Some(current))
        .map(|tab| {
            if tab.kind == "task" {
                let state = ui.state.borrow();
                let task = state.snapshot["tasks"]
                    .as_array()
                    .and_then(|tasks| {
                        tasks.iter().find(|t| {
                            t["task_id"] == tab.id
                                && t["attempt"]["attempt_id"].as_str() == tab.attempt_id.as_deref()
                        })
                    })
                    .unwrap_or(&Value::Null);
                tab.input.set_visible(takes_input(&state.snapshot, task));
                tab.follow_up.set_visible(task["status"] == "done");
            }
            (
                tab.kind,
                tab.id.clone(),
                tab.attempt_id.clone(),
                tab.label.clone(),
            )
        })
    else {
        return;
    };
    let (kind, id, attempt_id, label) = tab;
    let key = format!("{kind}:{id}:{attempt_id:?}");
    if !ui.state.borrow_mut().capture_inflight.insert(key.clone()) {
        return;
    }
    let (method, params) = if kind == "log" {
        (
            "attempt_log_tail",
            json!({"attempt_id":id,"max_bytes":16384}),
        )
    } else if kind == "block" {
        ("capture_block", json!({"block_id": id}))
    } else {
        (
            "capture_worker",
            json!({"task_id": id, "attempt_id": attempt_id}),
        )
    };
    let ui2 = Rc::clone(ui);
    call_async(ui, method, params, READ_TIMEOUT, move |result| {
        ui2.state.borrow_mut().capture_inflight.remove(&key);
        match result {
            Ok(value) if kind == "log" => {
                let log = value["log"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(tr!(
                        "出力はまだありません。終了時にまとめて出力されることがあります。",
                        "No output yet. Output may arrive at the end."
                    ));
                if label.text() != log {
                    label.set_text(log);
                }
            }
            Ok(value) => {
                let screen = value["screen"].as_str().unwrap_or_default();
                // An empty capture must not look like a blank terminal:
                // show why there is nothing (closed block, capture
                // error, non-rex backend) or that Rex returned no text.
                let shown = if screen.is_empty() {
                    value["note"]
                        .as_str()
                        .filter(|note| !note.is_empty())
                        .unwrap_or(tr!("（端末出力なし）", "(no terminal output captured)"))
                } else {
                    screen
                };
                if label.text() != shown {
                    label.set_text(shown);
                }
            }
            Err(error) => {
                mark_request_error(&ui2, &error);
                label.set_text(&tr_format!(
                    "出力を取得できませんでした　{error}",
                    "Could not load output: {error}"
                ));
            }
        }
    });
}

fn ensure_detail_log(ui: &Rc<Ui>) {
    let attempt_id = {
        let state = ui.state.borrow();
        state.selected_task.as_ref().and_then(|task_id| {
            state.snapshot["tasks"]
                .as_array()
                .and_then(|tasks| {
                    tasks
                        .iter()
                        .find(|task| task["task_id"] == task_id.as_str())
                })
                .and_then(|task| task["attempt"]["attempt_id"].as_str().map(str::to_owned))
        })
    };
    let Some(attempt_id) = attempt_id else {
        return;
    };
    {
        let mut state = ui.state.borrow_mut();
        if state.detail_log_attempt.as_deref() == Some(&attempt_id)
            && (state.detail_log_loading || state.detail_log_text.is_some())
        {
            return;
        }
        state.detail_log_attempt = Some(attempt_id.clone());
        state.detail_log_text = None;
        state.detail_log_loading = true;
    }
    let ui2 = Rc::clone(ui);
    call_async(
        ui,
        "attempt_log_tail",
        json!({"attempt_id": attempt_id, "max_bytes": 16384}),
        READ_TIMEOUT,
        move |result| {
            let text = match result {
                Ok(value) => {
                    let log = value["log"].as_str().unwrap_or_default();
                    if log.trim().is_empty() {
                        value["note"]
                            .as_str()
                            .map_or_default(|note| format!("({note})"))
                    } else {
                        log.to_owned()
                    }
                }
                Err(error) => {
                    mark_request_error(&ui2, &error);
                    tr_format!(
                        "（ログを取得できません。{error}）",
                        "(log unavailable: {error})"
                    )
                }
            };
            {
                let mut state = ui2.state.borrow_mut();
                if state.detail_log_attempt.as_deref() == Some(&attempt_id) {
                    state.detail_log_text = Some(text);
                    state.detail_log_loading = false;
                }
            }
            update_detail(&ui2);
        },
    );
}

fn update_detail(ui: &Rc<Ui>) {
    update_terminal_tabs(ui);
    ensure_detail_log(ui);
    let set_detail = |text: &str| ui.detail.set_markup(&theme::markup(text));
    let st = ui.state.borrow();
    let snap = &st.snapshot;
    // Inbox selection takes precedence in the detail pane.
    let selected = attention::shown_request(snap, st.selected_request.as_deref());
    let todo = selected.is_some_and(|item| item["kind"] == "todo");
    ui.todo_done.set_visible(todo);
    ui.answer_row
        .set_visible(!todo && !selected.is_some_and(|i| i["kind"] == "decision"));
    if let Some(item) = selected {
        if item["kind"] == "decision" {
            set_detail(&tr_format!(
                "<b>{}</b>\n\n{}\n\n「今日」で対象の仕事と選択肢を確認してください。",
                "<b>{}</b>\n\n{}\n\nOpen Today to review the task and choices.",
                esc(item["payload"]["summary"].as_str().unwrap_or("")),
                esc(item["payload"]["decision_needed"].as_str().unwrap_or(""))
            ));
            return;
        }
        if todo {
            set_detail(&format!(
                "<span foreground=\"@accent\" size=\"small\">TODO</span>\n{}",
                esc(item["payload"]["summary"].as_str().unwrap_or(""))
            ));
            return;
        }
        let p = &item["payload"];
        let sec = |label: &str, body: &str| {
            format!(
                "\n\n<span foreground=\"@muted\" size=\"small\">{label}</span>\n{}",
                esc(body)
            )
        };
        let mut text = format!(
            "<span foreground=\"@strong\" weight=\"bold\">{}</span>{}{}{}{}",
            esc(p["summary"].as_str().unwrap_or("")),
            sec(
                tr!("判断が必要なこと", "DECISION NEEDED"),
                p["decision_needed"].as_str().unwrap_or("")
            ),
            sec(
                tr!("背景", "BACKGROUND"),
                p["background"].as_str().unwrap_or("")
            ),
            sec(tr!("影響", "IMPACT"), p["impact"].as_str().unwrap_or("")),
            sec(
                tr!("提案", "RECOMMENDATION"),
                p["recommendation"].as_str().unwrap_or("")
            ),
        );
        if let Some(task_id) = item["task_id"].as_str()
            && let Some(t) = snap["tasks"]
                .as_array()
                .and_then(|ts| ts.iter().find(|t| t["task_id"] == task_id))
        {
            text.push_str(&tr_format!(
                "\n\n<span foreground=\"@muted\">作業　{}（{}）</span>",
                "\n\n<span foreground=\"@muted\">task: {} ({})</span>",
                esc(t["title"].as_str().unwrap_or("")),
                esc(t["status"].as_str().unwrap_or(""))
            ));
        }
        set_detail(&text);
        let is_permission = item["kind"] == "permission";
        ui.allow_btn.set_sensitive(is_permission && can_mutate(ui));
        ui.deny_btn.set_sensitive(is_permission && can_mutate(ui));
        if is_permission {
            ui.allow_btn.add_css_class("allow-action");
        } else {
            ui.allow_btn.remove_css_class("allow-action");
        }
        ui.answer_entry.set_sensitive(!is_permission);
        ui.send_btn.set_sensitive(!is_permission && can_mutate(ui));
        return;
    }
    ui.allow_btn.set_sensitive(false);
    ui.deny_btn.set_sensitive(false);
    ui.allow_btn.remove_css_class("allow-action");
    ui.answer_entry.set_sensitive(false);
    ui.send_btn.set_sensitive(false);
    if let Some(task_id) = &st.selected_task
        && let Some(t) = snap["tasks"]
            .as_array()
            .and_then(|ts| ts.iter().find(|t| t["task_id"] == task_id.as_str()))
    {
        let attempt = &t["attempt"];
        let worker = snap["workers"].as_array().and_then(|workers| {
            workers
                .iter()
                .find(|w| Some(w["worker_id"].as_str().unwrap_or("")) == t["worker_id"].as_str())
        });
        let default_sections = [
            "summary",
            "result",
            "brief",
            "attempt",
            "worktree",
            "branch",
            "worker_log",
            "rex_session",
            "blocks",
            "changed_files",
            "tests",
            "open_issues",
        ];
        let configured_sections: Vec<String> = snap["detail_config"]["sections"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|section| default_sections.contains(section))
                    .map(str::to_string)
                    .collect()
            })
            .filter(|sections: &Vec<String>| !sections.is_empty())
            .unwrap_or_else(|| {
                default_sections
                    .iter()
                    .map(|section| (*section).to_string())
                    .collect()
            });
        let mut parts: Vec<String> = Vec::new();
        for section in &configured_sections {
            let part = match section.as_str() {
                "summary" => Some(tr_format!(
                    "<span foreground=\"@strong\" weight=\"bold\">{}</span>\n<span foreground=\"@muted\">{} · 優先度 {}{}</span>",
                    "<span foreground=\"@strong\" weight=\"bold\">{}</span>\n<span foreground=\"@muted\">{} · priority {}{}</span>",
                    esc(t["title"].as_str().unwrap_or("")),
                    StatusMark::task(
                        t["status"].as_str().unwrap_or(""),
                        attempt["agent_state"].as_str().unwrap_or("")
                    )
                    .name,
                    t["priority"],
                    worker.map_or_else(String::new, |worker| format!(
                        " · {}",
                        esc(worker["title"].as_str().unwrap_or("worker"))
                    ))
                )),
                "brief" => {
                    let brief = t["brief"].as_str().unwrap_or("");
                    (!brief.is_empty()).then(|| esc(brief))
                }
                "attempt" if !attempt.is_null() => Some(tr_format!(
                    "試行 {}　{} / {}",
                    "attempt {}: {} / {}",
                    attempt["attempt_no"],
                    esc(attempt["state"].as_str().unwrap_or("")),
                    esc(attempt["agent_state"].as_str().unwrap_or(""))
                )),
                "worktree" => attempt["worktree_path"].as_str().map(|path| {
                    tr_format!(
                        "<span foreground=\"@muted\">作業ツリー</span> {}",
                        "<span foreground=\"@muted\">worktree:</span> {}",
                        esc(path)
                    )
                }),
                "branch" => attempt["branch"].as_str().map(|branch| {
                    tr_format!(
                        "<span foreground=\"@muted\">ブランチ</span> {}",
                        "<span foreground=\"@muted\">branch:</span> {}",
                        esc(branch)
                    )
                }),
                "worker_log" => attempt["attempt_id"].as_str().and_then(|attempt_id| {
                    if st.detail_log_attempt.as_deref() == Some(attempt_id)
                        && let Some(log) = &st.detail_log_text
                        && !log.is_empty()
                    {
                        Some(tr_format!(
                            "<span foreground=\"@muted\" size=\"small\">ワーカーのログ</span>\n{}",
                            "<span foreground=\"@muted\" size=\"small\">WORKER LOG</span>\n{}",
                            esc(log)
                        ))
                    } else {
                        None
                    }
                }),
                "rex_session" => worker.map(|worker| {
                    tr_format!(
                        "<span foreground=\"@muted\">Rex セッション</span> {} · {} · {}{}",
                        "<span foreground=\"@muted\">rex session:</span> {} · {} · {}{}",
                        esc(worker["rex_session_label"].as_str().unwrap_or("")),
                        esc(worker["host"].as_str().unwrap_or("local")),
                        esc(worker["rex_state"].as_str().unwrap_or("unknown")),
                        if worker["adopted"] == true {
                            tr!(" · 取り込み済み", " · adopted")
                        } else {
                            ""
                        }
                    )
                }),
                "blocks" => worker.and_then(|worker| {
                    let blocks = worker["blocks"].as_array()?;
                    if blocks.is_empty() {
                        return None;
                    }
                    let mut lines = Vec::new();
                    for block in blocks {
                        let program = match block["program_state"].as_str() {
                            Some(state) => format!(
                                " · {}{}",
                                state,
                                block["program_msg"]
                                    .as_str()
                                    .map_or_default(|msg| format!(": {}", esc(msg)))
                            ),
                            None => String::new(),
                        };
                        lines.push(format!(
                            "{} {} <span foreground=\"@muted\">{}{}</span>",
                            if block["kind"] == "sidecar" {
                                "▦"
                            } else {
                                "⌨"
                            },
                            esc(block["name"].as_str().unwrap_or("")),
                            esc(block["label"].as_str().unwrap_or("")),
                            program
                        ));
                        if let Some(records) = block["resume"].as_array() {
                            for record in records {
                                lines.push(tr_format!(
                                    "  <span foreground=\"@muted\">再開</span> {}{}{}",
                                    "  <span foreground=\"@muted\">resume:</span> {}{}{}",
                                    esc(record["program"].as_str().unwrap_or("")),
                                    if record["chosen"] == true {
                                        tr!(" · 選択済み", " · chosen")
                                    } else {
                                        ""
                                    },
                                    if record["trusted"] == true {
                                        tr!(" · 信頼済み", " · trusted")
                                    } else {
                                        ""
                                    }
                                ));
                            }
                        }
                    }
                    Some(lines.join("\n"))
                }),
                "result" => t["result"]["summary"]
                    .as_str()
                    .filter(|summary| !summary.is_empty())
                    .map(|summary| tr_format!("結果　{}", "result: {}", esc(summary))),
                "changed_files" => t["result"]["changed_files"]
                    .as_str()
                    .map(|value| tr_format!("変更　{}", "changed: {}", esc(value))),
                "tests" => t["result"]["tests_run"]
                    .as_str()
                    .map(|value| tr_format!("テスト　{}", "tests: {}", esc(value))),
                "open_issues" => t["result"]["open_issues"]
                    .as_str()
                    .map(|value| tr_format!("未解決　{}", "open: {}", esc(value))),
                _ => None,
            };
            if let Some(part) = part.filter(|part| !part.is_empty()) {
                parts.push(part);
            }
        }
        set_detail(&parts.join("\n\n"));
        return;
    }
    set_detail("<span foreground=\"@muted\">Select an item</span>");
}

fn monospace_fonts() -> Vec<String> {
    let mut fonts = vec!["monospace".to_string()];
    if let Ok(out) = std::process::Command::new("fc-list")
        .args([":", "family"])
        .output()
    {
        let mut seen = std::collections::BTreeSet::new();
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            for fam in line.split(',') {
                let fam = fam.trim();
                if !fam.is_empty() {
                    seen.insert(fam.to_string());
                }
            }
        }
        fonts.extend(seen);
    }
    if fonts.len() == 1 {
        for f in [
            "JetBrains Mono",
            "Cascadia Code",
            "Fira Code",
            "DejaVu Sans Mono",
            "Noto Sans Mono",
        ] {
            fonts.push(f.to_string());
        }
    }
    fonts
}

fn update_chat_placeholder(ui: &Ui) {
    let host = selected_placement_host(ui);
    if host == "local" {
        ui.chat_entry
            .set_placeholder_text(Some(tr!("Chief に相談…", "Ask Chief…")));
    } else {
        ui.chat_entry.set_placeholder_text(Some(&tr_format!(
            "Chief に相談（新しいワーカーは {host} で実行）…",
            "Ask Chief (new workers on {host})…"
        )));
    }
}

fn open_settings(ui: &Rc<Ui>) {
    let st = current_settings();
    let dialog = adw::PreferencesDialog::builder()
        .title(tr!("設定", "Settings"))
        .search_enabled(false)
        .build();
    let page = adw::PreferencesPage::new();
    dialog.add(&page);
    let general = adw::PreferencesGroup::builder()
        .title(tr!("一般", "General"))
        .build();
    page.add(&general);
    let languages = gtk4::StringList::new(&["日本語", "English"]);
    let language = adw::ComboRow::builder()
        .title(tr!("表示言語", "Language"))
        .subtitle(tr!(
            "設定を閉じると反映されます",
            "Applies when you close Settings"
        ))
        .model(&languages)
        .selected(u32::from(st.language == Language::English))
        .build();
    language.connect_selected_notify(|row| {
        let selected = if row.selected() == 1 {
            Language::English
        } else {
            Language::Japanese
        };
        update_settings(|st| st.language = selected);
    });
    let weak = Rc::downgrade(ui);
    dialog.connect_closed(move |_| {
        let selected = current_settings().language;
        if selected != st.language
            && let Some(ui) = weak.upgrade()
        {
            selected.activate();
            ui.daily.relabel();
            {
                let mut state = ui.state.borrow_mut();
                state.last_rail.clear();
                state.last_chat = Value::Null;
                ui.daily
                    .set_manager(state.last_manager.as_ref().and_then(|m| m.0));
            }
            update_chat_placeholder(&ui);
            render_connection(&ui);
            usage::render(&ui);
            daily::refresh(&ui);
            force_refresh(&ui);
        }
    });
    general.add(&language);
    let rail = adw::SwitchRow::builder()
        .title(tr!("スペース一覧を表示", "Show spaces"))
        .subtitle("Ctrl + Shift + S")
        .active(st.show_spaces)
        .build();
    let weak = Rc::downgrade(ui);
    rail.connect_active_notify(move |row| {
        if let Some(ui) = weak.upgrade() {
            spaces::set_show_spaces(&ui, row.is_active());
        }
    });
    general.add(&rail);
    let appearance = gtk4::DropDown::from_strings(&[
        tr!("システムに合わせる", "Follow system"),
        tr!("ライト", "Light"),
        tr!("ダーク", "Dark"),
    ]);
    appearance.set_selected(st.theme as u32);
    appearance.connect_selected_notify(|dropdown| {
        if let Some(&theme) = Theme::ALL.get(dropdown.selected() as usize) {
            update_settings(|st| st.theme = theme);
            theme.apply();
        }
    });
    let fonts = monospace_fonts();
    let font_list = gtk4::StringList::new(
        &fonts
            .iter()
            .map(std::string::String::as_str)
            .collect::<Vec<_>>(),
    );
    let font_dropdown = gtk4::DropDown::new(Some(font_list), None::<gtk4::Expression>);
    if let Some(pos) = fonts.iter().position(|f| f == &st.font_family) {
        font_dropdown.set_selected(u32::try_from(pos).unwrap_or(u32::MAX));
    }
    let size_spin = gtk4::SpinButton::with_range(9.0, 24.0, 1.0);
    size_spin.set_value(f64::from(st.font_size));
    let height_spin = gtk4::SpinButton::with_range(MIN_LINE_HEIGHT, MAX_LINE_HEIGHT, 0.05);
    height_spin.set_digits(2);
    height_spin.set_value(st.line_height);
    let preview = gtk4::Label::new(Some(tr!(
        "変更内容を確認する\nテスト結果 · 12件成功",
        "Review the changes\nTests · 12 passed"
    )));
    preview.add_css_class("detail");
    preview.set_xalign(0.0);
    let apply = {
        let fonts = fonts.clone();
        let font_dropdown = font_dropdown.clone();
        let size_spin = size_spin.clone();
        let height_spin = height_spin.clone();
        move || {
            let idx = font_dropdown.selected() as usize;
            let family = fonts
                .get(idx)
                .cloned()
                .unwrap_or_else(|| "monospace".into());
            let size = size_spin.value_as_int().cast_unsigned();
            let new = update_settings(|st| {
                st.font_family = family;
                st.font_size = size;
                st.line_height = (height_spin.value() * 100.0).round() / 100.0;
            });
            apply_css(&new);
        }
    };
    {
        let apply = apply.clone();
        font_dropdown.connect_selected_notify(move |_| apply());
    }
    {
        let apply = apply.clone();
        size_spin.connect_value_changed(move |_| apply());
    }
    height_spin.connect_value_changed(move |_| apply());
    let display = adw::PreferencesGroup::builder()
        .title(tr!("外観と文字", "Appearance"))
        .build();
    page.add(&display);
    let add_setting = |title: &str, widget: &gtk4::Widget| {
        let row = adw::ActionRow::builder().title(title).build();
        widget.set_valign(gtk4::Align::Center);
        row.add_suffix(widget);
        display.add(&row);
    };
    add_setting(tr!("テーマ", "Theme"), appearance.upcast_ref());
    add_setting(tr!("フォント", "Font"), font_dropdown.upcast_ref());
    add_setting(tr!("文字サイズ", "Font size"), size_spin.upcast_ref());
    add_setting(
        tr!("行の高さ（倍）", "Line height"),
        height_spin.upcast_ref(),
    );
    let sample = adw::PreferencesGroup::builder()
        .title(tr!("プレビュー", "Preview"))
        .build();
    sample.add(&preview);
    page.add(&sample);
    dialog.present(Some(&ui.window));
}

#[cfg(test)]
mod diff_tests {
    use super::*;

    #[test]
    fn parses_line_numbers_and_anchor() {
        let diff = "diff --git a/main.rs b/main.rs\n--- a/main.rs\n+++ b/main.rs\n@@ -1,3 +1,4 @@\n fn main() {\n-    println!(\"hello\");\n+    println!(\"hello, ryugu\");\n+    println!(\"welcome\");\n }\n";
        let lines = parse_diff_lines(" M main.rs\n", diff);
        let added: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, l)| l.text.starts_with('+') && l.selectable)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(lines[added[0]].new_no, Some(2));
        assert_eq!(lines[added[1]].new_no, Some(3));
        assert_eq!(
            diff_anchor_text(&lines, &added).as_deref(),
            Some("main.rs:2-3")
        );
        let body = diff_comment_body(&lines, &added, "Please combine these lines.");
        assert!(body.contains("Review comment on `main.rs:2-3`"));
        assert!(body.contains("+    println!(\"welcome\");"));
    }
}
