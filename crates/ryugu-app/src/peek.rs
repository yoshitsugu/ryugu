//! What a running worker is doing now: the last steps of its work log, in
//! the work detail, so that a glance needs no tab. They are read as the work
//! log is, while they are on screen, and stay out of the snapshot.
use super::conversation::{Data, Gate, TIMEOUT, WORKER_PROMPT, clock, plain, time_of};
use super::{Ui, Value, call_async, mark_request_error, now_unix};
use gtk4::glib;
use gtk4::prelude::*;
#[cfg(test)]
use serde_json::json;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

const ROWS: usize = 3;
// Both clocks are read in whole seconds, which can make a prompt look this
// much older than its run.
const PROMPT_SLACK: i64 = 1;

#[derive(Default)]
pub(super) struct Peek {
    // The detail is built anew with each snapshot that changes it; what was
    // read stays here and is drawn into the new box.
    rows: RefCell<glib::WeakRef<gtk4::Box>>,
    target: RefCell<Target>,
    // Bumped with the worker, so a late reply for the old one is dropped.
    generation: Cell<u64>,
    // The connection the data came over; another may read what this could not.
    connection: Cell<u64>,
    data: RefCell<Data>,
    drawn: RefCell<Vec<Row>>,
}

#[derive(Default)]
struct Target {
    worker: String,
    remote: bool,
    // The run's start; steps of the worker's earlier tasks are left out.
    since: i64,
    // The run waits for the operator, so its open step is not running.
    waiting: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Settled,
    Failed,
    Open,
}

#[derive(PartialEq, Eq, Debug)]
struct Step {
    at: Option<i64>,
    text: String,
    state: State,
}

/// One line as drawn. `state` is its words and their style.
#[derive(PartialEq, Eq, Debug, Default)]
struct Row {
    at: String,
    text: String,
    state: Option<(String, &'static str)>,
}

/// Adds the steps of the task's worker to `parent`.
pub(super) fn show(ui: &Ui, parent: &gtk4::Box, snap: &Value, task: &Value) {
    let Some(worker) = task["worker_id"].as_str() else {
        return;
    };
    let peek = &ui.peek;
    let connection = *ui.generation.borrow();
    if peek.connection.replace(connection) != connection {
        peek.data.borrow_mut().stopped = false;
    }
    if peek.target.borrow().worker != worker {
        peek.generation.set(peek.generation.get() + 1);
        *peek.data.borrow_mut() = Data::default();
    }
    *peek.target.borrow_mut() = Target {
        worker: worker.to_owned(),
        remote: snap["workers"].as_array().is_some_and(|workers| {
            workers.iter().any(|w| {
                w["worker_id"] == worker && w["host"].as_str().unwrap_or("local") != "local"
            })
        }),
        since: task["attempt"]["started_at"].as_i64().unwrap_or(0),
        waiting: matches!(
            task["attempt"]["agent_state"].as_str(),
            Some("waiting_permission" | "waiting_question")
        ),
    };
    let rows = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
    rows.add_css_class("work-now");
    parent.append(&rows);
    peek.rows.replace(rows.downgrade());
    peek.drawn.borrow_mut().clear();
    peek.draw();
}

/// Reads what is new while the steps are on screen.
pub(super) fn poll(ui: &Rc<Ui>) {
    let peek = &ui.peek;
    let shown = peek.rows.borrow().upgrade();
    if !shown.is_some_and(|rows| rows.is_mapped()) {
        return;
    }
    // A step runs on between reads.
    peek.draw();
    let connection = *ui.generation.borrow();
    if ui.state.borrow().transcript_read.busy(connection) {
        return;
    }
    let next = {
        let target = peek.target.borrow();
        let mut data = peek.data.borrow_mut();
        data.next_read(&target.worker, target.remote)
    };
    let Some((read, mut params)) = next else {
        return;
    };
    params["history"] = false.into();
    params["output"] = false.into();
    ui.state.borrow_mut().transcript_read = Gate::sent_on(connection);
    let generation = peek.generation.get();
    let ui2 = Rc::clone(ui);
    call_async(ui, "worker_transcript", params, TIMEOUT, move |result| {
        ui2.state.borrow_mut().transcript_read = Gate::default();
        let peek = &ui2.peek;
        if peek.generation.get() != generation {
            return;
        }
        match result {
            Ok(value) => {
                peek.data
                    .borrow_mut()
                    .absorb(&value, read, None, true, now_unix());
            }
            Err(error) => {
                mark_request_error(&ui2, &error);
                peek.data.borrow_mut().fail(&error);
            }
        }
        peek.draw();
    });
}

impl Peek {
    fn draw(&self) {
        let Some(rows) = self.rows.borrow().upgrade() else {
            return;
        };
        let target = self.target.borrow();
        let data = self.data.borrow();
        let mut lines: Vec<Row> = steps(&data.entries, target.since, data.clock_ahead.unwrap_or(0))
            .into_iter()
            .map(|step| row(step, target.waiting, now_unix()))
            .collect();
        let note = if data.error.is_some() {
            Some(tr!(
                "途中経過を読めませんでした。",
                "Could not read the progress."
            ))
        } else if !lines.is_empty() {
            None
        } else if !data.loaded {
            Some(tr!("途中経過を読み込み中…", "Loading progress…"))
        } else if data.available == Some(true) {
            Some(tr!("まだ途中経過はありません。", "Nothing to show yet."))
        } else {
            Some(tr!(
                "ワーカーの履歴はありません。作業ログを見てください。",
                "This worker has no history. See the work log."
            ))
        };
        lines.extend(note.map(|note| Row {
            text: note.to_owned(),
            ..Row::default()
        }));
        if *self.drawn.borrow() == lines {
            return;
        }
        while let Some(child) = rows.first_child() {
            rows.remove(&child);
        }
        for Row { at, text, state } in &lines {
            let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
            if !at.is_empty() {
                line.append(&label(at));
            }
            let step = label(text);
            step.set_hexpand(true);
            step.set_ellipsize(gtk4::pango::EllipsizeMode::End);
            step.set_tooltip_text(Some(&plain(text)));
            line.append(&step);
            if let Some((words, style)) = state {
                line.append(&label(words));
                line.add_css_class(style);
            }
            rows.append(&line);
        }
        *self.drawn.borrow_mut() = lines;
    }
}

fn label(text: &str) -> gtk4::Label {
    let label = gtk4::Label::new(Some(&plain(text)));
    label.set_xalign(0.);
    label.set_single_line_mode(true);
    label.add_css_class("command-text");
    label
}

/// The last steps since `since`, oldest first: what the worker said and the
/// tools it called. The worker's clock is `ahead` of the one `since` is from,
/// give or take the time a read takes. So the prompt that starts a run tells
/// whose steps they are, and each step's own time only without it.
fn steps(entries: &[Value], since: i64, ahead: i64) -> Vec<Step> {
    let time_of = |e: &Value| time_of(e).map(|at| at - ahead);
    let prompt = entries.iter().rposition(|e| {
        let text = e["text"].as_str().unwrap_or_default();
        e["kind"] == "user" && text.starts_with(WORKER_PROMPT)
    });
    let old = |e: &Value, slack| time_of(e).is_some_and(|at| at + slack < since);
    let entries = match prompt {
        // The new run has not written its prompt yet.
        Some(at) if old(&entries[at], PROMPT_SLACK) => &[],
        Some(at) => &entries[at..],
        None => {
            let from = entries.iter().rposition(|e| old(e, 0));
            &entries[from.map_or(0, |at| at + 1)..]
        }
    };
    // By call, whether its result is an error.
    let results: HashMap<&str, bool> = entries
        .iter()
        .filter(|e| e["kind"] == "tool_result")
        .filter_map(|e| Some((e["tool_use_id"].as_str()?, e["is_error"] == true)))
        .collect();
    // A call without a result runs only while nothing was said after it.
    let mut later = false;
    let mut steps: Vec<Step> = entries
        .iter()
        .rev()
        .filter_map(|e| {
            let text = e["text"].as_str().unwrap_or_default();
            let (text, state) = match e["kind"].as_str()? {
                "tool_use" => {
                    let state = match e["id"].as_str().and_then(|id| results.get(id)) {
                        Some(true) => State::Failed,
                        None if !later => State::Open,
                        _ => State::Settled,
                    };
                    let tool = e["tool"].as_str().unwrap_or("?");
                    let summary = e["summary"].as_str().unwrap_or_default();
                    (format!("▸ {tool}  {summary}"), state)
                }
                "assistant" => {
                    later = true;
                    (text.lines().next()?.to_owned(), State::Settled)
                }
                "user" => {
                    later = true;
                    return None;
                }
                _ => return None,
            };
            Some(Step {
                at: time_of(e),
                text,
                state,
            })
        })
        .take(ROWS)
        .collect();
    steps.reverse();
    steps
}

fn row(step: Step, waiting: bool, now: i64) -> Row {
    let at = step
        .at
        .and_then(|at| clock(at, "%H:%M"))
        .unwrap_or_default();
    let state = match step.state {
        State::Settled => None,
        State::Failed => Some((tr!("失敗", "Failed").to_owned(), "failed")),
        State::Open if waiting => Some((tr!("確認待ち", "Waiting").to_owned(), "waiting")),
        State::Open => {
            let minutes = step.at.map_or(0, |at| (now - at) / 60);
            let state = if minutes > 0 {
                tr_format!("実行中 {minutes}分", "Running {minutes}m")
            } else {
                tr!("実行中", "Running").to_owned()
            };
            Some((state, "running"))
        }
    };
    Row {
        at,
        text: step.text,
        state,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(id: &str, at: &str) -> Value {
        json!({"ts": at, "kind": "tool_use", "id": id, "tool": "bash", "summary": id})
    }

    fn result(id: &str, at: &str, is_error: bool) -> Value {
        json!({"ts": at, "kind": "tool_result", "tool_use_id": id, "is_error": is_error})
    }

    fn said(at: &str, text: &str) -> Value {
        json!({"ts": at, "kind": "assistant", "text": text})
    }

    fn texts(steps: &[Step]) -> Vec<(&str, State)> {
        steps.iter().map(|s| (s.text.as_str(), s.state)).collect()
    }

    // 2026-01-01T00:00:00Z.
    const T0: i64 = 1_767_225_600;

    #[test]
    fn the_last_steps_say_what_runs_and_what_failed() {
        let entries = [
            said("2026-01-01T00:00:01Z", "Reading.\nIn detail."),
            tool("a", "2026-01-01T00:00:02Z"),
            result("a", "2026-01-01T00:00:03Z", false),
            json!({"ts": "2026-01-01T00:00:03Z", "kind": "thinking", "text": "hm"}),
            tool("b", "2026-01-01T00:00:04Z"),
            tool("c", "2026-01-01T00:00:04Z"),
            result("b", "2026-01-01T00:00:05Z", true),
        ];
        assert_eq!(
            texts(&steps(&entries, T0, 0)),
            [
                ("▸ bash  a", State::Settled),
                ("▸ bash  b", State::Failed),
                ("▸ bash  c", State::Open),
            ]
        );
        assert_eq!(
            texts(&steps(&entries[..1], T0, 0)),
            [("Reading.", State::Settled)]
        );
    }

    #[test]
    fn steps_of_an_earlier_run_are_left_out() {
        let entries = [
            tool("old", "2026-01-01T00:00:01Z"),
            json!({"ts": "2026-01-01T00:01:00Z", "kind": "user", "text": "Go on"}),
            tool("new", "2026-01-01T00:01:01Z"),
        ];
        assert_eq!(
            texts(&steps(&entries, T0 + 60, 0)),
            [("▸ bash  new", State::Open)]
        );
        // The worker's clock is a minute behind, then ahead.
        assert_eq!(steps(&entries, T0 + 120, 0), []);
        assert_eq!(
            texts(&steps(&entries, T0 + 120, -60)),
            [("▸ bash  new", State::Open)]
        );
        assert_eq!(steps(&entries, T0 + 120, -60)[0].at, Some(T0 + 121));
        assert_eq!(steps(&entries, T0, 60).len(), 1);
        // A run right after another, read over a slow connection.
        let mut next = entries.to_vec();
        next[1]["text"] = json!(format!("{WORKER_PROMPT}Go on"));
        assert_eq!(
            texts(&steps(&next, T0 + 60, -90)),
            [("▸ bash  new", State::Open)]
        );
        // The run after it has started and written nothing yet, and the read
        // took ten seconds.
        assert_eq!(steps(&next, T0 + 70, 0), []);
        next.push(tool("last", "2026-01-01T00:01:39Z"));
        assert_eq!(steps(&next, T0 + 100, -10), []);
        // So has the one after a run of four seconds.
        assert_eq!(steps(&next[1..3], T0 + 64, 0), []);
        // A clock a second off does not hide the run.
        assert_eq!(steps(&next, T0 + 61, 0).len(), 2);
        // A call the next request cut off no longer runs.
        assert_eq!(steps(&entries, T0, 0)[0].state, State::Settled);
    }

    #[test]
    fn a_waiting_run_does_not_say_its_step_runs() {
        let open = || Step {
            at: Some(T0),
            text: "x".into(),
            state: State::Open,
        };
        let state = |waiting, now| row(open(), waiting, now).state.unwrap();
        assert_eq!(state(false, T0 + 59).1, "running");
        assert!(state(false, T0 + 125).0.contains('2'));
        assert_eq!(state(true, T0 + 125).1, "waiting");
    }
}
