use anyhow::Result;
use crossterm::event::{KeyCode, KeyModifiers};

use super::app::{ForwardsList, TextInput};
use crate::forward::spec::{Direction, ForwardSpec, parse_forward_spec};
use crate::forward::tunnel::{ForwardEntry, ForwardManager, ForwardState, list_server_forwards};
use crate::rex::control::Control;
use crate::rex::proto::ApiError;
use crate::rex::{BlockRef, ServerAddress};
use crate::session::{self, ListeningPort};
use crate::text::clean_one_line;

pub(super) struct ForwardsView {
    pub(super) server_index: usize,
    pub(super) server_name: String,
    pub(super) session_id: String,
    pub(super) session_label: String,
    pub(super) block_id: Option<String>,
    pub(super) forwards: Vec<ForwardEntry>,
    pub(super) ports: Vec<ListeningPort>,
    pub(super) loading: bool,
    pub(super) error: Option<String>,
    pub(super) selected: usize,
    pub(super) first: usize,
    pub(super) custom_input: Option<TextInput>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ForwardsAction {
    ForwardPort {
        port: ListeningPort,
        open_browser: bool,
    },
    OpenForward {
        listen_addr: String,
    },
    StartCustom {
        raw_spec: String,
    },
    ToggleSshAgent,
    CloseForward {
        session_id: String,
        block_id: String,
    },
    Refresh,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ForwardsKeyResult {
    Handled,
    ExitToAttach,
    Action(ForwardsAction),
}

impl ForwardsView {
    pub(super) fn new(
        server_index: usize,
        server_name: String,
        session_id: String,
        session_label: String,
        block_id: Option<String>,
    ) -> Self {
        Self {
            server_index,
            server_name,
            session_id,
            session_label,
            block_id,
            forwards: Vec::new(),
            ports: Vec::new(),
            loading: true,
            error: None,
            selected: 0,
            first: 0,
            custom_input: None,
        }
    }

    pub(super) fn row_count(&self) -> usize {
        self.forwards.len() + self.ports.len()
    }

    pub(super) fn clamp_selection(&mut self) {
        let count = self.row_count();
        if count == 0 {
            self.selected = 0;
            self.first = 0;
        } else {
            self.selected = self.selected.min(count - 1);
        }
    }

    pub(super) fn select_prev(&mut self) {
        let count = self.row_count();
        if count > 0 {
            self.selected = (self.selected + count - 1) % count;
        }
    }

    pub(super) fn select_next(&mut self) {
        let count = self.row_count();
        if count > 0 {
            self.selected = (self.selected + 1) % count;
        }
    }

    /// The ssh-agent forward that this picker runs for the tab's session.
    pub(super) fn local_agent_block(&self) -> Option<&str> {
        self.forwards
            .iter()
            .find(|entry| {
                entry.ssh_agent && entry.owned_locally && entry.session_id == self.session_id
            })
            .map(|entry| entry.block_id.as_str())
    }

    /// Drops closed forwards and keeps the cursor on the row it was on.
    pub(super) fn remove_closed(&mut self, closed: &[String]) {
        let above = self
            .forwards
            .iter()
            .take(self.selected)
            .filter(|entry| closed.contains(&entry.block_id))
            .count();
        self.forwards
            .retain(|entry| !closed.contains(&entry.block_id));
        self.selected -= above;
        self.clamp_selection();
    }

    pub(super) fn selected_forward(&self) -> Option<&ForwardEntry> {
        self.forwards.get(self.selected)
    }

    pub(super) fn selected_port(&self) -> Option<&ListeningPort> {
        self.selected
            .checked_sub(self.forwards.len())
            .and_then(|idx| self.ports.get(idx))
    }

    pub(super) fn can_open_selected(&self) -> bool {
        self.selected_forward()
            .and_then(openable_listen_addr)
            .is_some()
    }

    pub(super) fn active_forward_for_port(&self, port: u16) -> Option<&ForwardEntry> {
        let suffix = format!(":{port}");
        self.forwards.iter().find(|fwd| {
            fwd.session_id == self.session_id
                && fwd.state == ForwardState::Active
                && fwd.flavor.is_dial()
                && fwd
                    .connect
                    .as_deref()
                    .is_some_and(|connect| connect.ends_with(&suffix))
        })
    }

    pub(super) fn is_port_forwarded(&self, port: u16) -> bool {
        self.active_forward_for_port(port).is_some()
    }

    /// A list that failed to load arrives empty, so an empty list that comes
    /// with an error leaves the previous one in place.
    pub(super) fn apply_loaded(
        &mut self,
        forwards: Vec<ForwardEntry>,
        ports: Vec<ListeningPort>,
        error: Option<String>,
    ) {
        let failed = error.is_some();
        if !failed || !forwards.is_empty() {
            self.forwards = forwards;
        }
        if !failed || !ports.is_empty() {
            self.ports = ports;
        }
        self.error = error;
        self.loading = false;
        self.clamp_selection();
    }

    pub(super) fn handle_key(
        &mut self,
        code: KeyCode,
        modifiers: KeyModifiers,
    ) -> ForwardsKeyResult {
        if let Some(input) = self.custom_input.as_mut() {
            return match (code, modifiers) {
                (KeyCode::Esc, _) => {
                    self.custom_input = None;
                    ForwardsKeyResult::Handled
                }
                (KeyCode::Enter, _) => {
                    if let Some(raw_spec) = input.trimmed_non_empty() {
                        self.custom_input = None;
                        ForwardsKeyResult::Action(ForwardsAction::StartCustom { raw_spec })
                    } else {
                        ForwardsKeyResult::Handled
                    }
                }
                _ => {
                    input.handle_key(code, modifiers);
                    ForwardsKeyResult::Handled
                }
            };
        }

        match (code, modifiers) {
            (KeyCode::Esc, _) => ForwardsKeyResult::ExitToAttach,
            (KeyCode::Up | KeyCode::BackTab, _) => {
                self.select_prev();
                ForwardsKeyResult::Handled
            }
            (KeyCode::Down | KeyCode::Tab, _) => {
                self.select_next();
                ForwardsKeyResult::Handled
            }
            (KeyCode::Enter, _) => {
                if let Some(port) = self.selected_port().cloned() {
                    if self.active_forward_for_port(port.port).is_some() {
                        ForwardsKeyResult::Handled
                    } else {
                        ForwardsKeyResult::Action(ForwardsAction::ForwardPort {
                            port,
                            open_browser: false,
                        })
                    }
                } else {
                    ForwardsKeyResult::Handled
                }
            }
            (KeyCode::Char('o' | 'O'), mods) if mods.difference(KeyModifiers::SHIFT).is_empty() => {
                if let Some(port) = self.selected_port().cloned() {
                    if let Some(listen_addr) = self
                        .active_forward_for_port(port.port)
                        .and_then(|fwd| fwd.listen.as_deref())
                        .filter(|addr| is_tcp_listen_addr(addr))
                    {
                        ForwardsKeyResult::Action(ForwardsAction::OpenForward {
                            listen_addr: listen_addr.to_owned(),
                        })
                    } else if self.active_forward_for_port(port.port).is_some() {
                        ForwardsKeyResult::Handled
                    } else {
                        ForwardsKeyResult::Action(ForwardsAction::ForwardPort {
                            port,
                            open_browser: true,
                        })
                    }
                } else if let Some(listen_addr) =
                    self.selected_forward().and_then(openable_listen_addr)
                {
                    ForwardsKeyResult::Action(ForwardsAction::OpenForward {
                        listen_addr: listen_addr.to_owned(),
                    })
                } else {
                    ForwardsKeyResult::Handled
                }
            }
            (KeyCode::Char('n' | 'N'), mods) if mods.difference(KeyModifiers::SHIFT).is_empty() => {
                self.custom_input = Some(TextInput::default());
                ForwardsKeyResult::Handled
            }
            (KeyCode::Char('n'), KeyModifiers::CONTROL) => {
                self.custom_input = Some(TextInput::default());
                ForwardsKeyResult::Handled
            }
            (KeyCode::Char('a' | 'A'), mods) if mods.difference(KeyModifiers::SHIFT).is_empty() => {
                ForwardsKeyResult::Action(ForwardsAction::ToggleSshAgent)
            }
            (KeyCode::Char('d' | 'D'), mods) if mods.difference(KeyModifiers::SHIFT).is_empty() => {
                if let Some(fwd) = self.selected_forward() {
                    ForwardsKeyResult::Action(ForwardsAction::CloseForward {
                        session_id: fwd.session_id.clone(),
                        block_id: fwd.block_id.clone(),
                    })
                } else {
                    ForwardsKeyResult::Handled
                }
            }
            (KeyCode::Char('k'), KeyModifiers::CONTROL) => {
                if let Some(fwd) = self.selected_forward() {
                    ForwardsKeyResult::Action(ForwardsAction::CloseForward {
                        session_id: fwd.session_id.clone(),
                        block_id: fwd.block_id.clone(),
                    })
                } else {
                    ForwardsKeyResult::Handled
                }
            }
            (KeyCode::Char('r' | 'R'), mods) if mods.difference(KeyModifiers::SHIFT).is_empty() => {
                ForwardsKeyResult::Action(ForwardsAction::Refresh)
            }
            _ => ForwardsKeyResult::Handled,
        }
    }
}

pub(super) fn parse_custom_spec(raw: &str) -> Result<ForwardSpec> {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed
        .strip_prefix("-L ")
        .or_else(|| trimmed.strip_prefix("-L\t"))
    {
        return parse_forward_spec(Direction::Local, rest.trim());
    }
    if let Some(rest) = trimmed
        .strip_prefix("-R ")
        .or_else(|| trimmed.strip_prefix("-R\t"))
    {
        return parse_forward_spec(Direction::Remote, rest.trim());
    }
    parse_forward_spec(Direction::Local, trimmed)
}

fn openable_listen_addr(fwd: &ForwardEntry) -> Option<&str> {
    (fwd.state == ForwardState::Active && fwd.flavor.is_dial())
        .then_some(fwd.listen.as_deref())
        .flatten()
        .filter(|addr| is_tcp_listen_addr(addr))
}

fn is_tcp_listen_addr(addr: &str) -> bool {
    !addr.is_empty()
        && !addr.contains('/')
        && !addr.starts_with('~')
        && addr
            .rsplit_once(':')
            .is_some_and(|(_, port)| port.parse::<u16>().is_ok())
}

const FORWARDS_FETCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

pub(super) async fn fetch_forwards_view(
    server: &ServerAddress,
    server_name: &str,
    session_id: &str,
    block_id: Option<&str>,
    manager: &ForwardManager,
) -> ForwardsList {
    let (entries, ports, error) = match tokio::time::timeout(
        FORWARDS_FETCH_TIMEOUT,
        fetch_forwards_view_inner(server, server_name, session_id, block_id, manager),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => (
            Vec::new(),
            Vec::new(),
            Some("timed out loading forwards".to_owned()),
        ),
    };
    ForwardsList {
        entries,
        ports,
        error,
    }
}

async fn fetch_forwards_view_inner(
    server: &ServerAddress,
    server_name: &str,
    session_id: &str,
    block_id: Option<&str>,
    manager: &ForwardManager,
) -> (Vec<ForwardEntry>, Vec<ListeningPort>, Option<String>) {
    let mut ctrl = match Control::connect(server, None).await {
        Ok((ctrl, _events)) => ctrl,
        Err(err) => {
            return (
                Vec::new(),
                Vec::new(),
                Some(clean_one_line(&format!("{err:#}"))),
            );
        }
    };

    let mut errors = Vec::new();
    let forwards = match list_server_forwards(&mut ctrl, Some(server_name), None).await {
        Ok(mut entries) => {
            for entry in &mut entries {
                entry.owned_locally = manager.is_owned(&entry.block_id);
            }
            entries
        }
        Err(err)
            if err
                .downcast_ref::<ApiError>()
                .is_some_and(ApiError::is_method_not_found) =>
        {
            errors.push("server does not support port forwarding".to_owned());
            Vec::new()
        }
        Err(err) => {
            errors.push(format!(
                "could not list forwards: {}",
                clean_one_line(&format!("{err:#}"))
            ));
            Vec::new()
        }
    };

    let ports = if let Some(block_id) = block_id {
        match session::terminal_ports(&mut ctrl, BlockRef::new(session_id, block_id)).await {
            Ok(terminal_ports) => terminal_ports.ports,
            Err(err) => {
                errors.push(format!(
                    "could not read ports: {}",
                    clean_one_line(&format!("{err:#}"))
                ));
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };

    let error = (!errors.is_empty()).then(|| errors.join(" · "));
    (forwards, ports, error)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use base64::Engine as _;
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio::sync::oneshot;
    use tokio_tungstenite::tungstenite::Message;

    use super::*;
    use crate::forward::spec::Endpoint;
    use crate::forward::tunnel::ForwardRequest;
    use crate::rex::test_support::{accept_ws_with, bind_tcp, handshake_control};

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

    #[test]
    fn parse_custom_spec_defaults_to_local_and_honors_prefixes() {
        let local = parse_custom_spec("8080:localhost:3000").unwrap();
        assert_eq!(local.direction, Direction::Local);
        assert_eq!(
            local.listen,
            Endpoint::Tcp {
                host: "127.0.0.1".to_owned(),
                port: 8080
            }
        );

        let explicit_local = parse_custom_spec("-L 9000:127.0.0.1:4000").unwrap();
        assert_eq!(explicit_local.direction, Direction::Local);

        let remote = parse_custom_spec("-R 9000:localhost:3000").unwrap();
        assert_eq!(remote.direction, Direction::Remote);
    }

    #[tokio::test]
    async fn forward_manager_survives_async_yield_and_closes_on_shutdown() {
        let (listener, server) = bind_tcp().await;
        let (closed_tx, closed_rx) = oneshot::channel::<String>();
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
                            match req["method"].as_str() {
                                Some("session.attach") => send_ok(&mut ws, id, json!({})).await,
                                Some("session.list_blocks") => {
                                    send_ok(&mut ws, id, json!({"blocks": []})).await
                                }
                                Some("session.new_block") => {
                                    send_ok(
                                        &mut ws,
                                        id,
                                        json!({"block_id": "block:fwd1", "revision": 1}),
                                    )
                                    .await;
                                }
                                Some("data.connect") => {
                                    send_ok(&mut ws, id, json!({"ticket": test_ticket()})).await;
                                }
                                Some("block.close") => {
                                    let bid =
                                        req["payload"]["block_id"].as_str().unwrap().to_owned();
                                    send_ok(&mut ws, id, json!({"block_id": bid, "revision": 2}))
                                        .await;
                                    if let Some(tx) = closed_tx.lock().await.take() {
                                        let _ = tx.send(bid);
                                    }
                                    break;
                                }
                                other => panic!("unexpected method: {other:?}"),
                            }
                        }
                    } else if path == "/api/data" {
                        let Some(Ok(Message::Binary(hello))) = ws.next().await else {
                            panic!("expected binary HELLO");
                        };
                        assert_eq!(hello.len(), 17);
                        ws.send(Message::Binary(welcome_frame([0x11u8; 16], 1).into()))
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
                        let _ = ws.next().await;
                    }
                });
            }
        });

        let mut manager = ForwardManager::new();
        let spec = ForwardSpec {
            direction: Direction::Local,
            listen: Endpoint::Tcp {
                host: "127.0.0.1".to_owned(),
                port: 0,
            },
            target: Endpoint::Tcp {
                host: "127.0.0.1".to_owned(),
                port: 3000,
            },
        };
        let started = manager
            .start(
                "local".to_owned(),
                server,
                "session:1".to_owned(),
                ForwardRequest::Spec(spec),
            )
            .await
            .unwrap();
        assert_eq!(manager.active_count(), 1);
        assert!(manager.is_owned(&started.block_id));

        // Simulate concurrent async work (such as execute_attach running on the same runtime).
        let listen_addr = started.bound_listen.clone();
        let attach_sim = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let mut stream = TcpStream::connect(&listen_addr).await.unwrap();
            stream.write_all(b"ping").await.unwrap();
            stream.shutdown().await.unwrap();
            let mut resp = Vec::new();
            stream.read_to_end(&mut resp).await.unwrap();
            resp
        });
        let resp = attach_sim.await.unwrap();
        assert_eq!(resp, b"pong");
        assert_eq!(manager.active_count(), 1);

        manager.shutdown_all(Duration::from_secs(2)).await;
        assert_eq!(manager.active_count(), 0);
        let closed_block = closed_rx.await.unwrap();
        assert_eq!(closed_block, "block:fwd1");
        server_task.abort();
    }
}
