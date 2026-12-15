//! Worker execution backend abstraction.
//!
//! The plan targets a Rex server as the execution plane. No Rex server
//! is available in this environment, so Headless Alpha ships:
//! - `ProcessBackend`: runs the worker command as a local process group
//!   (same contract: spawn with argv + env, observe exit, kill group).
//! - `FakeBackend`: in-memory backend with fault injection for tests.
//!
//! A real Rex backend implements the same trait; the daemon's
//! operations/outbox and reconciliation logic does not change.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

const REX_COMMAND_TIMEOUT: Duration = Duration::from_secs(20);
const REX_SPAWN_TIMEOUT: Duration = Duration::from_secs(30);
const SSH_COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_COMMAND_OUTPUT: usize = 4 * 1024 * 1024;
/// How long a remote exit-check result may be reused. Entries older
/// than this are never returned, so they are evicted on insert to
/// keep the cache bounded by the checks made within one TTL window
/// instead of growing by one entry per remote attempt for the
/// daemon's lifetime.
const EXIT_CACHE_TTL: Duration = Duration::from_secs(1);

/// Insert a remote exit-check result, first evicting entries that
/// have outlived [`EXIT_CACHE_TTL`] and can no longer be returned.
fn insert_exit_cache(
    cache: &mut HashMap<String, (Instant, Option<i32>)>,
    correlation_id: String,
    now: Instant,
    code: Option<i32>,
) {
    cache.retain(|_, (at, _)| now.saturating_duration_since(*at) < EXIT_CACHE_TTL);
    cache.insert(correlation_id, (now, code));
}

/// Lock a backend mutex, recovering from poisoning instead of
/// cascading the panic into every later spawn/monitor call.
///
/// Recovery is safe for each mutex in this crate: `ensure_lock`
/// guards `()`; `exit_cache` is a one-second cache whose worst case
/// is one stale remote-exit answer; `children` and the fake
/// backend's state are only mutated by map insert/remove and counter
/// updates, which leave the map consistent if they panic, and the
/// `Child` handles in `children` must be kept so exited workers can
/// still be reaped. Session creation under `ensure_lock` re-inspects
/// for an existing session first, so retrying after a panic does not
/// create a duplicate. This mirrors `lock_unpoisoned` in
/// ryugu-daemon; the crates share no dependency that could hold it.
fn lock_unpoisoned<'a, T>(mutex: &'a Mutex<T>, what: &str) -> MutexGuard<'a, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            eprintln!("rex-adapter: {what} lock was poisoned by a panicked thread; recovering");
            let guard = poisoned.into_inner();
            mutex.clear_poison();
            guard
        }
    }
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

/// Run a short-lived control command with a hard deadline and bounded
/// retained output. The child gets its own process group so a timeout
/// also stops helpers it spawned (for example SSH under the Rex CLI).
fn run_bounded_command(
    mut command: Command,
    timeout: Duration,
    max_output: usize,
) -> Result<std::process::Output, String> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = command.spawn().map_err(|e| e.to_string())?;
    let pid = i32::try_from(child.id()).map_err(|_| "child pid out of range".to_string())?;
    let stdout_thread = read_bounded(child.stdout.take(), max_output);
    let stderr_thread = read_bounded(child.stderr.take(), max_output);
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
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
    let (stdout, stdout_overflow) = stdout_thread.join().unwrap_or_default();
    let (stderr, stderr_overflow) = stderr_thread.join().unwrap_or_default();
    if stdout_overflow || stderr_overflow {
        return Err("command output exceeded limit".into());
    }
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

#[derive(Debug, Clone)]
pub struct SpawnSpec {
    /// argv, never a shell string.
    pub argv: Vec<String>,
    pub cwd: String,
    pub env: Vec<(String, String)>,
    /// Correlation id (attempt id). A Rex backend attaches this to the
    /// attempt block label/handle.
    pub correlation_id: String,
    /// Persistent Rex session for the worker. Attempts and sidecars
    /// for the same worker share this session.
    pub session_label: Option<String>,
    /// Rex server selector (`rex -S ...`); None = local server.
    pub server: Option<String>,
    /// Pre-written env/exit files on the execution host. Used for
    /// remote workers, where the daemon prepares them over SSH.
    pub env_file: Option<String>,
    pub exit_file: Option<String>,
    /// Worker stdout/stderr are appended here when set.
    pub log_path: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SpawnedWorker {
    /// Backend handle: pid for `ProcessBackend`, synthetic id for fake.
    pub handle: String,
    pub rex_session_id: Option<String>,
    pub rex_block_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct BlockSpec {
    pub session_label: String,
    pub label: String,
    pub argv: Vec<String>,
    pub cwd: String,
    /// Existing block to split beside, when present.
    pub anchor_label: Option<String>,
    pub correlation_id: String,
    pub server: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SpawnedBlock {
    pub handle: String,
    pub label: String,
    pub rex_session_id: Option<String>,
    pub rex_block_id: Option<String>,
}

pub trait WorkerBackend: Send + Sync {
    fn spawn(&self, spec: &SpawnSpec) -> Result<SpawnedWorker, String>;
    /// Terminate the worker (process group). Ok means the signal was
    /// delivered, not that exit was observed.
    fn terminate(&self, handle: &str) -> Result<(), String>;
    /// Whether the handle is known to still exist. `None` = cannot tell
    /// (treated as unknown by reconciliation, never as exited).
    fn is_alive(&self, handle: &str) -> Option<bool>;
    /// Reap a spawned child if this backend owns it; returns exit code
    /// when the worker has exited. Used by the daemon's monitor thread
    /// for `ProcessBackend`. Default: not owned here.
    fn try_wait(&self, _handle: &str) -> Option<Option<i32>> {
        None
    }
    /// Start a sidecar block in a worker's persistent session.
    fn spawn_block(&self, _spec: &BlockSpec) -> Result<SpawnedBlock, String> {
        Err("sidecar blocks require the rex backend".into())
    }
    fn close_block(&self, _handle: &str) -> Result<(), String> {
        Err("sidecar blocks require the rex backend".into())
    }
    /// Close a finished agent block and drop the files that carried its
    /// attempt's secrets.
    fn finish_block(&self, handle: &str) -> Result<(), String> {
        self.close_block(handle)
    }
    fn capture_block(&self, _handle: &str) -> Result<String, String> {
        Err("block capture requires the rex backend".into())
    }
    fn send_block_key(&self, _handle: &str, _key: &str) -> Result<(), String> {
        Err("terminal keys require the rex backend".into())
    }
    fn send_block(&self, _handle: &str, _text: &str) -> Result<(), String> {
        Err("block input requires the rex backend".into())
    }
    fn list_sessions(&self, _server: Option<&str>) -> Result<String, String> {
        Err("session listing requires the rex backend".into())
    }
    fn session_inspect(&self, _server: Option<&str>, _target: &str) -> Result<String, String> {
        Err("session inspect requires the rex backend".into())
    }
    fn list_blocks(&self, _server: Option<&str>, _session: &str) -> Result<String, String> {
        Err("block listing requires the rex backend".into())
    }
    fn program_status(&self, _handle: &str) -> Result<String, String> {
        Err("program status requires the rex backend".into())
    }
    fn event_stream(&self, _server: Option<&str>) -> Result<Child, String> {
        Err("event stream requires the rex backend".into())
    }
    fn make_handle(
        &self,
        _server: Option<&str>,
        _session: &str,
        _block: &str,
        _correlation_id: &str,
    ) -> Result<String, String> {
        Err("block handles require the rex backend".into())
    }
}

/// Local process-group backend.
pub struct ProcessBackend {
    children: Mutex<HashMap<String, Child>>,
}

impl ProcessBackend {
    pub fn new() -> Self {
        ProcessBackend {
            children: Mutex::new(HashMap::new()),
        }
    }
}

impl Default for ProcessBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkerBackend for ProcessBackend {
    fn spawn(&self, spec: &SpawnSpec) -> Result<SpawnedWorker, String> {
        if spec.argv.is_empty() {
            return Err("empty worker argv".into());
        }
        let mut cmd = Command::new(&spec.argv[0]);
        cmd.args(&spec.argv[1..])
            .current_dir(&spec.cwd)
            .stdin(Stdio::null());
        match &spec.log_path {
            Some(path) => {
                let f = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                    .map_err(|e| format!("open worker log: {e}"))?;
                let f2 = f.try_clone().map_err(|e| e.to_string())?;
                cmd.stdout(Stdio::from(f)).stderr(Stdio::from(f2));
            }
            None => {
                cmd.stdout(Stdio::null()).stderr(Stdio::null());
            }
        }
        for (k, v) in &spec.env {
            cmd.env(k, v);
        }
        // New session => own process group, so terminate() can kill the
        // whole tree the agent spawns.
        // SAFETY: the closure only calls setsid, which is async-signal-safe.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn().map_err(|e| format!("spawn failed: {e}"))?;
        let handle = child.id().to_string();
        lock_unpoisoned(&self.children, "children").insert(handle.clone(), child);
        Ok(SpawnedWorker {
            handle,
            rex_session_id: None,
            rex_block_id: None,
        })
    }

    fn terminate(&self, handle: &str) -> Result<(), String> {
        let pid: i32 = handle.parse().map_err(|_| "bad handle".to_string())?;
        // kill(0) and kill(-1) would signal our own group or every process.
        if pid <= 1 {
            return Err("bad handle".into());
        }
        // Negative pid = process group.
        // SAFETY: kill has no memory preconditions.
        let rc = unsafe { libc::kill(-pid, libc::SIGTERM) };
        if rc == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            return Ok(()); // already gone
        }
        Err(format!("kill failed: {err}"))
    }

    fn is_alive(&self, handle: &str) -> Option<bool> {
        let pid: i32 = handle.parse().ok()?;
        // SAFETY: kill has no memory preconditions.
        let rc = unsafe { libc::kill(pid, 0) };
        if rc == 0 {
            Some(true)
        } else {
            let e = std::io::Error::last_os_error();
            match e.raw_os_error() {
                Some(libc::ESRCH) => Some(false),
                Some(libc::EPERM) => Some(true),
                _ => None,
            }
        }
    }

    fn try_wait(&self, handle: &str) -> Option<Option<i32>> {
        let mut map = lock_unpoisoned(&self.children, "children");
        let child = map.get_mut(handle)?;
        match child.try_wait() {
            Ok(Some(status)) => {
                map.remove(handle);
                Some(Some(status.code().unwrap_or(-1)))
            }
            Ok(None) => Some(None),
            Err(_) => Some(Some(-1)),
        }
    }
}

/// In-memory backend with fault injection, for daemon tests.
pub struct FakeBackend {
    inner: Mutex<FakeInner>,
}

struct FakeInner {
    next: u64,
    alive: HashMap<String, bool>,
    pub fail_spawn: bool,
    pub spawn_count: u64,
}

impl FakeBackend {
    pub fn new() -> Self {
        FakeBackend {
            inner: Mutex::new(FakeInner {
                next: 0,
                alive: HashMap::new(),
                fail_spawn: false,
                spawn_count: 0,
            }),
        }
    }
    pub fn set_fail_spawn(&self, v: bool) {
        lock_unpoisoned(&self.inner, "fake backend").fail_spawn = v;
    }
    pub fn spawn_count(&self) -> u64 {
        lock_unpoisoned(&self.inner, "fake backend").spawn_count
    }
    pub fn mark_exited(&self, handle: &str) {
        lock_unpoisoned(&self.inner, "fake backend")
            .alive
            .insert(handle.into(), false);
    }
}

impl Default for FakeBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkerBackend for FakeBackend {
    fn spawn(&self, _spec: &SpawnSpec) -> Result<SpawnedWorker, String> {
        let mut g = lock_unpoisoned(&self.inner, "fake backend");
        if g.fail_spawn {
            return Err("injected spawn failure".into());
        }
        g.next += 1;
        g.spawn_count += 1;
        let handle = format!("fake-{}", g.next);
        g.alive.insert(handle.clone(), true);
        Ok(SpawnedWorker {
            handle,
            rex_session_id: None,
            rex_block_id: None,
        })
    }
    fn terminate(&self, handle: &str) -> Result<(), String> {
        lock_unpoisoned(&self.inner, "fake backend")
            .alive
            .insert(handle.into(), false);
        Ok(())
    }
    fn is_alive(&self, handle: &str) -> Option<bool> {
        lock_unpoisoned(&self.inner, "fake backend")
            .alive
            .get(handle)
            .copied()
    }
    fn try_wait(&self, handle: &str) -> Option<Option<i32>> {
        match self.is_alive(handle) {
            Some(true) => Some(None),
            Some(false) => Some(Some(0)),
            None => None,
        }
    }
}

/// Real Rex backend: one persistent Rex session per worker.
///
/// Each attempt runs in its own labelled block inside that session;
/// sidecars (tests, logs, shells, dev servers) are additional blocks
/// split beside the agent block. Terminating an attempt interrupts
/// only its block, never the worker session or its sidecars.
///
/// Secrets (worker capability) are never passed via `rex --env`
/// (stored with the terminal); they go in a 0600 env file the
/// in-session shell sources. Exit detection uses an exit-code file
/// written by the wrapper shell, so it does not depend on event
/// payload shapes.
/// Outcome of checking a remote worker's exit marker: the check
/// itself could not be performed, the worker is still running (no
/// marker yet), or it exited with the given code.
enum RemoteExit {
    Unknown,
    Running,
    Exited(i32),
}

pub struct RexBackend {
    rex_bin: String,
    state_dir: String,
    /// server selector -> (ssh target, remote state dir), for exit
    /// markers of remote workers.
    remote_hosts: HashMap<String, (String, String)>,
    exit_cache: Mutex<HashMap<String, (Instant, Option<i32>)>>,
    /// Serializes session creation so concurrent attempt/sidecar
    /// starts cannot create duplicate sessions with the same label.
    ensure_lock: Mutex<()>,
}

impl RexBackend {
    pub fn new(rex_bin: String, state_dir: String) -> Self {
        RexBackend {
            rex_bin,
            state_dir,
            remote_hosts: HashMap::new(),
            exit_cache: Mutex::new(HashMap::new()),
            ensure_lock: Mutex::new(()),
        }
    }

    #[must_use]
    pub fn with_remote_hosts(mut self, hosts: HashMap<String, (String, String)>) -> Self {
        self.remote_hosts = hosts;
        self
    }

    fn remote_exit_code(&self, target: &RexTarget) -> RemoteExit {
        let Some(server) = target.server.as_ref() else {
            return RemoteExit::Unknown;
        };
        let Some((ssh, state_dir)) = self.remote_hosts.get(server) else {
            return RemoteExit::Unknown;
        };
        {
            let cache = lock_unpoisoned(&self.exit_cache, "exit cache");
            if let Some((at, code)) = cache.get(&target.correlation_id)
                && at.elapsed() < EXIT_CACHE_TTL
            {
                return match code {
                    Some(code) => RemoteExit::Exited(*code),
                    None => RemoteExit::Running,
                };
            }
        }
        let path = format!("{state_dir}/rex-{}.exit", target.correlation_id);
        let mut command = Command::new("ssh");
        command.args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=5",
            ssh,
            &format!("cat {}", shell_quote(&path)),
        ]);
        let Ok(out) = run_bounded_command(command, SSH_COMMAND_TIMEOUT, 64 * 1024) else {
            return RemoteExit::Unknown;
        };
        let code = if out.status.success() {
            Some(
                String::from_utf8_lossy(&out.stdout)
                    .trim()
                    .parse()
                    .unwrap_or(1),
            )
        } else {
            None
        };
        insert_exit_cache(
            &mut lock_unpoisoned(&self.exit_cache, "exit cache"),
            target.correlation_id.clone(),
            Instant::now(),
            code,
        );
        match code {
            Some(code) => RemoteExit::Exited(code),
            None => RemoteExit::Running,
        }
    }

    fn env_path(&self, correlation_id: &str) -> String {
        format!("{}/rex-{}.env", self.state_dir, correlation_id)
    }
    fn exit_path(&self, correlation_id: &str) -> String {
        format!("{}/rex-{}.exit", self.state_dir, correlation_id)
    }

    fn run_rex(&self, args: &[&str]) -> Result<std::process::Output, String> {
        self.run_rex_on(None, args)
    }

    fn run_rex_on(
        &self,
        server: Option<&str>,
        args: &[&str],
    ) -> Result<std::process::Output, String> {
        let mut cmd = Command::new(&self.rex_bin);
        if let Some(server) = server.filter(|v| !v.is_empty() && *v != "local") {
            cmd.args(["-S", server]);
        }
        cmd.args(args);
        run_bounded_command(cmd, REX_COMMAND_TIMEOUT, MAX_COMMAND_OUTPUT)
            .map_err(|e| format!("rex {} failed: {e}", args.first().unwrap_or(&"")))
    }

    fn ensure_session(
        &self,
        server: Option<&str>,
        label: &str,
        cwd: &str,
    ) -> Result<Option<String>, String> {
        let _guard = lock_unpoisoned(&self.ensure_lock, "session ensure");
        let inspect = self.run_rex_on(server, &["session", "inspect", label, "--json"])?;
        if inspect.status.success() {
            return Ok(extract_id(
                &String::from_utf8_lossy(&inspect.stdout),
                "session:",
            ));
        }
        // A persistent session needs an initial block. The anchor is a
        // quiet shell that keeps the session (and sidecars) alive
        // between attempts; agent/sidecar blocks are added beside it.
        let out = self.run_rex_on(
            server,
            &[
                "new",
                label,
                "--keep-open",
                "--json",
                "--cwd",
                cwd,
                "--",
                "sh",
                "-c",
                "exec sh",
            ],
        )?;
        if out.status.success() {
            // Best effort: name the initial shell so it is recognisable
            // when the session is opened in a Rex client.
            let _ = self.run_rex_on(server, &["block", "rename", "-s", label, "anchor"]);
            Ok(extract_id(
                &String::from_utf8_lossy(&out.stdout),
                "session:",
            ))
        } else {
            Err(format!(
                "rex new session exited {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    }

    fn handle(server: Option<&str>, session: &str, block: &str, correlation_id: &str) -> String {
        format!(
            "rex:v2:{}:{}:{}:{}",
            hex_encode(server.unwrap_or("")),
            hex_encode(session),
            hex_encode(block),
            correlation_id
        )
    }

    fn parse_handle(handle: &str) -> Option<RexTarget> {
        let parts: Vec<&str> = handle.split(':').collect();
        match parts.as_slice() {
            ["rex", "v1", session, block, correlation] => Some(RexTarget {
                server: None,
                session: (*session).to_string(),
                block: (*block).to_string(),
                correlation_id: (*correlation).to_string(),
            }),
            ["rex", "v2", server, session, block, correlation] => Some(RexTarget {
                server: match hex_decode(server)? {
                    value if value.is_empty() => None,
                    value => Some(value),
                },
                session: hex_decode(session)?,
                block: hex_decode(block)?,
                correlation_id: (*correlation).to_string(),
            }),
            _ => None,
        }
    }

    fn block_label(prefix: &str, correlation_id: &str) -> String {
        let suffix: String = correlation_id
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .collect();
        let tail = &suffix[suffix.len().saturating_sub(10)..];
        format!("{prefix}-{tail}")
    }
}

#[derive(Debug, Clone, PartialEq)]
struct RexTarget {
    server: Option<String>,
    session: String,
    block: String,
    correlation_id: String,
}

fn hex_encode(value: &str) -> String {
    value
        .bytes()
        .fold(String::with_capacity(value.len() * 2), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
}

fn hex_decode(value: &str) -> Option<String> {
    if !value.len().is_multiple_of(2) {
        return None;
    }
    let mut bytes = Vec::with_capacity(value.len() / 2);
    let raw = value.as_bytes();
    for pair in raw.as_chunks::<2>().0 {
        let text = std::str::from_utf8(pair).ok()?;
        bytes.push(u8::from_str_radix(text, 16).ok()?);
    }
    String::from_utf8(bytes).ok()
}

/// Rex JSON shapes are still evolving; IDs have a stable textual form
/// (`session:...` / `block:...`), so extract them without depending on
/// the surrounding object layout.
fn extract_id(text: &str, prefix: &str) -> Option<String> {
    let start = text.find(prefix)?;
    let tail = &text[start..];
    let end = tail
        .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, ':' | '-' | '_')))
        .unwrap_or(tail.len());
    Some(tail[..end].to_string())
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

impl WorkerBackend for RexBackend {
    fn spawn(&self, spec: &SpawnSpec) -> Result<SpawnedWorker, String> {
        if spec.argv.is_empty() {
            return Err("empty worker argv".into());
        }
        std::fs::create_dir_all(&self.state_dir).map_err(|e| e.to_string())?;
        let env_path = spec
            .env_file
            .clone()
            .unwrap_or_else(|| self.env_path(&spec.correlation_id));
        let exit_path = spec
            .exit_file
            .clone()
            .unwrap_or_else(|| self.exit_path(&spec.correlation_id));
        if spec.env_file.is_none() {
            let _ = std::fs::remove_file(&exit_path);
            let mut env_body = String::new();
            for (k, v) in &spec.env {
                let _ = writeln!(env_body, "export {k}={}", shell_quote(v));
            }
            let _ = writeln!(
                env_body,
                "export RYUGU_EXIT_FILE={}",
                shell_quote(&exit_path)
            );
            std::fs::write(&env_path, env_body).map_err(|e| e.to_string())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&env_path, std::fs::Permissions::from_mode(0o600));
            }
        }
        let session = spec
            .session_label
            .clone()
            .unwrap_or_else(|| format!("ryugu-{}", spec.correlation_id));
        let rex_session_id = self.ensure_session(spec.server.as_deref(), &session, &spec.cwd)?;
        let block = Self::block_label("agent", &spec.correlation_id);
        // Wrapper: source env, cd, run argv, record exit code.
        // OSC 7501: report working, then done/error. The agent may
        // overwrite the working record with richer blocked states.
        let wrapper = ". \"$1\"; cd \"$2\" || exit 127; shift 2; printf '\\033]7501;state=working:app=ryugu\\033\\\\'; \"$@\"; code=$?; if [ $code -eq 0 ]; then printf '\\033]7501;state=done:app=ryugu\\033\\\\'; else printf '\\033]7501;state=error:app=ryugu\\033\\\\'; fi; echo $code > \"$RYUGU_EXIT_FILE\"";
        let mut cmd = Command::new(&self.rex_bin);
        if let Some(server) = spec
            .server
            .as_deref()
            .filter(|v| !v.is_empty() && *v != "local")
        {
            cmd.args(["-S", server]);
        }
        cmd.args([
            "run",
            "-s",
            &session,
            "--label",
            &block,
            "--keep-open",
            "--focus=false",
            "--cwd",
            &spec.cwd,
            "--json",
            "--",
            "sh",
            "-c",
            wrapper,
            "sh",
            &env_path,
            &spec.cwd,
        ])
        .args(&spec.argv);
        let out = run_bounded_command(cmd, REX_SPAWN_TIMEOUT, MAX_COMMAND_OUTPUT)
            .map_err(|e| format!("rex run agent block failed: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "rex run agent block exited {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        Ok(SpawnedWorker {
            handle: Self::handle(
                spec.server.as_deref(),
                &session,
                &block,
                &spec.correlation_id,
            ),
            rex_session_id: extract_id(&stdout, "session:").or(rex_session_id),
            rex_block_id: extract_id(&stdout, "block:"),
        })
    }

    fn terminate(&self, handle: &str) -> Result<(), String> {
        let Some(target) = Self::parse_handle(handle) else {
            // Legacy per-attempt session handle.
            let correlation = handle.strip_prefix("ryugu-").unwrap_or(handle);
            let result = self.close_block(handle);
            let _ = std::fs::write(self.exit_path(correlation), "130\n");
            let _ = std::fs::remove_file(self.env_path(correlation));
            return result;
        };
        // Interrupt first so the wrapper can record the real exit code
        // and the keep-open block remains available for inspection.
        let _ = self.run_rex_on(
            target.server.as_deref(),
            &[
                "send-key",
                "-s",
                &target.session,
                "-b",
                &target.block,
                "ctrl+c",
            ],
        );
        for _ in 0..20 {
            if self.try_wait(handle).flatten().is_some() {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        // The process ignored SIGINT (or the wrapper is gone): close
        // only this block and synthesize the exit marker the monitor
        // needs, otherwise the attempt would stay cancelling forever.
        let result = self.close_block(handle);
        if target.server.is_none() {
            let _ = std::fs::write(self.exit_path(&target.correlation_id), "130\n");
            let _ = std::fs::remove_file(self.env_path(&target.correlation_id));
        } else if let Some((ssh, state_dir)) = target
            .server
            .as_ref()
            .and_then(|s| self.remote_hosts.get(s))
        {
            let path = format!("{state_dir}/rex-{}.exit", target.correlation_id);
            let mut command = Command::new("ssh");
            command.args([
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=5",
                ssh,
                &format!("printf '130\\n' > {}", shell_quote(&path)),
            ]);
            // Without this marker the attempt stays cancelling, so allow
            // as long as a remote spawn before giving up.
            match run_bounded_command(command, REX_SPAWN_TIMEOUT, 64 * 1024) {
                Ok(out) if out.status.success() => {}
                Ok(out) => eprintln!(
                    "rex-adapter: writing remote exit marker {path} failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
                Err(e) => eprintln!("rex-adapter: writing remote exit marker {path} failed: {e}"),
            }
            lock_unpoisoned(&self.exit_cache, "exit cache").remove(&target.correlation_id);
        }
        result
    }

    fn is_alive(&self, handle: &str) -> Option<bool> {
        let correlation = match Self::parse_handle(handle) {
            Some(target) => target.correlation_id,
            None => handle.strip_prefix("ryugu-")?.to_string(),
        };
        Some(!std::path::Path::new(&self.exit_path(&correlation)).exists())
    }

    fn try_wait(&self, handle: &str) -> Option<Option<i32>> {
        if let Some(target) = Self::parse_handle(handle)
            && target.server.is_some()
        {
            return match self.remote_exit_code(&target) {
                RemoteExit::Unknown => None,
                RemoteExit::Running => Some(None),
                RemoteExit::Exited(code) => Some(Some(code)),
            };
        }
        let correlation = match Self::parse_handle(handle) {
            Some(target) => target.correlation_id,
            None => handle.strip_prefix("ryugu-")?.to_string(),
        };
        match std::fs::read_to_string(self.exit_path(&correlation)) {
            Ok(body) => {
                let _ = std::fs::remove_file(self.env_path(&correlation));
                Some(Some(body.trim().parse().unwrap_or(1)))
            }
            Err(_) => Some(None),
        }
    }

    fn spawn_block(&self, spec: &BlockSpec) -> Result<SpawnedBlock, String> {
        if spec.argv.is_empty() {
            return Err("empty sidecar argv".into());
        }
        let rex_session_id =
            self.ensure_session(spec.server.as_deref(), &spec.session_label, &spec.cwd)?;
        let mut args: Vec<String> = vec![
            "run".into(),
            "-s".into(),
            spec.session_label.clone(),
            "--label".into(),
            spec.label.clone(),
            "--keep-open".into(),
            "--focus=false".into(),
            "--cwd".into(),
            spec.cwd.clone(),
        ];
        if let Some(anchor) = &spec.anchor_label
            && anchor != &spec.label
        {
            args.extend([
                "--split=below".into(),
                "--ratio".into(),
                "30".into(),
                "-b".into(),
                anchor.clone(),
            ]);
        }
        args.push("--json".into());
        args.push("--".into());
        args.extend(spec.argv.iter().cloned());
        let mut cmd = Command::new(&self.rex_bin);
        if let Some(server) = spec
            .server
            .as_deref()
            .filter(|v| !v.is_empty() && *v != "local")
        {
            cmd.args(["-S", server]);
        }
        cmd.args(&args);
        let out = run_bounded_command(cmd, REX_SPAWN_TIMEOUT, MAX_COMMAND_OUTPUT)
            .map_err(|e| format!("rex run sidecar failed: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "rex run sidecar exited {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        Ok(SpawnedBlock {
            handle: Self::handle(
                spec.server.as_deref(),
                &spec.session_label,
                &spec.label,
                &spec.correlation_id,
            ),
            label: spec.label.clone(),
            rex_session_id: extract_id(&stdout, "session:").or(rex_session_id),
            rex_block_id: extract_id(&stdout, "block:"),
        })
    }

    fn close_block(&self, handle: &str) -> Result<(), String> {
        let out = match Self::parse_handle(handle) {
            Some(target) => self.run_rex_on(
                target.server.as_deref(),
                &["block", "close", "-s", &target.session, &target.block],
            )?,
            // Legacy handle: a whole per-attempt session.
            None => self.run_rex(&["kill", handle])?,
        };
        if out.status.success() {
            return Ok(());
        }
        // A block the user already closed in a Rex client is not an
        // error for Ryugu's bookkeeping. Any other failure to inspect it,
        // such as an unreachable server, leaves it open.
        if let Some(target) = Self::parse_handle(handle)
            && let Ok(inspect) = self.run_rex_on(
                target.server.as_deref(),
                &[
                    "block",
                    "inspect",
                    "-s",
                    &target.session,
                    &target.block,
                    "--json",
                ],
            )
            && !inspect.status.success()
            && String::from_utf8_lossy(&inspect.stderr).contains("not found")
        {
            return Ok(());
        }
        Err(format!(
            "rex close block exited {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }

    fn finish_block(&self, handle: &str) -> Result<(), String> {
        // A legacy handle names a whole session, which close_block would
        // kill along with its sidecars.
        let target = Self::parse_handle(handle)
            .ok_or_else(|| format!("not a Rex block handle: {handle}"))?;
        self.close_block(handle)?;
        if target.server.is_none() {
            match std::fs::remove_file(self.env_path(&target.correlation_id)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    eprintln!("rex-adapter: removing the env file of a finished block failed: {e}");
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn capture_block(&self, handle: &str) -> Result<String, String> {
        let out = match Self::parse_handle(handle) {
            Some(target) => self.run_rex_on(
                target.server.as_deref(),
                &[
                    "capture",
                    "-s",
                    &target.session,
                    "-b",
                    &target.block,
                    "--trim",
                ],
            )?,
            None => self.run_rex(&["capture", "-s", handle, "--trim"])?,
        };
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            Err(format!(
                "rex capture exited {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    }

    fn send_block_key(&self, handle: &str, key: &str) -> Result<(), String> {
        let target = Self::parse_handle(handle).ok_or("missing worker block target")?;
        let output = self.run_rex_on(
            target.server.as_deref(),
            &["send-key", "-s", &target.session, "-b", &target.block, key],
        )?;
        if !output.status.success() {
            return Err(format!("rex send-key exited {}", output.status));
        }
        Ok(())
    }

    fn send_block(&self, handle: &str, text: &str) -> Result<(), String> {
        let out = match Self::parse_handle(handle) {
            Some(target) => self.run_rex_on(
                target.server.as_deref(),
                &[
                    "send",
                    "-s",
                    &target.session,
                    "-b",
                    &target.block,
                    "--submit",
                    text,
                ],
            )?,
            None => self.run_rex(&["send", "-s", handle, "--submit", text])?,
        };
        if out.status.success() {
            Ok(())
        } else {
            Err(format!(
                "rex send exited {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    }

    fn list_sessions(&self, server: Option<&str>) -> Result<String, String> {
        let out = self.run_rex_on(server, &["session", "ls", "--json"])?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    }

    fn session_inspect(&self, server: Option<&str>, target: &str) -> Result<String, String> {
        let out = self.run_rex_on(server, &["session", "inspect", target, "--json"])?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    }

    fn list_blocks(&self, server: Option<&str>, session: &str) -> Result<String, String> {
        let out = self.run_rex_on(server, &["block", "ls", "-s", session, "--json"])?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    }

    fn program_status(&self, handle: &str) -> Result<String, String> {
        let target = Self::parse_handle(handle).ok_or("not a rex block handle")?;
        // Try the short block-method name, then the fully qualified one.
        for method in ["program_status", "com.superlogical.terminal.program_status"] {
            let out = self.run_rex_on(
                target.server.as_deref(),
                &[
                    "block",
                    "call",
                    "-s",
                    &target.session,
                    "-b",
                    &target.block,
                    method,
                    "--json",
                ],
            )?;
            if out.status.success() {
                return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
            }
        }
        Err("rex program_status unavailable".into())
    }

    fn event_stream(&self, server: Option<&str>) -> Result<Child, String> {
        let mut cmd = Command::new(&self.rex_bin);
        if let Some(server) = server.filter(|v| !v.is_empty() && *v != "local") {
            cmd.args(["-S", server]);
        }
        cmd.args(["events", "--all", "--json"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("rex events failed: {e}"))
    }

    fn make_handle(
        &self,
        server: Option<&str>,
        session: &str,
        block: &str,
        correlation_id: &str,
    ) -> Result<String, String> {
        Ok(Self::handle(server, session, block, correlation_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rex_handle_roundtrip() {
        let h = RexBackend::handle(
            Some("ssh://alice@build:2222"),
            "ryugu-worker-abc",
            "agent-123",
            "attempt_123",
        );
        assert_eq!(
            RexBackend::parse_handle(&h),
            Some(RexTarget {
                server: Some("ssh://alice@build:2222".into()),
                session: "ryugu-worker-abc".into(),
                block: "agent-123".into(),
                correlation_id: "attempt_123".into(),
            })
        );
        assert_eq!(
            RexBackend::parse_handle("rex:v1:sess:agent-1:attempt_1").map(|t| t.session),
            Some("sess".into())
        );
        assert_eq!(RexBackend::parse_handle("ryugu-attempt_123"), None);
    }
    #[test]
    fn bounded_command_times_out() {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 2"]);
        let error = run_bounded_command(command, Duration::from_millis(50), 1024).unwrap_err();
        assert!(error.contains("timed out"));
    }

    #[test]
    fn bounded_command_rejects_excess_output() {
        let mut command = Command::new("sh");
        command.args(["-c", "printf 123456789"]);
        let error = run_bounded_command(command, Duration::from_secs(2), 4).unwrap_err();
        assert!(error.contains("output exceeded"));
    }

    #[test]
    fn poisoned_lock_is_recovered_once() {
        let mutex = std::sync::Arc::new(Mutex::new(41));
        let holder = std::sync::Arc::clone(&mutex);
        let panicked = std::thread::spawn(move || {
            let _guard = holder.lock().unwrap();
            panic!("simulated panic while holding the lock");
        });
        assert!(panicked.join().is_err());
        assert!(mutex.is_poisoned());

        // Recovery returns the guarded value and clears the poison, so
        // the next acquisition is an ordinary lock again.
        assert_eq!(*lock_unpoisoned(&mutex, "test"), 41);
        assert!(!mutex.is_poisoned());
        *lock_unpoisoned(&mutex, "test") += 1;
        assert_eq!(*mutex.lock().unwrap(), 42);
    }

    #[test]
    fn poisoned_children_lock_does_not_break_process_backend() {
        let backend = std::sync::Arc::new(ProcessBackend::new());
        let holder = std::sync::Arc::clone(&backend);
        let panicked = std::thread::spawn(move || {
            let _guard = holder.children.lock().unwrap();
            panic!("simulated panic while holding the lock");
        });
        assert!(panicked.join().is_err());
        assert!(backend.children.is_poisoned());

        // The monitor path recovers instead of panicking on every
        // later try_wait call.
        assert_eq!(backend.try_wait("no-such-handle"), None);
        assert!(!backend.children.is_poisoned());
    }

    #[test]
    fn exit_cache_insert_evicts_expired_entries() {
        let now = Instant::now();
        let mut cache = HashMap::from([
            // Expired: older than the TTL, so it could never be
            // returned again and must not accumulate.
            (
                "expired".to_string(),
                (now.checked_sub(EXIT_CACHE_TTL * 2).unwrap(), Some(0)),
            ),
            // Exactly at the TTL boundary the read path also treats
            // the entry as stale (`elapsed() < EXIT_CACHE_TTL`).
            (
                "boundary".to_string(),
                (now.checked_sub(EXIT_CACHE_TTL).unwrap(), None),
            ),
            (
                "fresh".to_string(),
                (now.checked_sub(EXIT_CACHE_TTL / 2).unwrap(), None),
            ),
        ]);

        insert_exit_cache(&mut cache, "new".to_string(), now, Some(3));

        assert_eq!(cache.len(), 2);
        assert!(!cache.contains_key("expired"));
        assert!(!cache.contains_key("boundary"));
        assert_eq!(cache["fresh"].1, None);
        assert_eq!(cache["new"], (now, Some(3)));

        // Re-inserting the same attempt replaces its entry instead
        // of adding another one.
        insert_exit_cache(&mut cache, "new".to_string(), now, Some(4));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache["new"].1, Some(4));
    }
}
