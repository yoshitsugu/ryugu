//! Derive the next action from this space's live facts. Prose on the
//! card may explain a recommendation but cannot change its urgency.
use super::{Value, attention, field, items};
use std::cmp::Reverse;

pub(super) fn waiting(s: &Value, r: &Value) -> bool {
    r["attempt_id"].is_string()
        && items(&s["tasks"]).iter().any(|t| {
            t["task_id"] == r["task_id"]
                && t["status"] == "active"
                && t["attempt"]["attempt_id"] == r["attempt_id"]
                && matches!(
                    field(&t["attempt"], "agent_state"),
                    "waiting_question" | "waiting_permission"
                )
        })
}

fn releases(r: &Value) -> usize {
    if r["kind"] == "decision" {
        items(&r["payload"]["work"]).len()
    } else {
        0
    }
}

pub(super) fn ordered(s: &Value) -> Vec<&Value> {
    let mut rows = items(&s["inbox"])
        .iter()
        .chain(items(&s["reopen_candidates"]))
        .chain(items(&s["tasks"]).iter().filter(|t| attention::stuck(t)))
        .collect::<Vec<_>>();
    rows.sort_by_cached_key(|r| {
        let urgency = if r["remind_at"].is_number() {
            6
        } else if attention::stuck(r) {
            4
        } else if r["kind"] == "permission" {
            0
        } else if waiting(s, r) {
            1
        } else if releases(r) > 0 {
            2
        } else if r["kind"] == "todo" {
            5
        } else {
            3
        };
        // TODOs without a priority sort after C.
        let priority = r["payload"]["priority"].as_str().unwrap_or("Z").to_owned();
        (
            urgency,
            r["remind_at"].as_i64(),
            Reverse(releases(r)),
            priority,
            r["created_at"].as_i64(),
        )
    });
    rows
}

/// Requests and stuck tasks share the list, so each is known by its own id.
pub(super) fn id(r: &Value) -> &str {
    r["request_id"]
        .as_str()
        .unwrap_or_else(|| field(r, "task_id"))
}

pub(super) fn title(r: &Value) -> &str {
    if r["request_id"].is_string() {
        field(&r["payload"], "summary")
    } else {
        field(r, "title")
    }
}

/// The row that moved up into the answered one's `place`, so items skipped on
/// purpose come back only after the rest.
pub(super) fn next<'a>(rows: &[&'a Value], place: usize) -> Option<&'a Value> {
    let open = |r: &&&Value| r["remind_at"].is_null();
    rows.iter()
        .skip(place)
        .find(open)
        .or_else(|| rows.iter().find(open))
        .copied()
}

pub(super) fn reason(s: &Value, r: &Value) -> String {
    if r["kind"] == "permission" {
        return tr!(
            "実行する操作と対象を確認してください。",
            "Check the action and its target."
        )
        .into();
    }
    if waiting(s, r) {
        return tr!(
            "回答を待つ作業が実行枠を使っています。",
            "A worker waiting for your answer still occupies a slot."
        )
        .into();
    }
    let n = releases(r);
    if n > 0 {
        return if s["paused"] == true {
            tr_format!(
                "選ぶと{n}件を登録。キューは停止中です。",
                "This queues {n} tasks. The queue is paused."
            )
        } else {
            tr_format!(
                "この判断で{n}件をキューに登録できます。",
                "This decision can queue {n} tasks."
            )
        };
    }
    let q = &r["payload"];
    let why = field(&q["explanation"], "why_now");
    if why.is_empty() {
        field(q, "impact").to_owned()
    } else {
        why.to_owned()
    }
}

pub(super) fn summary(s: &Value, rows: &[&Value]) -> (String, String) {
    let tasks = items(&s["tasks"]);
    let open = rows
        .iter()
        .filter(|r| r["kind"] != "todo" && r["remind_at"].is_null())
        .count();
    let stuck = rows.iter().filter(|r| attention::stuck(r)).count();
    if let Some(r) = rows.first()
        && open > stuck
    {
        let priority = if r["kind"] == "permission" {
            tr!("権限の確認", "Review a permission request")
        } else if waiting(s, r) {
            tr!("回答待ちの作業", "A worker is waiting for your answer")
        } else {
            tr!("判断", "Make a decision")
        };
        return (
            if open == 1 {
                tr_format!("{priority}が1件あります", "{priority}")
            } else {
                tr_format!(
                    "要対応{open}件　まずは{priority}",
                    "Needs you: {open} · {priority}"
                )
            },
            reason(s, r),
        );
    }
    if stuck > 0 {
        return (
            tr_format!("{stuck}件の作業に確認が必要です", "Tasks to check: {stuck}"),
            tr!(
                "原因を見て、やり直すか終えるかを選んでください。",
                "Check the cause, then retry or dismiss."
            )
            .into(),
        );
    }
    if s["workflow_supported"] == true && !s["workflow"].is_object() {
        return (
            tr!("確認事項を読み込んでいます…", "Loading items…").into(),
            String::new(),
        );
    }
    let pending = s["workflow"]["unchecked"].as_u64().unwrap_or(0);
    if pending > 0 {
        return (
            tr_format!(
                "次は完了報告の確認　{pending}件",
                "Reports to review: {pending}"
            ),
            tr!("回答待ちの質問はありません。", "No questions waiting.").into(),
        );
    }
    let deferred = rows.iter().filter(|r| r["remind_at"].is_number()).count();
    if let Some(r) = rows.first()
        && r["kind"] == "todo"
        && r["remind_at"].is_null()
    {
        return (
            tr_format!(
                "次は手作業の TODO　{}件",
                "Personal TODOs: {}",
                rows.len() - deferred
            ),
            tr!("新しい回答依頼はありません。", "No new requests.").into(),
        );
    }
    if deferred > 0 {
        return (
            tr_format!("{deferred}件を保留中", "Deferred: {deferred}"),
            tr!("期限が来ると一覧の上に戻ります。", "Items return when due.").into(),
        );
    }
    if s["paused"] == true {
        return (
            tr!("キューは停止中です", "Queue paused").into(),
            tr!("新しい回答依頼はありません。", "No new requests.").into(),
        );
    }
    let active = tasks.iter().filter(|t| t["status"] == "active").count();
    let queued = tasks.iter().filter(|t| t["status"] == "queued").count();
    (
        tr!("今すぐの回答は不要です", "No action needed").into(),
        tr_format!(
            "実行中 {active}件　順番待ち {queued}件",
            "Running: {active} · Queued: {queued}"
        ),
    )
}

pub(super) fn owner<'a>(s: &'a Value, r: &Value) -> &'a str {
    items(&s["tasks"])
        .iter()
        .find(|t| t["task_id"].is_string() && t["task_id"] == r["task_id"])
        .map_or("", |t| field(t, "title"))
}

// Only explicitly selected recipients get the same free-text answer.
// The displayed question and its immutable target travel together.
pub(super) fn recipients(s: &Value, row: &Value) -> Vec<Value> {
    let eligible = |r: &Value| {
        r["kind"] == "question"
            && r["remind_at"].is_null()
            && r["attempt_id"].is_string()
            && items(&s["tasks"]).iter().any(|t| {
                t["task_id"] == r["task_id"]
                    && t["status"] == "active"
                    && t["attempt"]["attempt_id"] == r["attempt_id"]
                    && t["attempt"]["agent_state"] == "waiting_question"
            })
    };
    if s["batch_answers_supported"] != true || !eligible(row) {
        return vec![];
    }
    items(&s["inbox"])
        .iter()
        .filter(|r| r["attempt_id"] != row["attempt_id"] && eligible(r))
        .map(|r| serde_json::json!({"title":owner(s,r),"row":r}))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn batch_requires_distinct_current_workers_and_explicit_support() {
        let mut s = json!({"tasks":[
            {"task_id":"a","status":"active","attempt":{"attempt_id":"1","agent_state":"waiting_question"}},
            {"task_id":"b","status":"active","attempt":{"attempt_id":"2","agent_state":"waiting_question"}}
        ],"inbox":[
            {"kind":"question","task_id":"a","attempt_id":"1"},
            {"kind":"question","task_id":"b","attempt_id":"2"},
            {"kind":"question","task_id":"b","attempt_id":"old"},
            {"kind":"permission","task_id":"b","attempt_id":"2"},
            {"kind":"question","task_id":"b","attempt_id":"2","remind_at":90}
        ]});
        let row = s["inbox"][0].clone();
        assert_eq!(recipients(&s, &row), Vec::<Value>::new());
        s["batch_answers_supported"] = json!(true);
        let candidates = recipients(&s, &row);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0]["row"], s["inbox"][1]);
        s["tasks"][0]["attempt"]["agent_state"] = json!("waiting_permission");
        assert_eq!(recipients(&s, &row), Vec::<Value>::new());
    }

    #[test]
    fn rank_uses_live_attempt_and_not_model_urgency() {
        let mut s = json!({"tasks":[{"task_id":"t","status":"active","attempt":{"attempt_id":"a","agent_state":"waiting_question"}}],"inbox":[
            {"kind":"todo"},{"kind":"decision","payload":{"work":[{}]}},
            {"kind":"question","task_id":"t","attempt_id":"a"},
            {"kind":"decision","payload":{"work":[{},{}]}},
            {"kind":"decision","remind_at":99,"payload":{"work":[{},{},{}]}},
            {"kind":"permission"}]});
        assert_eq!(ordered(&s)[0]["kind"], "permission");
        s["inbox"].as_array_mut().unwrap().pop();
        assert_eq!(ordered(&s)[0]["kind"], "question");
        s["tasks"][0]["attempt"]["attempt_id"] = json!("new");
        let rows = ordered(&s);
        assert_eq!(releases(rows[0]), 2);
        assert!(summary(&s, &rows).1.contains("2件"));
        assert_eq!(rows.last().unwrap()["remind_at"], 99);
    }
    #[test]
    fn only_snoozed_todos_do_not_offer_zero_tasks() {
        let s = json!({"inbox":[{"kind":"todo","remind_at":100}]});
        assert_eq!(summary(&s, &ordered(&s)).0, "1件を保留中");
    }

    #[test]
    fn unseen_failure_waits_below_questions_and_above_todos() {
        let mut s = json!({"tasks":[
            {"task_id":"t","title":"batch","status":"failed","seen":false}],
            "inbox":[{"request_id":"q","kind":"todo"},{"request_id":"r","kind":"question"}]});
        let ids = |s: &Value| {
            ordered(s)
                .iter()
                .map(|r| id(r).to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&s), ["r", "t", "q"]);
        assert!(summary(&s, &ordered(&s)).0.contains("要対応2件"));
        s["tasks"][0]["seen"] = json!(true);
        assert_eq!(ids(&s), ["r", "q"]);
    }
    #[test]
    fn next_keeps_the_place_then_returns_to_skipped_items() {
        let (a, b) = (json!({"request_id":"a"}), json!({"request_id":"b"}));
        let later = json!({"request_id":"c","remind_at":9});
        let rows = [&a, &b, &later];
        assert_eq!(next(&rows, 1), Some(&b));
        assert_eq!(next(&rows, 2), Some(&a));
        assert_eq!(next(&[&later], 0), None);
    }
    #[test]
    fn equal_priority_keeps_oldest_first_and_pause_does_not_promise_a_start() {
        let s = json!({"paused":true,"inbox":[
            {"created_at":80,"kind":"decision","payload":{"work":[{}]}},
            {"created_at":20,"kind":"decision","payload":{"work":[{}]}},
            {"created_at":10,"kind":"todo"}]});
        let rows = ordered(&s);
        assert_eq!(rows[0]["created_at"], 20);
        assert!(summary(&s, &rows).1.contains("停止中"));
    }
    #[test]
    fn todos_sort_by_priority_then_age() {
        let s = json!({"inbox":[
            {"created_at":1,"kind":"todo"},
            {"created_at":2,"kind":"todo","payload":{"priority":"B"}},
            {"created_at":3,"kind":"todo","payload":{"priority":"A"}},
            {"created_at":4,"kind":"todo","payload":{"priority":"A"}}]});
        let order = ordered(&s)
            .iter()
            .map(|r| r["created_at"].as_i64().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(order, [3, 4, 2, 1]);
    }
    #[test]
    fn distinguishes_attention_review_and_deferred() {
        let mut s = json!({"tasks":[{"status":"needs_attention"}],"inbox":[{"kind":"question","remind_at":90}],"workflow":{"unchecked":3}});
        assert!(summary(&s, &ordered(&s)).0.contains("確認が必要"));
        s["tasks"] = json!([]);
        assert!(summary(&s, &ordered(&s)).0.contains("完了報告"));
        s["workflow"]["unchecked"] = json!(0);
        assert!(summary(&s, &ordered(&s)).0.contains("保留中"));
    }
}
