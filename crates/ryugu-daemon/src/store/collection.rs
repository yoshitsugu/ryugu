//! Intake for TODO candidates found outside Ryugu (mail, chat, issue
//! trackers). A collector reports everything it found; the daemon
//! matches by external ID and decides what changes, so a collector
//! never needs to read or rewrite existing TODOs.
use super::{
    OptionalExtension, SpaceId, Store, StoreResult, TransactionBehavior, Value, json, new_id,
    now_secs, params, rejected,
};

const MAX_CANDIDATES: usize = 100;
const MAX_UPDATE_BYTES: usize = 4 * 1024;
const MAX_LIST: usize = 16;
const MAX_BODY_BYTES: usize = 16 * 1024;
const CANDIDATE_FIELDS: [&str; 8] = [
    "reply",
    "external_ids",
    "title",
    "body",
    "priority",
    "links",
    "update",
    "new_activity",
];

/// Appended to the brief of every task a collection schedule fires, so
/// the schedule's own brief only has to say where to look.
pub(super) const WORKER_BRIEF: &str = r#"How to report what you found
Report every item that needs the user's action as one JSON array (at most 100 items), then pipe it once to `ryugu-cli todo-candidates --file -`. Do not use todo-add, and do not read, edit or close existing TODOs: Ryugu matches each candidate by external_ids and decides what changes.
Each candidate: {"external_ids":["slack:TEAM/CHANNEL/TS"],"title":"...","body":"Markdown detail","priority":"A|B|C","links":["https://..."],"update":"what is new since last time","new_activity":true}
- external_ids (required): stable IDs of the source item, the same on every run, such as "github:owner/repo#12", "jira:SITE/ABC-123", "slack:TEAM/CHANNEL/TS", "gmail:THREAD_ID". List every ID when one action appears in several places.
- title, body, priority: used only when the TODO is new. An existing TODO keeps what the user wrote.
- update: a short dated note of what changed. It is appended to an existing TODO once.
- reply: run `ryugu-cli todo-waits` first. It prints the threads the user is waiting on as {"external_id","last_seen"} or, when no message is known yet, {"external_id","since"} with a local time. Check only the threads in sources this task reads and ignore the rest; a thread of another source is not an open issue. For each, look for messages written by someone other than the user after last_seen (or after since). If there is one, report a candidate with exactly that external_id, "reply":{"last_seen":"ID of the newest such message"} and the gist of the reply in update; never report an ID older than the one todo-waits gave. Report an awaited thread only this way, and nothing for it without a new reply.
- new_activity: true only when someone else acted on the item after the previous run. A TODO the user already closed is then shown to them as a candidate to reopen; it is never reopened for them.
Report only what is in the sources. Never put credentials, tokens or private session URLs in a candidate. Then finish with `ryugu-cli report-result`. When every source was read and the candidates were accepted, pass `--open-issues none`: that run is filed away without asking the user to review it. If a source could not be read or the candidates were rejected, say which and why in --open-issues instead. Send nothing to anyone: this task only reads."#;

/// What one intake changed. A space is notified only when `added`,
/// `replied` or `reopen` is not zero.
#[derive(Default)]
pub struct Intake {
    pub added: usize,
    pub updated: usize,
    pub reopen: usize,
    /// Waiting TODOs that went back to `todo` because a reply arrived.
    pub replied: usize,
    pub unchanged: usize,
}

impl Store {
    /// Recorded per attempt so a run is filed away unseen only when it
    /// actually handed its findings over.
    pub fn mark_candidates_submitted(&mut self, attempt: &str) -> StoreResult<()> {
        self.conn.execute(
            "UPDATE attempts SET candidates_submitted=1 WHERE id=?1",
            [attempt],
        )?;
        Ok(())
    }

    pub fn set_schedule_collects(&mut self, schedule_id: &str, collects: bool) -> StoreResult<()> {
        let changed = self.conn.execute(
            "UPDATE schedules SET collects_todos=?2 WHERE id=?1",
            params![schedule_id, i64::from(collects)],
        )?;
        if changed == 0 {
            return rejected("not_found", "schedule not found");
        }
        Ok(())
    }

    /// The space a collector may write to: only a live attempt of a task
    /// fired by a schedule the operator marked as collecting TODOs. Any
    /// other worker can add TODOs but never touch existing ones.
    pub fn collector_space(&self, attempt: &str, capability: &str) -> StoreResult<SpaceId> {
        let task = self.verify_capability(attempt, capability)?;
        if !Self::is_collection_task(&self.conn, &task)? {
            return rejected(
                "unauthorized",
                "only a task started by a TODO collection schedule can submit candidates",
            );
        }
        match self.task_space(&task)? {
            Some(space) => Ok(space),
            None => rejected("not_found", "worker task not found"),
        }
    }

    pub(super) fn is_collection_task(
        conn: &rusqlite::Connection,
        task_id: &str,
    ) -> StoreResult<bool> {
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM tasks t JOIN schedules s
                 ON substr(t.idempotency_key, 1, length(s.id) + 10) = 'schedule:' || s.id || ':'
             WHERE t.id=?1 AND s.collects_todos=1)",
            [task_id],
            |r| r.get(0),
        )?)
    }

    /// Applies candidates as one transaction: a batch with an invalid
    /// candidate changes nothing.
    ///
    /// - An open TODO with one of the external IDs gains the new links
    ///   and the `update` text. Its title, priority and existing detail
    ///   are the operator's and stay.
    /// - A done or canceled TODO is never reopened here. With
    ///   `new_activity` it is flagged for the operator to decide.
    /// - Otherwise a TODO is created.
    pub fn apply_todo_candidates(
        &mut self,
        space: &SpaceId,
        candidates: &Value,
    ) -> StoreResult<Intake> {
        let Some(candidates) = candidates.as_array() else {
            return rejected("invalid_argument", "candidates must be an array");
        };
        if candidates.len() > MAX_CANDIDATES {
            return rejected(
                "invalid_argument",
                format!("at most {MAX_CANDIDATES} candidates per call"),
            );
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::require_space(&tx, space)?;
        let mut intake = Intake::default();
        for candidate in candidates {
            let Some(fields) = candidate.as_object() else {
                return rejected("invalid_argument", "each candidate must be an object");
            };
            if let Some(key) = fields
                .keys()
                .find(|key| !CANDIDATE_FIELDS.contains(&key.as_str()))
            {
                return rejected("invalid_argument", format!("unknown field: {key}"));
            }
            let ids = &candidate["external_ids"];
            if ids.as_array().is_none_or(Vec::is_empty) {
                return rejected("invalid_argument", "a candidate needs external_ids");
            }
            let update = match &candidate["update"] {
                Value::Null => "",
                Value::String(text) if text.len() <= MAX_UPDATE_BYTES => text.trim(),
                _ => {
                    return rejected(
                        "invalid_argument",
                        format!("update must be a string up to {MAX_UPDATE_BYTES} bytes"),
                    );
                }
            };
            let reply = match &candidate["reply"] {
                Value::Null => None,
                Value::Object(reply) => match reply.get("last_seen") {
                    Some(Value::String(seen)) => Some(seen.as_str()),
                    _ => return rejected("invalid_argument", "reply needs last_seen as a string"),
                },
                _ => return rejected("invalid_argument", "reply must be an object"),
            };
            // Checked before looking at existing TODOs, so the same
            // candidate is accepted or rejected whatever it matches.
            let mut fresh = json!({"external_ids": ids});
            for key in ["body", "priority", "links"] {
                if !candidate[key].is_null() {
                    fresh[key] = candidate[key].clone();
                }
            }
            Self::validate_todo_payload(&fresh)?;
            let matched = tx
                .query_row(
                    "SELECT i.request_id, i.status, i.payload_json
                     FROM inbox_items i, json_each(i.payload_json, '$.external_ids') e
                     WHERE i.kind='todo' AND i.space_id=?1 AND i.status IN ('open','answered')
                       AND e.value IN (SELECT value FROM json_each(?2))
                     ORDER BY i.status='open' DESC,
                              json_extract(i.payload_json, '$.waiting_on.external_id')
                                  IN (SELECT value FROM json_each(?2)) DESC,
                              i.answered_at DESC,
                              i.created_at DESC, i.rowid DESC LIMIT 1",
                    params![space.as_str(), ids.to_string()],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    },
                )
                .optional()?;
            let Some((request_id, status, payload_json)) = matched else {
                // A reply to a thread nobody waits on any more is not a
                // new TODO, and must not fail the rest of the batch.
                if reply.is_some() {
                    intake.unchanged += 1;
                    continue;
                }
                let title = candidate["title"].as_str().unwrap_or("").trim();
                if title.is_empty() {
                    return rejected("invalid_argument", "a new TODO needs a title");
                }
                let mut payload = fresh;
                payload["summary"] = json!(title);
                let request_id = new_id("req");
                tx.execute(
                    "INSERT INTO inbox_items(request_id, kind, payload_json, created_at, space_id)
                     VALUES (?1, 'todo', ?2, ?3, ?4)",
                    params![request_id, payload.to_string(), now_secs(), space.as_str()],
                )?;
                Self::event(
                    &tx,
                    "inbox_opened",
                    &json!({"request_id": request_id, "task_id": null, "kind": "todo",
                            "title": title, "actor": "collection"}),
                )?;
                intake.added += 1;
                continue;
            };
            let Ok(Value::Object(mut payload)) = serde_json::from_str::<Value>(&payload_json)
            else {
                return rejected("invalid_state", "corrupt payload");
            };
            if status != "open" {
                // `reopen_seen` is the activity the operator already
                // decided on, so the next run reporting it again does
                // not ask a second time.
                let known = |key: &str| payload.get(key).and_then(Value::as_str) == Some(update);
                let flagged = candidate["new_activity"] == true
                    && !known("reopen_candidate")
                    && !known("reopen_seen");
                if flagged {
                    payload.insert("reopen_candidate".into(), json!(update));
                    tx.execute(
                        "UPDATE inbox_items SET payload_json=?2, revision=revision+1
                         WHERE request_id=?1",
                        params![request_id, Value::Object(payload).to_string()],
                    )?;
                    intake.reopen += 1;
                } else {
                    intake.unchanged += 1;
                }
                continue;
            }
            let mut previous = serde_json::Map::new();
            let mut links = payload
                .get("links")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            // A full TODO stops growing instead of failing the batch:
            // one long-lived thread must not block every later run.
            let known = links.len();
            for link in candidate["links"].as_array().into_iter().flatten() {
                if links.len() < MAX_LIST && !links.contains(link) {
                    links.push(link.clone());
                }
            }
            if links.len() > known {
                let old = payload.insert("links".into(), Value::Array(links));
                previous.insert("links".into(), old.unwrap_or(Value::Null));
            }
            // Remembered so a later run that reports only the other ID
            // finds this TODO instead of adding a second one.
            let mut held = payload
                .get("external_ids")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let had = held.len();
            for id in ids.as_array().into_iter().flatten() {
                let taken: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM inbox_items i,
                                          json_each(i.payload_json, '$.external_ids') e
                                   WHERE i.kind='todo' AND i.status='open' AND i.space_id=?1
                                     AND e.value=?2)",
                    params![space.as_str(), id.as_str()],
                    |r| r.get(0),
                )?;
                if held.len() < MAX_LIST && !taken {
                    held.push(id.clone());
                }
            }
            if held.len() > had {
                let old = payload.insert("external_ids".into(), Value::Array(held));
                previous.insert("external_ids".into(), old.unwrap_or(Value::Null));
            }
            let body = payload.get("body").and_then(Value::as_str).unwrap_or("");
            let repeated = body
                .split("\n\n")
                .any(|paragraph| paragraph.trim() == update);
            if !update.is_empty() && !repeated && body.len() + update.len() + 2 <= MAX_BODY_BYTES {
                let appended = if body.is_empty() {
                    update.to_owned()
                } else {
                    format!("{body}\n\n{update}")
                };
                let old = payload.insert("body".into(), json!(appended));
                previous.insert("append_body".into(), old.unwrap_or(Value::Null));
            }
            // `last_seen` makes this happen once per reply: the next run
            // reports the same message and finds it already recorded.
            let waiting = payload.get("state").is_some_and(|state| state == "waiting");
            let mut replied = false;
            if let (Some(seen), true, Some(waiting_on)) =
                (reply, waiting, payload.get_mut("waiting_on"))
                && waiting_on["last_seen"] != seen
                && ids
                    .as_array()
                    .is_some_and(|ids| ids.contains(&waiting_on["external_id"]))
            {
                previous.insert("waiting_on".into(), waiting_on.clone());
                waiting_on["last_seen"] = json!(seen);
                replied = true;
            }
            if replied {
                let old = payload.insert("state".into(), json!("todo"));
                previous.insert("state".into(), old.unwrap_or(Value::Null));
            }
            if previous.is_empty() {
                intake.unchanged += 1;
                continue;
            }
            let payload = Value::Object(payload);
            Self::validate_todo_payload(&payload)?;
            let revision: i64 = tx.query_row(
                // A reply also ends a snooze: the TODO was put off until
                // the answer came.
                "UPDATE inbox_items SET payload_json=?2, revision=revision+1,
                        remind_at=CASE WHEN ?3 THEN NULL ELSE remind_at END
                 WHERE request_id=?1 RETURNING revision",
                params![request_id, payload.to_string(), replied],
                |r| r.get(0),
            )?;
            Self::event(
                &tx,
                "todo_updated",
                &json!({
                    "request_id": request_id,
                    "actor": "collection",
                    "title": payload["summary"],
                    "from_revision": revision - 1,
                    "to_revision": revision,
                    "previous": previous,
                }),
            )?;
            if replied {
                intake.replied += 1;
            } else {
                intake.updated += 1;
            }
        }
        tx.commit()?;
        Ok(intake)
    }

    /// What a collector needs to look for replies: the thread and the
    /// last message already handled, and nothing else about the TODO.
    pub fn awaited_replies(&self, space: &SpaceId) -> StoreResult<Vec<Value>> {
        let mut stmt = self.conn.prepare(
            "SELECT json_extract(payload_json, '$.waiting_on') FROM inbox_items
             WHERE kind='todo' AND status='open' AND space_id=?1
               AND json_extract(payload_json, '$.state')='waiting'
               AND json_extract(payload_json, '$.waiting_on') IS NOT NULL
             ORDER BY created_at ASC LIMIT 100",
        )?;
        let rows = stmt
            .query_map([space.as_str()], |r| {
                Ok(serde_json::from_str::<Value>(&r.get::<_, String>(0)?).unwrap_or(Value::Null))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Closed TODOs that collection flagged because the external item
    /// moved again. Shaped like open inbox rows so Today can list them.
    pub fn reopen_candidates(&self, space: &SpaceId) -> StoreResult<Vec<Value>> {
        let mut stmt = self.conn.prepare(
            "SELECT request_id, payload_json, revision, created_at FROM inbox_items
             WHERE kind='todo' AND status='answered' AND space_id=?1
               AND json_extract(payload_json, '$.reopen_candidate') IS NOT NULL
             ORDER BY answered_at DESC LIMIT 50",
        )?;
        let rows = stmt
            .query_map([space.as_str()], |r| {
                Ok(json!({
                    "request_id": r.get::<_, String>(0)?,
                    "kind": "todo",
                    "closed": true,
                    "payload": serde_json::from_str::<Value>(&r.get::<_, String>(1)?)
                        .unwrap_or(Value::Null),
                    "revision": r.get::<_, i64>(2)?,
                    "created_at": r.get::<_, i64>(3)?,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// The operator looked at a reopen candidate and left the TODO closed.
    pub fn dismiss_reopen_candidate(
        &mut self,
        space: &SpaceId,
        request_id: &str,
        expected_revision: i64,
    ) -> StoreResult<()> {
        let changed = self.conn.execute(
            "UPDATE inbox_items
             SET payload_json=json_remove(
                     json_set(payload_json, '$.reopen_seen',
                              json_extract(payload_json, '$.reopen_candidate')),
                     '$.reopen_candidate'),
                 revision=revision+1
             WHERE request_id=?1 AND kind='todo' AND status='answered' AND space_id=?2
               AND revision=?3
               AND json_extract(payload_json, '$.reopen_candidate') IS NOT NULL",
            params![request_id, space.as_str(), expected_revision],
        )?;
        if changed != 1 {
            return rejected("conflict", "TODO changed or is not a reopen candidate");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WorkerLimitSetting;
    use ryugu_core::{ScheduleSpec, UnvalidatedScheduleSpec, WorkerLimit};

    fn home() -> SpaceId {
        SpaceId::default_space()
    }

    fn open_todos(s: &Store) -> Vec<Value> {
        s.snapshot(&home()).unwrap()["inbox"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["kind"] == "todo")
            .cloned()
            .collect()
    }

    fn collection_schedule(s: &mut Store) -> String {
        let created = s
            .create_schedule(
                &home(),
                &ScheduleSpec::parse(UnvalidatedScheduleSpec {
                    title: "collect",
                    brief: "b",
                    kind: "interval",
                    interval_secs: Some(3600),
                    ..UnvalidatedScheduleSpec::default()
                })
                .unwrap(),
            )
            .unwrap();
        created["schedule_id"].as_str().unwrap().to_owned()
    }

    #[test]
    fn candidates_add_then_only_append_to_what_the_operator_owns() {
        let mut s = Store::open_in_memory().unwrap();
        let first = json!([{
            "external_ids": ["slack:C1:100"], "title": "Reply to Ana", "priority": "B",
            "body": "Asked about the invoice.", "links": ["https://example.com/a"],
        }]);
        let intake = s.apply_todo_candidates(&home(), &first).unwrap();
        assert_eq!((intake.added, intake.updated), (1, 0));
        // The same report again changes nothing, so a rerun is safe.
        let again = s.apply_todo_candidates(&home(), &first).unwrap();
        assert_eq!((again.added, again.updated, again.unchanged), (0, 0, 1));

        let row = open_todos(&s).remove(0);
        let id = row["request_id"].as_str().unwrap().to_owned();
        s.update_todo(
            &home(),
            &id,
            row["revision"].as_i64().unwrap(),
            &json!({"title": "Mine", "priority": "A"}),
            "operator",
        )
        .unwrap();

        let later = json!([{
            "external_ids": ["slack:C1:100"], "title": "Collector's title", "priority": "C",
            "body": "Collector's body", "links": ["https://example.com/a", "https://example.com/b"],
            "update": "Ana sent the PDF.",
        }]);
        let intake = s.apply_todo_candidates(&home(), &later).unwrap();
        assert_eq!((intake.added, intake.updated), (0, 1));
        let payload = &open_todos(&s)[0]["payload"];
        assert_eq!(payload["summary"], "Mine");
        assert_eq!(payload["priority"], "A");
        assert_eq!(
            payload["body"],
            "Asked about the invoice.\n\nAna sent the PDF."
        );
        assert_eq!(
            payload["links"],
            json!(["https://example.com/a", "https://example.com/b"])
        );
        let again = s.apply_todo_candidates(&home(), &later).unwrap();
        assert_eq!(again.unchanged, 1);
    }

    #[test]
    fn a_closed_todo_is_flagged_once_and_never_reopened_by_collection() {
        let mut s = Store::open_in_memory().unwrap();
        let found = json!([{"external_ids": ["gh:o/r#1"], "title": "Review"}]);
        s.apply_todo_candidates(&home(), &found).unwrap();
        let row = open_todos(&s).remove(0);
        let id = row["request_id"].as_str().unwrap().to_owned();
        s.answer_inbox(&id, 1, &json!({"done": true}), "operator")
            .unwrap();

        // Still listed by the collector, nothing new: stays closed, no flag.
        let quiet = s.apply_todo_candidates(&home(), &found).unwrap();
        assert_eq!((quiet.added, quiet.reopen, quiet.unchanged), (0, 0, 1));
        assert_eq!(s.reopen_candidates(&home()).unwrap().len(), 0);

        let active = json!([{
            "external_ids": ["gh:o/r#1"], "title": "Review",
            "new_activity": true, "update": "Changes pushed after your review.",
        }]);
        let intake = s.apply_todo_candidates(&home(), &active).unwrap();
        assert_eq!((intake.added, intake.reopen), (0, 1));
        assert_eq!(open_todos(&s).len(), 0);
        let flagged = s.reopen_candidates(&home()).unwrap();
        assert_eq!(flagged[0]["request_id"], id.as_str());
        // The same activity reported by the next run does not notify again.
        let repeat = s.apply_todo_candidates(&home(), &active).unwrap();
        assert_eq!((repeat.reopen, repeat.unchanged), (0, 1));

        let revision = s.reopen_candidates(&home()).unwrap()[0]["revision"]
            .as_i64()
            .unwrap();
        s.reopen_todo(&home(), &id, revision, "operator").unwrap();
        assert_eq!(s.reopen_candidates(&home()).unwrap().len(), 0);
        let payload = open_todos(&s)[0]["payload"].clone();
        assert!(payload["reopen_candidate"].is_null());
        assert_eq!(payload["body"], "Changes pushed after your review.");
    }

    #[test]
    fn dismissing_a_reopen_candidate_leaves_the_todo_closed() {
        let mut s = Store::open_in_memory().unwrap();
        let found = json!([{"external_ids": ["x:1"], "title": "T", "new_activity": true}]);
        s.apply_todo_candidates(&home(), &found).unwrap();
        let id = open_todos(&s)[0]["request_id"].as_str().unwrap().to_owned();
        s.answer_inbox(&id, 1, &json!({"outcome": "canceled"}), "operator")
            .unwrap();
        s.apply_todo_candidates(&home(), &found).unwrap();
        let revision = s.reopen_candidates(&home()).unwrap()[0]["revision"]
            .as_i64()
            .unwrap();
        assert!(
            s.dismiss_reopen_candidate(&home(), &id, revision - 1)
                .is_err()
        );
        s.dismiss_reopen_candidate(&home(), &id, revision).unwrap();
        assert_eq!(s.reopen_candidates(&home()).unwrap().len(), 0);
        assert_eq!(open_todos(&s).len(), 0);
        // Nothing left to dismiss, and the next run reporting the same
        // activity does not ask again.
        assert!(
            s.dismiss_reopen_candidate(&home(), &id, revision + 1)
                .is_err()
        );
        let again = s.apply_todo_candidates(&home(), &found).unwrap();
        assert_eq!((again.reopen, again.unchanged), (0, 1));
    }

    #[test]
    fn a_full_todo_stops_growing_without_failing_the_batch() {
        let mut s = Store::open_in_memory().unwrap();
        let links = (0..16)
            .map(|n| format!("https://example.com/{n}"))
            .collect::<Vec<_>>();
        let full = json!([{"external_ids": ["x:1"], "title": "T", "links": links,
            "body": "b".repeat(16 * 1024 - 4)}]);
        s.apply_todo_candidates(&home(), &full).unwrap();
        let more = json!([
            {"external_ids": ["x:1"], "links": ["https://example.com/new"], "update": "more"},
            {"external_ids": ["x:2"], "title": "Other"},
        ]);
        let intake = s.apply_todo_candidates(&home(), &more).unwrap();
        assert_eq!((intake.added, intake.unchanged), (1, 1));
    }

    #[test]
    fn candidates_stay_within_their_space() {
        let mut s = Store::open_in_memory().unwrap();
        let other = s
            .create_space(&crate::store::NewSpace {
                name: ryugu_core::SpaceName::parse("Other").unwrap(),
                icon: None,
                color: None,
                instructions: "",
                default_repo_path: None,
                default_host: "local",
                worker_cap: None,
            })
            .unwrap();
        let other = s
            .resolve_space(other["space_id"].as_str().unwrap())
            .unwrap();
        let found = json!([{"external_ids": ["x:1"], "title": "Theirs", "new_activity": true}]);
        s.apply_todo_candidates(&other, &found).unwrap();
        // The same ID in another space is a different TODO.
        let intake = s.apply_todo_candidates(&home(), &found).unwrap();
        assert_eq!(intake.added, 1);
        let id = open_todos(&s)[0]["request_id"].as_str().unwrap().to_owned();
        s.answer_inbox(&id, 1, &json!({"done": true}), "operator")
            .unwrap();
        s.apply_todo_candidates(&home(), &found).unwrap();
        assert_eq!(s.reopen_candidates(&other).unwrap().len(), 0);
        let revision = s.reopen_candidates(&home()).unwrap()[0]["revision"]
            .as_i64()
            .unwrap();
        assert!(s.dismiss_reopen_candidate(&other, &id, revision).is_err());
    }

    #[test]
    fn an_invalid_candidate_rejects_the_whole_batch() {
        let mut s = Store::open_in_memory().unwrap();
        for bad in [
            json!([{"external_ids": ["a:1"], "title": "ok"}, {"title": "no id"}]),
            json!([{"external_ids": ["a:1"], "title": "ok"}, {"external_ids": ["a:2"]}]),
            json!([{"external_ids": ["a:1"], "title": "ok", "state": "waiting"}]),
            json!([{"external_ids": [], "title": "empty ids"}]),
            json!([{"external_ids": ["a:1"], "title": "ok"},
                   {"external_ids": ["a:1"], "priority": "Z"}]),
            json!({"external_ids": ["a:1"], "title": "not a list"}),
        ] {
            assert!(s.apply_todo_candidates(&home(), &bad).is_err(), "{bad}");
            assert_eq!(open_todos(&s).len(), 0, "{bad}");
        }
    }

    #[test]
    fn a_reply_returns_a_waiting_todo_once() {
        let mut s = Store::open_in_memory().unwrap();
        let waiting = json!({"state": "waiting",
            "waiting_on": {"external_id": "slack:T/C/1.0", "last_seen": "1.0"}});
        s.add_todo(&home(), "Ask Ana", Some(&waiting)).unwrap();
        // A reply for a thread nobody waits on is skipped, not an error.
        let stray = json!([{"external_ids": ["slack:T/C/9.9"], "reply": {"last_seen": "1"}}]);
        assert_eq!(
            s.apply_todo_candidates(&home(), &stray).unwrap().unchanged,
            1
        );
        for bad in [json!("1.5"), json!({"last_seen": 1.5})] {
            let bad = json!([{"external_ids": ["slack:T/C/1.0"], "reply": bad}]);
            assert!(s.apply_todo_candidates(&home(), &bad).is_err());
        }
        assert_eq!(
            s.awaited_replies(&home()).unwrap(),
            [json!({"external_id": "slack:T/C/1.0", "last_seen": "1.0"})]
        );
        // Found through the ID that add_todo took over from waiting_on.
        let none = json!([{"external_ids": ["slack:T/C/1.0"], "reply": {"last_seen": "1.0"}}]);
        let intake = s.apply_todo_candidates(&home(), &none).unwrap();
        assert_eq!((intake.replied, intake.unchanged), (0, 1));

        let reply = json!([{"external_ids": ["slack:T/C/1.0"],
            "reply": {"last_seen": "1.5"}, "update": "Ana: Friday works."}]);
        let intake = s.apply_todo_candidates(&home(), &reply).unwrap();
        assert_eq!((intake.replied, intake.updated), (1, 0));
        let payload = open_todos(&s)[0]["payload"].clone();
        assert_eq!(payload["state"], "todo");
        assert_eq!(payload["body"], "Ana: Friday works.");
        assert_eq!(payload["waiting_on"]["last_seen"], "1.5");
        assert_eq!(s.awaited_replies(&home()).unwrap().len(), 0);

        // Waiting again on the same thread: the old reply does not count.
        let row = open_todos(&s).remove(0);
        s.update_todo(
            &home(),
            row["request_id"].as_str().unwrap(),
            row["revision"].as_i64().unwrap(),
            &json!({"state": "waiting"}),
            "operator",
        )
        .unwrap();
        let intake = s.apply_todo_candidates(&home(), &reply).unwrap();
        assert_eq!((intake.replied, intake.unchanged), (0, 1));
        assert_eq!(open_todos(&s)[0]["payload"]["state"], "waiting");
    }

    #[test]
    fn waiting_set_later_keeps_its_place_and_its_thread_to_itself() {
        let mut s = Store::open_in_memory().unwrap();
        let id_of = |v: Value| v["request_id"].as_str().unwrap().to_owned();
        let other = json!({"external_ids": ["gh:o/r#2"]});
        s.add_todo(&home(), "Other", Some(&other)).unwrap();
        let todo = id_of(s.add_todo(&home(), "Ask", None).unwrap());
        let wait = |thread: &str| json!({"waiting_on": {"external_id": thread}});

        // Another open TODO already stands for that thread.
        assert!(
            s.update_todo(&home(), &todo, 1, &wait("gh:o/r#2"), "reception")
                .is_err()
        );
        s.update_todo(&home(), &todo, 1, &wait("gh:o/r#1"), "reception")
            .unwrap();
        // No message is known, so the wait is dated and the TODO waits.
        let awaited = s.awaited_replies(&home()).unwrap();
        assert_eq!(awaited[0]["external_id"], "gh:o/r#1");
        assert!(awaited[0]["since"].is_string());

        // A candidate that also names the other TODO's ID still reaches
        // the one that waits on the thread.
        let reply = json!([{"external_ids": ["gh:o/r#2", "gh:o/r#1"],
            "reply": {"last_seen": "c5"}}]);
        assert_eq!(s.apply_todo_candidates(&home(), &reply).unwrap().replied, 1);
        // Waiting on the same thread again keeps the handled position.
        s.update_todo(&home(), &todo, 3, &wait("gh:o/r#1"), "reception")
            .unwrap();
        assert_eq!(s.awaited_replies(&home()).unwrap()[0]["last_seen"], "c5");
        assert_eq!(s.apply_todo_candidates(&home(), &reply).unwrap().replied, 0);
    }

    #[test]
    fn a_reply_ends_the_snooze_and_only_counts_while_waiting() {
        let mut s = Store::open_in_memory().unwrap();
        let waiting = json!({"waiting_on": {"external_id": "x:1", "last_seen": "1"}});
        let id = s.add_todo(&home(), "Ask", Some(&waiting)).unwrap()["request_id"]
            .as_str()
            .unwrap()
            .to_owned();
        s.remind(&home(), &id, 1, now_secs() + 3600).unwrap();
        let reply = |seen: &str| json!([{"external_ids": ["x:1"], "reply": {"last_seen": seen}}]);
        assert_eq!(
            s.apply_todo_candidates(&home(), &reply("2"))
                .unwrap()
                .replied,
            1
        );
        assert!(open_todos(&s)[0]["remind_at"].is_null());
        // Back to todo: a later message is not an awaited reply.
        assert_eq!(
            s.apply_todo_candidates(&home(), &reply("3"))
                .unwrap()
                .replied,
            0
        );
    }

    #[test]
    fn two_candidates_for_one_item_make_one_todo() {
        let mut s = Store::open_in_memory().unwrap();
        let batch = json!([
            {"external_ids": ["a:1"], "title": "From mail"},
            {"external_ids": ["a:1", "b:9"], "title": "From chat", "update": "Also in chat."},
        ]);
        let intake = s.apply_todo_candidates(&home(), &batch).unwrap();
        assert_eq!((intake.added, intake.updated), (1, 1));
        let todos = open_todos(&s);
        assert_eq!(todos.len(), 1);
        assert_eq!(todos[0]["payload"]["summary"], "From mail");
        assert_eq!(todos[0]["payload"]["body"], "Also in chat.");
        assert_eq!(todos[0]["payload"]["external_ids"], json!(["a:1", "b:9"]));
        // So the chat item alone still finds it on a later run.
        let later = json!([{"external_ids": ["b:9"], "title": "From chat"}]);
        assert_eq!(s.apply_todo_candidates(&home(), &later).unwrap().added, 0);
    }

    #[test]
    fn only_a_collection_schedule_task_may_submit_and_its_success_is_not_reported() {
        let mut s = Store::open_in_memory().unwrap();
        s.set_worker_limit(WorkerLimitSetting::Manual(WorkerLimit::new(4).unwrap()))
            .unwrap();
        let schedule = collection_schedule(&mut s);
        let fire = |s: &mut Store, after: i64| {
            let fired = s.fire_due_schedules(now_secs() + after).unwrap();
            assert_eq!(fired.len(), 1);
            s.claim_next().unwrap().unwrap()
        };

        let plain = fire(&mut s, 3700);
        assert!(
            s.collector_space(&plain.attempt_id, &plain.capability)
                .is_err()
        );
        s.report_result(
            &plain.attempt_id,
            &plain.capability,
            &json!({"summary": "ok"}),
        )
        .unwrap();
        let unseen = |s: &Store| s.attention().unwrap()["tasks"].as_array().unwrap().len();
        assert_eq!(unseen(&s), 1);

        s.set_schedule_collects(&schedule, true).unwrap();
        let collector = fire(&mut s, 7400);
        assert_eq!(
            s.collector_space(&collector.attempt_id, &collector.capability)
                .unwrap(),
            home()
        );
        assert!(s.collector_space(&collector.attempt_id, "wrong").is_err());
        s.mark_candidates_submitted(&collector.attempt_id).unwrap();
        s.report_result(
            &collector.attempt_id,
            &collector.capability,
            &json!({"summary": "ok", "open_issues": " None "}),
        )
        .unwrap();
        assert_eq!(unseen(&s), 1);

        // A run that never handed candidates over is not filed away.
        let silent = fire(&mut s, 11_100);
        s.report_result(
            &silent.attempt_id,
            &silent.capability,
            &json!({"summary": "ok"}),
        )
        .unwrap();
        assert_eq!(unseen(&s), 2);

        let partial = fire(&mut s, 14_800);
        assert!(partial.brief.contains("todo-candidates"));
        assert!(partial.brief.contains("Previous run (local time): 2"));
        s.mark_candidates_submitted(&partial.attempt_id).unwrap();
        s.report_result(
            &partial.attempt_id,
            &partial.capability,
            &json!({"summary": "partial", "open_issues": "Slack could not be read"}),
        )
        .unwrap();
        assert_eq!(unseen(&s), 3);
    }
}
