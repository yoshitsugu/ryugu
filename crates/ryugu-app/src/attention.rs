//! What needs the operator's attention, derived from daemon snapshots:
//! results they have not looked at, inbox items waiting on them, and the
//! desktop notifications for changes between two snapshots.

use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// A task in this status has a result for the operator to look at.
pub fn has_result(status: &str) -> bool {
    matches!(status, "done" | "failed")
}

/// Whether `task` (a snapshot task) has a result the operator has not seen.
/// A daemon without seen tracking sends no `seen` field; nothing is unseen
/// then.
pub fn task_unseen(task: &Value) -> bool {
    has_result(task["status"].as_str().unwrap_or("")) && task["seen"] == false
}

/// Whether `task` stopped without a result and waits for the operator to
/// restart or dismiss it.
pub fn stuck(task: &Value) -> bool {
    task["status"] == "needs_attention" || (task["status"] == "failed" && task_unseen(task))
}

/// A worker can have a newer queued follow-up while it still owns a slot.
pub fn visible_worker(worker: &Value) -> bool {
    worker["active_task_id"].is_string()
        || worker["standby"] == true
        || matches!(
            worker["latest_task_status"].as_str(),
            Some("active" | "cancelling" | "needs_attention")
        )
        || (worker["adopted"] == true && worker["rex_state"] == "online")
        || worker["blocks"]
            .as_array()
            .is_some_and(|blocks| blocks.iter().any(|b| b["kind"] == "sidecar"))
}

pub fn worker_task_id(worker: &Value) -> Option<&str> {
    worker["active_task_id"]
        .as_str()
        .or_else(|| worker["latest_task_id"].as_str())
}

pub fn worker_status(worker: &Value) -> &str {
    worker["active_task_status"]
        .as_str()
        .or_else(|| worker["latest_task_status"].as_str())
        .unwrap_or("")
}

/// Whether the latest task of `worker` (a snapshot worker) has an unseen
/// result.
pub fn worker_unseen(worker: &Value) -> bool {
    has_result(worker["latest_task_status"].as_str().unwrap_or(""))
        && worker["latest_task_seen"] == false
}

/// Whether the latest task of `worker` has a result the operator has seen.
/// False for an older daemon, so its rows are not dimmed.
pub fn worker_seen(worker: &Value) -> bool {
    has_result(worker["latest_task_status"].as_str().unwrap_or(""))
        && worker["latest_task_seen"] == true
}

/// Whether `worker` is blocked until the operator answers or acts.
pub fn worker_needs_you(worker: &Value) -> bool {
    match worker_status(worker) {
        "needs_attention" => true,
        "active" => matches!(
            worker["agent_state"].as_str().unwrap_or(""),
            "waiting_permission" | "waiting_question"
        ),
        _ => false,
    }
}

pub fn unseen_count(snap: &Value) -> usize {
    snap["workers"].as_array().map_or(0, |workers| {
        workers.iter().filter(|w| worker_unseen(w)).count()
    })
}

/// Open inbox items, plus tasks that stopped without an inbox item.
pub fn needs_you_count(snap: &Value) -> usize {
    let inbox = snap["inbox"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item["kind"] != "todo" && item["remind_at"].is_null())
        .count();
    let stuck = snap["tasks"]
        .as_array()
        .map_or(0, |tasks| tasks.iter().filter(|t| stuck(t)).count());
    inbox + stuck
}

/// What waits on the operator in every space: the daemon's per-space counts
/// summed, or the one view's own count from a daemon without spaces.
pub fn needs_you_total(snap: &Value) -> usize {
    snap["spaces"].as_array().map_or_else(
        || needs_you_count(snap),
        |spaces| spaces.iter().map(|s| space_count(s, "needs_you")).sum(),
    )
}

/// Unseen results in every space but the muted ones, counted like
/// `needs_you_total`.
pub fn unseen_total(snap: &Value) -> usize {
    snap["spaces"].as_array().map_or_else(
        || unseen_count(snap),
        |spaces| {
            spaces
                .iter()
                .filter(|s| s["muted"] != true)
                .map(|s| space_count(s, "unseen"))
                .sum()
        },
    )
}

/// Whether the space `space_id` is muted: it keeps what needs the operator
/// and its notices of failures, and drops its dot and its notices of work
/// that is done.
fn space_muted(snap: &Value, space_id: Option<&str>) -> bool {
    space_id.is_some_and(|id| {
        snap["spaces"]
            .as_array()
            .and_then(|spaces| spaces.iter().find(|s| s["space_id"] == id))
            .is_some_and(|s| s["muted"] == true)
    })
}

/// What waits on the operator in the spaces other than the one shown.
pub fn needs_you_elsewhere(snap: &Value) -> usize {
    if snap["spaces"].is_array() {
        needs_you_total(snap).saturating_sub(space_count(&snap["space"], "needs_you"))
    } else {
        0
    }
}

/// Open inbox items in every space the snapshot tells of.
pub fn open_request_ids(snap: &Value) -> Vec<String> {
    let (requests, _) = watched(snap);
    requests.into_iter().map(|r| r.request_id).collect()
}

fn space_count(space: &Value, key: &str) -> usize {
    space[key]
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(0)
}

/// The one mark a space shows on the rail, strongest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RailMark {
    /// Items waiting on the operator.
    NeedsYou(usize),
    /// An unseen result or an unread manager reply.
    Unseen,
    None,
}

pub fn rail_mark(space: &Value) -> RailMark {
    match space_count(space, "needs_you") {
        0 if space["muted"] == true => RailMark::None,
        0 if space_count(space, "unseen") > 0 || space["unread"] == true => RailMark::Unseen,
        0 => RailMark::None,
        n => RailMark::NeedsYou(n),
    }
}

/// The inbox item the detail pane shows: the selected one, while it is open.
pub fn shown_request<'a>(snap: &'a Value, selected: Option<&str>) -> Option<&'a Value> {
    let selected = selected?;
    snap["inbox"]
        .as_array()?
        .iter()
        .find(|i| i["request_id"] == selected)
}

/// The task the detail pane shows, with its revision, if its result is
/// unseen. An open inbox selection takes the pane, so nothing is seen then.
/// A stuck task stays unseen: looking at a failure does not resolve it.
pub fn unseen_shown_task(
    snap: &Value,
    selected_request: Option<&str>,
    selected_task: Option<&str>,
) -> Option<(String, i64)> {
    if shown_request(snap, selected_request).is_some() {
        return None;
    }
    unseen_task(snap, selected_task?)
}

/// Of `reports`, the tasks whose result reports the conversation draws, the
/// ones the current snapshot still has with their result unseen. The
/// detail pane's selection does not matter: the conversation can draw a
/// later task of the worker than the one selected.
pub fn unseen_reports(snap: &Value, reports: &[String]) -> Vec<(String, i64)> {
    reports
        .iter()
        .filter_map(|task_id| unseen_task(snap, task_id))
        .collect()
}

fn unseen_task(snap: &Value, task_id: &str) -> Option<(String, i64)> {
    let task = task_by_id(snap, task_id)?;
    if !task_unseen(task) || stuck(task) {
        return None;
    }
    Some((
        task["task_id"].as_str()?.to_owned(),
        task["revision"].as_i64()?,
    ))
}

/// Short waiting time for a list row: `<1m`, `12m`, `2h 5m`, `1d 3h`.
pub fn format_wait(secs: i64) -> String {
    let minutes = secs.max(0) / 60;
    match minutes {
        0 => "<1m".to_owned(),
        1..=59 => format!("{minutes}m"),
        60..=1439 => tr_format!("{}時間{}分", "{}h {}m", minutes / 60, minutes % 60),
        _ => tr_format!("{}日{}時間", "{}d {}h", minutes / 1440, minutes % 1440 / 60),
    }
}

fn worker_title<'a>(snap: &'a Value, worker_id: &str) -> Option<&'a str> {
    snap["workers"]
        .as_array()?
        .iter()
        .find(|w| w["worker_id"] == worker_id)?["title"]
        .as_str()
}

fn task_by_id<'a>(snap: &'a Value, task_id: &str) -> Option<&'a Value> {
    snap["tasks"]
        .as_array()?
        .iter()
        .find(|t| t["task_id"] == task_id)
}

/// Name of whoever is waiting on an inbox item: the worker of its task, or
/// the manager for an item without a task.
pub fn inbox_owner(snap: &Value, item: &Value) -> String {
    let Some(task_id) = item["task_id"].as_str() else {
        return "Chief".to_owned();
    };
    task_by_id(snap, task_id)
        .and_then(|task| task["worker_id"].as_str())
        .and_then(|worker_id| worker_title(snap, worker_id))
        .map_or_else(|| "worker".to_owned(), str::to_owned)
}

fn task_label(snap: &Value, task: &Value) -> String {
    task["worker_id"]
        .as_str()
        .and_then(|worker_id| worker_title(snap, worker_id))
        .or_else(|| task["title"].as_str())
        .unwrap_or("task")
        .to_owned()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
    /// A new inbox item; shown on its own until it is answered.
    Request {
        space_id: Option<String>,
        request_id: String,
        title: String,
        body: String,
    },
    /// A task that failed or needs attention; shown on its own.
    Attention {
        space_id: Option<String>,
        task_id: String,
        title: String,
        body: String,
    },
    /// A task that is done; done tasks share one notification.
    Done { label: String },
}

/// An inbox item as the watch reads it, from any space.
struct WatchedRequest {
    request_id: String,
    space_id: Option<String>,
    kind: String,
    owner: String,
    summary: String,
}

/// A task as the watch reads it, from any space.
struct WatchedTask {
    task_id: String,
    space_id: Option<String>,
    status: String,
    label: String,
    summary: String,
}

fn str_field(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or_default().to_owned()
}

/// What to watch in `snap`: the daemon's list of every space when it sends
/// one, or else the inbox and tasks of the one view an older daemon has.
fn watched(snap: &Value) -> (Vec<WatchedRequest>, Vec<WatchedTask>) {
    let all = &snap["attention"];
    if all.is_object() {
        let requests = all["requests"]
            .as_array()
            .map_or(&[][..], Vec::as_slice)
            .iter()
            .filter_map(|r| {
                Some(WatchedRequest {
                    request_id: r["request_id"].as_str()?.to_owned(),
                    space_id: r["space_id"].as_str().map(str::to_owned),
                    kind: str_field(r, "kind"),
                    owner: if r["task_id"].is_null() {
                        "Chief".to_owned()
                    } else {
                        r["worker"].as_str().unwrap_or("worker").to_owned()
                    },
                    summary: str_field(r, "summary"),
                })
            })
            .collect();
        let tasks = all["tasks"]
            .as_array()
            .map_or(&[][..], Vec::as_slice)
            .iter()
            .filter_map(|t| {
                Some(WatchedTask {
                    task_id: t["task_id"].as_str()?.to_owned(),
                    space_id: t["space_id"].as_str().map(str::to_owned),
                    status: t["status"].as_str()?.to_owned(),
                    label: str_field(t, "label"),
                    summary: str_field(t, "summary"),
                })
            })
            .collect();
        return (requests, tasks);
    }
    let requests = snap["inbox"]
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .filter(|item| item["kind"] != "todo" && item["remind_at"].is_null())
        .filter_map(|item| {
            Some(WatchedRequest {
                request_id: item["request_id"].as_str()?.to_owned(),
                space_id: None,
                kind: str_field(item, "kind"),
                owner: inbox_owner(snap, item),
                summary: item["payload"]["summary"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            })
        })
        .collect();
    let tasks = snap["tasks"]
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .filter_map(|task| {
            Some(WatchedTask {
                task_id: task["task_id"].as_str()?.to_owned(),
                space_id: None,
                status: task["status"].as_str()?.to_owned(),
                label: task_label(snap, task),
                summary: task["result"]["summary"]
                    .as_str()
                    .or_else(|| task["title"].as_str())
                    .unwrap_or_default()
                    .to_owned(),
            })
        })
        .collect();
    (requests, tasks)
}

/// `[name] ` for a notification about `space_id`, while there is more than
/// one space to tell apart; empty otherwise.
pub fn space_prefix(snap: &Value, space_id: Option<&str>) -> String {
    let Some(spaces) = snap["spaces"].as_array() else {
        return String::new();
    };
    if spaces.len() < 2 {
        return String::new();
    }
    space_id
        .and_then(|id| spaces.iter().find(|s| s["space_id"] == id))
        .and_then(|s| s["name"].as_str())
        .map_or_else(String::new, |name| format!("[{name}] "))
}

/// What the previous snapshot held, to tell what is new in the next one.
#[derive(Default)]
pub struct Watch {
    primed: bool,
    requests: HashSet<String>,
    statuses: HashMap<String, String>,
}

impl Watch {
    /// Compares `snap` with the previous snapshot. Returns the notices for
    /// what is new, and the inbox items that have left the inbox. The first
    /// snapshot only records the state, so connecting does not announce
    /// everything that was already waiting.
    pub fn update(&mut self, snap: &Value) -> (Vec<Notice>, Vec<String>) {
        let (items, tasks) = watched(snap);
        let mut notices = Vec::new();
        let mut requests = HashSet::new();
        for item in items {
            requests.insert(item.request_id.clone());
            if !self.primed || self.requests.contains(&item.request_id) {
                continue;
            }
            let prefix = space_prefix(snap, item.space_id.as_deref());
            let title = match item.kind.as_str() {
                "permission" => {
                    tr_format!("{prefix}権限確認　{}", "{prefix}Permission: {}", item.owner)
                }
                _ => tr_format!("{prefix}質問　{}", "{prefix}Question: {}", item.owner),
            };
            notices.push(Notice::Request {
                space_id: item.space_id,
                request_id: item.request_id,
                title,
                body: item.summary,
            });
        }
        let mut statuses = HashMap::new();
        for task in tasks {
            statuses.insert(task.task_id.clone(), task.status.clone());
            if !self.primed || self.statuses.get(&task.task_id) == Some(&task.status) {
                continue;
            }
            let prefix = space_prefix(snap, task.space_id.as_deref());
            let label = task.label;
            if task.status == "done" && space_muted(snap, task.space_id.as_deref()) {
                continue;
            }
            match task.status.as_str() {
                "done" => notices.push(Notice::Done {
                    label: format!("{prefix}{label}"),
                }),
                "failed" => notices.push(Notice::Attention {
                    space_id: task.space_id,
                    task_id: task.task_id,
                    title: tr_format!("{prefix}失敗　{label}", "{prefix}Failed: {label}"),
                    body: task.summary,
                }),
                "needs_attention" => notices.push(Notice::Attention {
                    space_id: task.space_id,
                    task_id: task.task_id,
                    title: tr_format!(
                        "{prefix}要確認　{label}",
                        "{prefix}Needs attention: {label}"
                    ),
                    body: task.summary,
                }),
                _ => {}
            }
        }
        let gone = self.requests.difference(&requests).cloned().collect();
        self.requests = requests;
        self.statuses = statuses;
        self.primed = true;
        (notices, gone)
    }
}

/// Title and body of the one notification that lists finished tasks.
pub fn finished_text(labels: &[String]) -> (String, String) {
    let title = tr_format!("{} 完了", "{} finished", labels.len());
    let body = match labels {
        [] => String::new(),
        [one] => one.clone(),
        [a, b] => format!("{a}, {b}"),
        [a, b, rest @ ..] => tr_format!("{a}、{b}、ほか{}件", "{a}, {b} and {} more", rest.len()),
    };
    (title, body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn snap(inbox: &Value, tasks: &Value) -> Value {
        json!({
            "inbox": inbox,
            "tasks": tasks,
            "workers": [
                {"worker_id": "w1", "title": "auth-tests"},
                {"worker_id": "w2", "title": "csv-import"},
            ],
        })
    }

    #[test]
    fn workers_list_tracks_live_work_and_explicit_standby() {
        for status in ["done", "failed", "cancelled", "queued", "held"] {
            assert!(!visible_worker(
                &json!({"latest_task_status":status,"latest_task_seen":false})
            ));
        }
        let active = json!({"active_task_id":"one","active_task_status":"active","latest_task_id":"two","latest_task_status":"queued","agent_state":"waiting_permission"});
        assert!(visible_worker(&active));
        assert!(worker_needs_you(&active));
        assert_eq!(worker_task_id(&active), Some("one"));
        assert!(visible_worker(
            &json!({"standby":true,"latest_task_status":"done"})
        ));
        assert!(visible_worker(
            &json!({"adopted":true,"rex_state":"online"})
        ));
        assert!(visible_worker(&json!({"blocks":[{"kind":"sidecar"}]})));
        assert!(!visible_worker(
            &json!({"blocks":[{"kind":"agent"}],"latest_task_status":"done"})
        ));
    }

    #[test]
    fn formats_waiting_time() {
        crate::Language::English.activate();
        assert_eq!(format_wait(-5), "<1m");
        assert_eq!(format_wait(59), "<1m");
        assert_eq!(format_wait(60), "1m");
        assert_eq!(format_wait(12 * 60 + 30), "12m");
        assert_eq!(format_wait(3600 + 5 * 60), "1h 5m");
        assert_eq!(format_wait(86_400 + 3 * 3600 + 59), "1d 3h");
    }

    #[test]
    fn unseen_needs_a_finished_status_and_an_explicit_false() {
        assert!(worker_unseen(
            &json!({"latest_task_status": "done", "latest_task_seen": false})
        ));
        assert!(worker_unseen(
            &json!({"latest_task_status": "failed", "latest_task_seen": false})
        ));
        assert!(!worker_unseen(
            &json!({"latest_task_status": "done", "latest_task_seen": true})
        ));
        assert!(!worker_unseen(
            &json!({"latest_task_status": "active", "latest_task_seen": false})
        ));
        // An older daemon does not send the field.
        assert!(!worker_unseen(&json!({"latest_task_status": "done"})));
        assert!(task_unseen(&json!({"status": "done", "seen": false})));
        assert!(!task_unseen(&json!({"status": "done"})));
    }

    #[test]
    fn needs_you_only_while_blocked_on_the_operator() {
        let worker =
            |status: &str, agent: &str| json!({"latest_task_status": status, "agent_state": agent});
        assert!(worker_needs_you(&worker("active", "waiting_permission")));
        assert!(worker_needs_you(&worker("active", "waiting_question")));
        assert!(worker_needs_you(&worker("needs_attention", "")));
        assert!(!worker_needs_you(&worker("active", "busy")));
        // A finished task keeps its last agent state; it no longer waits.
        assert!(!worker_needs_you(&worker("done", "waiting_permission")));
    }

    #[test]
    fn needs_you_counts_open_items_and_stuck_tasks() {
        let s = snap(
            &json!([{"request_id": "r1"}, {"request_id": "r2"}]),
            &json!([
                {"task_id": "t1", "status": "needs_attention"},
                {"task_id": "t2", "status": "failed", "seen": true},
                {"task_id": "t3", "status": "failed", "seen": false},
            ]),
        );
        assert_eq!(needs_you_count(&s), 4);
    }

    #[test]
    fn seen_follows_the_task_the_detail_pane_shows() {
        let s = snap(
            &json!([{"request_id": "r1", "task_id": "t1"}]),
            &json!([
                {"task_id": "t1", "status": "done", "seen": false, "revision": 4},
                {"task_id": "t2", "status": "done", "seen": true, "revision": 2},
                {"task_id": "t3", "status": "failed", "seen": false, "revision": 3},
            ]),
        );
        assert_eq!(unseen_shown_task(&s, None, Some("t3")), None);
        // The open inbox item takes the pane.
        assert_eq!(unseen_shown_task(&s, Some("r1"), Some("t1")), None);
        // An answered item has left the inbox; the task shows again.
        assert_eq!(
            unseen_shown_task(&s, Some("gone"), Some("t1")),
            Some(("t1".into(), 4))
        );
        assert_eq!(unseen_shown_task(&s, None, Some("t2")), None);
        assert_eq!(unseen_shown_task(&s, None, None), None);
    }

    #[test]
    fn seen_follows_the_reports_the_conversation_draws() {
        let s = snap(
            &json!([{"request_id": "r1", "task_id": "t1"}]),
            &json!([
                {"task_id": "t1", "status": "done", "seen": false, "revision": 4},
                {"task_id": "t2", "status": "done", "seen": true, "revision": 2},
                {"task_id": "t3", "status": "failed", "seen": false, "revision": 3},
                {"task_id": "t4", "status": "done", "seen": false, "revision": 7},
            ]),
        );
        let reports = ["t1", "t2", "t3", "t4", "gone"].map(str::to_owned);
        // Each drawn report counts, whatever the inbox or the detail pane
        // shows; a task the snapshot no longer has does not.
        assert_eq!(
            unseen_reports(&s, &reports),
            [("t1".to_owned(), 4), ("t4".to_owned(), 7)]
        );
        assert_eq!(unseen_reports(&s, &[]), []);
    }

    #[test]
    fn inbox_owner_is_the_worker_or_the_manager() {
        let s = snap(
            &json!([]),
            &json!([{"task_id": "t1", "worker_id": "w1", "status": "active"}]),
        );
        assert_eq!(inbox_owner(&s, &json!({"task_id": "t1"})), "auth-tests");
        assert_eq!(inbox_owner(&s, &json!({"task_id": null})), "Chief");
        assert_eq!(inbox_owner(&s, &json!({"task_id": "gone"})), "worker");
    }

    #[test]
    fn first_snapshot_primes_without_notices() {
        let mut watch = Watch::default();
        let s = snap(
            &json!([{"request_id": "r1", "task_id": "t1", "kind": "permission",
                     "payload": {"summary": "Write a file"}}]),
            &json!([{"task_id": "t1", "worker_id": "w1", "status": "failed"}]),
        );
        assert_eq!(watch.update(&s), (vec![], vec![]));
        // The same snapshot again is not news either.
        assert_eq!(watch.update(&s), (vec![], vec![]));
    }

    #[test]
    fn reports_new_requests_failures_and_finishes() {
        crate::Language::English.activate();
        let mut watch = Watch::default();
        watch.update(&snap(
            &json!([{"request_id": "r1", "task_id": "t1", "kind": "permission",
                     "payload": {"summary": "old"}}]),
            &json!([
                {"task_id": "t1", "worker_id": "w1", "status": "active"},
                {"task_id": "t2", "worker_id": "w2", "status": "active"},
            ]),
        ));
        let (notices, gone) = watch.update(&snap(
            &json!([
                {"request_id": "r2", "task_id": "t2", "kind": "question",
                 "payload": {"summary": "Which branch?"}},
                {"request_id": "r3", "task_id": null, "kind": "permission",
                 "payload": {"summary": "Run a command"}},
            ]),
            &json!([
                {"task_id": "t1", "worker_id": "w1", "status": "done"},
                {"task_id": "t2", "worker_id": "w2", "status": "failed",
                 "result": {"summary": "2 tests failed"}},
                {"task_id": "t3", "title": "new task", "status": "needs_attention"},
            ]),
        ));
        assert_eq!(gone, vec!["r1".to_owned()]);
        assert_eq!(
            notices,
            vec![
                Notice::Request {
                    space_id: None,
                    request_id: "r2".into(),
                    title: "Question: csv-import".into(),
                    body: "Which branch?".into(),
                },
                Notice::Request {
                    space_id: None,
                    request_id: "r3".into(),
                    title: "Permission: Chief".into(),
                    body: "Run a command".into(),
                },
                Notice::Done {
                    label: "auth-tests".into()
                },
                Notice::Attention {
                    space_id: None,
                    task_id: "t2".into(),
                    title: "Failed: csv-import".into(),
                    body: "2 tests failed".into(),
                },
                Notice::Attention {
                    space_id: None,
                    task_id: "t3".into(),
                    title: "Needs attention: new task".into(),
                    body: "new task".into(),
                },
            ]
        );
    }

    fn spaces_snap(attention: &Value) -> Value {
        json!({
            "space": {"space_id": "s_home", "name": "default", "needs_you": 1},
            "spaces": [
                {"space_id": "s_home", "name": "default", "needs_you": 1, "unseen": 0},
                {"space_id": "s_work", "name": "work", "needs_you": 2, "unseen": 3},
            ],
            // This space's own lists are not what the watch reads.
            "inbox": [],
            "tasks": [],
            "attention": attention,
        })
    }

    #[test]
    fn counts_every_space_and_the_others() {
        let s = spaces_snap(&json!({"requests": [], "tasks": []}));
        assert_eq!(needs_you_total(&s), 3);
        assert_eq!(unseen_total(&s), 3);
        assert_eq!(needs_you_elsewhere(&s), 2);
        // An older daemon has one view and no other spaces.
        let old = snap(
            &json!([{"request_id": "r1", "task_id": null, "kind": "question"}]),
            &json!([]),
        );
        assert_eq!(needs_you_total(&old), 1);
        assert_eq!(needs_you_elsewhere(&old), 0);
    }

    #[test]
    fn rail_mark_prefers_what_needs_you() {
        assert_eq!(
            rail_mark(&json!({"needs_you": 2, "unseen": 1})),
            RailMark::NeedsYou(2)
        );
        assert_eq!(
            rail_mark(&json!({"needs_you": 0, "unseen": 1})),
            RailMark::Unseen
        );
        assert_eq!(rail_mark(&json!({"unread": true})), RailMark::Unseen);
        assert_eq!(
            rail_mark(&json!({"needs_you": 0, "unread": false})),
            RailMark::None
        );
    }

    #[test]
    fn watches_every_space_and_names_it() {
        crate::Language::English.activate();
        let mut watch = Watch::default();
        watch.update(&spaces_snap(&json!({"requests": [], "tasks": []})));
        let next = spaces_snap(&json!({
            "requests": [
                {"request_id": "r1", "task_id": "t1", "kind": "permission",
                 "summary": "Write a file", "space_id": "s_work", "worker": "csv-import"},
                {"request_id": "r2", "task_id": null, "kind": "question",
                 "summary": "Which repo?", "space_id": "s_home", "worker": null},
            ],
            "tasks": [
                {"task_id": "t2", "status": "failed", "space_id": "s_work",
                 "label": "auth-tests", "summary": "2 tests failed"},
                {"task_id": "t3", "status": "done", "space_id": "s_home",
                 "label": "docs", "summary": "ok"},
            ],
        }));
        let (notices, _) = watch.update(&next);
        assert_eq!(
            notices,
            vec![
                Notice::Request {
                    space_id: Some("s_work".into()),
                    request_id: "r1".into(),
                    title: "[work] Permission: csv-import".into(),
                    body: "Write a file".into(),
                },
                Notice::Request {
                    space_id: Some("s_home".into()),
                    request_id: "r2".into(),
                    title: "[default] Question: Chief".into(),
                    body: "Which repo?".into(),
                },
                Notice::Attention {
                    space_id: Some("s_work".into()),
                    task_id: "t2".into(),
                    title: "[work] Failed: auth-tests".into(),
                    body: "2 tests failed".into(),
                },
                Notice::Done {
                    label: "[default] docs".into()
                },
            ]
        );
        assert_eq!(open_request_ids(&next), vec!["r1", "r2"]);
        // One space is nothing to tell apart.
        let one = json!({"spaces": [{"space_id": "s_home", "name": "default"}]});
        assert_eq!(space_prefix(&one, Some("s_home")), "");
    }

    #[test]
    fn a_muted_space_keeps_only_what_needs_you() {
        crate::Language::English.activate();
        assert_eq!(
            rail_mark(&json!({"needs_you": 0, "unseen": 1, "unread": true, "muted": true})),
            RailMark::None
        );
        assert_eq!(
            rail_mark(&json!({"needs_you": 2, "muted": true})),
            RailMark::NeedsYou(2)
        );
        let mut muted = spaces_snap(&json!({"requests": [], "tasks": []}));
        muted["spaces"][1]["muted"] = json!(true);
        assert_eq!(unseen_total(&muted), 0);
        assert_eq!(needs_you_total(&muted), 3);

        let mut watch = Watch::default();
        watch.update(&muted);
        muted["attention"] = json!({
            "requests": [
                {"request_id": "r1", "task_id": "t1", "kind": "permission",
                 "summary": "Write a file", "space_id": "s_work", "worker": "csv-import"},
            ],
            "tasks": [
                {"task_id": "t2", "status": "failed", "space_id": "s_work",
                 "label": "auth-tests", "summary": "2 tests failed"},
                {"task_id": "t3", "status": "done", "space_id": "s_work",
                 "label": "docs", "summary": "ok"},
                {"task_id": "t4", "status": "needs_attention", "space_id": "s_work",
                 "label": "deploy", "summary": "stuck"},
            ],
        });
        let titles: Vec<String> = watch
            .update(&muted)
            .0
            .into_iter()
            .map(|notice| match notice {
                Notice::Request { title, .. } | Notice::Attention { title, .. } => title,
                Notice::Done { label } => label,
            })
            .collect();
        assert_eq!(
            titles,
            [
                "[work] Permission: csv-import",
                "[work] Failed: auth-tests",
                "[work] Needs attention: deploy"
            ]
        );
    }

    #[test]
    fn finished_text_lists_two_names_then_a_count() {
        crate::Language::English.activate();
        let names = |n: usize| (1..=n).map(|i| format!("w{i}")).collect::<Vec<_>>();
        assert_eq!(finished_text(&names(1)), ("1 finished".into(), "w1".into()));
        assert_eq!(finished_text(&names(2)).1, "w1, w2");
        assert_eq!(
            finished_text(&names(4)),
            ("4 finished".into(), "w1, w2 and 2 more".into())
        );
    }
}
