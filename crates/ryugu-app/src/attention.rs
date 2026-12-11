//! What needs the operator's attention, derived from daemon snapshots:
//! results they have not looked at, inbox items waiting on them, and the
//! desktop notifications for changes between two snapshots.

use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// A task in this status has a result for the operator to look at.
pub fn is_finished(status: &str) -> bool {
    matches!(status, "done" | "failed")
}

/// Whether `task` (a snapshot task) has a result the operator has not seen.
/// A daemon without seen tracking sends no `seen` field; nothing is unseen
/// then.
pub fn task_unseen(task: &Value) -> bool {
    is_finished(task["status"].as_str().unwrap_or("")) && task["seen"] == false
}

/// Whether the latest task of `worker` (a snapshot worker) has an unseen
/// result.
pub fn worker_unseen(worker: &Value) -> bool {
    is_finished(worker["latest_task_status"].as_str().unwrap_or(""))
        && worker["latest_task_seen"] == false
}

/// Whether `worker` is blocked until the operator answers or acts.
pub fn worker_needs_you(worker: &Value) -> bool {
    match worker["latest_task_status"].as_str().unwrap_or("") {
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

/// Every open inbox item waits on the operator.
pub fn needs_you_count(snap: &Value) -> usize {
    snap["inbox"].as_array().map_or(0, Vec::len)
}

/// Short waiting time for a list row: `<1m`, `12m`, `2h 5m`, `1d 3h`.
pub fn format_wait(secs: i64) -> String {
    let minutes = secs.max(0) / 60;
    match minutes {
        0 => "<1m".to_owned(),
        1..=59 => format!("{minutes}m"),
        60..=1439 => format!("{}h {}m", minutes / 60, minutes % 60),
        _ => format!("{}d {}h", minutes / 1440, minutes % 1440 / 60),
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
        return "manager".to_owned();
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
        request_id: String,
        title: String,
        body: String,
    },
    /// A task that failed or needs attention; shown on its own.
    Failed {
        task_id: String,
        title: String,
        body: String,
    },
    /// A task that finished; finished tasks share one notification.
    Finished { label: String },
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
        let items = snap["inbox"].as_array().map_or(&[][..], Vec::as_slice);
        let tasks = snap["tasks"].as_array().map_or(&[][..], Vec::as_slice);
        let mut notices = Vec::new();
        let mut requests = HashSet::new();
        for item in items {
            let Some(request_id) = item["request_id"].as_str() else {
                continue;
            };
            requests.insert(request_id.to_owned());
            if !self.primed || self.requests.contains(request_id) {
                continue;
            }
            let owner = inbox_owner(snap, item);
            let title = match item["kind"].as_str() {
                Some("permission") => format!("🔐 Permission: {owner}"),
                _ => format!("❓ Question: {owner}"),
            };
            notices.push(Notice::Request {
                request_id: request_id.to_owned(),
                title,
                body: item["payload"]["summary"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            });
        }
        let mut statuses = HashMap::new();
        for task in tasks {
            let (Some(task_id), Some(status)) = (task["task_id"].as_str(), task["status"].as_str())
            else {
                continue;
            };
            statuses.insert(task_id.to_owned(), status.to_owned());
            if !self.primed || self.statuses.get(task_id).map(String::as_str) == Some(status) {
                continue;
            }
            let label = task_label(snap, task);
            let summary = task["result"]["summary"]
                .as_str()
                .or_else(|| task["title"].as_str())
                .unwrap_or_default()
                .to_owned();
            match status {
                "done" => notices.push(Notice::Finished { label }),
                "failed" => notices.push(Notice::Failed {
                    task_id: task_id.to_owned(),
                    title: format!("❌ Failed: {label}"),
                    body: summary,
                }),
                "needs_attention" => notices.push(Notice::Failed {
                    task_id: task_id.to_owned(),
                    title: format!("⚠️ Needs attention: {label}"),
                    body: summary,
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
    let title = format!("✅ {} finished", labels.len());
    let body = match labels {
        [] => String::new(),
        [one] => one.clone(),
        [a, b] => format!("{a}, {b}"),
        [a, b, rest @ ..] => format!("{a}, {b} and {} more", rest.len()),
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
    fn formats_waiting_time() {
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
    fn inbox_owner_is_the_worker_or_the_manager() {
        let s = snap(
            &json!([]),
            &json!([{"task_id": "t1", "worker_id": "w1", "status": "active"}]),
        );
        assert_eq!(inbox_owner(&s, &json!({"task_id": "t1"})), "auth-tests");
        assert_eq!(inbox_owner(&s, &json!({"task_id": null})), "manager");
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
            &json!([{"request_id": "r2", "task_id": "t2", "kind": "question",
                     "payload": {"summary": "Which branch?"}}]),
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
                    request_id: "r2".into(),
                    title: "❓ Question: csv-import".into(),
                    body: "Which branch?".into(),
                },
                Notice::Finished {
                    label: "auth-tests".into()
                },
                Notice::Failed {
                    task_id: "t2".into(),
                    title: "❌ Failed: csv-import".into(),
                    body: "2 tests failed".into(),
                },
                Notice::Failed {
                    task_id: "t3".into(),
                    title: "⚠️ Needs attention: new task".into(),
                    body: "new task".into(),
                },
            ]
        );
    }

    #[test]
    fn finished_text_lists_two_names_then_a_count() {
        let names = |n: usize| (1..=n).map(|i| format!("w{i}")).collect::<Vec<_>>();
        assert_eq!(
            finished_text(&names(1)),
            ("✅ 1 finished".into(), "w1".into())
        );
        assert_eq!(finished_text(&names(2)).1, "w1, w2");
        assert_eq!(
            finished_text(&names(4)),
            ("✅ 4 finished".into(), "w1, w2 and 2 more".into())
        );
    }
}
