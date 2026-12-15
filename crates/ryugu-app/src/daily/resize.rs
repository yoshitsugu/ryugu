//! Keep the desired chat width across window resizes. Measure drag movement
//! on the stationary split view, not the divider that moves under the pointer.
use super::{Panel, adw};
use crate::update_settings;
use gtk4::prelude::*;
use std::{cell::Cell, rc::Rc};

pub(crate) const MIN: f64 = 324.;
pub(crate) const DEFAULT: f64 = 450.;

fn clamp(split: &adw::OverlaySplitView, width: f64) -> f64 {
    let available = f64::from(split.width());
    let limit = if split.is_collapsed() {
        available - 56.
    } else {
        available - 715.
    };
    width.round().clamp(MIN, limit.max(MIN))
}

pub(super) fn install(split: &adw::OverlaySplitView, pane: &Panel) {
    let grip = Panel::new(gtk4::Orientation::Vertical, 0);
    grip.set_width_request(9);
    grip.set_cursor_from_name(Some("col-resize"));
    crate::language::bind(&grip, |w| {
        w.set_tooltip_text(Some(tr!(
            "ドラッグで会話欄の幅を調整　← → で微調整　Home で元に戻す",
            "Drag to resize chat. Use ← → to adjust or Home to reset."
        )));
    });
    grip.set_focusable(true);
    grip.add_css_class("chat-grip");
    let bar = Panel::new(gtk4::Orientation::Vertical, 0);
    bar.set_valign(gtk4::Align::Center);
    bar.set_vexpand(true);
    bar.set_size_request(3, 48);
    bar.set_halign(gtk4::Align::Center);
    bar.set_can_target(false);
    grip.append(&bar);
    pane.append(&grip);
    let keys = gtk4::EventControllerKey::new();
    let weak = split.downgrade();
    keys.connect_key_pressed(move |_, key, _, _| {
        if let Some(split) = weak.upgrade() {
            let width = split
                .sidebar()
                .map_or(DEFAULT, |sidebar| f64::from(sidebar.width()));
            let next = match key {
                gtk4::gdk::Key::Left => clamp(&split, width + 24.),
                gtk4::gdk::Key::Right => clamp(&split, width - 24.),
                gtk4::gdk::Key::Home => DEFAULT,
                _ => return gtk4::glib::Propagation::Proceed,
            };
            split.set_max_sidebar_width(next);
            update_settings(|s| s.chat_width = next);
            return gtk4::glib::Propagation::Stop;
        }
        gtk4::glib::Propagation::Proceed
    });
    grip.add_controller(keys);
    let drag = gtk4::GestureDrag::new();
    drag.set_propagation_phase(gtk4::PropagationPhase::Capture);
    let start = Rc::new(Cell::new(None));
    let origin = start.clone();
    drag.connect_drag_begin(move |gesture, x, y| {
        origin.set(None);
        let Some(root) = gesture.widget() else { return };
        if root.pick(x, y, gtk4::PickFlags::DEFAULT).as_ref() != Some(grip.upcast_ref()) {
            gesture.set_state(gtk4::EventSequenceState::Denied);
            return;
        }
        gesture.set_state(gtk4::EventSequenceState::Claimed);
        grip.grab_focus();
        origin.set(Some(f64::from(root.width()) - x));
    });
    let origin = start.clone();
    drag.connect_drag_update(move |gesture, dx, _| {
        if let Some(width) = origin.get()
            && let Some(split) = gesture.widget().and_downcast::<adw::OverlaySplitView>()
        {
            split.set_max_sidebar_width(clamp(&split, width - dx));
        }
    });
    drag.connect_drag_end(move |gesture, dx, _| {
        if start.take().is_some()
            && dx.abs() > 1.
            && let Some(split) = gesture.widget().and_downcast::<adw::OverlaySplitView>()
        {
            update_settings(|s| s.chat_width = split.max_sidebar_width());
        }
    });
    split.add_controller(drag);
}
