//! Resolve calendar presets in the operator's time zone when the menu opens.
use super::{Panel, Rc, Ui, Value, Vertical, glib, json, submit};
use glib::DateTime;
use gtk4::prelude::*;

fn presets(now: &DateTime) -> Result<Vec<(&'static str, DateTime)>, glib::BoolError> {
    let morning = |days| {
        let (y, m, d) = now.add_days(days)?.ymd();
        DateTime::new(&now.timezone(), y, m, d, 9, 0, 0.)
    };
    let mut times = vec![
        (tr!("30分後", "In 30 min"), now.add_minutes(30)?),
        (tr!("明日の朝", "Tomorrow"), morning(1)?),
    ];
    if now.day_of_week() != 7 {
        times.push((
            tr!("来週月曜", "Next Monday"),
            morning(8 - now.day_of_week())?,
        ));
    }
    times.push((tr!("4週間後", "In 4 weeks"), morning(28)?));
    Ok(times)
}

pub(super) fn append(ui: &Rc<Ui>, parent: &Panel, row: &Value, mut args: Value) {
    let held = row["remind_at"].is_number();
    args["space"] = ui.state.borrow().snapshot["space"]["space_id"].clone();
    let menu = gtk4::MenuButton::new();
    menu.set_label(if held {
        tr!("保留を変更", "Reschedule")
    } else {
        tr!("あとで", "Later")
    });
    menu.set_halign(gtk4::Align::Start);
    menu.set_valign(gtk4::Align::Center);
    menu.add_css_class("reminder-menu");
    let popup = gtk4::Popover::new();
    let weak = Rc::downgrade(ui);
    popup.connect_show(move |popup| {
        let list = Panel::new(Vertical, 2);
        let names = gtk4::SizeGroup::new(gtk4::SizeGroupMode::Horizontal);
        let add = |title: &str, at: Option<&DateTime>| {
            let b = gtk4::Button::new();
            b.add_css_class("flat");
            let label = gtk4::Label::new(Some(title));
            label.set_xalign(0.);
            let row = Panel::new(gtk4::Orientation::Horizontal, 16);
            names.add_widget(&label);
            row.append(&label);
            if let Some(at) = at {
                let Ok(stamp) = at.format("%m/%d %H:%M") else {
                    return;
                };
                let date = gtk4::Label::new(Some(&stamp));
                date.add_css_class("monospace");
                date.add_css_class("dim-label");
                row.append(&date);
            }
            b.set_child(Some(&row));
            let mut params = args.clone();
            params["until"] = json!(at.map_or(0, DateTime::to_unix));
            let weak = weak.clone();
            let pop = popup.downgrade();
            b.connect_clicked(move |_| {
                if let Some(pop) = pop.upgrade() {
                    pop.popdown();
                }
                if let Some(ui) = weak.upgrade() {
                    submit(&ui, "set_reminder", params.clone());
                }
            });
            list.append(&b);
        };
        if held {
            add(tr!("保留を解除", "Resume now"), None);
        }
        if let Ok(times) = DateTime::now_local().and_then(|now| presets(&now)) {
            for (name, at) in times {
                add(name, Some(&at));
            }
        }
        popup.set_child(Some(&list));
    });
    menu.set_popover(Some(&popup));
    parent.append(&menu);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn calendar_times_cross_year_without_duplicate_sunday_choices() {
        let sunday = DateTime::from_utc(2026, 12, 27, 23, 45, 0.).unwrap();
        let times = presets(&sunday).unwrap();
        assert_eq!(times.len(), 3);
        assert_eq!(times[0].1.to_unix() - sunday.to_unix(), 1800);
        assert_eq!(times[1].1.ymd(), (2026, 12, 28));
        assert_eq!(times[2].1.ymd(), (2027, 1, 24));
        let monday = presets(&times[1].1).unwrap();
        assert_eq!(monday[2].1.ymd(), (2027, 1, 4));
        assert_eq!(monday[2].1.hour(), 9);
    }
}
