//! Shared multiline text input: a `TextView` in a scrolled window that
//! grows from one line to eight, then scrolls. Enter sends,
//! Shift+Enter inserts a newline, and Ctrl+J does too when enabled
//! with `set_ctrl_j_newline`. The key controller runs
//! in the bubble phase so the input method sees keys first; an Enter
//! that commits an IME composition is consumed there and never
//! reaches the send handler. A disabled Ctrl+J is not consumed
//! either: SKK enters hiragana mode with Ctrl+J before any
//! composition starts, so the key must keep propagating to the
//! input method.

use gtk4::prelude::*;
use std::cell::Cell;
use std::rc::Rc;

const LINE_HEIGHT: i32 = 20;
const MAX_LINES: i32 = 8;
const PADDING: i32 = 12;

#[derive(Debug, PartialEq)]
enum KeyAction {
    Send,
    Pass,
    InsertNewline,
}

/// Decides what the key controller does with a key press. Ctrl+J
/// inserts a newline only when `ctrl_j_newline` is set; otherwise it
/// propagates, because input methods (SKK enters hiragana mode with
/// Ctrl+J before composition starts) must see the key.
fn key_action(
    key: gtk4::gdk::Key,
    mods: gtk4::gdk::ModifierType,
    ctrl_j_newline: bool,
) -> KeyAction {
    let enter = matches!(key, gtk4::gdk::Key::Return | gtk4::gdk::Key::KP_Enter);
    let shift = mods.contains(gtk4::gdk::ModifierType::SHIFT_MASK);
    let ctrl = mods.contains(gtk4::gdk::ModifierType::CONTROL_MASK);
    if enter && !shift && !ctrl {
        return KeyAction::Send;
    }
    if ctrl && ctrl_j_newline && matches!(key, gtk4::gdk::Key::j | gtk4::gdk::Key::J) {
        return KeyAction::InsertNewline;
    }
    KeyAction::Pass
}

#[derive(Clone)]
pub struct MultilineInput {
    overlay: gtk4::Overlay,
    view: gtk4::TextView,
    placeholder: gtk4::Label,
    ctrl_j_newline: Rc<Cell<bool>>,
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
            ctrl_j_newline: Rc::new(Cell::new(false)),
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

    /// Sets whether Ctrl+J inserts a newline. Off by default, in
    /// which case Ctrl+J is left to the input method and other
    /// handlers.
    // Remove this allow when settings wiring starts calling the setter.
    #[allow(dead_code)]
    pub fn set_ctrl_j_newline(&self, enabled: bool) {
        self.ctrl_j_newline.set(enabled);
    }

    /// Enter sends. Shift+Enter falls through to the `TextView`,
    /// which inserts a newline. Ctrl+J inserts a newline only when
    /// enabled with `set_ctrl_j_newline`; otherwise it propagates so
    /// the input method can process it.
    pub fn connect_send<F: Fn() + 'static>(&self, f: F) {
        let send = Rc::new(f);
        let view = self.view.downgrade();
        let ctrl_j_newline = Rc::clone(&self.ctrl_j_newline);
        let keys = gtk4::EventControllerKey::new();
        keys.set_propagation_phase(gtk4::PropagationPhase::Bubble);
        keys.connect_key_pressed(move |_, key, _, state| {
            match key_action(key, state, ctrl_j_newline.get()) {
                KeyAction::Send => {
                    send();
                    gtk4::glib::Propagation::Stop
                }
                KeyAction::Pass => gtk4::glib::Propagation::Proceed,
                KeyAction::InsertNewline => {
                    if let Some(view) = view.upgrade() {
                        view.buffer().insert_at_cursor("\n");
                    }
                    gtk4::glib::Propagation::Stop
                }
            }
        });
        self.view.add_controller(keys);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gtk4::gdk::{Key, ModifierType};

    #[test]
    fn enter_sends_and_shift_or_ctrl_enter_pass() {
        let none = ModifierType::empty();
        assert_eq!(key_action(Key::Return, none, false), KeyAction::Send);
        assert_eq!(key_action(Key::KP_Enter, none, false), KeyAction::Send);
        assert_eq!(
            key_action(Key::Return, ModifierType::SHIFT_MASK, false),
            KeyAction::Pass
        );
        assert_eq!(
            key_action(Key::Return, ModifierType::CONTROL_MASK, false),
            KeyAction::Pass
        );
    }

    #[test]
    fn disabled_ctrl_j_passes_so_the_input_method_can_process_it() {
        let ctrl = ModifierType::CONTROL_MASK;
        assert_eq!(key_action(Key::j, ctrl, false), KeyAction::Pass);
        assert_eq!(key_action(Key::J, ctrl, false), KeyAction::Pass);
        assert_eq!(
            key_action(Key::J, ctrl | ModifierType::SHIFT_MASK, false),
            KeyAction::Pass
        );
    }

    #[test]
    fn enabled_ctrl_j_inserts_a_newline() {
        let ctrl = ModifierType::CONTROL_MASK;
        assert_eq!(key_action(Key::j, ctrl, true), KeyAction::InsertNewline);
        assert_eq!(key_action(Key::J, ctrl, true), KeyAction::InsertNewline);
        assert_eq!(
            key_action(Key::J, ctrl | ModifierType::SHIFT_MASK, true),
            KeyAction::InsertNewline
        );
    }

    #[test]
    fn other_keys_pass() {
        let ctrl = ModifierType::CONTROL_MASK;
        assert_eq!(
            key_action(Key::j, ModifierType::empty(), true),
            KeyAction::Pass
        );
        assert_eq!(key_action(Key::a, ctrl, true), KeyAction::Pass);
    }
}
