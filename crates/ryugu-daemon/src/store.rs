//! SQLite persistence. The daemon is the only writer.
//!
//! Rules enforced here:
//! - Every mutation runs in a BEGIN IMMEDIATE transaction, together
//!   with its audit event.
//! - Task selection + attempt creation + slot reservation are one
//!   transaction; the slot is a persisted reservation, not a count of
//!   "working" states.
//! - External side effects are recorded in `operations` before they
//!   happen (outbox). Unknown outcomes are kept, never retried blindly.

mod collection;
mod workflow;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::transcript::clip;

use ryugu_core::{
    DetailConfig, DetailSection, DomainError, Priority, ScheduleTiming, SchedulerState, SpaceId,
    SpaceName, TaskStatus, WorkerAssignment, WorkerLimit, ct_eq, sha256_hex,
};

pub use ryugu_core::{
    EnqueueRequest, ScheduleSpec, UnvalidatedEnqueueRequest, UnvalidatedScheduleSpec,
};

pub type StoreResult<T> = Result<T, StoreError>;

// One due schedule row: (id, title, brief, repo_path, priority, kind,
// interval_secs, daily_hhmm, next_run_at, last_task_id, space_id).
type DueSchedule = (
    String,
    String,
    String,
    Option<String>,
    i64,
    String,
    Option<i64>,
    Option<String>,
    i64,
    Option<String>,
    String,
);

// Matched block: (block_id, worker_id, attempt_id, previous program_state).
type BlockMatch = (String, String, Option<String>, Option<String>);

#[derive(Debug)]
pub enum StoreError {
    /// Caller-visible, stable error code + message.
    Rejected(&'static str, String),
    Db(rusqlite::Error),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::Rejected(code, msg) => write!(f, "{code}: {msg}"),
            StoreError::Db(e) => write!(f, "db error: {e}"),
        }
    }
}
impl std::error::Error for StoreError {}
impl From<DomainError> for StoreError {
    fn from(e: DomainError) -> Self {
        StoreError::Rejected("invalid_argument", e.to_string())
    }
}
impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        StoreError::Db(e)
    }
}

/// How a TODO was closed, from its stored answer. Done keeps the
/// `{"done":true}` form that existed before TODOs could be canceled.
pub fn todo_outcome(answer: &Value) -> Option<&'static str> {
    if answer == &json!({"done": true}) {
        Some("done")
    } else if answer == &json!({"outcome": "canceled"}) {
        Some("canceled")
    } else {
        None
    }
}

fn rejected<T>(code: &'static str, msg: impl Into<String>) -> StoreResult<T> {
    Err(StoreError::Rejected(code, msg.into()))
}

pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

pub fn random_hex(bytes: usize) -> String {
    use std::io::Read;
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut buf = vec![0u8; bytes];
    let mut f = std::fs::File::open("/dev/urandom").expect("urandom");
    f.read_exact(&mut buf).expect("urandom read");
    let mut out = String::with_capacity(bytes * 2);
    for b in &buf {
        out.push(char::from(HEX[usize::from(b >> 4)]));
        out.push(char::from(HEX[usize::from(b & 0x0f)]));
    }
    out
}

fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", random_hex(10))
}

fn new_uuid() -> String {
    format!(
        "{}-{}-4{}-a{}-{}",
        random_hex(4),
        random_hex(2),
        &random_hex(2)[1..],
        &random_hex(2)[1..],
        random_hex(6)
    )
}

const SCHEMA: &str = r"
CREATE TABLE IF NOT EXISTS spaces (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    icon TEXT NOT NULL,
    color TEXT NOT NULL,
    instructions TEXT NOT NULL DEFAULT '',
    default_repo_path TEXT,
    default_host TEXT NOT NULL DEFAULT 'local',
    worker_cap INTEGER, -- NULL: only the daemon-wide limit applies
    sort_order INTEGER NOT NULL,
    last_read_message_id INTEGER NOT NULL DEFAULT 0,
    muted INTEGER NOT NULL DEFAULT 0,
    archived INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS settings (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS tasks (
    id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    brief TEXT NOT NULL,
    repo_path TEXT,
    priority INTEGER NOT NULL DEFAULT 0,
    enqueue_seq INTEGER NOT NULL,
    status TEXT NOT NULL,
    revision INTEGER NOT NULL DEFAULT 1,
    idempotency_key TEXT UNIQUE,
    origin_request_id TEXT,
    result_json TEXT,
    worker_id TEXT,
    archived INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS workers (
    id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    repo_path TEXT,
    claude_session_id TEXT NOT NULL,
    host TEXT NOT NULL DEFAULT 'local',
    rex_session_label TEXT,
    rex_session_id TEXT,
    rex_state TEXT NOT NULL DEFAULT 'unknown',
    adopted INTEGER NOT NULL DEFAULT 0,
    client_count INTEGER NOT NULL DEFAULT 0,
    last_seen_at INTEGER,
    restored_at INTEGER,
    archived INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS worker_blocks (
    id TEXT PRIMARY KEY,
    worker_id TEXT NOT NULL REFERENCES workers(id),
    kind TEXT NOT NULL, -- agent | sidecar
    name TEXT NOT NULL,
    label TEXT NOT NULL,
    handle TEXT NOT NULL,
    command_json TEXT,
    cwd TEXT,
    state TEXT NOT NULL DEFAULT 'open', -- open | closed
    attempt_id TEXT REFERENCES attempts(id),
    rex_block_id TEXT,
    program_state TEXT,
    program_kind TEXT,
    program_msg TEXT,
    program_app TEXT,
    program_title TEXT,
    program_progress INTEGER,
    pwd TEXT,
    title TEXT,
    resume_json TEXT,
    last_event_at INTEGER,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS worker_blocks_open_name
    ON worker_blocks(worker_id, kind, name) WHERE state='open';
CREATE TABLE IF NOT EXISTS manager_alerts (
    task_id TEXT PRIMARY KEY,
    alert_key TEXT,
    created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS attempts (
    id TEXT PRIMARY KEY,
    task_id TEXT NOT NULL REFERENCES tasks(id),
    attempt_no INTEGER NOT NULL,
    state TEXT NOT NULL,
    agent_state TEXT NOT NULL DEFAULT 'unknown',
    backend_handle TEXT,
    worktree_path TEXT,
    branch TEXT,
    base_commit TEXT,
    capability_hash TEXT NOT NULL,
    slot_released_at INTEGER,
    exit_reason TEXT,
    started_at INTEGER NOT NULL,
    ended_at INTEGER,
    UNIQUE(task_id, attempt_no)
);
CREATE UNIQUE INDEX IF NOT EXISTS attempts_one_unreleased
    ON attempts(task_id) WHERE slot_released_at IS NULL;
CREATE TABLE IF NOT EXISTS operations (
    id TEXT PRIMARY KEY,
    attempt_id TEXT NOT NULL REFERENCES attempts(id),
    kind TEXT NOT NULL,
    state TEXT NOT NULL, -- pending | confirmed | failed | unknown
    detail TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS inbox_items (
    request_id TEXT PRIMARY KEY,
    task_id TEXT REFERENCES tasks(id),
    attempt_id TEXT REFERENCES attempts(id),
    kind TEXT NOT NULL, -- permission | question | reception_question | todo
    payload_json TEXT NOT NULL,
    dedupe_key TEXT,
    revision INTEGER NOT NULL DEFAULT 1,
    status TEXT NOT NULL DEFAULT 'open', -- open | answered | expired
    answer_json TEXT,
    created_at INTEGER NOT NULL,
    answered_at INTEGER
);
CREATE TABLE IF NOT EXISTS decisions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    request_id TEXT NOT NULL REFERENCES inbox_items(request_id),
    actor TEXT NOT NULL,
    decision_json TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS reception_messages (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    role TEXT NOT NULL, -- user | reception | system
    body TEXT NOT NULL,
    meta_json TEXT,
    created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS schedules (
    id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    brief TEXT NOT NULL,
    repo_path TEXT,
    priority INTEGER NOT NULL DEFAULT 0,
    kind TEXT NOT NULL, -- interval | daily
    interval_secs INTEGER,
    daily_hhmm TEXT,
    next_run_at INTEGER NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1,
    last_task_id TEXT,
    last_fired_at INTEGER,
    created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS client_operations (
    operation_id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    request_hash TEXT NOT NULL,
    result_json TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS manager_digests (
    attempt_id TEXT PRIMARY KEY REFERENCES attempts(id) ON DELETE CASCADE,
    body TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS manager_turns (
    id TEXT PRIMARY KEY,
    message_id INTEGER NOT NULL UNIQUE REFERENCES reception_messages(id),
    operation_id TEXT UNIQUE,
    placement_host TEXT NOT NULL DEFAULT 'local',
    state TEXT NOT NULL, -- queued | running | completed | failed | unknown
    attempts INTEGER NOT NULL DEFAULT 0,
    error TEXT,
    created_at INTEGER NOT NULL,
    started_at INTEGER,
    finished_at INTEGER
);
CREATE INDEX IF NOT EXISTS manager_turns_state_created
    ON manager_turns(state, created_at);
CREATE TABLE IF NOT EXISTS events (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    event_type TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
";

/// Next local-time HH:MM strictly after `now` (unix seconds).
pub fn next_daily(now: i64, hhmm: &str) -> Option<i64> {
    let (h, m) = hhmm.split_once(':')?;
    let h: i32 = h.parse().ok()?;
    let m: i32 = m.parse().ok()?;
    if !(0..24).contains(&h) || !(0..60).contains(&m) {
        return None;
    }
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        let t = now as libc::time_t;
        if libc::localtime_r(&raw const t, &raw mut tm).is_null() {
            return None;
        }
        tm.tm_hour = h;
        tm.tm_min = m;
        tm.tm_sec = 0;
        tm.tm_isdst = -1;
        let mut cand = libc::mktime(&raw mut tm) as i64;
        if cand <= now {
            // mktime normalized tm in place; on a day when HH:MM was skipped
            // by a DST change it now holds the shifted time, so set HH:MM again.
            tm.tm_mday += 1;
            tm.tm_hour = h;
            tm.tm_min = m;
            tm.tm_sec = 0;
            tm.tm_isdst = -1;
            cand = libc::mktime(&raw mut tm) as i64;
        }
        Some(cand)
    }
}

/// Local wall-clock time as `YYYY-MM-DDTHH:MM`, the form Chief reads
/// and writes so it never converts time zones itself.
pub fn format_local_minute(at: i64) -> Option<String> {
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        let t = at as libc::time_t;
        if libc::localtime_r(&raw const t, &raw mut tm).is_null() {
            return None;
        }
        Some(format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min
        ))
    }
}

pub fn parse_local_minute(text: &str) -> Option<i64> {
    let (date, time) = text.split_once('T')?;
    let mut date = date.splitn(3, '-').map(str::parse::<i32>);
    let (year, month, day) = (date.next()?.ok()?, date.next()?.ok()?, date.next()?.ok()?);
    let (hour, minute) = time.split_once(':')?;
    let (hour, minute) = (hour.parse::<i32>().ok()?, minute.parse::<i32>().ok()?);
    let at = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        tm.tm_year = year - 1900;
        tm.tm_mon = month - 1;
        tm.tm_mday = day;
        tm.tm_hour = hour;
        tm.tm_min = minute;
        tm.tm_isdst = -1;
        libc::mktime(&raw mut tm) as i64
    };
    // mktime normalizes what does not exist (February 31, an hour
    // skipped by daylight saving) into another time. Formatting it back
    // rejects those along with every out-of-range field.
    (at > 0 && format_local_minute(at).as_deref() == Some(text)).then_some(at)
}

pub struct Store {
    conn: Connection,
    auto_limit: AutoLimitBasis,
}

/// This machine's resources, from which the automatic worker limit is
/// derived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoLimitBasis {
    pub memory_gib: Option<u64>,
    pub cpus: u32,
}

impl AutoLimitBasis {
    /// Reads `MemTotal` from `/proc/meminfo`. Under WSL2 this is the memory
    /// given to the WSL VM, which is what workers can actually use. A
    /// container or systemd memory limit is not seen here, while the CPU
    /// count does follow a cgroup quota. If the CPU count cannot be read it
    /// is taken as 1, so the limit is the lower bound of 2.
    pub fn detect() -> Self {
        let memory_gib = std::fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|text| mem_total_gib(&text));
        let cpus = std::thread::available_parallelism()
            .map_or(1, |n| u32::try_from(n.get()).unwrap_or(u32::MAX));
        Self { memory_gib, cpus }
    }

    pub fn limit(self) -> WorkerLimit {
        WorkerLimit::auto(self.memory_gib, self.cpus)
    }
}

/// `MemTotal` rounded up to a whole GiB. `MemTotal` is below the installed
/// size by what the firmware and kernel keep (a 16 GB machine reports
/// 15.4 to 15.7 GiB), so rounding down would put most machines one step
/// lower than intended.
fn mem_total_gib(meminfo: &str) -> Option<u64> {
    let kib: u64 = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))?
        .trim()
        .strip_suffix("kB")?
        .trim()
        .parse()
        .ok()?;
    Some(kib.div_ceil(1024 * 1024))
}

/// Fixed machine for tests: the automatic limit is 2, the old default.
#[cfg(test)]
pub const TEST_AUTO_LIMIT: AutoLimitBasis = AutoLimitBasis {
    memory_gib: Some(8),
    cpus: 4,
};

/// What `settings.worker_limit` holds: a number set by hand, or "auto".
/// Any value that is not a valid number is read as automatic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerLimitSetting {
    Auto,
    Manual(WorkerLimit),
}

impl WorkerLimitSetting {
    fn parse(stored: Option<&str>) -> Self {
        stored
            .and_then(|v| WorkerLimit::parse(v).ok())
            .map_or(Self::Auto, Self::Manual)
    }

    fn effective(self, auto: AutoLimitBasis) -> WorkerLimit {
        match self {
            Self::Auto => auto.limit(),
            Self::Manual(limit) => limit,
        }
    }

    fn stored_value(self) -> String {
        match self {
            Self::Auto => "auto".to_owned(),
            Self::Manual(limit) => limit.get().to_string(),
        }
    }
}

/// The run a worker started last. `failed` is whether its task is `failed`,
/// not one cancelled or left for the user. `handle` is `None` before the run
/// is spawned and once its Rex block is closed.
#[derive(Debug)]
pub struct LastRun {
    pub attempt_id: String,
    pub failed: bool,
    pub handle: Option<String>,
    /// Its Rex block is gone, and what it printed with it.
    pub closed: bool,
    /// Why it ended, as in why it could not be spawned.
    pub exit_reason: Option<String>,
    /// As [`Store::set_attempt_tool`] was given it; `None` for runs from
    /// before that.
    pub tool: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Claim {
    pub task_id: String,
    pub title: String,
    pub brief: String,
    pub repo_path: Option<String>,
    pub attempt_id: String,
    #[cfg_attr(not(test), allow(dead_code))]
    pub attempt_no: i64,
    pub operation_id: String,
    pub capability: String,
    pub worker_id: String,
    pub claude_session_id: String,
    pub worker_cmd: Option<Vec<String>>,
    pub rex_session_label: String,
    pub host: String,
}

pub fn rex_session_label(worker_id: &str) -> String {
    let short: String = worker_id
        .trim_start_matches("worker_")
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(16)
        .collect();
    format!("ryugu-worker-{short}")
}

fn kebab_words(text: &str, max_words: usize) -> Vec<String> {
    text.to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|part| !part.is_empty())
        .take(max_words)
        .map(|part| part.chars().take(16).collect::<String>())
        .collect()
}

fn is_kebab_worker_name(name: &str) -> bool {
    let words: Vec<&str> = name.split('-').collect();
    (2..=3).contains(&words.len())
        && words.iter().all(|word| {
            !word.is_empty()
                && word.len() <= 24
                && word
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        })
}

fn default_worker_name(title: &str, worker_id: &str) -> String {
    let mut words = kebab_words(title, 3);
    if words.is_empty() {
        let short: String = worker_id
            .trim_start_matches("worker_")
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .take(6)
            .collect();
        words = vec!["worker".to_string(), short];
    } else if words.len() == 1 {
        words.push("worker".to_string());
    }
    words.join("-")
}

fn normalized_worker_name(name: Option<&str>, title: &str, worker_id: &str) -> String {
    let candidate = name.map_or_else(
        || default_worker_name(title, worker_id),
        |name| {
            let words = kebab_words(name, 3);
            if words.len() >= 2 {
                words.join("-")
            } else {
                default_worker_name(title, worker_id)
            }
        },
    );
    if is_kebab_worker_name(&candidate) {
        candidate
    } else {
        default_worker_name(title, worker_id)
    }
}

fn unique_worker_name(
    conn: &Connection,
    base: &str,
    exclude_worker_id: &str,
) -> StoreResult<String> {
    let mut candidate = base.to_string();
    let mut suffix = 2;
    loop {
        let exists: i64 = conn.query_row(
            "SELECT COUNT(*) FROM workers WHERE title=?1 AND id<>?2 AND archived=0",
            params![candidate, exclude_worker_id],
            |r| r.get(0),
        )?;
        if exists == 0 {
            return Ok(candidate);
        }
        let suffix_text = format!("-{suffix}");
        let keep = 48_usize.saturating_sub(suffix_text.len());
        candidate = format!(
            "{}{suffix_text}",
            base.chars().take(keep).collect::<String>()
        );
        suffix += 1;
    }
}

/// Colours a space may take. The GUI maps each name to its palette.
pub const SPACE_COLORS: &[&str] = &[
    "blue", "teal", "green", "amber", "coral", "red", "pink", "purple", "gray",
];

const SPACE_INSTRUCTIONS_MAX_CHARS: usize = 4000;
/// Optional TODO payload fields a caller may set or clear directly.
const CHIEF_TODO_LINKS: usize = 4;
const TODO_FIELDS: [&str; 6] = [
    "body",
    "priority",
    "state",
    "links",
    "external_ids",
    "waiting_on",
];

// A worker's history in a transcript response. A character can take up to
// 6 bytes in JSON (a control character is written `\u0001`), so the row and
// character limits alone allow about 4.5 MB. The serialized `tasks` and
// `requests` arrays are therefore also kept within HISTORY_BYTES: with the
// at most 4 MiB of transcript entries (`transcript::RESPONSE_BUDGET`) and
// the small rest of the response, that stays under the client's 8 MiB
// response limit.
const HISTORY_TASKS: i64 = 200;
const HISTORY_REQUESTS: i64 = 500;
const HISTORY_SUMMARY_CHARS: usize = 1000;
const HISTORY_BYTES: usize = 3 * 1024 * 1024;

/// The newest of `rows` (given oldest first) whose JSON array, brackets and
/// commas included, takes at most `budget` bytes. Returns them oldest first,
/// the bytes charged for them and how many older rows were dropped.
fn newest_within(mut rows: Vec<Value>, budget: usize) -> (Vec<Value>, usize, i64) {
    // The brackets, then each row with one byte for its comma: never less
    // than the array takes.
    let mut used = 2;
    let mut kept = 0;
    for row in rows.iter().rev() {
        let size = row.to_string().len() + 1;
        if used + size > budget {
            break;
        }
        used += size;
        kept += 1;
    }
    let dropped = rows.len() - kept;
    let rows = rows.split_off(dropped);
    (rows, used, i64::try_from(dropped).unwrap_or(i64::MAX))
}

/// Settings key of the alerts that wait for a space's next user message.
fn pending_alerts_key(space: &SpaceId) -> String {
    format!("pending_alerts:{}", space.as_str())
}

fn validate_space_icon(icon: &str) -> StoreResult<()> {
    let count = icon.chars().count();
    if count == 0 || count > 2 || icon.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return rejected("invalid_argument", "icon must be 1..=2 visible characters");
    }
    Ok(())
}

fn validate_space_color(color: &str) -> StoreResult<()> {
    if SPACE_COLORS.contains(&color) {
        Ok(())
    } else {
        rejected(
            "invalid_argument",
            format!("color must be one of {}", SPACE_COLORS.join(", ")),
        )
    }
}

fn validate_space_instructions(text: &str) -> StoreResult<()> {
    if text.chars().count() > SPACE_INSTRUCTIONS_MAX_CHARS {
        return rejected(
            "invalid_argument",
            format!("instructions must be at most {SPACE_INSTRUCTIONS_MAX_CHARS} characters"),
        );
    }
    Ok(())
}

fn validate_space_host(host: &str) -> StoreResult<()> {
    if host.is_empty() || host.chars().count() > 64 {
        return rejected("invalid_argument", "default_host must be 1..=64 chars");
    }
    Ok(())
}

/// A new space. The daemon checks that the host exists and the repository
/// is inside the allowed roots before it gets here.
pub struct NewSpace<'a> {
    pub name: SpaceName,
    pub icon: Option<&'a str>,
    pub color: Option<&'a str>,
    pub instructions: &'a str,
    pub default_repo_path: Option<&'a str>,
    pub default_host: &'a str,
    /// Most slots the space's workers may hold at once; `None` leaves
    /// only the daemon-wide limit.
    pub worker_cap: Option<WorkerLimit>,
}

/// A Rex session that becomes a worker.
pub struct AdoptedSession<'a> {
    pub name: &'a str,
    pub session_label: &'a str,
    pub session_id: Option<&'a str>,
    pub host: &'a str,
    pub repo_path: Option<&'a str>,
    pub blocks: &'a [Value],
}

/// Changes to a space; `None` leaves a field as it is.
#[derive(Default)]
pub struct SpaceChanges<'a> {
    pub name: Option<SpaceName>,
    pub icon: Option<&'a str>,
    pub color: Option<&'a str>,
    pub instructions: Option<&'a str>,
    pub default_repo_path: RepoChange<'a>,
    pub default_host: Option<&'a str>,
    pub worker_cap: CapChange,
    pub muted: Option<bool>,
    /// New place in the rail, counted from 0 among the active spaces.
    pub position: Option<usize>,
}

/// What to do with a space's worker cap.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub enum CapChange {
    #[default]
    Keep,
    Clear,
    Set(WorkerLimit),
}

/// What to do with a space's default repository.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub enum RepoChange<'a> {
    #[default]
    Keep,
    Clear,
    Set(&'a str),
}

/// Slots held by the tasks of space `s`, for the rail and for its cap. A
/// task without a worker counts in the default space.
macro_rules! space_slots_sql {
    () => {
        "(SELECT COUNT(*) FROM attempts a JOIN tasks at ON at.id=a.task_id
            LEFT JOIN workers aw ON aw.id=at.worker_id
          WHERE a.slot_released_at IS NULL
            AND COALESCE(aw.space_id, 'space_default')=s.id)"
    };
}

/// Task `t` keeps its worker in standby: the worker's latest task, done,
/// kept for follow-up and not archived. Shared by the WORKERS view and by
/// the choice of interactive blocks to keep open.
macro_rules! standby_task_sql {
    ($t:literal) => {
        concat!(
            "(",
            $t,
            ".keep_worker=1 AND ",
            $t,
            ".status='done' AND ",
            $t,
            ".archived=0 AND ",
            $t,
            ".id=(SELECT ts.id FROM tasks ts WHERE ts.worker_id=",
            $t,
            ".worker_id ORDER BY ts.enqueue_seq DESC LIMIT 1))"
        )
    };
}

/// Columns of a space row, then its counts, as `space_json` reads them.
const SPACE_SELECT: &str = concat!(
    "
    SELECT s.id, s.name, s.icon, s.color, s.instructions, s.default_repo_path,
           s.default_host, s.worker_cap, s.sort_order, s.last_read_message_id,
           s.muted,
           (SELECT COUNT(*) FROM inbox_items i
              LEFT JOIN tasks t ON t.id=i.task_id
              LEFT JOIN workers w ON w.id=t.worker_id
            WHERE i.status='open' AND i.kind!='todo' AND (i.remind_at IS NULL OR i.remind_at<=unixepoch())
              AND COALESCE(w.space_id, i.space_id)=s.id)
         + (SELECT COUNT(*) FROM tasks t LEFT JOIN workers w ON w.id=t.worker_id
            WHERE t.archived=0
              AND (t.status='needs_attention' OR (t.status='failed' AND t.seen_revision < t.revision))
              AND COALESCE(w.space_id, 'space_default')=s.id),
           (SELECT COUNT(*) FROM workers w
            WHERE w.archived=0 AND w.space_id=s.id
              AND (SELECT t.status IN ('done','failed') AND t.seen_revision < t.revision
                          AND t.archived=0
                   FROM tasks t WHERE t.worker_id=w.id
                   ORDER BY t.enqueue_seq DESC LIMIT 1)),
           (SELECT COALESCE(MAX(m.id), 0) FROM reception_messages m
            WHERE m.space_id=s.id AND m.role<>'user'),
           ",
    space_slots_sql!(),
    "
    FROM spaces s"
);

fn space_json(r: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let last_read: i64 = r.get(9)?;
    let last_reply: i64 = r.get(13)?;
    Ok(json!({
        "space_id": r.get::<_, String>(0)?,
        "name": r.get::<_, String>(1)?,
        "icon": r.get::<_, String>(2)?,
        "color": r.get::<_, String>(3)?,
        "instructions": r.get::<_, String>(4)?,
        "default_repo_path": r.get::<_, Option<String>>(5)?,
        "default_host": r.get::<_, String>(6)?,
        "worker_cap": r.get::<_, Option<i64>>(7)?,
        "sort_order": r.get::<_, i64>(8)?,
        "last_read_message_id": last_read,
        "muted": r.get::<_, i64>(10)? != 0,
        // Same counts as the GUI's own: open inbox items plus tasks stuck
        // without one, unseen failures included; workers whose latest result is unseen.
        "needs_you": r.get::<_, i64>(11)?,
        "unseen": r.get::<_, i64>(12)?,
        "unread": last_reply > last_read,
        "last_reply_id": last_reply,
        "running": r.get::<_, i64>(14)?,
    }))
}

#[derive(Clone, Debug)]
pub struct ManagerTurn {
    pub id: String,
    pub space_id: SpaceId,
    pub message_id: i64,
    pub body: String,
    pub operation_id: Option<String>,
    pub placement_host: String,
}

#[derive(Clone, Copy)]
pub struct SidecarRecord<'a> {
    pub worker_id: &'a str,
    pub name: &'a str,
    pub label: &'a str,
    pub handle: &'a str,
    pub command: &'a Value,
    pub cwd: &'a str,
    pub session_label: &'a str,
    pub rex_session_id: Option<&'a str>,
    pub rex_block_id: Option<&'a str>,
}

impl Store {
    pub fn open(path: &Path, auto_limit: AutoLimitBasis) -> StoreResult<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA busy_timeout = 5000;
             PRAGMA foreign_keys = ON;
             PRAGMA synchronous = FULL;",
        )?;
        Self::initialize(conn, auto_limit)
    }

    /// Tests get a fixed automatic limit of 2 so they do not depend on the
    /// machine running them.
    #[cfg(test)]
    pub fn open_in_memory() -> StoreResult<Self> {
        Self::open_in_memory_with(TEST_AUTO_LIMIT)
    }

    #[cfg(test)]
    pub fn open_in_memory_with(auto_limit: AutoLimitBasis) -> StoreResult<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        Self::initialize(conn, auto_limit)
    }

    fn initialize(conn: Connection, auto_limit: AutoLimitBasis) -> StoreResult<Self> {
        conn.execute_batch(SCHEMA)?;
        conn.execute_batch(workflow::SCHEMA)?;
        // Replaced by inbox_open_dedupe_scoped (see migrate_spaces).
        conn.execute_batch("DROP INDEX IF EXISTS inbox_open_dedupe;")?;
        for migration in [
            "ALTER TABLE inbox_items ADD COLUMN remind_at INTEGER",
            "ALTER TABLE inbox_items ADD COLUMN received_at INTEGER",
            "ALTER TABLE inbox_items ADD COLUMN resumed_at INTEGER",
            "ALTER TABLE tasks ADD COLUMN archived INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE tasks ADD COLUMN worker_id TEXT",
            "ALTER TABLE tasks ADD COLUMN worker_cmd_json TEXT",
            "ALTER TABLE workers ADD COLUMN host TEXT NOT NULL DEFAULT 'local'",
            "ALTER TABLE workers ADD COLUMN rex_session_label TEXT",
            "ALTER TABLE workers ADD COLUMN rex_session_id TEXT",
            "ALTER TABLE workers ADD COLUMN rex_state TEXT NOT NULL DEFAULT 'unknown'",
            "ALTER TABLE workers ADD COLUMN adopted INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE workers ADD COLUMN client_count INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE workers ADD COLUMN last_seen_at INTEGER",
            "ALTER TABLE workers ADD COLUMN restored_at INTEGER",
            "ALTER TABLE worker_blocks ADD COLUMN rex_block_id TEXT",
            "ALTER TABLE worker_blocks ADD COLUMN program_state TEXT",
            "ALTER TABLE worker_blocks ADD COLUMN program_kind TEXT",
            "ALTER TABLE worker_blocks ADD COLUMN program_msg TEXT",
            "ALTER TABLE worker_blocks ADD COLUMN program_app TEXT",
            "ALTER TABLE worker_blocks ADD COLUMN program_title TEXT",
            "ALTER TABLE worker_blocks ADD COLUMN program_progress INTEGER",
            "ALTER TABLE worker_blocks ADD COLUMN pwd TEXT",
            "ALTER TABLE worker_blocks ADD COLUMN title TEXT",
            "ALTER TABLE worker_blocks ADD COLUMN resume_json TEXT",
            "ALTER TABLE worker_blocks ADD COLUMN last_event_at INTEGER",
            "ALTER TABLE manager_alerts ADD COLUMN alert_key TEXT",
            "ALTER TABLE schedules ADD COLUMN idempotency_key TEXT",
            "ALTER TABLE schedules ADD COLUMN collects_todos INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE attempts ADD COLUMN candidates_submitted INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE manager_turns ADD COLUMN placement_host TEXT NOT NULL DEFAULT 'local'",
            "ALTER TABLE attempts ADD COLUMN interactive INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE attempts ADD COLUMN session_started_at INTEGER",
            "ALTER TABLE attempts ADD COLUMN tool TEXT",
        ] {
            let _ = conn.execute(migration, []);
        }
        // seen_revision is the task revision the operator last looked at;
        // revisions start at 1, so 0 means never. Results that existed
        // before this column count as seen, so an upgrade does not mark every
        // old result as new. One transaction, so a crash in between cannot
        // leave the column without its backfill.
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let migrated = (|| -> rusqlite::Result<()> {
            // Checked rather than inferred from a failed ALTER, so any
            // other failure stops the start-up instead of leaving the
            // column out.
            if !conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('tasks') WHERE name='keep_worker')",
                [],
                |row| row.get::<_, bool>(0),
            )? {
                conn.execute(
                    "ALTER TABLE tasks ADD COLUMN keep_worker INTEGER NOT NULL DEFAULT 0",
                    [],
                )?;
            }
            let present: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('tasks') WHERE name='seen_revision')",
                [],
                |row| row.get(0),
            )?;
            if !present {
                conn.execute(
                    "ALTER TABLE tasks ADD COLUMN seen_revision INTEGER NOT NULL DEFAULT 0",
                    [],
                )?;
                conn.execute(
                    "UPDATE tasks SET seen_revision=revision WHERE status IN ('done','failed')",
                    [],
                )?;
            }
            Ok(())
        })();
        match migrated {
            Ok(()) => conn.execute_batch("COMMIT")?,
            Err(error) => {
                conn.execute_batch("ROLLBACK")?;
                return Err(error.into());
            }
        }
        Self::migrate_spaces(&conn)?;
        // Backfill: pre-worker tasks each get their own worker.
        {
            let mut stmt = conn.prepare(
                "SELECT id, title, repo_path, created_at FROM tasks WHERE worker_id IS NULL",
            )?;
            let rows: Vec<(String, String, Option<String>, i64)> = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<Result<_, _>>()?;
            drop(stmt);
            for (task_id, title, repo_path, created_at) in rows {
                let wid = new_id("worker");
                conn.execute(
                    "INSERT INTO workers(id,title,repo_path,claude_session_id,rex_session_label,created_at,updated_at)
                     VALUES (?1,?2,?3,?4,?5,?6,?6)",
                    params![wid, title, repo_path, new_uuid(), rex_session_label(&wid), created_at],
                )?;
                conn.execute(
                    "UPDATE tasks SET worker_id=?2 WHERE id=?1",
                    params![task_id, wid],
                )?;
            }
        }
        {
            let mut stmt =
                conn.prepare("SELECT id FROM workers WHERE rex_session_label IS NULL")?;
            let ids: Vec<String> = stmt
                .query_map([], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            drop(stmt);
            for id in ids {
                conn.execute(
                    "UPDATE workers SET rex_session_label=?2 WHERE id=?1",
                    params![id, rex_session_label(&id)],
                )?;
            }
        }
        let _ = conn.execute(
            "CREATE UNIQUE INDEX IF NOT EXISTS manager_alerts_key ON manager_alerts(alert_key)",
            [],
        );
        let _ = conn.execute(
            "CREATE UNIQUE INDEX IF NOT EXISTS schedules_idempotency
             ON schedules(idempotency_key) WHERE idempotency_key IS NOT NULL",
            [],
        );
        // A turn that was running when the previous daemon stopped may have
        // produced partial actions. Do not replay it automatically.
        conn.execute(
            "UPDATE manager_turns SET state='unknown', finished_at=?1,
             error='daemon restarted while manager turn was running'
             WHERE state='running'",
            [now_secs()],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO settings(key, value) VALUES ('worker_limit', 'auto'), ('paused', '0')",
            [],
        )?;
        // One-time move to the automatic limit. Databases created before it
        // existed hold '2', the old fixed default. Keep '2' only when the
        // event log shows someone set the limit by hand. The UPDATE and the
        // marker need no transaction: after a crash between them, the rerun
        // finds 'auto', changes nothing and writes the marker.
        let auto_migrated: Option<String> = conn
            .query_row(
                "SELECT value FROM settings WHERE key='worker_limit_auto_v1'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        if auto_migrated.is_none() {
            conn.execute(
                "UPDATE settings SET value='auto'
                 WHERE key='worker_limit' AND value='2' AND NOT EXISTS (
                   SELECT 1 FROM events WHERE event_type='setting_changed'
                     AND CASE WHEN json_valid(payload_json)
                           THEN json_extract(payload_json, '$.key') END = 'worker_limit'
                 )",
                [],
            )?;
            conn.execute(
                "INSERT OR REPLACE INTO settings(key, value) VALUES ('worker_limit_auto_v1', '1')",
                [],
            )?;
        }
        conn.execute(
            "INSERT OR IGNORE INTO settings(key, value) VALUES ('daemon_id', ?1)",
            [format!("daemon_{}", random_hex(16))],
        )?;
        // One-time repair for workers created before default naming was
        // enforced: their title is a task title, not an agent name.
        // User-chosen names that differ from task titles are left alone.
        let naming_done: Option<String> = conn
            .query_row(
                "SELECT value FROM settings WHERE key='worker_naming_v1'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        if naming_done.is_none() {
            let rows: Vec<(String, String)> = {
                let mut stmt = conn.prepare(
                    "SELECT w.id, w.title FROM workers w
                     WHERE w.archived=0 AND EXISTS (
                       SELECT 1 FROM tasks t WHERE t.worker_id=w.id AND t.title=w.title
                     )",
                )?;
                stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<Result<_, _>>()?
            };
            for (worker_id, title) in rows {
                if is_kebab_worker_name(&title) {
                    continue;
                }
                let base = default_worker_name(&title, &worker_id);
                let name = unique_worker_name(&conn, &base, &worker_id)?;
                conn.execute(
                    "UPDATE workers SET title=?2 WHERE id=?1",
                    params![worker_id, name],
                )?;
            }
            conn.execute(
                "INSERT OR REPLACE INTO settings(key, value) VALUES ('worker_naming_v1', '1')",
                [],
            )?;
        }
        Ok(Store { conn, auto_limit })
    }

    /// Adds spaces to a database made before them. Everything that exists
    /// goes into the default space, which every database has. One
    /// transaction, and each column is checked rather than inferred from a
    /// failed ALTER, so a half-migrated database cannot start.
    fn migrate_spaces(conn: &Connection) -> StoreResult<()> {
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let migrated = (|| -> rusqlite::Result<()> {
            for table in ["workers", "reception_messages", "schedules", "inbox_items"] {
                let present: bool = conn.query_row(
                    &format!(
                        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('{table}') WHERE name='space_id')"
                    ),
                    [],
                    |row| row.get(0),
                )?;
                if present {
                    continue;
                }
                // An inbox item of a worker belongs to the worker's space,
                // which can change; only the manager's own questions,
                // which have no task, store a space.
                let ddl = if table == "inbox_items" {
                    "ALTER TABLE inbox_items ADD COLUMN space_id TEXT".to_owned()
                } else {
                    format!(
                        "ALTER TABLE {table} ADD COLUMN space_id TEXT NOT NULL DEFAULT '{}'",
                        SpaceId::DEFAULT
                    )
                };
                conn.execute(&ddl, [])?;
            }
            let now = now_secs();
            // Messages that existed before spaces count as read.
            conn.execute(
                "INSERT OR IGNORE INTO spaces(id, name, icon, color, sort_order,
                                              last_read_message_id, created_at, updated_at)
                 VALUES (?1, 'default', 'D', 'gray', 0,
                         (SELECT COALESCE(MAX(id), 0) FROM reception_messages), ?2, ?2)",
                params![SpaceId::DEFAULT, now],
            )?;
            // Run on every open, so rows an older build wrote after the
            // upgrade (a downgrade and back) land in the default space too.
            conn.execute(
                "UPDATE OR IGNORE settings SET key=?1 WHERE key='pending_alerts'",
                [pending_alerts_key(&SpaceId::default_space())],
            )?;
            // The manager's own questions keep their space on the row; a
            // worker's question takes its worker's.
            conn.execute(
                "UPDATE inbox_items SET space_id=?1 WHERE task_id IS NULL AND space_id IS NULL",
                [SpaceId::DEFAULT],
            )?;
            // A dedupe key is scoped to one attempt, so two workers may use
            // the same key at once, and to one space for the manager's own
            // questions. Replaces inbox_open_dedupe_per_attempt.
            conn.execute_batch(
                "DROP INDEX IF EXISTS inbox_open_dedupe_per_attempt;
                 CREATE UNIQUE INDEX IF NOT EXISTS inbox_open_dedupe_scoped
                     ON inbox_items(dedupe_key, IFNULL(attempt_id, ''), IFNULL(space_id, ''))
                     WHERE dedupe_key IS NOT NULL AND status = 'open';
                 CREATE UNIQUE INDEX IF NOT EXISTS spaces_active_name
                     ON spaces(name COLLATE NOCASE) WHERE archived=0;
                 CREATE INDEX IF NOT EXISTS workers_space ON workers(space_id, archived);
                 CREATE INDEX IF NOT EXISTS reception_space ON reception_messages(space_id, id);
                 CREATE INDEX IF NOT EXISTS schedules_space ON schedules(space_id);",
            )?;
            Ok(())
        })();
        match migrated {
            Ok(()) => conn.execute_batch("COMMIT")?,
            Err(error) => {
                conn.execute_batch("ROLLBACK")?;
                return Err(error.into());
            }
        }
        Ok(())
    }

    fn event(tx: &rusqlite::Transaction, kind: &str, payload: &Value) -> StoreResult<()> {
        tx.execute(
            "INSERT INTO events(event_type, payload_json, created_at) VALUES (?1, ?2, ?3)",
            params![kind, payload.to_string(), now_secs()],
        )?;
        Ok(())
    }

    fn log_event(&self, kind: &str, payload: &Value) -> StoreResult<()> {
        self.conn.execute(
            "INSERT INTO events(event_type, payload_json, created_at) VALUES (?1, ?2, ?3)",
            params![kind, payload.to_string(), now_secs()],
        )?;
        Ok(())
    }

    fn setting(&self, key: &str) -> StoreResult<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| {
                r.get(0)
            })
            .optional()?)
    }

    pub fn daemon_id(&self) -> StoreResult<String> {
        Ok(self
            .setting("daemon_id")?
            .unwrap_or_else(|| "daemon_unknown".to_owned()))
    }

    pub fn set_setting(&mut self, key: &str, value: &str) -> StoreResult<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO settings(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Self::event(&tx, "setting_changed", &json!({"key": key, "value": value}))?;
        tx.commit()?;
        Ok(())
    }

    pub fn detail_config(&self) -> Value {
        let configured = self
            .setting("detail_config_json")
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|value| {
                let items = value["sections"].as_array()?;
                let names = items
                    .iter()
                    .map(Value::as_str)
                    .collect::<Option<Vec<_>>>()?;
                DetailConfig::parse_strings(names).ok()
            })
            .unwrap_or_default();
        let defaults = DetailConfig::default();
        json!({
            "sections": configured.section_names(),
            "default_sections": defaults.section_names(),
            "available_sections": DetailSection::ALL.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
            "is_default": configured.is_default(),
        })
    }

    pub fn set_detail_config(&mut self, config: &DetailConfig) -> StoreResult<Value> {
        self.set_setting(
            "detail_config_json",
            &json!({"sections": config.section_names()}).to_string(),
        )?;
        Ok(self.detail_config())
    }

    pub fn reset_detail_config(&mut self) -> StoreResult<Value> {
        self.set_detail_config(&DetailConfig::default())
    }

    pub fn worker_limit_setting(&self) -> WorkerLimitSetting {
        let stored = self.setting("worker_limit").ok().flatten();
        WorkerLimitSetting::parse(stored.as_deref())
    }

    pub fn worker_limit(&self) -> WorkerLimit {
        self.worker_limit_setting().effective(self.auto_limit)
    }

    pub fn set_worker_limit(&mut self, setting: WorkerLimitSetting) -> StoreResult<()> {
        self.set_setting("worker_limit", &setting.stored_value())
    }

    pub fn set_paused(&mut self, paused: bool) -> StoreResult<()> {
        self.set_setting("paused", if paused { "1" } else { "0" })
    }

    pub fn paused(&self) -> bool {
        self.setting("paused").ok().flatten().as_deref() == Some("1")
    }

    pub fn reserved_slots(&self) -> StoreResult<u32> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM attempts WHERE slot_released_at IS NULL",
            [],
            |r| r.get(0),
        )?;
        Ok(u32::try_from(n).unwrap_or(u32::MAX))
    }

    pub fn unknown_attempts(&self) -> StoreResult<u32> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM attempts WHERE state = 'unknown' AND slot_released_at IS NULL",
            [],
            |r| r.get(0),
        )?;
        Ok(u32::try_from(n).unwrap_or(u32::MAX))
    }

    // ---- spaces -----------------------------------------------------
    //
    // A space groups a manager conversation with its workers, schedules and
    // inbox. Resources stay daemon-wide: the worker limit, host limits and
    // pause apply across spaces. Tasks carry no space of their own; they
    // belong to their worker's space.

    /// The active space named by `key`, which may be its id or its name
    /// (case-insensitive).
    pub fn resolve_space(&self, key: &str) -> StoreResult<SpaceId> {
        let id: Option<String> = self
            .conn
            .query_row(
                "SELECT id FROM spaces WHERE archived=0 AND (id=?1 OR name=?1 COLLATE NOCASE)
                 ORDER BY id=?1 DESC LIMIT 1",
                [key],
                |r| r.get(0),
            )
            .optional()?;
        match id {
            Some(id) => Ok(SpaceId::from_generated(id)),
            None => rejected("not_found", format!("space {key} not found")),
        }
    }

    pub fn space(&self, space: &SpaceId) -> StoreResult<Value> {
        let row = self
            .conn
            .query_row(
                &format!("{SPACE_SELECT} WHERE s.id=?1"),
                [space.as_str()],
                space_json,
            )
            .optional()?;
        row.map_or_else(|| rejected("not_found", "space not found"), Ok)
    }

    /// Active spaces in rail order, each with what waits in it.
    pub fn list_spaces(&self) -> StoreResult<Value> {
        let mut stmt = self.conn.prepare(&format!(
            "{SPACE_SELECT} WHERE s.archived=0 ORDER BY s.sort_order ASC, s.created_at ASC"
        ))?;
        let rows = stmt
            .query_map([], space_json)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(json!(rows))
    }

    fn space_name_taken(
        tx: &rusqlite::Transaction,
        name: &SpaceName,
        except: Option<&SpaceId>,
    ) -> StoreResult<bool> {
        Ok(tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM spaces
                           WHERE archived=0 AND name=?1 COLLATE NOCASE AND id IS NOT ?2)",
            params![name.as_str(), except.map(SpaceId::as_str)],
            |r| r.get(0),
        )?)
    }

    pub fn create_space(&mut self, new: &NewSpace<'_>) -> StoreResult<Value> {
        let icon = match new.icon {
            Some(icon) => icon.to_owned(),
            None => new
                .name
                .as_str()
                .chars()
                .next()
                .and_then(|c| c.to_uppercase().next())
                .map_or_default(String::from),
        };
        validate_space_icon(&icon)?;
        if let Some(color) = new.color {
            validate_space_color(color)?;
        }
        validate_space_instructions(new.instructions)?;
        validate_space_host(new.default_host)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if Self::space_name_taken(&tx, &new.name, None)? {
            return rejected(
                "conflict",
                format!("a space named {} already exists", new.name.as_str()),
            );
        }
        let (sort_order, count): (i64, i64) = tx.query_row(
            "SELECT COALESCE(MAX(sort_order), 0) + 1, COUNT(*) - 1 FROM spaces",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        // Gray is the default space's; new spaces take the others in turn,
        // starting from the first.
        let color = new.color.map_or_else(
            || {
                let palette = &SPACE_COLORS[..SPACE_COLORS.len() - 1];
                palette[usize::try_from(count).unwrap_or(0) % palette.len()]
            },
            |color| color,
        );
        let id = new_id("space");
        let now = now_secs();
        tx.execute(
            "INSERT INTO spaces(id, name, icon, color, instructions, default_repo_path,
                                default_host, sort_order, worker_cap, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?10, ?9, ?9)",
            params![
                id,
                new.name.as_str(),
                icon,
                color,
                new.instructions,
                new.default_repo_path,
                new.default_host,
                sort_order,
                now,
                new.worker_cap.map(|cap| i64::from(cap.get()))
            ],
        )?;
        Self::event(
            &tx,
            "space_created",
            &json!({"space_id": id, "name": new.name.as_str()}),
        )?;
        tx.commit()?;
        self.space(&SpaceId::from_generated(id))
    }

    pub fn update_space(
        &mut self,
        space: &SpaceId,
        changes: &SpaceChanges<'_>,
    ) -> StoreResult<Value> {
        if let Some(icon) = changes.icon {
            validate_space_icon(icon)?;
        }
        if let Some(color) = changes.color {
            validate_space_color(color)?;
        }
        if let Some(text) = changes.instructions {
            validate_space_instructions(text)?;
        }
        if let Some(host) = changes.default_host {
            validate_space_host(host)?;
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::require_space(&tx, space)?;
        if let Some(name) = &changes.name
            && Self::space_name_taken(&tx, name, Some(space))?
        {
            return rejected(
                "conflict",
                format!("a space named {} already exists", name.as_str()),
            );
        }
        let now = now_secs();
        tx.execute(
            "UPDATE spaces SET
                 name=COALESCE(?2, name),
                 icon=COALESCE(?3, icon),
                 color=COALESCE(?4, color),
                 instructions=COALESCE(?5, instructions),
                 default_repo_path=CASE WHEN ?6 THEN ?7 ELSE default_repo_path END,
                 default_host=COALESCE(?8, default_host),
                 worker_cap=CASE WHEN ?10 THEN ?11 ELSE worker_cap END,
                 muted=COALESCE(?12, muted),
                 updated_at=?9
             WHERE id=?1",
            params![
                space.as_str(),
                changes.name.as_ref().map(SpaceName::as_str),
                changes.icon,
                changes.color,
                changes.instructions,
                changes.default_repo_path != RepoChange::Keep,
                match changes.default_repo_path {
                    RepoChange::Set(path) => Some(path),
                    RepoChange::Keep | RepoChange::Clear => None,
                },
                changes.default_host,
                now,
                changes.worker_cap != CapChange::Keep,
                match changes.worker_cap {
                    CapChange::Set(cap) => Some(i64::from(cap.get())),
                    CapChange::Keep | CapChange::Clear => None,
                },
                changes.muted
            ],
        )?;
        if let Some(position) = changes.position {
            Self::move_in_rail(&tx, space, position)?;
        }
        Self::event(&tx, "space_updated", &json!({"space_id": space.as_str()}))?;
        tx.commit()?;
        self.space(space)
    }

    /// Records that the operator has read the space's manager conversation
    /// up to `message_id`. It only moves forward. Like `mark_task_seen` it
    /// records no event: reads would fill the audit log.
    pub fn mark_space_read(&mut self, space: &SpaceId, message_id: i64) -> StoreResult<()> {
        let newest: Option<i64> = self
            .conn
            .query_row(
                "SELECT (SELECT COALESCE(MAX(id), 0) FROM reception_messages WHERE space_id=?1)
                 FROM spaces WHERE id=?1",
                [space.as_str()],
                |r| r.get(0),
            )
            .optional()?;
        let Some(newest) = newest else {
            return rejected("not_found", "space not found");
        };
        if message_id > newest {
            return rejected("invalid_argument", "message_id is newer than the space");
        }
        self.conn.execute(
            "UPDATE spaces SET last_read_message_id=?2
             WHERE id=?1 AND last_read_message_id < ?2",
            params![space.as_str(), message_id],
        )?;
        Ok(())
    }

    /// Puts `space` at `position` among the active spaces (past the end
    /// means last) and renumbers them from 1.
    fn move_in_rail(conn: &Connection, space: &SpaceId, position: usize) -> StoreResult<()> {
        let mut order: Vec<String> = conn
            .prepare(
                "SELECT id FROM spaces WHERE archived=0 AND id<>?1
                 ORDER BY sort_order ASC, created_at ASC",
            )?
            .query_map([space.as_str()], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        order.insert(position.min(order.len()), space.as_str().to_owned());
        for (sort_order, id) in (1_i64..).zip(&order) {
            conn.execute(
                "UPDATE spaces SET sort_order=?2 WHERE id=?1",
                params![id, sort_order],
            )?;
        }
        Ok(())
    }

    /// Hides a space from the rail, the spaces list and `resolve_space`.
    /// Only a space with nothing under way can go: no task that is queued,
    /// held, running or waiting on the operator, no worker still holding a
    /// slot or running a sidecar, no open inbox item and no manager turn.
    /// While it is archived its schedules do not fire and its queued tasks
    /// do not start.
    pub fn archive_space(&mut self, space: &SpaceId) -> StoreResult<Value> {
        if space.is_default() {
            return rejected("invalid_argument", "the default space cannot be archived");
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::require_space(&tx, space)?;
        let (tasks, requests, turns): (i64, i64, i64) = tx.query_row(
            "SELECT
               (SELECT COUNT(*) FROM tasks t JOIN workers w ON w.id=t.worker_id
                WHERE w.space_id=?1
                  AND ((t.archived=0 AND t.status IN
                          ('queued','held','active','cancelling','needs_attention'))
                       OR EXISTS (SELECT 1 FROM attempts a
                                  WHERE a.task_id=t.id AND a.slot_released_at IS NULL)))
             + (SELECT COUNT(*) FROM worker_blocks b JOIN workers w ON w.id=b.worker_id
                WHERE w.space_id=?1 AND b.kind='sidecar' AND b.state='open'),
               (SELECT COUNT(*) FROM inbox_items i
                  LEFT JOIN tasks t ON t.id=i.task_id
                  LEFT JOIN workers w ON w.id=t.worker_id
                WHERE i.status='open' AND COALESCE(w.space_id, i.space_id)=?1),
               (SELECT COUNT(*) FROM manager_turns mt
                  JOIN reception_messages m ON m.id=mt.message_id
                WHERE mt.state IN ('queued','running') AND m.space_id=?1)",
            [space.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        if tasks + requests + turns > 0 {
            return rejected(
                "conflict",
                format!(
                    "the space still has work under way ({tasks} tasks or sidecars, \
                     {requests} inbox items, {turns} manager turns); finish or cancel it first"
                ),
            );
        }
        tx.execute(
            "UPDATE spaces SET archived=1, updated_at=?2 WHERE id=?1",
            params![space.as_str(), now_secs()],
        )?;
        let name: String = tx.query_row(
            "SELECT name FROM spaces WHERE id=?1",
            [space.as_str()],
            |r| r.get(0),
        )?;
        Self::event(
            &tx,
            "space_archived",
            &json!({"space_id": space.as_str(), "name": name}),
        )?;
        tx.commit()?;
        Ok(json!({"ok": true, "space_id": space.as_str()}))
    }

    /// Brings back the most recently archived space named `name`, at the
    /// end of the rail.
    pub fn unarchive_space(&mut self, name: &str) -> StoreResult<Value> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let found: Option<(String, String)> = tx
            .query_row(
                "SELECT id, name FROM spaces WHERE archived=1 AND (id=?1 OR name=?1 COLLATE NOCASE)
                 ORDER BY id=?1 DESC, updated_at DESC, rowid DESC LIMIT 1",
                [name],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((id, found_name)) = found else {
            let archived: Vec<String> = tx
                .prepare("SELECT name FROM spaces WHERE archived=1 ORDER BY name")?
                .query_map([], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            let known = if archived.is_empty() {
                "there are none".to_owned()
            } else {
                format!("archived: {}", archived.join(", "))
            };
            return rejected("not_found", format!("no archived space {name} ({known})"));
        };
        let space = SpaceId::from_generated(id);
        let parsed = SpaceName::parse(&found_name)
            .map_err(|e| StoreError::Rejected("invalid_argument", e.to_string()))?;
        if Self::space_name_taken(&tx, &parsed, Some(&space))? {
            return rejected(
                "conflict",
                format!("a space named {found_name} already exists; rename it first"),
            );
        }
        let last: i64 = tx.query_row(
            "SELECT COALESCE(MAX(sort_order), 0) + 1 FROM spaces WHERE archived=0",
            [],
            |r| r.get(0),
        )?;
        tx.execute(
            "UPDATE spaces SET archived=0, sort_order=?2, updated_at=?3 WHERE id=?1",
            params![space.as_str(), last, now_secs()],
        )?;
        Self::event(
            &tx,
            "space_unarchived",
            &json!({"space_id": space.as_str()}),
        )?;
        tx.commit()?;
        self.space(&space)
    }

    /// Moves a worker, and with it its tasks and their inbox items, to
    /// another space. A running attempt keeps running; later alerts and
    /// requests go to the new space.
    pub fn move_worker(&mut self, worker_id: &str, space: &SpaceId) -> StoreResult<Value> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::require_space(&tx, space)?;
        let from: Option<String> = tx
            .query_row(
                "SELECT space_id FROM workers WHERE id=?1",
                [worker_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(from) = from else {
            return rejected("not_found", "worker not found");
        };
        if from == space.as_str() {
            return Ok(json!({"ok": true, "worker_id": worker_id, "space_id": space.as_str()}));
        }
        tx.execute(
            "UPDATE workers SET space_id=?2, updated_at=?3 WHERE id=?1",
            params![worker_id, space.as_str(), now_secs()],
        )?;
        Self::event(
            &tx,
            "worker_moved",
            &json!({"worker_id": worker_id, "from": from, "to": space.as_str()}),
        )?;
        tx.commit()?;
        Ok(json!({"ok": true, "worker_id": worker_id, "space_id": space.as_str()}))
    }

    /// Marks everything in the space as seen: the manager conversation and
    /// every finished result of its workers.
    pub fn mark_space_all_seen(&mut self, space: &SpaceId) -> StoreResult<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::require_space(&tx, space)?;
        tx.execute(
            "UPDATE spaces SET last_read_message_id=MAX(last_read_message_id,
                 (SELECT COALESCE(MAX(id), 0) FROM reception_messages WHERE space_id=?1))
             WHERE id=?1",
            [space.as_str()],
        )?;
        tx.execute(
            "UPDATE tasks SET seen_revision=revision
             WHERE seen_revision < revision AND status IN ('done','failed')
               AND COALESCE((SELECT w.space_id FROM workers w WHERE w.id=tasks.worker_id),
                            'space_default')=?1",
            [space.as_str()],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Space of a worker; `None` when there is no such worker.
    pub fn worker_space(&self, worker_id: &str) -> StoreResult<Option<SpaceId>> {
        Ok(self
            .conn
            .query_row(
                "SELECT space_id FROM workers WHERE id=?1",
                [worker_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .map(SpaceId::from_generated))
    }

    /// Space of a task: its worker's.
    pub fn task_space(&self, task_id: &str) -> StoreResult<Option<SpaceId>> {
        Ok(self
            .conn
            .query_row(
                // Same rule as the snapshot's task list.
                "SELECT COALESCE(w.space_id, 'space_default') FROM tasks t
                 LEFT JOIN workers w ON w.id=t.worker_id WHERE t.id=?1",
                [task_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .map(SpaceId::from_generated))
    }

    pub fn schedule_space(&self, schedule_id: &str) -> StoreResult<Option<SpaceId>> {
        Ok(self
            .conn
            .query_row(
                "SELECT space_id FROM schedules WHERE id=?1",
                [schedule_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .map(SpaceId::from_generated))
    }

    /// Space of a worker block (a sidecar): its worker's.
    pub fn block_space(&self, block_id: &str) -> StoreResult<Option<SpaceId>> {
        Ok(self
            .conn
            .query_row(
                "SELECT w.space_id FROM worker_blocks b JOIN workers w ON w.id=b.worker_id
                 WHERE b.id=?1",
                [block_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .map(SpaceId::from_generated))
    }

    /// Work sent to an archived space would wait unseen, so it is refused.
    fn archived_space_rejection<T>(name: &str) -> StoreResult<T> {
        rejected(
            "conflict",
            format!("space {name} is archived; run space-unarchive first"),
        )
    }

    /// Refuses new work for a worker whose space is archived.
    pub fn require_worker_space_active(&self, worker_id: &str) -> StoreResult<()> {
        let archived: Option<String> = self
            .conn
            .query_row(
                "SELECT s.name FROM workers w JOIN spaces s ON s.id = w.space_id
                 WHERE w.id=?1 AND s.archived=1",
                [worker_id],
                |r| r.get(0),
            )
            .optional()?;
        match archived {
            Some(name) => Self::archived_space_rejection(&name),
            None => Ok(()),
        }
    }

    fn require_space(conn: &Connection, space: &SpaceId) -> StoreResult<()> {
        let exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM spaces WHERE id=?1 AND archived=0)",
            [space.as_str()],
            |r| r.get(0),
        )?;
        if exists {
            Ok(())
        } else {
            rejected("not_found", "space not found")
        }
    }

    // ---- enqueue ----------------------------------------------------

    #[cfg(test)]
    pub fn enqueue(
        &mut self,
        title: &str,
        brief: &str,
        repo_path: Option<&str>,
        priority: i64,
        idempotency_key: Option<&str>,
        origin_request_id: Option<&str>,
    ) -> StoreResult<Value> {
        self.enqueue_request(EnqueueRequest::parse(UnvalidatedEnqueueRequest {
            title,
            brief,
            repo_path,
            priority,
            idempotency_key,
            origin_request_id,
            ..UnvalidatedEnqueueRequest::default()
        })?)
    }

    pub fn enqueue_request(&mut self, req: EnqueueRequest) -> StoreResult<Value> {
        self.enqueue_request_with_cmd(req, None, None, false)
    }

    /// Enqueue with an optional worker command override, stored in the
    /// same transaction so a deduplicated retry never changes the
    /// command of the task it returns.
    ///
    /// `space` places a new worker; without it a new worker goes to the
    /// default space. A follow-up stays in its worker's space, and naming
    /// another space for it is rejected: a manager must not reach into a
    /// space it cannot see.
    pub fn enqueue_request_with_cmd(
        &mut self,
        req: EnqueueRequest,
        worker_cmd: Option<&[String]>,
        space: Option<&SpaceId>,
        keep_worker: bool,
    ) -> StoreResult<Value> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = Self::enqueue_in(&tx, req, worker_cmd, space, keep_worker)?;
        tx.commit()?;
        Ok(result)
    }

    fn enqueue_in(
        tx: &rusqlite::Transaction<'_>,
        req: EnqueueRequest,
        worker_cmd: Option<&[String]>,
        space: Option<&SpaceId>,
        keep_worker: bool,
    ) -> StoreResult<Value> {
        let EnqueueRequest {
            title,
            brief,
            repo_path,
            priority,
            idempotency_key,
            origin_request_id,
            assignment,
            host,
        } = req;
        let title = title.as_str().to_owned();
        let brief = brief.as_str().to_owned();
        let priority = priority.get();
        let origin_request_id = origin_request_id.map(|id| id.as_str().to_owned());
        if let Some(key) = &idempotency_key {
            type Existing = (String, Option<String>, Option<String>, Option<String>);
            let existing: Option<Existing> = tx
                .query_row(
                    "SELECT t.id, t.worker_id, w.title, w.space_id FROM tasks t
                     LEFT JOIN workers w ON w.id=t.worker_id
                     WHERE t.idempotency_key = ?1",
                    [key],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()?;
            if let Some((id, existing_worker_id, existing_worker_name, existing_space)) = existing {
                return Ok(json!({
                    "task_id": id,
                    "worker_id": existing_worker_id,
                    "worker_name": existing_worker_name,
                    "space_id": existing_space,
                    "deduplicated": true,
                }));
            }
        }
        let seq: i64 = tx.query_row(
            "SELECT COALESCE(MAX(enqueue_seq), 0) + 1 FROM tasks",
            [],
            |r| r.get(0),
        )?;
        let id = new_id("task");
        let now = now_secs();
        let requested_worker_id = match &assignment {
            WorkerAssignment::ExistingWorker(worker_id) => Some(worker_id.as_str().to_owned()),
            WorkerAssignment::ContinuationOf(task_id) => {
                let found: Option<Option<String>> = tx
                    .query_row(
                        "SELECT worker_id FROM tasks WHERE id=?1",
                        [task_id.as_str()],
                        |r| r.get(0),
                    )
                    .optional()?;
                match found {
                    Some(Some(wid)) => Some(wid),
                    Some(None) => {
                        return rejected("invalid_argument", "continuation task has no worker");
                    }
                    None => return rejected("not_found", "continuation task not found"),
                }
            }
            WorkerAssignment::NewWorker { .. } => None,
        };
        let (worker_id, resolved_worker_name, worker_space) = if let Some(wid) = requested_worker_id
        {
            let existing: Option<(String, String, Option<String>)> = tx
                .query_row(
                    "SELECT w.title, w.space_id, s.name FROM workers w
                     LEFT JOIN spaces s ON s.id = w.space_id AND s.archived=1
                     WHERE w.id=?1",
                    [&wid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let Some((existing_name, worker_space, archived)) = existing else {
                return rejected("not_found", "worker not found");
            };
            if let Some(name) = archived {
                return Self::archived_space_rejection(&name);
            }
            if let Some(space) = space
                && space.as_str() != worker_space
            {
                // Reads as missing, as the daemon's own check says.
                return rejected("not_found", "worker not found");
            }
            tx.execute(
                "UPDATE workers SET updated_at=?2 WHERE id=?1",
                params![wid, now],
            )?;
            (wid, existing_name, worker_space)
        } else {
            let WorkerAssignment::NewWorker { requested_name } = &assignment else {
                unreachable!("existing and continuation assignments resolved above");
            };
            let worker_space = space.cloned().unwrap_or_else(SpaceId::default_space);
            Self::require_space(tx, &worker_space)?;
            let wid = new_id("worker");
            let session = new_uuid();
            let base_name = normalized_worker_name(requested_name.as_deref(), &title, &wid);
            let name = unique_worker_name(tx, &base_name, &wid)?;
            tx.execute(
                "INSERT INTO workers(id,title,repo_path,claude_session_id,host,rex_session_label,
                                     space_id,created_at,updated_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?8)",
                params![
                    wid,
                    name,
                    repo_path,
                    session,
                    host.as_deref().unwrap_or("local"),
                    rex_session_label(&wid),
                    worker_space.as_str(),
                    now
                ],
            )?;
            (wid, name, worker_space.as_str().to_owned())
        };
        tx.execute(
            "INSERT INTO tasks(id, title, brief, repo_path, priority, enqueue_seq, status,
                               idempotency_key, origin_request_id, worker_id, created_at, updated_at,
                               worker_cmd_json, keep_worker)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'queued', ?7, ?8, ?9, ?10, ?10, ?11, ?12)",
            params![
                id,
                title,
                brief,
                repo_path,
                priority,
                seq,
                idempotency_key,
                origin_request_id,
                worker_id,
                now,
                worker_cmd.map(|cmd| json!(cmd).to_string()), keep_worker
            ],
        )?;
        Self::event(
            tx,
            "task_enqueued",
            &json!({"task_id": id, "title": title, "priority": priority}),
        )?;

        Ok(json!({
            "task_id": id,
            "worker_id": worker_id,
            "worker_name": resolved_worker_name,
            "space_id": worker_space,
            "deduplicated": false,
        }))
    }

    // ---- dispatch ---------------------------------------------------

    /// Claim the next queued task if a slot is available. Selection,
    /// attempt creation, slot reservation and the pending spawn
    /// operation commit atomically.
    pub fn claim_next(&mut self) -> StoreResult<Option<Claim>> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let paused: Option<String> = tx
            .query_row("SELECT value FROM settings WHERE key='paused'", [], |r| {
                r.get(0)
            })
            .optional()?;
        let unknown: i64 = tx.query_row(
            "SELECT COUNT(*) FROM attempts WHERE state='unknown' AND slot_released_at IS NULL",
            [],
            |r| r.get(0),
        )?;
        let stored_limit = tx
            .query_row(
                "SELECT value FROM settings WHERE key='worker_limit'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        let worker_limit =
            WorkerLimitSetting::parse(stored_limit.as_deref()).effective(self.auto_limit);
        let reserved: i64 = tx.query_row(
            "SELECT COUNT(*) FROM attempts WHERE slot_released_at IS NULL",
            [],
            |r| r.get(0),
        )?;
        let scheduler = SchedulerState {
            paused: paused.as_deref() == Some("1"),
            reconcile_complete: unknown == 0,
            reserved_slots: u32::try_from(reserved).unwrap_or(u32::MAX),
            worker_limit,
        };
        if !scheduler.can_dispatch() {
            return Ok(None);
        }
        let host_limits: std::collections::HashMap<String, u32> = tx
            .query_row(
                "SELECT value FROM settings WHERE key='host_limits'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .and_then(|v| serde_json::from_str(&v).ok())
            .unwrap_or_default();
        // A task of an archived space waits until the space is back.
        let mut stmt = tx.prepare(concat!(
            "SELECT t.id, t.title, t.brief, t.repo_path, t.worker_id, w.claude_session_id,
                    t.worker_cmd_json, w.rex_session_label, COALESCE(w.host,'local'),
                    (SELECT COUNT(*) FROM attempts a JOIN tasks at ON at.id=a.task_id
                     JOIN workers aw ON aw.id=at.worker_id
                     WHERE a.slot_released_at IS NULL AND aw.host=w.host),
                    s.worker_cap,
                    ",
            space_slots_sql!(),
            "
             FROM tasks t LEFT JOIN workers w ON w.id = t.worker_id
             LEFT JOIN spaces s ON s.id = COALESCE(w.space_id, 'space_default')
             WHERE t.status='queued' AND COALESCE(s.archived, 0)=0
               AND NOT EXISTS (SELECT 1 FROM attempts a2 JOIN tasks t2 ON t2.id = a2.task_id
                               WHERE t2.worker_id = t.worker_id
                                 AND a2.slot_released_at IS NULL)
             ORDER BY t.priority DESC, t.enqueue_seq ASC",
        ))?;
        let candidates = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, String>(8)?,
                    r.get::<_, i64>(9)?,
                    r.get::<_, Option<i64>>(10)?,
                    r.get::<_, i64>(11)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        let Some((
            task_id,
            title,
            brief,
            repo_path,
            worker_id,
            claude_session_id,
            worker_cmd_json,
            rex_label,
            host,
            _host_reserved,
            _space_cap,
            _space_reserved,
        )) = candidates.into_iter().find(|candidate| {
            host_limits
                .get(&candidate.8)
                .is_none_or(|limit| candidate.9 < i64::from(*limit))
                && candidate.10.is_none_or(|cap| candidate.11 < cap)
        })
        else {
            return Ok(None);
        };
        let attempt_no: i64 = tx.query_row(
            "SELECT COALESCE(MAX(attempt_no), 0) + 1 FROM attempts WHERE task_id = ?1",
            [&task_id],
            |r| r.get(0),
        )?;
        let attempt_id = new_id("attempt");
        let operation_id = new_id("op");
        let capability = random_hex(32);
        let now = now_secs();
        tx.execute(
            "INSERT INTO attempts(id, task_id, attempt_no, state, capability_hash, started_at)
             VALUES (?1, ?2, ?3, 'preparing', ?4, ?5)",
            params![
                attempt_id,
                task_id,
                attempt_no,
                sha256_hex(capability.as_bytes()),
                now
            ],
        )?;
        tx.execute(
            "INSERT INTO operations(id, attempt_id, kind, state, created_at, updated_at)
             VALUES (?1, ?2, 'spawn_worker', 'pending', ?3, ?3)",
            params![operation_id, attempt_id, now],
        )?;
        tx.execute(
            "UPDATE tasks SET status='active', revision=revision+1, updated_at=?2 WHERE id=?1",
            params![task_id, now],
        )?;
        Self::event(
            &tx,
            "task_dispatched",
            &json!({"task_id": task_id, "attempt_id": attempt_id, "attempt_no": attempt_no}),
        )?;
        tx.commit()?;
        let rex_session_label = rex_label
            .unwrap_or_else(|| rex_session_label(worker_id.as_deref().unwrap_or(&task_id)));
        Ok(Some(Claim {
            task_id,
            title,
            brief,
            repo_path,
            attempt_id,
            attempt_no,
            operation_id,
            capability,
            worker_id: worker_id.unwrap_or_default(),
            claude_session_id: claude_session_id.unwrap_or_default(),
            worker_cmd: worker_cmd_json.and_then(|j| serde_json::from_str(&j).ok()),
            rex_session_label,
            host,
        }))
    }

    pub fn set_attempt_workspace(
        &mut self,
        attempt_id: &str,
        worktree_path: &str,
        branch: Option<&str>,
        base_commit: Option<&str>,
    ) -> StoreResult<()> {
        self.conn.execute(
            "UPDATE attempts SET worktree_path=?2, branch=?3, base_commit=?4 WHERE id=?1",
            params![attempt_id, worktree_path, branch, base_commit],
        )?;
        Ok(())
    }

    /// Spawn succeeded. Returns the task status so the caller can
    /// terminate immediately if a cancel raced with the spawn.
    pub fn confirm_spawn(
        &mut self,
        operation_id: &str,
        attempt_id: &str,
        handle: &str,
        rex_session_id: Option<&str>,
        rex_block_id: Option<&str>,
    ) -> StoreResult<String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now_secs();
        tx.execute(
            "UPDATE operations SET state='confirmed', updated_at=?2 WHERE id=?1 AND state='pending'",
            params![operation_id, now],
        )?;
        tx.execute(
            "UPDATE attempts SET state='running', backend_handle=?2 WHERE id=?1",
            params![attempt_id, handle],
        )?;
        let (status, worker_id): (String, Option<String>) = tx.query_row(
            "SELECT t.status, t.worker_id FROM tasks t JOIN attempts a ON a.task_id=t.id WHERE a.id=?1",
            [attempt_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if let Some(worker_id) = worker_id {
            let tail: String = attempt_id
                .chars()
                .filter(char::is_ascii_alphanumeric)
                .collect();
            let label = format!("agent-{}", &tail[tail.len().saturating_sub(10)..]);
            if handle.starts_with("rex:") {
                tx.execute(
                    "UPDATE workers SET rex_session_id=COALESCE(?2, rex_session_id),
                     rex_state='online', last_seen_at=?3, updated_at=?3 WHERE id=?1",
                    params![worker_id, rex_session_id, now],
                )?;
            }
            tx.execute(
                "INSERT INTO worker_blocks
                 (id, worker_id, kind, name, label, handle, state, attempt_id, rex_block_id, created_at, updated_at)
                 SELECT ?1,?2,'agent',?3,?4,?5,'open',?6,?8,?7,?7
                 WHERE NOT EXISTS (
                     SELECT 1 FROM worker_blocks WHERE attempt_id=?6 AND kind='agent'
                 )",
                params![
                    new_id("block"),
                    worker_id,
                    label,
                    label,
                    handle,
                    attempt_id,
                    now,
                    rex_block_id
                ],
            )?;
        }
        Self::event(
            &tx,
            "worker_started",
            &json!({"attempt_id": attempt_id, "handle": handle}),
        )?;
        tx.commit()?;
        Ok(status)
    }

    pub fn fail_spawn(
        &mut self,
        operation_id: &str,
        attempt_id: &str,
        reason: &str,
    ) -> StoreResult<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now_secs();
        tx.execute(
            "UPDATE operations SET state='failed', detail=?2, updated_at=?3 WHERE id=?1",
            params![operation_id, reason, now],
        )?;
        tx.execute(
            "UPDATE attempts SET state='exited', agent_state='exited', slot_released_at=?2, ended_at=?2, exit_reason=?3
             WHERE id=?1",
            params![attempt_id, now, reason],
        )?;
        tx.execute(
            "UPDATE tasks SET status=CASE status WHEN 'cancelling' THEN 'cancelled' ELSE 'failed' END,
                    revision=revision+1, updated_at=?2
             WHERE id=(SELECT task_id FROM attempts WHERE id=?1) AND status IN ('active','cancelling')",
            params![attempt_id, now],
        )?;
        Self::event(
            &tx,
            "worker_spawn_failed",
            &json!({"attempt_id": attempt_id, "reason": reason}),
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Observed worker exit. A task that never reported a result is
    /// failed, never silently done.
    pub fn worker_exited(&mut self, attempt_id: &str, exit_code: i32) -> StoreResult<()> {
        self.end_attempt(
            attempt_id,
            &format!("exit_code={exit_code}"),
            Some(exit_code),
        )
        .map(|_| ())
    }

    /// Releases the slot of an attempt that has ended, at most once.
    /// Returns whether this call released it.
    fn end_attempt(
        &mut self,
        attempt_id: &str,
        exit_reason: &str,
        exit_code: Option<i32>,
    ) -> StoreResult<bool> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now_secs();
        let changed = tx.execute(
            "UPDATE attempts SET state='exited', agent_state='exited', slot_released_at=?2, ended_at=?2,
                    exit_reason=?3
             WHERE id=?1 AND slot_released_at IS NULL",
            params![attempt_id, now, exit_reason],
        )?;
        if changed == 0 {
            return Ok(false); // already finalized
        }
        // Expire still-open inbox items for this attempt.
        tx.execute(
            "UPDATE inbox_items SET status='expired', revision=revision+1
             WHERE attempt_id=?1 AND status='open'",
            [attempt_id],
        )?;
        let task_id: String = tx.query_row(
            "SELECT task_id FROM attempts WHERE id=?1",
            [attempt_id],
            |r| r.get(0),
        )?;
        let status: String =
            tx.query_row("SELECT status FROM tasks WHERE id=?1", [&task_id], |r| {
                r.get(0)
            })?;
        let next = match status.as_str() {
            "active" => Some("failed"),
            "cancelling" => Some("cancelled"),
            _ => None, // done / needs_attention keep their state
        };
        if let Some(next) = next {
            tx.execute(
                "UPDATE tasks SET status=?2, revision=revision+1, updated_at=?3 WHERE id=?1",
                params![task_id, next, now],
            )?;
        }
        Self::event(
            &tx,
            "worker_exited",
            &json!({"attempt_id": attempt_id, "task_id": task_id, "exit_code": exit_code,
                   "exit_reason": exit_reason, "task_status": next.unwrap_or(&status)}),
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub fn running_attempts(&self) -> StoreResult<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, backend_handle FROM attempts
             WHERE state='running' AND backend_handle IS NOT NULL AND slot_released_at IS NULL",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    // ---- worker-facing ----------------------------------------------

    fn verify_capability(&self, attempt_id: &str, capability: &str) -> StoreResult<String> {
        let row = self
            .conn
            .query_row(
                "SELECT task_id, capability_hash FROM attempts WHERE id=?1 AND slot_released_at IS NULL",
                [attempt_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?;
        let Some((task_id, hash)) = row else {
            return rejected("unauthorized", "unknown or finished attempt");
        };
        if !ct_eq(&sha256_hex(capability.as_bytes()), &hash) {
            return rejected("unauthorized", "bad capability");
        }
        Ok(task_id)
    }

    pub fn progress(
        &mut self,
        attempt_id: &str,
        capability: &str,
        agent_state: &str,
    ) -> StoreResult<Value> {
        self.verify_capability(attempt_id, capability)?;
        if !matches!(
            agent_state,
            "busy" | "idle" | "waiting_permission" | "waiting_question" | "unknown"
        ) {
            return rejected("invalid_argument", "bad agent_state");
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE attempts SET agent_state=?2 WHERE id=?1",
            params![attempt_id, agent_state],
        )?;
        if agent_state == "busy" {
            tx.execute("UPDATE inbox_items SET resumed_at=?2 WHERE attempt_id=?1 AND received_at IS NOT NULL AND resumed_at IS NULL",params![attempt_id,now_secs()])?;
        }
        tx.commit()?;
        Ok(json!({"ok": true}))
    }

    pub fn ask_human(
        &mut self,
        attempt_id: Option<&str>,
        capability: Option<&str>,
        kind: &str,
        payload: &Value,
        dedupe_key: Option<&str>,
    ) -> StoreResult<Value> {
        self.ask_human_in(None, attempt_id, capability, kind, payload, dedupe_key)
    }

    /// `space` places a reception question (one with no attempt); without
    /// it the question goes to the default space. A worker's question
    /// belongs to its worker's space and ignores `space`.
    pub fn ask_human_in(
        &mut self,
        space: Option<&SpaceId>,
        attempt_id: Option<&str>,
        capability: Option<&str>,
        kind: &str,
        payload: &Value,
        dedupe_key: Option<&str>,
    ) -> StoreResult<Value> {
        if !matches!(kind, "permission" | "question" | "reception_question") {
            return rejected("invalid_argument", "bad kind");
        }
        if let Some(details) = payload.get("explanation") {
            if kind == "permission" {
                return rejected(
                    "invalid_argument",
                    "permission cards use the original request",
                );
            }
            let details: ryugu_core::Explanation = serde_json::from_value(details.clone())
                .map_err(|_| {
                    StoreError::Rejected("invalid_argument", "invalid explanation".into())
                })?;
            details.validate()?;
        }
        if let Some(choices) = payload.get("choices") {
            if kind == "permission" {
                return rejected("invalid_argument", "permissions use allow and deny");
            }
            let choices: Vec<ryugu_core::Alternative> = serde_json::from_value(choices.clone())
                .map_err(|_| {
                    StoreError::Rejected("invalid_argument", "invalid question choices".into())
                })?;
            ryugu_core::Alternative::validate_all(&choices)?;
        }
        // Structured-card contract (HARNESS.md): these fields are
        // required so a human can decide without extra context.
        for field in [
            "summary",
            "decision_needed",
            "background",
            "impact",
            "recommendation",
        ] {
            match payload.get(field).and_then(|v| v.as_str()) {
                Some(s) if !s.trim().is_empty() => {}
                _ => {
                    return rejected(
                        "invalid_argument",
                        format!("payload.{field} is required (structured card)"),
                    );
                }
            }
        }
        let task_id = match (attempt_id, capability) {
            (Some(a), Some(c)) => Some(self.verify_capability(a, c)?),
            (None, None) => None, // reception question; auth checked by caller
            _ => return rejected("unauthorized", "attempt_id and capability must pair"),
        };
        self.open_inbox_item(
            space,
            task_id.as_deref(),
            attempt_id,
            kind,
            payload,
            dedupe_key,
        )
    }

    pub fn add_worker_todo(
        &mut self,
        attempt: &str,
        capability: &str,
        title: &str,
    ) -> StoreResult<Value> {
        let task = self.verify_capability(attempt, capability)?;
        let Some(space) = self.task_space(&task)? else {
            return rejected("not_found", "worker task not found");
        };
        self.add_todo(&space, title, None)
    }

    fn validate_todo_payload(payload: &Value) -> StoreResult<()> {
        for key in ["body", "priority", "state"] {
            if let Some(v) = payload.get(key) {
                let Some(s) = v.as_str() else {
                    return rejected("invalid_argument", format!("{key} must be a string"));
                };
                match key {
                    "body" if s.len() > 16 * 1024 => {
                        return rejected("invalid_argument", "body exceeds 16 KiB limit");
                    }
                    "priority" if !["A", "B", "C"].contains(&s) => {
                        return rejected("invalid_argument", "priority must be A, B, or C");
                    }
                    "state" if !["todo", "waiting"].contains(&s) => {
                        return rejected("invalid_argument", "state must be todo or waiting");
                    }
                    _ => {}
                }
            }
        }
        Self::validate_string_list(payload, "links", 2 * 1024)?;
        Self::validate_string_list(payload, "external_ids", 512)?;
        if let Some(waiting) = payload.get("waiting_on") {
            let text = |key: &str| waiting.get(key).map(|v| v.as_str().unwrap_or(""));
            let known = waiting.as_object().is_some_and(|map| {
                map.keys()
                    .all(|key| ["external_id", "last_seen", "since"].contains(&key.as_str()))
            });
            let valid = |id: &str| !id.is_empty() && id.trim() == id && id.len() <= 512;
            if !known
                || !text("external_id").is_some_and(valid)
                || !text("last_seen").is_none_or(valid)
                || !text("since").is_none_or(valid)
            {
                return rejected(
                    "invalid_argument",
                    "waiting_on needs external_id and may have last_seen, each a string up to 512 bytes",
                );
            }
        }
        // IDs are compared byte for byte, so stray whitespace or a
        // repeated entry would defeat the one-open-TODO rule.
        let ids = payload["external_ids"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        for (index, id) in ids.iter().enumerate() {
            let id = id.as_str().unwrap_or_default();
            if id.is_empty() || id.trim() != id || ids[..index].iter().any(|seen| seen == id) {
                return rejected(
                    "invalid_argument",
                    "external_ids entries must be distinct, non-empty, and without surrounding whitespace",
                );
            }
        }
        Ok(())
    }

    /// Completes a `waiting_on` the caller just set. Without a known
    /// last message, everything already in the thread would look like a
    /// reply, so the position is kept from the same thread's previous
    /// wait or, failing that, the wait is dated from now. Waiting on a
    /// thread also means the TODO is waiting unless the caller said
    /// otherwise.
    fn start_waiting(payload: &mut Value, before: Option<&Value>, state_given: bool) {
        let Some(waiting) = payload.get_mut("waiting_on").and_then(Value::as_object_mut) else {
            return;
        };
        if !waiting.contains_key("last_seen") {
            let earlier = before.filter(|old| old["external_id"] == waiting["external_id"]);
            if let Some(seen) = earlier.and_then(|old| old.get("last_seen")) {
                waiting.insert("last_seen".into(), seen.clone());
            } else {
                let since = earlier
                    .and_then(|old| old.get("since").cloned())
                    .or_else(|| format_local_minute(now_secs()).map(Value::from));
                waiting.insert("since".into(), since.unwrap_or(Value::Null));
            }
        }
        if !state_given {
            payload["state"] = json!("waiting");
        }
    }

    /// The reply to a waiting TODO is found by external ID, so the
    /// thread it waits on is always one of its IDs.
    fn adopt_waiting_id(payload: &mut Value) {
        let Some(id) = payload["waiting_on"]["external_id"]
            .as_str()
            .map(str::to_owned)
        else {
            return;
        };
        match payload["external_ids"].as_array_mut() {
            Some(ids) if ids.iter().any(|known| known == id.as_str()) => {}
            Some(ids) => ids.push(json!(id)),
            None => payload["external_ids"] = json!([id]),
        }
    }

    fn validate_string_list(payload: &Value, key: &str, max_bytes: usize) -> StoreResult<()> {
        let Some(v) = payload.get(key) else {
            return Ok(());
        };
        let Some(arr) = v.as_array() else {
            return rejected("invalid_argument", format!("{key} must be an array"));
        };
        if arr.len() > 16 {
            return rejected(
                "invalid_argument",
                format!("{key} accepts at most 16 entries"),
            );
        }
        if arr
            .iter()
            .any(|entry| entry.as_str().is_none_or(|s| s.len() > max_bytes))
        {
            return rejected(
                "invalid_argument",
                format!("{key} entries must be strings up to {max_bytes} bytes"),
            );
        }
        Ok(())
    }

    /// An external item maps to at most one open TODO per space, so
    /// collection can match by ID instead of creating duplicates.
    fn require_free_external_ids(
        conn: &rusqlite::Connection,
        space: &SpaceId,
        payload: &Value,
        except: Option<&str>,
    ) -> StoreResult<()> {
        let Some(ids) = payload.get("external_ids") else {
            return Ok(());
        };
        let taken: Option<(String, String)> = conn
            .query_row(
                "SELECT e.value, i.request_id
                 FROM inbox_items i, json_each(i.payload_json, '$.external_ids') e
                 WHERE i.kind='todo' AND i.status='open' AND i.space_id=?1
                   AND i.request_id IS NOT ?2
                   AND e.value IN (SELECT value FROM json_each(?3))
                 LIMIT 1",
                params![space.as_str(), except, ids.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match taken {
            Some((id, request_id)) => rejected(
                "conflict",
                format!("external id {id} already belongs to open TODO {request_id}"),
            ),
            None => Ok(()),
        }
    }

    pub fn add_todo(
        &mut self,
        space: &SpaceId,
        title: &str,
        extra: Option<&Value>,
    ) -> StoreResult<Value> {
        let title = title.trim();
        if title.is_empty() {
            return rejected("invalid_argument", "TODO title is required");
        }
        let mut payload = json!({"summary": title});
        if let Some(extra) = extra {
            let Some(map) = extra.as_object() else {
                return rejected("invalid_argument", "extra must be a JSON object");
            };
            for key in map.keys() {
                if !TODO_FIELDS.contains(&key.as_str()) {
                    return rejected("invalid_argument", format!("unknown field: {key}"));
                }
            }
            for key in TODO_FIELDS {
                if let Some(v) = map.get(key)
                    && !v.is_null()
                {
                    payload[key] = v.clone();
                }
            }
        }
        let state_given = payload.get("state").is_some();
        Self::start_waiting(&mut payload, None, state_given);
        Self::adopt_waiting_id(&mut payload);
        Self::validate_todo_payload(&payload)?;
        // Outside the insert's transaction: the store is the only
        // connection and is held by `&mut self` across both calls.
        Self::require_free_external_ids(&self.conn, space, &payload, None)?;
        self.open_inbox_item(Some(space), None, None, "todo", &payload, None)
    }

    /// `fields` may set or clear (null) any of `TODO_FIELDS`, set `title`,
    /// or append to the body with `append_body`.
    pub fn update_todo(
        &mut self,
        space: &SpaceId,
        request_id: &str,
        expected_revision: i64,
        fields: &Value,
        actor: &str,
    ) -> StoreResult<Value> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::require_space(&tx, space)?;

        let row = tx
            .query_row(
                "SELECT payload_json, revision, status FROM inbox_items
                 WHERE request_id=?1 AND kind='todo' AND space_id=?2",
                params![request_id, space.as_str()],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?;

        let Some((payload_json, revision, status)) = row else {
            return rejected("not_found", "TODO not found in this space");
        };
        if status != "open" {
            return rejected("conflict", format!("TODO already {status}"));
        }
        if revision != expected_revision {
            return rejected(
                "stale_revision",
                format!("revision {expected_revision} != current {revision}; reload"),
            );
        }

        let Ok(Value::Object(mut payload)) = serde_json::from_str::<Value>(&payload_json) else {
            return rejected("invalid_state", "corrupt payload");
        };
        let Some(obj) = fields.as_object() else {
            return rejected("invalid_argument", "fields must be a JSON object");
        };
        if obj.is_empty() {
            return rejected("invalid_argument", "no fields to update");
        }
        if obj.contains_key("body") && obj.contains_key("append_body") {
            return rejected(
                "invalid_argument",
                "body and append_body cannot be used together",
            );
        }

        let mut previous = serde_json::Map::new();
        for (key, value) in obj {
            let (stored_key, new_value) = match key.as_str() {
                "title" => match value.as_str().map(str::trim) {
                    Some(title) if !title.is_empty() => ("summary", json!(title)),
                    _ => return rejected("invalid_argument", "TODO title is required"),
                },
                "append_body" => match value.as_str().map(str::trim) {
                    Some(text) if !text.is_empty() => {
                        let body = match payload.get("body").and_then(Value::as_str) {
                            Some(body) if !body.is_empty() => format!("{body}\n\n{text}"),
                            _ => text.to_owned(),
                        };
                        ("body", json!(body))
                    }
                    _ => return rejected("invalid_argument", "append_body requires text"),
                },
                key if TODO_FIELDS.contains(&key) => (key, value.clone()),
                _ => return rejected("invalid_argument", format!("unknown field: {key}")),
            };
            let old = if new_value.is_null() {
                payload.remove(stored_key)
            } else {
                payload.insert(stored_key.to_owned(), new_value)
            };
            previous.insert(key.clone(), old.unwrap_or(Value::Null));
        }

        let mut payload = Value::Object(payload);
        if obj
            .get("waiting_on")
            .is_some_and(|waiting| !waiting.is_null())
        {
            let before = payload.get("state").cloned();
            Self::start_waiting(
                &mut payload,
                previous.get("waiting_on"),
                obj.contains_key("state"),
            );
            if !obj.contains_key("state") && before.as_ref() != payload.get("state") {
                previous.insert("state".into(), before.unwrap_or(Value::Null));
            }
        }
        Self::adopt_waiting_id(&mut payload);
        Self::validate_todo_payload(&payload)?;
        if obj.contains_key("external_ids") || obj.contains_key("waiting_on") {
            Self::require_free_external_ids(&tx, space, &payload, Some(request_id))?;
        }

        let changed = tx.execute(
            "UPDATE inbox_items SET payload_json=?2, revision=revision+1
             WHERE request_id=?1 AND revision=?3 AND status='open' AND kind='todo'",
            params![request_id, payload.to_string(), expected_revision],
        )?;
        if changed == 0 {
            return rejected("conflict", "TODO was updated concurrently");
        }

        // `previous` is the only record of what a field held before the
        // change: there is no undo, so the operator restores by hand.
        Self::event(
            &tx,
            "todo_updated",
            &json!({
                "request_id": request_id,
                "actor": actor,
                "title": payload["summary"],
                "from_revision": expected_revision,
                "to_revision": expected_revision + 1,
                "previous": previous,
            }),
        )?;
        tx.commit()?;
        Ok(json!({"ok": true, "revision": expected_revision + 1}))
    }

    /// TODOs as Chief sees them: every open one, and those closed in
    /// the last day so a reopen request can name its target. Chief
    /// gets only the head of each body, which is why it may append to
    /// a body but never replace one.
    /// The newest 100, each cut to a head, because the whole Chief input
    /// travels as one command argument with a fixed size limit.
    pub fn chief_todos(&self, space: &SpaceId) -> StoreResult<Vec<Value>> {
        let mut stmt = self.conn.prepare(
            "SELECT request_id, revision, status, payload_json, answer_json,
                    CASE WHEN remind_at>unixepoch() THEN remind_at END
             FROM inbox_items
             WHERE kind='todo' AND space_id=?1
               AND (status='open' OR (status='answered' AND answered_at>unixepoch()-86400))
             ORDER BY status='open' DESC, created_at DESC, rowid DESC LIMIT 100",
        )?;
        let todos = stmt
            .query_map([space.as_str()], |r| {
                let payload: Value =
                    serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or_default();
                let outcome = r
                    .get::<_, Option<String>>(4)?
                    .and_then(|answer| serde_json::from_str::<Value>(&answer).ok())
                    .and_then(|answer| todo_outcome(&answer));
                let head = |text: &Value, chars: usize| {
                    let text = text.as_str().unwrap_or("");
                    match text.char_indices().nth(chars) {
                        Some((end, _)) => format!("{}…", &text[..end]),
                        None => text.to_owned(),
                    }
                };
                let status: String = r.get(2)?;
                let links = payload["links"]
                    .as_array()
                    .map(|links| links.iter().take(CHIEF_TODO_LINKS).collect::<Vec<_>>());
                Ok(json!({
                    "todo_id": r.get::<_, String>(0)?,
                    "revision": r.get::<_, i64>(1)?,
                    "status": if status == "open" { "open" } else { outcome.unwrap_or("closed") },
                    "title": head(&payload["summary"], 200),
                    "priority": payload["priority"],
                    "state": payload["state"],
                    "body_head": head(&payload["body"], 240),
                    "waiting_on": payload["waiting_on"],
                    "links": links,
                    "task_ids": payload["task_ids"],
                    "snoozed_until": r.get::<_, Option<i64>>(5)?.and_then(format_local_minute),
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(todos)
    }

    pub fn require_todo(&self, space: &SpaceId, request_id: &str) -> StoreResult<()> {
        match self.todo_status(space, request_id)? {
            Some(_) => Ok(()),
            None => rejected("not_found", "TODO not found in this space"),
        }
    }

    pub fn require_open_todo(&self, space: &SpaceId, request_id: &str) -> StoreResult<()> {
        match self.todo_status(space, request_id)?.as_deref() {
            Some("open") => Ok(()),
            Some(_) => rejected("conflict", "TODO is closed"),
            None => rejected("not_found", "TODO not found in this space"),
        }
    }

    fn todo_status(&self, space: &SpaceId, request_id: &str) -> StoreResult<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT status FROM inbox_items
                 WHERE request_id=?1 AND kind='todo' AND space_id=?2",
                params![request_id, space.as_str()],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Records that a task was requested for an open TODO. The revision
    /// stays: the link is bookkeeping, and bumping it would reject an
    /// edit the operator or Chief based on the content they read.
    pub fn link_todo_task(
        &mut self,
        space: &SpaceId,
        request_id: &str,
        task_id: &str,
    ) -> StoreResult<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE inbox_items
             SET payload_json=json_set(payload_json, '$.task_ids',
                 json_insert(COALESCE(json_extract(payload_json, '$.task_ids'), json_array()),
                             '$[#]', ?3))
             WHERE request_id=?1 AND kind='todo' AND space_id=?2 AND status='open'
               AND COALESCE(json_array_length(payload_json, '$.task_ids'), 0)<32
               AND NOT EXISTS(SELECT 1 FROM json_each(payload_json, '$.task_ids') WHERE value=?3)",
            params![request_id, space.as_str(), task_id],
        )?;
        if changed != 1 {
            return rejected(
                "conflict",
                "TODO is closed, already linked to this task, or linked to 32 tasks",
            );
        }
        Self::event(
            &tx,
            "todo_task_linked",
            &json!({"request_id": request_id, "task_id": task_id}),
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Returns a done or canceled TODO to `open`. The answer stays in
    /// `decisions` as history.
    pub fn reopen_todo(
        &mut self,
        space: &SpaceId,
        request_id: &str,
        expected_revision: i64,
        actor: &str,
    ) -> StoreResult<Value> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::require_space(&tx, space)?;
        let row = tx
            .query_row(
                "SELECT payload_json, revision, status FROM inbox_items
                 WHERE request_id=?1 AND kind='todo' AND space_id=?2",
                params![request_id, space.as_str()],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((payload_json, revision, status)) = row else {
            return rejected("not_found", "TODO not found in this space");
        };
        if status != "answered" {
            return rejected("conflict", format!("TODO is {status}, not closed"));
        }
        if revision != expected_revision {
            return rejected(
                "stale_revision",
                format!("revision {expected_revision} != current {revision}; reload"),
            );
        }
        let Ok(mut payload) = serde_json::from_str::<Value>(&payload_json) else {
            return rejected("invalid_state", "corrupt payload");
        };
        Self::require_free_external_ids(&tx, space, &payload, Some(request_id))?;
        // The activity that made the operator reopen it moves into the
        // detail, and is remembered so collection does not flag it again.
        if let Some(Value::String(activity)) = payload
            .as_object_mut()
            .and_then(|map| map.remove("reopen_candidate"))
        {
            let body = payload["body"].as_str().unwrap_or("");
            if !activity.is_empty() && body.len() + activity.len() + 2 <= 16 * 1024 {
                payload["body"] = if body.is_empty() {
                    json!(activity)
                } else {
                    json!(format!("{body}\n\n{activity}"))
                };
            }
            payload["reopen_seen"] = json!(activity);
        }
        let changed = tx.execute(
            "UPDATE inbox_items SET status='open', answer_json=NULL, answered_at=NULL,
                    remind_at=NULL, revision=revision+1, payload_json=?3
             WHERE request_id=?1 AND revision=?2 AND status='answered' AND kind='todo'",
            params![request_id, expected_revision, payload.to_string()],
        )?;
        if changed != 1 {
            return rejected("conflict", "TODO was updated concurrently");
        }
        Self::event(
            &tx,
            "todo_reopened",
            &json!({
                "request_id": request_id,
                "actor": actor,
                "title": payload["summary"],
                "from_revision": expected_revision,
                "to_revision": expected_revision + 1,
            }),
        )?;
        tx.commit()?;
        Ok(json!({"ok": true, "revision": expected_revision + 1}))
    }

    fn open_inbox_item(
        &mut self,
        space: Option<&SpaceId>,
        task_id: Option<&str>,
        attempt_id: Option<&str>,
        kind: &str,
        payload: &Value,
        dedupe_key: Option<&str>,
    ) -> StoreResult<Value> {
        let item_space = match task_id {
            Some(_) => None,
            None => Some(space.cloned().unwrap_or_else(SpaceId::default_space)),
        };
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(space) = &item_space {
            Self::require_space(&tx, space)?;
        }
        if let Some(key) = dedupe_key {
            // The caller may not have seen the first call's reply. A worker's
            // question that was answered since still has an answer to pick up,
            // and one that was closed without an answer stays closed.
            let existing: Option<String> = tx
                .query_row(
                    "SELECT request_id FROM inbox_items WHERE dedupe_key=?1
                     AND attempt_id IS ?2 AND space_id IS ?3 AND kind=?4
                     AND (status='open' OR (kind='question'
                          AND attempt_id IS NOT NULL AND (status='expired'
                          OR (status='answered' AND received_at IS NULL))))
                     ORDER BY status='open' DESC, created_at DESC LIMIT 1",
                    params![
                        key,
                        attempt_id,
                        item_space.as_ref().map(SpaceId::as_str),
                        kind
                    ],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(id) = existing {
                return Ok(json!({"request_id": id, "deduplicated": true}));
            }
        }
        let request_id = Self::insert_inbox_item(
            &tx,
            item_space.as_ref(),
            task_id,
            attempt_id,
            kind,
            payload,
            dedupe_key,
        )?;
        tx.commit()?;
        Ok(json!({"request_id": request_id, "deduplicated": false}))
    }

    fn insert_inbox_item(
        tx: &rusqlite::Transaction,
        space: Option<&SpaceId>,
        task_id: Option<&str>,
        attempt_id: Option<&str>,
        kind: &str,
        payload: &Value,
        dedupe_key: Option<&str>,
    ) -> StoreResult<String> {
        let request_id = new_id("req");
        let now = now_secs();
        tx.execute(
            "INSERT INTO inbox_items(request_id, task_id, attempt_id, kind, payload_json,
                                     dedupe_key, created_at, space_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                request_id,
                task_id,
                attempt_id,
                kind,
                payload.to_string(),
                dedupe_key,
                now,
                space.map(SpaceId::as_str)
            ],
        )?;
        if let Some(a) = attempt_id {
            let state = if kind == "permission" {
                "waiting_permission"
            } else {
                "waiting_question"
            };
            tx.execute(
                "UPDATE attempts SET agent_state=?2 WHERE id=?1",
                params![a, state],
            )?;
        }
        Self::event(
            tx,
            "inbox_opened",
            &json!({
                "request_id": request_id,
                "task_id": task_id,
                "kind": kind,
                "title": payload.get("summary"),
            }),
        )?;
        Ok(request_id)
    }

    /// Adds the TODOs of a report. One sent again brings them along again, maybe
    /// after the worker moved to another space or the operator closed them.
    fn add_reported_todos(
        tx: &rusqlite::Transaction,
        space: &SpaceId,
        attempt_id: &str,
        titles: &[String],
    ) -> StoreResult<()> {
        for title in titles {
            let title = title.trim();
            let key = format!("{attempt_id}:{title}");
            let known: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM inbox_items WHERE kind='todo' AND dedupe_key=?1)",
                [&key],
                |r| r.get(0),
            )?;
            if !known {
                let payload = json!({"summary": title});
                Self::insert_inbox_item(tx, Some(space), None, None, "todo", &payload, Some(&key))?;
            }
        }
        Ok(())
    }

    pub fn inbox_answer(&self, request_id: &str) -> StoreResult<Value> {
        let row = self
            .conn
            .query_row(
                "SELECT status, answer_json, revision FROM inbox_items WHERE request_id=?1",
                [request_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((status, answer, revision)) = row else {
            return rejected("not_found", "unknown request_id");
        };
        Ok(json!({
            "status": status,
            "revision": revision,
            "answer": answer.and_then(|a| serde_json::from_str::<Value>(&a).ok()),
        }))
    }

    /// Answer lookup with ownership check: a worker may only read
    /// answers for its own attempt's requests.
    pub fn inbox_answer_authorized(
        &self,
        request_id: &str,
        attempt_id: Option<&str>,
        capability: Option<&str>,
    ) -> StoreResult<Value> {
        let owner: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT attempt_id FROM inbox_items WHERE request_id=?1",
                [request_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(owner) = owner else {
            return rejected("not_found", "unknown request_id");
        };
        match (owner, attempt_id, capability) {
            (Some(owner_attempt), Some(a), Some(c)) => {
                if owner_attempt != a {
                    return rejected("unauthorized", "request belongs to another attempt");
                }
                // Capability check without the slot-release condition:
                // the answer may be read just after exit/expiry.
                let hash: Option<String> = self
                    .conn
                    .query_row(
                        "SELECT capability_hash FROM attempts WHERE id=?1",
                        [a],
                        |r| r.get(0),
                    )
                    .optional()?;
                match hash {
                    Some(h) if ct_eq(&sha256_hex(c.as_bytes()), &h) => {}
                    _ => return rejected("unauthorized", "bad capability"),
                }
            }
            (None, None, None) => {} // reception question
            _ => return rejected("unauthorized", "request belongs to another attempt"),
        }
        self.inbox_answer(request_id)
    }

    /// Expire a request whose wait the worker side reports as lapsed
    /// (timeout, auto-denial, cancellation): the wait ended without an
    /// answer, so the card must not stay open for a waiter that no longer
    /// exists. Only a permission card lapses this way; a question or TODO
    /// keeps the attempt-end expiry that already covers it. Ownership is
    /// verified exactly as when reading an answer, so another attempt's
    /// card is never touched, an already answered or expired card is left
    /// alone (a late answer stays invalid), and cards carrying a dedupe key
    /// can be shared by concurrent waiters, so they are never expired here.
    /// The reason is recorded in the history event and the attempt's
    /// waiting state is recomputed from its remaining open cards. Returns
    /// whether the card expired.
    pub fn expire_abandoned_wait(
        &mut self,
        request_id: &str,
        attempt_id: &str,
        capability: &str,
        reason: &str,
        detail: Option<&str>,
    ) -> StoreResult<bool> {
        let row: Option<(Option<String>, String)> = self
            .conn
            .query_row(
                "SELECT attempt_id, kind FROM inbox_items WHERE request_id=?1",
                [request_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((owner, kind)) = row else {
            return rejected("not_found", "unknown request_id");
        };
        if owner.as_deref() != Some(attempt_id) {
            return rejected("unauthorized", "request belongs to another attempt");
        }
        // Capability check without the slot-release condition, as when
        // reading an answer: the waiter may lapse just as its attempt ends.
        let hash: Option<String> = self
            .conn
            .query_row(
                "SELECT capability_hash FROM attempts WHERE id=?1",
                [attempt_id],
                |r| r.get(0),
            )
            .optional()?;
        match hash {
            Some(h) if ct_eq(&sha256_hex(capability.as_bytes()), &h) => {}
            _ => return rejected("unauthorized", "bad capability"),
        }
        if kind != "permission" {
            return Ok(false);
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE inbox_items SET status='expired', revision=revision+1
             WHERE request_id=?1 AND attempt_id=?2 AND status='open' AND dedupe_key IS NULL
               AND kind='permission'",
            params![request_id, attempt_id],
        )?;
        if changed == 1 {
            // Recompute the waiting state from the attempt's remaining open
            // cards: another card still waited on keeps the attempt waiting.
            let (permissions, questions): (i64, i64) = tx.query_row(
                "SELECT
                     COALESCE(SUM(kind='permission'), 0),
                     COALESCE(SUM(kind='question'), 0)
                 FROM inbox_items WHERE attempt_id=?1 AND status='open'",
                [attempt_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let state = if permissions > 0 {
                "waiting_permission"
            } else if questions > 0 {
                "waiting_question"
            } else {
                "busy"
            };
            tx.execute(
                "UPDATE attempts SET agent_state=?2 WHERE id=?1 AND slot_released_at IS NULL",
                params![attempt_id, state],
            )?;
            Self::event(
                &tx,
                "inbox_wait_lost",
                &json!({
                    "request_id": request_id,
                    "attempt_id": attempt_id,
                    "reason": reason.chars().take(64).collect::<String>(),
                    "detail": detail.map(|d| d.chars().take(500).collect::<String>()),
                }),
            )?;
        }
        tx.commit()?;
        Ok(changed == 1)
    }

    pub fn mark_operation_unknown(&mut self, operation_id: &str, detail: &str) -> StoreResult<()> {
        self.conn.execute(
            "UPDATE operations SET state='unknown', detail=?2, updated_at=?3
             WHERE id=?1 AND state='pending'",
            params![operation_id, detail, now_secs()],
        )?;
        Ok(())
    }

    /// `result.todos`, titles for the operator's TODO list, is added with the
    /// report and not kept as a part of it.
    pub fn report_result(
        &mut self,
        attempt_id: &str,
        capability: &str,
        result: &Value,
    ) -> StoreResult<Value> {
        let task_id = self.verify_capability(attempt_id, capability)?;
        if let Some(value) = result.get("preview") {
            let steps: Vec<ryugu_core::PreviewStep> = serde_json::from_value(value.clone())
                .map_err(|_| {
                    StoreError::Rejected("invalid_argument", "invalid result preview".into())
                })?;
            ryugu_core::PreviewStep::validate(&steps)?;
        }
        {
            let field = "summary";
            match result.get(field).and_then(|v| v.as_str()) {
                Some(s) if !s.trim().is_empty() => {}
                _ => return rejected("invalid_argument", format!("result.{field} is required")),
            }
        }
        let mut result = result.clone();
        let todos: Vec<String> = result
            .as_object_mut()
            .and_then(|fields| fields.remove("todos"))
            .map_or(Ok(Vec::new()), serde_json::from_value)
            .map_err(|_| {
                let why = "result.todos must be an array of strings";
                StoreError::Rejected("invalid_argument", why.into())
            })?;
        if todos.iter().any(|title| title.trim().is_empty()) {
            return rejected("invalid_argument", "a TODO needs a title");
        }
        let space = self
            .task_space(&task_id)?
            .unwrap_or_else(SpaceId::default_space);
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now_secs();
        let (status, stored): (String, Option<String>) = tx.query_row(
            "SELECT status, result_json FROM tasks WHERE id=?1",
            [&task_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let cur = TaskStatus::from_db_str(&status).unwrap_or(TaskStatus::NeedsAttention);
        // The worker did not see the reply to this very report.
        if cur == TaskStatus::Done
            && stored.is_some_and(|stored| {
                serde_json::from_str::<Value>(&stored).is_ok_and(|stored| stored == result)
            })
        {
            Self::add_reported_todos(&tx, &space, attempt_id, &todos)?;
            tx.commit()?;
            return Ok(json!({"ok": true, "task_id": task_id, "repeated": true}));
        }
        if !cur.can_transition_to(TaskStatus::Done) {
            return rejected(
                "conflict",
                format!("task in state {status} cannot accept a result"),
            );
        }
        tx.execute(
            "UPDATE tasks SET status='done', result_json=?2, revision=revision+1, updated_at=?3
             WHERE id=?1",
            params![task_id, result.to_string(), now],
        )?;
        tx.execute(
            "UPDATE inbox_items SET status='expired', revision=revision+1
             WHERE attempt_id=?1 AND status='open'",
            [attempt_id],
        )?;
        Self::add_reported_todos(&tx, &space, attempt_id, &todos)?;
        // A clean collection run has nothing to review: what it found is
        // already on the TODO list. One that reports open issues (a
        // source it could not read) or never handed candidates over
        // stays visible like any result. Workers are told to write
        // "none" for a field that does not apply.
        let clean = result
            .get("open_issues")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_none_or(|issues| issues.is_empty() || issues.eq_ignore_ascii_case("none"));
        let submitted: bool = tx.query_row(
            "SELECT candidates_submitted FROM attempts WHERE id=?1",
            [attempt_id],
            |r| r.get(0),
        )?;
        if clean && submitted && Self::is_collection_task(&tx, &task_id)? {
            tx.execute(
                "UPDATE tasks SET archived=1, seen_revision=revision WHERE id=?1",
                [&task_id],
            )?;
        }
        Self::event(
            &tx,
            "task_done",
            &json!({"task_id": task_id, "attempt_id": attempt_id}),
        )?;
        tx.commit()?;
        Ok(json!({"ok": true, "task_id": task_id}))
    }

    pub fn digest_input(&self, attempt: &str) -> StoreResult<Option<Value>> {
        Ok(self.conn.query_row(
            "SELECT t.title,json_extract(t.result_json,'$.summary'),json_extract(t.result_json,'$.open_issues')
             FROM attempts a JOIN tasks t ON t.id=a.task_id
             WHERE a.id=?1 AND t.status='done' AND t.archived=0
             AND NOT EXISTS(SELECT 1 FROM attempts b WHERE b.task_id=t.id AND b.attempt_no>a.attempt_no)",
            [attempt], |r|Ok(json!({"title":r.get::<_,String>(0)?,"summary":r.get::<_,String>(1)?,"issues":r.get::<_,Option<String>>(2)?}))).optional()?)
    }

    /// Task context for the daemon-enqueued PR review: the original
    /// intent, where the author ran, and its space.
    pub fn attempt_task_context(&self, attempt: &str) -> StoreResult<Option<Value>> {
        Ok(self
            .conn
            .query_row(
                "SELECT t.title,t.brief,t.repo_path,a.host,COALESCE(w.space_id,'space_default')
             FROM attempts a JOIN tasks t ON t.id=a.task_id
             LEFT JOIN workers w ON w.id=t.worker_id WHERE a.id=?1",
                [attempt],
                |r| {
                    Ok(
                        json!({"title":r.get::<_,String>(0)?,"brief":r.get::<_,String>(1)?,
                "repo_path":r.get::<_,Option<String>>(2)?,"host":r.get::<_,Option<String>>(3)?,
                "space_id":r.get::<_,String>(4)?}),
                    )
                },
            )
            .optional()?)
    }

    pub fn save_digest(&mut self, attempt: &str, digest: &Value) -> StoreResult<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if tx.execute(
            "INSERT OR IGNORE INTO manager_digests(attempt_id,body) VALUES (?1,?2)",
            params![attempt, digest.to_string()],
        )? > 0
        {
            Self::event(&tx, "manager_digest_ready", &json!({"attempt_id":attempt}))?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Marks an attempt as an interactive Claude Code session, whose
    /// process stays at its prompt after reporting. Its slot is then
    /// released by [`Store::worker_stopped`] rather than by process exit.
    pub fn mark_attempt_interactive(&mut self, attempt_id: &str) -> StoreResult<()> {
        self.conn.execute(
            "UPDATE attempts SET interactive=1 WHERE id=?1 AND slot_released_at IS NULL",
            [attempt_id],
        )?;
        Ok(())
    }

    /// Records the tool a run starts, since the configuration can change
    /// later.
    pub fn set_attempt_tool(&mut self, attempt_id: &str, tool: &str) -> StoreResult<()> {
        self.conn.execute(
            "UPDATE attempts SET tool=?2 WHERE id=?1",
            params![attempt_id, tool],
        )?;
        Ok(())
    }

    /// Only an interactive `claude-worker` installs the hook that calls
    /// this, so it also marks the attempt interactive when the daemon could
    /// not tell from the worker command (a wrapper script, for example).
    /// `may_be_interactive` is false when the backend cannot run an
    /// interactive session; the attempt then keeps ending by process exit.
    pub fn session_started(
        &mut self,
        attempt_id: &str,
        capability: &str,
        may_be_interactive: bool,
    ) -> StoreResult<Value> {
        self.verify_capability(attempt_id, capability)?;
        self.conn.execute(
            "UPDATE attempts SET interactive=MAX(interactive, ?3),
                    session_started_at=COALESCE(session_started_at, ?2), agent_state='busy'
             WHERE id=?1",
            params![attempt_id, now_secs(), may_be_interactive],
        )?;
        Ok(json!({"ok": true}))
    }

    /// Claude Code's `Stop` / `StopFailure` hook for an interactive attempt.
    /// The capability is bound to the attempt and dies with its slot, so a
    /// stop from an older attempt can never release a newer one. A stop
    /// before the result report belongs to an earlier turn and releases
    /// nothing; `waiting_background` is a turn that ended to wait for its
    /// own background work. Returns whether the slot was released. A
    /// reported attempt that stopped while its background work goes on is
    /// not kept in standby, so that work ends with its block.
    pub fn worker_stopped(
        &mut self,
        attempt_id: &str,
        capability: &str,
        waiting_background: bool,
    ) -> StoreResult<bool> {
        let task_id = self.verify_capability(attempt_id, capability)?;
        let (interactive, status, spawned): (bool, String, bool) = self.conn.query_row(
            "SELECT a.interactive, t.status, a.backend_handle IS NOT NULL
             FROM attempts a JOIN tasks t ON t.id=a.task_id WHERE a.id=?1",
            [attempt_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        if !interactive {
            return Ok(false);
        }
        if status == "done" {
            // Before the spawn is confirmed, confirming it would bring the
            // attempt back; the stop is then left to the unfinished-attempt
            // warning.
            if !spawned {
                return Ok(false);
            }
            let reason = if waiting_background {
                "reported_with_background_work"
            } else {
                "reported_and_stopped"
            };
            return self.end_attempt(attempt_id, reason, None);
        }
        if waiting_background {
            return Ok(false);
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE attempts SET agent_state='waiting_question' WHERE id=?1",
            [attempt_id],
        )?;
        if Self::alert_worker_once(
            &tx,
            &format!("stopped-unreported:{attempt_id}"),
            &task_id,
            "stopped without reporting a result. Check its terminal in DETAIL.",
        )? {
            Self::event(
                &tx,
                "worker_stopped_unreported",
                &json!({"attempt_id": attempt_id, "task_id": task_id}),
            )?;
        }
        tx.commit()?;
        Ok(false)
    }

    /// Open blocks of reported interactive attempts that no longer wait in
    /// standby. A standby worker keeps its block, so its session stays at
    /// the prompt without a slot, until the standby ends, the task is
    /// archived or a follow-up is enqueued. Blocks of failed or cancelled
    /// attempts stay open for inspection until the worker's next attempt,
    /// and a block that could not be closed is left to the operator once
    /// reported.
    pub fn finished_interactive_blocks(&self) -> StoreResult<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare(concat!(
            "SELECT b.id, b.handle FROM worker_blocks b
             JOIN attempts a ON a.id=b.attempt_id
             JOIN tasks t ON t.id=a.task_id
             WHERE b.kind='agent' AND b.state='open' AND b.handle LIKE 'rex:%'
               AND a.interactive=1 AND a.slot_released_at IS NOT NULL AND t.status='done'
               AND NOT EXISTS (SELECT 1 FROM manager_alerts m WHERE m.task_id='left-open:' || b.handle)
               AND NOT (a.exit_reason='reported_and_stopped' AND ",
            standby_task_sql!("t"),
            ")"
        ))?;
        let mut rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        // Standby processes hold no slot, so without a cap they would
        // accumulate until each task's 24-hour archive. Keep at most
        // the worker limit of them, newest first; older standby blocks
        // close like finished ones. Their sessions stay resumable.
        let cap = self.worker_limit().get() as usize;
        let mut stmt = self.conn.prepare(concat!(
            "SELECT b.id, b.handle FROM worker_blocks b
             JOIN attempts a ON a.id=b.attempt_id
             JOIN tasks t ON t.id=a.task_id
             WHERE b.kind='agent' AND b.state='open' AND b.handle LIKE 'rex:%'
               AND a.interactive=1 AND a.slot_released_at IS NOT NULL AND t.status='done'
               AND a.exit_reason='reported_and_stopped' AND ",
            standby_task_sql!("t"),
            " ORDER BY a.slot_released_at ASC, b.id ASC"
        ))?;
        let standby = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        if standby.len() > cap {
            let excess = standby.len() - cap;
            rows.extend(standby.into_iter().take(excess));
        }
        Ok(rows)
    }

    /// Interactive attempts whose Claude Code session has not started
    /// `grace_secs` after their claim. Claude Code then waits on a screen of its
    /// own, such as folder trust or login, which Ryugu never answers.
    pub fn alert_unstarted_interactive(&mut self, now: i64, grace_secs: i64) -> StoreResult<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let rows: Vec<(String, String)> = tx
            .prepare(
                "SELECT id, task_id FROM attempts
                 WHERE interactive=1 AND state='running' AND slot_released_at IS NULL
                   AND session_started_at IS NULL AND started_at <= ?1",
            )?
            .query_map([now - grace_secs], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        for (attempt_id, task_id) in rows {
            if Self::alert_worker_once(
                &tx,
                &format!("unstarted:{attempt_id}"),
                &task_id,
                "has not started Claude Code. Its terminal may be waiting on a trust or login screen, or its hooks may be disabled; check it in DETAIL.",
            )? {
                tx.execute(
                    "UPDATE attempts SET agent_state='waiting_question' WHERE id=?1",
                    [&attempt_id],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Interactive attempts whose task was last updated (by the result
    /// report) at least `after_secs` ago but still hold their slot: the hook that ends them never came
    /// (Claude Code interrupted, hooks disabled, daemon unreachable).
    /// Only reported; releasing still needs evidence that the turn ended.
    pub fn alert_unfinished_interactive(&mut self, now: i64, after_secs: i64) -> StoreResult<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let rows: Vec<(String, String)> = tx
            .prepare(
                "SELECT a.id, t.id FROM attempts a JOIN tasks t ON t.id=a.task_id
                 WHERE a.interactive=1 AND a.slot_released_at IS NULL
                   AND t.status='done' AND t.updated_at <= ?1",
            )?
            .query_map([now - after_secs], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        for (attempt_id, task_id) in rows {
            Self::alert_worker_once(
                &tx,
                &format!("unfinished:{attempt_id}"),
                &task_id,
                "reported its result but Claude Code has not finished its turn, so it still holds a worker slot. Check its terminal in DETAIL, or close its block in Rex.",
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// An agent block that ended by hand (closed in a Rex client, or found
    /// gone on reconciliation). An interactive Claude Code session waits at
    /// its prompt instead of exiting, so this ends its attempt like an exit.
    /// The attempt ends before the block is marked closed, so a failure in
    /// between leaves the block open for the next event to retry. An
    /// attempt left unknown by a restart is resolved by
    /// [`Store::auto_resolve_unknown_from_rex`] instead.
    fn agent_block_gone(&mut self, block_id: &str, attempt_id: Option<&str>) -> StoreResult<()> {
        if let Some(attempt_id) = attempt_id {
            let interactive: bool = self
                .conn
                .query_row(
                    "SELECT interactive AND state<>'unknown' FROM attempts WHERE id=?1",
                    [attempt_id],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or(false);
            if interactive {
                self.end_attempt(attempt_id, "agent_block_closed", None)?;
            }
        }
        self.mark_block_closed(block_id)
    }

    /// Posts `⚠️ "<task>" <detail>` to the worker's space once per `key`.
    fn alert_worker_once(
        tx: &rusqlite::Transaction,
        key: &str,
        task_id: &str,
        detail: &str,
    ) -> StoreResult<bool> {
        if tx.execute(
            "INSERT OR IGNORE INTO manager_alerts(task_id, alert_key, created_at) VALUES (?1, ?1, ?2)",
            params![key, now_secs()],
        )? == 0
        {
            return Ok(false);
        }
        let (title, space): (String, String) = tx.query_row(
            "SELECT t.title, COALESCE(w.space_id, 'space_default') FROM tasks t
             LEFT JOIN workers w ON w.id=t.worker_id WHERE t.id=?1",
            [task_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        tx.execute(
            "INSERT INTO reception_messages (role, body, meta_json, created_at, space_id)
             VALUES ('reception', ?1, NULL, ?2, ?3)",
            params![format!("⚠️ \"{title}\" {detail}"), now_secs(), space],
        )?;
        Ok(true)
    }

    // ---- operator-facing --------------------------------------------

    pub fn answer_inbox(
        &mut self,
        request_id: &str,
        expected_revision: i64,
        answer: &Value,
        actor: &str,
    ) -> StoreResult<Value> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::answer_inbox_in(&tx, request_id, expected_revision, answer, actor)?;
        tx.commit()?;
        Ok(json!({"ok": true}))
    }

    fn answer_inbox_in(
        tx: &rusqlite::Transaction<'_>,
        request_id: &str,
        expected_revision: i64,
        answer: &Value,
        actor: &str,
    ) -> StoreResult<()> {
        let row = tx
            .query_row(
                "SELECT status, revision, attempt_id, kind,
                        json_extract(payload_json, '$.summary')
                 FROM inbox_items WHERE request_id=?1",
                [request_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, Option<String>>(4)?,
                    ))
                },
            )
            .optional()?;
        let Some((status, revision, attempt_id, kind, summary)) = row else {
            return rejected("not_found", "unknown request_id");
        };
        if kind == "decision" {
            return rejected(
                "invalid_argument",
                "review all work and choose via decide_plan",
            );
        }
        let todo_outcome = todo_outcome(answer);
        if (kind == "todo") != todo_outcome.is_some() {
            return rejected(
                "invalid_argument",
                "a TODO takes done or canceled, and only a TODO does",
            );
        }
        if status != "open" {
            return rejected("conflict", format!("request already {status}"));
        }
        if revision != expected_revision {
            return rejected(
                "stale_revision",
                format!("card revision {expected_revision} != current {revision}; reload"),
            );
        }
        let now = now_secs();
        // Conditional update is the single-answer guard even if two
        // operators race: only one can flip open -> answered.
        let changed = tx.execute(
            "UPDATE inbox_items SET status='answered', answer_json=?2, answered_at=?3,
                    revision=revision+1
             WHERE request_id=?1 AND status='open' AND revision=?4",
            params![request_id, answer.to_string(), now, expected_revision],
        )?;
        if changed == 0 {
            return rejected("conflict", "request was answered concurrently");
        }
        tx.execute(
            "INSERT INTO decisions(request_id, actor, decision_json, created_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![request_id, actor, answer.to_string(), now],
        )?;
        if let Some(a) = attempt_id {
            tx.execute(
                "UPDATE attempts SET agent_state=?2 WHERE id=?1 AND slot_released_at IS NULL",
                params![
                    a,
                    if kind == "question" {
                        "unknown"
                    } else {
                        "busy"
                    }
                ],
            )?;
        }
        let mut event = json!({"request_id": request_id, "actor": actor});
        if let Some(outcome) = todo_outcome {
            event["outcome"] = json!(outcome);
            event["title"] = json!(summary);
        }
        Self::event(tx, "inbox_answered", &event)?;
        Ok(())
    }

    fn task_status(&self, task_id: &str) -> StoreResult<TaskStatus> {
        let s: Option<String> = self
            .conn
            .query_row("SELECT status FROM tasks WHERE id=?1", [task_id], |r| {
                r.get(0)
            })
            .optional()?;
        match s {
            Some(s) => Ok(TaskStatus::from_db_str(&s).unwrap_or(TaskStatus::NeedsAttention)),
            None => rejected("not_found", "unknown task_id"),
        }
    }

    fn transition(&mut self, task_id: &str, to: TaskStatus, event_kind: &str) -> StoreResult<()> {
        let cur = self.task_status(task_id)?;
        if !cur.can_transition_to(to) {
            return rejected(
                "conflict",
                format!("cannot move {} -> {}", cur.as_str(), to.as_str()),
            );
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if to == TaskStatus::Queued {
            let archived: Option<String> = tx
                .query_row(
                    "SELECT s.name FROM tasks t JOIN workers w ON w.id = t.worker_id
                     JOIN spaces s ON s.id = w.space_id
                     WHERE t.id=?1 AND s.archived=1",
                    [task_id],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(name) = archived {
                return Self::archived_space_rejection(&name);
            }
        }
        // Re-check inside the transaction to avoid TOCTOU.
        let changed = tx.execute(
            "UPDATE tasks SET status=?2, archived=0, revision=revision+1, updated_at=?3
             WHERE id=?1 AND status=?4",
            params![task_id, to.as_str(), now_secs(), cur.as_str()],
        )?;
        if changed == 0 {
            return rejected("conflict", "task state changed concurrently");
        }
        Self::event(
            &tx,
            event_kind,
            &json!({"task_id": task_id, "to": to.as_str()}),
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn hold_task(&mut self, task_id: &str) -> StoreResult<Value> {
        self.transition(task_id, TaskStatus::Held, "task_held")?;
        Ok(json!({"ok": true}))
    }
    pub fn resume_task(&mut self, task_id: &str) -> StoreResult<Value> {
        self.transition(task_id, TaskStatus::Queued, "task_resumed")?;
        Ok(json!({"ok": true}))
    }
    pub fn retry_task(&mut self, task_id: &str) -> StoreResult<Value> {
        let cur = self.task_status(task_id)?;
        if !matches!(cur, TaskStatus::Failed | TaskStatus::Cancelled) {
            return rejected("conflict", "only failed/cancelled tasks can be retried");
        }
        self.transition(task_id, TaskStatus::Queued, "task_retried")?;
        Ok(json!({"ok": true}))
    }

    /// Returns the backend handle to terminate, if a worker is running.
    pub fn cancel_task(&mut self, task_id: &str) -> StoreResult<Option<String>> {
        let cur = self.task_status(task_id)?;
        match cur {
            TaskStatus::Queued | TaskStatus::Held => {
                self.transition(task_id, TaskStatus::Cancelled, "task_cancelled")?;
                Ok(None)
            }
            TaskStatus::Active => {
                self.transition(task_id, TaskStatus::Cancelling, "task_cancelling")?;
                let handle: Option<String> = self
                    .conn
                    .query_row(
                        "SELECT backend_handle FROM attempts
                         WHERE task_id=?1 AND slot_released_at IS NULL",
                        [task_id],
                        |r| r.get(0),
                    )
                    .optional()?
                    .flatten();
                Ok(handle)
            }
            TaskStatus::Cancelling => Ok(None),
            _ => rejected("conflict", format!("task is {}", cur.as_str())),
        }
    }

    pub fn set_priority(&mut self, task_id: &str, priority: Priority) -> StoreResult<Value> {
        let cur = self.task_status(task_id)?;
        if cur != TaskStatus::Queued {
            return rejected("conflict", "priority can change only while queued");
        }
        self.conn.execute(
            "UPDATE tasks SET priority=?2, revision=revision+1, updated_at=?3 WHERE id=?1",
            params![task_id, priority.get(), now_secs()],
        )?;
        Ok(json!({"ok": true}))
    }

    /// Operator resolution of an unknown attempt after reconciliation:
    /// release the slot and fail (or re-queue) the task. Never deletes
    /// the worktree; artifacts stay for manual recovery.
    pub fn resolve_unknown(&mut self, attempt_id: &str, action: &str) -> StoreResult<Value> {
        if !matches!(action, "fail" | "requeue") {
            return rejected("invalid_argument", "action must be fail|requeue");
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now_secs();
        let changed = tx.execute(
            "UPDATE attempts SET state='exited', agent_state='exited', slot_released_at=?2, ended_at=?2,
                    exit_reason='resolved_unknown_by_operator'
             WHERE id=?1 AND state='unknown' AND slot_released_at IS NULL",
            params![attempt_id, now],
        )?;
        if changed == 0 {
            return rejected("conflict", "attempt is not unknown");
        }
        tx.execute(
            "UPDATE inbox_items SET status='expired', revision=revision+1
             WHERE attempt_id=?1 AND status='open'",
            [attempt_id],
        )?;
        let task_id: String = tx.query_row(
            "SELECT task_id FROM attempts WHERE id=?1",
            [attempt_id],
            |r| r.get(0),
        )?;
        let to = if action == "requeue" {
            "queued"
        } else {
            "failed"
        };
        tx.execute(
            "UPDATE tasks SET status=?2, revision=revision+1, updated_at=?3
             WHERE id=?1 AND status='needs_attention'",
            params![task_id, to, now],
        )?;
        Self::event(
            &tx,
            "unknown_resolved",
            &json!({"attempt_id": attempt_id, "task_id": task_id, "action": action}),
        )?;
        tx.commit()?;
        Ok(json!({"ok": true, "task_id": task_id}))
    }

    // ---- reconciliation & snapshot ----------------------------------

    /// On daemon startup, any unreleased attempt belongs to a previous
    /// daemon incarnation. Its worker may or may not be alive; mark it
    /// unknown, hold the slot, block new dispatch, and surface it.
    /// Returns the number of unknown attempts.
    pub fn reconcile_on_startup(&mut self) -> StoreResult<u32> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now_secs();
        tx.execute(
            "UPDATE operations SET state='unknown', updated_at=?1 WHERE state='pending'",
            [now],
        )?;
        let changed = tx.execute(
            "UPDATE attempts SET state='unknown', agent_state='unknown'
             WHERE slot_released_at IS NULL AND state != 'unknown'",
            [],
        )?;
        // Cards from the previous incarnation are stale: expire them
        // so nobody approves a request whose worker state is unknown.
        tx.execute(
            "UPDATE inbox_items SET status='expired', revision=revision+1
             WHERE status='open' AND attempt_id IN
                   (SELECT id FROM attempts WHERE state='unknown'
                    AND slot_released_at IS NULL)",
            [],
        )?;
        tx.execute(
            "UPDATE tasks SET status='needs_attention', revision=revision+1, updated_at=?1
             WHERE status IN ('active','cancelling')
               AND id IN (SELECT task_id FROM attempts WHERE state='unknown'
                          AND slot_released_at IS NULL)",
            [now],
        )?;
        if changed > 0 {
            Self::event(
                &tx,
                "reconcile_unknown",
                &json!({"unknown_attempts": changed}),
            )?;
        }
        tx.commit()?;
        self.unknown_attempts()
    }

    pub fn add_reception_message(
        &mut self,
        space: &SpaceId,
        role: &str,
        body: &str,
        meta: Option<&Value>,
    ) -> StoreResult<Value> {
        if !matches!(role, "user" | "reception" | "system") {
            return rejected("invalid_argument", "unknown reception role");
        }
        if body.trim().is_empty() || body.chars().count() > 8000 {
            return rejected("invalid_argument", "message must be 1..=8000 chars");
        }
        self.conn.execute(
            "INSERT INTO reception_messages (role, body, meta_json, created_at, space_id)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                role,
                body,
                meta.map(std::string::ToString::to_string),
                now_secs(),
                space.as_str()
            ],
        )?;
        let id = self.conn.last_insert_rowid();
        Ok(json!({"id": id, "role": role, "body": body, "meta": meta}))
    }

    pub fn reception_history(&self, space: &SpaceId, limit: i64) -> StoreResult<Vec<Value>> {
        self.reception_history_until(space, i64::MAX, limit)
    }

    /// The space's latest `limit` messages up to `message_id`, oldest first.
    pub fn reception_history_until(
        &self,
        space: &SpaceId,
        message_id: i64,
        limit: i64,
    ) -> StoreResult<Vec<Value>> {
        let limit = limit.clamp(1, 500);
        let mut stmt = self.conn.prepare(
            "SELECT id, role, body, meta_json, created_at FROM (
                 SELECT * FROM reception_messages WHERE space_id=?1 AND id<=?2
                 ORDER BY id DESC LIMIT ?3
             ) ORDER BY id ASC",
        )?;
        let rows = stmt
            .query_map(params![space.as_str(), message_id, limit], |r| {
                Ok(json!({
                    "id": r.get::<_, i64>(0)?,
                    "role": r.get::<_, String>(1)?,
                    "body": r.get::<_, String>(2)?,
                    "meta": r.get::<_, Option<String>>(3)?
                        .and_then(|s| serde_json::from_str::<Value>(&s).ok()),
                    "created_at": r.get::<_, i64>(4)?,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    fn validate_operation_id(operation_id: &str) -> StoreResult<()> {
        let valid = (8..=128).contains(&operation_id.len())
            && operation_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b':'));
        if valid {
            Ok(())
        } else {
            rejected("invalid_argument", "invalid operation_id")
        }
    }

    pub fn operation_status(&self, operation_id: &str) -> StoreResult<Value> {
        Self::validate_operation_id(operation_id)?;
        let row = self
            .conn
            .query_row(
                "SELECT kind, result_json, created_at FROM client_operations
                 WHERE operation_id=?1",
                [operation_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((kind, result, created_at)) = row else {
            return Ok(json!({"found": false, "operation_id": operation_id}));
        };
        let turn_state: Option<String> = self
            .conn
            .query_row(
                "SELECT state FROM manager_turns WHERE operation_id=?1",
                [operation_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(json!({
            "found": true,
            "operation_id": operation_id,
            "kind": kind,
            "result": serde_json::from_str::<Value>(&result).unwrap_or(Value::Null),
            "turn_state": turn_state,
            "created_at": created_at,
        }))
    }

    pub fn submit_manager_message(
        &mut self,
        space: &SpaceId,
        body: &str,
        operation_id: Option<&str>,
        placement_host: &str,
    ) -> StoreResult<Value> {
        if body.trim().is_empty() || body.chars().count() > 8000 {
            return rejected("invalid_argument", "message must be 1..=8000 chars");
        }
        if let Some(operation_id) = operation_id {
            Self::validate_operation_id(operation_id)?;
        }
        if placement_host.is_empty() || placement_host.chars().count() > 64 {
            return rejected("invalid_argument", "placement_host must be 1..=64 chars");
        }
        // The default space keeps the pre-space hash, so an operation id
        // replayed across an upgrade still deduplicates.
        let request_hash = if space.is_default() {
            sha256_hex(format!("{placement_host}\0{body}").as_bytes())
        } else {
            sha256_hex(format!("{space}\0{placement_host}\0{body}").as_bytes())
        };
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::require_space(&tx, space)?;
        if let Some(operation_id) = operation_id {
            let existing = tx
                .query_row(
                    "SELECT kind, request_hash, result_json FROM client_operations
                     WHERE operation_id=?1",
                    [operation_id],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    },
                )
                .optional()?;
            if let Some((kind, hash, result)) = existing {
                if kind != "reception_send" || hash != request_hash {
                    return rejected(
                        "operation_conflict",
                        "operation_id was already used for a different request",
                    );
                }
                let mut value =
                    serde_json::from_str::<Value>(&result).unwrap_or_else(|_| json!({}));
                value["deduplicated"] = json!(true);
                return Ok(value);
            }
        }
        let now = now_secs();
        // Flush queued alerts before the user message so this turn's
        // history (bounded by message_id) includes the summary.
        let alerts_key = pending_alerts_key(space);
        let pending: Option<String> = tx
            .query_row(
                "SELECT value FROM settings WHERE key=?1",
                [&alerts_key],
                |r| r.get(0),
            )
            .optional()?;
        let alerts: Vec<String> = pending
            .as_deref()
            .and_then(|value| serde_json::from_str(value).ok())
            .unwrap_or_default();
        if !alerts.is_empty() {
            tx.execute(
                "INSERT INTO settings(key, value) VALUES (?1, '[]')
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                [&alerts_key],
            )?;
            tx.execute(
                "INSERT INTO reception_messages(role, body, meta_json, created_at, space_id)
                 VALUES ('reception', ?1, NULL, ?2, ?3)",
                params![
                    format!(
                        "⚠️ {} alert(s) arrived while you were away: {}",
                        alerts.len(),
                        alerts.join(", ")
                    ),
                    now,
                    space.as_str()
                ],
            )?;
        }
        tx.execute(
            "INSERT INTO reception_messages(role, body, meta_json, created_at, space_id)
             VALUES ('user', ?1, NULL, ?2, ?3)",
            params![body, now, space.as_str()],
        )?;
        let message_id = tx.last_insert_rowid();
        let turn_id = new_id("turn");
        tx.execute(
            "INSERT INTO manager_turns(id, message_id, operation_id, placement_host, state, created_at)
             VALUES (?1, ?2, ?3, ?4, 'queued', ?5)",
            params![turn_id, message_id, operation_id, placement_host, now],
        )?;
        let result = json!({
            "id": message_id,
            "role": "user",
            "body": body,
            "space_id": space.as_str(),
            "turn_id": turn_id,
            "operation_id": operation_id,
            "placement_host": placement_host,
            "deduplicated": false,
        });
        if let Some(operation_id) = operation_id {
            tx.execute(
                "INSERT INTO client_operations(operation_id, kind, request_hash, result_json, created_at)
                 VALUES (?1, 'reception_send', ?2, ?3, ?4)",
                params![operation_id, request_hash, result.to_string(), now],
            )?;
        }
        Self::event(
            &tx,
            "manager_turn_queued",
            &json!({"turn_id": turn_id, "message_id": message_id, "space_id": space.as_str()}),
        )?;
        tx.commit()?;
        Ok(result)
    }

    pub fn claim_next_manager_turn(&mut self) -> StoreResult<Option<ManagerTurn>> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let row = tx
            .query_row(
                "SELECT t.id, t.message_id, m.body, t.operation_id, t.placement_host, m.space_id
                 FROM manager_turns t JOIN reception_messages m ON m.id=t.message_id
                 WHERE t.state='queued' ORDER BY t.created_at ASC, t.rowid ASC LIMIT 1",
                [],
                |r| {
                    Ok(ManagerTurn {
                        id: r.get(0)?,
                        message_id: r.get(1)?,
                        body: r.get(2)?,
                        operation_id: r.get(3)?,
                        placement_host: r.get(4)?,
                        space_id: SpaceId::from_generated(r.get::<_, String>(5)?),
                    })
                },
            )
            .optional()?;
        let Some(turn) = row else {
            return Ok(None);
        };
        tx.execute(
            "UPDATE manager_turns SET state='running', attempts=attempts+1,
             started_at=?2, error=NULL WHERE id=?1 AND state='queued'",
            params![turn.id, now_secs()],
        )?;
        tx.commit()?;
        Ok(Some(turn))
    }

    pub fn finish_manager_turn(&mut self, turn_id: &str, error: Option<&str>) -> StoreResult<()> {
        self.conn.execute(
            "UPDATE manager_turns SET state=?2, error=?3, finished_at=?4 WHERE id=?1 AND state='running'",
            params![
                turn_id,
                if error.is_some() {
                    "failed"
                } else {
                    "completed"
                },
                error,
                now_secs()
            ],
        )?;
        Ok(())
    }

    /// Whether a turn of this space waits or runs. Turns of other spaces
    /// run first when they came first, but they are not this manager's work.
    pub fn manager_busy(&self, space: &SpaceId) -> bool {
        self.conn
            .query_row(
                "SELECT COUNT(*) FROM manager_turns t JOIN reception_messages m ON m.id=t.message_id
                 WHERE t.state IN ('queued','running') AND m.space_id=?1",
                [space.as_str()],
                |r| r.get::<_, i64>(0),
            )
            .is_ok_and(|count| count > 0)
    }

    pub fn record_client_operation(
        &mut self,
        operation_id: &str,
        kind: &str,
        request_hash: &str,
        result: &Value,
    ) -> StoreResult<Value> {
        Self::validate_operation_id(operation_id)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing = tx
            .query_row(
                "SELECT kind, request_hash, result_json FROM client_operations
                 WHERE operation_id=?1",
                [operation_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?;
        if let Some((existing_kind, existing_hash, existing_result)) = existing {
            if existing_kind != kind || existing_hash != request_hash {
                return rejected(
                    "operation_conflict",
                    "operation_id was already used for a different request",
                );
            }
            let mut value =
                serde_json::from_str::<Value>(&existing_result).unwrap_or_else(|_| json!({}));
            value["deduplicated"] = json!(true);
            return Ok(value);
        }
        tx.execute(
            "INSERT INTO client_operations(operation_id, kind, request_hash, result_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![operation_id, kind, request_hash, result.to_string(), now_secs()],
        )?;
        tx.commit()?;
        Ok(result.clone())
    }

    // ---- schedules (recurring agents) -------------------------------
    // A schedule is a standing task definition. When due, the daemon
    // enqueues an ordinary task from it; the worker path is identical
    // to a one-off request. Missed slots are not caught up in a burst,
    // and a slot is skipped while the previous run is still pending.

    pub fn create_schedule(&mut self, space: &SpaceId, spec: &ScheduleSpec) -> StoreResult<Value> {
        if let Some(key) = &spec.idempotency_key {
            let existing = self
                .conn
                .query_row(
                    "SELECT id, next_run_at FROM schedules WHERE idempotency_key=?1",
                    [key],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                )
                .optional()?;
            if let Some((id, next)) = existing {
                return Ok(json!({
                    "schedule_id": id,
                    "next_run_at": next,
                    "deduplicated": true,
                }));
            }
        }
        Self::require_space(&self.conn, space)?;
        let now = now_secs();
        let next = match spec.timing {
            ScheduleTiming::Interval(interval) => now + interval.get(),
            ScheduleTiming::Daily(time) => next_daily(now, &time.to_string()).ok_or_else(|| {
                StoreError::Rejected("invalid_argument", "daily_hhmm must be HH:MM".into())
            })?,
        };
        let id = new_id("sched");
        self.conn.execute(
            "INSERT INTO schedules(
                 id,title,brief,repo_path,priority,kind,interval_secs,daily_hhmm,
                 next_run_at,enabled,created_at,idempotency_key,space_id)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,1,?10,?11,?12)",
            params![
                id,
                spec.title.as_str(),
                spec.brief.as_str(),
                spec.repo_path,
                spec.priority.get(),
                spec.timing.kind(),
                spec.timing.interval_secs(),
                spec.timing.daily_hhmm(),
                next,
                now,
                spec.idempotency_key,
                space.as_str()
            ],
        )?;
        self.log_event(
            "schedule_created",
            &json!({"schedule_id": id, "title": spec.title.as_str()}),
        )?;
        Ok(json!({"schedule_id": id, "next_run_at": next, "deduplicated": false}))
    }

    pub fn list_schedules(&self, space: &SpaceId) -> StoreResult<Value> {
        let mut stmt = self.conn.prepare(
            "SELECT id,title,brief,repo_path,priority,kind,interval_secs,daily_hhmm,next_run_at,enabled,last_task_id,last_fired_at,collects_todos
             FROM schedules WHERE space_id=?1 ORDER BY created_at ASC",
        )?;
        let rows = stmt
            .query_map([space.as_str()], |r| {
                Ok(json!({
                    "schedule_id": r.get::<_, String>(0)?,
                    "title": r.get::<_, String>(1)?,
                    "brief": r.get::<_, String>(2)?,
                    "repo_path": r.get::<_, Option<String>>(3)?,
                    "priority": r.get::<_, i64>(4)?,
                    "kind": r.get::<_, String>(5)?,
                    "interval_secs": r.get::<_, Option<i64>>(6)?,
                    "daily_hhmm": r.get::<_, Option<String>>(7)?,
                    "next_run_at": r.get::<_, i64>(8)?,
                    "enabled": r.get::<_, i64>(9)? != 0,
                    "last_task_id": r.get::<_, Option<String>>(10)?,
                    "last_fired_at": r.get::<_, Option<i64>>(11)?,
                    "collects_todos": r.get::<_, bool>(12)?,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(json!(rows))
    }

    pub fn set_schedule_enabled(&mut self, schedule_id: &str, enabled: bool) -> StoreResult<Value> {
        let n = self.conn.execute(
            "UPDATE schedules SET enabled=?2 WHERE id=?1",
            params![schedule_id, i64::from(enabled)],
        )?;
        if n == 0 {
            return rejected("not_found", "schedule not found");
        }
        Ok(json!({"ok": true, "enabled": enabled}))
    }

    pub fn delete_schedule(&mut self, schedule_id: &str) -> StoreResult<Value> {
        let n = self
            .conn
            .execute("DELETE FROM schedules WHERE id=?1", params![schedule_id])?;
        if n == 0 {
            return rejected("not_found", "schedule not found");
        }
        Ok(json!({"ok": true}))
    }

    /// Fire due schedules: enqueue one ordinary task per due schedule.
    pub fn fire_due_schedules(&mut self, now: i64) -> StoreResult<Vec<String>> {
        let due: Vec<DueSchedule> = {
            let mut stmt = self.conn.prepare(
                "SELECT id,title,brief,repo_path,priority,kind,interval_secs,daily_hhmm,next_run_at,
                        last_task_id,space_id
                 FROM schedules
                 WHERE enabled=1 AND next_run_at<=?1
                   AND space_id IN (SELECT id FROM spaces WHERE archived=0)",
            )?;
            let rows = stmt.query_map(params![now], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, Option<i64>>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, i64>(8)?,
                    r.get::<_, Option<String>>(9)?,
                    r.get::<_, String>(10)?,
                ))
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        let mut fired = Vec::new();
        for (id, title, brief, repo, priority, kind, iv, hhmm, slot, last_task, space) in due {
            // Advance first so a failure cannot refire in a tight loop.
            let next = match kind.as_str() {
                "interval" => {
                    let iv = iv.unwrap_or(3600).max(60);
                    let mut n = slot + iv;
                    while n <= now {
                        n += iv;
                    }
                    n
                }
                _ => next_daily(now, hhmm.as_deref().unwrap_or("09:00")).unwrap_or(now + 86_400),
            };
            // Skip while the previous run is still pending (no overlap).
            let pending = match &last_task {
                Some(tid) => self
                    .conn
                    .query_row("SELECT status FROM tasks WHERE id=?1", params![tid], |r| {
                        r.get::<_, String>(0)
                    })
                    .is_ok_and(|st| {
                        matches!(
                            st.as_str(),
                            "queued" | "active" | "held" | "needs_attention"
                        )
                    }),
                None => false,
            };
            self.conn.execute(
                "UPDATE schedules SET next_run_at=?2 WHERE id=?1",
                params![id, next],
            )?;
            if pending {
                self.log_event(
                    "schedule_skipped_pending",
                    &json!({"schedule_id": id, "last_task_id": last_task}),
                )?;
                continue;
            }
            let key = format!("schedule:{id}:{slot}");
            let (collects, last_fired): (bool, Option<i64>) = self.conn.query_row(
                "SELECT collects_todos, last_fired_at FROM schedules WHERE id=?1",
                [&id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let brief = if collects {
                // The worker cannot see existing TODOs, so this is its
                // only way to tell what is new since the last run.
                let previous = last_fired
                    .and_then(format_local_minute)
                    .unwrap_or_else(|| "none (this is the first run)".to_owned());
                // An installed skill carries the user's own steps per
                // source. The steps here win: that copy may be older
                // than this daemon.
                format!(
                    "{brief}\n\nPrevious run (local time): {previous}\n\n\
                     If your tool has a skill named {}, also follow its steps for each source; \
                     where they differ from the steps below, the steps below win.\n\n{}",
                    ryugu_core::skills::COLLECT,
                    ryugu_core::skills::collect_steps()
                )
            } else {
                brief
            };
            let req = EnqueueRequest::parse(UnvalidatedEnqueueRequest {
                title: &title,
                brief: &brief,
                repo_path: repo.as_deref(),
                priority,
                idempotency_key: Some(&key),
                ..UnvalidatedEnqueueRequest::default()
            })?;
            let v = self.enqueue_request_with_cmd(
                req,
                None,
                Some(&SpaceId::from_generated(space)),
                false,
            )?;
            let task_id = v["task_id"].as_str().unwrap_or("").to_string();
            self.conn.execute(
                "UPDATE schedules SET last_task_id=?2, last_fired_at=?3 WHERE id=?1",
                params![id, task_id, now],
            )?;
            self.log_event(
                "schedule_fired",
                &json!({"schedule_id": id, "task_id": task_id}),
            )?;
            fired.push(task_id);
        }
        Ok(fired)
    }

    pub fn archive_expired(&mut self, now: i64) -> StoreResult<usize> {
        Ok(self.conn.execute(
            "UPDATE tasks SET archived=1
             WHERE archived=0 AND status IN ('done','failed','cancelled') AND updated_at<=?1",
            [now.saturating_sub(86_400)],
        )?)
    }

    pub fn set_task_archived(&mut self, task_id: &str, archived: bool) -> StoreResult<()> {
        // Restoring a result gives it another day in the queue without
        // changing its revision, read state or execution status.
        let changed = self.conn.execute(
            "UPDATE tasks SET archived=?2, updated_at=CASE WHEN ?2 THEN updated_at ELSE ?3 END
             WHERE id=?1 AND archived<>?2 AND status IN ('done','failed','cancelled')",
            params![task_id, archived, now_secs()],
        )?;
        if changed == 0 {
            return rejected(
                "conflict",
                "expected a finished task in the opposite archive state",
            );
        }
        Ok(())
    }

    /// Archive finished tasks beyond the most recent `keep`.
    /// Archived tasks stay in the DB (history) but leave the UI list.
    /// Keeps the newest `keep` finished tasks of each space, so that a busy
    /// space does not archive another space's results before they are seen.
    pub fn archive_finished(&mut self, keep: i64) -> StoreResult<Value> {
        let n = self.conn.execute(
            "UPDATE tasks SET archived=1
             WHERE id IN (
               SELECT id FROM (
                 SELECT t.id, ROW_NUMBER() OVER (
                   PARTITION BY COALESCE(w.space_id, 'space_default')
                   ORDER BY t.updated_at DESC, t.rowid DESC
                 ) AS n
                 FROM tasks t LEFT JOIN workers w ON w.id = t.worker_id
                 WHERE t.archived=0 AND t.status IN ('done','failed','cancelled')
               )
               WHERE n > ?1
             )",
            params![keep],
        )?;
        Ok(json!({"ok": true, "archived": n}))
    }

    pub fn archived_tasks(&self, space: &SpaceId) -> StoreResult<Value> {
        let mut stmt = self.conn.prepare(
            "SELECT t.id, t.title, t.status, t.updated_at, t.worker_id FROM tasks t
             LEFT JOIN workers w ON w.id=t.worker_id
             WHERE t.archived=1 AND COALESCE(w.space_id, 'space_default')=?1
             ORDER BY t.updated_at DESC, t.enqueue_seq DESC LIMIT 100",
        )?;
        let rows = stmt
            .query_map([space.as_str()], |r| {
                Ok(json!({
                    "task_id": r.get::<_, String>(0)?,
                    "title": r.get::<_, String>(1)?,
                    "status": r.get::<_, String>(2)?,
                    "updated_at": r.get::<_, i64>(3)?,
                    "worker_id": r.get::<_, Option<String>>(4)?,
                    "attempt": Value::Null,
                    "brief": "",
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(json!(rows))
    }

    pub fn worker_worktree(&self, worker_id: &str) -> StoreResult<Option<String>> {
        let v = self
            .conn
            .query_row(
                "SELECT a.worktree_path FROM attempts a JOIN tasks t ON t.id=a.task_id
                 WHERE t.worker_id=?1 AND a.worktree_path IS NOT NULL
                 ORDER BY t.enqueue_seq DESC, a.attempt_no DESC LIMIT 1",
                params![worker_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        Ok(v)
    }

    pub fn worker_handle_for_attempt(
        &self,
        task_id: &str,
        expected_attempt_id: Option<&str>,
    ) -> StoreResult<Value> {
        let row = self
            .conn
            .query_row(
                "SELECT id, backend_handle, state FROM attempts WHERE task_id=?1
                 ORDER BY attempt_no DESC LIMIT 1",
                [task_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((attempt_id, handle, state)) = row else {
            return Ok(json!({"attempt_id": null, "handle": null, "state": null}));
        };
        if let Some(expected) = expected_attempt_id
            && expected != attempt_id
        {
            return rejected(
                "stale_target",
                "terminal target attempt changed; reopen the terminal tab",
            );
        }
        Ok(json!({"attempt_id": attempt_id, "handle": handle, "state": state}))
    }

    /// The run the worker started last, which a retry of an older task can
    /// be: the order of the queue does not tell.
    pub fn last_run(&self, worker_id: &str) -> StoreResult<Option<LastRun>> {
        Ok(self
            .conn
            .query_row(
                "SELECT a.id, t.status='failed', a.backend_handle,
                        EXISTS (SELECT 1 FROM worker_blocks b
                                WHERE b.attempt_id=a.id AND b.kind='agent'
                                  AND b.state='closed'),
                        a.exit_reason, a.tool
                 FROM attempts a JOIN tasks t ON t.id=a.task_id
                 WHERE t.worker_id=?1 ORDER BY a.started_at DESC, a.rowid DESC LIMIT 1",
                [worker_id],
                |r| {
                    Ok(LastRun {
                        attempt_id: r.get(0)?,
                        failed: r.get(1)?,
                        handle: r.get(2)?,
                        closed: r.get(3)?,
                        exit_reason: r.get(4)?,
                        tool: r.get(5)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn worker_diff_context(&self, worker_id: &str) -> StoreResult<Value> {
        let context = self.worker_context(worker_id)?;
        let row = self
            .conn
            .query_row(
                "SELECT a.id, a.base_commit, a.worktree_path
                 FROM attempts a JOIN tasks t ON t.id=a.task_id
                 WHERE t.worker_id=?1
                 ORDER BY t.enqueue_seq DESC, a.attempt_no DESC LIMIT 1",
                [worker_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .optional()?;
        let (attempt_id, base_commit, worktree_path) =
            row.map_or((None, None, None), |(a, b, w)| (Some(a), b, w));
        Ok(json!({
            "worker_id": worker_id,
            "host": context["host"],
            "attempt_id": attempt_id,
            "base_commit": base_commit,
            "worktree_path": worktree_path.or_else(|| {
                context["worktree_path"].as_str().map(str::to_owned)
            }),
        }))
    }

    pub fn attempt_context(&self, attempt_id: &str) -> StoreResult<Value> {
        if attempt_id.is_empty()
            || attempt_id.len() > 128
            || !attempt_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            return rejected("invalid_argument", "invalid attempt_id");
        }
        let row = self
            .conn
            .query_row(
                "SELECT a.task_id, a.state, t.worker_id, COALESCE(w.host,'local')
                 FROM attempts a JOIN tasks t ON t.id=a.task_id
                 LEFT JOIN workers w ON w.id=t.worker_id
                 WHERE a.id=?1",
                [attempt_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()?;
        let Some((task_id, state, worker_id, host)) = row else {
            return rejected("not_found", "attempt not found");
        };
        Ok(json!({
            "attempt_id": attempt_id,
            "task_id": task_id,
            "state": state,
            "worker_id": worker_id,
            "host": host,
        }))
    }

    /// What the work log needs besides the transcript itself: where the
    /// worker runs and its tool's session, and with
    /// `history` the Ryugu side of its history (tasks and the questions and
    /// permissions they raised), oldest first as the conversation is read.
    pub fn worker_transcript_context(&self, worker_id: &str, history: bool) -> StoreResult<Value> {
        let row = self
            .conn
            .query_row(
                "SELECT title, host, claude_session_id, adopted FROM workers WHERE id=?1",
                [worker_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, bool>(3)?,
                    ))
                },
            )
            .optional()?;
        let Some((title, host, session_id, adopted)) = row else {
            return rejected("not_found", "worker not found");
        };
        let mut context = json!({
            "worker_id": worker_id,
            "title": title,
            "host": host,
            "session_id": session_id,
            "adopted": adopted,
        });
        if !history {
            return Ok(context);
        }
        self.add_worker_history(
            &mut context,
            worker_id,
            HISTORY_TASKS,
            HISTORY_REQUESTS,
            HISTORY_BYTES,
        )?;
        Ok(context)
    }

    /// Add the newest `task_limit` tasks and `request_limit` requests of a
    /// worker to `context`, oldest first, and how many older ones were left
    /// out (`tasks_omitted`, `requests_omitted`, only when not zero). The
    /// serialized `tasks` and `requests` arrays together take at most
    /// `byte_budget` bytes; older rows that do not fit count as left out.
    fn add_worker_history(
        &self,
        context: &mut Value,
        worker_id: &str,
        task_limit: i64,
        request_limit: i64,
        byte_budget: usize,
    ) -> StoreResult<()> {
        let task_count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM tasks WHERE worker_id=?1",
            [worker_id],
            |r| r.get(0),
        )?;
        let mut stmt = self.conn.prepare(
            "SELECT id, title, status, created_at, result_json, started_at FROM (
                 SELECT t.id, t.title, t.status, t.created_at, t.result_json, t.enqueue_seq,
                        (SELECT MIN(a.started_at) FROM attempts a WHERE a.task_id=t.id)
                            AS started_at
                 FROM tasks t WHERE t.worker_id=?1 ORDER BY t.enqueue_seq DESC LIMIT ?2)
             ORDER BY enqueue_seq",
        )?;
        // No brief: the request is in the transcript, and briefs are not
        // bounded in size.
        let tasks = stmt
            .query_map(params![worker_id, task_limit], |r| {
                let result: Option<String> = r.get(4)?;
                let summary = result
                    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                    .and_then(|v| {
                        v["summary"]
                            .as_str()
                            .map(|s| clip(s, HISTORY_SUMMARY_CHARS))
                    });
                Ok(json!({
                    "task_id": r.get::<_, String>(0)?,
                    "title": r.get::<_, String>(1)?,
                    "status": r.get::<_, String>(2)?,
                    "created_at": r.get::<_, i64>(3)?,
                    "result_summary": summary,
                    "started_at": r.get::<_, Option<i64>>(5)?,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        let request_count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM inbox_items i JOIN tasks t ON t.id=i.task_id
             WHERE t.worker_id=?1",
            [worker_id],
            |r| r.get(0),
        )?;
        let mut stmt = self.conn.prepare(
            "SELECT request_id, task_id, kind, payload_json, status, created_at, answered_at
             FROM (
                 SELECT i.request_id, i.task_id, i.kind, i.payload_json, i.status,
                        i.created_at, i.answered_at, i.rowid AS seq
                 FROM inbox_items i JOIN tasks t ON t.id=i.task_id
                 WHERE t.worker_id=?1 ORDER BY i.created_at DESC, i.rowid DESC LIMIT ?2)
             ORDER BY created_at, seq",
        )?;
        let requests = stmt
            .query_map(params![worker_id, request_limit], |r| {
                let payload: String = r.get(3)?;
                let summary = serde_json::from_str::<Value>(&payload).ok().and_then(|v| {
                    v["summary"]
                        .as_str()
                        .map(|s| clip(s, HISTORY_SUMMARY_CHARS))
                });
                Ok(json!({
                    "request_id": r.get::<_, String>(0)?,
                    "task_id": r.get::<_, Option<String>>(1)?,
                    "kind": r.get::<_, String>(2)?,
                    "summary": summary,
                    "status": r.get::<_, String>(4)?,
                    "created_at": r.get::<_, i64>(5)?,
                    "answered_at": r.get::<_, Option<i64>>(6)?,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        // Each list is cut on its own, which is simpler than one budget
        // shared by time across two lists in different orders. The tasks may
        // take half of the budget, so the requests always keep room, and the
        // requests take whatever the tasks leave.
        let (tasks, task_bytes, tasks_cut) = newest_within(tasks, byte_budget / 2);
        let (requests, _, requests_cut) =
            newest_within(requests, byte_budget.saturating_sub(task_bytes));
        let tasks_omitted = (task_count - task_limit).max(0) + tasks_cut;
        let requests_omitted = (request_count - request_limit).max(0) + requests_cut;
        context["tasks"] = json!(tasks);
        context["requests"] = json!(requests);
        if tasks_omitted > 0 {
            context["tasks_omitted"] = json!(tasks_omitted);
        }
        if requests_omitted > 0 {
            context["requests_omitted"] = json!(requests_omitted);
        }
        Ok(())
    }

    pub fn worker_context(&self, worker_id: &str) -> StoreResult<Value> {
        let row = self
            .conn
            .query_row(
                "SELECT title, repo_path, rex_session_label, host FROM workers WHERE id=?1",
                [worker_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()?;
        let Some((title, repo_path, label, host)) = row else {
            return rejected("not_found", "worker not found");
        };
        let agent_label: Option<String> = self
            .conn
            .query_row(
                "SELECT label FROM worker_blocks
                 WHERE worker_id=?1 AND kind='agent' AND state='open'
                 ORDER BY created_at DESC, rowid DESC LIMIT 1",
                [worker_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(json!({
            "worker_id": worker_id,
            "title": title,
            "repo_path": repo_path,
            "rex_session_label": label.unwrap_or_else(|| rex_session_label(worker_id)),
            "host": host,
            "worktree_path": self.worker_worktree(worker_id)?,
            "agent_label": agent_label,
            "blocks": self.worker_blocks(worker_id)?,
        }))
    }

    pub fn worker_blocks(&self, worker_id: &str) -> StoreResult<Value> {
        Ok(json!(
            self.all_open_blocks()?
                .into_iter()
                .filter(|b| b["worker_id"] == worker_id)
                .collect::<Vec<_>>()
        ))
    }

    fn all_open_blocks(&self) -> StoreResult<Vec<Value>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, worker_id, kind, name, label, command_json, cwd, state, attempt_id, created_at,
                    rex_block_id, program_state, program_kind, program_msg, program_app,
                    program_title, program_progress, pwd, title, resume_json, last_event_at
             FROM worker_blocks WHERE state='open'
             ORDER BY CASE kind WHEN 'agent' THEN 0 ELSE 1 END, created_at ASC, rowid ASC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(json!({
                    "block_id": r.get::<_, String>(0)?,
                    "worker_id": r.get::<_, String>(1)?,
                    "kind": r.get::<_, String>(2)?,
                    "name": r.get::<_, String>(3)?,
                    "label": r.get::<_, String>(4)?,
                    "command": r.get::<_, Option<String>>(5)?
                        .and_then(|v| serde_json::from_str::<Value>(&v).ok()),
                    "cwd": r.get::<_, Option<String>>(6)?,
                    "state": r.get::<_, String>(7)?,
                    "attempt_id": r.get::<_, Option<String>>(8)?,
                    "created_at": r.get::<_, i64>(9)?,
                    "rex_block_id": r.get::<_, Option<String>>(10)?,
                    "program_state": r.get::<_, Option<String>>(11)?,
                    "program_kind": r.get::<_, Option<String>>(12)?,
                    "program_msg": r.get::<_, Option<String>>(13)?,
                    "program_app": r.get::<_, Option<String>>(14)?,
                    "program_title": r.get::<_, Option<String>>(15)?,
                    "program_progress": r.get::<_, Option<i64>>(16)?,
                    "pwd": r.get::<_, Option<String>>(17)?,
                    "title": r.get::<_, Option<String>>(18)?,
                    "resume": r.get::<_, Option<String>>(19)?
                        .and_then(|v| serde_json::from_str::<Value>(&v).ok()),
                    "last_event_at": r.get::<_, Option<i64>>(20)?,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn open_block_handles(&self, host: &str) -> StoreResult<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT b.id, b.handle FROM worker_blocks b JOIN workers w ON w.id=b.worker_id
             WHERE b.state='open' AND w.rex_state != 'missing' AND w.host=?1 ORDER BY b.updated_at DESC",
        )?;
        let rows = stmt
            .query_map([host], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn open_sidecar(&self, worker_id: &str, name: &str) -> StoreResult<Option<Value>> {
        let blocks = self.worker_blocks(worker_id)?;
        Ok(blocks.as_array().and_then(|rows| {
            rows.iter()
                .find(|b| b["kind"] == "sidecar" && b["name"] == name)
                .cloned()
        }))
    }

    pub fn record_sidecar(&mut self, record: SidecarRecord<'_>) -> StoreResult<Value> {
        let id = new_id("block");
        let now = now_secs();
        self.conn.execute(
            "UPDATE workers SET rex_session_label=?2,
             rex_session_id=COALESCE(?4, rex_session_id), rex_state='online',
             last_seen_at=?3, updated_at=?3 WHERE id=?1",
            params![
                record.worker_id,
                record.session_label,
                now,
                record.rex_session_id
            ],
        )?;
        self.conn.execute(
            "INSERT INTO worker_blocks
             (id, worker_id, kind, name, label, handle, command_json, cwd, state, rex_block_id, created_at, updated_at)
             VALUES (?1,?2,'sidecar',?3,?4,?5,?6,?7,'open',?9,?8,?8)",
            params![
                id,
                record.worker_id,
                record.name,
                record.label,
                record.handle,
                record.command.to_string(),
                record.cwd,
                now,
                record.rex_block_id
            ],
        )?;
        Ok(json!({
            "block_id": id, "worker_id": record.worker_id, "kind": "sidecar",
            "name": record.name, "label": record.label,
            "command": record.command, "cwd": record.cwd, "state": "open",
        }))
    }

    pub fn get_block(&self, block_id: &str) -> StoreResult<Value> {
        let row = self
            .conn
            .query_row(
                "SELECT id, worker_id, kind, name, label, handle, command_json, cwd, state
                 FROM worker_blocks WHERE id=?1",
                [block_id],
                |r| {
                    Ok(json!({
                        "block_id": r.get::<_, String>(0)?,
                        "worker_id": r.get::<_, String>(1)?,
                        "kind": r.get::<_, String>(2)?,
                        "name": r.get::<_, String>(3)?,
                        "label": r.get::<_, String>(4)?,
                        "handle": r.get::<_, String>(5)?,
                        "command": r.get::<_, Option<String>>(6)?
                            .and_then(|v| serde_json::from_str::<Value>(&v).ok()),
                        "cwd": r.get::<_, Option<String>>(7)?,
                        "state": r.get::<_, String>(8)?,
                    }))
                },
            )
            .optional()?;
        match row {
            Some(v) => Ok(v),
            None => rejected("not_found", "block not found"),
        }
    }

    /// Open agent blocks of the worker's earlier interactive attempts. Their
    /// Claude Code may still sit at its prompt on the worker's session.
    pub fn open_interactive_agent_blocks(
        &self,
        worker_id: &str,
    ) -> StoreResult<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT b.id, b.handle FROM worker_blocks b JOIN attempts a ON a.id=b.attempt_id
             WHERE b.worker_id=?1 AND b.kind='agent' AND b.state='open' AND a.interactive=1",
        )?;
        let rows = stmt
            .query_map([worker_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Reports a finished interactive attempt whose block could not be
    /// closed: its Claude Code may still be waiting at its prompt.
    pub fn alert_agent_block_left_open(&mut self, handle: &str, error: &str) -> StoreResult<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let task_id: Option<String> = tx
            .query_row(
                "SELECT a.task_id FROM worker_blocks b JOIN attempts a ON a.id=b.attempt_id
                 WHERE b.handle=?1 AND b.kind='agent'",
                [handle],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(task_id) = task_id {
            Self::alert_worker_once(
                &tx,
                &format!("left-open:{handle}"),
                &task_id,
                &format!(
                    "finished, but its Claude Code block could not be closed ({error}). Close it in Rex."
                ),
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn mark_block_closed(&mut self, block_id: &str) -> StoreResult<()> {
        self.conn.execute(
            "UPDATE worker_blocks SET state='closed', updated_at=?2 WHERE id=?1",
            params![block_id, now_secs()],
        )?;
        Ok(())
    }

    /// Agent blocks beyond the newest `keep`, for pruning before a
    /// follow-up attempt starts. Sidecars are never pruned here.
    pub fn stale_agent_blocks(
        &self,
        worker_id: &str,
        keep: usize,
    ) -> StoreResult<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, handle FROM worker_blocks
             WHERE worker_id=?1 AND kind='agent' AND state='open'
             ORDER BY created_at DESC, rowid DESC",
        )?;
        let rows = stmt
            .query_map([worker_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows.into_iter().skip(keep).collect())
    }

    pub fn end_standby(&mut self, task_id: &str) -> StoreResult<Value> {
        let tx = self.conn.transaction()?;
        if tx.execute(
            "UPDATE tasks SET keep_worker=0 WHERE id=?1 AND keep_worker=1 AND status='done'",
            [task_id],
        )? == 0
        {
            return rejected("conflict", "task is not waiting for follow-up");
        }
        Self::event(&tx, "worker_standby_ended", &json!({"task_id":task_id}))?;
        tx.commit()?;
        Ok(json!({"ok":true}))
    }

    pub fn list_workers(&self, space: &SpaceId) -> StoreResult<Value> {
        let mut stmt = self.conn.prepare(concat!(
            "SELECT w.id, w.title, w.repo_path, w.updated_at, w.host, w.rex_session_label,
                    w.rex_session_id, w.rex_state, w.adopted, w.client_count, w.last_seen_at, w.restored_at,
                    latest.id, latest.title, latest.status,
                    (SELECT COUNT(*) FROM tasks t WHERE t.worker_id=w.id AND t.status='queued'),
                    (SELECT a.agent_state FROM attempts a JOIN tasks t ON t.id=a.task_id
                     WHERE t.worker_id=w.id ORDER BY a.slot_released_at IS NULL DESC, t.enqueue_seq DESC, a.attempt_no DESC LIMIT 1),
                    latest.seen_revision >= latest.revision OR latest.archived,
                    CASE WHEN live.id IS NULL THEN latest.worker_cmd_json ELSE live.worker_cmd_json END,
                    live.id, ",
            standby_task_sql!("latest"),
            // An interactive standby whose block is already closed (by
            // hand, or by the standby cap) is not waiting at a prompt;
            // do not claim it is. Process-mode standby has no block and
            // keeps its meaning: kept for follow-up.
            " AND live.id IS NULL
              AND NOT EXISTS (SELECT 1 FROM attempts ia
                   WHERE ia.task_id=latest.id AND ia.interactive=1
                     AND ia.exit_reason='reported_and_stopped'
                     AND NOT EXISTS (SELECT 1 FROM worker_blocks ib
                          WHERE ib.attempt_id=ia.id AND ib.kind='agent'
                            AND ib.state='open')),
                    live.title, live.status
             FROM workers w
             LEFT JOIN tasks latest ON latest.id=(SELECT t.id FROM tasks t WHERE t.worker_id=w.id
                 ORDER BY t.enqueue_seq DESC LIMIT 1)
             LEFT JOIN tasks live ON live.id=(SELECT t.id FROM tasks t JOIN attempts a ON a.task_id=t.id
                 WHERE t.worker_id=w.id AND a.slot_released_at IS NULL LIMIT 1)
             WHERE w.archived=0 AND w.space_id=?1 ORDER BY w.updated_at DESC",
        ))?;
        let rows = stmt
            .query_map([space.as_str()], |r| {
                Ok(json!({
                    "worker_id": r.get::<_, String>(0)?,
                    "title": r.get::<_, String>(1)?,
                    "repo_path": r.get::<_, Option<String>>(2)?,
                    "updated_at": r.get::<_, i64>(3)?,
                    "host": r.get::<_, String>(4)?,
                    "rex_session_label": r.get::<_, Option<String>>(5)?,
                    "rex_session_id": r.get::<_, Option<String>>(6)?,
                    "rex_state": r.get::<_, String>(7)?,
                    "adopted": r.get::<_, i64>(8)? != 0,
                    "client_count": r.get::<_, i64>(9)?,
                    "last_seen_at": r.get::<_, Option<i64>>(10)?,
                    "restored_at": r.get::<_, Option<i64>>(11)?,
                    "provider": r.get::<_, Option<String>>(18)?.map(|raw| {
                        let argv = serde_json::from_str::<Vec<String>>(&raw).unwrap_or_default();
                        crate::worker_provider(&argv)
                    }),
                    "active_task_id": r.get::<_, Option<String>>(19)?,
                    "active_task_title": r.get::<_, Option<String>>(21)?,
                    "active_task_status": r.get::<_, Option<String>>(22)?,
                    "standby": r.get::<_, Option<bool>>(20)?.unwrap_or(false),
                    "latest_task_id": r.get::<_, Option<String>>(12)?,
                    "latest_task_title": r.get::<_, Option<String>>(13)?,
                    "latest_task_status": r.get::<_, Option<String>>(14)?,
                    "queued": r.get::<_, i64>(15)?,
                    "agent_state": r.get::<_, Option<String>>(16)?,
                    // The detail pane shows only unarchived tasks, so an
                    // archived result could never be marked; it counts as
                    // seen instead.
                    "latest_task_seen": r.get::<_, Option<i64>>(17)?.is_some_and(|v| v != 0),
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        let blocks = self.all_open_blocks()?;
        let mut rows = rows;
        for row in &mut rows {
            let worker_id = row["worker_id"].as_str().unwrap_or("").to_string();
            if row["rex_session_label"].is_null() {
                row["rex_session_label"] = json!(rex_session_label(&worker_id));
            }
            row["blocks"] = json!(
                blocks
                    .iter()
                    .filter(|b| b["worker_id"] == worker_id.as_str())
                    .cloned()
                    .collect::<Vec<_>>()
            );
        }
        Ok(json!(rows))
    }

    fn find_block_for_rex_event(
        &self,
        rex_block_id: Option<&str>,
        host: &str,
        session_id: Option<&str>,
    ) -> StoreResult<Option<BlockMatch>> {
        let mut stmt = self.conn.prepare(
            "SELECT b.id,b.worker_id,b.attempt_id,b.program_state
            FROM worker_blocks b JOIN workers w ON w.id=b.worker_id
            WHERE b.state='open' AND w.host=?1 AND b.rex_block_id=?2 AND b.rex_block_id<>''
            AND (?3 IS NULL OR w.rex_session_id=?3) LIMIT 2",
        )?;
        let mut rows = stmt.query(params![host, rex_block_id, session_id])?;
        let Some(r) = rows.next()? else {
            return Ok(None);
        };
        let candidate = (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?);
        Ok(rows.next()?.is_none().then_some(candidate))
    }

    pub fn rex_program_status_by_handle(
        &mut self,
        host: &str,
        handle: &str,
        record: &Value,
    ) -> StoreResult<()> {
        let row=self.conn.query_row("SELECT b.rex_block_id,w.rex_session_id FROM worker_blocks b JOIN workers w ON w.id=b.worker_id WHERE b.handle=?1 AND b.state='open' AND w.host=?2",
            params![handle,host],|r|Ok((r.get::<_,Option<String>>(0)?,r.get::<_,Option<String>>(1)?))).optional()?;
        if let Some((block, session)) = row {
            self.rex_program_status(block.as_deref(), host, session.as_deref(), record)?;
        }
        Ok(())
    }

    pub fn workers_for_reconcile(&self) -> StoreResult<Vec<Value>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, host, rex_session_label, rex_session_id, rex_state
             FROM workers WHERE archived=0 AND rex_session_label IS NOT NULL",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(json!({
                    "worker_id": r.get::<_, String>(0)?,
                    "host": r.get::<_, String>(1)?,
                    "rex_session_label": r.get::<_, Option<String>>(2)?,
                    "rex_session_id": r.get::<_, Option<String>>(3)?,
                    "rex_state": r.get::<_, String>(4)?,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn mark_worker_rex_state(
        &mut self,
        worker_id: &str,
        state: &str,
        session_id: Option<&str>,
    ) -> StoreResult<()> {
        let previous: Option<(String, String, String)> = self
            .conn
            .query_row(
                "SELECT rex_state, title, space_id FROM workers WHERE id=?1",
                [worker_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let now = now_secs();
        self.conn.execute(
            "UPDATE workers SET rex_state=?2,
             rex_session_id=COALESCE(?3, rex_session_id),
             last_seen_at=CASE WHEN ?2='online' THEN ?4 ELSE last_seen_at END,
             restored_at=CASE WHEN rex_state='missing' AND ?2='online' THEN ?4 ELSE restored_at END
             WHERE id=?1",
            params![worker_id, state, session_id, now],
        )?;
        if let Some((previous, title, space)) = previous
            && previous == "missing"
            && state == "online"
        {
            self.add_reception_message(
                &SpaceId::from_generated(space),
                "reception",
                &format!("The Rex session for \"{title}\" was restored."),
                None,
            )?;
        }
        Ok(())
    }

    /// `existing` is the block list Rex returned at `listed_at`; blocks
    /// recorded since then cannot be in it and are left alone.
    pub fn reconcile_worker_blocks(
        &mut self,
        worker_id: &str,
        existing: &[(Option<String>, Option<String>)],
        listed_at: i64,
    ) -> StoreResult<()> {
        let mut stmt = self.conn.prepare(
            "SELECT id, rex_block_id, label, attempt_id FROM worker_blocks
             WHERE worker_id=?1 AND state='open' AND created_at < ?2",
        )?;
        let rows: Vec<(String, Option<String>, String, Option<String>)> = stmt
            .query_map(params![worker_id, listed_at], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<Result<_, _>>()?;
        drop(stmt);
        for (block_id, rex_block_id, label, attempt_id) in rows {
            // A reused label is ambiguous. Never replace an immutable ID.
            if !existing.iter().any(|(id, l)| {
                (rex_block_id.is_some() && id == &rex_block_id) || l.as_deref() == Some(&label)
            }) {
                self.agent_block_gone(&block_id, attempt_id.as_deref())?;
            }
        }
        Ok(())
    }

    /// Program status describes the application, not process lifetime.
    pub fn auto_resolve_unknown_from_rex(&mut self, host: &str) -> StoreResult<u32> {
        let mut stmt = self.conn.prepare(
            "SELECT a.id,t.status FROM attempts a JOIN tasks t ON t.id=a.task_id
             JOIN worker_blocks b ON b.attempt_id=a.id AND b.kind='agent'
             JOIN workers w ON w.id=b.worker_id
             WHERE a.state='unknown' AND a.slot_released_at IS NULL AND w.host=?1 AND b.state='closed'",
        )?;
        let rows: Vec<(String, String)> = stmt
            .query_map([host], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        drop(stmt);
        let mut resolved = 0;
        for (attempt_id, task_status) in rows {
            if task_status == "done" {
                self.worker_exited(&attempt_id, 0)?;
            } else {
                self.resolve_unknown(&attempt_id, "fail")?;
            }
            resolved += 1;
        }
        Ok(resolved)
    }

    pub fn rex_block_created(
        &mut self,
        rex_block_id: Option<&str>,
        host: &str,
        session_id: Option<&str>,
    ) -> StoreResult<()> {
        if let Some((block_id, worker_id, _, _)) =
            self.find_block_for_rex_event(rex_block_id, host, session_id)?
        {
            let now = now_secs();
            self.conn.execute(
                "UPDATE worker_blocks SET rex_block_id=COALESCE(?2, rex_block_id),
                 last_event_at=?3, updated_at=?3 WHERE id=?1",
                params![block_id, rex_block_id, now],
            )?;
            self.conn.execute(
                "UPDATE workers SET rex_session_id=COALESCE(?2, rex_session_id),
                 rex_state='online', last_seen_at=?3 WHERE id=?1",
                params![worker_id, session_id, now],
            )?;
        }
        Ok(())
    }

    pub fn rex_program_status(
        &mut self,
        rex_block_id: Option<&str>,
        host: &str,
        session_id: Option<&str>,
        record: &Value,
    ) -> StoreResult<()> {
        let Some((block_id, worker_id, attempt_id, previous)) =
            self.find_block_for_rex_event(rex_block_id, host, session_id)?
        else {
            return Ok(());
        };
        let state = record["state"].as_str().unwrap_or("idle");
        if !matches!(
            state,
            "idle" | "working" | "done" | "blocked" | "error" | "clear"
        ) {
            return Ok(());
        }
        let now = now_secs();
        if state == "clear" {
            self.conn.execute(
                "UPDATE worker_blocks SET program_state=NULL, program_kind=NULL,
                 program_msg=NULL, program_progress=NULL, last_event_at=?2, updated_at=?2
                 WHERE id=?1",
                params![block_id, now],
            )?;
            return Ok(());
        }
        // msg/title arrive decoded in events; tolerate base64-looking
        // values from program_status queries by leaving them as-is if
        // they are not plain text with spaces.
        let text = |key: &str| {
            record[key]
                .as_str()
                .map(|v| v.chars().take(500).collect::<String>())
        };
        self.conn.execute(
            "UPDATE worker_blocks SET rex_block_id=COALESCE(?2, rex_block_id),
             program_state=?3, program_kind=?4, program_msg=?5, program_app=?6,
             program_title=?7, program_progress=?8, last_event_at=?9, updated_at=?9
             WHERE id=?1",
            params![
                block_id,
                rex_block_id,
                state,
                text("kind"),
                text("msg"),
                text("app"),
                text("title"),
                record["progress"].as_i64(),
                now
            ],
        )?;
        self.conn.execute(
            "UPDATE workers SET rex_state='online', last_seen_at=?2 WHERE id=?1",
            params![worker_id, now],
        )?;
        if let Some(attempt_id) = &attempt_id {
            let agent_state = match (state, record["kind"].as_str()) {
                ("working", _) => "busy",
                ("blocked", Some("permission")) => "waiting_permission",
                ("blocked", _) => "waiting_question",
                ("idle" | "done" | "error", _) => "idle",
                _ => "unknown",
            };
            self.conn.execute(
                "UPDATE attempts SET agent_state=?2 WHERE id=?1 AND slot_released_at IS NULL",
                params![attempt_id, agent_state],
            )?;
        }
        if state == "blocked" && previous.as_deref() != Some("blocked") {
            let (worker_title, worker_space): (String, String) = self.conn.query_row(
                "SELECT title, space_id FROM workers WHERE id=?1",
                [&worker_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let detail = text("msg").unwrap_or_else(|| "waiting for input".into());
            let alert_key = format!("blocked:{block_id}:{now}");
            let inserted = self.conn.execute(
                "INSERT OR IGNORE INTO manager_alerts(task_id, alert_key, created_at)
                 VALUES (?1, ?2, ?3)",
                params![alert_key, alert_key, now],
            )?;
            if inserted > 0 {
                self.add_reception_message(
                    &SpaceId::from_generated(worker_space),
                    "reception",
                    &format!("⚠️ \"{worker_title}\" is waiting for input: {detail}"),
                    None,
                )?;
            }
        }
        Ok(())
    }

    pub fn rex_block_metadata(
        &mut self,
        rex_block_id: Option<&str>,
        host: &str,
        session_id: Option<&str>,
        pwd: Option<&str>,
        title: Option<&str>,
        resume: Option<&Value>,
    ) -> StoreResult<()> {
        if let Some((block_id, worker_id, _, _)) =
            self.find_block_for_rex_event(rex_block_id, host, session_id)?
        {
            let now = now_secs();
            self.conn.execute(
                "UPDATE worker_blocks SET rex_block_id=COALESCE(?2, rex_block_id),
                 pwd=COALESCE(?3, pwd), title=COALESCE(?4, title),
                 resume_json=COALESCE(?5, resume_json), last_event_at=?6, updated_at=?6
                 WHERE id=?1",
                params![
                    block_id,
                    rex_block_id,
                    pwd,
                    title,
                    resume.map(std::string::ToString::to_string),
                    now
                ],
            )?;
            self.conn.execute(
                "UPDATE workers SET rex_state='online', last_seen_at=?2 WHERE id=?1",
                params![worker_id, now],
            )?;
        }
        Ok(())
    }

    pub fn rex_block_closed(
        &mut self,
        rex_block_id: Option<&str>,
        host: &str,
        session_id: Option<&str>,
    ) -> StoreResult<()> {
        if let Some((block_id, _, attempt_id, _)) =
            self.find_block_for_rex_event(rex_block_id, host, session_id)?
        {
            self.agent_block_gone(&block_id, attempt_id.as_deref())?;
        }
        Ok(())
    }

    pub fn rex_child_exited(
        &mut self,
        rex_block_id: Option<&str>,
        host: &str,
        session_id: Option<&str>,
        exit_code: i32,
    ) -> StoreResult<()> {
        if let Some((_, _, Some(attempt_id), _)) =
            self.find_block_for_rex_event(rex_block_id, host, session_id)?
        {
            self.worker_exited(&attempt_id, exit_code)?;
        }
        Ok(())
    }

    pub fn rex_session_presence(
        &mut self,
        session_id: Option<&str>,
        host: &str,
        state: &str,
        client_delta: i64,
    ) -> StoreResult<()> {
        let now = now_secs();
        self.conn.execute(
            "UPDATE workers SET rex_state=?3, last_seen_at=?4,
             client_count=MAX(0, client_count + ?5),
             restored_at=CASE WHEN rex_state='missing' AND ?3='online' THEN ?4 ELSE restored_at END
             WHERE rex_session_id=?1 AND host=?2",
            params![session_id, host, state, now, client_delta],
        )?;
        Ok(())
    }

    /// Manager attention alerts: one chat message per task that
    /// enters failed / `needs_attention`, in the space of its worker.
    pub fn manager_alerts(&mut self) -> StoreResult<()> {
        let mut stmt = self.conn.prepare(
            "SELECT t.id, t.title, t.status, COALESCE(w.space_id, 'space_default') FROM tasks t
             LEFT JOIN workers w ON w.id=t.worker_id
             WHERE t.status IN ('failed','needs_attention')
               AND t.id NOT IN (SELECT task_id FROM manager_alerts)",
        )?;
        let rows: Vec<(String, String, String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<Result<_, _>>()?;
        drop(stmt);
        // Pacing, per space: if an alert is already unread (no user
        // message since), queue further alerts instead of flooding the chat.
        for (id, title, status, space) in rows {
            self.conn.execute(
                "INSERT OR IGNORE INTO manager_alerts(task_id, created_at) VALUES (?1, ?2)",
                params![id, now_secs()],
            )?;
            let space = SpaceId::from_generated(space);
            let space_unread = {
                let (last_user, last_alert): (i64, i64) = self.conn.query_row(
                    "SELECT
                       (SELECT COALESCE(MAX(id),0) FROM reception_messages
                        WHERE role='user' AND space_id=?1),
                       (SELECT COALESCE(MAX(id),0) FROM reception_messages
                        WHERE role='reception' AND body LIKE '⚠️%' AND space_id=?1)",
                    [space.as_str()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                last_alert > last_user
            };
            if space_unread {
                let key = pending_alerts_key(&space);
                let pending = self.setting(&key)?.unwrap_or_default();
                let mut list: Vec<String> = serde_json::from_str(&pending).unwrap_or_default();
                list.push(format!("\"{title}\" {status}"));
                self.set_setting(&key, &serde_json::to_string(&list).unwrap())?;
            } else {
                self.add_reception_message(
                    &space,
                    "reception",
                    &format!("⚠️ \"{title}\" is now {status}. Check DETAIL."),
                    None,
                )?;
            }
        }
        Ok(())
    }

    pub fn adopt_worker(
        &mut self,
        space: &SpaceId,
        session: &AdoptedSession<'_>,
    ) -> StoreResult<Value> {
        let AdoptedSession {
            name,
            session_label,
            session_id,
            host,
            repo_path,
            blocks,
        } = *session;
        if let Some((existing, existing_space)) = self
            .conn
            .query_row(
                "SELECT id, space_id FROM workers
                 WHERE host=?1 AND rex_session_label=?2 AND archived=0",
                params![host, session_label],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?
        {
            if existing_space != space.as_str() {
                return rejected("conflict", "that session is already adopted");
            }
            return Ok(json!({"worker_id": existing, "adopted": true, "existing": true}));
        }
        Self::require_space(&self.conn, space)?;
        let worker_id = new_id("worker");
        let now = now_secs();
        self.conn.execute(
            "INSERT INTO workers
             (id,title,repo_path,claude_session_id,host,rex_session_label,rex_session_id,
              rex_state,adopted,last_seen_at,created_at,updated_at,space_id)
             VALUES (?1,?2,?3,?4,?5,?6,?7,'online',1,?8,?8,?8,?9)",
            params![
                worker_id,
                name,
                repo_path,
                new_uuid(),
                host,
                session_label,
                session_id,
                now,
                space.as_str()
            ],
        )?;
        for block in blocks {
            let label = block["label"].as_str().unwrap_or("");
            if label.is_empty() || label == "anchor" {
                continue;
            }
            let name = block["name"].as_str().unwrap_or(label);
            self.conn.execute(
                "INSERT OR IGNORE INTO worker_blocks
                 (id,worker_id,kind,name,label,handle,state,rex_block_id,created_at,updated_at)
                 VALUES (?1,?2,'sidecar',?3,?4,?5,'open',?6,?7,?7)",
                params![
                    new_id("block"),
                    worker_id,
                    name,
                    label,
                    block["handle"].as_str().unwrap_or(""),
                    block["rex_block_id"].as_str(),
                    now
                ],
            )?;
        }
        Ok(json!({"worker_id": worker_id, "adopted": true, "existing": false}))
    }

    pub fn rename_worker(&mut self, worker_id: &str, name: &str) -> StoreResult<()> {
        if name.trim().is_empty() || name.chars().count() > 100 {
            return rejected("invalid_argument", "name must be 1..=100 chars");
        }
        let n = self.conn.execute(
            "UPDATE workers SET title=?2, updated_at=?3 WHERE id=?1",
            params![worker_id, name.trim(), now_secs()],
        )?;
        if n == 0 {
            return rejected("not_found", "worker not found");
        }
        Ok(())
    }

    /// Records that the operator has looked at `task_id` as of `revision`.
    /// A later status change bumps the task revision, so the task reads as
    /// unseen again. The task's `updated_at` and `revision` are left alone:
    /// looking at a result is not a change to the task. Unlike other
    /// mutations it records no event: the GUI marks results as the operator
    /// reads them, and the audit log would fill with reads.
    pub fn mark_task_seen(&mut self, task_id: &str, revision: i64) -> StoreResult<()> {
        let current: Option<i64> = self
            .conn
            .query_row("SELECT revision FROM tasks WHERE id=?1", [task_id], |r| {
                r.get(0)
            })
            .optional()?;
        let Some(current) = current else {
            return rejected("not_found", "task not found");
        };
        if revision > current {
            return rejected("invalid_argument", "revision is newer than the task");
        }
        self.conn.execute(
            "UPDATE tasks SET seen_revision=?2
             WHERE id=?1 AND seen_revision < ?2",
            params![task_id, revision],
        )?;
        Ok(())
    }

    /// Host of the worker a follow-up request targets, if it names one.
    /// Follow-ups always run on their worker's host.
    pub fn assignment_host(
        &self,
        worker_id: Option<&str>,
        continuation_of_task_id: Option<&str>,
    ) -> StoreResult<Option<String>> {
        let host = if let Some(worker_id) = worker_id {
            self.conn
                .query_row(
                    "SELECT COALESCE(host,'local') FROM workers WHERE id=?1",
                    [worker_id],
                    |r| r.get(0),
                )
                .optional()?
        } else if let Some(task_id) = continuation_of_task_id {
            self.conn
                .query_row(
                    "SELECT COALESCE(w.host,'local') FROM tasks t JOIN workers w ON w.id=t.worker_id
                     WHERE t.id=?1",
                    [task_id],
                    |r| r.get(0),
                )
                .optional()?
        } else {
            None
        };
        Ok(host)
    }

    /// What one space shows: its tasks, inbox, conversation, schedules and
    /// workers. The worker limit, pause and slot counts are daemon-wide, and
    /// `spaces` lists every space with what waits in it.
    pub fn snapshot(&self, space: &SpaceId) -> StoreResult<Value> {
        // The list already holds this space's row and counts; an archived
        // space is not in it.
        let spaces = self.list_spaces()?;
        let current = match spaces.as_array().and_then(|all| {
            all.iter()
                .find(|row| row["space_id"].as_str() == Some(space.as_str()))
        }) {
            Some(row) => row.clone(),
            None => self.space(space)?,
        };
        let mut stmt = self.conn.prepare(
            "SELECT t.id, t.title, t.brief, t.repo_path, t.priority, t.enqueue_seq,
                    t.status, t.revision, t.result_json, t.created_at, t.updated_at,
                    a.id, a.attempt_no, a.state, a.agent_state, a.worktree_path,
                    a.branch, a.base_commit, t.worker_id,
                    t.seen_revision >= t.revision, a.started_at, a.ended_at,
                    i.request_id,json_extract(i.payload_json,'$.summary'),json_extract(i.answer_json,'$.text'),d.expected,
                    a.backend_handle GLOB 'rex:*', (SELECT body FROM manager_digests WHERE attempt_id=a.id),
                    a.interactive
             FROM tasks t
             LEFT JOIN attempts a ON a.task_id = t.id
                  AND a.attempt_no = (SELECT MAX(attempt_no) FROM attempts WHERE task_id = t.id)
             LEFT JOIN workers w ON w.id = t.worker_id
             LEFT JOIN decision_work d ON d.task_id=t.id
             LEFT JOIN inbox_items i ON i.request_id=d.request_id AND i.space_id=w.space_id
             WHERE t.archived = 0 AND COALESCE(w.space_id, 'space_default') = ?1
             ORDER BY t.enqueue_seq ASC",
        )?;
        let tasks = stmt
            .query_map([space.as_str()], |r| {
                Ok(json!({
                    "task_id": r.get::<_, String>(0)?,
                    "title": r.get::<_, String>(1)?,
                    "brief": r.get::<_, String>(2)?,
                    "repo_path": r.get::<_, Option<String>>(3)?,
                    "priority": r.get::<_, i64>(4)?,
                    "enqueue_seq": r.get::<_, i64>(5)?,
                    "status": r.get::<_, String>(6)?,
                    "revision": r.get::<_, i64>(7)?,
                    "result": r.get::<_, Option<String>>(8)?
                        .and_then(|s| serde_json::from_str::<Value>(&s).ok()),
                    "created_at": r.get::<_, i64>(9)?,
                    "updated_at": r.get::<_, i64>(10)?,
                    "worker_id": r.get::<_, Option<String>>(18)?,
                    // Meaningful only for done and failed tasks; a task without
                    // a result has never been seen.
                    "seen": r.get::<_, i64>(19)? != 0,
                    "decision_id":r.get::<_,Option<String>>(22)?,
                    "topic":r.get::<_,Option<String>>(23)?,
                    "choice":r.get::<_,Option<String>>(24)?,
                    "expected":r.get::<_,Option<String>>(25)?,
                    "digest":r.get::<_,Option<String>>(27)?.and_then(|v|serde_json::from_str::<Value>(&v).ok()),
                    "attempt": match r.get::<_, Option<String>>(11)? {
                        Some(id) => json!({
                            "attempt_id": id,
                            "rex_terminal":r.get::<_,Option<bool>>(26)?,
                            "interactive":r.get::<_,bool>(28)?,
                            "started_at":r.get::<_,i64>(20)?,
                            "ended_at":r.get::<_,Option<i64>>(21)?,
                            "attempt_no": r.get::<_, Option<i64>>(12)?,
                            "state": r.get::<_, Option<String>>(13)?,
                            "agent_state": r.get::<_, Option<String>>(14)?,
                            "worktree_path": r.get::<_, Option<String>>(15)?,
                            "branch": r.get::<_, Option<String>>(16)?,
                            "base_commit": r.get::<_, Option<String>>(17)?,
                        }),
                        None => Value::Null,
                    },
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);

        let mut stmt = self.conn.prepare(
            "SELECT i.request_id, i.task_id, i.attempt_id, i.kind, i.payload_json, i.revision,
                    i.created_at, CASE WHEN i.remind_at>unixepoch() THEN i.remind_at END
             FROM inbox_items i
             LEFT JOIN tasks t ON t.id = i.task_id
             LEFT JOIN workers w ON w.id = t.worker_id
             WHERE i.status='open'
               AND COALESCE(w.space_id, i.space_id) = ?1
             ORDER BY i.kind='todo', i.created_at ASC, i.rowid ASC",
        )?;
        let inbox = stmt
            .query_map([space.as_str()], |r| {
                Ok(json!({
                    "request_id": r.get::<_, String>(0)?,
                    "task_id": r.get::<_, Option<String>>(1)?,
                    "attempt_id": r.get::<_, Option<String>>(2)?,
                    "kind": r.get::<_, String>(3)?,
                    "payload": serde_json::from_str::<Value>(&r.get::<_, String>(4)?)
                        .unwrap_or(Value::Null),
                    "revision": r.get::<_, i64>(5)?,
                    "remind_at":r.get::<_, Option<i64>>(7)?,
                    "created_at": r.get::<_, i64>(6)?,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);

        let last_seq: i64 =
            self.conn
                .query_row("SELECT COALESCE(MAX(seq), 0) FROM events", [], |r| r.get(0))?;
        Ok(json!({
            "space": current,
            "spaces": spaces,
            "tasks": tasks,
            "inbox": inbox,
            "worker_limit": self.worker_limit().get(),
            "worker_limit_is_auto": self.worker_limit_setting() == WorkerLimitSetting::Auto,
            "worker_limit_auto_basis": {
                "limit": self.auto_limit.limit().get(),
                "memory_gib": self.auto_limit.memory_gib,
                "cpus": self.auto_limit.cpus,
            },
            "paused": self.paused(),
            "reserved_slots": self.reserved_slots()?,
            "unknown_attempts": self.unknown_attempts()?,
            "reception_messages": self.reception_history(space, 100)?,
            "schedules": self.list_schedules(space)?,
            "reopen_candidates": self.reopen_candidates(space)?,
            "archived_tasks": self.archived_tasks(space)?,
            "workers": self.list_workers(space)?,
            "attention": self.attention()?,
            "detail_config": self.detail_config(),
            "last_seq": last_seq,
        }))
    }

    /// What the GUI notifies about, in every active space: open inbox
    /// items, tasks that need attention, and done or failed tasks whose
    /// result is unseen. It notifies from this whichever space it shows, so
    /// each entry carries its space and the names a notification needs.
    /// (Wider than a task's `needs_attention` status.)
    fn attention(&self) -> StoreResult<Value> {
        let mut stmt = self.conn.prepare(
            "SELECT i.request_id, i.task_id, i.kind, i.payload_json,
                    COALESCE(w.space_id, i.space_id), w.title
             FROM inbox_items i
             LEFT JOIN tasks t ON t.id = i.task_id
             LEFT JOIN workers w ON w.id = t.worker_id
             JOIN spaces s ON s.id = COALESCE(w.space_id, i.space_id) AND s.archived = 0
             WHERE i.status = 'open' AND i.kind != 'todo' AND (i.remind_at IS NULL OR i.remind_at<=unixepoch())
             ORDER BY i.created_at ASC, i.rowid ASC",
        )?;
        let requests = stmt
            .query_map([], |r| {
                let payload =
                    serde_json::from_str::<Value>(&r.get::<_, String>(3)?).unwrap_or(Value::Null);
                Ok(json!({
                    "request_id": r.get::<_, String>(0)?,
                    "task_id": r.get::<_, Option<String>>(1)?,
                    "kind": r.get::<_, String>(2)?,
                    "summary": payload["summary"].as_str().unwrap_or_default(),
                    "space_id": r.get::<_, String>(4)?,
                    // None for the manager's own questions.
                    "worker": r.get::<_, Option<String>>(5)?,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        let mut stmt = self.conn.prepare(
            "SELECT t.id, t.status, s.id, COALESCE(w.title, t.title), t.title,
                    t.result_json
             FROM tasks t
             LEFT JOIN workers w ON w.id = t.worker_id
             -- A task without a worker shows in the default space, as in
             -- the snapshot.
             JOIN spaces s ON s.id = COALESCE(w.space_id, 'space_default')
                  AND s.archived = 0
             WHERE t.archived = 0
               AND (t.status = 'needs_attention'
                    OR (t.status IN ('done', 'failed') AND t.seen_revision < t.revision))
             ORDER BY t.enqueue_seq ASC",
        )?;
        let tasks = stmt
            .query_map([], |r| {
                let result = r
                    .get::<_, Option<String>>(5)?
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                    .unwrap_or(Value::Null);
                let title: String = r.get(4)?;
                Ok(json!({
                    "task_id": r.get::<_, String>(0)?,
                    "status": r.get::<_, String>(1)?,
                    "space_id": r.get::<_, String>(2)?,
                    "label": r.get::<_, String>(3)?,
                    "summary": result["summary"].as_str().unwrap_or(&title),
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(json!({"requests": requests, "tasks": tasks}))
    }

    pub fn events_since(&self, seq: i64, limit: i64) -> StoreResult<Value> {
        let limit = limit.clamp(1, 1000);
        let mut stmt = self.conn.prepare(
            "SELECT seq, event_type, payload_json, created_at FROM events
             WHERE seq > ?1 ORDER BY seq ASC LIMIT ?2",
        )?;
        let events = stmt
            .query_map(params![seq, limit], |r| {
                Ok(json!({
                    "seq": r.get::<_, i64>(0)?,
                    "type": r.get::<_, String>(1)?,
                    "payload": serde_json::from_str::<Value>(&r.get::<_, String>(2)?)
                        .unwrap_or(Value::Null),
                    "created_at": r.get::<_, i64>(3)?,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(json!({"events": events}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d() -> SpaceId {
        SpaceId::default_space()
    }

    fn enqueue(s: &mut Store, title: &str) -> String {
        s.enqueue(title, "brief", None, 0, None, None).unwrap()["task_id"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[test]
    fn schedule_fires_once_and_skips_while_pending() {
        let mut s = Store::open_in_memory().unwrap();
        let v = s
            .create_schedule(
                &d(),
                &ScheduleSpec::parse(UnvalidatedScheduleSpec {
                    title: "daily report",
                    brief: "brief",
                    repo_path: None,
                    priority: 0,
                    kind: "interval",
                    interval_secs: Some(3600),
                    daily_hhmm: None,
                    idempotency_key: None,
                })
                .unwrap(),
            )
            .unwrap();
        let id = v["schedule_id"].as_str().unwrap().to_string();
        let now = now_secs();
        s.conn
            .execute(
                "UPDATE schedules SET next_run_at=?1 WHERE id=?2",
                params![now - 10, id],
            )
            .unwrap();
        let fired = s.fire_due_schedules(now).unwrap();
        assert_eq!(fired.len(), 1);
        // Next slot advanced; forcing due again skips while task pending.
        s.conn
            .execute(
                "UPDATE schedules SET next_run_at=?1 WHERE id=?2",
                params![now - 10, id],
            )
            .unwrap();
        let fired = s.fire_due_schedules(now).unwrap();
        assert_eq!(fired, [] as [std::string::String; 0]);
        let snap = s.snapshot(&d()).unwrap();
        assert_eq!(snap["schedules"].as_array().unwrap().len(), 1);
        assert_eq!(snap["tasks"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn reception_messages_roundtrip() {
        let mut s = Store::open_in_memory().unwrap();
        s.add_reception_message(&d(), "user", "hello", None)
            .unwrap();
        s.add_reception_message(
            &d(),
            "reception",
            "Enqueued: hello",
            Some(&json!({"task_id": "task_x"})),
        )
        .unwrap();
        let hist = s.reception_history(&d(), 10).unwrap();
        assert_eq!(hist.len(), 2);
        assert_eq!(hist[0]["body"], "hello");
        assert_eq!(hist[1]["meta"]["task_id"], "task_x");
        assert!(s.add_reception_message(&d(), "bogus", "x", None).is_err());
    }

    #[test]
    fn slot_limit_includes_preparing_attempts() {
        let mut s = Store::open_in_memory().unwrap();
        s.set_worker_limit(WorkerLimitSetting::Manual(WorkerLimit::new(2).unwrap()))
            .unwrap();
        for i in 0..4 {
            enqueue(&mut s, &format!("t{i}"));
        }
        assert!(s.claim_next().unwrap().is_some());
        assert!(s.claim_next().unwrap().is_some());
        // Both attempts are still 'preparing' (dispatching): no third.
        assert!(s.claim_next().unwrap().is_none());
        assert_eq!(s.reserved_slots().unwrap(), 2);
    }

    #[test]
    fn enqueue_idempotency() {
        let mut s = Store::open_in_memory().unwrap();
        let a = s.enqueue("x", "b", None, 0, Some("k1"), None).unwrap();
        let b = s.enqueue("x", "b", None, 0, Some("k1"), None).unwrap();
        assert_eq!(a["task_id"], b["task_id"]);
        assert_eq!(b["deduplicated"], true);
    }

    #[test]
    fn priority_then_fifo_dispatch() {
        let mut s = Store::open_in_memory().unwrap();
        s.set_worker_limit(WorkerLimitSetting::Manual(WorkerLimit::new(1).unwrap()))
            .unwrap();
        enqueue(&mut s, "low");
        s.enqueue("high", "b", None, 10, None, None).unwrap();
        let claim = s.claim_next().unwrap().unwrap();
        assert_eq!(claim.title, "high");
    }

    #[test]
    fn paused_scheduler_does_not_dispatch() {
        let mut s = Store::open_in_memory().unwrap();
        enqueue(&mut s, "t");
        s.set_paused(true).unwrap();
        assert!(s.claim_next().unwrap().is_none());
    }

    #[test]
    fn transcript_context_lists_only_this_workers_history_oldest_first() {
        let mut s = Store::open_in_memory().unwrap();
        s.set_worker_limit(WorkerLimitSetting::Manual(WorkerLimit::new(4).unwrap()))
            .unwrap();
        let card = json!({"summary":"may I","decision_needed":"d","background":"b","impact":"i","recommendation":"r"});
        let mut claims = vec![];
        for title in ["mine", "other"] {
            enqueue(&mut s, title);
            let c = s.claim_next().unwrap().unwrap();
            s.ask_human(
                Some(&c.attempt_id),
                Some(&c.capability),
                "permission",
                &card,
                None,
            )
            .unwrap();
            claims.push(c);
        }
        let (mine, other) = (&claims[0], &claims[1]);
        s.ask_human(
            Some(&mine.attempt_id),
            Some(&mine.capability),
            "question",
            &card,
            None,
        )
        .unwrap();
        let v = s.worker_transcript_context(&mine.worker_id, true).unwrap();
        assert_eq!(v["session_id"], mine.claude_session_id);
        assert_eq!(v["tasks"].as_array().unwrap().len(), 1);
        assert_eq!(v["tasks"][0]["task_id"], mine.task_id);
        assert!(v["tasks"][0]["started_at"].is_number());
        assert_eq!(v["tasks"][0]["status"], "active");
        assert!(v["tasks"][0].get("brief").is_none());
        let kinds: Vec<&str> = v["requests"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["kind"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["permission", "question"]);
        assert!(
            v["requests"]
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["task_id"] == mine.task_id && r["summary"] == "may I")
        );
        assert_ne!(mine.worker_id, other.worker_id);
        let bare = s.worker_transcript_context(&mine.worker_id, false).unwrap();
        assert!(bare["tasks"].is_null() && bare["requests"].is_null());
        assert!(s.worker_transcript_context("worker_missing", true).is_err());
    }

    #[test]
    fn transcript_history_keeps_the_newest_rows_and_clips_summaries() {
        let s = Store::open_in_memory().unwrap();
        let long = "あ".repeat(HISTORY_SUMMARY_CHARS + 500);
        for worker in ["w_mine", "w_other"] {
            s.conn
                .execute(
                    "INSERT INTO workers (id, title, claude_session_id, created_at, updated_at)
                     VALUES (?1, 't', 's', 0, 0)",
                    [worker],
                )
                .unwrap();
        }
        let task = |id: &str, worker: &str, seq: i64, summary: &str| {
            let result = json!({ "summary": summary }).to_string();
            s.conn
                .execute(
                    "INSERT INTO tasks (id, title, brief, enqueue_seq, status, result_json,
                                        worker_id, created_at, updated_at)
                     VALUES (?1, ?1, 'b', ?2, 'done', ?3, ?4, 0, 0)",
                    params![id, seq, result, worker],
                )
                .unwrap();
        };
        let request = |id: &str, task: &str, at: i64, summary: &str| {
            let payload = json!({ "summary": summary }).to_string();
            s.conn
                .execute(
                    "INSERT INTO inbox_items (request_id, task_id, kind, payload_json, created_at)
                     VALUES (?1, ?2, 'question', ?3, ?4)",
                    params![id, task, payload, at],
                )
                .unwrap();
        };
        // Inserted out of order: the newest are picked by enqueue_seq and
        // by created_at, then rowid.
        task("t4", "w_mine", 4, &long);
        task("t1", "w_mine", 1, "s");
        task("t3", "w_mine", 3, "s");
        task("t2", "w_mine", 2, "s");
        task("t_other", "w_other", 5, "s");
        request("r4", "t1", 30, &long);
        request("r0", "t1", 10, "s");
        request("r1", "t1", 20, "s");
        request("r2", "t1", 20, "s");
        request("r3", "t1", 20, "s");
        request("r_other", "t_other", 40, "s");
        let ids = |v: &Value, key: &str, id: &str| -> Vec<String> {
            v[key]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r[id].as_str().unwrap().to_owned())
                .collect()
        };
        let mut v = json!({});
        s.add_worker_history(&mut v, "w_mine", 2, 3, HISTORY_BYTES)
            .unwrap();
        assert_eq!(ids(&v, "tasks", "task_id"), ["t3", "t4"]);
        assert_eq!(ids(&v, "requests", "request_id"), ["r2", "r3", "r4"]);
        assert_eq!(v["tasks_omitted"], 2);
        assert_eq!(v["requests_omitted"], 2);
        let clipped = format!("{}…", "あ".repeat(HISTORY_SUMMARY_CHARS));
        assert_eq!(v["tasks"][1]["result_summary"], clipped);
        assert_eq!(v["requests"][2]["summary"], clipped);
        assert_eq!(v["tasks"][0]["result_summary"], "s");
        let mut all = json!({});
        s.add_worker_history(&mut all, "w_mine", 4, 5, HISTORY_BYTES)
            .unwrap();
        assert_eq!(ids(&all, "tasks", "task_id"), ["t1", "t2", "t3", "t4"]);
        assert_eq!(
            ids(&all, "requests", "request_id"),
            ["r0", "r1", "r2", "r3", "r4"]
        );
        assert!(all.get("tasks_omitted").is_none() && all.get("requests_omitted").is_none());
    }

    /// A worker `w` with `tasks` tasks, each with a `title` and a result
    /// summary, and `requests` requests on its first task, each with the
    /// same summary. Task `t{n}` and request `r{n}` are the n-th oldest,
    /// counted from 0.
    fn history_store(tasks: i64, requests: i64, title: &str, summary: &str) -> Store {
        let s = Store::open_in_memory().unwrap();
        s.conn
            .execute(
                "INSERT INTO workers (id, title, claude_session_id, created_at, updated_at)
                 VALUES ('w', 't', 's', 0, 0)",
                [],
            )
            .unwrap();
        let result = json!({ "summary": summary }).to_string();
        for n in 0..tasks {
            s.conn
                .execute(
                    "INSERT INTO tasks (id, title, brief, enqueue_seq, status, result_json,
                                        worker_id, created_at, updated_at)
                     VALUES (?1, ?2, 'b', ?3, 'done', ?4, 'w', 0, 0)",
                    params![format!("t{n}"), title, n, result],
                )
                .unwrap();
        }
        for n in 0..requests {
            s.conn
                .execute(
                    "INSERT INTO inbox_items (request_id, task_id, kind, payload_json, created_at)
                     VALUES (?1, 't0', 'question', ?2, ?3)",
                    params![format!("r{n}"), result, n],
                )
                .unwrap();
        }
        s
    }

    fn history_bytes(v: &Value) -> usize {
        v["tasks"].to_string().len() + v["requests"].to_string().len()
    }

    #[test]
    fn transcript_history_keeps_the_newest_rows_within_the_byte_budget() {
        // Each control character takes 6 bytes in JSON, so a row is a
        // little over 6,000 bytes. Of 40,000 bytes the tasks may take
        // 20,000, which is 3 rows, and the requests the rest, also 3 rows.
        let s = history_store(6, 8, "t", &"\u{1}".repeat(HISTORY_SUMMARY_CHARS));
        let budget = 40_000;
        let mut v = json!({});
        s.add_worker_history(&mut v, "w", 5, 8, budget).unwrap();
        assert!(history_bytes(&v) <= budget, "{} bytes", history_bytes(&v));
        let ids = |key: &str, id: &str| -> Vec<String> {
            v[key]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r[id].as_str().unwrap().to_owned())
                .collect()
        };
        assert_eq!(ids("tasks", "task_id"), ["t3", "t4", "t5"]);
        assert_eq!(ids("requests", "request_id"), ["r5", "r6", "r7"]);
        // One task over the row limit and two over the byte budget.
        assert_eq!(v["tasks_omitted"], 3);
        assert_eq!(v["requests_omitted"], 5);
        assert_eq!(
            v["tasks"][0]["result_summary"],
            "\u{1}".repeat(HISTORY_SUMMARY_CHARS)
        );
    }

    #[test]
    fn history_rows_with_their_brackets_and_commas_stay_within_the_budget() {
        let rows: Vec<Value> = (0..5).map(|n| json!({ "n": n })).collect();
        // The array of the newest three rows, brackets and commas included.
        let three = json!(rows[2..]).to_string().len();
        for budget in three - 3..=three + 3 {
            let (kept, used, dropped) = newest_within(rows.clone(), budget);
            let size = json!(kept).to_string().len();
            assert!(size <= used && used <= budget, "{size} {used} {budget}");
            assert_eq!(kept[..], rows[5 - kept.len()..]);
            assert_eq!(usize::try_from(dropped).unwrap(), 5 - kept.len());
            assert!(kept.len() >= 2, "{budget}");
        }
        assert_eq!(newest_within(rows.clone(), 1).0, Vec::<Value>::new());
        assert_eq!(newest_within(rows, 1).2, 5);
    }

    #[test]
    fn transcript_history_of_the_largest_rows_stays_within_the_response_limit() {
        // The 8 MiB a client takes, with 64 KiB for the rest of the response.
        const {
            assert!(
                HISTORY_BYTES + crate::transcript::RESPONSE_BUDGET + 64 * 1024 < 8 * 1024 * 1024
            );
        }
        let s = history_store(
            200,
            500,
            &"\u{1}".repeat(200),
            &"\u{1}".repeat(HISTORY_SUMMARY_CHARS),
        );
        let mut unbounded = json!({});
        s.add_worker_history(&mut unbounded, "w", 200, 500, usize::MAX)
            .unwrap();
        assert!(history_bytes(&unbounded) > HISTORY_BYTES);
        let v = s.worker_transcript_context("w", true).unwrap();
        assert!(
            history_bytes(&v) <= HISTORY_BYTES,
            "{} bytes",
            history_bytes(&v)
        );
        let kept = |key: &str| v[key].as_array().unwrap().len();
        let omitted = |key: &str| usize::try_from(v[key].as_u64().unwrap_or(0)).unwrap();
        assert!(omitted("requests_omitted") > 0);
        assert_eq!(kept("tasks") + omitted("tasks_omitted"), 200);
        assert_eq!(kept("requests") + omitted("requests_omitted"), 500);
        assert_eq!(v["tasks"][kept("tasks") - 1]["task_id"], "t199");
        assert_eq!(v["requests"][kept("requests") - 1]["request_id"], "r499");
    }

    #[test]
    fn batch_answer_is_atomic_and_each_worker_acknowledges_separately() {
        let mut s = Store::open_in_memory().unwrap();
        s.set_worker_limit(WorkerLimitSetting::Manual(WorkerLimit::new(4).unwrap()))
            .unwrap();
        let other = space(&mut s, "other");
        let mut targets = vec![];
        let mut claims = vec![];
        for title in ["export", "test", "unrelated", "permission"] {
            enqueue(&mut s, title);
            let c = s.claim_next().unwrap().unwrap();
            let card = json!({"summary":"format","decision_needed":"choose","background":"export","impact":"files","recommendation":"csv"});
            let r = s
                .ask_human(
                    Some(&c.attempt_id),
                    Some(&c.capability),
                    if title == "permission" {
                        "permission"
                    } else {
                        "question"
                    },
                    &card,
                    None,
                )
                .unwrap();
            targets.push(json!({"request_id":r["request_id"],"attempt_id":c.attempt_id,"expected_revision":1}));
            claims.push(c);
        }
        let permission = targets.pop().unwrap();
        // Even a late state update cannot turn a permission into a question.
        s.progress(
            &claims[3].attempt_id,
            &claims[3].capability,
            "waiting_question",
        )
        .unwrap();
        assert!(
            s.answer_questions(&d(), &json!([targets[0], permission]), "csv")
                .is_err()
        );
        let pair = json!(&targets[..2]);
        assert!(s.answer_questions(&other, &pair, "csv").is_err());
        assert!(s.answer_questions(&d(), &pair, " ").is_err());
        assert!(
            s.answer_questions(&d(), &json!([targets[0], targets[0]]), "csv")
                .is_err()
        );
        for (k, v) in [
            ("attempt_id", json!("gone")),
            ("expected_revision", json!(2)),
        ] {
            let mut bad = pair.clone();
            bad[1][k] = v;
            assert!(s.answer_questions(&d(), &bad, "csv").is_err());
        }
        s.remind(
            &d(),
            targets[2]["request_id"].as_str().unwrap(),
            1,
            now_secs() + 60,
        )
        .unwrap();
        targets[2]["expected_revision"] = json!(2);
        assert!(s.answer_questions(&d(), &json!(&targets), "csv").is_err());
        assert_eq!(s.recent_answers(&d(), 30).unwrap(), Vec::<Value>::new());
        s.answer_questions(&d(), &pair, "csv").unwrap();
        assert!(s.answer_questions(&d(), &pair, "json").is_err());
        s.received(
            targets[0]["request_id"].as_str().unwrap(),
            &claims[0].attempt_id,
            &claims[0].capability,
        )
        .unwrap();
        let a = s.recent_answers(&d(), 30).unwrap();
        assert_eq!(a.len(), 2);
        assert!(
            a.iter()
                .all(|r| r["text"] == "csv" && r["group_id"] == targets[0]["request_id"])
        );
        assert_eq!(a.iter().filter(|r| r["received_at"].is_number()).count(), 1);
        s.report_result(
            &claims[0].attempt_id,
            &claims[0].capability,
            &json!({"summary":"exported"}),
        )
        .unwrap();
        assert_eq!(
            s.workflow_snapshot(&d()).unwrap()["reviews"][0]["last_answer"],
            json!({"question":"format","text":"csv"})
        );
        assert_eq!(
            s.snapshot(&d()).unwrap()["inbox"].as_array().unwrap().len(),
            2
        );
    }

    #[test]
    fn receipt_requires_the_right_attempt_and_progress_after_delivery() {
        let mut s = Store::open_in_memory().unwrap();
        enqueue(&mut s, "question");
        enqueue(&mut s, "another");
        s.set_worker_limit(WorkerLimitSetting::Manual(WorkerLimit::new(2).unwrap()))
            .unwrap();
        let claim = s.claim_next().unwrap().unwrap();
        let other = s.claim_next().unwrap().unwrap();
        let card = json!({"summary":"format","decision_needed":"choose","background":"export","impact":"files","recommendation":"csv",
            "choices":[{"label":"csv","expected":"table"},{"label":"json","expected":"object"}]});
        let request = s
            .ask_human(
                Some(&claim.attempt_id),
                Some(&claim.capability),
                "question",
                &card,
                None,
            )
            .unwrap();
        let id = request["request_id"].as_str().unwrap();
        assert!(
            s.received(id, &claim.attempt_id, &claim.capability)
                .is_err()
        );
        s.answer_inbox(id, 1, &json!({"text":"csv"}), "operator")
            .unwrap();
        let answer = |s: &Store| s.recent_answers(&d(), 1).unwrap()[0].clone();
        assert!(answer(&s)["received_at"].is_null());
        assert!(
            s.received(id, &other.attempt_id, &other.capability)
                .is_err()
        );
        s.progress(&claim.attempt_id, &claim.capability, "busy")
            .unwrap();
        for _ in 0..2 {
            s.received(id, &claim.attempt_id, &claim.capability)
                .unwrap();
        }
        assert!(answer(&s)["received_at"].is_number());
        assert!(answer(&s)["resumed_at"].is_null());
        s.progress(&claim.attempt_id, &claim.capability, "busy")
            .unwrap();
        assert!(answer(&s)["resumed_at"].is_number());
        s.report_result(
            &claim.attempt_id,
            &claim.capability,
            &json!({"summary":"exported"}),
        )
        .unwrap();
        assert_eq!(answer(&s)["completed"], true);
        s.worker_exited(&claim.attempt_id, 0).unwrap();
        s.received(id, &claim.attempt_id, &claim.capability)
            .unwrap();
        // The first receipt, too, may come after the exit.
        let (attempt, capability) = (&other.attempt_id, &other.capability);
        let request = s
            .ask_human(Some(attempt), Some(capability), "question", &card, None)
            .unwrap();
        let id = request["request_id"].as_str().unwrap();
        s.answer_inbox(id, 1, &json!({"text":"csv"}), "operator")
            .unwrap();
        s.worker_exited(attempt, 0).unwrap();
        s.received(id, attempt, capability).unwrap();
    }

    #[test]
    fn reminders_and_daily_cursor_are_scoped_and_do_not_hide_permissions() {
        let mut s = Store::open_in_memory().unwrap();
        let other = space(&mut s, "other");
        let card = json!({"summary":"format","decision_needed":"choose","background":"export","impact":"files","recommendation":"csv"});
        let req = s
            .ask_human_in(Some(&other), None, None, "reception_question", &card, None)
            .unwrap();
        let id = req["request_id"].as_str().unwrap();
        let seq = s.workflow_snapshot(&other).unwrap()["changes"][0]["seq"]
            .as_i64()
            .unwrap();
        assert!(s.acknowledge_day(&d(), seq).is_err());
        assert!(s.remind(&d(), id, 1, now_secs() + 60).is_err());
        s.remind(&other, id, 1, now_secs() + 60).unwrap();
        assert_eq!(s.attention().unwrap()["requests"], json!([]));
        let permission = s
            .ask_human_in(Some(&other), None, None, "permission", &card, None)
            .unwrap();
        assert!(
            s.remind(
                &other,
                permission["request_id"].as_str().unwrap(),
                1,
                now_secs() + 60
            )
            .is_err()
        );
        s.acknowledge_day(&other, seq).unwrap();
        assert_eq!(
            s.workflow_snapshot(&other).unwrap()["changes"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            s.attention().unwrap()["requests"].as_array().unwrap().len(),
            1
        );
        s.conn
            .execute(
                "UPDATE inbox_items SET remind_at=unixepoch()-1 WHERE request_id=?1",
                [id],
            )
            .unwrap();
        assert_eq!(
            s.attention().unwrap()["requests"].as_array().unwrap().len(),
            2
        );
        s.remind(&other, id, 2, now_secs() + 60).unwrap();
        s.answer_inbox(id, 3, &json!({"text":"csv"}), "operator")
            .unwrap();
        assert_eq!(s.recent_answers(&d(), 5).unwrap(), Vec::<Value>::new());
        assert_eq!(s.recent_answers(&other, 5).unwrap().len(), 1);
        assert_eq!(
            s.attention().unwrap()["requests"].as_array().unwrap().len(),
            1
        );
    }

    #[test]
    fn answer_is_single_and_revision_checked() {
        let mut s = Store::open_in_memory().unwrap();
        enqueue(&mut s, "t");
        let claim = s.claim_next().unwrap().unwrap();
        let payload = json!({
            "summary": "s", "decision_needed": "d", "background": "b",
            "impact": "i", "recommendation": "r"
        });
        let req = s
            .ask_human(
                Some(&claim.attempt_id),
                Some(&claim.capability),
                "permission",
                &payload,
                None,
            )
            .unwrap();
        let rid = req["request_id"].as_str().unwrap().to_string();
        // Stale revision rejected.
        assert!(
            s.answer_inbox(&rid, 99, &json!({"decision": "allow"}), "op")
                .is_err()
        );
        s.answer_inbox(&rid, 1, &json!({"decision": "allow"}), "op")
            .unwrap();
        // Second answer rejected.
        assert!(
            s.answer_inbox(&rid, 2, &json!({"decision": "deny"}), "op")
                .is_err()
        );
        let ans = s.inbox_answer(&rid).unwrap();
        assert_eq!(ans["answer"]["decision"], "allow");
    }

    #[test]
    fn ask_human_requires_structured_card() {
        let mut s = Store::open_in_memory().unwrap();
        enqueue(&mut s, "t");
        let claim = s.claim_next().unwrap().unwrap();
        let err = s.ask_human(
            Some(&claim.attempt_id),
            Some(&claim.capability),
            "question",
            &json!({"summary": "only"}),
            None,
        );
        assert!(err.is_err());
    }

    #[test]
    fn worker_cannot_act_for_other_attempt() {
        let mut s = Store::open_in_memory().unwrap();
        enqueue(&mut s, "a");
        enqueue(&mut s, "b");
        let c1 = s.claim_next().unwrap().unwrap();
        let c2 = s.claim_next().unwrap().unwrap();
        // c1's capability against c2's attempt must fail.
        assert!(
            s.report_result(&c2.attempt_id, &c1.capability, &json!({"summary": "x"}))
                .is_err()
        );
    }

    #[test]
    fn exit_without_report_fails_task_and_releases_slot() {
        let mut s = Store::open_in_memory().unwrap();
        s.set_worker_limit(WorkerLimitSetting::Manual(WorkerLimit::new(1).unwrap()))
            .unwrap();
        let t = enqueue(&mut s, "t");
        let claim = s.claim_next().unwrap().unwrap();
        s.confirm_spawn(&claim.operation_id, &claim.attempt_id, "123", None, None)
            .unwrap();
        s.worker_exited(&claim.attempt_id, 1).unwrap();
        assert_eq!(s.reserved_slots().unwrap(), 0);
        let snap = s.snapshot(&d()).unwrap();
        assert_eq!(snap["tasks"][0]["task_id"], t);
        assert_eq!(snap["tasks"][0]["status"], "failed");
        // Retry is possible and creates a new attempt number.
        s.retry_task(&t).unwrap();
        let claim2 = s.claim_next().unwrap().unwrap();
        assert_eq!(claim2.attempt_no, 2);
    }

    #[test]
    fn worker_todos_are_independent_and_bound_to_the_live_attempt_space() {
        let mut s = Store::open_in_memory().unwrap();
        let work = space(&mut s, "Work");
        enqueue_in(&mut s, &work, "check");
        let c = s.claim_next().unwrap().unwrap();
        assert!(s.add_worker_todo(&c.attempt_id, "wrong", "no").is_err());
        s.add_worker_todo(&c.attempt_id, &c.capability, "Review notes")
            .unwrap();
        s.report_result(&c.attempt_id, &c.capability, &json!({"summary":"ok"}))
            .unwrap();
        s.worker_exited(&c.attempt_id, 0).unwrap();
        assert!(
            s.add_worker_todo(&c.attempt_id, &c.capability, "too late")
                .is_err()
        );
        assert_eq!(s.snapshot(&d()).unwrap()["inbox"], json!([]));
        let snap = s.snapshot(&work).unwrap();
        let todo = &snap["inbox"][0];
        assert_eq!(todo["payload"]["summary"], "Review notes");
        assert!(todo["task_id"].is_null() && todo["attempt_id"].is_null());
        assert_eq!(snap["workers"][0]["standby"], false);
    }

    #[test]
    fn standby_waits_for_exit_and_preserves_the_worker_without_a_slot() {
        let mut s = Store::open_in_memory().unwrap();
        let req = EnqueueRequest::parse(UnvalidatedEnqueueRequest {
            title: "draft",
            brief: "write",
            ..UnvalidatedEnqueueRequest::default()
        })
        .unwrap();
        s.enqueue_request_with_cmd(req, None, None, true).unwrap();
        let c = s.claim_next().unwrap().unwrap();
        s.report_result(&c.attempt_id, &c.capability, &json!({"summary":"ok"}))
            .unwrap();
        let workers = s.list_workers(&d()).unwrap();
        assert_eq!(workers[0]["active_task_id"], c.task_id);
        assert_eq!(workers[0]["standby"], false);
        s.worker_exited(&c.attempt_id, 0).unwrap();
        let snap = s.snapshot(&d()).unwrap();
        assert_eq!(snap["reserved_slots"], 0);
        assert_eq!(snap["workers"][0]["standby"], true);
        s.end_standby(&c.task_id).unwrap();
        assert_eq!(s.list_workers(&d()).unwrap()[0]["standby"], false);
        let follow = EnqueueRequest::parse(UnvalidatedEnqueueRequest {
            title: "revise",
            brief: "edit",
            continuation_of_task_id: Some(&c.task_id),
            ..UnvalidatedEnqueueRequest::default()
        })
        .unwrap();
        let next = s
            .enqueue_request_with_cmd(follow, None, None, false)
            .unwrap();
        assert_eq!(next["worker_id"], snap["workers"][0]["worker_id"]);
    }

    #[test]
    fn report_then_exit_is_done() {
        let mut s = Store::open_in_memory().unwrap();
        enqueue(&mut s, "t");
        let claim = s.claim_next().unwrap().unwrap();
        s.report_result(
            &claim.attempt_id,
            &claim.capability,
            &json!({"summary": "done"}),
        )
        .unwrap();
        s.worker_exited(&claim.attempt_id, 0).unwrap();
        let snap = s.snapshot(&d()).unwrap();
        assert_eq!(snap["tasks"][0]["status"], "done");
        assert_eq!(
            s.digest_input(&claim.attempt_id).unwrap().unwrap()["summary"],
            "done"
        );
        s.save_digest(&claim.attempt_id, &json!({"lead":"ready"}))
            .unwrap();
        let updated = s.snapshot(&d()).unwrap();
        assert_eq!(updated["tasks"][0]["digest"]["lead"], "ready");
        assert_eq!(
            updated["tasks"][0]["revision"],
            snap["tasks"][0]["revision"]
        );
        assert_eq!(updated["tasks"][0]["result"]["summary"], "done");
        assert_eq!(
            s.workflow_snapshot(&d()).unwrap()["reviews"][0]["digest"]["lead"],
            "ready"
        );
        assert_eq!(snap["reserved_slots"], 0);
    }

    #[test]
    fn seen_result_reads_unseen_again_after_a_retry() {
        let mut s = Store::open_in_memory().unwrap();
        let t = enqueue(&mut s, "t");
        let claim = s.claim_next().unwrap().unwrap();
        s.confirm_spawn(&claim.operation_id, &claim.attempt_id, "123", None, None)
            .unwrap();
        s.worker_exited(&claim.attempt_id, 1).unwrap();
        let snap = s.snapshot(&d()).unwrap();
        assert_eq!(snap["tasks"][0]["status"], "failed");
        assert_eq!(snap["tasks"][0]["seen"], false);
        assert_eq!(snap["workers"][0]["latest_task_seen"], false);

        let revision = snap["tasks"][0]["revision"].as_i64().unwrap();
        assert!(s.mark_task_seen(&t, revision + 1).is_err());
        s.mark_task_seen(&t, revision).unwrap();
        let snap = s.snapshot(&d()).unwrap();
        assert_eq!(snap["tasks"][0]["seen"], true);
        assert_eq!(snap["tasks"][0]["revision"], revision);
        assert_eq!(snap["workers"][0]["latest_task_seen"], true);

        s.retry_task(&t).unwrap();
        let snap = s.snapshot(&d()).unwrap();
        assert_eq!(snap["tasks"][0]["seen"], false);
        // An older revision never moves the mark backwards.
        s.mark_task_seen(&t, revision).unwrap();
        assert_eq!(s.snapshot(&d()).unwrap()["tasks"][0]["seen"], false);
        assert!(s.mark_task_seen("task_missing", 1).is_err());
    }

    #[test]
    fn archived_latest_result_does_not_stay_unseen() {
        let mut s = Store::open_in_memory().unwrap();
        enqueue(&mut s, "t");
        let claim = s.claim_next().unwrap().unwrap();
        s.confirm_spawn(&claim.operation_id, &claim.attempt_id, "123", None, None)
            .unwrap();
        s.worker_exited(&claim.attempt_id, 1).unwrap();
        assert_eq!(
            s.snapshot(&d()).unwrap()["workers"][0]["latest_task_seen"],
            false
        );
        s.archive_finished(0).unwrap();
        assert_eq!(
            s.snapshot(&d()).unwrap()["workers"][0]["latest_task_seen"],
            true
        );
    }

    #[test]
    fn restart_keeps_unseen_results_unseen() {
        let path = std::env::temp_dir().join(format!(
            "ryugu-seen-test-{}-{}.db",
            std::process::id(),
            random_hex(4)
        ));
        {
            let mut s = Store::open(&path, TEST_AUTO_LIMIT).unwrap();
            enqueue(&mut s, "t");
            let claim = s.claim_next().unwrap().unwrap();
            s.confirm_spawn(&claim.operation_id, &claim.attempt_id, "123", None, None)
                .unwrap();
            s.worker_exited(&claim.attempt_id, 1).unwrap();
        }
        // The backfill runs once, when the column is added; reopening must
        // not mark the result as seen.
        let s = Store::open(&path, TEST_AUTO_LIMIT).unwrap();
        assert_eq!(s.snapshot(&d()).unwrap()["tasks"][0]["seen"], false);
        drop(s);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn upgrade_counts_existing_results_as_seen() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        for (id, status) in [("task_done", "done"), ("task_queued", "queued")] {
            conn.execute(
                "INSERT INTO tasks(id, title, brief, enqueue_seq, status, revision, created_at, updated_at)
                 VALUES (?1, ?1, 'b', 1, ?2, 3, 0, 0)",
                params![id, status],
            )
            .unwrap();
        }
        let s = Store::initialize(conn, TEST_AUTO_LIMIT).unwrap();
        let snap = s.snapshot(&d()).unwrap();
        let seen = |id: &str| {
            snap["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["task_id"] == id)
                .unwrap()["seen"]
                .clone()
        };
        assert_eq!(seen("task_done"), true);
        assert_eq!(seen("task_queued"), false);
    }

    #[test]
    fn follow_up_waits_until_previous_attempt_releases_its_slot() {
        let mut s = Store::open_in_memory().unwrap();
        s.set_worker_limit(WorkerLimitSetting::Manual(WorkerLimit::new(4).unwrap()))
            .unwrap();
        let first = enqueue(&mut s, "first");
        let claim = s.claim_next().unwrap().unwrap();
        s.report_result(
            &claim.attempt_id,
            &claim.capability,
            &json!({"summary": "done"}),
        )
        .unwrap();
        s.enqueue_request(
            EnqueueRequest::parse(UnvalidatedEnqueueRequest {
                title: "follow-up",
                brief: "b",
                continuation_of_task_id: Some(&first),
                ..UnvalidatedEnqueueRequest::default()
            })
            .unwrap(),
        )
        .unwrap();
        // The first task is done, but its process still holds the slot.
        assert!(s.claim_next().unwrap().is_none());
        s.worker_exited(&claim.attempt_id, 0).unwrap();
        assert_eq!(s.claim_next().unwrap().unwrap().title, "follow-up");
    }

    #[test]
    fn cancel_during_spawn_ends_cancelled() {
        let mut s = Store::open_in_memory().unwrap();
        let t = enqueue(&mut s, "t");
        let claim = s.claim_next().unwrap().unwrap();
        s.cancel_task(&t).unwrap();
        s.fail_spawn(&claim.operation_id, &claim.attempt_id, "spawn failed")
            .unwrap();
        s.set_attempt_tool(&claim.attempt_id, "vibe").unwrap();
        let last = s.last_run(&claim.worker_id).unwrap().unwrap();
        assert_eq!(last.tool.as_deref(), Some("vibe"));
        assert_eq!(last.exit_reason.as_deref(), Some("spawn failed"));
        assert!(last.handle.is_none() && !last.closed);
        let snap = s.snapshot(&d()).unwrap();
        assert_eq!(snap["tasks"][0]["status"], "cancelled");
        assert_eq!(snap["reserved_slots"], 0);
    }

    #[test]
    fn dedupe_key_is_scoped_to_the_attempt() {
        let mut s = Store::open_in_memory().unwrap();
        s.set_worker_limit(WorkerLimitSetting::Manual(WorkerLimit::new(2).unwrap()))
            .unwrap();
        enqueue(&mut s, "a");
        enqueue(&mut s, "b");
        let first = s.claim_next().unwrap().unwrap();
        let second = s.claim_next().unwrap().unwrap();
        let payload = json!({
            "summary": "s", "decision_needed": "d", "background": "b",
            "impact": "i", "recommendation": "r"
        });
        let ask = |s: &mut Store, c: &Claim| {
            s.ask_human(
                Some(&c.attempt_id),
                Some(&c.capability),
                "permission",
                &payload,
                Some("Bash:npm test"),
            )
            .unwrap()
        };
        let a1 = ask(&mut s, &first);
        let a2 = ask(&mut s, &first);
        assert_eq!(a1["request_id"], a2["request_id"]);
        let b1 = ask(&mut s, &second);
        assert_ne!(a1["request_id"], b1["request_id"]);
        // Reception questions have no attempt and still share one key space.
        let r1 = s
            .ask_human(None, None, "reception_question", &payload, Some("k"))
            .unwrap();
        let r2 = s
            .ask_human(None, None, "reception_question", &payload, Some("k"))
            .unwrap();
        assert_eq!(r1["request_id"], r2["request_id"]);
    }

    #[test]
    fn a_question_sent_again_finds_the_answer_it_missed() {
        let mut s = Store::open_in_memory().unwrap();
        enqueue(&mut s, "t");
        let c = s.claim_next().unwrap().unwrap();
        let payload = json!({
            "summary": "s", "decision_needed": "d", "background": "b",
            "impact": "i", "recommendation": "r"
        });
        let ask = |s: &mut Store, kind: &str| {
            let (attempt, capability) = (Some(c.attempt_id.as_str()), Some(c.capability.as_str()));
            let asked = s.ask_human(attempt, capability, kind, &payload, Some(kind));
            asked.unwrap()["request_id"].as_str().unwrap().to_owned()
        };
        let answer = |s: &mut Store, id: &str| {
            s.answer_inbox(id, 1, &json!({"text": "yes"}), "operator")
                .unwrap();
        };
        let first = ask(&mut s, "question");
        answer(&mut s, &first);
        assert_eq!(ask(&mut s, "question"), first);
        s.received(&first, &c.attempt_id, &c.capability).unwrap();
        let second = ask(&mut s, "question");
        assert_ne!(second, first);
        // An answered permission is for the call it was asked for.
        let permission = ask(&mut s, "permission");
        answer(&mut s, &permission);
        assert_ne!(ask(&mut s, "permission"), permission);
        // A restart gives up on the worker: what it closed is not opened again.
        let permission = ask(&mut s, "permission");
        s.reconcile_on_startup().unwrap();
        assert_ne!(ask(&mut s, "permission"), permission);
        assert_eq!(ask(&mut s, "question"), second);
        let (attempt, capability) = (Some(c.attempt_id.as_str()), Some(c.capability.as_str()));
        let card = s.inbox_answer_authorized(&second, attempt, capability);
        assert_eq!(card.unwrap()["status"], "expired");
    }

    #[test]
    fn only_the_same_report_is_taken_twice() {
        let mut s = Store::open_in_memory().unwrap();
        enqueue(&mut s, "t");
        let c = s.claim_next().unwrap().unwrap();
        let report = |s: &mut Store, summary: &str| {
            s.report_result(&c.attempt_id, &c.capability, &json!({"summary": summary}))
        };
        assert!(report(&mut s, "one").unwrap().get("repeated").is_none());
        let revision = s.snapshot(&d()).unwrap()["tasks"][0]["revision"].clone();
        assert_eq!(report(&mut s, "one").unwrap()["repeated"], true);
        assert_eq!(s.snapshot(&d()).unwrap()["tasks"][0]["revision"], revision);
        assert!(matches!(
            report(&mut s, "two"),
            Err(StoreError::Rejected("conflict", _))
        ));
    }

    #[test]
    fn a_report_brings_its_todos_once() {
        let mut s = Store::open_in_memory().unwrap();
        let work = space(&mut s, "Work");
        enqueue(&mut s, "t");
        let c = s.claim_next().unwrap().unwrap();
        let report = |s: &mut Store, todos: Value| {
            let result = json!({"summary": "s", "todos": todos});
            s.report_result(&c.attempt_id, &c.capability, &result)
        };
        for wrong in [json!("one"), json!(["one", " "])] {
            assert!(report(&mut s, wrong).is_err());
        }
        let titles = |s: &Store, space: &SpaceId| {
            let snapshot = s.snapshot(space).unwrap();
            let inbox = snapshot["inbox"].as_array().unwrap().iter();
            let mut titles: Vec<_> = inbox.map(|i| i["payload"]["summary"].clone()).collect();
            titles.sort_by_cached_key(Value::to_string);
            titles
        };
        assert_eq!(titles(&s, &d()).len(), 0);
        report(&mut s, json!(["one", "two"])).unwrap();
        assert_eq!(titles(&s, &d()), ["one", "two"]);
        let snapshot = s.snapshot(&d()).unwrap();
        assert!(snapshot["tasks"][0]["result"].get("todos").is_none());
        let closed = snapshot["inbox"][0]["request_id"].as_str().unwrap();
        s.answer_inbox(closed, 1, &json!({"done": true}), "operator")
            .unwrap();
        // The worker may have moved before it sends the report again.
        let worker: String = s
            .conn
            .query_row("SELECT worker_id FROM tasks", [], |r| r.get(0))
            .unwrap();
        s.move_worker(&worker, &work).unwrap();
        report(&mut s, json!(["one", "two", "three"])).unwrap();
        assert_eq!(titles(&s, &d()).len(), 1);
        assert_eq!(titles(&s, &work), ["three"]);
    }

    #[test]
    fn spawn_failure_without_cancel_ends_failed() {
        let mut s = Store::open_in_memory().unwrap();
        enqueue(&mut s, "t");
        let claim = s.claim_next().unwrap().unwrap();
        s.fail_spawn(&claim.operation_id, &claim.attempt_id, "spawn failed")
            .unwrap();
        assert_eq!(s.snapshot(&d()).unwrap()["tasks"][0]["status"], "failed");
    }

    #[test]
    fn old_global_dedupe_index_is_dropped_on_open() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        conn.execute_batch(
            "CREATE UNIQUE INDEX inbox_open_dedupe ON inbox_items(dedupe_key)
             WHERE dedupe_key IS NOT NULL AND status = 'open';",
        )
        .unwrap();
        let s = Store::initialize(conn, TEST_AUTO_LIMIT).unwrap();
        let left: i64 = s
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='inbox_open_dedupe'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left, 0);
    }

    #[test]
    fn next_daily_keeps_hhmm_after_a_dst_gap() {
        // TZ is process-wide, so the check runs in a child test process.
        if std::env::var_os("RYUGU_TEST_TZ_CHILD").is_none() {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "store::tests::next_daily_keeps_hhmm_after_a_dst_gap",
                ])
                .env("TZ", "America/New_York")
                .env("RYUGU_TEST_TZ_CHILD", "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            // A renamed test would make the child run nothing and still pass.
            assert!(
                out.status.success() && stdout.contains("1 passed"),
                "{stdout}"
            );
            return;
        }
        // 2026-03-08 12:00 EDT; 02:30 did not exist that day.
        let now = 1_772_985_600;
        assert_eq!(next_daily(now, "02:30"), Some(now + 14 * 3600 + 30 * 60));
    }

    #[test]
    fn reconcile_blocks_dispatch_until_resolved() {
        let mut s = Store::open_in_memory().unwrap();
        enqueue(&mut s, "t1");
        enqueue(&mut s, "t2");
        let claim = s.claim_next().unwrap().unwrap();
        // Simulate daemon restart with a live attempt.
        let unknown = s.reconcile_on_startup().unwrap();
        assert_eq!(unknown, 1);
        assert!(s.claim_next().unwrap().is_none(), "dispatch must wait");
        let snap = s.snapshot(&d()).unwrap();
        assert_eq!(snap["tasks"][0]["status"], "needs_attention");
        s.resolve_unknown(&claim.attempt_id, "requeue").unwrap();
        assert!(s.claim_next().unwrap().is_some());
    }

    #[test]
    fn cancel_queued_and_active() {
        let mut s = Store::open_in_memory().unwrap();
        let t1 = enqueue(&mut s, "queued");
        assert!(s.cancel_task(&t1).unwrap().is_none());
        let t2 = enqueue(&mut s, "active");
        let claim = s.claim_next().unwrap().unwrap();
        s.confirm_spawn(&claim.operation_id, &claim.attempt_id, "42", None, None)
            .unwrap();
        assert_eq!(s.cancel_task(&t2).unwrap().as_deref(), Some("42"));
        s.worker_exited(&claim.attempt_id, -1).unwrap();
        let snap = s.snapshot(&d()).unwrap();
        let statuses: Vec<&str> = snap["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["status"].as_str().unwrap())
            .collect();
        assert_eq!(statuses, vec!["cancelled", "cancelled"]);
    }

    #[test]
    fn follow_ups_report_their_worker_host() {
        let mut s = Store::open_in_memory().unwrap();
        let remote = s
            .enqueue_request(
                EnqueueRequest::parse(UnvalidatedEnqueueRequest {
                    title: "remote task",
                    brief: "brief",
                    host: Some("build"),
                    ..UnvalidatedEnqueueRequest::default()
                })
                .unwrap(),
            )
            .unwrap();
        let worker_id = remote["worker_id"].as_str();
        let task_id = remote["task_id"].as_str();
        assert_eq!(
            s.assignment_host(worker_id, None).unwrap().as_deref(),
            Some("build")
        );
        assert_eq!(
            s.assignment_host(None, task_id).unwrap().as_deref(),
            Some("build")
        );
        assert_eq!(s.assignment_host(None, None).unwrap(), None);
        assert_eq!(
            s.assignment_host(Some("worker_missing"), None).unwrap(),
            None
        );
    }

    #[test]
    fn archive_after_a_day_preserves_live_tasks_and_restores_without_running() {
        let mut s = Store::open_in_memory().unwrap();
        let queued = enqueue(&mut s, "queued");
        let cancelled = enqueue(&mut s, "cancelled");
        s.cancel_task(&cancelled).unwrap();
        let now = now_secs();
        s.conn
            .execute("UPDATE tasks SET updated_at=?1", [now - 86_400])
            .unwrap();
        assert!(s.set_task_archived(&queued, true).is_err());
        assert_eq!(s.archive_expired(now - 1).unwrap(), 0);
        assert_eq!(s.archive_expired(now).unwrap(), 1);
        assert_eq!(s.archive_expired(now).unwrap(), 0);
        assert_eq!(s.archived_tasks(&d()).unwrap()[0]["task_id"], cancelled);
        s.set_task_archived(&cancelled, false).unwrap();
        assert_eq!(s.archive_expired(now).unwrap(), 0);
        assert_eq!(s.task_status(&cancelled).unwrap(), TaskStatus::Cancelled);
        s.set_task_archived(&cancelled, true).unwrap();
        s.retry_task(&cancelled).unwrap();
        assert_eq!(
            s.snapshot(&d()).unwrap()["tasks"].as_array().unwrap().len(),
            2
        );
    }

    #[test]
    fn finished_tasks_are_archived_per_space() {
        let mut s = Store::open_in_memory().unwrap();
        let work = space(&mut s, "Work");
        let old_work = enqueue_in(&mut s, &work, "old work")["task_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let older = enqueue(&mut s, "older");
        let newer = enqueue(&mut s, "newer");
        for (task, at) in [(&old_work, 100), (&older, 200), (&newer, 300)] {
            s.cancel_task(task).unwrap();
            s.conn
                .execute(
                    "UPDATE tasks SET updated_at=?2 WHERE id=?1",
                    params![task, at],
                )
                .unwrap();
        }
        s.archive_finished(1).unwrap();
        let archived = |s: &Store, task: &str| -> bool {
            s.conn
                .query_row("SELECT archived FROM tasks WHERE id=?1", [task], |r| {
                    r.get(0)
                })
                .unwrap()
        };
        assert!(archived(&s, &older));
        assert!(!archived(&s, &newer));
        // The oldest of all, but the only one in its space.
        assert!(!archived(&s, &old_work));
    }

    #[test]
    fn deduplicated_enqueue_keeps_the_original_worker_cmd() {
        let mut s = Store::open_in_memory().unwrap();
        let request = || {
            EnqueueRequest::parse(UnvalidatedEnqueueRequest {
                title: "t",
                brief: "b",
                idempotency_key: Some("key"),
                ..UnvalidatedEnqueueRequest::default()
            })
            .unwrap()
        };
        let first_cmd = vec!["/bin/ryugu-cli".to_string(), "codex-worker".to_string()];
        let second_cmd = vec!["second".to_string()];
        s.enqueue_request_with_cmd(request(), Some(&first_cmd), None, false)
            .unwrap();
        let again = s
            .enqueue_request_with_cmd(request(), Some(&second_cmd), None, false)
            .unwrap();
        assert_eq!(again["deduplicated"], true);
        let claim = s.claim_next().unwrap().unwrap();
        assert_eq!(claim.worker_cmd, Some(first_cmd));
        assert_eq!(s.list_workers(&d()).unwrap()[0]["provider"], "codex");
    }

    #[test]
    fn new_workers_get_kebab_names_and_continuations_reuse_worker() {
        let mut s = Store::open_in_memory().unwrap();
        let first = s
            .enqueue_request(
                EnqueueRequest::parse(UnvalidatedEnqueueRequest {
                    title: "Haskell fibonacci",
                    brief: "brief",
                    ..UnvalidatedEnqueueRequest::default()
                })
                .unwrap(),
            )
            .unwrap();
        assert_eq!(first["worker_name"], "haskell-fibonacci");
        let follow_up = s
            .enqueue_request(
                EnqueueRequest::parse(UnvalidatedEnqueueRequest {
                    title: "Report the full Haskell fibonacci source code",
                    brief: "show the code",
                    continuation_of_task_id: first["task_id"].as_str(),
                    ..UnvalidatedEnqueueRequest::default()
                })
                .unwrap(),
            )
            .unwrap();
        assert_eq!(follow_up["worker_id"], first["worker_id"]);
        assert_eq!(follow_up["worker_name"], "haskell-fibonacci");
        let snap = s.snapshot(&d()).unwrap();
        assert_eq!(snap["workers"].as_array().unwrap().len(), 1);
        assert_eq!(snap["tasks"].as_array().unwrap().len(), 2);

        let named = s
            .enqueue_request(
                EnqueueRequest::parse(UnvalidatedEnqueueRequest {
                    title: "Add authentication tests",
                    brief: "brief",
                    worker_name: Some("Auth Tests"),
                    ..UnvalidatedEnqueueRequest::default()
                })
                .unwrap(),
            )
            .unwrap();
        assert_eq!(named["worker_name"], "auth-tests");

        let fallback = s
            .enqueue_request(
                EnqueueRequest::parse(UnvalidatedEnqueueRequest {
                    title: "CSV speedup",
                    brief: "brief",
                    ..UnvalidatedEnqueueRequest::default()
                })
                .unwrap(),
            )
            .unwrap();
        assert_eq!(fallback["worker_name"], "csv-speedup");
    }

    #[test]
    fn detail_config_can_be_customized_and_reset() {
        let mut s = Store::open_in_memory().unwrap();
        assert_eq!(s.detail_config()["is_default"], true);
        assert_eq!(s.detail_config()["sections"][1], "result");
        let config = s
            .set_detail_config(&DetailConfig::parse_strings(["result", "summary"]).unwrap())
            .unwrap();
        assert_eq!(config["sections"], json!(["result", "summary"]));
        assert_eq!(config["is_default"], false);
        assert!(DetailConfig::parse_strings(["unknown"]).is_err());
        let reset = s.reset_detail_config().unwrap();
        assert_eq!(reset["is_default"], true);
        assert_eq!(
            reset["sections"],
            json!(DetailConfig::default().section_names())
        );
    }

    #[test]
    fn persistent_session_blocks_and_sidecar_snapshot() {
        let mut s = Store::open_in_memory().unwrap();
        enqueue(&mut s, "t");
        let claim = s.claim_next().unwrap().unwrap();
        let handle = format!(
            "rex:v1:{}:agent-test:{}",
            claim.rex_session_label, claim.attempt_id
        );
        s.confirm_spawn(
            &claim.operation_id,
            &claim.attempt_id,
            &handle,
            Some("session:test"),
            Some("block:test"),
        )
        .unwrap();
        // Confirming again must not duplicate the agent block.
        s.confirm_spawn(
            &claim.operation_id,
            &claim.attempt_id,
            &handle,
            Some("session:test"),
            Some("block:test"),
        )
        .unwrap();
        let command = json!(["sh", "-lc", "cargo test"]);
        let sidecar = s
            .record_sidecar(SidecarRecord {
                worker_id: &claim.worker_id,
                name: "tests",
                label: "sidecar-tests",
                handle: "rex:v1:session:sidecar-tests:sidecar-1",
                command: &command,
                cwd: "/tmp",
                session_label: &claim.rex_session_label,
                rex_session_id: Some("session:test"),
                rex_block_id: Some("block:sidecar"),
            })
            .unwrap();
        let snap = s.snapshot(&d()).unwrap();
        assert_eq!(snap["tasks"][0]["worker_id"], claim.worker_id);
        let worker = &snap["workers"][0];
        assert_eq!(worker["rex_session_label"], claim.rex_session_label);
        let blocks = worker["blocks"].as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["kind"], "agent");
        assert_eq!(blocks[1]["kind"], "sidecar");
        assert!(blocks.iter().all(|b| b.get("handle").is_none()));
        s.mark_block_closed(sidecar["block_id"].as_str().unwrap())
            .unwrap();
        assert_eq!(
            s.worker_blocks(&claim.worker_id)
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn events_have_monotonic_seq() {
        let mut s = Store::open_in_memory().unwrap();
        enqueue(&mut s, "t");
        let ev = s.events_since(0, 100).unwrap();
        let seqs: Vec<i64> = ev["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["seq"].as_i64().unwrap())
            .collect();
        assert!(seqs.windows(2).all(|w| w[0] < w[1]));
        assert_ne!(seqs, [] as [i64; 0]);
    }
    #[test]
    fn manager_submission_is_idempotent_and_turns_are_fifo() {
        let mut s = Store::open_in_memory().unwrap();
        s.set_setting(&pending_alerts_key(&d()), r#"["task failed"]"#)
            .unwrap();
        let first = s
            .submit_manager_message(&d(), "first", Some("op_first_123"), "build")
            .unwrap();
        let duplicate = s
            .submit_manager_message(&d(), "first", Some("op_first_123"), "build")
            .unwrap();
        assert_eq!(first["turn_id"], duplicate["turn_id"]);
        assert_eq!(duplicate["deduplicated"], true);
        assert_eq!(first["placement_host"], "build");
        assert!(
            s.submit_manager_message(&d(), "first", Some("op_first_123"), "local")
                .is_err()
        );
        assert!(
            s.submit_manager_message(&d(), "different", Some("op_first_123"), "build")
                .is_err()
        );
        let second = s
            .submit_manager_message(&d(), "second", Some("op_second_123"), "local")
            .unwrap();

        let history = s
            .reception_history_until(&d(), first["id"].as_i64().unwrap(), 50)
            .unwrap();
        assert_eq!(history.len(), 2);
        assert!(history[0]["body"].as_str().unwrap().contains("task failed"));
        assert_eq!(history[1]["body"], "first");

        let turn = s.claim_next_manager_turn().unwrap().unwrap();
        assert_eq!(turn.body, "first");
        assert_eq!(turn.placement_host, "build");
        assert!(s.manager_busy(&d()));
        s.finish_manager_turn(&turn.id, None).unwrap();
        let status = s.operation_status("op_first_123").unwrap();
        assert_eq!(status["found"], true);
        assert_eq!(status["turn_state"], "completed");
        let turn = s.claim_next_manager_turn().unwrap().unwrap();
        assert_eq!(turn.message_id, second["id"].as_i64().unwrap());
    }

    #[test]
    fn manager_restart_marks_running_unknown_and_keeps_queued() {
        let path = std::env::temp_dir().join(format!(
            "ryugu-manager-turn-test-{}-{}.db",
            std::process::id(),
            random_hex(4)
        ));
        {
            let mut s = Store::open(&path, TEST_AUTO_LIMIT).unwrap();
            s.submit_manager_message(&d(), "running", Some("op_running_123"), "local")
                .unwrap();
            s.submit_manager_message(&d(), "queued", Some("op_queued_123"), "build")
                .unwrap();
            assert_eq!(
                s.claim_next_manager_turn().unwrap().unwrap().body,
                "running"
            );
        }
        let mut s = Store::open(&path, TEST_AUTO_LIMIT).unwrap();
        assert_eq!(
            s.operation_status("op_running_123").unwrap()["turn_state"],
            "unknown"
        );
        assert_eq!(s.claim_next_manager_turn().unwrap().unwrap().body, "queued");
        drop(s);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn client_operation_and_schedule_idempotency_detect_conflicts() {
        let mut s = Store::open_in_memory().unwrap();
        let result = json!({"task_id": "task_1"});
        s.record_client_operation("op_comment_123", "comment_worker", "hash-a", &result)
            .unwrap();
        let duplicate = s
            .record_client_operation("op_comment_123", "comment_worker", "hash-a", &result)
            .unwrap();
        assert_eq!(duplicate["deduplicated"], true);
        assert!(
            s.record_client_operation("op_comment_123", "comment_worker", "hash-b", &result)
                .is_err()
        );

        let spec = ScheduleSpec::parse(UnvalidatedScheduleSpec {
            title: "daily",
            brief: "brief",
            repo_path: None,
            priority: 0,
            kind: "interval",
            interval_secs: Some(3600),
            daily_hhmm: None,
            idempotency_key: Some("manager:turn:0"),
        })
        .unwrap();
        let first = s.create_schedule(&d(), &spec).unwrap();
        let duplicate = s.create_schedule(&d(), &spec).unwrap();
        assert_eq!(first["schedule_id"], duplicate["schedule_id"]);
        assert_eq!(duplicate["deduplicated"], true);
    }

    #[test]
    fn terminal_target_and_attempt_context_are_pinned() {
        let mut s = Store::open_in_memory().unwrap();
        let task_id = enqueue(&mut s, "t");
        let claim = s.claim_next().unwrap().unwrap();
        s.confirm_spawn(&claim.operation_id, &claim.attempt_id, "handle", None, None)
            .unwrap();
        let target = s
            .worker_handle_for_attempt(&task_id, Some(&claim.attempt_id))
            .unwrap();
        assert_eq!(target["state"], "running");
        assert!(
            s.worker_handle_for_attempt(&task_id, Some("attempt_old"))
                .is_err()
        );
        assert_eq!(
            s.attempt_context(&claim.attempt_id).unwrap()["task_id"],
            task_id
        );
        assert!(s.attempt_context("../etc/passwd").is_err());
        assert!(s.attempt_context("attempt_missing").is_err());
    }

    fn reopen(s: Store, auto_limit: AutoLimitBasis) -> Store {
        let Store { conn, .. } = s;
        Store::initialize(conn, auto_limit).unwrap()
    }

    fn space(s: &mut Store, name: &str) -> SpaceId {
        let created = s
            .create_space(&NewSpace {
                name: SpaceName::parse(name).unwrap(),
                icon: None,
                color: None,
                instructions: "",
                default_repo_path: None,
                default_host: "local",
                worker_cap: None,
            })
            .unwrap();
        SpaceId::from_generated(created["space_id"].as_str().unwrap())
    }

    fn change_space(s: &mut Store, space: &SpaceId, changes: &SpaceChanges<'_>) -> Value {
        s.update_space(space, changes).unwrap()
    }

    #[test]
    fn space_cap_holds_its_workers_back_and_lets_others_run() {
        let mut s = Store::open_in_memory().unwrap();
        s.set_worker_limit(WorkerLimitSetting::Manual(WorkerLimit::new(4).unwrap()))
            .unwrap();
        let work = space(&mut s, "Work");
        let space_row = change_space(
            &mut s,
            &work,
            &SpaceChanges {
                worker_cap: CapChange::Set(WorkerLimit::new(1).unwrap()),
                ..SpaceChanges::default()
            },
        );
        assert_eq!(space_row["worker_cap"], 1);
        let first = enqueue_in(&mut s, &work, "work one");
        enqueue_in(&mut s, &work, "work two");
        enqueue_in(&mut s, &work, "work three");
        let home = enqueue(&mut s, "home task");

        let a = s.claim_next().unwrap().unwrap();
        assert_eq!(a.task_id, first["task_id"].as_str().unwrap());
        // The other work tasks were queued first, yet the cap passes them
        // over for the default space's task.
        let b = s.claim_next().unwrap().unwrap();
        assert_eq!(b.task_id, home);
        assert!(s.claim_next().unwrap().is_none());

        // A freed slot in the space lets the next of its tasks run.
        s.report_result(&a.attempt_id, &a.capability, &json!({"summary": "ok"}))
            .unwrap();
        s.worker_exited(&a.attempt_id, 0).unwrap();
        let c = s.claim_next().unwrap().unwrap();
        assert_eq!(c.title, "work two");

        // Removing the cap lets the last one run beside it.
        change_space(
            &mut s,
            &work,
            &SpaceChanges {
                worker_cap: CapChange::Clear,
                ..SpaceChanges::default()
            },
        );
        assert_eq!(s.claim_next().unwrap().unwrap().title, "work three");
    }

    #[test]
    fn spaces_move_in_the_rail_and_mute() {
        let mut s = Store::open_in_memory().unwrap();
        let a = space(&mut s, "A");
        space(&mut s, "B");
        change_space(
            &mut s,
            &a,
            &SpaceChanges {
                position: Some(99),
                muted: Some(true),
                ..SpaceChanges::default()
            },
        );
        let names = |s: &Store| {
            s.list_spaces()
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v["name"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&s), ["default", "B", "A"]);
        assert_eq!(s.space(&a).unwrap()["muted"], true);
        change_space(
            &mut s,
            &a,
            &SpaceChanges {
                position: Some(0),
                ..SpaceChanges::default()
            },
        );
        assert_eq!(names(&s), ["A", "default", "B"]);
        // Muting stays until it is changed.
        assert_eq!(s.space(&a).unwrap()["muted"], true);
    }

    #[test]
    fn archive_needs_an_idle_space_and_hides_it() {
        let mut s = Store::open_in_memory().unwrap();
        assert!(matches!(
            s.archive_space(&d()).unwrap_err(),
            StoreError::Rejected("invalid_argument", _)
        ));
        let work = space(&mut s, "Work");
        let task = enqueue_in(&mut s, &work, "still queued");
        assert!(matches!(
            s.archive_space(&work).unwrap_err(),
            StoreError::Rejected("conflict", _)
        ));
        let task_id = task["task_id"].as_str().unwrap();
        s.cancel_task(task_id).unwrap();
        // A question of its manager, a manager turn and a worker that still
        // holds its slot each keep it too.
        let question = s
            .ask_human_in(
                Some(&work),
                None,
                None,
                "reception_question",
                &reception_payload(),
                None,
            )
            .unwrap();
        assert!(matches!(
            s.archive_space(&work).unwrap_err(),
            StoreError::Rejected("conflict", _)
        ));
        s.answer_inbox(
            question["request_id"].as_str().unwrap(),
            1,
            &json!({"text": "fine"}),
            "op",
        )
        .unwrap();
        s.submit_manager_message(&work, "hello", None, "local")
            .unwrap();
        assert!(matches!(
            s.archive_space(&work).unwrap_err(),
            StoreError::Rejected("conflict", _)
        ));
        let turn = s.claim_next_manager_turn().unwrap().unwrap();
        s.finish_manager_turn(&turn.id, None).unwrap();
        enqueue_in(&mut s, &work, "finishing");
        let claim = s.claim_next().unwrap().unwrap();
        s.report_result(
            &claim.attempt_id,
            &claim.capability,
            &json!({"summary": "ok"}),
        )
        .unwrap();
        assert!(matches!(
            s.archive_space(&work).unwrap_err(),
            StoreError::Rejected("conflict", _)
        ));
        s.worker_exited(&claim.attempt_id, 0).unwrap();
        let schedule = s
            .create_schedule(
                &work,
                &ScheduleSpec::parse(UnvalidatedScheduleSpec {
                    title: "nightly",
                    brief: "brief",
                    repo_path: None,
                    priority: 0,
                    kind: "interval",
                    interval_secs: Some(3600),
                    daily_hhmm: None,
                    idempotency_key: None,
                })
                .unwrap(),
            )
            .unwrap();
        s.archive_space(&work).unwrap();
        assert!(s.resolve_space("Work").is_err());
        assert_eq!(s.list_spaces().unwrap().as_array().unwrap().len(), 1);
        // Its schedules wait instead of firing.
        let now = now_secs();
        s.conn
            .execute(
                "UPDATE schedules SET next_run_at=?1 WHERE id=?2",
                params![now - 10, schedule["schedule_id"].as_str().unwrap()],
            )
            .unwrap();
        assert_eq!(s.fire_due_schedules(now).unwrap(), Vec::<String>::new());
        // Work sent by id into the archived space is refused, not left to wait unseen.
        assert!(matches!(
            s.retry_task(task_id).unwrap_err(),
            StoreError::Rejected("conflict", _)
        ));
        let worker_id = task["worker_id"].as_str().unwrap();
        assert!(matches!(
            s.require_worker_space_active(worker_id).unwrap_err(),
            StoreError::Rejected("conflict", _)
        ));
        let to_worker = EnqueueRequest::parse(UnvalidatedEnqueueRequest {
            title: "follow-up",
            brief: "brief",
            worker_id: Some(worker_id),
            ..UnvalidatedEnqueueRequest::default()
        })
        .unwrap();
        assert!(matches!(
            s.enqueue_request(to_worker).unwrap_err(),
            StoreError::Rejected("conflict", _)
        ));

        // Its name is free again; taking it blocks the way back.
        let other = space(&mut s, "work");
        assert!(matches!(
            s.unarchive_space("Work").unwrap_err(),
            StoreError::Rejected("conflict", _)
        ));
        change_space(
            &mut s,
            &other,
            &SpaceChanges {
                name: Some(SpaceName::parse("Other").unwrap()),
                ..SpaceChanges::default()
            },
        );
        // By id, as the GUI's archive dialog writes it; e2e brings one back by name.
        let back = s.unarchive_space(work.as_str()).unwrap();
        assert_eq!(back["space_id"], work.as_str());
        assert_eq!(s.resolve_space("Work").unwrap(), work);
        assert_eq!(s.fire_due_schedules(now).unwrap().len(), 1);
        s.retry_task(task_id).unwrap();
        let claimed = [
            s.claim_next().unwrap().unwrap().task_id,
            s.claim_next().unwrap().unwrap().task_id,
        ];
        assert!(claimed.iter().any(|id| id == task_id));
    }

    #[test]
    fn todo_reminder_is_scoped_and_returns_without_a_worker_or_alert() {
        let mut s = Store::open_in_memory().unwrap();
        let work = space(&mut s, "Work");
        let todo = s.add_todo(&work, "later", None).unwrap();
        let id = todo["request_id"].as_str().unwrap();
        let until = now_secs() + 28 * 86400;
        assert!(s.remind(&d(), id, 1, until).is_err());
        s.remind(&work, id, 1, until).unwrap();
        assert_eq!(s.snapshot(&work).unwrap()["inbox"][0]["remind_at"], until);
        assert!(s.remind(&work, id, 1, 0).is_err());
        s.remind(&work, id, 2, 0).unwrap();
        assert!(s.snapshot(&work).unwrap()["inbox"][0]["remind_at"].is_null());
        s.remind(&work, id, 3, until).unwrap();
        s.conn
            .execute(
                "UPDATE inbox_items SET remind_at=unixepoch()-1 WHERE request_id=?1",
                [id],
            )
            .unwrap();
        let snap = s.snapshot(&work).unwrap();
        assert_eq!(snap["inbox"][0]["kind"], "todo");
        assert!(snap["inbox"][0]["remind_at"].is_null());
        assert_eq!(snap["space"]["needs_you"], 0);
        assert_eq!(snap["attention"]["requests"], json!([]));
        assert!(s.claim_next().unwrap().is_none());
        s.answer_inbox(id, 4, &json!({"done":true}), "operator")
            .unwrap();
        assert!(s.remind(&work, id, 5, until).is_err());
    }

    #[test]
    fn todos_belong_to_one_space_without_workers_or_notifications() {
        let mut s = Store::open_in_memory().unwrap();
        let work = space(&mut s, "Work");
        assert!(s.add_todo(&work, "  ", None).is_err());
        assert!(
            s.ask_human(None, None, "todo", &reception_payload(), None)
                .is_err()
        );
        let result = s.add_todo(&work, "  予定を確認  ", None).unwrap();
        let id = result["request_id"].as_str().unwrap();
        let snap = s.snapshot(&work).unwrap();
        let item = &snap["inbox"][0];
        assert_eq!(item["kind"], "todo");
        assert_eq!(item["payload"]["summary"], "予定を確認");
        assert!(item["task_id"].is_null() && item["attempt_id"].is_null());
        assert_eq!(snap["tasks"], json!([]));
        assert_eq!(snap["workers"], json!([]));
        assert_eq!(snap["space"]["needs_you"], 0);
        assert_eq!(snap["attention"]["requests"], json!([]));
        assert_eq!(s.snapshot(&d()).unwrap()["inbox"], json!([]));
        assert!(s.claim_next().unwrap().is_none());
        let done = json!({"done":true});
        assert!(
            s.answer_inbox(id, 1, &json!({"decision":"allow"}), "operator")
                .is_err()
        );
        assert!(s.answer_inbox(id, 2, &done, "operator").is_err());
        let question = s
            .ask_human_in(
                Some(&work),
                None,
                None,
                "reception_question",
                &reception_payload(),
                None,
            )
            .unwrap();
        assert!(
            s.answer_inbox(
                question["request_id"].as_str().unwrap(),
                1,
                &done,
                "operator"
            )
            .is_err()
        );
        assert_eq!(
            s.snapshot(&work).unwrap()["inbox"][0]["kind"],
            "reception_question"
        );
        s.answer_inbox(id, 1, &done, "operator").unwrap();
        assert!(s.answer_inbox(id, 1, &done, "operator").is_err());
        assert_eq!(
            s.snapshot(&work).unwrap()["inbox"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn moving_a_worker_takes_its_tasks_and_requests_along() {
        let mut s = Store::open_in_memory().unwrap();
        let work = space(&mut s, "Work");
        let task = enqueue(&mut s, "fix the build");
        let claim = s.claim_next().unwrap().unwrap();
        s.ask_human(
            Some(&claim.attempt_id),
            Some(&claim.capability),
            "permission",
            &reception_payload(),
            None,
        )
        .unwrap();
        let worker: String = s
            .conn
            .query_row("SELECT worker_id FROM tasks WHERE id=?1", [&task], |r| {
                r.get(0)
            })
            .unwrap();
        s.move_worker(&worker, &work).unwrap();

        let snap = s.snapshot(&work).unwrap();
        assert_eq!(snap["tasks"].as_array().unwrap().len(), 1);
        assert_eq!(snap["inbox"].as_array().unwrap().len(), 1);
        assert_eq!(
            s.snapshot(&d()).unwrap()["inbox"].as_array().unwrap().len(),
            0
        );
        assert_eq!(s.space(&work).unwrap()["needs_you"], 1);
        assert_eq!(s.space(&work).unwrap()["running"], 1);
        assert_eq!(s.space(&d()).unwrap()["needs_you"], 0);
        assert!(matches!(
            s.move_worker("no-such-worker", &work).unwrap_err(),
            StoreError::Rejected("not_found", _)
        ));
    }

    #[test]
    fn marking_a_space_seen_clears_its_marks_only() {
        let mut s = Store::open_in_memory().unwrap();
        let work = space(&mut s, "Work");
        enqueue_in(&mut s, &work, "work task");
        enqueue(&mut s, "home task");
        for _ in 0..2 {
            let claim = s.claim_next().unwrap().unwrap();
            s.report_result(
                &claim.attempt_id,
                &claim.capability,
                &json!({"summary": "ok"}),
            )
            .unwrap();
            s.worker_exited(&claim.attempt_id, 0).unwrap();
        }
        s.add_reception_message(&work, "reception", "done", None)
            .unwrap();
        assert_eq!(s.space(&work).unwrap()["unseen"], 1);
        assert_eq!(s.space(&work).unwrap()["unread"], true);
        s.mark_space_all_seen(&work).unwrap();
        assert_eq!(s.space(&work).unwrap()["unseen"], 0);
        assert_eq!(s.space(&work).unwrap()["unread"], false);
        assert_eq!(s.space(&d()).unwrap()["unseen"], 1);
    }

    fn enqueue_in(s: &mut Store, space: &SpaceId, title: &str) -> Value {
        let req = EnqueueRequest::parse(UnvalidatedEnqueueRequest {
            title,
            brief: "brief",
            ..UnvalidatedEnqueueRequest::default()
        })
        .unwrap();
        s.enqueue_request_with_cmd(req, None, Some(space), false)
            .unwrap()
    }

    fn reception_payload() -> Value {
        json!({
            "summary": "s", "decision_needed": "d", "background": "b",
            "impact": "i", "recommendation": "r"
        })
    }

    /// Makes the database look like one created before spaces existed.
    fn as_pre_space_db(s: &Store) {
        s.conn
            .execute_batch(
                "DROP INDEX workers_space;
                 DROP INDEX inbox_open_dedupe_scoped;
                 DROP INDEX reception_space;
                 DROP INDEX schedules_space;
                 DROP INDEX spaces_active_name;
                 ALTER TABLE workers DROP COLUMN space_id;
                 ALTER TABLE reception_messages DROP COLUMN space_id;
                 ALTER TABLE schedules DROP COLUMN space_id;
                 ALTER TABLE inbox_items DROP COLUMN space_id;
                 DELETE FROM spaces;
                 UPDATE settings SET key='pending_alerts' WHERE key='pending_alerts:space_default';
                 CREATE UNIQUE INDEX inbox_open_dedupe_per_attempt
                     ON inbox_items(dedupe_key, IFNULL(attempt_id, ''))
                     WHERE dedupe_key IS NOT NULL AND status = 'open';",
            )
            .unwrap();
    }

    #[test]
    fn upgrade_moves_everything_into_the_default_space() {
        let mut s = Store::open_in_memory().unwrap();
        let task = enqueue(&mut s, "old work");
        s.add_reception_message(&d(), "user", "hello", None)
            .unwrap();
        s.add_reception_message(&d(), "reception", "hi", None)
            .unwrap();
        s.ask_human(
            None,
            None,
            "reception_question",
            &reception_payload(),
            Some("asked-before"),
        )
        .unwrap();
        s.create_schedule(
            &d(),
            &ScheduleSpec::parse(UnvalidatedScheduleSpec {
                title: "nightly",
                brief: "b",
                kind: "daily",
                daily_hhmm: Some("03:00"),
                ..UnvalidatedScheduleSpec::default()
            })
            .unwrap(),
        )
        .unwrap();
        s.set_setting(&pending_alerts_key(&d()), r#"["a" failed"#)
            .unwrap();
        as_pre_space_db(&s);

        let s = reopen(s, TEST_AUTO_LIMIT);
        let snap = s.snapshot(&d()).unwrap();
        assert_eq!(snap["space"]["name"], "default");
        assert_eq!(snap["tasks"][0]["task_id"], task.as_str());
        assert_eq!(snap["workers"].as_array().unwrap().len(), 1);
        assert_eq!(snap["reception_messages"].as_array().unwrap().len(), 2);
        assert_eq!(snap["inbox"].as_array().unwrap().len(), 1);
        assert_eq!(snap["schedules"].as_array().unwrap().len(), 1);
        // What was there before the upgrade counts as read.
        assert_eq!(snap["space"]["unread"], false);
        assert_eq!(
            s.setting(&pending_alerts_key(&d())).unwrap().as_deref(),
            Some(r#"["a" failed"#)
        );
        assert_eq!(s.setting("pending_alerts").unwrap(), None);
        let old_index: i64 = s
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type='index' AND name='inbox_open_dedupe_per_attempt'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(old_index, 0);

        // The same question asked again is the one from before the upgrade.
        let mut s = s;
        let again = s
            .ask_human(
                None,
                None,
                "reception_question",
                &reception_payload(),
                Some("asked-before"),
            )
            .unwrap();
        assert_eq!(again["deduplicated"], true);

        // Opening again keeps what changed since the upgrade.
        s.update_space(
            &d(),
            &SpaceChanges {
                name: Some(SpaceName::parse("Home").unwrap()),
                ..SpaceChanges::default()
            },
        )
        .unwrap();
        s.add_reception_message(&d(), "reception", "new reply", None)
            .unwrap();
        let s = reopen(s, TEST_AUTO_LIMIT);
        let spaces = s.list_spaces().unwrap();
        assert_eq!(spaces.as_array().unwrap().len(), 1);
        assert_eq!(spaces[0]["name"], "Home");
        assert_eq!(spaces[0]["unread"], true);
    }

    #[test]
    fn spaces_keep_their_conversation_workers_and_inbox_apart() {
        let mut s = Store::open_in_memory().unwrap();
        let work = space(&mut s, "Work");
        let home = enqueue(&mut s, "default task");
        let away = enqueue_in(&mut s, &work, "work task");
        assert_eq!(away["space_id"], work.as_str());
        s.submit_manager_message(&work, "for work", None, "local")
            .unwrap();
        s.submit_manager_message(&d(), "for default", None, "local")
            .unwrap();
        s.ask_human_in(
            Some(&work),
            None,
            None,
            "reception_question",
            &reception_payload(),
            Some("same-key"),
        )
        .unwrap();
        // The same dedupe key in another space is another question.
        let other = s
            .ask_human_in(
                None,
                None,
                None,
                "reception_question",
                &reception_payload(),
                Some("same-key"),
            )
            .unwrap();
        assert_eq!(other["deduplicated"], false);

        let snap = s.snapshot(&work).unwrap();
        let titles: Vec<_> = snap["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["title"].as_str().unwrap())
            .collect();
        assert_eq!(titles, ["work task"]);
        assert_eq!(snap["workers"].as_array().unwrap().len(), 1);
        assert_eq!(snap["reception_messages"][0]["body"], "for work");
        assert_eq!(snap["reception_messages"].as_array().unwrap().len(), 1);
        assert_eq!(snap["inbox"].as_array().unwrap().len(), 1);
        // Slots and limits stay daemon-wide.
        assert_eq!(
            snap["worker_limit"],
            s.snapshot(&d()).unwrap()["worker_limit"]
        );

        let snap = s.snapshot(&d()).unwrap();
        assert_eq!(snap["tasks"][0]["task_id"], home.as_str());
        assert_eq!(snap["tasks"].as_array().unwrap().len(), 1);
        assert_eq!(snap["reception_messages"][0]["body"], "for default");
        assert_eq!(snap["inbox"].as_array().unwrap().len(), 1);

        let spaces = snap["spaces"].as_array().unwrap();
        assert_eq!(spaces.len(), 2);
        assert_eq!(spaces[0]["name"], "default");
        assert_eq!(spaces[1]["name"], "Work");
        assert_eq!(spaces[1]["needs_you"], 1);

        // Turns carry their space, in the order they were sent.
        let turn = s.claim_next_manager_turn().unwrap().unwrap();
        assert_eq!(turn.space_id, work);
        assert!(s.manager_busy(&work));
        assert!(s.manager_busy(&d()));
        s.finish_manager_turn(&turn.id, None).unwrap();
        assert!(!s.manager_busy(&work));
        let turn = s.claim_next_manager_turn().unwrap().unwrap();
        assert!(turn.space_id.is_default());
        let history = s
            .reception_history_until(&d(), turn.message_id, 50)
            .unwrap();
        assert_eq!(history.len(), 1);

        // Both tasks run; each space counts only its own.
        let running = |s: &Store, space: &SpaceId| s.space(space).unwrap()["running"].clone();
        let first = s.claim_next().unwrap().unwrap();
        let second = s.claim_next().unwrap().unwrap();
        assert_eq!(running(&s, &work), 1);
        assert_eq!(running(&s, &d()), 1);
        // A worker's question waits in its worker's space.
        let in_work = if first.task_id == away["task_id"] {
            &first
        } else {
            &second
        };
        s.ask_human(
            Some(&in_work.attempt_id),
            Some(&in_work.capability),
            "permission",
            &reception_payload(),
            None,
        )
        .unwrap();
        assert_eq!(
            s.snapshot(&work).unwrap()["inbox"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            s.snapshot(&d()).unwrap()["inbox"].as_array().unwrap().len(),
            1
        );
        assert_eq!(s.space(&work).unwrap()["needs_you"], 2);
    }

    #[test]
    fn attention_lists_every_space_with_its_space() {
        let mut s = Store::open_in_memory().unwrap();
        let work = space(&mut s, "Work");
        let home = enqueue(&mut s, "default task");
        let away = enqueue_in(&mut s, &work, "work task");
        let queued = enqueue_in(&mut s, &work, "still queued");
        let manager_question = s
            .ask_human_in(
                Some(&work),
                None,
                None,
                "reception_question",
                &reception_payload(),
                None,
            )
            .unwrap();
        let first = s.claim_next().unwrap().unwrap();
        let second = s.claim_next().unwrap().unwrap();
        let (in_home, in_work) = if first.task_id == home.as_str() {
            (first, second)
        } else {
            (second, first)
        };
        assert_eq!(in_work.task_id, away["task_id"].as_str().unwrap());
        s.ask_human(
            Some(&in_work.attempt_id),
            Some(&in_work.capability),
            "permission",
            &json!({
                "summary": "Write a file", "decision_needed": "d", "background": "b",
                "impact": "i", "recommendation": "r"
            }),
            None,
        )
        .unwrap();
        s.report_result(
            &in_home.attempt_id,
            &in_home.capability,
            &json!({"summary": "all green"}),
        )
        .unwrap();
        s.worker_exited(&in_home.attempt_id, 0).unwrap();

        // The same list whichever space the snapshot shows.
        let attention = s.snapshot(&d()).unwrap()["attention"].clone();
        assert_eq!(attention, s.snapshot(&work).unwrap()["attention"]);
        let requests = attention["requests"].as_array().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0]["space_id"], work.as_str());
        assert_eq!(requests[0]["worker"], Value::Null);
        assert_eq!(requests[0]["summary"], "s");
        assert_eq!(requests[1]["space_id"], work.as_str());
        assert_eq!(requests[1]["task_id"], away["task_id"]);
        assert_eq!(requests[1]["worker"], "work-task");
        assert_eq!(requests[1]["kind"], "permission");
        // Only tasks with a result or waiting on the operator.
        let tasks = attention["tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0]["task_id"], home.as_str());
        assert_eq!(tasks[0]["status"], "done");
        assert_eq!(tasks[0]["space_id"], "space_default");
        assert_eq!(tasks[0]["label"], "default-task");
        assert_eq!(tasks[0]["summary"], "all green");
        assert!(!tasks.iter().any(|t| t["task_id"] == queued["task_id"]));

        // An answered item leaves; a failure comes in; a seen result leaves.
        let request_id = manager_question["request_id"].as_str().unwrap();
        s.answer_inbox(request_id, 1, &json!({"text": "yes"}), "op")
            .unwrap();
        let third = s.claim_next().unwrap().unwrap();
        assert_eq!(third.task_id, queued["task_id"].as_str().unwrap());
        s.worker_exited(&third.attempt_id, 1).unwrap();
        let revision = s.snapshot(&d()).unwrap()["tasks"][0]["revision"]
            .as_i64()
            .unwrap();
        s.mark_task_seen(&home, revision).unwrap();
        let attention = s.snapshot(&d()).unwrap()["attention"].clone();
        let requests = attention["requests"].as_array().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["kind"], "permission");
        let tasks = attention["tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0]["task_id"], queued["task_id"]);
        assert_eq!(tasks[0]["status"], "failed");
    }

    #[test]
    fn follow_ups_stay_in_their_workers_space() {
        let mut s = Store::open_in_memory().unwrap();
        let work = space(&mut s, "Work");
        let first = enqueue_in(&mut s, &work, "first");
        let follow_up = |space: Option<&SpaceId>, s: &mut Store| {
            let req = EnqueueRequest::parse(UnvalidatedEnqueueRequest {
                title: "again",
                brief: "b",
                worker_id: first["worker_id"].as_str(),
                ..UnvalidatedEnqueueRequest::default()
            })
            .unwrap();
            s.enqueue_request_with_cmd(req, None, space, false)
        };
        let err = follow_up(Some(&d()), &mut s).unwrap_err();
        assert!(matches!(err, StoreError::Rejected("not_found", _)));
        // Without a space it stays where its worker is.
        let again = follow_up(None, &mut s).unwrap();
        assert_eq!(again["space_id"], work.as_str());
        assert_eq!(
            s.snapshot(&work).unwrap()["tasks"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            s.task_space(again["task_id"].as_str().unwrap()).unwrap(),
            Some(work)
        );
    }

    #[test]
    fn alerts_go_to_the_space_of_the_worker_and_wait_there() {
        let mut s = Store::open_in_memory().unwrap();
        let work = space(&mut s, "Work");
        for title in ["one", "two"] {
            let created = enqueue_in(&mut s, &work, title);
            let task = created["task_id"].as_str().unwrap().to_owned();
            let claim = s.claim_next().unwrap().unwrap();
            assert_eq!(claim.task_id, task);
            s.confirm_spawn(&claim.operation_id, &claim.attempt_id, "1", None, None)
                .unwrap();
            s.worker_exited(&claim.attempt_id, 1).unwrap();
        }
        // Both failed results are unseen in their own space only.
        assert_eq!(s.space(&work).unwrap()["unseen"], 2);
        assert_eq!(s.space(&work).unwrap()["needs_you"], 2);
        assert_eq!(s.space(&d()).unwrap()["unseen"], 0);
        s.manager_alerts().unwrap();
        let alerts = |s: &Store, space: &SpaceId| {
            s.reception_history(space, 50)
                .unwrap()
                .into_iter()
                .filter(|m| m["body"].as_str().unwrap().starts_with("⚠️"))
                .count()
        };
        assert_eq!(alerts(&s, &work), 1);
        assert_eq!(alerts(&s, &d()), 0);
        // The second waits for the user's next message in that space.
        assert!(
            s.setting(&pending_alerts_key(&work))
                .unwrap()
                .unwrap()
                .contains("two")
        );
        s.submit_manager_message(&d(), "hello", None, "local")
            .unwrap();
        assert_eq!(alerts(&s, &work), 1);
        s.submit_manager_message(&work, "hello", None, "local")
            .unwrap();
        assert_eq!(alerts(&s, &work), 2);
    }

    #[test]
    fn schedules_fire_into_their_space() {
        let mut s = Store::open_in_memory().unwrap();
        let work = space(&mut s, "Work");
        s.create_schedule(
            &work,
            &ScheduleSpec::parse(UnvalidatedScheduleSpec {
                title: "hourly",
                brief: "b",
                kind: "interval",
                interval_secs: Some(3600),
                ..UnvalidatedScheduleSpec::default()
            })
            .unwrap(),
        )
        .unwrap();
        assert_eq!(s.list_schedules(&d()).unwrap(), json!([]));
        let fired = s.fire_due_schedules(now_secs() + 7200).unwrap();
        assert_eq!(fired.len(), 1);
        assert_eq!(s.task_space(&fired[0]).unwrap(), Some(work));
    }

    #[test]
    fn spaces_are_created_renamed_and_read() {
        let mut s = Store::open_in_memory().unwrap();
        let work = space(&mut s, "Work");
        let created = s.space(&work).unwrap();
        assert_eq!(created["icon"], "W");
        assert!(SPACE_COLORS.contains(&created["color"].as_str().unwrap()));
        assert_eq!(s.resolve_space("work").unwrap(), work);
        assert_eq!(s.resolve_space(work.as_str()).unwrap(), work);
        assert!(s.resolve_space("nope").is_err());

        let taken = s.create_space(&NewSpace {
            name: SpaceName::parse("WORK").unwrap(),
            icon: None,
            color: None,
            instructions: "",
            default_repo_path: None,
            default_host: "local",
            worker_cap: None,
        });
        assert!(matches!(taken, Err(StoreError::Rejected("conflict", _))));
        let bad_color = s.update_space(
            &work,
            &SpaceChanges {
                color: Some("chartreuse"),
                ..SpaceChanges::default()
            },
        );
        assert!(matches!(
            bad_color,
            Err(StoreError::Rejected("invalid_argument", _))
        ));
        let renamed = s
            .update_space(
                &work,
                &SpaceChanges {
                    name: Some(SpaceName::parse("Office").unwrap()),
                    instructions: Some("Be brief."),
                    default_repo_path: RepoChange::Set("/repo"),
                    ..SpaceChanges::default()
                },
            )
            .unwrap();
        assert_eq!(renamed["name"], "Office");
        assert_eq!(renamed["instructions"], "Be brief.");
        assert_eq!(renamed["default_repo_path"], "/repo");
        let cleared = s
            .update_space(
                &work,
                &SpaceChanges {
                    default_repo_path: RepoChange::Clear,
                    ..SpaceChanges::default()
                },
            )
            .unwrap();
        assert!(cleared["default_repo_path"].is_null());
        assert_eq!(cleared["instructions"], "Be brief.");

        let reply = s
            .add_reception_message(&work, "reception", "done", None)
            .unwrap();
        let id = reply["id"].as_i64().unwrap();
        assert_eq!(s.space(&work).unwrap()["unread"], true);
        assert!(s.mark_space_read(&work, id + 1).is_err());
        s.mark_space_read(&work, id).unwrap();
        assert_eq!(s.space(&work).unwrap()["unread"], false);
        // It only moves forward.
        s.mark_space_read(&work, 0).unwrap();
        assert_eq!(s.space(&work).unwrap()["last_read_message_id"], id);
        // The user's own messages never make a space unread.
        s.submit_manager_message(&work, "hi", None, "local")
            .unwrap();
        assert_eq!(s.space(&work).unwrap()["unread"], false);
    }

    /// Makes the database look like one created before the automatic
    /// limit existed.
    fn as_pre_auto_db(s: &Store) {
        s.conn
            .execute_batch(
                "UPDATE settings SET value='2' WHERE key='worker_limit';
                 DELETE FROM settings WHERE key='worker_limit_auto_v1';
                 DELETE FROM events WHERE event_type='setting_changed';
                 -- A real daemon records host_limits on every start.
                 INSERT INTO events(event_type, payload_json, created_at)
                 VALUES ('setting_changed', '{\"key\":\"host_limits\",\"value\":\"{}\"}', 0);",
            )
            .unwrap();
    }

    #[test]
    fn new_store_uses_automatic_worker_limit() {
        let mut s = Store::open_in_memory_with(AutoLimitBasis {
            memory_gib: Some(16),
            cpus: 12,
        })
        .unwrap();
        let snap = s.snapshot(&d()).unwrap();
        assert_eq!(snap["worker_limit"], 4);
        assert_eq!(snap["worker_limit_is_auto"], true);
        assert_eq!(
            snap["worker_limit_auto_basis"],
            json!({"limit": 4, "memory_gib": 16, "cpus": 12})
        );
        for i in 0..5 {
            enqueue(&mut s, &format!("t{i}"));
        }
        for _ in 0..4 {
            assert!(s.claim_next().unwrap().is_some());
        }
        assert!(s.claim_next().unwrap().is_none());
    }

    #[test]
    fn manual_worker_limit_wins_until_set_back_to_auto() {
        let mut s = Store::open_in_memory_with(AutoLimitBasis {
            memory_gib: Some(16),
            cpus: 16,
        })
        .unwrap();
        s.set_worker_limit(WorkerLimitSetting::Manual(WorkerLimit::new(3).unwrap()))
            .unwrap();
        assert_ne!(s.worker_limit_setting(), WorkerLimitSetting::Auto);
        assert_eq!(s.worker_limit().get(), 3);
        s.set_worker_limit(WorkerLimitSetting::Auto).unwrap();
        assert_eq!(s.setting("worker_limit").unwrap().as_deref(), Some("auto"));
        assert_eq!(s.worker_limit().get(), 4);
    }

    #[test]
    fn old_default_moves_to_auto_once() {
        let auto = AutoLimitBasis {
            memory_gib: Some(32),
            cpus: 16,
        };
        let s = Store::open_in_memory_with(auto).unwrap();
        as_pre_auto_db(&s);
        let mut s = reopen(s, auto);
        assert_eq!(s.worker_limit_setting(), WorkerLimitSetting::Auto);
        assert_eq!(s.worker_limit().get(), 8);
        // A 2 chosen after the move is kept on the next start.
        s.set_worker_limit(WorkerLimitSetting::Manual(WorkerLimit::new(2).unwrap()))
            .unwrap();
        s.conn
            .execute("DELETE FROM events WHERE event_type='setting_changed'", [])
            .unwrap();
        let s = reopen(s, auto);
        assert_eq!(s.worker_limit().get(), 2);
    }

    #[test]
    fn hand_set_two_is_not_migrated() {
        let auto = AutoLimitBasis {
            memory_gib: Some(32),
            cpus: 16,
        };
        let mut s = Store::open_in_memory_with(auto).unwrap();
        as_pre_auto_db(&s);
        s.set_worker_limit(WorkerLimitSetting::Manual(WorkerLimit::new(2).unwrap()))
            .unwrap();
        let s = reopen(s, auto);
        assert_ne!(s.worker_limit_setting(), WorkerLimitSetting::Auto);
        assert_eq!(s.worker_limit().get(), 2);
    }

    #[test]
    fn hand_set_value_other_than_two_is_kept() {
        let auto = AutoLimitBasis {
            memory_gib: Some(32),
            cpus: 16,
        };
        let s = Store::open_in_memory_with(auto).unwrap();
        as_pre_auto_db(&s);
        s.conn
            .execute("UPDATE settings SET value='5' WHERE key='worker_limit'", [])
            .unwrap();
        let s = reopen(s, auto);
        assert_eq!(s.worker_limit().get(), 5);
    }

    #[test]
    fn mem_total_is_rounded_up_to_whole_gib() {
        let gib = |kib: u64| mem_total_gib(&format!("MemFree: 1 kB\nMemTotal: {kib} kB\n"));
        assert_eq!(gib(16_165_856), Some(16));
        assert_eq!(gib(16 * 1024 * 1024), Some(16));
        assert_eq!(mem_total_gib("MemFree: 1 kB\n"), None);
    }

    fn interactive_claim(s: &mut Store, title: &str) -> Claim {
        enqueue(s, title);
        let c = s.claim_next().unwrap().unwrap();
        s.mark_attempt_interactive(&c.attempt_id).unwrap();
        let handle = format!("rex:v2::73:61:{}", c.attempt_id);
        s.confirm_spawn(&c.operation_id, &c.attempt_id, &handle, None, None)
            .unwrap();
        c
    }

    fn warnings(s: &Store) -> Vec<String> {
        s.reception_history(&d(), 50)
            .unwrap()
            .iter()
            .filter_map(|m| m["body"].as_str().map(str::to_owned))
            .filter(|b| b.starts_with("⚠️"))
            .collect()
    }

    #[test]
    fn interactive_slot_is_released_once_by_the_stop_after_the_report() {
        let mut s = Store::open_in_memory().unwrap();
        s.set_worker_limit(WorkerLimitSetting::Manual(WorkerLimit::new(1).unwrap()))
            .unwrap();
        let c = interactive_claim(&mut s, "first");
        let other = enqueue(&mut s, "second");
        assert!(
            !s.worker_stopped(&c.attempt_id, &c.capability, false)
                .unwrap()
        );
        assert_eq!(s.reserved_slots().unwrap(), 1);
        s.report_result(&c.attempt_id, &c.capability, &json!({"summary": "ok"}))
            .unwrap();
        assert_eq!(
            s.reserved_slots().unwrap(),
            1,
            "a report alone keeps the slot"
        );
        assert!(
            s.worker_stopped(&c.attempt_id, &c.capability, false)
                .unwrap()
        );
        assert_eq!(s.reserved_slots().unwrap(), 0);
        assert_eq!(
            s.finished_interactive_blocks().unwrap()[0].1,
            format!("rex:v2::73:61:{}", c.attempt_id)
        );
        assert!(
            s.worker_stopped(&c.attempt_id, &c.capability, false)
                .is_err(),
            "a duplicate stop must not act on a released attempt"
        );
        s.worker_exited(&c.attempt_id, 129).unwrap();
        let snap = s.snapshot(&d()).unwrap();
        let first = snap["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["task_id"] == c.task_id)
            .unwrap();
        assert_eq!(first["status"], "done");
        let next = s.claim_next().unwrap().unwrap();
        assert_eq!(next.task_id, other);
    }

    fn kept_interactive_claim(s: &mut Store) -> Claim {
        let req = EnqueueRequest::parse(UnvalidatedEnqueueRequest {
            title: "draft",
            brief: "write",
            ..UnvalidatedEnqueueRequest::default()
        })
        .unwrap();
        s.enqueue_request_with_cmd(req, None, None, true).unwrap();
        let c = s.claim_next().unwrap().unwrap();
        s.mark_attempt_interactive(&c.attempt_id).unwrap();
        s.confirm_spawn(
            &c.operation_id,
            &c.attempt_id,
            "rex:v2::73:61:k",
            None,
            None,
        )
        .unwrap();
        c
    }

    fn standby(s: &mut Store) -> Claim {
        let c = kept_interactive_claim(s);
        s.report_result(&c.attempt_id, &c.capability, &json!({"summary": "ok"}))
            .unwrap();
        assert!(
            s.worker_stopped(&c.attempt_id, &c.capability, false)
                .unwrap()
        );
        c
    }

    #[test]
    fn a_kept_interactive_worker_waits_without_a_slot_until_its_standby_ends() {
        let mut s = Store::open_in_memory().unwrap();
        let c = standby(&mut s);
        let snap = s.snapshot(&d()).unwrap();
        assert_eq!(snap["tasks"][0]["attempt"]["rex_terminal"], true);
        assert_eq!(snap["tasks"][0]["attempt"]["interactive"], true);
        assert_eq!(snap["reserved_slots"], 0);
        assert_eq!(snap["workers"][0]["standby"], true);
        assert_eq!(
            s.finished_interactive_blocks().unwrap(),
            Vec::<(String, String)>::new(),
            "the standby session keeps its block"
        );
        s.end_standby(&c.task_id).unwrap();
        assert_eq!(s.finished_interactive_blocks().unwrap().len(), 1);
    }

    #[test]
    fn the_last_run_says_when_its_block_is_closed() {
        let mut s = Store::open_in_memory().unwrap();
        let c = kept_interactive_claim(&mut s);
        let run = |s: &Store| s.last_run(&c.worker_id).unwrap().unwrap();
        let first = run(&s);
        assert_eq!(
            (first.attempt_id.as_str(), first.failed),
            (&*c.attempt_id, false)
        );
        assert!(first.handle.is_some() && !first.closed);
        s.conn
            .execute("UPDATE worker_blocks SET state='closed'", [])
            .unwrap();
        assert!(run(&s).closed);
        // A retry is the last run, and says that the task failed.
        s.conn
            .execute_batch(&format!(
                "UPDATE tasks SET status='failed';
                 INSERT INTO attempts (id, task_id, attempt_no, state, capability_hash,
                                       started_at, slot_released_at)
                 SELECT 'att_later', task_id, 2, 'exited', 'x', started_at + 1, started_at + 2
                 FROM attempts WHERE id='{}';",
                c.attempt_id
            ))
            .unwrap();
        let last = run(&s);
        assert_eq!((last.attempt_id.as_str(), last.failed), ("att_later", true));
        assert!(last.handle.is_none() && !last.closed);
        assert!(s.last_run("w_none").unwrap().is_none());
    }

    #[test]
    fn standby_processes_are_capped_at_the_worker_limit_oldest_first() {
        let mut s = Store::open_in_memory().unwrap();
        s.set_worker_limit(WorkerLimitSetting::Manual(WorkerLimit::new(1).unwrap()))
            .unwrap();
        let first = standby(&mut s);
        // The second standby needs its own block handle and a later
        // release time so "oldest" is unambiguous.
        let second = kept_interactive_claim(&mut s);
        s.conn
            .execute(
                "UPDATE worker_blocks SET handle='rex:v2::73:62:k' WHERE attempt_id=?1",
                [&second.attempt_id],
            )
            .unwrap();
        s.report_result(
            &second.attempt_id,
            &second.capability,
            &json!({"summary": "ok"}),
        )
        .unwrap();
        assert!(
            s.worker_stopped(&second.attempt_id, &second.capability, false)
                .unwrap()
        );
        s.conn
            .execute(
                "UPDATE attempts SET slot_released_at=slot_released_at+10 WHERE id=?1",
                [&second.attempt_id],
            )
            .unwrap();
        let closing = s.finished_interactive_blocks().unwrap();
        assert_eq!(closing.len(), 1, "one standby over the cap closes");
        assert_eq!(closing[0].1, "rex:v2::73:61:k", "the oldest closes first");
        // Once its block is closed, the first worker no longer claims
        // to wait at a prompt; the second still does.
        s.mark_block_closed(&closing[0].0).unwrap();
        let workers = s.list_workers(&d()).unwrap();
        let by_task = |task: &str| {
            workers
                .as_array()
                .unwrap()
                .iter()
                .find(|w| w["latest_task_id"] == task)
                .unwrap()["standby"]
                .clone()
        };
        assert_eq!(by_task(&first.task_id), false);
        assert_eq!(by_task(&second.task_id), true);
    }

    #[test]
    fn archiving_or_following_up_a_standby_task_ends_its_wait() {
        let mut s = Store::open_in_memory().unwrap();
        standby(&mut s);
        s.archive_expired(now_secs() + 86_401).unwrap();
        assert_eq!(s.finished_interactive_blocks().unwrap().len(), 1);

        let mut s = Store::open_in_memory().unwrap();
        let c = standby(&mut s);
        let follow = EnqueueRequest::parse(UnvalidatedEnqueueRequest {
            title: "revise",
            brief: "edit",
            continuation_of_task_id: Some(&c.task_id),
            ..UnvalidatedEnqueueRequest::default()
        })
        .unwrap();
        s.enqueue_request_with_cmd(follow, None, None, true)
            .unwrap();
        assert_eq!(s.finished_interactive_blocks().unwrap().len(), 1);
    }

    #[test]
    fn only_reported_interactive_blocks_are_closed_after_their_slot() {
        let mut s = Store::open_in_memory().unwrap();
        s.set_worker_limit(WorkerLimitSetting::Manual(WorkerLimit::new(3).unwrap()))
            .unwrap();
        let working = kept_interactive_claim(&mut s);
        s.report_result(
            &working.attempt_id,
            &working.capability,
            &json!({"summary": "ok"}),
        )
        .unwrap();
        assert_eq!(
            s.finished_interactive_blocks().unwrap().len(),
            0,
            "a block whose slot is still held is never closed"
        );
        s.worker_exited(&working.attempt_id, 1).unwrap();

        enqueue(&mut s, "print mode");
        let print = s.claim_next().unwrap().unwrap();
        s.confirm_spawn(
            &print.operation_id,
            &print.attempt_id,
            "rex:v2::73:61:p",
            None,
            None,
        )
        .unwrap();
        s.report_result(
            &print.attempt_id,
            &print.capability,
            &json!({"summary": "ok"}),
        )
        .unwrap();
        s.worker_exited(&print.attempt_id, 0).unwrap();

        let failed = kept_interactive_claim(&mut s);
        s.worker_exited(&failed.attempt_id, 1).unwrap();
        assert_eq!(
            s.finished_interactive_blocks().unwrap(),
            vec![(
                s.conn
                    .query_row(
                        "SELECT id FROM worker_blocks WHERE attempt_id=?1",
                        [&working.attempt_id],
                        |r| r.get(0)
                    )
                    .unwrap(),
                "rex:v2::73:61:k".to_owned()
            )],
            "a reported block closes even after its own exit; print-mode and failed blocks stay"
        );
    }

    #[test]
    fn a_reported_stop_with_background_work_is_not_kept_in_standby() {
        let mut s = Store::open_in_memory().unwrap();
        let c = kept_interactive_claim(&mut s);
        s.report_result(&c.attempt_id, &c.capability, &json!({"summary": "ok"}))
            .unwrap();
        assert!(
            s.worker_stopped(&c.attempt_id, &c.capability, true)
                .unwrap()
        );
        assert_eq!(s.finished_interactive_blocks().unwrap().len(), 1);
    }

    #[test]
    fn a_block_that_could_not_be_closed_is_left_to_the_operator() {
        let mut s = Store::open_in_memory().unwrap();
        let c = standby(&mut s);
        s.end_standby(&c.task_id).unwrap();
        s.alert_agent_block_left_open("rex:v2::73:61:k", "timed out")
            .unwrap();
        assert_eq!(warnings(&s).len(), 1);
        assert_eq!(s.finished_interactive_blocks().unwrap().len(), 0);
    }

    #[test]
    fn interactive_stop_without_a_report_keeps_the_slot_and_warns_once() {
        let mut s = Store::open_in_memory().unwrap();
        let c = interactive_claim(&mut s, "quiet");
        s.worker_stopped(&c.attempt_id, &c.capability, false)
            .unwrap();
        s.worker_stopped(&c.attempt_id, &c.capability, false)
            .unwrap();
        assert_eq!(s.reserved_slots().unwrap(), 1);
        assert_eq!(warnings(&s).len(), 1);
        assert!(warnings(&s)[0].contains("without reporting"));
        let snap = s.snapshot(&d()).unwrap();
        assert_eq!(snap["tasks"][0]["status"], "active");
    }

    #[test]
    fn stop_hook_of_a_print_mode_worker_changes_nothing() {
        let mut s = Store::open_in_memory().unwrap();
        enqueue(&mut s, "print");
        let c = s.claim_next().unwrap().unwrap();
        s.report_result(&c.attempt_id, &c.capability, &json!({"summary": "ok"}))
            .unwrap();
        assert!(
            !s.worker_stopped(&c.attempt_id, &c.capability, false)
                .unwrap()
        );
        assert_eq!(s.reserved_slots().unwrap(), 1);
        assert_eq!(warnings(&s), Vec::<String>::new());
    }

    #[test]
    fn a_stop_with_another_attempts_capability_is_rejected() {
        let mut s = Store::open_in_memory().unwrap();
        let a = interactive_claim(&mut s, "a");
        let b = interactive_claim(&mut s, "b");
        s.report_result(&b.attempt_id, &b.capability, &json!({"summary": "ok"}))
            .unwrap();
        assert!(
            s.worker_stopped(&b.attempt_id, &a.capability, false)
                .is_err()
        );
        assert_eq!(s.reserved_slots().unwrap(), 2);
    }

    #[test]
    fn a_stop_that_waits_for_background_work_is_not_a_silent_stop() {
        let mut s = Store::open_in_memory().unwrap();
        let c = interactive_claim(&mut s, "tests in background");
        s.worker_stopped(&c.attempt_id, &c.capability, true)
            .unwrap();
        assert_eq!(warnings(&s), Vec::<String>::new());
        s.worker_stopped(&c.attempt_id, &c.capability, false)
            .unwrap();
        assert_eq!(warnings(&s).len(), 1);
        s.report_result(&c.attempt_id, &c.capability, &json!({"summary": "ok"}))
            .unwrap();
        assert!(
            s.worker_stopped(&c.attempt_id, &c.capability, true)
                .unwrap(),
            "a reported turn ends the attempt even with background work"
        );
        assert_eq!(s.reserved_slots().unwrap(), 0);
    }

    #[test]
    fn session_start_marks_an_attempt_the_daemon_did_not_recognise() {
        let mut s = Store::open_in_memory().unwrap();
        enqueue(&mut s, "wrapped");
        let c = s.claim_next().unwrap().unwrap();
        s.confirm_spawn(
            &c.operation_id,
            &c.attempt_id,
            "rex:v2::73:61:x",
            None,
            None,
        )
        .unwrap();
        s.session_started(&c.attempt_id, &c.capability, true)
            .unwrap();
        s.report_result(&c.attempt_id, &c.capability, &json!({"summary": "ok"}))
            .unwrap();
        assert!(
            s.worker_stopped(&c.attempt_id, &c.capability, false)
                .unwrap()
        );
        assert_eq!(s.reserved_slots().unwrap(), 0);
    }

    #[test]
    fn reported_but_unfinished_interactive_attempt_is_reported_once() {
        let mut s = Store::open_in_memory().unwrap();
        let c = interactive_claim(&mut s, "interrupted");
        enqueue(&mut s, "print");
        let print = s.claim_next().unwrap().unwrap();
        for claim in [&c, &print] {
            s.report_result(
                &claim.attempt_id,
                &claim.capability,
                &json!({"summary": "ok"}),
            )
            .unwrap();
        }
        let now = now_secs();
        s.alert_unfinished_interactive(now, 600).unwrap();
        assert_eq!(warnings(&s), Vec::<String>::new());
        s.alert_unfinished_interactive(now + 601, 600).unwrap();
        s.alert_unfinished_interactive(now + 1200, 600).unwrap();
        let w = warnings(&s);
        assert_eq!(w.len(), 1, "only the interactive attempt: {w:?}");
        assert!(w[0].contains("\"interrupted\"") && w[0].contains("still holds"));
        assert_eq!(s.reserved_slots().unwrap(), 2, "a warning releases nothing");
    }

    #[test]
    fn a_stop_before_the_spawn_is_confirmed_releases_nothing() {
        let mut s = Store::open_in_memory().unwrap();
        enqueue(&mut s, "early");
        let c = s.claim_next().unwrap().unwrap();
        s.mark_attempt_interactive(&c.attempt_id).unwrap();
        s.report_result(&c.attempt_id, &c.capability, &json!({"summary": "ok"}))
            .unwrap();
        assert!(
            !s.worker_stopped(&c.attempt_id, &c.capability, false)
                .unwrap()
        );
        assert_eq!(s.reserved_slots().unwrap(), 1);
    }

    #[test]
    fn session_start_on_a_backend_without_interactive_sessions_marks_nothing() {
        let mut s = Store::open_in_memory().unwrap();
        enqueue(&mut s, "process backend");
        let c = s.claim_next().unwrap().unwrap();
        s.confirm_spawn(&c.operation_id, &c.attempt_id, "123", None, None)
            .unwrap();
        s.session_started(&c.attempt_id, &c.capability, false)
            .unwrap();
        s.report_result(&c.attempt_id, &c.capability, &json!({"summary": "ok"}))
            .unwrap();
        assert!(
            !s.worker_stopped(&c.attempt_id, &c.capability, false)
                .unwrap()
        );
        assert_eq!(s.reserved_slots().unwrap(), 1);
    }

    #[test]
    fn reconciling_leaves_blocks_newer_than_the_listing_and_unknown_attempts() {
        let mut s = Store::open_in_memory().unwrap();
        let fresh = interactive_claim(&mut s, "fresh");
        let unknown = interactive_claim(&mut s, "unknown");
        s.conn
            .execute(
                "UPDATE attempts SET state='unknown' WHERE id=?1",
                [&unknown.attempt_id],
            )
            .unwrap();
        let worker = |s: &Store, task: &str| -> String {
            s.conn
                .query_row("SELECT worker_id FROM tasks WHERE id=?1", [task], |r| {
                    r.get(0)
                })
                .unwrap()
        };
        let fresh_worker = worker(&s, &fresh.task_id);
        s.reconcile_worker_blocks(&fresh_worker, &[], now_secs() - 5)
            .unwrap();
        assert_eq!(
            s.open_interactive_agent_blocks(&fresh_worker)
                .unwrap()
                .len(),
            1
        );
        let unknown_worker = worker(&s, &unknown.task_id);
        s.conn
            .execute(
                "UPDATE worker_blocks SET program_state='done' WHERE worker_id=?1",
                [&unknown_worker],
            )
            .unwrap();
        assert_eq!(s.auto_resolve_unknown_from_rex("local").unwrap(), 0);
        s.reconcile_worker_blocks(&unknown_worker, &[], now_secs() + 1)
            .unwrap();
        assert_eq!(
            s.open_interactive_agent_blocks(&unknown_worker)
                .unwrap()
                .len(),
            0
        );
        assert_eq!(s.reserved_slots().unwrap(), 2, "neither attempt ends");
    }

    #[test]
    fn reconciling_a_vanished_interactive_block_ends_its_attempt() {
        let mut s = Store::open_in_memory().unwrap();
        let c = interactive_claim(&mut s, "vanished");
        let worker: String = s
            .conn
            .query_row(
                "SELECT worker_id FROM tasks WHERE id=?1",
                [&c.task_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(s.open_interactive_agent_blocks(&worker).unwrap().len(), 1);
        s.reconcile_worker_blocks(&worker, &[], now_secs() + 1)
            .unwrap();
        assert_eq!(s.reserved_slots().unwrap(), 0);
        assert_eq!(s.open_interactive_agent_blocks(&worker).unwrap().len(), 0);
    }

    #[test]
    fn unstarted_interactive_session_is_reported_once() {
        let mut s = Store::open_in_memory().unwrap();
        s.set_worker_limit(WorkerLimitSetting::Manual(WorkerLimit::new(3).unwrap()))
            .unwrap();
        enqueue(&mut s, "print mode");
        let print = s.claim_next().unwrap().unwrap();
        s.confirm_spawn(&print.operation_id, &print.attempt_id, "123", None, None)
            .unwrap();
        let waiting = interactive_claim(&mut s, "waiting");
        let started = interactive_claim(&mut s, "started");
        s.session_started(&started.attempt_id, &started.capability, true)
            .unwrap();
        let now = now_secs();
        s.alert_unstarted_interactive(now, 60).unwrap();
        assert_eq!(
            warnings(&s),
            Vec::<String>::new(),
            "within the grace period"
        );
        s.alert_unstarted_interactive(now + 61, 60).unwrap();
        s.alert_unstarted_interactive(now + 120, 60).unwrap();
        let w = warnings(&s);
        assert_eq!(w.len(), 1);
        assert!(w[0].contains("\"waiting\"") && w[0].contains("trust or login"));
        let state: String = s
            .conn
            .query_row(
                "SELECT agent_state FROM attempts WHERE id=?1",
                [&waiting.attempt_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(state, "waiting_question");
    }

    #[test]
    fn closing_an_interactive_block_by_hand_ends_its_attempt() {
        let mut s = Store::open_in_memory().unwrap();
        let reported = interactive_claim(&mut s, "reported");
        let silent = interactive_claim(&mut s, "silent");
        s.report_result(
            &reported.attempt_id,
            &reported.capability,
            &json!({"summary": "ok"}),
        )
        .unwrap();
        for c in [&reported, &silent] {
            let tail: String = c
                .attempt_id
                .chars()
                .filter(char::is_ascii_alphanumeric)
                .collect();
            let label = format!("agent-{}", &tail[tail.len() - 10..]);
            s.conn
                .execute(
                    "UPDATE worker_blocks SET rex_block_id=?1 WHERE label=?1",
                    [&label],
                )
                .unwrap();
            s.rex_block_closed(Some(&label), "other-host", None)
                .unwrap();
            s.rex_block_closed(None, "local", None).unwrap();
            assert_eq!(
                s.conn
                    .query_row(
                        "SELECT state FROM worker_blocks WHERE label=?1",
                        [&label],
                        |r| r.get::<_, String>(0)
                    )
                    .unwrap(),
                "open"
            );
            s.rex_block_closed(Some(&label), "local", None).unwrap();
        }
        assert_eq!(s.reserved_slots().unwrap(), 0);
        let snap = s.snapshot(&d()).unwrap();
        let status = |id: &str| {
            snap["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["task_id"] == id)
                .unwrap()["status"]
                .clone()
        };
        assert_eq!(status(&reported.task_id), "done");
        assert_eq!(status(&silent.task_id), "failed");
    }

    #[test]
    fn todo_add_with_extended_payload_and_update_with_revision() {
        let mut s = Store::open_in_memory().unwrap();
        let work = space(&mut s, "Work");

        let extra = json!({
            "body": "# Detail\nSome markdown body",
            "priority": "A",
            "state": "waiting",
            "links": ["https://example.com/1"]
        });
        let result = s.add_todo(&work, "Extended TODO", Some(&extra)).unwrap();
        let id = result["request_id"].as_str().unwrap();

        let snap = s.snapshot(&work).unwrap();
        let item = &snap["inbox"][0];
        assert_eq!(item["payload"]["summary"], "Extended TODO");
        assert_eq!(item["payload"]["body"], "# Detail\nSome markdown body");
        assert_eq!(item["payload"]["priority"], "A");
        assert_eq!(item["payload"]["state"], "waiting");
        assert_eq!(item["payload"]["links"][0], "https://example.com/1");
        assert_eq!(item["revision"], 1);

        let fields = json!({"priority": "B", "state": "todo"});
        s.update_todo(&work, id, 1, &fields, "operator").unwrap();

        let snap = s.snapshot(&work).unwrap();
        let item = &snap["inbox"][0];
        assert_eq!(item["payload"]["priority"], "B");
        assert_eq!(item["payload"]["state"], "todo");
        assert_eq!(item["payload"]["body"], "# Detail\nSome markdown body");
        assert_eq!(item["revision"], 2);

        let stale = json!({"priority": "C"});
        assert!(s.update_todo(&work, id, 1, &stale, "operator").is_err());

        let clear = json!({"body": null, "links": null});
        s.update_todo(&work, id, 2, &clear, "operator").unwrap();
        let snap = s.snapshot(&work).unwrap();
        let item = &snap["inbox"][0];
        assert!(item["payload"].get("body").is_none());
        assert!(item["payload"].get("links").is_none());
        assert_eq!(item["payload"]["priority"], "B");
        assert_eq!(item["revision"], 3);
    }

    #[test]
    fn todo_title_and_append_body_keep_existing_text_and_record_previous_values() {
        let mut s = Store::open_in_memory().unwrap();
        let work = space(&mut s, "Work");
        let id = s
            .add_todo(&work, "Old title", Some(&json!({"body": "first"})))
            .unwrap()["request_id"]
            .as_str()
            .unwrap()
            .to_owned();

        s.update_todo(
            &work,
            &id,
            1,
            &json!({"title": " New title ", "append_body": "second"}),
            "reception",
        )
        .unwrap();
        let item = &s.snapshot(&work).unwrap()["inbox"][0];
        assert_eq!(item["payload"]["summary"], "New title");
        assert_eq!(item["payload"]["body"], "first\n\nsecond");

        let event: String = s
            .conn
            .query_row(
                "SELECT payload_json FROM events WHERE event_type='todo_updated'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let event: Value = serde_json::from_str(&event).unwrap();
        assert_eq!(event["actor"], "reception");
        assert_eq!(event["from_revision"], 1);
        assert_eq!(event["to_revision"], 2);
        assert_eq!(event["previous"]["title"], "Old title");
        assert_eq!(event["previous"]["append_body"], "first");

        for bad in [
            json!({"title": "  "}),
            json!({"title": null}),
            json!({"append_body": ""}),
            json!({"body": "x", "append_body": "y"}),
            json!({}),
        ] {
            assert!(s.update_todo(&work, &id, 2, &bad, "operator").is_err());
        }
        let empty = s.add_todo(&work, "No body", None).unwrap()["request_id"]
            .as_str()
            .unwrap()
            .to_owned();
        s.update_todo(
            &work,
            &empty,
            1,
            &json!({"append_body": "only"}),
            "operator",
        )
        .unwrap();
        assert_eq!(
            s.snapshot(&work).unwrap()["inbox"][1]["payload"]["body"],
            "only"
        );
        let near_limit = "a".repeat(16 * 1024 - 2);
        s.update_todo(&work, &id, 2, &json!({"body": near_limit}), "operator")
            .unwrap();
        assert!(
            s.update_todo(&work, &id, 3, &json!({"append_body": "b"}), "operator")
                .is_err()
        );
    }

    #[test]
    fn chief_sees_open_and_recently_closed_todos_with_a_body_head() {
        let mut s = Store::open_in_memory().unwrap();
        let work = space(&mut s, "Work");
        let other = space(&mut s, "Other");
        let long = "あ".repeat(300);
        let open = s
            .add_todo(&work, "Open", Some(&json!({"body": long, "priority": "A"})))
            .unwrap()["request_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let mut closed = vec![];
        for (title, answer) in [
            ("Done", json!({"done": true})),
            ("Canceled", json!({"outcome": "canceled"})),
            ("Old", json!({"done": true})),
        ] {
            let id = s.add_todo(&work, title, None).unwrap()["request_id"]
                .as_str()
                .unwrap()
                .to_owned();
            s.answer_inbox(&id, 1, &answer, "operator").unwrap();
            closed.push(id);
        }
        s.conn
            .execute(
                "UPDATE inbox_items SET answered_at=unixepoch()-90000 WHERE request_id=?1",
                [&closed[2]],
            )
            .unwrap();
        s.add_todo(&other, "Elsewhere", None).unwrap();

        let todos = s.chief_todos(&work).unwrap();
        let seen = todos
            .iter()
            .map(|t| (t["title"].as_str().unwrap(), t["status"].as_str().unwrap()))
            .collect::<Vec<_>>();
        assert_eq!(
            seen,
            [("Open", "open"), ("Canceled", "canceled"), ("Done", "done")]
        );
        assert_eq!(todos[0]["todo_id"], open.as_str());
        assert_eq!(todos[0]["revision"], 1);
        assert_eq!(todos[0]["priority"], "A");
        let head = todos[0]["body_head"].as_str().unwrap();
        assert_eq!(head.chars().count(), 241);
        assert!(head.ends_with('…'));
    }

    #[test]
    fn task_links_keep_the_revision_and_stay_within_the_space() {
        let mut s = Store::open_in_memory().unwrap();
        let work = space(&mut s, "Work");
        let other = space(&mut s, "Other");
        let id = s.add_todo(&work, "Ship", None).unwrap()["request_id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(s.require_todo(&other, &id).is_err());
        assert!(s.link_todo_task(&other, &id, "task_1").is_err());
        s.link_todo_task(&work, &id, "task_1").unwrap();
        assert!(s.link_todo_task(&work, &id, "task_1").is_err());
        s.link_todo_task(&work, &id, "task_2").unwrap();
        let item = &s.snapshot(&work).unwrap()["inbox"][0];
        assert_eq!(item["payload"]["task_ids"], json!(["task_1", "task_2"]));
        assert_eq!(item["revision"], 1);
        s.update_todo(&work, &id, 1, &json!({"priority": "B"}), "reception")
            .unwrap();
        assert_eq!(
            s.snapshot(&work).unwrap()["inbox"][0]["payload"]["task_ids"],
            json!(["task_1", "task_2"])
        );
        assert!(
            s.update_todo(&work, &id, 2, &json!({"task_ids": []}), "reception")
                .is_err()
        );
        s.answer_inbox(&id, 2, &json!({"done": true}), "operator")
            .unwrap();
        assert!(s.link_todo_task(&work, &id, "task_3").is_err());
    }

    #[test]
    fn local_minutes_round_trip() {
        let at = parse_local_minute("2026-12-18T09:05").unwrap();
        assert_eq!(format_local_minute(at).unwrap(), "2026-12-18T09:05");
        for bad in [
            "2026-12-18",
            "2026-13-01T00:00",
            "2026-12-18T24:00",
            "2026-02-31T09:00",
            "2026-12-18T9:05",
            "x",
        ] {
            assert!(parse_local_minute(bad).is_none());
        }
    }

    #[test]
    fn external_id_belongs_to_one_open_todo_per_space() {
        let mut s = Store::open_in_memory().unwrap();
        let work = space(&mut s, "Work");
        let other = space(&mut s, "Other");
        let ids = json!({"external_ids": ["jira:example/ABC-1", "slack:T1/C1/1.2"]});
        let first = s.add_todo(&work, "first", Some(&ids)).unwrap()["request_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let overlap = json!({"external_ids": ["slack:T1/C1/1.2"]});
        assert!(s.add_todo(&work, "dup", Some(&overlap)).is_err());
        s.add_todo(&other, "other space", Some(&overlap)).unwrap();

        let plain = s.add_todo(&work, "plain", None).unwrap()["request_id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            s.update_todo(&work, &plain, 1, &overlap, "operator")
                .is_err()
        );
        s.update_todo(&work, &first, 1, &ids, "operator").unwrap();

        s.answer_inbox(&first, 2, &json!({"outcome": "canceled"}), "operator")
            .unwrap();
        s.update_todo(&work, &plain, 1, &overlap, "operator")
            .unwrap();
        assert!(s.reopen_todo(&work, &first, 3, "operator").is_err());
        s.update_todo(&work, &plain, 2, &json!({"external_ids": null}), "operator")
            .unwrap();
        s.reopen_todo(&work, &first, 3, "operator").unwrap();

        for bad in [
            json!({"external_ids": "x"}),
            json!({"external_ids": [1]}),
            json!({"external_ids": [" "]}),
            json!({"external_ids": ["a "]}),
            json!({"external_ids": ["a", "a"]}),
            json!({"external_ids": (0..17).map(|n| n.to_string()).collect::<Vec<_>>()}),
            json!({"external_ids": ["x".repeat(513)]}),
        ] {
            assert!(s.add_todo(&work, "bad", Some(&bad)).is_err());
        }
    }

    #[test]
    fn todo_cancel_and_reopen_keep_history_and_clear_the_reminder() {
        let mut s = Store::open_in_memory().unwrap();
        let work = space(&mut s, "Work");
        let other = space(&mut s, "Other");
        let id = s.add_todo(&work, "Call back", None).unwrap()["request_id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(s.reopen_todo(&work, &id, 1, "operator").is_err());
        s.remind(&work, &id, 1, now_secs() + 3600).unwrap();
        s.answer_inbox(&id, 2, &json!({"outcome": "canceled"}), "operator")
            .unwrap();
        assert_eq!(s.snapshot(&work).unwrap()["inbox"], json!([]));
        let answer: String = s
            .conn
            .query_row(
                "SELECT answer_json FROM inbox_items WHERE request_id=?1",
                [&id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            todo_outcome(&serde_json::from_str(&answer).unwrap()),
            Some("canceled")
        );

        assert!(s.reopen_todo(&other, &id, 3, "operator").is_err());
        assert!(s.reopen_todo(&work, &id, 2, "operator").is_err());
        s.reopen_todo(&work, &id, 3, "reception").unwrap();
        let item = &s.snapshot(&work).unwrap()["inbox"][0];
        assert_eq!(item["revision"], 4);
        assert!(item["remind_at"].is_null());
        let decisions: i64 = s
            .conn
            .query_row(
                "SELECT COUNT(*) FROM decisions WHERE request_id=?1",
                [&id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(decisions, 1);

        s.update_todo(
            &work,
            &id,
            4,
            &json!({"title": "Call back today"}),
            "operator",
        )
        .unwrap();
        s.answer_inbox(&id, 5, &json!({"done": true}), "operator")
            .unwrap();
        let changes = s.workflow_snapshot(&work).unwrap()["changes"].clone();
        let seen = changes
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                (
                    c["kind"].as_str().unwrap(),
                    c["title"].as_str().unwrap(),
                    c["outcome"].as_str().unwrap_or(""),
                    c["actor"].as_str().unwrap_or(""),
                    c["fields"].as_str().unwrap_or(""),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            seen,
            [
                ("inbox_opened", "Call back", "", "", ""),
                ("inbox_answered", "Call back", "canceled", "operator", ""),
                ("todo_reopened", "Call back", "", "reception", ""),
                ("todo_updated", "Call back today", "", "operator", "title"),
                ("inbox_answered", "Call back today", "done", "operator", ""),
            ]
        );
        let question = s
            .ask_human_in(
                Some(&work),
                None,
                None,
                "reception_question",
                &reception_payload(),
                None,
            )
            .unwrap();
        assert!(
            s.answer_inbox(
                question["request_id"].as_str().unwrap(),
                1,
                &json!({"outcome": "canceled"}),
                "operator"
            )
            .is_err()
        );
    }

    #[test]
    fn todo_add_validates_extended_fields() {
        let mut s = Store::open_in_memory().unwrap();
        let work = space(&mut s, "Work");

        let bad_priority = json!({"priority": "X"});
        assert!(s.add_todo(&work, "test", Some(&bad_priority)).is_err());

        let bad_state = json!({"state": "invalid"});
        assert!(s.add_todo(&work, "test", Some(&bad_state)).is_err());

        let long_body = json!({"body": "x".repeat(16 * 1024 + 1)});
        assert!(s.add_todo(&work, "test", Some(&long_body)).is_err());

        let ok_body = json!({"body": "x".repeat(16 * 1024)});
        assert!(s.add_todo(&work, "test", Some(&ok_body)).is_ok());

        let numeric_priority = json!({"priority": 123});
        assert!(s.add_todo(&work, "test", Some(&numeric_priority)).is_err());

        let numeric_state = json!({"state": 42});
        assert!(s.add_todo(&work, "test", Some(&numeric_state)).is_err());

        let numeric_body = json!({"body": 123});
        assert!(s.add_todo(&work, "test", Some(&numeric_body)).is_err());

        let non_array_links = json!({"links": "https://example.com"});
        assert!(s.add_todo(&work, "test", Some(&non_array_links)).is_err());

        let non_string_link_entry = json!({"links": [123]});
        assert!(
            s.add_todo(&work, "test", Some(&non_string_link_entry))
                .is_err()
        );

        let non_object_extra = json!("not an object");
        assert!(s.add_todo(&work, "test", Some(&non_object_extra)).is_err());

        let too_many_links = json!({"links": vec!["https://example.com"; 17]});
        assert!(s.add_todo(&work, "test", Some(&too_many_links)).is_err());

        let long_link = json!({"links": ["x".repeat(2 * 1024 + 1)]});
        assert!(s.add_todo(&work, "test", Some(&long_link)).is_err());

        let unknown_key = json!({"prioriy": "A"});
        assert!(s.add_todo(&work, "test", Some(&unknown_key)).is_err());
    }

    #[test]
    fn todo_update_rejects_wrong_space_and_non_todo() {
        let mut s = Store::open_in_memory().unwrap();
        let work = space(&mut s, "Work");
        let other = space(&mut s, "Other");

        let result = s.add_todo(&work, "TODO", None).unwrap();
        let id = result["request_id"].as_str().unwrap();

        let fields = json!({"priority": "A"});
        assert!(s.update_todo(&other, id, 1, &fields, "operator").is_err());
        assert!(
            s.update_todo(&work, "nonexistent", 1, &fields, "operator")
                .is_err()
        );

        s.answer_inbox(id, 1, &json!({"done": true}), "operator")
            .unwrap();
        assert!(s.update_todo(&work, id, 2, &fields, "operator").is_err());
    }

    #[test]
    fn todo_update_rejects_unknown_fields_and_bad_types() {
        let mut s = Store::open_in_memory().unwrap();
        let work = space(&mut s, "Work");

        let result = s.add_todo(&work, "TODO", None).unwrap();
        let id = result["request_id"].as_str().unwrap();

        let unknown = json!({"summary": "new title"});
        assert!(s.update_todo(&work, id, 1, &unknown, "operator").is_err());

        let numeric_priority = json!({"priority": 123});
        assert!(
            s.update_todo(&work, id, 1, &numeric_priority, "operator")
                .is_err()
        );

        let non_array_links = json!({"links": "not an array"});
        assert!(
            s.update_todo(&work, id, 1, &non_array_links, "operator")
                .is_err()
        );
    }

    fn permission_card() -> Value {
        json!({
            "summary": "s",
            "decision_needed": "d",
            "background": "b",
            "impact": "i",
            "recommendation": "r",
        })
    }

    #[test]
    fn abandoned_wait_expires_only_the_owned_open_card() {
        let mut s = Store::open_in_memory().unwrap();
        enqueue(&mut s, "t");
        let claim = s.claim_next().unwrap().unwrap();
        let r = s
            .ask_human(
                Some(&claim.attempt_id),
                Some(&claim.capability),
                "permission",
                &permission_card(),
                None,
            )
            .unwrap();
        let request_id = r["request_id"].as_str().unwrap().to_string();

        // Another attempt, a bad capability and an unknown request are
        // refused, and the card stays open.
        assert!(
            s.expire_abandoned_wait(&request_id, "att_other", &claim.capability, "timeout", None)
                .is_err()
        );
        assert!(
            s.expire_abandoned_wait(&request_id, &claim.attempt_id, "wrong", "timeout", None)
                .is_err()
        );
        assert!(
            s.expire_abandoned_wait(
                "req_missing",
                &claim.attempt_id,
                &claim.capability,
                "timeout",
                None,
            )
            .is_err()
        );
        assert_eq!(s.inbox_answer(&request_id).unwrap()["status"], "open");

        // The owner with its capability expires the card, exactly once,
        // and the attempt leaves the waiting state as after an answer.
        assert!(
            s.expire_abandoned_wait(
                &request_id,
                &claim.attempt_id,
                &claim.capability,
                "timeout",
                Some("daemon request timed out"),
            )
            .unwrap()
        );
        let answer = s.inbox_answer(&request_id).unwrap();
        assert_eq!(answer["status"], "expired");
        assert_eq!(answer["revision"], 2);
        let state: String = s
            .conn
            .query_row(
                "SELECT agent_state FROM attempts WHERE id=?1",
                [&claim.attempt_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(state, "busy");
        assert!(
            !s.expire_abandoned_wait(
                &request_id,
                &claim.attempt_id,
                &claim.capability,
                "timeout",
                None,
            )
            .unwrap()
        );
        assert_eq!(s.inbox_answer(&request_id).unwrap()["revision"], 2);

        // The reason is distinguishable in the history event.
        let (kind, payload): (String, String) = s
            .conn
            .query_row(
                "SELECT event_type, payload_json FROM events
                 WHERE event_type='inbox_wait_lost' AND payload_json LIKE ?1",
                [format!("%{request_id}%")],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(kind, "inbox_wait_lost");
        let payload: Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(payload["reason"], "timeout");
        assert_eq!(payload["detail"], "daemon request timed out");
        assert_eq!(payload["attempt_id"], json!(claim.attempt_id));

        // A question card is not lapse-synced: only an approval closes this
        // way, so the report changes nothing and the attempt-end expiry
        // still covers the card.
        let q = s
            .ask_human(
                Some(&claim.attempt_id),
                Some(&claim.capability),
                "question",
                &permission_card(),
                None,
            )
            .unwrap();
        let qid = q["request_id"].as_str().unwrap().to_string();
        assert!(
            !s.expire_abandoned_wait(&qid, &claim.attempt_id, &claim.capability, "timeout", None)
                .unwrap()
        );
        assert_eq!(s.inbox_answer(&qid).unwrap()["status"], "open");
        let state: String = s
            .conn
            .query_row(
                "SELECT agent_state FROM attempts WHERE id=?1",
                [&claim.attempt_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(state, "waiting_question");
        let lost: i64 = s
            .conn
            .query_row(
                "SELECT COUNT(*) FROM events WHERE event_type='inbox_wait_lost'
                 AND payload_json LIKE ?1",
                [format!("%{qid}%")],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(lost, 0);
    }

    #[test]
    fn abandoned_wait_preserves_answered_shared_and_foreign_cards() {
        let mut s = Store::open_in_memory().unwrap();
        s.set_worker_limit(WorkerLimitSetting::Manual(WorkerLimit::new(4).unwrap()))
            .unwrap();
        let mut ids = vec![];
        let mut claims = vec![];
        for (title, key) in [("a", None), ("b", None), ("c", Some("k"))] {
            enqueue(&mut s, title);
            let claim = s.claim_next().unwrap().unwrap();
            let r = s
                .ask_human(
                    Some(&claim.attempt_id),
                    Some(&claim.capability),
                    "permission",
                    &permission_card(),
                    key,
                )
                .unwrap();
            ids.push(r["request_id"].as_str().unwrap().to_string());
            claims.push(claim);
        }
        // An answered card is left alone: a normal approval still works and
        // a later lapse report cannot undo it.
        s.answer_inbox(&ids[0], 1, &json!({"decision": "allow"}), "operator")
            .unwrap();
        assert!(
            !s.expire_abandoned_wait(
                &ids[0],
                &claims[0].attempt_id,
                &claims[0].capability,
                "timeout",
                None,
            )
            .unwrap()
        );
        assert_eq!(s.inbox_answer(&ids[0]).unwrap()["status"], "answered");
        // A card carrying a dedupe key can be shared by concurrent
        // waiters, so waiter loss never expires it.
        assert!(
            !s.expire_abandoned_wait(
                &ids[2],
                &claims[2].attempt_id,
                &claims[2].capability,
                "timeout",
                None,
            )
            .unwrap()
        );
        assert_eq!(s.inbox_answer(&ids[2]).unwrap()["status"], "open");
        // One attempt's lapsed wait cannot touch another attempt's card.
        assert!(
            s.expire_abandoned_wait(
                &ids[1],
                &claims[0].attempt_id,
                &claims[0].capability,
                "timeout",
                None,
            )
            .is_err()
        );
        assert_eq!(s.inbox_answer(&ids[1]).unwrap()["status"], "open");
        // The owner's own lapsed wait expires its card.
        assert!(
            s.expire_abandoned_wait(
                &ids[1],
                &claims[1].attempt_id,
                &claims[1].capability,
                "timeout",
                None,
            )
            .unwrap()
        );
        assert_eq!(s.inbox_answer(&ids[1]).unwrap()["status"], "expired");
    }

    #[test]
    fn a_late_answer_is_invalid_and_the_race_is_guarded() {
        let mut s = Store::open_in_memory().unwrap();
        enqueue(&mut s, "t");
        let claim = s.claim_next().unwrap().unwrap();
        let r = s
            .ask_human(
                Some(&claim.attempt_id),
                Some(&claim.capability),
                "permission",
                &permission_card(),
                None,
            )
            .unwrap();
        let request_id = r["request_id"].as_str().unwrap().to_string();

        // The wait lapses first: a late answer is refused and changes nothing.
        assert!(
            s.expire_abandoned_wait(
                &request_id,
                &claim.attempt_id,
                &claim.capability,
                "timeout",
                None,
            )
            .unwrap()
        );
        assert!(
            s.answer_inbox(&request_id, 2, &json!({"decision": "allow"}), "operator")
                .is_err()
        );
        assert!(
            s.answer_inbox(&request_id, 1, &json!({"decision": "allow"}), "operator")
                .is_err()
        );
        let answer = s.inbox_answer(&request_id).unwrap();
        assert_eq!(answer["status"], "expired");
        assert_eq!(answer["revision"], 2);
        assert!(answer["answer"].is_null());
    }

    #[test]
    fn a_lapse_keeps_other_waits_and_updates_the_counts() {
        let mut s = Store::open_in_memory().unwrap();
        enqueue(&mut s, "t");
        let claim = s.claim_next().unwrap().unwrap();
        let mut ids = vec![];
        for _ in 0..2 {
            let r = s
                .ask_human(
                    Some(&claim.attempt_id),
                    Some(&claim.capability),
                    "permission",
                    &permission_card(),
                    None,
                )
                .unwrap();
            ids.push(r["request_id"].as_str().unwrap().to_string());
        }
        let needs_you = |s: &Store| -> i64 {
            s.list_spaces()
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["space_id"] == json!(d().as_str()))
                .unwrap()["needs_you"]
                .as_i64()
                .unwrap()
        };
        let before = needs_you(&s);
        // One of two concurrently waited cards lapses: only it closes, the
        // other wait continues, and the attempt keeps waiting.
        assert!(
            s.expire_abandoned_wait(
                &ids[0],
                &claim.attempt_id,
                &claim.capability,
                "rejected:not_found",
                None,
            )
            .unwrap()
        );
        assert_eq!(s.inbox_answer(&ids[0]).unwrap()["status"], "expired");
        assert_eq!(s.inbox_answer(&ids[1]).unwrap()["status"], "open");
        assert_eq!(needs_you(&s), before - 1);
        let state: String = s
            .conn
            .query_row(
                "SELECT agent_state FROM attempts WHERE id=?1",
                [&claim.attempt_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(state, "waiting_permission");
        // When the last wait lapses too, the attempt leaves the waiting state.
        assert!(
            s.expire_abandoned_wait(
                &ids[1],
                &claim.attempt_id,
                &claim.capability,
                "timeout",
                None,
            )
            .unwrap()
        );
        assert_eq!(needs_you(&s), before - 2);
        let state: String = s
            .conn
            .query_row(
                "SELECT agent_state FROM attempts WHERE id=?1",
                [&claim.attempt_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(state, "busy");
    }

    #[test]
    fn a_lapse_preserves_an_open_question_and_keeps_waiting_on_it() {
        let mut s = Store::open_in_memory().unwrap();
        enqueue(&mut s, "t");
        let claim = s.claim_next().unwrap().unwrap();
        // A question card opened first, then a permission card, so the
        // attempt waits on the permission.
        let q = s
            .ask_human(
                Some(&claim.attempt_id),
                Some(&claim.capability),
                "question",
                &permission_card(),
                None,
            )
            .unwrap();
        let qid = q["request_id"].as_str().unwrap().to_string();
        let p = s
            .ask_human(
                Some(&claim.attempt_id),
                Some(&claim.capability),
                "permission",
                &permission_card(),
                None,
            )
            .unwrap();
        let pid = p["request_id"].as_str().unwrap().to_string();

        // The permission wait lapses: only it closes. The other open
        // question is preserved, so the attempt keeps waiting on it.
        assert!(
            s.expire_abandoned_wait(&pid, &claim.attempt_id, &claim.capability, "timeout", None)
                .unwrap()
        );
        assert_eq!(s.inbox_answer(&pid).unwrap()["status"], "expired");
        let question = s.inbox_answer(&qid).unwrap();
        assert_eq!(question["status"], "open");
        assert_eq!(question["revision"], 1);
        let state: String = s
            .conn
            .query_row(
                "SELECT agent_state FROM attempts WHERE id=?1",
                [&claim.attempt_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(state, "waiting_question");

        // The preserved question can still be answered normally.
        s.answer_inbox(&qid, 1, &json!({"text": "ok"}), "operator")
            .unwrap();
        assert_eq!(s.inbox_answer(&qid).unwrap()["status"], "answered");
    }
}
