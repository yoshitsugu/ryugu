//! Worker terminal keyboard controls. Older local daemons can use the
//! Rex CLI only when an explicit "unknown method" proves no key was delivered.
//! Never retry a timeout, a rejection, or a remote operation.
use super::{
    ClientError, ConnectionKind, Ui, Value, can_mutate, gio, glib, set_status, update_terminal_tabs,
};
use gtk4::gdk::{Key, ModifierType};
use gtk4::prelude::*;
use serde_json::json;
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    rc::{Rc, Weak},
};

fn local_target<'a>(snap: &'a Value, task: &str, attempt: &str) -> Option<(&'a str, &'a str)> {
    let t = snap["tasks"]
        .as_array()?
        .iter()
        .find(|t| t["task_id"] == task)?;
    if snap["diagnostics"]["backend"] != "rex"
        || t["status"] != "active"
        || t["attempt"]["state"] != "running"
        || t["attempt"]["attempt_id"] != attempt
    {
        return None;
    }
    let w = snap["workers"].as_array()?.iter().find(|w| {
        w["worker_id"] == t["worker_id"] && w["active_task_id"] == task && w["host"] == "local"
    })?;
    let mut agents = w["blocks"]
        .as_array()?
        .iter()
        .filter(|b| b["kind"] == "agent" && b["state"] == "open" && b["attempt_id"] == attempt);
    let block = agents.next()?["rex_block_id"].as_str()?;
    let session = w["rex_session_label"].as_str()?;
    if agents.next().is_some()
        || [session, block]
            .iter()
            .any(|s| s.is_empty() || s.starts_with('-'))
    {
        return None;
    }
    Some((session, block))
}

fn navigation(key: Key, mods: ModifierType) -> Option<&'static str> {
    if mods.intersects(
        ModifierType::SHIFT_MASK
            | ModifierType::CONTROL_MASK
            | ModifierType::ALT_MASK
            | ModifierType::SUPER_MASK
            | ModifierType::META_MASK,
    ) {
        return None;
    }
    match key {
        Key::Up | Key::KP_Up => Some("up"),
        Key::Down | Key::KP_Down => Some("down"),
        Key::Left | Key::KP_Left => Some("left"),
        Key::Right | Key::KP_Right => Some("right"),
        Key::Return | Key::KP_Enter => Some("enter"),
        Key::Escape => Some("escape"),
        _ => None,
    }
}

/// Whether a key pressed on the terminal output belongs in the input:
/// text, paste, and the keys the worker receives.
fn for_input(key: Key, mods: ModifierType) -> bool {
    let command = ModifierType::CONTROL_MASK
        | ModifierType::ALT_MASK
        | ModifierType::SUPER_MASK
        | ModifierType::META_MASK;
    if mods.intersection(command) == ModifierType::CONTROL_MASK {
        return matches!(key, Key::v | Key::V);
    }
    !mods.intersects(command)
        && (navigation(key, mods).is_some() || key.to_unicode().is_some_and(|c| !c.is_control()))
}

// One in-flight request per terminal, including local compatibility sends.
// An uncertain result invalidates any subsequent selection/confirmation.
struct Keys {
    ui: Weak<Ui>,
    bar: glib::WeakRef<gtk4::Box>,
    task: String,
    attempt: String,
    overflow: Cell<bool>,
    pending: RefCell<VecDeque<&'static str>>,
}

impl Keys {
    fn push(self: &Rc<Self>, key: &'static str) {
        if self.overflow.get() {
            return;
        }
        let mut queue = self.pending.borrow_mut();
        if queue.len() >= 12 {
            queue.truncate(1);
            self.overflow.set(true);
            if let Some(ui) = self.ui.upgrade() {
                set_status(
                    &ui,
                    tr!(
                        "端末入力が混み合っています。選択位置を確認してください。",
                        "Terminal input is busy. Check the selection."
                    ),
                );
            }
            return;
        }
        queue.push_back(key);
        if queue.len() == 1 {
            drop(queue);
            self.send();
        }
    }

    fn send(self: &Rc<Self>) {
        let (Some(ui), Some(bar)) = (self.ui.upgrade(), self.bar.upgrade()) else {
            return;
        };
        if !bar.is_mapped() || !can_mutate(&ui) {
            self.pending.borrow_mut().clear();
            return;
        }
        let key = self.pending.borrow()[0];
        let params = json!({"task_id":self.task,"attempt_id":self.attempt,"key":key});
        let input = self.clone();
        let target = ui.clone();
        super::call_async(
            &ui,
            "send_worker_key",
            params.clone(),
            super::MUTATION_TIMEOUT,
            move |result| {
                if let Err(e) = &result {
                    if legacy_key(&target, &params, key, &input, e) {
                        return;
                    }
                    super::mark_request_error(&target, e);
                    set_status(
                        &target,
                        &tr_format!(
                            "端末キーの送信を確認できませんでした　{e}",
                            "Could not confirm terminal key delivery: {e}"
                        ),
                    );
                }
                input.finish(&target, result.is_ok());
            },
        );
    }

    fn finish(self: &Rc<Self>, ui: &Rc<Ui>, ok: bool) {
        let mut pending = self.pending.borrow_mut();
        pending.pop_front();
        self.overflow.set(false);
        if !ok {
            pending.clear();
        }
        let more = !pending.is_empty();
        drop(pending);
        if more {
            self.send();
        } else {
            update_terminal_tabs(ui);
        }
    }
}

pub(super) fn controls(
    ui: &Rc<Ui>,
    task: &str,
    attempt: &str,
    screen: &gtk4::ScrolledWindow,
    label: &gtk4::Label,
    entry: &gtk4::Entry,
) -> gtk4::Box {
    let bar = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
    bar.add_css_class("worker-keys");
    let input = Rc::new(Keys {
        ui: Rc::downgrade(ui),
        bar: bar.downgrade(),
        task: task.into(),
        attempt: attempt.into(),
        overflow: Cell::default(),
        pending: RefCell::default(),
    });
    for (caption, key, hint) in [
        ("↑", "up", ("上へ", "Up")),
        ("↓", "down", ("下へ", "Down")),
        ("←", "left", ("左へ", "Left")),
        ("→", "right", ("右へ", "Right")),
        (
            "Enter",
            "enter",
            ("端末の選択を確定", "Confirm terminal selection"),
        ),
        (
            "Esc",
            "escape",
            ("端末に Escape を送信", "Send Escape to terminal"),
        ),
    ] {
        let button = gtk4::Button::with_label(caption);
        crate::language::bind(&button, move |b| {
            b.set_tooltip_text(Some(if crate::language::english() {
                hint.1
            } else {
                hint.0
            }));
        });
        let input = input.clone();
        button.connect_clicked(move |_| input.push(key));
        bar.append(&button);
    }
    // A single click arms the input for this attempt only. Preserve selection
    // and copy gestures on the terminal output.
    let click = gtk4::EventControllerLegacy::new();
    click.set_propagation_phase(gtk4::PropagationPhase::Capture);
    let weak = entry.downgrade();
    let output = label.downgrade();
    click.connect_event(move |_, event| {
        if event.event_type() != gtk4::gdk::EventType::ButtonRelease
            || event
                .downcast_ref::<gtk4::gdk::ButtonEvent>()
                .is_none_or(|ev| ev.button() != 1)
        {
            return glib::Propagation::Proceed;
        }
        let weak = weak.clone();
        let output = output.clone();
        glib::idle_add_local_once(move || {
            if let (Some(entry), Some(label)) = (weak.upgrade(), output.upgrade())
                && entry.is_mapped()
                && label.selection_bounds().is_none()
            {
                entry.grab_focus_without_selecting();
            }
        });
        glib::Propagation::Proceed
    });
    screen.add_controller(click);
    // After selecting text in the output the focus stays there. Typing,
    // pasting and the terminal keys then continue in the input, so the
    // operator never has to click back. Copy and focus keys stay with
    // the output.
    let enter_held = Rc::new(Cell::new(false));
    let held_from_output = enter_held.clone();
    let typed = gtk4::EventControllerKey::new();
    // Before the label's own bindings for arrows and Enter.
    typed.set_propagation_phase(gtk4::PropagationPhase::Capture);
    let from_output = input.clone();
    let weak = entry.downgrade();
    typed.connect_key_pressed(move |controller, key, _, mods| {
        let Some(entry) = weak.upgrade() else {
            return glib::Propagation::Proceed;
        };
        if !entry.is_mapped() || !for_input(key, mods) {
            return glib::Propagation::Proceed;
        }
        entry.grab_focus_without_selecting();
        let text = entry.delegate().and_downcast::<gtk4::Text>();
        match navigation(key, mods) {
            // Escape interrupts an agent. Pressed here it usually means
            // "drop the selection", so it only moves the focus.
            Some("escape") => {}
            Some(name) => {
                // Shared with the input so a held Enter, which repeats
                // there once the focus has moved, is not sent twice.
                if name == "enter" {
                    held_from_output.set(true);
                }
                if entry.text().is_empty() {
                    from_output.push(name);
                } else if name == "enter" {
                    entry.emit_activate();
                }
            }
            // Paste is a shortcut of the text widget, which forwarding
            // a key event does not run.
            None if mods.contains(ModifierType::CONTROL_MASK) => {
                if let Some(text) = text {
                    let _ = text.activate_action("clipboard.paste", None);
                }
            }
            // The text widget, not the entry around it, takes the key;
            // forwarding to the entry drops it.
            None => {
                if let Some(text) = text {
                    controller.forward(&text);
                }
            }
        }
        glib::Propagation::Stop
    });
    screen.add_controller(typed);
    crate::language::bind(entry, |entry| {
        entry.set_placeholder_text(Some(tr!(
            "↑ ↓ ← →  Enter  Esc  ·  文字入力後は Enter で送信",
            "↑ ↓ ← →  Enter  Esc · Type and press Enter to send"
        )));
    });
    let composing = Rc::new(Cell::new(false));
    if let Some(text) = entry.delegate().and_downcast::<gtk4::Text>() {
        let preedit = composing.clone();
        text.connect_preedit_changed(move |_, s| preedit.set(!s.is_empty()));
    }
    let keys = gtk4::EventControllerKey::new();
    keys.set_propagation_phase(gtk4::PropagationPhase::Capture);
    let weak = entry.downgrade();
    let held = enter_held.clone();
    let focus = gtk4::EventControllerFocus::new();
    let reset = held.clone();
    focus.connect_leave(move |_| reset.set(false));
    entry.add_controller(focus);
    keys.connect_key_released(move |_, key, _, _| {
        if matches!(key, Key::Return | Key::KP_Enter) {
            held.set(false);
        }
    });
    keys.connect_key_pressed(move |_, key, _, mods| {
        let Some(entry) = weak.upgrade() else {
            return glib::Propagation::Proceed;
        };
        let Some(name) = navigation(key, mods) else {
            return glib::Propagation::Proceed;
        };
        if name == "enter" && enter_held.replace(true) {
            return glib::Propagation::Stop;
        }
        if !entry.text().is_empty() || composing.get() {
            return glib::Propagation::Proceed;
        }
        input.push(name);
        glib::Propagation::Stop
    });
    entry.add_controller(keys);
    bar
}

fn legacy_key(
    ui: &Rc<Ui>,
    params: &Value,
    key: &'static str,
    input: &Rc<Keys>,
    error: &ClientError,
) -> bool {
    if !matches!(error,ClientError::Daemon{code,message} if code=="invalid_argument" && message=="unknown method send_worker_key")
        || ui.profile.borrow().kind != ConnectionKind::Local
        || !can_mutate(ui)
        || !input.bar.upgrade().is_some_and(|bar| bar.is_mapped())
    {
        return false;
    }
    let state = ui.state.borrow();
    let Some((session, block)) = local_target(
        &state.snapshot,
        params["task_id"].as_str().unwrap_or_default(),
        params["attempt_id"].as_str().unwrap_or_default(),
    ) else {
        return false;
    };
    let mut cmd = std::process::Command::new("rex");
    cmd.args([
        "--autostart=false",
        "--timeout",
        "4s",
        "send-key",
        "-s",
        session,
        "-b",
        block,
        key,
    ]);
    let ui = ui.clone();
    let input = input.clone();
    glib::spawn_future_local(async move {
        let ok =
            gio::spawn_blocking(move || cmd.output().is_ok_and(|out| out.status.success())).await;

        if !matches!(ok, Ok(true)) {
            set_status(
                &ui,
                tr!(
                    "Rex へのキー送信を確認できませんでした。",
                    "Could not confirm key delivery to Rex."
                ),
            );
        }
        input.finish(&ui, matches!(ok, Ok(true)));
    });
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn output_keeps_copy_and_focus_keys_and_passes_typing_on() {
        let none = ModifierType::empty();
        let ctrl = ModifierType::CONTROL_MASK;
        for (key, mods) in [
            (Key::a, none),
            (Key::A, ModifierType::SHIFT_MASK),
            (Key::space, none),
            (Key::Return, none),
            (Key::Up, none),
            (Key::v, ctrl),
            (Key::V, ctrl | ModifierType::SHIFT_MASK),
            (Key::KP_Enter, none),
        ] {
            assert!(for_input(key, mods), "{key:?}");
        }
        for (key, mods) in [
            (Key::c, ctrl),
            (Key::a, ctrl),
            (Key::Tab, none),
            (Key::Shift_L, none),
            (Key::Left, ModifierType::SHIFT_MASK),
            (Key::m, ModifierType::ALT_MASK),
            (Key::v, ctrl | ModifierType::ALT_MASK),
        ] {
            assert!(!for_input(key, mods), "{key:?}");
        }
    }

    #[test]
    fn only_unmodified_navigation_reaches_the_worker() {
        assert_eq!(
            navigation(Key::KP_Enter, ModifierType::empty()),
            Some("enter")
        );
        assert_eq!(navigation(Key::Down, ModifierType::empty()), Some("down"));
        assert_eq!(
            navigation(Key::Escape, ModifierType::empty()),
            Some("escape")
        );
        assert_eq!(navigation(Key::Left, ModifierType::ALT_MASK), None);
        assert_eq!(navigation(Key::Return, ModifierType::SHIFT_MASK), None);
        assert_eq!(navigation(Key::c, ModifierType::CONTROL_MASK), None);
        assert_eq!(navigation(Key::a, ModifierType::empty()), None);
    }
    #[test]
    fn only_the_unique_current_local_attempt_is_eligible() {
        let mut snap = json!({"diagnostics":{"backend":"rex"},
            "tasks":[{"task_id":"t","worker_id":"w","status":"active","attempt":{"attempt_id":"a","state":"running"}}],
            "workers":[{"worker_id":"w","host":"local","active_task_id":"t","rex_session_label":"session",
            "blocks":[{"attempt_id":"old","kind":"agent","state":"open","rex_block_id":"old"},
            {"attempt_id":"a","kind":"agent","state":"open","rex_block_id":"current"}]}]});
        assert_eq!(local_target(&snap, "t", "a"), Some(("session", "current")));
        assert_eq!(local_target(&snap, "t", "old"), None);
        snap["workers"][0]["host"] = json!("remote");
        assert_eq!(local_target(&snap, "t", "a"), None);
        snap["workers"][0]["host"] = json!("local");
        snap["workers"][0]["blocks"][0]["attempt_id"] = json!("a");
        assert_eq!(local_target(&snap, "t", "a"), None);
    }
}
