//! A worker's Claude Code conversation, read from the transcript Claude Code
//! keeps at `<config>/projects/<project>/<session-id>.jsonl` on the host the
//! worker runs on. Ryugu starts every Claude Code worker with its own session
//! ID (`--session-id`, then `--resume`, which keeps the ID), so the file is
//! found by that name alone.
//!
//! The entry format is internal to Claude Code and changes between releases:
//! unknown entries are skipped and a line that is not JSON is shown raw.
//! Reads go by byte offset, so a long transcript is read a window at a time
//! and an open view only reads what was appended since.
//!
//! Tool output can hold secrets. The transcript is read only for the
//! operator who opens it and is never put into the snapshot or a manager
//! prompt.
use serde_json::{Value, json};
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};

/// Default window when the caller gives none.
pub const DEFAULT_WINDOW: u64 = 512 * 1024;
/// A window that holds no complete line is read again at this size, so one
/// long tool result does not stop the view. It stays below the 8 MiB that
/// `run_ssh` keeps and that a client accepts in one response.
const MAX_WINDOW: u64 = 6 * 1024 * 1024;
// Limits are in characters.
const TEXT_LIMIT: usize = 20_000;
const THINKING_LIMIT: usize = 4_000;
const SUMMARY_LIMIT: usize = 200;
const RESULT_HEAD_LINES: usize = 10;
const RESULT_TAIL_LINES: usize = 30;
const RESULT_LINE_LIMIT: usize = 400;
const COMPACT_LIMIT: usize = 400;
const SKIPPED: &str = "A transcript line is longer than 6 MiB and is not shown.";
/// Entries in one response stay under this, below the 8 MiB a client takes.
const RESPONSE_BUDGET: usize = 4 * 1024 * 1024;
const MARKER: &[u8] = b"RYUGU-TRANSCRIPT ";

/// Which part of the file to read. Offsets are bytes.
#[derive(Debug, Clone, Copy)]
pub enum Request {
    /// The end of the file: what a newly opened view shows first.
    Tail,
    /// What was appended at or after this offset, normally an earlier
    /// read's `end`. An offset inside a line skips the rest of that line.
    After(u64),
    /// What comes before this offset, an earlier read's `start`.
    Before(u64),
}

/// Bytes of the file from `start`.
#[derive(Debug)]
pub struct Chunk {
    pub start: u64,
    pub bytes: Vec<u8>,
}

/// A session ID safe to put in a file name and a shell word.
pub fn valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The window `[start, end)` for a request on a file of `size` bytes, and
/// whether an `After` offset past the end made it fall back to the tail
/// (the file was replaced or truncated).
pub fn window(request: Request, size: u64, len: u64) -> (u64, u64, bool) {
    match request {
        Request::After(n) if n <= size => (n, size.min(n.saturating_add(len)), false),
        Request::Before(n) => {
            let n = n.min(size);
            (n.saturating_sub(len), n, false)
        }
        Request::Tail | Request::After(_) => (
            size.saturating_sub(len),
            size,
            matches!(request, Request::After(_)),
        ),
    }
}

/// The complete lines of a chunk: `(first line's offset, end offset, bytes)`.
/// A chunk that does not start the file drops everything up to its first
/// newline: a partial line, or for a read that starts one byte early on
/// purpose, just that byte. The last line counts only once its newline is
/// written, since Claude Code may still be writing it.
pub fn complete_lines(chunk: &Chunk) -> (u64, u64, &[u8]) {
    let mut from = 0;
    if chunk.start > 0 {
        match chunk.bytes.iter().position(|&b| b == b'\n') {
            Some(i) => from = i + 1,
            None => return (chunk.start, chunk.start, &[]),
        }
    }
    let to = chunk.bytes[from..]
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(from, |i| from + i + 1);
    let start = chunk.start + from as u64;
    (start, chunk.start + to as u64, &chunk.bytes[from..to])
}

/// The transcript file of a session on this machine, if Claude Code has
/// written one.
pub fn find_local(session_id: &str) -> Option<PathBuf> {
    let root = match std::env::var_os("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => Path::new(&std::env::var_os("HOME")?).join(".claude"),
    };
    let name = format!("{session_id}.jsonl");
    std::fs::read_dir(root.join("projects"))
        .ok()?
        .flatten()
        .map(|project| project.path().join(&name))
        .find(|path| path.is_file())
}

/// `None` when the file is gone, as after Claude Code's cleanup.
pub fn read_local(
    path: &Path,
    request: Request,
    len: u64,
) -> Result<Option<(Chunk, bool)>, String> {
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("open transcript: {e}")),
    };
    let size = file
        .metadata()
        .map_err(|e| format!("stat transcript: {e}"))?
        .len();
    let (start, end, reset) = window(request, size, len);
    file.seek(SeekFrom::Start(start))
        .map_err(|e| format!("seek transcript: {e}"))?;
    let mut bytes = Vec::new();
    file.take(end - start)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read transcript: {e}"))?;
    Ok(Some((Chunk { start, bytes }, reset)))
}

/// A POSIX shell script that prints a marker line with `<size> <start>
/// <reset>` and then the window's bytes, or the marker and `MISSING` when
/// the host has no transcript for the session. The marker lets output from
/// shell startup files come first. Run it with `sh -c`: a login shell such as
/// zsh fails on a glob that matches nothing. The session ID must pass
/// [`valid_session_id`]; it is the only value taken from outside.
pub fn remote_script(session_id: &str, request: Request, len: u64) -> String {
    let (mode, n) = match request {
        Request::Tail => ("tail", 0),
        Request::After(n) => ("after", n),
        Request::Before(n) => ("before", n),
    };
    // Shell arithmetic is signed 64-bit; any larger offset is past the end
    // of every file anyway.
    let n = n.min(u64::MAX >> 1);
    format!(
        r#"f=; for c in "${{CLAUDE_CONFIG_DIR:-$HOME/.claude}}"/projects/*/{session_id}.jsonl; do if [ -f "$c" ]; then f=$c; break; fi; done
if [ -z "$f" ]; then printf 'RYUGU-TRANSCRIPT MISSING\n'; exit 0; fi
size=$(wc -c < "$f" | tr -d ' '); mode={mode}; n={n}; len={len}; reset=0
if [ "$mode" = after ] && [ "$n" -gt "$size" ]; then mode=tail; reset=1; fi
case $mode in
  after) start=$n; end=$((n + len < size ? n + len : size)) ;;
  before) [ "$n" -gt "$size" ] && n=$size; end=$n; start=$((n > len ? n - len : 0)) ;;
  *) end=$size; start=$((size > len ? size - len : 0)) ;;
esac
printf 'RYUGU-TRANSCRIPT %s %s %s\n' "$size" "$start" "$reset"
if [ "$end" -gt "$start" ]; then tail -c +$((start + 1)) "$f" | head -c $((end - start)); fi"#
    )
}

/// Parse [`remote_script`]'s output. `None` when the host has no transcript.
pub fn parse_remote(output: &[u8]) -> Result<Option<(Chunk, bool)>, String> {
    let at = output
        .windows(MARKER.len())
        .enumerate()
        .find(|&(i, w)| w == MARKER && (i == 0 || output[i - 1] == b'\n'))
        .map(|(i, _)| i + MARKER.len())
        .ok_or("transcript read printed no header")?;
    let after_marker = &output[at..];
    let newline = after_marker
        .iter()
        .position(|&b| b == b'\n')
        .ok_or("transcript read printed no header")?;
    let header = String::from_utf8_lossy(&after_marker[..newline]);
    if header == "MISSING" {
        return Ok(None);
    }
    let bad = || format!("unexpected transcript header {header:?}");
    let mut fields = header.split_whitespace().map(str::parse::<u64>);
    let (Some(Ok(size)), Some(Ok(start)), Some(Ok(flag @ (0 | 1))), None) =
        (fields.next(), fields.next(), fields.next(), fields.next())
    else {
        return Err(bad());
    };
    if start > size {
        return Err(bad());
    }
    Ok(Some((
        Chunk {
            start,
            bytes: after_marker[newline + 1..].to_vec(),
        },
        flag == 1,
    )))
}

/// Read a window, read it again at the largest size when it holds no
/// complete line, then parse the lines. `read` reads one window of the given
/// length. A line longer than the largest window is skipped: reading on goes
/// past it, reading back stops at it and the next `Before` goes on from
/// there.
///
/// `After(n)` reads from one byte before `n`, so whether `n` starts a line
/// is seen in the data: a newline there is dropped alone, and an offset
/// inside a line drops the rest of it. Every read therefore drops what comes
/// before its first newline, and `end` may safely point inside a line.
pub fn load(
    mut request: Request,
    len: u64,
    mut read: impl FnMut(Request, u64) -> Result<Option<(Chunk, bool)>, String>,
) -> Result<Option<Value>, String> {
    let mut len = len.clamp(1024, MAX_WINDOW);
    let mut reset = false;
    let mut note = None;
    loop {
        let (asked, extra) = match request {
            Request::After(n) if n > 0 => (Request::After(n - 1), 1),
            other => (other, 0),
        };
        let Some((chunk, replaced)) = read(asked, len + extra)? else {
            return Ok(None);
        };
        reset |= replaced;
        let (start, end, lines) = complete_lines(&chunk);
        let full = chunk.bytes.len() as u64 >= len + extra;
        if lines.is_empty() && full {
            if len < MAX_WINDOW {
                len = MAX_WINDOW;
                continue;
            }
            note = Some(SKIPPED);
            let window_end = chunk.start + len + extra;
            match request {
                Request::After(_) => {
                    request = Request::After(window_end);
                    continue;
                }
                Request::Tail | Request::Before(_) => {
                    return Ok(Some(json!({
                        "start": chunk.start,
                        "end": window_end,
                        "reset": reset,
                        "entries": [],
                        "note": note,
                    })));
                }
            }
        }
        let (start, end, entries) = fit(parse(lines, start), start, end, request);
        return Ok(Some(json!({
            "start": start,
            "end": end,
            "reset": reset,
            "entries": entries,
            "note": note,
        })));
    }
}

/// Keep a response within [`RESPONSE_BUDGET`] by whole lines: the oldest
/// lines when reading on, the newest when reading back, with `start` or
/// `end` moved to where the kept lines stop.
fn fit(entries: Vec<Value>, start: u64, end: u64, request: Request) -> (u64, u64, Vec<Value>) {
    let size = |e: &Value| e.to_string().len();
    if entries.iter().map(size).sum::<usize>() <= RESPONSE_BUDGET {
        return (start, end, entries);
    }
    let line_of = |e: &Value| e["offset"].as_u64().unwrap_or(start);
    let mut used = 0;
    if matches!(request, Request::After(_)) {
        let cut = entries
            .iter()
            .find(|e| {
                used += size(e);
                used > RESPONSE_BUDGET
            })
            .map_or(end, line_of);
        let kept = entries.into_iter().filter(|e| line_of(e) < cut).collect();
        (start, cut, kept)
    } else {
        let cut = entries
            .iter()
            .rev()
            .find(|e| {
                used += size(e);
                used > RESPONSE_BUDGET
            })
            .map_or(start, line_of);
        // The line that overflowed is dropped whole; the next line starts
        // where its entries' offset says, found among the kept entries.
        let kept: Vec<Value> = entries.into_iter().filter(|e| line_of(e) > cut).collect();
        let first = kept.first().map_or(end, line_of);
        (first, end, kept)
    }
}

/// Normalize transcript lines into what the conversation view shows.
/// `base` is the file offset of the first byte, so each entry carries the
/// offset of its line.
pub fn parse(bytes: &[u8], base: u64) -> Vec<Value> {
    let mut out = Vec::new();
    let mut offset = base;
    for line in bytes.split_inclusive(|&b| b == b'\n') {
        let here = offset;
        offset += line.len() as u64;
        let text = String::from_utf8_lossy(line);
        let text = text.trim_end();
        if text.is_empty() {
            continue;
        }
        let entry = match serde_json::from_str::<Value>(text) {
            Ok(entry) if entry.is_object() => entry,
            _ => {
                out.push(
                    json!({"offset": here, "kind": "raw", "text": clip(text, SUMMARY_LIMIT * 5)}),
                );
                continue;
            }
        };
        // Meta lines are what Claude Code injects, not what anyone said;
        // sidechain lines belong to subagents and would interleave.
        if entry["isMeta"] == true || entry["isSidechain"] == true {
            continue;
        }
        let ts = entry["timestamp"].as_str();
        let role = entry["type"].as_str().unwrap_or_default();
        if role != "user" && role != "assistant" {
            continue;
        }
        let content = &entry["message"]["content"];
        // The summary that `/compact` leaves in place of the earlier
        // conversation is written as a user message.
        if entry["isCompactSummary"] == true {
            let text = content
                .as_str()
                .map_or_else(|| result_text(content), str::to_owned);
            out.push(json!({
                "offset": here, "ts": ts, "kind": "compact",
                "text": clip(text.trim(), COMPACT_LIMIT),
            }));
            continue;
        }
        if let Some(text) = content.as_str() {
            push_text(&mut out, here, ts, role, text);
            continue;
        }
        for block in content.as_array().into_iter().flatten() {
            match block["type"].as_str().unwrap_or_default() {
                "text" => push_text(
                    &mut out,
                    here,
                    ts,
                    role,
                    block["text"].as_str().unwrap_or(""),
                ),
                "thinking" => {
                    let thinking = block["thinking"].as_str().unwrap_or("").trim();
                    if !thinking.is_empty() {
                        out.push(json!({
                            "offset": here, "ts": ts, "kind": "thinking",
                            "text": clip(thinking, THINKING_LIMIT),
                        }));
                    }
                }
                "tool_use" => out.push(json!({
                    "offset": here, "ts": ts, "kind": "tool_use",
                    "id": block["id"],
                    "tool": block["name"].as_str().unwrap_or("tool"),
                    "summary": tool_summary(&block["input"]),
                })),
                "tool_result" => {
                    let raw = result_text(&block["content"]);
                    let (text, lines, truncated) = excerpt(&raw);
                    out.push(json!({
                        "offset": here, "ts": ts, "kind": "tool_result",
                        "tool_use_id": block["tool_use_id"],
                        "is_error": block["is_error"] == true,
                        "text": text, "lines": lines, "truncated": truncated,
                    }));
                }
                "image" | "document" => {
                    push_text(
                        &mut out,
                        here,
                        ts,
                        role,
                        &format!("[{}]", block["type"].as_str().unwrap_or("")),
                    );
                }
                _ => {}
            }
        }
    }
    out
}

fn push_text(out: &mut Vec<Value>, offset: u64, ts: Option<&str>, role: &str, text: &str) {
    let text = text.trim();
    if !text.is_empty() {
        out.push(json!({"offset": offset, "ts": ts, "kind": role, "text": clip(text, TEXT_LIMIT)}));
    }
}

/// One line saying what a tool call does: the first of these keys the input
/// has, so a search shows its pattern before the directory it searched.
fn tool_summary(input: &Value) -> String {
    let picked = [
        "command",
        "file_path",
        "pattern",
        "path",
        "url",
        "query",
        "description",
        "prompt",
    ]
    .iter()
    .find_map(|key| input[*key].as_str().filter(|v| !v.trim().is_empty()));
    let line = picked.map_or_else(|| input.to_string(), str::to_owned);
    clip(
        &line.split_whitespace().collect::<Vec<_>>().join(" "),
        SUMMARY_LIMIT,
    )
}

/// The text of a tool result. Parts that are not text, such as an image,
/// show as `[image]` so a result with only those does not look empty.
fn result_text(content: &Value) -> String {
    if let Some(text) = content.as_str() {
        return text.to_owned();
    }
    content
        .as_array()
        .into_iter()
        .flatten()
        .map(|part| match part["text"].as_str() {
            Some(text) => text.to_owned(),
            None => format!("[{}]", part["type"].as_str().unwrap_or("content")),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The first and last lines of a tool result, with the total line count.
fn excerpt(text: &str) -> (String, usize, bool) {
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    let short = |line: &&str| clip(line, RESULT_LINE_LIMIT);
    if total <= RESULT_HEAD_LINES + RESULT_TAIL_LINES {
        let clipped = lines
            .iter()
            .any(|l| l.chars().nth(RESULT_LINE_LIMIT).is_some());
        return (
            lines.iter().map(short).collect::<Vec<_>>().join("\n"),
            total,
            clipped,
        );
    }
    let mut kept: Vec<String> = lines[..RESULT_HEAD_LINES].iter().map(short).collect();
    kept.push(format!(
        "… {} lines omitted …",
        total - RESULT_HEAD_LINES - RESULT_TAIL_LINES
    ));
    kept.extend(lines[total - RESULT_TAIL_LINES..].iter().map(short));
    (kept.join("\n"), total, true)
}

/// The first `limit` characters, with an ellipsis when something was cut.
fn clip(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(v: &Value) -> String {
        format!("{v}\n")
    }

    #[test]
    fn parses_text_tools_and_results_and_skips_meta() {
        let text = [
            line(
                &json!({"type":"user","timestamp":"2026-12-19T10:00:00.000Z",
                "message":{"role":"user","content":"Add tests"}}),
            ),
            line(&json!({"type":"user","isMeta":true,"message":{"content":"caveat"}})),
            line(
                &json!({"type":"assistant","timestamp":"2026-12-19T10:00:05Z",
                "message":{"content":[
                    {"type":"thinking","thinking":"plan"},
                    {"type":"text","text":"Reading the tests."},
                    {"type":"tool_use","id":"t1","name":"Bash",
                     "input":{"command":"cargo  test\n -p auth","description":"run"}}]}}),
            ),
            line(&json!({"type":"user","timestamp":"2026-12-19T10:00:09Z",
                "message":{"content":[{"type":"tool_result","tool_use_id":"t1",
                    "is_error":true,"content":[{"type":"text","text":"FAILED"}]}]}})),
            line(&json!({"type":"file-history-snapshot"})),
            line(&json!({"type":"user","isCompactSummary":true,
                "message":{"content":"Earlier work, summarized"}})),
            line(&json!({"type":"assistant","isSidechain":true,
                "message":{"content":[{"type":"text","text":"subagent"}]}})),
            "not json\n".to_owned(),
        ]
        .concat();
        let entries = parse(text.as_bytes(), 100);
        let kinds: Vec<&str> = entries
            .iter()
            .map(|e| e["kind"].as_str().unwrap())
            .collect();
        assert_eq!(
            kinds,
            [
                "user",
                "thinking",
                "assistant",
                "tool_use",
                "tool_result",
                "compact",
                "raw"
            ]
        );
        assert_eq!(entries[0]["offset"], 100);
        assert_eq!(entries[0]["ts"], "2026-12-19T10:00:00.000Z");
        assert_eq!(entries[3]["summary"], "cargo test -p auth");
        assert_eq!(entries[4]["is_error"], true);
        assert_eq!(entries[4]["text"], "FAILED");
        assert_eq!(entries[5]["text"], "Earlier work, summarized");
        let last_offset = usize::try_from(entries[6]["offset"].as_u64().unwrap() - 100).unwrap();
        assert_eq!(&text[last_offset..], "not json\n");
    }

    #[test]
    fn long_results_keep_both_ends() {
        let body = (1..=100)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let (text, lines, truncated) = excerpt(&body);
        assert_eq!(lines, 100);
        assert!(truncated);
        assert!(text.starts_with("line 1\n"));
        assert!(text.contains("60 lines omitted"));
        assert!(text.ends_with("line 100"));
    }

    #[test]
    fn windows_follow_the_request() {
        assert_eq!(window(Request::Tail, 1000, 300), (700, 1000, false));
        assert_eq!(window(Request::Tail, 100, 300), (0, 100, false));
        assert_eq!(window(Request::After(900), 1000, 300), (900, 1000, false));
        // Polling with nothing appended is not a reset.
        assert_eq!(window(Request::After(1000), 1000, 300), (1000, 1000, false));
        assert_eq!(window(Request::After(100), 1000, 300), (100, 400, false));
        // A file that shrank was replaced: read its end again.
        assert_eq!(window(Request::After(2000), 1000, 300), (700, 1000, true));
        assert_eq!(window(Request::Before(500), 1000, 300), (200, 500, false));
        assert_eq!(window(Request::Before(5000), 1000, 300), (700, 1000, false));
        assert_eq!(window(Request::Before(0), 1000, 300), (0, 0, false));
    }

    #[test]
    fn only_complete_lines_are_returned() {
        let chunk = Chunk {
            start: 10,
            bytes: b"tial\nfull 1\nfull 2\nwriting".to_vec(),
        };
        let (start, end, bytes) = complete_lines(&chunk);
        assert_eq!((start, end), (15, 29));
        assert_eq!(bytes, b"full 1\nfull 2\n");
        // The start of the file starts a line.
        let first = Chunk {
            start: 0,
            bytes: b"tial\nfull".to_vec(),
        };
        assert_eq!(complete_lines(&first), (0, 5, &b"tial\n"[..]));
        let none = Chunk {
            start: 10,
            bytes: b"no newline".to_vec(),
        };
        assert_eq!(complete_lines(&none), (10, 10, &b""[..]));
    }

    /// A reader over bytes in memory that records the window lengths asked for.
    fn reader<'a>(
        data: &'a [u8],
        lens: &'a mut Vec<u64>,
    ) -> impl FnMut(Request, u64) -> Result<Option<(Chunk, bool)>, String> + 'a {
        move |request, len| {
            lens.push(len);
            let size = data.len() as u64;
            let (start, end, reset) = window(request, size, len);
            let at = |n: u64| usize::try_from(n).unwrap();
            let bytes = data[at(start)..at(end)].to_vec();
            Ok(Some((Chunk { start, bytes }, reset)))
        }
    }

    #[test]
    fn a_window_without_a_whole_line_grows() {
        let long = format!("{}\n", "x".repeat(5000));
        let data = format!(
            "{long}{}\n",
            json!({"type":"user","message":{"content":"hi"}})
        );
        let mut lens = Vec::new();
        // An offset inside a line skips the rest of it.
        let tail_of_long = long.len() as u64 - 10;
        let result = load(
            Request::After(tail_of_long),
            1024,
            reader(data.as_bytes(), &mut lens),
        )
        .unwrap()
        .unwrap();
        assert_eq!(result["end"], data.len());
        assert_eq!(result["entries"].as_array().unwrap().len(), 1);
        assert_eq!(lens, [1025]);
        // From a boundary the first line is kept whole.
        let mut lens = Vec::new();
        let result = load(
            Request::After(long.len() as u64),
            1024,
            reader(data.as_bytes(), &mut lens),
        )
        .unwrap()
        .unwrap();
        assert_eq!(result["entries"][0]["kind"], "user");
        let mut lens = Vec::new();
        let result = load(Request::After(0), 1024, reader(data.as_bytes(), &mut lens))
            .unwrap()
            .unwrap();
        assert_eq!(lens, [1024, MAX_WINDOW]);
        assert_eq!(result["entries"][0]["kind"], "raw");
        assert_eq!(result["entries"][1]["kind"], "user");
    }

    #[test]
    fn a_line_longer_than_any_window_is_skipped_both_ways() {
        let small = |text: &str| format!("{}\n", json!({"type":"user","message":{"content":text}}));
        let huge = format!(
            "{}\n",
            "x".repeat(usize::try_from(MAX_WINDOW).unwrap() + 1_000_000)
        );
        let data = format!("{}{huge}{}", small("before"), small("after"));
        let bytes = data.as_bytes();
        let texts = |v: &Value| -> Vec<String> {
            v["entries"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["text"].as_str().unwrap().to_owned())
                .collect()
        };
        let mut lens = Vec::new();
        let first = load(Request::After(0), 1024, reader(bytes, &mut lens))
            .unwrap()
            .unwrap();
        assert_eq!(texts(&first), ["before"]);
        let next = load(
            Request::After(first["end"].as_u64().unwrap()),
            1024,
            reader(bytes, &mut lens),
        )
        .unwrap()
        .unwrap();
        assert_eq!(texts(&next), ["after"]);
        assert_eq!(next["end"], data.len());
        assert_eq!(next["note"], SKIPPED);
        let tail = load(Request::Tail, 1024, reader(bytes, &mut lens))
            .unwrap()
            .unwrap();
        assert_eq!(texts(&tail), ["after"]);
        let stuck = load(
            Request::Before(tail["start"].as_u64().unwrap()),
            1024,
            reader(bytes, &mut lens),
        )
        .unwrap()
        .unwrap();
        assert_eq!(texts(&stuck), Vec::<String>::new());
        assert_eq!(stuck["note"], SKIPPED);
        let earlier = load(
            Request::Before(stuck["start"].as_u64().unwrap()),
            1024,
            reader(bytes, &mut lens),
        )
        .unwrap()
        .unwrap();
        assert_eq!(texts(&earlier), ["before"]);
    }

    #[test]
    fn a_replaced_file_stays_reset_after_a_skip() {
        let huge = format!(
            "{}\n",
            "x".repeat(usize::try_from(MAX_WINDOW).unwrap() + 1_000)
        );
        let data = format!(
            "{}\n{huge}",
            json!({"type":"user","message":{"content":"hi"}})
        );
        let mut lens = Vec::new();
        let past = data.len() as u64 + 100;
        let v = load(
            Request::After(past),
            1024,
            reader(data.as_bytes(), &mut lens),
        )
        .unwrap()
        .unwrap();
        assert_eq!(v["reset"], true);
        assert_eq!(v["end"], data.len());
    }

    #[test]
    fn an_end_inside_a_line_still_being_written_is_safe_to_follow() {
        let small = |text: &str| format!("{}\n", json!({"type":"user","message":{"content":text}}));
        let writing = "y".repeat(usize::try_from(MAX_WINDOW).unwrap() + 1_000);
        let mut data = format!("{}{writing}", small("one"));
        let mut lens = Vec::new();
        let first = load(Request::Tail, 1024, reader(data.as_bytes(), &mut lens))
            .unwrap()
            .unwrap();
        let mut end = first["end"].as_u64().unwrap();
        let v = load(
            Request::After(end),
            1024,
            reader(data.as_bytes(), &mut lens),
        )
        .unwrap()
        .unwrap();
        assert_eq!(v["entries"].as_array().unwrap().len(), 0);
        end = v["end"].as_u64().unwrap();
        // The long line ends and another follows: only the new line shows.
        data.push_str("\"}}\n");
        data.push_str(&small("two"));
        let v = load(
            Request::After(end),
            1024,
            reader(data.as_bytes(), &mut lens),
        )
        .unwrap()
        .unwrap();
        let texts: Vec<&str> = v["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["text"].as_str().unwrap())
            .collect();
        assert_eq!(texts, ["two"]);
        assert_eq!(v["end"], data.len());
    }

    #[test]
    fn large_responses_keep_whole_lines_within_the_budget() {
        let text = "z".repeat(100_000);
        let entries: Vec<Value> = (0..60u64)
            .map(|i| json!({"offset": i * 1000, "kind": "user", "text": text}))
            .collect();
        let (start, end, kept) = fit(entries.clone(), 0, 60_000, Request::After(0));
        assert_eq!(start, 0);
        assert_eq!(end, kept.len() as u64 * 1000);
        assert!(kept.len() < 60 && kept.len() > 30);
        let (start, end, kept) = fit(entries, 0, 60_000, Request::Tail);
        assert_eq!(end, 60_000);
        assert_eq!(start, 60_000 - kept.len() as u64 * 1000);
        assert_eq!(kept.last().unwrap()["offset"], 59_000);
    }

    #[test]
    fn remote_output_parses_and_session_ids_are_checked() {
        // Output from shell startup files may come before the marker.
        let (chunk, reset) = parse_remote(b"motd\nRYUGU-TRANSCRIPT 120 20 1\n{}\n")
            .unwrap()
            .unwrap();
        assert_eq!((chunk.start, reset), (20, true));
        assert_eq!(chunk.bytes, b"{}\n");
        assert!(parse_remote(b"RYUGU-TRANSCRIPT 10 20 0\n").is_err());
        assert!(parse_remote(b"RYUGU-TRANSCRIPT 10 2 2\n").is_err());
        assert!(
            parse_remote(b"RYUGU-TRANSCRIPT MISSING\n")
                .unwrap()
                .is_none()
        );
        assert!(parse_remote(b"oops\n").is_err());
        assert!(valid_session_id("3f2a9c1e-5b7d-4e8a-9c21-7d4e5f6a8b90"));
        assert!(!valid_session_id("a b"));
        assert!(!valid_session_id("x;rm"));
        assert!(!valid_session_id(""));
    }

    #[test]
    fn remote_script_reads_the_same_windows_as_local() {
        let home = std::env::temp_dir().join(format!("ryugu-transcript-{}", std::process::id()));
        let project = home.join(".claude/projects/-src-app");
        std::fs::create_dir_all(&project).unwrap();
        let data = b"first line\nsecond line\nthird";
        let path = project.join("sess-1.jsonl");
        std::fs::write(&path, data).unwrap();
        let run = |request| {
            let out = std::process::Command::new("sh")
                .args(["-c", &remote_script("sess-1", request, 12)])
                .env("HOME", &home)
                .env_remove("CLAUDE_CONFIG_DIR")
                .output()
                .unwrap();
            parse_remote(&out.stdout).unwrap()
        };
        for request in [
            Request::Tail,
            Request::After(11),
            Request::After(28),
            Request::After(500),
            Request::After(u64::MAX),
            Request::Before(23),
            Request::Before(500),
            Request::Before(0),
            Request::Before(u64::MAX),
        ] {
            let (remote, remote_reset) = run(request).unwrap();
            let (local, local_reset) = read_local(&path, request, 12).unwrap().unwrap();
            assert_eq!(
                (remote.start, remote.bytes, remote_reset),
                (local.start, local.bytes, local_reset),
                "{request:?}"
            );
        }
        assert!(
            std::process::Command::new("sh")
                .args(["-c", &remote_script("missing", Request::Tail, 12)])
                .env("HOME", &home)
                .env_remove("CLAUDE_CONFIG_DIR")
                .output()
                .unwrap()
                .stdout
                .starts_with(b"RYUGU-TRANSCRIPT MISSING")
        );
        std::fs::remove_dir_all(&home).unwrap();
    }
}
