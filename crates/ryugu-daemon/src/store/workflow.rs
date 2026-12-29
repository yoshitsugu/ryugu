//! One immutable question can gate multiple new tasks. Its inbox row owns the
//! scope and version; only an explicit operator choice materializes the tasks.
use super::{
    EnqueueRequest, OptionalExtension, SpaceId, Store, StoreError, StoreResult,
    TransactionBehavior, UnvalidatedEnqueueRequest, Value, json, now_secs, params, rejected,
};
use ryugu_core::DecisionPlan;

pub(super) const SCHEMA: &str = "
CREATE INDEX IF NOT EXISTS answered_questions_by_attempt
    ON inbox_items(attempt_id, answered_at DESC) WHERE kind='question' AND status='answered';
CREATE TABLE IF NOT EXISTS answer_groups(
    request_id TEXT PRIMARY KEY REFERENCES inbox_items(request_id) ON DELETE CASCADE,
    group_id TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS decision_work(
    task_id TEXT PRIMARY KEY REFERENCES tasks(id),
    request_id TEXT NOT NULL REFERENCES inbox_items(request_id),
    expected TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS result_checks(
    task_id TEXT NOT NULL REFERENCES tasks(id),
    revision INTEGER NOT NULL,
    outcome TEXT NOT NULL,
    checked_at INTEGER NOT NULL,
    PRIMARY KEY(task_id, revision)
);
CREATE TABLE IF NOT EXISTS diff_checks(
    attempt_id TEXT NOT NULL REFERENCES attempts(id),
    revision INTEGER NOT NULL,
    fingerprint TEXT NOT NULL,
    checked_at INTEGER NOT NULL,
    PRIMARY KEY(attempt_id, revision, fingerprint)
);
CREATE TABLE IF NOT EXISTS daily_cursor(
    space_id TEXT PRIMARY KEY,
    through_seq INTEGER NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS one_plan_per_action ON inbox_items(dedupe_key)
    WHERE kind='decision' AND dedupe_key IS NOT NULL;
CREATE INDEX IF NOT EXISTS todos_by_key ON inbox_items(dedupe_key)
    WHERE kind='todo' AND dedupe_key IS NOT NULL;
";

impl Store {
    pub fn plan(&mut self, space: &SpaceId, key: &str, plan: &DecisionPlan) -> StoreResult<Value> {
        plan.validate()?;
        let payload = json!(plan);
        let existing = self
            .conn
            .query_row(
                "SELECT request_id,payload_json FROM inbox_items
             WHERE kind='decision' AND space_id=?1 AND dedupe_key=?2",
                params![space.as_str(), key],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?;
        if let Some((id, old)) = existing {
            if serde_json::from_str::<Value>(&old).ok().as_ref() != Some(&payload) {
                return rejected(
                    "conflict",
                    "operation already used for a different decision",
                );
            }
            return Ok(json!({"request_id":id,"deduplicated":true}));
        }
        self.open_inbox_item(Some(space), None, None, "decision", &payload, Some(key))
    }

    pub fn decision_plan(&self, space: &SpaceId, id: &str) -> StoreResult<DecisionPlan> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT payload_json FROM inbox_items
             WHERE space_id=?1 AND request_id=?2 AND kind='decision'",
                params![space.as_str(), id],
                |r| r.get(0),
            )
            .optional()?;
        serde_json::from_str(
            &raw.ok_or_else(|| StoreError::Rejected("not_found", "unknown plan".into()))?,
        )
        .map_err(|_| StoreError::Rejected("conflict", "invalid plan".into()))
    }

    pub fn decide(
        &mut self,
        space: &SpaceId,
        id: &str,
        rev: i64,
        choice: Option<usize>,
    ) -> StoreResult<Value> {
        let plan = self.decision_plan(space, id)?;
        plan.validate()?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::require_space(&tx, space)?;
        let (status, revision, prior): (String, i64, Option<String>) = tx.query_row(
            "SELECT status, revision,answer_json FROM inbox_items WHERE request_id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        if status == "answered"
            && revision - 1 == rev
            && let Some(previous) = prior.and_then(|p| serde_json::from_str::<Value>(&p).ok())
            && previous["choice"] == json!(choice)
        {
            return Ok(previous);
        }
        if status != "open" || revision != rev {
            return rejected("stale_revision", "decision changed; refresh first");
        }
        let mut tasks = Vec::new();
        let mut receipt = json!({"choice":choice,"text":"取り下げ"});
        if let Some(index) = choice {
            let Some(option) = plan.choices.get(index) else {
                return rejected("invalid_argument", "unknown option");
            };
            receipt["text"] = json!(option.label);
            if let Some(preview) = &option.preview {
                receipt["preview"] = json!(preview);
            }
            for work in &plan.work {
                let brief = format!(
                    "{}\n\n決定事項　{}\n選択　{}\n期待する結果　{}\nこの決定は外部操作への許可を含みません。",
                    work.brief, plan.decision_needed, option.label, option.expected
                );
                let request = EnqueueRequest::parse(UnvalidatedEnqueueRequest {
                    title: &work.title,
                    brief: &brief,
                    repo_path: plan.repo_path.as_deref(),
                    priority: 0,
                    idempotency_key: None,
                    origin_request_id: Some(id),
                    worker_id: None,
                    worker_name: None,
                    continuation_of_task_id: None,
                    host: Some(&plan.host),
                })?;
                let task = Self::enqueue_in(&tx, request, None, Some(space), false)?;
                tx.execute(
                    "INSERT INTO decision_work(task_id,request_id,expected) VALUES(?1,?2,?3)",
                    params![task["task_id"].as_str(), id, option.expected],
                )?;
                tasks.push(task["task_id"].clone());
            }
        }
        receipt["tasks"] = json!(tasks);
        let now = now_secs();
        tx.execute("UPDATE inbox_items SET status='answered',revision=revision+1,answered_at=?2,answer_json=?3,remind_at=NULL WHERE request_id=?1",params![id,now,receipt.to_string()])?;
        tx.execute("INSERT INTO decisions(request_id,actor,decision_json,created_at) VALUES(?1,'operator',?2,?3)",params![id,receipt.to_string(),now])?;
        Self::event(
            &tx,
            "inbox_answered",
            &json!({"request_id":id,"actor":"operator"}),
        )?;
        tx.commit()?;
        Ok(receipt)
    }

    pub fn require_request_space(&self, space: &SpaceId, id: &str) -> StoreResult<()> {
        let found:bool=self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM inbox_items i LEFT JOIN tasks t ON t.id=i.task_id
             LEFT JOIN workers w ON w.id=t.worker_id WHERE i.request_id=?1 AND COALESCE(w.space_id,i.space_id)=?2)",
             params![id,space.as_str()], |r|r.get(0))?;
        if !found {
            return rejected("conflict", "request no longer in this space");
        }
        Ok(())
    }

    pub fn remind(
        &mut self,
        space: &SpaceId,
        id: &str,
        rev: i64,
        until: i64,
    ) -> StoreResult<Value> {
        if until != 0 && !(now_secs() + 1..=now_secs() + 31 * 86400).contains(&until) {
            return rejected("invalid_argument", "choose a future time within 31 days");
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::require_space(&tx, space)?;
        let changed=tx.execute("UPDATE inbox_items SET remind_at=NULLIF(?4,0),revision=revision+1
            WHERE request_id=?1 AND revision=?2 AND status='open'
            AND kind IN ('decision','question','reception_question','todo')
            AND COALESCE(space_id,(SELECT w.space_id FROM tasks t JOIN workers w ON t.worker_id=w.id WHERE t.id=inbox_items.task_id))=?3",
            params![id,rev,space.as_str(),until])?;
        if changed != 1 {
            return rejected("conflict", "item changed or cannot be deferred");
        }
        Self::event(
            &tx,
            "reminder_changed",
            &json!({"request_id":id,"until":until}),
        )?;
        tx.commit()?;
        Ok(json!({"ok":true}))
    }

    pub fn received(&mut self, id: &str, attempt: &str, cap: &str) -> StoreResult<Value> {
        // As the answer itself, its receipt may come just after the slot's release.
        self.inbox_answer_authorized(id, Some(attempt), Some(cap))?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE inbox_items SET received_at=?3
             WHERE request_id=?1 AND attempt_id=?2 AND kind='question'
             AND status='answered' AND received_at IS NULL",
            params![id, attempt, now_secs()],
        )?;
        if changed == 1 {
            Self::event(
                &tx,
                "answer_received",
                &json!({"request_id":id,"attempt_id":attempt}),
            )?;
        } else if !tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM inbox_items WHERE request_id=?1 AND attempt_id=?2
             AND kind='question' AND received_at IS NOT NULL)",
            params![id, attempt],
            |r| r.get::<_, bool>(0),
        )? {
            return rejected("not_found", "no answered question for this attempt");
        }
        tx.commit()?;
        Ok(json!({"ok":true}))
    }

    // The working tree belongs to the worker. A follow-up can reuse it,
    // so an old task must never acquire the new attempt's review.
    pub fn diff_review(&self, attempt: &str, fingerprint: &str) -> StoreResult<Option<Value>> {
        Ok(self.conn.query_row(
            "SELECT t.id,t.revision,w.space_id,t.title,
              EXISTS(SELECT 1 FROM diff_checks WHERE attempt_id=a.id AND revision=t.revision),
              EXISTS(SELECT 1 FROM diff_checks WHERE attempt_id=a.id AND revision=t.revision AND fingerprint=?2)
             FROM attempts a JOIN tasks t ON t.id=a.task_id JOIN workers w ON w.id=t.worker_id
             WHERE a.id=?1 AND t.status='done' AND t.result_json IS NOT NULL
               AND a.slot_released_at IS NOT NULL
               AND NOT EXISTS(SELECT 1 FROM tasks newer WHERE newer.worker_id=t.worker_id
                              AND newer.enqueue_seq>t.enqueue_seq)
               AND NOT EXISTS(SELECT 1 FROM attempts later WHERE later.task_id=t.id
                              AND later.attempt_no>a.attempt_no)",
            params![attempt,fingerprint],|r|Ok(json!({
                "task_id":r.get::<_,String>(0)?,"expected_revision":r.get::<_,i64>(1)?,
                "space":r.get::<_,String>(2)?,"title":r.get::<_,String>(3)?,
                "prior":r.get::<_,bool>(4)?,"matches":r.get::<_,bool>(5)?
            }))
        ).optional()?)
    }

    pub fn check_diff(
        &mut self,
        space: &SpaceId,
        task: &str,
        revision: i64,
        attempt: &str,
        fingerprint: &str,
    ) -> StoreResult<Value> {
        let target = self
            .diff_review(attempt, fingerprint)?
            .ok_or_else(|| StoreError::Rejected("conflict", "attempt changed".into()))?;
        if target["space"] != space.as_str()
            || target["task_id"] != task
            || target["expected_revision"] != revision
        {
            return rejected("conflict", "review target changed");
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::require_space(&tx, space)?;
        if tx.execute(
            "INSERT OR IGNORE INTO diff_checks(attempt_id,revision,fingerprint,checked_at)
             VALUES(?1,?2,?3,?4)",
            params![attempt, revision, fingerprint, now_secs()],
        )? == 1
        {
            Self::event(
                &tx,
                "diff_checked",
                &json!({"task_id":task,"attempt_id":attempt,"revision":revision}),
            )?;
        }
        tx.commit()?;
        Ok(json!({"ok":true}))
    }

    pub fn check_result(
        &mut self,
        space: &SpaceId,
        id: &str,
        revision: i64,
        outcome: &str,
    ) -> StoreResult<Value> {
        if !matches!(outcome, "accepted" | "changes") {
            return rejected("invalid_argument", "invalid review outcome");
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::require_space(&tx, space)?;
        let changed=tx.execute("INSERT OR IGNORE INTO result_checks(task_id,revision,outcome,checked_at)
            SELECT t.id,t.revision,?4,?5 FROM tasks t JOIN workers w ON w.id=t.worker_id
            WHERE t.id=?1 AND t.revision=?2 AND w.space_id=?3 AND t.status='done' AND t.result_json IS NOT NULL",
            params![id,revision,space.as_str(),outcome,now_secs()])?;
        if changed != 1 {
            return rejected("conflict", "result changed or already reviewed");
        }
        Self::event(
            &tx,
            "result_checked",
            &json!({"task_id":id,"revision":revision,"outcome":outcome}),
        )?;
        tx.commit()?;
        Ok(json!({"ok":true}))
    }

    pub fn acknowledge_day(&mut self, space: &SpaceId, seq: i64) -> StoreResult<Value> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::require_space(&tx, space)?;
        let cursor = Self::cursor(&tx, space)?;
        if cursor.is_some_and(|current| current >= seq) {
            return Ok(json!({"ok":true}));
        }
        if !Self::day_changes(&tx, space, cursor)?
            .iter()
            .any(|event| event["seq"] == seq)
        {
            return rejected("conflict", "refresh the displayed changes");
        }
        tx.execute(
            "INSERT INTO daily_cursor VALUES(?1,?2)
             ON CONFLICT(space_id) DO UPDATE SET through_seq=max(through_seq,excluded.through_seq)",
            params![space.as_str(), seq],
        )?;
        Self::event(
            &tx,
            "day_acknowledged",
            &json!({"space_id":space.as_str(),"through_seq":seq}),
        )?;
        tx.commit()?;
        Ok(json!({"ok":true}))
    }

    // Only the operator can declare that these particular outstanding
    // questions have the same answer. Nothing is inferred from their wording.
    pub fn answer_questions(
        &mut self,
        space: &SpaceId,
        targets: &Value,
        text: &str,
    ) -> StoreResult<Value> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Target {
            request_id: String,
            attempt_id: String,
            expected_revision: i64,
        }
        if !targets
            .as_array()
            .is_some_and(|v| (2..=8).contains(&v.len()))
            || text.trim().is_empty()
            || text.chars().count() > 4000
        {
            return rejected(
                "invalid_argument",
                "2〜8件を選び、4000文字以内で回答してください。",
            );
        }
        let Ok(targets) = serde_json::from_value::<Vec<Target>>(targets.clone()) else {
            return rejected("invalid_argument", "invalid question targets");
        };
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let answer = json!({"text":text});
        Self::require_space(&tx, space)?;
        let group = &targets[0].request_id;
        for t in &targets {
            let waiting:bool=tx.query_row("SELECT EXISTS(
                SELECT 1 FROM inbox_items i JOIN tasks t ON t.id=i.task_id
                JOIN workers w ON w.id=t.worker_id JOIN attempts a ON a.task_id=t.id AND a.id=i.attempt_id
                WHERE w.space_id=?1 AND i.request_id=?2 AND a.id=?3 AND i.kind='question'
                AND i.status='open' AND (i.remind_at IS NULL OR i.remind_at<=unixepoch())
                AND t.status='active' AND a.slot_released_at IS NULL AND a.agent_state='waiting_question'
                AND a.attempt_no=(SELECT MAX(attempt_no) FROM attempts WHERE task_id=t.id))",
                params![space.as_str(),t.request_id,t.attempt_id],|r|r.get(0))?;
            if !waiting {
                return rejected(
                    "conflict",
                    "回答待ちの対象が変わりました。一括回答は保存されていません。",
                );
            }
            Self::answer_inbox_in(&tx, &t.request_id, t.expected_revision, &answer, "operator")?;
            tx.execute(
                "INSERT INTO answer_groups(request_id,group_id) VALUES(?1,?2)",
                params![t.request_id, group],
            )?;
        }
        tx.commit()?;
        Ok(json!({"answered":targets.len()}))
    }

    pub fn recent_answers(&self, space: &SpaceId, limit: u32) -> StoreResult<Vec<Value>> {
        let mut stmt = self.conn.prepare(
            "SELECT i.request_id,i.payload_json,i.answer_json,i.answered_at,i.received_at,i.resumed_at,i.attempt_id,i.kind,
            EXISTS(SELECT 1 FROM attempts a WHERE a.id=i.attempt_id AND t.status='done'
                AND a.attempt_no=(SELECT MAX(attempt_no) FROM attempts WHERE task_id=t.id)),t.id,t.title,g.group_id
            FROM inbox_items i LEFT JOIN answer_groups g ON g.request_id=i.request_id LEFT JOIN tasks t ON t.id=i.task_id LEFT JOIN workers w ON w.id=t.worker_id
            WHERE COALESCE(w.space_id,i.space_id)=?1 AND i.status='answered' AND i.kind IN ('decision','question','reception_question')
            ORDER BY i.answered_at DESC,i.rowid DESC LIMIT ?2")?;
        let answers = stmt
            .query_map(params![space.as_str(), limit], |r| {
                let p: Value = serde_json::from_str(&r.get::<_, String>(1)?).unwrap_or_default();
                let a: Value = serde_json::from_str(&r.get::<_, String>(2)?).unwrap_or_default();
                Ok(json!({
                    "request_id":r.get::<_,String>(0)?,
                    "summary":p["summary"],
                    "text":a["text"],
                    "answered_at":r.get::<_,i64>(3)?,
                    "received_at":r.get::<_,Option<i64>>(4)?,
                    "resumed_at":r.get::<_,Option<i64>>(5)?,
                    "attempt_id":r.get::<_,Option<String>>(6)?,
                    "completed":r.get::<_,bool>(8)?,
                    "task_id":r.get::<_,Option<String>>(9)?,
                    "title":r.get::<_,Option<String>>(10)?,
                    "group_id":r.get::<_,Option<String>>(11)?,
                    "kind":r.get::<_,String>(7)?,
                    "tasks":a["tasks"],
                    "queued":a["tasks"].as_array().map(Vec::len)
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(answers)
    }

    pub fn workflow_snapshot(&self, space: &SpaceId) -> StoreResult<Value> {
        let cursor = Self::cursor(&self.conn, space)?;
        let answers = self.recent_answers(space, 30)?;
        let mut stmt = self.conn.prepare(
            "SELECT t.id,t.title,t.revision,t.result_json,d.expected,c.outcome,t.worker_id,t.archived,t.updated_at,
                json_extract(i.answer_json,'$.text'),COUNT(*) FILTER(WHERE c.outcome IS NULL) OVER(),
                (SELECT MAX(dc.checked_at) FROM diff_checks dc JOIN attempts a ON a.id=dc.attempt_id
                 WHERE a.task_id=t.id AND dc.revision=t.revision),
                (SELECT json_object('question',json_extract(q.payload_json,'$.summary'),'text',json_extract(q.answer_json,'$.text'))
                 FROM inbox_items q WHERE q.kind='question' AND q.status='answered'
                 AND q.attempt_id=(SELECT id FROM attempts WHERE task_id=t.id ORDER BY attempt_no DESC LIMIT 1)
                 ORDER BY q.answered_at DESC,q.rowid DESC LIMIT 1),
                json_extract(i.answer_json,'$.preview'),i.request_id,
                (SELECT body FROM manager_digests WHERE attempt_id=(SELECT id FROM attempts WHERE task_id=t.id ORDER BY attempt_no DESC LIMIT 1)),
                (SELECT id FROM attempts WHERE task_id=t.id ORDER BY attempt_no DESC LIMIT 1)
            FROM tasks t JOIN workers w ON w.id=t.worker_id LEFT JOIN decision_work d ON d.task_id=t.id
            LEFT JOIN inbox_items i ON i.request_id=d.request_id AND i.space_id=w.space_id
            LEFT JOIN result_checks c ON c.task_id=t.id AND c.revision=t.revision
            WHERE w.space_id=?1 AND t.status='done' AND t.result_json IS NOT NULL
            AND (d.task_id IS NOT NULL OR c.task_id IS NOT NULL OR t.archived=0)
            ORDER BY c.outcome IS NOT NULL,c.outcome='accepted',t.updated_at DESC,t.rowid DESC LIMIT 100")?;
        let mut unchecked = 0i64;
        let reviews = stmt
            .query_map([space.as_str()], |r| {
                unchecked = r.get(10)?;
                let result: Value =
                    serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or_default();
                Ok(json!({
                    "task_id":r.get::<_,String>(0)?,
                    "title":r.get::<_,String>(1)?,
                    "revision":r.get::<_,i64>(2)?,
                    "summary":result["summary"],
                    "digest":r.get::<_,Option<String>>(15)?.and_then(|v|serde_json::from_str::<Value>(&v).ok()),
                    "attempt_id":r.get::<_,Option<String>>(16)?,
                    "tests":result["tests_run"],
                    "reported_preview":result["preview"],
                    "expected_preview":r.get::<_,Option<String>>(13)?.and_then(|v|serde_json::from_str::<Value>(&v).ok()),
                    "decision_id":r.get::<_,Option<String>>(14)?,
                    "changed":result["changed_files"],
                    "issues":result["open_issues"],
                    "diff_checked_at":r.get::<_,Option<i64>>(11)?,
                    "last_answer":r.get::<_,Option<String>>(12)?.and_then(|v|serde_json::from_str::<Value>(&v).ok()),
                    "choice":r.get::<_,Option<String>>(9)?,
                    "expected":r.get::<_,Option<String>>(4)?,
                    "outcome":r.get::<_,Option<String>>(5)?,
                    "worker_id":r.get::<_,String>(6)?,
                    "archived":r.get::<_,bool>(7)?,
                    "updated_at":r.get::<_,i64>(8)?
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let changes = Self::day_changes(&self.conn, space, cursor)?;
        Ok(json!({"answers":answers,
            "reviews":reviews, "unchecked":unchecked,
            "changes":changes,
            "cursor":cursor
        }))
    }

    fn cursor(conn: &rusqlite::Connection, space: &SpaceId) -> StoreResult<Option<i64>> {
        Ok(conn
            .query_row(
                "SELECT through_seq FROM daily_cursor WHERE space_id=?1",
                [space.as_str()],
                |r| r.get(0),
            )
            .optional()?)
    }

    // Start at the latest page. Thereafter acknowledge only a contiguous
    // displayed batch, leaving arrivals during review unread.
    fn day_changes(
        conn: &rusqlite::Connection,
        space: &SpaceId,
        cursor: Option<i64>,
    ) -> StoreResult<Vec<Value>> {
        let order = if cursor.is_none() { "DESC" } else { "ASC" };
        let sql=format!("SELECT e.seq,e.created_at,e.event_type,
                COALESCE(json_extract(e.payload_json,'$.title'),json_extract(i.payload_json,'$.summary'),t.title),
                json_extract(e.payload_json,'$.task_status'),it.title,
                json_extract(e.payload_json,'$.outcome'),
                CASE WHEN i.kind='todo' THEN json_extract(e.payload_json,'$.actor') END,
                (SELECT group_concat(key, ', ') FROM json_each(e.payload_json,'$.previous'))
            FROM events e LEFT JOIN tasks t ON t.id=json_extract(e.payload_json,'$.task_id')
            LEFT JOIN inbox_items i ON i.request_id=json_extract(e.payload_json,'$.request_id')
            LEFT JOIN tasks it ON it.id=i.task_id LEFT JOIN workers w ON w.id=COALESCE(it.worker_id,t.worker_id)
            WHERE e.seq>?1 AND COALESCE(w.space_id,i.space_id)=?2
            AND (e.event_type IN ('task_enqueued','task_done','inbox_answered','result_checked','diff_checked','answer_received','inbox_opened','task_cancelled','todo_updated','todo_reopened')
                OR (e.event_type='worker_exited' AND json_extract(e.payload_json,'$.task_status') IN ('failed','needs_attention','cancelled')))
            ORDER BY e.seq {order} LIMIT 50");
        let mut stmt = conn.prepare(&sql)?;
        let mut changes = stmt
            .query_map(params![cursor.unwrap_or(0), space.as_str()], |r| {
                Ok(json!({
                    "seq":r.get::<_,i64>(0)?, "at":r.get::<_,i64>(1)?,
                    "kind":r.get::<_,String>(2)?, "title":r.get::<_,Option<String>>(3)?,
                    "status":r.get::<_,Option<String>>(4)?,
                    "work":r.get::<_,Option<String>>(5)?,
                    "outcome":r.get::<_,Option<String>>(6)?,
                    "actor":r.get::<_,Option<String>>(7)?,
                    "fields":r.get::<_,Option<String>>(8)?
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        if cursor.is_none() {
            changes.reverse();
        }
        Ok(changes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn example() -> DecisionPlan {
        serde_json::from_value(json!({"summary":"export","decision_needed":"Which format?","recommendation":"CSV","impact":"two tasks","background":"data export","choices":[{"label":"CSV","expected":"comma separated"},{"label":"TSV","expected":"tab separated"}],"work":[{"title":"write","brief":"write exporter"},{"title":"test","brief":"add tests"}],"host":"local"})).unwrap()
    }
    #[test]
    fn supporting_text_round_trips_without_permission_or_partial_comparisons() {
        let mut s = Store::open_in_memory().unwrap();
        let space = SpaceId::default_space();
        let mut value = json!(example());
        value["explanation"] = json!({"before":"one","after":"two","example":"a < b","agreement":"prior","why_now":"needed for export"});
        let plan: DecisionPlan = serde_json::from_value(value.clone()).unwrap();
        s.plan(&space, "context", &plan).unwrap();
        let snap = s.snapshot(&space).unwrap();
        assert_eq!(
            snap["inbox"][0]["payload"]["explanation"],
            value["explanation"]
        );
        let mut question = json!({"summary":"s","decision_needed":"d","background":"b","impact":"i","recommendation":"r","explanation":value["explanation"]});
        assert!(
            s.ask_human(None, None, "permission", &question, None)
                .is_err()
        );
        s.ask_human(None, None, "question", &question, None)
            .unwrap();
        for bad in [
            json!({"before":"one"}),
            json!({"example":"a".repeat(501)}),
            json!({"html":"x"}),
        ] {
            question["explanation"] = bad;
            assert!(
                s.ask_human(None, None, "question", &question, None)
                    .is_err()
            );
        }
    }

    #[test]
    fn only_selected_preview_reaches_review_and_observations_stay_separate() {
        let mut s = Store::open_in_memory().unwrap();
        let space = SpaceId::default_space();
        let mut plan = example();
        let expected = json!([{"action":"Open","rows":[["Count","2"]]}]);
        let observed = json!([{"action":"Open","rows":[["Count","18"]]}]);
        plan.choices[1].preview = Some(serde_json::from_value(expected.clone()).unwrap());
        let r = s.plan(&space, "preview", &plan).unwrap();
        s.decide(&space, r["request_id"].as_str().unwrap(), 1, Some(1))
            .unwrap();
        let c = s.claim_next().unwrap().unwrap();
        let snap = s.snapshot(&space).unwrap();
        assert_eq!(snap["tasks"][0]["choice"], "TSV");
        assert!(snap["tasks"][0]["attempt"]["started_at"].is_number());
        for bad in [
            json!([]),
            json!([{"action":"Test","rows":[["","x"]]}]),
            json!([{"action":"Test","rows":[["k","v"]],"html":"x"}]),
        ] {
            assert!(
                s.report_result(
                    &c.attempt_id,
                    &c.capability,
                    &json!({"summary":"test","preview":bad})
                )
                .is_err()
            );
        }
        s.report_result(
            &c.attempt_id,
            &c.capability,
            &json!({"summary":"failed check","preview":observed}),
        )
        .unwrap();
        let w = s.workflow_snapshot(&space).unwrap();
        assert_eq!(w["reviews"][0]["expected_preview"], expected);
        assert_eq!(w["reviews"][0]["reported_preview"], observed);
        assert_eq!(w["unchecked"], 1);
    }
    #[test]
    fn recommendation_is_optional_and_unambiguous() {
        let mut plan = example();
        assert!(json!(&plan)["choices"][0].get("recommended").is_none());
        plan.choices[1].recommended = true;
        plan.validate().unwrap();
        assert_eq!(json!(&plan)["choices"][1]["recommended"], true);
        plan.choices[0].recommended = true;
        assert!(plan.validate().is_err());
    }

    #[test]
    fn one_choice_releases_work_exactly_once() {
        let mut s = Store::open_in_memory().unwrap();
        let space = SpaceId::default_space();
        let plan = example();
        let r = s.plan(&space, "first", &plan).unwrap();
        let id = r["request_id"].as_str().unwrap();
        assert_eq!(s.plan(&space, "first", &plan).unwrap()["request_id"], id);
        assert!(s.claim_next().unwrap().is_none());
        assert!(
            s.answer_inbox(id, 1, &json!({"text":"yes"}), "operator")
                .is_err()
        );
        assert!(s.decide(&space, id, 1, Some(2)).is_err());
        s.remind(&space, id, 1, now_secs() + 120).unwrap();
        assert!(s.snapshot(&space).unwrap()["inbox"][0]["remind_at"].is_number());
        assert!(s.decide(&space, id, 1, Some(0)).is_err());
        let receipt = s.decide(&space, id, 2, Some(1)).unwrap();
        assert_eq!(receipt["tasks"].as_array().unwrap().len(), 2);
        assert_eq!(s.decide(&space, id, 2, Some(1)).unwrap(), receipt);
        assert!(s.decide(&space, id, 2, Some(0)).is_err());
        let snap = s.snapshot(&space).unwrap();
        assert_eq!(snap["tasks"].as_array().unwrap().len(), 2);
        assert!(
            snap["tasks"][0]["brief"]
                .as_str()
                .unwrap()
                .contains("tab separated")
        );
        assert_eq!(
            s.workflow_snapshot(&space).unwrap()["answers"][0]["queued"],
            2
        );
        let seq = s.workflow_snapshot(&space).unwrap()["changes"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["seq"]
            .as_i64()
            .unwrap();
        s.acknowledge_day(&space, seq).unwrap();
        assert_eq!(s.workflow_snapshot(&space).unwrap()["changes"], json!([]));
        let claim = s.claim_next().unwrap().unwrap();
        s.report_result(
            &claim.attempt_id,
            &claim.capability,
            &json!({"summary":"done"}),
        )
        .unwrap();
        let snap = s.workflow_snapshot(&space).unwrap();
        let review = &snap["reviews"][0];
        assert_eq!(review["expected"], "tab separated");
        assert_eq!(review["choice"], "TSV");
        assert_eq!(snap["unchecked"], 1);
        let rev = review["revision"].as_i64().unwrap();
        assert!(
            s.check_result(&space, &claim.task_id, rev - 1, "accepted")
                .is_err()
        );
        s.check_result(&space, &claim.task_id, rev, "accepted")
            .unwrap();
        assert!(
            s.check_result(&space, &claim.task_id, rev, "changes")
                .is_err()
        );
    }

    #[test]
    fn diff_check_is_separate_from_a_report_and_bound_to_its_version() {
        let mut s = Store::open_in_memory().unwrap();
        let space = SpaceId::default_space();
        let r = s.plan(&space, "diff", &example()).unwrap();
        s.decide(&space, r["request_id"].as_str().unwrap(), 1, Some(0))
            .unwrap();
        let claim = s.claim_next().unwrap().unwrap();
        let aid = &claim.attempt_id;
        let task = &claim.task_id;
        s.report_result(aid, &claim.capability, &json!({"summary":"new export"}))
            .unwrap();
        assert!(s.diff_review(aid, "a").unwrap().is_none());
        s.worker_exited(aid, 0).unwrap();
        let rev = s.diff_review(aid, "a").unwrap().unwrap()["expected_revision"]
            .as_i64()
            .unwrap();
        assert!(s.check_diff(&space, task, rev + 1, aid, "a").is_err());
        assert!(s.check_diff(&space, "another", rev, aid, "a").is_err());
        for _ in 0..2 {
            s.check_diff(&space, task, rev, aid, "a").unwrap();
        }
        assert_eq!(s.diff_review(aid, "a").unwrap().unwrap()["matches"], true);
        let changed = s.diff_review(aid, "b").unwrap().unwrap();
        assert_eq!(changed["prior"], true);
        assert_eq!(changed["matches"], false);
        let view = s.workflow_snapshot(&space).unwrap();
        assert_eq!(view["unchecked"], 1);
        assert!(view["reviews"][0]["diff_checked_at"].is_number());
        assert_eq!(
            view["changes"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|e| e["kind"] == "diff_checked")
                .count(),
            1
        );
    }

    #[test]
    fn partial_failure_rolls_back_and_dismissal_schedules_nothing() {
        let mut s = Store::open_in_memory().unwrap();
        let space = SpaceId::default_space();
        let r = s.plan(&space, "second", &example()).unwrap();
        let id = r["request_id"].as_str().unwrap();
        s.conn.execute_batch("CREATE TRIGGER fail_second BEFORE INSERT ON tasks WHEN NEW.title='test' BEGIN SELECT RAISE(ABORT,'test'); END;").unwrap();
        assert!(s.decide(&space, id, 1, Some(0)).is_err());
        assert_eq!(s.snapshot(&space).unwrap()["tasks"], json!([]));
        s.decide(&space, id, 1, None).unwrap();
        assert!(s.claim_next().unwrap().is_none());
    }
}
