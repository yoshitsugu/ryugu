//! Best-effort presentation only. This path never dispatches manager actions,
//! reserves a worker slot, or mutates the worker's report/review revision.
use super::{Daemon, Value, lock_unpoisoned, run_command_timeout};
use serde::Deserialize;
use std::{
    collections::HashSet,
    panic::{AssertUnwindSafe, catch_unwind},
    process::Command,
    sync::Mutex,
    time::Duration,
};

pub fn needed(result: &Value) -> bool {
    let s = result["summary"].as_str().unwrap_or_default();
    s.chars().count() > 240
        || s.lines().filter(|l| !l.trim().is_empty()).count() >= 3
        || s.matches("PR #").count() > 1
}

#[derive(Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Digest {
    lead: String,
    actions: Vec<String>,
    context: String,
}

fn parse(raw: &[u8]) -> Option<Value> {
    let d: Digest = serde_json::from_slice(raw).ok()?;
    let short = |s: &str, n| {
        !s.trim().is_empty() && s.chars().count() <= n && !s.chars().any(char::is_control)
    };
    if !short(&d.lead, 120)
        || d.actions.len() > 3
        || !d.actions.iter().all(|a| short(a, 140))
        || (!d.context.is_empty() && !short(&d.context, 180))
    {
        return None;
    }
    serde_json::to_value(d).ok()
}

/// Run one queued digest and always clear its pending entry.
///
/// Digests are best-effort presentation, so a panic in the summarizer
/// must not kill the single digest thread: without this guard the
/// panicking attempt would keep its `digest_pending` entry (the GUI
/// would show "summarizing" until restart) and every later digest
/// would be silently dropped when `try_send` found no receiver.
/// Catching the unwind is safe here because the summarizer holds no
/// lock across the call — the store lock is only taken inside
/// `summarize` for single reads/writes and recovers from poisoning
/// via `lock_unpoisoned`, and `pending` is only touched below.
pub fn run_one(
    pending: &Mutex<HashSet<String>>,
    attempt: &str,
    summarize: impl FnOnce() -> Result<(), String>,
) {
    match catch_unwind(AssertUnwindSafe(summarize)) {
        Ok(Ok(())) => {}
        Ok(Err(reason)) => eprintln!("manager digest unavailable: {reason}"),
        Err(_) => eprintln!("manager digest unavailable: summarizer panicked; continuing"),
    }
    lock_unpoisoned(pending, "digest pending").remove(attempt);
}

pub fn summarize(daemon: &Daemon, attempt: &str) -> Result<(), String> {
    let Some(input) = daemon
        .lock_store()
        .digest_input(attempt)
        .map_err(|_| "read")?
    else {
        return Ok(());
    };
    let bytes = serde_json::to_vec(&input).map_err(|_| "encode")?;
    // Never summarize a truncated report that might omit a caveat.
    if bytes.len() > 16_384 {
        return Ok(());
    }
    let argv = &daemon.cfg.reception_argv;
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]).arg("--digest");
    let out = run_command_timeout(cmd, Some(&bytes), Duration::from_secs(60), 16_384)
        .map_err(|_| "timeout or IO")?;
    if !out.status.success() {
        return Err("command".into());
    }
    let digest = parse(&out.stdout).ok_or("invalid response")?;
    daemon
        .lock_store()
        .save_digest(attempt, &digest)
        .map_err(|_| "save".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn skip_simple_reports_and_reject_actions() {
        assert!(!needed(&json!({"summary":"完了しました。"})));
        assert!(needed(&json!({"summary":"PR #1: pending\nPR #2: done"})));
        assert!(parse(br#"{"lead":"one","context":"","actions":["PR #1"]}"#).is_some());
        assert!(parse(br#"{"type":"enqueue","lead":"one","context":"","actions":[]}"#).is_none());
        assert!(parse(br#"{"lead":"one","context":"","actions":["a","b","c","d"]}"#).is_none());
    }

    #[test]
    fn panicking_summarizer_clears_pending_and_later_digests_still_run() {
        let pending = Mutex::new(HashSet::from(["a1".to_owned(), "a2".to_owned()]));
        run_one(&pending, "a1", || panic!("simulated summarizer panic"));
        // The panicking attempt no longer shows as "summarizing", and
        // other queued attempts are untouched.
        assert_eq!(*pending.lock().unwrap(), HashSet::from(["a2".to_owned()]));
        // The thread survives: a later digest runs and clears normally,
        // and an ordinary error clears its entry too.
        run_one(&pending, "a2", || Ok(()));
        assert!(pending.lock().unwrap().is_empty());
        pending.lock().unwrap().insert("a3".to_owned());
        run_one(&pending, "a3", || Err("command".into()));
        assert!(pending.lock().unwrap().is_empty());
    }
}
