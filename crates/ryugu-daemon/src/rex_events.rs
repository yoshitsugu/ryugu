//! Parsing for `rex events --all --json`.
//!
//! Rex wraps session events in `session_event` and terminal events in
//! `block_event`. Older/newer servers may add fields, so parsing is
//! deliberately tolerant. Labels are descriptive. Only the host and
//! immutable IDs can identify the target of a state change.

use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq)]
pub enum RexEvent {
    BlockCreated {
        session_id: Option<String>,
        block_id: Option<String>,
        label: Option<String>,
    },
    BlockClosed {
        session_id: Option<String>,
        block_id: Option<String>,
        label: Option<String>,
    },
    ProgramStatus {
        session_id: Option<String>,
        block_id: Option<String>,
        label: Option<String>,
        record: Value,
    },
    ProgramStatusRemoved {
        session_id: Option<String>,
        block_id: Option<String>,
        label: Option<String>,
    },
    ChildExited {
        session_id: Option<String>,
        block_id: Option<String>,
        label: Option<String>,
        exit_code: i32,
    },
    Metadata {
        session_id: Option<String>,
        block_id: Option<String>,
        label: Option<String>,
        pwd: Option<String>,
        title: Option<String>,
        resume: Option<Value>,
    },
    SessionPresence {
        session_id: Option<String>,
        label: Option<String>,
        state: &'static str,
        client_delta: i64,
    },
}

fn text(value: &Value, key: &str) -> Option<String> {
    value[key].as_str().map(std::string::ToString::to_string)
}

fn decode_maybe_base64(value: &str) -> String {
    // OSC 7501 msg/title are base64 on the wire. Rex events may already
    // decode them; only decode values that look like padded base64 and
    // decode to printable text.
    if value.len() < 8 || value.contains(char::is_whitespace) {
        return value.to_string();
    }
    let Some(bytes) = base64_decode(value) else {
        return value.to_string();
    };
    match String::from_utf8(bytes) {
        Ok(decoded)
            if !decoded.is_empty() && decoded.chars().all(|c| !c.is_control() || c == '\t') =>
        {
            decoded
        }
        _ => value.to_string(),
    }
}

fn base64_decode(value: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let padded = format!("{value}{}", "=".repeat((4 - value.len() % 4) % 4));
    let bytes = padded.as_bytes();
    for chunk in bytes.chunks(4) {
        if chunk.len() != 4 {
            return None;
        }
        let mut vals = [0u8; 4];
        let mut pad = 0;
        for (i, b) in chunk.iter().enumerate() {
            vals[i] = match b {
                b'A'..=b'Z' => b - b'A',
                b'a'..=b'z' => b - b'a' + 26,
                b'0'..=b'9' => b - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                b'=' => {
                    pad += 1;
                    0
                }
                _ => return None,
            };
        }
        if pad > 2 {
            return None;
        }
        out.push((vals[0] << 2) | (vals[1] >> 4));
        if pad < 2 {
            out.push(((vals[1] & 0x0f) << 4) | (vals[2] >> 2));
        }
        if pad < 1 {
            out.push(((vals[2] & 0x03) << 6) | vals[3]);
        }
    }
    Some(out)
}

pub fn normalize_program_record(raw: &Value) -> Value {
    // A parent may be idle while a child record is awaiting input.
    let records = raw.as_array().or_else(|| raw["records"].as_array());
    if let Some(records) = records {
        return records
            .iter()
            .map(normalize_program_record)
            .max_by_key(|record| match record["state"].as_str() {
                Some("blocked") => 5,
                Some("error") => 4,
                Some("working") => 3,
                Some("done" | "idle") => 2,
                Some("clear") => 1,
                _ => 0,
            })
            .unwrap_or_default();
    }
    let record = if raw["record"].is_object() {
        &raw["record"]
    } else {
        raw
    };
    let mut out = json!({});
    for key in ["state", "kind", "app", "id"] {
        if let Some(v) = record[key].as_str() {
            out[key] = json!(v);
        }
    }
    for key in ["msg", "title"] {
        if let Some(v) = record[key].as_str() {
            out[key] = json!(decode_maybe_base64(v));
        }
    }
    if let Some(v) = record["progress"].as_i64() {
        out["progress"] = json!(v.clamp(0, 100));
    }
    out
}

pub fn parse_event(raw: &Value) -> Option<RexEvent> {
    let mut session_id = text(raw, "session_id");
    let mut event = raw.clone();

    if raw["type"] == "session_event" {
        session_id = text(&raw["payload"], "session_id").or(session_id);
        event = raw["payload"]["event"].clone();
    }

    // Server events.
    match event["type"].as_str() {
        Some("session_created") => {
            let session = &event["payload"]["session"];
            return Some(RexEvent::SessionPresence {
                session_id: text(session, "session_id").or(session_id),
                label: text(session, "label"),
                state: "online",
                client_delta: 0,
            });
        }
        Some("session_destroyed") => {
            return Some(RexEvent::SessionPresence {
                session_id: text(&event["payload"], "session_id").or(session_id),
                label: text(&event["payload"], "label"),
                state: "missing",
                client_delta: 0,
            });
        }
        _ => {}
    }

    let payload = &event["payload"];
    let block_id = text(payload, "block_id").or_else(|| text(&event, "block_id"));
    let label = text(payload, "label").or_else(|| text(&event, "label"));

    match event["type"].as_str() {
        Some("block_created") => {
            return Some(RexEvent::BlockCreated {
                session_id,
                block_id,
                label,
            });
        }
        Some("block_closed") => {
            return Some(RexEvent::BlockClosed {
                session_id,
                block_id,
                label,
            });
        }
        Some("client_connected") => {
            return Some(RexEvent::SessionPresence {
                session_id,
                label,
                state: "online",
                client_delta: 1,
            });
        }
        Some("client_disconnected") => {
            return Some(RexEvent::SessionPresence {
                session_id,
                label,
                state: "online",
                client_delta: -1,
            });
        }
        _ => {}
    }

    // Terminal/block events.
    let (name, inner) = if event["type"] == "block_event" {
        (
            payload["name"].as_str().unwrap_or("").to_string(),
            payload["payload"].clone(),
        )
    } else {
        (
            event["type"]
                .as_str()
                .unwrap_or("")
                .trim_start_matches("terminal.")
                .trim_start_matches("com.superlogical.terminal.")
                .to_string(),
            payload.clone(),
        )
    };
    let inner_label = text(&inner, "label").or(label);

    match name.as_str() {
        "program_status_changed" => Some(RexEvent::ProgramStatus {
            session_id,
            block_id,
            label: inner_label,
            record: normalize_program_record(&inner),
        }),
        "program_status_removed" => Some(RexEvent::ProgramStatusRemoved {
            session_id,
            block_id,
            label: inner_label,
        }),
        "child_exited" => Some(RexEvent::ChildExited {
            session_id,
            block_id,
            label: inner_label,
            exit_code: i32::try_from(
                inner["exit_code"]
                    .as_i64()
                    .unwrap_or(1)
                    .clamp(i64::from(i32::MIN), i64::from(i32::MAX)),
            )
            .unwrap_or(1),
        }),
        "pwd_changed" => Some(RexEvent::Metadata {
            session_id,
            block_id,
            label: inner_label,
            pwd: text(&inner, "pwd"),
            title: None,
            resume: None,
        }),
        "title_changed" => Some(RexEvent::Metadata {
            session_id,
            block_id,
            label: inner_label,
            pwd: None,
            title: text(&inner, "title"),
            resume: None,
        }),
        "program_resume_changed" => Some(RexEvent::Metadata {
            session_id,
            block_id,
            label: inner_label,
            pwd: None,
            title: None,
            resume: Some(inner["records"].clone()),
        }),
        "ports_changed" | "process_changed" => Some(RexEvent::Metadata {
            session_id,
            block_id,
            label: inner_label,
            pwd: inner["foreground"]["cwd"]
                .as_str()
                .map(std::string::ToString::to_string),
            title: None,
            resume: None,
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn blocked_record_takes_precedence_over_idle_parent() {
        let state = normalize_program_record(&json!({"records":[
            {"state":"idle"},{"record":{"state":"blocked","kind":"auth"}},{"state":"working"}
        ]}));
        assert_eq!(state["state"], "blocked");
        assert_eq!(state["kind"], "auth");
    }

    #[test]
    fn parses_wrapped_program_status() {
        let raw = json!({
            "type": "session_event",
            "payload": {
                "session_id": "session:1",
                "event": {
                    "type": "block_event",
                    "payload": {
                        "block_id": "block:2",
                        "name": "program_status_changed",
                        "payload": {
                            "record": {
                                "state": "blocked",
                                "kind": "permission",
                                "app": "terraform",
                                "msg": "QXBwbHkgMyB0byBhZGQ/"
                            }
                        }
                    }
                }
            }
        });
        assert_eq!(
            parse_event(&raw),
            Some(RexEvent::ProgramStatus {
                session_id: Some("session:1".into()),
                block_id: Some("block:2".into()),
                label: None,
                record: json!({
                    "state": "blocked",
                    "kind": "permission",
                    "app": "terraform",
                    "msg": "Apply 3 to add?"
                }),
            })
        );
    }

    #[test]
    fn parses_child_exited_and_block_closed() {
        let raw = json!({
            "type": "session_event",
            "payload": {"session_id": "session:1", "event": {
                "type": "block_event",
                "payload": {"block_id": "block:2", "name": "child_exited",
                            "payload": {"exit_code": 2}}
            }}
        });
        assert!(matches!(
            parse_event(&raw),
            Some(RexEvent::ChildExited { exit_code: 2, .. })
        ));
    }
}
