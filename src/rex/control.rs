use std::collections::HashMap;
use std::fmt;
use std::os::unix::fs::FileTypeExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::{Bytes, Message};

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

const CONTROL_OUT_CAPACITY: usize = 2048;
const CONTROL_EVENTS_CAPACITY: usize = 1024;
const CONTROL_FLUSH_BATCH: usize = 64;

#[derive(Debug)]
pub struct CallTimeout(pub String);

impl fmt::Display for CallTimeout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CallTimeout {}

#[derive(Debug)]
pub struct UnsupportedRevision {
    pub server: u64,
    pub min: u64,
}

impl fmt::Display for UnsupportedRevision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the server speaks API revision {}, and zrex needs at least {}",
            self.server, self.min
        )
    }
}

impl std::error::Error for UnsupportedRevision {}

#[derive(Debug)]
pub struct HandshakeRejected(pub String);

impl fmt::Display for HandshakeRejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HandshakeRejected {}

struct PendingState {
    closed: Option<String>,
    waiters: HashMap<String, oneshot::Sender<Result<Value>>>,
}

type Pending = Arc<Mutex<PendingState>>;

fn new_pending() -> Pending {
    Arc::new(Mutex::new(PendingState {
        closed: None,
        waiters: HashMap::new(),
    }))
}

pub struct Control {
    out: mpsc::Sender<Message>,
    pending: Pending,
    reader: JoinHandle<()>,
    writer: JoinHandle<()>,
    next_id: u64,
    pub reconnect_token: Option<String>,
    client_id: Option<String>,
    #[allow(dead_code)]
    api_revision: u64,
}

pub type Events = mpsc::Receiver<(String, Value)>;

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
            pending: new_pending(),
        }
    }

    pub async fn wait_pending(&mut self) -> Result<Value> {
        let rx = self.rx.as_mut().expect("PendingCall already completed");
        let received = rx.await;
        self.id = None;
        received.map_err(|_| anyhow!("the control connection ended during {}", self.method))?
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
                    self.pending.lock().unwrap().waiters.remove(&id);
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
                    self.pending.lock().unwrap().waiters.remove(&id);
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
            self.pending.lock().unwrap().waiters.remove(&id);
        }
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        self.reader.abort();
        self.writer.abort();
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
            return Err(HandshakeRejected(
                "the server closed the connection before the welcome".to_owned(),
            )
            .into());
        };
        let text = match message {
            Message::Text(text) => text,
            other => {
                return Err(HandshakeRejected(format!(
                    "the server sent {other:?} instead of a welcome"
                ))
                .into());
            }
        };
        let Incoming::Welcome(welcome) = serde_json::from_str::<Incoming>(&text)? else {
            return Err(HandshakeRejected(
                "the server's first message was not a welcome".to_owned(),
            )
            .into());
        };
        let revision = welcome.api_revision.unwrap_or(0);
        if revision < proto::API_MIN_REVISION {
            return Err(UnsupportedRevision {
                server: revision,
                min: proto::API_MIN_REVISION,
            }
            .into());
        }
        let client_id = welcome.client.as_ref().and_then(|client| client.id.clone());
        let reconnect_token = welcome
            .client
            .as_ref()
            .map(|client| client.reconnect_token.clone())
            .filter(|token| !token.is_empty());

        let (mut sink, mut stream) = socket.split();
        let pending = new_pending();
        let (out_tx, mut out_rx) = mpsc::channel::<Message>(CONTROL_OUT_CAPACITY);
        let (events_tx, events_rx) = mpsc::channel(CONTROL_EVENTS_CAPACITY);
        let pong_slot: Arc<Mutex<Option<Bytes>>> = Arc::new(Mutex::new(None));
        let pong_notify = Arc::new(Notify::new());

        let writer_pending = Arc::clone(&pending);
        let writer_pong_slot = Arc::clone(&pong_slot);
        let writer_pong_notify = Arc::clone(&pong_notify);
        let writer = tokio::spawn(async move {
            loop {
                let first = tokio::select! {
                    maybe_msg = out_rx.recv() => {
                        match maybe_msg {
                            Some(msg) => Some(msg),
                            None => {
                                if let Some(data) = writer_pong_slot.lock().unwrap().take() {
                                    Some(Message::Pong(data))
                                } else {
                                    break;
                                }
                            }
                        }
                    }
                    () = writer_pong_notify.notified() => {
                        writer_pong_slot.lock().unwrap().take().map(Message::Pong)
                    }
                };
                let Some(first) = first else {
                    continue;
                };
                if !feed_with_timeout(&mut sink, first).await {
                    mark_dead_and_fail(&writer_pending, "the control connection closed");
                    break;
                }
                let mut batched = 1usize;
                let maybe_pong = writer_pong_slot.lock().unwrap().take();
                if let Some(pong) = maybe_pong {
                    if !feed_with_timeout(&mut sink, Message::Pong(pong)).await {
                        mark_dead_and_fail(&writer_pending, "the control connection closed");
                        break;
                    }
                    batched += 1;
                }
                while batched < CONTROL_FLUSH_BATCH {
                    match out_rx.try_recv() {
                        Ok(next) => {
                            if !feed_with_timeout(&mut sink, next).await {
                                mark_dead_and_fail(
                                    &writer_pending,
                                    "the control connection closed",
                                );
                                return;
                            }
                            batched += 1;
                        }
                        Err(_) => break,
                    }
                }
                if !flush_with_timeout(&mut sink).await {
                    mark_dead_and_fail(&writer_pending, "the control connection closed");
                    break;
                }
            }
        });

        let reader_pending = Arc::clone(&pending);
        let reader_pong_slot = Arc::clone(&pong_slot);
        let reader_pong_notify = Arc::clone(&pong_notify);
        let reader = tokio::spawn(async move {
            let _mark = MarkDead(Arc::clone(&reader_pending));
            while let Some(message) = stream.next().await {
                let message = match message {
                    Ok(message) => message,
                    Err(error) => {
                        mark_dead_and_fail(&reader_pending, &error.to_string());
                        break;
                    }
                };
                let parsed = match message {
                    Message::Text(text) => serde_json::from_str::<Incoming>(&text).ok(),
                    Message::Binary(bytes) => serde_json::from_slice::<Incoming>(&bytes).ok(),
                    Message::Ping(data) => {
                        *reader_pong_slot.lock().unwrap() = Some(data);
                        reader_pong_notify.notify_one();
                        None
                    }
                    Message::Close(_) => {
                        mark_dead_and_fail(&reader_pending, "the server closed the connection");
                        break;
                    }
                    _ => None,
                };
                match parsed {
                    Some(Incoming::Response {
                        id, payload, error, ..
                    }) => {
                        let waiter = reader_pending.lock().unwrap().waiters.remove(&id);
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
                            // Never block the reader task on an unread event channel.
                            let _ = events_tx.try_send(event);
                        }
                    }
                    Some(Incoming::Welcome(_)) | Some(Incoming::Unknown) | None => {}
                }
            }
            mark_dead_and_fail(&reader_pending, "the control connection ended");
        });

        Ok((
            Self {
                out: out_tx,
                pending,
                reader,
                writer,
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
        self.start_call_guarded(method, payload)?
            .wait(timeout)
            .await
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
        let next_id = self.next_id + 1;
        let id = next_id.to_string();
        let message = serde_json::to_string(&proto::request(&id, method, payload))?;
        let (tx, rx) = oneshot::channel();
        let mut state = self.pending.lock().unwrap();
        if let Some(reason) = &state.closed {
            bail!("{reason}");
        }
        match self.out.try_send(Message::text(message)) {
            Ok(()) => {
                self.next_id = next_id;
                state.waiters.insert(id.clone(), tx);
                Ok((id, rx))
            }
            Err(TrySendError::Closed(_)) => {
                state
                    .closed
                    .get_or_insert_with(|| "the control connection is closed".to_owned());
                bail!("the control connection is closed");
            }
            Err(TrySendError::Full(_)) => {
                bail!("the control send queue is full");
            }
        }
    }

    /// Fire-and-forget send, for methods whose answer nobody reads, such as
    /// `block.event` and `client.reply`. Block methods like
    /// `com.superlogical.terminal.write` run concurrently on the server and must
    /// use `start_write` instead so writes stay ordered.
    pub fn post(&mut self, method: &str, payload: Value) -> Result<()> {
        let next_id = self.next_id + 1;
        let id = next_id.to_string();
        let message = serde_json::to_string(&proto::request(&id, method, payload))?;
        let mut state = self.pending.lock().unwrap();
        if let Some(reason) = &state.closed {
            bail!("{reason}");
        }
        match self.out.try_send(Message::text(message)) {
            Ok(()) => {
                self.next_id = next_id;
                Ok(())
            }
            Err(TrySendError::Closed(_)) => {
                state
                    .closed
                    .get_or_insert_with(|| "the control connection is closed".to_owned());
                bail!("the control connection is closed");
            }
            Err(TrySendError::Full(_)) => {
                bail!("the control send queue is full");
            }
        }
    }

    /// Starts a `com.superlogical.terminal.write` call and returns its guarded
    /// reply handle. Rex runs block methods concurrently, so callers must wait
    /// for this reply before sending the next write to preserve input ordering.
    pub fn start_write(&mut self, block: BlockRef<'_>, data: &str) -> Result<PendingCall> {
        self.start_call_guarded(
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
        self.pending.lock().unwrap().closed.is_some()
    }

    pub fn client_id(&self) -> Option<&str> {
        self.client_id.as_deref()
    }

    #[cfg(test)]
    pub fn api_revision(&self) -> u64 {
        self.api_revision
    }
}

async fn feed_with_timeout(
    sink: &mut futures_util::stream::SplitSink<Socket, Message>,
    message: Message,
) -> bool {
    matches!(
        tokio::time::timeout(CALL_TIME, sink.feed(message)).await,
        Ok(Ok(()))
    )
}

async fn flush_with_timeout(sink: &mut futures_util::stream::SplitSink<Socket, Message>) -> bool {
    matches!(
        tokio::time::timeout(CALL_TIME, sink.flush()).await,
        Ok(Ok(()))
    )
}

/// Marks the connection dead when the reader task stops, so that calls fail
/// instead of waiting for a response that cannot come.
struct MarkDead(Pending);

impl Drop for MarkDead {
    fn drop(&mut self) {
        mark_dead_and_fail(&self.0, "the control connection ended");
    }
}

fn mark_dead_and_fail(pending: &Pending, reason: &str) {
    let waiters: Vec<_> = {
        let mut state = pending.lock().unwrap();
        state.closed.get_or_insert_with(|| reason.to_owned());
        state.waiters.drain().collect()
    };
    for (_, waiter) in waiters {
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
        assert!(ctrl.pending.lock().unwrap().waiters.is_empty());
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
        assert!(err.downcast_ref::<UnsupportedRevision>().is_some());
        assert!(err.to_string().contains("API revision 7"));
    }

    #[tokio::test]
    async fn dropping_pending_call_removes_waiter_and_closed_call_fails_cleanly() {
        let (listener, server) = bind_tcp().await;
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_ws(stream).await;
            handshake_control(&mut ws, None).await.unwrap();
            let _ = ws.next().await;
            tokio::time::sleep(Duration::from_secs(2)).await;
        });

        let (mut ctrl, _events) = Control::connect(&server, None).await.unwrap();
        let pending = ctrl
            .start_call_guarded("server.version", Value::Null)
            .unwrap();
        assert_eq!(ctrl.pending.lock().unwrap().waiters.len(), 1);
        drop(pending);
        assert!(ctrl.pending.lock().unwrap().waiters.is_empty());

        mark_dead_and_fail(&ctrl.pending, "connection lost");
        let err = ctrl
            .start_call_guarded("server.version", Value::Null)
            .err()
            .expect("expected closed error");
        assert!(err.to_string().contains("connection lost"));
        assert!(ctrl.pending.lock().unwrap().waiters.is_empty());
    }
}
