//! Shared multiline text input: a `TextView` in a scrolled window that
//! grows from one line to eight, then scrolls. Enter sends,
//! Shift+Enter and Ctrl+J insert a newline. The key controller runs
//! in the bubble phase so the input method sees keys first; an Enter
//! that commits an IME composition is consumed there and never
//! reaches the send handler.

use gtk4::prelude::*;
use std::rc::Rc;

const LINE_HEIGHT: i32 = 20;
const MAX_LINES: i32 = 8;
const PADDING: i32 = 12;

#[derive(Clone)]
pub struct MultilineInput {
    overlay: gtk4::Overlay,
    view: gtk4::TextView,
    placeholder: gtk4::Label,
}

impl MultilineInput {
    pub fn new() -> Self {
        let view = gtk4::TextView::new();
        view.set_wrap_mode(gtk4::WrapMode::WordChar);
        view.set_accepts_tab(false);
        view.set_top_margin(6);
        view.set_bottom_margin(6);
        view.set_left_margin(8);
        view.set_right_margin(8);
        let scroll = gtk4::ScrolledWindow::new();
        scroll.set_policy(gtk4::PolicyType::Never, gtk4::PolicyType::Automatic);
        scroll.set_child(Some(&view));
        scroll.set_height_request(LINE_HEIGHT + PADDING);
        scroll.add_css_class("text-area");

        let placeholder = gtk4::Label::new(None);
        placeholder.set_halign(gtk4::Align::Start);
        placeholder.set_valign(gtk4::Align::Start);
        placeholder.set_margin_start(9);
        placeholder.set_margin_top(7);
        placeholder.add_css_class("dim-label");
        placeholder.set_can_target(false);

        let overlay = gtk4::Overlay::new();
        overlay.set_child(Some(&scroll));
        overlay.add_overlay(&placeholder);
        overlay.set_hexpand(true);

        let input = Self {
            overlay,
            view,
            placeholder,
        };
        let weak_scroll = scroll.downgrade();
        let weak_placeholder = input.placeholder.downgrade();
        let weak_view = input.view.downgrade();
        input.view.buffer().connect_changed(move |buffer| {
            if let Some(placeholder) = weak_placeholder.upgrade() {
                placeholder.set_visible(buffer.char_count() == 0);
            }
            // Height follows display lines, including wrapping, so a
            // pasted paragraph without newlines still grows. The end
            // iterator's location is only valid after layout, hence
            // the idle callback.
            let weak_scroll = weak_scroll.clone();
            let weak_view = weak_view.clone();
            gtk4::glib::idle_add_local_once(move || {
                let (Some(scroll), Some(view)) = (weak_scroll.upgrade(), weak_view.upgrade())
                else {
                    return;
                };
                let buffer = view.buffer();
                let (y, height) = view.line_yrange(&buffer.end_iter());
                let display = ((y + height) / LINE_HEIGHT).clamp(1, MAX_LINES);
                let logical = buffer.line_count().clamp(1, MAX_LINES);
                scroll.set_height_request(display.max(logical) * LINE_HEIGHT + PADDING);
            });
        });
        input
    }

    pub fn widget(&self) -> &gtk4::Overlay {
        &self.overlay
    }

    pub fn text(&self) -> String {
        let buffer = self.view.buffer();
        buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), false)
            .to_string()
    }

    pub fn set_text(&self, text: &str) {
        self.view.buffer().set_text(text);
    }

    pub fn set_placeholder_text(&self, text: Option<&str>) {
        self.placeholder.set_text(text.unwrap_or_default());
        self.placeholder
            .set_visible(self.view.buffer().char_count() == 0);
    }

    pub fn grab_focus(&self) {
        self.view.grab_focus();
    }

    pub fn grab_focus_without_selecting(&self) {
        self.view.grab_focus();
    }

    pub fn set_position(&self, position: i32) {
        let buffer = self.view.buffer();
        let iter = buffer.iter_at_offset(position.max(0));
        buffer.place_cursor(&iter);
    }

    pub fn connect_changed<F: Fn(&Self) + 'static>(&self, f: F) {
        let this = self.clone();
        self.view.buffer().connect_changed(move |_| f(&this));
    }

    /// Enter sends. Shift+Enter and Ctrl+J fall through to the
    /// `TextView`, which inserts a newline.
    pub fn connect_send<F: Fn() + 'static>(&self, f: F) {
        let send = Rc::new(f);
        let view = self.view.downgrade();
        let keys = gtk4::EventControllerKey::new();
        keys.set_propagation_phase(gtk4::PropagationPhase::Bubble);
        keys.connect_key_pressed(move |_, key, _, state| {
            let enter = matches!(key, gtk4::gdk::Key::Return | gtk4::gdk::Key::KP_Enter);
            let shift = state.contains(gtk4::gdk::ModifierType::SHIFT_MASK);
            let ctrl = state.contains(gtk4::gdk::ModifierType::CONTROL_MASK);
            if enter && !shift && !ctrl {
                send();
                gtk4::glib::Propagation::Stop
            } else if ctrl && matches!(key, gtk4::gdk::Key::j | gtk4::gdk::Key::J) {
                // Explicit newline; do not rely on the TextView's
                // default key bindings for Ctrl+J.
                if let Some(view) = view.upgrade() {
                    view.buffer().insert_at_cursor("\n");
                }
                gtk4::glib::Propagation::Stop
            } else {
                gtk4::glib::Propagation::Proceed
            }
        });
        self.view.add_controller(keys);
    }
}
