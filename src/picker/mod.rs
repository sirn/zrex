mod app;
mod forwards;
mod keys;
mod listing;
mod manage;
mod model;
mod screen;
mod style;
mod theme;
mod tree;
mod view;

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use futures_util::{StreamExt, future::join_all, stream::FuturesUnordered};
use tokio::time::{Duration, Instant, timeout, timeout_at};

use crate::app as client;
use crate::config::{self, DISCOVERY_TIME, DetachKey, PickerLayout, Server, ServerConfig};
use crate::discovery::{
    DiscoveryEvent, DiscoveryStream, LocalDiscovery, NO_SERVER_FOUND, ProbeOutcome, probe_local,
};
use crate::forward::browser;
use crate::forward::spec::{Direction, Endpoint, ForwardSpec};
use crate::forward::store::{ForwardLock, ForwardStore, PersistedForward};
use crate::forward::tunnel::{ForwardEntry, ForwardManager, ForwardRequest, list_server_forwards};
use crate::rex::{BlockRef, ServerAddress, control::Control, proto::ApiError};
use crate::session;
use crate::text::{clean_one_line, clean_truncated};

use app::{
    App, AttachOutcome, AttachSelection, Effect, Feedback, FocusTarget, ForwardsTarget, Mode,
    StepEvent,
};
use forwards::{ForwardsAction, ForwardsView, fetch_forwards_view, parse_custom_spec};
use keys::take_queued_quit_key;
use manage::run_manage_op;
use model::{SessionChoice, Target, label_or_id, status_summary, targets};
use screen::{RawModeGuard, Screen};

type PickerDiscoveryStream<'a> = DiscoveryStream<'a, ServerDiscovery>;
type ServerDiscoveryEvent = DiscoveryEvent<ServerDiscovery>;

struct DiscoveryOutcome {
    server_slots: Vec<usize>,
    servers: Vec<Server>,
    sessions: Vec<SessionChoice>,
    choices: Vec<Target>,
    /// Tunnels per host, reindexed alongside `choices` as servers come and go.
    forwards: Vec<(usize, ForwardEntry)>,
    warnings: Vec<String>,
    attempted_any: bool,
}

#[derive(Clone)]
struct LoadedServers {
    servers: Vec<Server>,
    local_discovery: LocalDiscovery,
    has_configured_sources: bool,
}

struct ServerDiscovery {
    sessions: Vec<(String, String)>,
    targets: Vec<Target>,
    missing_views: usize,
    forwards: Vec<ForwardEntry>,
}

fn start_discovery(loaded: &LoadedServers) -> PickerDiscoveryStream<'static> {
    let servers = loaded.servers.clone();
    let local_discovery = loaded.local_discovery;
    let deadline = Instant::now() + DISCOVERY_TIME;
    new_discovery_stream(
        servers,
        local_discovery,
        async move |excluded| probe_local(local_discovery, excluded).await,
        deadline,
    )
}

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
            let mut discovery = discover_with_control(&mut ctrl, &server, deadline).await?;
            discovery.forwards = discover_forwards(&mut ctrl, &server.name, deadline).await;
            Ok(discovery)
        },
    )
}

/// Tunnels decorate the list, so a slow or failing query leaves the host
/// without forward rows instead of failing discovery.
async fn discover_forwards(
    ctrl: &mut Control,
    server_name: &str,
    deadline: Instant,
) -> Vec<ForwardEntry> {
    match timeout_at(
        deadline,
        list_server_forwards(ctrl, Some(server_name), None),
    )
    .await
    {
        Ok(Ok(entries)) => entries,
        _ => Vec::new(),
    }
}

fn missing_views_warning(server_name: &str, missing_views: usize) -> Option<String> {
    (missing_views > 0)
        .then(|| format!("{server_name}: could not list windows for {missing_views} session(s)"))
}

impl DiscoveryOutcome {
    fn empty() -> Self {
        Self {
            server_slots: Vec::new(),
            servers: Vec::new(),
            sessions: Vec::new(),
            choices: Vec::new(),
            forwards: Vec::new(),
            warnings: Vec::new(),
            attempted_any: false,
        }
    }

    fn server_names(&self) -> Vec<String> {
        self.servers
            .iter()
            .map(|server| clean_one_line(&server.name))
            .collect()
    }

    fn has_no_sources(&self, has_configured_sources: bool) -> bool {
        !has_configured_sources && !self.attempted_any
    }

    #[cfg(test)]
    fn unreachable_error(&self) -> String {
        match self.warnings.as_slice() {
            [single] => single.clone(),
            _ => "no reachable servers".to_owned(),
        }
    }

    fn upsert_server(
        &mut self,
        slot: usize,
        server: Server,
        discovery: ServerDiscovery,
    ) -> Option<String> {
        match self.server_slots.binary_search(&slot) {
            Ok(server_index) => {
                self.servers[server_index] = server;
                self.replace_server(server_index, discovery)
            }
            Err(insert_idx) => {
                self.server_slots.insert(insert_idx, slot);
                self.servers.insert(insert_idx, server);
                for session in &mut self.sessions {
                    if session.server_index >= insert_idx {
                        session.server_index += 1;
                    }
                }
                for target in &mut self.choices {
                    if target.server_index >= insert_idx {
                        target.server_index += 1;
                    }
                }
                for (index, _) in &mut self.forwards {
                    if *index >= insert_idx {
                        *index += 1;
                    }
                }
                self.replace_server(insert_idx, discovery)
            }
        }
    }

    fn remove_slot(&mut self, slot: usize) -> bool {
        let Ok(remove_idx) = self.server_slots.binary_search(&slot) else {
            return false;
        };
        let _ = self.replace_server(
            remove_idx,
            ServerDiscovery {
                sessions: Vec::new(),
                targets: Vec::new(),
                missing_views: 0,
                forwards: Vec::new(),
            },
        );
        self.server_slots.remove(remove_idx);
        self.servers.remove(remove_idx);
        for session in &mut self.sessions {
            if session.server_index > remove_idx {
                session.server_index -= 1;
            }
        }
        for target in &mut self.choices {
            if target.server_index > remove_idx {
                target.server_index -= 1;
            }
        }
        for (index, _) in &mut self.forwards {
            if *index > remove_idx {
                *index -= 1;
            }
        }
        true
    }

    fn apply_event(&mut self, event: ServerDiscoveryEvent) -> Option<String> {
        if !matches!(event.outcome, ProbeOutcome::Skipped) {
            self.attempted_any = true;
        }
        let warning = event.outcome.warning_message();
        match event.outcome {
            ProbeOutcome::Connected {
                server,
                value: discovery,
            } => {
                let warning = self.upsert_server(event.slot, server, discovery);
                if let Some(warning) = &warning {
                    self.warnings.push(warning.clone());
                }
                warning
            }
            ProbeOutcome::Skipped => {
                self.remove_slot(event.slot);
                None
            }
            ProbeOutcome::Failed { .. } => {
                self.remove_slot(event.slot);
                if let Some(warning) = &warning {
                    self.warnings.push(warning.clone());
                }
                warning
            }
        }
    }

    fn replace_server(
        &mut self,
        server_index: usize,
        discovery: ServerDiscovery,
    ) -> Option<String> {
        let server_name = clean_one_line(&self.servers[server_index].name);
        let warning = missing_views_warning(&server_name, discovery.missing_views);

        let old_sessions = std::mem::take(&mut self.sessions);
        let old_choices = std::mem::take(&mut self.choices);
        let replacement_forwards = discovery.forwards;
        let mut new_sessions = Vec::with_capacity(old_sessions.len() + discovery.sessions.len());
        let mut new_choices = Vec::with_capacity(old_choices.len() + discovery.targets.len());

        let mut old_session_map: Vec<Option<usize>> = vec![None; old_sessions.len()];
        let mut replacement_session_offset = None;
        for (old_idx, session) in old_sessions.into_iter().enumerate() {
            if session.server_index == server_index {
                continue;
            }
            if replacement_session_offset.is_none() && session.server_index > server_index {
                replacement_session_offset = Some(new_sessions.len());
                for (session_id, label) in &discovery.sessions {
                    new_sessions.push(SessionChoice {
                        server_index,
                        server_name: server_name.clone(),
                        session_id: session_id.clone(),
                        label: label.clone(),
                    });
                }
            }
            old_session_map[old_idx] = Some(new_sessions.len());
            new_sessions.push(session);
        }
        let replacement_session_offset = replacement_session_offset.unwrap_or_else(|| {
            let offset = new_sessions.len();
            for (session_id, label) in discovery.sessions {
                new_sessions.push(SessionChoice {
                    server_index,
                    server_name: server_name.clone(),
                    session_id,
                    label,
                });
            }
            offset
        });

        let mut inserted_targets = false;
        let mut replacement_targets = discovery.targets;
        for mut target in old_choices {
            if target.server_index == server_index {
                continue;
            }
            if !inserted_targets && target.server_index > server_index {
                for mut replacement in std::mem::take(&mut replacement_targets) {
                    replacement.server_index = server_index;
                    replacement.session_index += replacement_session_offset;
                    new_choices.push(replacement);
                }
                inserted_targets = true;
            }
            if let Some(mapped) = old_session_map.get(target.session_index).copied().flatten() {
                target.session_index = mapped;
                new_choices.push(target);
            }
        }
        if !inserted_targets {
            for mut replacement in replacement_targets {
                replacement.server_index = server_index;
                replacement.session_index += replacement_session_offset;
                new_choices.push(replacement);
            }
        }

        self.sessions = new_sessions;
        self.choices = new_choices;
        self.forwards.retain(|(index, _)| *index != server_index);
        self.forwards.extend(
            replacement_forwards
                .into_iter()
                .map(|entry| (server_index, entry)),
        );
        self.forwards.sort_by_key(|(index, _)| *index);
        warning
    }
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

fn classify_attach_result(
    error_prefix: &str,
    server_name: String,
    result: Result<client::AttachExit>,
) -> AttachOutcome {
    match result {
        Ok(client::AttachExit::Detached {
            double_detach: true,
            ..
        })
        | Ok(client::AttachExit::Cancelled { quit: true }) => AttachOutcome::Quit,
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
    }
}

async fn execute_attach(
    outcome: &DiscoveryOutcome,
    selection: AttachSelection,
    detach_key: DetachKey,
) -> (&'static str, String, Result<client::AttachExit>) {
    match selection {
        AttachSelection::Existing(index) => {
            let target = &outcome.choices[index];
            let server = &outcome.servers[target.server_index];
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
            let server = &outcome.servers[server_index];
            let name = clean_one_line(&server.name);
            let res =
                client::attach_new_session(&server.address, label.as_deref(), detach_key).await;
            ("Create session failed", name, res)
        }
        AttachSelection::NewWindow {
            session_index,
            label,
        } => {
            let session = &outcome.sessions[session_index];
            let server = &outcome.servers[session.server_index];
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

const AUTO_REFRESH_INTERVAL: Duration = Duration::from_secs(3);
const FORWARDS_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

fn apply_discovery_event(
    outcome: &mut DiscoveryOutcome,
    state: &mut App,
    event: ServerDiscoveryEvent,
    still_loading: bool,
    silent: bool,
) {
    if silent && matches!(event.outcome, ProbeOutcome::Failed { .. }) {
        return;
    }
    let warning = outcome.apply_event(event);
    state.set_forwards(outcome.forwards.clone());
    state.apply_server_update(
        outcome.choices.clone(),
        outcome.sessions.clone(),
        outcome.server_names(),
        (!silent).then_some(warning).flatten(),
        still_loading,
    );
}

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
    let mut forwards = PickerForwards::open();
    let result = tokio::select! {
        res = run_picker_loop(&loaded, detach_key, layout, &mut forwards) => res,
        _ = wait_for_termination_signal() => Ok(()),
    };
    forwards
        .manager
        .shutdown_all(FORWARDS_SHUTDOWN_TIMEOUT)
        .await;
    result
}

async fn run_picker_loop(
    loaded: &LoadedServers,
    detach_key: DetachKey,
    layout: PickerLayout,
    forwards: &mut PickerForwards,
) -> Result<()> {
    let raw_mode = RawModeGuard::enter()?;
    let mut screen = Screen::enter(&raw_mode)?;
    let mut outcome = DiscoveryOutcome::empty();
    let mut state = App::new(Vec::new(), Vec::new(), Vec::new());
    state.set_detach_key(detach_key);
    state.set_layout(layout);
    if let Some(warning) = forwards.startup_warning.take() {
        state.set_feedback(Feedback {
            text: warning,
            is_error: true,
        });
    }

    let initial_stream = start_discovery(loaded);
    state.set_loading(initial_stream.pending_names(), false);
    let mut stream: Option<PickerDiscoveryStream<'static>> =
        (!initial_stream.is_empty()).then_some(initial_stream);
    let mut pending_updates: Vec<(ServerDiscoveryEvent, bool)> = Vec::new();
    let mut initial_pass = true;
    let mut silent_refresh = false;
    let mut next_refresh_at: Option<std::time::Instant> = None;

    loop {
        forwards.manager.prune_finished();
        state.set_active_forwards_count(forwards.manager.active_count());

        if state.is_attach_mode() && !pending_updates.is_empty() {
            let still_loading = stream.is_some();
            for (event, silent) in pending_updates.drain(..) {
                apply_discovery_event(&mut outcome, &mut state, event, still_loading, silent);
            }
            if !still_loading {
                state.finish_loading();
            }
        }

        if initial_pass && stream.is_none() && pending_updates.is_empty() {
            initial_pass = false;
            state.finish_loading();
            if outcome.servers.is_empty() && outcome.has_no_sources(loaded.has_configured_sources) {
                drop(screen);
                drop(raw_mode);
                bail!("{NO_SERVER_FOUND}");
            }
        }

        if stream.is_none() && state.is_attach_mode() && next_refresh_at.is_none() {
            next_refresh_at = Some(std::time::Instant::now() + AUTO_REFRESH_INTERVAL);
        }

        let has_pending = !pending_updates.is_empty();
        let refresh_at = state.is_attach_mode().then_some(next_refresh_at).flatten();
        let step = match &mut stream {
            Some(active) => screen.step_until(&mut state, active, has_pending).await?,
            None => screen.step(&mut state, has_pending, refresh_at).await?,
        };

        match step {
            StepEvent::FlushPending => {}
            StepEvent::AutoRefresh => {
                next_refresh_at = None;
                let next_stream = start_discovery(loaded);
                silent_refresh = true;
                stream = (!next_stream.is_empty()).then_some(next_stream);
            }
            StepEvent::Discovery(event) => {
                let done = stream.as_ref().is_none_or(DiscoveryStream::is_empty);
                let is_silent = silent_refresh;
                let connected_for_restore = match &event.outcome {
                    ProbeOutcome::Connected { server, value } => {
                        let live_ids: HashSet<String> =
                            value.sessions.iter().map(|(id, _)| id.clone()).collect();
                        Some((server.clone(), live_ids))
                    }
                    _ => None,
                };
                let pending_names = if done {
                    stream = None;
                    silent_refresh = false;
                    next_refresh_at = None;
                    Vec::new()
                } else {
                    stream
                        .as_ref()
                        .map_or_else(Vec::new, DiscoveryStream::pending_names)
                };
                if !is_silent {
                    state.set_loading(pending_names, !initial_pass);
                }
                if state.is_attach_mode() {
                    apply_discovery_event(&mut outcome, &mut state, event, !done, is_silent);
                    if done && !is_silent {
                        state.finish_loading();
                    }
                } else {
                    pending_updates.push((event, is_silent));
                }
                if let Some((server, live_ids)) = connected_for_restore
                    && let Some(feedback) = forwards.restore_for_server(&server, &live_ids).await
                {
                    state.set_active_forwards_count(forwards.manager.active_count());
                    state.set_feedback(feedback);
                }
            }
            StepEvent::DiscoveryFinished => {
                let is_silent = silent_refresh;
                stream = None;
                silent_refresh = false;
                next_refresh_at = None;
                if !is_silent {
                    state.set_loading(Vec::new(), !initial_pass);
                }
                if state.is_attach_mode() {
                    for (event, silent) in pending_updates.drain(..) {
                        apply_discovery_event(&mut outcome, &mut state, event, false, silent);
                    }
                    if !is_silent {
                        state.finish_loading();
                    }
                }
            }
            // The effects come from `App::update` and run here until a runtime
            // takes over the loop.
            StepEvent::Effects(effects) => {
                for effect in effects {
                    match effect {
                        Effect::Quit => return Ok(()),
                        Effect::Attach(selection) => {
                            let _ = stream.take();
                            pending_updates.clear();
                            initial_pass = false;
                            silent_refresh = false;
                            next_refresh_at = None;
                            drop(screen);
                            let (error_prefix, server_name, result) =
                                execute_attach(&outcome, selection, detach_key).await;
                            match classify_attach_result(error_prefix, server_name, result) {
                                AttachOutcome::Quit => return Ok(()),
                                AttachOutcome::Return { focus, feedback } => {
                                    if take_queued_quit_key(detach_key)? {
                                        return Ok(());
                                    }
                                    screen = Screen::enter(&raw_mode)?;
                                    outcome.warnings.clear();
                                    let next_stream = start_discovery(loaded);
                                    state.reset_after_attach(focus, feedback);
                                    state.set_loading(next_stream.pending_names(), true);
                                    stream = (!next_stream.is_empty()).then_some(next_stream);
                                }
                            }
                        }
                        Effect::Manage(op) => {
                            initial_pass = false;
                            next_refresh_at = None;
                            run_manage_op(&mut screen, &mut state, &mut outcome, op).await?;
                        }
                        Effect::OpenForwards(ForwardsTarget {
                            server_index,
                            session_id,
                            session_label,
                            block_id,
                        }) => {
                            initial_pass = false;
                            next_refresh_at = None;
                            open_forwards_mode(
                                &mut screen,
                                &mut state,
                                &outcome,
                                &mut forwards.manager,
                                server_index,
                                session_id,
                                session_label,
                                block_id,
                            )
                            .await?;
                        }
                        Effect::Forward(action) => {
                            initial_pass = false;
                            next_refresh_at = None;
                            run_forwards_action(
                                &mut screen,
                                &mut state,
                                &outcome,
                                forwards,
                                action,
                            )
                            .await?;
                        }
                        // Keys do not ask for these.
                        Effect::Discover { .. }
                        | Effect::RestoreForwards { .. }
                        | Effect::OpenBrowser(_) => {}
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn open_forwards_mode(
    screen: &mut Screen,
    state: &mut App,
    outcome: &DiscoveryOutcome,
    forwards: &mut ForwardManager,
    server_index: usize,
    session_id: String,
    session_label: String,
    block_id: Option<String>,
) -> Result<()> {
    let Some(server) = outcome.servers.get(server_index) else {
        state.set_feedback(Feedback {
            text: "Selected server is no longer available".to_owned(),
            is_error: true,
        });
        return Ok(());
    };
    let server_name = clean_one_line(&server.name);
    state.mode = Mode::Forwards(Box::new(ForwardsView::new(
        server_index,
        server_name.clone(),
        session_id.clone(),
        session_label,
        block_id.clone(),
    )));
    state.set_busy("Loading forwards…");
    screen.draw(state)?;
    let (entries, ports, error) = fetch_forwards_view(
        &server.address,
        &server_name,
        &session_id,
        block_id.as_deref(),
        forwards,
    )
    .await;
    if let Mode::Forwards(view) = &mut state.mode {
        view.apply_loaded(entries, ports, error);
    }
    state.clear_busy();
    forwards.prune_finished();
    state.set_active_forwards_count(forwards.active_count());
    screen.drain_input()?;
    Ok(())
}

async fn refresh_forwards_view(
    state: &mut App,
    server: &Server,
    server_name: &str,
    session_id: &str,
    block_id: Option<&str>,
    forwards: &ForwardManager,
) {
    let (entries, ports, error) =
        fetch_forwards_view(&server.address, server_name, session_id, block_id, forwards).await;
    if let Mode::Forwards(view) = &mut state.mode {
        view.apply_loaded(entries, ports, error);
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

async fn run_forwards_action(
    screen: &mut Screen,
    state: &mut App,
    outcome: &DiscoveryOutcome,
    forwards: &mut PickerForwards,
    action: ForwardsAction,
) -> Result<()> {
    let (server_index, server_name, session_id, block_id, existing_local_agent, selected_entry) =
        match &state.mode {
            Mode::Forwards(view) => {
                let agent_block = view
                    .forwards
                    .iter()
                    .find(|entry| {
                        entry.ssh_agent
                            && entry.owned_locally
                            && entry.session_id == view.session_id
                    })
                    .map(|entry| entry.block_id.clone());
                let closing_entry = match &action {
                    ForwardsAction::CloseForward { block_id, .. } => view
                        .forwards
                        .iter()
                        .find(|entry| entry.block_id == *block_id)
                        .cloned(),
                    _ => None,
                };
                (
                    view.server_index,
                    view.server_name.clone(),
                    view.session_id.clone(),
                    view.block_id.clone(),
                    agent_block,
                    closing_entry,
                )
            }
            _ => return Ok(()),
        };
    let Some(server) = outcome.servers.get(server_index) else {
        state.set_feedback(Feedback {
            text: "Selected server is no longer available".to_owned(),
            is_error: true,
        });
        return Ok(());
    };

    match action {
        ForwardsAction::ForwardPort { port, open_browser } => {
            if !ensure_forward_lock(state, forwards) {
                return Ok(());
            }
            let target_host = crate::forward::normalize_detected_host(&port.address);
            let spec = ForwardSpec {
                direction: Direction::Local,
                listen: Endpoint::Tcp {
                    host: "127.0.0.1".to_owned(),
                    port: port.port,
                },
                target: Endpoint::Tcp {
                    host: target_host,
                    port: port.port,
                },
            };
            let request = ForwardRequest::LocalPreferPort(spec);
            let persisted =
                PersistedForward::from_request(server_name.clone(), session_id.clone(), &request);
            state.set_busy(&format!("Forwarding port {}…", port.port));
            screen.draw(state)?;
            match timeout(
                FORWARDS_ACTION_TIMEOUT,
                forwards.manager.start(
                    server_name.clone(),
                    server.address.clone(),
                    session_id.clone(),
                    request,
                ),
            )
            .await
            {
                Ok(Ok(started)) => {
                    let save_warning = forwards.record_started(started.block_id.clone(), persisted);
                    let url = format!("http://{}", started.bound_listen);
                    let mut feedback = if open_browser {
                        open_browser_url(&url)
                    } else {
                        Feedback {
                            text: format!("Forwarding {url} -> {}", started.connect_display),
                            is_error: false,
                        }
                    };
                    if let Some(warning) = save_warning
                        && !feedback.is_error
                    {
                        feedback = Feedback {
                            text: warning,
                            is_error: true,
                        };
                    }
                    refresh_forwards_view(
                        state,
                        server,
                        &server_name,
                        &session_id,
                        block_id.as_deref(),
                        &forwards.manager,
                    )
                    .await;
                    state.set_feedback(feedback);
                }
                Ok(Err(err)) => {
                    state.set_feedback(Feedback {
                        text: format_prefixed_error("Forward failed", &err),
                        is_error: true,
                    });
                }
                Err(_) => {
                    state.set_feedback(Feedback {
                        text: "Forward failed: timed out".to_owned(),
                        is_error: true,
                    });
                }
            }
        }
        ForwardsAction::OpenForward { listen_addr } => {
            let Some(url) = format_browser_url_for_listen(&listen_addr) else {
                state.set_feedback(Feedback {
                    text: "Cannot open non-TCP forward in browser".to_owned(),
                    is_error: true,
                });
                return Ok(());
            };
            state.set_feedback(open_browser_url(&url));
        }
        ForwardsAction::StartCustom { raw_spec } => match parse_custom_spec(&raw_spec) {
            Ok(spec) => {
                if !ensure_forward_lock(state, forwards) {
                    return Ok(());
                }
                let request = ForwardRequest::Spec(spec);
                let persisted = PersistedForward::from_request(
                    server_name.clone(),
                    session_id.clone(),
                    &request,
                );
                state.set_busy("Starting forward…");
                screen.draw(state)?;
                match timeout(
                    FORWARDS_ACTION_TIMEOUT,
                    forwards.manager.start(
                        server_name.clone(),
                        server.address.clone(),
                        session_id.clone(),
                        request,
                    ),
                )
                .await
                {
                    Ok(Ok(started)) => {
                        let save_warning =
                            forwards.record_started(started.block_id.clone(), persisted);
                        refresh_forwards_view(
                            state,
                            server,
                            &server_name,
                            &session_id,
                            block_id.as_deref(),
                            &forwards.manager,
                        )
                        .await;
                        state.set_feedback(match save_warning {
                            Some(warning) => Feedback {
                                text: warning,
                                is_error: true,
                            },
                            None => Feedback {
                                text: format!(
                                    "Forwarding {} -> {}",
                                    started.bound_listen, started.connect_display
                                ),
                                is_error: false,
                            },
                        });
                    }
                    Ok(Err(err)) => {
                        state.set_feedback(Feedback {
                            text: format_prefixed_error("Forward failed", &err),
                            is_error: true,
                        });
                    }
                    Err(_) => {
                        state.set_feedback(Feedback {
                            text: "Forward failed: timed out".to_owned(),
                            is_error: true,
                        });
                    }
                }
            }
            Err(err) => {
                state.set_feedback(Feedback {
                    text: format_prefixed_error("Invalid forward spec", &err),
                    is_error: true,
                });
            }
        },
        ForwardsAction::ToggleSshAgent => {
            if let Some(agent_block_id) = existing_local_agent {
                state.set_busy("Stopping ssh-agent forward…");
                screen.draw(state)?;
                let _ = forwards.manager.stop(&agent_block_id).await;
                let _ = forwards.forget_closed(&server_name, &agent_block_id, None);
                state.forget_forward(&agent_block_id);
                refresh_forwards_view(
                    state,
                    server,
                    &server_name,
                    &session_id,
                    block_id.as_deref(),
                    &forwards.manager,
                )
                .await;
                state.set_feedback(Feedback {
                    text: "Stopped ssh-agent forward".to_owned(),
                    is_error: false,
                });
            } else {
                if !ensure_forward_lock(state, forwards) {
                    return Ok(());
                }
                let sock = std::env::var_os("SSH_AUTH_SOCK").filter(|v| !v.is_empty());
                let Some(sock) = sock else {
                    state.set_feedback(Feedback {
                        text: "SSH_AUTH_SOCK is not set".to_owned(),
                        is_error: true,
                    });
                    return Ok(());
                };
                let request = ForwardRequest::SshAgent {
                    socket_path: PathBuf::from(sock),
                };
                let persisted = PersistedForward::from_request(
                    server_name.clone(),
                    session_id.clone(),
                    &request,
                );
                state.set_busy("Starting ssh-agent forward…");
                screen.draw(state)?;
                match timeout(
                    FORWARDS_ACTION_TIMEOUT,
                    forwards.manager.start(
                        server_name.clone(),
                        server.address.clone(),
                        session_id.clone(),
                        request,
                    ),
                )
                .await
                {
                    Ok(Ok(started)) => {
                        let save_warning =
                            forwards.record_started(started.block_id.clone(), persisted);
                        refresh_forwards_view(
                            state,
                            server,
                            &server_name,
                            &session_id,
                            block_id.as_deref(),
                            &forwards.manager,
                        )
                        .await;
                        state.set_feedback(match save_warning {
                            Some(warning) => Feedback {
                                text: warning,
                                is_error: true,
                            },
                            None => Feedback {
                                text: "Forwarding ssh-agent".to_owned(),
                                is_error: false,
                            },
                        });
                    }
                    Ok(Err(err)) => {
                        state.set_feedback(Feedback {
                            text: format_prefixed_error("ssh-agent forward failed", &err),
                            is_error: true,
                        });
                    }
                    Err(_) => {
                        state.set_feedback(Feedback {
                            text: "ssh-agent forward failed: timed out".to_owned(),
                            is_error: true,
                        });
                    }
                }
            }
        }
        ForwardsAction::CloseForward {
            session_id: fwd_session_id,
            block_id: fwd_block_id,
        } => {
            state.set_busy("Closing forward…");
            screen.draw(state)?;
            let was_owned = forwards.manager.is_owned(&fwd_block_id);
            let feedback = if was_owned {
                let _ = forwards.manager.stop(&fwd_block_id).await;
                let _ =
                    forwards.forget_closed(&server_name, &fwd_block_id, selected_entry.as_ref());
                Feedback {
                    text: "Closed forward".to_owned(),
                    is_error: false,
                }
            } else {
                let close_res = timeout(FORWARDS_ACTION_TIMEOUT, async {
                    let (mut ctrl, _events) = Control::connect(&server.address, None).await?;
                    session::attach(&mut ctrl, &fwd_session_id).await?;
                    session::close_block(&mut ctrl, BlockRef::new(&fwd_session_id, &fwd_block_id))
                        .await
                })
                .await;
                match close_res {
                    Ok(Ok(())) => {
                        let _ = forwards.forget_closed(
                            &server_name,
                            &fwd_block_id,
                            selected_entry.as_ref(),
                        );
                        Feedback {
                            text: "Closed forward".to_owned(),
                            is_error: false,
                        }
                    }
                    Ok(Err(err))
                        if err
                            .downcast_ref::<ApiError>()
                            .is_some_and(ApiError::is_missing_target) =>
                    {
                        let _ = forwards.forget_closed(
                            &server_name,
                            &fwd_block_id,
                            selected_entry.as_ref(),
                        );
                        Feedback {
                            text: "Closed forward".to_owned(),
                            is_error: false,
                        }
                    }
                    Ok(Err(err)) => Feedback {
                        text: format_prefixed_error("Close forward failed", &err),
                        is_error: true,
                    },
                    Err(_) => Feedback {
                        text: "Close forward failed: timed out".to_owned(),
                        is_error: true,
                    },
                }
            };
            refresh_forwards_view(
                state,
                server,
                &server_name,
                &session_id,
                block_id.as_deref(),
                &forwards.manager,
            )
            .await;
            if !feedback.is_error {
                state.forget_forward(&fwd_block_id);
            }
            state.set_feedback(feedback);
        }
        ForwardsAction::Refresh => {
            state.set_busy("Refreshing forwards…");
            screen.draw(state)?;
            refresh_forwards_view(
                state,
                server,
                &server_name,
                &session_id,
                block_id.as_deref(),
                &forwards.manager,
            )
            .await;
        }
    }

    state.clear_busy();
    forwards.manager.prune_finished();
    state.set_active_forwards_count(forwards.manager.active_count());
    screen.drain_input()?;
    Ok(())
}

fn ensure_forward_lock(state: &mut App, forwards: &mut PickerForwards) -> bool {
    match forwards.ensure_lock() {
        Ok(true) => true,
        Ok(false) => {
            state.set_feedback(Feedback {
                text: "Port forwarding is locked by another zrex instance".to_owned(),
                is_error: true,
            });
            false
        }
        Err(err) => {
            state.set_feedback(Feedback {
                text: format_prefixed_error("Could not lock forwards", &err),
                is_error: true,
            });
            false
        }
    }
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
) -> DiscoveryOutcome
where
    F: AsyncFnOnce(&[ServerAddress]) -> Result<Option<(ServerAddress, Control)>>,
{
    let mut stream = new_discovery_stream(servers, local_discovery, local_probe, deadline);
    let mut outcome = DiscoveryOutcome::empty();
    while let Some(event) = stream.next().await {
        outcome.apply_event(event);
    }
    outcome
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
    use anyhow::anyhow;
    use model::{ProgramState, test_target};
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

        let outcome = discover_all(
            servers,
            LocalDiscovery::Optional,
            async |_| Ok(None),
            Instant::now() + DISCOVERY_TIME,
        )
        .await;

        assert_eq!(outcome.servers.len(), 1);
        assert_eq!(outcome.servers[0].name, "office");
        assert_eq!(outcome.sessions.len(), 1);
        assert_eq!(outcome.sessions[0].display_name(), "[office] work");
        assert_eq!(outcome.choices.len(), 1);
        assert_eq!(outcome.choices[0].server_index, 0);
        assert_eq!(outcome.choices[0].session_index, 0);
        assert_eq!(outcome.choices[0].label, "[office] work / 1 dev");
        assert_eq!(outcome.warnings.len(), 1);
        assert!(outcome.warnings[0].starts_with("dead: "));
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

        let outcome = discover_all(
            servers,
            LocalDiscovery::Optional,
            async |_| Ok(None),
            Instant::now() + DISCOVERY_TIME,
        )
        .await;

        assert_eq!(outcome.servers.len(), 1);
        assert_eq!(outcome.servers[0].name, "fresh");
        assert!(outcome.sessions.is_empty());
        assert!(outcome.choices.is_empty());
        assert!(outcome.warnings.is_empty());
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
            local_missing.unreachable_error(),
            "local: server is not running"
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

        let outcome = discover_all(
            loaded.servers,
            loaded.local_discovery,
            async |_| Ok(None),
            Instant::now() + DISCOVERY_TIME,
        )
        .await;
        assert!(outcome.servers.is_empty());
        assert!(outcome.warnings.is_empty());
        assert!(outcome.has_no_sources(loaded.has_configured_sources));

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
        let outcome = discover_all(
            loaded.servers,
            loaded.local_discovery,
            async |_| Ok(None),
            Instant::now() + DISCOVERY_TIME,
        )
        .await;
        assert!(!outcome.has_no_sources(loaded.has_configured_sources));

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
        let outcome = discover_all(
            loaded.servers,
            loaded.local_discovery,
            async |_| Ok(None),
            Instant::now() + DISCOVERY_TIME,
        )
        .await;
        assert!(!outcome.has_no_sources(loaded.has_configured_sources));

        // 4. Local probe fails with a connection error -> source existed.
        let outcome = discover_all(
            Vec::new(),
            LocalDiscovery::Optional,
            async |_| Err(anyhow!("local: connection refused")),
            Instant::now() + DISCOVERY_TIME,
        )
        .await;
        assert!(outcome.servers.is_empty());
        assert_eq!(outcome.warnings.len(), 1);
        assert!(!outcome.has_no_sources(false));

        // 5. Local probe times out -> do not mask timeout as no sources.
        let outcome = discover_all(
            Vec::new(),
            LocalDiscovery::Optional,
            async |_| std::future::pending().await,
            Instant::now() + Duration::from_millis(10),
        )
        .await;
        assert!(outcome.servers.is_empty());
        assert_eq!(outcome.warnings.len(), 1);
        assert!(!outcome.has_no_sources(false));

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
        let outcome = discover_all(
            loaded.servers,
            loaded.local_discovery,
            async |_| Ok(None),
            Instant::now() + DISCOVERY_TIME,
        )
        .await;
        assert!(outcome.servers.is_empty());
        assert_eq!(outcome.warnings.len(), 1);
        assert!(!outcome.has_no_sources(loaded.has_configured_sources));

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
        let outcome = discover_all(
            loaded.servers,
            loaded.local_discovery,
            async |_| Ok(None),
            Instant::now() + DISCOVERY_TIME,
        )
        .await;
        assert!(outcome.servers.is_empty());
        assert_eq!(outcome.warnings.len(), 1);
        assert_eq!(outcome.unreachable_error(), "local: server is not running");
        assert!(!outcome.has_no_sources(loaded.has_configured_sources));
    }

    fn discovery_warning_feedback(warnings: &[String]) -> Option<Feedback> {
        super::view::format_warnings(warnings).map(|text| Feedback {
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
        let outcome = discover_all(
            vec![Server {
                name: "office".to_owned(),
                address: saved_url.parse().unwrap(),
            }],
            LocalDiscovery::Required,
            async |_| std::future::pending().await,
            Instant::now() + Duration::from_millis(50),
        )
        .await;
        assert_eq!(outcome.servers.len(), 1);
        assert_eq!(outcome.servers[0].name, "office");
        assert_eq!(outcome.warnings, vec!["local server detection timed out"]);

        // Matching saved server address deduplicates cleanly.
        let saved_addr: ServerAddress = saved_url.parse().unwrap();
        let outcome = discover_all(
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
        assert_eq!(outcome.servers.len(), 1);
        assert_eq!(outcome.servers[0].name, "office");
        assert!(outcome.warnings.is_empty());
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
            AttachOutcome::Quit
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
            AttachOutcome::Return {
                focus: Some(FocusTarget {
                    server_name: "office".to_owned(),
                    session_id: "session:1".to_owned(),
                    block_id: "block:2".to_owned(),
                }),
                feedback: None,
            }
        );

        assert_eq!(
            classify_attach_result(
                "Create session failed",
                "local".to_owned(),
                Ok(client::AttachExit::BlockClosed),
            ),
            AttachOutcome::Return {
                focus: None,
                feedback: Some(Feedback {
                    text: "The block closed".to_owned(),
                    is_error: false,
                }),
            }
        );

        assert_eq!(
            classify_attach_result(
                "Create window failed",
                "local".to_owned(),
                Ok(client::AttachExit::SessionClosed),
            ),
            AttachOutcome::Return {
                focus: None,
                feedback: Some(Feedback {
                    text: "The session closed".to_owned(),
                    is_error: false,
                }),
            }
        );

        assert_eq!(
            classify_attach_result(
                "Create window failed",
                "office".to_owned(),
                Err(anyhow!("connection refused")),
            ),
            AttachOutcome::Return {
                focus: None,
                feedback: Some(Feedback {
                    text: "Create window failed: connection refused".to_owned(),
                    is_error: true,
                }),
            }
        );
    }

    #[test]
    fn apply_discovery_event_updates_incrementally_and_handles_timeouts() {
        let mut outcome = DiscoveryOutcome {
            server_slots: vec![0],
            servers: vec![Server {
                name: "local".to_owned(),
                address: "http://127.0.0.1:7297".parse().unwrap(),
            }],
            sessions: vec![SessionChoice {
                server_index: 0,
                server_name: "local".to_owned(),
                session_id: "session:1".to_owned(),
                label: "work".to_owned(),
            }],
            choices: vec![test_target(
                0,
                0,
                "[local] work / 1 zsh",
                "session:1",
                "block:1",
            )],
            forwards: Vec::new(),
            warnings: Vec::new(),
            attempted_any: true,
        };
        let mut state = App::new(
            outcome.choices.clone(),
            outcome.sessions.clone(),
            vec!["local".to_owned()],
        );
        state.reset_after_attach(
            Some(FocusTarget {
                server_name: "local".to_owned(),
                session_id: "session:2".to_owned(),
                block_id: "block:2".to_owned(),
            }),
            None,
        );

        // If a remote server times out while local is still reachable, local stays intact and
        // the timeout warning is surfaced immediately.
        apply_discovery_event(
            &mut outcome,
            &mut state,
            DiscoveryEvent {
                slot: 1,
                outcome: ProbeOutcome::Failed {
                    server: None,
                    error: anyhow!("remote: discovery timed out"),
                },
            },
            true,
            false,
        );
        assert_eq!(outcome.servers.len(), 1);
        assert_eq!(outcome.choices.len(), 1);
        assert_eq!(outcome.warnings, vec!["remote: discovery timed out"]);

        // A subsequent successful update for local replaces slot 0 in place and exposes new sessions.
        apply_discovery_event(
            &mut outcome,
            &mut state,
            DiscoveryEvent {
                slot: 0,
                outcome: ProbeOutcome::Connected {
                    server: Server {
                        name: "local".to_owned(),
                        address: "http://127.0.0.1:7297".parse().unwrap(),
                    },
                    value: ServerDiscovery {
                        sessions: vec![
                            ("session:1".to_owned(), "work".to_owned()),
                            ("session:2".to_owned(), "fresh".to_owned()),
                        ],
                        targets: vec![
                            test_target(0, 0, "[local] work / 1 zsh", "session:1", "block:1"),
                            test_target(0, 1, "[local] fresh / 1 zsh", "session:2", "block:2"),
                        ],
                        missing_views: 0,
                        forwards: Vec::new(),
                    },
                },
            },
            false,
            false,
        );
        assert_eq!(outcome.choices.len(), 2);
        assert_eq!(outcome.sessions.len(), 2);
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

        let mut outcome = DiscoveryOutcome::empty();
        assert_eq!(outcome.apply_event(first), None);
        assert_eq!(outcome.server_names(), vec!["fast"]);
        assert_eq!(outcome.choices.len(), 1);

        // Second event is the slow server timing out at the deadline.
        let second = stream.next().await.unwrap();
        assert_eq!(second.slot, 1);
        assert!(stream.pending_names().is_empty());
        assert!(stream.is_empty());
        let warning = outcome.apply_event(second).unwrap();
        assert!(
            warning.contains("rebooting:") && warning.contains("timed out"),
            "unexpected warning: {warning}"
        );
        assert_eq!(outcome.server_names(), vec!["fast"]);
        assert!(stream.next().await.is_none());
        slow_task.abort();
    }
    #[test]
    fn discovery_outcome_maintains_canonical_order_and_removes_timed_out_servers() {
        let mut outcome = DiscoveryOutcome::empty();

        // Slot 2 arrives first, then slot 0, then slot 1: servers/sessions/choices stay ordered.
        outcome.apply_event(DiscoveryEvent {
            slot: 2,
            outcome: ProbeOutcome::Connected {
                server: Server {
                    name: "beta".to_owned(),
                    address: "http://10.0.0.2:7297".parse().unwrap(),
                },
                value: ServerDiscovery {
                    sessions: vec![("s:beta".to_owned(), "b".to_owned())],
                    targets: vec![test_target(0, 0, "[beta] b / 1 zsh", "s:beta", "b:beta")],
                    missing_views: 0,
                    forwards: Vec::new(),
                },
            },
        });
        outcome.apply_event(DiscoveryEvent {
            slot: 0,
            outcome: ProbeOutcome::Connected {
                server: Server {
                    name: "local".to_owned(),
                    address: "http://127.0.0.1:7297".parse().unwrap(),
                },
                value: ServerDiscovery {
                    sessions: vec![("s:local".to_owned(), "l".to_owned())],
                    targets: vec![test_target(0, 0, "[local] l / 1 zsh", "s:local", "b:local")],
                    missing_views: 0,
                    forwards: Vec::new(),
                },
            },
        });
        outcome.apply_event(DiscoveryEvent {
            slot: 1,
            outcome: ProbeOutcome::Connected {
                server: Server {
                    name: "alpha".to_owned(),
                    address: "http://10.0.0.1:7297".parse().unwrap(),
                },
                value: ServerDiscovery {
                    sessions: vec![("s:alpha".to_owned(), "a".to_owned())],
                    targets: vec![test_target(0, 0, "[alpha] a / 1 zsh", "s:alpha", "b:alpha")],
                    missing_views: 0,
                    forwards: Vec::new(),
                },
            },
        });

        assert_eq!(outcome.server_names(), vec!["local", "alpha", "beta"]);
        assert_eq!(
            outcome
                .sessions
                .iter()
                .map(|s| (s.server_index, s.server_name.as_str()))
                .collect::<Vec<_>>(),
            vec![(0, "local"), (1, "alpha"), (2, "beta")]
        );
        assert_eq!(
            outcome
                .choices
                .iter()
                .map(|t| (t.server_index, t.session_index, t.block_id.as_str()))
                .collect::<Vec<_>>(),
            vec![(0, 0, "b:local"), (1, 1, "b:alpha"), (2, 2, "b:beta")]
        );

        // If alpha later times out on refresh, its stale entries are removed and beta reindexes cleanly.
        let warning = outcome.apply_event(DiscoveryEvent {
            slot: 1,
            outcome: ProbeOutcome::Failed {
                server: None,
                error: anyhow!("alpha: discovery timed out"),
            },
        });
        assert_eq!(warning.as_deref(), Some("alpha: discovery timed out"));
        assert_eq!(outcome.server_names(), vec!["local", "beta"]);
        assert_eq!(
            outcome
                .sessions
                .iter()
                .map(|s| (s.server_index, s.server_name.as_str()))
                .collect::<Vec<_>>(),
            vec![(0, "local"), (1, "beta")]
        );
        assert_eq!(
            outcome
                .choices
                .iter()
                .map(|t| (t.server_index, t.session_index, t.block_id.as_str()))
                .collect::<Vec<_>>(),
            vec![(0, 0, "b:local"), (1, 1, "b:beta")]
        );
    }

    #[test]
    fn classify_attach_result_handles_cancelled_pre_attach() {
        assert_eq!(
            classify_attach_result(
                "Attach failed",
                "remote".to_owned(),
                Ok(client::AttachExit::Cancelled { quit: false }),
            ),
            AttachOutcome::Return {
                focus: None,
                feedback: None,
            }
        );
        assert_eq!(
            classify_attach_result(
                "Attach failed",
                "remote".to_owned(),
                Ok(client::AttachExit::Cancelled { quit: true }),
            ),
            AttachOutcome::Quit
        );
    }

    #[test]
    fn silent_auto_refresh_updates_status_and_ignores_transient_failures() {
        let mut outcome = DiscoveryOutcome::empty();
        let mut state = App::new(Vec::new(), Vec::new(), Vec::new());
        let server = Server {
            name: "office".to_owned(),
            address: "https://office.example".parse().unwrap(),
        };

        // Initial discovery populates the target with "working" status.
        apply_discovery_event(
            &mut outcome,
            &mut state,
            DiscoveryEvent {
                slot: 1,
                outcome: ProbeOutcome::Connected {
                    server: server.clone(),
                    value: ServerDiscovery {
                        sessions: vec![("s:1".to_owned(), "api".to_owned())],
                        targets: vec![
                            test_target(0, 0, "[office] api / 1 claude", "s:1", "b:1")
                                .with_status(ProgramState::Working, "working claude"),
                        ],
                        missing_views: 0,
                        forwards: Vec::new(),
                    },
                },
            },
            false,
            false,
        );
        assert_eq!(outcome.choices.len(), 1);
        assert_eq!(
            outcome.choices[0].status.as_ref().map(|s| s.state),
            Some(ProgramState::Working)
        );

        // A transient failure during silent auto-refresh keeps existing entries and avoids warnings.
        apply_discovery_event(
            &mut outcome,
            &mut state,
            DiscoveryEvent {
                slot: 1,
                outcome: ProbeOutcome::Failed {
                    server: None,
                    error: anyhow!("office: discovery timed out"),
                },
            },
            false,
            true,
        );
        assert_eq!(outcome.choices.len(), 1);
        assert!(outcome.warnings.is_empty());

        // A subsequent silent refresh updates the agent status to "done" in place.
        apply_discovery_event(
            &mut outcome,
            &mut state,
            DiscoveryEvent {
                slot: 1,
                outcome: ProbeOutcome::Connected {
                    server,
                    value: ServerDiscovery {
                        sessions: vec![("s:1".to_owned(), "api".to_owned())],
                        targets: vec![
                            test_target(0, 0, "[office] api / 1 claude", "s:1", "b:1")
                                .with_status(ProgramState::Done, "done claude"),
                        ],
                        missing_views: 0,
                        forwards: Vec::new(),
                    },
                },
            },
            false,
            true,
        );
        assert_eq!(outcome.choices.len(), 1);
        assert_eq!(
            outcome.choices[0].status.as_ref().map(|s| s.state),
            Some(ProgramState::Done)
        );
    }
}
