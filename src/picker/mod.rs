//! The `zrex pick` picker: one model in a message loop.
//!
//! `runtime` turns terminal input, timers, and finished work into `app::Msg`
//! values. `App::update` applies a message and pushes the `app::Effect` values
//! for the I/O that the model does not do itself. `runtime` paints when
//! `update` reports a change, runs the effects in order, and sends their
//! results back as messages.
//!
//! Only `update` applies a message to the model, and only `Listing::of` derives
//! a frame from it, so key handling and drawing cannot disagree.
//! `App::prepare` keeps the scroll origins and matches of each painted frame
//! for the keys that follow.

mod app;
mod forwards;
mod keys;
mod listing;
mod manage;
mod model;
mod runtime;
mod screen;
mod style;
mod theme;
mod tree;
mod view;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::rc::Rc;

use anyhow::{Context, Result, bail};
use futures_util::{StreamExt, future::join_all, stream::FuturesUnordered};
use tokio::time::{Duration, Instant, timeout, timeout_at};

use crate::app as client;
use crate::config::{self, DISCOVERY_TIME, DetachKey, PickerLayout, Server, ServerConfig};
use crate::discovery::{
    DiscoveryStream, LocalDiscovery, NO_SERVER_FOUND, ProbeOutcome, probe_local,
};
use crate::forward::browser;
use crate::forward::store::{ForwardLock, ForwardStore, PersistedForward};
use crate::forward::tunnel::{ForwardEntry, ForwardManager, finish_server_forwards_from_blocks};
use crate::rex::{BlockRef, CONNECT_TIME, ServerAddress, control::Control};
use crate::session;
use crate::text::{clean_one_line, clean_truncated};

use app::{App, AttachOutcome, AttachSelection, Feedback, FocusTarget, ForwardOutcome};
use model::{Target, label_or_id, status_summary, targets};
use runtime::RunExit;

type PickerDiscoveryStream<'a> = DiscoveryStream<'a, ServerDiscovery>;

#[derive(Clone)]
struct LoadedServers {
    servers: Vec<Server>,
    local_discovery: LocalDiscovery,
    has_configured_sources: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct ServerDiscovery {
    sessions: Vec<(String, String)>,
    targets: Vec<Target>,
    missing_views: usize,
    forwards: Vec<ForwardEntry>,
}

#[derive(Clone, Copy, Debug)]
struct FailureBackoff {
    consecutive: u32,
    retry_after: Instant,
}

pub(super) struct DiscoveryPool {
    connections: HashMap<ServerAddress, Control>,
    backoff: HashMap<ServerAddress, FailureBackoff>,
}

impl DiscoveryPool {
    pub(super) fn new() -> Self {
        Self {
            connections: HashMap::new(),
            backoff: HashMap::new(),
        }
    }

    pub(super) fn should_skip(&self, addr: &ServerAddress, silent: bool, now: Instant) -> bool {
        silent
            && self
                .backoff
                .get(addr)
                .is_some_and(|entry| now < entry.retry_after)
    }

    pub(super) fn take_connection(&mut self, addr: &ServerAddress) -> Option<Control> {
        let ctrl = self.connections.remove(addr)?;
        (!ctrl.is_lost()).then_some(ctrl)
    }

    pub(super) fn return_connection(&mut self, addr: ServerAddress, ctrl: Control) {
        self.backoff.remove(&addr);
        if !ctrl.is_lost() {
            self.connections.insert(addr, ctrl);
        }
    }

    pub(super) fn record_failure(&mut self, addr: ServerAddress, now: Instant) {
        self.connections.remove(&addr);
        let consecutive = self
            .backoff
            .get(&addr)
            .map_or(1, |entry| entry.consecutive.saturating_add(1));
        let secs = 3u64
            .saturating_mul(1u64 << consecutive.saturating_sub(1).min(4))
            .min(30);
        self.backoff.insert(
            addr,
            FailureBackoff {
                consecutive,
                retry_after: now + Duration::from_secs(secs),
            },
        );
    }

    pub(super) fn clear_connections(&mut self) {
        self.connections.clear();
    }
}

fn start_discovery_pooled(
    loaded: &LoadedServers,
    silent: bool,
    pool: Rc<RefCell<DiscoveryPool>>,
) -> PickerDiscoveryStream<'static> {
    let servers = loaded.servers.clone();
    let local_discovery = loaded.local_discovery;
    let deadline = Instant::now() + DISCOVERY_TIME;
    new_pooled_discovery_stream(
        servers,
        local_discovery,
        async move |excluded| probe_local(local_discovery, excluded).await,
        deadline,
        silent,
        pool,
    )
}

fn new_pooled_discovery_stream<'a, F>(
    servers: Vec<Server>,
    local_discovery: LocalDiscovery,
    local_probe: F,
    deadline: Instant,
    silent: bool,
    pool: Rc<RefCell<DiscoveryPool>>,
) -> PickerDiscoveryStream<'a>
where
    F: AsyncFnOnce(&[ServerAddress]) -> Result<Option<(ServerAddress, Control)>> + 'a,
{
    DiscoveryStream::new_with_runner(
        servers,
        local_discovery,
        local_probe,
        deadline,
        |server, mut ctrl, deadline| async move {
            discover_server_with_forwards(&mut ctrl, &server, deadline).await
        },
        move |server, deadline| {
            let pool = Rc::clone(&pool);
            async move {
                if pool
                    .borrow()
                    .should_skip(&server.address, silent, Instant::now())
                {
                    return ProbeOutcome::Skipped;
                }

                let cached = pool.borrow_mut().take_connection(&server.address);
                if let Some(mut ctrl) = cached {
                    if let Ok(value) =
                        discover_server_with_forwards(&mut ctrl, &server, deadline).await
                    {
                        pool.borrow_mut()
                            .return_connection(server.address.clone(), ctrl);
                        return ProbeOutcome::Connected { server, value };
                    }
                    drop(ctrl);
                }

                match timeout_at(
                    deadline,
                    Control::connect_once(&server.address, None, CONNECT_TIME),
                )
                .await
                .context("discovery timed out")
                {
                    Ok(Ok((mut ctrl, _events))) => {
                        match discover_server_with_forwards(&mut ctrl, &server, deadline).await {
                            Ok(value) => {
                                pool.borrow_mut()
                                    .return_connection(server.address.clone(), ctrl);
                                ProbeOutcome::Connected { server, value }
                            }
                            Err(error) => {
                                pool.borrow_mut()
                                    .record_failure(server.address.clone(), Instant::now());
                                ProbeOutcome::Failed {
                                    server: Some(server),
                                    error,
                                }
                            }
                        }
                    }
                    Ok(Err(error)) | Err(error) => {
                        pool.borrow_mut()
                            .record_failure(server.address.clone(), Instant::now());
                        ProbeOutcome::Failed {
                            server: Some(server),
                            error,
                        }
                    }
                }
            }
        },
    )
}

#[cfg(test)]
fn new_discovery_stream<'a, F>(
    servers: Vec<Server>,
    local_discovery: LocalDiscovery,
    local_probe: F,
    deadline: Instant,
) -> PickerDiscoveryStream<'a>
where
    F: AsyncFnOnce(&[ServerAddress]) -> Result<Option<(ServerAddress, Control)>> + 'a,
{
    DiscoveryStream::new(
        servers,
        local_discovery,
        local_probe,
        deadline,
        "discovery timed out",
        |server, mut ctrl, deadline| async move {
            discover_server_with_forwards(&mut ctrl, &server, deadline).await
        },
    )
}

fn missing_views_warning(server_name: &str, missing_views: usize) -> Option<String> {
    (missing_views > 0)
        .then(|| format!("{server_name}: could not list windows for {missing_views} session(s)"))
}

fn capitalize_first(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn format_prefixed_error(prefix: &str, error: &anyhow::Error) -> String {
    format!("{prefix}: {}", clean_one_line(&format!("{error:#}")))
}

/// Returns `None` when the user asked to quit zrex from the attached block.
fn classify_attach_result(
    error_prefix: &str,
    server_name: String,
    result: Result<client::AttachExit>,
) -> Option<AttachOutcome> {
    Some(match result {
        Ok(client::AttachExit::Detached {
            double_detach: true,
            ..
        })
        | Ok(client::AttachExit::Cancelled { quit: true }) => return None,
        Ok(client::AttachExit::Cancelled { quit: false }) => AttachOutcome::Return {
            focus: None,
            feedback: None,
        },
        Ok(client::AttachExit::Detached {
            session_id,
            block_id,
            double_detach: false,
        }) => AttachOutcome::Return {
            focus: Some(FocusTarget {
                server_name,
                session_id,
                block_id,
            }),
            feedback: None,
        },
        Ok(exit @ (client::AttachExit::BlockClosed | client::AttachExit::SessionClosed)) => {
            AttachOutcome::with_feedback(
                capitalize_first(exit.closed_message().expect("closed exit has message")),
                false,
            )
        }
        Err(error) => {
            AttachOutcome::with_feedback(format_prefixed_error(error_prefix, &error), true)
        }
    })
}

async fn execute_attach(
    app: &App,
    selection: AttachSelection,
    detach_key: DetachKey,
) -> (&'static str, String, Result<client::AttachExit>) {
    match selection {
        AttachSelection::Existing(index) => {
            let target = &app.targets[index];
            let server = &app.servers[target.server_index];
            let name = clean_one_line(&server.name);
            let res = client::attach_existing(
                &server.address,
                &target.session_id,
                &target.block_id,
                detach_key,
            )
            .await;
            ("Attach failed", name, res)
        }
        AttachSelection::NewSession {
            server_index,
            label,
        } => {
            let server = &app.servers[server_index];
            let name = clean_one_line(&server.name);
            let res =
                client::attach_new_session(&server.address, label.as_deref(), detach_key).await;
            ("Create session failed", name, res)
        }
        AttachSelection::NewWindow {
            session_index,
            label,
        } => {
            let session = &app.sessions[session_index];
            let server = &app.servers[session.server_index];
            let name = clean_one_line(&server.name);
            let res = client::attach_new_window(
                &server.address,
                &session.session_id,
                label.as_deref(),
                detach_key,
            )
            .await;
            ("Create window failed", name, res)
        }
    }
}

const FORWARDS_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

const FORWARDS_ACTION_TIMEOUT: Duration = Duration::from_secs(15);

struct PickerForwards {
    manager: ForwardManager,
    store: ForwardStore,
    lock: Option<ForwardLock>,
    restored_servers: HashSet<String>,
    persisted_by_block: HashMap<String, PersistedForward>,
    startup_warning: Option<String>,
}

impl PickerForwards {
    fn open() -> Self {
        let mut warnings = Vec::new();
        let store = match ForwardStore::load_default() {
            Ok(store) => store,
            Err(err) => {
                warnings.push(format_prefixed_error("Saved forwards unavailable", &err));
                ForwardStore::empty()
            }
        };
        let lock = match ForwardLock::try_acquire() {
            Ok(Some(lock)) => Some(lock),
            Ok(None) => {
                if !store.is_empty() {
                    warnings
                        .push("Saved port forwards are active in another zrex instance".to_owned());
                }
                None
            }
            Err(err) => {
                warnings.push(format_prefixed_error("Forward lock unavailable", &err));
                None
            }
        };
        Self {
            manager: ForwardManager::new(),
            store,
            lock,
            restored_servers: HashSet::new(),
            persisted_by_block: HashMap::new(),
            startup_warning: (!warnings.is_empty()).then(|| warnings.join("; ")),
        }
    }

    fn ensure_lock(&mut self) -> Result<bool> {
        if self.lock.is_some() {
            return Ok(true);
        }
        if let Some(lock) = ForwardLock::try_acquire()? {
            self.lock = Some(lock);
            return Ok(true);
        }
        Ok(false)
    }

    /// Reports a finished action with the forwards that still run.
    fn outcome(&mut self, feedback: Option<Feedback>, mut closed: Vec<String>) -> ForwardOutcome {
        // No later tick reports what this prunes.
        closed.extend(self.manager.prune_finished());
        ForwardOutcome {
            feedback,
            loaded: None,
            closed,
            active: self.manager.active_count(),
        }
    }

    fn record_started(&mut self, block_id: String, persisted: PersistedForward) -> Option<String> {
        self.persisted_by_block.insert(block_id, persisted.clone());
        self.store
            .upsert(persisted)
            .err()
            .map(|err| format_prefixed_error("Could not save forward", &err))
    }

    fn forget_closed(
        &mut self,
        server_name: &str,
        block_id: &str,
        entry: Option<&ForwardEntry>,
    ) -> Option<String> {
        if let Some(persisted) = self.persisted_by_block.remove(block_id) {
            return self
                .store
                .remove(&persisted)
                .err()
                .map(|err| format_prefixed_error("Could not update saved forwards", &err));
        }
        if let Some(entry) = entry {
            return self
                .store
                .remove_matching_entry(server_name, entry)
                .err()
                .map(|err| format_prefixed_error("Could not update saved forwards", &err));
        }
        None
    }

    async fn restore_for_server(
        &mut self,
        server: &Server,
        live_session_ids: &HashSet<String>,
    ) -> Option<Feedback> {
        self.lock.as_ref()?;
        let server_name = server.name.clone();
        if !self.restored_servers.insert(server_name.clone()) {
            return None;
        }

        let live_sessions: HashSet<&str> = live_session_ids.iter().map(String::as_str).collect();
        let _ = self
            .store
            .prune_missing_sessions(&server_name, &live_sessions);

        let saved = self.store.for_server(&server_name);
        if saved.is_empty() {
            return None;
        }

        let ssh_auth_sock = std::env::var_os("SSH_AUTH_SOCK")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);

        let mut restored = 0usize;
        let mut errors = Vec::new();
        for item in saved {
            let Some(request) = item.to_request(ssh_auth_sock.as_deref()) else {
                errors.push("SSH_AUTH_SOCK is not set".to_owned());
                continue;
            };
            match timeout(
                FORWARDS_ACTION_TIMEOUT,
                self.manager.start(
                    server_name.clone(),
                    server.address.clone(),
                    item.session_id.clone(),
                    request,
                ),
            )
            .await
            {
                Ok(Ok(started)) => {
                    self.persisted_by_block.insert(started.block_id, item);
                    restored += 1;
                }
                Ok(Err(err)) => errors.push(clean_one_line(&format!("{err:#}"))),
                Err(_) => errors.push("timed out starting forward".to_owned()),
            }
        }

        if !errors.is_empty() {
            let summary = if restored > 0 {
                format!(
                    "Restored {restored} forward(s); {} failed ({})",
                    errors.len(),
                    errors[0]
                )
            } else {
                format!(
                    "Could not restore {} forward(s) ({})",
                    errors.len(),
                    errors[0]
                )
            };
            Some(Feedback {
                text: summary,
                is_error: true,
            })
        } else if restored > 0 {
            let plural = if restored == 1 { "" } else { "s" };
            Some(Feedback {
                text: format!("Restored {restored} port forward{plural}"),
                is_error: false,
            })
        } else {
            None
        }
    }
}

async fn wait_for_termination_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        let mut sighup = signal(SignalKind::hangup()).ok();
        let term = async {
            if let Some(ref mut s) = sigterm {
                let _ = s.recv().await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let hup = async {
            if let Some(ref mut s) = sighup {
                let _ = s.recv().await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            _ = term => {}
            _ = hup => {}
        }
    }
    #[cfg(not(unix))]
    {
        std::future::pending::<()>().await;
    }
}

pub async fn run(
    server_config: &ServerConfig,
    detach_key: DetachKey,
    layout: PickerLayout,
) -> Result<()> {
    client::ensure_terminal()?;
    let loaded = load_servers(server_config).await?;
    let forwards = Rc::new(tokio::sync::Mutex::new(PickerForwards::open()));
    let result = tokio::select! {
        res = runtime::run(&loaded, detach_key, layout, Rc::clone(&forwards)) => res,
        _ = wait_for_termination_signal() => Ok(RunExit::Quit),
    };
    forwards
        .lock()
        .await
        .manager
        .shutdown_all(FORWARDS_SHUTDOWN_TIMEOUT)
        .await;
    match result? {
        RunExit::Quit => Ok(()),
        RunExit::NoServer => bail!("{NO_SERVER_FOUND}"),
    }
}

fn server_gone() -> Feedback {
    Feedback {
        text: "Selected server is no longer available".to_owned(),
        is_error: true,
    }
}

fn open_browser_url(url: &str) -> Feedback {
    let browser_env = std::env::var("BROWSER").ok();
    match browser::open_url(url, browser_env.as_deref()) {
        Ok(()) => Feedback {
            text: format!("Opened {url}"),
            is_error: false,
        },
        Err(err) => Feedback {
            text: format_prefixed_error("Browser open failed", &err),
            is_error: true,
        },
    }
}

fn ensure_forward_lock(forwards: &mut PickerForwards) -> Option<Feedback> {
    let text = match forwards.ensure_lock() {
        Ok(true) => return None,
        Ok(false) => "Port forwarding is locked by another zrex instance".to_owned(),
        Err(err) => format_prefixed_error("Could not lock forwards", &err),
    };
    Some(Feedback {
        text,
        is_error: true,
    })
}

fn format_browser_url_for_listen(listen_addr: &str) -> Option<String> {
    if listen_addr.is_empty()
        || listen_addr.contains('/')
        || listen_addr.starts_with('~')
        || listen_addr
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return None;
    }
    let (host, port_str) = if let Some(rest) = listen_addr.strip_prefix('[') {
        let (h, p) = rest.split_once("]:")?;
        (h, p)
    } else {
        listen_addr.rsplit_once(':')?
    };
    let port: u16 = port_str.parse().ok()?;
    let display_host = match host {
        "" | "0.0.0.0" | "*" => "127.0.0.1",
        "::" => "::1",
        other => other,
    };
    if display_host.contains(':') {
        Some(format!("http://[{display_host}]:{port}"))
    } else {
        Some(format!("http://{display_host}:{port}"))
    }
}

#[cfg(test)]
async fn discover_all<F>(
    servers: Vec<Server>,
    local_discovery: LocalDiscovery,
    local_probe: F,
    deadline: Instant,
) -> App
where
    F: AsyncFnOnce(&[ServerAddress]) -> Result<Option<(ServerAddress, Control)>>,
{
    let mut stream = new_discovery_stream(servers, local_discovery, local_probe, deadline);
    let mut app = App::new(Vec::new(), Vec::new(), Vec::new());
    while let Some(event) = stream.next().await {
        apply_event(&mut app, event);
    }
    app
}

#[cfg(test)]
fn has_no_sources(app: &mut App, has_configured_sources: bool) -> bool {
    app.has_configured_sources = has_configured_sources;
    app.has_no_sources()
}

#[cfg(test)]
fn apply_event(app: &mut App, event: app::ServerDiscoveryEvent) {
    let msg = app::DiscoveryMsg::Server {
        epoch: app.discovery_epoch,
        event,
        pending: Vec::new(),
    };
    app.update(app::Msg::Discovery(msg), &mut Vec::new());
}

async fn load_servers(server_config: &ServerConfig) -> Result<LoadedServers> {
    if let ServerConfig::Explicit(target) = server_config {
        if config::is_builtin_local(target) {
            return Ok(LoadedServers {
                servers: Vec::new(),
                local_discovery: LocalDiscovery::Required,
                has_configured_sources: true,
            });
        }
        if target.is_empty() || target.contains("://") {
            return Ok(LoadedServers {
                servers: vec![config::resolve_server(target).await?.server],
                local_discovery: LocalDiscovery::None,
                has_configured_sources: true,
            });
        }
    }

    let config = config::load_config()?;
    load_servers_with(server_config, &config, ServerAddress::local_or_loopback).await
}

async fn load_servers_with<F, Fut>(
    server_config: &ServerConfig,
    config: &config::Config,
    local: F,
) -> Result<LoadedServers>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = ServerAddress>,
{
    if let ServerConfig::Explicit(target) = server_config {
        if config::is_builtin_local(target) {
            return Ok(LoadedServers {
                servers: Vec::new(),
                local_discovery: LocalDiscovery::Required,
                has_configured_sources: true,
            });
        }
        return Ok(LoadedServers {
            servers: vec![
                config::resolve_server_with(config, target, local)
                    .await?
                    .server,
            ],
            local_discovery: LocalDiscovery::None,
            has_configured_sources: true,
        });
    }

    let saved = config::parse_saved_servers(config, "pick");
    let mut servers = saved.servers;
    match server_config {
        ServerConfig::Explicit(_) => unreachable!(),
        ServerConfig::Env(target) => {
            let local_discovery = if config::is_builtin_local(target) {
                LocalDiscovery::Required
            } else {
                match config::resolve_server_with(config, target, local).await {
                    Ok(mut resolved)
                        if !servers
                            .iter()
                            .any(|saved| saved.address == resolved.server.address) =>
                    {
                        if !resolved.named {
                            resolved.server.name = "REX_SERVER".to_owned();
                        }
                        servers.insert(0, resolved.server);
                    }
                    Ok(_) => {}
                    Err(error) => eprintln!("zrex pick: {}", clean_one_line(&format!("{error:#}"))),
                }
                LocalDiscovery::None
            };
            Ok(LoadedServers {
                servers,
                local_discovery,
                has_configured_sources: true,
            })
        }
        ServerConfig::Default => Ok(LoadedServers {
            servers,
            local_discovery: LocalDiscovery::Optional,
            has_configured_sources: saved.configured > 0,
        }),
    }
}

async fn discover_with_control(
    ctrl: &mut Control,
    server: &Server,
    deadline: Instant,
) -> Result<ServerDiscovery> {
    let entries = timeout_at(deadline, session::list_all(ctrl))
        .await
        .context("discovery timed out")??;

    // Send all view requests before waiting, so one slow session does not
    // prevent other sessions on the same server from appearing.
    let mut sessions = Vec::new();
    let mut views = FuturesUnordered::new();
    for entry in &entries {
        let id = session::id_of(entry);
        if id.is_empty() {
            continue;
        }
        let session_index = sessions.len();
        let session_label = label_or_id(session::label_of(entry), &id);
        sessions.push((id.clone(), session_label.clone()));
        let reply = session::start_view(ctrl, &id);
        let server_name = server.name.clone();
        views.push(async move {
            let view = session::optional_reply(reply, deadline).await?;
            Some((
                session_index,
                targets(&server_name, session_index, &session_label, &id, &view),
            ))
        });
    }
    let mut missing_views = 0;
    let mut pending = Vec::new();
    while let Some(view) = views.next().await {
        if let Some((index, targets)) = view {
            // Start metadata queries as soon as this session's view arrives,
            // without waiting for other views or extending the server deadline.
            pending.push(describe_targets(ctrl, deadline, index, targets));
        } else {
            missing_views += 1;
        }
    }
    let mut groups = join_all(pending).await;
    groups.sort_unstable_by_key(|(index, _)| *index);
    Ok(ServerDiscovery {
        sessions,
        targets: groups
            .into_iter()
            .flat_map(|(_, targets)| targets)
            .collect(),
        missing_views,
        forwards: Vec::new(),
    })
}

async fn discover_server_with_forwards(
    ctrl: &mut Control,
    server: &Server,
    deadline: Instant,
) -> Result<ServerDiscovery> {
    let entries = timeout_at(deadline, session::list_all(ctrl))
        .await
        .context("discovery timed out")??;

    let mut sessions = Vec::new();
    let mut views = FuturesUnordered::new();
    let mut block_calls = Vec::new();
    for entry in &entries {
        let id = session::id_of(entry);
        if id.is_empty() {
            continue;
        }
        let session_index = sessions.len();
        let session_label = label_or_id(session::label_of(entry), &id);
        sessions.push((id.clone(), session_label.clone()));
        let reply = session::start_view(ctrl, &id);
        block_calls.push((
            id.clone(),
            session_label.clone(),
            session::start_list_blocks(ctrl, &id),
        ));
        let server_name = server.name.clone();
        views.push(async move {
            let view = session::optional_reply(reply, deadline).await?;
            Some((
                session_index,
                targets(&server_name, session_index, &session_label, &id, &view),
            ))
        });
    }

    let mut missing_views = 0;
    let mut pending_targets = Vec::new();
    while let Some(view) = views.next().await {
        if let Some((index, targets)) = view {
            pending_targets.push(describe_targets(ctrl, deadline, index, targets));
        } else {
            missing_views += 1;
        }
    }

    let (mut groups, forwards) = tokio::join!(join_all(pending_targets), async {
        if block_calls.is_empty() {
            return Vec::new();
        }
        let results = join_all(block_calls.into_iter().map(
            |(session_id, session_label, call)| async move {
                let reply = session::optional_reply(call, deadline).await?;
                let blocks = session::parse_block_records(&reply);
                (!blocks.is_empty()).then_some((session_id, session_label, blocks))
            },
        ))
        .await;
        let session_blocks: Vec<_> = results.into_iter().flatten().collect();
        if session_blocks.is_empty() {
            return Vec::new();
        }
        timeout_at(
            deadline,
            finish_server_forwards_from_blocks(ctrl, Some(&server.name), session_blocks),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default()
    });
    groups.sort_unstable_by_key(|(index, _)| *index);
    Ok(ServerDiscovery {
        sessions,
        targets: groups
            .into_iter()
            .flat_map(|(_, targets)| targets)
            .collect(),
        missing_views,
        forwards,
    })
}

fn describe_targets(
    ctrl: &mut Control,
    deadline: Instant,
    index: usize,
    mut targets: Vec<Target>,
) -> impl Future<Output = (usize, Vec<Target>)> + use<> {
    let mut requests = HashMap::new();
    for target in &targets {
        // Deduplicate metadata queries per block ID.
        requests.entry(target.block_id.clone()).or_insert_with(|| {
            let block = BlockRef::new(&target.session_id, &target.block_id);
            let title = session::start_terminal_title(ctrl, block);
            let status = session::start_terminal_program_status(ctrl, block);
            let process = session::start_terminal_process(ctrl, block);
            (title, status, process)
        });
    }
    async move {
        let details: HashMap<_, _> = join_all(requests.into_iter().map(
            |(id, (title, status, process))| async move {
                let (title, status, process) = tokio::join!(
                    session::optional_reply(title, deadline),
                    session::optional_reply(status, deadline),
                    session::optional_reply(process, deadline)
                );
                // TargetLabel already renders the foreground process in the
                // primary label column, so only show an explicit live title.
                let title = title
                    .as_ref()
                    .and_then(|reply| session::live_terminal_title(reply, process.as_ref()))
                    .map_or_else(String::new, |title| clean_truncated(title, 64));
                let status = status.as_ref().and_then(status_summary);
                let agent_process = process.as_ref().is_some_and(session::has_agent_process);
                let process = process.as_ref().and_then(session::process_name);
                (id, (title, status, process, agent_process))
            },
        ))
        .await
        .into_iter()
        .collect();
        for target in &mut targets {
            if let Some((title, status, process, agent_process)) = details.get(&target.block_id) {
                target.label = target.label_parts.format(process.as_deref());
                target.leaf_label = target.label_parts.format_leaf(process.as_deref());
                target.process.clone_from(process);
                target.title.clone_from(title);
                target.status.clone_from(status);
                target.agent_process = *agent_process;
            }
        }
        (index, targets)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::ProbeOutcome;
    use anyhow::anyhow;
    use serde_json::{Value, json};

    #[tokio::test]
    async fn discover_all_skips_absent_local_silently_and_reports_saved_server_errors() {
        use futures_util::SinkExt;
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_hdr_async;
        use tokio_tungstenite::tungstenite::Message;
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            #[allow(
                clippy::result_large_err,
                reason = "tungstenite fixes the callback error type"
            )]
            let mut ws = accept_hdr_async(stream, |req: &Request, mut res: Response| {
                if let Some(proto) = req.headers().get("Sec-WebSocket-Protocol") {
                    res.headers_mut()
                        .insert("Sec-WebSocket-Protocol", proto.clone());
                }
                Ok(res)
            })
            .await
            .unwrap();

            let _ = ws.next().await;
            ws.send(Message::text(
                json!({"type": "welcome", "api_revision": crate::rex::proto::API_REVISION})
                    .to_string(),
            ))
            .await
            .unwrap();

            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let req: Value = serde_json::from_str(&text).unwrap();
                let id = req["id"].as_str().unwrap();
                let payload = match req["method"].as_str().unwrap() {
                    "session.attach_all" => json!({
                        "sessions": [{"session_id": "session:1", "label": "work"}]
                    }),
                    "session.view" => json!({
                        "active_window_id": "window:1",
                        "windows": [{
                            "window_id": "window:1",
                            "label": "dev",
                            "focused_block_id": "block:1",
                            "layers": [{"blocks": [{"block_id": "block:1", "label": "shell"}]}]
                        }]
                    }),
                    "com.superlogical.terminal.title" => json!({"title": ""}),
                    "com.superlogical.terminal.program_status" => json!({"records": []}),
                    "com.superlogical.terminal.process" => {
                        json!({"foreground": null, "child": null})
                    }
                    "session.list_blocks" => json!({"blocks": []}),
                    other => panic!("unexpected method {other}"),
                };
                ws.send(Message::text(
                    json!({"type": "response", "id": id, "seq": 0, "payload": payload}).to_string(),
                ))
                .await
                .unwrap();
            }
        });

        // Reserve and immediately release a port so connecting to it fails fast.
        let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_addr = dead_listener.local_addr().unwrap();
        drop(dead_listener);

        let servers = vec![
            Server {
                name: "dead".to_owned(),
                address: format!("http://{dead_addr}").parse().unwrap(),
            },
            Server {
                name: "office".to_owned(),
                address: format!("http://{live_addr}").parse().unwrap(),
            },
        ];

        let app = discover_all(
            servers,
            LocalDiscovery::Optional,
            async |_| Ok(None),
            Instant::now() + DISCOVERY_TIME,
        )
        .await;

        assert_eq!(app.servers.len(), 1);
        assert_eq!(app.servers[0].name, "office");
        assert_eq!(app.sessions.len(), 1);
        assert_eq!(app.sessions[0].display_name(), "[office] work");
        assert_eq!(app.targets.len(), 1);
        assert_eq!(app.targets[0].server_index, 0);
        assert_eq!(app.targets[0].session_index, 0);
        assert_eq!(app.targets[0].label, "[office] work / 1 dev");
        assert_eq!(app.discovery_warnings.len(), 1);
        assert!(app.discovery_warnings[0].starts_with("dead: "));
    }

    #[tokio::test]
    async fn discover_all_keeps_reachable_empty_server_for_new_session_creation() {
        use futures_util::SinkExt;
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_hdr_async;
        use tokio_tungstenite::tungstenite::Message;
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            #[allow(
                clippy::result_large_err,
                reason = "tungstenite fixes the callback error type"
            )]
            let mut ws = accept_hdr_async(stream, |req: &Request, mut res: Response| {
                if let Some(proto) = req.headers().get("Sec-WebSocket-Protocol") {
                    res.headers_mut()
                        .insert("Sec-WebSocket-Protocol", proto.clone());
                }
                Ok(res)
            })
            .await
            .unwrap();

            let _ = ws.next().await;
            ws.send(Message::text(
                json!({"type": "welcome", "api_revision": crate::rex::proto::API_REVISION})
                    .to_string(),
            ))
            .await
            .unwrap();

            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let req: Value = serde_json::from_str(&text).unwrap();
                let id = req["id"].as_str().unwrap();
                let payload = match req["method"].as_str().unwrap() {
                    "session.attach_all" => json!({"sessions": []}),
                    other => panic!("unexpected method {other}"),
                };
                ws.send(Message::text(
                    json!({"type": "response", "id": id, "seq": 0, "payload": payload}).to_string(),
                ))
                .await
                .unwrap();
            }
        });

        let servers = vec![Server {
            name: "fresh".to_owned(),
            address: format!("http://{live_addr}").parse().unwrap(),
        }];

        let app = discover_all(
            servers,
            LocalDiscovery::Optional,
            async |_| Ok(None),
            Instant::now() + DISCOVERY_TIME,
        )
        .await;

        assert_eq!(app.servers.len(), 1);
        assert_eq!(app.servers[0].name, "fresh");
        assert!(app.sessions.is_empty());
        assert!(app.targets.is_empty());
        assert!(app.discovery_warnings.is_empty());
    }

    #[tokio::test]
    async fn load_servers_resolves_explicit_and_env_aliases_and_deduplicates() {
        let mut config = config::Config::default();
        config
            .servers
            .insert("mac".to_owned(), "https://mac.tail.ts.net".to_owned());
        config
            .servers
            .insert("office".to_owned(), "https://office.example".to_owned());
        let fake_local = || async { "http://127.0.0.1:7297".parse::<ServerAddress>().unwrap() };

        // Explicit saved alias selects only that server and keeps its alias name.
        let loaded = load_servers_with(
            &ServerConfig::Explicit("mac".to_owned()),
            &config,
            fake_local,
        )
        .await
        .unwrap();
        assert_eq!(loaded.local_discovery, LocalDiscovery::None);
        assert!(loaded.has_configured_sources);
        assert_eq!(
            loaded.servers,
            vec![Server {
                name: "mac".to_owned(),
                address: "https://mac.tail.ts.net".parse().unwrap(),
            }]
        );

        // Explicit `local` without a saved `local` entry requires probing the local server directly.
        let loaded = load_servers_with(
            &ServerConfig::Explicit("local".to_owned()),
            &config,
            fake_local,
        )
        .await
        .unwrap();
        assert_eq!(loaded.local_discovery, LocalDiscovery::Required);
        assert!(loaded.has_configured_sources);
        assert!(loaded.servers.is_empty());

        // When no local server is running, `-S local` names the local server instead of "no reachable servers".
        let local_missing = discover_all(
            loaded.servers,
            loaded.local_discovery,
            async |_| Ok(None),
            Instant::now() + DISCOVERY_TIME,
        )
        .await;
        assert!(local_missing.servers.is_empty());
        assert_eq!(
            local_missing.discovery_warnings,
            ["local: server is not running"]
        );

        // A conflicting alias cannot redirect -S local.
        let mut custom_local_cfg = config::Config::default();
        custom_local_cfg
            .servers
            .insert("local".to_owned(), "http://127.0.0.1:9999".to_owned());
        let loaded = load_servers_with(
            &ServerConfig::Explicit("local".to_owned()),
            &custom_local_cfg,
            fake_local,
        )
        .await
        .unwrap();
        assert_eq!(loaded.local_discovery, LocalDiscovery::Required);
        assert!(loaded.servers.is_empty());

        // REX_SERVER set to a saved alias deduplicates against saved servers.
        let loaded = load_servers_with(&ServerConfig::Env("mac".to_owned()), &config, fake_local)
            .await
            .unwrap();
        assert_eq!(loaded.local_discovery, LocalDiscovery::None);
        assert!(loaded.has_configured_sources);
        assert_eq!(
            loaded
                .servers
                .iter()
                .map(|server| server.name.as_str())
                .collect::<Vec<_>>(),
            vec!["mac", "office"]
        );

        // REX_SERVER set to a direct URL prepends [REX_SERVER].
        let loaded = load_servers_with(
            &ServerConfig::Env("https://extra.example".to_owned()),
            &config,
            fake_local,
        )
        .await
        .unwrap();
        assert_eq!(loaded.local_discovery, LocalDiscovery::None);
        assert!(loaded.has_configured_sources);
        assert_eq!(
            loaded
                .servers
                .iter()
                .map(|server| server.name.as_str())
                .collect::<Vec<_>>(),
            vec!["REX_SERVER", "mac", "office"]
        );

        // REX_SERVER=local (case-insensitive) defers local probing to discover_all.
        let panic_local = || async {
            panic!("local probe must not run synchronously in load_servers_with");
            #[allow(unreachable_code)]
            "http://127.0.0.1:7297".parse::<ServerAddress>().unwrap()
        };
        let loaded =
            load_servers_with(&ServerConfig::Env("LOCAL".to_owned()), &config, panic_local)
                .await
                .unwrap();
        assert_eq!(loaded.local_discovery, LocalDiscovery::Required);
        assert!(loaded.has_configured_sources);
        assert_eq!(
            loaded
                .servers
                .iter()
                .map(|server| server.name.as_str())
                .collect::<Vec<_>>(),
            vec!["mac", "office"]
        );

        // A saved server named `local` cannot override the built-in local alias for REX_SERVER=local.
        let mut with_saved_local = config::Config::default();
        with_saved_local
            .servers
            .insert("local".to_owned(), "http://127.0.0.1:9999".to_owned());
        with_saved_local
            .servers
            .insert("mac".to_owned(), "https://mac.tail.ts.net".to_owned());
        with_saved_local
            .servers
            .insert("office".to_owned(), "https://office.example".to_owned());
        let loaded = load_servers_with(
            &ServerConfig::Env("local".to_owned()),
            &with_saved_local,
            panic_local,
        )
        .await
        .unwrap();
        assert_eq!(loaded.local_discovery, LocalDiscovery::Required);
        assert!(loaded.has_configured_sources);
        assert_eq!(
            loaded
                .servers
                .iter()
                .map(|server| server.name.as_str())
                .collect::<Vec<_>>(),
            vec!["mac", "office"]
        );
    }

    #[tokio::test]
    async fn distinguishes_no_server_sources_from_unreachable_or_invalid_sources() {
        let fake_local = || async { "http://127.0.0.1:7297".parse::<ServerAddress>().unwrap() };

        // 1. Default config with no saved servers and no running local server -> no sources.
        let empty_config = config::Config::default();
        let loaded = load_servers_with(&ServerConfig::Default, &empty_config, fake_local)
            .await
            .unwrap();
        assert_eq!(loaded.local_discovery, LocalDiscovery::Optional);
        assert!(!loaded.has_configured_sources);
        assert!(loaded.servers.is_empty());

        let mut app = discover_all(
            loaded.servers,
            loaded.local_discovery,
            async |_| Ok(None),
            Instant::now() + DISCOVERY_TIME,
        )
        .await;
        assert!(app.servers.is_empty());
        assert!(app.discovery_warnings.is_empty());
        assert!(has_no_sources(&mut app, loaded.has_configured_sources));

        // 2. Default config with an invalid saved server URL -> configured source exists.
        let mut invalid_config = config::Config::default();
        invalid_config
            .servers
            .insert("broken".to_owned(), "ftp://bad.example".to_owned());
        let loaded = load_servers_with(&ServerConfig::Default, &invalid_config, fake_local)
            .await
            .unwrap();
        assert!(loaded.has_configured_sources);
        assert!(loaded.servers.is_empty());
        let mut app = discover_all(
            loaded.servers,
            loaded.local_discovery,
            async |_| Ok(None),
            Instant::now() + DISCOVERY_TIME,
        )
        .await;
        assert!(!has_no_sources(&mut app, loaded.has_configured_sources));

        // 3. Invalid REX_SERVER with empty config -> configured source exists.
        let loaded = load_servers_with(
            &ServerConfig::Env("ftp://bad.example".to_owned()),
            &empty_config,
            fake_local,
        )
        .await
        .unwrap();
        assert!(loaded.has_configured_sources);
        assert_eq!(loaded.local_discovery, LocalDiscovery::None);
        assert!(loaded.servers.is_empty());
        let mut app = discover_all(
            loaded.servers,
            loaded.local_discovery,
            async |_| Ok(None),
            Instant::now() + DISCOVERY_TIME,
        )
        .await;
        assert!(!has_no_sources(&mut app, loaded.has_configured_sources));

        // 4. Local probe fails with a connection error -> source existed.
        let mut app = discover_all(
            Vec::new(),
            LocalDiscovery::Optional,
            async |_| Err(anyhow!("local: connection refused")),
            Instant::now() + DISCOVERY_TIME,
        )
        .await;
        assert!(app.servers.is_empty());
        assert_eq!(app.discovery_warnings.len(), 1);
        assert!(!has_no_sources(&mut app, false));

        // 5. Local probe times out -> do not mask timeout as no sources.
        let mut app = discover_all(
            Vec::new(),
            LocalDiscovery::Optional,
            async |_| std::future::pending().await,
            Instant::now() + Duration::from_millis(10),
        )
        .await;
        assert!(app.servers.is_empty());
        assert_eq!(app.discovery_warnings.len(), 1);
        assert!(!has_no_sources(&mut app, false));

        // 6. Explicit -S against an unreachable server -> reports unreachable error, not no-server error.
        let dead_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_url = format!("http://{}", dead_listener.local_addr().unwrap());
        drop(dead_listener);
        let loaded =
            load_servers_with(&ServerConfig::Explicit(dead_url), &empty_config, fake_local)
                .await
                .unwrap();
        assert!(loaded.has_configured_sources);
        assert_eq!(loaded.local_discovery, LocalDiscovery::None);
        let mut app = discover_all(
            loaded.servers,
            loaded.local_discovery,
            async |_| Ok(None),
            Instant::now() + DISCOVERY_TIME,
        )
        .await;
        assert!(app.servers.is_empty());
        assert_eq!(app.discovery_warnings.len(), 1);
        assert!(!has_no_sources(&mut app, loaded.has_configured_sources));

        // 7. REX_SERVER=local with absent/unreachable local server -> warning & configured source, not no-server error.
        let loaded = load_servers_with(
            &ServerConfig::Env("local".to_owned()),
            &empty_config,
            fake_local,
        )
        .await
        .unwrap();
        assert_eq!(loaded.local_discovery, LocalDiscovery::Required);
        assert!(loaded.has_configured_sources);
        let mut app = discover_all(
            loaded.servers,
            loaded.local_discovery,
            async |_| Ok(None),
            Instant::now() + DISCOVERY_TIME,
        )
        .await;
        assert!(app.servers.is_empty());
        assert_eq!(app.discovery_warnings.len(), 1);
        assert_eq!(app.discovery_warnings, ["local: server is not running"]);
        assert!(!has_no_sources(&mut app, loaded.has_configured_sources));
    }

    fn discovery_warning_feedback(warnings: &[String]) -> Option<Feedback> {
        super::listing::format_warnings(warnings).map(|text| Feedback {
            text,
            is_error: true,
        })
    }

    #[test]
    fn discovery_warning_feedback_formats_single_and_multiple_warnings() {
        assert_eq!(discovery_warning_feedback(&[]), None);
        assert_eq!(
            discovery_warning_feedback(&["dead: connection refused".to_owned()]),
            Some(Feedback {
                text: "dead: connection refused".to_owned(),
                is_error: true,
            })
        );
        assert_eq!(
            discovery_warning_feedback(&[
                "dead: connection refused".to_owned(),
                "slow: discovery timed out".to_owned(),
            ]),
            Some(Feedback {
                text: "dead: connection refused (and 1 more server warning)".to_owned(),
                is_error: true,
            })
        );
        assert_eq!(
            discovery_warning_feedback(&[
                "dead: connection refused".to_owned(),
                "slow: discovery timed out".to_owned(),
                "bad: invalid token".to_owned(),
            ]),
            Some(Feedback {
                text: "dead: connection refused (and 2 more server warnings)".to_owned(),
                is_error: true,
            })
        );
    }

    #[tokio::test]
    async fn discover_all_runs_required_local_in_parallel_and_deduplicates() {
        use futures_util::SinkExt;
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_hdr_async;
        use tokio_tungstenite::tungstenite::Message;
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    #[allow(
                        clippy::result_large_err,
                        reason = "tungstenite fixes the callback error type"
                    )]
                    let mut ws = accept_hdr_async(stream, |req: &Request, mut res: Response| {
                        if let Some(proto) = req.headers().get("Sec-WebSocket-Protocol") {
                            res.headers_mut()
                                .insert("Sec-WebSocket-Protocol", proto.clone());
                        }
                        Ok(res)
                    })
                    .await
                    .unwrap();

                    let _ = ws.next().await;
                    ws.send(Message::text(
                        json!({"type": "welcome", "api_revision": crate::rex::proto::API_REVISION})
                            .to_string(),
                    ))
                    .await
                    .unwrap();

                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                        let req: Value = serde_json::from_str(&text).unwrap();
                        let id = req["id"].as_str().unwrap();
                        let payload = match req["method"].as_str().unwrap() {
                            "session.attach_all" => json!({"sessions": []}),
                            other => panic!("unexpected method {other}"),
                        };
                        ws.send(Message::text(
                            json!({"type": "response", "id": id, "seq": 0, "payload": payload})
                                .to_string(),
                        ))
                        .await
                        .unwrap();
                    }
                });
            }
        });

        let saved_url = format!("http://{live_addr}");

        // Hanging local probe still allows saved servers to succeed under deadline.
        let app = discover_all(
            vec![Server {
                name: "office".to_owned(),
                address: saved_url.parse().unwrap(),
            }],
            LocalDiscovery::Required,
            async |_| std::future::pending().await,
            Instant::now() + Duration::from_millis(50),
        )
        .await;
        assert_eq!(app.servers.len(), 1);
        assert_eq!(app.servers[0].name, "office");
        assert_eq!(
            app.discovery_warnings,
            vec!["local server detection timed out"]
        );

        // Matching saved server address deduplicates cleanly.
        let saved_addr: ServerAddress = saved_url.parse().unwrap();
        let app = discover_all(
            vec![Server {
                name: "office".to_owned(),
                address: saved_url.parse().unwrap(),
            }],
            LocalDiscovery::Required,
            async move |_| {
                let (ctrl, _events) = Control::connect(&saved_addr, None).await?;
                Ok(Some((saved_addr, ctrl)))
            },
            Instant::now() + DISCOVERY_TIME,
        )
        .await;
        assert_eq!(app.servers.len(), 1);
        assert_eq!(app.servers[0].name, "office");
        assert!(app.discovery_warnings.is_empty());
    }

    #[test]
    fn classify_attach_result_handles_detach_double_detach_close_and_errors() {
        assert_eq!(
            classify_attach_result(
                "Attach failed",
                "office".to_owned(),
                Ok(client::AttachExit::Detached {
                    session_id: "session:1".to_owned(),
                    block_id: "block:2".to_owned(),
                    double_detach: true,
                }),
            ),
            None
        );

        assert_eq!(
            classify_attach_result(
                "Attach failed",
                "office".to_owned(),
                Ok(client::AttachExit::Detached {
                    session_id: "session:1".to_owned(),
                    block_id: "block:2".to_owned(),
                    double_detach: false,
                }),
            ),
            Some(AttachOutcome::Return {
                focus: Some(FocusTarget {
                    server_name: "office".to_owned(),
                    session_id: "session:1".to_owned(),
                    block_id: "block:2".to_owned(),
                }),
                feedback: None,
            })
        );

        assert_eq!(
            classify_attach_result(
                "Create session failed",
                "local".to_owned(),
                Ok(client::AttachExit::BlockClosed),
            ),
            Some(AttachOutcome::Return {
                focus: None,
                feedback: Some(Feedback {
                    text: "The block closed".to_owned(),
                    is_error: false,
                }),
            })
        );

        assert_eq!(
            classify_attach_result(
                "Create window failed",
                "local".to_owned(),
                Ok(client::AttachExit::SessionClosed),
            ),
            Some(AttachOutcome::Return {
                focus: None,
                feedback: Some(Feedback {
                    text: "The session closed".to_owned(),
                    is_error: false,
                }),
            })
        );

        assert_eq!(
            classify_attach_result(
                "Create window failed",
                "office".to_owned(),
                Err(anyhow!("connection refused")),
            ),
            Some(AttachOutcome::Return {
                focus: None,
                feedback: Some(Feedback {
                    text: "Create window failed: connection refused".to_owned(),
                    is_error: true,
                }),
            })
        );
    }

    #[tokio::test]
    async fn discovery_stream_yields_fast_servers_immediately_before_slow_server_times_out() {
        use futures_util::SinkExt;
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_hdr_async;
        use tokio_tungstenite::tungstenite::Message;
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

        // Fast server responds immediately.
        let fast_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fast_addr = fast_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = fast_listener.accept().await.unwrap();
            #[allow(
                clippy::result_large_err,
                reason = "tungstenite fixes the callback error type"
            )]
            let mut ws = accept_hdr_async(stream, |req: &Request, mut res: Response| {
                if let Some(proto) = req.headers().get("Sec-WebSocket-Protocol") {
                    res.headers_mut()
                        .insert("Sec-WebSocket-Protocol", proto.clone());
                }
                Ok(res)
            })
            .await
            .unwrap();
            let _ = ws.next().await;
            ws.send(Message::text(
                json!({"type": "welcome", "api_revision": crate::rex::proto::API_REVISION})
                    .to_string(),
            ))
            .await
            .unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let req: Value = serde_json::from_str(&text).unwrap();
                let id = req["id"].as_str().unwrap();
                let payload = match req["method"].as_str().unwrap() {
                    "session.attach_all" => {
                        json!({"sessions": [{"session_id": "session:fast", "label": "work"}]})
                    }
                    "session.view" => json!({
                        "active_window_id": "window:1",
                        "windows": [{
                            "window_id": "window:1",
                            "label": "dev",
                            "focused_block_id": "block:1",
                            "layers": [{"blocks": [{"block_id": "block:1", "label": "shell"}]}]
                        }]
                    }),
                    "com.superlogical.terminal.title" => json!({"title": ""}),
                    "com.superlogical.terminal.program_status" => json!({"records": []}),
                    "com.superlogical.terminal.process" => {
                        json!({"foreground": null, "child": null})
                    }
                    "session.list_blocks" => json!({"blocks": []}),
                    other => panic!("unexpected method {other}"),
                };
                ws.send(Message::text(
                    json!({"type": "response", "id": id, "seq": 0, "payload": payload}).to_string(),
                ))
                .await
                .unwrap();
            }
        });

        // Slow/rebooting server accepts TCP and never responds.
        let slow_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let slow_addr = slow_listener.local_addr().unwrap();
        let slow_task = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = slow_listener.accept().await {
                held.push(stream);
            }
        });

        let servers = vec![
            Server {
                name: "rebooting".to_owned(),
                address: format!("http://{slow_addr}").parse().unwrap(),
            },
            Server {
                name: "fast".to_owned(),
                address: format!("http://{fast_addr}").parse().unwrap(),
            },
        ];

        let started = Instant::now();
        let mut stream = new_discovery_stream(
            servers,
            LocalDiscovery::None,
            async |_| Ok(None),
            started + Duration::from_millis(300),
        );
        assert_eq!(stream.pending_names(), vec!["rebooting", "fast"]);

        // First event is the fast server, arriving well before the 300ms timeout.
        let first = stream.next().await.unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "fast server waited {:?}",
            started.elapsed()
        );
        assert_eq!(first.slot, 2);
        assert!(matches!(first.outcome, ProbeOutcome::Connected { .. }));
        assert_eq!(stream.pending_names(), vec!["rebooting"]);

        let mut app = App::new(Vec::new(), Vec::new(), Vec::new());
        apply_event(&mut app, first);
        assert!(app.discovery_warnings.is_empty());
        assert_eq!(app.server_names(), vec!["fast"]);
        assert_eq!(app.targets.len(), 1);

        // Second event is the slow server timing out at the deadline.
        let second = stream.next().await.unwrap();
        assert_eq!(second.slot, 1);
        assert!(stream.pending_names().is_empty());
        apply_event(&mut app, second);
        let warning = &app.discovery_warnings[0];
        assert!(
            warning.contains("rebooting:") && warning.contains("timed out"),
            "unexpected warning: {warning}"
        );
        assert_eq!(app.server_names(), vec!["fast"]);
        assert!(stream.next().await.is_none());
        slow_task.abort();
    }
    #[test]
    fn classify_attach_result_handles_cancelled_pre_attach() {
        assert_eq!(
            classify_attach_result(
                "Attach failed",
                "remote".to_owned(),
                Ok(client::AttachExit::Cancelled { quit: false }),
            ),
            Some(AttachOutcome::Return {
                focus: None,
                feedback: None,
            })
        );
        assert_eq!(
            classify_attach_result(
                "Attach failed",
                "remote".to_owned(),
                Ok(client::AttachExit::Cancelled { quit: true }),
            ),
            None
        );
    }

    #[tokio::test]
    async fn discovery_pool_reuses_connection_and_reconnects_after_drop() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use futures_util::SinkExt;
        use tokio::net::TcpListener;
        use tokio::sync::Notify;
        use tokio_tungstenite::tungstenite::Message;

        use crate::rex::test_support::{accept_ws, handshake_control};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let drop_first = Arc::new(Notify::new());

        let accepts_srv = Arc::clone(&accepts);
        let drop_first_srv = Arc::clone(&drop_first);
        let server_task = tokio::spawn(async move {
            for idx in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                accepts_srv.fetch_add(1, Ordering::SeqCst);
                let mut ws = accept_ws(stream).await;
                handshake_control(&mut ws, None).await.unwrap();
                loop {
                    tokio::select! {
                        () = drop_first_srv.notified(), if idx == 0 => {
                            let _ = ws.close(None).await;
                            break;
                        }
                        msg = ws.next() => {
                            let Some(Ok(Message::Text(text))) = msg else {
                                break;
                            };
                            let req: Value = serde_json::from_str(&text).unwrap();
                            let id = req["id"].as_str().unwrap();
                            let payload = match req["method"].as_str().unwrap() {
                                "session.attach_all" => json!({"sessions": []}),
                                other => panic!("unexpected method {other}"),
                            };
                            ws.send(Message::text(
                                json!({"type": "response", "id": id, "seq": 0, "payload": payload})
                                    .to_string(),
                            ))
                            .await
                            .unwrap();
                        }
                    }
                }
            }
        });

        let server = Server {
            name: "pooled".to_owned(),
            address: format!("http://{addr}").parse().unwrap(),
        };
        let pool = Rc::new(RefCell::new(DiscoveryPool::new()));

        for pass in 0..3 {
            if pass == 2 {
                drop_first.notify_one();
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let mut stream = new_pooled_discovery_stream(
                vec![server.clone()],
                LocalDiscovery::None,
                async |_| Ok(None),
                Instant::now() + Duration::from_secs(2),
                pass > 0,
                Rc::clone(&pool),
            );
            let event = stream.next().await.unwrap();
            assert!(
                matches!(event.outcome, ProbeOutcome::Connected { .. }),
                "pass {pass} failed: {:?}",
                event.outcome
            );
            assert_eq!(
                accepts.load(Ordering::SeqCst),
                if pass < 2 { 1 } else { 2 },
                "unexpected connection count on pass {pass}"
            );
        }

        pool.borrow_mut().clear_connections();
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn discovery_pool_backs_off_during_silent_passes_and_resets_on_explicit() {
        use tokio::net::TcpListener;

        let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_addr = dead_listener.local_addr().unwrap();
        drop(dead_listener);

        let address: ServerAddress = format!("http://{dead_addr}").parse().unwrap();
        let server = Server {
            name: "dead".to_owned(),
            address: address.clone(),
        };
        let pool = Rc::new(RefCell::new(DiscoveryPool::new()));

        // Verify exponential backoff schedule: 3 -> 6 -> 12 -> 24 -> 30s.
        let now = Instant::now();
        for expected_secs in [3u64, 6, 12, 24, 30, 30] {
            pool.borrow_mut().record_failure(address.clone(), now);
            let retry_after = pool.borrow().backoff[&address].retry_after;
            assert_eq!(
                retry_after.duration_since(now),
                Duration::from_secs(expected_secs)
            );
        }

        // Silent pass skips server while in backoff.
        let mut silent_stream = new_pooled_discovery_stream(
            vec![server.clone()],
            LocalDiscovery::None,
            async |_| Ok(None),
            Instant::now() + Duration::from_secs(2),
            true,
            Rc::clone(&pool),
        );
        let event = silent_stream.next().await.unwrap();
        assert!(matches!(event.outcome, ProbeOutcome::Skipped));

        // Explicit pass ignores backoff and attempts to connect.
        let mut explicit_stream = new_pooled_discovery_stream(
            vec![server],
            LocalDiscovery::None,
            async |_| Ok(None),
            Instant::now() + Duration::from_secs(2),
            false,
            Rc::clone(&pool),
        );
        let event = explicit_stream.next().await.unwrap();
        assert!(matches!(event.outcome, ProbeOutcome::Failed { .. }));

        // Returning a live connection resets backoff.
        let (listener, live_addr) = crate::rex::test_support::bind_tcp().await;
        let srv = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = crate::rex::test_support::accept_ws(stream).await;
            crate::rex::test_support::handshake_control(&mut ws, None)
                .await
                .unwrap();
            let _ = ws.next().await;
        });
        let (ctrl, _events) = Control::connect(&live_addr, None).await.unwrap();
        pool.borrow_mut().record_failure(live_addr.clone(), now);
        assert!(pool.borrow().should_skip(&live_addr, true, now));
        pool.borrow_mut().return_connection(live_addr.clone(), ctrl);
        assert!(!pool.borrow().should_skip(&live_addr, true, now));
        pool.borrow_mut().clear_connections();
        let _ = srv.await;
    }
}
