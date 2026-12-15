//! Compatibility while a live local worker prevents restarting an older
//! daemon. Only an explicit "unknown method" proves no key was delivered.
//! Never retry a timeout, a rejection, or a remote operation.
use super::{
    ClientError, ConnectionKind, Ui, Value, can_mutate, gio, glib, set_status, update_terminal_tabs,
};
use gtk4::prelude::*;
use std::rc::Rc;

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

pub(super) fn legacy_key(
    ui: &Rc<Ui>,
    params: &Value,
    key: &'static str,
    bar: &gtk4::Box,
    error: &ClientError,
) -> bool {
    if !matches!(error,ClientError::Daemon{code,message} if code=="invalid_argument" && message=="unknown method send_worker_key")
        || ui.profile.borrow().kind != ConnectionKind::Local
        || !can_mutate(ui)
        || !bar.is_mapped()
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
    let bar = bar.clone();
    glib::spawn_future_local(async move {
        let ok =
            gio::spawn_blocking(move || cmd.output().is_ok_and(|out| out.status.success())).await;
        bar.set_sensitive(true);
        if !matches!(ok, Ok(true)) {
            set_status(&ui, "Rex へのキー送信を確認できませんでした。");
        }
        update_terminal_tabs(&ui);
    });
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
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
