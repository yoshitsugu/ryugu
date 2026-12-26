//! Spaces in the window: the rail on the left that switches between them,
//! the menu that does the same from MANAGER's title while the rail is
//! hidden, the menus and dialogs that add, edit, order, mute and archive
//! them, and the move of a worker to another space. A space is a slice of the daemon's
//! data, so switching only asks the next snapshot for another space; the
//! window keeps its widgets.

use super::{
    ClientError, ConnectionKind, ConnectionProfile, MUTATION_TIMEOUT, Rc, Ui, Value, attention,
    call_async, can_mutate, clear_list, current_settings, force_refresh, gio, glib, json,
    mark_request_error, open_settings, placement_label, set_status, track_worker_popover,
    update_detail, update_settings,
};
use gtk4::prelude::*;

/// Saving a space can check a remote repository over SSH, which the daemon
/// gives 30 seconds; the CLI waits as long.
const SPACE_SAVE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(40);

/// The space everything from before spaces is in; it cannot be archived.
const DEFAULT_SPACE: &str = "space_default";

/// What a space showed when the operator left it, put back when they
/// return.
#[derive(Default)]
pub struct SpaceView {
    selected_request: Option<String>,
    selected_task: Option<String>,
    selected_worker: Option<String>,
    /// Unsent text in the manager's entry.
    draft: String,
    /// The operation of a send whose result is unknown, reused when the
    /// draft is sent again.
    operation_id: Option<String>,
    chat_at: ChatAt,
    /// The tab that was open, while it is still open.
    page: Option<glib::WeakRef<gtk4::Widget>>,
}

/// Where a space's chat was scrolled when the operator left it.
#[derive(Clone, Copy, Default)]
pub enum ChatAt {
    #[default]
    Bottom,
    Offset(f64),
}

impl ChatAt {
    pub fn read(adj: &gtk4::Adjustment) -> Self {
        if adj.value() + adj.page_size() >= adj.upper() - 1.0 {
            Self::Bottom
        } else {
            Self::Offset(adj.value())
        }
    }

    pub fn apply(self, adj: &gtk4::Adjustment) {
        adj.set_value(match self {
            Self::Bottom => adj.upper(),
            Self::Offset(y) => y,
        });
    }
}

/// An item a notification opens in its space.
pub enum Opened {
    Request(String),
    Task(String),
}

/// The empty rail; `show_space` fills it once a daemon tells of spaces.
pub fn build_rail() -> (gtk4::ScrolledWindow, gtk4::Box) {
    let rail_box = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
    rail_box.set_margin_top(12);
    rail_box.set_margin_bottom(12);
    let rail = gtk4::ScrolledWindow::new();
    // Scrolls without a scrollbar, which would widen the rail.
    rail.set_policy(gtk4::PolicyType::Never, gtk4::PolicyType::External);
    rail.set_width_request(48);
    rail.set_child(Some(&rail_box));
    rail.add_css_class("space-rail");
    rail.set_visible(false);
    (rail, rail_box)
}

/// `params` with the shown space, for the requests that act in one. Without
/// a space (an older daemon) the request names none, as before spaces.
pub fn with_space(ui: &Ui, mut params: Value) -> Value {
    if let Some(space) = ui.state.borrow().space.clone() {
        params["space"] = json!(space);
    }
    params
}

/// Wires the settings menu, the space title, the shortcuts and the chat's
/// read marks.
pub fn connect(ui: &Rc<Ui>, app: &libadwaita::Application) {
    let settings = gio::SimpleAction::new("preferences", None);
    let weak = Rc::downgrade(ui);
    settings.connect_activate(move |_, _| {
        if let Some(ui) = weak.upgrade() {
            open_settings(&ui);
        }
    });
    ui.window.add_action(&settings);
    app.set_accels_for_action("win.preferences", &["<Control>comma"]);
    {
        let ui2 = Rc::clone(ui);
        let anchor = ui.chat_title.clone();
        ui.chat_title
            .connect_clicked(move |_| show_space_menu(&ui2, &anchor));
    }
    {
        let ui2 = Rc::clone(ui);
        ui.chat_scroll
            .vadjustment()
            .connect_value_changed(move |_| mark_read_if_shown(&ui2));
        let ui2 = Rc::clone(ui);
        ui.window.connect_is_active_notify(move |window| {
            if window.is_active() {
                mark_read_if_shown(&ui2);
            }
        });
    }
    let toggle = gio::SimpleAction::new("toggle-spaces", None);
    let ui2 = Rc::clone(ui);
    toggle.connect_activate(move |_, _| {
        set_show_spaces(&ui2, !current_settings().show_spaces);
    });
    ui.window.add_action(&toggle);
    let by_index = gio::SimpleAction::new("space-index", Some(glib::VariantTy::INT32));
    let ui2 = Rc::clone(ui);
    by_index.connect_activate(move |_, target| {
        let Some(index) = target
            .and_then(glib::Variant::get::<i32>)
            .and_then(|n| usize::try_from(n - 1).ok())
        else {
            return;
        };
        let id = spaces_of(&ui2)
            .get(index)
            .and_then(|space| space["space_id"].as_str().map(str::to_owned));
        if let Some(id) = id {
            switch_space(&ui2, &id);
        }
    });
    ui.window.add_action(&by_index);
    for (name, step) in [("next-space", 1), ("previous-space", -1)] {
        let action = gio::SimpleAction::new(name, None);
        let ui2 = Rc::clone(ui);
        action.connect_activate(move |_, _| step_to_waiting_space(&ui2, step));
        ui.window.add_action(&action);
    }
    app.set_accels_for_action("win.toggle-spaces", &["<Control><Shift>s"]);
    for n in 1..=9 {
        app.set_accels_for_action(
            &format!("win.space-index({n})"),
            &[&format!("<Control>{n}")],
        );
    }
    app.set_accels_for_action("win.next-space", &["<Control><Shift>Down"]);
    app.set_accels_for_action("win.previous-space", &["<Control><Shift>Up"]);
    // The space last shown on this connection; a space that has gone
    // falls back to the default one at the first snapshot.
    restore_last_space(ui);
}

/// Picks the space the operator last looked at on the current profile.
pub fn restore_last_space(ui: &Ui) {
    let profile = ui.profile.borrow().name.clone();
    ui.state.borrow_mut().space = current_settings().last_spaces.get(&profile).cloned();
}

/// Takes the rail and the space title down, for another connection.
pub fn forget_rail(ui: &Ui) {
    // The next connection's first snapshot redraws the rail from scratch.
    ui.rail.set_visible(false);
    show_title(ui, &Value::Null);
}

fn spaces_of(ui: &Ui) -> Vec<Value> {
    ui.state.borrow().snapshot["spaces"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

/// Takes the space a snapshot showed as the one to ask for next, once a
/// daemon with spaces answers a request that named none. A daemon without
/// spaces is asked for none.
pub fn take_shown_space(ui: &Ui, snap: &Value) {
    let mut st = ui.state.borrow_mut();
    if !snap["spaces"].is_array() {
        st.space = None;
    } else if st.space.is_none()
        && let Some(id) = snap["space"]["space_id"].as_str()
    {
        st.space = Some(id.to_owned());
    }
}

/// Whether the chat shows its last line.
pub fn chat_at_bottom(ui: &Ui) -> bool {
    matches!(ChatAt::read(&ui.chat_scroll.vadjustment()), ChatAt::Bottom)
}

/// For the answer to a manager send typed in `sent_in`: true when another
/// space is shown by now. The send then finishes in the kept view of its
/// space, which forgets the operation and, once `sent` arrived, the draft.
pub fn sent_elsewhere(ui: &Ui, sent_in: Option<&str>, sent: bool) -> bool {
    let mut st = ui.state.borrow_mut();
    let Some(sent_in) = sent_in else {
        return false;
    };
    if st.space.as_deref() == Some(sent_in) {
        return false;
    }
    let view = st.space_views.entry(sent_in.to_owned()).or_default();
    view.operation_id = None;
    if sent {
        view.draft.clear();
    }
    true
}

/// Shows the default space after the one asked for was not found.
pub fn fall_back_to_default(ui: &Rc<Ui>) {
    let profile = ui.profile.borrow().name.clone();
    update_settings(|st| {
        st.last_spaces.remove(&profile);
    });
    {
        let mut st = ui.state.borrow_mut();
        if let Some(gone) = st.space.take() {
            st.space_views.remove(&gone);
        }
        st.selected_request = None;
        st.selected_task = None;
        st.selected_worker = None;
        st.chat_restore = Some(ChatAt::Bottom);
        st.manager_operation_id = None;
    }
    clear_space_view(ui);
    // The conversation is of a worker in the space that is gone.
    super::conversation::close(ui);
    update_detail(ui);
    set_status(
        ui,
        tr!(
            "スペースが存在しないため既定のスペースを表示します",
            "That space no longer exists; showing the default space"
        ),
    );
    force_refresh(ui);
}

/// Brings the rail, the title and the placement in line with `snap`.
pub fn show_space(ui: &Rc<Ui>, snap: &Value) {
    let has_spaces = snap["spaces"].is_array();
    ui.rail
        .set_visible(has_spaces && current_settings().show_spaces);
    if has_spaces {
        draw_rail(ui, snap);
    }
    show_title(ui, snap);
    if !has_spaces {
        return;
    }
    // A notification can open a task of another space before its worker is
    // known; the snapshot of that space names it.
    {
        let mut st = ui.state.borrow_mut();
        if st.selected_worker.is_none()
            && let Some(task_id) = st.selected_task.clone()
        {
            st.selected_worker = snap["tasks"]
                .as_array()
                .and_then(|tasks| tasks.iter().find(|t| t["task_id"] == task_id.as_str()))
                .and_then(|t| t["worker_id"].as_str().map(str::to_owned));
        }
    }
    show_placement(ui, &snap["space"]);
}

/// Sets new work to start where `space` says, once per visit, so a host
/// the operator picks afterwards stays picked. A host the connection no
/// longer has falls back to local.
fn show_placement(ui: &Ui, space: &Value) {
    let space_id = space["space_id"].as_str().map(str::to_owned);
    let host = space["default_host"].as_str().unwrap_or("local");
    let index = {
        let mut st = ui.state.borrow_mut();
        if st.placement_space == space_id {
            return;
        }
        st.placement_space = space_id;
        st.placement_hosts
            .iter()
            .position(|h| h == host)
            .or_else(|| st.placement_hosts.iter().position(|h| h == "local"))
            .unwrap_or(0)
    };
    ui.placement_dropdown
        .set_selected(u32::try_from(index).unwrap_or(0));
}

/// Sets the MANAGER title, with the menu arrow when it opens the spaces.
fn set_title_text(ui: &Ui, text: &str, arrow: bool) {
    let Some(row) = ui.chat_title.child() else {
        return;
    };
    if let Some(label) = row.first_child().and_downcast::<gtk4::Label>() {
        label.set_text(text);
    }
    if let Some(mark) = row.last_child() {
        mark.set_visible(arrow);
    }
}

pub(super) fn space_caption(snap: &Value) -> Option<&str> {
    let name = snap["space"]["name"].as_str()?;
    let single = snap["spaces"]
        .as_array()
        .is_none_or(|spaces| spaces.len() <= 1);
    (!(name.is_empty() || single && name == "default")).then_some(name)
}

fn show_title(ui: &Ui, snap: &Value) {
    let space = &snap["space"];
    let Some(_) = space["name"].as_str() else {
        set_title_text(ui, "Chief", false);
        ui.chat_title.set_tooltip_text(None);
        ui.chat_title.set_sensitive(false);
        ui.chat_meta.set_visible(false);
        return;
    };
    if let Some(name) = space_caption(snap) {
        set_title_text(ui, &format!("Chief · {name}"), true);
    } else {
        set_title_text(ui, "Chief", true);
    }
    ui.chat_title.set_sensitive(true);
    ui.chat_title.set_tooltip_text(Some(tr!(
        "スペースの切り替えと追加（Ctrl+1〜9）",
        "Switch or add spaces (Ctrl+1–9)"
    )));
    let host = space["default_host"].as_str().unwrap_or("local");
    let meta = match space["default_repo_path"].as_str() {
        Some(repo) => format!("{repo} · {}", placement_label(host)),
        None if host != "local" => placement_label(host),
        None => String::new(),
    };
    ui.chat_meta.set_visible(!meta.is_empty());
    ui.chat_meta.set_text(&meta);
}

fn mark_text(space: &Value) -> String {
    match attention::rail_mark(space) {
        attention::RailMark::NeedsYou(n) => tr_format!("要対応{n}件", "{n} need you"),
        attention::RailMark::Unseen => tr!("新着あり", "something new").to_owned(),
        attention::RailMark::None => String::new(),
    }
}

/// Redraws the rail when the spaces, their marks or the shown space changed.
fn draw_rail(ui: &Rc<Ui>, snap: &Value) {
    let current = ui.state.borrow().space.clone();
    let key = format!("{}|{}", snap["spaces"], current.as_deref().unwrap_or(""));
    if ui.state.borrow().last_rail == key {
        return;
    }
    ui.state.borrow_mut().last_rail = key;
    // A redraw replaces the buttons; the space whose button had the focus
    // gets it back, so the keyboard stays on the rail.
    let focused = gtk4::prelude::GtkWindowExt::focus(&ui.window)
        .filter(|widget| widget.has_css_class("space-btn") && widget.is_ancestor(&ui.rail_box))
        .map(|widget| widget.widget_name().to_string());
    let mut refocus = None;
    while let Some(child) = ui.rail_box.first_child() {
        ui.rail_box.remove(&child);
    }
    let spaces = snap["spaces"].as_array().cloned().unwrap_or_default();
    for (index, space) in spaces.iter().enumerate() {
        let Some(id) = space["space_id"].as_str().map(str::to_owned) else {
            continue;
        };
        let name = space["name"].as_str().unwrap_or_default();
        let selected = current.as_deref() == Some(id.as_str());
        let button = gtk4::Button::with_label(space["icon"].as_str().unwrap_or("?"));
        button.set_widget_name(&id);
        if focused.as_deref() == Some(id.as_str()) {
            refocus = Some(button.clone());
        }
        button.add_css_class("space-btn");
        button.add_css_class(&format!(
            "space-{}",
            space["color"].as_str().unwrap_or("gray")
        ));
        let muted = space["muted"] == true;
        if muted {
            button.add_css_class("muted");
        }
        let mark = mark_text(space);
        let mut tip = name.to_owned();
        if muted {
            tip = tr_format!("{tip} · ミュート中", "{tip} · muted");
        }
        if !mark.is_empty() {
            tip = format!("{tip} · {mark}");
        }
        if index < 9 {
            tip = format!("{tip}\nCtrl+{}", index + 1);
        }
        button.set_tooltip_text(Some(&tip));
        button.update_property(&[gtk4::accessible::Property::Label(&format!(
            "{name}{}{}{}",
            if selected {
                tr!("、表示中", ", shown")
            } else {
                ""
            },
            if muted {
                tr!("、ミュート中", ", muted")
            } else {
                ""
            },
            if mark.is_empty() {
                String::new()
            } else {
                format!(", {mark}")
            }
        ))]);
        let secondary = gtk4::GestureClick::new();
        secondary.set_button(3);
        let ui2 = Rc::clone(ui);
        let id2 = id.clone();
        secondary.connect_pressed(move |gesture, _, _, _| {
            gesture.set_state(gtk4::EventSequenceState::Claimed);
            if let Some(button) = gesture.widget() {
                show_rail_menu(&ui2, &button, &id2);
            }
        });
        button.add_controller(secondary);
        // The same menu from the keyboard, as GTK opens context menus.
        let keys = gtk4::EventControllerKey::new();
        let ui2 = Rc::clone(ui);
        let id2 = id.clone();
        keys.connect_key_pressed(move |keys, key, _, modifiers| {
            let modifiers = modifiers & gtk4::accelerator_get_default_mod_mask();
            let menu_key = (key == gtk4::gdk::Key::Menu && modifiers.is_empty())
                || (key == gtk4::gdk::Key::F10 && modifiers == gtk4::gdk::ModifierType::SHIFT_MASK);
            if !menu_key {
                return glib::Propagation::Proceed;
            }
            if let Some(button) = keys.widget() {
                show_rail_menu(&ui2, &button, &id2);
            }
            glib::Propagation::Stop
        });
        button.add_controller(keys);
        let ui2 = Rc::clone(ui);
        button.connect_clicked(move |_| switch_space(&ui2, &id));
        let (item, square) = rail_item(&button, selected);
        match attention::rail_mark(space) {
            attention::RailMark::NeedsYou(n) => {
                let badge = gtk4::Label::new(Some(&n.to_string()));
                badge.add_css_class("space-count");
                put_mark(&square, &badge);
            }
            attention::RailMark::Unseen => {
                let dot = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
                dot.add_css_class("space-dot");
                put_mark(&square, &dot);
            }
            attention::RailMark::None => {}
        }
        ui.rail_box.append(&item);
    }
    let rule = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
    rule.add_css_class("space-rule");
    rule.set_size_request(24, 1);
    rule.set_halign(gtk4::Align::Center);
    ui.rail_box.append(&rule);
    let add = gtk4::Button::with_label("+");
    add.add_css_class("space-btn");
    add.add_css_class("space-add");
    add.set_tooltip_text(Some(tr!("スペースを追加", "Add a space")));
    add.update_property(&[gtk4::accessible::Property::Label(tr!(
        "スペースを追加",
        "Add a space"
    ))]);
    let ui2 = Rc::clone(ui);
    add.connect_clicked(move |_| open_space_dialog(&ui2, None));
    ui.rail_box.append(&rail_item(&add, false).0);
    if let Some(button) = refocus {
        button.grab_focus();
    }
}

/// A rail row: the selection bar, then the 36px button in a 40px square
/// whose top right corner holds the mark. The button sits 6px from either
/// side of the 48px rail.
fn rail_item(button: &gtk4::Button, selected: bool) -> (gtk4::Box, gtk4::Overlay) {
    let item = gtk4::Box::new(gtk4::Orientation::Horizontal, 2);
    item.add_css_class("space-item");
    item.set_margin_start(2);
    let bar = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
    bar.add_css_class("space-sel");
    if selected {
        bar.add_css_class("selected");
    }
    bar.set_size_request(2, 24);
    // Centred on the button, which sits at the bottom of its square.
    bar.set_valign(gtk4::Align::End);
    bar.set_margin_bottom(6);
    item.append(&bar);
    button.set_size_request(36, 36);
    button.set_halign(gtk4::Align::Start);
    button.set_valign(gtk4::Align::End);
    let square = gtk4::Overlay::new();
    square.set_size_request(40, 40);
    square.set_child(Some(button));
    item.append(&square);
    (item, square)
}

fn put_mark(square: &gtk4::Overlay, mark: &impl IsA<gtk4::Widget>) {
    mark.set_halign(gtk4::Align::End);
    mark.set_valign(gtk4::Align::Start);
    mark.set_can_target(false);
    square.add_overlay(mark);
}

/// Empties the panes for another space. The rows go without their
/// selection being taken as the operator's.
fn clear_space_view(ui: &Rc<Ui>) {
    ui.daily.clear();
    {
        let mut st = ui.state.borrow_mut();
        st.rebuilding = true;
        st.last_json.clear();
        st.last_chat = Value::Null;
        st.last_rail.clear();
        super::show_manager_busy(ui, false);
        // The rows go, and with them a worker name being edited and the
        // menus of the workers; nothing else would let the lists redraw.
        st.editing_worker = None;
        st.open_worker_popovers = 0;
    }
    clear_list(&ui.chat_list);
    clear_list(&ui.inbox_list);
    clear_list(&ui.schedules_list);
    clear_list(&ui.task_list);
    clear_list(&ui.queue_list);
    ui.detail
        .set_text(tr!("項目を選択してください", "Select an item"));
    ui.state.borrow_mut().rebuilding = false;
}

/// Shows another space: keeps what this one showed, empties the panes and
/// asks the daemon for the other one.
fn switch_space(ui: &Rc<Ui>, id: &str) {
    let leaving = ui.state.borrow().space.clone();
    if leaving.as_deref() == Some(id) {
        return;
    }
    let shown_at = ChatAt::read(&ui.chat_scroll.vadjustment());
    let page = ui
        .notebook
        .current_page()
        .filter(|&n| n > 0)
        .and_then(|n| ui.notebook.nth_page(Some(n)))
        .map(|page| page.downgrade());
    let view = {
        let mut st = ui.state.borrow_mut();
        if let Some(leaving) = leaving {
            let kept = SpaceView {
                selected_request: st.selected_request.take(),
                selected_task: st.selected_task.take(),
                selected_worker: st.selected_worker.take(),
                draft: ui.chat_entry.text(),
                operation_id: st.manager_operation_id.take(),
                // Passing through before its chat was drawn keeps where it
                // was left.
                chat_at: st.chat_restore.take().unwrap_or(shown_at),
                page,
            };
            st.space_views.insert(leaving, kept);
        }
        st.space = Some(id.to_owned());
        let view = st.space_views.remove(id).unwrap_or_default();
        st.selected_request.clone_from(&view.selected_request);
        st.selected_task.clone_from(&view.selected_task);
        st.selected_worker.clone_from(&view.selected_worker);
        st.manager_operation_id.clone_from(&view.operation_id);
        st.chat_restore = Some(view.chat_at);
        view
    };
    clear_space_view(ui);
    // The conversation is of a worker in the space left.
    super::conversation::close(ui);
    ui.chat_entry.set_text(&view.draft);
    let page = view
        .page
        .and_then(|page| page.upgrade())
        .and_then(|page| ui.notebook.page_num(&page))
        .unwrap_or(0);
    ui.notebook.set_current_page(Some(page));
    update_detail(ui);
    // The rail moves its mark at once; the rest follows the snapshot.
    let snap = ui.state.borrow().snapshot.clone();
    if snap["spaces"].is_array() {
        draw_rail(ui, &snap);
        if let Some(space) = snap["spaces"]
            .as_array()
            .and_then(|all| all.iter().find(|s| s["space_id"] == id))
        {
            show_title(ui, &json!({"space": space}));
            show_placement(ui, space);
        }
    }
    let profile = ui.profile.borrow().name.clone();
    update_settings(|st| {
        st.last_spaces.insert(profile, id.to_owned());
    });
    force_refresh(ui);
}

/// Switches to `space` to show an item there. False when the item is in
/// the shown space, or the daemon has no spaces: the caller shows it.
pub fn open_in_space(ui: &Rc<Ui>, space: &str, opened: Opened) -> bool {
    if space.is_empty() || ui.state.borrow().space.as_deref() == Some(space) {
        return false;
    }
    {
        let mut st = ui.state.borrow_mut();
        let view = st.space_views.entry(space.to_owned()).or_default();
        view.page = None;
        match opened {
            Opened::Request(id) => view.selected_request = Some(id),
            Opened::Task(id) => {
                view.selected_request = None;
                view.selected_task = Some(id);
                view.selected_worker = None;
            }
        }
    }
    switch_space(ui, space);
    true
}

/// Ctrl+Shift+↓/↑: the next or previous space that waits on the operator,
/// or else one with something new.
fn step_to_waiting_space(ui: &Rc<Ui>, step: isize) {
    let spaces = spaces_of(ui);
    if spaces.is_empty() {
        return;
    }
    let current = ui.state.borrow().space.clone();
    let len = spaces.len().cast_signed();
    // From the space after the shown one round to the one before it; all of
    // them, in order, when the shown one is not in the list.
    let (start, count) = match spaces
        .iter()
        .position(|s| s["space_id"].as_str() == current.as_deref())
    {
        Some(here) => (here.cast_signed() + step, len - 1),
        None if step > 0 => (0, len),
        None => (len - 1, len),
    };
    let order: Vec<&Value> = (0..count)
        .map(|k| &spaces[(start + step * k).rem_euclid(len).cast_unsigned()])
        .collect();
    let pick = order
        .iter()
        .find(|s| matches!(attention::rail_mark(s), attention::RailMark::NeedsYou(_)))
        .or_else(|| {
            order
                .iter()
                .find(|s| attention::rail_mark(s) == attention::RailMark::Unseen)
        });
    match pick.and_then(|s| s["space_id"].as_str()) {
        Some(id) => switch_space(ui, id),
        None => set_status(
            ui,
            tr!(
                "他のスペースに要対応の項目はありません",
                "No other space waits on you"
            ),
        ),
    }
}

pub(super) fn set_show_spaces(ui: &Rc<Ui>, show: bool) {
    update_settings(|st| st.show_spaces = show);
    let has_spaces = ui.state.borrow().snapshot["spaces"].is_array();
    ui.rail.set_visible(show && has_spaces);
    // The status bar counts the other spaces only while the rail is hidden;
    // forcing draws the same snapshot again.
    force_refresh(ui);
}

fn menu_button(label: &str) -> gtk4::Button {
    let button = gtk4::Button::with_label(label);
    button.add_css_class("menu-item");
    button.set_height_request(28);
    if let Some(child) = button.child()
        && let Ok(label) = child.downcast::<gtk4::Label>()
    {
        label.set_xalign(0.0);
        label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    }
    button
}

pub(super) fn popover_box(anchor: &impl IsA<gtk4::Widget>) -> (gtk4::Popover, gtk4::Box) {
    let popover = gtk4::Popover::new();
    popover.set_parent(anchor);
    popover.connect_closed(gtk4::prelude::WidgetExt::unparent);
    let content = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
    content.set_margin_start(4);
    content.set_margin_end(4);
    content.set_margin_top(4);
    content.set_margin_bottom(4);
    content.set_width_request(240);
    popover.set_child(Some(&content));
    (popover, content)
}

/// The spaces as a menu, for when the rail is hidden.
fn show_space_menu(ui: &Rc<Ui>, anchor: &gtk4::Button) {
    let (popover, content) = popover_box(anchor);
    let current = ui.state.borrow().space.clone();
    for (index, space) in spaces_of(ui).iter().enumerate() {
        let Some(id) = space["space_id"].as_str().map(str::to_owned) else {
            continue;
        };
        let marker = if current.as_deref() == Some(id.as_str()) {
            "●"
        } else {
            "○"
        };
        let mark = mark_text(space);
        let mut label = format!("{marker} {}", space["name"].as_str().unwrap_or_default());
        if !mark.is_empty() {
            label = format!("{label} · {mark}");
        }
        let button = menu_button(&label);
        if index < 9 {
            button.set_tooltip_text(Some(&format!("Ctrl+{}", index + 1)));
        }
        content.append(&button);
        let ui2 = Rc::clone(ui);
        let popover2 = popover.clone();
        button.connect_clicked(move |_| {
            popover2.popdown();
            switch_space(&ui2, &id);
        });
    }
    content.append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));
    let add = menu_button(tr!("+ スペースを追加…", "+ Add space…"));
    content.append(&add);
    let ui2 = Rc::clone(ui);
    let popover2 = popover.clone();
    add.connect_clicked(move |_| {
        popover2.popdown();
        open_space_dialog(&ui2, None);
    });
    // The shown space as the operator picked it; the snapshot may still
    // be the one of the space left.
    let shown = {
        let st = ui.state.borrow();
        st.space.as_deref().and_then(|id| {
            st.snapshot["spaces"]
                .as_array()?
                .iter()
                .find(|space| space["space_id"] == id)
                .cloned()
        })
    };
    if let Some(shown) = shown {
        content.append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));
        append_space_actions(ui, &content, &popover, &shown, None);
    }
    popover.popup();
}

/// The rail's right-click menu for the space `id`, as the latest snapshot
/// has it. It hangs from the rail rather than the button, which a redraw
/// replaces.
fn show_rail_menu(ui: &Rc<Ui>, button: &gtk4::Widget, id: &str) {
    let spaces = spaces_of(ui);
    let Some((index, space)) = spaces
        .iter()
        .enumerate()
        .find(|(_, space)| space["space_id"] == id)
    else {
        return;
    };
    let (popover, content) = popover_box(&ui.rail);
    if let Some(bounds) = button.compute_bounds(&ui.rail) {
        // Whole pixels; the rail lays its buttons out on them.
        #[allow(clippy::cast_possible_truncation)]
        popover.set_pointing_to(Some(&gtk4::gdk::Rectangle::new(
            bounds.x() as i32,
            bounds.y() as i32,
            bounds.width() as i32,
            bounds.height() as i32,
        )));
    }
    popover.set_position(gtk4::PositionType::Right);
    append_space_actions(ui, &content, &popover, space, Some((index, spaces.len())));
    popover.popup();
}

/// What can be done to `space` from a menu. `place` is where it stands in
/// the rail, for moving it up or down; MANAGER's title menu, which acts on
/// the shown space, leaves the order to the rail.
fn append_space_actions(
    ui: &Rc<Ui>,
    content: &gtk4::Box,
    popover: &gtk4::Popover,
    space: &Value,
    place: Option<(usize, usize)>,
) {
    let Some(id) = space["space_id"].as_str().map(str::to_owned) else {
        return;
    };
    let this = if place.is_some() {
        ""
    } else {
        tr!("このスペースを", " this space")
    };
    let item = |label: &str, action: Box<dyn Fn()>| {
        let button = menu_button(label);
        content.append(&button);
        let popover = popover.clone();
        button.connect_clicked(move |_| {
            popover.popdown();
            action();
        });
        button
    };
    let ui2 = Rc::clone(ui);
    let space2 = space.clone();
    item(
        &tr_format!("{this}編集…", "Edit{this}…"),
        Box::new(move || open_space_dialog(&ui2, Some(&space2))),
    );
    if let Some((index, count)) = place {
        for (label, to) in [
            (tr!("上へ移動", "Move up"), index.checked_sub(1)),
            (
                tr!("下へ移動", "Move down"),
                Some(index + 1).filter(|n| *n < count),
            ),
        ] {
            let ui2 = Rc::clone(ui);
            let id2 = id.clone();
            let button = item(
                label,
                Box::new(move || {
                    if let Some(to) = to {
                        space_call(
                            &ui2,
                            "update_space",
                            json!({"space": id2, "position": to}),
                            tr!("スペースを移動できませんでした", "Could not move the space"),
                        );
                    }
                }),
            );
            button.set_sensitive(to.is_some());
        }
    }
    let muted = space["muted"] == true;
    let ui2 = Rc::clone(ui);
    let id2 = id.clone();
    let mute = item(
        &if muted {
            tr_format!("{this}ミュート解除", "Unmute{this}")
        } else {
            tr_format!("{this}ミュート", "Mute{this}")
        },
        Box::new(move || {
            space_call(
                &ui2,
                "update_space",
                json!({"space": id2, "muted": !muted}),
                if muted {
                    tr!(
                        "ミュートを解除できませんでした",
                        "Could not unmute the space"
                    )
                } else {
                    tr!("ミュートできませんでした", "Could not mute the space")
                },
            );
        }),
    );
    mute.set_tooltip_text(Some(tr!(
        "ミュートすると、完了したときにスペースのボタンへ付く緑の丸と通知を出しません。失敗や要対応の通知は届きます。",
        "A muted space shows no green dot on its button and sends no notice \
         when work is done. Failures still send a notice, and what needs you \
         still shows its number and sends one."
    )));
    let ui2 = Rc::clone(ui);
    let id2 = id.clone();
    item(
        tr!("すべて既読にする", "Mark all as read"),
        Box::new(move || {
            space_call(
                &ui2,
                "mark_space_all_seen",
                json!({"space": id2}),
                tr!("既読にできませんでした", "Could not mark the space as read"),
            );
        }),
    );
    if id != DEFAULT_SPACE {
        content.append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));
        let ui2 = Rc::clone(ui);
        let space2 = space.clone();
        item(
            &tr_format!("{this}アーカイブ…", "Archive{this}…"),
            Box::new(move || confirm_archive(&ui2, &space2)),
        );
    }
}

/// A request from a space menu; the next snapshot shows what it changed.
fn space_call(ui: &Rc<Ui>, method: &'static str, params: Value, failure: &'static str) {
    let ui2 = Rc::clone(ui);
    call_async(
        ui,
        method,
        params,
        MUTATION_TIMEOUT,
        move |result| match result {
            Ok(_) => force_refresh(&ui2),
            Err(error) => {
                mark_request_error(&ui2, &error);
                set_status(&ui2, &format!("{failure}: {error}"));
                if error.is_transport() {
                    force_refresh(&ui2);
                }
            }
        },
    );
}

/// A small modal window in the dialogs' style, with its content box.
fn dialog_window(ui: &Ui, title: &str, width: i32) -> (gtk4::Window, gtk4::Box) {
    let dialog = gtk4::Window::builder()
        .title(title)
        .transient_for(&ui.window)
        .modal(true)
        .default_width(width)
        .build();
    let content = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
    content.set_margin_start(16);
    content.set_margin_end(16);
    content.set_margin_top(16);
    content.set_margin_bottom(16);
    dialog.set_child(Some(&content));
    let key = gtk4::EventControllerKey::new();
    let dialog2 = dialog.clone();
    key.connect_key_pressed(move |_, keyval, _, _| {
        if keyval == gtk4::gdk::Key::Escape {
            dialog2.close();
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    dialog.add_controller(key);
    (dialog, content)
}

/// The error line under a dialog's fields.
fn error_label() -> gtk4::Label {
    let error = gtk4::Label::new(None);
    error.add_css_class("error-text");
    error.set_xalign(0.0);
    error.set_wrap(true);
    error.set_visible(false);
    error
}

/// Cancel and the dialog's action, right-aligned.
fn dialog_actions(dialog: &gtk4::Window, action: &str, style: &str) -> (gtk4::Box, gtk4::Button) {
    let actions = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    actions.set_halign(gtk4::Align::End);
    let cancel = gtk4::Button::with_label(tr!("キャンセル", "Cancel"));
    cancel.set_height_request(28);
    cancel.set_width_request(80);
    let dialog2 = dialog.clone();
    cancel.connect_clicked(move |_| dialog2.close());
    let ok = gtk4::Button::with_label(action);
    ok.add_css_class(style);
    ok.set_height_request(28);
    ok.set_width_request(80);
    actions.append(&cancel);
    actions.append(&ok);
    (actions, ok)
}

/// Shows why a dialog's request failed under its fields. A request whose
/// result is unknown also refreshes the spaces, so the operator can check.
fn show_dialog_error(ui: &Rc<Ui>, error_label: &gtk4::Label, err: &ClientError) {
    mark_request_error(ui, err);
    let text = if matches!(err, ClientError::Disconnected | ClientError::QueueFull) {
        tr_format!("送信できませんでした。{err}", "Not sent: {err}")
    } else if err.is_transport() {
        force_refresh(ui);
        tr!(
            "結果が不明です。再試行する前にスペースを確認してください。",
            "The result is unknown; check the spaces before trying again."
        )
        .to_owned()
    } else {
        err.to_string()
    };
    error_label.set_text(&text);
    error_label.set_visible(true);
}

/// The command that brings an archived space back. It names the space by
/// id, which stays unique and needs no quoting, unlike a name.
fn unarchive_command(profile: &ConnectionProfile, space_id: &str) -> String {
    let profile = if profile.kind == ConnectionKind::Remote {
        format!("--profile {} ", shell_quote(&profile.name))
    } else {
        String::new()
    };
    format!("ryugu-cli {profile}space-unarchive --space {space_id}")
}

fn shell_quote(word: &str) -> String {
    if !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/'))
    {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

/// Asks before archiving `space`. The daemon refuses while the space has
/// work under way, and says so in the dialog.
fn confirm_archive(ui: &Rc<Ui>, space: &Value) {
    let Some(id) = space["space_id"].as_str().map(str::to_owned) else {
        return;
    };
    let name = space["name"].as_str().unwrap_or_default();
    let (dialog, content) = dialog_window(ui, tr!("スペースをアーカイブ", "Archive space"), 420);
    let text = gtk4::Label::new(Some(&tr_format!(
        "{name} を一覧から外し、定期実行を保留します。ワーカー、作業、会話は残ります。下のコマンドで復元できます。",
        "{name} leaves the rail and its schedules wait. Its workers, tasks \
         and chat are kept; this command brings it back:"
    )));
    text.set_xalign(0.0);
    text.set_wrap(true);
    text.set_max_width_chars(52);
    content.append(&text);
    let command = gtk4::Label::new(Some(&unarchive_command(&ui.profile.borrow(), &id)));
    command.set_xalign(0.0);
    command.set_selectable(true);
    command.set_wrap(true);
    command.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
    command.add_css_class("command-text");
    content.append(&command);
    let error = error_label();
    content.append(&error);
    let (actions, archive) =
        dialog_actions(&dialog, tr!("アーカイブ", "Archive"), "destructive-action");
    content.append(&actions);
    let ui2 = Rc::clone(ui);
    let dialog2 = dialog.clone();
    archive.connect_clicked(move |archive| {
        archive.set_sensitive(false);
        error.set_visible(false);
        let ui3 = Rc::clone(&ui2);
        let dialog3 = dialog2.clone();
        let error2 = error.clone();
        let archive2 = archive.clone();
        let id2 = id.clone();
        call_async(
            &ui2,
            "archive_space",
            json!({"space": id}),
            MUTATION_TIMEOUT,
            move |result| match result {
                Ok(_) => {
                    dialog3.close();
                    if ui3.state.borrow().space.as_deref() == Some(id2.as_str()) {
                        switch_space(&ui3, DEFAULT_SPACE);
                    } else {
                        force_refresh(&ui3);
                    }
                }
                Err(err) => {
                    archive2.set_sensitive(true);
                    show_dialog_error(&ui3, &error2, &err);
                }
            },
        );
    });
    dialog.present();
}

/// The spaces a worker can move to, opened from its ⋮ menu. Its tasks and
/// what it asked the operator go with it.
pub fn show_move_worker(ui: &Rc<Ui>, anchor: &gtk4::Button, worker_id: &str, title: &str) {
    let popover = gtk4::Popover::new();
    popover.set_parent(anchor);
    track_worker_popover(ui, &popover);
    let content = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
    content.set_margin_start(4);
    content.set_margin_end(4);
    content.set_margin_top(4);
    content.set_margin_bottom(4);
    content.set_width_request(220);
    let heading = gtk4::Label::new(Some(tr!("スペースへ移動", "MOVE TO SPACE")));
    heading.set_xalign(0.0);
    heading.add_css_class("pane-title");
    heading.set_margin_start(8);
    heading.set_margin_top(4);
    heading.set_margin_bottom(4);
    content.append(&heading);
    let current = ui.state.borrow().space.clone();
    for space in spaces_of(ui) {
        let Some(id) = space["space_id"].as_str().map(str::to_owned) else {
            continue;
        };
        if current.as_deref() == Some(id.as_str()) {
            continue;
        }
        let name = space["name"].as_str().unwrap_or_default().to_owned();
        let button = menu_button(&name);
        content.append(&button);
        let ui2 = Rc::clone(ui);
        let popover2 = popover.clone();
        let worker_id = worker_id.to_owned();
        let title = title.to_owned();
        button.connect_clicked(move |_| {
            popover2.popdown();
            move_worker(&ui2, &worker_id, &title, &id, &name);
        });
    }
    popover.set_child(Some(&content));
    popover.popup();
}

fn move_worker(ui: &Rc<Ui>, worker_id: &str, title: &str, space: &str, name: &str) {
    let ui2 = Rc::clone(ui);
    let worker = worker_id.to_owned();
    let done = tr_format!(
        "{title} を {name} に移動しました",
        "Moved {title} to {name}"
    );
    call_async(
        ui,
        "move_worker",
        json!({"worker_id": worker_id, "space": space}),
        MUTATION_TIMEOUT,
        move |result| match result {
            Ok(_) => {
                // The worker leaves this space's lists, and with it what
                // was selected of it.
                {
                    let mut st = ui2.state.borrow_mut();
                    let tasks = st.snapshot["tasks"].as_array().cloned().unwrap_or_default();
                    let of_worker = |task_id: &str| {
                        tasks
                            .iter()
                            .any(|t| t["task_id"] == task_id && t["worker_id"] == worker.as_str())
                    };
                    let request_of_worker = st.selected_request.as_deref().is_some_and(|id| {
                        st.snapshot["inbox"].as_array().is_some_and(|items| {
                            items.iter().any(|item| {
                                item["request_id"] == id
                                    && item["task_id"].as_str().is_some_and(of_worker)
                            })
                        })
                    });
                    if request_of_worker {
                        st.selected_request = None;
                    }
                    if st.selected_task.as_deref().is_some_and(of_worker) {
                        st.selected_task = None;
                    }
                    if st.selected_worker.as_deref() == Some(worker.as_str()) {
                        st.selected_worker = None;
                        st.selected_task = None;
                    }
                }
                update_detail(&ui2);
                set_status(&ui2, &done);
                force_refresh(&ui2);
            }
            Err(error) => {
                mark_request_error(&ui2, &error);
                set_status(
                    &ui2,
                    &tr_format!(
                        "ワーカーを移動できませんでした。{error}",
                        "Could not move the worker: {error}"
                    ),
                );
                if error.is_transport() {
                    force_refresh(&ui2);
                }
            }
        },
    );
}

/// Sends the newest manager reply of the shown space as read, once the
/// operator can see the bottom of its chat in the focused window.
pub fn mark_read_if_shown(ui: &Rc<Ui>) {
    if !ui.daily.chat_shown() || !ui.chat_scroll.is_mapped() {
        return;
    }
    if !ui.window.is_active() || !can_mutate(ui) {
        return;
    }
    // The lists, the chat among them, wait while a worker is being renamed
    // or its menu is open; the chat may not show the newest reply.
    {
        let st = ui.state.borrow();
        if st.editing_worker.is_some() || st.open_worker_popovers > 0 {
            return;
        }
    }
    if !chat_at_bottom(ui) {
        return;
    }
    let key = {
        let st = ui.state.borrow();
        let shown = &st.snapshot["space"];
        let Some(space) = st.space.clone() else {
            return;
        };
        // The chat shows another space until its snapshot arrives.
        if shown["space_id"].as_str() != Some(space.as_str()) || shown["unread"] != true {
            return;
        }
        let Some(message_id) = shown["last_reply_id"].as_i64() else {
            return;
        };
        let key = (space, message_id);
        if st.read_inflight.as_ref() == Some(&key) {
            return;
        }
        key
    };
    ui.state.borrow_mut().read_inflight = Some(key.clone());
    let ui2 = Rc::clone(ui);
    call_async(
        ui,
        "mark_space_read",
        json!({"space": key.0, "message_id": key.1}),
        MUTATION_TIMEOUT,
        move |result| match result {
            // The key stays: the snapshot that follows clears `unread`,
            // and until then the same mark is not sent again.
            Ok(_) => force_refresh(&ui2),
            Err(error) => {
                mark_request_error(&ui2, &error);
                // Like a seen mark: a rejected one is not repeated, a lost
                // one is sent again, and marking twice changes nothing.
                if error.is_transport() {
                    ui2.state.borrow_mut().read_inflight = None;
                }
            }
        },
    );
}

/// Colors a space can take, as the daemon names them; gray is the default
/// space's.
const COLORS: &[&str] = &[
    "blue", "teal", "green", "amber", "coral", "red", "pink", "purple",
];

fn field(label: &str, child: &impl IsA<gtk4::Widget>, hint: Option<&str>) -> gtk4::Box {
    let b = gtk4::Box::new(gtk4::Orientation::Vertical, 4);
    let title = gtk4::Label::new(Some(label));
    title.add_css_class("field-label");
    title.set_xalign(0.0);
    b.append(&title);
    b.append(child);
    if let Some(hint) = hint {
        let text = gtk4::Label::new(Some(hint));
        text.add_css_class("hint");
        text.set_xalign(0.0);
        text.set_wrap(true);
        b.append(&text);
    }
    b
}

fn text_of(space: &Value, key: &str) -> String {
    space[key].as_str().unwrap_or_default().to_owned()
}

/// The dialog behind the rail's + and a space's Edit…: a name, an icon
/// and a color, instructions for this space's manager, where its new work
/// goes by default, and how many of its tasks run at once. Editing sends
/// only what changed.
#[allow(clippy::too_many_lines)]
fn open_space_dialog(ui: &Rc<Ui>, editing: Option<&Value>) {
    let editing = editing.cloned();
    let (dialog, content) = dialog_window(
        ui,
        if editing.is_some() {
            tr!("スペースを編集", "Edit space")
        } else {
            tr!("スペースを追加", "Add space")
        },
        520,
    );
    let old = editing.clone().unwrap_or(Value::Null);

    let top = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
    let name = gtk4::Entry::new();
    let name_enter = name.clone();
    name.set_placeholder_text(Some("ryugu, infra, blog…"));
    name.set_text(&text_of(&old, "name"));
    name.set_hexpand(true);
    name.set_height_request(28);
    let name_field = field(tr!("名前", "Name"), &name, None);
    name_field.set_hexpand(true);
    top.append(&name_field);
    let icon = gtk4::Entry::new();
    icon.set_max_length(2);
    icon.set_width_chars(3);
    icon.set_height_request(28);
    icon.set_text(&text_of(&old, "icon"));
    icon.set_placeholder_text(Some("Aa"));
    icon.set_tooltip_text(Some(if editing.is_some() {
        tr!(
            "1〜2文字。空欄で現在のアイコンを維持します。",
            "One or two characters; empty keeps the icon it has."
        )
    } else {
        tr!(
            "1〜2文字。空欄で名前の先頭文字を使います。",
            "One or two characters; empty takes the name's first letter."
        )
    }));
    let icon_field = field(tr!("アイコン", "Icon"), &icon, None);
    icon_field.set_valign(gtk4::Align::End);
    top.append(&icon_field);
    // A new space takes the first color no space has yet, so it stands
    // apart; gray, the default space's, is offered only to a gray space.
    let taken: Vec<String> = spaces_of(ui)
        .iter()
        .filter_map(|space| space["color"].as_str().map(str::to_owned))
        .collect();
    let chosen = match old["color"].as_str() {
        Some(color) => color.to_owned(),
        None => (*COLORS
            .iter()
            .find(|color| !taken.iter().any(|t| t == *color))
            .unwrap_or(&COLORS[0]))
        .to_owned(),
    };
    let mut colors: Vec<&str> = COLORS.to_vec();
    if chosen == "gray" {
        colors.insert(0, "gray");
    }
    let swatches = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    let mut group: Option<gtk4::ToggleButton> = None;
    let mut buttons = Vec::new();
    for color in colors {
        let swatch = gtk4::ToggleButton::new();
        swatch.add_css_class("space-swatch");
        swatch.add_css_class(&format!("space-{color}"));
        swatch.set_size_request(24, 24);
        swatch.set_valign(gtk4::Align::Center);
        swatch.set_tooltip_text(Some(color));
        swatch.update_property(&[gtk4::accessible::Property::Label(color)]);
        swatch.set_group(group.as_ref());
        swatch.set_active(color == chosen);
        if group.is_none() {
            group = Some(swatch.clone());
        }
        swatches.append(&swatch);
        buttons.push((color.to_owned(), swatch));
    }
    let color_field = field(tr!("色", "Color"), &swatches, None);
    color_field.set_valign(gtk4::Align::End);
    top.append(&color_field);
    content.append(&top);

    let instructions = gtk4::TextView::new();
    instructions.set_wrap_mode(gtk4::WrapMode::WordChar);
    instructions.set_top_margin(6);
    instructions.set_bottom_margin(6);
    instructions.set_left_margin(8);
    instructions.set_right_margin(8);
    instructions
        .buffer()
        .set_text(&text_of(&old, "instructions"));
    let instructions_scroll = gtk4::ScrolledWindow::new();
    instructions_scroll.set_child(Some(&instructions));
    instructions_scroll.set_height_request(64);
    instructions_scroll.add_css_class("text-area");
    content.append(&field(
        tr!("Chief への指示", "Instructions for Chief"),
        &instructions_scroll,
        Some(tr!(
            "このスペースの Chief だけが参照します。",
            "Chief uses these instructions only in this space."
        )),
    ));

    let (hosts, roots) = {
        let st = ui.state.borrow();
        let roots: Vec<String> = st.snapshot["diagnostics"]["allowed_roots"]
            .as_array()
            .map_or_else(Vec::new, |roots| {
                roots
                    .iter()
                    .filter_map(|r| r.as_str().map(str::to_owned))
                    .collect()
            });
        let mut hosts = if st.placement_hosts.is_empty() {
            vec!["local".to_owned()]
        } else {
            st.placement_hosts.clone()
        };
        // A host the space keeps stays offered, so saving keeps it.
        if let Some(host) = old["default_host"].as_str()
            && !hosts.iter().any(|h| h == host)
        {
            hosts.push(host.to_owned());
        }
        (hosts, roots)
    };
    let old_host = old["default_host"].as_str().unwrap_or("local").to_owned();
    let lower = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
    lower.set_homogeneous(true);
    let repo = gtk4::Entry::new();
    repo.set_placeholder_text(Some(tr!("任意", "Optional")));
    repo.set_text(&text_of(&old, "default_repo_path"));
    repo.set_height_request(28);
    let roots_hint = if roots.is_empty() {
        tr!(
            "デーモン側の任意のディレクトリ",
            "Any directory on the daemon's machine."
        )
        .to_owned()
    } else {
        tr_format!("{} の配下", "Inside {}", roots.join(", "))
    };
    let host_hint = move |host: Option<&str>| match host {
        Some("local") | None => roots_hint.clone(),
        Some(name) => tr_format!(
            "{name} の許可されたディレクトリ配下のパス",
            "A path on {name}, inside the roots that host allows."
        ),
    };
    let repo_field = field(
        tr!("既定のリポジトリ", "Default repository"),
        &repo,
        Some(&host_hint(Some(old_host.as_str()))),
    );
    let repo_hint = repo_field.last_child().and_downcast::<gtk4::Label>();
    lower.append(&repo_field);
    let labels: Vec<String> = hosts.iter().map(|h| placement_label(h)).collect();
    let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    let host = gtk4::DropDown::from_strings(&label_refs);
    host.set_height_request(28);
    if let Some(index) = hosts.iter().position(|h| *h == old_host) {
        host.set_selected(u32::try_from(index).unwrap_or(0));
    }
    if let Some(repo_hint) = repo_hint {
        let hosts = hosts.clone();
        host.connect_selected_notify(move |host| {
            repo_hint.set_text(&host_hint(
                hosts.get(host.selected() as usize).map(String::as_str),
            ));
        });
    }
    let host_field = field(tr!("既定の実行先", "Default placement"), &host, None);
    host_field.set_valign(gtk4::Align::Start);
    lower.append(&host_field);
    content.append(&lower);

    let old_cap = old["worker_cap"].as_i64().unwrap_or(0);
    let cap = gtk4::SpinButton::with_range(0.0, 64.0, 1.0);
    #[allow(clippy::cast_precision_loss)]
    cap.set_value(old_cap as f64);
    cap.set_height_request(28);
    cap.set_halign(gtk4::Align::Start);
    content.append(&field(
        tr!("同時実行数", "Tasks at once"),
        &cap,
        Some(tr!(
            "このスペースの同時実行上限。0 で個別の制限を解除します。",
            "How many of this space's tasks run together; 0 sets no limit of its own."
        )),
    ));

    let error = error_label();
    content.append(&error);
    let (actions, ok) = dialog_actions(
        &dialog,
        if editing.is_some() {
            tr!("保存", "Save")
        } else {
            tr!("作成", "Create")
        },
        "suggested-action",
    );
    content.append(&actions);

    let ui2 = Rc::clone(ui);
    let dialog2 = dialog.clone();
    let submit = move |ok: &gtk4::Button| {
        let space_name = name.text().trim().to_owned();
        if space_name.is_empty() {
            error.set_text(tr!(
                "スペースの名前を入力してください。",
                "A space needs a name."
            ));
            error.set_visible(true);
            return;
        }
        let buffer = instructions.buffer();
        let text = buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), false)
            .trim()
            .to_owned();
        let host_name = hosts
            .get(host.selected() as usize)
            .map_or("local", String::as_str);
        let repo_path = repo.text().trim().to_owned();
        let icon_text = icon.text().trim().to_owned();
        let color = buttons
            .iter()
            .find(|(_, b)| b.is_active())
            .map(|(color, _)| color.clone());
        // Takes a number still being typed.
        cap.update();
        let cap_value = i64::from(cap.value_as_int());
        let mut params = json!({});
        let mut put = |key: &str, value: Value| params[key] = value;
        // The fields are trimmed, so the saved values are too before they
        // are compared; a value saved with spaces is otherwise sent back on
        // every save.
        let changed = |key: &str, now: &str| editing.is_none() || text_of(&old, key).trim() != now;
        if changed("name", &space_name) {
            put("name", json!(space_name));
        }
        // An empty icon takes the name's first letter when the space is
        // made, and keeps the one it has when it is edited.
        if !icon_text.is_empty() && changed("icon", &icon_text) {
            put("icon", json!(icon_text));
        }
        if let Some(color) = color
            && changed("color", &color)
        {
            put("color", json!(color));
        }
        if changed("instructions", &text) {
            put("instructions", json!(text));
        }
        if editing.is_none() || host_name != old_host {
            put("default_host", json!(host_name));
        }
        // An empty repository clears the space's one; a new space without
        // one names none.
        if (editing.is_none() && !repo_path.is_empty())
            || (editing.is_some() && changed("default_repo_path", &repo_path))
        {
            put("default_repo_path", json!(repo_path));
        }
        // 0 is no limit of its own, which the daemon takes as null.
        if (editing.is_none() && cap_value > 0) || (editing.is_some() && cap_value != old_cap) {
            put(
                "worker_cap",
                if cap_value > 0 {
                    json!(cap_value)
                } else {
                    Value::Null
                },
            );
        }
        let method = if let Some(space) = &editing {
            if params.as_object().is_some_and(serde_json::Map::is_empty) {
                dialog2.close();
                return;
            }
            params["space"] = space["space_id"].clone();
            "update_space"
        } else {
            "create_space"
        };
        ok.set_sensitive(false);
        error.set_visible(false);
        let ui3 = Rc::clone(&ui2);
        let dialog3 = dialog2.clone();
        let error2 = error.clone();
        let ok2 = ok.clone();
        let created = editing.is_none();
        call_async(
            &ui2,
            method,
            params,
            SPACE_SAVE_TIMEOUT,
            move |result| match result {
                Ok(space) => {
                    dialog3.close();
                    match space["space_id"].as_str() {
                        Some(id) if created => switch_space(&ui3, id),
                        _ => force_refresh(&ui3),
                    }
                }
                Err(err) => {
                    ok2.set_sensitive(true);
                    show_dialog_error(&ui3, &error2, &err);
                }
            },
        );
    };
    let submit = Rc::new(submit);
    let submit2 = Rc::clone(&submit);
    ok.connect_clicked(move |button| submit2(button));
    let ok2 = ok.clone();
    name_enter.connect_activate(move |_| {
        if ok2.is_sensitive() {
            submit(&ok2);
        }
    });
    dialog.present();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(name: &str, kind: ConnectionKind) -> ConnectionProfile {
        ConnectionProfile {
            name: name.to_owned(),
            display_name: name.to_owned(),
            kind,
            ssh_host: None,
            remote_socket: None,
            token_file: None,
            expected_daemon_id: None,
        }
    }

    #[test]
    fn the_unarchive_command_names_the_space_and_a_remote_profile() {
        assert_eq!(
            unarchive_command(&profile("local", ConnectionKind::Local), "space_ab12"),
            "ryugu-cli space-unarchive --space space_ab12"
        );
        assert_eq!(
            unarchive_command(
                &profile("it's $(home)", ConnectionKind::Remote),
                "space_ab12"
            ),
            "ryugu-cli --profile 'it'\\''s $(home)' space-unarchive --space space_ab12"
        );
    }
}
