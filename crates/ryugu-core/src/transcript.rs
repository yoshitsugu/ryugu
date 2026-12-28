//! Joins what the daemon reads of a transcript, for the clients. The daemon
//! reads a part of the file at a time and parses it alone, while what one line
//! says of another can be in the next part.

use serde_json::Value;
use std::hash::{DefaultHasher, Hash, Hasher};

/// How much of the summary of an earlier conversation is passed on, in
/// characters. A mark follows one that is cut there.
pub const SUMMARY_LIMIT: usize = 400;

/// How many failed calls are kept until their result comes, if it does at
/// all. It follows once the calls made together with it have ended.
const FAILED_KEPT: usize = 256;

/// Settles `entries`, in the order of the file. A `tool_failed` entry says
/// that the next result of its call is a failure; it goes to `failed` until
/// that result is there.
pub fn settle(entries: &mut Vec<Value>, failed: &mut Vec<Value>) {
    failed.extend(entries.extract_if(.., |entry| entry["kind"] == "tool_failed"));
    if !failed.is_empty() {
        for entry in entries.iter_mut().filter(|e| e["kind"] == "tool_result") {
            let of_it = |says: &mut Value| {
                says["tool_use_id"] == entry["tool_use_id"]
                    && says["offset"].as_u64() < entry["offset"].as_u64()
            };
            if failed.extract_if(.., of_it).count() > 0 {
                entry["is_error"] = true.into();
            }
        }
        failed.drain(..failed.len().saturating_sub(FAILED_KEPT));
    }
    let mut at = 1;
    while at < entries.len() {
        if repeats(&entries[at - 1], &entries[at]) {
            entries.remove(at - 1);
        } else {
            at += 1;
        }
    }
}

/// Whether `summary` is the summary of a conversation that the tool had the
/// worker write as an answer, `said`, right before.
#[must_use]
pub fn repeats(said: &Value, summary: &Value) -> bool {
    if said["kind"] != "assistant" || summary["kind"] != "compact" {
        return false;
    }
    // Both are cut, a long summary shorter than a long answer.
    let whole = &summary["whole"];
    said["whole"] == *whole && (whole.is_string() || said["text"] == summary["text"])
}

/// Tells a text too long to be passed on as a summary from others, for
/// [`repeats`]. `None` when the text is not.
#[must_use]
pub fn whole(text: &str) -> Option<String> {
    text.chars().nth(SUMMARY_LIMIT)?;
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    Some(format!("{:016x}", hasher.finish()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_result_fails_wherever_the_page_that_says_so_ends() {
        let says = json!({"kind": "tool_failed", "tool_use_id": "a", "offset": 5});
        let result = |id: &str, offset: u64| json!({"kind": "tool_result", "tool_use_id": id, "is_error": false, "offset": offset});
        // An ID can be used again: the failure is of the call it follows.
        let before = result("a", 1);
        let after = [result("b", 6), result("a", 7)];
        for (first, second) in [
            (vec![before.clone(), says.clone()], after.to_vec()),
            (
                [&[before.clone(), says.clone()], &after[..]].concat(),
                Vec::new(),
            ),
        ] {
            let (mut entries, mut failed) = (first, Vec::new());
            settle(&mut entries, &mut failed);
            entries.extend(second);
            settle(&mut entries, &mut failed);
            // Said twice, it is still of that call alone.
            let mut again = vec![says.clone(), says.clone(), result("a", 8), result("a", 9)];
            settle(&mut again, &mut failed);
            assert_eq!(
                (again[0]["is_error"] == true, again[1]["is_error"] == true),
                (true, false)
            );
            let errors: Vec<bool> = entries.iter().map(|e| e["is_error"] == true).collect();
            assert_eq!(errors, [false, false, true]);
            assert_eq!(failed, Vec::<Value>::new());
        }
    }

    #[test]
    fn a_summary_stands_once() {
        let entry = |kind: &str, text: &str| {
            let shown: String = text.chars().take(SUMMARY_LIMIT).collect();
            json!({"kind": kind, "text": shown, "whole": whole(text)})
        };
        let long = "w".repeat(SUMMARY_LIMIT);
        for (said, summary, left) in [
            ("Earlier work", "Earlier work", 1),
            (&format!("{long} and more"), &format!("{long} and more"), 1),
            (&format!("{long} and more"), &format!("{long} and other"), 2),
            (&format!("{long} and more"), &long, 2),
            ("Other", "Earlier work", 2),
            ("Done, the answer is 5", "Do…", 2),
        ] {
            let mut entries = vec![entry("assistant", said), entry("compact", summary)];
            settle(&mut entries, &mut Vec::new());
            assert_eq!(entries.len(), left, "{said}");
            assert_eq!(entries[left - 1]["kind"], "compact");
        }
    }

    #[test]
    fn a_failure_without_a_result_is_not_kept_for_good() {
        let says = |id: usize| json!({"kind": "tool_failed", "tool_use_id": id, "offset": id});
        let mut failed = Vec::new();
        settle(&mut (0..FAILED_KEPT + 5).map(says).collect(), &mut failed);
        assert_eq!(failed.len(), FAILED_KEPT);
        assert_eq!(failed[0]["tool_use_id"], 5);
    }
}
