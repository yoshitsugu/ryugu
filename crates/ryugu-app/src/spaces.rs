//! Spaces in the window: the rail on the left that switches between them,
//! the menu that does the same from MANAGER's title while the rail is
//! hidden, and the dialog that adds one. A space is a slice of the daemon's
//! data, so switching only asks the next snapshot for another space; the
//! window keeps its widgets.

use super::{
    ClientError, MUTATION_TIMEOUT, Rc, Ui, Value, attention, call_async, can_mutate, clear_list,
    current_settings, force_refresh, gio, glib, json, mark_request_error, open_settings,
    placement_label, set_status, update_detail, update_settings,
};
use gtk4::prelude::*;

/// Saving a space can check a remote repository over SSH, which the daemon
/// gives 30 seconds; the CLI waits as long.
const SPACE_SAVE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(40);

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
pub fn connect(ui: &Rc<Ui>, app: &libadwaita::Application, settings_btn: &gtk4::Button) {
    {
        let ui2 = Rc::clone(ui);
        let anchor = settings_btn.clone();
        settings_btn.connect_clicked(move |_| show_settings_menu(&ui2, &anchor));
    }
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
    let adj = ui.chat_scroll.vadjustment();
    adj.value() + adj.page_size() >= adj.upper() - 1.0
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
    update_detail(ui);
    set_status(ui, "That space no longer exists; showing the default space");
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

fn show_title(ui: &Ui, snap: &Value) {
    let space = &snap["space"];
    let Some(name) = space["name"].as_str() else {
        set_title_text(ui, "MANAGER", false);
        ui.chat_title.set_tooltip_text(None);
        ui.chat_title.set_sensitive(false);
        ui.chat_meta.set_visible(false);
        return;
    };
    set_title_text(ui, &format!("MANAGER · {name}"), true);
    ui.chat_title.set_sensitive(true);
    ui.chat_title
        .set_tooltip_text(Some("Switch or add spaces (Ctrl+1–9)"));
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
        attention::RailMark::NeedsYou(n) => format!("{n} need you"),
        attention::RailMark::Unseen => "something new".to_owned(),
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
        button.add_css_class("space-btn");
        button.add_css_class(&format!(
            "space-{}",
            space["color"].as_str().unwrap_or("gray")
        ));
        let mark = mark_text(space);
        let mut tip = name.to_owned();
        if !mark.is_empty() {
            tip = format!("{tip} · {mark}");
        }
        if index < 9 {
            tip = format!("{tip}\nCtrl+{}", index + 1);
        }
        button.set_tooltip_text(Some(&tip));
        button.update_property(&[gtk4::accessible::Property::Label(&format!(
            "{name}{}{}",
            if selected { ", shown" } else { "" },
            if mark.is_empty() {
                String::new()
            } else {
                format!(", {mark}")
            }
        ))]);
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
    add.set_tooltip_text(Some("Add a space"));
    add.update_property(&[gtk4::accessible::Property::Label("Add a space")]);
    let ui2 = Rc::clone(ui);
    add.connect_clicked(move |_| open_add_space(&ui2));
    ui.rail_box.append(&rail_item(&add, false).0);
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
    {
        let mut st = ui.state.borrow_mut();
        st.rebuilding = true;
        st.last_json.clear();
        st.last_chat = Value::Null;
        st.last_rail.clear();
        // A send that asked to follow the chat was in the space left.
        ui.follow_chat.replace(false);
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
    ui.detail.set_text("Select an item");
    ui.state.borrow_mut().rebuilding = false;
}

/// Shows another space: keeps what this one showed, empties the panes and
/// asks the daemon for the other one.
fn switch_space(ui: &Rc<Ui>, id: &str) {
    let leaving = ui.state.borrow().space.clone();
    if leaving.as_deref() == Some(id) {
        return;
    }
    let shown_at = if chat_at_bottom(ui) {
        ChatAt::Bottom
    } else {
        ChatAt::Offset(ui.chat_scroll.vadjustment().value())
    };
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
                draft: ui.chat_entry.text().to_string(),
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
        None => set_status(ui, "No other space waits on you"),
    }
}

fn set_show_spaces(ui: &Rc<Ui>, show: bool) {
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

fn popover_box(anchor: &impl IsA<gtk4::Widget>) -> (gtk4::Popover, gtk4::Box) {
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

/// The ⚙ menu: the rail's switch and the settings dialog.
fn show_settings_menu(ui: &Rc<Ui>, anchor: &gtk4::Button) {
    let (popover, content) = popover_box(anchor);
    let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    let check = gtk4::CheckButton::with_label("Show spaces");
    check.set_active(current_settings().show_spaces);
    check.set_hexpand(true);
    let keys = gtk4::Label::new(Some("Ctrl+Shift+S"));
    keys.add_css_class("hint");
    row.append(&check);
    row.append(&keys);
    row.set_margin_start(8);
    row.set_margin_end(8);
    row.set_height_request(28);
    content.append(&row);
    let ui2 = Rc::clone(ui);
    check.connect_toggled(move |check| set_show_spaces(&ui2, check.is_active()));
    content.append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));
    let settings = menu_button("Settings…");
    content.append(&settings);
    let window = ui.window.clone();
    let popover2 = popover.clone();
    settings.connect_clicked(move |_| {
        popover2.popdown();
        open_settings(&window);
    });
    popover.popup();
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
    let add = menu_button("+ Add space…");
    content.append(&add);
    let ui2 = Rc::clone(ui);
    let popover2 = popover.clone();
    add.connect_clicked(move |_| {
        popover2.popdown();
        open_add_space(&ui2);
    });
    popover.popup();
}

/// Sends the newest manager reply of the shown space as read, once the
/// operator can see the bottom of its chat in the focused window.
pub fn mark_read_if_shown(ui: &Rc<Ui>) {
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

/// The dialog behind the rail's +: a name, a color, instructions for this
/// space's manager, and where its new work goes by default.
fn open_add_space(ui: &Rc<Ui>) {
    let dialog = gtk4::Window::builder()
        .title("Add space")
        .transient_for(&ui.window)
        .modal(true)
        .default_width(520)
        .build();
    let content = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
    content.set_margin_start(16);
    content.set_margin_end(16);
    content.set_margin_top(16);
    content.set_margin_bottom(16);

    let top = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
    let name = gtk4::Entry::new();
    let name_enter = name.clone();
    name.set_placeholder_text(Some("ryugu, infra, blog…"));
    name.set_hexpand(true);
    name.set_height_request(28);
    let name_field = field("Name", &name, None);
    name_field.set_hexpand(true);
    top.append(&name_field);
    // The first color no space has yet, so a new space stands apart.
    let taken: Vec<String> = spaces_of(ui)
        .iter()
        .filter_map(|space| space["color"].as_str().map(str::to_owned))
        .collect();
    let fresh = COLORS
        .iter()
        .find(|color| !taken.iter().any(|t| t == *color))
        .unwrap_or(&COLORS[0]);
    let swatches = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
    let mut group: Option<gtk4::ToggleButton> = None;
    let mut buttons = Vec::new();
    for color in COLORS {
        let swatch = gtk4::ToggleButton::new();
        swatch.add_css_class("space-swatch");
        swatch.add_css_class(&format!("space-{color}"));
        swatch.set_size_request(24, 24);
        swatch.set_valign(gtk4::Align::Center);
        swatch.set_tooltip_text(Some(color));
        swatch.update_property(&[gtk4::accessible::Property::Label(color)]);
        swatch.set_group(group.as_ref());
        swatch.set_active(color == fresh);
        if group.is_none() {
            group = Some(swatch.clone());
        }
        swatches.append(&swatch);
        buttons.push(((*color).to_owned(), swatch));
    }
    let colors = field("Color", &swatches, None);
    colors.set_valign(gtk4::Align::End);
    top.append(&colors);
    content.append(&top);

    let instructions = gtk4::TextView::new();
    instructions.set_wrap_mode(gtk4::WrapMode::WordChar);
    instructions.set_top_margin(6);
    instructions.set_bottom_margin(6);
    instructions.set_left_margin(8);
    instructions.set_right_margin(8);
    let instructions_scroll = gtk4::ScrolledWindow::new();
    instructions_scroll.set_child(Some(&instructions));
    instructions_scroll.set_height_request(64);
    instructions_scroll.add_css_class("text-area");
    content.append(&field(
        "Instructions for the manager",
        &instructions_scroll,
        Some("Only this space's manager reads them."),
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
        let hosts = if st.placement_hosts.is_empty() {
            vec!["local".to_owned()]
        } else {
            st.placement_hosts.clone()
        };
        (hosts, roots)
    };
    let lower = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
    lower.set_homogeneous(true);
    let repo = gtk4::Entry::new();
    repo.set_placeholder_text(Some("Optional"));
    repo.set_height_request(28);
    let roots_hint = if roots.is_empty() {
        "Any directory on the daemon's machine.".to_owned()
    } else {
        format!("Inside {}", roots.join(", "))
    };
    let repo_field = field("Default repository", &repo, Some(&roots_hint));
    let repo_hint = repo_field.last_child().and_downcast::<gtk4::Label>();
    lower.append(&repo_field);
    let labels: Vec<String> = hosts.iter().map(|h| placement_label(h)).collect();
    let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    let host = gtk4::DropDown::from_strings(&label_refs);
    host.set_height_request(28);
    if let Some(repo_hint) = repo_hint {
        let hosts = hosts.clone();
        host.connect_selected_notify(move |host| {
            match hosts.get(host.selected() as usize).map(String::as_str) {
                Some("local") | None => repo_hint.set_text(&roots_hint),
                Some(name) => repo_hint.set_text(&format!(
                    "A path on {name}, inside the roots that host allows."
                )),
            }
        });
    }
    let host_field = field("Default placement", &host, None);
    host_field.set_valign(gtk4::Align::Start);
    lower.append(&host_field);
    content.append(&lower);

    let error = gtk4::Label::new(None);
    error.add_css_class("error-text");
    error.set_xalign(0.0);
    error.set_wrap(true);
    error.set_visible(false);
    content.append(&error);

    let actions = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    actions.set_halign(gtk4::Align::End);
    let cancel = gtk4::Button::with_label("Cancel");
    cancel.set_height_request(28);
    cancel.set_width_request(80);
    let create = gtk4::Button::with_label("Create");
    create.add_css_class("suggested-action");
    create.set_height_request(28);
    create.set_width_request(80);
    actions.append(&cancel);
    actions.append(&create);
    content.append(&actions);
    dialog.set_child(Some(&content));

    let dialog2 = dialog.clone();
    cancel.connect_clicked(move |_| dialog2.close());
    let ui2 = Rc::clone(ui);
    let dialog2 = dialog.clone();
    let submit = move |create: &gtk4::Button| {
        let space_name = name.text().trim().to_owned();
        if space_name.is_empty() {
            error.set_text("A space needs a name.");
            error.set_visible(true);
            return;
        }
        let buffer = instructions.buffer();
        let text = buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), false)
            .trim()
            .to_owned();
        let mut params = json!({
            "name": space_name,
            "instructions": text,
            "default_host": hosts
                .get(host.selected() as usize)
                .map_or("local", String::as_str),
        });
        let repo_path = repo.text().trim().to_owned();
        if !repo_path.is_empty() {
            params["default_repo_path"] = json!(repo_path);
        }
        if let Some((color, _)) = buttons.iter().find(|(_, b)| b.is_active()) {
            params["color"] = json!(color);
        }
        create.set_sensitive(false);
        error.set_visible(false);
        let ui3 = Rc::clone(&ui2);
        let dialog3 = dialog2.clone();
        let error2 = error.clone();
        let create2 = create.clone();
        call_async(
            &ui2,
            "create_space",
            params,
            SPACE_SAVE_TIMEOUT,
            move |result| match result {
                Ok(space) => {
                    dialog3.close();
                    if let Some(id) = space["space_id"].as_str() {
                        switch_space(&ui3, id);
                    }
                }
                Err(err) => {
                    mark_request_error(&ui3, &err);
                    create2.set_sensitive(true);
                    let text = if matches!(err, ClientError::Disconnected | ClientError::QueueFull)
                    {
                        format!("Not sent: {err}")
                    } else if err.is_transport() {
                        force_refresh(&ui3);
                        "The result is unknown; check the spaces before trying again.".to_owned()
                    } else {
                        err.to_string()
                    };
                    error2.set_text(&text);
                    error2.set_visible(true);
                }
            },
        );
    };
    let submit = Rc::new(submit);
    let submit2 = Rc::clone(&submit);
    create.connect_clicked(move |button| submit2(button));
    let create2 = create.clone();
    name_enter.connect_activate(move |_| {
        if create2.is_sensitive() {
            submit(&create2);
        }
    });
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
    dialog.present();
}
