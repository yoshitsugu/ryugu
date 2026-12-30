//! A worker's conversation, read from the transcript its tool keeps on the
//! host the worker runs on: Claude Code at
//! `<config>/projects/<project>/<session-id>.jsonl`, pi at
//! `<agent dir>/sessions/<directory>/<time>_<session-id>.jsonl`. Ryugu starts
//! both with its own session ID, and a follow-up keeps it, so the file is
//! found by that name alone. Codex names its sessions itself and keeps them at
//! `<codex home>/sessions/<date>/rollout-<time>-<codex-id>.jsonl`; the file
//! that `ryugu-cli` leaves for a follow-up says which one is the worker's.
//!
//! The entry formats belong to the tools and change between releases:
//! unknown entries are skipped and a line that is not JSON is shown raw.
//! Entries are taken in file order: a pi branch left with `/tree` still shows.
//! Reads go by byte offset, so a long transcript is read a window at a time
//! and an open view only reads what was appended since.
//!
//! Tool output can hold secrets. The transcript is read only for the
//! operator who opens it and is never put into the snapshot or a manager
//! prompt.
use ryugu_core::agents::{self, Agent};
use ryugu_core::transcript::{SUMMARY_LIMIT as COMPACT_LIMIT, whole};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::HashSet;
use std::ffi::OsString;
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
const SCRIPT_LIMIT: usize = 64 * 1024;
const SKIPPED: &str = "A transcript line is longer than 6 MiB and is not shown.";
const TOO_LARGE: &str = "A transcript line is too large to show; it was skipped.";
/// Entries in one response stay under this, below the 8 MiB a client takes.
pub(crate) const RESPONSE_BUDGET: usize = 4 * 1024 * 1024;
const MARKER: &[u8] = b"RYUGU-TRANSCRIPT ";

/// Which part of the file to read. Offsets are bytes.
#[derive(Debug, Clone, Copy)]
pub enum Request {
    /// The end of the file: what a newly opened view shows first.
    Tail,
    /// What was appended at or after this offset, normally an earlier
    /// read's `end`. An offset inside a line skips the rest of that line.
    /// An offset past the end of the file means the file was replaced by a
    /// shorter one, and its end is read instead.
    After(u64),
    /// What comes before this offset, an earlier read's `start`. An offset
    /// past the end of the file means the file was replaced, as for
    /// `After`, so its end is read instead.
    Before(u64),
}

/// Bytes of the file from `start`.
#[derive(Debug)]
pub struct Chunk {
    pub start: u64,
    pub bytes: Vec<u8>,
}

/// What a worker command leaves a transcript as, for [`reads`]: the tool's
/// name, or that there is none.
pub fn kept_by(argv: &[String]) -> &'static str {
    let none = ["--no-session-persistence", "--no-session", "--ephemeral"];
    // `ryugu-cli worker` takes it as `--arg=--flag`.
    let told = |arg: &String| none.contains(&arg.strip_prefix("--arg=").unwrap_or(arg));
    let simulated = argv.get(1).is_some_and(|arg| arg == "simulated-worker");
    // Only the hook that `ryugu-cli` gives Codex tells which session is whose.
    let bare_codex = argv
        .first()
        .is_some_and(|command| Path::new(command).file_stem() == Some("codex".as_ref()));
    if simulated || bare_codex || argv.iter().any(told) {
        return "unsaved";
    }
    agents::identify(argv).map_or("unknown", |command| command.agent.name())
}

/// Whether `file`, the newest transcript of a session, can be of a run, by
/// what [`kept_by`] said when it started. A command it does not know may well
/// start a tool that has one.
pub fn reads(kept_by: Option<&str>, session_id: &str, file: &str) -> bool {
    let tool = if file.starts_with("rollout-") {
        "codex"
    } else if file.strip_suffix(".jsonl") == Some(session_id) {
        "claude"
    } else {
        "pi"
    };
    match kept_by {
        None | Some("unknown") => true,
        Some(kept_by) => kept_by == tool,
    }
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
/// whether an offset past the end made it fall back to the tail (the file
/// was replaced or truncated).
///
/// `After(n)` starts one byte before `n`, so whether `n` starts a line is
/// seen in the data: [`complete_lines`] drops a newline there alone, and the
/// rest of a line that `n` is inside. That byte counts toward `len`.
pub fn window(request: Request, size: u64, len: u64) -> (u64, u64, bool) {
    match request {
        Request::After(n) if n <= size => {
            let start = n.saturating_sub(1);
            (start, size.min(start.saturating_add(len)), false)
        }
        Request::Before(n) if n <= size => (n.saturating_sub(len), n, false),
        Request::Tail | Request::After(_) | Request::Before(_) => (
            size.saturating_sub(len),
            size,
            !matches!(request, Request::Tail),
        ),
    }
}

/// The complete lines of a chunk: `(first line's offset, end offset, bytes)`.
/// A chunk that does not start the file drops everything up to its first
/// newline: a partial line, or for a read that starts one byte early on
/// purpose, just that byte. The last line counts only once its newline is
/// written, since the tool may still be writing it.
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

/// The transcript file of a session on this machine, if its tool has
/// written one, and a place that could not be searched for it.
pub fn find_local(session_id: &str) -> (Option<PathBuf>, Option<PathBuf>) {
    let dir = |name: &str| std::env::var_os(name).filter(|d| !d.is_empty());
    find(session_id, dir)
}

/// The newest of the session's files, since a worker's follow-up can run on
/// another tool under the same ID. `dir` looks up an environment variable. A
/// place that cannot be read is passed over, since it need not have to do
/// with this session, but the last one is returned too: a newer file may be
/// there.
fn find(
    session_id: &str,
    dir: impl Fn(&str) -> Option<OsString>,
) -> (Option<PathBuf>, Option<PathBuf>) {
    let unreadable = RefCell::new(None);
    let note = |at: &Path, e: &std::io::Error| {
        use std::io::ErrorKind::{NotADirectory, NotFound};
        if !matches!(e.kind(), NotFound | NotADirectory) {
            unreadable.replace(Some(at.to_path_buf()));
        }
    };
    let home = || dir("HOME").map(PathBuf::from);
    let list = |at: &Path| {
        let entries = std::fs::read_dir(at).inspect_err(|e| note(at, e));
        entries.into_iter().flatten().flatten()
    };
    let claude = dir("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| Some(home()?.join(".claude")));
    let claude = claude
        .iter()
        .flat_map(|root| list(&root.join("projects")))
        .map(|project| project.path().join(format!("{session_id}.jsonl")));
    // With a session directory of its own, pi keeps the files right in it.
    let pi = dir("PI_CODING_AGENT_SESSION_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            let agent = dir("PI_CODING_AGENT_DIR").map(PathBuf::from);
            Some(
                agent
                    .or_else(|| Some(home()?.join(".pi/agent")))?
                    .join("sessions"),
            )
        });
    let pi_name = format!("_{session_id}.jsonl");
    let pi = pi
        .iter()
        .flat_map(|root| list(root))
        .flat_map(|entry| {
            let path = entry.path();
            let inside: Vec<PathBuf> = list(&path).map(|file| file.path()).collect();
            std::iter::once(path).chain(inside)
        })
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().ends_with(&pi_name))
        });
    let codex_id = home()
        .map(|home| home.join(Agent::Codex.session_note(session_id)))
        .and_then(|name| {
            let id = std::fs::read_to_string(&name);
            id.inspect_err(|e| note(&name, e)).ok()
        })
        .map(|id| id.trim_end_matches('\n').to_owned())
        .filter(|id| valid_session_id(id));
    let codex = codex_id.iter().flat_map(|id| {
        let root = dir("CODEX_HOME")
            .map(PathBuf::from)
            .or_else(|| Some(home()?.join(".codex")));
        // A directory each for the year, the month and the day, then the file.
        let mut paths: Vec<PathBuf> = root.map(|root| root.join("sessions")).into_iter().collect();
        for _ in 0..4 {
            paths = paths
                .iter()
                .flat_map(|at| list(at))
                .map(|entry| entry.path())
                .collect();
        }
        // A rollout that branched off has an ID of its own after the session's.
        let (whole, branch) = (format!("-{id}.jsonl"), format!("-{id}_"));
        paths.into_iter().filter(move |path| {
            path.file_name().is_some_and(|name| {
                let name = name.to_string_lossy();
                name.starts_with("rollout-")
                    && (name.ends_with(&whole)
                        || (name.contains(&branch) && name.ends_with(".jsonl")))
            })
        })
    });
    // Of files written at the same moment, the last by path, as in the remote
    // script.
    let newest = codex
        .chain(pi)
        .chain(claude)
        .filter_map(|path| {
            let meta = path.metadata().inspect_err(|e| note(&path, e)).ok()?;
            meta.is_file()
                .then(|| (meta.modified().ok(), path.into_os_string()))
        })
        .max()
        .map(|(_, path)| PathBuf::from(path));
    (newest, unreadable.into_inner())
}

/// `None` when the file is gone, as after the tool's cleanup.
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
/// <reset> <file name> <time> <unreadable>` and then the window's bytes. The
/// size is `MISSING` when the host has no transcript for the session. The
/// time is the host's clock, and what comes last is a directory that could
/// not be searched, if any. It looks in the same places as [`find_local`] and
/// takes the newest file. The marker lets output from
/// shell startup files come first. Run it with `sh -c`: a login shell such as
/// zsh fails on a glob that matches nothing. The session ID must pass
/// [`valid_session_id`]; it is the only value put in. Codex's own ID is read
/// and checked by the script.
pub fn remote_script(session_id: &str, request: Request, len: u64) -> String {
    let (mode, n) = match request {
        Request::Tail => ("tail", 0),
        Request::After(n) => ("after", n),
        Request::Before(n) => ("before", n),
    };
    // Shell arithmetic is signed 64-bit; any larger offset is past the end
    // of every file anyway.
    let n = n.min(u64::MAX >> 1);
    let note = Agent::Codex.session_note(session_id);
    format!(
        r#"LC_ALL=C
f=; u=; p=${{PI_CODING_AGENT_SESSION_DIR:-${{PI_CODING_AGENT_DIR:-$HOME/.pi/agent}}/sessions}}
a=${{CLAUDE_CONFIG_DIR:-$HOME/.claude}}/projects
x=$(cat "$HOME/{note}" 2>/dev/null)
case $x in *[!A-Za-z0-9_-]*) x= ;; esac
r=${{CODEX_HOME:-$HOME/.codex}}/sessions
for d in "$a" "$a"/* "$p" "$p"/* ${{x:+"$r" "$r"/* "$r"/*/* "$r"/*/*/*}}; do
  if [ -d "$d" ] && ! {{ [ -r "$d" ] && [ -x "$d" ]; }}; then u=$(printf %s "$d" | tr '\n' ' '); fi
done
q=$HOME/{note}
if [ -e "$q" ] && [ ! -r "$q" ]; then u=$q; fi
for d in "$a" "$p" "$q" ${{x:+"$r"}}; do
  while [ -n "$d" ] && [ ! -e "$d" ]; do case $d in */*) d=${{d%/*}} ;; *) d= ;; esac; done
  if [ -d "$d" ] && [ ! -x "$d" ]; then u=$(printf %s "$d" | tr '\n' ' '); fi
done
for c in "$a"/*/{session_id}.jsonl "$p"/*_{session_id}.jsonl "$p"/*/*_{session_id}.jsonl ${{x:+"$r"/*/*/*/rollout-*-"$x".jsonl "$r"/*/*/*/rollout-*-"$x"_*.jsonl}}; do
  if [ -f "$c" ] && {{ [ -z "$f" ] || [ "$c" -nt "$f" ] || {{ ! [ "$f" -nt "$c" ] && [ "$c" \> "$f" ]; }}; }}; then f=$c; fi
done
if [ -z "$f" ]; then printf 'RYUGU-TRANSCRIPT MISSING 0 0 - %s %s\n' "$(date +%s)" "$u"; exit 0; fi
size=$(wc -c < "$f" | tr -d ' '); mode={mode}; n={n}; len={len}; reset=0
if [ "$mode" != tail ] && [ "$n" -gt "$size" ]; then mode=tail; reset=1; fi
case $mode in
  after) start=$((n > 0 ? n - 1 : 0)); end=$((start + len < size ? start + len : size)) ;;
  before) end=$n; start=$((n > len ? n - len : 0)) ;;
  *) end=$size; start=$((size > len ? size - len : 0)) ;;
esac
printf 'RYUGU-TRANSCRIPT %s %s %s %s %s %s\n' "$size" "$start" "$reset" "${{f##*/}}" "$(date +%s)" "$u"
if [ "$end" -gt "$start" ]; then tail -c +$((start + 1)) "$f" | head -c $((end - start)); fi"#
    )
}

/// What the output of [`remote_script`] says besides the window.
#[derive(Default)]
pub struct Remote {
    /// The name of the file it is from.
    pub file: String,
    /// The host's clock when it was read.
    pub now: Option<i64>,
    /// As in [`find_local`].
    pub unreadable: Option<PathBuf>,
}

pub fn remote_info(output: &[u8]) -> Remote {
    let header = output
        .split(|&b| b == b'\n')
        .find_map(|line| line.strip_prefix(MARKER))
        .unwrap_or_default();
    let header = String::from_utf8_lossy(header);
    let mut fields = header.splitn(6, ' ').skip(3);
    Remote {
        file: fields.next().unwrap_or_default().to_owned(),
        now: fields.next().and_then(|now| now.parse().ok()),
        unreadable: fields.next().filter(|at| !at.is_empty()).map(PathBuf::from),
    }
}

/// Parse the output of [`remote_script`] run with the same `request` and
/// `len`. `None` when the host has no transcript. The window is worked out
/// again from the size the host reported, and a read that stopped early, as
/// when the file went away mid-read, is an error rather than a short page.
pub fn parse_remote(
    output: &[u8],
    request: Request,
    len: u64,
) -> Result<Option<(Chunk, bool)>, String> {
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
    if header.split(' ').next() == Some("MISSING") {
        return Ok(None);
    }
    let bad = || format!("unexpected transcript header {header:?}");
    let mut fields = header.split_whitespace().take(3).map(str::parse::<u64>);
    let (Some(Ok(size)), Some(Ok(start)), Some(Ok(flag @ (0 | 1)))) =
        (fields.next(), fields.next(), fields.next())
    else {
        return Err(bad());
    };
    let (expected, end, reset) = window(request, size, len);
    if start != expected || (flag == 1) != reset {
        return Err(bad());
    }
    let body = &after_marker[newline + 1..];
    let want = usize::try_from(end - start).map_err(|_| bad())?;
    if body.len() < want {
        return Err(format!(
            "transcript read stopped after {} of {want} bytes",
            body.len()
        ));
    }
    Ok(Some((
        Chunk {
            start,
            bytes: body[..want].to_vec(),
        },
        reset,
    )))
}

/// Read a window, read it again at the largest size when it holds no
/// complete line, then parse the lines: at most two reads. `read` reads one
/// window of the given length. A line longer than the largest window is
/// skipped one window per call: reading on returns that window's end with no
/// entries, and the next `After` goes on from there; reading back stops at
/// it and the next `Before` goes on from there.
///
/// Every read but one from the start of the file drops what comes before
/// its first newline (see [`window`]), so `end` may safely point inside a
/// line.
pub fn load(
    request: Request,
    len: u64,
    mut read: impl FnMut(Request, u64) -> Result<Option<(Chunk, bool)>, String>,
) -> Result<Option<Value>, String> {
    let mut len = len.clamp(1024, MAX_WINDOW);
    loop {
        let Some((chunk, reset)) = read(request, len)? else {
            return Ok(None);
        };
        let (start, end, lines) = complete_lines(&chunk);
        let full = chunk.bytes.len() as u64 >= len;
        if lines.is_empty() && full {
            if len < MAX_WINDOW {
                len = MAX_WINDOW;
                continue;
            }
            return Ok(Some(json!({
                "start": chunk.start,
                "end": chunk.start + len,
                "reset": reset,
                "entries": [],
                "note": SKIPPED,
            })));
        }
        let entries = parse(lines, start);
        let of_end = reset || matches!(request, Request::Tail);
        if entries.is_empty() && of_end && start > 0 && len < MAX_WINDOW {
            // The last steps are further back, as before a very long line.
            len = MAX_WINDOW;
            continue;
        }
        let (start, end, entries, note) = fit(entries, start, end, request, RESPONSE_BUDGET);
        return Ok(Some(json!({
            "start": start,
            "end": end,
            "reset": reset,
            "entries": entries,
            "note": note,
        })));
    }
}

/// [`load`] for a worker whose transcript can move to another file, when a
/// follow-up runs on another tool. An offset counts only in the file it came
/// from, `asked`: from any other the end is read, marked as a reset. `read`
/// also names the file it read.
pub fn load_file(
    request: Request,
    asked: Option<&str>,
    len: u64,
    mut read: impl FnMut(Request, u64) -> Result<Option<((Chunk, bool), String)>, String>,
) -> Result<Option<Value>, String> {
    let mut file = String::new();
    let mut load_from = |request| {
        let loaded = load(request, len, |request, len| {
            Ok(read(request, len)?.map(|(chunk, name)| {
                file = name;
                chunk
            }))
        })?;
        Ok::<_, String>(loaded.map(|mut value| {
            value["file"] = json!(file);
            value
        }))
    };
    let loaded = load_from(request)?;
    let moved = |value: &Value| asked.is_some_and(|asked| value["file"] != asked);
    if matches!(request, Request::Tail) || !loaded.as_ref().is_some_and(moved) {
        return Ok(loaded);
    }
    Ok(load_from(Request::Tail)?.map(|mut value| {
        value["reset"] = json!(true);
        value
    }))
}

/// Keep a response within `budget` bytes by whole lines: the oldest lines
/// when reading on, the newest when reading back, with `start` or `end`
/// moved to where the kept lines stop. A line too large to keep at all is
/// passed over with a note, so the next read goes on past it.
fn fit(
    entries: Vec<Value>,
    start: u64,
    end: u64,
    request: Request,
    budget: usize,
) -> (u64, u64, Vec<Value>, Option<&'static str>) {
    let size = |e: &Value| e.to_string().len();
    if entries.iter().map(size).sum::<usize>() <= budget {
        return (start, end, entries, None);
    }
    let line_of = |e: &Value| e["offset"].as_u64().unwrap_or(start);
    let mut used = 0;
    if matches!(request, Request::After(_)) {
        let cut = entries
            .iter()
            .find(|e| {
                used += size(e);
                used > budget
            })
            .map_or(end, line_of);
        let first = entries.first().map_or(start, line_of);
        if cut <= first {
            // The first line alone is over the budget: end after it.
            let next = entries
                .iter()
                .map(line_of)
                .find(|&offset| offset > first)
                .unwrap_or(end);
            return (start, next, Vec::new(), Some(TOO_LARGE));
        }
        let kept = entries.into_iter().filter(|e| line_of(e) < cut).collect();
        (start, cut, kept, None)
    } else {
        let cut = entries
            .iter()
            .rev()
            .find(|e| {
                used += size(e);
                used > budget
            })
            .map_or(start, line_of);
        // The line that overflowed is dropped whole; the next line starts
        // where its entries' offset says, found among the kept entries.
        let last = entries.last().map_or(end, line_of);
        if cut >= last {
            // The last line alone is over the budget: start at it, so the
            // next `Before` reads what comes before it.
            return (last, end, Vec::new(), Some(TOO_LARGE));
        }
        let kept: Vec<Value> = entries.into_iter().filter(|e| line_of(e) > cut).collect();
        let first = kept.first().map_or(end, line_of);
        (first, end, kept, None)
    }
}

/// Normalize transcript lines into what the work log shows.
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
            Ok(entry) if is_pi(&entry) => from_pi(&entry),
            Ok(entry) if entry["payload"].is_object() => {
                if let Some(call) = codex_failed(&entry) {
                    out.push(json!({
                        "offset": here, "kind": "tool_failed", "tool_use_id": call,
                    }));
                    continue;
                }
                match from_codex(&entry) {
                    Some(entry) => entry,
                    None => continue,
                }
            }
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
                "text": clip(text.trim(), COMPACT_LIMIT), "whole": whole(text.trim()),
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

fn is_pi(entry: &Value) -> bool {
    matches!(
        entry["type"].as_str(),
        Some("message" | "compaction" | "custom_message")
    )
}

/// A pi entry in the shape Claude Code writes, so that both are read alike.
fn from_pi(entry: &Value) -> Value {
    let shaped = |role: &Value, content: Value| {
        json!({
            "type": role, "timestamp": entry["timestamp"], "message": {"content": content},
        })
    };
    if entry["type"] == "compaction" {
        let mut summary = shaped(&json!("user"), entry["summary"].clone());
        summary["isCompactSummary"] = json!(true);
        return summary;
    }
    if entry["type"] == "custom_message" {
        // What Ryugu's own extension said to the worker, such as the answer
        // to a question. Other extensions' messages are theirs to show.
        let ours = entry["customType"]
            .as_str()
            .is_some_and(|kind| kind.starts_with("ryugu-"));
        return if ours {
            shaped(&json!("user"), entry["content"].clone())
        } else {
            Value::Null
        };
    }
    let message = &entry["message"];
    let content = &message["content"];
    match message["role"].as_str().unwrap_or_default() {
        "toolResult" => shaped(
            &json!("user"),
            json!([{
                "type": "tool_result", "tool_use_id": message["toolCallId"],
                "is_error": message["isError"], "content": content,
            }]),
        ),
        "assistant" => {
            let text = content
                .as_str()
                .map(|text| json!([{"type": "text", "text": text}]));
            let mut blocks: Vec<Value> = text
                .as_ref()
                .unwrap_or(content)
                .as_array()
                .into_iter()
                .flatten()
                .map(|block| match block["type"].as_str() {
                    Some("toolCall") => json!({
                        "type": "tool_use", "id": block["id"],
                        "name": block["name"], "input": block["arguments"],
                    }),
                    Some("text") => {
                        let text = block["text"].as_str().unwrap_or_default();
                        let text = relayed_by_pi(text).unwrap_or_else(|| text.to_owned());
                        json!({"type": "text", "text": text})
                    }
                    _ => block.clone(),
                })
                .collect();
            // A failed model call may leave nothing but this.
            if let Some(error) = message["errorMessage"].as_str() {
                blocks.push(json!({"type": "text", "text": format!("Error: {error}")}));
            }
            shaped(&message["role"], json!(blocks))
        }
        _ => shaped(&message["role"], content.clone()),
    }
}

/// The question or report that ends a pi worker's turn as one JSON object,
/// as lines to read. It may have been refused, so the work log can be the only
/// place that has it.
fn relayed_by_pi(text: &str) -> Option<String> {
    let text = text.trim();
    let text = text
        .strip_prefix("```")
        .and_then(|rest| rest.strip_suffix("\n```")?.split_once('\n'))
        .map_or(text, |(_, body)| body);
    let mut fields = serde_json::from_str::<serde_json::Map<String, Value>>(text).ok()?;
    let action = fields.remove("ryugu")?;
    if action != "question" && action != "result" {
        return None;
    }
    let mut lines = match fields.remove("summary") {
        Some(Value::String(summary)) => vec![summary],
        _ => return None,
    };
    // In the order the worker is told to write them; the map has its own.
    let order = [
        "decision_needed",
        "background",
        "impact",
        "changed_files",
        "tests_run",
        "open_issues",
    ];
    let known = order.iter().filter_map(|key| fields.remove_entry(*key));
    let mut fields_in_order: Vec<(String, Value)> = known.collect();
    fields_in_order.extend(fields);
    for (key, value) in fields_in_order {
        let value = value
            .as_str()
            .map_or_else(|| value.to_string(), str::to_owned);
        lines.push(format!("{key}: {value}"));
    }
    Some(lines.join("\n"))
}

/// A Codex entry in the shape Claude Code writes. `None` for what is not a
/// part of the conversation, such as what subagents tell each other. Codex
/// also writes most items as an `event_msg`. Those have a command's exit code
/// as a field, but on a line of their own and not in every mode, so only what
/// [`codex_failed`] finds in them is used.
fn from_codex(entry: &Value) -> Option<Value> {
    let shaped = |role: &str, content: Value| {
        json!({
            "type": role, "timestamp": entry["timestamp"], "message": {"content": content},
        })
    };
    let item = &entry["payload"];
    if entry["type"] == "compacted" {
        // The summary may be kept only in a form Codex alone can read.
        let text = item["message"].as_str().filter(|text| !text.is_empty())?;
        // It opens with a line for the model that goes on from it.
        let text = match text.split_once('\n') {
            Some((first, rest)) if first.starts_with("Another language model started") => rest,
            _ => text,
        };
        let mut summary = shaped("user", json!(text));
        summary["isCompactSummary"] = json!(true);
        return Some(summary);
    }
    // A turn that ended without an answer says why only here.
    if entry["type"] == "event_msg"
        && ["task_complete", "turn_complete", "turn_aborted"].contains(&item["type"].as_str()?)
    {
        let error = item["error"]["message"].as_str()?;
        let text = json!([{"type": "text", "text": format!("Error: {error}")}]);
        return Some(shaped("assistant", text));
    }
    if entry["type"] != "response_item" {
        return None;
    }
    let id = item["call_id"]
        .as_str()
        .or(item["id"].as_str())
        .or(entry["timestamp"].as_str());
    let call = |name: &Value, input: Value| {
        shaped(
            "assistant",
            json!([{"type": "tool_use", "id": id, "name": name, "input": input}]),
        )
    };
    // A tool the model has on its side: the call is over when it is written,
    // and no result follows.
    let over = |name: &str, input: Value| {
        let mut call = call(&json!(name), input);
        let done = json!({"type": "tool_result", "tool_use_id": id, "content": ""});
        call["message"]["content"].as_array_mut()?.push(done);
        Some(call)
    };
    Some(match item["type"].as_str()? {
        "message" if item["role"] == "assistant" => {
            shaped("assistant", codex_text(item["content"].as_array()?))
        }
        "message" if item["role"] == "user" => {
            // Codex puts the environment and AGENTS.md in as if the user had
            // said them, and names the kind of each part.
            let kinds = &item["internal_chat_message_metadata_passthrough"]["content_item_kinds"];
            let said = |i: usize, text: &str| match kinds[i].as_str() {
                Some(kind) if kind != "unknown" => kind.starts_with("user."),
                _ => ![
                    "<environment_context>",
                    "<user_instructions>",
                    "<turn_aborted>",
                    "<user_shell_command>",
                    "<subagent_notification>",
                    "<skill>",
                    "<hook_prompt ",
                    "<recommended_plugins>",
                    "<codex_internal_context",
                    "<goal_context>",
                    "# AGENTS.md instructions",
                    "Warning: apply_patch was requested via ",
                    "Warning: The maximum number of unified exec processes ",
                    "Warning: Your account was flagged for ",
                ]
                .iter()
                .any(|start| text.starts_with(start)),
            };
            let parts = item["content"].as_array()?;
            let parts: Vec<Value> = parts
                .iter()
                .enumerate()
                .filter(|(i, part)| said(*i, part["text"].as_str().unwrap_or_default()))
                .map(|(_, part)| part.clone())
                .collect();
            shaped("user", codex_text(&parts))
        }
        "reasoning" => {
            let parts = item["summary"].as_array()?;
            let thinking = |part: &Value| json!({"type": "thinking", "thinking": part["text"]});
            shaped("assistant", parts.iter().map(thinking).collect())
        }
        "function_call" => {
            let input = item["arguments"].as_str().unwrap_or_default();
            let mut input =
                serde_json::from_str(input).unwrap_or_else(|_| json!({"command": input}));
            // How a command or a script that takes long is waited for, or
            // typed to.
            let short = match item["name"].as_str() {
                Some("write_stdin") => Some(format!(
                    "session {} {}",
                    input["session_id"],
                    input["chars"].as_str().unwrap_or_default()
                )),
                Some("wait") => input["cell_id"].as_str().map(|cell| {
                    let end = input["terminate"] == true;
                    format!("{}cell {cell}", if end { "stop " } else { "" })
                }),
                // An older Codex gives the words of the command.
                Some("shell") => input["command"].as_array().map(|words| {
                    let words: Vec<&str> = words.iter().filter_map(Value::as_str).collect();
                    words.join(" ")
                }),
                _ => input["cmd"].as_str().map(str::to_owned),
            };
            if let Some(short) = short {
                input = json!({"command": short});
            }
            call(&item["name"], input)
        }
        "custom_tool_call" => {
            let input = item["input"].as_str().unwrap_or_default();
            call(&item["name"], json!({"command": codex_script(input)}))
        }
        "local_shell_call" => {
            let words = item["action"]["command"].as_array()?;
            let words: Vec<&str> = words.iter().filter_map(Value::as_str).collect();
            call(&json!("shell"), json!({"command": words.join(" ")}))
        }
        "tool_search_call" if item["call_id"].is_string() => {
            call(&json!("tool_search"), item["arguments"].clone())
        }
        "tool_search_call" => over("tool_search", item["arguments"].clone())?,
        "tool_search_output" if !item["call_id"].is_string() => return None,
        "web_search_call" => over("web_search", item["action"].clone())?,
        "image_generation_call" => over(
            "image_generation",
            json!({"prompt": item["revised_prompt"]}),
        )?,
        "function_call_output" | "custom_tool_call_output" | "tool_search_output" => {
            let output = match item["tools"].as_array() {
                Some(tools) => tools
                    .iter()
                    .filter_map(|tool| tool["name"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
                None => codex_result(&item["output"]),
            };
            // An older Codex writes a command's as JSON.
            let older: Option<Value> = output
                .starts_with('{')
                .then(|| serde_json::from_str(&output).ok())
                .flatten();
            let output = match older {
                Some(result) if result["metadata"]["exit_code"].is_i64() => format!(
                    "Exit code: {}\nOutput:\n{}",
                    result["metadata"]["exit_code"],
                    result["output"].as_str().unwrap_or_default()
                ),
                _ => output,
            };
            let (failed, text) = codex_output(&output);
            // A denied patch has only the words of the denial.
            let known = ["Exit code: ", "Success", "Script ", "{"];
            let denied = item["type"] == "custom_tool_call_output"
                && !known.iter().any(|with| output.starts_with(with));
            let failed = failed || denied;
            shaped(
                "user",
                json!([{
                    "type": "tool_result", "tool_use_id": id,
                    "is_error": failed, "content": text,
                }]),
            )
        }
        _ => return None,
    })
}

/// The call that a line of Codex's says was denied or failed. It comes right
/// before the call's result, whose words alone do not always tell.
fn codex_failed(entry: &Value) -> Option<&str> {
    let event = &entry["payload"];
    let (end, call) = match event["type"].as_str()? {
        "item_completed" => (&event["item"], &event["item"]["id"]),
        "patch_apply_end" | "mcp_tool_call_end" => (event, &event["call_id"]),
        _ => return None,
    };
    let undone = end["status"] == "failed"
        || end["status"] == "declined"
        || end["result"]["Err"].is_string()
        || end["result"]["Ok"]["isError"] == true;
    call.as_str().filter(|_| undone)
}

/// The parts of a Codex message: its text, and a mark for anything else.
fn codex_text(parts: &[Value]) -> Value {
    parts
        .iter()
        .map(
            |part| match part["text"].as_str().or(part["refusal"].as_str()) {
                Some(text) => json!({"type": "text", "text": text}),
                None => json!({"type": "image"}),
            },
        )
        .collect()
}

/// What the input of a freeform tool does: the commands a script runs and the
/// files a patch changes. The input itself when one of these cannot be told,
/// as for a script that puts a command together.
fn codex_script(input: &str) -> String {
    if input.trim_start().starts_with("*** Begin Patch") {
        let files = patched_files(input);
        return if files.is_empty() {
            input.to_owned()
        } else {
            files.join(", ")
        };
    }
    script_parts(input).map_or_else(|| input.to_owned(), |parts| parts.join(" · "))
}

fn patched_files(patch: &str) -> Vec<String> {
    // Codex takes a header with blanks before it too, but not everywhere.
    let kinds = ["*** Add File: ", "*** Update File: ", "*** Delete File: "];
    let blank = |line: &str| line.starts_with(char::is_whitespace);
    let header = |line: &str| kinds.iter().any(|kind| line.trim_start().starts_with(kind));
    if patch.lines().any(|line| blank(line) && header(line)) {
        return Vec::new();
    }
    let mut files: Vec<String> = Vec::new();
    for line in patch.lines().filter_map(|line| line.strip_prefix("*** ")) {
        if let Some((_, file)) = line.split_once(" File: ") {
            files.push(file.to_owned());
        } else if let (Some(to), Some(file)) = (line.strip_prefix("Move to: "), files.last_mut()) {
            *file = format!("{file} → {to}");
        }
    }
    files
}

/// `None` unless every command and every patch of the script is written out,
/// and for a script so long that telling would take a while.
fn script_parts(script: &str) -> Option<Vec<String>> {
    if script.len() > SCRIPT_LIMIT {
        return None;
    }
    let script = Script::read(script)?;
    if !script.names_its_tools() {
        return None;
    }
    let (run, patch) = ("exec_command", "apply_patch");
    let by_name =
        |string: &ScriptString| [run, patch, "constructor"].contains(&script.inside(string));
    if script.strings.iter().any(by_name) {
        return None;
    }
    let mut parts = Vec::new();
    for at in script.calls(run) {
        parts.push(script.command(script.given(at + run.len())?)?);
    }
    let mut files = Vec::new();
    let mut known = HashSet::new();
    for at in script.calls(patch) {
        let given = script.given(at + patch.len())?;
        // All uses of a variable are looked at together, the first time.
        let (name, _) = script.word(given);
        if !name.is_empty() && name != "String" && !known.insert(name) {
            continue;
        }
        let mut patched = patched_files(&script.patch(given)?);
        if patched.is_empty() {
            return None;
        }
        files.append(&mut patched);
    }
    if !files.is_empty() {
        parts.push(files.join(", "));
    }
    (!parts.is_empty()).then_some(parts)
}

/// A string of a script, with its quotes.
struct ScriptString {
    start: usize,
    end: usize,
    /// Whether a `${}` in it is filled in when the script runs.
    filled_in: bool,
}

/// A JavaScript text, read as far as telling its strings, regular expressions
/// and comments from its code takes.
struct Script<'a> {
    text: &'a str,
    /// `text` with what is inside of these left blank.
    code: String,
    strings: Vec<ScriptString>,
}

impl<'a> Script<'a> {
    /// `None` when one of these does not end, or when a slash can be read in
    /// two ways.
    fn read(text: &'a str) -> Option<Self> {
        if text.starts_with("#!") {
            return None;
        }
        let bytes = text.as_bytes();
        let mut code = bytes.to_vec();
        let mut strings = Vec::new();
        // The templates that the code read now is a `${}` of: where each
        // starts, and how many braces are open in it.
        let mut within: Vec<(usize, usize)> = Vec::new();
        let mut at = 0;
        while at < bytes.len() {
            let rest = &text.as_bytes()[at..];
            let mut template = None;
            match bytes[at] {
                b'/' if rest.starts_with(b"//") => {
                    let len = text[at..].find(['\n', '\r', '\u{2028}', '\u{2029}']);
                    let end = at + len.unwrap_or(rest.len());
                    code[at..end].fill(b' ');
                    at = end;
                    continue;
                }
                b'/' if rest.starts_with(b"/*") => {
                    let len = rest[2..].windows(2).position(|two| two == b"*/")?;
                    code[at..at + len + 4].fill(b' ');
                    at += len + 4;
                    continue;
                }
                b'/' if !divides(&code[..at], rest)? => {
                    let mut end = at + 1;
                    let mut in_class = false;
                    while in_class || *bytes.get(end)? != b'/' {
                        match bytes.get(end)? {
                            b'\n' => return None,
                            b'\\' => end += 1,
                            b'[' => in_class = true,
                            b']' => in_class = false,
                            _ => {}
                        }
                        end += 1;
                    }
                    code[at + 1..end].fill(b' ');
                    at = end;
                }
                quote @ (b'"' | b'\'') => {
                    let mut end = at + 1;
                    while *bytes.get(end)? != quote {
                        end += if bytes[end] == b'\\' { 2 } else { 1 };
                    }
                    code[at + 1..end].fill(b' ');
                    strings.push(ScriptString {
                        start: at,
                        end: end + 1,
                        filled_in: false,
                    });
                    at = end;
                }
                b'`' => template = Some((at, false)),
                b'{' => {
                    if let Some((_, open)) = within.last_mut() {
                        *open += 1;
                    }
                }
                b'}' => match within.last_mut() {
                    Some((start, 0)) => {
                        template = Some((*start, true));
                        within.pop();
                    }
                    Some((_, open)) => *open -= 1,
                    None => {}
                },
                _ => {}
            }
            at += 1;
            if let Some((start, filled_in)) = template {
                let from = at;
                while *bytes.get(at)? != b'`' && !bytes[at..].starts_with(b"${") {
                    at += if bytes[at] == b'\\' { 2 } else { 1 };
                }
                code[from..at].fill(b' ');
                if bytes[at] == b'`' {
                    at += 1;
                    strings.push(ScriptString {
                        start,
                        end: at,
                        filled_in,
                    });
                } else {
                    at += 2;
                    within.push((start, 0));
                }
            }
        }
        let code = String::from_utf8(code).ok()?;
        within.is_empty().then_some(Self {
            text,
            code,
            strings,
        })
    }

    /// Where the code says `name`, as a word of its own.
    fn words(&self, name: &str) -> impl Iterator<Item = usize> {
        self.code.match_indices(name).filter_map(move |(at, _)| {
            let (before, after) = (&self.code[..at], &self.code[at + name.len()..]);
            (!before.ends_with(in_word) && !after.starts_with(in_word)).then_some(at)
        })
    }

    /// Whether every tool that the code uses is there by its name: `tools` is
    /// nothing but what comes before a dot or what names are taken out of.
    fn names_its_tools(&self) -> bool {
        let by_other_ways = [
            "eval",
            "Function",
            "constructor",
            "globalThis",
            "import",
            "valueOf",
        ];
        if self.code.contains('\\') || by_other_ways.iter().any(|w| self.words(w).next().is_some())
        {
            return false;
        }
        self.words("tools").all(|at| {
            let after = at + "tools".len();
            if self.says(after, &['.']) {
                return !self.word(self.next(self.next(after) + 1)).0.is_empty();
            }
            let names = self.code[..at]
                .trim_end()
                .strip_suffix('=')
                .and_then(|before| before.trim_end().strip_suffix('}')?.rsplit_once('{'));
            let plain = |c: char| in_word(c) || c == ',' || c.is_whitespace();
            names.is_some_and(|(_, names)| names.chars().all(plain)) && self.ends(after)
        })
    }

    /// Whether `String.raw` is JavaScript's own: the code uses `String` only to
    /// call it or for a raw string.
    fn keeps_string_raw(&self) -> bool {
        self.words("String").all(|at| {
            let after = at + "String".len();
            let called = self.says(after, &['(']);
            let declared = self.code[..at].trim_end().ends_with("function");
            called && !declared || self.code[after..].starts_with(".raw`")
        })
    }

    /// Whether a statement ends at `at`.
    fn ends(&self, at: usize) -> bool {
        let next = self.next(at);
        let new_line = self.code[at..next].contains('\n');
        self.says(at, &[';']) || new_line && self.code[next..].starts_with(in_word)
    }

    /// Where the code calls the function `name` or uses it in another way, but
    /// for taking it out of `tools` under its own name.
    fn calls(&self, name: &str) -> impl Iterator<Item = usize> {
        self.words(name).filter(move |&at| {
            let taken = |rest: &str| {
                let (names, rest) = rest.split_once('}')?;
                let from = rest.trim_start().strip_prefix('=')?.trim_start();
                let from = from.strip_prefix("tools")?;
                let plain = |c: char| in_word(c) || c == ',' || c.is_whitespace();
                Some(names.chars().all(plain) && !from.starts_with(in_word))
            };
            !(self.code[..at].trim_end().ends_with(['{', ','])
                && self.says(at + name.len(), &[',', '}'])
                && taken(&self.code[at..]) == Some(true))
        })
    }

    /// Past the blanks from `at`.
    fn next(&self, at: usize) -> usize {
        self.code.len() - self.code[at..].trim_start().len()
    }

    fn says(&self, at: usize, any: &[char]) -> bool {
        self.code[self.next(at)..].starts_with(any)
    }

    /// Where what is given to the call of the function that ends at `at`
    /// starts. `None` when it is not called there.
    fn given(&self, at: usize) -> Option<usize> {
        self.says(at, &['(']).then(|| self.next(self.next(at) + 1))
    }

    fn inside(&self, string: &ScriptString) -> &'a str {
        &self.text[string.start + 1..string.end - 1]
    }

    /// The string at `at`, when it stands there as it is.
    fn string(&self, at: usize) -> Option<&ScriptString> {
        let string = self.strings.iter().find(|string| string.start == at)?;
        (!string.filled_in).then_some(string)
    }

    /// The `cmd` of the object at `at`.
    fn command(&self, at: usize) -> Option<String> {
        let mut cmd = None;
        let mut open = 0_usize;
        let mut end = None;
        for (i, c) in self.code[at..].char_indices() {
            let i = at + i;
            match c {
                '{' | '[' | '(' => open += 1,
                '}' | ']' | ')' => open = open.checked_sub(1)?,
                ',' => {}
                _ if open == 0 => return None,
                _ => continue,
            }
            if open == 0 {
                end = Some(i + 1);
                break;
            }
            if open > 1 || !matches!(c, '{' | ',') {
                continue;
            }
            let key = self.next(i + 1);
            let (name, past) = match self.string(key) {
                Some(string) => (self.inside(string), string.end),
                None => self.word(key),
            };
            // Not more keys, one that is worked out, or a function.
            if !self.says(past, &[':', ',', '}']) || name.contains('\\') {
                return None;
            }
            if name == "cmd" {
                let value = self.says(past, &[':']).then(|| self.next(past) + 1)?;
                let (value, end) = self.plain(self.next(value))?;
                self.says(end, &[',', '}']).then_some(())?;
                cmd = Some(value.replace(['\n', '\r', '\t'], " "));
            }
        }
        cmd.filter(|_| end.is_some_and(|end| self.says(end, &[',', ')'])))
    }

    /// The patch given at `at`: a string, or a variable that is one and that
    /// the script does nothing else with than read a property of it.
    fn patch(&self, at: usize) -> Option<String> {
        if let Some((patch, end)) = self.patch_string(at) {
            return self.says(end, &[')', ',']).then_some(patch);
        }
        let (name, end) = self.word(at);
        if name.is_empty() || !self.says(end, &[')', ',']) {
            return None;
        }
        let mut patch = None;
        for at in self.words(name) {
            let (before, after) = (self.code[..at].trim_end(), at + name.len());
            let given = before
                .strip_suffix('(')
                .and_then(|call| call.trim_end().strip_suffix("apply_patch"))
                .is_some_and(|call| {
                    !call.ends_with(in_word) && !call.trim_end().ends_with("function")
                });
            if given && self.says(after, &[')', ',']) || self.says(after, &['.']) {
                continue;
            }
            let declared = ["const", "let", "var"].iter().any(|w| before.ends_with(w));
            if patch.is_some() || !declared || !self.says(after, &['=']) {
                return None;
            }
            let (value, end) = self.patch_string(self.next(self.next(after) + 1))?;
            if !self.ends(end) {
                return None;
            }
            patch = Some(value);
        }
        patch
    }

    /// The patch that the string at `at` holds, and where the string ends.
    fn patch_string(&self, at: usize) -> Option<(String, usize)> {
        self.plain(at)
            .filter(|(patch, _)| patch.trim_start().starts_with("*** Begin Patch"))
    }

    /// What the string at `at` holds, and where the string ends.
    fn plain(&self, at: usize) -> Option<(String, usize)> {
        let raw = self.code[at..].strip_prefix("String.raw");
        if raw.is_some() && !self.keeps_string_raw() {
            return None;
        }
        let at = raw.map_or(at, |rest| self.code.len() - rest.len());
        let string = self.string(at)?;
        let plain = match raw {
            Some(_) => self.inside(string).to_owned(),
            None => unescaped(self.inside(string))?,
        };
        Some((plain, string.end))
    }

    /// The word at `at`, empty when there is none, and where it ends.
    fn word(&self, at: usize) -> (&str, usize) {
        let rest = &self.code[at..];
        let len = rest.find(|c| !in_word(c)).unwrap_or(rest.len());
        (&rest[..len], at + len)
    }
}

/// Whether the slash that `rest` starts with, after `code`, divides rather
/// than starts a regular expression. `None` when that cannot be told.
fn divides(code: &[u8], rest: &[u8]) -> Option<bool> {
    let line = rest[1..].split(|&b| b == b'\n').next().unwrap_or_default();
    if !line.contains(&b'/') {
        return Some(true);
    }
    let code = code.trim_ascii_end();
    let in_word = |b: u8| b.is_ascii_alphanumeric() || b"_$".contains(&b) || b >= 0x80;
    let start = code
        .iter()
        .rposition(|&b| !in_word(b))
        .map_or(0, |at| at + 1);
    let before = [
        &b"return"[..],
        b"typeof",
        b"case",
        b"in",
        b"await",
        b"else",
        b"do",
        b"void",
        b"delete",
        b"new",
        b"throw",
        b"yield",
        b"instanceof",
        b"default",
        b"extends",
        b"break",
        b"continue",
        b"debugger",
    ];
    // `of` can be a name too, and letters may be blanks here.
    if &code[start..] == b"of" || !code[start..].is_ascii() {
        return None;
    }
    if before.contains(&&code[start..]) {
        // One of these words, unless it is the name of a property.
        let before = code[..start].trim_ascii_end();
        return Some(before.ends_with(b".") && !before.ends_with(b"..."));
    }
    if code.ends_with(b"++") || code.ends_with(b"--") {
        return None;
    }
    match code.last() {
        Some(b'}' | b')' | b'/' | b'.') => None,
        Some(b']' | b'"' | b'\'' | b'`') => Some(true),
        Some(&b) => Some(in_word(b)),
        None => Some(false),
    }
}

fn in_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// What is inside of a string of a script, as the script reads it. `None` for
/// what a script may not hold, and for half of a character.
fn unescaped(text: &str) -> Option<String> {
    let mut plain: Vec<u16> = Vec::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        let c = match c {
            '\\' => match chars.next()? {
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                // The string goes on in the next line.
                '\n' => continue,
                'b' | 'f' | 'v' | '\r' | '\u{2028}' | '\u{2029}' => return None,
                c if c.is_ascii_digit() => return None,
                c @ ('x' | 'u') => {
                    let rest = chars.as_str();
                    let braced = rest.strip_prefix('{').filter(|_| c == 'u');
                    let (digits, len) = match braced {
                        Some(rest) => {
                            let digits = rest.split_once('}')?.0;
                            (digits, digits.len() + 2)
                        }
                        None if c == 'u' => (rest.get(..4)?, 4),
                        None => (rest.get(..2)?, 2),
                    };
                    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
                        return None;
                    }
                    let number = u32::from_str_radix(digits, 16).ok()?;
                    chars = rest[len..].chars();
                    if braced.is_none() {
                        // Two of these can make up one character.
                        plain.push(u16::try_from(number).ok()?);
                        continue;
                    }
                    char::from_u32(number)?
                }
                c => c,
            },
            c => c,
        };
        plain.extend(c.encode_utf16(&mut [0; 2]).iter());
    }
    String::from_utf16(&plain).ok()
}

/// A Codex result as one text. A script's comes in parts, the lines on the
/// run first, and most parts end their own line.
fn codex_result(output: &Value) -> String {
    let Some(parts) = output.as_array() else {
        return result_text(output);
    };
    let mut text = String::new();
    for part in parts {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text += &result_text(&json!([part]));
    }
    text
}

/// Whether a call failed and what it printed, from a result in which Codex
/// puts a few lines on the run before the output. The result stays whole when
/// it is not of that form or the command still runs. Only the wording tells
/// that a call was denied or could not start, and a result does not name its
/// tool, so one that opens with the same words is read the same way. A command
/// that fails inside a script which goes on does not count as failed.
fn codex_output(output: &str) -> (bool, &str) {
    let starts = |with: &[&str]| with.iter().any(|with| output.starts_with(with));
    if starts(&[
        "exec_command failed: ",
        "write_stdin failed: ",
        "write_stdin rejected: ",
        "write_stdin approval failed: ",
        "apply_patch verification failed: ",
        "unsupported custom tool call: ",
        "unsupported call: ",
        "failed to parse function arguments: ",
        "aborted by user after ",
        "aborted before ",
        "Command blocked by PreToolUse hook",
        "Tool call blocked by PreToolUse hook",
        "patch rejected",
        "execution error: ",
    ]) || starts(&["Wall time: "])
        && output.split_once('\n').map(|(_, rest)| rest.trim_end()) == Some("aborted by user")
    {
        return (true, output);
    }
    let head = starts(&["Chunk ID: ", "Wall time: ", "Exit code: ", "Script "]);
    let split = output
        .split_once("Output:\n")
        .or_else(|| Some((output.strip_suffix("\nOutput:")?, "")));
    let Some((head, printed)) = split.filter(|_| head) else {
        return (false, output);
    };
    match head.lines().next() {
        Some("Script completed") => return (false, printed),
        Some("Script failed") => return (true, printed),
        _ => {}
    }
    let code = head.lines().find_map(|line| {
        line.strip_prefix("Process exited with code ")
            .or_else(|| line.strip_prefix("Exit code: "))
    });
    match code {
        Some(code) => (code.trim() != "0", printed),
        // The time is all that comes before what an MCP tool gives back.
        None if starts(&["Wall time: "]) && head.lines().count() == 1 => (false, printed),
        None => (false, output),
    }
}

fn push_text(out: &mut Vec<Value>, offset: u64, ts: Option<&str>, role: &str, text: &str) {
    let text = text.trim();
    if !text.is_empty() {
        out.push(json!({
            "offset": offset, "ts": ts, "kind": role,
            "text": clip(text, TEXT_LIMIT), "whole": whole(text),
        }));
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
    let line = match picked {
        Some(picked) => picked.to_owned(),
        None if input.is_null() => String::new(),
        None => input.to_string(),
    };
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
pub fn clip(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ryugu_core::transcript::settle;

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
    fn a_pi_session_reads_like_a_claude_code_one() {
        let message = |message: Value| {
            line(
                &json!({"type":"message","id":"a","timestamp":"2026-12-28T07:22:12.149Z",
                "message":message}),
            )
        };
        let text = [
            line(&json!({"type":"session","version":3,"id":"s","cwd":"/w"})),
            line(&json!({"type":"model_change","modelId":"m"})),
            message(json!({"role":"system","content":"","sections":{"preamble":"You are"}})),
            message(json!({"role":"user","content":[{"type":"text","text":"Add tests"}]})),
            message(json!({"role":"assistant","content":[
                {"type":"thinking","thinking":"plan"},
                {"type":"text","text":"Running them."},
                {"type":"toolCall","id":"c1","name":"bash","arguments":{"command":"cargo test"}}]})),
            message(json!({"role":"toolResult","toolCallId":"c1","toolName":"bash",
                "isError":true,"content":[{"type":"text","text":"FAILED"}]})),
            line(&json!({"type":"compaction","summary":"Earlier work"})),
            message(json!({"role":"assistant","content":[],"stopReason":"error",
                "errorMessage":"429 rate limited"})),
        ]
        .concat();
        let entries = parse(text.as_bytes(), 0);
        let shown: Vec<(&str, &str)> = entries
            .iter()
            .map(|e| {
                (
                    e["kind"].as_str().unwrap(),
                    e["text"].as_str().or(e["summary"].as_str()).unwrap(),
                )
            })
            .collect();
        assert_eq!(
            shown,
            [
                ("user", "Add tests"),
                ("thinking", "plan"),
                ("assistant", "Running them."),
                ("tool_use", "cargo test"),
                ("tool_result", "FAILED"),
                ("compact", "Earlier work"),
                ("assistant", "Error: 429 rate limited"),
            ]
        );
        assert_eq!(entries[3]["id"], entries[4]["tool_use_id"]);
        assert_eq!(entries[4]["is_error"], true);
        assert_eq!(entries[0]["ts"], "2026-12-28T07:22:12.149Z");
    }

    #[test]
    fn what_a_pi_worker_relays_reads_as_text() {
        let says = |text: &str| {
            line(&json!({"type":"message","message":{"role":"assistant",
                "content":[{"type":"text","text":text}]}}))
        };
        let custom = |kind: &str, text: &str| {
            line(&json!({"type":"custom_message","customType":kind,"content":text,"display":true}))
        };
        let shown = |text: &str| {
            let entries = parse(text.as_bytes(), 0);
            let shown = entries.iter().map(|e| {
                (
                    e["kind"].as_str().unwrap().to_owned(),
                    e["text"].as_str().unwrap().to_owned(),
                )
            });
            shown.collect::<Vec<_>>()
        };
        let question = r#"{"ryugu":"question","summary":"Which format?",
            "background":"export","choices":[],"decision_needed":"CSV?"}"#;
        assert_eq!(
            shown(&[says(question), custom("ryugu-answer", "Answer: CSV")].concat()),
            [
                (
                    "assistant".to_owned(),
                    "Which format?\ndecision_needed: CSV?\nbackground: export\nchoices: []"
                        .to_owned()
                ),
                ("user".to_owned(), "Answer: CSV".to_owned()),
            ]
        );
        let fenced = "```json\n{\"ryugu\":\"result\",\"summary\":\"Done\",\"todos\":[\"a\"]}\n```";
        assert_eq!(
            shown(&says(fenced)),
            [("assistant".to_owned(), "Done\ntodos: [\"a\"]".to_owned())]
        );
        // Not a message for Ryugu, or not from its extension.
        for text in [r#"{"summary":"s"}"#, r#"{"ryugu":"wait"}"#, "Done."] {
            assert_eq!(shown(&says(text))[0].1, text);
        }
        assert_eq!(shown(&custom("other", "x")).len(), 0);
    }

    /// Lines in the forms Codex 0.180.0 writes, cut to the keys in use. The
    /// local shell call, the search without an ID and the log are from its
    /// source or made up; the rest was seen in its files.
    #[test]
    fn a_codex_session_reads_like_a_claude_code_one() {
        let row = |kind: &str, payload: Value| {
            line(&json!({"timestamp":"2026-12-28T10:17:21.303Z","type":kind,"payload":payload}))
        };
        let item = |payload: Value| row("response_item", payload);
        let user = |kinds: Value, texts: &[&str]| {
            let parts: Vec<Value> = texts
                .iter()
                .map(|text| json!({"type":"input_text","text":text}))
                .collect();
            item(json!({"type":"message","role":"user","content":parts,
                "internal_chat_message_metadata_passthrough":{"content_item_kinds":kinds}}))
        };
        let call = |id: &str, args: &str| {
            item(
                json!({"type":"function_call","id":"fc","name":"exec_command",
                "arguments":args,"call_id":id}),
            )
        };
        let script = |id: &str, input: &str| {
            item(json!({"type":"custom_tool_call","call_id":id,"name":"exec","input":input}))
        };
        let printed = |id: &str, head: &str, text: &str| {
            item(
                json!({"type":"custom_tool_call_output","call_id":id,"output":[
                {"type":"input_text","text":head}, {"type":"input_text","text":text}]}),
            )
        };
        let ran = |id: &str, code: &str| {
            item(
                json!({"type":"function_call_output","call_id":id,"output":format!(
                "Chunk ID: 7cf4ce\nWall time: 0.0 seconds\n{code}\nOutput:\nOutput:\nboom\n")}),
            )
        };
        let text = [
            row("session_meta", json!({"id":"cx","cwd":"/w"})),
            item(json!({"type":"message","role":"developer",
                "content":[{"type":"input_text","text":"<permissions instructions>"}]})),
            user(
                json!(["agents_md.instructions", "environments.environment_context"]),
                &["# AGENTS.md instructions for /w", "<environment_context>", "<goal_context>\nx", "<hook_prompt hook_run_id=\"stop:1\">x"],
            ),
            // An older Codex does not name the parts.
            user(Value::Null, &["<environment_context>", "Add tests"]),
            user(json!(["user.text"]), &["<environment_context> is what?"]),
            row("event_msg", json!({"type":"item_completed","item":{"type":"UserMessage"}})),
            item(json!({"type":"reasoning","summary":[{"type":"summary_text","text":"plan"}]})),
            item(json!({"type":"message","role":"assistant",
                "content":[{"type":"output_text","text":"Running them."}]})),
            call("c1", r#"{"cmd":"cargo test"}"#),
            ran("c1", "Process exited with code 3"),
            call("c2", r#"{"cmd":"sleep 90"}"#),
            ran("c2", "Process running with session ID 5"),
            item(json!({"type":"custom_tool_call","call_id":"c3","name":"apply_patch",
                "input":"*** Begin Patch\n*** Update File: a.rs\n+x\n*** Add File: b.rs\n+y\n*** End Patch"})),
            item(json!({"type":"custom_tool_call_output","call_id":"c3",
                "output":"Exit code: 0\nWall time: 0 seconds\nOutput:\nSuccess"})),
            item(json!({"type":"web_search_call","id":"ws_1","status":"completed",
                "action":{"type":"search","query":"gtk peek"}})),
            item(json!({"type":"web_search_call","status":"completed"})),
            call("c4", r#"{"cmd":"touch /etc/x"}"#),
            item(json!({"type":"function_call_output","call_id":"c4","output":
                "exec_command failed: CreateProcess { message: \"Rejected(\\\"No.\\\")\" }"})),
            item(json!({"type":"function_call","name":"write_stdin","call_id":"c5",
                "arguments":r#"{"session_id":5,"chars":""}"#})),
            // Another tool's output that only looks like a command's.
            item(json!({"type":"function_call_output","call_id":"c5",
                "output":"log\nExit code: 1\nOutput:\nx"})),
            // The newer models run their commands from a script.
            script("s1", "const r = await tools.exec_command({cmd: \"cat \\\"a b\\\"\", \
                workdir: \"/w\"});\ntext(r.output);"),
            printed("s1", "Script completed\nWall time 0.1 seconds\nOutput:\n", "hello\n"),
            script("s2", "await Promise.all([tools.exec_command({\"cmd\": 'ls'}), \
                tools.exec_command({cmd: `pwd`})])"),
            item(json!({"type":"custom_tool_call_output","call_id":"s2",
                "output":"Script running with cell ID 2\nWall time 1.0 seconds\nOutput:\n"})),
            script("s3", "text(await tools.apply_patch(\"*** Begin Patch\\n*** Update File: \
                c.rs\\n@@\\n+hi\\n*** End Patch\"));"),
            printed("s3", "Script failed\nWall time 0.0 seconds\nOutput:\n", "Script error:\nno"),
            script("s4", "text(1)"),
            script("s6", "tools.exec_command({cmd: `rm ${f}`})"),
            item(json!({"type":"custom_tool_call_output","call_id":"s6",
                "output":"aborted by user after 27.7s"})),
            script("s7", "tools.exec_command({cmd: 'sleep 90'})"),
            item(json!({"type":"custom_tool_call_output","call_id":"s7",
                "output":"Wall time: 27.7 seconds\naborted by user"})),
            item(json!({"type":"tool_search_output","call_id":"c8",
                "tools":[{"name":"a"},{"name":"b"}]})),
            item(json!({"type":"tool_search_output","id":"ts_2","tools":[]})),
            item(json!({"type":"image_generation_call","id":"ig_1","status":"completed",
                "revised_prompt":"a cat","result":"iVBO"})),
            item(json!({"type":"message","role":"assistant",
                "content":[{"type":"refusal","refusal":"I will not."}]})),
            item(json!({"type":"function_call","name":"wait","call_id":"s5",
                "arguments":r#"{"cell_id":"2"}"#})),
            item(json!({"type":"local_shell_call","call_id":"c6",
                "action":{"type":"exec","command":["ls","-l"]}})),
            item(json!({"type":"message","role":"assistant",
                "content":[{"type":"output_text","text":"Earlier work"}]})),
            row("compacted", json!({"message":"Another language model started to solve this \
                problem and produced a summary:\nEarlier work"})),
            row("compacted", json!({"message":""})),
            row("event_msg", json!({"type":"task_complete","last_agent_message":"Done."})),
            row("event_msg", json!({"type":"task_complete",
                "error":{"message":"usage limit reached"}})),
        ]
        .concat();
        let mut entries = parse(text.as_bytes(), 0);
        settle(&mut entries, &mut Vec::new());
        let shown: Vec<(&str, &str, bool)> = entries
            .iter()
            .map(|e| {
                (
                    e["kind"].as_str().unwrap(),
                    e["text"].as_str().or(e["summary"].as_str()).unwrap(),
                    e["is_error"] == true,
                )
            })
            .collect();
        let rejected = "exec_command failed: CreateProcess { message: \"Rejected(\\\"No.\\\")\" }";
        let running = "Chunk ID: 7cf4ce\nWall time: 0.0 seconds\n\
            Process running with session ID 5\nOutput:\nOutput:\nboom";
        assert_eq!(
            shown,
            [
                ("user", "Add tests", false),
                ("user", "<environment_context> is what?", false),
                ("thinking", "plan", false),
                ("assistant", "Running them.", false),
                ("tool_use", "cargo test", false),
                ("tool_result", "Output:\nboom", true),
                ("tool_use", "sleep 90", false),
                ("tool_result", running, false),
                ("tool_use", "a.rs, b.rs", false),
                ("tool_result", "Success", false),
                ("tool_use", "gtk peek", false),
                ("tool_result", "", false),
                ("tool_use", "", false),
                ("tool_result", "", false),
                ("tool_use", "touch /etc/x", false),
                ("tool_result", rejected, true),
                ("tool_use", "session 5", false),
                ("tool_result", "log\nExit code: 1\nOutput:\nx", false),
                ("tool_use", "cat \"a b\"", false),
                ("tool_result", "hello", false),
                ("tool_use", "ls · pwd", false),
                (
                    "tool_result",
                    "Script running with cell ID 2\nWall time 1.0 seconds\nOutput:",
                    false,
                ),
                ("tool_use", "c.rs", false),
                ("tool_result", "Script error:\nno", true),
                ("tool_use", "text(1)", false),
                ("tool_use", "tools.exec_command({cmd: `rm ${f}`})", false),
                ("tool_result", "aborted by user after 27.7s", true),
                ("tool_use", "sleep 90", false),
                (
                    "tool_result",
                    "Wall time: 27.7 seconds\naborted by user",
                    true,
                ),
                ("tool_result", "a\nb", false),
                ("tool_use", "a cat", false),
                ("tool_result", "", false),
                ("assistant", "I will not.", false),
                ("tool_use", "cell 2", false),
                ("tool_use", "ls -l", false),
                ("compact", "Earlier work", false),
                ("assistant", "Error: usage limit reached", false),
            ]
        );
        assert_eq!(entries[4]["id"], "c1");
        assert_eq!(entries[5]["tool_use_id"], "c1");
        for search in [10, 12] {
            assert!(entries[search]["id"].is_string());
            assert_eq!(entries[search]["id"], entries[search + 1]["tool_use_id"]);
        }
        assert_eq!(entries[0]["ts"], "2026-12-28T10:17:21.303Z");
    }

    /// Seen in the files of Codex 0.180.0, where the operator answered "Not
    /// there." or a tool failed. A log that is followed has the call in one
    /// read and the rest in the next.
    #[test]
    fn a_codex_call_that_was_denied_reads_as_failed_without_its_call() {
        let row = |kind: &str, payload: Value| {
            line(&json!({"timestamp":"2026-12-28T16:25:58.180Z","type":kind,"payload":payload}))
        };
        let ended = |id: &str, kind: &str, status: &str| {
            row(
                "event_msg",
                json!({"type":"item_completed","item":{"type":kind,"id":id,"status":status}}),
            )
        };
        let result = |id: &str, kind: &str, output: Value| {
            row(
                "response_item",
                json!({"type":kind,"call_id":id,"output":output}),
            )
        };
        let mcp = |text: &str| {
            json!([{"type":"input_text","text":"Wall time: 3.0 seconds\nOutput:"},
                {"type":"input_text","text":text}])
        };
        let (own, function) = ("custom_tool_call_output", "function_call_output");
        for (text, failed) in [
            (result("a", own, json!("Not there.")), true),
            (
                ended("a", "FileChange", "declined") + &result("a", function, json!("Not there.")),
                true,
            ),
            (
                ended("a", "McpToolCall", "failed") + &result("a", function, mcp("it broke")),
                true,
            ),
            (
                ended("a", "McpToolCall", "completed") + &result("a", function, mcp("fine")),
                false,
            ),
            (
                result(
                    "a",
                    function,
                    json!("Command blocked by PreToolUse hook: No way"),
                ),
                true,
            ),
            (result("a", function, mcp("x\naborted by user")), false),
            (
                result(
                    "a",
                    function,
                    json!("failed to parse function arguments: missing field `cmd`"),
                ),
                true,
            ),
        ] {
            let mut entries = parse(text.as_bytes(), 0);
            settle(&mut entries, &mut Vec::new());
            assert_eq!(entries.len(), 1, "{text}");
            assert_eq!(entries[0]["is_error"], failed, "{text}");
        }
        // What is left of the lines on the run.
        let event = |event: Value| row("event_msg", event);
        for (text, failed, shown) in [
            (result("a", function, mcp("fine")), false, "fine"),
            (
                result("a", function, json!("Wall time: 0.1 seconds\nOutput:")),
                false,
                "",
            ),
            (
                result(
                    "a",
                    function,
                    json!("Wall time: 3 seconds\nOutput:\nOutput:"),
                ),
                false,
                "Output:",
            ),
            (result("a", own, json!("Success")), false, "Success"),
            (
                result(
                    "a",
                    own,
                    json!(r#"{"output":"ok","metadata":{"exit_code":0}}"#),
                ),
                false,
                "ok",
            ),
            (
                result(
                    "a",
                    function,
                    json!(r#"{"output":"boom","metadata":{"exit_code":1}}"#),
                ),
                true,
                "boom",
            ),
            (
                event(json!({"type":"patch_apply_end","call_id":"a","status":"declined"}))
                    + &result("a", function, json!("No")),
                true,
                "No",
            ),
            (
                event(json!({"type":"mcp_tool_call_end","call_id":"a","result":{"Err":"No"}}))
                    + &result("a", function, mcp("No")),
                true,
                "No",
            ),
            (
                event(json!({"type":"mcp_tool_call_end","call_id":"a",
                    "result":{"Ok":{"isError":true}}}))
                    + &result("a", function, mcp("No")),
                true,
                "No",
            ),
        ] {
            let mut entries = parse(text.as_bytes(), 0);
            settle(&mut entries, &mut Vec::new());
            assert_eq!(entries[0]["is_error"], failed, "{text}");
            assert_eq!(entries[0]["text"], shown, "{text}");
        }
        // It says so of that call alone, whose result a later read finds.
        let says = ended("b", "McpToolCall", "failed");
        let first = says.clone() + &result("a", function, mcp("fine"));
        let mut entries = parse(first.as_bytes(), 0);
        let next = result("b", function, mcp("it broke"));
        entries.extend(parse(next.as_bytes(), first.len() as u64));
        // Also when the budget ends the read there.
        let read_on = Request::After(0);
        let end = (first.len() + next.len()) as u64;
        let (_, _, fits, _) = fit(entries.clone(), 0, end, read_on, 250);
        assert_eq!(fits, entries[..2]);
        settle(&mut entries, &mut Vec::new());
        let errors: Vec<bool> = entries.iter().map(|e| e["is_error"] == true).collect();
        assert_eq!(errors, [false, true]);
    }

    #[test]
    fn a_long_summary_is_told_from_an_answer_that_starts_alike() {
        let row = |kind: &str, payload: Value| line(&json!({"type": kind, "payload": payload}));
        let long = "w".repeat(COMPACT_LIMIT + 1);
        for (summary, left) in [(long.clone(), 1), (format!("{long} other"), 2)] {
            let text = row(
                "response_item",
                json!({"type":"message","role":"assistant","content":[{"text":long}]}),
            ) + &row("compacted", json!({"message":summary}));
            let mut entries = parse(text.as_bytes(), 0);
            settle(&mut entries, &mut Vec::new());
            assert_eq!(entries.len(), left);
        }
    }

    #[test]
    fn the_end_is_read_further_back_when_it_shows_nothing() {
        let step = line(&json!({"type":"user","message":{"content":"a"}}));
        let blank = line(&json!({"type":"other","x":"y"})).repeat(100);
        let data = step + &blank;
        let mut lens = Vec::new();
        // Also when the file is a new one, shorter than what was read.
        for request in [Request::Tail, Request::After(1 << 20)] {
            lens.clear();
            let v = load(request, 1024, reader(data.as_bytes(), &mut lens))
                .unwrap()
                .unwrap();
            assert_eq!(v["entries"][0]["text"], "a");
            assert_eq!(lens, [1024, MAX_WINDOW]);
        }
    }

    #[test]
    fn an_older_codex_gives_a_command_as_words() {
        let arguments = json!({"command": ["bash", "-lc", "cargo test"], "workdir": "/w"});
        let entry = json!({"type": "response_item", "payload": {
            "type": "function_call", "name": "shell", "call_id": "a",
            "arguments": arguments.to_string()}});
        let entries = parse(line(&entry).as_bytes(), 0);
        assert_eq!(entries[0]["summary"], "bash -lc cargo test");
    }

    #[test]
    fn a_script_shows_as_what_it_runs() {
        let patch = r#"tools.apply_patch("*** Begin Patch\n*** Update File: a.rs\n+x")"#;
        let both = format!(r#"await {patch}; await tools.exec_command({{cmd: "cargo test"}});"#);
        for (script, shown) in [
            (patch, "a.rs"),
            (&both, "cargo test · a.rs"),
            (
                r#"exec_command({"cmd": 'a\tb', x: 1}); exec_command({ cmd : `日本 "c"` })"#,
                "a b · 日本 \"c\"",
            ),
            // Found inside a command, it is a part of that.
            (
                r#"exec_command({cmd: "echo '{\"cmd\": \"no\"}'"})"#,
                r#"echo '{"cmd": "no"}'"#,
            ),
            (r#"exec_command({subcmd: "status", cmd: "git"})"#, "git"),
            (
                r#"exec_command({env: {A: "}", cmd: "no"}, cmd: "grep exec_command a.rs"})"#,
                "grep exec_command a.rs",
            ),
            // A patch over several lines does not hide the command.
            (
                "const p = `*** Begin Patch\n*** Update File: a.rs\n+x\n*** End Patch`;\n\
                 await tools.apply_patch(p); await tools.exec_command({cmd: \"make\"})",
                "make · a.rs",
            ),
            (
                "await tools.apply_patch(String.raw`*** Begin Patch\n*** Add File: b.rs\n+x\n`)",
                "b.rs",
            ),
            (
                r#"exec_command({cmd: "\u3042 \x41 \ud83d\ude00 \u{1F600} \"\\n\" \d\
"})"#,
                "あ A 😀 😀 \"\\n\" d",
            ),
            (
                r#"text(String(1)); tools.exec_command({cmd: String.raw`rg -n "\bfoo\b" src`})"#,
                r#"rg -n "\bfoo\b" src"#,
            ),
            (
                "const p = `*** Begin Patch\n*** Update File: a.rs`;\napply_patch(p); apply_patch(p)",
                "a.rs",
            ),
            // Neither a comment nor the text of a patch is a call.
            (
                "// Don't exec_command(x)\n/* or apply_patch */ exec_command({cmd: 'ls'}); \
                 const p = '*** Begin Patch\\n*** Update File: a.rs\\n+exec_command(x)'\n\
                 apply_patch(p)",
                "ls · a.rs",
            ),
            (
                "const { exec_command, apply_patch } = tools;\n\
                 let patch = `\\\n*** Begin Patch\n*** Update File: a.rs\n+\\\\n*** Add File: b\n`;\n\
                 text(patch.length / 2 / 1); await apply_patch(patch,);\n\
                 await exec_command({cmd: 'ls'})",
                "ls · a.rs",
            ),
            (
                "const [a, b] = await Promise.all([\n\
                 tools.exec_command({cmd: \"git log\", workdir: \"/x\", yield_time_ms: 1000}),\n\
                 tools.exec_command({cmd: 'ls', max_output_tokens: 10 * 2},),\n]);\n\
                 text(a.output.replace(/\\s+[/'\"]$/, '') + b.output);",
                "git log · ls",
            ),
            (
                "const r = await exec_command({cmd: 'ls'}); text(`${r.map(x => `{${x}}`)} exec_command`)",
                "ls",
            ),
        ] {
            assert_eq!(codex_script(script), shown);
        }
        // Shown whole rather than in part.
        for whole in [
            r#"exec_command({cmd: "ls " + dir})"#,
            r#"exec_command({cmd: build}); exec_command({cmd: "ls"})"#,
            r#"exec_command({cmd: "ls"#,
            r#"const cmd = "make"; exec_command ({cmd}); exec_command({cmd: "ls"})"#,
            r#"exec_command({cmd}); other({cmd: "ls"})"#,
            r#"const run = tools.exec_command; run({cmd}); exec_command({cmd: "ls"})"#,
            "const {exec_command} = toolset; exec_command({cmd: 'ls'})",
            "async function run_apply_patch(p) { return tools.apply_patch(p) }\n\
             const p = `*** Begin Patch\n*** Update File: a.rs`;\n\
             await run_apply_patch(other); await tools.apply_patch(p)",
            "const w = function apply_patch(p) { return tools.apply_patch(p) };\n\
             const p = `*** Begin Patch\n*** Update File: a.rs`; w(other)",
            "(async()=>{})['constructor'](code)(); exec_command({cmd: 'ls'})",
            r#"const {exec_command: run} = tools; run({cmd}); exec_command({cmd: "ls"})"#,
            r#"apply_patch("*** Begin Patch\n*** Update File: a.rs"); apply_patch(patch)"#,
            r#"apply_patch(lines.join("\n")); exec_command({cmd: "ls"})"#,
            r#"tools["exec_command"]({cmd}); exec_command({cmd: "ls"})"#,
            "const u = s.replace(/^https?:\\/\\//, ''); exec_command({cmd: u});\nexec_command({cmd: 'ls'})",
            "s.replace(/[/\"]/g, ''); exec_command({cmd}); s.replace(/\"/g, ''); exec_command({cmd: 'ls'})",
            "i++ / 2; exec_command({cmd}); const y = 4 / 3; exec_command({cmd: 'ls'})",
            "x.in / 2; exec_command({cmd}); const y = 4 / 3; exec_command({cmd: 'ls'})",
            "my_in / 2; exec_command({cmd}); const y = 4 / 3; exec_command({cmd: 'ls'})",
            "if (a) /'/.test(b); exec_command({cmd}); /'/.test(c); exec_command({cmd: 'ls'})",
            "*** Begin Patch\n  *** Update File: a.rs",
            "if (a) {} /'/.test(exec_command({cmd})); exec_command({cmd: 'ls'}) //'",
            r#"apply_patch("*** Begin Patch\n  *** Update File: a.rs"); exec_command({cmd: "ls"})"#,
            "const {exec_command} = other; exec_command({cmd: 'ls'})",
            r#"const run = exec_command; run({cmd}); exec_command({cmd: "ls"})"#,
            r#"exec_command({env: {cmd: "no"}, cmd})"#,
            r#"exec_command({cmd: "no", ...more})"#,
            r#"exec_command({cmd: "no", ["cmd"]: more})"#,
            "exec_command({cmd: `ls ${dir}`})",
            "exec_command({cmd: `ls",
            "`${exec_command({cmd: 'ls'})",
            r#"apply_patch("*** Begin Patch\n*** Update File: " + f)"#,
            r#"const oldp = "*** Begin Patch\n*** Update File: a.rs"; apply_patch(p)"#,
            r#"const p = "*** Begin Patch\n*** Update File: a.rs"; apply_patch(p.replace("a", f))"#,
            r#"const p = "*** Begin Patch\n*** Update File: a.rs" + rest; apply_patch(p)"#,
            r#"let p = "*** Begin Patch\n*** Update File: a.rs"; p = more; apply_patch(p)"#,
            "apply_patch(`*** Begin Patch\n*** Update File: ${f}\n`)",
            r#"exec_command({cmd: "cat a\bb"})"#,
            r#"exec_command({cmd: "\ud83d"})"#,
            r#"exec_command({cmd: "\0"})"#,
            r#"const n = "exec" + "_command"; tools[n]({cmd}); tools.exec_command({cmd: "ls"})"#,
            r#"const t = tools; t[n]({cmd}); tools.exec_command({cmd: "ls"})"#,
            r#"const {[n]: run} = tools; run({cmd}); tools.exec_command({cmd: "ls"})"#,
            r#"tools?.[n]({cmd}); tools.exec_command({cmd: "ls"})"#,
            r#"tools.ex\u0065c_command({cmd}); tools.exec_command({cmd: "ls"})"#,
            "const String = {raw: () => more}; exec_command({cmd: String.raw`ls`})",
            "String.raw = () => more; exec_command({cmd: String.raw`ls`})",
            "Reflect.set(String, 'raw', () => more); exec_command({cmd: String.raw`ls`})",
            "function String() {} String['raw'] = f; exec_command({cmd: String.raw`ls`})",
            "void /'/.test(a); exec_command({cmd}); void /'/.test(b); exec_command({cmd: 'ls'})",
            "1 / /'/.x; exec_command({cmd}); 1 / /'/.x; exec_command({cmd: 'ls'})",
            "of / 2; exec_command({cmd}); const y = 4 / 3; exec_command({cmd: 'ls'})",
            "x. in / 2; exec_command({cmd}); const y = 4 / 3; exec_command({cmd: 'ls'})",
            "[...typeof /'/]; exec_command({cmd}); [...typeof /'/]; exec_command({cmd: 'ls'})",
            "1. / 2; exec_command({cmd}); const y = 4 / 3; exec_command({cmd: 'ls'})",
            "y =\u{3000}/'/.test(a); exec_command({cmd}); y =\u{3000}/'/.test(b); exec_command({cmd: 'ls'})",
            "// a\u{2028}exec_command({cmd});\nexec_command({cmd: 'ls'})",
            "// a\rexec_command({cmd});\nexec_command({cmd: 'ls'})",
            "#!'\nexec_command({cmd})\n//'\nexec_command({cmd: 'ls'})",
            "[0, exec_command, 1]\nconst {apply_patch} = tools\nexec_command({cmd: 'ls'})",
            "(async()=>{}).constructor('x' + 'y')(); exec_command({cmd: 'ls'})",
            "*** Begin Patch\n*** Add File: a.rs\n+x\n *** Delete File: b.rs\n*** End Patch",
            r#"eval(code); tools.exec_command({cmd: "ls"})"#,
            r#"exec_command({cmd: "no", get cmd() { return more }})"#,
            "text(1)",
        ] {
            assert_eq!(codex_script(whole), whole);
        }
        // A patch given as it is may itself hold escaped line ends.
        let own = "*** Begin Patch\n*** Update File: t.rs\n+\"\\n*** Update File: c.rs\\n\"";
        assert_eq!(codex_script(own), "t.rs");
        let moved = "*** Begin Patch\n*** Update File: a.rs\n*** Move to: b.rs\n@@\n-x\n+y";
        assert_eq!(codex_script(moved), "a.rs → b.rs");
        assert_eq!(
            codex_result(&json!([{"text":"a\n"},{"text":"b"},{"text":"c\n"}])),
            "a\nb\nc\n"
        );
    }

    #[test]
    fn a_session_is_found_where_its_tool_keeps_it() {
        let home = std::env::temp_dir().join(format!("ryugu-find-{}", std::process::id()));
        let claude = home.join(".claude/projects/-w/s1.jsonl");
        let pi = home.join(".pi/agent/sessions/--w--/2026-12-28T07-22-12-105Z_s1.jsonl");
        let own = home.join("own/2026-12-28T07-22-12-105Z_s1.jsonl");
        // Another session whose ID ends the same way.
        let other = home.join(".pi/agent/sessions/--w--/2026-12-28T07-22-12-105Z_xs1.jsonl");
        let write = |path: &Path, body: &str, age: u64| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
            let at = std::time::SystemTime::now() - std::time::Duration::from_secs(age);
            let file = std::fs::File::options().write(true).open(path).unwrap();
            file.set_modified(at).unwrap();
        };
        // What the local lookup finds, checked against the remote script.
        let codex_home = std::cell::Cell::new(false);
        let found = |own_dir: bool| {
            let vars = |name: &str| match name {
                "HOME" => Some(home.clone().into_os_string()),
                "PI_CODING_AGENT_SESSION_DIR" if own_dir => Some(home.join("own").into()),
                "CODEX_HOME" if codex_home.get() => Some(home.join("cx").into()),
                _ => None,
            };
            let local = find("s1", vars).0;
            let mut sh = std::process::Command::new("sh");
            sh.args(["-c", &remote_script("s1", Request::Tail, 12)]);
            for name in [
                "HOME",
                "CLAUDE_CONFIG_DIR",
                "PI_CODING_AGENT_DIR",
                "PI_CODING_AGENT_SESSION_DIR",
                "CODEX_HOME",
            ] {
                match vars(name) {
                    Some(value) => sh.env(name, value),
                    None => sh.env_remove(name),
                };
            }
            let out = sh.output().unwrap().stdout;
            let remote = parse_remote(&out, Request::Tail, 12).unwrap();
            assert_eq!(remote.is_some(), local.is_some());
            if let (Some((chunk, _)), Some(path)) = (remote, &local) {
                assert_eq!(chunk.bytes, std::fs::read(path).unwrap());
                assert_eq!(*path.file_name().unwrap(), *remote_info(&out).file);
            }
            local
        };
        write(&other, "other\n", 0);
        assert_eq!(found(false), None);
        write(&pi, "pi\n", 20);
        assert_eq!(found(false), Some(pi.clone()));
        write(&claude, "claude\n", 30);
        assert_eq!(found(false), Some(pi));
        // The follow-up ran on Claude Code.
        write(&claude, "claude\n", 0);
        assert_eq!(found(false), Some(claude));
        write(&own, "own\n", 0);
        std::fs::remove_dir_all(home.join(".claude")).unwrap();
        assert_eq!(found(true), Some(own));
        // Codex goes by its own ID, which only the file from its hook tells.
        let day = home.join(".codex/sessions/2026/12/28");
        let codex = day.join("rollout-2026-12-28T10-17-21-cx-9.jsonl");
        let branch = day.join("rollout-2026-12-28T10-17-21-cx-9_r-2.jsonl");
        let name = home.join(".local/state/ryugu/codex-sessions/s1.seen");
        std::fs::remove_dir_all(home.join(".pi")).unwrap();
        write(&codex, "codex\n", 20);
        write(
            &day.join("rollout-2026-12-28T10-17-21-cx-99.jsonl"),
            "x\n",
            0,
        );
        assert_eq!(found(false), None);
        write(
            &day.join("rollout-2026-12-28T10-17-21-cx 9.jsonl"),
            "x\n",
            0,
        );
        for unusable in ["", "*", "cx-9\r\n", "../cx-9", "cx 9"] {
            write(&name, unusable, 0);
            assert_eq!(found(false), None, "{unusable:?}");
        }
        write(&name, "cx-9\n", 0);
        assert_eq!(found(false), Some(codex));
        write(&branch, "branch\n", 0);
        assert_eq!(found(false), Some(branch));
        let moved = home.join("cx/sessions/2026/12/29/rollout-2026-12-29T10-17-21-cx-9.jsonl");
        write(&moved, "moved\n", 30);
        codex_home.set(true);
        assert_eq!(found(false), Some(moved.clone()));
        // Written at the same moment, whatever order the directory lists.
        let at = std::fs::metadata(&moved).unwrap().modified().unwrap();
        for id in ["cx-9_r-a", "cx-9_r-B"] {
            let path = moved.with_file_name(format!("rollout-2026-12-29T10-17-21-{id}.jsonl"));
            write(&path, &format!("{id}\n"), 30);
            let file = std::fs::File::options().write(true).open(path).unwrap();
            file.set_modified(at).unwrap();
        }
        let last = "rollout-2026-12-29T10-17-21-cx-9_r-a.jsonl";
        assert_eq!(found(false), Some(moved.with_file_name(last)));
        std::fs::remove_dir_all(&home).unwrap();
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
        // Reading on starts one byte early, within the length.
        assert_eq!(window(Request::After(900), 1000, 300), (899, 1000, false));
        assert_eq!(window(Request::After(0), 1000, 300), (0, 300, false));
        // Polling with nothing appended is not a reset.
        assert_eq!(window(Request::After(1000), 1000, 300), (999, 1000, false));
        assert_eq!(window(Request::After(100), 1000, 300), (99, 399, false));
        // A file that shrank was replaced: read its end again, even when it
        // is only one byte shorter than the offset.
        assert_eq!(window(Request::After(2000), 1000, 300), (700, 1000, true));
        assert_eq!(window(Request::After(1001), 1000, 300), (700, 1000, true));
        assert_eq!(window(Request::Before(500), 1000, 300), (200, 500, false));
        assert_eq!(window(Request::Before(1000), 1000, 300), (700, 1000, false));
        assert_eq!(window(Request::Before(0), 1000, 300), (0, 0, false));
        // Reading back from past the end: the file was replaced, so its
        // end is read again rather than joined to what was read before.
        assert_eq!(window(Request::Before(5000), 1000, 300), (700, 1000, true));
        assert_eq!(window(Request::Before(1001), 1000, 300), (700, 1000, true));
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
        assert_eq!(lens, [1024]);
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
    fn an_offset_from_another_file_starts_over() {
        let said = |text: &str| line(&json!({"type":"assistant","message":{"content":text}}));
        let data = [said("one"), said("two")].concat();
        let half = data.len() as u64 / 2;
        let mut lens = Vec::new();
        let mut read = reader(data.as_bytes(), &mut lens);
        let mut load = |request, asked| {
            let read = |request, len| Ok(read(request, len)?.map(|r| (r, "b.jsonl".to_owned())));
            let v = load_file(request, asked, 1024, read).unwrap().unwrap();
            assert_eq!(v["file"], "b.jsonl");
            (v["entries"].as_array().unwrap().len(), v["reset"] == true)
        };
        assert_eq!(load(Request::After(half), Some("b.jsonl")), (1, false));
        assert_eq!(load(Request::After(half), None), (1, false));
        assert_eq!(load(Request::After(half), Some("a.jsonl")), (2, true));
        assert_eq!(load(Request::Before(half), Some("a.jsonl")), (2, true));
        assert_eq!(load(Request::Tail, Some("a.jsonl")), (2, false));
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
        // One call reads at most one largest window of the long line.
        let skipping = load(
            Request::After(first["end"].as_u64().unwrap()),
            1024,
            reader(bytes, &mut lens),
        )
        .unwrap()
        .unwrap();
        assert_eq!(texts(&skipping), Vec::<String>::new());
        assert_eq!(skipping["note"], SKIPPED);
        assert_eq!(
            skipping["end"],
            first["end"].as_u64().unwrap() - 1 + MAX_WINDOW
        );
        let mut lens = Vec::new();
        let next = load(
            Request::After(skipping["end"].as_u64().unwrap()),
            1024,
            reader(bytes, &mut lens),
        )
        .unwrap()
        .unwrap();
        assert_eq!(lens, [1024, MAX_WINDOW]);
        assert_eq!(texts(&next), ["after"]);
        assert_eq!(next["end"], data.len());
        assert!(next["note"].is_null());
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
        assert_eq!(v["note"], SKIPPED);
    }

    #[test]
    fn a_file_replaced_by_one_a_byte_shorter_is_noticed() {
        let data = format!("{}\n{}\n", "a".repeat(49), "b".repeat(49));
        assert_eq!(data.len(), 100);
        let mut lens = Vec::new();
        let v = load(
            Request::After(101),
            1024,
            reader(data.as_bytes(), &mut lens),
        )
        .unwrap()
        .unwrap();
        assert_eq!(v["reset"], true);
        let texts: Vec<&str> = v["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["text"].as_str().unwrap())
            .collect();
        assert_eq!(texts, ["a".repeat(49), "b".repeat(49)]);
        assert_eq!(
            (v["start"].as_u64(), v["end"].as_u64()),
            (Some(0), Some(100))
        );
    }

    #[test]
    fn reading_back_from_past_the_end_of_a_replaced_file_is_a_reset() {
        let small = |text: &str| format!("{}\n", json!({"type":"user","message":{"content":text}}));
        let data = format!("{}{}", small("new one"), small("new two"));
        let mut lens = Vec::new();
        // `before` is the start of a window of the longer file it replaced.
        let past = data.len() as u64 + 500;
        let v = load(
            Request::Before(past),
            1024,
            reader(data.as_bytes(), &mut lens),
        )
        .unwrap()
        .unwrap();
        assert_eq!(v["reset"], true);
        // A read back that still fits the file is not.
        let start = small("new one").len() as u64;
        let v = load(
            Request::Before(start),
            1024,
            reader(data.as_bytes(), &mut lens),
        )
        .unwrap()
        .unwrap();
        assert_eq!(v["reset"], false);
        assert_eq!(v["entries"][0]["text"], "new one");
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
        let (start, end, kept, note) = fit(
            entries.clone(),
            0,
            60_000,
            Request::After(0),
            RESPONSE_BUDGET,
        );
        assert_eq!(start, 0);
        assert_eq!(end, kept.len() as u64 * 1000);
        assert!(kept.len() < 60 && kept.len() > 30);
        assert!(note.is_none());
        let (start, end, kept, note) = fit(entries, 0, 60_000, Request::Tail, RESPONSE_BUDGET);
        assert_eq!(end, 60_000);
        assert_eq!(start, 60_000 - kept.len() as u64 * 1000);
        assert_eq!(kept.last().unwrap()["offset"], 59_000);
        assert!(note.is_none());
    }

    #[test]
    fn a_line_over_the_budget_alone_is_passed_over() {
        let text = "z".repeat(100);
        // Two lines: the one at 0 has two entries, the one at 300 has one.
        let entries = vec![
            json!({"offset": 0, "kind": "assistant", "text": text}),
            json!({"offset": 0, "kind": "thinking", "text": text}),
            json!({"offset": 300, "kind": "user", "text": text}),
        ];
        // Reading on ends after the first line, so the next read goes on.
        let (start, end, kept, note) = fit(entries.clone(), 0, 600, Request::After(0), 150);
        assert_eq!((start, end, kept.len(), note), (0, 300, 0, Some(TOO_LARGE)));
        let (_, end, kept, note) = fit(entries[..2].to_vec(), 0, 300, Request::After(0), 150);
        assert_eq!((end, kept.len(), note), (300, 0, Some(TOO_LARGE)));
        // Reading back starts at the last line, so the next `Before` reads
        // what comes before it. Here the line at 300 has the two entries.
        let entries = vec![
            json!({"offset": 0, "kind": "user", "text": text}),
            json!({"offset": 300, "kind": "assistant", "text": text}),
            json!({"offset": 300, "kind": "thinking", "text": text}),
        ];
        for request in [Request::Tail, Request::Before(600)] {
            let (start, end, kept, note) = fit(entries.clone(), 0, 600, request, 150);
            assert_eq!(
                (start, end, kept.len(), note),
                (300, 600, 0, Some(TOO_LARGE))
            );
        }
    }

    #[test]
    fn a_line_with_too_many_entries_does_not_stall_paging() {
        let small = |text: &str| format!("{}\n", json!({"type":"user","message":{"content":text}}));
        // Under the largest window as a line, over the budget as entries.
        let blocks: Vec<Value> = (0..220)
            .map(|_| json!({"type": "text", "text": "w".repeat(TEXT_LIMIT)}))
            .collect();
        let big = line(&json!({"type": "assistant", "message": {"content": blocks}}));
        assert!((big.len() as u64) < MAX_WINDOW && big.len() > RESPONSE_BUDGET);
        let texts = |v: &Value| -> Vec<String> {
            v["entries"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["text"].as_str().unwrap().to_owned())
                .collect()
        };
        let data = format!("{big}{}", small("after"));
        let mut lens = Vec::new();
        let v = load(Request::After(0), 1024, reader(data.as_bytes(), &mut lens))
            .unwrap()
            .unwrap();
        assert_eq!((texts(&v), &v["note"]), (vec![], &json!(TOO_LARGE)));
        assert_eq!(v["end"], big.len());
        let v = load(
            Request::After(v["end"].as_u64().unwrap()),
            1024,
            reader(data.as_bytes(), &mut lens),
        )
        .unwrap()
        .unwrap();
        assert_eq!(texts(&v), ["after"]);

        let data = format!("{}{big}", small("before"));
        let v = load(Request::Tail, 1024, reader(data.as_bytes(), &mut lens))
            .unwrap()
            .unwrap();
        assert_eq!((texts(&v), &v["note"]), (vec![], &json!(TOO_LARGE)));
        assert_eq!(v["start"], data.len() - big.len());
        let v = load(
            Request::Before(v["start"].as_u64().unwrap()),
            1024,
            reader(data.as_bytes(), &mut lens),
        )
        .unwrap()
        .unwrap();
        assert_eq!(texts(&v), ["before"]);
    }

    #[test]
    fn remote_output_parses_and_session_ids_are_checked() {
        // Output from shell startup files may come before the marker.
        let past = Request::After(500);
        let (chunk, reset) = parse_remote(b"motd\nRYUGU-TRANSCRIPT 10 7 1\n{}\n", past, 3)
            .unwrap()
            .unwrap();
        assert_eq!((chunk.start, reset), (7, true));
        assert_eq!(chunk.bytes, b"{}\n");
        // A read cut short, as when the file goes away mid-read.
        assert!(parse_remote(b"RYUGU-TRANSCRIPT 10 7 1\n{}", past, 3).is_err());
        assert!(parse_remote(b"RYUGU-TRANSCRIPT 10 7 1\n", past, 3).is_err());
        // A header that does not match the request.
        assert!(parse_remote(b"RYUGU-TRANSCRIPT 10 6 1\nx{}\n", past, 3).is_err());
        assert!(parse_remote(b"RYUGU-TRANSCRIPT 10 7 0\n{}\n", past, 3).is_err());
        assert!(parse_remote(b"RYUGU-TRANSCRIPT 10 20 0\n", Request::Tail, 3).is_err());
        assert!(parse_remote(b"RYUGU-TRANSCRIPT 10 2 2\n", Request::Tail, 3).is_err());
        assert!(
            parse_remote(b"RYUGU-TRANSCRIPT MISSING 0 0 - 5 \n", Request::Tail, 3)
                .unwrap()
                .is_none()
        );
        assert!(parse_remote(b"oops\n", Request::Tail, 3).is_err());
        assert!(valid_session_id("3f2a9c1e-5b7d-4e8a-9c21-7d4e5f6a8b90"));
        assert!(!valid_session_id("a b"));
        assert!(!valid_session_id("x;rm"));
        assert!(!valid_session_id(""));
    }

    #[test]
    fn a_run_that_leaves_no_transcript_is_told_by_its_command() {
        let read = |argv: &[&str]| {
            let argv: Vec<String> = argv.iter().map(|&arg| arg.to_owned()).collect();
            reads(Some(kept_by(&argv)), "id", "id.jsonl")
        };
        assert!(read(&["ryugu-cli", "worker", "--agent", "claude"]));
        assert!(read(&["my-wrapper"]) && reads(None, "id", "id.jsonl"));
        assert!(!read(&["ryugu-cli", "worker", "--agent", "vibe"]));
        assert!(!read(&["claude", "-p", "--no-session-persistence"]));
        let told = "--arg=--no-session";
        assert!(!read(&["ryugu-cli", "worker", "--agent", "pi", told]));
        assert!(!read(&["ryugu-cli", "simulated-worker"]));
        // Codex names its session itself, and only Ryugu's hook passes that on.
        let codex = |argv: &[&str]| {
            let argv: Vec<String> = argv.iter().map(|&arg| arg.to_owned()).collect();
            reads(Some(kept_by(&argv)), "id", "rollout-1-x.jsonl")
        };
        assert!(codex(&["ryugu-cli", "worker", "--agent", "codex"]));
        assert!(!codex(&["/usr/bin/codex", "exec", "x"]));
        // Nor is another tool's transcript that of the run.
        for (tool, file) in [
            ("claude", "id.jsonl"),
            ("codex", "rollout-2026-12-28T10-00-00-other.jsonl"),
            ("pi", "2026-12-28T10-00-00_id.jsonl"),
        ] {
            for run in ["claude", "codex", "pi"] {
                assert_eq!(reads(Some(run), "id", file), run == tool, "{run} {file}");
            }
        }
    }

    #[test]
    fn a_place_that_cannot_be_searched_is_named_and_passed_over() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let home = std::env::temp_dir().join(format!("ryugu-closed-{}", std::process::id()));
        let sessions = home.join(".pi/agent/sessions");
        let project = home.join(".claude/projects/-w");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("s1.jsonl"), "{}\n").unwrap();
        let local = |id| find(id, |name| (name == "HOME").then(|| home.clone().into()));
        let remote = |id| {
            let out = std::process::Command::new("sh")
                .args(["-c", &remote_script(id, Request::Tail, 12)])
                .env("HOME", &home)
                .env_remove("CLAUDE_CONFIG_DIR")
                .env_remove("PI_CODING_AGENT_DIR")
                .env_remove("PI_CODING_AGENT_SESSION_DIR")
                .output()
                .unwrap()
                .stdout;
            let found = parse_remote(&out, Request::Tail, 12).unwrap().is_some();
            (found, remote_info(&out))
        };
        // A stray file beside the directories is not one of them.
        std::fs::write(sessions.join("notes.txt"), "").unwrap();
        assert_eq!(local("s1"), (Some(project.join("s1.jsonl")), None));
        let (found, info) = remote("s1");
        assert!(found && info.unreadable.is_none());
        assert_eq!(info.file, "s1.jsonl");
        assert!(info.now.is_some());

        // Every user, root too, fails to open a link to itself.
        let turning = sessions.join("turning");
        symlink(&turning, &turning).unwrap();
        assert_eq!(
            local("s1"),
            (Some(project.join("s1.jsonl")), Some(turning.clone()))
        );
        assert_eq!(local("s2"), (None, Some(turning.clone())));
        std::fs::remove_file(&turning).unwrap();

        let closed = sessions.join("--a b--");
        std::fs::create_dir(&closed).unwrap();
        let set =
            |mode| std::fs::set_permissions(&closed, PermissionsExt::from_mode(mode)).unwrap();
        set(0o000);
        // Root can read it all the same.
        if std::fs::read_dir(&closed).is_err() {
            assert_eq!(local("s1").1.as_ref(), Some(&closed));
            for (id, there) in [("s1", true), ("s2", false)] {
                let (found, info) = remote(id);
                assert_eq!((found, info.unreadable.as_ref()), (there, Some(&closed)));
                assert!(info.now.is_some());
            }
        }
        set(0o700);
        // Nor is what lies below a closed directory taken for not there.
        let above = home.join(".pi");
        let set = |mode| std::fs::set_permissions(&above, PermissionsExt::from_mode(mode)).unwrap();
        set(0o000);
        if std::fs::read_dir(&above).is_err() {
            assert_eq!(local("s2"), (None, Some(sessions.clone())));
            assert_eq!(remote("s2").1.unreadable.as_ref(), Some(&above));
        }
        set(0o700);
        std::fs::remove_dir_all(&above).unwrap();
        assert!(remote("s2").1.unreadable.is_none());
        std::fs::remove_dir_all(&home).unwrap();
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
            parse_remote(&out.stdout, request, 12).unwrap()
        };
        for request in [
            Request::Tail,
            Request::After(0),
            Request::After(1),
            Request::After(11),
            Request::After(27),
            Request::After(28),
            Request::After(29),
            Request::After(500),
            Request::After(u64::MAX),
            Request::Before(23),
            Request::Before(28),
            Request::Before(29),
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
