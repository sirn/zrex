use std::collections::HashMap;
use std::fmt;
use std::os::unix::fs::FileTypeExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;

use super::proto::{self, Incoming};
use super::transport::{DEFAULT_LOOPBACK_ADDR, local_socket_candidates};
use super::{
    BlockRef, CONNECT_TIME, LOCAL_PROBE_TIME, ServerAddress, Socket, format_timeout,
    frame_with_timeout,
};

pub const SUBPROTOCOL: &str = "rex.control.v1";

/// Upper bound on control RPCs so a connected-but-wedged server never hangs
/// attach or CLI commands indefinitely.
pub const CALL_TIME: Duration = CONNECT_TIME;

#[derive(Debug)]
pub struct CallTimeout(pub String);

impl fmt::Display for CallTimeout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CallTimeout {}

type Pending = Arc<Mutex<HashMap<String, oneshot::Sender<Result<Value>>>>>;

pub struct Control {
    out: mpsc::UnboundedSender<Message>,
    pending: Pending,
    alive: Arc<AtomicBool>,
    reader: JoinHandle<()>,
    next_id: u64,
    pub reconnect_token: Option<String>,
    client_id: Option<String>,
    #[allow(dead_code)]
    api_revision: u64,
}

pub type Events = mpsc::UnboundedReceiver<(String, Value)>;

pub struct PendingCall {
    method: String,
    id: Option<String>,
    rx: Option<oneshot::Receiver<Result<Value>>>,
    pending: Pending,
}

impl PendingCall {
    #[cfg(test)]
    pub fn from_receiver(method: &str, rx: oneshot::Receiver<Result<Value>>) -> Self {
        Self {
            method: method.to_owned(),
            id: None,
            rx: Some(rx),
            pending: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub async fn finish(self) -> Result<Value> {
        self.wait(CALL_TIME).await
    }

    pub async fn wait(mut self, timeout: Duration) -> Result<Value> {
        let rx = self.rx.take().expect("PendingCall waited once");
        match tokio::time::timeout(timeout, rx).await {
            Ok(received) => {
                self.id = None;
                received
                    .map_err(|_| anyhow!("the control connection ended during {}", self.method))?
            }
            Err(_) => {
                if let Some(id) = self.id.take() {
                    self.pending.lock().unwrap().remove(&id);
                }
                Err(anyhow::Error::new(CallTimeout(format!(
                    "the server did not answer {} within {}",
                    self.method,
                    format_timeout(timeout)
                ))))
            }
        }
    }

    pub async fn wait_until(mut self, deadline: tokio::time::Instant) -> Result<Value> {
        let rx = self.rx.take().expect("PendingCall waited once");
        match tokio::time::timeout_at(deadline, rx).await {
            Ok(received) => {
                self.id = None;
                received
                    .map_err(|_| anyhow!("the control connection ended during {}", self.method))?
            }
            Err(_) => {
                if let Some(id) = self.id.take() {
                    self.pending.lock().unwrap().remove(&id);
                }
                Err(anyhow::Error::new(CallTimeout(format!(
                    "the server did not answer {} before deadline",
                    self.method
                ))))
            }
        }
    }
}

pub fn parse_data_ticket(reply: &Value) -> Result<String> {
    reply
        .get("ticket")
        .and_then(Value::as_str)
        .filter(|ticket| !ticket.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("data.connect returned no ticket"))
}

impl Drop for PendingCall {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            self.pending.lock().unwrap().remove(&id);
        }
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        // Release the reader's pong sender so the writer can finish after
        // draining queued messages, even if the server leaves its socket open.
        self.reader.abort();
    }
}

impl Control {
    pub async fn connect(
        server: &ServerAddress,
        reconnect_token: Option<&str>,
    ) -> Result<(Self, Events)> {
        let socket = server.open("/api/control", SUBPROTOCOL).await?;
        Self::handshake(socket, reconnect_token, CONNECT_TIME).await
    }

    pub async fn connect_once(
        server: &ServerAddress,
        reconnect_token: Option<&str>,
        timeout: Duration,
    ) -> Result<(Self, Events)> {
        let socket = server
            .open_once("/api/control", SUBPROTOCOL, timeout)
            .await?;
        Self::handshake(socket, reconnect_token, timeout).await
    }

    pub async fn connect_local_if_running(
        exclude: &[ServerAddress],
    ) -> Option<(ServerAddress, Self, Events)> {
        Self::connect_local_in(local_socket_candidates(), DEFAULT_LOOPBACK_ADDR, exclude).await
    }

    pub(super) async fn connect_local_in(
        candidates: impl IntoIterator<Item = PathBuf>,
        loopback: &str,
        exclude: &[ServerAddress],
    ) -> Option<(ServerAddress, Self, Events)> {
        for path in candidates {
            if !path.metadata().is_ok_and(|m| m.file_type().is_socket()) {
                continue;
            }
            let address = ServerAddress::unix(path);
            if exclude.contains(&address) {
                // This local socket is already configured explicitly; do not
                // fall through to loopback TCP and risk listing the same local
                // server twice.
                return None;
            }
            if let Ok((ctrl, events)) = Self::connect_once(&address, None, LOCAL_PROBE_TIME).await {
                return Some((address, ctrl, events));
            }
        }
        let loopback = ServerAddress::loopback(loopback);
        if !exclude.contains(&loopback)
            && let Ok((ctrl, events)) = Self::connect_once(&loopback, None, LOCAL_PROBE_TIME).await
        {
            return Some((loopback, ctrl, events));
        }
        None
    }

    async fn handshake(
        mut socket: Socket,
        reconnect_token: Option<&str>,
        timeout: Duration,
    ) -> Result<(Self, Events)> {
        let hello = serde_json::to_string(&proto::hello(reconnect_token))?;
        tokio::time::timeout(timeout, socket.send(Message::text(hello)))
            .await
            .map_err(|_| {
                anyhow!(
                    "the server took no hello within {}",
                    format_timeout(timeout)
                )
            })??;

        let Some(message) = frame_with_timeout(&mut socket, "a welcome", timeout).await? else {
            bail!("the server closed the connection before the welcome");
        };
        let text = match message {
            Message::Text(text) => text,
            other => bail!("the server sent {other:?} instead of a welcome"),
        };
        let Incoming::Welcome(welcome) = serde_json::from_str::<Incoming>(&text)? else {
            bail!("the server's first message was not a welcome");
        };
        let revision = welcome.api_revision.unwrap_or(0);
        if revision < proto::API_MIN_REVISION {
            bail!(
                "the server speaks API revision {revision}, and zrex needs at least {}",
                proto::API_MIN_REVISION
            );
        }
        let client_id = welcome.client.as_ref().and_then(|client| client.id.clone());
        let reconnect_token = welcome
            .client
            .as_ref()
            .map(|client| client.reconnect_token.clone())
            .filter(|token| !token.is_empty());

        let (mut sink, mut stream) = socket.split();
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let alive = Arc::new(AtomicBool::new(true));
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Message>();
        let (events_tx, events_rx) = mpsc::unbounded_channel();

        let writer_pending = Arc::clone(&pending);
        let writer_alive = Arc::clone(&alive);
        tokio::spawn(async move {
            while let Some(first) = out_rx.recv().await {
                if sink.feed(first).await.is_err() {
                    mark_dead_and_fail(
                        &writer_alive,
                        &writer_pending,
                        "the control connection closed",
                    );
                    break;
                }
                while let Ok(next) = out_rx.try_recv() {
                    if sink.feed(next).await.is_err() {
                        mark_dead_and_fail(
                            &writer_alive,
                            &writer_pending,
                            "the control connection closed",
                        );
                        return;
                    }
                }
                if sink.flush().await.is_err() {
                    mark_dead_and_fail(
                        &writer_alive,
                        &writer_pending,
                        "the control connection closed",
                    );
                    break;
                }
            }
        });

        let reader_pending = Arc::clone(&pending);
        let reader_alive = Arc::clone(&alive);
        let pong_tx = out_tx.clone();
        let reader = tokio::spawn(async move {
            let _mark = MarkDead(Arc::clone(&reader_alive));
            while let Some(message) = stream.next().await {
                let message = match message {
                    Ok(message) => message,
                    Err(error) => {
                        mark_dead_and_fail(&reader_alive, &reader_pending, &error.to_string());
                        break;
                    }
                };
                let parsed = match message {
                    Message::Text(text) => serde_json::from_str::<Incoming>(&text).ok(),
                    Message::Binary(bytes) => serde_json::from_slice::<Incoming>(&bytes).ok(),
                    Message::Ping(data) => {
                        let _ = pong_tx.send(Message::Pong(data));
                        None
                    }
                    Message::Close(_) => {
                        mark_dead_and_fail(
                            &reader_alive,
                            &reader_pending,
                            "the server closed the connection",
                        );
                        break;
                    }
                    _ => None,
                };
                match parsed {
                    Some(Incoming::Response {
                        id, payload, error, ..
                    }) => {
                        let waiter = reader_pending.lock().unwrap().remove(&id);
                        if let Some(waiter) = waiter {
                            let result = match error {
                                Some(error) => Err(anyhow::Error::new(error)),
                                None => Ok(payload),
                            };
                            let _ = waiter.send(result);
                        }
                    }
                    Some(Incoming::Event { payload }) => {
                        if let Some(event) = proto::unwrap_event(&payload) {
                            let _ = events_tx.send(event);
                        }
                    }
                    Some(Incoming::Welcome(_)) | Some(Incoming::Unknown) | None => {}
                }
            }
            mark_dead_and_fail(
                &reader_alive,
                &reader_pending,
                "the control connection ended",
            );
        });

        Ok((
            Self {
                out: out_tx,
                pending,
                alive,
                reader,
                next_id: 0,
                reconnect_token,
                client_id,
                api_revision: revision,
            },
            events_rx,
        ))
    }

    pub async fn call(&mut self, method: &str, payload: Value) -> Result<Value> {
        self.call_with_timeout(method, payload, CALL_TIME).await
    }

    pub async fn call_with_timeout(
        &mut self,
        method: &str,
        payload: Value,
        timeout: Duration,
    ) -> Result<Value> {
        let (id, rx) = self.start_call_with_id(method, payload)?;
        match tokio::time::timeout(timeout, rx).await {
            Ok(received) => {
                received.map_err(|_| anyhow!("the control connection ended during {method}"))?
            }
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                Err(anyhow::Error::new(CallTimeout(format!(
                    "the server did not answer {method} within {}",
                    format_timeout(timeout)
                ))))
            }
        }
    }

    pub fn start_call(
        &mut self,
        method: &str,
        payload: Value,
    ) -> Result<oneshot::Receiver<Result<Value>>> {
        let (_, rx) = self.start_call_with_id(method, payload)?;
        Ok(rx)
    }

    pub fn start_call_guarded(&mut self, method: &str, payload: Value) -> Result<PendingCall> {
        let (id, rx) = self.start_call_with_id(method, payload)?;
        Ok(PendingCall {
            method: method.to_owned(),
            id: Some(id),
            rx: Some(rx),
            pending: Arc::clone(&self.pending),
        })
    }

    pub fn start_data_connect(
        &mut self,
        block: BlockRef<'_>,
        data_ref_id: &str,
        subprotocol: &str,
    ) -> Result<PendingCall> {
        self.start_call_guarded(
            "data.connect",
            serde_json::json!({
                "session_id": block.session_id,
                "block_id": block.block_id,
                "data_ref_id": data_ref_id,
                "subprotocol": subprotocol,
            }),
        )
    }

    pub async fn data_connect(
        &mut self,
        block: BlockRef<'_>,
        data_ref_id: &str,
        subprotocol: &str,
    ) -> Result<String> {
        let reply = self
            .start_data_connect(block, data_ref_id, subprotocol)?
            .finish()
            .await?;
        parse_data_ticket(&reply)
    }

    fn start_call_with_id(
        &mut self,
        method: &str,
        payload: Value,
    ) -> Result<(String, oneshot::Receiver<Result<Value>>)> {
        let id = self.next_request_id()?;
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id.clone(), tx);
        if let Err(error) = self.send_request(&id, method, payload) {
            self.pending.lock().unwrap().remove(&id);
            return Err(error);
        }
        Ok((id, rx))
    }

    /// Fire-and-forget send, for methods whose answer nobody reads, such as
    /// `block.event` and `client.reply`. Block methods like
    /// `com.superlogical.terminal.write` run concurrently on the server and must
    /// use `start_write` instead so writes stay ordered.
    pub fn post(&mut self, method: &str, payload: Value) -> Result<()> {
        let id = self.next_request_id()?;
        self.send_request(&id, method, payload)
    }

    fn next_request_id(&mut self) -> Result<String> {
        if !self.alive.load(Ordering::SeqCst) {
            bail!("the control connection is closed");
        }
        self.next_id += 1;
        Ok(self.next_id.to_string())
    }

    fn send_request(&self, id: &str, method: &str, payload: Value) -> Result<()> {
        let message = serde_json::to_string(&proto::request(id, method, payload))?;
        self.out.send(Message::text(message)).map_err(|_| {
            self.alive.store(false, Ordering::SeqCst);
            anyhow!("the control connection is closed")
        })
    }

    /// Starts a `com.superlogical.terminal.write` call and returns its reply
    /// channel. Rex runs block methods concurrently, so callers must wait for
    /// this reply before sending the next write to preserve input ordering.
    pub fn start_write(
        &mut self,
        block: BlockRef<'_>,
        data: &str,
    ) -> Result<oneshot::Receiver<Result<Value>>> {
        self.start_call(
            "com.superlogical.terminal.write",
            serde_json::json!({
                "session_id": block.session_id,
                "block_id": block.block_id,
                "args": { "data": data },
            }),
        )
    }

    pub fn post_event(&mut self, block: BlockRef<'_>, event: Value) -> Result<()> {
        self.post(
            "block.event",
            serde_json::json!({
                "session_id": block.session_id,
                "block_id": block.block_id,
                "event": event,
            }),
        )
    }

    pub fn is_lost(&self) -> bool {
        !self.alive.load(Ordering::SeqCst)
    }

    pub fn client_id(&self) -> Option<&str> {
        self.client_id.as_deref()
    }

    #[cfg(test)]
    pub fn api_revision(&self) -> u64 {
        self.api_revision
    }
}

/// Marks the connection dead when the reader task stops, so that calls fail
/// instead of waiting for a response that cannot come.
struct MarkDead(Arc<AtomicBool>);

impl Drop for MarkDead {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn mark_dead_and_fail(alive: &AtomicBool, pending: &Pending, reason: &str) {
    alive.store(false, Ordering::SeqCst);
    for (_, waiter) in pending.lock().unwrap().drain() {
        let _ = waiter.send(Err(anyhow!("{reason}")));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rex::test_support::{accept_ws, bind_tcp, handshake_control};
    use serde_json::json;

    #[tokio::test]
    async fn connects_calls_methods_and_receives_events() {
        let (listener, server) = bind_tcp().await;

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_ws(stream).await;
            let hello = handshake_control(&mut ws, Some("next-tok")).await.unwrap();
            assert_eq!(hello["reconnect_token"], "prev-tok");

            ws.send(Message::text(
                json!({
                    "type": "event",
                    "seq": 1,
                    "payload": {
                        "type": "session_destroyed",
                        "payload": {"session_id": "session:1"}
                    }
                })
                .to_string(),
            ))
            .await
            .unwrap();

            ws.send(Message::Ping(b"keepalive".to_vec().into()))
                .await
                .unwrap();
            let mut saw_pong = false;
            let req_text = loop {
                match ws.next().await {
                    Some(Ok(Message::Pong(data))) => {
                        if data.as_ref() == b"keepalive" {
                            saw_pong = true;
                        }
                    }
                    Some(Ok(Message::Text(text))) => break text,
                    other => panic!("unexpected frame: {other:?}"),
                }
            };
            assert!(saw_pong);
            let req: Value = serde_json::from_str(&req_text).unwrap();
            assert_eq!(req["method"], "server.version");
            ws.send(Message::text(
                json!({
                    "type": "response",
                    "id": req["id"],
                    "seq": 1,
                    "payload": {"version": "1.0"}
                })
                .to_string(),
            ))
            .await
            .unwrap();
        });

        let (mut ctrl, mut events) = Control::connect(&server, Some("prev-tok")).await.unwrap();
        assert_eq!(ctrl.reconnect_token.as_deref(), Some("next-tok"));

        let (name, _payload) = events.recv().await.unwrap();
        assert_eq!(name, "session_destroyed");

        let reply = ctrl.call("server.version", Value::Null).await.unwrap();
        assert_eq!(reply["version"], "1.0");
    }

    #[tokio::test]
    async fn connect_once_connects_and_rejects_unreachable_without_retrying() {
        let (listener, server) = bind_tcp().await;

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_ws(stream).await;
            handshake_control(&mut ws, None).await.unwrap();
            // Keep socket open until client drops.
            let _ = ws.next().await;
        });

        let (ctrl, _events) = Control::connect_once(&server, None, Duration::from_secs(1))
            .await
            .unwrap();
        drop(ctrl);

        let (dead, dead_addr) = bind_tcp().await;
        drop(dead);
        assert!(
            Control::connect_once(&dead_addr, None, Duration::from_millis(200))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn call_with_timeout_fails_with_call_timeout_when_server_stays_silent() {
        let (listener, server) = bind_tcp().await;

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_ws(stream).await;
            handshake_control(&mut ws, None).await.unwrap();
            // Read request and intentionally never reply.
            let _ = ws.next().await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let (mut ctrl, _events) = Control::connect(&server, None).await.unwrap();
        let err = ctrl
            .call_with_timeout("server.version", Value::Null, Duration::from_millis(40))
            .await
            .unwrap_err();
        assert!(err.downcast_ref::<CallTimeout>().is_some());
        assert!(ctrl.pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn marks_control_lost_before_failing_pending_calls_on_close() {
        let (listener, server) = bind_tcp().await;

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_ws(stream).await;
            handshake_control(&mut ws, None).await.unwrap();
            // Read request and immediately drop the connection without replying.
            let _ = ws.next().await;
            let _ = ws.close(None).await;
        });

        let (mut ctrl, _events) = Control::connect(&server, None).await.unwrap();
        let err = ctrl.call("server.version", Value::Null).await.unwrap_err();
        assert!(
            ctrl.is_lost(),
            "expected is_lost() to be true on error: {err:#}"
        );
    }

    #[tokio::test]
    async fn connect_accepts_revision_8_and_exposes_client_id_and_revision() {
        let (listener, server) = bind_tcp().await;

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_ws(stream).await;
            let Some(Ok(Message::Text(hello_text))) = ws.next().await else {
                panic!("expected hello");
            };
            let hello: Value = serde_json::from_str(&hello_text).unwrap();
            assert_eq!(hello["api_revision"], proto::API_REVISION);
            assert_eq!(hello["api_min_revision"], proto::API_MIN_REVISION);

            ws.send(Message::text(
                json!({
                    "type": "welcome",
                    "api_revision": 8,
                    "client": {
                        "id": "client:old",
                        "reconnect_token": "tok-old"
                    }
                })
                .to_string(),
            ))
            .await
            .unwrap();
            let _ = ws.next().await;
        });

        let (ctrl, _events) = Control::connect(&server, None).await.unwrap();
        assert_eq!(ctrl.api_revision(), 8);
        assert_eq!(ctrl.client_id(), Some("client:old"));
        assert_eq!(ctrl.reconnect_token.as_deref(), Some("tok-old"));
    }

    #[tokio::test]
    async fn connect_rejects_revision_below_minimum() {
        let (listener, server) = bind_tcp().await;

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_ws(stream).await;
            let _ = ws.next().await;
            ws.send(Message::text(
                json!({
                    "type": "welcome",
                    "api_revision": 7
                })
                .to_string(),
            ))
            .await
            .unwrap();
        });

        let err = Control::connect_once(&server, None, Duration::from_secs(1))
            .await
            .err()
            .unwrap();
        assert!(err.to_string().contains("API revision 7"));
    }
}
