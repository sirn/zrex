use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt};
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::time::{Instant, sleep, timeout_at};
use tokio_tungstenite::tungstenite::handshake::client::Request as WsRequest;

use super::unix::connect_unix_websocket;
use super::{OpenFailure, Transport, decode_percent};
use crate::rex::{Socket, format_timeout, with_timeout};

const POLL_INTERVAL: Duration = Duration::from_millis(20);
const STDERR_DRAIN_TIME: Duration = Duration::from_secs(1);
const TEXT_BUSY_RETRIES: u32 = 20;
const TEXT_BUSY_RETRY_INTERVAL: Duration = Duration::from_millis(10);
const MAX_STDERR_LINES: usize = 16;
const MAX_STDERR_LINE_BYTES: usize = 256;

/// Single-quoted POSIX `sh` probe that works regardless of the remote login
/// shell (bash, zsh, dash, fish, csh, tcsh) because it contains no single
/// quotes or escaped backslashes.
const REMOTE_DISCOVERY_CMD: &str = "sh -c '\
r=\"\"; \
for c in rex \"$HOME/.local/bin/rex\" \"/Applications/Rex.app/Contents/MacOS/rex\" \"$HOME/Applications/Rex.app/Contents/MacOS/rex\"; do \
  if [ \"$c\" = \"rex\" ]; then \
    p=$(command -v rex 2>/dev/null) && [ -n \"$p\" ] && r=\"$p\" && break; \
  elif [ -x \"$c\" ]; then \
    r=\"$c\"; break; \
  fi; \
done; \
if [ -n \"$r\" ]; then \
  if out=$(\"$r\" server status --json 2>/dev/null); then \
    printf \"JSON_BEGIN\\n%s\\nJSON_END\\n\" \"$out\"; \
  elif [ \"${REX_AUTOSTART:-1}\" != \"0\" ]; then \
    if out=$(\"$r\" server start --json 2>/dev/null); then \
      printf \"JSON_BEGIN\\n%s\\nJSON_END\\n\" \"$out\"; \
    elif \"$r\" server start >/dev/null 2>&1; then \
      out=$(\"$r\" server status --json 2>/dev/null) && printf \"JSON_BEGIN\\n%s\\nJSON_END\\n\" \"$out\"; \
    fi; \
  fi; \
fi; \
[ -n \"${XDG_RUNTIME_DIR:-}\" ] && [ -S \"$XDG_RUNTIME_DIR/rex/server.sock\" ] && printf \"SOCK:%s\\n\" \"$XDG_RUNTIME_DIR/rex/server.sock\"; \
for s in \"$HOME/Library/Application Support/rex/server.sock\" \"/run/user/$(id -u)/rex/server.sock\" \"/run/rex/server.sock\" \"/var/run/rex/server.sock\"; do \
  [ -S \"$s\" ] && printf \"SOCK:%s\\n\" \"$s\"; \
done\
'";

static NEXT_TUNNEL_ID: AtomicU64 = AtomicU64::new(1);
static GLOBAL_POOL: OnceLock<SshPool> = OnceLock::new();

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct SshAddress {
    pub(super) user: Option<String>,
    pub(super) host: String,
    pub(super) port: Option<u16>,
    pub(super) socket: Option<String>,
}

impl SshAddress {
    /// Parses the part of an `ssh://` URL after the scheme separator.
    /// Accepts `ssh://[USER@]HOST[:PORT][/SOCKET]`.
    pub(super) fn parse_rest(rest: &str) -> Result<Self> {
        let (authority, raw_socket) = match rest.split_once('/') {
            Some((authority, path)) => (authority, Some(path)),
            None => (rest, None),
        };
        if authority.is_empty() {
            bail!("the SSH server URL has no host");
        }

        let (user, host_port) = match authority.rsplit_once('@') {
            Some((raw_user, host_port)) => {
                let decoded = decode_utf8_percent(raw_user, "username")?;
                validate_ssh_token(&decoded, "username")?;
                (Some(decoded), host_port)
            }
            None => (None, authority),
        };

        let (host, port) = parse_host_port(host_port)?;

        let socket = match raw_socket {
            None | Some("") => None,
            Some(path) => {
                let decoded = decode_utf8_percent(path, "socket path")?;
                let full = format!("/{decoded}");
                validate_remote_socket(&full)?;
                Some(full)
            }
        };

        Ok(Self {
            user,
            host,
            port,
            socket,
        })
    }
}

impl fmt::Display for SshAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ssh://")?;
        if let Some(user) = &self.user {
            f.write_str(user)?;
            f.write_str("@")?;
        }
        if self.host.contains(':') {
            write!(f, "[{}]", self.host)?;
        } else {
            f.write_str(&self.host)?;
        }
        if let Some(port) = self.port {
            write!(f, ":{port}")?;
        }
        if let Some(socket) = &self.socket {
            f.write_str(socket)?;
        }
        Ok(())
    }
}

impl Transport for SshAddress {
    fn ws_url(&self, route: &str) -> String {
        // The host is only used in the WebSocket handshake over SSH-forwarded Unix sockets.
        format!("ws://localhost{route}")
    }

    fn display_target(&self, _route: &str) -> String {
        self.to_string()
    }

    async fn open_socket(
        &self,
        request: WsRequest,
        timeout: Duration,
    ) -> std::result::Result<Socket, OpenFailure> {
        pool()
            .open(self, timeout, async |path| {
                connect_unix_websocket(request, &path).await
            })
            .await
    }
}

fn decode_utf8_percent(raw: &str, label: &str) -> Result<String> {
    let bytes = decode_percent(raw)?;
    String::from_utf8(bytes).map_err(|_| anyhow!("invalid UTF-8 in SSH {label}"))
}

fn validate_ssh_token(value: &str, label: &str) -> Result<()> {
    if value.is_empty() {
        bail!("the SSH server URL has an empty {label}");
    }
    if value.starts_with('-') {
        bail!("SSH {label} cannot start with '-'");
    }
    if value
        .chars()
        .any(|c| c.is_control() || c.is_ascii_whitespace())
    {
        bail!("invalid character in SSH {label}");
    }
    Ok(())
}

fn validate_remote_socket(path: &str) -> Result<()> {
    if !path.starts_with('/') {
        bail!("SSH socket path must be absolute");
    }
    if path.chars().any(|c| c == '\0' || c == '\r' || c == '\n') {
        bail!("invalid character in SSH socket path");
    }
    // OpenSSH `-L local_socket:remote_socket` splits on `:`.
    if path.contains(':') {
        bail!("SSH socket paths cannot contain ':'");
    }
    Ok(())
}

fn parse_host_port(host_port: &str) -> Result<(String, Option<u16>)> {
    if host_port.is_empty() {
        bail!("the SSH server URL has no host");
    }
    if let Some(after_open) = host_port.strip_prefix('[') {
        let Some((ipv6, tail)) = after_open.split_once(']') else {
            bail!("unclosed IPv6 bracket in SSH server URL");
        };
        if ipv6.is_empty()
            || ipv6.contains('[')
            || ipv6
                .chars()
                .any(|c| c.is_control() || c.is_ascii_whitespace())
        {
            bail!("invalid IPv6 host in SSH server URL");
        }
        let port = match tail {
            "" => None,
            rest => match rest.strip_prefix(':') {
                Some(port_str) => Some(parse_port(port_str)?),
                None => bail!("invalid authority in SSH server URL"),
            },
        };
        return Ok((ipv6.to_ascii_lowercase(), port));
    }

    if host_port.contains(']') {
        bail!("unexpected ']' in SSH server URL");
    }
    let (host, port) = match host_port.split_once(':') {
        Some((host, port_str)) => (host, Some(parse_port(port_str)?)),
        None => (host_port, None),
    };
    validate_ssh_token(host, "host")?;
    Ok((host.to_owned(), port))
}

fn parse_port(port_str: &str) -> Result<u16> {
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        bail!("invalid port in SSH server URL");
    }
    let port: u16 = port_str
        .parse()
        .map_err(|_| anyhow!("invalid port in SSH server URL"))?;
    if port == 0 {
        bail!("invalid port in SSH server URL");
    }
    Ok(port)
}

/// RAII guard installed in `main` so managed `ssh` tunnel processes and their
/// temporary socket directories are torn down when `zrex` exits.
pub struct ShutdownGuard;

impl Drop for ShutdownGuard {
    fn drop(&mut self) {
        shutdown();
    }
}

fn shutdown() {
    if let Some(pool) = GLOBAL_POOL.get() {
        pool.shutdown();
    }
}

fn pool() -> &'static SshPool {
    GLOBAL_POOL.get_or_init(|| SshPool::new(OsString::from("ssh")))
}

struct TunnelLease {
    id: u64,
    local_socket: PathBuf,
    stderr: StderrLog,
    reused: bool,
}

impl TunnelLease {
    fn last_stderr(&self) -> Option<String> {
        self.stderr.last_line()
    }
}

struct SshPool {
    ssh_bin: OsString,
    slots: Mutex<HashMap<SshAddress, Arc<AsyncMutex<Option<Tunnel>>>>>,
    shutting_down: AtomicBool,
    live_pids: Arc<Mutex<HashSet<u32>>>,
}

impl SshPool {
    fn new(ssh_bin: OsString) -> Self {
        Self {
            ssh_bin,
            slots: Mutex::new(HashMap::new()),
            shutting_down: AtomicBool::new(false),
            live_pids: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// Runs `connect` against the managed local Unix socket for `addr`,
    /// handling tunnel creation, timeout budgeting, stale-tunnel invalidation,
    /// and stderr error enrichment internally.
    pub(super) async fn open<T, F>(
        &self,
        addr: &SshAddress,
        timeout: Duration,
        connect: F,
    ) -> std::result::Result<T, OpenFailure>
    where
        F: AsyncFnOnce(PathBuf) -> Result<T>,
    {
        let deadline = Instant::now() + timeout;
        let lease = self
            .ensure_tunnel(addr, timeout)
            .await
            .map_err(OpenFailure::fatal)?;

        let remaining = deadline.saturating_duration_since(Instant::now());
        match with_timeout(remaining, connect(lease.local_socket.clone())).await {
            Ok(value) => Ok(value),
            Err(error) => {
                if lease.reused {
                    self.invalidate(addr, lease.id).await;
                }
                let error = match lease.last_stderr() {
                    Some(detail) => error.context(detail),
                    None => error,
                };
                Err(OpenFailure::retryable(error))
            }
        }
    }

    async fn ensure_tunnel(&self, addr: &SshAddress, timeout: Duration) -> Result<TunnelLease> {
        if self.shutting_down.load(Ordering::Acquire) {
            bail!("SSH pool is shutting down");
        }
        let slot = {
            let mut map = self.slots.lock().unwrap();
            if self.shutting_down.load(Ordering::Acquire) {
                bail!("SSH pool is shutting down");
            }
            Arc::clone(
                map.entry(addr.clone())
                    .or_insert_with(|| Arc::new(AsyncMutex::new(None))),
            )
        };

        let mut guard = slot.lock().await;
        if self.shutting_down.load(Ordering::Acquire) {
            bail!("SSH pool is shutting down");
        }
        if let Some(tunnel) = guard.as_mut() {
            if tunnel.is_alive() {
                return Ok(TunnelLease {
                    id: tunnel.id,
                    local_socket: tunnel.local_socket.clone(),
                    stderr: tunnel.stderr.clone(),
                    reused: true,
                });
            }
            *guard = None;
        }

        let tunnel = start_tunnel(
            &self.ssh_bin,
            addr,
            timeout,
            &self.shutting_down,
            &self.live_pids,
        )
        .await?;
        let lease = TunnelLease {
            id: tunnel.id,
            local_socket: tunnel.local_socket.clone(),
            stderr: tunnel.stderr.clone(),
            reused: false,
        };
        *guard = Some(tunnel);
        Ok(lease)
    }

    async fn invalidate(&self, addr: &SshAddress, tunnel_id: u64) {
        let slot = {
            let map = self.slots.lock().unwrap();
            map.get(addr).cloned()
        };
        if let Some(slot) = slot {
            let mut guard = slot.lock().await;
            if guard.as_ref().is_some_and(|tunnel| tunnel.id == tunnel_id) {
                *guard = None;
            }
        }
    }

    fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        let slots: Vec<_> = {
            let mut map = self.slots.lock().unwrap();
            map.drain().map(|(_, slot)| slot).collect()
        };
        for slot in slots {
            if let Ok(mut guard) = slot.try_lock()
                && let Some(tunnel) = guard.take()
            {
                drop(tunnel);
            }
        }
        let pids: Vec<u32> = self.live_pids.lock().unwrap().drain().collect();
        #[cfg(unix)]
        for pid in pids {
            if let Ok(pid) = libc::pid_t::try_from(pid)
                && pid > 0
            {
                // SAFETY: `pid` was spawned by this process and has not been reaped yet.
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    }
}

struct LivePidGuard {
    pid: Option<u32>,
    live_pids: Arc<Mutex<HashSet<u32>>>,
}

impl LivePidGuard {
    fn register(
        child: &mut Child,
        shutting_down: &AtomicBool,
        live_pids: &Arc<Mutex<HashSet<u32>>>,
    ) -> Result<Self> {
        let pid = child.id();
        if let Some(pid) = pid {
            live_pids.lock().unwrap().insert(pid);
        }
        let guard = Self {
            pid,
            live_pids: Arc::clone(live_pids),
        };
        if shutting_down.load(Ordering::SeqCst) {
            let _ = child.start_kill();
            let _ = child.try_wait();
            bail!("SSH pool is shutting down");
        }
        Ok(guard)
    }

    fn disarm(&mut self) -> Option<u32> {
        self.pid.take()
    }
}

impl Drop for LivePidGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.pid.take() {
            self.live_pids.lock().unwrap().remove(&pid);
        }
    }
}

struct Tunnel {
    id: u64,
    // Declare `child` before `_temp_dir` so Drop kills ssh before deleting the
    // socket directory.
    child: Child,
    pid: Option<u32>,
    live_pids: Arc<Mutex<HashSet<u32>>>,
    local_socket: PathBuf,
    stderr: StderrLog,
    _temp_dir: TempDir,
}

impl Tunnel {
    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
            && self
                .local_socket
                .metadata()
                .is_ok_and(|meta| meta.file_type().is_socket())
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
        let _ = self.child.try_wait();
        if let Some(pid) = self.pid.take() {
            self.live_pids.lock().unwrap().remove(&pid);
        }
    }
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn create() -> Result<Self> {
        // Use `/tmp` when available so Unix socket paths stay well below
        // macOS's 104-byte `sun_path` limit even when `$TMPDIR` is long.
        let base = if Path::new("/tmp").is_dir() {
            PathBuf::from("/tmp")
        } else {
            env::temp_dir()
        };
        let pid = std::process::id();
        for _ in 0..16 {
            let suffix = crate::rex::random_hex(4);
            let path = base.join(format!("zrex-{pid}-{suffix}"));
            let mut builder = fs::DirBuilder::new();
            builder.mode(0o700);
            match builder.create(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!("could not create SSH socket dir {}", path.display())
                    });
                }
            }
        }
        bail!(
            "could not create unique SSH socket dir in {}",
            base.display()
        )
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[derive(Clone, Default)]
struct StderrLog {
    lines: Arc<Mutex<VecDeque<String>>>,
    // Signalled once the reader task stops, at EOF or a read error.
    finished: Arc<Notify>,
}

impl StderrLog {
    fn attach(&self, stderr: tokio::process::ChildStderr) {
        self.attach_reader(stderr);
    }

    fn attach_reader<R: tokio::io::AsyncRead + Unpin + Send + 'static>(&self, stderr: R) {
        let lines = Arc::clone(&self.lines);
        let finished = Arc::clone(&self.finished);
        tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            let mut buf = Vec::with_capacity(MAX_STDERR_LINE_BYTES);
            let mut discarding = false;
            loop {
                let chunk = match reader.fill_buf().await {
                    Ok([]) | Err(_) => {
                        push_stderr_line(&lines, &mut buf);
                        break;
                    }
                    Ok(chunk) => chunk,
                };
                let (slice, saw_newline) = match chunk.iter().position(|&b| b == b'\n') {
                    Some(idx) => (&chunk[..=idx], true),
                    None => (chunk, false),
                };
                let consume_len = slice.len();
                if !discarding {
                    let payload = if saw_newline {
                        &slice[..slice.len() - 1]
                    } else {
                        slice
                    };
                    let remaining = MAX_STDERR_LINE_BYTES.saturating_sub(buf.len());
                    if payload.len() <= remaining {
                        buf.extend_from_slice(payload);
                    } else {
                        buf.extend_from_slice(&payload[..remaining]);
                        discarding = true;
                    }
                }
                reader.consume(consume_len);
                if saw_newline {
                    push_stderr_line(&lines, &mut buf);
                    discarding = false;
                }
            }
            finished.notify_one();
        });
    }

    /// Waits up to `within` for the reader task to stop, so the last line is
    /// available. At most one call returns early: a call that times out leaves the
    /// signal for the next one.
    async fn wait_finished(&self, within: Duration) {
        let _ = tokio::time::timeout(within, self.finished.notified()).await;
    }

    fn last_line(&self) -> Option<String> {
        self.lines.lock().unwrap().back().cloned()
    }
}

fn push_stderr_line(lines: &Mutex<VecDeque<String>>, buf: &mut Vec<u8>) {
    if buf.is_empty() {
        return;
    }
    let decoded = String::from_utf8_lossy(buf);
    let trimmed = decoded.trim();
    if !trimmed.is_empty() {
        let clipped = if trimmed.len() > MAX_STDERR_LINE_BYTES {
            let mut end = MAX_STDERR_LINE_BYTES;
            while !trimmed.is_char_boundary(end) {
                end -= 1;
            }
            &trimmed[..end]
        } else {
            trimmed
        };
        let mut queue = lines.lock().unwrap();
        if queue.len() >= MAX_STDERR_LINES {
            queue.pop_front();
        }
        queue.push_back(clipped.to_owned());
    }
    buf.clear();
}

/// Spawns ssh, retrying briefly while the kernel reports the binary as busy.
///
/// Linux answers ETXTBSY when a child forked while the binary was open for writing:
/// the duplicated descriptor keeps the file busy until that child execs. Tests hit
/// this when a sibling fork still holds the freshly written fake ssh script.
async fn spawn_ssh(cmd: &mut Command) -> std::io::Result<Child> {
    for _ in 0..TEXT_BUSY_RETRIES {
        match cmd.spawn() {
            Err(error) if is_text_busy(&error) => sleep(TEXT_BUSY_RETRY_INTERVAL).await,
            result => return result,
        }
    }
    cmd.spawn()
}

/// Runs ssh to completion, retrying briefly while the kernel reports it as busy.
async fn ssh_output(cmd: &mut Command) -> std::io::Result<Output> {
    spawn_ssh(cmd).await?.wait_with_output().await
}

fn is_text_busy(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::ExecutableFileBusy
}

async fn start_tunnel(
    ssh_bin: &OsStr,
    addr: &SshAddress,
    timeout: Duration,
    shutting_down: &AtomicBool,
    live_pids: &Arc<Mutex<HashSet<u32>>>,
) -> Result<Tunnel> {
    let id = NEXT_TUNNEL_ID.fetch_add(1, Ordering::Relaxed);
    let temp_dir = TempDir::create()?;
    let deadline = Instant::now() + timeout;

    match &addr.socket {
        Some(remote_socket) => {
            start_direct_tunnel(
                ssh_bin,
                addr,
                remote_socket,
                id,
                temp_dir,
                deadline,
                timeout,
                shutting_down,
                live_pids,
            )
            .await
        }
        None => {
            start_discovered_tunnel(
                ssh_bin,
                addr,
                id,
                temp_dir,
                deadline,
                timeout,
                shutting_down,
                live_pids,
            )
            .await
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn start_direct_tunnel(
    ssh_bin: &OsStr,
    addr: &SshAddress,
    remote_socket: &str,
    id: u64,
    temp_dir: TempDir,
    deadline: Instant,
    timeout: Duration,
    shutting_down: &AtomicBool,
    live_pids: &Arc<Mutex<HashSet<u32>>>,
) -> Result<Tunnel> {
    let local_socket = temp_dir.path().join("s.sock");
    let mut cmd = Command::new(ssh_bin);
    cmd.arg("-N")
        .arg("-T")
        .args(["-o", "ControlMaster=no"])
        .args(["-o", "ControlPath=none"]);
    append_common_ssh_args(&mut cmd, addr, timeout);
    cmd.arg("-L")
        .arg(format_forward_spec(&local_socket, remote_socket))
        .arg("--")
        .arg(&addr.host)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = spawn_ssh(&mut cmd)
        .await
        .with_context(|| format!("could not run `{}`", ssh_bin.to_string_lossy()))?;
    let mut pid_guard = LivePidGuard::register(&mut child, shutting_down, live_pids)?;
    let stderr = StderrLog::default();
    if let Some(pipe) = child.stderr.take() {
        stderr.attach(pipe);
    }

    wait_for_socket(&mut child, &local_socket, &stderr, deadline, timeout).await?;
    Ok(Tunnel {
        id,
        child,
        pid: pid_guard.disarm(),
        live_pids: Arc::clone(live_pids),
        local_socket,
        stderr,
        _temp_dir: temp_dir,
    })
}

#[allow(clippy::too_many_arguments)]
async fn start_discovered_tunnel(
    ssh_bin: &OsStr,
    addr: &SshAddress,
    id: u64,
    temp_dir: TempDir,
    deadline: Instant,
    timeout: Duration,
    shutting_down: &AtomicBool,
    live_pids: &Arc<Mutex<HashSet<u32>>>,
) -> Result<Tunnel> {
    let ctl_socket = temp_dir.path().join("c.sock");
    let local_socket = temp_dir.path().join("s.sock");

    let mut master_cmd = Command::new(ssh_bin);
    master_cmd
        .arg("-N")
        .arg("-T")
        .arg("-M")
        .arg("-S")
        .arg(&ctl_socket)
        .args(["-o", "ClearAllForwardings=yes"]);
    append_common_ssh_args(&mut master_cmd, addr, timeout);
    master_cmd
        .arg("--")
        .arg(&addr.host)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = spawn_ssh(&mut master_cmd)
        .await
        .with_context(|| format!("could not run `{}`", ssh_bin.to_string_lossy()))?;
    let mut pid_guard = LivePidGuard::register(&mut child, shutting_down, live_pids)?;
    let stderr = StderrLog::default();
    if let Some(pipe) = child.stderr.take() {
        stderr.attach(pipe);
    }

    wait_for_socket(&mut child, &ctl_socket, &stderr, deadline, timeout).await?;

    let remote_socket =
        discover_remote_socket(ssh_bin, addr, &ctl_socket, &stderr, deadline, timeout).await?;

    let mut forward_cmd = Command::new(ssh_bin);
    forward_cmd
        .arg("-S")
        .arg(&ctl_socket)
        .args(["-o", "ControlMaster=no"])
        .args(["-o", "BatchMode=yes"])
        .args(["-O", "forward"])
        .arg("-L")
        .arg(format_forward_spec(&local_socket, &remote_socket));
    append_target_args(&mut forward_cmd, addr);
    forward_cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let output = timeout_at(deadline, ssh_output(&mut forward_cmd))
        .await
        .map_err(|_| {
            anyhow!(
                "SSH tunnel setup timed out after {}",
                format_timeout(timeout)
            )
        })?
        .with_context(|| format!("could not run `{}`", ssh_bin.to_string_lossy()))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        if detail.is_empty() {
            bail!("SSH socket forwarding failed ({})", output.status);
        }
        bail!("SSH socket forwarding failed: {detail}");
    }

    wait_for_socket(&mut child, &local_socket, &stderr, deadline, timeout).await?;

    Ok(Tunnel {
        id,
        child,
        pid: pid_guard.disarm(),
        live_pids: Arc::clone(live_pids),
        local_socket,
        stderr,
        _temp_dir: temp_dir,
    })
}

async fn discover_remote_socket(
    ssh_bin: &OsStr,
    addr: &SshAddress,
    ctl_socket: &Path,
    master_stderr: &StderrLog,
    deadline: Instant,
    timeout: Duration,
) -> Result<String> {
    let mut probe_cmd = Command::new(ssh_bin);
    probe_cmd
        .arg("-S")
        .arg(ctl_socket)
        .args(["-o", "ControlMaster=no"])
        .args(["-o", "BatchMode=yes"])
        .arg("-T");
    append_target_args(&mut probe_cmd, addr);
    probe_cmd
        .arg(REMOTE_DISCOVERY_CMD)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let output = timeout_at(deadline, ssh_output(&mut probe_cmd))
        .await
        .map_err(|_| {
            anyhow!(
                "remote Rex socket discovery timed out after {}",
                format_timeout(timeout)
            )
        })?
        .with_context(|| format!("could not run `{}`", ssh_bin.to_string_lossy()))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    if let Some(socket) = parse_discovery_output(&stdout) {
        validate_remote_socket(&socket)?;
        return Ok(socket);
    }

    let probe_stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    let detail = if !probe_stderr.is_empty() {
        probe_stderr
    } else {
        master_stderr.last_line().unwrap_or_default()
    };
    if detail.is_empty() {
        bail!(
            "no Rex server socket found on {}; start a Rex server there or specify ssh://.../path/to/server.sock",
            addr.host
        );
    }
    bail!("no Rex server socket found on {}: {detail}", addr.host);
}

fn append_common_ssh_args(cmd: &mut Command, addr: &SshAddress, timeout: Duration) {
    let connect_secs = timeout.as_secs().max(1);
    cmd.args(["-o", "ControlPersist=no"])
        .args(["-o", "ExitOnForwardFailure=yes"])
        .args(["-o", "ForwardAgent=no"])
        .args(["-o", "ForwardX11=no"])
        .args(["-o", "BatchMode=yes"])
        .args(["-o", "ServerAliveInterval=15"])
        .args(["-o", "ServerAliveCountMax=3"])
        .args(["-o", "StreamLocalBindUnlink=yes"])
        .args(["-o", &format!("ConnectTimeout={connect_secs}")]);
    if let Some(port) = addr.port {
        cmd.arg("-p").arg(port.to_string());
    }
    if let Some(user) = &addr.user {
        cmd.arg("-l").arg(user);
    }
}

fn append_target_args(cmd: &mut Command, addr: &SshAddress) {
    if let Some(port) = addr.port {
        cmd.arg("-p").arg(port.to_string());
    }
    if let Some(user) = &addr.user {
        cmd.arg("-l").arg(user);
    }
    cmd.arg("--").arg(&addr.host);
}

fn format_forward_spec(local_socket: &Path, remote_socket: &str) -> OsString {
    let mut spec = OsString::from(local_socket.as_os_str());
    spec.push(":");
    spec.push(remote_socket);
    spec
}

async fn wait_for_socket(
    child: &mut Child,
    socket_path: &Path,
    stderr: &StderrLog,
    deadline: Instant,
    timeout: Duration,
) -> Result<()> {
    loop {
        if socket_path
            .metadata()
            .is_ok_and(|meta| meta.file_type().is_socket())
        {
            return Ok(());
        }
        if let Some(status) = child.try_wait()? {
            // The pipe closes when the child exits, so wait for the reader task to
            // record the last line before reporting the failure.
            stderr.wait_finished(STDERR_DRAIN_TIME).await;
            if let Some(detail) = stderr.last_line() {
                bail!("ssh exited ({status}): {detail}");
            }
            bail!("ssh exited ({status}) before the tunnel was ready");
        }
        let now = Instant::now();
        if now >= deadline {
            if let Some(detail) = stderr.last_line() {
                bail!(
                    "SSH tunnel was not ready within {}: {detail}",
                    format_timeout(timeout)
                );
            }
            bail!(
                "SSH tunnel was not ready within {}",
                format_timeout(timeout)
            );
        }
        sleep(POLL_INTERVAL.min(deadline - now)).await;
    }
}

fn parse_discovery_output(stdout: &str) -> Option<String> {
    let mut in_json = false;
    let mut json_buf = String::new();
    let mut fallback_socket = None;

    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed == "JSON_BEGIN" {
            in_json = true;
            json_buf.clear();
            continue;
        }
        if trimmed == "JSON_END" {
            in_json = false;
            if let Ok(value) = serde_json::from_str::<Value>(&json_buf)
                && let Some(socket) = extract_unix_socket_from_json(&value)
            {
                return Some(socket);
            }
            continue;
        }
        if in_json {
            json_buf.push_str(line);
            json_buf.push('\n');
            continue;
        }
        if fallback_socket.is_none()
            && let Some(path) = line.strip_prefix("SOCK:")
        {
            let path = path.trim();
            if path.starts_with('/') {
                fallback_socket = Some(path.to_owned());
            }
        }
    }

    fallback_socket
}

fn extract_unix_socket_from_json(value: &Value) -> Option<String> {
    let obj = value.as_object()?;
    for key in [
        "socket",
        "socket_path",
        "unix_socket",
        "endpoint",
        "listen",
        "address",
    ] {
        if let Some(text) = obj.get(key).and_then(Value::as_str)
            && let Some(path) = parse_unix_endpoint_str(text)
        {
            return Some(path);
        }
    }
    if let Some(listeners) = obj.get("listeners").and_then(Value::as_array) {
        for listener in listeners {
            if let Some(text) = listener.as_str()
                && let Some(path) = parse_unix_endpoint_str(text)
            {
                return Some(path);
            }
            if let Some(lobj) = listener.as_object() {
                for key in ["address", "endpoint", "path", "socket"] {
                    if let Some(text) = lobj.get(key).and_then(Value::as_str)
                        && let Some(path) = parse_unix_endpoint_str(text)
                    {
                        return Some(path);
                    }
                }
                if let Some(addresses) = lobj.get("addresses").and_then(Value::as_array) {
                    for addr in addresses {
                        if let Some(text) = addr.as_str()
                            && let Some(path) = parse_unix_endpoint_str(text)
                        {
                            return Some(path);
                        }
                    }
                }
            }
        }
    }
    None
}

fn parse_unix_endpoint_str(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if let Some(rest) = trimmed.strip_prefix("unix://") {
        let decoded = decode_utf8_percent(rest, "socket path").ok()?;
        return decoded.starts_with('/').then_some(decoded);
    }
    if trimmed.starts_with('/') && trimmed.ends_with(".sock") {
        return Some(trimmed.to_owned());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_formats_ssh_addresses() {
        assert_eq!(
            SshAddress::parse_rest("build.example.com").unwrap(),
            SshAddress {
                user: None,
                host: "build.example.com".to_owned(),
                port: None,
                socket: None,
            }
        );
        assert_eq!(
            SshAddress::parse_rest("build.example.com/").unwrap(),
            SshAddress {
                user: None,
                host: "build.example.com".to_owned(),
                port: None,
                socket: None,
            }
        );
        assert_eq!(
            SshAddress::parse_rest("alice@build.example.com:2222/run/rex/server.sock").unwrap(),
            SshAddress {
                user: Some("alice".to_owned()),
                host: "build.example.com".to_owned(),
                port: Some(2222),
                socket: Some("/run/rex/server.sock".to_owned()),
            }
        );
        // Percent-encoded username and socket path with spaces.
        let mac = SshAddress::parse_rest(
            "foo%2Bbar@studio.local/Users/foo/Library/Application%20Support/rex/server.sock",
        )
        .unwrap();
        assert_eq!(mac.user.as_deref(), Some("foo+bar"));
        assert_eq!(
            mac.socket.as_deref(),
            Some("/Users/foo/Library/Application Support/rex/server.sock")
        );
        // Literal spaces in socket path are accepted too.
        let mac_literal = SshAddress::parse_rest(
            "studio.local/Users/foo/Library/Application Support/rex/server.sock",
        )
        .unwrap();
        assert_eq!(
            mac_literal.socket.as_deref(),
            Some("/Users/foo/Library/Application Support/rex/server.sock")
        );
        // Bracketed IPv6 host with port and socket.
        let ipv6 = SshAddress::parse_rest("alice@[2001:DB8::1]:2222/run/rex/server.sock").unwrap();
        assert_eq!(ipv6.user.as_deref(), Some("alice"));
        assert_eq!(ipv6.host, "2001:db8::1");
        assert_eq!(ipv6.port, Some(2222));
        assert_eq!(ipv6.socket.as_deref(), Some("/run/rex/server.sock"));
        assert_eq!(
            ipv6.to_string(),
            "ssh://alice@[2001:db8::1]:2222/run/rex/server.sock"
        );
    }

    #[test]
    fn rejects_malformed_ssh_addresses() {
        for bad in [
            "",
            "/",
            "/run/rex/server.sock",
            "@host",
            "user@",
            "user@:22",
            "host:",
            "host:0",
            "host:99999",
            "host:abc",
            "[::1",
            "[::1]extra",
            "::1",
            "-oProxyCommand=evil",
            "-user@host",
            "bad host",
            "host/tmp/bad:sock",
            "host/tmp/bad%2.sock",
        ] {
            assert!(
                SshAddress::parse_rest(bad).is_err(),
                "expected ssh://{bad} to fail"
            );
        }
    }

    #[test]
    fn parses_remote_discovery_json_and_socket_fallbacks() {
        let json_listeners = "\
JSON_BEGIN
{\"listeners\":[{\"kind\":\"unix\",\"addresses\":[\"unix:///run/user/1000/rex/server.sock\"]}]}
JSON_END
SOCK:/run/rex/server.sock
";
        assert_eq!(
            parse_discovery_output(json_listeners).as_deref(),
            Some("/run/user/1000/rex/server.sock")
        );

        let json_percent = "\
JSON_BEGIN
{\"socket\":\"unix:///Users/alice/Library/Application%20Support/rex/server.sock\"}
JSON_END
";
        assert_eq!(
            parse_discovery_output(json_percent).as_deref(),
            Some("/Users/alice/Library/Application Support/rex/server.sock")
        );

        let sock_only = "SOCK:/var/run/rex/server.sock\n";
        assert_eq!(
            parse_discovery_output(sock_only).as_deref(),
            Some("/var/run/rex/server.sock")
        );

        assert_eq!(parse_discovery_output(""), None);
    }

    fn write_executable_script(name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let id = NEXT_TUNNEL_ID.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!("zrex-test-{name}-{}-{id}.sh", std::process::id()));
        fs::write(&path, body).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        path
    }

    #[tokio::test]
    async fn direct_ssh_tunnel_forwards_reuses_and_cleans_up() {
        let id = NEXT_TUNNEL_ID.fetch_add(1, Ordering::Relaxed);
        let target_sock =
            env::temp_dir().join(format!("zrex-ssh-target-{}-{id}.sock", std::process::id()));
        let count_file =
            env::temp_dir().join(format!("zrex-ssh-count-{}-{id}.txt", std::process::id()));
        let args_file =
            env::temp_dir().join(format!("zrex-ssh-args-{}-{id}.txt", std::process::id()));
        let _ = fs::remove_file(&target_sock);
        let _ = fs::remove_file(&count_file);
        let _ = fs::remove_file(&args_file);

        let listener = tokio::net::UnixListener::bind(&target_sock).unwrap();

        let script = format!(
            "#!/bin/sh\n\
             printf 'x\\n' >> '{}'\n\
             printf '%s\\n' \"$@\" > '{}'\n\
             local_sock=''\n\
             while [ $# -gt 0 ]; do\n\
               if [ \"$1\" = '-L' ]; then\n\
                 shift\n\
                 local_sock=${{1%%:*}}\n\
               fi\n\
               shift\n\
             done\n\
             ln -s '{}' \"$local_sock\"\n\
             exec sleep 30\n",
            count_file.display(),
            args_file.display(),
            target_sock.display(),
        );
        let fake_ssh = write_executable_script("direct", &script);

        let pool = SshPool::new(fake_ssh.clone().into_os_string());
        let addr =
            SshAddress::parse_rest("alice@build.example.com:2222/run/rex/server.sock").unwrap();

        let lease1 = pool
            .ensure_tunnel(&addr, Duration::from_secs(5))
            .await
            .unwrap();
        assert!(!lease1.reused);
        let tunnel_dir = lease1.local_socket.parent().unwrap().to_path_buf();

        // Connecting through the forwarded socket reaches the backing listener.
        let accept = tokio::spawn(async move { listener.accept().await.unwrap() });
        let _client = tokio::net::UnixStream::connect(&lease1.local_socket)
            .await
            .unwrap();
        accept.await.unwrap();

        // Second request reuses the live tunnel without spawning ssh again.
        let lease2 = pool
            .ensure_tunnel(&addr, Duration::from_secs(5))
            .await
            .unwrap();
        assert!(lease2.reused);
        assert_eq!(lease1.id, lease2.id);
        assert_eq!(lease1.local_socket, lease2.local_socket);
        assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 1);

        let recorded_args = fs::read_to_string(&args_file).unwrap();
        assert!(recorded_args.contains("ControlMaster=no"));
        assert!(recorded_args.contains("ControlPath=none"));
        assert!(recorded_args.contains("-p\n2222\n"));
        assert!(recorded_args.contains("-l\nalice\n"));
        assert!(recorded_args.contains(":/run/rex/server.sock"));
        assert!(recorded_args.contains("--\nbuild.example.com"));

        // Invalidating forces a fresh tunnel on the next call.
        pool.invalidate(&addr, lease1.id).await;
        let lease3 = pool
            .ensure_tunnel(&addr, Duration::from_secs(5))
            .await
            .unwrap();
        assert!(!lease3.reused);
        assert_ne!(lease3.id, lease1.id);
        assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 2);
        let tunnel_dir3 = lease3.local_socket.parent().unwrap().to_path_buf();

        pool.shutdown();
        assert!(!tunnel_dir.exists());
        assert!(!tunnel_dir3.exists());

        let _ = fs::remove_file(&fake_ssh);
        let _ = fs::remove_file(&target_sock);
        let _ = fs::remove_file(&count_file);
        let _ = fs::remove_file(&args_file);
    }

    #[tokio::test]
    async fn discovered_ssh_tunnel_uses_control_master_and_forwards_discovered_socket() {
        let id = NEXT_TUNNEL_ID.fetch_add(1, Ordering::Relaxed);
        let target_sock =
            env::temp_dir().join(format!("zrex-ssh-disc-{}-{id}.sock", std::process::id()));
        let forward_spec_file =
            env::temp_dir().join(format!("zrex-ssh-fwd-{}-{id}.txt", std::process::id()));
        let _ = fs::remove_file(&target_sock);
        let _ = fs::remove_file(&forward_spec_file);

        let listener = tokio::net::UnixListener::bind(&target_sock).unwrap();

        let script = format!(
            "#!/bin/sh\n\
             is_master=0\n\
             is_forward=0\n\
             ctl=''\n\
             fwd=''\n\
             while [ $# -gt 0 ]; do\n\
               case \"$1\" in\n\
                 -M) is_master=1 ;;\n\
                 -S) shift; ctl=\"$1\" ;;\n\
                 -O) shift; [ \"$1\" = 'forward' ] && is_forward=1 ;;\n\
                 -L) shift; fwd=\"$1\" ;;\n\
               esac\n\
               shift\n\
             done\n\
             if [ \"$is_master\" = '1' ]; then\n\
               ln -s '{}' \"$ctl\"\n\
               exec sleep 30\n\
             elif [ \"$is_forward\" = '1' ]; then\n\
               printf '%s' \"$fwd\" > '{}'\n\
               local_sock=${{fwd%%:*}}\n\
               ln -s '{}' \"$local_sock\"\n\
               exit 0\n\
             else\n\
               printf 'JSON_BEGIN\\n{{\"listeners\":[{{\"addresses\":[\"unix:///Users/alice/Library/Application%%20Support/rex/server.sock\"]}}]}}\\nJSON_END\\n'\n\
               exit 0\n\
             fi\n",
            target_sock.display(),
            forward_spec_file.display(),
            target_sock.display(),
        );
        let fake_ssh = write_executable_script("discover", &script);

        let pool = SshPool::new(fake_ssh.clone().into_os_string());
        let addr = SshAddress::parse_rest("alice@mac.local").unwrap();

        let lease = pool
            .ensure_tunnel(&addr, Duration::from_secs(5))
            .await
            .unwrap();
        assert!(!lease.reused);
        let tunnel_dir = lease.local_socket.parent().unwrap().to_path_buf();

        let fwd_spec = fs::read_to_string(&forward_spec_file).unwrap();
        assert!(
            fwd_spec.ends_with(":/Users/alice/Library/Application Support/rex/server.sock"),
            "unexpected forward spec: {fwd_spec}"
        );

        let accept = tokio::spawn(async move { listener.accept().await.unwrap() });
        let _client = tokio::net::UnixStream::connect(&lease.local_socket)
            .await
            .unwrap();
        accept.await.unwrap();

        pool.shutdown();
        assert!(!tunnel_dir.exists());

        let _ = fs::remove_file(&fake_ssh);
        let _ = fs::remove_file(&target_sock);
        let _ = fs::remove_file(&forward_spec_file);
    }

    #[tokio::test]
    async fn ssh_tunnel_surfaces_stderr_when_ssh_exits_early() {
        let script = "#!/bin/sh\necho 'Permission denied (publickey).' >&2\nexit 255\n";
        let fake_ssh = write_executable_script("fail", script);

        let pool = SshPool::new(fake_ssh.clone().into_os_string());
        let addr = SshAddress::parse_rest("alice@denied.example/run/rex/server.sock").unwrap();

        let err = pool
            .ensure_tunnel(&addr, Duration::from_secs(5))
            .await
            .err()
            .expect("expected SSH tunnel failure");
        let text = format!("{err:#}");
        assert!(
            text.contains("Permission denied (publickey)."),
            "expected stderr in error, got: {text}"
        );

        let _ = fs::remove_file(&fake_ssh);
    }

    #[tokio::test]
    async fn stderr_log_bounds_long_lines_and_keeps_subsequent_line() {
        let log = StderrLog::default();
        let (mut writer, reader) = tokio::io::duplex(4096);
        log.attach_reader(reader);

        let write_task = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let long = vec![b'x'; 70 * 1024];
            writer.write_all(&long).await.unwrap();
            writer.write_all(b"\nshort final error\n").await.unwrap();
            writer.shutdown().await.unwrap();
        });

        write_task.await.unwrap();
        log.wait_finished(Duration::from_secs(2)).await;

        let lines: Vec<String> = log.lines.lock().unwrap().iter().cloned().collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].len(), MAX_STDERR_LINE_BYTES);
        assert_eq!(lines[1], "short final error");
    }
}
