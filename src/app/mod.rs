mod keys;
mod replies;
mod rpc;
mod terminal;

use std::collections::VecDeque;
use std::future::Future;
use std::io::{IsTerminal, Write};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use base64::Engine as _;
use serde_json::{Value, json};
use tokio::signal::unix::{SignalKind, signal};

use crate::config::{self, DetachKey, ServerConfig};
use crate::forward::browser;
use crate::rex::control::{
    CALL_TIME, CallTimeout, Control, Events, HandshakeRejected, UnsupportedRevision,
};
use crate::rex::data::{Data, StreamClosed};
use crate::rex::proto;
use crate::rex::stream::{self, Filter};
use crate::rex::{BlockRef, CONNECT_TIME, ServerAddress};
use crate::session;

use self::keys::{KeyAction, contains_detach_for, detect_detach_in_input, find_next_key_action};
use self::replies::{
    ProbeDeadline, Replies, Theme, has_da1_reply, parse_theme_reply, reports_scheme,
    theme_query_batches,
};
use self::rpc::{
    InflightCall, Push, clipboard, finish_inflight, format_vt, parse_ticket, publish, start_take,
    start_ticket, ticket,
};
use self::terminal::{
    InputReader, Interruptible, PreAttachOutcome, Screen, THEME_PROBE_IDLE, THEME_PROBE_MAX,
    TerminalMode,
};

/// Cap each `com.superlogical.terminal.write` request so huge pastes stay well
/// within WebSocket frame limits while normal input goes out in one call.
const MAX_WRITE_BYTES: usize = 64 * 1024;
const MAX_DRAIN_BYTES: usize = 64 * 1024;
const MAX_DRAIN_CHUNKS: usize = 16;
const MAX_DEFERRED_OUT_BYTES: usize = 1024 * 1024;
const MAX_REMOTE_OPENS: usize = 4;
const REMOTE_OPEN_WINDOW: Duration = Duration::from_secs(10);
const PROBE_EVERY: Duration = Duration::from_secs(10);
const PROBE_TIME: Duration = Duration::from_secs(5);
const DETACH_TIME: Duration = Duration::from_secs(1);
const RETRY_FIRST: Duration = Duration::from_millis(250);
const RETRY_MAX: Duration = Duration::from_secs(5);
const TITLE_QUERY_TIMEOUT: Duration = Duration::from_millis(250);

pub fn ensure_terminal() -> Result<()> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        bail!("zrex needs a terminal to attach to a session");
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachExit {
    Detached {
        session_id: String,
        block_id: String,
        /// True when a second detach sequence was already read right behind the
        /// first detach sequence (fast double-detach).
        double_detach: bool,
    },
    /// User cancelled before the block was fully attached (e.g. while
    /// connecting to a slow or unreachable server).
    Cancelled {
        /// True when the user pressed `Ctrl-C` or double-detached.
        quit: bool,
    },
    BlockClosed,
    SessionClosed,
}

impl AttachExit {
    pub fn closed_message(&self) -> Option<&'static str> {
        match self {
            Self::BlockClosed => Some("the block closed"),
            Self::SessionClosed => Some("the session closed"),
            Self::Detached { .. } | Self::Cancelled { .. } => None,
        }
    }

    fn cli_message(&self) -> String {
        match self {
            Self::Detached { session_id, .. } => format!("detached from {session_id}"),
            Self::Cancelled { .. } => "cancelled".to_owned(),
            other => other.closed_message().unwrap_or_default().to_owned(),
        }
    }
}

pub async fn attach(
    server_config: &ServerConfig,
    target: Option<String>,
    window: Option<String>,
    block: Option<String>,
    detach_key: DetachKey,
) -> Result<()> {
    ensure_terminal()?;
    let (server, mut ctrl, events) = server_config.connect().await?;
    let session_id = match target.as_deref() {
        Some(target) => session::find_or_create(&mut ctrl, target).await?,
        None => session::pick(&mut ctrl, None).await?,
    };
    let (window, block) = match window.as_deref() {
        Some(selector) => {
            session::attach(&mut ctrl, &session_id).await?;
            let (win_id, blk) =
                session::ensure_window(&mut ctrl, &session_id, selector, block.as_deref()).await?;
            (Some(win_id), blk)
        }
        None => (None, block),
    };
    let exit = attach_block(
        &server,
        ctrl,
        events,
        &session_id,
        BlockSelection::Selectors(window.as_deref(), block.as_deref()),
        TerminalMode::RestoreOnLeave,
        detach_key,
    )
    .await?;
    println!("{}", exit.cli_message());
    Ok(())
}

/// Runs a pre-attach network step while listening for the detach key or `Ctrl-C`
/// so connecting to a dead/rebooting server while raw mode is active never freezes.
async fn run_pre_attach<T>(
    detach_key: DetachKey,
    future: impl Future<Output = Result<T>>,
) -> Result<std::result::Result<T, AttachExit>> {
    let mut input = InputReader::spawn()?;
    let outcome = input.await_or_cancel(detach_key, future).await;
    let extra_detach = input.stop_and_drain_detach(detach_key);
    match outcome {
        PreAttachOutcome::Done(result) => Ok(Ok(result?)),
        PreAttachOutcome::Cancelled { quit } => Ok(Err(AttachExit::Cancelled {
            quit: quit || extra_detach,
        })),
    }
}

/// Picker targets are a snapshot of existing IDs, never creation selectors.
pub async fn attach_existing(
    server: &ServerAddress,
    session_id: &str,
    block_id: &str,
    detach_key: DetachKey,
) -> Result<AttachExit> {
    ensure_terminal()?;
    let (ctrl, events) = match run_pre_attach(detach_key, async {
        let (mut ctrl, events) = Control::connect(server, None).await?;
        session::attach(&mut ctrl, session_id).await?;
        Ok((ctrl, events))
    })
    .await?
    {
        Ok(pair) => pair,
        Err(exit) => return Ok(exit),
    };
    attach_block(
        server,
        ctrl,
        events,
        session_id,
        BlockSelection::Exact(block_id),
        TerminalMode::KeepRawOnLeave,
        detach_key,
    )
    .await
}

pub async fn attach_new_session(
    server: &ServerAddress,
    label: Option<&str>,
    detach_key: DetachKey,
) -> Result<AttachExit> {
    ensure_terminal()?;
    let (ctrl, events, session_id) = match run_pre_attach(detach_key, async {
        let (mut ctrl, events) = Control::connect(server, None).await?;
        let session_id = session::create(&mut ctrl, label).await?;
        Ok((ctrl, events, session_id))
    })
    .await?
    {
        Ok(triple) => triple,
        Err(exit) => return Ok(exit),
    };
    attach_block(
        server,
        ctrl,
        events,
        &session_id,
        BlockSelection::Selectors(None, None),
        TerminalMode::KeepRawOnLeave,
        detach_key,
    )
    .await
}

pub async fn attach_new_window(
    server: &ServerAddress,
    session_id: &str,
    label: Option<&str>,
    detach_key: DetachKey,
) -> Result<AttachExit> {
    ensure_terminal()?;
    let (ctrl, events, window_id) = match run_pre_attach(detach_key, async {
        let (mut ctrl, events) = Control::connect(server, None).await?;
        session::attach(&mut ctrl, session_id).await?;
        let window_id = session::new_window(&mut ctrl, session_id, label).await?;
        Ok((ctrl, events, window_id))
    })
    .await?
    {
        Ok(triple) => triple,
        Err(exit) => return Ok(exit),
    };
    attach_block(
        server,
        ctrl,
        events,
        session_id,
        BlockSelection::Selectors(Some(&window_id), None),
        TerminalMode::KeepRawOnLeave,
        detach_key,
    )
    .await
}

#[derive(Clone, Copy)]
enum BlockSelection<'a> {
    Selectors(Option<&'a str>, Option<&'a str>),
    Exact(&'a str),
}

enum LoopExit {
    Detach { double: bool, mode: DetachMode },
    Ended(Ending),
}

async fn attach_block(
    server: &ServerAddress,
    mut ctrl: Control,
    mut events: Events,
    session_id: &str,
    selection: BlockSelection<'_>,
    terminal_mode: TerminalMode,
    detach_key: DetachKey,
) -> Result<AttachExit> {
    let size = crossterm::terminal::size()?;
    let allow_remote_open =
        config::resolve_allow_remote_open(std::env::var("ZREX_ALLOW_REMOTE_OPEN").ok().as_deref())?;
    let mut guard = Screen::enter(terminal_mode)?;
    let probed = guard.probe_theme();
    let mut input = InputReader::spawn()?;
    let mut attached = match input
        .await_or_cancel(
            detach_key,
            Attached::start(&mut ctrl, session_id, server, selection, size, probed.theme),
        )
        .await
    {
        PreAttachOutcome::Done(Ok(attached)) => attached,
        PreAttachOutcome::Done(Err(error)) => {
            input.stop();
            let _ = guard.leave_and_drain(detach_key, probed.replied);
            return Err(error);
        }
        PreAttachOutcome::Cancelled { mut quit } => {
            quit |= input.stop_and_drain_detach(detach_key);
            quit |= guard.leave_and_drain(detach_key, probed.replied)?;
            return Ok(AttachExit::Cancelled { quit });
        }
    };
    attached.detach_key = detach_key;
    attached.host_replied = probed.replied;
    attached.allow_remote_open = allow_remote_open;
    // Replies the probe cut off (or any delayed scheme report after
    // WATCH_SCHEME) can arrive after probe_theme returns, so the reader that
    // takes over stdin starts out holding any unfinished tail and expecting
    // split host replies.
    attached.replies.hold_probe(probed.tail, !probed.da1_seen);

    let mut winch = signal(SignalKind::window_change())?;
    let mut probe = tokio::time::interval(PROBE_EVERY);
    probe.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    probe.reset();
    let mut probe_inflight: Option<InflightCall> = None;
    let mut token = ctrl.reconnect_token.clone();

    let exit = 'attach: loop {
        let mut lost: Option<anyhow::Error> = None;
        tokio::select! {
            chunk = attached.data.next_chunk() => {
                match chunk {
                    Some(Ok(bytes)) => {
                        match input
                            .await_or_detach(detach_key, false, attached.feed(&bytes, &mut ctrl))
                            .await
                        {
                            Interruptible::Detach { double } => {
                                break 'attach LoopExit::Detach {
                                    double,
                                    mode: DetachMode::Immediate,
                                };
                            }
                            Interruptible::Done(Err(error)) => lost = Some(error),
                            Interruptible::Done(Ok(())) => {
                                let mut drained_bytes = bytes.len();
                                let mut drained_chunks = 1usize;
                                while drained_bytes < MAX_DRAIN_BYTES
                                    && drained_chunks < MAX_DRAIN_CHUNKS
                                    && let Some(next) = attached.data.try_next_chunk()
                                {
                                    match next {
                                        Ok(more) => {
                                            drained_bytes += more.len();
                                            drained_chunks += 1;
                                            match input
                                                .await_or_detach(
                                                    detach_key,
                                                    false,
                                                    attached.feed(&more, &mut ctrl),
                                                )
                                                .await
                                            {
                                                Interruptible::Detach { double } => {
                                                    break 'attach LoopExit::Detach {
                                                        double,
                                                        mode: DetachMode::Immediate,
                                                    };
                                                }
                                                Interruptible::Done(Err(error)) => {
                                                    lost = Some(error);
                                                    break;
                                                }
                                                Interruptible::Done(Ok(())) => {}
                                            }
                                        }
                                        Err(error) if closed_block(&error) => {
                                            attached.flush(guard.out())?;
                                            break 'attach LoopExit::Ended(Ending::Block);
                                        }
                                        Err(error) => {
                                            lost = Some(stream_lost(error));
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Some(Err(error)) if closed_block(&error) => {
                        break 'attach LoopExit::Ended(Ending::Block);
                    }
                    Some(Err(error)) => lost = Some(stream_lost(error)),
                    None => lost = Some(data_ended()),
                }
            }
            message = events.recv() => {
                match message {
                    Some((name, payload)) => {
                        match input
                            .await_or_detach(
                                detach_key,
                                false,
                                attached.event(&name, &payload, &mut ctrl),
                            )
                            .await
                        {
                            Interruptible::Detach { double } => {
                                break 'attach LoopExit::Detach {
                                    double,
                                    mode: DetachMode::Immediate,
                                };
                            }
                            Interruptible::Done(Ok(Some(ending))) => {
                                break 'attach LoopExit::Ended(ending);
                            }
                            Interruptible::Done(Ok(None)) => {}
                            Interruptible::Done(Err(error)) => lost = Some(error),
                        }
                    }
                    None => lost = Some(anyhow!("the control connection ended")),
                }
            }
            Some(bytes) = input.recv() => {
                match attached.burst(&bytes, &mut input, &mut ctrl).await {
                    Ok(Flow::Detach { double }) => {
                        break 'attach LoopExit::Detach {
                            double,
                            mode: DetachMode::Graceful,
                        };
                    }
                    Ok(Flow::Continue) => {}
                    Err(error) => lost = Some(error),
                }
            }
            // Rex runs `com.superlogical.terminal.write` calls concurrently, so
            // wait for each write to be queued on the server before sending the
            // next coalesced batch.
            result = finish_inflight(&mut attached.write_inflight) => {
                match result {
                    Ok(_) => {
                        if let Err(error) = attached.pump_write(&mut ctrl) {
                            lost = Some(error);
                        }
                    }
                    Err(error) if write_target_gone(&error) => {
                        // The block or session already closed on the server;
                        // wait for the close event or data stream end instead
                        // of failing the attach loop with an error.
                        attached.write_queue.clear();
                    }
                    Err(error) => lost = Some(error),
                }
            }
            // Non-blocking liveness probe reply so a black-holed connection
            // never blocks detach or user input.
            result = finish_inflight(&mut probe_inflight) => {
                if let Err(error) = result {
                    lost = Some(error);
                }
            }
            // A fragment the host stopped sending was typing after all.
            _ = stalled(attached.replies.due()) => {
                // Another arm can hold the loop long enough for the host's
                // continuation to queue up behind it, so take that first.
                if input.is_empty() {
                    match attached.flush_held(&mut input, &mut ctrl).await {
                        Ok(Flow::Continue) => {}
                        Ok(Flow::Detach { double }) => {
                            break 'attach LoopExit::Detach {
                                double,
                                mode: DetachMode::Immediate,
                            };
                        }
                        Err(error) => lost = Some(error),
                    }
                } else {
                    attached.replies.defer();
                }
            }
            _ = winch.recv() => {
                if let Ok((cols, rows)) = crossterm::terminal::size() {
                    match input
                        .await_or_detach(detach_key, false, attached.resize(cols, rows, &mut ctrl))
                        .await
                    {
                        Interruptible::Detach { double } => {
                            break 'attach LoopExit::Detach {
                                double,
                                mode: DetachMode::Immediate,
                            };
                        }
                        Interruptible::Done(Err(error)) => lost = Some(error),
                        Interruptible::Done(Ok(())) => {}
                    }
                }
            }
            _ = probe.tick() => {
                // A socket reports a dead network only when something uses
                // it, so use it — without blocking the event loop while waiting
                // for the reply.
                if probe_inflight.is_none() {
                    match ctrl.start_call_guarded("server.version", Value::Null) {
                        Ok(pending) => {
                            probe_inflight = Some(InflightCall {
                                method: "server.version",
                                timeout: PROBE_TIME,
                                pending,
                                deadline: tokio::time::Instant::now() + PROBE_TIME,
                            });
                        }
                        Err(error) => lost = Some(error),
                    }
                }
            }
        }

        if lost.is_none() && attached.theme_dirty {
            match attached
                .refresh_theme(guard.out(), &mut input, &mut ctrl)
                .await
            {
                Ok(Flow::Continue) => {}
                Ok(Flow::Detach { double }) => {
                    break 'attach LoopExit::Detach {
                        double,
                        mode: DetachMode::Graceful,
                    };
                }
                Err(error) => lost = Some(error),
            }
        }

        if let Some(error) = lost {
            if !transient(&ctrl, &error) {
                return Err(error);
            }
            probe_inflight = None;
            // Flush any bytes already fed through `attached.filter` before
            // inspecting `host_is_ground()` so `guard.out()` matches filter state
            // and cannot split a completed sequence with the reconnecting title.
            attached.flush(guard.out())?;
            let wrote_reconnecting_title = attached.filter.host_is_ground();
            if wrote_reconnecting_title {
                write_reconnecting_title(guard.out(), detach_key)?;
            }
            match recover(
                &mut token,
                &mut ctrl,
                &mut events,
                &mut attached,
                &mut input,
            )
            .await?
            {
                Recovered::Live => {
                    probe.reset();
                    if attached.primed
                        && wrote_reconnecting_title
                        && attached.filter.host_is_ground()
                    {
                        let title = attached
                            .last_title
                            .as_deref()
                            .or(attached.fallback_title.as_deref())
                            .unwrap_or("");
                        attached
                            .out
                            .extend_from_slice(&stream::format_osc_title(b'0', title, b"\x07"));
                    }
                }
                Recovered::Detach { double } => {
                    break 'attach LoopExit::Detach {
                        double,
                        mode: DetachMode::Immediate,
                    };
                }
                Recovered::Ended(ending) => {
                    break 'attach LoopExit::Ended(ending);
                }
            }
        }

        attached.flush(guard.out())?;
    };

    match exit {
        LoopExit::Detach { double, mode } => {
            finish_detach(&mut ctrl, &mut input, &mut guard, attached, double, mode).await
        }
        LoopExit::Ended(ending) => finish_ending(
            &mut input,
            &mut guard,
            attached.detach_key,
            attached.host_replied,
            ending,
        ),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DetachMode {
    /// Connected: drain queued and in-flight keystrokes before `session.detach`.
    Graceful,
    /// Interrupted during reconnect: skip draining writes and just send `session.detach`.
    Immediate,
}

fn finish_ending(
    input: &mut InputReader,
    guard: &mut Screen,
    detach_key: DetachKey,
    host_replied: bool,
    ending: Ending,
) -> Result<AttachExit> {
    input.stop();
    let _ = guard.leave_and_drain(detach_key, host_replied)?;
    Ok(ending.into_exit())
}

async fn finish_detach(
    ctrl: &mut Control,
    input: &mut InputReader,
    guard: &mut Screen,
    mut attached: Attached<'_>,
    mut double_detach: bool,
    mode: DetachMode,
) -> Result<AttachExit> {
    let detach_key = attached.detach_key;
    double_detach |= input.stop_and_drain_detach(detach_key);
    match mode {
        DetachMode::Graceful => detach(ctrl, &mut attached).await,
        DetachMode::Immediate => {
            if !ctrl.is_lost() {
                let _ = ctrl.post("session.detach", json!({"session_id": attached.session_id}));
                tokio::task::yield_now().await;
            }
        }
    }
    double_detach |= guard.leave_and_drain(detach_key, attached.host_replied)?;
    Ok(AttachExit::Detached {
        session_id: attached.session_id,
        block_id: attached.block_id,
        double_detach,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Flow {
    Continue,
    Detach { double: bool },
}

impl Flow {
    fn detach_after(tail: &[u8], detach_key: DetachKey) -> Self {
        Self::Detach {
            double: contains_detach_for(tail, detach_key),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Ending {
    Block,
    Session,
}

impl Ending {
    fn into_exit(self) -> AttachExit {
        match self {
            Ending::Block => AttachExit::BlockClosed,
            Ending::Session => AttachExit::SessionClosed,
        }
    }
}

struct RemoteOpenLimiter {
    recent: VecDeque<Instant>,
}

impl RemoteOpenLimiter {
    fn new() -> Self {
        Self {
            recent: VecDeque::new(),
        }
    }

    fn allow(&mut self, now: Instant) -> bool {
        while let Some(&oldest) = self.recent.front() {
            if now.saturating_duration_since(oldest) >= REMOTE_OPEN_WINDOW {
                self.recent.pop_front();
            } else {
                break;
            }
        }
        if self.recent.len() >= MAX_REMOTE_OPENS {
            return false;
        }
        self.recent.push_back(now);
        true
    }
}

/// The `client.reply` that answers a `client_perform_requested` event, or
/// `None` when the event names no call to answer.
fn perform_reply(body: &Value, open: impl FnOnce(&str) -> Result<()>) -> Option<Value> {
    let req: proto::PerformRequest = serde_json::from_value(body.clone()).ok()?;
    let call_id = req.call_id;
    let reply = match req.action.as_str() {
        "client.url.open" => {
            let url = req.args.get("url").and_then(Value::as_str);
            match url {
                Some(url) => match open(url) {
                    Ok(()) => json!({"call_id": call_id, "result": null}),
                    Err(error) => reply_error(&call_id, "refused", &format!("{error:#}")),
                },
                None => reply_error(
                    &call_id,
                    "bad_request",
                    "client.url.open needs a url argument",
                ),
            }
        }
        // Answering an action zrex cannot perform keeps `rex open` from
        // waiting out its whole timeout for an answer that never comes.
        other => reply_error(
            &call_id,
            "not_supported",
            &format!("zrex cannot perform {other}"),
        ),
    };
    Some(reply)
}

fn reply_error(call_id: &str, code: &str, message: &str) -> Value {
    json!({"call_id": call_id, "error": {"code": code, "message": message}})
}

struct Attached<'a> {
    server: &'a ServerAddress,
    session_id: String,
    block_id: String,
    client_id: String,
    size: (u16, u16),
    theme: Theme,
    fallback_title: Option<String>,
    last_title: Option<String>,
    data: Data,
    filter: Filter,
    pending: Vec<u8>,
    out: Vec<u8>,
    deferred_out: Vec<u8>,
    input_buf: Vec<u8>,
    write_queue: String,
    write_inflight: Option<InflightCall>,
    replies: Replies,
    detach_key: DetachKey,
    allow_remote_open: bool,
    open_limiter: RemoteOpenLimiter,
    host_replied: bool,
    primed: bool,
    theme_dirty: bool,
    owns: bool,
}

impl<'a> Attached<'a> {
    async fn start(
        ctrl: &mut Control,
        session_id: &str,
        server: &'a ServerAddress,
        selection: BlockSelection<'_>,
        (cols, rows): (u16, u16),
        theme: Theme,
    ) -> Result<Self> {
        let bootstrap = ctrl
            .call(
                "session.bootstrap",
                json!({
                    "event_scope": "all",
                    "preferred_session_id": session_id,
                }),
            )
            .await?;
        let parsed: proto::BootstrapReply =
            serde_json::from_value(bootstrap.clone()).unwrap_or_default();
        let client_id = parsed
            .client_id
            .filter(|id| !id.is_empty())
            .ok_or_else(|| anyhow!("bootstrap returned no client_id"))?;
        let view = parsed
            .selected_session
            .and_then(|selected| selected.view)
            .ok_or_else(|| anyhow!("bootstrap attached to no session"))?;
        let block_id = match selection {
            BlockSelection::Exact(id) if session::has_block(&view, id) => id.to_owned(),
            BlockSelection::Exact(id) => bail!("the selected block {id} is no longer available"),
            BlockSelection::Selectors(window, block) => session::block_of(&view, window, block)
                .ok_or_else(|| match (window, block) {
                    (_, Some(blk)) => anyhow!("the window has no block {blk}"),
                    (Some(win), None) => anyhow!("the session has no window {win}"),
                    (None, None) => anyhow!("the session's active window shows no block"),
                })?,
        };
        let fallback_title = session::fallback_title_for(&bootstrap, &view, &block_id);

        let block = BlockRef::new(session_id, &block_id);
        start_take(ctrl, block)?.finish().await?;
        let ticket_call = start_ticket(ctrl, block)?;
        publish(ctrl, block, (cols, rows), &theme, Push::Both).await?;
        let ticket = parse_ticket(&ticket_call.finish().await?)?;
        let data = Data::open(server, &ticket).await?;
        let filter = Filter::new(data.nonce);
        let attached = Self {
            server,
            session_id: session_id.to_owned(),
            block_id,
            client_id,
            size: (cols, rows),
            theme,
            fallback_title,
            last_title: None,
            data,
            filter,
            pending: Vec::new(),
            out: Vec::new(),
            deferred_out: Vec::new(),
            input_buf: Vec::new(),
            write_queue: String::new(),
            write_inflight: None,
            replies: Replies::default(),
            detach_key: DetachKey::default(),
            allow_remote_open: true,
            open_limiter: RemoteOpenLimiter::new(),
            host_replied: false,
            primed: false,
            theme_dirty: false,
            owns: true,
        };
        attached.focus(ctrl, "in")?;
        Ok(attached)
    }

    fn block(&self) -> BlockRef<'_> {
        BlockRef::new(&self.session_id, &self.block_id)
    }

    /// Answers a `client_perform_requested` event. A request names this client
    /// and not its session, and the server passes the session on unchecked, so
    /// the attach loop answers it before the session filter.
    fn answer_perform(&mut self, body: &Value, ctrl: &mut Control) {
        let req: Option<proto::PerformRequest> = serde_json::from_value(body.clone()).ok();
        let reply = if let Some(req) = &req
            && req.action == "client.url.open"
            && !self.allow_remote_open
        {
            Some(reply_error(
                &req.call_id,
                "refused",
                "remote URL opening is disabled by configuration",
            ))
        } else if let Some(req) = &req
            && req.action == "client.url.open"
            && !self.open_limiter.allow(Instant::now())
        {
            Some(reply_error(
                &req.call_id,
                "rate_limited",
                "too many remote URL open requests",
            ))
        } else {
            let browser_env = std::env::var("BROWSER").ok();
            perform_reply(body, |url| {
                browser::open_client_url(url, browser_env.as_deref())
            })
        };
        if let Some(reply) = reply {
            // The caller waits for this answer, not for its response, so the
            // attach loop does not wait for the round trip.
            let _ = ctrl.post("client.reply", reply);
        }
    }

    fn emit_out_of_band(&mut self, bytes: &[u8]) {
        if self.filter.host_is_ground() {
            self.out.extend_from_slice(bytes);
        } else if self
            .deferred_out
            .len()
            .checked_add(bytes.len())
            .is_some_and(|len| len <= MAX_DEFERRED_OUT_BYTES)
        {
            self.deferred_out.extend_from_slice(bytes);
        }
    }

    fn flush_deferred_if_ground(&mut self) {
        if !self.deferred_out.is_empty() && self.filter.host_is_ground() {
            self.out.extend_from_slice(&self.deferred_out);
            self.deferred_out.clear();
        }
    }

    async fn feed(&mut self, bytes: &[u8], ctrl: &mut Control) -> Result<()> {
        if self.primed {
            self.filter.push_into(bytes, &mut self.out);
            self.flush_deferred_if_ground();
            return Ok(());
        }
        if self
            .pending
            .len()
            .checked_add(bytes.len())
            .is_none_or(|len| len > session::MAX_TOTAL_BLOB_BYTES)
        {
            self.pending.clear();
            bail!(
                "terminal snapshot exceeded maximum size of {} bytes",
                session::MAX_TOTAL_BLOB_BYTES
            );
        }
        self.pending.extend_from_slice(bytes);
        let Some(len) = stream::snapshot_len(&self.pending)? else {
            return Ok(());
        };
        // Advance the filter past bytes trailing the snapshot header (discarded
        // because `prime` rehydrates the screen via `format_vt`), then reset
        // tracked host state since none of those bytes reached stdout.
        let _ = self.filter.push(&self.pending[len..]);
        self.filter.reset_host_state();
        self.pending.clear();
        self.prime(ctrl).await
    }

    async fn prime(&mut self, ctrl: &mut Control) -> Result<()> {
        let block = self.block();
        let title_rx = session::start_terminal_title(ctrl, block);
        let process_rx = session::start_terminal_process(ctrl, block);
        let screen = format_vt(ctrl, block).await?;
        let deadline = tokio::time::Instant::now() + TITLE_QUERY_TIMEOUT;
        let (title_reply, process_reply) = tokio::join!(
            session::optional_reply(title_rx, deadline),
            session::optional_reply(process_rx, deadline),
        );
        let title = session::resolved_terminal_title(
            title_reply.as_ref(),
            process_reply.as_ref(),
            Some(&screen),
        )
        .or_else(|| self.fallback_title.clone());
        self.last_title = title.clone();
        self.out.extend_from_slice(b"\x1b[2J\x1b[H");
        self.out.extend_from_slice(&screen);
        self.out.extend_from_slice(&stream::format_osc_title(
            b'0',
            title.as_deref().unwrap_or(""),
            b"\x07",
        ));
        self.primed = true;
        self.flush_deferred_if_ground();
        Ok(())
    }

    fn flush(&mut self, out: &mut impl Write) -> Result<()> {
        if self.out.is_empty() {
            return Ok(());
        }
        out.write_all(&self.out)?;
        out.flush()?;
        self.out.clear();
        Ok(())
    }

    /// Programs in the block ask the server for colors, so the theme zrex gave
    /// the server has to keep up with the host or their answers go stale.
    async fn refresh_theme(
        &mut self,
        out: &mut impl Write,
        input: &mut InputReader,
        ctrl: &mut Control,
    ) -> Result<Flow> {
        self.flush(out)?;
        self.replies.expect_reply();
        let mut deadline = ProbeDeadline::new(THEME_PROBE_IDLE, THEME_PROBE_MAX);
        let mut replies = Vec::new();
        for batch in theme_query_batches(false) {
            out.write_all(batch.as_bytes())?;
            out.flush()?;
            self.host_replied = true;
            let batch_start = replies.len();
            let mut saw_da1 = false;
            while let Some(remaining) = deadline.remaining() {
                let Ok(Some(bytes)) = tokio::time::timeout(remaining, input.recv()).await else {
                    break;
                };
                deadline.bump();
                let flow = self.queue_input(&bytes, Some(&mut replies));
                self.flush_input(ctrl)?;
                if let Flow::Detach { .. } = flow {
                    return Ok(flow);
                }
                if has_da1_reply(&replies[batch_start..]) {
                    saw_da1 = true;
                    break;
                }
            }
            if !saw_da1 {
                break;
            }
        }
        self.theme_dirty = false;
        let theme = parse_theme_reply(&replies);
        if theme.is_empty() || theme == self.theme {
            return Ok(Flow::Continue);
        }
        self.theme = theme;
        match input
            .await_or_detach(self.detach_key, false, self.sync(ctrl, Push::Theme))
            .await
        {
            Interruptible::Done(res) => {
                res?;
                Ok(Flow::Continue)
            }
            Interruptible::Detach { double } => Ok(Flow::Detach { double }),
        }
    }

    async fn burst(
        &mut self,
        first: &[u8],
        input: &mut InputReader,
        ctrl: &mut Control,
    ) -> Result<Flow> {
        let mut flow = self.queue_input(first, None);
        while flow == Flow::Continue {
            let Some(bytes) = input.try_recv() else {
                break;
            };
            flow = self.queue_input(&bytes, None);
        }
        if let Flow::Detach { mut double } = flow {
            double |= input.drain_detach(self.detach_key);
            self.flush_input(ctrl)?;
            return Ok(Flow::Detach { double });
        }
        let typed = !self.input_buf.is_empty();
        self.flush_input(ctrl)?;
        if typed && !self.owns {
            match input
                .await_or_detach(self.detach_key, false, self.claim(ctrl))
                .await
            {
                Interruptible::Done(res) => res?,
                Interruptible::Detach { double } => return Ok(Flow::Detach { double }),
            }
        }
        Ok(Flow::Continue)
    }

    fn queue_input(&mut self, bytes: &[u8], mut collected_replies: Option<&mut Vec<u8>>) -> Flow {
        match self.detach_key {
            DetachKey::None => {
                let (replies, typed) = self.replies.push(bytes);
                self.record_replies(&replies, collected_replies.as_deref_mut());
                self.input_buf.extend_from_slice(&typed);
                Flow::Continue
            }
            // BEL (`0x07`) also terminates legacy OSC replies, so strip host
            // replies before scanning for `Ctrl-G` detach/pass-through.
            DetachKey::Ctrl(0x07) => {
                let (replies, typed) = self.replies.push(bytes);
                self.record_replies(&replies, collected_replies.as_deref_mut());
                self.consume_key_actions(&typed)
            }
            DetachKey::Ctrl(_) => {
                let mut rest = bytes;
                while let Some((pos, len, action)) = find_next_key_action(rest, self.detach_key) {
                    if pos > 0 {
                        let (replies, typed) = self.replies.push(&rest[..pos]);
                        self.record_replies(&replies, collected_replies.as_deref_mut());
                        if let Flow::Detach { double } = self.consume_key_actions(&typed) {
                            let tail = &rest[pos..];
                            return Flow::Detach {
                                double: double
                                    || matches!(action, KeyAction::Detach)
                                    || contains_detach_for(tail, self.detach_key),
                            };
                        }
                    }
                    let tail = &rest[pos + len..];
                    match action {
                        KeyAction::Detach => return Flow::detach_after(tail, self.detach_key),
                        KeyAction::PassThrough(byte) => {
                            self.input_buf.push(byte);
                            rest = tail;
                        }
                        KeyAction::Ignore => {
                            rest = tail;
                        }
                    }
                }
                if !rest.is_empty() {
                    let (replies, typed) = self.replies.push(rest);
                    self.record_replies(&replies, collected_replies);
                    return self.consume_key_actions(&typed);
                }
                Flow::Continue
            }
        }
    }

    fn record_replies(&mut self, replies: &[u8], collected: Option<&mut Vec<u8>>) {
        if !replies.is_empty() {
            self.host_replied = true;
            if let Some(collected) = collected {
                collected.extend_from_slice(replies);
            }
            if reports_scheme(replies) {
                self.theme_dirty = true;
            }
        }
    }

    /// Scans already-classified typed bytes for detach and pass-through
    /// sequences, appending forwarded bytes to `self.input_buf`.
    fn consume_key_actions(&mut self, mut bytes: &[u8]) -> Flow {
        while let Some((pos, len, action)) = find_next_key_action(bytes, self.detach_key) {
            if pos > 0 {
                self.input_buf.extend_from_slice(&bytes[..pos]);
            }
            let tail = &bytes[pos + len..];
            match action {
                KeyAction::Detach => return Flow::detach_after(tail, self.detach_key),
                KeyAction::PassThrough(byte) => {
                    self.input_buf.push(byte);
                    bytes = tail;
                }
                KeyAction::Ignore => {
                    bytes = tail;
                }
            }
        }
        if !bytes.is_empty() {
            self.input_buf.extend_from_slice(bytes);
        }
        Flow::Continue
    }

    /// Forwards a stalled fragment if it could be user typing, or drops an
    /// unfinished host reply so it never leaks into the remote PTY.
    async fn flush_held(&mut self, input: &mut InputReader, ctrl: &mut Control) -> Result<Flow> {
        let held = self.replies.give_up_stalled();
        if held.is_empty() {
            return Ok(Flow::Continue);
        }
        self.input_buf.extend_from_slice(&held);
        self.flush_input(ctrl)?;
        // Typing this late still makes this client the block's owner.
        if !self.owns {
            match input
                .await_or_detach(self.detach_key, false, self.claim(ctrl))
                .await
            {
                Interruptible::Done(res) => res?,
                Interruptible::Detach { double } => return Ok(Flow::Detach { double }),
            }
        }
        Ok(Flow::Continue)
    }

    fn flush_input(&mut self, ctrl: &mut Control) -> Result<()> {
        let text = take_utf8(&mut self.input_buf);
        if !text.is_empty() {
            self.write_queue.push_str(&text);
        }
        self.pump_write(ctrl)
    }

    fn pump_write(&mut self, ctrl: &mut Control) -> Result<()> {
        if self.write_inflight.is_some() || self.write_queue.is_empty() {
            return Ok(());
        }
        let chunk = take_write_chunk(&mut self.write_queue, MAX_WRITE_BYTES);
        self.write_inflight = Some(InflightCall {
            method: "com.superlogical.terminal.write",
            timeout: CALL_TIME,
            pending: ctrl.start_write(self.block(), &chunk)?,
            deadline: tokio::time::Instant::now() + CALL_TIME,
        });
        Ok(())
    }

    async fn drain_writes(&mut self, ctrl: &mut Control, deadline: tokio::time::Instant) -> bool {
        self.input_buf.extend(self.replies.give_up_typed());
        if self.flush_input(ctrl).is_err() {
            return false;
        }
        loop {
            if self.write_inflight.is_some() {
                match tokio::time::timeout_at(deadline, finish_inflight(&mut self.write_inflight))
                    .await
                {
                    Ok(Ok(_)) => {}
                    Ok(Err(_)) | Err(_) => return false,
                }
            }
            if self.write_queue.is_empty() {
                break;
            }
            if self.pump_write(ctrl).is_err() {
                return false;
            }
        }
        true
    }

    async fn resize(&mut self, cols: u16, rows: u16, ctrl: &mut Control) -> Result<()> {
        if cols == 0 || rows == 0 {
            return Ok(());
        }
        self.size = (cols, rows);
        self.sync(ctrl, Push::Size).await
    }

    async fn claim(&mut self, ctrl: &mut Control) -> Result<()> {
        start_take(ctrl, self.block())?.finish().await?;
        self.owns = true;
        self.sync(ctrl, Push::Both).await
    }

    /// The block takes its size and colors from its owner, so this client
    /// publishes its own only while it holds the block and keeps them for the
    /// next claim.
    async fn sync(&mut self, ctrl: &mut Control, push: Push) -> Result<()> {
        if !self.owns {
            return Ok(());
        }
        publish(ctrl, self.block(), self.size, &self.theme, push).await
    }

    fn focus(&self, ctrl: &mut Control, action: &str) -> Result<()> {
        ctrl.post_event(
            self.block(),
            json!({"type": "focus", "payload": {"action": action}}),
        )
    }

    async fn event(
        &mut self,
        event: &str,
        body: &Value,
        ctrl: &mut Control,
    ) -> Result<Option<Ending>> {
        // A perform request may name a session this client is not attached to,
        // and the server never checked that name, so answer it before the
        // filter below drops it unanswered.
        if event == "client_perform_requested" {
            self.answer_perform(body, ctrl);
        }
        let session = body
            .get("session_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !session.is_empty() && session != self.session_id {
            return Ok(None);
        }
        let block = body
            .get("block_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match event {
            "session_destroyed" => return Ok(Some(Ending::Session)),
            "block_closed" => {
                if block == self.block_id {
                    return Ok(Some(Ending::Block));
                }
            }
            "block_owner_changed" => {
                let owner = body
                    .get("owner")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if block == self.block_id {
                    // Claiming the block back here would make two clients trade
                    // it forever, so a client that lost it waits for the user
                    // to type.
                    let owned = owner == self.client_id;
                    if owned != self.owns {
                        self.owns = owned;
                        self.sync(ctrl, Push::Both).await?;
                    }
                }
            }
            "block_event" if block == self.block_id => {
                self.block_event(body, ctrl).await?;
            }
            _ => {}
        }
        Ok(None)
    }

    async fn block_event(&mut self, body: &Value, ctrl: &mut Control) -> Result<()> {
        let Ok(env) = serde_json::from_value::<proto::BlockEventEnvelope>(body.clone()) else {
            return Ok(());
        };
        match env.name.as_str() {
            "bell" => {
                self.emit_out_of_band(b"\x07");
            }
            "clipboard_written" => {
                let payload: proto::ClipboardWrittenPayload =
                    serde_json::from_value(env.payload).unwrap_or_default();
                let text = match payload.text {
                    Some(text) => {
                        if text.len() > session::MAX_TOTAL_BLOB_BYTES {
                            return Ok(());
                        }
                        text
                    }
                    None => {
                        let id = payload.id.unwrap_or(0);
                        clipboard(ctrl, self.block(), id).await?
                    }
                };
                if !text.is_empty() {
                    let encoded = base64::engine::general_purpose::STANDARD.encode(text);
                    self.emit_out_of_band(format!("\x1b]52;c;{encoded}\x07").as_bytes());
                }
            }
            "desktop_notification" => {
                let payload: proto::DesktopNotificationPayload =
                    serde_json::from_value(env.payload).unwrap_or_default();
                let text = if payload.title.is_empty() {
                    payload.body
                } else {
                    format!("{}: {}", payload.title, payload.body)
                };
                let clean = crate::text::clean_one_line(&text);
                if !clean.is_empty() {
                    self.emit_out_of_band(format!("\x1b]9;{clean}\x07").as_bytes());
                }
            }
            _ => {}
        }
        Ok(())
    }

    async fn reconnect(&mut self, ctrl: &mut Control) -> Result<Option<Ending>> {
        let bootstrap = ctrl
            .call(
                "session.bootstrap",
                json!({
                    "event_scope": "all",
                    "preferred_session_id": self.session_id,
                }),
            )
            .await?;
        let parsed: proto::BootstrapReply =
            serde_json::from_value(bootstrap.clone()).unwrap_or_default();
        let Some(selected) = parsed.selected_session else {
            return Ok(Some(Ending::Session));
        };
        if selected
            .session_id
            .as_deref()
            .is_some_and(|id| id != self.session_id)
        {
            return Ok(Some(Ending::Session));
        }
        let Some(view) = selected.view else {
            return Ok(Some(Ending::Session));
        };
        if let Some(client_id) = parsed.client_id.filter(|id| !id.is_empty()) {
            self.client_id = client_id;
        }
        self.fallback_title = session::fallback_title_for(&bootstrap, &view, &self.block_id);
        if let Ok(size) = crossterm::terminal::size() {
            self.size = size;
        }
        // A dropped connection gives the block back to its owner, unless
        // another client claimed it meanwhile. Claim it again only when
        // nobody else holds it.
        let owner = session::owner_of(&view, &self.block_id);
        if owner.is_some_and(|owner| owner != self.client_id) {
            self.owns = false;
            self.reconnect_data(ctrl).await?;
            return Ok(None);
        }
        if let Err(error) = start_take(ctrl, self.block())?.finish().await {
            // A refusal while the block is still in the view is worth another
            // try. A missing block is not.
            if session::has_block(&view, &self.block_id) {
                return Err(error);
            }
            return Ok(Some(Ending::Block));
        }
        self.owns = true;
        self.sync(ctrl, Push::Both).await?;
        self.reconnect_data(ctrl).await?;
        Ok(None)
    }

    async fn reconnect_data(&mut self, ctrl: &mut Control) -> Result<()> {
        match Data::resume(self.server, self.data.token, self.data.received).await {
            Ok(data) => {
                // RESUME continues the existing byte stream without re-priming,
                // so update only the channel nonce and keep any buffered
                // escape-sequence state intact.
                self.filter.set_nonce(data.nonce);
                self.data = data;
                Ok(())
            }
            Err(_) => {
                let ticket = ticket(ctrl, self.block()).await?;
                self.data = Data::open(self.server, &ticket).await?;
                self.filter = Filter::new(self.data.nonce);
                self.pending.clear();
                self.deferred_out.clear();
                self.primed = false;
                Ok(())
            }
        }
    }
}

fn take_utf8(buf: &mut Vec<u8>) -> String {
    let mut out = String::new();
    loop {
        match std::str::from_utf8(buf) {
            Ok(valid) => {
                out.push_str(valid);
                buf.clear();
                return out;
            }
            Err(error) => {
                let valid_len = error.valid_up_to();
                if valid_len > 0 {
                    out.push_str(std::str::from_utf8(&buf[..valid_len]).unwrap());
                    buf.drain(..valid_len);
                }
                match error.error_len() {
                    None => return out,
                    Some(invalid_len) => {
                        out.push(char::REPLACEMENT_CHARACTER);
                        buf.drain(..invalid_len);
                    }
                }
            }
        }
    }
}

fn take_write_chunk(queue: &mut String, max_bytes: usize) -> String {
    if queue.len() <= max_bytes {
        return std::mem::take(queue);
    }
    let mut split = max_bytes;
    while split > 0 && !queue.is_char_boundary(split) {
        split -= 1;
    }
    if split == 0 {
        // Never stall if max_bytes is smaller than the leading UTF-8 char.
        split = queue.chars().next().map_or(0, char::len_utf8);
    }
    let rest = queue.split_off(split);
    std::mem::replace(queue, rest)
}

/// Resolves when a held fragment has waited long enough to count as typing, and
/// never while nothing is held.
async fn stalled(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at.into()).await,
        None => std::future::pending::<()>().await,
    }
}

fn write_reconnecting_title(out: &mut impl Write, detach_key: DetachKey) -> Result<()> {
    let title = match detach_key {
        DetachKey::None => "reconnecting…".to_owned(),
        key => format!("reconnecting… ({key} to detach)"),
    };
    out.write_all(&stream::format_osc_title(b'0', &title, b"\x07"))?;
    out.flush()?;
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum Recovered {
    Live,
    Detach { double: bool },
    Ended(Ending),
}

fn is_permanent_reconnect_error(error: &anyhow::Error) -> bool {
    error.downcast_ref::<UnsupportedRevision>().is_some()
        || error
            .downcast_ref::<proto::ApiError>()
            .is_some_and(|api| matches!(api.status, 401 | 403))
}

async fn recover(
    token: &mut Option<String>,
    ctrl: &mut Control,
    events: &mut Events,
    attached: &mut Attached<'_>,
    input: &mut InputReader,
) -> Result<Recovered> {
    let detach_key = attached.detach_key;
    let mut delay = RETRY_FIRST;
    loop {
        let outcome = match input
            .await_or_detach(detach_key, true, attempt(token, ctrl, events, attached))
            .await
        {
            Interruptible::Detach { double } => return Ok(Recovered::Detach { double }),
            Interruptible::Done(outcome) => outcome,
        };
        match outcome {
            Ok(None) => {
                // Keys pressed while the link was down have nowhere to go,
                // except a detach key that raced with reconnect completion.
                while let Some(bytes) = input.try_recv() {
                    if let Some(double) = detect_detach_in_input(&bytes, detach_key) {
                        return Ok(Recovered::Detach {
                            double: double || input.drain_detach(detach_key),
                        });
                    }
                }
                attached.replies = Replies::default();
                attached.input_buf.clear();
                attached.write_queue.clear();
                attached.write_inflight = None;
                return Ok(Recovered::Live);
            }
            Ok(Some(ending)) => return Ok(Recovered::Ended(ending)),
            Err(error) => {
                if is_permanent_reconnect_error(&error) {
                    return Err(error);
                }
                if let Interruptible::Detach { double } = input
                    .await_or_detach(detach_key, true, tokio::time::sleep(delay))
                    .await
                {
                    return Ok(Recovered::Detach { double });
                }
                delay = backoff(delay);
            }
        }
    }
}

async fn attempt(
    token: &mut Option<String>,
    ctrl: &mut Control,
    events: &mut Events,
    attached: &mut Attached<'_>,
) -> Result<Option<Ending>> {
    if ctrl
        .call_with_timeout("server.version", Value::Null, PROBE_TIME)
        .await
        .is_err()
    {
        match Control::connect_once(attached.server, token.as_deref(), CONNECT_TIME).await {
            Ok((new_ctrl, new_events)) => {
                *token = new_ctrl.reconnect_token.clone();
                *ctrl = new_ctrl;
                *events = new_events;
            }
            Err(error) => {
                if error.downcast_ref::<proto::ApiError>().is_some()
                    || error.downcast_ref::<HandshakeRejected>().is_some()
                    || error.downcast_ref::<UnsupportedRevision>().is_some()
                {
                    *token = None;
                }
                return Err(error);
            }
        }
    }
    attached.reconnect(ctrl).await
}

fn backoff(delay: Duration) -> Duration {
    (delay * 2).min(RETRY_MAX)
}

fn transient(ctrl: &Control, error: &anyhow::Error) -> bool {
    if ctrl.is_lost()
        || error.downcast_ref::<StreamClosed>().is_some()
        || error.downcast_ref::<CallTimeout>().is_some()
    {
        return true;
    }
    match error.downcast_ref::<proto::ApiError>() {
        Some(error) => error.status == 409,
        None => false,
    }
}

fn write_target_gone(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<proto::ApiError>()
        .is_some_and(proto::ApiError::is_missing_target)
}

fn data_ended() -> anyhow::Error {
    anyhow::Error::new(StreamClosed {
        code: None,
        reason: String::new(),
    })
}

fn stream_lost(error: anyhow::Error) -> anyhow::Error {
    match error.downcast::<StreamClosed>() {
        Ok(closed) => anyhow::Error::new(closed),
        Err(error) => anyhow::Error::new(StreamClosed {
            code: None,
            reason: error.to_string(),
        }),
    }
}

async fn detach(ctrl: &mut Control, attached: &mut Attached<'_>) {
    let deadline = tokio::time::Instant::now() + DETACH_TIME;
    if !ctrl.is_lost() && attached.drain_writes(ctrl, deadline).await {
        detach_session(ctrl, &attached.session_id, deadline).await;
    }
}

async fn detach_session(ctrl: &mut Control, session_id: &str, deadline: tokio::time::Instant) {
    if ctrl.is_lost() {
        return;
    }
    let Some(timeout) = deadline.checked_duration_since(tokio::time::Instant::now()) else {
        return;
    };
    let _ = ctrl
        .call_with_timeout("session.detach", json!({"session_id": session_id}), timeout)
        .await;
}

fn closed_block(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<StreamClosed>()
        .is_some_and(StreamClosed::is_block_closed)
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::time::{Duration, Instant};

    use base64::Engine as _;
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use tokio_tungstenite::tungstenite::Message;

    use crate::config::DetachKey;
    use crate::rex::ServerAddress;
    use crate::rex::control::{Control, UnsupportedRevision};
    use crate::rex::data::StreamClosed;
    use crate::rex::proto::ApiError;
    use crate::rex::test_support::{accept_ws, bind_tcp, handshake_control};
    use crate::session;

    use super::replies::{PALETTE_BATCH, PALETTE_LEN, REPLY_HOLD, Theme, theme_query_batches};
    use super::rpc::finish_inflight;
    use super::terminal::InputReader;
    use super::{
        Attached, BlockSelection, Ending, Flow, MAX_REMOTE_OPENS, RETRY_FIRST, RETRY_MAX,
        Recovered, backoff, closed_block, detach, perform_reply, recover, take_utf8,
        take_write_chunk, write_target_gone,
    };

    fn snapshot_header() -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"GHOSTSNP\x01\x00");
        buf.extend_from_slice(&6u16.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf
    }

    #[test]
    fn buffers_incomplete_utf8_until_remaining_bytes_arrive() {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"hi \xF0\x9F");
        assert_eq!(take_utf8(&mut buf), "hi ");
        assert_eq!(buf, b"\xF0\x9F");

        buf.extend_from_slice(b"\xA6\x80!");
        assert_eq!(take_utf8(&mut buf), "🦀!");
        assert!(buf.is_empty());
    }

    #[test]
    fn waits_longer_between_reconnect_tries_but_not_forever() {
        let mut delay = RETRY_FIRST;
        let mut waits = Vec::new();
        while delay < RETRY_MAX {
            waits.push(delay.as_millis());
            delay = backoff(delay);
        }
        assert_eq!(waits, vec![250, 500, 1000, 2000, 4000]);
        assert_eq!(delay, Duration::from_secs(5));
        assert_eq!(backoff(delay), Duration::from_secs(5));
    }

    #[test]
    fn detects_closed_block_stream_error() {
        let err_4000 = anyhow::Error::new(StreamClosed {
            code: Some(4000),
            reason: String::new(),
        });
        assert!(closed_block(&err_4000));

        let err_reason = anyhow::Error::new(StreamClosed {
            code: Some(1000),
            reason: "block closed".to_owned(),
        });
        assert!(closed_block(&err_reason));

        let err_other = anyhow::Error::new(StreamClosed {
            code: Some(1001),
            reason: "keepalive timeout".to_owned(),
        });
        assert!(!closed_block(&err_other));
    }

    #[tokio::test]
    async fn attaches_primes_stream_and_passes_through_io_and_events() {
        let (listener, address) = bind_tcp().await;

        let server = tokio::spawn(async move {
            let (ctrl_tcp, _) = listener.accept().await.unwrap();
            let mut ctrl_ws = accept_ws(ctrl_tcp).await;
            let _ = handshake_control(&mut ctrl_ws, Some("tok-1")).await;

            let data_task = tokio::spawn(async move {
                let (data_tcp, _) = listener.accept().await.unwrap();
                let mut data_ws = accept_ws(data_tcp).await;
                let _hello = data_ws.next().await.unwrap().unwrap();
                let mut welcome = vec![0u8; 32];
                welcome[0] = 0x81;
                welcome[1..17].copy_from_slice(&[9u8; 16]);
                welcome[24..32].copy_from_slice(&42u64.to_le_bytes());
                data_ws.send(Message::Binary(welcome.into())).await.unwrap();
                data_ws
            });

            let mut wrote = String::new();
            let mut saw_set_theme = false;
            let mut theme_calls = 0;
            let mut take_calls = 0;
            while let Some(Ok(Message::Text(text))) = ctrl_ws.next().await {
                let req: Value = serde_json::from_str(&text).unwrap();
                let id = req["id"].as_str().unwrap_or("");
                let method = req["method"].as_str().unwrap();
                if method == "com.superlogical.terminal.write" {
                    let data = req["payload"]["args"]["data"].as_str().unwrap_or("");
                    wrote.push_str(data);
                    ctrl_ws
                        .send(Message::Text(
                            json!({
                                "type": "response",
                                "id": id,
                                "payload": {"bytes_written": data.len()}
                            })
                            .to_string()
                            .into(),
                        ))
                        .await
                        .unwrap();
                    continue;
                }
                if method == "block.event" {
                    continue;
                }
                let result = match method {
                    "session.bootstrap" => json!({
                        "client_id": "client:1",
                        "selected_session": {
                            "view": {
                                "label": "work",
                                "active_window_id": "window:1",
                                "windows": [{
                                    "window_id": "window:1",
                                    "focused_block_id": "block:1",
                                    "active_layer_id": "layer:1",
                                    "layers": [{
                                        "id": "layer:1",
                                        "focused_block_id": "block:1",
                                        "root": {"type": "block", "block_id": "block:1"}
                                    }]
                                }]
                            }
                        }
                    }),
                    "com.superlogical.terminal.set_theme" => {
                        assert_eq!(req["payload"]["args"]["scheme"], "light");
                        saw_set_theme = true;
                        theme_calls += 1;
                        json!({})
                    }
                    "session.own_block" => {
                        take_calls += 1;
                        json!({})
                    }
                    "com.superlogical.terminal.resize" => json!({}),
                    "data.connect" => json!({
                        "ticket": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([7u8; 16])
                    }),
                    "com.superlogical.terminal.format" => {
                        assert_ne!(req["payload"]["args"]["extra_palette"], json!(true));
                        json!({"content": "primed-", "id": 7})
                    }
                    "com.superlogical.terminal.blob_read" => {
                        json!({"data": "screen ", "eof": true})
                    }
                    "com.superlogical.terminal.title" => {
                        json!({"title": "vim"})
                    }
                    _ => json!({}),
                };
                ctrl_ws
                    .send(Message::Text(
                        json!({
                            "type": "response",
                            "id": id,
                            "payload": result
                        })
                        .to_string()
                        .into(),
                    ))
                    .await
                    .unwrap();
                if method == "session.detach" {
                    break;
                }
            }
            assert!(saw_set_theme);
            let _data_ws = data_task.await.unwrap();
            (wrote, theme_calls, take_calls)
        });

        let (mut ctrl, _events) = Control::connect(&address, None).await.unwrap();
        let theme = Theme {
            foreground: Some("#000000".to_owned()),
            background: Some("#ffffff".to_owned()),
            cursor: None,
            palette: Vec::new(),
            scheme: Some("light".to_owned()),
        };
        let mut attached = Attached::start(
            &mut ctrl,
            "session:1",
            &address,
            BlockSelection::Selectors(None, None),
            (40, 10),
            theme,
        )
        .await
        .unwrap();
        assert_eq!(attached.block_id, "block:1");
        assert!(!attached.primed);

        let mut stream_bytes = snapshot_header();
        stream_bytes.extend_from_slice(b"stale");
        attached.feed(&stream_bytes, &mut ctrl).await.unwrap();
        assert!(attached.primed);

        let live = b"live!\x1b]2;running\x07\x1b_rex1;42;{\"type\":\"resize\",\"cols\":50,\"rows\":12}\x1b\\";
        attached.feed(live, &mut ctrl).await.unwrap();

        let mut out = Vec::new();
        attached.flush(&mut out).unwrap();
        assert_eq!(
            out,
            b"\x1b[2J\x1b[Hprimed-screen \x1b]0;zrex: vim\x07live!\x1b]2;zrex: running\x07"
        );

        let other = attached
            .event(
                "session_destroyed",
                &json!({"session_id": "session:other"}),
                &mut ctrl,
            )
            .await
            .unwrap();
        assert!(other.is_none());

        attached
            .event(
                "block_event",
                &json!({
                    "session_id": "session:1",
                    "block_id": "block:1",
                    "name": "clipboard_written",
                    "payload": {"text": "copied"}
                }),
                &mut ctrl,
            )
            .await
            .unwrap();
        let mut clip_out = Vec::new();
        attached.flush(&mut clip_out).unwrap();
        assert_eq!(clip_out, b"\x1b]52;c;Y29waWVk\x07");

        // The host reported a scheme change: zrex asks it for the colors again
        // and hands the new theme to the block.
        let (host_tx, host_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut host_input = InputReader::from_channel(host_rx);
        host_tx
            .send(
                b"\x1b]10;rgb:1111/1111/1111\x07\x1b]11;rgb:eeee/eeee/eeee\x07\x1b[?62;22c"
                    .to_vec(),
            )
            .unwrap();
        drop(host_tx);
        let mut host_out = Vec::new();
        let flow = attached
            .refresh_theme(&mut host_out, &mut host_input, &mut ctrl)
            .await
            .unwrap();
        assert!(matches!(flow, Flow::Continue));
        assert!(host_out.starts_with(b"\x1b]10;?\x1b\\"));
        assert_eq!(attached.theme.background.as_deref(), Some("#eeeeee"));
        assert_eq!(attached.theme.scheme.as_deref(), Some("light"));

        // Another client took the block. The block keeps that client's size
        // and colors until this one is claimed back, so zrex claims nothing.
        let owner = attached
            .event(
                "block_owner_changed",
                &json!({
                    "session_id": "session:1",
                    "block_id": "block:1",
                    "owner": "client:2"
                }),
                &mut ctrl,
            )
            .await
            .unwrap();
        assert!(owner.is_none());
        assert!(!attached.owns);

        // A scheme change while another client owns the block updates the
        // colors zrex holds, but not the block's.
        let (other_tx, other_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut other_input = InputReader::from_channel(other_rx);
        other_tx
            .send(
                b"\x1b]10;rgb:2222/2222/2222\x07\x1b]11;rgb:dddd/dddd/dddd\x07\x1b[?62;22c"
                    .to_vec(),
            )
            .unwrap();
        drop(other_tx);
        let mut other_out = Vec::new();
        let flow = attached
            .refresh_theme(&mut other_out, &mut other_input, &mut ctrl)
            .await
            .unwrap();
        assert!(matches!(flow, Flow::Continue));
        assert_eq!(attached.theme.background.as_deref(), Some("#dddddd"));

        // Typing in the terminal claims the block back, with this terminal's
        // size and colors.
        let (in_tx, in_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut input = InputReader::from_channel(in_rx);
        in_tx.send(b" -l".to_vec()).unwrap();
        in_tx.send(b"a\n".to_vec()).unwrap();
        let flow = attached.burst(b"ls", &mut input, &mut ctrl).await.unwrap();
        assert!(matches!(flow, Flow::Continue));
        assert!(attached.owns);
        finish_inflight(&mut attached.write_inflight).await.unwrap();
        attached.pump_write(&mut ctrl).unwrap();
        assert!(attached.write_inflight.is_none());

        // The other client gives the block up, so the server hands it to the
        // client in line: this one. It takes this terminal's size and colors
        // again without claiming anything.
        attached
            .event(
                "block_owner_changed",
                &json!({
                    "session_id": "session:1",
                    "block_id": "block:1",
                    "owner": "client:2"
                }),
                &mut ctrl,
            )
            .await
            .unwrap();
        assert!(!attached.owns);
        attached
            .event(
                "block_owner_changed",
                &json!({
                    "session_id": "session:1",
                    "block_id": "block:1",
                    "owner": "client:1"
                }),
                &mut ctrl,
            )
            .await
            .unwrap();
        assert!(attached.owns);

        let detach_flow = attached
            .burst(b"\x1c", &mut input, &mut ctrl)
            .await
            .unwrap();
        assert_eq!(detach_flow, Flow::Detach { double: false });

        let double_same_read = attached
            .burst(b"\x1c\x1c", &mut input, &mut ctrl)
            .await
            .unwrap();
        assert_eq!(double_same_read, Flow::Detach { double: true });

        let (queued_tx, queued_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut queued_input = InputReader::from_channel(queued_rx);
        queued_tx.send(b"\x1b[92;5u".to_vec()).unwrap();
        let double_queued = attached
            .burst(b"\x1c", &mut queued_input, &mut ctrl)
            .await
            .unwrap();
        assert_eq!(double_queued, Flow::Detach { double: true });
        assert!(queued_input.is_empty());

        let block_end = attached
            .event(
                "block_closed",
                &json!({"session_id": "session:1", "block_id": "block:1"}),
                &mut ctrl,
            )
            .await
            .unwrap();
        assert!(matches!(block_end, Some(Ending::Block)));

        let session_end = attached
            .event(
                "session_destroyed",
                &json!({"session_id": "session:1"}),
                &mut ctrl,
            )
            .await
            .unwrap();
        assert!(matches!(session_end, Some(Ending::Session)));

        detach(&mut ctrl, &mut attached).await;
        let (wrote, theme_calls, take_calls) = server.await.unwrap();
        assert_eq!(wrote, "ls -la\n");
        // Attach, a scheme change while owning, the claim on typing, and the
        // block coming back from the other client.
        assert_eq!(theme_calls, 4);
        // Attach and the claim on typing; the other client's claim does not
        // make zrex claim back.
        assert_eq!(take_calls, 2);
    }

    #[test]
    fn chunks_writes_on_utf8_boundaries() {
        let mut queue = "hi🦀ok".to_owned();
        assert_eq!(take_write_chunk(&mut queue, 4), "hi");
        assert_eq!(queue, "🦀ok");
        assert_eq!(take_write_chunk(&mut queue, 2), "🦀");
        assert_eq!(queue, "ok");
        assert_eq!(take_write_chunk(&mut queue, 10), "ok");
        assert!(queue.is_empty());
    }

    #[tokio::test]
    async fn serializes_terminal_writes_and_coalesces_split_bracketed_paste() {
        let (listener, address) = bind_tcp().await;
        let (release_first_tx, release_first_rx) = tokio::sync::oneshot::channel::<()>();
        let (saw_first_tx, saw_first_rx) = tokio::sync::oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let (ctrl_tcp, _) = listener.accept().await.unwrap();
            let mut ctrl_ws = accept_ws(ctrl_tcp).await;
            let _ = handshake_control(&mut ctrl_ws, Some("tok-1")).await;

            let data_task = tokio::spawn(async move {
                let (data_tcp, _) = listener.accept().await.unwrap();
                let mut data_ws = accept_ws(data_tcp).await;
                let _hello = data_ws.next().await.unwrap().unwrap();
                let mut welcome = vec![0u8; 32];
                welcome[0] = 0x81;
                welcome[1..17].copy_from_slice(&[9u8; 16]);
                welcome[24..32].copy_from_slice(&42u64.to_le_bytes());
                data_ws.send(Message::Binary(welcome.into())).await.unwrap();
                data_ws
            });

            let mut writes = Vec::new();
            let mut saw_first_tx = Some(saw_first_tx);
            let mut release_first_rx = Some(release_first_rx);
            while let Some(Ok(Message::Text(text))) = ctrl_ws.next().await {
                let req: Value = serde_json::from_str(&text).unwrap();
                let id = req["id"].as_str().unwrap_or("");
                let method = req["method"].as_str().unwrap();
                if method == "block.event" {
                    continue;
                }
                if method == "com.superlogical.terminal.write" {
                    let data = req["payload"]["args"]["data"]
                        .as_str()
                        .unwrap_or("")
                        .to_owned();
                    writes.push(data.clone());
                    if writes.len() == 1 {
                        if let Some(tx) = saw_first_tx.take() {
                            let _ = tx.send(());
                        }
                        if let Some(rx) = release_first_rx.take() {
                            let _ = rx.await;
                        }
                    }
                    ctrl_ws
                        .send(Message::Text(
                            json!({
                                "type": "response",
                                "id": id,
                                "payload": {"bytes_written": data.len()}
                            })
                            .to_string()
                            .into(),
                        ))
                        .await
                        .unwrap();
                    continue;
                }
                let result = match method {
                    "session.bootstrap" => json!({
                        "client_id": "client:1",
                        "selected_session": {
                            "view": {
                                "label": "work",
                                "active_window_id": "window:1",
                                "windows": [{
                                    "window_id": "window:1",
                                    "focused_block_id": "block:1",
                                    "active_layer_id": "layer:1",
                                    "layers": [{
                                        "id": "layer:1",
                                        "focused_block_id": "block:1",
                                        "root": {"type": "block", "block_id": "block:1"}
                                    }]
                                }]
                            }
                        }
                    }),
                    "data.connect" => json!({
                        "ticket": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([7u8; 16])
                    }),
                    _ => json!({}),
                };
                ctrl_ws
                    .send(Message::Text(
                        json!({"type": "response", "id": id, "payload": result})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
                if method == "session.detach" {
                    break;
                }
            }
            let _data_ws = data_task.await.unwrap();
            writes
        });

        let (mut ctrl, _events) = Control::connect(&address, None).await.unwrap();
        let mut attached = Attached::start(
            &mut ctrl,
            "session:1",
            &address,
            BlockSelection::Selectors(None, None),
            (80, 24),
            Theme::default(),
        )
        .await
        .unwrap();

        let (_in_tx, in_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut input = InputReader::from_channel(in_rx);
        // Simulate a terminal like foot emitting bracketed paste across
        // separate reads: ESC[200~, body, ESC[201~.
        attached
            .burst(b"\x1b[200~", &mut input, &mut ctrl)
            .await
            .unwrap();
        saw_first_rx.await.unwrap();
        assert!(attached.write_inflight.is_some());

        // While the first write is still in flight, later chunks must queue
        // locally instead of racing concurrently on the server.
        attached
            .burst(b"pasted text", &mut input, &mut ctrl)
            .await
            .unwrap();
        attached
            .burst(b"\x1b[201~", &mut input, &mut ctrl)
            .await
            .unwrap();
        assert_eq!(attached.write_queue, "pasted text\x1b[201~");

        // Completing the first write flushes the coalesced remainder in order.
        release_first_tx.send(()).unwrap();
        finish_inflight(&mut attached.write_inflight).await.unwrap();
        attached.pump_write(&mut ctrl).unwrap();
        assert!(attached.write_queue.is_empty());
        assert!(attached.write_inflight.is_some());

        finish_inflight(&mut attached.write_inflight).await.unwrap();
        attached.pump_write(&mut ctrl).unwrap();
        assert!(attached.write_inflight.is_none());

        detach(&mut ctrl, &mut attached).await;
        let writes = server.await.unwrap();
        assert_eq!(writes, vec!["\x1b[200~", "pasted text\x1b[201~"]);
    }

    #[tokio::test]
    async fn detach_drains_inflight_coalesced_writes_and_batched_prefix_before_detaching() {
        let (listener, address) = bind_tcp().await;
        let (release_first_tx, release_first_rx) = tokio::sync::oneshot::channel::<()>();
        let (saw_first_tx, saw_first_rx) = tokio::sync::oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let (ctrl_tcp, _) = listener.accept().await.unwrap();
            let mut ctrl_ws = accept_ws(ctrl_tcp).await;
            let _ = handshake_control(&mut ctrl_ws, Some("tok-1")).await;

            let data_task = tokio::spawn(async move {
                let (data_tcp, _) = listener.accept().await.unwrap();
                let mut data_ws = accept_ws(data_tcp).await;
                let _hello = data_ws.next().await.unwrap().unwrap();
                let mut welcome = vec![0u8; 32];
                welcome[0] = 0x81;
                welcome[1..17].copy_from_slice(&[9u8; 16]);
                welcome[24..32].copy_from_slice(&42u64.to_le_bytes());
                data_ws.send(Message::Binary(welcome.into())).await.unwrap();
                data_ws
            });

            let mut order = Vec::new();
            let mut saw_first_tx = Some(saw_first_tx);
            let mut release_first_rx = Some(release_first_rx);
            while let Some(Ok(Message::Text(text))) = ctrl_ws.next().await {
                let req: Value = serde_json::from_str(&text).unwrap();
                let id = req["id"].as_str().unwrap_or("");
                let method = req["method"].as_str().unwrap();
                if method == "block.event" {
                    continue;
                }
                if method == "com.superlogical.terminal.write" {
                    let data = req["payload"]["args"]["data"]
                        .as_str()
                        .unwrap_or("")
                        .to_owned();
                    order.push(format!("write:{data}"));
                    if order.len() == 1 {
                        if let Some(tx) = saw_first_tx.take() {
                            let _ = tx.send(());
                        }
                        if let Some(rx) = release_first_rx.take() {
                            let _ = rx.await;
                        }
                    }
                    ctrl_ws
                        .send(Message::Text(
                            json!({
                                "type": "response",
                                "id": id,
                                "payload": {"bytes_written": data.len()}
                            })
                            .to_string()
                            .into(),
                        ))
                        .await
                        .unwrap();
                    continue;
                }
                if method == "session.detach" {
                    order.push("detach".to_owned());
                }
                let result = match method {
                    "session.bootstrap" => json!({
                        "client_id": "client:1",
                        "selected_session": {
                            "view": {
                                "label": "work",
                                "active_window_id": "window:1",
                                "windows": [{
                                    "window_id": "window:1",
                                    "focused_block_id": "block:1",
                                    "active_layer_id": "layer:1",
                                    "layers": [{
                                        "id": "layer:1",
                                        "focused_block_id": "block:1",
                                        "root": {"type": "block", "block_id": "block:1"}
                                    }]
                                }]
                            }
                        }
                    }),
                    "data.connect" => json!({
                        "ticket": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([7u8; 16])
                    }),
                    _ => json!({}),
                };
                ctrl_ws
                    .send(Message::Text(
                        json!({"type": "response", "id": id, "payload": result})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
                if method == "session.detach" {
                    break;
                }
            }
            let _data_ws = data_task.await.unwrap();
            order
        });

        let (mut ctrl, _events) = Control::connect(&address, None).await.unwrap();
        let mut attached = Attached::start(
            &mut ctrl,
            "session:1",
            &address,
            BlockSelection::Selectors(None, None),
            (80, 24),
            Theme::default(),
        )
        .await
        .unwrap();

        let (_in_tx, in_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut input = InputReader::from_channel(in_rx);
        attached
            .burst(b"first-", &mut input, &mut ctrl)
            .await
            .unwrap();
        saw_first_rx.await.unwrap();

        // While the first write is in flight, the user types more text batched
        // with Ctrl-\ in the same read.
        let flow = attached
            .burst(b"second\x1b[?\x1cignored", &mut input, &mut ctrl)
            .await
            .unwrap();
        assert_eq!(flow, Flow::Detach { double: false });

        release_first_tx.send(()).unwrap();
        detach(&mut ctrl, &mut attached).await;
        let order = server.await.unwrap();
        assert_eq!(order, vec!["write:first-", "write:second\x1b[?", "detach"]);
    }

    #[test]
    fn detects_write_target_gone_errors() {
        for (code, status) in [
            ("unknown", 404),
            ("not_found", 404),
            ("not_found", 400),
            ("block_not_found", 400),
            ("session_not_found", 400),
            ("block_closed", 410),
        ] {
            let err = anyhow::Error::new(ApiError {
                code: code.to_owned(),
                message: "gone".to_owned(),
                status,
            });
            assert!(write_target_gone(&err), "expected gone for {code} {status}");
        }

        for (code, status) in [("conflict", 409), ("internal", 500), ("forbidden", 403)] {
            let err = anyhow::Error::new(ApiError {
                code: code.to_owned(),
                message: "other".to_owned(),
                status,
            });
            assert!(
                !write_target_gone(&err),
                "expected not gone for {code} {status}"
            );
        }

        assert!(!write_target_gone(&anyhow::anyhow!(
            "the control connection ended"
        )));
        assert!(!write_target_gone(&anyhow::Error::new(StreamClosed {
            code: Some(4000),
            reason: String::new(),
        })));
    }

    #[tokio::test]
    async fn ignores_write_target_gone_until_block_closed_arrives() {
        let (listener, address) = bind_tcp().await;

        let server = tokio::spawn(async move {
            let (ctrl_tcp, _) = listener.accept().await.unwrap();
            let mut ctrl_ws = accept_ws(ctrl_tcp).await;
            let _ = handshake_control(&mut ctrl_ws, Some("tok-1")).await;

            let data_task = tokio::spawn(async move {
                let (data_tcp, _) = listener.accept().await.unwrap();
                let mut data_ws = accept_ws(data_tcp).await;
                let _hello = data_ws.next().await.unwrap().unwrap();
                let mut welcome = vec![0u8; 32];
                welcome[0] = 0x81;
                welcome[1..17].copy_from_slice(&[9u8; 16]);
                welcome[24..32].copy_from_slice(&42u64.to_le_bytes());
                data_ws.send(Message::Binary(welcome.into())).await.unwrap();
                data_ws
            });

            while let Some(Ok(Message::Text(text))) = ctrl_ws.next().await {
                let req: Value = serde_json::from_str(&text).unwrap();
                let id = req["id"].as_str().unwrap_or("");
                let method = req["method"].as_str().unwrap();
                if method == "block.event" {
                    continue;
                }
                if method == "com.superlogical.terminal.write" {
                    ctrl_ws
                        .send(Message::Text(
                            json!({
                                "type": "response",
                                "id": id,
                                "error": {
                                    "code": "block_not_found",
                                    "message": "block already closed",
                                    "status": 404
                                }
                            })
                            .to_string()
                            .into(),
                        ))
                        .await
                        .unwrap();
                    ctrl_ws
                        .send(Message::Text(
                            json!({
                                "type": "event",
                                "payload": {
                                    "type": "session_event",
                                    "payload": {
                                        "session_id": "session:1",
                                        "event": {
                                            "type": "block_closed",
                                            "payload": {"block_id": "block:1"}
                                        }
                                    }
                                }
                            })
                            .to_string()
                            .into(),
                        ))
                        .await
                        .unwrap();
                    break;
                }
                let result = match method {
                    "session.bootstrap" => json!({
                        "client_id": "client:1",
                        "selected_session": {
                            "view": {
                                "label": "work",
                                "active_window_id": "window:1",
                                "windows": [{
                                    "window_id": "window:1",
                                    "focused_block_id": "block:1",
                                    "active_layer_id": "layer:1",
                                    "layers": [{
                                        "id": "layer:1",
                                        "focused_block_id": "block:1",
                                        "root": {"type": "block", "block_id": "block:1"}
                                    }]
                                }]
                            }
                        }
                    }),
                    "data.connect" => json!({
                        "ticket": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([7u8; 16])
                    }),
                    _ => json!({}),
                };
                ctrl_ws
                    .send(Message::Text(
                        json!({"type": "response", "id": id, "payload": result})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
            }
            let _data_ws = data_task.await.unwrap();
        });

        let (mut ctrl, mut events) = Control::connect(&address, None).await.unwrap();
        let mut attached = Attached::start(
            &mut ctrl,
            "session:1",
            &address,
            BlockSelection::Selectors(None, None),
            (80, 24),
            Theme::default(),
        )
        .await
        .unwrap();

        let (_in_tx, in_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut input = InputReader::from_channel(in_rx);
        attached.burst(b"a", &mut input, &mut ctrl).await.unwrap();
        attached.write_queue.push_str("queued");

        let err = finish_inflight(&mut attached.write_inflight)
            .await
            .unwrap_err();
        assert!(write_target_gone(&err));
        attached.write_queue.clear();
        assert!(attached.write_queue.is_empty());

        let (name, payload) = events.recv().await.unwrap();
        let ending = attached.event(&name, &payload, &mut ctrl).await.unwrap();
        assert!(matches!(ending, Some(Ending::Block)));

        server.await.unwrap();
    }

    async fn spawn_simple_attach_server() -> (
        ServerAddress,
        tokio::task::JoinHandle<(Vec<String>, Vec<Value>)>,
    ) {
        let (listener, address) = bind_tcp().await;

        let server = tokio::spawn(async move {
            let (ctrl_tcp, _) = listener.accept().await.unwrap();
            let mut ctrl_ws = accept_ws(ctrl_tcp).await;
            let _ = handshake_control(&mut ctrl_ws, Some("tok-1")).await;

            let data_task = tokio::spawn(async move {
                let (data_tcp, _) = listener.accept().await.unwrap();
                let mut data_ws = accept_ws(data_tcp).await;
                let _hello = data_ws.next().await.unwrap().unwrap();
                let mut welcome = vec![0u8; 32];
                welcome[0] = 0x81;
                welcome[1..17].copy_from_slice(&[9u8; 16]);
                welcome[24..32].copy_from_slice(&42u64.to_le_bytes());
                data_ws.send(Message::Binary(welcome.into())).await.unwrap();
                data_ws
            });

            let mut writes = Vec::new();
            let mut themes = Vec::new();
            while let Some(Ok(Message::Text(text))) = ctrl_ws.next().await {
                let req: Value = serde_json::from_str(&text).unwrap();
                let id = req["id"].as_str().unwrap_or("");
                let method = req["method"].as_str().unwrap();
                if method == "block.event" {
                    continue;
                }
                if method == "com.superlogical.terminal.write" {
                    let data = req["payload"]["args"]["data"]
                        .as_str()
                        .unwrap_or("")
                        .to_owned();
                    writes.push(data.clone());
                    ctrl_ws
                        .send(Message::Text(
                            json!({
                                "type": "response",
                                "id": id,
                                "payload": {"bytes_written": data.len()}
                            })
                            .to_string()
                            .into(),
                        ))
                        .await
                        .unwrap();
                    continue;
                }
                if method == "com.superlogical.terminal.set_theme" {
                    themes.push(req["payload"]["args"].clone());
                }
                let result = match method {
                    "session.bootstrap" => json!({
                        "client_id": "client:1",
                        "selected_session": {
                            "view": {
                                "label": "work",
                                "active_window_id": "window:1",
                                "windows": [{
                                    "window_id": "window:1",
                                    "focused_block_id": "block:1",
                                    "active_layer_id": "layer:1",
                                    "layers": [{
                                        "id": "layer:1",
                                        "focused_block_id": "block:1",
                                        "root": {"type": "block", "block_id": "block:1"}
                                    }]
                                }]
                            }
                        }
                    }),
                    "data.connect" => json!({
                        "ticket": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([7u8; 16])
                    }),
                    _ => json!({}),
                };
                ctrl_ws
                    .send(Message::Text(
                        json!({"type": "response", "id": id, "payload": result})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
                if method == "session.detach" {
                    break;
                }
            }
            let _data_ws = data_task.await.unwrap();
            (writes, themes)
        });

        (address, server)
    }

    #[tokio::test]
    async fn attached_probe_tail_survives_slow_reattach_and_never_leaks_5f_bel_on_ctrl_d() {
        let (address, server) = spawn_simple_attach_server().await;
        let (mut ctrl, _events) = Control::connect(&address, None).await.unwrap();
        let mut attached = Attached::start(
            &mut ctrl,
            "session:1",
            &address,
            BlockSelection::Selectors(None, None),
            (80, 24),
            Theme::default(),
        )
        .await
        .unwrap();

        // Startup probe cut off right before `5f\x07`, followed by a simulated
        // Tailscale RTT longer than REPLY_HOLD (50ms).
        attached
            .replies
            .hold_probe(b"\x1b]4;149;rgb:afaf/d7d7/5f".to_vec(), true);
        tokio::time::sleep(REPLY_HOLD + Duration::from_millis(30)).await;
        assert!(
            attached.replies.due().unwrap() > std::time::Instant::now(),
            "definite reply fragment must still be held past REPLY_HOLD"
        );

        // Late Konsole continuation arrives right before the user's Ctrl-D.
        let (in_tx, in_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut input = InputReader::from_channel(in_rx);
        in_tx.send(b"\x1b[?1;2c\x04".to_vec()).unwrap();
        let flow = attached
            .burst(b"5f\x07", &mut input, &mut ctrl)
            .await
            .unwrap();
        assert_eq!(flow, Flow::Continue);

        // Even if flush_held fires on a definite truncated fragment, nothing
        // is written to the remote PTY and a subsequent split reply is still caught.
        attached
            .replies
            .hold_probe(b"\x1b]4;150;rgb:afaf/d7d7/5f".to_vec(), true);
        assert_eq!(
            attached.flush_held(&mut input, &mut ctrl).await.unwrap(),
            Flow::Continue
        );
        let flow = attached
            .burst(b"\x1b", &mut input, &mut ctrl)
            .await
            .unwrap();
        assert_eq!(flow, Flow::Continue);
        let flow = attached
            .burst(b"]4;151;rgb:afaf/d7d7/5f5f\x07", &mut input, &mut ctrl)
            .await
            .unwrap();
        assert_eq!(flow, Flow::Continue);

        // A real user Escape keypress after a reply burst is still forwarded on stall.
        let flow = attached
            .burst(b"\x1b", &mut input, &mut ctrl)
            .await
            .unwrap();
        assert_eq!(flow, Flow::Continue);
        assert_eq!(
            attached.flush_held(&mut input, &mut ctrl).await.unwrap(),
            Flow::Continue
        );

        detach(&mut ctrl, &mut attached).await;
        let (writes, _) = server.await.unwrap();
        assert_eq!(writes.concat(), "\x04\x1b");
    }

    #[tokio::test]
    async fn refresh_theme_paces_all_batches_without_leaking_split_bel_and_preserves_typing() {
        let (address, server) = spawn_simple_attach_server().await;
        let (mut ctrl, _events) = Control::connect(&address, None).await.unwrap();
        let mut attached = Attached::start(
            &mut ctrl,
            "session:1",
            &address,
            BlockSelection::Selectors(None, None),
            (80, 24),
            Theme::default(),
        )
        .await
        .unwrap();

        let (mut query_rd, mut query_wr) = std::io::pipe().unwrap();
        let (in_tx, in_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut input = InputReader::from_channel(in_rx);

        let expected_batches = theme_query_batches(false);
        let terminal = std::thread::spawn(move || {
            let mut read_buf = [0u8; 4096];
            for (batch_idx, expected) in expected_batches.iter().enumerate() {
                let mut got = Vec::new();
                while got.len() < expected.len() {
                    let n = query_rd.read(&mut read_buf).unwrap();
                    assert!(n > 0);
                    got.extend_from_slice(&read_buf[..n]);
                }
                assert_eq!(
                    got,
                    expected.as_bytes(),
                    "refresh batch {batch_idx} mismatch"
                );

                let mut resp = Vec::new();
                if batch_idx == 0 {
                    resp.extend_from_slice(
                        b"\x1b]10;rgb:1111/1111/1111\x1b\\\x1b]11;rgb:f0f0/f0f0/f0f0\x1b\\",
                    );
                }
                let start = batch_idx * PALETTE_BATCH;
                let end = (start + PALETTE_BATCH).min(PALETTE_LEN);
                for index in start..end {
                    resp.extend_from_slice(
                        format!("\x1b]4;{index};rgb:afaf/d7d7/5f5f\x07").as_bytes(),
                    );
                }
                resp.extend_from_slice(b"\x1b[?1;2c");
                // Split right before `5f\x07` on batch 2 and interleave user Ctrl-D after DA1.
                if batch_idx == 2 {
                    let cut = resp.windows(4).position(|w| w == b"5f5f").unwrap() + 2;
                    in_tx.send(resp[..cut].to_vec()).unwrap();
                    in_tx.send(resp[cut..].to_vec()).unwrap();
                    in_tx.send(b"\x04".to_vec()).unwrap();
                } else {
                    in_tx.send(resp).unwrap();
                }
            }
        });

        let flow = attached
            .refresh_theme(&mut query_wr, &mut input, &mut ctrl)
            .await
            .unwrap();
        drop(query_wr);
        terminal.join().unwrap();
        assert_eq!(flow, Flow::Continue);
        assert_eq!(attached.theme.background.as_deref(), Some("#f0f0f0"));
        assert_eq!(attached.theme.scheme.as_deref(), Some("light"));
        assert_eq!(attached.theme.palette.len(), PALETTE_LEN);

        // Drain any remaining queued input (the interleaved Ctrl-D).
        while let Some(bytes) = input.try_recv() {
            let flow = attached.burst(&bytes, &mut input, &mut ctrl).await.unwrap();
            assert_eq!(flow, Flow::Continue);
        }

        detach(&mut ctrl, &mut attached).await;
        let (writes, themes) = server.await.unwrap();
        assert_eq!(writes.concat(), "\x04");
        assert_eq!(themes.len(), 1);
        assert_eq!(themes[0]["scheme"], "light");
        assert_eq!(themes[0]["palette"].as_array().unwrap().len(), PALETTE_LEN);
    }

    #[tokio::test]
    async fn refresh_theme_detach_mid_osc_drops_partial_reply_and_keeps_typed_prefix() {
        let (address, server) = spawn_simple_attach_server().await;
        let (mut ctrl, _events) = Control::connect(&address, None).await.unwrap();
        let mut attached = Attached::start(
            &mut ctrl,
            "session:1",
            &address,
            BlockSelection::Selectors(None, None),
            (80, 24),
            Theme::default(),
        )
        .await
        .unwrap();

        let (in_tx, in_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut input = InputReader::from_channel(in_rx);
        // User types "ok", a Konsole OSC 4 reply gets cut off before `5f\x07`,
        // and the user hits Ctrl-\ in the same read.
        in_tx
            .send(b"ok\x1b]4;149;rgb:afaf/d7d7/5f\x1c".to_vec())
            .unwrap();

        let mut out = Vec::new();
        let flow = attached
            .refresh_theme(&mut out, &mut input, &mut ctrl)
            .await
            .unwrap();
        assert_eq!(flow, Flow::Detach { double: false });

        detach(&mut ctrl, &mut attached).await;
        let (writes, _) = server.await.unwrap();
        assert_eq!(writes.concat(), "ok");
    }

    #[tokio::test]
    async fn forwards_literal_ctrl_backslash_on_alt_ctrl_backslash_and_respects_custom_key() {
        let (address, server) = spawn_simple_attach_server().await;
        let (mut ctrl, _events) = Control::connect(&address, None).await.unwrap();
        let mut attached = Attached::start(
            &mut ctrl,
            "session:1",
            &address,
            BlockSelection::Selectors(None, None),
            (80, 24),
            Theme::default(),
        )
        .await
        .unwrap();

        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut input = InputReader::from_channel(rx);

        // Legacy Alt-Ctrl-\, Kitty Alt-Ctrl-\ (press + release), and xterm modifyOtherKeys
        // all forward a single literal 0x1c each without detaching.
        let flow = attached
            .burst(
                b"a\x1b\x1cb\x1b[92;7:1u\x1b[92;7:3uc\x1b[27;7;92~d",
                &mut input,
                &mut ctrl,
            )
            .await
            .unwrap();
        assert_eq!(flow, Flow::Continue);

        // With detach_key = ctrl-], raw Ctrl-\ passes straight through to the remote block.
        attached.detach_key = DetachKey::Ctrl(0x1d);
        let flow = attached
            .burst(b"\x1c", &mut input, &mut ctrl)
            .await
            .unwrap();
        assert_eq!(flow, Flow::Continue);

        // With detach_key = ctrl-g (BEL), BEL-terminated OSC replies are still stripped
        // instead of falsely detaching.
        attached.detach_key = DetachKey::Ctrl(0x07);
        let flow = attached
            .burst(b"\x1b]4;0;rgb:0000/0000/0000\x07ok", &mut input, &mut ctrl)
            .await
            .unwrap();
        assert_eq!(flow, Flow::Continue);

        // Alt-Ctrl-G followed by Ctrl-G forwards 0x07 and detaches.
        let flow = attached
            .burst(b"\x1b\x07\x07", &mut input, &mut ctrl)
            .await
            .unwrap();
        assert_eq!(flow, Flow::Detach { double: false });

        detach(&mut ctrl, &mut attached).await;
        let (writes, _) = server.await.unwrap();
        assert_eq!(writes.concat(), "a\x1cb\x1cc\x1cd\x1cok\x07");
    }

    #[tokio::test]
    async fn recover_detaches_immediately_during_hung_reconnect_attempt() {
        // First accept the initial attach, then accept subsequent TCP connections
        // and intentionally never respond (simulating a rebooting/black-holed host).
        let (listener, address) = bind_tcp().await;
        let server_task = tokio::spawn(async move {
            // 1. Control connection for initial attach.
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_ws(stream).await;
            let _ = handshake_control(&mut ws, None).await;
            let (ctrl_done_tx, ctrl_done_rx) = tokio::sync::oneshot::channel::<()>();
            let ctrl_task = tokio::spawn(async move {
                let ticket_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([5u8; 16]);
                let mut done_tx = Some(ctrl_done_tx);
                while let Some(Ok(Message::Text(text))) = ws.next().await {
                    let req: Value = serde_json::from_str(&text).unwrap();
                    let id = req["id"].as_str().unwrap();
                    let payload = match req["method"].as_str().unwrap() {
                        "session.bootstrap" => json!({
                            "client_id": "client:1",
                            "selected_session": {
                                "session_id": "session:1",
                                "label": "work",
                                "view": {
                                    "active_window_id": "window:1",
                                    "windows": [{
                                        "window_id": "window:1",
                                        "label": "shell",
                                        "focused_block_id": "block:1",
                                        "layers": [{"blocks": [{"block_id": "block:1", "label": "shell"}]}]
                                    }]
                                }
                            }
                        }),
                        "data.connect" => json!({"ticket": ticket_b64}),
                        _ => json!({"ok": true}),
                    };
                    ws.send(Message::text(
                        json!({"type": "response", "id": id, "seq": 0, "payload": payload})
                            .to_string(),
                    ))
                    .await
                    .unwrap();
                    if req["method"].as_str() == Some("block.event") {
                        if let Some(tx) = done_tx.take() {
                            let _ = tx.send(());
                        }
                        break;
                    }
                }
                drop(ws);
            });

            // 2. Data connection for initial attach.
            let (dstream, _) = listener.accept().await.unwrap();
            let mut dws = accept_ws(dstream).await;
            let _ = dws.next().await;
            let mut welcome = vec![0x81u8];
            welcome.extend_from_slice(&[9u8; 16]);
            welcome.extend_from_slice(&[0u8; 7]);
            welcome.extend_from_slice(&42u64.to_le_bytes());
            dws.send(Message::Binary(welcome.into())).await.unwrap();
            dws.send(Message::Binary(snapshot_header().into()))
                .await
                .unwrap();

            // Wait for initial attach focus event, then drop initial sockets and
            // black-hole all subsequent TCP connections without answering.
            let _ = ctrl_done_rx.await;
            let _ = ctrl_task.await;
            drop(dws);
            let mut held = Vec::new();
            while let Ok((hung, _)) = listener.accept().await {
                held.push(hung);
            }
        });

        let (mut ctrl, mut events) = Control::connect(&address, None).await.unwrap();
        let mut attached = Attached::start(
            &mut ctrl,
            "session:1",
            &address,
            BlockSelection::Exact("block:1"),
            (80, 24),
            Theme::default(),
        )
        .await
        .unwrap();

        // Wait until the dropped control socket is detected, then enter recover()
        // while the server black-holes the reconnect TCP socket.
        assert!(events.recv().await.is_none());
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut input = InputReader::from_channel(rx);
        let mut token = ctrl.reconnect_token.clone();

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            // Non-detach input is ignored without aborting recovery.
            let _ = tx.send(b"hello".to_vec());
            tokio::time::sleep(Duration::from_millis(30)).await;
            // Pressing Ctrl-\ detaches immediately even while reconnect is hung.
            let _ = tx.send(b"\x1c".to_vec());
        });

        let started = std::time::Instant::now();
        let recovered = recover(
            &mut token,
            &mut ctrl,
            &mut events,
            &mut attached,
            &mut input,
        )
        .await
        .unwrap();
        assert_eq!(recovered, Recovered::Detach { double: false });
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "detach waited {:?} during hung reconnect",
            started.elapsed()
        );
        server_task.abort();
    }

    #[tokio::test]
    async fn recover_ends_session_when_restarted_server_lacks_original_session() {
        let (listener, address) = bind_tcp().await;
        let server_task = tokio::spawn(async move {
            // Initial control + data setup.
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_ws(stream).await;
            let _ = handshake_control(&mut ws, None).await;
            let (ctrl_done_tx, ctrl_done_rx) = tokio::sync::oneshot::channel::<()>();
            let ctrl_task = tokio::spawn(async move {
                let ticket_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([6u8; 16]);
                let mut done_tx = Some(ctrl_done_tx);
                while let Some(Ok(Message::Text(text))) = ws.next().await {
                    let req: Value = serde_json::from_str(&text).unwrap();
                    let id = req["id"].as_str().unwrap();
                    let payload = match req["method"].as_str().unwrap() {
                        "session.bootstrap" => json!({
                            "client_id": "client:1",
                            "selected_session": {
                                "session_id": "session:old",
                                "label": "work",
                                "view": {
                                    "active_window_id": "window:1",
                                    "windows": [{
                                        "window_id": "window:1",
                                        "label": "shell",
                                        "focused_block_id": "block:1",
                                        "layers": [{"blocks": [{"block_id": "block:1", "label": "shell"}]}]
                                    }]
                                }
                            }
                        }),
                        "data.connect" => json!({"ticket": ticket_b64}),
                        _ => json!({"ok": true}),
                    };
                    ws.send(Message::text(
                        json!({"type": "response", "id": id, "seq": 0, "payload": payload})
                            .to_string(),
                    ))
                    .await
                    .unwrap();
                    if req["method"].as_str() == Some("block.event") {
                        if let Some(tx) = done_tx.take() {
                            let _ = tx.send(());
                        }
                        break;
                    }
                }
                drop(ws);
            });
            let (dstream, _) = listener.accept().await.unwrap();
            let mut dws = accept_ws(dstream).await;
            let _ = dws.next().await;
            let mut welcome = vec![0x81u8];
            welcome.extend_from_slice(&[9u8; 16]);
            welcome.extend_from_slice(&[0u8; 7]);
            welcome.extend_from_slice(&42u64.to_le_bytes());
            dws.send(Message::Binary(welcome.into())).await.unwrap();
            let _ = ctrl_done_rx.await;
            let _ = ctrl_task.await;
            drop(dws);

            // Reconnect after "reboot": server only has a different session now.
            let (stream2, _) = listener.accept().await.unwrap();
            let mut ws2 = accept_ws(stream2).await;
            let _ = handshake_control(&mut ws2, None).await;
            if let Some(Ok(Message::Text(text))) = ws2.next().await {
                let req: Value = serde_json::from_str(&text).unwrap();
                let id = req["id"].as_str().unwrap();
                ws2.send(Message::text(
                    json!({
                        "type": "response",
                        "id": id,
                        "seq": 0,
                        "payload": {
                            "client_id": "client:2",
                            "selected_session": {
                                "session_id": "session:brand-new",
                                "label": "fresh",
                                "view": {"windows": []}
                            }
                        }
                    })
                    .to_string(),
                ))
                .await
                .unwrap();
            }
        });

        let (mut ctrl, mut events) = Control::connect(&address, None).await.unwrap();
        let mut attached = Attached::start(
            &mut ctrl,
            "session:old",
            &address,
            BlockSelection::Exact("block:1"),
            (80, 24),
            Theme::default(),
        )
        .await
        .unwrap();
        assert!(events.recv().await.is_none());

        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut input = InputReader::from_channel(rx);
        let mut token = ctrl.reconnect_token.clone();
        let recovered = recover(
            &mut token,
            &mut ctrl,
            &mut events,
            &mut attached,
            &mut input,
        )
        .await
        .unwrap();
        assert_eq!(recovered, Recovered::Ended(Ending::Session));
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn feed_resets_discarded_pre_prime_host_state_and_resume_preserves_filter_state() {
        let (listener, address) = bind_tcp().await;
        let ticket_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([7u8; 16]);

        let server_task = tokio::spawn(async move {
            let (ctrl_stream, _) = listener.accept().await.unwrap();
            let mut ctrl_ws = accept_ws(ctrl_stream).await;
            let _ = handshake_control(&mut ctrl_ws, Some("tok-resume")).await;

            let ctrl_handle = tokio::spawn(async move {
                while let Some(Ok(Message::Text(text))) = ctrl_ws.next().await {
                    let req: Value = serde_json::from_str(&text).unwrap();
                    let id = req["id"].as_str().unwrap_or("");
                    let method = req["method"].as_str().unwrap_or("");
                    if method == "block.event" {
                        continue;
                    }
                    let payload = match method {
                        "session.bootstrap" => json!({
                            "client_id": "client:1",
                            "selected_session": {
                                "session_id": "session:1",
                                "label": "work",
                                "view": {
                                    "active_window_id": "window:1",
                                    "windows": [{
                                        "window_id": "window:1",
                                        "label": "shell",
                                        "focused_block_id": "block:1",
                                        "layers": [{"blocks": [{"block_id": "block:1", "label": "shell"}]}]
                                    }]
                                }
                            }
                        }),
                        "data.connect" => json!({"ticket": ticket_b64}),
                        "com.superlogical.terminal.format" => json!({"content": "screen", "id": 0}),
                        "com.superlogical.terminal.title" => json!({"title": "sh"}),
                        _ => json!({}),
                    };
                    ctrl_ws
                        .send(Message::text(
                            json!({"type": "response", "id": id, "seq": 0, "payload": payload})
                                .to_string(),
                        ))
                        .await
                        .unwrap();
                }
            });

            // First /api/data connection (HELLO -> nonce 42).
            let (dstream1, _) = listener.accept().await.unwrap();
            let mut dws1 = accept_ws(dstream1).await;
            let _hello = dws1.next().await.unwrap().unwrap();
            let mut welcome1 = vec![0x81u8];
            welcome1.extend_from_slice(&[9u8; 16]);
            welcome1.extend_from_slice(&[0u8; 7]);
            welcome1.extend_from_slice(&42u64.to_le_bytes());
            dws1.send(Message::Binary(welcome1.into())).await.unwrap();

            // Second /api/data connection (RESUME -> nonce 99).
            let (dstream2, _) = listener.accept().await.unwrap();
            let mut dws2 = accept_ws(dstream2).await;
            let resume_msg = dws2.next().await.unwrap().unwrap();
            let Message::Binary(resume_bytes) = resume_msg else {
                panic!("expected binary RESUME frame");
            };
            assert_eq!(resume_bytes[0], 0x02);
            let mut welcome2 = vec![0x81u8];
            welcome2.extend_from_slice(&[9u8; 16]);
            welcome2.extend_from_slice(&[0u8; 7]);
            welcome2.extend_from_slice(&99u64.to_le_bytes());
            dws2.send(Message::Binary(welcome2.into())).await.unwrap();
            dws2.send(Message::Binary(
                b";3H\x1b_rex1;99;{\"type\":\"resize\"}\x1b\\ok"
                    .to_vec()
                    .into(),
            ))
            .await
            .unwrap();
            drop(dws1);
            drop(dws2);
            ctrl_handle.abort();
        });

        let (mut ctrl, _events) = Control::connect(&address, None).await.unwrap();
        let mut attached = Attached::start(
            &mut ctrl,
            "session:1",
            &address,
            BlockSelection::Exact("block:1"),
            (80, 24),
            Theme::default(),
        )
        .await
        .unwrap();

        // Pre-prime bytes ending in an unfinished non-title OSC are discarded
        // before `prime`; a subsequent post-prime DSR must not emit spurious ST/CAN.
        let mut pre_prime = snapshot_header();
        pre_prime.extend_from_slice(b"\x1b]52;c;discarded");
        attached.feed(&pre_prime, &mut ctrl).await.unwrap();
        let mut primed_out = Vec::new();
        attached.flush(&mut primed_out).unwrap();
        assert_eq!(primed_out, b"\x1b[2J\x1b[Hscreen\x1b]0;zrex: sh\x07");

        // Feed a stripped DSR and a split CSI prefix (`\x1b[6`), then resume.
        attached.feed(b"\x1b[6n\x1b[6", &mut ctrl).await.unwrap();
        let mut before_resume = Vec::new();
        attached.flush(&mut before_resume).unwrap();
        assert!(before_resume.is_empty());

        attached.reconnect_data(&mut ctrl).await.unwrap();
        let resumed_chunk = attached.data.next_chunk().await.unwrap().unwrap();
        attached.feed(&resumed_chunk, &mut ctrl).await.unwrap();
        let mut after_resume = Vec::new();
        attached.flush(&mut after_resume).unwrap();
        assert_eq!(after_resume, b"\x1b[6;3Hok");

        drop(ctrl);
        server_task.await.unwrap();
    }

    async fn spawn_perform_server() -> (ServerAddress, tokio::task::JoinHandle<Vec<Value>>) {
        let (listener, address) = bind_tcp().await;

        let server = tokio::spawn(async move {
            let (ctrl_tcp, _) = listener.accept().await.unwrap();
            let mut ctrl_ws = accept_ws(ctrl_tcp).await;
            let _ = handshake_control(&mut ctrl_ws, Some("tok-1")).await;

            let data_task = tokio::spawn(async move {
                let (data_tcp, _) = listener.accept().await.unwrap();
                let mut data_ws = accept_ws(data_tcp).await;
                let _hello = data_ws.next().await.unwrap().unwrap();
                let mut welcome = vec![0u8; 32];
                welcome[0] = 0x81;
                welcome[1..17].copy_from_slice(&[9u8; 16]);
                welcome[24..32].copy_from_slice(&42u64.to_le_bytes());
                data_ws.send(Message::Binary(welcome.into())).await.unwrap();
                data_ws
            });

            let mut replies = Vec::new();
            while let Some(Ok(Message::Text(text))) = ctrl_ws.next().await {
                let req: Value = serde_json::from_str(&text).unwrap();
                let id = req["id"].as_str().unwrap_or("");
                let method = req["method"].as_str().unwrap();
                if method == "client.reply" {
                    replies.push(req["payload"].clone());
                }
                let result = match method {
                    "session.bootstrap" => json!({
                        "client_id": "client:1",
                        "selected_session": {
                            "view": {
                                "label": "work",
                                "active_window_id": "window:1",
                                "windows": [{
                                    "window_id": "window:1",
                                    "focused_block_id": "block:1",
                                    "active_layer_id": "layer:1",
                                    "layers": [{
                                        "id": "layer:1",
                                        "focused_block_id": "block:1",
                                        "root": {"type": "block", "block_id": "block:1"}
                                    }]
                                }]
                            }
                        }
                    }),
                    "data.connect" => json!({
                        "ticket": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([7u8; 16])
                    }),
                    _ => json!({}),
                };
                ctrl_ws
                    .send(Message::Text(
                        json!({"type": "response", "id": id, "payload": result})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
                if method == "session.detach" {
                    break;
                }
            }
            let _data_ws = data_task.await.unwrap();
            replies
        });

        (address, server)
    }

    fn url_open_request() -> Value {
        json!({
            "call_id": "1",
            "action": "client.url.open",
            "args": {"url": "https://example.com"}
        })
    }

    #[test]
    fn perform_reply_opens_a_url_and_answers_with_null() {
        let opened = std::cell::RefCell::new(Vec::new());
        let reply = perform_reply(&url_open_request(), |url| {
            opened.borrow_mut().push(url.to_owned());
            Ok(())
        })
        .unwrap();
        assert_eq!(*opened.borrow(), ["https://example.com"]);
        assert_eq!(reply, json!({"call_id": "1", "result": null}));
    }

    #[test]
    fn perform_reply_refuses_when_the_url_does_not_open() {
        let reply =
            perform_reply(&url_open_request(), |_| anyhow::bail!("no browser here")).unwrap();
        assert_eq!(reply["error"]["code"], "refused");
        assert_eq!(reply["error"]["message"], "no browser here");
    }

    #[test]
    fn perform_reply_rejects_a_url_open_without_a_url() {
        let reply = perform_reply(
            &json!({"call_id": "2", "action": "client.url.open"}),
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(reply["error"]["code"], "bad_request");
    }

    #[test]
    fn perform_reply_declines_actions_zrex_cannot_perform() {
        let request = json!({
            "call_id": "3",
            "action": "client.file.open",
            "args": {"path": "/tmp/report.pdf"}
        });
        let reply = perform_reply(&request, |_| Ok(())).unwrap();
        assert_eq!(reply["error"]["code"], "not_supported");
        assert_eq!(
            reply["error"]["message"],
            "zrex cannot perform client.file.open"
        );
    }

    #[test]
    fn perform_reply_ignores_an_event_without_a_call_id() {
        assert!(perform_reply(&json!({"action": "client.url.open"}), |_| Ok(())).is_none());
    }

    #[tokio::test]
    async fn answers_perform_requests_zrex_cannot_handle() {
        let (address, server) = spawn_perform_server().await;
        let (mut ctrl, _events) = Control::connect(&address, None).await.unwrap();
        let mut attached = Attached::start(
            &mut ctrl,
            "session:1",
            &address,
            BlockSelection::Selectors(None, None),
            (80, 24),
            Theme::default(),
        )
        .await
        .unwrap();

        attached
            .event(
                "client_perform_requested",
                &json!({
                    "call_id": "7",
                    "action": "client.file.open",
                    "args": {"path": "/tmp/report.pdf"},
                    // The server never checked this name, and requests arrive
                    // even for a session this client did not attach to.
                    "session_id": "session:other",
                    "block_id": "block:1"
                }),
                &mut ctrl,
            )
            .await
            .unwrap();

        detach(&mut ctrl, &mut attached).await;
        let replies = server.await.unwrap();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["call_id"], "7");
        assert_eq!(replies[0]["error"]["code"], "not_supported");
    }

    #[tokio::test]
    async fn block_event_sanitizes_defers_mid_sequence_and_caps_clipboard() {
        let (address, server) = spawn_perform_server().await;
        let (mut ctrl, _events) = Control::connect(&address, None).await.unwrap();
        let mut attached = Attached::start(
            &mut ctrl,
            "session:1",
            &address,
            BlockSelection::Selectors(None, None),
            (80, 24),
            Theme::default(),
        )
        .await
        .unwrap();
        attached.primed = true;

        // Leave host mid-CSI.
        attached.feed(b"\x1b[38;2;", &mut ctrl).await.unwrap();
        assert!(!attached.filter.host_is_ground());

        // Bell and desktop notification with control/C1 bytes arrive mid-CSI.
        attached
            .event(
                "block_event",
                &json!({
                    "session_id": "session:1",
                    "block_id": "block:1",
                    "name": "bell",
                    "payload": {}
                }),
                &mut ctrl,
            )
            .await
            .unwrap();
        attached
            .event(
                "block_event",
                &json!({
                    "session_id": "session:1",
                    "block_id": "block:1",
                    "name": "desktop_notification",
                    "payload": {
                        "title": "Hi\x1b]9;evil\x07",
                        "body": "line1\r\n\x18\x1a\u{009b}31mline2"
                    }
                }),
                &mut ctrl,
            )
            .await
            .unwrap();

        // Oversized inline clipboard_written is ignored safely.
        let huge = "a".repeat(session::MAX_TOTAL_BLOB_BYTES + 1);
        attached
            .event(
                "block_event",
                &json!({
                    "session_id": "session:1",
                    "block_id": "block:1",
                    "name": "clipboard_written",
                    "payload": {"text": huge}
                }),
                &mut ctrl,
            )
            .await
            .unwrap();

        let mut mid = Vec::new();
        attached.flush(&mut mid).unwrap();
        assert_eq!(mid, b"\x1b[38;2;");
        assert!(!attached.deferred_out.is_empty());

        // Completing the CSI flushes deferred out-of-band events after it.
        attached.feed(b"1;2;3m", &mut ctrl).await.unwrap();
        let mut after = Vec::new();
        attached.flush(&mut after).unwrap();
        assert!(after.starts_with(b"1;2;3m\x07\x1b]9;"));
        let tail = &after[b"1;2;3m\x07\x1b]9;".len()..];
        assert!(tail.ends_with(b"\x07"));
        let msg = std::str::from_utf8(&tail[..tail.len() - 1]).unwrap();
        assert!(!msg.chars().any(char::is_control), "got {msg:?}");
        assert!(msg.contains("Hi") && msg.contains("line1") && msg.contains("line2"));

        detach(&mut ctrl, &mut attached).await;
        let _ = server.await;
    }

    #[tokio::test]
    async fn pending_snapshot_rejects_oversized_data() {
        let (address, server) = spawn_perform_server().await;
        let (mut ctrl, _events) = Control::connect(&address, None).await.unwrap();
        let mut attached = Attached::start(
            &mut ctrl,
            "session:1",
            &address,
            BlockSelection::Selectors(None, None),
            (80, 24),
            Theme::default(),
        )
        .await
        .unwrap();
        attached.pending = vec![0u8; session::MAX_TOTAL_BLOB_BYTES];
        let err = attached.feed(b"x", &mut ctrl).await.unwrap_err();
        assert!(err.to_string().contains("maximum size"));
        assert!(attached.pending.is_empty());
        detach(&mut ctrl, &mut attached).await;
        let _ = server.await;
    }

    #[tokio::test]
    async fn answer_perform_enforces_disable_flag_and_rate_limit() {
        let (address, server) = spawn_perform_server().await;
        let (mut ctrl, _events) = Control::connect(&address, None).await.unwrap();
        let mut attached = Attached::start(
            &mut ctrl,
            "session:1",
            &address,
            BlockSelection::Selectors(None, None),
            (80, 24),
            Theme::default(),
        )
        .await
        .unwrap();

        attached.allow_remote_open = false;
        attached
            .event(
                "client_perform_requested",
                &json!({
                    "call_id": "disabled",
                    "action": "client.url.open",
                    "args": {"url": "https://example.com"},
                }),
                &mut ctrl,
            )
            .await
            .unwrap();

        attached.allow_remote_open = true;
        for i in 0..MAX_REMOTE_OPENS {
            assert!(attached.open_limiter.allow(Instant::now()), "call {i}");
        }
        assert!(!attached.open_limiter.allow(Instant::now()));
        attached
            .event(
                "client_perform_requested",
                &json!({
                    "call_id": "limited",
                    "action": "client.url.open",
                    "args": {"url": "https://example.com"},
                }),
                &mut ctrl,
            )
            .await
            .unwrap();

        detach(&mut ctrl, &mut attached).await;
        let replies = server.await.unwrap();
        assert_eq!(replies.len(), 2);
        assert_eq!(replies[0]["call_id"], "disabled");
        assert_eq!(replies[0]["error"]["code"], "refused");
        assert_eq!(replies[1]["call_id"], "limited");
        assert_eq!(replies[1]["error"]["code"], "rate_limited");
    }

    #[tokio::test]
    async fn recover_fails_fast_on_unsupported_revision_and_clears_token() {
        let (listener, address) = crate::rex::test_support::bind_tcp().await;
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = crate::rex::test_support::accept_ws(stream).await;
            let _ = crate::rex::test_support::handshake_control(&mut ws, Some("tok-1"))
                .await
                .unwrap();
            let mut bootstrap = serde_json::json!({
                "client_id": "client:1",
                "selected_session": {
                    "session_id": "session:1",
                    "view": {
                        "active_window_id": "window:1",
                        "windows": [{
                            "window_id": "window:1",
                            "label": "w",
                            "focused_block_id": "block:1",
                            "layers": [{"blocks": [{"block_id": "block:1", "label": "b"}]}]
                        }]
                    }
                }
            });
            let mut got_focus = false;
            let mut data_ws_holder = None;
            while !got_focus || data_ws_holder.is_none() {
                tokio::select! {
                    accepted = listener.accept(), if data_ws_holder.is_none() => {
                        let (data_stream, _) = accepted.unwrap();
                        let mut data_ws = crate::rex::test_support::accept_ws(data_stream).await;
                        let _ = futures_util::StreamExt::next(&mut data_ws).await;
                        let mut welcome = vec![0x81u8];
                        welcome.extend_from_slice(&[7u8; 16]);
                        welcome.extend_from_slice(&[0u8; 7]);
                        welcome.extend_from_slice(&1u64.to_le_bytes());
                        futures_util::SinkExt::send(
                            &mut data_ws,
                            tokio_tungstenite::tungstenite::Message::Binary(welcome.into()),
                        )
                        .await
                        .unwrap();
                        data_ws_holder = Some(data_ws);
                    }
                    msg = futures_util::StreamExt::next(&mut ws), if !got_focus => {
                        let Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text))) = msg
                        else {
                            break;
                        };
                        let req: Value = serde_json::from_str(&text).unwrap();
                        let method = req["method"].as_str().unwrap();
                        if method == "block.event" {
                            got_focus = true;
                            continue;
                        }
                        let id = &req["id"];
                        let payload = match method {
                            "session.bootstrap" => bootstrap.take(),
                            "data.connect" => json!({
                                "ticket": base64::engine::general_purpose::URL_SAFE_NO_PAD
                                    .encode([1u8; 16])
                            }),
                            _ => json!({}),
                        };
                        futures_util::SinkExt::send(
                            &mut ws,
                            tokio_tungstenite::tungstenite::Message::text(
                                json!({"type": "response", "id": id, "seq": 0, "payload": payload})
                                    .to_string(),
                            ),
                        )
                        .await
                        .unwrap();
                    }
                }
            }
            drop(data_ws_holder);
            drop(ws);

            // Reconnect returns unsupported API revision.
            let (stream2, _) = listener.accept().await.unwrap();
            let mut ws2 = crate::rex::test_support::accept_ws(stream2).await;
            let _ = futures_util::StreamExt::next(&mut ws2).await;
            futures_util::SinkExt::send(
                &mut ws2,
                tokio_tungstenite::tungstenite::Message::text(
                    json!({"type": "welcome", "api_revision": 1}).to_string(),
                ),
            )
            .await
            .unwrap();
        });

        let (mut ctrl, mut events) = Control::connect(&address, None).await.unwrap();
        let mut attached = Attached::start(
            &mut ctrl,
            "session:1",
            &address,
            BlockSelection::Selectors(None, None),
            (80, 24),
            Theme::default(),
        )
        .await
        .unwrap();
        assert!(events.recv().await.is_none());
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut input = InputReader::from_channel(rx);
        let mut token = ctrl.reconnect_token.clone();
        assert!(token.is_some());

        let err = tokio::time::timeout(
            Duration::from_secs(2),
            recover(
                &mut token,
                &mut ctrl,
                &mut events,
                &mut attached,
                &mut input,
            ),
        )
        .await
        .expect("recover must fail fast")
        .unwrap_err();
        assert!(err.downcast_ref::<UnsupportedRevision>().is_some());
        assert!(token.is_none(), "stale token must be cleared");
        server.await.unwrap();
    }
}
