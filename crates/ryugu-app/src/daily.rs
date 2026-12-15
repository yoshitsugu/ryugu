//! Main workspace. Lists, inspector tabs and chat share one space snapshot.
//! Buttons bind the revision that was displayed, even while polling.
mod briefing;
mod card;
mod evidence;
mod layout;
mod report;
pub(super) mod resize;
use super::{
    MUTATION_TIMEOUT, Rc, RefCell, Ui, Value, adw, attention, call_async, force_refresh, glib,
    json, mark_request_error, now_unix, select_row, select_task, set_status, spaces, update_detail,
};
use adw::prelude::BreakpointBinExt;
use gtk4::prelude::*;
use gtk4::{Box as Panel, Orientation::Vertical};

const PAGES: [&str; 4] = ["今日", "作業状況", "レビュー", "引き継ぎ"];
pub(super) struct Daily {
    pub root: adw::BreakpointBin,
    split: adw::OverlaySplitView,
    manager: gtk4::ToggleButton,
    index_stack: gtk4::Stack,
    detail_stack: gtk4::Stack,
    list_title: gtk4::Label,
    pub todo: gtk4::Button,
    nav: Panel,
    list: Panel,
    detail: Panel,
    page: std::cell::Cell<usize>,
    selections: [RefCell<String>; 4],
    rendered: RefCell<Value>,
    detail_key: RefCell<Value>,
    pending: std::cell::Cell<bool>,
    drafts: RefCell<std::collections::HashMap<String, String>>,
    choices: RefCell<Vec<gtk4::Button>>,
    order: RefCell<Vec<String>>,
    place: std::cell::Cell<usize>,
}
fn panel(parent: &Panel, role: &str, width: i32) -> (Panel, gtk4::ScrolledWindow) {
    let content = Panel::new(Vertical, if width == 0 { 10 } else { 0 });
    content.add_css_class(role);
    let scroll = gtk4::ScrolledWindow::builder()
        .child(&content)
        .width_request(width)
        .hexpand(width == 0)
        .vexpand(true)
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .build();
    scroll.add_css_class(role);
    parent.append(&scroll);
    (content, scroll)
}
fn empty(p: &Panel) {
    while let Some(child) = p.first_child() {
        p.remove(&child);
    }
}
impl Daily {
    pub fn new(
        header: &adw::HeaderBar,
        chat: &Panel,
        operations: &Panel,
        inspector: &Panel,
    ) -> Self {
        let row = Panel::new(gtk4::Orientation::Horizontal, 0);
        row.add_css_class("daily");
        let split = adw::OverlaySplitView::builder()
            .show_sidebar(false)
            .content(&row)
            .sidebar_position(gtk4::PackType::End)
            .sidebar_width_unit(adw::LengthUnit::Px)
            .min_sidebar_width(resize::MIN)
            .max_sidebar_width(super::current_settings().chat_width)
            .sidebar_width_fraction(0.94)
            .build();
        let chat_panel = Panel::new(gtk4::Orientation::Horizontal, 0);
        resize::install(&split, &chat_panel);
        chat.set_hexpand(true);
        chat_panel.append(chat);
        split.set_sidebar(Some(&chat_panel));
        row.set_width_request(715);
        let responsive = adw::BreakpointBin::new();
        responsive.set_size_request(620, 320);
        responsive.set_child(Some(&split));
        let sidebar = Panel::new(Vertical, 0);
        sidebar.add_css_class("daily-nav");
        row.append(&sidebar);
        let manager = gtk4::ToggleButton::with_label("Manager と会話");
        manager.set_tooltip_text(Some("Manager と会話　Alt+M"));
        manager.add_css_class("chat-start");
        sidebar.append(&manager);
        let (nav, _) = panel(&sidebar, "daily-nav", 174);
        row.append(&gtk4::Separator::new(Vertical));
        let column = Panel::new(Vertical, 0);
        column.add_css_class("daily-index");
        column.set_hexpand(false);
        let index_stack = gtk4::Stack::builder()
            .hhomogeneous(false)
            .hexpand(false)
            .build();
        index_stack.add_named(&column, Some("list"));
        index_stack.add_named(operations, Some("operations"));
        row.append(&index_stack);
        let top = Panel::new(gtk4::Orientation::Horizontal, 6);
        top.add_css_class("daily-bar");
        let list_title = gtk4::Label::new(None);
        list_title.set_xalign(0.);
        list_title.set_hexpand(true);
        list_title.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        list_title.add_css_class("heading");
        top.append(&list_title);
        let todo = gtk4::Button::with_label("＋ TODOを追加");
        todo.add_css_class("todo-add");
        todo.set_sensitive(false);
        todo.set_tooltip_text(Some("ワーカーを起動せずに自分の作業を追加　Ctrl+N"));
        top.append(&todo);
        column.append(&top);
        let (list, index) = panel(&column, "daily-index", 392);
        row.append(&gtk4::Separator::new(Vertical));
        let detail_stack = gtk4::Stack::builder()
            .hhomogeneous(false)
            .vhomogeneous(false)
            .hexpand(true)
            .vexpand(true)
            .build();
        row.append(&detail_stack);
        let overview = Panel::new(Vertical, 0);
        let (detail, _) = panel(&overview, "daily-content", 0);
        detail_stack.add_named(&overview, Some("overview"));
        let tools = Panel::new(Vertical, 0);
        let back = gtk4::Button::with_label("← 概要へ戻る");
        back.set_halign(gtk4::Align::Start);
        back.add_css_class("flat");
        let weak_index = index_stack.downgrade();
        let weak = detail_stack.downgrade();
        back.connect_clicked(move |_| {
            if let Some(stack) = weak.upgrade() {
                stack.set_visible_child_name("overview");
                if let Some(list) = weak_index.upgrade() {
                    list.set_visible_child_name("list");
                }
            }
        });
        tools.append(&back);
        tools.append(inspector);
        detail_stack.add_named(&tools, Some("tools"));
        let compact = index.clone();
        split.connect_show_sidebar_notify(move |view| {
            if !view.is_collapsed() {
                compact.set_width_request(if view.shows_sidebar() { 284 } else { 392 });
            }
        });
        let narrow = adw::Breakpoint::new(
            adw::BreakpointCondition::parse("max-width: 1220px").expect("width breakpoint"),
        );
        narrow.add_setter(&row, "width-request", Some(&(-1i32).to_value()));
        narrow.add_setter(&split, "collapsed", Some(&true.to_value()));
        narrow.add_setter(&index, "width-request", Some(&300i32.to_value()));
        responsive.add_breakpoint(narrow);
        let small = adw::Breakpoint::new(
            adw::BreakpointCondition::parse("max-width: 900px").expect("compact breakpoint"),
        );
        small.add_setter(&row, "width-request", Some(&(-1i32).to_value()));
        small.add_setter(&split, "collapsed", Some(&true.to_value()));
        small.add_setter(&sidebar, "visible", Some(&false.to_value()));
        let pages = gtk4::MenuButton::builder()
            .icon_name("view-list-symbolic")
            .visible(false)
            .tooltip_text("ページを移動")
            .build();
        let menu = gtk4::gio::Menu::new();
        for (i, name) in PAGES.iter().enumerate() {
            menu.append(Some(name), Some(&format!("win.daily-{}", i + 1)));
        }
        menu.append(Some("ワーカーとキュー"), Some("win.operations"));
        menu.append(Some("Manager と会話"), Some("win.daily-m"));
        pages.set_menu_model(Some(&menu));
        header.pack_start(&pages);
        small.add_setter(&pages, "visible", Some(&true.to_value()));
        small.add_setter(&index, "width-request", Some(&228i32.to_value()));
        responsive.add_breakpoint(small);
        responsive.set_hexpand(true);
        responsive.set_vexpand(true);
        split
            .bind_property("show-sidebar", &manager, "active")
            .bidirectional()
            .sync_create()
            .build();

        Self {
            root: responsive,
            manager,
            index_stack,
            detail_stack,
            split,
            list_title,
            todo,
            nav,
            list,
            detail,
            page: std::cell::Cell::default(),
            selections: std::array::from_fn(|_| RefCell::default()),
            rendered: RefCell::default(),
            detail_key: RefCell::default(),
            pending: std::cell::Cell::new(false),
            drafts: RefCell::default(),
            choices: RefCell::default(),
            order: RefCell::default(),
            place: std::cell::Cell::default(),
        }
    }
    fn selected(&self) -> &RefCell<String> {
        &self.selections[self.page.get()]
    }
    pub fn show_tools(&self) {
        self.detail_stack.set_visible_child_name("tools");
    }
    pub fn tools_visible(&self) -> bool {
        self.detail_stack.visible_child_name().as_deref() == Some("tools")
    }
    fn overview(&self) {
        self.index_stack.set_visible_child_name("list");
        self.detail_stack.set_visible_child_name("overview");
    }
    fn operations(&self) {
        self.index_stack.set_visible_child_name("operations");
        self.show_tools();
    }
    pub fn set_manager(&self, provider: Option<crate::provider::Provider>) {
        let row = Panel::new(gtk4::Orientation::Horizontal, 7);
        if let Some(agent) = provider
            && let Some(icon) = agent.icon()
        {
            let image = agent.image(&icon);
            image.set_pixel_size(16);
            row.append(&image);
        }
        row.append(&gtk4::Label::new(Some("Manager と会話")));
        self.manager.set_child(Some(&row));
    }
    pub fn chat_shown(&self) -> bool {
        self.split.shows_sidebar()
    }
    fn show_chat(&self) {
        self.split.set_show_sidebar(true);
    }
    pub fn clear(&self) {
        self.overview();
        for p in [&self.nav, &self.list, &self.detail] {
            empty(p);
        }
        for selected in &self.selections {
            selected.borrow_mut().clear();
        }
        self.rendered.replace(Value::Null);
        self.detail_key.replace(Value::Null);
        self.pending.set(false);
        self.detail.set_sensitive(true);
        self.drafts.borrow_mut().clear();
        self.choices.borrow_mut().clear();
        self.order.borrow_mut().clear();
        self.place.set(0);
    }
}
pub fn connect(ui: &Rc<Ui>, app: &adw::Application) {
    let weak = Rc::downgrade(ui);
    ui.daily
        .index_stack
        .connect_visible_child_name_notify(move |_| {
            let weak = weak.clone();
            glib::idle_add_local_once(move || {
                if let Some(ui) = weak.upgrade() {
                    refresh(&ui);
                }
            });
        });
    let weak = Rc::downgrade(ui);
    ui.daily.split.connect_show_sidebar_notify(move |split| {
        if split.shows_sidebar()
            && let Some(ui) = weak.upgrade()
        {
            ui.chat_entry.grab_focus();
        }
    });
    for (index, key) in ["1", "2", "3", "4", "m"].iter().enumerate() {
        let name = format!("daily-{key}");
        let action = gtk4::gio::SimpleAction::new(&name, None);
        let weak = Rc::downgrade(ui);
        action.connect_activate(move |_, _| {
            let Some(ui) = weak.upgrade() else { return };
            let d = &ui.daily;

            if index < PAGES.len() {
                d.overview();
                d.page.set(index);

                refresh(&ui);
            } else {
                d.show_chat();
                ui.chat_entry.grab_focus();
            }
        });
        ui.window.add_action(&action);
        app.set_accels_for_action(&format!("win.{name}"), &[&format!("<Alt>{key}")]);
    }
    for (name, key, forward) in [
        ("daily-next", "<Alt>Down", true),
        ("daily-previous", "<Alt>Up", false),
    ] {
        let step = gtk4::gio::SimpleAction::new(name, None);
        let weak = Rc::downgrade(ui);
        step.connect_activate(move |_, _| {
            if let Some(ui) = weak.upgrade() {
                select_neighbor(&ui, forward);
            }
        });
        ui.window.add_action(&step);
        app.set_accels_for_action(&format!("win.{name}"), &[key]);
    }
    // A letter only moves the focus. Enter is still needed to answer, so a
    // stray key never submits anything.
    let letters = gtk4::EventControllerKey::new();
    let weak = Rc::downgrade(ui);
    letters.connect_key_pressed(move |_, key, _, state| {
        let Some(ui) = weak.upgrade() else {
            return glib::Propagation::Proceed;
        };
        let typing = gtk4::prelude::GtkWindowExt::focus(&ui.window)
            .is_some_and(|f| f.is::<gtk4::Text>() || f.is::<gtk4::TextView>());
        let modified = state.intersects(
            gtk4::gdk::ModifierType::CONTROL_MASK
                | gtk4::gdk::ModifierType::ALT_MASK
                | gtk4::gdk::ModifierType::SUPER_MASK,
        );
        let index = key
            .to_unicode()
            .and_then(|c| "abcd".find(c.to_ascii_lowercase()));
        if !typing
            && !modified
            && !ui.daily.tools_visible()
            && let Some(choice) = index.and_then(|i| ui.daily.choices.borrow().get(i).cloned())
        {
            choice.grab_focus();
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    ui.window.add_controller(letters);
    let weak = Rc::downgrade(ui);
    let add = gtk4::gio::SimpleAction::new("new-todo", None);
    add.connect_activate(move |_, _| {
        if let Some(ui) = weak.upgrade()
            && ui.daily.todo.is_sensitive()
        {
            ui.daily.overview();
            ui.daily.page.set(0);
            refresh(&ui);
            ui.daily.todo.emit_clicked();
        }
    });
    ui.window.add_action(&add);
    app.set_accels_for_action("win.new-todo", &["<Control>n"]);
    let weak = Rc::downgrade(ui);
    ui.daily.todo.connect_clicked(move |anchor| {
        if let Some(ui) = weak.upgrade() {
            super::show_todo_entry(&ui, anchor);
        }
    });
    let weak = Rc::downgrade(ui);
    let ops = gtk4::gio::SimpleAction::new("operations", None);
    ops.connect_activate(move |_, _| {
        if let Some(ui) = weak.upgrade() {
            ui.daily.operations();
        }
    });
    ui.window.add_action(&ops);
    app.set_accels_for_action("win.operations", &["<Alt>5"]);
}
fn select_neighbor(ui: &Rc<Ui>, forward: bool) {
    let d = &ui.daily;
    if d.page.get() > 2 || d.tools_visible() {
        return;
    }
    let target = {
        let order = d.order.borrow();
        let at = order.iter().position(|id| *id == *d.selected().borrow());
        match at {
            None => order.get(d.place.get()).or_else(|| order.first()),
            Some(i) if forward => order.get(i + 1),
            Some(i) => i.checked_sub(1).and_then(|i| order.get(i)),
        }
        .cloned()
    };
    if let Some(id) = target {
        d.selected().replace(id);
        refresh(ui);
    }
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
        let block = Panel::new(Vertical, 4);
        block.add_css_class("section");
        label(&block, name, "brief-note");
        label(&block, &text, "");
        p.append(&block);
    }
}
// Keep actions a single line at the user's font size. Wrap whole buttons
// when a group no longer fits, leaving navigation rows full-width.
fn action_group(parent: &Panel) -> impl Fn() -> Panel + use<> {
    let flow = gtk4::FlowBox::builder()
        .selection_mode(gtk4::SelectionMode::None)
        .min_children_per_line(1)
        .column_spacing(8)
        .row_spacing(8)
        .halign(gtk4::Align::Start)
        .build();
    flow.add_css_class("action-group");
    parent.append(&flow);
    move || {
        let slot = Panel::new(Vertical, 0);
        flow.append(&slot);
        slot
    }
}

pub(super) fn compact_action(button: &gtk4::Button) {
    button.set_halign(gtk4::Align::Start);
    button.set_valign(gtk4::Align::Center);
    button.add_css_class("compact-action");
}

fn button(
    ui: &Rc<Ui>,
    p: &Panel,
    text: &str,
    active: bool,
    action: impl Fn(&Rc<Ui>) + 'static,
) -> gtk4::Button {
    let b = gtk4::Button::new();
    let l = gtk4::Label::new(Some(text));
    if p == &ui.daily.nav || p == &ui.daily.list {
        l.set_xalign(0.);
        l.set_wrap(true);
        l.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
        l.set_max_width_chars(32);
    } else {
        compact_action(&b);
        l.set_single_line_mode(true);
        l.set_max_width_chars(28);
        l.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        let tooltip = l.downgrade();
        b.set_has_tooltip(true);
        b.connect_query_tooltip(move |_, _, _, _, tip| {
            if let Some(label) = tooltip.upgrade()
                && label.layout().is_ellipsized()
            {
                tip.set_text(Some(&label.text()));
                return true;
            }
            false
        });
    }
    b.set_child(Some(&l));
    b.add_css_class(if active { "suggested-action" } else { "flat" });
    let weak = Rc::downgrade(ui);
    b.connect_clicked(move |_| {
        if let Some(ui) = weak.upgrade() {
            action(&ui);
        }
    });
    p.append(&b);
    b
}
fn action(ui: &Rc<Ui>, text: &str, method: &'static str, args: Value) {
    action_in(ui, &ui.daily.detail, text, method, args);
}
fn action_in(
    ui: &Rc<Ui>,
    parent: &Panel,
    text: &str,
    method: &'static str,
    mut args: Value,
) -> gtk4::Button {
    args["space"] = ui.state.borrow().snapshot["space"]["space_id"].clone();
    button(ui, parent, text, false, move |ui| {
        let mut params = args.clone();
        if method == "set_reminder" && params["until"].is_null() {
            params["until"] = json!(now_unix() + 1800);
        }
        submit(ui, method, params);
    })
}

fn submit(ui: &Rc<Ui>, method: &str, params: Value) {
    if !super::can_mutate(ui) {
        set_status(ui, "接続を確認してからもう一度操作してください。");
        force_refresh(ui);
        return;
    }
    if ui.daily.pending.replace(true) {
        return;
    }
    ui.daily.manager.grab_focus();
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

    let st = ui.state.borrow();
    let s = &st.snapshot;
    if !s["inbox"].is_array() {
        empty(&d.list);
        label(&d.list, "接続先の情報を待っています…", "brief-note");
        return;
    }
    let w = &s["workflow"];
    let page = d.page.get();
    let key = json!([
        d.index_stack.visible_child_name().as_deref(),
        page,
        *d.selected().borrow(),
        s["space"]["name"],
        s["space"]["space_id"],
        s["worker_limit"],
        (page == 1 && s["reserved_slots"].as_i64().unwrap_or(0) > 0).then(|| now_unix() / 60),
        s["inbox"],
        s["tasks"],
        s["workers"],
        s["workflow_supported"],
        s["batch_answers_supported"],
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
        d.manager.grab_focus();
    }
    for p in [&d.nav, &d.list] {
        empty(p);
    }
    let inbox = briefing::ordered(s);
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
    layout::navigation(ui, s, page, counts);
    let title = spaces::space_caption(s).map_or_else(
        || PAGES[page].to_owned(),
        |space| format!("{}　·　{space}", PAGES[page]),
    );
    d.list_title.set_text(&title);
    d.todo.set_visible(page == 0);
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
        let (headline, mut reason) = briefing::summary(s, &inbox);
        let running = tasks
            .iter()
            .filter(|t| {
                t["status"] == "active"
                    && t["attempt"]["agent_state"] == "busy"
                    && !inbox.iter().any(|q| q["task_id"] == t["task_id"])
            })
            .count();
        if running > 0 && counts[0] > 0 {
            reason = format!("{reason}\nほかに{running}件が作業中です。");
        }
        layout::summary(&d.list, &headline, &reason);
        if counts[0] == 0 && counts[2] > 0 {
            button(ui, &d.list, "完了報告を見る →", false, |ui| {
                ui.daily.page.set(2);

                refresh(ui);
            });
        }
        d.list
            .append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));
    }
    if matches!(page, 1 | 2) {
        evidence::overview(&d.list, s, page);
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
    let id = |r: &Value| {
        if page == 0 {
            briefing::id(r)
        } else {
            field(r, "task_id")
        }
        .to_owned()
    };
    d.order.replace(rows.iter().map(|r| id(r)).collect());
    if let Some(first) = rows.first()
        && (d.selected().borrow().is_empty()
            || (page != 0 && !rows.iter().any(|r| id(r) == *d.selected().borrow())))
    {
        d.selected().replace(id(first));
    }
    let current = rows
        .iter()
        .find(|r| id(r) == *d.selected().borrow())
        .copied();
    if let Some(i) = rows.iter().position(|r| id(r) == *d.selected().borrow()) {
        d.place.set(i);
    }
    let mut previous = "";
    for row in &rows {
        let group = if page == 1 {
            match field(row, "status") {
                "needs_attention" => "要確認",
                "active" => "実行中・回答待ち",
                "queued" | "held" => "開始前",
                _ => "終了した作業",
            }
        } else if page == 2 {
            match field(row, "outcome") {
                "changes" => "要修正",
                "accepted" => "確認済み",
                _ => "未確認",
            }
        } else if row["remind_at"].is_number() {
            "保留中"
        } else if row["kind"] == "todo" {
            "手作業"
        } else if attention::stuck(row) {
            "止まった作業"
        } else {
            "回答待ち"
        };
        if group != previous {
            label(&d.list, group, "pane-title");
            previous = group;
        }
        let row_id = id(row);
        let title = if page == 0 {
            briefing::title(row)
        } else {
            field(row, "title")
        };
        let tag = match page {
            0 if row["remind_at"].is_number() => format!("保留　{}", time(&row["remind_at"])),
            0 if attention::stuck(row) => status(row).into(),
            0 if briefing::waiting(s, row) && row["kind"] == "question" => {
                briefing::owner(s, row).to_owned()
            }
            0 if row["kind"] == "decision" => {
                format!("判断 · {}件", items(&row["payload"]["work"]).len())
            }
            0 => match field(row, "kind") {
                "decision" => "判断",
                "permission" => "権限の確認",
                "todo" => "TODO",
                _ => "質問",
            }
            .into(),
            1 => status(row).into(),
            2 if row["diff_checked_at"].is_number() => "差分確認歴あり".into(),
            2 => "報告".into(),
            _ => unreachable!(),
        };
        let selected = current.is_some_and(|r| id(r) == row_id);
        let b = button(ui, &d.list, title, selected, move |ui| {
            ui.daily.overview();
            ui.daily.selected().replace(row_id.clone());
            refresh(ui);
        });
        layout::item(&b, page, row, title, &tag, selected);
    }
    if page == 2 {
        let running = tasks
            .iter()
            .filter(|t| matches!(field(t, "status"), "queued" | "active" | "held"))
            .collect::<Vec<_>>();
        if !running.is_empty() {
            label(&d.list, "レビューの準備", "pane-title");
            for t in running.iter().take(8) {
                jump(
                    ui,
                    &d.list,
                    &format!("{}　{}", status(t), field(t, "title")),
                    1,
                    &t["task_id"],
                );
            }
        }
    }
    if page == 0 {
        layout::recent(ui, w);
    }
    d.drafts.borrow_mut().retain(|id, _| {
        items(&s["inbox"])
            .iter()
            .any(|i| field(i, "request_id") == id)
    });
    let detail_key = if page == 0 && current.is_some() {
        json!([
            page,
            current,
            s["workflow_supported"],
            current.is_some_and(|r| briefing::waiting(s, r)),
            current.map(|r| briefing::recipients(s, r)),
            current.map(|r| briefing::owner(s, r))
        ])
    } else if page == 2 && current.is_some() {
        json!([
            page,
            current,
            s["workers"].as_array().map(|ws| ws
                .iter()
                .map(|w| (&w["worker_id"], &w["latest_task_id"], &w["title"]))
                .collect::<Vec<_>>())
        ])
    } else {
        Value::Null
    };
    if !detail_key.is_null() && *d.detail_key.borrow() == detail_key {
        return;
    }
    d.detail_key.replace(detail_key);
    if gtk4::prelude::GtkWindowExt::focus(&ui.window).is_some_and(|f| f.is_ancestor(p)) {
        d.manager.grab_focus();
    }
    empty(p);
    d.choices.borrow_mut().clear();
    let Some(row) = current else {
        if page == 0
            && let Some(answer) = items(&w["answers"])
                .iter()
                .find(|a| field(a, "request_id") == *d.selected().borrow())
        {
            answer_detail(ui, s, answer);
            if !rows.is_empty() {
                next_step(ui, &rows);
            }
            return;
        }
        if !rows.is_empty() {
            layout::bar(p, PAGES[page], "");
            label(p, "この項目は対応済みです", "title-3");
            next_step(ui, &rows);
            return;
        }
        if page == 0 {
            let (headline, _) = briefing::summary(s, &[]);
            label(p, &headline, "title-3");
            if counts[0] > 0 || counts[2] > 0 {
                let destination = if counts[0] > 0 { 1 } else { 2 };
                button(
                    ui,
                    p,
                    if destination == 1 {
                        "作業状況を見る"
                    } else {
                        "完了報告を確認する"
                    },
                    true,
                    move |ui| {
                        ui.daily.page.set(destination);

                        refresh(ui);
                    },
                );
            }
            for task in tasks
                .iter()
                .filter(|t| matches!(field(t, "status"), "active" | "needs_attention" | "queued"))
                .take(8)
            {
                let id = field(task, "task_id").to_owned();
                button(
                    ui,
                    p,
                    &format!("{}　{}", status(task), field(task, "title")),
                    false,
                    move |ui| {
                        ui.daily.page.set(1);
                        ui.daily.selected().replace(id.clone());
                        refresh(ui);
                    },
                );
            }
            return;
        }
        label(
            p,
            ["", "仕事はありません", "レビュー対象はありません"][page],
            "title-3",
        );
        return;
    };
    if page == 0 && row["request_id"].is_string() {
        card::question(ui, row);
        return;
    }
    task_detail(ui, s, row, page.max(1));
}

// Offer the next item without opening it, so a click or key meant for the
// previous answer cannot land on another request.
fn next_step(ui: &Rc<Ui>, rows: &[&Value]) {
    let Some(next) = briefing::next(rows, ui.daily.place.get()) else {
        label(
            &ui.daily.detail,
            "今できる対応はすべて終わりました。",
            "brief-note",
        );
        return;
    };
    let id = briefing::id(next).to_owned();
    let idle = gtk4::prelude::GtkWindowExt::focus(&ui.window)
        .is_none_or(|f| f == *ui.daily.manager.upcast_ref::<gtk4::Widget>());
    let open = button(
        ui,
        &ui.daily.detail,
        &format!("次へ　{}", briefing::title(next)),
        true,
        move |ui| {
            ui.daily.selected().replace(id.clone());
            refresh(ui);
        },
    );
    if idle {
        open.grab_focus();
    }
}

fn jump(ui: &Rc<Ui>, p: &Panel, title: &str, page: usize, id: &Value) {
    let Some(id) = id.as_str().map(str::to_owned) else {
        return;
    };
    button(ui, p, title, false, move |ui| {
        ui.daily.page.set(page);
        ui.daily.selected().replace(id.clone());
        refresh(ui);
    });
}

fn answer_detail(ui: &Rc<Ui>, s: &Value, answer: &Value) {
    let p = &ui.daily.detail;
    let batch = answer["group_id"].is_string();
    let heading = if batch {
        "一括回答を保存済み".into()
    } else {
        receipt(answer)
    };
    layout::bar(p, "回答の記録", &time(&answer["answered_at"]));
    label(p, &heading, "title-3");
    label(p, field(answer, "summary"), "heading");
    label(p, field(answer, "text"), "");
    let tasks = items(&s["tasks"]);
    for a in items(&s["workflow"]["answers"]).iter().filter(|a| {
        if batch {
            a["group_id"] == answer["group_id"]
        } else {
            a["request_id"] == answer["request_id"]
        }
    }) {
        if a["task_id"].is_null() {
            continue;
        }
        let text = format!(
            "{}　{}　{}",
            receipt(a),
            field(a, "title"),
            field(a, "summary")
        );
        if tasks.iter().any(|t| t["task_id"] == a["task_id"]) {
            jump(ui, p, &text, 1, &a["task_id"]);
        } else {
            label(p, &text, "brief-note");
        }
    }
    for task in tasks
        .iter()
        .filter(|t| items(&answer["tasks"]).contains(&t["task_id"]))
    {
        jump(
            ui,
            p,
            &format!("{}　{}", status(task), field(task, "title")),
            1,
            &task["task_id"],
        );
    }
}

fn change_kind(e: &Value) -> &str {
    match field(e, "kind") {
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
    }
}
fn handoff(ui: &Rc<Ui>, s: &Value, counts: [usize; 4]) {
    let d = &ui.daily;
    let p = &d.detail;
    let w = &s["workflow"];
    empty(p);
    d.detail_key.replace(Value::Null);
    layout::bar(p, "引き継ぎ　/　次に確認すること", "");
    label(
        &d.list,
        if w["cursor"].is_null() {
            "最近の変更（最大50件）"
        } else {
            "前回の確認からの変更（最大50件）"
        },
        "pane-title",
    );
    for e in items(&w["changes"]) {
        layout::change(&d.list, e, true);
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
    for task in items(&s["tasks"])
        .iter()
        .filter(|t| matches!(field(t, "status"), "needs_attention" | "failed"))
    {
        jump(
            ui,
            p,
            &format!("{}　{}", status(task), field(task, "title")),
            1,
            &task["task_id"],
        );
    }
    for row in items(&s["inbox"]) {
        let id = field(row, "request_id").to_owned();
        let tag = if row["remind_at"].is_number() {
            &format!("保留　{}", time(&row["remind_at"]))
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
                ui.daily.selected().replace(id.clone());
                refresh(ui);
            },
        );
    }
    for (kind, title) in [("changes", "要修正"), ("", "未確認の報告")] {
        let rows = items(&w["reviews"])
            .iter()
            .filter(|r| field(r, "outcome") == kind)
            .collect::<Vec<_>>();
        if rows.is_empty() {
            continue;
        }
        label(p, title, "heading");
        for r in rows.iter().take(5) {
            jump(ui, p, field(r, "title"), 2, &r["task_id"]);
        }
        if rows.len() > 5 {
            jump(ui, p, "続きをレビューで見る →", 2, &rows[5]["task_id"]);
        }
    }
    label(p, "最近の判断と回答", "heading");
    let mut shown = std::collections::HashSet::new();
    for a in items(&w["answers"]) {
        if let Some(group) = a["group_id"].as_str() {
            if !shown.insert(group) {
                continue;
            }
            label(
                p,
                &format!("{}　一括回答", time(&a["answered_at"])),
                "dim-label",
            );
            jump(ui, p, field(a, "text"), 0, &a["request_id"]);
            for target in items(&w["answers"])
                .iter()
                .filter(|r| r["group_id"] == group)
            {
                label(
                    p,
                    &format!(
                        "{}　{}　{}",
                        receipt(target),
                        field(target, "title"),
                        field(target, "summary")
                    ),
                    "brief-note",
                );
            }
            continue;
        }
        label(
            p,
            &format!(
                "{}　{}　{}",
                time(&a["answered_at"]),
                receipt(a),
                field(a, "title")
            ),
            "dim-label",
        );
        jump(
            ui,
            p,
            &format!("{}　{}", field(a, "summary"), field(a, "text")),
            0,
            &a["request_id"],
        );
    }
}

pub(super) fn ask_worker(ui: &Rc<Ui>, id: &str) {
    let state = ui.state.borrow();
    let Some(task) = items(&state.snapshot["tasks"])
        .iter()
        .find(|t| t["task_id"] == id && t["status"] == "done")
    else {
        return;
    };
    let title = field(task, "title").to_owned();
    let space = state.snapshot["space"]["space_id"].clone();
    drop(state);
    let generation = *ui.generation.borrow();
    let dialog = gtk4::Window::builder()
        .title("同じワーカーに続きを頼む")
        .modal(true)
        .transient_for(&ui.window)
        .default_width(480)
        .build();
    let panel = Panel::new(Vertical, 10);
    panel.set_margin_top(16);
    panel.set_margin_bottom(16);
    panel.set_margin_start(16);
    panel.set_margin_end(16);
    label(&panel, &title, "heading");
    let entry = gtk4::Entry::builder()
        .placeholder_text("例　指摘を直して draft PR まで進めて")
        .activates_default(true)
        .height_request(34)
        .build();
    panel.append(&entry);
    let note = gtk4::Label::new(Some(
        "会話を引き継ぎます。結果は「作業状況」に届きます。「質問だけする」では変更を加えないよう伝えます。",
    ));
    note.set_wrap(true);
    panel.append(&note);
    let slot = action_group(&panel);
    let buttons = [("続きを頼む", true), ("質問だけする", false)].map(|(text, change)| {
        let b = gtk4::Button::with_label(text);
        compact_action(&b);
        slot().append(&b);
        (b, change)
    });
    buttons[0].0.add_css_class("suggested-action");
    dialog.set_child(Some(&panel));
    dialog.set_default_widget(Some(&buttons[0].0));
    dialog.present();
    entry.grab_focus();
    // Both buttons share one key. Once a request may have reached the
    // daemon, only the same request can be sent again.
    let key = super::new_operation_id();
    for (send, change) in buttons.clone() {
        let target = Rc::clone(ui);
        let (id, title, space, key) = (id.to_owned(), title.clone(), space.clone(), key.clone());
        let (entry, note) = (entry.clone(), note.clone());
        let window = dialog.downgrade();
        let weak = buttons.clone().map(|(b, _)| b.downgrade());
        send.connect_clicked(move |button| {
            let text = entry.text();
            let text = text.trim();
            if text.is_empty() || !button.is_sensitive() {
                return;
            }
            if *target.generation.borrow() != generation
                || target.state.borrow().snapshot["space"]["space_id"] != space
            {
                note.set_text("接続先が変わりました。作業を開き直してください。");
                return;
            }
            let (kind, brief) = follow_up(&title, text, change);
            let params = json!({"continuation_of_task_id":id,"space":space,"keep_worker":true,
                "idempotency_key":key,
                "title":format!("{kind}　{}",text.chars().take(48).collect::<String>()),
                "brief":brief});
            entry.set_editable(false);
            for b in weak.iter().filter_map(glib::WeakRef::upgrade) {
                b.set_sensitive(false);
            }
            note.set_text("送信中…");
            let ui = target.clone();
            let window = window.clone();
            let note = note.clone();
            let button = button.clone();
            call_async(
                &target,
                "enqueue",
                params,
                MUTATION_TIMEOUT,
                move |result| {
                    match result {
                        Ok(value) => {
                            if let Some(dialog) = window.upgrade() {
                                dialog.close();
                            }
                            ui.daily.overview();
                            ui.daily.page.set(1);
                            ui.daily
                                .selected()
                                .replace(field(&value, "task_id").to_owned());
                        }
                        Err(e) => {
                            mark_request_error(&ui, &e);
                            note.set_text(&format!(
                                "送信結果を確認できませんでした。同じ内容で再試行できます。　{e}"
                            ));
                            button.set_sensitive(true);
                        }
                    }
                    force_refresh(&ui);
                },
            );
        });
    }
}

fn follow_up(title: &str, text: &str, change: bool) -> (&'static str, String) {
    if change {
        ("続き", format!("「{title}」の続きです。\n{text}"))
    } else {
        (
            "追加質問",
            format!("「{title}」についての追加質問です。変更を加えずに回答してください。\n{text}"),
        )
    }
}

fn task_detail(ui: &Rc<Ui>, s: &Value, row: &Value, page: usize) {
    let p = &ui.daily.detail;
    let w = &s["workflow"];
    layout::bar(p, PAGES[page], &time(&row["updated_at"]));
    label(p, field(row, "title"), "title-3");
    if items(&s["tasks"]).iter().any(|t| {
        t["task_id"] == row["task_id"] && t["status"] == "done" && t["worker_id"].is_string()
    }) {
        let id = field(row, "task_id").to_owned();
        button(
            ui,
            p,
            "同じワーカーに続きを頼む",
            false,
            move |ui| ask_worker(ui, &id),
        );
    }
    if page == 1 {
        label(p, status(row), "heading");
        recovery(ui, row);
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
                    ui.daily.selected().replace(id.clone());
                    refresh(ui);
                },
            );
        }
        if let Some(r) = items(&w["reviews"])
            .iter()
            .find(|r| r["task_id"] == row["task_id"])
        {
            jump(ui, p, "完了報告をレビューする →", 2, &r["task_id"]);
        }
        evidence::work(p, s, row);
        let terminal = super::has_worker_terminal(s, row);
        let standby = items(&s["workers"])
            .iter()
            .any(|w| w["latest_task_id"] == row["task_id"] && w["standby"] == true);
        if (row["status"] == "active" || standby || !terminal)
            && row["attempt"]["attempt_id"].is_string()
        {
            let id = field(row, "task_id").to_owned();
            let name = field(row, "title").to_owned();
            let caption = if terminal {
                "ワーカー端末を開く"
            } else {
                "実行ログを開く"
            };
            button(ui, p, caption, false, move |ui| {
                ui.daily.show_tools();
                select_task(ui, &id);
                super::add_terminal_tab(ui, &id, &name);
            });
        }
        if row["decision_id"].is_string() {
            let brief = card::expandable(p, "依頼全文と決定事項");
            label(&brief, field(row, "brief"), "");
        } else {
            section(p, "依頼", &row["brief"]);
        }
        if let Some(summary) = row["result"]["summary"].as_str() {
            label(p, "結果", "heading");
            report::render(p, summary, &row["digest"]);
        }
    } else {
        label(
            p,
            match field(row, "outcome") {
                "changes" => "要修正として記録済み",
                "accepted" => "報告を確認済み",
                _ => "報告は未確認",
            },
            "brief-note",
        );
        if let Some(answer) = row["last_answer"]["text"].as_str() {
            label(
                p,
                &format!(
                    "作業中の最終回答　{}",
                    field(&row["last_answer"], "question")
                ),
                "dim-label",
            );
            label(p, answer, "heading");
        }
        if let Some(choice) = row["choice"].as_str() {
            label(p, &format!("選んだ仕様　{choice}"), "brief-head");
        }
        evidence::review(p, row);
        if row["decision_id"].is_string() {
            let related = evidence::related(s, row);
            if related.len() > 1 {
                label(p, "同じ判断に基づく作業", "heading");
                for task in related {
                    jump(
                        ui,
                        p,
                        &format!("{}　{}", status(task), field(task, "title")),
                        1,
                        &task["task_id"],
                    );
                }
            }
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
                    ui.daily.show_tools();
                    super::add_diff_tab(ui, &id, &name);
                },
            );
        }
        if row["outcome"] == "changes" {
            let prompt = format!(
                "「{}」を要修正にしました。完了報告と期待結果を比較し、修正方針を提案して。まだ着手しないでください。",
                field(row, "title")
            );
            button(
                ui,
                p,
                "修正方針を Manager に相談（下書き）",
                false,
                move |ui| {
                    draft(ui, &prompt);
                },
            );
        }
        if row["outcome"].is_null() {
            label(
                p,
                "この完了報告への評価を記録します。再実行やマージは行いません。",
                "dim-label",
            );
            let slot = action_group(p);
            for (text, outcome) in [
                ("報告を確認済みにする", "accepted"),
                ("要修正として記録", "changes"),
            ] {
                let btn = action_in(
                    ui,
                    &slot(),
                    text,
                    "check_result",
                    json!({"task_id":row["task_id"],"expected_revision":row["revision"],"outcome":outcome}),
                );
                if outcome == "accepted" {
                    btn.remove_css_class("flat");
                    btn.add_css_class("suggested-action");
                }
            }
        }
    }
    if row["archived"] != true {
        let id = field(row, "task_id").to_owned();
        button(ui, p, "詳細を開く", false, move |ui| {
            ui.daily.show_tools();
            ui.notebook.set_current_page(Some(0));
            select_task(ui, &id);
        });
    }
}
fn recovery(ui: &Rc<Ui>, row: &Value) {
    if !matches!(field(row, "status"), "failed" | "needs_attention") {
        return;
    }
    let p = &ui.daily.detail;
    let attempt = &row["attempt"]["attempt_id"];
    last_output(ui, attempt);
    let unknown = row["attempt"]["state"] == "unknown";
    if unknown {
        label(
            p,
            "前回の実行がまだ動いている可能性があります。ログを確かめてから選んでください。",
            "warning",
        );
    } else if row["status"] != "failed" {
        return;
    }
    let slot = action_group(p);
    if unknown {
        for (text, choice) in [("もう一度実行", "requeue"), ("失敗として終える", "fail")]
        {
            action_in(
                ui,
                &slot(),
                text,
                "resolve_unknown",
                json!({"attempt_id":attempt,"action":choice}),
            );
        }
        return;
    }
    action_in(
        ui,
        &slot(),
        "もう一度実行",
        "retry_task",
        json!({"task_id":row["task_id"]}),
    );
    if attention::task_unseen(row) {
        action_in(
            ui,
            &slot(),
            "対応せずに終える",
            "mark_task_seen",
            json!({"task_id":row["task_id"],"revision":row["revision"]}),
        );
    }
}

fn last_output(ui: &Rc<Ui>, attempt: &Value) {
    if !attempt.is_string() {
        return;
    }
    let block = Panel::new(Vertical, 4);
    block.add_css_class("section");
    label(&block, "停止直前の出力", "brief-note");
    ui.daily.detail.append(&block);
    let weak = block.downgrade();
    let target = Rc::clone(ui);
    call_async(
        ui,
        "attempt_log_tail",
        json!({"attempt_id":attempt,"max_bytes":4096}),
        super::READ_TIMEOUT,
        move |result| {
            let Some(block) = weak.upgrade() else { return };
            let text = match result {
                Ok(v) => last_lines(field(&v, "log")),
                Err(e) => {
                    mark_request_error(&target, &e);
                    format!("ログを取得できませんでした　{e}")
                }
            };
            label(
                &block,
                if text.is_empty() {
                    "出力はありません。"
                } else {
                    &text
                },
                "",
            );
        },
    );
}

fn last_lines(log: &str) -> String {
    let lines = log
        .lines()
        .filter(|l| !l.trim().is_empty())
        .collect::<Vec<_>>();
    lines[lines.len().saturating_sub(5)..].join("\n")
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
    compact_action(&check);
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

fn draft(ui: &Rc<Ui>, text: &str) {
    ui.daily.show_chat();
    if ui.chat_entry.text().is_empty() {
        ui.chat_entry.set_text(text);
    } else {
        set_status(ui, "入力中の下書きを残しました");
    }
    ui.chat_entry.grab_focus_without_selecting();
    ui.chat_entry.set_position(0);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_question_forbids_changes() {
        assert!(!follow_up("一覧", "直して", true).1.contains("変更を加えず"));
        assert!(
            follow_up("一覧", "なぜ？", false)
                .1
                .contains("変更を加えず")
        );
    }
    #[test]
    fn last_lines_skip_blanks_and_keep_the_end() {
        assert_eq!(last_lines("1\n2\n3\n\n4\n5\n6\n\n"), "2\n3\n4\n5\n6");
        assert_eq!(last_lines(" \n"), "");
    }
}
