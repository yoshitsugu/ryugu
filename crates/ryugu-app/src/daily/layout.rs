//! Shared navigation, list rows and information hierarchy for the daily pages.
use super::{
    Panel, Rc, Ui, Value, Vertical, attention, button, field, items, label, page_names, refresh,
    time,
};
use crate::provider::{Provider, ProviderExt as _};
use gtk4::{Orientation::Horizontal, prelude::*};

fn line(text: &str, style: &str, expand: bool) -> gtk4::Label {
    let l = gtk4::Label::new(Some(text));
    l.set_xalign(0.);
    l.set_hexpand(expand);
    if expand {
        l.set_single_line_mode(true);
        l.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    }
    l.add_css_class(style);
    l
}
fn mark(row: &Panel, provider: Option<Provider>, fallback: &str) {
    if let Some(agent) = provider
        && let Some(texture) = agent.icon()
    {
        row.append(&agent.image(&texture));
    } else {
        row.append(&gtk4::Image::from_icon_name(fallback));
    }
}
pub(super) fn bar(p: &Panel, name: &str, meta: &str) {
    let row = Panel::new(Horizontal, 8);
    row.add_css_class("daily-bar");
    row.append(&line(name, "heading", true));
    if !meta.is_empty() {
        row.append(&line(meta, "brief-note", false));
    }
    p.append(&row);
}
pub(super) fn summary(p: &Panel, headline: &str, reason: &str) {
    let box_ = Panel::new(Vertical, 6);
    box_.add_css_class("overview");
    box_.append(&line(
        tr!("今日の要点", "Today at a glance"),
        "brief-note",
        true,
    ));
    label(&box_, headline, "headline");
    label(&box_, reason, "dim-label");
    p.append(&box_);
}
pub(super) fn navigation(ui: &Rc<Ui>, s: &Value, page: usize, counts: [usize; 4]) {
    let nav = &ui.daily.nav;
    let managing = ui.daily.index_stack.visible_child_name().as_deref() == Some("operations");
    for (n, icon) in [
        "view-grid-symbolic",
        "view-list-symbolic",
        "object-select-symbolic",
        "document-open-recent-symbolic",
    ]
    .iter()
    .enumerate()
    {
        let b = button(
            ui,
            nav,
            page_names()[n],
            !managing && n == page,
            move |ui| {
                ui.daily.overview();
                ui.daily.page.set(n);
                refresh(ui);
            },
        );
        let row = Panel::new(Horizontal, 8);
        row.append(&gtk4::Image::from_icon_name(icon));
        row.append(&line(page_names()[n], "nav-name", true));
        if counts[n] > 0 {
            row.append(&line(&counts[n].to_string(), "brief-note", false));
        }
        b.set_child(Some(&row));
    }
    let caption = Panel::new(Horizontal, 4);
    caption.add_css_class("worker-caption");
    caption.append(&line(tr!("実行枠", "Slots"), "brief-note", true));
    caption.append(&line(
        &format!("{} / {}", s["reserved_slots"], s["worker_limit"]),
        "brief-note",
        false,
    ));
    nav.append(&caption);
    if s["paused"] == true {
        label(nav, tr!("キュー停止中", "Queue paused"), "warning");
    }
    for w in items(&s["workers"])
        .iter()
        .filter(|w| attention::visible_worker(w))
    {
        let Some(id) = attention::worker_task_id(w) else {
            continue;
        };
        let Some(task) = items(&s["tasks"]).iter().find(|t| t["task_id"] == id) else {
            continue;
        };
        let id = id.to_owned();
        let worker = field(w, "worker_id").to_owned();
        let b = button(ui, nav, "", false, move |ui| {
            ui.daily.overview();
            ui.daily.page.set(1);
            ui.daily.selected().replace(id.clone());
            refresh(ui);
            super::select_task(ui, &id);
            // The conversation takes the place of the log tab here; the
            // worker menu and the work detail still open the terminal.
            super::super::conversation::open(ui, &worker);
        });
        let row = Panel::new(Horizontal, 6);
        mark(&row, Provider::worker(w, s), "utilities-terminal-symbolic");
        let title = field(task, "title");
        row.append(&line(title, "worker-name", true));
        let status = if w["standby"] == true {
            tr!("待機", "Standby")
        } else {
            super::status(task)
        };
        let short = match (
            w["standby"] == true,
            field(task, "status"),
            field(&task["attempt"], "agent_state"),
        ) {
            (false, "active", "waiting_permission") => tr!("権限", "Permission"),
            (false, "active", "waiting_question") => tr!("回答", "Question"),
            (false, "active", "busy") => tr!("実行", "Running"),
            _ => status,
        };
        b.set_tooltip_text(Some(&format!("{title}　{status}")));
        row.append(&line(short, "brief-note", false));
        b.set_child(Some(&row));
    }
    let filler = Panel::new(Vertical, 0);
    filler.set_vexpand(true);
    nav.append(&filler);
    button(
        ui,
        nav,
        tr!("ワーカーとキュー", "Workers & queue"),
        managing,
        |ui| {
            ui.daily.operations();
        },
    );
    label(
        nav,
        tr!(
            "Alt + 1–4　移動\nAlt + ↑↓　前後の項目\nA–D　選んで Enter\nAlt + M　相談",
            "Alt + 1–4  Views\nAlt + ↑↓  Navigate\nA–D  Select, Enter\nAlt + M  Chat"
        ),
        "shortcuts",
    );
}

pub(super) fn item(b: &gtk4::Button, page: usize, row: &Value, title: &str, tag: &str) {
    b.add_css_class("daily-item");
    let body = Panel::new(Vertical, 3);
    let top = Panel::new(Horizontal, 6);
    let q = &row["payload"];
    top.append(&line(title, "heading", true));
    let stamp = time(if page == 0 {
        &row["created_at"]
    } else {
        &row["updated_at"]
    });
    if let Some((_, clock)) = stamp.split_once(' ') {
        top.append(&line(clock, "brief-note", false));
    }
    body.append(&top);
    let subtitle = match page {
        1 | 2 if row["digest"]["lead"].is_string() => field(&row["digest"], "lead"),
        1 if row["topic"].is_string() => field(row, "topic"),
        1 => field(row, "brief").lines().next().unwrap_or(""),
        2 => field(row, "summary"),
        _ if q.is_null() => field(row, "brief").lines().next().unwrap_or(""),
        _ => field(q, "impact"),
    };
    let details = if subtitle.is_empty() {
        tag.into()
    } else {
        format!("{tag}　·　{subtitle}")
    };
    body.append(&line(&details, "brief-note", true));
    b.set_tooltip_text(Some(&format!("{title}\n{details}")));
    b.set_child(Some(&body));
}
pub(super) fn recent(ui: &Rc<Ui>, w: &Value) {
    let list = &ui.daily.list;
    let changes = items(&w["changes"]);
    if changes.is_empty() {
        return;
    }
    label(list, tr!("最近の変更", "Recent changes"), "pane-title");
    self::changes(list, changes.iter().rev().take(3), false);
    button(
        ui,
        list,
        tr!("引き継ぎを見る  →", "View handoff →"),
        false,
        |ui| {
            ui.daily.page.set(3);
            refresh(ui);
        },
    );
}

pub(super) fn changes<'a>(list: &Panel, entries: impl Iterator<Item = &'a Value>, show_date: bool) {
    let stamps = gtk4::SizeGroup::new(gtk4::SizeGroupMode::Horizontal);
    let kinds = gtk4::SizeGroup::new(gtk4::SizeGroupMode::Horizontal);
    for e in entries {
        let row = Panel::new(Horizontal, 8);
        row.add_css_class("change");
        let date = time(&e["at"]);
        let stamp = if show_date {
            date.as_str()
        } else {
            date.split_whitespace().last().unwrap_or("")
        };
        let when = line(stamp, "brief-note", false);
        stamps.add_widget(&when);
        row.append(&when);
        let work = e["work"].as_str().map_or_default(|t| format!("{t}　"));
        let text = format!("{work}{}", field(e, "title"));
        let title = line(&text, "change-title", true);
        title.set_tooltip_text(Some(&text));
        row.append(&title);
        let kind = line(&super::change_kind(e), "brief-note", false);
        kinds.add_widget(&kind);
        row.append(&kind);
        list.append(&row);
    }
}

pub(super) fn handoff_link(
    ui: &Rc<Ui>,
    list: &Panel,
    tags: &gtk4::SizeGroup,
    tag: &str,
    title: &str,
    detail: &str,
    open: impl Fn(&Rc<Ui>) + 'static,
) {
    let b = button(ui, list, "", false, open);
    b.remove_css_class("compact-action");
    b.set_halign(gtk4::Align::Fill);
    b.add_css_class("handoff-link");
    let row = Panel::new(Horizontal, 12);
    let kind = line(tag, "brief-note", false);
    tags.add_widget(&kind);
    row.append(&kind);
    let body = Panel::new(Vertical, 2);
    body.append(&line(title, "heading", true));
    if !detail.is_empty() {
        body.append(&line(detail, "brief-note", true));
    }
    row.append(&body);
    b.set_tooltip_text(Some(title));
    b.set_child(Some(&row));
}
