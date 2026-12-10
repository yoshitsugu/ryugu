//! ryugu-daemon: scheduler + IPC server (Headless Alpha).
//!
//! - Unix socket, JSON-lines protocol with `protocol_version/request_id`.
//! - Roles: operator / reception (token files, 0600) and worker
//!   (per-attempt capability). Peer uid is checked via `SO_PEERCRED`.
//!   Same-UID isolation is not claimed (see plan §7 threat model).
//! - Scheduler thread claims tasks under the persisted slot limit and
//!   spawns workers through the backend; monitor thread finalizes
//!   exits. External effects are recorded in `operations` first.

mod rex_events;
mod store;

use rex_adapter::{BlockSpec, ProcessBackend, RexBackend, SpawnSpec, WorkerBackend};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ryugu_core::{DetailConfig, Priority, WorkerLimit, ct_eq, sha256_hex};
use store::{
    Claim, EnqueueRequest, ManagerTurn, ScheduleSpec, SidecarRecord, Store, StoreError,
    UnvalidatedEnqueueRequest, UnvalidatedScheduleSpec, random_hex,
};

const PROTOCOL_VERSION: u64 = 1;
const MAX_LINE: u64 = 1_048_576;
const MAX_CONNECTIONS: usize = 32;
const CONNECTION_READ_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECTION_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

struct Config {
    state_dir: PathBuf,
    socket_path: PathBuf,
    worker_argv: Vec<String>,
    reception_argv: Vec<String>,
    allowed_roots: Vec<PathBuf>,
    backend_kind: String,
    rex_bin: String,
    reception_label: String,
    rex_hosts: Vec<RexHost>,
}

#[derive(Clone, Debug)]
struct RexHost {
    name: String,
    server: Option<String>,
    ssh: Option<String>,
    state_dir: Option<String>,
    socket: Option<String>,
    cli: Option<String>,
    workspace_root: Option<String>,
    worker_cmd: Option<Vec<String>>,
    worker_limit: Option<u32>,
}

struct Daemon {
    store: Mutex<Store>,
    backend: Box<dyn WorkerBackend>,
    cfg: Config,
    operator_token_hash: String,
    reception_token_hash: String,
    sidecar_lock: Mutex<()>,
    active_connections: std::sync::atomic::AtomicUsize,
}

fn main() {
    let cfg = parse_args();
    if let Err(e) = run(cfg) {
        eprintln!("ryugu-daemon: {e}");
        std::process::exit(1);
    }
}

fn kebab_name(name: &str) -> String {
    kebab_name_limit(name, 3)
}

fn kebab_name_limit(name: &str, words: usize) -> String {
    name.to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|p| !p.is_empty())
        .take(words)
        .collect::<Vec<_>>()
        .join("-")
        .chars()
        .take(48)
        .collect::<String>()
        .trim_end_matches('-')
        .to_string()
}

fn sidecar_name(name: &str) -> String {
    let name = kebab_name_limit(name, 4);
    if name.is_empty() {
        "sidecar".into()
    } else {
        name
    }
}

fn sidecar_argv(source: &Value) -> Result<Vec<String>, (&'static str, String)> {
    if let Some(cmd) = source.get("command").and_then(|v| v.as_str()) {
        if cmd.trim().is_empty() || cmd.chars().count() > 8192 {
            return Err((
                "invalid_argument",
                "sidecar command must be 1..=8192 chars".into(),
            ));
        }
        return Ok(vec!["sh".into(), "-lc".into(), cmd.to_string()]);
    }
    let Some(items) = source.get("argv").and_then(|v| v.as_array()) else {
        return Err(("invalid_argument", "argv or command is required".into()));
    };
    if items.is_empty() || items.len() > 64 {
        return Err(("invalid_argument", "argv must have 1..=64 items".into()));
    }
    let mut argv = Vec::with_capacity(items.len());
    for item in items {
        let Some(arg) = item.as_str() else {
            return Err(("invalid_argument", "argv items must be strings".into()));
        };
        if arg.is_empty() || arg.chars().count() > 4096 {
            return Err((
                "invalid_argument",
                "argv items must be 1..=4096 chars".into(),
            ));
        }
        argv.push(arg.to_string());
    }
    Ok(argv)
}

fn start_sidecar(
    daemon: &Daemon,
    worker_id: &str,
    name: &str,
    argv: &[String],
) -> Result<Value, (&'static str, String)> {
    if daemon.cfg.backend_kind != "rex" {
        return Err((
            "invalid_argument",
            "sidecar blocks require the rex backend".into(),
        ));
    }
    if argv.is_empty() || argv.iter().any(std::string::String::is_empty) {
        return Err(("invalid_argument", "sidecar command is empty".into()));
    }
    // Serialize check-then-spawn so the same sidecar name cannot race
    // into two Rex blocks with one database record.
    let _guard = daemon.sidecar_lock.lock().unwrap();
    let name = sidecar_name(name);
    let ctx = {
        let store = daemon.store.lock().unwrap();
        if let Some(existing) = store.open_sidecar(worker_id, &name).map_err(store_err)? {
            return Ok(existing);
        }
        store.worker_context(worker_id).map_err(store_err)?
    };
    let host_name = ctx["host"].as_str().unwrap_or("local").to_string();
    let existing_cwd = ctx["worktree_path"]
        .as_str()
        .or_else(|| ctx["repo_path"].as_str());
    let cwd = match existing_cwd {
        Some(path) => {
            if host_name == "local" && !Path::new(path).is_dir() {
                return Err((
                    "invalid_argument",
                    format!("worker workspace does not exist: {path}"),
                ));
            }
            path.to_string()
        }
        None if host_name != "local" => {
            let host = rex_host(daemon, &host_name)
                .ok_or(("invalid_argument", format!("unknown host {host_name}")))?;
            let root = host.workspace_root.clone().ok_or((
                "invalid_argument",
                format!("host {host_name} has no workspace_root"),
            ))?;
            let path = format!(
                "{root}/workspaces/{}",
                worker_id.trim_start_matches("worker_")
            );
            run_ssh(host, &format!("mkdir -p {}", shell_quote(&path)), None)
                .map_err(|e| ("internal", e))?;
            path
        }
        None => {
            let path = daemon
                .cfg
                .state_dir
                .join("workspaces")
                .join(worker_id.trim_start_matches("worker_"));
            std::fs::create_dir_all(&path).map_err(|e| ("internal", e.to_string()))?;
            path.to_string_lossy().into_owned()
        }
    };
    let session_label = ctx["rex_session_label"]
        .as_str()
        .unwrap_or("ryugu-worker")
        .to_string();
    let label = format!("sidecar-{name}");
    let spawned = daemon
        .backend
        .spawn_block(&BlockSpec {
            session_label: session_label.clone(),
            label: label.clone(),
            argv: argv.to_vec(),
            cwd: cwd.clone(),
            anchor_label: ctx["agent_label"]
                .as_str()
                .map(std::string::ToString::to_string),
            correlation_id: format!("sidecar-{worker_id}-{name}"),
            server: host_server(daemon, &host_name),
        })
        .map_err(|e| ("internal", e))?;
    let command = json!(argv);
    let recorded = {
        let mut store = daemon.store.lock().unwrap();
        store.record_sidecar(SidecarRecord {
            worker_id,
            name: &name,
            label: &spawned.label,
            handle: &spawned.handle,
            command: &command,
            cwd: &cwd,
            session_label: &session_label,
            rex_session_id: spawned.rex_session_id.as_deref(),
            rex_block_id: spawned.rex_block_id.as_deref(),
        })
    };
    match recorded {
        Ok(block) => Ok(block),
        Err(e) => {
            // Do not leave an untracked block behind.
            let _ = daemon.backend.close_block(&spawned.handle);
            Err(store_err(e))
        }
    }
}

fn close_sidecar(daemon: &Daemon, block_id: &str) -> Result<(), (&'static str, String)> {
    let _guard = daemon.sidecar_lock.lock().unwrap();
    let block = daemon
        .store
        .lock()
        .unwrap()
        .get_block(block_id)
        .map_err(store_err)?;
    if block["kind"] != "sidecar" {
        return Err((
            "invalid_argument",
            "only sidecar blocks can be closed directly".into(),
        ));
    }
    if block["state"] == "open" {
        daemon
            .backend
            .close_block(block["handle"].as_str().unwrap_or(""))
            .map_err(|e| ("internal", e))?;
        daemon
            .store
            .lock()
            .unwrap()
            .mark_block_closed(block_id)
            .map_err(store_err)?;
    }
    Ok(())
}

fn host_server(daemon: &Daemon, host: &str) -> Option<String> {
    if host == "local" {
        return None;
    }
    daemon
        .cfg
        .rex_hosts
        .iter()
        .find(|h| h.name == host)
        .and_then(|h| {
            h.server
                .clone()
                .or_else(|| h.ssh.as_ref().map(|ssh| format!("ssh://{ssh}")))
        })
}

fn rex_host<'a>(daemon: &'a Daemon, host: &str) -> Option<&'a RexHost> {
    daemon.cfg.rex_hosts.iter().find(|h| h.name == host)
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn read_bounded<R: Read + Send + 'static>(
    pipe: Option<R>,
    max_output: usize,
) -> std::thread::JoinHandle<(Vec<u8>, bool)> {
    std::thread::spawn(move || {
        let mut output = Vec::new();
        let mut overflow = false;
        if let Some(mut pipe) = pipe {
            let mut chunk = [0_u8; 8192];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => {
                        let remaining = max_output.saturating_sub(output.len());
                        let keep = remaining.min(read);
                        output.extend_from_slice(&chunk[..keep]);
                        overflow |= keep < read;
                    }
                }
            }
        }
        (output, overflow)
    })
}

fn run_command_timeout(
    mut command: std::process::Command,
    stdin: Option<&[u8]>,
    timeout: Duration,
    max_output: usize,
) -> Result<std::process::Output, String> {
    command
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .process_group(0);
    let mut child = command.spawn().map_err(|e| e.to_string())?;
    let pid = i32::try_from(child.id()).map_err(|_| "child pid out of range".to_string())?;
    let input = stdin.map(<[u8]>::to_vec);
    let stdin_thread = child.stdin.take().map(|mut pipe| {
        std::thread::spawn(move || {
            if let Some(input) = input {
                let _ = pipe.write_all(&input);
            }
        })
    });
    let stdout_thread = read_bounded(child.stdout.take(), max_output);
    let stderr_thread = read_bounded(child.stderr.take(), max_output);
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(status) => break status,
            None if std::time::Instant::now() >= deadline => {
                // SAFETY: pid is the process group created for this child.
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
                let _ = child.wait();
                return Err(format!("command timed out after {}s", timeout.as_secs()));
            }
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    };
    if let Some(thread) = stdin_thread {
        let _ = thread.join();
    }
    let (stdout, stdout_overflow) = stdout_thread.join().unwrap_or_default();
    let (stderr, stderr_overflow) = stderr_thread.join().unwrap_or_default();
    if stdout_overflow || stderr_overflow {
        return Err("command output exceeded limit".to_owned());
    }
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

/// Run a POSIX shell script on a configured remote host over SSH.
fn run_ssh(host: &RexHost, script: &str, stdin: Option<&str>) -> Result<String, String> {
    let ssh = host
        .ssh
        .as_deref()
        .ok_or_else(|| format!("host {} has no ssh target", host.name))?;
    let mut command = std::process::Command::new("ssh");
    command.args([
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=10",
        ssh,
        script,
    ]);
    let out = run_command_timeout(
        command,
        stdin.map(str::as_bytes),
        Duration::from_secs(30),
        8 * 1024 * 1024,
    )
    .map_err(|e| format!("ssh {}: {e}", host.name))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!(
            "ssh {} failed: {}",
            host.name,
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

fn worker_diff_value(daemon: &Daemon, worker_id: &str) -> Result<Value, (&'static str, String)> {
    const MAX_DIFF: usize = 4 * 1024 * 1024;
    let context = daemon
        .store
        .lock()
        .unwrap()
        .worker_diff_context(worker_id)
        .map_err(store_err)?;
    let host_name = context["host"].as_str().unwrap_or("local");
    let worktree = context["worktree_path"].as_str();
    let (status, diff) = match worktree {
        Some(wt) if host_name != "local" => {
            let host = rex_host(daemon, host_name)
                .ok_or(("invalid_argument", format!("unknown host {host_name}")))?;
            let script = format!(
                "cd {} || exit 1; git status --porcelain || exit 1; echo __RYUGU_DIFF__; git diff HEAD || exit 1; git ls-files --others --exclude-standard | head -50 | while IFS= read -r f; do git diff --no-index -- /dev/null \"$f\"; rc=$?; [ $rc -le 1 ] || exit 1; done",
                shell_quote(wt)
            );
            let out = run_ssh(host, &script, None).map_err(|e| ("internal", e))?;
            out.split_once("__RYUGU_DIFF__\n")
                .map(|(a, b)| (a.to_owned(), b.to_owned()))
                .ok_or(("internal", "remote diff output was malformed".into()))?
        }
        Some(wt) => {
            let run = |args: &[&str], allow_difference: bool| {
                let mut command = std::process::Command::new("git");
                command.arg("-C").arg(wt).args(args);
                let output =
                    run_command_timeout(command, None, Duration::from_secs(20), 8 * 1024 * 1024)
                        .map_err(|e| ("internal", e))?;
                let code = output.status.code().unwrap_or(-1);
                if code == 0 || (allow_difference && code == 1) {
                    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
                } else {
                    Err((
                        "internal",
                        format!(
                            "git {} failed: {}",
                            args.first().unwrap_or(&""),
                            String::from_utf8_lossy(&output.stderr).trim()
                        ),
                    ))
                }
            };
            let status = run(&["status", "--porcelain"], false)?;
            let mut diff = run(&["diff", "HEAD"], false)?;
            let untracked = run(&["ls-files", "--others", "--exclude-standard"], false)?;
            for path in untracked.lines().take(50).filter(|path| !path.is_empty()) {
                diff.push_str(&run(
                    &["diff", "--no-index", "--", "/dev/null", path],
                    true,
                )?);
            }
            (status, diff)
        }
        None => (String::new(), String::new()),
    };
    // Fingerprint the full diff, even when the response is truncated,
    // so a comment cannot silently target unseen changes.
    let fingerprint = sha256_hex(format!("{status}\0{diff}").as_bytes());
    let truncated = diff.len() > MAX_DIFF;
    let diff = if truncated {
        let mut end = MAX_DIFF;
        while !diff.is_char_boundary(end) {
            end -= 1;
        }
        diff[..end].to_owned()
    } else {
        diff
    };
    Ok(json!({
        "worktree": worktree,
        "host": host_name,
        "attempt_id": context["attempt_id"],
        "base_commit": context["base_commit"],
        "status": status,
        "diff": diff,
        "fingerprint": fingerprint,
        "truncated": truncated,
    }))
}

fn attempt_log_tail(
    daemon: &Daemon,
    attempt_id: &str,
    max_bytes: usize,
) -> Result<Value, (&'static str, String)> {
    let context = daemon
        .store
        .lock()
        .unwrap()
        .attempt_context(attempt_id)
        .map_err(store_err)?;
    let host_name = context["host"].as_str().unwrap_or("local");
    let (log, note) = if host_name == "local" {
        let path = daemon
            .cfg
            .state_dir
            .join("logs")
            .join(format!("{attempt_id}.log"));
        match std::fs::File::open(&path) {
            Ok(mut file) => {
                let len = file.metadata().map_or(0, |meta| meta.len());
                let start = len.saturating_sub(max_bytes as u64);
                let _ = file.seek(SeekFrom::Start(start));
                let mut bytes = Vec::new();
                let _ = file.take(max_bytes as u64).read_to_end(&mut bytes);
                (
                    String::from_utf8_lossy(&bytes).into_owned(),
                    if daemon.cfg.backend_kind == "rex" {
                        "Rex capture is available in the terminal tab; this is the daemon worker log."
                    } else {
                        ""
                    },
                )
            }
            Err(_) => (
                String::new(),
                if daemon.cfg.backend_kind == "rex" {
                    "No daemon log file for this Rex attempt; use the terminal tab capture."
                } else {
                    "No worker log file yet."
                },
            ),
        }
    } else {
        let host = rex_host(daemon, host_name)
            .ok_or(("invalid_argument", format!("unknown host {host_name}")))?;
        let Some(state_dir) = host.state_dir.as_deref() else {
            return Ok(json!({
                "attempt_id": attempt_id,
                "host": host_name,
                "log": "",
                "note": "Remote host has no state_dir configured for worker logs.",
            }));
        };
        let path = format!("{state_dir}/logs/{attempt_id}.log");
        let script = format!(
            "if [ -f {0} ]; then tail -c {1} {0}; else printf '__RYUGU_LOG_MISSING__'; fi",
            shell_quote(&path),
            max_bytes
        );
        let output = run_ssh(host, &script, None).map_err(|e| ("internal", e))?;
        if output == "__RYUGU_LOG_MISSING__" {
            (String::new(), "No worker log file on the remote host yet.")
        } else {
            (output, "")
        }
    };
    Ok(json!({
        "attempt_id": attempt_id,
        "task_id": context["task_id"],
        "worker_id": context["worker_id"],
        "host": host_name,
        "backend": daemon.cfg.backend_kind,
        "log": log,
        "note": note,
    }))
}

fn handoff_info(daemon: &Daemon, worker_id: &str) -> Result<Value, (&'static str, String)> {
    let snap = daemon.store.lock().unwrap().snapshot().map_err(store_err)?;
    let worker = snap["workers"]
        .as_array()
        .and_then(|workers| workers.iter().find(|w| w["worker_id"] == worker_id))
        .ok_or(("not_found", "worker not found".into()))?;
    let host = worker["host"].as_str().unwrap_or("local");
    let server = host_server(daemon, host);
    let label = worker["rex_session_label"].as_str().unwrap_or("");
    let instruction = match &server {
        Some(server) => {
            format!("Open a Rex client connected to {server} and pick session {label}.")
        }
        None => format!("Open a Rex client connected to this machine and pick session {label}."),
    };
    Ok(json!({
        "worker_id": worker_id,
        "title": worker["title"],
        "daemon_id": daemon.store.lock().unwrap().daemon_id().unwrap_or_default(),
        "host": host,
        "server": server,
        "session_label": label,
        "session_id": worker["rex_session_id"],
        "rex_state": worker["rex_state"],
        "client_count": worker["client_count"],
        "instruction": instruction,
    }))
}

fn adopt_rex_session(
    daemon: &Daemon,
    target: &str,
    name: Option<&str>,
    host: &str,
    repo_path: Option<&str>,
) -> Result<Value, (&'static str, String)> {
    if daemon.cfg.backend_kind != "rex" {
        return Err((
            "invalid_argument",
            "adoption requires the rex backend".into(),
        ));
    }
    let server = host_server(daemon, host);
    let inspect_raw = daemon
        .backend
        .session_inspect(server.as_deref(), target)
        .map_err(|e| ("not_found", e))?;
    let items = parse_rex_items(&inspect_raw);
    let (session_id, label) = items
        .iter()
        .find(|(_, label)| label.is_some())
        .cloned()
        .unwrap_or((None, None));
    let session_label = label.unwrap_or_else(|| target.to_string());
    let blocks_raw = daemon
        .backend
        .list_blocks(server.as_deref(), &session_label)
        .unwrap_or_else(|_| "[]".into());
    let mut used_names = std::collections::HashSet::new();
    let blocks: Vec<Value> = parse_rex_items(&blocks_raw)
        .into_iter()
        .filter_map(|(block_id, label)| {
            let label = label?;
            if label == "anchor" {
                return None;
            }
            let mut name = sidecar_name(&label);
            let base = name.clone();
            let mut n = 2;
            while !used_names.insert(name.clone()) {
                name = format!("{base}-{n}");
                n += 1;
            }
            let handle = daemon
                .backend
                .make_handle(
                    server.as_deref(),
                    &session_label,
                    &label,
                    &format!("adopted-{label}"),
                )
                .ok()?;
            Some(json!({
                "name": name,
                "label": label,
                "handle": handle,
                "rex_block_id": block_id,
            }))
        })
        .collect();
    let worker_name = name.map_or_else(
        || kebab_name(&session_label),
        std::string::ToString::to_string,
    );
    let worker_name = if worker_name.is_empty() {
        session_label.clone()
    } else {
        worker_name
    };
    let mut store = daemon.store.lock().unwrap();
    store
        .adopt_worker(
            &worker_name,
            &session_label,
            session_id.as_deref(),
            host,
            repo_path,
            &blocks,
        )
        .map_err(store_err)
}

fn parse_args() -> Config {
    let mut state_dir: Option<PathBuf> = None;
    let mut socket_path: Option<PathBuf> = None;
    let mut worker_argv: Option<Vec<String>> = None;
    let mut reception_argv: Option<Vec<String>> = None;
    let mut allowed_roots: Vec<PathBuf> = Vec::new();
    let mut backend_kind = std::env::var("RYUGU_BACKEND").unwrap_or_else(|_| "process".into());
    let mut rex_bin = std::env::var("RYUGU_REX_BIN").unwrap_or_else(|_| "rex".into());
    let mut reception_label = std::env::var("RYUGU_RECEPTION_LABEL").unwrap_or_default();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--state-dir" => {
                i += 1;
                state_dir = Some(PathBuf::from(&args[i]));
            }
            "--socket" => {
                i += 1;
                socket_path = Some(PathBuf::from(&args[i]));
            }
            "--worker-cmd-json" => {
                i += 1;
                worker_argv = serde_json::from_str(&args[i]).ok();
            }
            "--manager-cmd-json" | "--reception-cmd-json" => {
                i += 1;
                reception_argv = serde_json::from_str(&args[i]).ok();
            }
            "--backend" => {
                i += 1;
                backend_kind.clone_from(&args[i]);
            }
            "--rex-bin" => {
                i += 1;
                rex_bin.clone_from(&args[i]);
            }
            "--manager-label" | "--reception-label" => {
                i += 1;
                reception_label.clone_from(&args[i]);
            }
            "--allowed-root" => {
                i += 1;
                allowed_roots.push(PathBuf::from(&args[i]));
            }
            other => {
                eprintln!("unknown argument: {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }
    let state_dir = state_dir.unwrap_or_else(|| {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
        PathBuf::from(home).join(".local/state/ryugu")
    });
    let socket_path = socket_path.unwrap_or_else(|| match std::env::var("XDG_RUNTIME_DIR") {
        Ok(dir) if !dir.is_empty() => PathBuf::from(dir).join("ryugu/ryugu.sock"),
        _ => state_dir.join("ryugu.sock"),
    });
    // Config file: ~/.config/ryugu/config.json
    // {"manager_cmd":[...],"worker_cmd":[...],"manager_label":"...",
    //  "backend":"rex","allowed_roots":["/abs/path"]}
    let file_cfg: serde_json::Value = std::env::var("HOME")
        .ok()
        .and_then(|home| {
            std::fs::read_to_string(PathBuf::from(home).join(".config/ryugu/config.json")).ok()
        })
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(serde_json::Value::Null);
    let cfg_cmd = |key: &str| -> Option<Vec<String>> {
        file_cfg[key]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .filter(|v: &Vec<String>| !v.is_empty())
    };
    if backend_kind == "process"
        && let Some(b) = file_cfg["backend"].as_str()
    {
        backend_kind = b.to_string();
    }
    if allowed_roots.is_empty()
        && let Some(roots) = file_cfg["allowed_roots"].as_array()
    {
        allowed_roots = roots
            .iter()
            .filter_map(|v| v.as_str().map(PathBuf::from))
            .collect();
    }
    if reception_label.is_empty()
        && let Some(l) = file_cfg["manager_label"].as_str()
    {
        reception_label = l.to_string();
    }
    let worker_argv = worker_argv
        .or_else(|| cfg_cmd("worker_cmd"))
        .or_else(|| {
            std::env::var("RYUGU_WORKER_CMD_JSON")
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
        })
        .unwrap_or_else(|| {
            // Default: the bundled simulated worker, so the alpha is
            // demonstrable without Rex/Claude Code.
            let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("ryugu-daemon"));
            let cli = exe.with_file_name("ryugu-cli");
            vec![
                cli.to_string_lossy().into_owned(),
                "simulated-worker".into(),
            ]
        });
    let reception_argv = reception_argv
        .or_else(|| cfg_cmd("manager_cmd"))
        .or_else(|| {
            std::env::var("RYUGU_RECEPTION_CMD_JSON")
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
        })
        .unwrap_or_else(|| {
            let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("ryugu-daemon"));
            let cli = exe.with_file_name("ryugu-cli");
            vec![
                cli.to_string_lossy().into_owned(),
                "simulated-reception".into(),
            ]
        });
    let reception_label = if reception_label.is_empty() {
        if reception_argv
            .iter()
            .any(|a| a.contains("simulated-reception"))
        {
            "manager (simulated)".into()
        } else if reception_argv.iter().any(|a| a.contains("claude")) {
            "manager (claude)".into()
        } else {
            "manager".into()
        }
    } else {
        reception_label
    };
    Config {
        state_dir,
        socket_path,
        worker_argv,
        reception_argv,
        allowed_roots,
        backend_kind,
        rex_bin,
        reception_label,
        rex_hosts: parse_rex_hosts(&file_cfg),
    }
}

fn parse_rex_hosts(file_cfg: &Value) -> Vec<RexHost> {
    let mut hosts = vec![RexHost {
        name: "local".into(),
        server: None,
        ssh: None,
        state_dir: None,
        socket: None,
        cli: None,
        workspace_root: None,
        worker_cmd: None,
        worker_limit: None,
    }];
    if let Some(items) = file_cfg["rex_hosts"].as_array() {
        for item in items {
            let Some(name) = item["name"].as_str() else {
                continue;
            };
            if name == "local" {
                continue;
            }
            hosts.push(RexHost {
                name: name.to_string(),
                server: item["server"]
                    .as_str()
                    .map(std::string::ToString::to_string),
                ssh: item["ssh"].as_str().map(std::string::ToString::to_string),
                state_dir: item["state_dir"]
                    .as_str()
                    .map(std::string::ToString::to_string),
                socket: item["socket"]
                    .as_str()
                    .map(std::string::ToString::to_string),
                cli: item["cli"].as_str().map(std::string::ToString::to_string),
                workspace_root: item["workspace_root"]
                    .as_str()
                    .map(std::string::ToString::to_string),
                worker_cmd: item["worker_cmd"].as_array().map(|items| {
                    items
                        .iter()
                        .filter_map(|v| v.as_str().map(std::string::ToString::to_string))
                        .collect()
                }),
                worker_limit: item["worker_limit"]
                    .as_u64()
                    .and_then(|v| u32::try_from(v).ok()),
            });
        }
    }
    hosts
}

fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}

/// Load a token file, creating it (0600) on first run. Returns the
/// SHA-256 hash kept in memory; the plain token stays in the file.
fn load_or_create_token(path: &Path) -> std::io::Result<String> {
    if let Ok(existing) = std::fs::read_to_string(path) {
        let t = existing.trim();
        if !t.is_empty() {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
            return Ok(sha256_hex(t.as_bytes()));
        }
    }
    let token = random_hex(32);
    std::fs::write(path, format!("{token}\n"))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(sha256_hex(token.as_bytes()))
}

fn run(cfg: Config) -> Result<(), Box<dyn std::error::Error>> {
    // Private by default for DB/WAL/socket/token/log files we create.
    unsafe { libc::umask(0o077) };
    ensure_private_dir(&cfg.state_dir)?;
    // Single-instance lock: a second daemon on the same state dir
    // would reconcile the first daemon's live attempts as unknown.
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(cfg.state_dir.join("daemon.lock"))?;
    {
        use std::os::unix::io::AsRawFd;
        let rc = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            return Err("another ryugu-daemon holds the state-dir lock".into());
        }
    }
    // Keep the lock fd open for the process lifetime.
    std::mem::forget(lock_file);
    if let Some(parent) = cfg.socket_path.parent() {
        ensure_private_dir(parent)?;
    }
    let db_path = cfg.state_dir.join("ryugu.db");
    let mut store = Store::open(&db_path)?;
    if db_path.exists() {
        let _ = std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o600));
    }
    {
        let limits: std::collections::HashMap<String, u32> = cfg
            .rex_hosts
            .iter()
            .filter_map(|h| h.worker_limit.map(|n| (h.name.clone(), n)))
            .collect();
        let _ = store.set_setting(
            "host_limits",
            &serde_json::to_string(&limits).unwrap_or_else(|_| "{}".into()),
        );
    }
    let unknown = store.reconcile_on_startup()?;
    if unknown > 0 {
        eprintln!(
            "ryugu-daemon: {unknown} attempt(s) from a previous run are unknown; \
             dispatch is paused until resolved (resolve-unknown)"
        );
    }
    let operator_token_hash = load_or_create_token(&cfg.state_dir.join("operator.token"))?;
    let reception_token_hash = load_or_create_token(&cfg.state_dir.join("reception.token"))?;

    // Remove a stale socket file. The parent dir is 0700, so no other
    // user can race us here.
    let _ = std::fs::remove_file(&cfg.socket_path);
    let listener = UnixListener::bind(&cfg.socket_path)?;
    std::fs::set_permissions(&cfg.socket_path, std::fs::Permissions::from_mode(0o600))?;
    eprintln!("ryugu-daemon: listening on {}", cfg.socket_path.display());

    let daemon = Arc::new(Daemon {
        store: Mutex::new(store),
        backend: if cfg.backend_kind == "rex" {
            Box::new(
                RexBackend::new(
                    cfg.rex_bin.clone(),
                    cfg.state_dir.to_string_lossy().into_owned(),
                )
                .with_remote_hosts(
                    cfg.rex_hosts
                        .iter()
                        .filter(|h| h.name != "local")
                        .filter_map(|h| {
                            let server = h
                                .server
                                .clone()
                                .or_else(|| h.ssh.as_ref().map(|ssh| format!("ssh://{ssh}")))?;
                            Some((server, (h.ssh.clone()?, h.state_dir.clone()?)))
                        })
                        .collect(),
                ),
            ) as Box<dyn WorkerBackend>
        } else {
            Box::new(ProcessBackend::new()) as Box<dyn WorkerBackend>
        },
        cfg,
        operator_token_hash,
        reception_token_hash,
        sidecar_lock: Mutex::new(()),
        active_connections: std::sync::atomic::AtomicUsize::new(0),
    });

    {
        let d = Arc::clone(&daemon);
        std::thread::spawn(move || scheduler_loop(&d));
    }
    {
        let d = Arc::clone(&daemon);
        std::thread::spawn(move || monitor_loop(&d));
    }
    {
        let d = Arc::clone(&daemon);
        std::thread::spawn(move || manager_loop(&d));
    }
    if daemon.cfg.backend_kind == "rex" {
        for host in daemon.cfg.rex_hosts.clone() {
            let d = Arc::clone(&daemon);
            let server = host_server(&daemon, &host.name);
            std::thread::spawn(move || rex_event_loop(&d, server.as_deref()));
        }
    }

    for stream in listener.incoming() {
        match stream {
            Ok(s) => {
                let active = daemon
                    .active_connections
                    .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                if active >= MAX_CONNECTIONS {
                    daemon
                        .active_connections
                        .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                    eprintln!("ryugu-daemon: rejected connection over limit");
                    continue;
                }
                let d = Arc::clone(&daemon);
                std::thread::spawn(move || {
                    handle_connection(&d, s);
                    d.active_connections
                        .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                });
            }
            Err(e) => eprintln!("ryugu-daemon: accept error: {e}"),
        }
    }
    Ok(())
}

fn peer_uid(stream: &UnixStream) -> Option<u32> {
    use std::os::unix::io::AsRawFd;
    #[repr(C)]
    struct Ucred {
        pid: i32,
        uid: u32,
        gid: u32,
    }
    let mut cred = Ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len =
        libc::socklen_t::try_from(std::mem::size_of::<Ucred>()).unwrap_or(libc::socklen_t::MAX);
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast::<libc::c_void>(),
            &raw mut len,
        )
    };
    if rc == 0 { Some(cred.uid) } else { None }
}

fn handle_connection(daemon: &Daemon, stream: UnixStream) {
    let my_uid = unsafe { libc::getuid() };
    match peer_uid(&stream) {
        Some(uid) if uid == my_uid => {}
        _ => {
            eprintln!("ryugu-daemon: rejected connection from other uid");
            return;
        }
    }
    if stream
        .set_read_timeout(Some(CONNECTION_READ_TIMEOUT))
        .is_err()
        || stream
            .set_write_timeout(Some(CONNECTION_WRITE_TIMEOUT))
            .is_err()
    {
        return;
    }
    let Ok(read_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(read_stream);
    let mut writer = stream;
    loop {
        let mut line = String::new();
        let read = reader.by_ref().take(MAX_LINE).read_line(&mut line);
        match read {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        if line.len() as u64 >= MAX_LINE && !line.ends_with('\n') {
            let resp = error_response(&Value::Null, "invalid_argument", "request too large");
            let _ = writeln!(writer, "{resp}");
            return;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let resp = dispatch(daemon, trimmed);
        if writeln!(writer, "{resp}").is_err() {
            return;
        }
        let _ = writer.flush();
    }
}

fn error_response(request_id: &Value, code: &str, message: &str) -> Value {
    json!({
        "protocol_version": PROTOCOL_VERSION,
        "request_id": request_id,
        "error": {"code": code, "message": message},
    })
}

fn ok_response(request_id: &Value, result: &Value) -> Value {
    json!({
        "protocol_version": PROTOCOL_VERSION,
        "request_id": request_id,
        "result": result,
    })
}

#[derive(PartialEq)]
enum Role {
    Operator,
    Reception,
    Worker,
}

fn authenticate(daemon: &Daemon, req: &Value) -> Result<Role, (&'static str, String)> {
    let auth = req.get("auth").cloned().unwrap_or(Value::Null);
    let role = auth.get("role").and_then(|v| v.as_str()).unwrap_or("");
    let token = auth.get("token").and_then(|v| v.as_str()).unwrap_or("");
    match role {
        "operator" if ct_eq(&sha256_hex(token.as_bytes()), &daemon.operator_token_hash) => {
            Ok(Role::Operator)
        }
        "reception" if ct_eq(&sha256_hex(token.as_bytes()), &daemon.reception_token_hash) => {
            Ok(Role::Reception)
        }
        // Worker capability is verified against the attempt in the store.
        "worker" if !token.is_empty() => Ok(Role::Worker),
        _ => Err(("unauthorized", "bad role or token".into())),
    }
}

fn param_str<'a>(params: &'a Value, key: &str) -> Result<&'a str, (&'static str, String)> {
    params.get(key).and_then(|v| v.as_str()).ok_or((
        "invalid_argument",
        format!("params.{key} (string) is required"),
    ))
}

fn dispatch(daemon: &Daemon, line: &str) -> Value {
    let req: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => {
            return error_response(&Value::Null, "invalid_argument", &format!("bad json: {e}"));
        }
    };
    let request_id = req.get("request_id").cloned().unwrap_or(Value::Null);
    if req
        .get("protocol_version")
        .and_then(serde_json::Value::as_u64)
        != Some(PROTOCOL_VERSION)
    {
        return error_response(
            &request_id,
            "invalid_argument",
            "unsupported protocol_version",
        );
    }
    let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or(json!({}));
    let role = match authenticate(daemon, &req) {
        Ok(r) => r,
        Err((code, msg)) => return error_response(&request_id, code, &msg),
    };
    match handle_method(daemon, &role, method, &params, &req) {
        Ok(result) => ok_response(&request_id, &result),
        Err((code, msg)) => error_response(&request_id, code, &msg),
    }
}

type MethodResult = Result<Value, (&'static str, String)>;

fn store_err(e: StoreError) -> (&'static str, String) {
    match e {
        StoreError::Rejected(code, msg) => (code, msg),
        StoreError::Db(e) => ("internal", format!("db error: {e}")),
    }
}

fn require(role: &Role, allowed: &[Role]) -> MethodResult {
    if allowed.contains(role) {
        Ok(Value::Null)
    } else {
        Err(("unauthorized", "role may not call this method".into()))
    }
}

fn handle_method(
    daemon: &Daemon,
    role: &Role,
    method: &str,
    params: &Value,
    req: &Value,
) -> MethodResult {
    let worker_token = req
        .get("auth")
        .and_then(|a| a.get("token"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    match method {
        "hello" => {
            require(role, &[Role::Operator])?;
            Ok(json!({
                "daemon_id": daemon.store.lock().unwrap().daemon_id().map_err(store_err)?,
                "protocol_version": PROTOCOL_VERSION,
                "version": env!("CARGO_PKG_VERSION"),
                "backend": daemon.cfg.backend_kind,
            }))
        }
        "ping" => Ok(json!({"pong": true, "protocol_version": PROTOCOL_VERSION})),
        "enqueue" => {
            require(role, &[Role::Operator, Role::Reception])?;
            let title = param_str(params, "title")?;
            let brief = param_str(params, "brief")?;
            let host = params.get("host").and_then(|v| v.as_str());
            if let Some(host) = host
                && host != "local"
                && rex_host(daemon, host).is_none()
            {
                return Err(("invalid_argument", format!("unknown host {host}")));
            }
            let repo_path = params.get("repo_path").and_then(|v| v.as_str());
            let repo_path = match repo_path {
                Some(p) if host.is_none_or(|h| h == "local") => {
                    Some(validate_repo_path(daemon, p)?)
                }
                Some(p) => Some(p.to_string()),
                None => None,
            };
            let priority = params
                .get("priority")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0);
            let mut store = daemon.store.lock().unwrap();
            let v = store
                .enqueue_request(
                    EnqueueRequest::parse(UnvalidatedEnqueueRequest {
                        title,
                        brief,
                        repo_path: repo_path.as_deref(),
                        priority,
                        idempotency_key: params.get("idempotency_key").and_then(|v| v.as_str()),
                        origin_request_id: params.get("origin_request_id").and_then(|v| v.as_str()),
                        worker_id: params.get("worker_id").and_then(|v| v.as_str()),
                        worker_name: params.get("worker_name").and_then(|v| v.as_str()),
                        continuation_of_task_id: params
                            .get("continuation_of_task_id")
                            .and_then(|v| v.as_str()),
                        host,
                    })
                    .map_err(|e| ("invalid_argument", e.to_string()))?,
                )
                .map_err(store_err)?;
            if let Some(cmd) = params.get("worker_cmd")
                && cmd.is_array()
            {
                let _ = store.set_task_worker_cmd(v["task_id"].as_str().unwrap_or(""), cmd);
            }
            Ok(v)
        }
        "rename_worker" => {
            require(role, &[Role::Operator])?;
            let worker_id = param_str(params, "worker_id")?;
            let name = param_str(params, "name")?;
            daemon
                .store
                .lock()
                .unwrap()
                .rename_worker(worker_id, name)
                .map_err(store_err)?;
            Ok(json!({"ok": true}))
        }
        "detail_config" => {
            require(role, &[Role::Operator])?;
            let mut store = daemon.store.lock().unwrap();
            if params.get("reset").and_then(Value::as_bool) == Some(true) {
                store.reset_detail_config().map_err(store_err)
            } else if let Some(items) = params.get("sections").and_then(Value::as_array) {
                let sections = items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<_>>();
                if sections.len() != items.len() {
                    return Err(("invalid_argument", "detail sections must be strings".into()));
                }
                DetailConfig::parse_strings(sections.iter().map(String::as_str))
                    .map_err(|e| ("invalid_argument", e.to_string()))
                    .and_then(|config| store.set_detail_config(&config).map_err(store_err))
            } else {
                Ok(store.detail_config())
            }
        }
        "snapshot" => {
            require(role, &[Role::Operator])?;
            let store = daemon.store.lock().unwrap();
            let mut snap = store.snapshot().map_err(store_err)?;
            snap["reception_label"] = json!(daemon.cfg.reception_label);
            snap["diagnostics"] = json!({
                "daemon_id": store.daemon_id().unwrap_or_default(),
                "backend": daemon.cfg.backend_kind,
                "rex_bin": daemon.cfg.rex_bin,
                "worker_argv": daemon.cfg.worker_argv,
                "reception_argv": daemon.cfg.reception_argv,
                "state_dir": daemon.cfg.state_dir.to_string_lossy(),
                "allowed_roots": daemon.cfg.allowed_roots.iter().map(|r| r.to_string_lossy().into_owned()).collect::<Vec<_>>(),
                "hosts": daemon.cfg.rex_hosts.iter().map(|h| h.name.clone()).collect::<Vec<_>>(),
            });
            snap["reception_busy"] = json!(store.manager_busy());
            Ok(snap)
        }
        "reception_send" => {
            require(role, &[Role::Operator])?;
            let body = param_str(params, "body")?;
            let operation_id = params.get("operation_id").and_then(|v| v.as_str());
            let mut store = daemon.store.lock().unwrap();
            store
                .submit_manager_message(body, operation_id)
                .map_err(store_err)
        }
        "operation_status" => {
            require(role, &[Role::Operator])?;
            daemon
                .store
                .lock()
                .unwrap()
                .operation_status(param_str(params, "operation_id")?)
                .map_err(store_err)
        }
        "inbox_answer_status" => {
            require(role, &[Role::Operator])?;
            daemon
                .store
                .lock()
                .unwrap()
                .inbox_answer(param_str(params, "request_id")?)
                .map_err(store_err)
        }
        "attempt_log_tail" => {
            require(role, &[Role::Operator])?;
            let max_bytes = params
                .get("max_bytes")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(16_384)
                .clamp(1, 65_536) as usize;
            attempt_log_tail(daemon, param_str(params, "attempt_id")?, max_bytes)
        }
        "create_schedule" => {
            require(role, &[Role::Operator, Role::Reception])?;
            let title = param_str(params, "title")?;
            let brief = param_str(params, "brief")?;
            let repo_path = match params.get("repo_path").and_then(|v| v.as_str()) {
                Some(p) => Some(validate_repo_path(daemon, p)?),
                None => None,
            };
            daemon
                .store
                .lock()
                .unwrap()
                .create_schedule(
                    &ScheduleSpec::parse(UnvalidatedScheduleSpec {
                        title,
                        brief,
                        repo_path: repo_path.as_deref(),
                        priority: params
                            .get("priority")
                            .and_then(serde_json::Value::as_i64)
                            .unwrap_or(0),
                        kind: params
                            .get("kind")
                            .and_then(|v| v.as_str())
                            .unwrap_or("interval"),
                        interval_secs: params
                            .get("interval_secs")
                            .and_then(serde_json::Value::as_i64),
                        daily_hhmm: params.get("daily_hhmm").and_then(|v| v.as_str()),
                        idempotency_key: params.get("idempotency_key").and_then(|v| v.as_str()),
                    })
                    .map_err(|e| ("invalid_argument", e.to_string()))?,
                )
                .map_err(store_err)
        }
        "list_schedules" => {
            require(role, &[Role::Operator, Role::Reception])?;
            daemon
                .store
                .lock()
                .unwrap()
                .list_schedules()
                .map_err(store_err)
        }
        "set_schedule_enabled" => {
            require(role, &[Role::Operator, Role::Reception])?;
            let id = param_str(params, "schedule_id")?;
            let enabled = params
                .get("enabled")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(true);
            daemon
                .store
                .lock()
                .unwrap()
                .set_schedule_enabled(id, enabled)
                .map_err(store_err)
        }
        "delete_schedule" => {
            require(role, &[Role::Operator, Role::Reception])?;
            let id = param_str(params, "schedule_id")?;
            daemon
                .store
                .lock()
                .unwrap()
                .delete_schedule(id)
                .map_err(store_err)
        }
        "archive_finished" => {
            require(role, &[Role::Operator, Role::Reception])?;
            let keep = params
                .get("keep")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0);
            daemon
                .store
                .lock()
                .unwrap()
                .archive_finished(keep)
                .map_err(store_err)
        }
        "worker_diff" => {
            require(role, &[Role::Operator])?;
            worker_diff_value(daemon, param_str(params, "worker_id")?)
        }
        "comment_worker" => {
            require(role, &[Role::Operator])?;
            let worker_id = param_str(params, "worker_id")?.to_string();
            let body = param_str(params, "body")?.to_string();
            let operation_id = params
                .get("operation_id")
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            let request_hash = sha256_hex(
                format!(
                    "{worker_id}\0{body}\0{}\0{}",
                    params["expected_attempt_id"].as_str().unwrap_or_default(),
                    params["expected_fingerprint"].as_str().unwrap_or_default()
                )
                .as_bytes(),
            );
            if let Some(operation_id) = &operation_id {
                let status = daemon
                    .store
                    .lock()
                    .unwrap()
                    .operation_status(operation_id)
                    .map_err(store_err)?;
                if status["found"] == true {
                    // record_client_operation validates kind/hash and returns
                    // the original result without enqueueing again.
                    return daemon
                        .store
                        .lock()
                        .unwrap()
                        .record_client_operation(
                            operation_id,
                            "comment_worker",
                            &request_hash,
                            &status["result"],
                        )
                        .map_err(store_err);
                }
            }
            let expected_fingerprint = params
                .get("expected_fingerprint")
                .and_then(|v| v.as_str())
                .filter(|value| !value.is_empty());
            let expected_attempt = params
                .get("expected_attempt_id")
                .and_then(|v| v.as_str())
                .filter(|value| !value.is_empty());
            if expected_fingerprint.is_some() || expected_attempt.is_some() {
                let current = worker_diff_value(daemon, &worker_id)?;
                if expected_fingerprint
                    .is_some_and(|expected| current["fingerprint"].as_str() != Some(expected))
                    || expected_attempt
                        .is_some_and(|attempt| current["attempt_id"].as_str() != Some(attempt))
                {
                    return Err((
                        "stale_diff",
                        "diff changed since it was displayed; reload it".into(),
                    ));
                }
            }
            let brief = format!(
                "Address this review comment on your previous changes, or answer the question if it is one:\n\n{body}"
            );
            let comment_key = operation_id.as_ref().map(|id| format!("comment:{id}"));
            let result = {
                let mut store = daemon.store.lock().unwrap();
                store
                    .enqueue_request(
                        EnqueueRequest::parse(UnvalidatedEnqueueRequest {
                            title: "Review comment",
                            brief: &brief,
                            idempotency_key: comment_key.as_deref(),
                            worker_id: Some(&worker_id),
                            ..UnvalidatedEnqueueRequest::default()
                        })
                        .map_err(|e| ("invalid_argument", e.to_string()))?,
                    )
                    .map_err(store_err)?
            };
            if let Some(operation_id) = &operation_id {
                daemon
                    .store
                    .lock()
                    .unwrap()
                    .record_client_operation(operation_id, "comment_worker", &request_hash, &result)
                    .map_err(store_err)
            } else {
                Ok(result)
            }
        }
        "list_rex_sessions" => {
            require(role, &[Role::Operator, Role::Reception])?;
            let host = params
                .get("host")
                .and_then(|v| v.as_str())
                .unwrap_or("local");
            let server = host_server(daemon, host);
            let raw = daemon
                .backend
                .list_sessions(server.as_deref())
                .map_err(|e| ("internal", e))?;
            let sessions: Vec<Value> = parse_rex_items(&raw)
                .into_iter()
                .map(|(id, label)| json!({"session_id": id, "label": label, "host": host}))
                .collect();
            Ok(
                json!({"sessions": sessions, "hosts": daemon.cfg.rex_hosts.iter().map(|h| h.name.clone()).collect::<Vec<_>>()}),
            )
        }
        "adopt_rex_session" => {
            require(role, &[Role::Operator, Role::Reception])?;
            adopt_rex_session(
                daemon,
                param_str(params, "session")?,
                params.get("name").and_then(|v| v.as_str()),
                params
                    .get("host")
                    .and_then(|v| v.as_str())
                    .unwrap_or("local"),
                params.get("repo_path").and_then(|v| v.as_str()),
            )
        }
        "handoff_info" => {
            require(role, &[Role::Operator, Role::Reception])?;
            handoff_info(daemon, param_str(params, "worker_id")?)
        }
        "start_sidecar" => {
            require(role, &[Role::Operator, Role::Reception])?;
            let worker_id = param_str(params, "worker_id")?;
            let name = params
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("sidecar");
            let argv = sidecar_argv(params)?;
            start_sidecar(daemon, worker_id, name, &argv)
        }
        "capture_block" => {
            require(role, &[Role::Operator])?;
            let block_id = param_str(params, "block_id")?;
            let block = daemon
                .store
                .lock()
                .unwrap()
                .get_block(block_id)
                .map_err(store_err)?;
            if block["state"] != "open" {
                return Ok(json!({
                    "block": block,
                    "screen": "",
                    "ok": false,
                    "note": "sidecar block is closed",
                }));
            }
            let handle = block["handle"].as_str().unwrap_or("");
            match daemon.backend.capture_block(handle) {
                Ok(screen) => Ok(json!({"block": block, "screen": screen, "ok": true})),
                Err(e) => Ok(json!({"block": block, "screen": "", "ok": false, "note": e})),
            }
        }
        "send_block_input" => {
            require(role, &[Role::Operator])?;
            let block_id = param_str(params, "block_id")?;
            let text = param_str(params, "text")?;
            let block = daemon
                .store
                .lock()
                .unwrap()
                .get_block(block_id)
                .map_err(store_err)?;
            if block["state"] != "open" {
                return Err(("stale_target", "sidecar block is closed".into()));
            }
            daemon
                .backend
                .send_block(block["handle"].as_str().unwrap_or(""), text)
                .map_err(|e| ("internal", e))?;
            Ok(json!({"ok": true}))
        }
        "close_block" => {
            require(role, &[Role::Operator, Role::Reception])?;
            close_sidecar(daemon, param_str(params, "block_id")?)?;
            Ok(json!({"ok": true}))
        }
        "capture_worker" => {
            require(role, &[Role::Operator])?;
            let task_id = param_str(params, "task_id")?;
            let target = daemon
                .store
                .lock()
                .unwrap()
                .worker_handle_for_attempt(
                    task_id,
                    params.get("attempt_id").and_then(|v| v.as_str()),
                )
                .map_err(store_err)?;
            let handle = target["handle"].as_str().map(str::to_owned);
            match handle {
                Some(handle) if daemon.cfg.backend_kind == "rex" => {
                    match daemon.backend.capture_block(&handle) {
                        Ok(screen) => Ok(json!({
                            "attempt_id": target["attempt_id"],
                            "screen": screen,
                            "ok": true,
                        })),
                        Err(e) => Ok(json!({
                            "attempt_id": target["attempt_id"],
                            "screen": "",
                            "ok": false,
                            "note": e,
                        })),
                    }
                }
                Some(_) => Ok(json!({
                    "attempt_id": target["attempt_id"],
                    "screen": "",
                    "ok": false,
                    "note": "capture requires the rex backend",
                })),
                None => Ok(json!({
                    "attempt_id": target["attempt_id"],
                    "screen": "",
                    "ok": false,
                })),
            }
        }
        "send_worker_input" => {
            require(role, &[Role::Operator])?;
            let task_id = param_str(params, "task_id")?;
            let text = param_str(params, "text")?;
            let target = daemon
                .store
                .lock()
                .unwrap()
                .worker_handle_for_attempt(
                    task_id,
                    params.get("attempt_id").and_then(|v| v.as_str()),
                )
                .map_err(store_err)?;
            if target["state"] != "running" {
                return Err((
                    "stale_target",
                    "worker attempt is no longer running; reopen the terminal tab".into(),
                ));
            }
            match target["handle"].as_str() {
                Some(handle) if daemon.cfg.backend_kind == "rex" => daemon
                    .backend
                    .send_block(handle, text)
                    .map(|()| json!({"ok": true, "attempt_id": target["attempt_id"]}))
                    .map_err(|e| ("internal", e)),
                _ => Err(("invalid_argument", "no rex worker for task".into())),
            }
        }
        "events_since" => {
            require(role, &[Role::Operator])?;
            let seq = params
                .get("seq")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0);
            let limit = params
                .get("limit")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(200);
            daemon
                .store
                .lock()
                .unwrap()
                .events_since(seq, limit)
                .map_err(store_err)
        }
        "set_worker_limit" => {
            require(role, &[Role::Operator])?;
            let n = params
                .get("limit")
                .and_then(serde_json::Value::as_u64)
                .ok_or(("invalid_argument", "params.limit required".into()))?;
            let limit = u32::try_from(n)
                .ok()
                .and_then(|n| WorkerLimit::new(n).ok())
                .ok_or(("invalid_argument", "limit must be 1..=64".into()))?;
            daemon
                .store
                .lock()
                .unwrap()
                .set_worker_limit(limit)
                .map_err(store_err)?;
            Ok(json!({"ok": true, "worker_limit": n}))
        }
        "pause_scheduler" | "resume_scheduler" => {
            require(role, &[Role::Operator])?;
            let paused = method == "pause_scheduler";
            daemon
                .store
                .lock()
                .unwrap()
                .set_paused(paused)
                .map_err(store_err)?;
            Ok(json!({"ok": true, "paused": paused}))
        }
        "hold_task" | "resume_task" | "retry_task" => {
            require(role, &[Role::Operator])?;
            let task_id = param_str(params, "task_id")?;
            let mut store = daemon.store.lock().unwrap();
            match method {
                "hold_task" => store.hold_task(task_id),
                "resume_task" => store.resume_task(task_id),
                _ => store.retry_task(task_id),
            }
            .map_err(store_err)
        }
        "cancel_task" => {
            require(role, &[Role::Operator])?;
            let task_id = param_str(params, "task_id")?.to_string();
            let handle = {
                let mut store = daemon.store.lock().unwrap();
                store.cancel_task(&task_id).map_err(store_err)?
            };
            if let Some(handle) = handle
                && let Err(e) = daemon.backend.terminate(&handle)
            {
                eprintln!("ryugu-daemon: terminate {handle} failed: {e}");
            }
            Ok(json!({"ok": true}))
        }
        "set_priority" => {
            require(role, &[Role::Operator])?;
            let task_id = param_str(params, "task_id")?;
            let priority = params
                .get("priority")
                .and_then(serde_json::Value::as_i64)
                .ok_or(("invalid_argument", "params.priority required".into()))?;
            daemon
                .store
                .lock()
                .unwrap()
                .set_priority(
                    task_id,
                    Priority::new(priority).map_err(|e| ("invalid_argument", e.to_string()))?,
                )
                .map_err(store_err)
        }
        "answer_inbox" => {
            require(role, &[Role::Operator])?;
            let request_id = param_str(params, "request_id")?;
            let revision = params
                .get("expected_revision")
                .and_then(serde_json::Value::as_i64)
                .ok_or((
                    "invalid_argument",
                    "params.expected_revision required".into(),
                ))?;
            let answer = params.get("answer").cloned().unwrap_or(Value::Null);
            if answer.is_null() {
                return Err(("invalid_argument", "params.answer required".into()));
            }
            daemon
                .store
                .lock()
                .unwrap()
                .answer_inbox(request_id, revision, &answer, "operator")
                .map_err(store_err)
        }
        "resolve_unknown" => {
            require(role, &[Role::Operator])?;
            let attempt_id = param_str(params, "attempt_id")?;
            let action = param_str(params, "action")?;
            daemon
                .store
                .lock()
                .unwrap()
                .resolve_unknown(attempt_id, action)
                .map_err(store_err)
        }
        "ask_human" => {
            require(role, &[Role::Worker, Role::Reception])?;
            let kind = param_str(params, "kind")?;
            let payload = params.get("payload").cloned().unwrap_or(Value::Null);
            let dedupe = params.get("dedupe_key").and_then(|v| v.as_str());
            let mut store = daemon.store.lock().unwrap();
            if *role == Role::Worker {
                let attempt_id = param_str(params, "attempt_id")?;
                store
                    .ask_human(Some(attempt_id), Some(worker_token), kind, &payload, dedupe)
                    .map_err(store_err)
            } else {
                store
                    .ask_human(None, None, kind, &payload, dedupe)
                    .map_err(store_err)
            }
        }
        "wait_answer" => {
            require(role, &[Role::Worker, Role::Reception])?;
            let request_id = param_str(params, "request_id")?.to_string();
            let attempt_id = params
                .get("attempt_id")
                .and_then(|v| v.as_str())
                .map(std::string::ToString::to_string);
            let timeout_ms = params
                .get("timeout_ms")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(20_000)
                .min(25_000);
            let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms);
            loop {
                let ans = {
                    let store = daemon.store.lock().unwrap();
                    if *role == Role::Worker {
                        store
                            .inbox_answer_authorized(
                                &request_id,
                                attempt_id.as_deref(),
                                Some(worker_token),
                            )
                            .map_err(store_err)?
                    } else {
                        store
                            .inbox_answer_authorized(&request_id, None, None)
                            .map_err(store_err)?
                    }
                };
                if ans["status"] != "open" || std::time::Instant::now() >= deadline {
                    return Ok(ans);
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        "report_result" => {
            require(role, &[Role::Worker])?;
            let attempt_id = param_str(params, "attempt_id")?;
            let result = params.get("result").cloned().unwrap_or(Value::Null);
            daemon
                .store
                .lock()
                .unwrap()
                .report_result(attempt_id, worker_token, &result)
                .map_err(store_err)
        }
        "progress" => {
            require(role, &[Role::Worker])?;
            let attempt_id = param_str(params, "attempt_id")?;
            let agent_state = param_str(params, "agent_state")?;
            daemon
                .store
                .lock()
                .unwrap()
                .progress(attempt_id, worker_token, agent_state)
                .map_err(store_err)
        }
        _ => Err(("invalid_argument", format!("unknown method {method}"))),
    }
}

fn validate_repo_path(daemon: &Daemon, p: &str) -> Result<String, (&'static str, String)> {
    let canon = std::fs::canonicalize(p)
        .map_err(|e| ("invalid_argument", format!("repo_path not accessible: {e}")))?;
    if !canon.is_dir() {
        return Err(("invalid_argument", "repo_path is not a directory".into()));
    }
    if !daemon.cfg.allowed_roots.is_empty() {
        let ok = daemon
            .cfg
            .allowed_roots
            .iter()
            .any(|root| std::fs::canonicalize(root).is_ok_and(|r| canon.starts_with(&r)));
        if !ok {
            return Err((
                "unauthorized",
                format!(
                    "repo_path {} is outside the allowed roots {:?}",
                    canon.display(),
                    daemon.cfg.allowed_roots
                ),
            ));
        }
    }
    Ok(canon.to_string_lossy().into_owned())
}

// ---- reception agent --------------------------------------------------
//
// One-shot contract: the daemon runs the reception command with a JSON
// document on stdin ({messages, tasks}) and reads JSON-lines actions
// on stdout:
//   {"type":"reply","body":"..."}
//   {"type":"enqueue","title":"...","brief":"...","repo_path":"..."?}
//   {"type":"reset","body":"..."}   (close the current request thread)
//   {"type":"task_op","op":"cancel|hold|resume|retry|resolve_fail|resolve_requeue","task_id":"..."}
//   {"type":"schedule","title":"...","brief":"...","kind":"interval","interval_secs":3600}
//   {"type":"schedule","title":"...","brief":"...","kind":"daily","daily_hhmm":"09:00"}
//   {"type":"schedule_op","op":"disable|enable|delete","schedule_id":"..."}
// The default command is the bundled simulated reception; a real
// agent (e.g. a Claude Code wrapper) only has to speak this contract.

fn manager_loop(daemon: &Daemon) {
    loop {
        let turn = {
            let mut store = daemon.store.lock().unwrap();
            store.claim_next_manager_turn()
        };
        match turn {
            Ok(Some(turn)) => {
                let result = run_reception_inner(daemon, &turn);
                let mut store = daemon.store.lock().unwrap();
                if let Err(error) = &result {
                    let _ = store.add_reception_message(
                        "system",
                        &format!("reception agent error: {error}"),
                        Some(&json!({"turn_id": turn.id})),
                    );
                }
                let _ =
                    store.finish_manager_turn(&turn.id, result.as_ref().err().map(String::as_str));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(error) => {
                eprintln!("ryugu-daemon: manager turn claim failed: {error}");
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }
}

fn run_reception_inner(daemon: &Daemon, turn: &ManagerTurn) -> Result<(), String> {
    let input = {
        let store = daemon.store.lock().unwrap();
        let snap = store.snapshot().map_err(|e| e.to_string())?;
        let tasks = snap["tasks"].as_array().cloned().unwrap_or_default();
        let mut workers = snap["workers"].as_array().cloned().unwrap_or_default();
        for worker in &mut workers {
            let worker_id = worker["worker_id"].as_str().unwrap_or("");
            let mut recent = tasks
                .iter()
                .filter(|task| task["worker_id"] == worker_id)
                .rev()
                .take(5)
                .map(|task| {
                    json!({
                        "task_id": task["task_id"],
                        "title": task["title"],
                        "status": task["status"],
                        "result_summary": task["result"]["summary"],
                    })
                })
                .collect::<Vec<_>>();
            recent.reverse();
            worker["recent_tasks"] = json!(recent);
        }
        json!({
            "current_turn": {
                "turn_id": turn.id,
                "message_id": turn.message_id,
                "body": turn.body,
                "operation_id": turn.operation_id,
            },
            "messages": store
                .reception_history_until(turn.message_id, 50)
                .map_err(|e| e.to_string())?,
            "schedules": snap["schedules"],
            "workers": workers,
            "detail_config": snap["detail_config"],
            "inbox": snap["inbox"],
            "allowed_roots": daemon.cfg.allowed_roots.iter().map(|r| r.to_string_lossy().into_owned()).collect::<Vec<_>>(),
            "hosts": daemon.cfg.rex_hosts.iter().map(|h| h.name.clone()).collect::<Vec<_>>(),
            "tasks": tasks.iter().map(|t| json!({
                "task_id": t["task_id"],
                "worker_id": t["worker_id"],
                "title": t["title"],
                "status": t["status"],
                "result_summary": t["result"]["summary"],
            })).collect::<Vec<_>>(),
        })
    };
    let argv = &daemon.cfg.reception_argv;
    let mut command = std::process::Command::new(&argv[0]);
    command.args(&argv[1..]);
    let out = run_command_timeout(
        command,
        Some(input.to_string().as_bytes()),
        Duration::from_secs(180),
        2 * 1024 * 1024,
    )
    .map_err(|e| format!("reception command: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "reception command exited {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let mut acted = false;
    let raw = String::from_utf8_lossy(&out.stdout).into_owned();
    for (action_index, line) in raw.lines().enumerate() {
        // Tolerate prose/markdown around the JSON-lines actions:
        // extract the outermost {...} on the line.
        let trimmed = line
            .trim()
            .trim_start_matches("```json")
            .trim_start_matches("```");
        let Some(start) = trimmed.find('{') else {
            continue;
        };
        let Some(end) = trimmed.rfind('}') else {
            continue;
        };
        if end <= start {
            continue;
        }
        let Ok(action) = serde_json::from_str::<Value>(&trimmed[start..=end]) else {
            continue;
        };
        if action["type"].as_str().is_none() {
            continue;
        }
        acted = true;
        let action_key = format!("manager:{}:{action_index}", turn.id);
        match action["type"].as_str() {
            Some("reply") => {
                if let Some(body) = action["body"].as_str() {
                    let mut store = daemon.store.lock().unwrap();
                    let _ = store.add_reception_message(
                        "reception",
                        body,
                        Some(&json!({"turn_id": turn.id, "action_index": action_index})),
                    );
                }
            }
            Some("reset") => {
                let body = action["body"].as_str().unwrap_or("Closed.");
                let mut store = daemon.store.lock().unwrap();
                let _ =
                    store.add_reception_message("reception", body, Some(&json!({"reset": true})));
            }
            Some("enqueue") => {
                let title = action["title"].as_str().unwrap_or("Untitled task");
                let brief = action["brief"].as_str().unwrap_or("");
                let host = action["host"].as_str();
                let repo = match action["repo_path"].as_str() {
                    Some(p) if host.is_some_and(|h| h != "local") => Some(p.to_string()),
                    Some(p) => match validate_repo_path(daemon, p) {
                        Ok(v) => Some(v),
                        Err((_, msg)) => {
                            let mut store = daemon.store.lock().unwrap();
                            let _ = store.add_reception_message(
                                "reception",
                                &format!("Could not enqueue: {msg}"),
                                None,
                            );
                            continue;
                        }
                    },
                    None => None,
                };
                let mut store = daemon.store.lock().unwrap();
                match EnqueueRequest::parse(UnvalidatedEnqueueRequest {
                    title,
                    brief,
                    repo_path: repo.as_deref(),
                    idempotency_key: Some(&action_key),
                    worker_id: action["worker_id"].as_str(),
                    worker_name: action["worker_name"].as_str(),
                    continuation_of_task_id: action["continuation_of_task_id"].as_str(),
                    host,
                    ..UnvalidatedEnqueueRequest::default()
                })
                .map_err(StoreError::from)
                .and_then(|request| store.enqueue_request(request))
                {
                    Ok(v) => {
                        let task_id = v["task_id"].as_str().unwrap_or("").to_string();
                        let worker_name = v["worker_name"].as_str().unwrap_or("worker");
                        if action["worker_cmd"].is_array() {
                            let _ = store.set_task_worker_cmd(&task_id, &action["worker_cmd"]);
                        }
                        let _ = store.add_reception_message(
                            "reception",
                            &format!("Enqueued: {title} → {worker_name}"),
                            Some(&json!({
                                "task_id": task_id,
                                "worker_id": v["worker_id"],
                                "worker_name": worker_name,
                            })),
                        );
                    }
                    Err(e) => {
                        let _ = store.add_reception_message(
                            "reception",
                            &format!("Could not enqueue: {e}"),
                            None,
                        );
                    }
                }
            }
            Some("task_op") => {
                let op = action["op"].as_str().unwrap_or("");
                let task_id = action["task_id"].as_str().unwrap_or("");
                let result: Result<String, String> = (|| {
                    let mut store = daemon.store.lock().unwrap();
                    let inner: Result<String, String> = match op {
                        "hold" => store
                            .hold_task(task_id)
                            .map(|_| "held".into())
                            .map_err(|e| e.to_string()),
                        "resume" => store
                            .resume_task(task_id)
                            .map(|_| "resumed".into())
                            .map_err(|e| e.to_string()),
                        "retry" => store
                            .retry_task(task_id)
                            .map(|_| "retried".into())
                            .map_err(|e| e.to_string()),
                        "cancel" => {
                            let handle = store.cancel_task(task_id).map_err(|e| e.to_string())?;
                            drop(store);
                            if let Some(handle) = handle {
                                let _ = daemon.backend.terminate(&handle);
                            }
                            Ok("cancelled".into())
                        }
                        "resolve_fail" | "resolve_requeue" => {
                            let snap = store.snapshot().map_err(|e| e.to_string())?;
                            let attempt_id = snap["tasks"]
                                .as_array()
                                .and_then(|tasks| tasks.iter().find(|t| t["task_id"] == task_id))
                                .and_then(|t| t["attempt"]["attempt_id"].as_str())
                                .ok_or_else(|| "no attempt for task".to_string())?
                                .to_string();
                            let act = if op == "resolve_fail" {
                                "fail"
                            } else {
                                "requeue"
                            };
                            store
                                .resolve_unknown(&attempt_id, act)
                                .map(|_| format!("resolved ({act})"))
                                .map_err(|e| e.to_string())
                        }
                        _ => Err(format!("unknown task_op {op}")),
                    };
                    inner
                })();
                let mut store = daemon.store.lock().unwrap();
                let body = match result {
                    Ok(done) => format!("Task {done}: {task_id}"),
                    Err(e) => format!("Could not {op} task: {e}"),
                };
                let _ = store.add_reception_message("reception", &body, None);
            }
            Some("schedule") => {
                let title = action["title"].as_str().unwrap_or("Scheduled task");
                let brief = action["brief"].as_str().unwrap_or("");
                let repo = match action["repo_path"].as_str() {
                    Some(p) => validate_repo_path(daemon, p).ok(),
                    None => None,
                };
                let mut store = daemon.store.lock().unwrap();
                let body = match ScheduleSpec::parse(UnvalidatedScheduleSpec {
                    title,
                    brief,
                    repo_path: repo.as_deref(),
                    priority: 0,
                    kind: action["kind"].as_str().unwrap_or("interval"),
                    interval_secs: action["interval_secs"].as_i64(),
                    daily_hhmm: action["daily_hhmm"].as_str(),
                    idempotency_key: Some(&action_key),
                })
                .map_err(StoreError::from)
                .and_then(|spec| store.create_schedule(&spec))
                {
                    Ok(v) => format!(
                        "Scheduled: {title} ({})",
                        v["schedule_id"].as_str().unwrap_or("")
                    ),
                    Err(e) => format!("Could not schedule: {e}"),
                };
                let _ = store.add_reception_message("reception", &body, None);
            }
            Some("adopt") => {
                let session = action["session"].as_str().unwrap_or("");
                let body = match adopt_rex_session(
                    daemon,
                    session,
                    action["name"].as_str(),
                    action["host"].as_str().unwrap_or("local"),
                    action["repo_path"].as_str(),
                ) {
                    Ok(worker) => format!(
                        "Adopted Rex session {session} as worker {}.",
                        worker["worker_id"].as_str().unwrap_or("?")
                    ),
                    Err((_, e)) => format!("Could not adopt Rex session: {e}"),
                };
                let mut store = daemon.store.lock().unwrap();
                let _ = store.add_reception_message("reception", &body, None);
            }
            Some("handoff") => {
                let worker_id = action["worker_id"].as_str().unwrap_or("");
                let body = match handoff_info(daemon, worker_id) {
                    Ok(info) => format!(
                        "Handoff: {} (host {}, {} client(s) connected).",
                        info["instruction"].as_str().unwrap_or(""),
                        info["host"].as_str().unwrap_or("local"),
                        info["client_count"].as_i64().unwrap_or(0)
                    ),
                    Err((_, e)) => format!("Could not prepare handoff: {e}"),
                };
                let mut store = daemon.store.lock().unwrap();
                let _ = store.add_reception_message("reception", &body, None);
            }
            Some("sidecar") => {
                let worker_id = action["worker_id"].as_str().unwrap_or("");
                let name = action["name"].as_str().unwrap_or("sidecar");
                let body = match sidecar_argv(&action)
                    .and_then(|argv| start_sidecar(daemon, worker_id, name, &argv))
                {
                    Ok(block) => format!(
                        "Sidecar {} started for worker {worker_id}.",
                        block["name"].as_str().unwrap_or(name)
                    ),
                    Err((_, e)) => format!("Could not start sidecar: {e}"),
                };
                let mut store = daemon.store.lock().unwrap();
                let _ = store.add_reception_message("reception", &body, None);
            }
            Some("sidecar_op") => {
                let block_id = action["block_id"].as_str().unwrap_or("");
                let body = match close_sidecar(daemon, block_id) {
                    Ok(()) => "Sidecar closed.".to_string(),
                    Err((_, e)) => format!("Could not close sidecar: {e}"),
                };
                let mut store = daemon.store.lock().unwrap();
                let _ = store.add_reception_message("reception", &body, None);
            }
            Some("detail_config") => {
                let mut store = daemon.store.lock().unwrap();
                let result = if action["reset"].as_bool() == Some(true) {
                    store.reset_detail_config()
                } else if let Some(items) = action["sections"].as_array() {
                    let sections = items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect::<Vec<_>>();
                    if sections.len() == items.len() {
                        DetailConfig::parse_strings(sections.iter().map(String::as_str))
                            .map_err(StoreError::from)
                            .and_then(|config| store.set_detail_config(&config))
                    } else {
                        Err(store::StoreError::Rejected(
                            "invalid_argument",
                            "detail sections must be strings".into(),
                        ))
                    }
                } else {
                    Err(store::StoreError::Rejected(
                        "invalid_argument",
                        "detail_config requires sections or reset".into(),
                    ))
                };
                let body = match result {
                    Ok(config) if config["is_default"] == true => {
                        "DETAIL sections reset to defaults.".to_string()
                    }
                    Ok(config) => format!(
                        "DETAIL sections updated: {}.",
                        config["sections"].as_array().map_or_default(|items| items
                            .iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(", "))
                    ),
                    Err(e) => format!("Could not update DETAIL sections: {e}"),
                };
                let _ = store.add_reception_message("reception", &body, None);
            }
            Some("pause") => {
                let paused = action["paused"].as_bool().unwrap_or(true);
                let mut store = daemon.store.lock().unwrap();
                let body = match store.set_paused(paused) {
                    Ok(()) if paused => "Scheduler paused.".to_string(),
                    Ok(()) => "Scheduler resumed.".to_string(),
                    Err(e) => format!("Could not update scheduler pause state: {e}"),
                };
                let _ = store.add_reception_message("reception", &body, None);
            }
            Some("limit") => {
                let limit = action["limit"].as_u64();
                let mut store = daemon.store.lock().unwrap();
                let body = match limit {
                    Some(n) if (1..=64).contains(&n) => {
                        match store
                            .set_worker_limit(WorkerLimit::new(u32::try_from(n).unwrap()).unwrap())
                        {
                            Ok(()) => format!("Worker limit set to {n}."),
                            Err(e) => format!("Could not set worker limit: {e}"),
                        }
                    }
                    _ => "Could not set worker limit: limit must be 1..=64".to_string(),
                };
                let _ = store.add_reception_message("reception", &body, None);
            }
            Some("schedule_op") => {
                let op = action["op"].as_str().unwrap_or("");
                let id = action["schedule_id"].as_str().unwrap_or("");
                let mut store = daemon.store.lock().unwrap();
                let body = match op {
                    "disable" => store
                        .set_schedule_enabled(id, false)
                        .map(|_| "Schedule disabled.".to_string()),
                    "enable" => store
                        .set_schedule_enabled(id, true)
                        .map(|_| "Schedule enabled.".to_string()),
                    "delete" => store
                        .delete_schedule(id)
                        .map(|_| "Schedule deleted.".to_string()),
                    _ => Err(store::StoreError::Rejected(
                        "invalid_argument",
                        format!("unknown schedule_op {op}"),
                    )),
                };
                let body = body.unwrap_or_else(|e| format!("Could not {op} schedule: {e}"));
                let _ = store.add_reception_message("reception", &body, None);
            }
            Some(other) => {
                let mut store = daemon.store.lock().unwrap();
                let _ = store.add_reception_message(
                    "system",
                    &format!("manager produced unknown action type: {other}"),
                    None,
                );
            }
            None => {}
        }
    }
    if !acted {
        // Surface the raw output so a misbehaving reception agent is
        // diagnosable from the chat instead of silently doing nothing.
        let preview: String = raw.chars().take(2000).collect();
        let mut store = daemon.store.lock().unwrap();
        let _ = store.add_reception_message(
            "system",
            &format!("reception produced no actions; raw output:\n{preview}"),
            None,
        );
        return Ok(());
    }
    Ok(())
}

// ---- scheduler & monitor ---------------------------------------------

fn scheduler_loop(daemon: &Daemon) {
    loop {
        {
            let mut store = daemon.store.lock().unwrap();
            let keep = i64::from(store.worker_limit().get()) + 3;
            let _ = store.archive_finished(keep);
            let _ = store.manager_alerts();
            if let Err(e) = store.fire_due_schedules(store::now_secs()) {
                eprintln!("ryugu-daemon: schedule fire failed: {e}");
            }
        }
        let claim = {
            let mut store = daemon.store.lock().unwrap();
            match store.claim_next() {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("ryugu-daemon: claim failed: {e}");
                    None
                }
            }
        };
        match claim {
            Some(claim) => start_worker(daemon, &claim),
            None => std::thread::sleep(Duration::from_millis(200)),
        }
    }
}

fn apply_rex_event(daemon: &Daemon, event: rex_events::RexEvent) {
    use rex_events::RexEvent::{
        BlockClosed, BlockCreated, ChildExited, Metadata, ProgramStatus, ProgramStatusRemoved,
        SessionPresence,
    };
    let mut store = daemon.store.lock().unwrap();
    let result = match event {
        BlockCreated {
            session_id,
            block_id,
            label,
        } => store.rex_block_created(block_id.as_deref(), label.as_deref(), session_id.as_deref()),
        BlockClosed {
            session_id,
            block_id,
            label,
        } => store.rex_block_closed(block_id.as_deref(), label.as_deref(), session_id.as_deref()),
        ProgramStatus {
            session_id,
            block_id,
            label,
            record,
        } => store.rex_program_status(
            block_id.as_deref(),
            label.as_deref(),
            session_id.as_deref(),
            &record,
        ),
        ProgramStatusRemoved {
            session_id,
            block_id,
            label,
        } => store.rex_program_status(
            block_id.as_deref(),
            label.as_deref(),
            session_id.as_deref(),
            &json!({"state": "clear"}),
        ),
        ChildExited {
            session_id,
            block_id,
            label,
            exit_code,
        } => store.rex_child_exited(
            block_id.as_deref(),
            label.as_deref(),
            session_id.as_deref(),
            exit_code,
        ),
        Metadata {
            session_id,
            block_id,
            label,
            pwd,
            title,
            resume,
        } => store.rex_block_metadata(
            block_id.as_deref(),
            label.as_deref(),
            session_id.as_deref(),
            pwd.as_deref(),
            title.as_deref(),
            resume.as_ref(),
        ),
        SessionPresence {
            session_id,
            label,
            state,
            client_delta,
        } => {
            store.rex_session_presence(session_id.as_deref(), label.as_deref(), state, client_delta)
        }
    };
    if let Err(e) = result {
        eprintln!("ryugu-daemon: rex event apply failed: {e}");
    }
}

fn reconcile_program_status(daemon: &Daemon) {
    let handles = {
        let store = daemon.store.lock().unwrap();
        store.open_block_handles().unwrap_or_default()
    };
    for (_block_id, handle) in handles {
        if let Ok(raw) = daemon.backend.program_status(&handle)
            && let Ok(value) = serde_json::from_str::<Value>(&raw)
        {
            let record = rex_events::normalize_program_record(&value);
            if record["state"].is_string() {
                // Identify by handle through a synthetic label lookup:
                // program_status is queried per known block, so use
                // the block's stored rex id when available via event
                // application by label encoded in the handle is not
                // available here; store lookup by handle instead.
                let mut store = daemon.store.lock().unwrap();
                let _ = store.rex_program_status_by_handle(&handle, &record);
            }
        }
    }
}

fn collect_rex_items(value: &Value, out: &mut Vec<(Option<String>, Option<String>)>) {
    match value {
        Value::Array(items) => {
            for item in items {
                collect_rex_items(item, out);
            }
        }
        Value::Object(map) => {
            let id = map
                .get("session_id")
                .or_else(|| map.get("block_id"))
                .or_else(|| map.get("id"))
                .and_then(|v| v.as_str())
                .map(std::string::ToString::to_string);
            let label = map
                .get("label")
                .and_then(|v| v.as_str())
                .map(std::string::ToString::to_string);
            if id.is_some() || label.is_some() {
                out.push((id, label));
            }
            for child in map.values() {
                collect_rex_items(child, out);
            }
        }
        _ => {}
    }
}

fn parse_rex_items(raw: &str) -> Vec<(Option<String>, Option<String>)> {
    let mut out = Vec::new();
    if let Ok(value) = serde_json::from_str::<Value>(raw) {
        collect_rex_items(&value, &mut out);
    }
    out
}

fn reconcile_rex_sessions(daemon: &Daemon, server: Option<&str>) {
    let Ok(raw) = daemon.backend.list_sessions(server) else {
        return;
    };
    let sessions = parse_rex_items(&raw);
    let workers = {
        let store = daemon.store.lock().unwrap();
        store.workers_for_reconcile().unwrap_or_default()
    };
    for worker in workers {
        // Remote workers are reconciled by their own host's event loop.
        let host = worker["host"].as_str().unwrap_or("local");
        let server_host = server.unwrap_or("local");
        if host != server_host && !(host == "local" && server.is_none()) {
            continue;
        }
        let label = worker["rex_session_label"].as_str();
        let session_id = worker["rex_session_id"].as_str();
        let found = sessions.iter().find(|(id, existing_label)| {
            (session_id.is_some() && id.as_deref() == session_id)
                || (label.is_some() && existing_label.as_deref() == label)
        });
        let worker_id = worker["worker_id"].as_str().unwrap_or("");
        {
            let mut store = daemon.store.lock().unwrap();
            let _ = store.mark_worker_rex_state(
                worker_id,
                if found.is_some() { "online" } else { "missing" },
                found.and_then(|(id, _)| id.as_deref()),
            );
        }
        if found.is_some()
            && let Some(label) = label
            && let Ok(raw_blocks) = daemon.backend.list_blocks(server, label)
        {
            let blocks = parse_rex_items(&raw_blocks);
            let mut store = daemon.store.lock().unwrap();
            let _ = store.reconcile_worker_blocks(worker_id, &blocks);
        }
    }
}

fn rex_event_loop(daemon: &Daemon, server: Option<&str>) {
    let mut backoff = Duration::from_millis(500);
    loop {
        match daemon.backend.event_stream(server) {
            Ok(mut child) => {
                backoff = Duration::from_millis(500);
                reconcile_rex_sessions(daemon, server);
                reconcile_program_status(daemon);
                {
                    let mut store = daemon.store.lock().unwrap();
                    let _ = store.auto_resolve_unknown_from_rex();
                }
                if let Some(stdout) = child.stdout.take() {
                    let reader = BufReader::new(stdout);
                    for line in reader.lines() {
                        let Ok(line) = line else { break };
                        if let Ok(value) = serde_json::from_str::<Value>(&line)
                            && let Some(event) = rex_events::parse_event(&value)
                        {
                            apply_rex_event(daemon, event);
                        }
                    }
                }
                let _ = child.kill();
                let _ = child.wait();
            }
            Err(e) => {
                eprintln!("ryugu-daemon: rex events unavailable: {e}");
            }
        }
        std::thread::sleep(backoff);
        backoff = (backoff * 2).min(Duration::from_secs(10));
    }
}

fn monitor_loop(daemon: &Daemon) {
    loop {
        std::thread::sleep(Duration::from_millis(200));
        let running = {
            let store = daemon.store.lock().unwrap();
            store.running_attempts().unwrap_or_default()
        };
        for (attempt_id, handle) in running {
            if let Some(Some(code)) = daemon.backend.try_wait(&handle) {
                let mut store = daemon.store.lock().unwrap();
                if let Err(e) = store.worker_exited(&attempt_id, code) {
                    eprintln!("ryugu-daemon: worker_exited failed: {e}");
                }
            }
        }
    }
}

fn start_worker(daemon: &Daemon, claim: &Claim) {
    match prepare_and_spawn(daemon, claim) {
        Ok(spawned) => {
            let handle = spawned.handle.clone();
            let status = {
                let mut store = daemon.store.lock().unwrap();
                store.confirm_spawn(
                    &claim.operation_id,
                    &claim.attempt_id,
                    &handle,
                    spawned.rex_session_id.as_deref(),
                    spawned.rex_block_id.as_deref(),
                )
            };
            match status {
                Ok(s) if s == "cancelling" => {
                    // Cancel raced with spawn: stop it right away.
                    let _ = daemon.backend.terminate(&handle);
                }
                Ok(_) => {}
                Err(e) => {
                    // Spawn happened but recording failed: outcome is
                    // uncertain. Terminate to avoid an untracked worker.
                    eprintln!("ryugu-daemon: confirm_spawn failed ({e}); terminating {handle}");
                    {
                        let mut store = daemon.store.lock().unwrap();
                        let _ = store.mark_operation_unknown(
                            &claim.operation_id,
                            "spawned but confirm failed; worker terminated",
                        );
                    }
                    let _ = daemon.backend.terminate(&handle);
                }
            }
        }
        Err(reason) => {
            let mut store = daemon.store.lock().unwrap();
            if let Err(e) = store.fail_spawn(&claim.operation_id, &claim.attempt_id, &reason) {
                eprintln!("ryugu-daemon: fail_spawn failed: {e}");
            }
        }
    }
}

fn prepare_and_spawn(daemon: &Daemon, claim: &Claim) -> Result<rex_adapter::SpawnedWorker, String> {
    if claim.host != "local" {
        return prepare_remote_and_spawn(daemon, claim);
    }
    let (cwd, branch, base_commit) = prepare_workspace(daemon, claim)?;
    {
        let mut store = daemon.store.lock().unwrap();
        let _ = store.set_attempt_workspace(
            &claim.attempt_id,
            &cwd.to_string_lossy(),
            branch.as_deref(),
            base_commit.as_deref(),
        );
    }
    let brief_path = write_brief(daemon, claim)?;
    let log_dir = daemon.cfg.state_dir.join("logs");
    std::fs::create_dir_all(&log_dir).map_err(|e| e.to_string())?;
    let log_path = log_dir.join(format!("{}.log", claim.attempt_id));
    let spec = SpawnSpec {
        argv: claim
            .worker_cmd
            .clone()
            .unwrap_or_else(|| daemon.cfg.worker_argv.clone()),
        cwd: cwd.to_string_lossy().into_owned(),
        env: vec![
            (
                "RYUGU_SOCKET".into(),
                daemon.cfg.socket_path.to_string_lossy().into_owned(),
            ),
            ("RYUGU_TASK_ID".into(), claim.task_id.clone()),
            ("RYUGU_ATTEMPT_ID".into(), claim.attempt_id.clone()),
            ("RYUGU_CAPABILITY".into(), claim.capability.clone()),
            (
                "RYUGU_BRIEF_PATH".into(),
                brief_path.to_string_lossy().into_owned(),
            ),
            ("RYUGU_TASK_TITLE".into(), claim.title.clone()),
            ("RYUGU_WORKER_ID".into(), claim.worker_id.clone()),
            (
                "RYUGU_CLAUDE_SESSION_ID".into(),
                claim.claude_session_id.clone(),
            ),
            ("RYUGU_REX_SESSION".into(), claim.rex_session_label.clone()),
        ],
        correlation_id: claim.attempt_id.clone(),
        session_label: Some(claim.rex_session_label.clone()),
        server: None,
        env_file: None,
        exit_file: None,
        log_path: Some(log_path.to_string_lossy().into_owned()),
    };
    if daemon.cfg.backend_kind == "rex" && !claim.worker_id.is_empty() {
        // Keep the newest two completed agent blocks for inspection;
        // sidecars in the persistent session are never pruned here.
        let stale = {
            let store = daemon.store.lock().unwrap();
            store
                .stale_agent_blocks(&claim.worker_id, 2)
                .unwrap_or_default()
        };
        for (block_id, handle) in stale {
            if daemon.backend.close_block(&handle).is_ok() {
                let mut store = daemon.store.lock().unwrap();
                let _ = store.mark_block_closed(&block_id);
            }
        }
    }
    daemon.backend.spawn(&spec)
}

/// Create the per-attempt workspace. Git repos get a dedicated
/// worktree + branch at the current HEAD (recorded as base commit);
/// uncommitted changes in the source tree are never carried over.
/// Worktrees are never auto-deleted.
fn prepare_workspace(
    daemon: &Daemon,
    claim: &Claim,
) -> Result<(PathBuf, Option<String>, Option<String>), String> {
    let short = if claim.worker_id.is_empty() {
        claim.task_id.trim_start_matches("task_").to_string()
    } else {
        claim.worker_id.trim_start_matches("worker_").to_string()
    };
    let name = short.clone();
    if let Some(repo) = &claim.repo_path {
        let base = git_output(repo, &["rev-parse", "HEAD"])
            .map_err(|e| format!("repo has no HEAD commit: {e}"))?;
        let branch = format!("ryugu/{name}");
        let wt = daemon.cfg.state_dir.join("worktrees").join(&name);
        if wt.exists() {
            // Same worker: reuse its worktree so follow-up tasks
            // keep the previous changes and context.
            let base = git_output(&wt.to_string_lossy(), &["rev-parse", "HEAD"]).unwrap_or(base);
            return Ok((wt, Some(branch), Some(base)));
        }
        if let Some(parent) = wt.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        git_output(
            repo,
            &[
                "worktree",
                "add",
                "-b",
                &branch,
                &wt.to_string_lossy(),
                &base,
            ],
        )
        .map_err(|e| format!("git worktree add failed: {e}"))?;
        Ok((wt, Some(branch), Some(base)))
    } else {
        let dir = daemon.cfg.state_dir.join("workspaces").join(&name);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        Ok((dir, None, None))
    }
}

fn git_output(repo: &str, args: &[&str]) -> Result<String, String> {
    let mut command = std::process::Command::new("git");
    command.arg("-C").arg(repo).args(args);
    let out = run_command_timeout(command, None, Duration::from_secs(20), 1024 * 1024)?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

fn write_brief(daemon: &Daemon, claim: &Claim) -> Result<PathBuf, String> {
    // Outside the worktree so the brief never pollutes the repo diff.
    let dir = daemon
        .cfg
        .state_dir
        .join("attempts")
        .join(&claim.attempt_id);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join("brief.md");
    let body = brief_body(claim);
    std::fs::write(&path, body).map_err(|e| e.to_string())?;
    Ok(path)
}

fn brief_body(claim: &Claim) -> String {
    format!(
        "# Task: {}\n\n{}\n\n---\n\
         Rules (HARNESS.md):\n\
         - Ask the human only when a human decision is truly needed.\n\
         - Use `ryugu-cli ask-human` with a structured card \
           (summary / decision_needed / background / impact / recommendation).\n\
         - Do not use context-dependent references (\"this\", \"the above\").\n\
         - Finish with `ryugu-cli report-result` including summary, \
           changed files, tests run, and open issues.\n",
        claim.title, claim.brief
    )
}

fn prepare_remote_and_spawn(
    daemon: &Daemon,
    claim: &Claim,
) -> Result<rex_adapter::SpawnedWorker, String> {
    if daemon.cfg.backend_kind != "rex" {
        return Err("remote workers require the Rex backend".into());
    }
    let host =
        rex_host(daemon, &claim.host).ok_or_else(|| format!("unknown host {}", claim.host))?;
    let state_dir = host
        .state_dir
        .clone()
        .ok_or_else(|| format!("host {} has no state_dir", host.name))?;
    let socket = host
        .socket
        .clone()
        .ok_or_else(|| format!("host {} has no socket", host.name))?;
    let workspace_root = host
        .workspace_root
        .clone()
        .ok_or_else(|| format!("host {} has no workspace_root", host.name))?;
    let short = claim.worker_id.trim_start_matches("worker_").to_string();
    let (cwd, branch, base_commit) = if let Some(repo) = &claim.repo_path {
        let branch = format!("ryugu/{short}");
        let wt = format!("{workspace_root}/worktrees/{short}");
        let script = format!(
            "set -eu; mkdir -p {}; if [ -d {} ]; then cd {}; else git -C {} worktree add -b {} {} HEAD >/dev/null; cd {}; fi; pwd; git rev-parse HEAD",
            shell_quote(&format!("{workspace_root}/worktrees")),
            shell_quote(&wt),
            shell_quote(&wt),
            shell_quote(repo),
            shell_quote(&branch),
            shell_quote(&wt),
            shell_quote(&wt),
        );
        let out = run_ssh(host, &script, None)?;
        let mut lines = out.lines();
        let cwd = lines.next().unwrap_or(&wt).to_string();
        let base = lines.next().map(std::string::ToString::to_string);
        (cwd, Some(branch), base)
    } else {
        let dir = format!("{workspace_root}/workspaces/{short}");
        run_ssh(host, &format!("mkdir -p {}", shell_quote(&dir)), None)?;
        (dir, None, None)
    };
    {
        let mut store = daemon.store.lock().unwrap();
        let _ = store.set_attempt_workspace(
            &claim.attempt_id,
            &cwd,
            branch.as_deref(),
            base_commit.as_deref(),
        );
    }
    let attempt_dir = format!("{state_dir}/attempts/{}", claim.attempt_id);
    let brief_path = format!("{attempt_dir}/brief.md");
    run_ssh(
        host,
        &format!(
            "umask 077; mkdir -p {}; cat > {}",
            shell_quote(&attempt_dir),
            shell_quote(&brief_path)
        ),
        Some(&brief_body(claim)),
    )?;
    let env_file = format!("{state_dir}/rex-{}.env", claim.attempt_id);
    let exit_file = format!("{state_dir}/rex-{}.exit", claim.attempt_id);
    let env = [
        ("RYUGU_SOCKET", socket.as_str()),
        ("RYUGU_TASK_ID", claim.task_id.as_str()),
        ("RYUGU_ATTEMPT_ID", claim.attempt_id.as_str()),
        ("RYUGU_CAPABILITY", claim.capability.as_str()),
        ("RYUGU_BRIEF_PATH", brief_path.as_str()),
        ("RYUGU_TASK_TITLE", claim.title.as_str()),
        ("RYUGU_WORKER_ID", claim.worker_id.as_str()),
        ("RYUGU_CLAUDE_SESSION_ID", claim.claude_session_id.as_str()),
        ("RYUGU_REX_SESSION", claim.rex_session_label.as_str()),
        ("RYUGU_EXIT_FILE", exit_file.as_str()),
    ];
    let mut env_body = String::new();
    for (k, v) in &env {
        use std::fmt::Write as _;
        let _ = writeln!(env_body, "export {k}={}", shell_quote(v));
    }
    run_ssh(
        host,
        &format!(
            "umask 077; mkdir -p {}; cat > {}; chmod 600 {}",
            shell_quote(&state_dir),
            shell_quote(&env_file),
            shell_quote(&env_file)
        ),
        Some(&env_body),
    )?;
    let cli = host.cli.clone().unwrap_or_else(|| "ryugu-cli".into());
    let mut argv = claim
        .worker_cmd
        .clone()
        .or_else(|| host.worker_cmd.clone())
        .unwrap_or_else(|| daemon.cfg.worker_argv.clone());
    if let Some(first) = argv.first_mut()
        && first.ends_with("ryugu-cli")
    {
        *first = cli;
    }
    let spec = SpawnSpec {
        argv,
        cwd,
        env: env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        correlation_id: claim.attempt_id.clone(),
        session_label: Some(claim.rex_session_label.clone()),
        server: host_server(daemon, &claim.host),
        env_file: Some(env_file),
        exit_file: Some(exit_file),
        log_path: None,
    };
    daemon.backend.spawn(&spec)
}
