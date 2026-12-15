//! The picker's loop: it turns terminal input, timers, and finished work into
//! messages for the model, paints what changed, and runs the effects the model
//! asks for.

use std::collections::HashSet;
use std::future;
use std::io;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{Event, KeyEventKind};
use ratatui::layout::Rect;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::{JoinHandle, LocalSet};
use tokio::time::error::Elapsed;
use tokio::time::{sleep, sleep_until, timeout};

use super::app::{
    App, AttachSelection, DiscoveryMsg, Effect, Feedback, ForwardOutcome, ForwardsMsg,
    ForwardsTarget, Mode, Msg,
};
use super::forwards::{ForwardsAction, fetch_forwards_view, parse_custom_spec};
use super::keys::take_queued_quit_key;
use super::listing::Listing;
use super::manage::run_manage_op;
use super::screen::RawModeGuard;
use super::{
    FORWARDS_ACTION_TIMEOUT, LoadedServers, PickerForwards, classify_attach_result,
    ensure_forward_lock, execute_attach, format_browser_url_for_listen, format_prefixed_error,
    open_browser_url, server_gone, start_discovery,
};
use crate::config::{DetachKey, PickerLayout, Server};
use crate::forward::spec::{Direction, Endpoint, ForwardSpec};
use crate::forward::store::PersistedForward;
use crate::forward::tunnel::ForwardRequest;
use crate::rex::{BlockRef, control::Control, proto::ApiError};
use crate::session;
use crate::text::clean_one_line;

const AUTO_REFRESH_INTERVAL: Duration = Duration::from_secs(3);
const INPUT_POLL_INTERVAL: Duration = Duration::from_millis(25);
const TICK_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RunExit {
    Quit,
    /// The first discovery pass found nothing to try.
    NoServer,
}

pub(super) trait Painter {
    fn area(&self) -> Rect;
    /// Draws `listing`, which was derived from `app` for `area`. Without one
    /// the terminal is too small, and the frame must be blank, not skipped.
    fn paint(&mut self, app: &App, listing: Option<&Listing>) -> io::Result<()>;
}

/// The terminal outside of one visit to the picker's screen. An attached block
/// takes the screen away, so the runtime opens a new one when it returns.
pub(super) trait Tty {
    type Painter: Painter;

    fn open_screen(&self) -> io::Result<Self::Painter>;
    /// Returns the next queued event without waiting for one.
    fn read_event(&mut self) -> io::Result<Option<Event>>;
}

pub(super) async fn run(
    loaded: &LoadedServers,
    detach_key: DetachKey,
    layout: PickerLayout,
    forwards: &mut PickerForwards,
) -> Result<RunExit> {
    let mut app = App::new(Vec::new(), Vec::new(), Vec::new());
    app.set_detach_key(detach_key);
    app.set_layout(layout);
    if let Some(text) = forwards.startup_warning.take() {
        app.set_feedback(Feedback {
            text,
            is_error: true,
        });
    }
    // Discovery futures are not `Send`, so their task needs a local set.
    LocalSet::new()
        .run_until(async {
            let tty = RawModeGuard::enter()?;
            let mut runtime = Runtime::new(tty, app, loaded, detach_key, forwards)?;
            if let Some(exit) = runtime.start().await? {
                return Ok(exit);
            }
            loop {
                if let Some(exit) = runtime.pump().await? {
                    return Ok(exit);
                }
            }
        })
        .await
}

/// Derives the frame once, so the keys that follow act on the rows and scroll
/// origins that are on screen.
pub(super) fn paint(painter: &mut impl Painter, app: &mut App) -> io::Result<()> {
    let listing = app.prepare(painter.area());
    painter.paint(app, listing.as_ref())
}

fn open_painter<P>(painter: &mut Option<P>) -> &mut P {
    painter
        .as_mut()
        .expect("only an attach takes the screen, and it returns a new one")
}

/// One discovery pass. Dropping it stops the pass.
struct DiscoveryPass(JoinHandle<()>);

impl Drop for DiscoveryPass {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct Runtime<'a, T: Tty> {
    app: App,
    /// `None` while an attached block owns the terminal. It comes before `tty`
    /// so the alternate screen is left before raw mode ends.
    painter: Option<T::Painter>,
    tty: T,
    loaded: &'a LoadedServers,
    detach_key: DetachKey,
    forwards: &'a mut PickerForwards,
    pass: Option<DiscoveryPass>,
    tx: UnboundedSender<Msg>,
    rx: UnboundedReceiver<Msg>,
}

impl<'a, T: Tty> Runtime<'a, T> {
    fn new(
        tty: T,
        app: App,
        loaded: &'a LoadedServers,
        detach_key: DetachKey,
        forwards: &'a mut PickerForwards,
    ) -> io::Result<Self> {
        let (tx, rx) = unbounded_channel();
        let mut runtime = Self {
            app,
            painter: Some(tty.open_screen()?),
            tty,
            loaded,
            detach_key,
            forwards,
            pass: None,
            tx,
            rx,
        };
        runtime.sync_size();
        Ok(runtime)
    }

    /// Starts the first pass now rather than through `pump`, which would wait
    /// for a message first.
    async fn start(&mut self) -> Result<Option<RunExit>> {
        let msg = Msg::Start {
            has_configured_sources: self.loaded.has_configured_sources,
        };
        let mut effects = Vec::new();
        self.app.update(msg, &mut effects);
        self.execute_all(effects).await
    }

    fn send(&self, msg: Msg) {
        // `self` holds the receiver, so the channel is never closed here.
        let _ = self.tx.send(msg);
    }

    /// Handles one message: applies it, paints when it changed the frame, then
    /// runs the effects it asked for.
    async fn pump(&mut self) -> Result<Option<RunExit>> {
        let msg = self.next_msg().await?;
        if matches!(msg, Msg::Tick) {
            self.prune_forwards();
        }
        let mut effects = Vec::new();
        if self.app.update(msg, &mut effects) {
            self.paint()?;
        }
        if let Some(exit) = self.execute_all(effects).await? {
            return Ok(Some(exit));
        }
        if !self.app.discovering && self.app.refresh_at.is_none() {
            self.app.refresh_at = Some(Instant::now() + AUTO_REFRESH_INTERVAL);
        }
        Ok(None)
    }

    async fn next_msg(&mut self) -> io::Result<Msg> {
        let refresh_at = self.app.refresh_at;
        let refresh_due = async {
            match refresh_at {
                Some(at) => sleep_until(at.into()).await,
                None => future::pending().await,
            }
        };
        tokio::select! {
            // Results come before keys, so a key always acts on the model that
            // the last effect left behind.
            biased;
            Some(msg) = self.rx.recv() => Ok(msg),
            msg = next_input(&mut self.tty) => msg,
            () = refresh_due => Ok(Msg::RefreshDue),
            () = sleep(TICK_INTERVAL) => Ok(Msg::Tick),
        }
    }

    /// A forward can end on its own, or start with a restore, so the idle
    /// clock looks for both.
    fn prune_forwards(&mut self) {
        let closed = self.forwards.manager.prune_finished();
        let active = self.forwards.manager.active_count();
        if !closed.is_empty() || active != self.app.active_forwards_count {
            self.send(Msg::Forwards(ForwardsMsg::Pruned { active, closed }));
        }
    }

    /// Runs effects in order, and stops at the first that ends the picker.
    async fn execute_all(&mut self, effects: Vec<Effect>) -> Result<Option<RunExit>> {
        for effect in effects {
            if let Some(exit) = self.execute(effect).await? {
                return Ok(Some(exit));
            }
        }
        Ok(None)
    }

    async fn execute(&mut self, effect: Effect) -> Result<Option<RunExit>> {
        match effect {
            Effect::Quit => return Ok(Some(RunExit::Quit)),
            Effect::NoServer => return Ok(Some(RunExit::NoServer)),
            Effect::Attach(selection) => return self.attach(selection).await,
            Effect::Discover => self.discover(),
            Effect::RestoreForwards { server, live } => self.restore_forwards(server, live).await,
            Effect::Manage(op) => {
                self.begin_action();
                let result = run_manage_op(&self.app, op).await;
                self.finish_action(Msg::ManageDone(result))?;
            }
            Effect::OpenForwards(target) => {
                self.begin_action();
                let outcome = open_forwards_mode(&self.app, self.forwards, target).await;
                self.finish_action(Msg::ForwardDone(outcome))?;
            }
            Effect::Forward(action) => {
                self.begin_action();
                let outcome = run_forwards_action(&self.app, self.forwards, action).await;
                self.finish_action(Msg::ForwardDone(outcome))?;
            }
        }
        Ok(None)
    }

    fn discover(&mut self) {
        self.app.refresh_at = None;
        let epoch = self.app.discovery_epoch;
        let mut stream = start_discovery(self.loaded);
        self.send(Msg::Discovery(DiscoveryMsg::Started {
            epoch,
            pending: stream.pending_names(),
        }));
        let tx = self.tx.clone();
        let task = tokio::task::spawn_local(async move {
            while let Some(event) = stream.next().await {
                let pending = stream.pending_names();
                let _ = tx.send(Msg::Discovery(DiscoveryMsg::Server {
                    epoch,
                    event,
                    pending,
                }));
            }
            let _ = tx.send(Msg::Discovery(DiscoveryMsg::Finished { epoch }));
        });
        self.pass = Some(DiscoveryPass(task));
    }

    /// Keeps the keys typed meanwhile, unlike the actions a key asks for:
    /// every pass restores forwards, so dropping them would lose typing.
    async fn restore_forwards(&mut self, server: Server, live: HashSet<String>) {
        if let Some(feedback) = self.forwards.restore_for_server(&server, &live).await {
            self.send(Msg::Forwards(ForwardsMsg::Restored { feedback }));
        }
    }

    async fn attach(&mut self, selection: AttachSelection) -> Result<Option<RunExit>> {
        self.begin_action();
        // Nothing reads the results while the block owns the terminal. What the
        // pass already sent is dropped by its epoch.
        self.pass = None;
        self.app.clear_busy();
        self.painter = None;

        // Boxed because it is by far the largest future here, and every caller
        // of `pump` would carry it on the stack.
        let (error_prefix, server_name, result) =
            Box::pin(execute_attach(&self.app, selection, self.detach_key)).await;
        let Some(attached) = classify_attach_result(error_prefix, server_name, result) else {
            return Ok(Some(RunExit::Quit));
        };
        if take_queued_quit_key(&mut self.tty, self.detach_key)? {
            return Ok(Some(RunExit::Quit));
        }

        self.painter = Some(self.tty.open_screen()?);
        self.sync_size();
        self.send(Msg::Attached(attached));
        Ok(None)
    }

    fn begin_action(&mut self) {
        // The next refresh counts from the end of the action.
        self.app.refresh_at = None;
    }

    /// Drops the keys typed while the action ran, because they were meant for
    /// a frame that is gone.
    fn finish_action(&mut self, result: Msg) -> io::Result<()> {
        while self.tty.read_event()?.is_some() {}
        // A resize can be among the dropped events.
        self.sync_size();
        self.send(result);
        Ok(())
    }

    fn sync_size(&mut self) {
        let area = open_painter(&mut self.painter).area();
        self.app.update(Msg::Resize(area), &mut Vec::new());
    }

    fn paint(&mut self) -> io::Result<()> {
        paint(open_painter(&mut self.painter), &mut self.app)
    }
}

async fn next_input(tty: &mut impl Tty) -> io::Result<Msg> {
    loop {
        match tty.read_event()? {
            Some(Event::Key(key)) if key.kind != KeyEventKind::Release => {
                return Ok(Msg::Key(key));
            }
            Some(Event::Resize(width, height)) => {
                return Ok(Msg::Resize(Rect::new(0, 0, width, height)));
            }
            Some(_) => {}
            None => sleep(INPUT_POLL_INTERVAL).await,
        }
    }
}

/// Loads what the forwards tab lists. `update` has opened the tab by now.
async fn open_forwards_mode(
    app: &App,
    forwards: &mut PickerForwards,
    target: ForwardsTarget,
) -> ForwardOutcome {
    let Some(server) = app.servers.get(target.server_index) else {
        return forwards.outcome(Some(server_gone()), Vec::new());
    };
    let loaded = fetch_forwards_view(
        &server.address,
        &clean_one_line(&server.name),
        &target.session_id,
        target.block_id.as_deref(),
        &forwards.manager,
    )
    .await;
    ForwardOutcome {
        loaded: Some(loaded),
        ..forwards.outcome(None, Vec::new())
    }
}

/// Whether the server answered a close, if only to refuse it. A server that did
/// not would not answer the fetch after it either.
fn server_answered(close: &std::result::Result<Result<()>, Elapsed>) -> bool {
    match close {
        Ok(Ok(())) => true,
        Ok(Err(err)) => err.downcast_ref::<ApiError>().is_some(),
        Err(_) => false,
    }
}

async fn run_forwards_action(
    app: &App,
    forwards: &mut PickerForwards,
    action: ForwardsAction,
) -> ForwardOutcome {
    let (server_index, server_name, session_id, block_id, existing_local_agent, selected_entry) =
        match &app.mode {
            Mode::Forwards(view) => {
                let agent_block = view.local_agent_block().map(str::to_owned);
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
            _ => return forwards.outcome(None, Vec::new()),
        };
    let Some(server) = app.servers.get(server_index) else {
        return forwards.outcome(Some(server_gone()), Vec::new());
    };

    let mut closed = Vec::new();
    // Whether the tab's lists have to be fetched again.
    let mut reload = false;
    let feedback = match action {
        ForwardsAction::ForwardPort { port, open_browser } => {
            if let Some(error) = ensure_forward_lock(forwards) {
                return forwards.outcome(Some(error), Vec::new());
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
                    reload = true;
                    Some(feedback)
                }
                Ok(Err(err)) => Some(Feedback {
                    text: format_prefixed_error("Forward failed", &err),
                    is_error: true,
                }),
                Err(_) => Some(Feedback {
                    text: "Forward failed: timed out".to_owned(),
                    is_error: true,
                }),
            }
        }
        ForwardsAction::OpenForward { listen_addr } => {
            let Some(url) = format_browser_url_for_listen(&listen_addr) else {
                let error = Feedback {
                    text: "Cannot open non-TCP forward in browser".to_owned(),
                    is_error: true,
                };
                return forwards.outcome(Some(error), Vec::new());
            };
            Some(open_browser_url(&url))
        }
        ForwardsAction::StartCustom { raw_spec } => match parse_custom_spec(&raw_spec) {
            Ok(spec) => {
                if let Some(error) = ensure_forward_lock(forwards) {
                    return forwards.outcome(Some(error), Vec::new());
                }
                let request = ForwardRequest::Spec(spec);
                let persisted = PersistedForward::from_request(
                    server_name.clone(),
                    session_id.clone(),
                    &request,
                );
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
                        reload = true;
                        Some(match save_warning {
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
                        })
                    }
                    Ok(Err(err)) => Some(Feedback {
                        text: format_prefixed_error("Forward failed", &err),
                        is_error: true,
                    }),
                    Err(_) => Some(Feedback {
                        text: "Forward failed: timed out".to_owned(),
                        is_error: true,
                    }),
                }
            }
            Err(err) => Some(Feedback {
                text: format_prefixed_error("Invalid forward spec", &err),
                is_error: true,
            }),
        },
        ForwardsAction::ToggleSshAgent => {
            if let Some(agent_block_id) = existing_local_agent {
                let _ = forwards.manager.stop(&agent_block_id).await;
                let _ = forwards.forget_closed(&server_name, &agent_block_id, None);
                closed.push(agent_block_id);
                reload = true;
                Some(Feedback {
                    text: "Stopped ssh-agent forward".to_owned(),
                    is_error: false,
                })
            } else {
                if let Some(error) = ensure_forward_lock(forwards) {
                    return forwards.outcome(Some(error), Vec::new());
                }
                let sock = std::env::var_os("SSH_AUTH_SOCK").filter(|v| !v.is_empty());
                let Some(sock) = sock else {
                    let error = Feedback {
                        text: "SSH_AUTH_SOCK is not set".to_owned(),
                        is_error: true,
                    };
                    return forwards.outcome(Some(error), Vec::new());
                };
                let request = ForwardRequest::SshAgent {
                    socket_path: PathBuf::from(sock),
                };
                let persisted = PersistedForward::from_request(
                    server_name.clone(),
                    session_id.clone(),
                    &request,
                );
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
                        reload = true;
                        Some(match save_warning {
                            Some(warning) => Feedback {
                                text: warning,
                                is_error: true,
                            },
                            None => Feedback {
                                text: "Forwarding ssh-agent".to_owned(),
                                is_error: false,
                            },
                        })
                    }
                    Ok(Err(err)) => Some(Feedback {
                        text: format_prefixed_error("ssh-agent forward failed", &err),
                        is_error: true,
                    }),
                    Err(_) => Some(Feedback {
                        text: "ssh-agent forward failed: timed out".to_owned(),
                        is_error: true,
                    }),
                }
            }
        }
        ForwardsAction::CloseForward {
            session_id: fwd_session_id,
            block_id: fwd_block_id,
        } => {
            let was_owned = forwards.manager.is_owned(&fwd_block_id);
            let feedback = if was_owned {
                let _ = forwards.manager.stop(&fwd_block_id).await;
                let _ =
                    forwards.forget_closed(&server_name, &fwd_block_id, selected_entry.as_ref());
                reload = true;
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
                reload = server_answered(&close_res);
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
            if !feedback.is_error {
                closed.push(fwd_block_id);
            }
            Some(feedback)
        }
        ForwardsAction::Refresh => {
            reload = true;
            None
        }
    };
    let loaded = if reload {
        Some(
            fetch_forwards_view(
                &server.address,
                &server_name,
                &session_id,
                block_id.as_deref(),
                &forwards.manager,
            )
            .await,
        )
    } else {
        None
    };
    ForwardOutcome {
        loaded,
        ..forwards.outcome(feedback, closed)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::{HashMap, VecDeque};
    use std::rc::Rc;

    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use tokio::net::TcpListener;
    use tokio::sync::Notify;
    use tokio_tungstenite::tungstenite::Message;

    use super::*;
    use crate::discovery::{DiscoveryEvent, LocalDiscovery, ProbeOutcome};
    use crate::forward::spec::parse_forward_spec;
    use crate::forward::store::ForwardStore;
    use crate::forward::tunnel::{ForwardEntry, ForwardManager, ForwardState};
    use crate::picker::ServerDiscovery;
    use crate::picker::forwards::ForwardsView;
    use crate::picker::model::test_target;
    use crate::picker::view::frame_text;
    use crate::rex::ServerAddress;
    use crate::rex::control::CallTimeout;
    use crate::rex::test_support::{accept_ws, bind_tcp, handshake_control};
    use crate::session::TunnelFlavor;

    const ENTER: KeyEvent = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    const ESC: KeyEvent = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    const CTRL_C: KeyEvent = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    const CTRL_F: KeyEvent = KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL);
    const CTRL_K: KeyEvent = KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL);

    /// A terminal without a tty: it hands out queued events and records frames.
    #[derive(Clone)]
    struct FakeTerminal {
        events: Rc<RefCell<VecDeque<Event>>>,
        frames: Rc<RefCell<Vec<String>>>,
        screens_opened: Rc<Cell<usize>>,
        area: Rc<Cell<Rect>>,
    }

    impl FakeTerminal {
        fn new() -> Self {
            Self {
                events: Rc::default(),
                frames: Rc::default(),
                screens_opened: Rc::default(),
                area: Rc::new(Cell::new(Rect::new(0, 0, 100, 30))),
            }
        }

        fn type_keys(&self, keys: &[KeyEvent]) {
            self.events
                .borrow_mut()
                .extend(keys.iter().copied().map(Event::Key));
        }

        fn resize(&self, width: u16, height: u16) {
            self.area.set(Rect::new(0, 0, width, height));
            self.events
                .borrow_mut()
                .push_back(Event::Resize(width, height));
        }

        fn frame_count(&self) -> usize {
            self.frames.borrow().len()
        }

        fn last_frame(&self) -> String {
            self.frames.borrow().last().cloned().unwrap_or_default()
        }
    }

    impl Painter for FakeTerminal {
        fn area(&self) -> Rect {
            self.area.get()
        }

        fn paint(&mut self, app: &App, listing: Option<&Listing>) -> io::Result<()> {
            let area = self.area.get();
            self.frames
                .borrow_mut()
                .push(frame_text(app, listing, area.width, area.height).join("\n"));
            Ok(())
        }
    }

    impl Tty for FakeTerminal {
        type Painter = Self;

        fn open_screen(&self) -> io::Result<Self> {
            self.screens_opened.set(self.screens_opened.get() + 1);
            Ok(self.clone())
        }

        fn read_event(&mut self) -> io::Result<Option<Event>> {
            Ok(self.events.borrow_mut().pop_front())
        }
    }

    struct Fixture {
        terminal: FakeTerminal,
        loaded: LoadedServers,
        forwards: PickerForwards,
    }

    impl Fixture {
        fn new(servers: Vec<Server>) -> Self {
            Self {
                terminal: FakeTerminal::new(),
                loaded: LoadedServers {
                    has_configured_sources: !servers.is_empty(),
                    servers,
                    local_discovery: LocalDiscovery::None,
                },
                // No lock and an empty store keep the tests away from the
                // user's saved forwards.
                forwards: PickerForwards {
                    manager: ForwardManager::new(),
                    store: ForwardStore::empty(),
                    lock: None,
                    restored_servers: HashSet::new(),
                    persisted_by_block: HashMap::new(),
                    startup_warning: None,
                },
            }
        }

        fn runtime(&mut self) -> Runtime<'_, FakeTerminal> {
            Runtime::new(
                self.terminal.clone(),
                App::new(Vec::new(), Vec::new(), Vec::new()),
                &self.loaded,
                DetachKey::default(),
                &mut self.forwards,
            )
            .unwrap()
        }
    }

    fn server(name: &str, address: &ServerAddress) -> Server {
        Server {
            name: name.to_owned(),
            address: address.clone(),
        }
    }

    /// A discovery result with one session that holds `blocks`.
    fn connected(epoch: u64, address: &ServerAddress, blocks: &[&str]) -> Msg {
        connected_with(epoch, address, blocks, Vec::new())
    }

    fn connected_with(
        epoch: u64,
        address: &ServerAddress,
        blocks: &[&str],
        forwards: Vec<ForwardEntry>,
    ) -> Msg {
        Msg::Discovery(DiscoveryMsg::Server {
            epoch,
            event: DiscoveryEvent {
                slot: 9,
                outcome: ProbeOutcome::Connected {
                    server: server("office", address),
                    value: ServerDiscovery {
                        sessions: vec![("session:1".to_owned(), "work".to_owned())],
                        targets: blocks
                            .iter()
                            .map(|block| {
                                let label = format!("[office] work / {block}");
                                test_target(0, 0, &label, "session:1", block)
                            })
                            .collect(),
                        missing_views: 0,
                        forwards,
                    },
                },
            },
            pending: Vec::new(),
        })
    }

    /// A dial forward on `127.0.0.1:8080`, as discovery reports it.
    fn forward_entry(block_id: &str) -> ForwardEntry {
        ForwardEntry {
            server: Some("office".to_owned()),
            session_id: "session:1".to_owned(),
            session_label: "work".to_owned(),
            block_id: block_id.to_owned(),
            state: ForwardState::Active,
            flavor: TunnelFlavor::Dial,
            ssh_agent: false,
            client: None,
            listen: Some("127.0.0.1:8080".to_owned()),
            connect: Some("127.0.0.1:3000".to_owned()),
            connections: 0,
            owned_locally: false,
        }
    }

    async fn pump(rt: &mut Runtime<'_, FakeTerminal>) -> Option<RunExit> {
        rt.pump().await.unwrap()
    }

    /// Finishes the first discovery pass with `blocks` on one server.
    async fn load(rt: &mut Runtime<'_, FakeTerminal>, address: &ServerAddress, blocks: &[&str]) {
        let epoch = rt.app.discovery_epoch;
        rt.send(connected(epoch, address, blocks));
        rt.send(Msg::Discovery(DiscoveryMsg::Finished { epoch }));
        assert_eq!(pump(rt).await, None);
        assert_eq!(pump(rt).await, None);
        assert_eq!(rt.app.targets.len(), blocks.len());
    }

    /// Hangs up on the first connection after `during` ran, so an effect that
    /// talks to this server is still waiting while `during` runs.
    fn hang_up_after(listener: TcpListener, during: impl FnOnce() + 'static) {
        tokio::task::spawn_local(async move {
            let (connection, _) = listener.accept().await.unwrap();
            during();
            drop(connection);
        });
    }

    #[tokio::test]
    async fn keys_typed_during_a_blocking_effect_are_dropped() {
        let run = async |opening: &[KeyEvent]| {
            let mut fixture = Fixture::new(Vec::new());
            let terminal = fixture.terminal.clone();
            let mut rt = fixture.runtime();
            let (listener, address) = bind_tcp().await;
            load(&mut rt, &address, &["block:1"]).await;

            let typist = terminal.clone();
            hang_up_after(listener, move || typist.type_keys(&[ENTER, CTRL_C, ENTER]));
            for key in opening {
                terminal.type_keys(&[*key]);
                assert_eq!(pump(&mut rt).await, None);
            }
            assert!(terminal.last_frame().contains('…'), "busy text was painted");
            assert!(terminal.events.borrow().is_empty(), "the keys were drained");

            assert_eq!(pump(&mut rt).await, None);
            assert_eq!(rt.app.busy, None);
            assert_eq!(terminal.screens_opened.get(), 1, "Enter attached nothing");
            if opening.last() == Some(&ENTER) {
                assert!(matches!(rt.app.mode, Mode::Attach));
                assert!(rt.app.feedback.as_ref().is_some_and(|f| f.is_error));
            } else {
                let Mode::Forwards(view) = &rt.app.mode else {
                    panic!("the forwards tab stays open");
                };
                assert!(!view.loading && view.error.is_some());
            }

            terminal.type_keys(&[CTRL_C]);
            assert_eq!(pump(&mut rt).await, Some(RunExit::Quit));
        };
        LocalSet::new()
            .run_until(async {
                run(&[CTRL_K, ENTER]).await;
                run(&[CTRL_F]).await;
            })
            .await;
    }

    /// Answers every request with "not found". `on_connect` runs before the
    /// server says anything, so the effect that connected is still waiting.
    fn answer_not_found(listener: TcpListener, on_connect: impl Fn() + 'static) {
        tokio::task::spawn_local(async move {
            loop {
                let (connection, _) = listener.accept().await.unwrap();
                on_connect();
                let mut ws = accept_ws(connection).await;
                handshake_control(&mut ws, None).await;
                while let Some(Ok(Message::Text(text))) = ws.next().await {
                    let request: Value = serde_json::from_str(&text).unwrap();
                    let response = json!({
                        "type": "response",
                        "id": request["id"],
                        "seq": 1,
                        "error": {"code": "not_found", "message": "gone", "status": 404},
                    });
                    if ws.send(Message::text(response.to_string())).await.is_err() {
                        break;
                    }
                }
            }
        });
    }

    /// Serves one tunnel and reports its block closed once `release` is told.
    fn serve_a_tunnel(listener: TcpListener, release: Rc<Notify>) {
        tokio::task::spawn_local(async move {
            let (connection, _) = listener.accept().await.unwrap();
            let mut ws = accept_ws(connection).await;
            handshake_control(&mut ws, None).await;
            loop {
                tokio::select! {
                    Some(Ok(Message::Text(text))) = ws.next() => {
                        let request: Value = serde_json::from_str(&text).unwrap();
                        let payload = match request["method"].as_str().unwrap() {
                            "session.list_blocks" => json!({"blocks": []}),
                            "session.new_block" => json!({"block_id": "block:tunnel", "revision": 1}),
                            _ => json!({}),
                        };
                        let response = json!({
                            "type": "response",
                            "id": request["id"],
                            "seq": 1,
                            "payload": payload,
                        });
                        ws.send(Message::text(response.to_string())).await.unwrap();
                    }
                    () = release.notified() => {
                        let closed = json!({
                            "type": "event",
                            "seq": 2,
                            "payload": {
                                "type": "block_closed",
                                "payload": {"session_id": "session:1", "block_id": "block:tunnel"},
                            },
                        });
                        ws.send(Message::text(closed.to_string())).await.unwrap();
                    }
                }
            }
        });
    }

    /// Starts a forward that the server at `address` hosts.
    async fn start_a_tunnel(forwards: &mut PickerForwards, address: &ServerAddress) {
        let spec = parse_forward_spec(Direction::Local, "0:localhost:3000").unwrap();
        forwards
            .manager
            .start(
                "office".to_owned(),
                address.clone(),
                "session:1".to_owned(),
                ForwardRequest::Spec(spec),
            )
            .await
            .unwrap();
    }

    /// An action prunes too, and no later tick would see what it dropped.
    #[tokio::test]
    async fn an_action_reports_a_forward_that_ended_under_it_as_closed() {
        LocalSet::new()
            .run_until(async {
                let (listener, address) = bind_tcp().await;
                let release = Rc::new(Notify::new());
                serve_a_tunnel(listener, Rc::clone(&release));
                let mut fixture = Fixture::new(Vec::new());
                start_a_tunnel(&mut fixture.forwards, &address).await;
                release.notify_one();
                tokio::time::timeout(Duration::from_secs(2), async {
                    while fixture.forwards.manager.active_count() != 0 {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("the closed block ends the tunnel");

                let outcome = fixture.forwards.outcome(None, Vec::new());
                assert_eq!(outcome.closed, ["block:tunnel"]);
                assert_eq!(outcome.active, 0);
            })
            .await;
    }

    #[tokio::test]
    async fn a_forward_that_ends_on_its_own_leaves_the_row_and_badge_on_a_tick() {
        LocalSet::new()
            .run_until(async {
                let (listener, address) = bind_tcp().await;
                let release = Rc::new(Notify::new());
                serve_a_tunnel(listener, Rc::clone(&release));
                let mut fixture = Fixture::new(Vec::new());
                let terminal = fixture.terminal.clone();
                start_a_tunnel(&mut fixture.forwards, &address).await;
                let mut rt = fixture.runtime();
                rt.send(connected_with(
                    rt.app.discovery_epoch,
                    &address,
                    &["block:1"],
                    vec![forward_entry("block:tunnel")],
                ));
                rt.send(Msg::Discovery(DiscoveryMsg::Finished {
                    epoch: rt.app.discovery_epoch,
                }));
                let settled = async {
                    while rt.app.active_forwards_count != 1 {
                        assert_eq!(pump(&mut rt).await, None);
                    }
                    assert!(terminal.last_frame().contains("8080"));
                    release.notify_one();
                    while !rt.app.forwards.is_empty() {
                        assert_eq!(pump(&mut rt).await, None);
                    }
                };
                tokio::time::timeout(Duration::from_secs(2), settled)
                    .await
                    .expect("no key is needed");
                assert_eq!(rt.app.active_forwards_count, 0);
                assert!(!terminal.last_frame().contains("8080"));
            })
            .await;
    }

    #[tokio::test]
    async fn a_forwards_action_drops_typed_keys_and_lands_its_result() {
        LocalSet::new()
            .run_until(async {
                let forward = forward_entry("block:forward");
                let mut fixture = Fixture::new(Vec::new());
                let terminal = fixture.terminal.clone();
                let mut rt = fixture.runtime();
                let (listener, address) = bind_tcp().await;
                let typist = terminal.clone();
                answer_not_found(listener, move || typist.type_keys(&[ESC, CTRL_C]));

                rt.send(connected_with(
                    rt.app.discovery_epoch,
                    &address,
                    &["block:1"],
                    vec![forward.clone()],
                ));
                assert_eq!(pump(&mut rt).await, None);
                assert!(terminal.last_frame().contains("8080"));
                terminal.type_keys(&[CTRL_F]);
                assert_eq!(pump(&mut rt).await, None);
                assert_eq!(pump(&mut rt).await, None);

                // A close reports the closed forward, a refresh reports nothing.
                for (key, busy, feedback, forwards_left) in [
                    ('r', "Refreshing forwards…", None, 1),
                    ('d', "Closing forward…", Some("Closed forward"), 0),
                ] {
                    let Mode::Forwards(view) = &mut rt.app.mode else {
                        panic!("the forwards tab is open");
                    };
                    view.apply_loaded(vec![forward.clone()], Vec::new(), None);
                    terminal.type_keys(&[KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE)]);
                    assert_eq!(pump(&mut rt).await, None);
                    assert!(terminal.last_frame().contains(busy));
                    assert!(terminal.events.borrow().is_empty(), "the keys were drained");
                    assert_eq!(rt.app.busy.as_deref(), Some(busy));
                    assert_eq!(rt.app.forwards.len(), 1, "the result has not landed");

                    assert_eq!(pump(&mut rt).await, None);
                    assert_eq!(rt.app.busy, None);
                    let text = rt.app.feedback.as_ref().map(|f| f.text.as_str());
                    assert_eq!(text, feedback);
                    assert_eq!(rt.app.forwards.len(), forwards_left);
                    assert!(matches!(rt.app.mode, Mode::Forwards(_)), "Esc did nothing");
                }

                terminal.type_keys(&[ESC]);
                assert_eq!(pump(&mut rt).await, None);
                assert!(!terminal.last_frame().contains("8080"));
            })
            .await;
    }

    /// Fetching from a server that just failed to answer would only fail again.
    #[tokio::test]
    async fn only_an_answered_close_is_worth_a_reload() {
        let refused = ApiError {
            code: "conflict".to_owned(),
            message: "not attached".to_owned(),
            status: 409,
        };
        assert!(server_answered(&Ok(Ok(()))));
        assert!(server_answered(&Ok(Err(refused.into()))));

        let request = CallTimeout("the server did not answer block.close".to_owned());
        assert!(!server_answered(&Ok(Err(request.into()))));
        // The connect limit returns an error with no type of its own.
        let connect = anyhow::anyhow!("the server did not answer within 10s");
        assert!(!server_answered(&Ok(Err(connect))));
        let action = timeout(Duration::ZERO, std::future::pending::<()>()).await;
        assert!(!server_answered(&Err(action.unwrap_err())));
    }

    #[tokio::test]
    async fn a_close_the_server_never_answered_does_not_fetch_again() {
        LocalSet::new()
            .run_until(async {
                let forward = forward_entry("block:forward");
                let mut fixture = Fixture::new(Vec::new());
                let terminal = fixture.terminal.clone();
                let mut rt = fixture.runtime();
                let (listener, address) = bind_tcp().await;
                // It takes one connection, so a fetch would be refused.
                hang_up_after(listener, || {});

                rt.send(connected_with(
                    rt.app.discovery_epoch,
                    &address,
                    &["block:1"],
                    vec![forward.clone()],
                ));
                assert_eq!(pump(&mut rt).await, None);
                let mut view = ForwardsView::new(
                    0,
                    "office".to_owned(),
                    "session:1".to_owned(),
                    "work".to_owned(),
                    None,
                );
                view.apply_loaded(vec![forward], Vec::new(), None);
                rt.app.mode = Mode::Forwards(Box::new(view));
                terminal.type_keys(&[KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE)]);
                assert_eq!(pump(&mut rt).await, None);
                assert_eq!(pump(&mut rt).await, None);

                let shown = rt.app.feedback.as_ref().expect("feedback");
                assert!(shown.text.starts_with("Close forward failed"));
                let Mode::Forwards(view) = &rt.app.mode else {
                    panic!("the forwards tab stays open");
                };
                assert_eq!(view.error, None, "nothing was fetched");
            })
            .await;
    }

    /// A skipped paint would leave the previous frame's text on the terminal.
    #[tokio::test]
    async fn a_terminal_too_small_to_draw_on_is_blanked() {
        LocalSet::new()
            .run_until(async {
                let mut fixture = Fixture::new(Vec::new());
                let terminal = fixture.terminal.clone();
                let mut rt = fixture.runtime();
                let (_listener, address) = bind_tcp().await;
                load(&mut rt, &address, &["block:1"]).await;
                assert!(!terminal.last_frame().trim().is_empty());

                for (width, height, blank) in [(7, 1, true), (8, 2, false)] {
                    let painted = terminal.frame_count();
                    terminal.resize(width, height);
                    assert_eq!(pump(&mut rt).await, None);
                    assert_eq!(terminal.frame_count(), painted + 1, "{width}x{height}");
                    let frame = terminal.last_frame();
                    assert_eq!(
                        frame.trim().is_empty(),
                        blank,
                        "{width}x{height}: {frame:?}"
                    );
                }
            })
            .await;
    }

    #[tokio::test]
    async fn a_resize_during_a_blocking_effect_still_lands() {
        LocalSet::new()
            .run_until(async {
                let mut fixture = Fixture::new(Vec::new());
                let terminal = fixture.terminal.clone();
                let mut rt = fixture.runtime();
                let (listener, address) = bind_tcp().await;
                load(&mut rt, &address, &["block:1"]).await;

                let window = terminal.clone();
                hang_up_after(listener, move || window.resize(60, 12));
                terminal.type_keys(&[CTRL_F]);
                assert_eq!(pump(&mut rt).await, None);
                assert_eq!(pump(&mut rt).await, None);
                assert_eq!(rt.app.size, Rect::new(0, 0, 60, 12));
            })
            .await;
    }

    #[tokio::test]
    async fn an_idle_tick_does_not_repaint() {
        let mut fixture = Fixture::new(Vec::new());
        let terminal = fixture.terminal.clone();
        let mut rt = fixture.runtime();
        let (_listener, address) = bind_tcp().await;
        load(&mut rt, &address, &["block:1"]).await;
        let before = terminal.frame_count();
        assert!(before > 0);
        rt.send(Msg::Tick);
        assert_eq!(pump(&mut rt).await, None);
        // Nothing is queued now, so this one waits for the clock.
        assert_eq!(pump(&mut rt).await, None);
        assert_eq!(terminal.frame_count(), before);
    }

    #[tokio::test]
    async fn the_first_frame_says_what_is_loading() {
        LocalSet::new()
            .run_until(async {
                let (_listener, address) = bind_tcp().await;
                let mut fixture = Fixture::new(vec![server("theia", &address)]);
                let terminal = fixture.terminal.clone();
                let mut rt = fixture.runtime();
                assert_eq!(rt.start().await.expect("start"), None);
                assert_eq!(pump(&mut rt).await, None);
                assert_eq!(terminal.frame_count(), 1);
                assert!(terminal.last_frame().contains("Connecting to theia…"));
            })
            .await;
    }

    #[tokio::test]
    async fn the_first_pass_exits_only_without_any_server_source() {
        LocalSet::new()
            .run_until(async {
                for (has_configured_sources, exit) in
                    [(false, Some(RunExit::NoServer)), (true, None)]
                {
                    let mut fixture = Fixture::new(Vec::new());
                    fixture.loaded.has_configured_sources = has_configured_sources;
                    let mut rt = fixture.runtime();
                    assert_eq!(rt.start().await.expect("start"), None);
                    assert_eq!(pump(&mut rt).await, None, "the pass started");
                    assert_eq!(pump(&mut rt).await, exit);
                }
            })
            .await;
    }

    #[tokio::test]
    async fn a_failed_attach_comes_back_to_a_fresh_screen_and_list() {
        LocalSet::new()
            .run_until(async {
                let (listener, address) = bind_tcp().await;
                let mut fixture = Fixture::new(vec![server("theia", &address)]);
                let terminal = fixture.terminal.clone();
                let release = Rc::new(Notify::new());
                let gate = Rc::clone(&release);
                tokio::task::spawn_local(async move {
                    let mut held = Vec::new();
                    loop {
                        tokio::select! {
                            Ok((connection, _)) = listener.accept() => held.push(connection),
                            () = gate.notified() => break,
                        }
                    }
                });
                let mut rt = fixture.runtime();
                assert_eq!(rt.start().await.expect("start"), None);
                // Nothing listens here, so the attach fails on any host.
                let gone = "http://127.0.0.1:1".parse().unwrap();
                rt.send(connected(rt.app.discovery_epoch, &gone, &["block:1"]));
                assert_eq!(pump(&mut rt).await, None);
                assert_eq!(pump(&mut rt).await, None);

                terminal.area.set(Rect::new(0, 0, 70, 20));
                terminal.type_keys(&[ENTER]);
                assert_eq!(pump(&mut rt).await, None);
                assert_eq!(terminal.screens_opened.get(), 2);
                assert_eq!(rt.app.size, Rect::new(0, 0, 70, 20));

                assert_eq!(pump(&mut rt).await, None);
                let frame = terminal.last_frame();
                assert!(frame.contains("Attach failed"), "{frame}");
                assert_eq!(pump(&mut rt).await, None);
                assert_eq!(rt.app.loading, ["theia"], "a new pass runs");

                // Both passes waited on this server; only the new one reports it.
                release.notify_one();
                while rt.app.refreshing || !rt.app.loading.is_empty() {
                    assert_eq!(pump(&mut rt).await, None);
                }
                assert_eq!(pump(&mut rt).await, None);
                assert_eq!(pump(&mut rt).await, None);
                assert_eq!(rt.app.discovery_warnings.len(), 1);
            })
            .await;
    }

    #[tokio::test]
    async fn a_quit_key_queued_during_attach_exits_without_a_new_screen() {
        let mut fixture = Fixture::new(Vec::new());
        let terminal = fixture.terminal.clone();
        let mut rt = fixture.runtime();
        let gone = "http://127.0.0.1:1".parse().unwrap();
        load(&mut rt, &gone, &["block:1"]).await;
        terminal.type_keys(&[ENTER, ESC, CTRL_C]);
        assert_eq!(pump(&mut rt).await, Some(RunExit::Quit));
        assert_eq!(terminal.screens_opened.get(), 1);
    }

    #[tokio::test]
    async fn discovery_lands_while_a_dialog_is_open() {
        let mut fixture = Fixture::new(Vec::new());
        let terminal = fixture.terminal.clone();
        let mut rt = fixture.runtime();
        let (_listener, address) = bind_tcp().await;
        load(&mut rt, &address, &["block:1"]).await;
        terminal.type_keys(&[CTRL_K]);
        assert_eq!(pump(&mut rt).await, None);

        let epoch = rt.app.discovery_epoch;
        rt.send(connected(epoch, &address, &["block:1", "block:2"]));
        assert_eq!(pump(&mut rt).await, None);
        assert_eq!(rt.app.targets.len(), 2);
        assert!(matches!(rt.app.mode, Mode::Kill { .. }));

        terminal.type_keys(&[ESC]);
        assert_eq!(pump(&mut rt).await, None);
        assert!(terminal.last_frame().contains("block:2"));
    }

    #[tokio::test]
    async fn the_auto_refresh_runs_behind_a_dialog_and_stays_silent() {
        LocalSet::new()
            .run_until(async {
                let mut fixture = Fixture::new(Vec::new());
                let terminal = fixture.terminal.clone();
                let mut rt = fixture.runtime();
                let (_listener, address) = bind_tcp().await;
                load(&mut rt, &address, &["block:1"]).await;
                assert!(rt.app.refresh_at.is_some(), "the finished pass armed it");

                terminal.type_keys(&[CTRL_K]);
                assert_eq!(pump(&mut rt).await, None);
                let due = Instant::now();
                rt.app.refresh_at = Some(due);
                while rt.app.refresh_at == Some(due) {
                    assert_eq!(pump(&mut rt).await, None);
                }
                assert_eq!(rt.app.refresh_at, None, "one pass at a time");
                let before = terminal.frame_count();
                while rt.app.refresh_at.is_none() {
                    assert_eq!(pump(&mut rt).await, None);
                }
                assert_eq!(terminal.frame_count(), before);
                assert!(matches!(rt.app.mode, Mode::Kill { .. }));
            })
            .await;
    }
}
