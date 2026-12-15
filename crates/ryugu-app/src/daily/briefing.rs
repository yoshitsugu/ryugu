//! Derive the next action from this space's live facts. Prose on the
//! card may explain a recommendation but cannot change its urgency.
use super::{Value, field, items};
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
    let mut rows = items(&s["inbox"]).iter().collect::<Vec<_>>();
    rows.sort_by_cached_key(|r| {
        let urgency = if r["remind_at"].is_number() {
            5
        } else if r["kind"] == "permission" {
            0
        } else if waiting(s, r) {
            1
        } else if releases(r) > 0 {
            2
        } else if r["kind"] == "todo" {
            4
        } else {
            3
        };
        (
            urgency,
            r["remind_at"].as_i64(),
            Reverse(releases(r)),
            r["created_at"].as_i64(),
        )
    });
    rows
}

pub(super) fn reason(s: &Value, r: &Value) -> String {
    if r["kind"] == "permission" {
        return "実行する操作と対象を確認してください。".into();
    }
    if waiting(s, r) {
        return "回答を待つ作業が実行枠を使っています。".into();
    }
    let n = releases(r);
    if n > 0 {
        return if s["paused"] == true {
            format!("選ぶと{n}件を登録。キューは停止中です。")
        } else {
            format!("この判断で{n}件をキューに登録できます。")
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
    let stuck = tasks
        .iter()
        .filter(|t| t["status"] == "needs_attention")
        .count();
    if let Some(r) = rows.first()
        && open > 0
    {
        let priority = if r["kind"] == "permission" {
            "権限の確認"
        } else if waiting(s, r) {
            "回答待ちの作業"
        } else {
            "判断"
        };
        return (
            if open + stuck == 1 {
                format!("{priority}が1件あります")
            } else {
                format!("要対応{}件　まずは{priority}", open + stuck)
            },
            reason(s, r),
        );
    }
    if stuck > 0 {
        return (
            format!("{stuck}件の作業に確認が必要です"),
            "作業状況で停止の原因を確認してください。".into(),
        );
    }
    if s["workflow_supported"] == true && !s["workflow"].is_object() {
        return ("確認事項を読み込んでいます…".into(), String::new());
    }
    let pending = s["workflow"]["unchecked"].as_u64().unwrap_or(0);
    if pending > 0 {
        return (
            format!("次は完了報告の確認　{pending}件"),
            "回答待ちの質問はありません。".into(),
        );
    }
    let deferred = rows.iter().filter(|r| r["remind_at"].is_number()).count();
    if let Some(r) = rows.first()
        && r["kind"] == "todo"
    {
        return (
            format!("次は手作業の TODO　{}件", rows.len() - deferred),
            "新しい回答依頼はありません。".into(),
        );
    }
    if deferred > 0 {
        return (
            format!("{deferred}件を保留中"),
            "期限が来ると一覧の上に戻ります。".into(),
        );
    }
    if s["paused"] == true {
        return (
            "キューは停止中です".into(),
            "新しい回答依頼はありません。".into(),
        );
    }
    let active = tasks.iter().filter(|t| t["status"] == "active").count();
    let queued = tasks.iter().filter(|t| t["status"] == "queued").count();
    (
        "今すぐの回答は不要です".into(),
        format!("実行中 {active}件　順番待ち {queued}件"),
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
    fn distinguishes_attention_review_and_deferred() {
        let mut s = json!({"tasks":[{"status":"needs_attention"}],"inbox":[{"kind":"question","remind_at":90}],"workflow":{"unchecked":3}});
        assert!(summary(&s, &ordered(&s)).0.contains("確認が必要"));
        s["tasks"] = json!([]);
        assert!(summary(&s, &ordered(&s)).0.contains("完了報告"));
        s["workflow"]["unchecked"] = json!(0);
        assert!(summary(&s, &ordered(&s)).0.contains("保留中"));
    }
}
