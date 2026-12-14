//! Shared Ryugu daemon client.
//!
//! The GUI and CLI use this crate for connection profiles, SSH Unix-socket
//! forwarding, bounded JSON-lines IPC, and asynchronous request execution.
//! Keeping transport policy here prevents the GTK layer from growing a second,
//! subtly different client implementation.

use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const PROTOCOL_VERSION: u64 = 1;
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_RESPONSE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_REQUEST_BYTES: usize = 1024 * 1024;
const ASYNC_WORKERS: usize = 4;
const ASYNC_QUEUE: usize = 64;
const SSH_STDERR_CAP: usize = 4096;

/// Lock a client mutex, recovering from poisoning instead of
/// cascading the panic into every later caller.
///
/// The only mutex locked through this helper guards the
/// `AsyncClient` job receiver, which workers hold only while
/// blocking in `recv`. The channel's internal state stays
/// consistent if that panics, and the worst case is one job whose
/// response never arrives; it is not resent automatically. Without
/// recovery, one poisoned lock would kill all workers and leave a
/// client that accepts submissions but never answers. This mirrors
/// `lock_unpoisoned` in ryugu-daemon and rex-adapter; the crates
/// share no dependency that could hold one copy.
fn lock_unpoisoned<'a, T>(mutex: &'a Mutex<T>, what: &str) -> MutexGuard<'a, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            eprintln!("ryugu-client: {what} lock was poisoned by a panicked thread; recovering");
            let guard = poisoned.into_inner();
            mutex.clear_poison();
            guard
        }
    }
}

/// Append `text` to `captured`, keeping only the last `cap` bytes.
///
/// The cut point is advanced to the next char boundary: draining
/// at an arbitrary byte offset panics when it splits a multi-byte
/// character, which would kill the SSH stderr capture thread and
/// poison its lock.
fn append_capped(captured: &mut String, text: &str, cap: usize) {
    captured.push_str(text);
    if captured.len() > cap {
        let mut excess = captured.len() - cap;
        while !captured.is_char_boundary(excess) {
            excess += 1;
        }
        captured.drain(..excess);
    }
}

#[derive(Debug)]
pub enum ClientError {
    Io(io::Error),
    InvalidProfile(String),
    InvalidResponse(String),
    Daemon { code: String, message: String },
    Timeout,
    QueueFull,
    Disconnected,
}

impl ClientError {
    #[must_use]
    pub const fn is_transport(&self) -> bool {
        matches!(
            self,
            Self::Io(_) | Self::Timeout | Self::QueueFull | Self::Disconnected
        )
    }

    #[must_use]
    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Daemon { code, .. } => Some(code),
            _ => None,
        }
    }
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "{error}"),
            Self::InvalidProfile(message) | Self::InvalidResponse(message) => f.write_str(message),
            Self::Daemon { code, message } => write!(f, "{code}: {message}"),
            Self::Timeout => f.write_str("daemon request timed out"),
            Self::QueueFull => f.write_str("too many daemon requests are already pending"),
            Self::Disconnected => f.write_str("daemon client is disconnected"),
        }
    }
}

impl std::error::Error for ClientError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for ClientError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

pub type ClientResult<T> = Result<T, ClientError>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConnectionKind {
    Local,
    Remote,
}

#[derive(Clone, Debug)]
pub struct ConnectionProfile {
    pub name: String,
    pub display_name: String,
    pub kind: ConnectionKind,
    pub ssh_host: Option<String>,
    pub remote_socket: Option<PathBuf>,
    pub token_file: Option<PathBuf>,
    pub expected_daemon_id: Option<String>,
}

impl ConnectionProfile {
    #[must_use]
    pub fn local() -> Self {
        Self {
            name: "local".to_owned(),
            display_name: "Local".to_owned(),
            kind: ConnectionKind::Local,
            ssh_host: None,
            remote_socket: None,
            token_file: None,
            expected_daemon_id: None,
        }
    }

    #[must_use]
    pub fn label(&self) -> String {
        match self.kind {
            ConnectionKind::Local => "⌂ Local".to_owned(),
            ConnectionKind::Remote => format!("🖥 Remote: {}", self.display_name),
        }
    }

    pub fn load(name: &str) -> ClientResult<Self> {
        if name == "local" {
            return Ok(Self::local());
        }
        validate_profile_name(name)?;
        let path = profiles_dir().join(format!("{name}.json"));
        Self::load_file(&path)
    }

    pub fn load_file(path: &Path) -> ClientResult<Self> {
        let raw = fs::read_to_string(path).map_err(|error| {
            ClientError::InvalidProfile(format!(
                "cannot read connection profile {}: {error}",
                path.display()
            ))
        })?;
        let file: ProfileFile = serde_json::from_str(&raw).map_err(|error| {
            ClientError::InvalidProfile(format!(
                "invalid connection profile {}: {error}",
                path.display()
            ))
        })?;
        let profile = file.into_profile(path)?;
        if path.file_stem().and_then(|stem| stem.to_str()) != Some(profile.name.as_str()) {
            return Err(ClientError::InvalidProfile(format!(
                "connection profile {} name does not match its file name",
                path.display()
            )));
        }
        Ok(profile)
    }

    #[must_use]
    pub fn list() -> Vec<Self> {
        let mut profiles = vec![Self::local()];
        let Ok(entries) = fs::read_dir(profiles_dir()) else {
            return profiles;
        };
        let mut remote = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .filter_map(|path| Self::load_file(&path).ok())
            .collect::<Vec<_>>();
        remote.sort_by(|a, b| a.display_name.cmp(&b.display_name));
        profiles.extend(remote);
        profiles
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileFile {
    schema_version: u32,
    name: String,
    display_name: Option<String>,
    ssh_host: String,
    remote_socket: PathBuf,
    token_file: PathBuf,
    expected_daemon_id: Option<String>,
}

impl ProfileFile {
    fn into_profile(self, path: &Path) -> ClientResult<ConnectionProfile> {
        if self.schema_version != 1 {
            return Err(ClientError::InvalidProfile(format!(
                "unsupported profile schema_version {}",
                self.schema_version
            )));
        }
        validate_profile_name(&self.name)?;
        if self.expected_daemon_id.as_ref().is_some_and(|id| {
            !(8..=128).contains(&id.len())
                || !id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        }) {
            return Err(ClientError::InvalidProfile(
                "invalid expected_daemon_id".to_owned(),
            ));
        }
        validate_ssh_host(&self.ssh_host)?;
        validate_remote_socket(&self.remote_socket)?;
        let token_file = if self.token_file.is_absolute() {
            self.token_file
        } else {
            path.parent()
                .unwrap_or_else(|| Path::new("."))
                .join(self.token_file)
        };
        let display_name = self
            .display_name
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| self.name.clone());
        if display_name.chars().count() > 64 || display_name.chars().any(char::is_control) {
            return Err(ClientError::InvalidProfile(
                "display_name must be 1..=64 printable characters".to_owned(),
            ));
        }
        Ok(ConnectionProfile {
            name: self.name,
            display_name,
            kind: ConnectionKind::Remote,
            ssh_host: Some(self.ssh_host),
            remote_socket: Some(self.remote_socket),
            token_file: Some(token_file),
            expected_daemon_id: self.expected_daemon_id,
        })
    }
}

fn validate_profile_name(name: &str) -> ClientResult<()> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
    if valid {
        Ok(())
    } else {
        Err(ClientError::InvalidProfile(format!(
            "invalid profile name {name:?}"
        )))
    }
}

fn validate_ssh_host(host: &str) -> ClientResult<()> {
    // A profile names a trusted SSH destination. Reject option-like values and
    // shell metacharacters even though ssh is spawned with an argv array.
    let valid = !host.is_empty()
        && host.len() <= 255
        && !host.starts_with('-')
        && host.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'@' | b':')
        });
    if valid {
        Ok(())
    } else {
        Err(ClientError::InvalidProfile(format!(
            "invalid ssh_host {host:?}"
        )))
    }
}

fn validate_remote_socket(path: &Path) -> ClientResult<()> {
    let text = path.to_string_lossy();
    let valid = path.is_absolute()
        && text.len() <= 512
        && !text.contains(':')
        && !text.chars().any(char::is_control)
        && path
            .components()
            .all(|component| !matches!(component, Component::ParentDir));
    if valid {
        Ok(())
    } else {
        Err(ClientError::InvalidProfile(format!(
            "invalid remote_socket {}",
            path.display()
        )))
    }
}

#[must_use]
pub fn config_dir() -> PathBuf {
    if let Some(dir) = non_empty_env("XDG_CONFIG_HOME") {
        return PathBuf::from(dir).join("ryugu");
    }
    home_dir().join(".config/ryugu")
}

#[must_use]
pub fn profiles_dir() -> PathBuf {
    config_dir().join("profiles")
}

#[must_use]
pub fn state_dir() -> PathBuf {
    non_empty_env("RYUGU_STATE_DIR")
        .map_or_else(|| home_dir().join(".local/state/ryugu"), PathBuf::from)
}

#[must_use]
pub fn runtime_dir() -> PathBuf {
    non_empty_env("XDG_RUNTIME_DIR").map_or_else(
        || state_dir().join("run"),
        |dir| PathBuf::from(dir).join("ryugu"),
    )
}

#[must_use]
pub fn local_socket_path() -> PathBuf {
    if let Some(path) = non_empty_env("RYUGU_SOCKET") {
        return PathBuf::from(path);
    }
    if non_empty_env("XDG_RUNTIME_DIR").is_some() {
        return runtime_dir().join("ryugu.sock");
    }
    state_dir().join("ryugu.sock")
}

fn home_dir() -> PathBuf {
    non_empty_env("HOME").map_or_else(|| PathBuf::from("."), PathBuf::from)
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

fn ensure_private_dir(path: &Path) -> ClientResult<()> {
    fs::create_dir_all(path)?;
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        return Err(ClientError::InvalidProfile(format!(
            "{} must not be a symlink",
            path.display()
        )));
    }
    if !metadata.is_dir() {
        return Err(ClientError::InvalidProfile(format!(
            "{} is not a directory",
            path.display()
        )));
    }
    if metadata.uid() != current_uid() {
        return Err(ClientError::InvalidProfile(format!(
            "{} is not owned by the current user",
            path.display()
        )));
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn current_uid() -> u32 {
    // SAFETY: getuid has no preconditions and does not dereference pointers.
    unsafe { libc::getuid() }
}

fn read_token_file(path: &Path, require_private: bool) -> ClientResult<String> {
    let metadata = fs::symlink_metadata(path).map_err(|error| {
        ClientError::InvalidProfile(format!(
            "cannot read operator token {}: {error}",
            path.display()
        ))
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.uid() != current_uid() {
        return Err(ClientError::InvalidProfile(format!(
            "operator token {} must be a regular file owned by the current user",
            path.display()
        )));
    }
    if require_private && metadata.mode() & 0o077 != 0 {
        return Err(ClientError::InvalidProfile(format!(
            "operator token {} must have mode 0600",
            path.display()
        )));
    }
    if let Some(parent) = path.parent()
        && require_private
        && fs::symlink_metadata(parent)
            .is_ok_and(|meta| meta.file_type().is_symlink() || meta.mode() & 0o077 != 0)
    {
        return Err(ClientError::InvalidProfile(format!(
            "operator token directory {} must have mode 0700",
            parent.display()
        )));
    }
    let token = fs::read_to_string(path)?.trim().to_owned();
    if token.is_empty() {
        return Err(ClientError::InvalidProfile(format!(
            "operator token {} is empty",
            path.display()
        )));
    }
    Ok(token)
}

fn operator_token(profile: &ConnectionProfile) -> ClientResult<String> {
    if let Some(path) = &profile.token_file {
        return read_token_file(path, profile.kind == ConnectionKind::Remote);
    }
    if let Some(token) = non_empty_env("RYUGU_OPERATOR_TOKEN") {
        return Ok(token);
    }
    read_token_file(&state_dir().join("operator.token"), false)
}

#[derive(Debug)]
struct SshTunnel {
    child: Child,
    local_socket: PathBuf,
    stderr: Arc<Mutex<String>>,
}

impl SshTunnel {
    fn start(profile: &ConnectionProfile) -> ClientResult<Self> {
        let host = profile
            .ssh_host
            .as_deref()
            .ok_or_else(|| ClientError::InvalidProfile("remote profile has no ssh_host".into()))?;
        let remote_socket = profile.remote_socket.as_deref().ok_or_else(|| {
            ClientError::InvalidProfile("remote profile has no remote_socket".into())
        })?;
        let dir = runtime_dir();
        ensure_private_dir(&dir)?;
        let local_socket = dir.join(format!("{}-{}.sock", profile.name, std::process::id()));
        if local_socket.as_os_str().as_bytes().len() > 100 {
            return Err(ClientError::InvalidProfile(format!(
                "local socket path is too long: {}",
                local_socket.display()
            )));
        }
        match fs::remove_file(&local_socket) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let forward = format!("{}:{}", local_socket.display(), remote_socket.display());
        let ssh_program = non_empty_env("RYUGU_SSH_PROGRAM").unwrap_or_else(|| "ssh".to_owned());
        let mut child = Command::new(ssh_program)
            .args([
                "-N",
                "-o",
                "BatchMode=yes",
                "-o",
                "ExitOnForwardFailure=yes",
                "-o",
                "StrictHostKeyChecking=yes",
                "-o",
                "ConnectTimeout=10",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=2",
                "-L",
                &forward,
                host,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let stderr = Arc::new(Mutex::new(String::new()));
        if let Some(mut pipe) = child.stderr.take() {
            let captured = Arc::clone(&stderr);
            thread::spawn(move || {
                let mut chunk = [0_u8; 1024];
                loop {
                    match pipe.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(read) => {
                            let text = String::from_utf8_lossy(&chunk[..read]);
                            if let Ok(mut captured) = captured.lock() {
                                append_capped(&mut captured, &text, SSH_STDERR_CAP);
                            }
                        }
                    }
                }
            });
        }
        Ok(Self {
            child,
            local_socket,
            stderr,
        })
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn wait_ready(&mut self, timeout: Duration) -> ClientResult<()> {
        let deadline = Instant::now() + timeout;
        loop {
            if self.local_socket.exists() {
                return Ok(());
            }
            if let Some(status) = self.child.try_wait()? {
                thread::sleep(Duration::from_millis(25));
                let stderr = self
                    .stderr
                    .lock()
                    .map_or_default(|captured| captured.clone());
                let detail = stderr.trim();
                return Err(ClientError::InvalidProfile(if detail.is_empty() {
                    format!("ssh tunnel exited with {status}")
                } else {
                    format!("ssh tunnel exited with {status}: {detail}")
                }));
            }
            if Instant::now() >= deadline {
                return Err(ClientError::Timeout);
            }
            thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for SshTunnel {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_file(&self.local_socket);
    }
}

#[derive(Clone)]
pub struct Endpoint {
    pub socket_path: PathBuf,
    pub token: String,
}

impl fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Endpoint")
            .field("socket_path", &self.socket_path)
            .field("token", &"<redacted>")
            .finish()
    }
}

#[derive(Debug)]
pub struct Connection {
    pub profile: ConnectionProfile,
    endpoint: Endpoint,
    tunnel: Option<SshTunnel>,
}

impl Connection {
    pub fn open(profile: ConnectionProfile) -> ClientResult<Self> {
        let token = operator_token(&profile)?;
        let (socket_path, tunnel) = match profile.kind {
            ConnectionKind::Local => (local_socket_path(), None),
            ConnectionKind::Remote => {
                let mut tunnel = SshTunnel::start(&profile)?;
                tunnel.wait_ready(Duration::from_secs(12))?;
                (tunnel.local_socket.clone(), Some(tunnel))
            }
        };
        let connection = Self {
            profile,
            endpoint: Endpoint { socket_path, token },
            tunnel,
        };
        connection.handshake()?;
        Ok(connection)
    }

    #[must_use]
    pub fn endpoint(&self) -> Endpoint {
        self.endpoint.clone()
    }

    pub fn is_alive(&mut self) -> bool {
        self.tunnel.as_mut().is_none_or(SshTunnel::is_alive)
    }

    fn handshake(&self) -> ClientResult<Value> {
        let hello = call_endpoint(
            &self.endpoint,
            "operator",
            "hello",
            &json!({}),
            DEFAULT_TIMEOUT,
        )?;
        if let Some(expected) = &self.profile.expected_daemon_id {
            let actual = hello["daemon_id"].as_str().unwrap_or_default();
            if actual != expected {
                return Err(ClientError::InvalidProfile(format!(
                    "connected to unexpected daemon {actual:?}; expected {expected:?}"
                )));
            }
        }
        Ok(hello)
    }
}

static REQUEST_COUNTER: AtomicU64 = AtomicU64::new(1);

fn next_request_id() -> String {
    let counter = REQUEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    format!("app-{}-{counter}-{nanos}", std::process::id())
}

#[must_use]
pub fn new_operation_id() -> String {
    let mut bytes = [0_u8; 16];
    if File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .is_err()
    {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        bytes[..16].copy_from_slice(&nanos.to_le_bytes());
    }
    let mut id = String::with_capacity(35);
    id.push_str("op_");
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(id, "{byte:02x}");
    }
    id
}

pub fn call_endpoint(
    endpoint: &Endpoint,
    role: &str,
    method: &str,
    params: &Value,
    timeout: Duration,
) -> ClientResult<Value> {
    let deadline = Instant::now() + timeout;
    let request_id = next_request_id();
    let request = json!({
        "protocol_version": PROTOCOL_VERSION,
        "request_id": request_id,
        "method": method,
        "params": params,
        "auth": {"role": role, "token": endpoint.token},
    });
    let mut line = serde_json::to_vec(&request)
        .map_err(|error| ClientError::InvalidResponse(error.to_string()))?;
    if line.len() > MAX_REQUEST_BYTES {
        return Err(ClientError::InvalidProfile(
            "daemon request is too large".to_owned(),
        ));
    }
    line.push(b'\n');

    let mut stream = UnixStream::connect(&endpoint.socket_path).map_err(|error| {
        ClientError::Io(io::Error::new(
            error.kind(),
            format!(
                "cannot connect to daemon ({}): {error}",
                endpoint.socket_path.display()
            ),
        ))
    })?;
    set_remaining_timeout(&stream, deadline)?;
    stream.write_all(&line)?;
    stream.flush()?;

    set_remaining_timeout(&stream, deadline)?;
    let mut reader = BufReader::new(stream);
    let mut response_line = String::new();
    let read = reader
        .by_ref()
        .take(MAX_RESPONSE_BYTES + 1)
        .read_line(&mut response_line)?;
    if read == 0 {
        return Err(ClientError::Disconnected);
    }
    if read as u64 > MAX_RESPONSE_BYTES {
        return Err(ClientError::InvalidResponse(
            "daemon response is too large".to_owned(),
        ));
    }
    parse_response(&response_line, &request_id)
}

fn set_remaining_timeout(stream: &UnixStream, deadline: Instant) -> ClientResult<()> {
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .filter(|duration| !duration.is_zero())
        .ok_or(ClientError::Timeout)?;
    stream.set_read_timeout(Some(remaining))?;
    stream.set_write_timeout(Some(remaining))?;
    Ok(())
}

fn parse_response(line: &str, expected_request_id: &str) -> ClientResult<Value> {
    let response: Value = serde_json::from_str(line)
        .map_err(|error| ClientError::InvalidResponse(format!("bad daemon response: {error}")))?;
    if response["protocol_version"].as_u64() != Some(PROTOCOL_VERSION) {
        return Err(ClientError::InvalidResponse(
            "daemon protocol version mismatch".to_owned(),
        ));
    }
    if response["request_id"].as_str() != Some(expected_request_id) {
        return Err(ClientError::InvalidResponse(
            "daemon response request_id mismatch".to_owned(),
        ));
    }
    if let Some(error) = response.get("error") {
        return Err(ClientError::Daemon {
            code: error["code"].as_str().unwrap_or("error").to_owned(),
            message: error["message"].as_str().unwrap_or_default().to_owned(),
        });
    }
    response.get("result").cloned().ok_or_else(|| {
        ClientError::InvalidResponse("daemon response has neither result nor error".to_owned())
    })
}

#[derive(Clone, Debug)]
pub struct AsyncRequest {
    pub id: u64,
    pub generation: u64,
    pub method: String,
    pub params: Value,
    pub timeout: Duration,
}

#[derive(Debug)]
pub struct AsyncResponse {
    pub id: u64,
    pub generation: u64,
    pub method: String,
    pub result: ClientResult<Value>,
}

struct Job {
    request: AsyncRequest,
    endpoint: Endpoint,
}

#[derive(Debug)]
pub struct AsyncClient {
    sender: Option<SyncSender<Job>>,
    receiver: Receiver<AsyncResponse>,
    workers: Vec<thread::JoinHandle<()>>,
    next_id: u64,
}

impl AsyncClient {
    #[must_use]
    pub fn new() -> Self {
        let (job_sender, job_receiver) = sync_channel::<Job>(ASYNC_QUEUE);
        let (response_sender, response_receiver) = sync_channel::<AsyncResponse>(ASYNC_QUEUE * 2);
        let shared_receiver = Arc::new(Mutex::new(job_receiver));
        let workers = (0..ASYNC_WORKERS)
            .map(|_| {
                let receiver = Arc::clone(&shared_receiver);
                let sender = response_sender.clone();
                thread::spawn(move || {
                    loop {
                        let job = {
                            let guard = lock_unpoisoned(&receiver, "client receiver");
                            guard.recv()
                        };
                        let Ok(job) = job else {
                            return;
                        };
                        let result = call_endpoint(
                            &job.endpoint,
                            "operator",
                            &job.request.method,
                            &job.request.params,
                            job.request.timeout,
                        );
                        if sender
                            .send(AsyncResponse {
                                id: job.request.id,
                                generation: job.request.generation,
                                method: job.request.method,
                                result,
                            })
                            .is_err()
                        {
                            return;
                        }
                    }
                })
            })
            .collect();
        Self {
            sender: Some(job_sender),
            receiver: response_receiver,
            workers,
            next_id: 1,
        }
    }

    pub fn submit(
        &mut self,
        endpoint: Endpoint,
        generation: u64,
        method: impl Into<String>,
        params: Value,
        timeout: Duration,
    ) -> ClientResult<u64> {
        let id = self.next_id;
        self.next_id += 1;
        let job = Job {
            request: AsyncRequest {
                id,
                generation,
                method: method.into(),
                params,
                timeout,
            },
            endpoint,
        };
        let Some(sender) = &self.sender else {
            return Err(ClientError::Disconnected);
        };
        match sender.try_send(job) {
            Ok(()) => Ok(id),
            Err(TrySendError::Full(_)) => Err(ClientError::QueueFull),
            Err(TrySendError::Disconnected(_)) => Err(ClientError::Disconnected),
        }
    }

    pub fn drain(&self) -> Vec<AsyncResponse> {
        let mut responses = Vec::new();
        while let Ok(response) = self.receiver.try_recv() {
            responses.push(response);
        }
        responses
    }
}

impl Default for AsyncClient {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for AsyncClient {
    fn drop(&mut self) {
        self.sender.take();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

/// Small helper for tests and diagnostics: profile names mapped to labels.
#[must_use]
pub fn profile_labels() -> BTreeMap<String, String> {
    ConnectionProfile::list()
        .into_iter()
        .map(|profile| (profile.name.clone(), profile.label()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn validates_profile_inputs() {
        assert!(validate_profile_name("desktop-1").is_ok());
        assert!(validate_profile_name("../desktop").is_err());
        assert!(validate_ssh_host("ryugu-desktop").is_ok());
        assert!(validate_ssh_host("-oProxyCommand=evil").is_err());
        assert!(validate_ssh_host("host;rm").is_err());
        assert!(validate_remote_socket(Path::new("/run/user/1000/ryugu.sock")).is_ok());
        assert!(validate_remote_socket(Path::new("relative.sock")).is_err());
        assert!(validate_remote_socket(Path::new("/run/user/1000/a:b.sock")).is_err());
    }

    #[test]
    fn parses_only_matching_responses() {
        let ok = r#"{"protocol_version":1,"request_id":"r1","result":{"ok":true}}"#;
        assert_eq!(parse_response(ok, "r1").unwrap()["ok"], true);
        assert!(parse_response(ok, "r2").is_err());
        let err =
            r#"{"protocol_version":1,"request_id":"r1","error":{"code":"stale","message":"old"}}"#;
        assert_eq!(parse_response(err, "r1").unwrap_err().code(), Some("stale"));
    }

    #[test]
    fn calls_a_unix_socket_daemon() {
        let dir = std::env::temp_dir().join(format!("ryugu-client-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("daemon.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            let mut writer = stream;
            writeln!(
                writer,
                "{}",
                json!({
                    "protocol_version": 1,
                    "request_id": request["request_id"],
                    "result": {"pong": true}
                })
            )
            .unwrap();
        });
        let endpoint = Endpoint {
            socket_path: socket,
            token: "secret".to_owned(),
        };
        let result =
            call_endpoint(&endpoint, "operator", "ping", &json!({}), DEFAULT_TIMEOUT).unwrap();
        assert_eq!(result["pong"], true);
        server.join().unwrap();
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn append_capped_never_splits_a_character() {
        // 2000 three-byte characters: the naive cut at
        // len - 4096 = 1904 is not a char boundary and panics.
        let mut captured = String::new();
        append_capped(&mut captured, &"あ".repeat(2000), SSH_STDERR_CAP);
        assert!(captured.len() <= SSH_STDERR_CAP);
        assert!(captured.chars().all(|c| c == 'あ'));

        // ASCII input is kept to exactly the cap, newest last.
        let mut captured = "x".repeat(SSH_STDERR_CAP);
        append_capped(&mut captured, "tail", SSH_STDERR_CAP);
        assert_eq!(captured.len(), SSH_STDERR_CAP);
        assert!(captured.ends_with("tail"));

        // Under the cap nothing is dropped.
        let mut captured = String::from("short");
        append_capped(&mut captured, " text", SSH_STDERR_CAP);
        assert_eq!(captured, "short text");
    }

    #[test]
    fn poisoned_lock_is_recovered_once() {
        let mutex = Arc::new(Mutex::new(41));
        let holder = Arc::clone(&mutex);
        let panicked = thread::spawn(move || {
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
    fn operation_ids_are_unique() {
        assert_ne!(new_operation_id(), new_operation_id());
    }
}
