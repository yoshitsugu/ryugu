//! What a running worker is doing now: the last steps of its work log, in
//! the work detail, so that a glance needs no tab. They are read as the work
//! log is, while they are on screen, and stay out of the snapshot.
use super::conversation::{
    Data, Gate, Read, TIMEOUT, clock, permanent, plain, poll_interval, time_of,
};
use super::{Ui, Value, call_async, mark_request_error, now_unix};
use gtk4::glib;
use gtk4::prelude::*;
use serde_json::json;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Instant;

const ROWS: usize = 3;

#[derive(Default)]
pub(super) struct Peek {
    // The detail is built anew with each snapshot that changes it; what was
    // read stays here and is drawn into the new box.
    rows: RefCell<glib::WeakRef<gtk4::Box>>,
    target: RefCell<Target>,
    // Bumped with the worker, so a late reply for the old one is dropped.
    generation: Cell<u64>,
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

/// One line as drawn: time, text, state and the state's style.
type Row = (String, String, String, &'static str);

/// Adds the steps of the task's worker to `parent`.
pub(super) fn show(ui: &Ui, parent: &gtk4::Box, snap: &Value, task: &Value) {
    let Some(worker) = task["worker_id"].as_str() else {
        return;
    };
    let peek = &ui.peek;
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
    let mut data = peek.data.borrow_mut();
    let interval = poll_interval(&data, peek.target.borrow().remote);
    if data.stopped
        || ui.state.borrow().transcript_read.busy(connection)
        || data.last_poll.is_some_and(|at| at.elapsed() < interval)
    {
        return;
    }
    let mut params = json!({"worker_id": peek.target.borrow().worker, "history": false});
    let read = if data.loaded && data.available == Some(true) {
        params["after"] = json!(data.end);
        Read::After
    } else {
        Read::Tail
    };
    data.last_poll = Some(Instant::now());
    drop(data);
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
                let mut data = peek.data.borrow_mut();
                data.error = Some(error.to_string());
                data.stopped = !data.loaded && permanent(&error);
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
        let mut lines: Vec<Row> = steps(&data.entries, target.since)
            .into_iter()
            .map(|step| row(step, target.waiting, now_unix()))
            .collect();
        if lines.is_empty() {
            let text = if data.loaded {
                tr!("まだ途中経過はありません。", "Nothing to show yet.")
            } else if data.error.is_some() {
                tr!(
                    "途中経過を読めませんでした。",
                    "Could not read the progress."
                )
            } else {
                tr!("途中経過を読み込み中…", "Loading progress…")
            };
            lines.push((String::new(), text.to_owned(), String::new(), ""));
        }
        if *self.drawn.borrow() == lines {
            return;
        }
        while let Some(child) = rows.first_child() {
            rows.remove(&child);
        }
        for (at, text, state, style) in &lines {
            let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
            if !at.is_empty() {
                line.append(&label(at, "command-text"));
            }
            let step = label(text, "command-text");
            step.set_hexpand(true);
            step.set_ellipsize(gtk4::pango::EllipsizeMode::End);
            step.set_tooltip_text(Some(text));
            line.append(&step);
            if !state.is_empty() {
                line.append(&label(state, "command-text"));
            }
            if !style.is_empty() {
                line.add_css_class(style);
            }
            rows.append(&line);
        }
        *self.drawn.borrow_mut() = lines;
    }
}

fn label(text: &str, class: &str) -> gtk4::Label {
    let label = gtk4::Label::new(Some(&plain(text)));
    label.set_xalign(0.);
    label.set_single_line_mode(true);
    label.add_css_class(class);
    label
}

/// The last steps since `since`, oldest first: what the worker said and the
/// tools it called.
fn steps(entries: &[Value], since: i64) -> Vec<Step> {
    let failed: HashMap<&str, bool> = entries
        .iter()
        .filter(|e| e["kind"] == "tool_result")
        .filter_map(|e| Some((e["tool_use_id"].as_str()?, e["is_error"] == true)))
        .collect();
    // A call without a result runs only while nothing was said after it.
    let mut later = false;
    let mut steps: Vec<Step> = entries
        .iter()
        .rev()
        .take_while(|e| time_of(e).is_none_or(|at| at >= since))
        .filter_map(|e| {
            let text = e["text"].as_str().unwrap_or_default();
            let (text, state) = match e["kind"].as_str()? {
                "tool_use" => {
                    let state = match e["id"].as_str().and_then(|id| failed.get(id)) {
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
    let (state, style) = match step.state {
        State::Settled => (String::new(), ""),
        State::Failed => (tr!("失敗", "Failed").to_owned(), "failed"),
        State::Open if waiting => (tr!("確認待ち", "Waiting").to_owned(), "waiting"),
        State::Open => {
            let minutes = step.at.map_or(0, |at| (now - at) / 60);
            let state = if minutes > 0 {
                tr_format!("実行中 {minutes}分", "Running {minutes}m")
            } else {
                tr!("実行中", "Running").to_owned()
            };
            (state, "running")
        }
    };
    (at, step.text, state, style)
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
            texts(&steps(&entries, T0)),
            [
                ("▸ bash  a", State::Settled),
                ("▸ bash  b", State::Failed),
                ("▸ bash  c", State::Open),
            ]
        );
        assert_eq!(
            texts(&steps(&entries[..1], T0)),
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
            texts(&steps(&entries, T0 + 60)),
            [("▸ bash  new", State::Open)]
        );
        // A call the next request cut off no longer runs.
        assert_eq!(steps(&entries, T0)[0].state, State::Settled);
    }

    #[test]
    fn a_waiting_run_does_not_say_its_step_runs() {
        let open = || Step {
            at: Some(T0),
            text: "x".into(),
            state: State::Open,
        };
        assert_eq!(row(open(), false, T0 + 59).3, "running");
        assert!(row(open(), false, T0 + 125).2.contains('2'));
        assert_eq!(row(open(), true, T0 + 125).3, "waiting");
    }
}
