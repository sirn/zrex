use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use futures_util::future::join_all;
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, Semaphore, mpsc, oneshot};
use tokio::task::{JoinHandle, JoinSet};

use crate::forward::spec::{
    Direction, Endpoint, ForwardSpec, expand_local_unix_path, format_host_port, tunnel_label,
};
use crate::rex::bytes::{self, BytesStream, relay_io};
use crate::rex::control::{Control, Events, PendingCall, parse_data_ticket};
use crate::rex::proto::{self, ApiError};
use crate::rex::{BlockRef, CONNECT_TIME, ServerAddress, random_conn_ref};
use crate::session::{self, BlockRecord, ClientRecord, TunnelFlavor, TunnelInfo};

const TUNNEL_CREATOR: &str = "com.superlogical.tunnel";
const FLAVOR_DIAL: &str = "com.superlogical.tunnel.dial";
const FLAVOR_LISTEN: &str = "com.superlogical.tunnel.listen";
const RETRY_FIRST: Duration = Duration::from_millis(250);
const RETRY_MAX: Duration = Duration::from_secs(5);
const STOP_TIMEOUT: Duration = Duration::from_secs(2);
const CANCEL_REASON: &str = "data provider canceled";
const MAX_PENDING_DIALS: usize = 128;
const MAX_CONCURRENT_RELAYS: usize = 256;
const CMD_QUEUE_CAPACITY: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForwardState {
    Active,
    Away,
    Orphaned,
}

impl ForwardState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Away => "away",
            Self::Orphaned => "orphaned",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardEntry {
    pub server: Option<String>,
    pub session_id: String,
    pub session_label: String,
    pub block_id: String,
    pub state: ForwardState,
    pub flavor: TunnelFlavor,
    pub ssh_agent: bool,
    pub client: Option<String>,
    pub listen: Option<String>,
    pub connect: Option<String>,
    pub connections: u64,
    pub owned_locally: bool,
}

impl ForwardEntry {
    pub fn direction(&self) -> &'static str {
        if self.flavor.is_dial() {
            "client -> server"
        } else {
            "server -> client"
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartedForward {
    pub block_id: String,
    pub bound_listen: String,
    pub connect_display: String,
    pub direction: Direction,
    pub ssh_agent: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForwardRequest {
    Spec(ForwardSpec),
    /// Local forward that tries `listen.port` first and falls back to an
    /// ephemeral port (`0`) if that local port is in use or requires privilege.
    LocalPreferPort(ForwardSpec),
    SshAgent {
        socket_path: PathBuf,
    },
}

pub async fn list_server_forwards(
    ctrl: &mut Control,
    server_name: Option<&str>,
    session_filter: Option<&str>,
) -> Result<Vec<ForwardEntry>> {
    let sessions = match session::list_all(ctrl).await {
        Ok(sessions) => sessions,
        Err(err)
            if err
                .downcast_ref::<ApiError>()
                .is_some_and(ApiError::is_method_not_found) =>
        {
            session::list(ctrl).await?
        }
        Err(err) => return Err(err),
    };
    list_server_forwards_for_sessions(ctrl, &sessions, server_name, session_filter).await
}

pub async fn list_server_forwards_for_sessions(
    ctrl: &mut Control,
    sessions: &[Value],
    server_name: Option<&str>,
    session_filter: Option<&str>,
) -> Result<Vec<ForwardEntry>> {
    let mut pending_blocks = Vec::new();
    for s in sessions {
        if let Some(filter) = session_filter
            && !session::matches(s, filter)
        {
            continue;
        }
        let session_id = session::id_of(s);
        let session_label = session::label_of(s).to_owned();
        let call = session::start_list_blocks(ctrl, &session_id)?;
        pending_blocks.push((session_id, session_label, call));
    }

    let resolved_blocks = join_all(pending_blocks.into_iter().map(
        |(session_id, session_label, call)| async move {
            let reply = call.finish().await?;
            let blocks: Vec<BlockRecord> = session::parse_block_records(&reply)
                .into_iter()
                .filter(|block| block.creator_name.as_deref() == Some(TUNNEL_CREATOR))
                .collect();
            Ok::<_, anyhow::Error>((session_id, session_label, blocks))
        },
    ))
    .await;

    let mut session_blocks = Vec::new();
    for item in resolved_blocks {
        let (session_id, session_label, blocks) = item?;
        if !blocks.is_empty() {
            session_blocks.push((session_id, session_label, blocks));
        }
    }

    finish_server_forwards_from_blocks(ctrl, server_name, session_blocks).await
}

pub(crate) async fn finish_server_forwards_from_blocks(
    ctrl: &mut Control,
    server_name: Option<&str>,
    session_blocks: Vec<(String, String, Vec<BlockRecord>)>,
) -> Result<Vec<ForwardEntry>> {
    let mut pending_clients = Vec::new();
    let mut pending_infos = Vec::new();
    let mut filtered_sessions = Vec::new();

    for (session_id, session_label, blocks) in session_blocks {
        let tunnel_blocks: Vec<BlockRecord> = blocks
            .into_iter()
            .filter(|block| block.creator_name.as_deref() == Some(TUNNEL_CREATOR))
            .collect();
        if tunnel_blocks.is_empty() {
            continue;
        }
        let clients_call = session::start_list_clients(ctrl, &session_id)?;
        pending_clients.push((session_id.clone(), clients_call));
        let mut info_indices = Vec::with_capacity(tunnel_blocks.len());
        for block in &tunnel_blocks {
            let call =
                session::start_tunnel_info(ctrl, BlockRef::new(&session_id, &block.block_id))?;
            info_indices.push(pending_infos.len());
            pending_infos.push(call);
        }
        filtered_sessions.push((session_id, session_label, tunnel_blocks, info_indices));
    }

    if filtered_sessions.is_empty() {
        return Ok(Vec::new());
    }

    let (client_results, info_results) = tokio::join!(
        join_all(
            pending_clients
                .into_iter()
                .map(|(session_id, call)| async move {
                    let reply = call.finish().await?;
                    Ok::<_, anyhow::Error>((session_id, session::parse_client_records(&reply)))
                })
        ),
        join_all(pending_infos.into_iter().map(|call| async move {
            match call.finish().await {
                Ok(reply) => Ok(Some(session::parse_tunnel_info(&reply)?)),
                Err(err)
                    if err
                        .downcast_ref::<ApiError>()
                        .is_some_and(ApiError::is_missing_target) =>
                {
                    Ok(None)
                }
                Err(err) => Err(err),
            }
        })),
    );

    let mut clients_by_session: HashMap<String, Vec<ClientRecord>> = HashMap::new();
    for res in client_results {
        let (session_id, records) = res?;
        clients_by_session.insert(session_id, records);
    }

    let mut infos: Vec<Option<TunnelInfo>> = Vec::with_capacity(info_results.len());
    for res in info_results {
        infos.push(res?);
    }

    let mut entries = Vec::new();
    for (session_id, session_label, tunnel_blocks, info_indices) in filtered_sessions {
        let client_records = clients_by_session
            .get(&session_id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let clients: HashMap<&str, &ClientRecord> = client_records
            .iter()
            .map(|rec| (rec.client_id.as_str(), rec))
            .collect();

        for (block, info_idx) in tunnel_blocks.into_iter().zip(info_indices) {
            let Some(info) = infos[info_idx].take() else {
                continue;
            };

            let owner_client = block
                .owner
                .as_deref()
                .and_then(|id| clients.get(id).copied());
            let last_owner_client = info
                .last_owner
                .as_deref()
                .and_then(|id| clients.get(id).copied());

            let state = if owner_client.is_some_and(|c| c.connection_state == "connected") {
                ForwardState::Active
            } else if owner_client.is_some_and(|c| c.connection_state == "lost")
                || last_owner_client.is_some_and(|c| c.connection_state == "lost")
            {
                ForwardState::Away
            } else {
                ForwardState::Orphaned
            };

            let client = match owner_client.or(last_owner_client) {
                Some(rec) => Some(rec.label.clone().unwrap_or_else(|| rec.client_id.clone())),
                None => block.owner.clone().or_else(|| info.last_owner.clone()),
            };

            let (listen, connect) = if info.flavor.is_dial() {
                (info.client_address, info.target)
            } else {
                (info.address, info.client_target)
            };

            entries.push(ForwardEntry {
                server: server_name.map(str::to_owned),
                session_id: session_id.clone(),
                session_label: session_label.clone(),
                block_id: block.block_id,
                state,
                flavor: info.flavor,
                ssh_agent: info.ssh_agent,
                client,
                listen,
                connect,
                connections: info.connections,
                owned_locally: false,
            });
        }
    }

    Ok(entries)
}

enum TunnelCmd {
    Add {
        request: ForwardRequest,
        reply: oneshot::Sender<Result<StartedForward>>,
    },
    Remove {
        block_id: String,
        reply: oneshot::Sender<()>,
    },
    Shutdown,
}

#[derive(Default)]
struct ManagerShared {
    live_blocks: HashSet<String>,
    closed_blocks: Vec<String>,
}

impl ManagerShared {
    fn mark_closed(&mut self, block_id: String, changed: &Notify) {
        if self.live_blocks.remove(&block_id) {
            self.closed_blocks.push(block_id);
            changed.notify_one();
        }
    }

    fn mark_all_closed(&mut self, block_ids: impl IntoIterator<Item = String>, changed: &Notify) {
        let mut any = false;
        for block_id in block_ids {
            if self.live_blocks.remove(&block_id) {
                self.closed_blocks.push(block_id);
                any = true;
            }
        }
        if any {
            changed.notify_one();
        }
    }
}

struct SessionRunner {
    cmd_tx: mpsc::Sender<TunnelCmd>,
    handle: JoinHandle<()>,
}

pub struct ForwardManager {
    runners: HashMap<(ServerAddress, String), SessionRunner>,
    block_to_session: HashMap<String, (ServerAddress, String)>,
    shared: Arc<Mutex<ManagerShared>>,
    changed: Arc<Notify>,
}

impl Default for ForwardManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ForwardManager {
    pub fn new() -> Self {
        Self {
            runners: HashMap::new(),
            block_to_session: HashMap::new(),
            shared: Arc::new(Mutex::new(ManagerShared::default())),
            changed: Arc::new(Notify::new()),
        }
    }

    pub fn changed_notifier(&self) -> Arc<Notify> {
        Arc::clone(&self.changed)
    }

    fn reap_finished_runners(&mut self) {
        self.runners
            .retain(|_, runner| !runner.handle.is_finished());
        let live: HashSet<String> = self.shared.lock().unwrap().live_blocks.clone();
        self.block_to_session
            .retain(|block_id, key| live.contains(block_id) && self.runners.contains_key(key));
    }

    pub async fn start(
        &mut self,
        _server_name: String,
        server: ServerAddress,
        session_id: String,
        request: ForwardRequest,
    ) -> Result<StartedForward> {
        self.reap_finished_runners();
        let key = (server.clone(), session_id.clone());

        if let Some(runner) = self.runners.get(&key) {
            let (reply_tx, reply_rx) = oneshot::channel();
            if runner
                .cmd_tx
                .send(TunnelCmd::Add {
                    request: request.clone(),
                    reply: reply_tx,
                })
                .await
                .is_ok()
                && let Ok(result) = reply_rx.await
            {
                let started = result?;
                self.block_to_session.insert(started.block_id.clone(), key);
                return Ok(started);
            }
            // Runner exited between check and send; remove and start a fresh one.
            if let Some(stale) = self.runners.remove(&key) {
                stale.handle.abort();
            }
        }

        let (mut ctrl, events) = Control::connect(&server, None).await?;
        session::attach(&mut ctrl, &session_id).await?;

        let (dial_tx, dial_rx) = mpsc::channel(MAX_PENDING_DIALS);
        let active = start_single_forward(&mut ctrl, &session_id, &request, &dial_tx).await?;
        let started = active.started.clone();

        {
            let mut st = self.shared.lock().unwrap();
            st.live_blocks.insert(started.block_id.clone());
        }

        let mut active_blocks = HashMap::new();
        active_blocks.insert(started.block_id.clone(), active);

        let (cmd_tx, cmd_rx) = mpsc::channel(CMD_QUEUE_CAPACITY);
        let shared = Arc::clone(&self.shared);
        let changed = Arc::clone(&self.changed);
        let handle = tokio::spawn(async move {
            let _ = run_tunnel_loop(
                server,
                session_id,
                ctrl,
                events,
                active_blocks,
                dial_tx,
                dial_rx,
                cmd_rx,
                Some((shared, changed)),
                false,
            )
            .await;
        });

        self.runners
            .insert(key.clone(), SessionRunner { cmd_tx, handle });
        self.block_to_session.insert(started.block_id.clone(), key);
        self.changed.notify_one();

        Ok(started)
    }

    pub async fn stop(&mut self, block_id: &str) -> Result<()> {
        let Some(key) = self.block_to_session.remove(block_id) else {
            return Ok(());
        };
        let Some(runner) = self.runners.get(&key) else {
            self.shared.lock().unwrap().live_blocks.remove(block_id);
            return Ok(());
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        let _ = runner
            .cmd_tx
            .send(TunnelCmd::Remove {
                block_id: block_id.to_owned(),
                reply: reply_tx,
            })
            .await;
        let _ = tokio::time::timeout(STOP_TIMEOUT, reply_rx).await;
        self.shared.lock().unwrap().live_blocks.remove(block_id);

        let session_empty = !self.block_to_session.values().any(|k| k == &key);
        if session_empty && let Some(mut runner) = self.runners.remove(&key) {
            let _ = runner.cmd_tx.send(TunnelCmd::Shutdown).await;
            if tokio::time::timeout(STOP_TIMEOUT, &mut runner.handle)
                .await
                .is_err()
            {
                runner.handle.abort();
            }
        }
        self.changed.notify_one();
        Ok(())
    }

    pub async fn shutdown_all(&mut self, timeout: Duration) {
        self.block_to_session.clear();
        let mut drained: Vec<SessionRunner> =
            self.runners.drain().map(|(_, runner)| runner).collect();
        for runner in &drained {
            let _ = runner.cmd_tx.try_send(TunnelCmd::Shutdown);
        }
        let deadline = tokio::time::Instant::now() + timeout;
        for runner in &mut drained {
            if tokio::time::timeout_at(deadline, &mut runner.handle)
                .await
                .is_err()
            {
                runner.handle.abort();
            }
        }
        self.shared.lock().unwrap().live_blocks.clear();
    }

    pub fn active_count(&self) -> usize {
        self.shared.lock().unwrap().live_blocks.len()
    }

    pub fn is_owned(&self, block_id: &str) -> bool {
        self.shared.lock().unwrap().live_blocks.contains(block_id)
    }

    pub fn has_pending_closed(&self) -> bool {
        !self.shared.lock().unwrap().closed_blocks.is_empty()
    }

    /// Drops the forwards that ended on their own and returns their blocks.
    pub fn prune_finished(&mut self) -> Vec<String> {
        self.reap_finished_runners();
        let mut st = self.shared.lock().unwrap();
        std::mem::take(&mut st.closed_blocks)
    }
}

pub async fn run_foreground(
    server: ServerAddress,
    mut ctrl: Control,
    events: Events,
    session_id: String,
    requests: Vec<ForwardRequest>,
    verbose: bool,
    on_ready: impl FnOnce(&[StartedForward]),
) -> Result<ExitCode> {
    if requests.is_empty() {
        bail!("no forwards specified");
    }

    session::attach(&mut ctrl, &session_id).await?;

    let (dial_tx, dial_rx) = mpsc::channel(MAX_PENDING_DIALS);
    let mut active_blocks: HashMap<String, ActiveBlock> = HashMap::new();
    let mut started_list = Vec::with_capacity(requests.len());

    for request in &requests {
        match start_single_forward(&mut ctrl, &session_id, request, &dial_tx).await {
            Ok(active) => {
                started_list.push(active.started.clone());
                active_blocks.insert(active.started.block_id.clone(), active);
            }
            Err(err) => {
                close_active_blocks(&mut ctrl, &session_id, &mut active_blocks).await;
                return Err(err);
            }
        }
    }

    on_ready(&started_list);

    let (cmd_tx, cmd_rx) = mpsc::channel(CMD_QUEUE_CAPACITY);
    let signal_task = tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        let _ = cmd_tx.send(TunnelCmd::Shutdown).await;
    });

    let outcome = run_tunnel_loop(
        server,
        session_id,
        ctrl,
        events,
        active_blocks,
        dial_tx,
        dial_rx,
        cmd_rx,
        None,
        verbose,
    )
    .await;

    signal_task.abort();

    match outcome {
        LoopOutcome::Shutdown | LoopOutcome::AllBlocksClosed => Ok(ExitCode::SUCCESS),
        LoopOutcome::SessionDestroyed => Ok(ExitCode::from(3)),
    }
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        let term = async {
            if let Some(ref mut s) = sigterm {
                let _ = s.recv().await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

enum LoopOutcome {
    Shutdown,
    AllBlocksClosed,
    SessionDestroyed,
}

#[derive(Clone)]
enum LocalTarget {
    Tcp { host: String, port: u16 },
    Unix { path: PathBuf },
}

impl fmt::Display for LocalTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tcp { host, port } => f.write_str(&format_host_port(host, *port)),
            Self::Unix { path } => write!(f, "{}", path.display()),
        }
    }
}

enum ActiveKind {
    Dial { accept_task: JoinHandle<()> },
    Listen { target: LocalTarget },
}

struct ActiveBlock {
    started: StartedForward,
    kind: ActiveKind,
}

impl ActiveBlock {
    fn stop_local(&mut self) {
        if let ActiveKind::Dial { accept_task } = &self.kind {
            accept_task.abort();
        }
    }
}

impl Drop for ActiveBlock {
    fn drop(&mut self) {
        self.stop_local();
    }
}

enum LocalListener {
    Tcp(TcpListener),
    #[cfg(unix)]
    Unix(LocalUnixListener),
}

#[cfg(unix)]
struct LocalUnixListener {
    listener: tokio::net::UnixListener,
    path: PathBuf,
}

#[cfg(unix)]
impl Drop for LocalUnixListener {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

enum LocalStream {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(tokio::net::UnixStream),
}

impl LocalListener {
    async fn accept(&self) -> std::io::Result<LocalStream> {
        match self {
            Self::Tcp(listener) => {
                let (stream, _) = listener.accept().await?;
                let _ = stream.set_nodelay(true);
                Ok(LocalStream::Tcp(stream))
            }
            #[cfg(unix)]
            Self::Unix(unix) => {
                let (stream, _) = unix.listener.accept().await?;
                Ok(LocalStream::Unix(stream))
            }
        }
    }
}

async fn bind_local_listener(
    endpoint: &Endpoint,
    fallback_ephemeral: bool,
) -> Result<(LocalListener, String)> {
    match endpoint {
        Endpoint::Tcp { host, port } => {
            let listener = match TcpListener::bind((host.as_str(), *port)).await {
                Ok(listener) => listener,
                Err(err)
                    if fallback_ephemeral
                        && *port != 0
                        && matches!(
                            err.kind(),
                            std::io::ErrorKind::AddrInUse | std::io::ErrorKind::PermissionDenied
                        ) =>
                {
                    TcpListener::bind((host.as_str(), 0))
                        .await
                        .with_context(|| {
                            format!(
                                "failed to bind local TCP listener on {}",
                                format_host_port(host, 0)
                            )
                        })?
                }
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!(
                            "failed to bind local TCP listener on {}",
                            format_host_port(host, *port)
                        )
                    });
                }
            };
            let bound = listener.local_addr()?.to_string();
            Ok((LocalListener::Tcp(listener), bound))
        }
        Endpoint::Unix { path } => {
            #[cfg(unix)]
            {
                use std::io::ErrorKind;
                use std::os::unix::fs::FileTypeExt;

                let expanded = expand_local_unix_path(path)?;
                let parent = expanded
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or_else(|| std::path::Path::new("."));
                if !parent.exists() {
                    crate::fs_util::ensure_private_dir(parent).with_context(|| {
                        format!(
                            "failed to create directory {} for Unix socket",
                            parent.display()
                        )
                    })?;
                }

                if let Ok(meta) = std::fs::symlink_metadata(&expanded) {
                    if !meta.file_type().is_socket() {
                        bail!(
                            "local path {} already exists and is not a Unix socket",
                            expanded.display()
                        );
                    }
                    match tokio::net::UnixStream::connect(&expanded).await {
                        Ok(_) => {
                            bail!("local Unix socket {} is already in use", expanded.display());
                        }
                        Err(err)
                            if matches!(
                                err.kind(),
                                ErrorKind::ConnectionRefused | ErrorKind::NotFound
                            ) =>
                        {
                            std::fs::remove_file(&expanded).with_context(|| {
                                format!("failed to remove stale Unix socket {}", expanded.display())
                            })?;
                        }
                        Err(err) => {
                            return Err(err).with_context(|| {
                                format!(
                                    "failed to probe existing Unix socket {}",
                                    expanded.display()
                                )
                            });
                        }
                    }
                }

                let listener = bind_unix_listener_atomic(&expanded)?;
                let bound = expanded.display().to_string();
                Ok((
                    LocalListener::Unix(LocalUnixListener {
                        listener,
                        path: expanded,
                    }),
                    bound,
                ))
            }
            #[cfg(not(unix))]
            {
                let _ = path;
                bail!("Unix socket forwarding is not supported on this platform");
            }
        }
    }
}

#[cfg(unix)]
fn bind_unix_listener_atomic(expanded: &std::path::Path) -> Result<tokio::net::UnixListener> {
    use std::io::ErrorKind;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    let parent = expanded
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));

    // Try staging inside a private 0o700 sibling dir so the socket is chmod 0o600
    // before it is ever visible at `expanded` (eliminating the bind->chmod race).
    let mut stage_dir = None;
    for _ in 0..16 {
        let candidate = parent.join(format!(".zx{}", crate::rex::random_hex(3)));
        if candidate.join("s").as_os_str().len() >= 100 {
            // Too long for sun_path on macOS (104 bytes); fall back to direct bind.
            stage_dir = None;
            break;
        }
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        match builder.create(&candidate) {
            Ok(()) => {
                stage_dir = Some(candidate);
                break;
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(_) => {
                stage_dir = None;
                break;
            }
        }
    }

    if let Some(dir) = stage_dir {
        struct StageGuard {
            dir: PathBuf,
            socket: PathBuf,
        }
        impl Drop for StageGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.socket);
                let _ = std::fs::remove_dir(&self.dir);
            }
        }
        let socket = dir.join("s");
        let guard = StageGuard { dir, socket };
        let listener = tokio::net::UnixListener::bind(&guard.socket)
            .with_context(|| format!("failed to bind local Unix socket {}", expanded.display()))?;
        std::fs::set_permissions(&guard.socket, std::fs::Permissions::from_mode(0o600))
            .with_context(|| {
                format!(
                    "failed to set permissions on Unix socket {}",
                    expanded.display()
                )
            })?;
        std::fs::rename(&guard.socket, expanded).with_context(|| {
            format!("failed to publish local Unix socket {}", expanded.display())
        })?;
        drop(guard);
        return Ok(listener);
    }

    let listener = tokio::net::UnixListener::bind(expanded)
        .with_context(|| format!("failed to bind local Unix socket {}", expanded.display()))?;
    std::fs::set_permissions(expanded, std::fs::Permissions::from_mode(0o600)).with_context(
        || {
            format!(
                "failed to set permissions on Unix socket {}",
                expanded.display()
            )
        },
    )?;
    Ok(listener)
}

async fn dial_local(target: &LocalTarget) -> Result<LocalStream> {
    match target {
        LocalTarget::Tcp { host, port } => {
            let display = format_host_port(host, *port);
            let stream =
                tokio::time::timeout(CONNECT_TIME, TcpStream::connect((host.as_str(), *port)))
                    .await
                    .map_err(|_| anyhow!("timed out connecting to local TCP target {display}"))?
                    .with_context(|| format!("failed to connect to local TCP target {display}"))?;
            let _ = stream.set_nodelay(true);
            Ok(LocalStream::Tcp(stream))
        }
        LocalTarget::Unix { path } => {
            #[cfg(unix)]
            {
                let stream =
                    tokio::time::timeout(CONNECT_TIME, tokio::net::UnixStream::connect(path))
                        .await
                        .map_err(|_| {
                            anyhow!(
                                "timed out connecting to local Unix socket {}",
                                path.display()
                            )
                        })?
                        .with_context(|| {
                            format!("failed to connect to local Unix socket {}", path.display())
                        })?;
                Ok(LocalStream::Unix(stream))
            }
            #[cfg(not(unix))]
            {
                let _ = path;
                bail!("Unix socket forwarding is not supported on this platform");
            }
        }
    }
}

async fn relay_local(stream: BytesStream, local: LocalStream) -> Result<()> {
    match local {
        LocalStream::Tcp(tcp) => relay_io(stream, tcp).await,
        #[cfg(unix)]
        LocalStream::Unix(unix) => relay_io(stream, unix).await,
    }
}

async fn start_single_forward(
    ctrl: &mut Control,
    session_id: &str,
    request: &ForwardRequest,
    dial_tx: &mpsc::Sender<(String, LocalStream)>,
) -> Result<ActiveBlock> {
    match request {
        ForwardRequest::Spec(spec) | ForwardRequest::LocalPreferPort(spec)
            if spec.direction == Direction::Local =>
        {
            let fallback_ephemeral = matches!(request, ForwardRequest::LocalPreferPort(_));
            let (listener, bound_listen) =
                bind_local_listener(&spec.listen, fallback_ephemeral).await?;

            let block_id =
                if let Some((taken_id, _)) = try_takeover(ctrl, session_id, request).await {
                    taken_id
                } else {
                    let options = match &spec.target {
                        Endpoint::Tcp { host, port } => json!({
                            "host": host,
                            "port": port,
                            "client_address": bound_listen,
                        }),
                        Endpoint::Unix { path } => json!({
                            "path": path,
                            "client_address": bound_listen,
                        }),
                    };
                    let label = tunnel_label(spec);
                    create_tunnel_block(ctrl, session_id, FLAVOR_DIAL, options, &label).await?
                };

            let tx = dial_tx.clone();
            let id_for_task = block_id.clone();
            let accept_task = tokio::spawn(async move {
                loop {
                    match listener.accept().await {
                        Ok(stream) => match tx.try_send((id_for_task.clone(), stream)) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(_)) => {}
                            Err(mpsc::error::TrySendError::Closed(_)) => break,
                        },
                        Err(_) => {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    }
                }
            });

            let started = StartedForward {
                block_id,
                bound_listen,
                connect_display: spec.target.to_string(),
                direction: Direction::Local,
                ssh_agent: false,
            };

            Ok(ActiveBlock {
                started,
                kind: ActiveKind::Dial { accept_task },
            })
        }
        ForwardRequest::Spec(spec) | ForwardRequest::LocalPreferPort(spec) => {
            let local_target = match &spec.target {
                Endpoint::Tcp { host, port } => LocalTarget::Tcp {
                    host: host.clone(),
                    port: *port,
                },
                Endpoint::Unix { path } => LocalTarget::Unix {
                    path: expand_local_unix_path(path)?,
                },
            };
            let client_target = spec.target.to_string();

            let (block_id, info) = if let Some(taken) =
                try_takeover(ctrl, session_id, request).await
            {
                taken
            } else {
                let options = match &spec.listen {
                    Endpoint::Tcp { host, port } => json!({
                        "address": host,
                        "port": port,
                        "client_target": client_target,
                    }),
                    Endpoint::Unix { path } => json!({
                        "path": path,
                        "client_target": client_target,
                    }),
                };
                let label = tunnel_label(spec);
                let block_id =
                    create_tunnel_block(ctrl, session_id, FLAVOR_LISTEN, options, &label).await?;
                let info = match session::tunnel_info(ctrl, BlockRef::new(session_id, &block_id))
                    .await
                {
                    Ok(info) => info,
                    Err(err) => {
                        let _ =
                            session::close_block(ctrl, BlockRef::new(session_id, &block_id)).await;
                        return Err(err);
                    }
                };
                (block_id, info)
            };

            let bound_listen = info.address.unwrap_or_else(|| spec.listen.to_string());

            let started = StartedForward {
                block_id,
                bound_listen,
                connect_display: client_target,
                direction: Direction::Remote,
                ssh_agent: false,
            };

            Ok(ActiveBlock {
                started,
                kind: ActiveKind::Listen {
                    target: local_target,
                },
            })
        }
        ForwardRequest::SshAgent { socket_path } => {
            let client_target = socket_path.display().to_string();
            let local_target = LocalTarget::Unix {
                path: socket_path.clone(),
            };

            let (block_id, info) = if let Some(taken) =
                try_takeover(ctrl, session_id, request).await
            {
                taken
            } else {
                let options = json!({
                    "ssh_agent": true,
                    "client_target": client_target,
                });
                let block_id =
                    create_tunnel_block(ctrl, session_id, FLAVOR_LISTEN, options, "fwd ssh-agent")
                        .await?;
                let info = match session::tunnel_info(ctrl, BlockRef::new(session_id, &block_id))
                    .await
                {
                    Ok(info) => info,
                    Err(err) => {
                        let _ =
                            session::close_block(ctrl, BlockRef::new(session_id, &block_id)).await;
                        return Err(err);
                    }
                };
                (block_id, info)
            };

            let bound_listen = info.address.unwrap_or_else(|| "ssh-agent".to_owned());

            let started = StartedForward {
                block_id,
                bound_listen,
                connect_display: client_target,
                direction: Direction::Remote,
                ssh_agent: true,
            };

            Ok(ActiveBlock {
                started,
                kind: ActiveKind::Listen {
                    target: local_target,
                },
            })
        }
    }
}

async fn create_tunnel_block(
    ctrl: &mut Control,
    session_id: &str,
    flavor: &str,
    options: Value,
    label: &str,
) -> Result<String> {
    match session::new_block(ctrl, session_id, flavor, options, Some(label)).await {
        Ok(block_id) => Ok(block_id),
        Err(err)
            if err.downcast_ref::<ApiError>().is_some_and(|api| {
                api.code != "session_not_found" && (api.is_not_found() || api.is_method_not_found())
            }) =>
        {
            bail!("this server does not support port forwarding (missing com.superlogical.tunnel)")
        }
        Err(err) => Err(err),
    }
}

async fn try_takeover(
    ctrl: &mut Control,
    session_id: &str,
    request: &ForwardRequest,
) -> Option<(String, TunnelInfo)> {
    if matches!(
        request,
        ForwardRequest::Spec(ForwardSpec {
            direction: Direction::Remote,
            listen: Endpoint::Tcp { port: 0, .. },
            ..
        })
    ) {
        return None;
    }

    let local_label = proto::local_client_label()?;
    let blocks = session::list_blocks(ctrl, session_id).await.ok()?;
    let tunnel_blocks: Vec<BlockRecord> = blocks
        .into_iter()
        .filter(|b| b.creator_name.as_deref() == Some(TUNNEL_CREATOR))
        .collect();
    if tunnel_blocks.is_empty() {
        return None;
    }

    let client_records = session::list_clients(ctrl, session_id).await.ok()?;
    let clients: HashMap<&str, &ClientRecord> = client_records
        .iter()
        .map(|rec| (rec.client_id.as_str(), rec))
        .collect();

    let mut pending_infos = Vec::new();
    for block in tunnel_blocks {
        let owner_connected = block
            .owner
            .as_deref()
            .and_then(|id| clients.get(id))
            .is_some_and(|c| c.connection_state == "connected");
        if owner_connected {
            continue;
        }
        if let Ok(call) =
            session::start_tunnel_info(ctrl, BlockRef::new(session_id, &block.block_id))
        {
            pending_infos.push((block, call));
        }
    }

    let resolved = join_all(pending_infos.into_iter().map(|(block, call)| async move {
        let info = call
            .finish()
            .await
            .ok()
            .and_then(|reply| session::parse_tunnel_info(&reply).ok());
        (block, info)
    }))
    .await;

    for (block, info) in resolved {
        let Some(info) = info else {
            continue;
        };
        let owner_id = info.last_owner.as_deref().or(block.owner.as_deref());
        let same_host = owner_id
            .and_then(|id| clients.get(id))
            .and_then(|c| c.label.as_deref())
            .is_some_and(|label| label == local_label);
        if !same_host {
            continue;
        }

        if !tunnel_matches_request(&info, request) {
            continue;
        }

        if session::own_block(ctrl, BlockRef::new(session_id, &block.block_id), "take")
            .await
            .is_ok()
        {
            return Some((block.block_id, info));
        }
    }

    None
}

fn tunnel_matches_request(info: &TunnelInfo, request: &ForwardRequest) -> bool {
    match request {
        ForwardRequest::Spec(spec) | ForwardRequest::LocalPreferPort(spec)
            if spec.direction == Direction::Local =>
        {
            if !info.flavor.is_dial() || info.ssh_agent {
                return false;
            }
            match &spec.target {
                Endpoint::Tcp { host, port } => {
                    info.target.as_deref() == Some(&format_host_port(host, *port))
                }
                Endpoint::Unix { path } => {
                    info.requested_path.as_deref() == Some(path.as_str())
                        || info.target.as_deref() == Some(path.as_str())
                }
            }
        }
        ForwardRequest::Spec(spec) | ForwardRequest::LocalPreferPort(spec) => {
            if !info.flavor.is_listen() || info.ssh_agent {
                return false;
            }
            match &spec.listen {
                Endpoint::Tcp { host, port } => {
                    if *port == 0 {
                        return false;
                    }
                    info.address.as_deref() == Some(&format_host_port(host, *port))
                }
                Endpoint::Unix { path } => {
                    info.requested_path.as_deref() == Some(path.as_str())
                        || info.address.as_deref() == Some(path.as_str())
                }
            }
        }
        ForwardRequest::SshAgent { .. } => info.flavor.is_listen() && info.ssh_agent,
    }
}

fn notify_closed(shared: &Option<(Arc<Mutex<ManagerShared>>, Arc<Notify>)>, block_id: String) {
    if let Some((st, changed)) = shared {
        st.lock().unwrap().mark_closed(block_id, changed);
    }
}

fn notify_all_closed(
    shared: &Option<(Arc<Mutex<ManagerShared>>, Arc<Notify>)>,
    active_blocks: &HashMap<String, ActiveBlock>,
) {
    if let Some((st, changed)) = shared {
        st.lock()
            .unwrap()
            .mark_all_closed(active_blocks.keys().cloned(), changed);
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_tunnel_loop(
    server: ServerAddress,
    session_id: String,
    mut ctrl: Control,
    mut events: Events,
    mut active_blocks: HashMap<String, ActiveBlock>,
    dial_tx: mpsc::Sender<(String, LocalStream)>,
    mut dial_rx: mpsc::Receiver<(String, LocalStream)>,
    mut cmd_rx: mpsc::Receiver<TunnelCmd>,
    shared: Option<(Arc<Mutex<ManagerShared>>, Arc<Notify>)>,
    verbose: bool,
) -> LoopOutcome {
    let mut reconnect_token = ctrl.reconnect_token.clone();
    let mut dial_rx_open = true;
    let mut relays: JoinSet<()> = JoinSet::new();
    let relay_permits = Arc::new(Semaphore::new(MAX_CONCURRENT_RELAYS));

    loop {
        while relays.try_join_next().is_some() {}
        if active_blocks.is_empty() {
            relays.abort_all();
            return LoopOutcome::AllBlocksClosed;
        }

        tokio::select! {
            maybe_cmd = cmd_rx.recv() => {
                match maybe_cmd {
                    Some(TunnelCmd::Add { request, reply }) => {
                        let res = start_single_forward(&mut ctrl, &session_id, &request, &dial_tx).await;
                        match res {
                            Ok(active) => {
                                let started = active.started.clone();
                                if let Some((st, _)) = &shared {
                                    st.lock().unwrap().live_blocks.insert(started.block_id.clone());
                                }
                                active_blocks.insert(started.block_id.clone(), active);
                                let _ = reply.send(Ok(started));
                            }
                            Err(err) => {
                                let _ = reply.send(Err(err));
                            }
                        }
                    }
                    Some(TunnelCmd::Remove { block_id, reply }) => {
                        if let Some(mut removed) = active_blocks.remove(&block_id) {
                            removed.stop_local();
                            let _ = session::close_block(&mut ctrl, BlockRef::new(&session_id, &block_id)).await;
                        }
                        if let Some((st, changed)) = &shared {
                            st.lock().unwrap().live_blocks.remove(&block_id);
                            changed.notify_one();
                        }
                        let _ = reply.send(());
                        if active_blocks.is_empty() {
                            relays.abort_all();
                            return LoopOutcome::AllBlocksClosed;
                        }
                    }
                    Some(TunnelCmd::Shutdown) | None => {
                        relays.abort_all();
                        if let Some((st, changed)) = &shared {
                            let mut guard = st.lock().unwrap();
                            for id in active_blocks.keys() {
                                guard.live_blocks.remove(id);
                            }
                            changed.notify_one();
                        }
                        close_active_blocks(&mut ctrl, &session_id, &mut active_blocks).await;
                        return LoopOutcome::Shutdown;
                    }
                }
            }
            maybe_conn = dial_rx.recv(), if dial_rx_open => {
                let Some((block_id, local_stream)) = maybe_conn else {
                    dial_rx_open = false;
                    continue;
                };
                if !active_blocks.contains_key(&block_id) {
                    continue;
                }
                let Ok(permit) = relay_permits.clone().try_acquire_owned() else {
                    if verbose {
                        eprintln!("forward: relay cap reached ({MAX_CONCURRENT_RELAYS}), dropping connection for {block_id}");
                    }
                    continue;
                };
                let data_ref_id = random_conn_ref();
                match start_data_connect(&mut ctrl, &session_id, &block_id, &data_ref_id) {
                    Ok(pending_call) => {
                        let server_clone = server.clone();
                        relays.spawn(async move {
                            let _permit = permit;
                            let ticket = match finish_data_ticket(pending_call).await {
                                Ok(ticket) => ticket,
                                Err(err) => {
                                    if verbose {
                                        eprintln!(
                                            "forward: data.connect failed for {block_id}: {err:#}"
                                        );
                                    }
                                    return;
                                }
                            };
                            let stream = match BytesStream::open(&server_clone, &ticket).await {
                                Ok(stream) => stream,
                                Err(err) => {
                                    if verbose {
                                        eprintln!(
                                            "forward: failed to open byte stream for {block_id}: {err:#}"
                                        );
                                    }
                                    return;
                                }
                            };
                            if let Err(err) = relay_local(stream, local_stream).await
                                && verbose
                            {
                                eprintln!("forward: relay ended for {block_id}: {err:#}");
                            }
                        });
                    }
                    Err(err) => {
                        if verbose {
                            eprintln!("forward: control unavailable for {block_id}: {err:#}");
                        }
                    }
                }
            }
            maybe_event = events.recv() => {
                match maybe_event {
                    Some((name, payload)) => {
                        match name.as_str() {
                            "block_event" => {
                                handle_block_event(
                                    &server,
                                    &session_id,
                                    &mut ctrl,
                                    &active_blocks,
                                    &mut relays,
                                    &relay_permits,
                                    &payload,
                                    verbose,
                                );
                            }
                            "block_closed" => {
                                let event_session = payload
                                    .get("session_id")
                                    .and_then(Value::as_str);
                                if event_session.is_some()
                                    && event_session != Some(session_id.as_str())
                                {
                                    continue;
                                }
                                if let Some(closed_id) =
                                    payload.get("block_id").and_then(Value::as_str)
                                    && let Some(mut removed) = active_blocks.remove(closed_id)
                                {
                                    removed.stop_local();
                                    notify_closed(&shared, closed_id.to_owned());
                                    if verbose {
                                        eprintln!("forward: block {closed_id} closed");
                                    }
                                }
                                if active_blocks.is_empty() {
                                    relays.abort_all();
                                    return LoopOutcome::AllBlocksClosed;
                                }
                            }
                            "session_destroyed"
                                if payload.get("session_id").and_then(Value::as_str)
                                    == Some(session_id.as_str()) =>
                            {
                                relays.abort_all();
                                notify_all_closed(&shared, &active_blocks);
                                for block in active_blocks.values_mut() {
                                    block.stop_local();
                                }
                                active_blocks.clear();
                                if verbose {
                                    eprintln!("forward: session {session_id} destroyed");
                                }
                                return LoopOutcome::SessionDestroyed;
                            }
                            _ => {}
                        }
                    }
                    None => {
                        if verbose {
                            eprintln!("forward: control connection lost, reconnecting...");
                        }
                        match reconnect_control(
                            &server,
                            &session_id,
                            &mut reconnect_token,
                            &mut active_blocks,
                            &mut cmd_rx,
                            &shared,
                            verbose,
                        )
                        .await
                        {
                            ReconnectOutcome::Reconnected(new_ctrl, new_events) => {
                                ctrl = new_ctrl;
                                events = new_events;
                                if verbose {
                                    eprintln!("forward: reconnected");
                                }
                            }
                            ReconnectOutcome::Shutdown => {
                                relays.abort_all();
                                if let Some((st, changed)) = &shared {
                                    let mut guard = st.lock().unwrap();
                                    for id in active_blocks.keys() {
                                        guard.live_blocks.remove(id);
                                    }
                                    changed.notify_one();
                                }
                                for block in active_blocks.values_mut() {
                                    block.stop_local();
                                }
                                active_blocks.clear();
                                return LoopOutcome::Shutdown;
                            }
                            ReconnectOutcome::AllBlocksClosed => {
                                relays.abort_all();
                                notify_all_closed(&shared, &active_blocks);
                                return LoopOutcome::AllBlocksClosed;
                            }
                            ReconnectOutcome::SessionDestroyed => {
                                relays.abort_all();
                                notify_all_closed(&shared, &active_blocks);
                                for block in active_blocks.values_mut() {
                                    block.stop_local();
                                }
                                active_blocks.clear();
                                return LoopOutcome::SessionDestroyed;
                            }
                        }
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_block_event(
    server: &ServerAddress,
    session_id: &str,
    ctrl: &mut Control,
    active_blocks: &HashMap<String, ActiveBlock>,
    relays: &mut JoinSet<()>,
    relay_permits: &Arc<Semaphore>,
    payload: &Value,
    verbose: bool,
) {
    let Ok(ev) = serde_json::from_value::<proto::TunnelConnectionEvent>(payload.clone()) else {
        return;
    };
    if ev.creator_name.as_deref() != Some(TUNNEL_CREATOR) {
        return;
    }
    if ev.name.as_deref() != Some("connection_requested") {
        return;
    }
    let Some(block_id) = ev.block_id.as_deref() else {
        return;
    };
    let Some(ev_client) = ev.payload.client.as_deref() else {
        return;
    };
    if Some(ev_client) != ctrl.client_id() {
        return;
    }
    let Some(data_ref_id) = ev.payload.data_ref.as_deref() else {
        return;
    };

    let Some(active) = active_blocks.get(block_id) else {
        return;
    };
    let ActiveKind::Listen { target } = &active.kind else {
        return;
    };
    let Ok(permit) = relay_permits.clone().try_acquire_owned() else {
        if verbose {
            eprintln!(
                "forward: relay cap reached ({MAX_CONCURRENT_RELAYS}), dropping connection for {block_id}"
            );
        }
        return;
    };
    let target = target.clone();
    let block_id_owned = block_id.to_owned();

    match start_data_connect(ctrl, session_id, block_id, data_ref_id) {
        Ok(pending_call) => {
            let server_clone = server.clone();
            relays.spawn(async move {
                let _permit = permit;
                let ticket = match finish_data_ticket(pending_call).await {
                    Ok(ticket) => ticket,
                    Err(err) => {
                        if verbose {
                            eprintln!("forward: data.connect failed for {block_id_owned}: {err:#}");
                        }
                        return;
                    }
                };
                let stream = match BytesStream::open(&server_clone, &ticket).await {
                    Ok(stream) => stream,
                    Err(err) => {
                        if verbose {
                            eprintln!(
                                "forward: failed to open byte stream for {block_id_owned}: {err:#}"
                            );
                        }
                        return;
                    }
                };
                match dial_local(&target).await {
                    Ok(local_io) => {
                        if let Err(err) = relay_local(stream, local_io).await
                            && verbose
                        {
                            eprintln!("forward: relay ended for {block_id_owned}: {err:#}");
                        }
                    }
                    Err(err) => {
                        if verbose {
                            eprintln!(
                                "forward: failed to connect to {target} for {block_id_owned}: {err:#}"
                            );
                        }
                        let (_reader, writer) = stream.split();
                        let _ = writer.close_canceled(CANCEL_REASON).await;
                    }
                }
            });
        }
        Err(err) => {
            if verbose {
                eprintln!("forward: control unavailable for {block_id_owned}: {err:#}");
            }
        }
    }
}

enum ReconnectOutcome {
    Reconnected(Control, Events),
    Shutdown,
    AllBlocksClosed,
    SessionDestroyed,
}

fn handle_cmd_during_reconnect(
    cmd: Option<TunnelCmd>,
    active_blocks: &mut HashMap<String, ActiveBlock>,
    shared: &Option<(Arc<Mutex<ManagerShared>>, Arc<Notify>)>,
) -> Option<ReconnectOutcome> {
    match cmd {
        Some(TunnelCmd::Add { reply, .. }) => {
            let _ = reply.send(Err(anyhow!("control connection is reconnecting")));
            None
        }
        Some(TunnelCmd::Remove { block_id, reply }) => {
            if let Some(mut removed) = active_blocks.remove(&block_id) {
                removed.stop_local();
            }
            if let Some((st, changed)) = shared {
                st.lock().unwrap().live_blocks.remove(&block_id);
                changed.notify_one();
            }
            let _ = reply.send(());
            if active_blocks.is_empty() {
                Some(ReconnectOutcome::AllBlocksClosed)
            } else {
                None
            }
        }
        Some(TunnelCmd::Shutdown) | None => Some(ReconnectOutcome::Shutdown),
    }
}

async fn reconnect_control(
    server: &ServerAddress,
    session_id: &str,
    reconnect_token: &mut Option<String>,
    active_blocks: &mut HashMap<String, ActiveBlock>,
    cmd_rx: &mut mpsc::Receiver<TunnelCmd>,
    shared: &Option<(Arc<Mutex<ManagerShared>>, Arc<Notify>)>,
    verbose: bool,
) -> ReconnectOutcome {
    let mut delay = RETRY_FIRST;

    loop {
        tokio::select! {
            cmd = cmd_rx.recv() => {
                if let Some(outcome) = handle_cmd_during_reconnect(cmd, active_blocks, shared) {
                    return outcome;
                }
                continue;
            }
            _ = tokio::time::sleep(delay) => {}
        }

        let connect_result = tokio::select! {
            cmd = cmd_rx.recv() => {
                if let Some(outcome) = handle_cmd_during_reconnect(cmd, active_blocks, shared) {
                    return outcome;
                }
                continue;
            }
            res = Control::connect(server, reconnect_token.as_deref()) => res,
        };

        let (mut ctrl, events) = match connect_result {
            Ok(pair) => pair,
            Err(err) => {
                if verbose {
                    eprintln!("forward: reconnect failed: {err:#}");
                }
                if err.downcast_ref::<ApiError>().is_some() {
                    *reconnect_token = None;
                }
                delay = (delay * 2).min(RETRY_MAX);
                continue;
            }
        };

        let attach_result = tokio::select! {
            cmd = cmd_rx.recv() => {
                if let Some(outcome) = handle_cmd_during_reconnect(cmd, active_blocks, shared) {
                    return outcome;
                }
                continue;
            }
            res = session::attach(&mut ctrl, session_id) => res,
        };
        if let Err(err) = attach_result {
            if err
                .downcast_ref::<ApiError>()
                .is_some_and(ApiError::is_not_found)
            {
                return ReconnectOutcome::SessionDestroyed;
            }
            if verbose {
                eprintln!("forward: re-attach failed: {err:#}");
            }
            *reconnect_token = None;
            delay = (delay * 2).min(RETRY_MAX);
            continue;
        }

        let block_ids: Vec<String> = active_blocks.keys().cloned().collect();
        let mut transient_err = false;
        let mut interrupted = None;
        for block_id in block_ids {
            let own_result = tokio::select! {
                cmd = cmd_rx.recv() => {
                    interrupted = Some(handle_cmd_during_reconnect(cmd, active_blocks, shared));
                    break;
                }
                res = session::own_block(&mut ctrl, BlockRef::new(session_id, &block_id), "take") => res,
            };
            match own_result {
                Ok(_) => {}
                Err(err)
                    if err
                        .downcast_ref::<ApiError>()
                        .is_some_and(ApiError::is_missing_target) =>
                {
                    if let Some(mut removed) = active_blocks.remove(&block_id) {
                        removed.stop_local();
                        notify_closed(shared, block_id);
                    }
                }
                Err(err) => {
                    if verbose {
                        eprintln!("forward: failed to re-own {block_id}: {err:#}");
                    }
                    transient_err = true;
                    break;
                }
            }
        }

        if let Some(maybe_outcome) = interrupted {
            if let Some(outcome) = maybe_outcome {
                return outcome;
            }
            delay = (delay * 2).min(RETRY_MAX);
            continue;
        }
        if active_blocks.is_empty() {
            return ReconnectOutcome::AllBlocksClosed;
        }
        if transient_err {
            delay = (delay * 2).min(RETRY_MAX);
            continue;
        }

        *reconnect_token = ctrl.reconnect_token.clone();
        return ReconnectOutcome::Reconnected(ctrl, events);
    }
}

async fn close_active_blocks(
    ctrl: &mut Control,
    session_id: &str,
    active_blocks: &mut HashMap<String, ActiveBlock>,
) {
    for (block_id, mut block) in active_blocks.drain() {
        block.stop_local();
        let _ = session::close_block(ctrl, BlockRef::new(session_id, &block_id)).await;
    }
}

fn start_data_connect(
    ctrl: &mut Control,
    session_id: &str,
    block_id: &str,
    data_ref_id: &str,
) -> Result<PendingCall> {
    ctrl.start_data_connect(
        BlockRef::new(session_id, block_id),
        data_ref_id,
        bytes::SUBPROTOCOL,
    )
}

async fn finish_data_ticket(call: PendingCall) -> Result<String> {
    let reply = call.finish().await?;
    parse_data_ticket(&reply)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use base64::Engine as _;
    use futures_util::{SinkExt, StreamExt};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

    use super::*;
    use crate::forward::spec::parse_forward_spec;
    use crate::rex::test_support::{accept_ws, accept_ws_with, bind_tcp, handshake_control};

    fn test_ticket() -> String {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([0x55u8; 16])
    }

    fn welcome_frame(token: [u8; 16], nonce: u64) -> Vec<u8> {
        let mut welcome = Vec::with_capacity(32);
        welcome.push(0x81);
        welcome.extend_from_slice(&token);
        welcome.extend_from_slice(&[0u8; 7]);
        welcome.extend_from_slice(&nonce.to_le_bytes());
        welcome
    }

    async fn send_ok<S>(ws: &mut tokio_tungstenite::WebSocketStream<S>, id: &Value, payload: Value)
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        ws.send(Message::text(
            json!({
                "type": "response",
                "id": id,
                "seq": 1,
                "payload": payload,
            })
            .to_string(),
        ))
        .await
        .unwrap();
    }

    async fn send_err<S>(
        ws: &mut tokio_tungstenite::WebSocketStream<S>,
        id: &Value,
        code: &str,
        message: &str,
        status: i64,
    ) where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        ws.send(Message::text(
            json!({
                "type": "response",
                "id": id,
                "seq": 1,
                "error": {
                    "code": code,
                    "message": message,
                    "status": status,
                },
            })
            .to_string(),
        ))
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn dial_tunnel_creates_block_relays_tcp_and_closes_on_shutdown() {
        let (listener, server) = bind_tcp().await;
        let (closed_tx, closed_rx) = oneshot::channel::<()>();
        let closed_tx = Arc::new(tokio::sync::Mutex::new(Some(closed_tx)));

        let server_task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let closed_tx = Arc::clone(&closed_tx);
                tokio::spawn(async move {
                    let mut path = String::new();
                    let mut ws = accept_ws_with(stream, |req| {
                        path = req.uri().path().to_owned();
                    })
                    .await;

                    if path == "/api/control" {
                        handshake_control(&mut ws, None).await.unwrap();
                        while let Some(Ok(Message::Text(text))) = ws.next().await {
                            let req: Value = serde_json::from_str(&text).unwrap();
                            let id = &req["id"];
                            let method = req["method"].as_str().unwrap();
                            match method {
                                "session.attach" => send_ok(&mut ws, id, json!({})).await,
                                "session.list_blocks" => {
                                    send_ok(&mut ws, id, json!({"blocks": []})).await
                                }
                                "session.new_block" => {
                                    assert_eq!(req["payload"]["flavor"], FLAVOR_DIAL);
                                    assert_eq!(req["payload"]["options"]["host"], "localhost");
                                    assert_eq!(req["payload"]["options"]["port"], 3000);
                                    assert!(
                                        req["payload"]["options"]["client_address"]
                                            .as_str()
                                            .is_some_and(|addr| !addr.is_empty())
                                    );
                                    send_ok(
                                        &mut ws,
                                        id,
                                        json!({"block_id": "block:dial1", "revision": 1}),
                                    )
                                    .await;
                                }
                                "data.connect" => {
                                    assert_eq!(req["payload"]["block_id"], "block:dial1");
                                    assert_eq!(req["payload"]["subprotocol"], bytes::SUBPROTOCOL);
                                    assert!(
                                        req["payload"]["data_ref_id"]
                                            .as_str()
                                            .is_some_and(|r| r.starts_with("conn:"))
                                    );
                                    send_ok(&mut ws, id, json!({"ticket": test_ticket()})).await;
                                }
                                "block.close" => {
                                    assert_eq!(req["payload"]["block_id"], "block:dial1");
                                    send_ok(
                                        &mut ws,
                                        id,
                                        json!({"block_id": "block:dial1", "revision": 2}),
                                    )
                                    .await;
                                    if let Some(tx) = closed_tx.lock().await.take() {
                                        let _ = tx.send(());
                                    }
                                    break;
                                }
                                other => panic!("unexpected method: {other}"),
                            }
                        }
                    } else if path == "/api/data" {
                        let Some(Ok(Message::Binary(hello))) = ws.next().await else {
                            panic!("expected binary HELLO");
                        };
                        assert_eq!(hello.len(), 17);
                        assert_eq!(hello[0], 0x01);

                        ws.send(Message::Binary(welcome_frame([1u8; 16], 1).into()))
                            .await
                            .unwrap();

                        let mut received = Vec::new();
                        loop {
                            match ws.next().await.unwrap().unwrap() {
                                Message::Binary(b) if b.is_empty() => break,
                                Message::Binary(b) => received.extend_from_slice(&b),
                                other => panic!("unexpected data frame: {other:?}"),
                            }
                        }
                        assert_eq!(received, b"ping");

                        ws.send(Message::Binary(b"pong".to_vec().into()))
                            .await
                            .unwrap();
                        ws.send(Message::Binary(Vec::new().into())).await.unwrap();

                        let Some(Ok(Message::Close(Some(frame)))) = ws.next().await else {
                            panic!("expected clean close");
                        };
                        assert_eq!(frame.code, CloseCode::Normal);
                    } else {
                        panic!("unexpected path: {path}");
                    }
                });
            }
        });

        let mut mgr = ForwardManager::new();
        let spec = parse_forward_spec(Direction::Local, "0:localhost:3000").unwrap();
        let started = mgr
            .start(
                "local".to_owned(),
                server,
                "session:1".to_owned(),
                ForwardRequest::Spec(spec),
            )
            .await
            .unwrap();

        assert_eq!(started.block_id, "block:dial1");
        assert_eq!(started.direction, Direction::Local);
        assert_eq!(mgr.active_count(), 1);
        assert!(mgr.is_owned("block:dial1"));

        let mut peer = TcpStream::connect(&started.bound_listen).await.unwrap();
        peer.write_all(b"ping").await.unwrap();
        peer.shutdown().await.unwrap();
        let mut reply = Vec::new();
        peer.read_to_end(&mut reply).await.unwrap();
        assert_eq!(reply, b"pong");

        mgr.shutdown_all(Duration::from_secs(2)).await;
        tokio::time::timeout(Duration::from_secs(2), closed_rx)
            .await
            .expect("timed out waiting for block.close")
            .unwrap();
        assert_eq!(mgr.active_count(), 0);

        server_task.abort();
    }

    #[tokio::test]
    async fn listen_tunnel_filters_client_id_and_cancels_on_local_dial_failure() {
        let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_port = dead_listener.local_addr().unwrap().port();
        drop(dead_listener);

        let (listener, server) = bind_tcp().await;
        let (canceled_tx, canceled_rx) = oneshot::channel::<()>();
        let canceled_tx = Arc::new(tokio::sync::Mutex::new(Some(canceled_tx)));

        let server_task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let canceled_tx = Arc::clone(&canceled_tx);
                tokio::spawn(async move {
                    let mut path = String::new();
                    let mut ws = accept_ws_with(stream, |req| {
                        path = req.uri().path().to_owned();
                    })
                    .await;

                    if path == "/api/control" {
                        handshake_control(&mut ws, None).await.unwrap();
                        while let Some(Ok(Message::Text(text))) = ws.next().await {
                            let req: Value = serde_json::from_str(&text).unwrap();
                            let id = &req["id"];
                            let method = req["method"].as_str().unwrap();
                            match method {
                                "session.attach" => send_ok(&mut ws, id, json!({})).await,
                                "session.list_blocks" => {
                                    send_ok(&mut ws, id, json!({"blocks": []})).await
                                }
                                "session.new_block" => {
                                    assert_eq!(req["payload"]["flavor"], FLAVOR_LISTEN);
                                    send_ok(
                                        &mut ws,
                                        id,
                                        json!({"block_id": "block:listen1", "revision": 1}),
                                    )
                                    .await;
                                }
                                "com.superlogical.tunnel.info" => {
                                    send_ok(
                                        &mut ws,
                                        id,
                                        json!({
                                            "flavor": "listen",
                                            "address": "127.0.0.1:18080",
                                            "client_target": format!("127.0.0.1:{dead_port}"),
                                            "connections": 0,
                                        }),
                                    )
                                    .await;

                                    // First event belongs to another client and must be ignored.
                                    ws.send(Message::text(
                                        json!({
                                            "type": "event",
                                            "seq": 2,
                                            "payload": {
                                                "type": "session_event",
                                                "payload": {
                                                    "session_id": "session:1",
                                                    "event": {
                                                        "type": "block_event",
                                                        "payload": {
                                                            "block_id": "block:listen1",
                                                            "creator_name": TUNNEL_CREATOR,
                                                            "name": "connection_requested",
                                                            "payload": {
                                                                "ref": "conn:OTHER000000000000000000000",
                                                                "peer": "127.0.0.1:50000",
                                                                "client": "client:other",
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        })
                                        .to_string(),
                                    ))
                                    .await
                                    .unwrap();

                                    // Second event belongs to us (`client:test`).
                                    ws.send(Message::text(
                                        json!({
                                            "type": "event",
                                            "seq": 3,
                                            "payload": {
                                                "type": "session_event",
                                                "payload": {
                                                    "session_id": "session:1",
                                                    "event": {
                                                        "type": "block_event",
                                                        "payload": {
                                                            "block_id": "block:listen1",
                                                            "creator_name": TUNNEL_CREATOR,
                                                            "name": "connection_requested",
                                                            "payload": {
                                                                "ref": "conn:MINE0000000000000000000000",
                                                                "peer": "127.0.0.1:50001",
                                                                "client": "client:test",
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        })
                                        .to_string(),
                                    ))
                                    .await
                                    .unwrap();
                                }
                                "data.connect" => {
                                    assert_eq!(
                                        req["payload"]["data_ref_id"],
                                        "conn:MINE0000000000000000000000"
                                    );
                                    assert_eq!(req["payload"]["subprotocol"], bytes::SUBPROTOCOL);
                                    send_ok(&mut ws, id, json!({"ticket": test_ticket()})).await;
                                }
                                "block.close" => {
                                    send_ok(
                                        &mut ws,
                                        id,
                                        json!({"block_id": "block:listen1", "revision": 2}),
                                    )
                                    .await;
                                    break;
                                }
                                other => panic!("unexpected method: {other}"),
                            }
                        }
                    } else if path == "/api/data" {
                        let _ = ws.next().await; // HELLO
                        ws.send(Message::Binary(welcome_frame([2u8; 16], 2).into()))
                            .await
                            .unwrap();

                        let Some(Ok(Message::Close(Some(frame)))) = ws.next().await else {
                            panic!("expected cancel close frame");
                        };
                        assert_eq!(frame.code, CloseCode::Away);
                        assert_eq!(frame.reason.as_str(), CANCEL_REASON);
                        if let Some(tx) = canceled_tx.lock().await.take() {
                            let _ = tx.send(());
                        }
                    }
                });
            }
        });

        let mut mgr = ForwardManager::new();
        let spec =
            parse_forward_spec(Direction::Remote, &format!("18080:127.0.0.1:{dead_port}")).unwrap();
        let started = mgr
            .start(
                "local".to_owned(),
                server,
                "session:1".to_owned(),
                ForwardRequest::Spec(spec),
            )
            .await
            .unwrap();

        assert_eq!(started.block_id, "block:listen1");
        assert_eq!(started.bound_listen, "127.0.0.1:18080");

        tokio::time::timeout(Duration::from_secs(3), canceled_rx)
            .await
            .expect("timed out waiting for Close(1001, data provider canceled)")
            .unwrap();

        mgr.shutdown_all(Duration::from_secs(2)).await;
        server_task.abort();
    }

    #[tokio::test]
    async fn takeover_reuses_orphaned_block_from_same_host() {
        let Some(local_label) = proto::local_client_label() else {
            return;
        };

        let (listener, server) = bind_tcp().await;
        let took_over = Arc::new(AtomicBool::new(false));
        let took_over_srv = Arc::clone(&took_over);

        let server_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_ws(stream).await;
            handshake_control(&mut ws, None).await.unwrap();

            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let req: Value = serde_json::from_str(&text).unwrap();
                let id = &req["id"];
                let method = req["method"].as_str().unwrap();
                match method {
                    "session.attach" => send_ok(&mut ws, id, json!({})).await,
                    "session.list_blocks" => {
                        send_ok(
                            &mut ws,
                            id,
                            json!({
                                "blocks": [{
                                    "block_id": "block:orphan1",
                                    "label": "fwd -L 127.0.0.1:8080:localhost:3000",
                                    "creator_name": TUNNEL_CREATOR,
                                    "flavor": FLAVOR_DIAL,
                                    "placement": "detached",
                                }]
                            }),
                        )
                        .await;
                    }
                    "session.list_clients" => {
                        send_ok(
                            &mut ws,
                            id,
                            json!({
                                "clients": [{
                                    "client_id": "client:old",
                                    "info": { "label": local_label },
                                    "connection_state": "lost",
                                }]
                            }),
                        )
                        .await;
                    }
                    "com.superlogical.tunnel.info" => {
                        send_ok(
                            &mut ws,
                            id,
                            json!({
                                "flavor": "dial",
                                "target": "localhost:3000",
                                "client_address": "127.0.0.1:8080",
                                "last_owner": "client:old",
                                "connections": 0,
                            }),
                        )
                        .await;
                    }
                    "session.own_block" => {
                        assert_eq!(req["payload"]["block_ids"], json!(["block:orphan1"]));
                        assert_eq!(req["payload"]["mode"], "take");
                        took_over_srv.store(true, Ordering::SeqCst);
                        send_ok(
                            &mut ws,
                            id,
                            json!({"owners": {"block:orphan1": "client:test"}}),
                        )
                        .await;
                    }
                    "session.new_block" => {
                        panic!("session.new_block should not be called when takeover succeeds");
                    }
                    "block.close" => {
                        send_ok(
                            &mut ws,
                            id,
                            json!({"block_id": "block:orphan1", "revision": 2}),
                        )
                        .await;
                        break;
                    }
                    other => panic!("unexpected method: {other}"),
                }
            }
        });

        let mut mgr = ForwardManager::new();
        let spec = parse_forward_spec(Direction::Local, "0:localhost:3000").unwrap();
        let started = mgr
            .start(
                "local".to_owned(),
                server,
                "session:1".to_owned(),
                ForwardRequest::Spec(spec),
            )
            .await
            .unwrap();

        assert_eq!(started.block_id, "block:orphan1");
        assert!(took_over.load(Ordering::SeqCst));

        mgr.shutdown_all(Duration::from_secs(2)).await;
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn older_server_without_tunnel_creator_returns_clear_error() {
        let (listener, server) = bind_tcp().await;

        let server_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_ws(stream).await;
            handshake_control(&mut ws, None).await.unwrap();

            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let req: Value = serde_json::from_str(&text).unwrap();
                let id = &req["id"];
                let method = req["method"].as_str().unwrap();
                match method {
                    "session.attach" => send_ok(&mut ws, id, json!({})).await,
                    "session.list_blocks" => {
                        send_err(&mut ws, id, "method_not_found", "unknown method", 404).await;
                    }
                    "session.new_block" => {
                        send_err(&mut ws, id, "not_found", "unknown flavor", 404).await;
                        break;
                    }
                    other => panic!("unexpected method: {other}"),
                }
            }
        });

        let mut mgr = ForwardManager::new();
        let spec = parse_forward_spec(Direction::Local, "0:localhost:3000").unwrap();
        let err = mgr
            .start(
                "old".to_owned(),
                server,
                "session:1".to_owned(),
                ForwardRequest::Spec(spec),
            )
            .await
            .unwrap_err();

        assert!(
            err.to_string().contains(
                "this server does not support port forwarding (missing com.superlogical.tunnel)"
            ),
            "unexpected error: {err:#}"
        );
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn list_server_forwards_classifies_active_away_and_orphaned() {
        let (listener, server) = bind_tcp().await;

        let server_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_ws(stream).await;
            handshake_control(&mut ws, None).await.unwrap();

            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let req: Value = serde_json::from_str(&text).unwrap();
                let id = &req["id"];
                let method = req["method"].as_str().unwrap();
                match method {
                    "session.attach_all" => {
                        send_ok(
                            &mut ws,
                            id,
                            json!({
                                "sessions": [
                                    {"session_id": "session:1", "label": "dev"}
                                ]
                            }),
                        )
                        .await;
                    }
                    "session.list_blocks" => {
                        send_ok(
                            &mut ws,
                            id,
                            json!({
                                "blocks": [
                                    {
                                        "block_id": "block:term",
                                        "label": "zsh",
                                        "creator_name": "com.superlogical.terminal",
                                        "placement": "window",
                                    },
                                    {
                                        "block_id": "block:active",
                                        "label": "fwd -L 8080:localhost:3000",
                                        "creator_name": TUNNEL_CREATOR,
                                        "flavor": FLAVOR_DIAL,
                                        "placement": "detached",
                                        "owner": "client:1",
                                    },
                                    {
                                        "block_id": "block:away",
                                        "label": "fwd -R 9000:127.0.0.1:4000",
                                        "creator_name": TUNNEL_CREATOR,
                                        "flavor": FLAVOR_LISTEN,
                                        "placement": "detached",
                                    },
                                    {
                                        "block_id": "block:orphan",
                                        "label": "fwd ssh-agent",
                                        "creator_name": TUNNEL_CREATOR,
                                        "flavor": FLAVOR_LISTEN,
                                        "placement": "detached",
                                    },
                                ]
                            }),
                        )
                        .await;
                    }
                    "session.list_clients" => {
                        send_ok(
                            &mut ws,
                            id,
                            json!({
                                "clients": [
                                    {
                                        "client_id": "client:1",
                                        "info": {"label": "laptop"},
                                        "connection_state": "connected",
                                    },
                                    {
                                        "client_id": "client:2",
                                        "info": {"label": "desktop"},
                                        "connection_state": "lost",
                                    },
                                ]
                            }),
                        )
                        .await;
                    }
                    "com.superlogical.tunnel.info" => {
                        let block_id = req["payload"]["block_id"].as_str().unwrap();
                        let info = match block_id {
                            "block:active" => json!({
                                "flavor": "dial",
                                "client_address": "127.0.0.1:8080",
                                "target": "localhost:3000",
                                "connections": 2,
                            }),
                            "block:away" => json!({
                                "flavor": "listen",
                                "address": "127.0.0.1:9000",
                                "client_target": "127.0.0.1:4000",
                                "last_owner": "client:2",
                                "connections": 0,
                            }),
                            "block:orphan" => json!({
                                "flavor": "listen",
                                "ssh_agent": true,
                                "address": "/tmp/agent.sock",
                                "client_target": "/Users/me/.ssh/agent.sock",
                                "last_owner": "client:gone",
                                "connections": 1,
                            }),
                            other => panic!("unexpected block_id: {other}"),
                        };
                        send_ok(&mut ws, id, info).await;
                    }
                    other => panic!("unexpected method: {other}"),
                }
            }
        });

        let (mut ctrl, _events) = Control::connect(&server, None).await.unwrap();
        let forwards = list_server_forwards(&mut ctrl, Some("prod"), None)
            .await
            .unwrap();
        assert_eq!(forwards.len(), 3);

        assert_eq!(forwards[0].server.as_deref(), Some("prod"));
        assert_eq!(forwards[0].session_id, "session:1");
        assert_eq!(forwards[0].session_label, "dev");
        assert_eq!(forwards[0].block_id, "block:active");
        assert_eq!(forwards[0].state, ForwardState::Active);
        assert_eq!(forwards[0].state.as_str(), "active");
        assert_eq!(forwards[0].direction(), "client -> server");
        assert_eq!(forwards[0].client.as_deref(), Some("laptop"));
        assert_eq!(forwards[0].listen.as_deref(), Some("127.0.0.1:8080"));
        assert_eq!(forwards[0].connect.as_deref(), Some("localhost:3000"));
        assert_eq!(forwards[0].connections, 2);
        assert!(!forwards[0].ssh_agent);

        assert_eq!(forwards[1].block_id, "block:away");
        assert_eq!(forwards[1].state, ForwardState::Away);
        assert_eq!(forwards[1].state.as_str(), "away");
        assert_eq!(forwards[1].direction(), "server -> client");
        assert_eq!(forwards[1].client.as_deref(), Some("desktop"));
        assert_eq!(forwards[1].listen.as_deref(), Some("127.0.0.1:9000"));
        assert_eq!(forwards[1].connect.as_deref(), Some("127.0.0.1:4000"));
        assert_eq!(forwards[1].connections, 0);

        assert_eq!(forwards[2].block_id, "block:orphan");
        assert_eq!(forwards[2].state, ForwardState::Orphaned);
        assert_eq!(forwards[2].state.as_str(), "orphaned");
        assert_eq!(forwards[2].direction(), "server -> client");
        assert!(forwards[2].ssh_agent);
        assert_eq!(forwards[2].client.as_deref(), Some("client:gone"));
        assert_eq!(forwards[2].listen.as_deref(), Some("/tmp/agent.sock"));
        assert_eq!(
            forwards[2].connect.as_deref(),
            Some("/Users/me/.ssh/agent.sock")
        );
        assert_eq!(forwards[2].connections, 1);

        drop(ctrl);
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn bind_local_listener_prefers_same_port_and_falls_back_when_in_use() {
        let probe = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let preferred_port = probe.local_addr().unwrap().port();

        // While `preferred_port` is occupied, fallback binds an ephemeral port.
        let endpoint = Endpoint::Tcp {
            host: "127.0.0.1".to_owned(),
            port: preferred_port,
        };
        let (fallback_listener, fallback_bound) =
            bind_local_listener(&endpoint, true).await.unwrap();
        assert_ne!(fallback_bound, format!("127.0.0.1:{preferred_port}"));
        drop(fallback_listener);

        // Once `preferred_port` is free, it binds the same port directly.
        drop(probe);
        let (_direct_listener, direct_bound) = bind_local_listener(&endpoint, true).await.unwrap();
        assert_eq!(direct_bound, format!("127.0.0.1:{preferred_port}"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bind_local_listener_unix_socket_is_private_atomic_and_cleaned_up() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("zr-{}", crate::rex::random_hex(4)));
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("test.sock");
        let endpoint = Endpoint::Unix {
            path: sock_path.to_string_lossy().into_owned(),
        };

        let (listener, bound) = bind_local_listener(&endpoint, false).await.unwrap();
        assert_eq!(bound, sock_path.to_string_lossy());

        let meta = std::fs::symlink_metadata(&sock_path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);

        let entries: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            !entries.iter().any(|name| name.starts_with(".zx")),
            "staging dir left behind: {entries:?}"
        );

        let client_fut = tokio::net::UnixStream::connect(&sock_path);
        let accept_fut = listener.accept();
        let (client, accepted) = tokio::join!(client_fut, accept_fut);
        assert!(client.is_ok());
        assert!(accepted.is_ok());

        drop(listener);
        assert!(!sock_path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn forward_manager_pools_session_control_and_notifies_on_block_closed() {
        use std::sync::atomic::AtomicUsize;

        let (listener, server) = bind_tcp().await;
        let control_conns = Arc::new(AtomicUsize::new(0));
        let next_block = Arc::new(AtomicUsize::new(0));
        let closed_blocks = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
        let emit_server_close = Arc::new(Notify::new());

        let control_conns_srv = Arc::clone(&control_conns);
        let next_block_srv = Arc::clone(&next_block);
        let closed_blocks_srv = Arc::clone(&closed_blocks);
        let emit_server_close_srv = Arc::clone(&emit_server_close);

        let server_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut path = String::new();
            let mut ws = accept_ws_with(stream, |req| {
                path = req.uri().path().to_owned();
            })
            .await;
            assert_eq!(path, "/api/control");
            control_conns_srv.fetch_add(1, Ordering::SeqCst);
            handshake_control(&mut ws, None).await.unwrap();

            loop {
                tokio::select! {
                    () = emit_server_close_srv.notified() => {
                        ws.send(Message::text(
                            json!({
                                "type": "event",
                                "seq": 10,
                                "payload": {
                                    "type": "session_event",
                                    "payload": {
                                        "session_id": "session:1",
                                        "event": {
                                            "type": "block_closed",
                                            "payload": {
                                                "block_id": "block:2",
                                            }
                                        }
                                    }
                                }
                            })
                            .to_string(),
                        ))
                        .await
                        .unwrap();
                    }
                    msg = ws.next() => {
                        let Some(Ok(Message::Text(text))) = msg else {
                            break;
                        };
                        let req: Value = serde_json::from_str(&text).unwrap();
                        let id = &req["id"];
                        let method = req["method"].as_str().unwrap();
                        match method {
                            "session.attach" => send_ok(&mut ws, id, json!({})).await,
                            "session.list_blocks" => {
                                send_ok(&mut ws, id, json!({"blocks": []})).await
                            }
                            "session.new_block" => {
                                let n = next_block_srv.fetch_add(1, Ordering::SeqCst) + 1;
                                send_ok(
                                    &mut ws,
                                    id,
                                    json!({"block_id": format!("block:{n}"), "revision": 1}),
                                )
                                .await;
                            }
                            "block.close" => {
                                let block_id = req["payload"]["block_id"]
                                    .as_str()
                                    .unwrap()
                                    .to_owned();
                                closed_blocks_srv.lock().await.push(block_id.clone());
                                send_ok(
                                    &mut ws,
                                    id,
                                    json!({"block_id": block_id, "revision": 2}),
                                )
                                .await;
                            }
                            other => panic!("unexpected method: {other}"),
                        }
                    }
                }
            }
        });

        let mut manager = ForwardManager::new();
        let changed = manager.changed_notifier();

        let req1 = ForwardRequest::Spec(
            parse_forward_spec(Direction::Local, "127.0.0.1:0:localhost:3001").unwrap(),
        );
        let req2 = ForwardRequest::Spec(
            parse_forward_spec(Direction::Local, "127.0.0.1:0:localhost:3002").unwrap(),
        );

        let started1 = manager
            .start(
                "srv".to_owned(),
                server.clone(),
                "session:1".to_owned(),
                req1,
            )
            .await
            .unwrap();
        let started2 = manager
            .start(
                "srv".to_owned(),
                server.clone(),
                "session:1".to_owned(),
                req2,
            )
            .await
            .unwrap();
        assert_eq!(started1.block_id, "block:1");
        assert_eq!(started2.block_id, "block:2");
        assert_eq!(control_conns.load(Ordering::SeqCst), 1);
        assert_eq!(manager.active_count(), 2);

        // Stop the first forward; the second must remain active on the same pooled connection.
        manager.stop("block:1").await.unwrap();
        assert_eq!(manager.active_count(), 1);
        assert!(manager.is_owned("block:2"));
        assert!(!manager.is_owned("block:1"));
        assert_eq!(closed_blocks.lock().await.as_slice(), ["block:1"]);
        assert_eq!(control_conns.load(Ordering::SeqCst), 1);

        // Wait on changed_notifier for server-side block_closed on block:2.
        let pruned = tokio::time::timeout(Duration::from_secs(2), async {
            emit_server_close.notify_one();
            loop {
                let notified = changed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let items = manager.prune_finished();
                if !items.is_empty() {
                    break items;
                }
                notified.await;
            }
        })
        .await
        .expect("changed_notifier should fire promptly on server-side block_closed");

        assert_eq!(pruned, vec!["block:2".to_owned()]);
        assert_eq!(manager.active_count(), 0);

        manager.shutdown_all(Duration::from_secs(1)).await;
        drop(manager);
        let _ = tokio::time::timeout(Duration::from_secs(2), server_task).await;
    }
}
