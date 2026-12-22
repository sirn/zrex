use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::{Bytes, Message};

use super::{ServerAddress, Socket, data};

pub const SUBPROTOCOL: &str = "rex.data.bytes.v1";
pub const MAX_FRAME_BYTES: usize = 65_536;

const RELAY_BUF_BYTES: usize = 32 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BytesClose {
    Canceled(String),
    Failed(String),
}

impl fmt::Display for BytesClose {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Canceled(reason) if reason.is_empty() => {
                write!(f, "the remote peer canceled the byte stream")
            }
            Self::Canceled(reason) => {
                write!(f, "the remote peer canceled the byte stream: {reason}")
            }
            Self::Failed(reason) => write!(f, "{reason}"),
        }
    }
}

impl std::error::Error for BytesClose {}

pub struct BytesStream {
    ws: Socket,
}

impl BytesStream {
    pub async fn open(server: &ServerAddress, ticket: &str) -> Result<Self> {
        let hello = data::hello_frame(ticket)?;
        let (ws, _, _) = data::open_data_socket(server, SUBPROTOCOL, hello).await?;
        Ok(Self { ws })
    }

    pub fn split(self) -> (BytesReader, BytesWriter) {
        let (sink, stream) = self.ws.split();
        let sink = Arc::new(Mutex::new(sink));
        let pong_pending = Arc::new(AtomicBool::new(false));
        (
            BytesReader {
                stream,
                sink: Arc::clone(&sink),
                pong_pending: Arc::clone(&pong_pending),
                eof_received: false,
            },
            BytesWriter { sink, pong_pending },
        )
    }
}

pub struct BytesReader {
    stream: SplitStream<Socket>,
    sink: Arc<Mutex<SplitSink<Socket, Message>>>,
    pong_pending: Arc<AtomicBool>,
    eof_received: bool,
}

impl BytesReader {
    pub async fn read_chunk(&mut self) -> Result<Option<Bytes>> {
        loop {
            match self.stream.next().await {
                Some(Ok(Message::Binary(bytes))) => {
                    if bytes.is_empty() {
                        self.eof_received = true;
                        return Ok(None);
                    }
                    return Ok(Some(bytes));
                }
                Some(Ok(Message::Ping(_))) => {
                    // Tungstenite queues the matching Pong frame automatically;
                    // flush when the writer is idle, otherwise mark it pending so
                    // the writer flushes before dropping the sink lock.
                    self.pong_pending.store(true, Ordering::Release);
                    if let Ok(mut sink) = self.sink.try_lock() {
                        self.pong_pending.store(false, Ordering::Release);
                        if let Err(err) = sink.flush().await {
                            return Err(BytesClose::Failed(err.to_string()).into());
                        }
                    }
                }
                Some(Ok(Message::Close(frame))) => {
                    let code = frame.as_ref().map(|f| u16::from(f.code));
                    let reason = frame
                        .as_ref()
                        .map(|f| f.reason.to_string())
                        .unwrap_or_default();
                    return match code {
                        Some(1000) if self.eof_received => Ok(None),
                        Some(1000) => Err(BytesClose::Failed(
                            "the remote peer closed the byte stream before EOF".to_owned(),
                        )
                        .into()),
                        Some(1001) => Err(BytesClose::Canceled(reason).into()),
                        Some(code) => {
                            let detail = if reason.is_empty() {
                                format!("the remote peer closed the byte stream ({code})")
                            } else {
                                format!("the remote peer closed the byte stream ({code}: {reason})")
                            };
                            Err(BytesClose::Failed(detail).into())
                        }
                        None => Err(BytesClose::Failed(
                            "the remote peer closed the byte stream without a status code"
                                .to_owned(),
                        )
                        .into()),
                    };
                }
                Some(Ok(_)) => continue,
                Some(Err(err)) => return Err(BytesClose::Failed(err.to_string()).into()),
                None => {
                    if self.eof_received {
                        return Ok(None);
                    }
                    return Err(
                        BytesClose::Failed("the byte stream ended before EOF".to_owned()).into(),
                    );
                }
            }
        }
    }
}

pub struct BytesWriter {
    sink: Arc<Mutex<SplitSink<Socket, Message>>>,
    pong_pending: Arc<AtomicBool>,
}

async fn flush_pending_pong(
    sink: &mut SplitSink<Socket, Message>,
    pong_pending: &AtomicBool,
) -> Result<()> {
    while pong_pending.swap(false, Ordering::AcqRel) {
        sink.flush().await?;
    }
    Ok(())
}

impl BytesWriter {
    pub async fn write_chunk(&mut self, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let mut sink = self.sink.lock().await;
        for chunk in data.chunks(MAX_FRAME_BYTES) {
            sink.send(Message::Binary(chunk.to_vec().into())).await?;
        }
        flush_pending_pong(&mut sink, &self.pong_pending).await?;
        Ok(())
    }

    pub async fn send_eof(&mut self) -> Result<()> {
        let mut sink = self.sink.lock().await;
        sink.send(Message::Binary(Vec::new().into())).await?;
        flush_pending_pong(&mut sink, &self.pong_pending).await?;
        Ok(())
    }

    pub async fn close_clean(self) -> Result<()> {
        let mut sink = self.sink.lock().await;
        sink.send(Message::Close(Some(CloseFrame {
            code: CloseCode::Normal,
            reason: "".into(),
        })))
        .await?;
        sink.flush().await?;
        Ok(())
    }

    pub async fn close_canceled(self, reason: &str) -> Result<()> {
        let mut sink = self.sink.lock().await;
        sink.send(Message::Close(Some(CloseFrame {
            code: CloseCode::Away,
            reason: reason.into(),
        })))
        .await?;
        sink.flush().await?;
        Ok(())
    }
}

pub async fn relay_io<IO>(stream: BytesStream, io: IO) -> Result<()>
where
    IO: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut local_read, mut local_write) = tokio::io::split(io);
    let (mut ws_read, mut ws_write) = stream.split();
    let (local_done_tx, mut local_done_rx) = tokio::sync::oneshot::channel::<()>();

    let local_to_ws = async {
        let mut buf = vec![0u8; RELAY_BUF_BYTES];
        loop {
            let n = local_read.read(&mut buf).await?;
            if n == 0 {
                ws_write.send_eof().await?;
                let _ = local_done_tx.send(());
                return Ok::<(), anyhow::Error>(());
            }
            ws_write.write_chunk(&buf[..n]).await?;
        }
    };

    let ws_to_local = async {
        while let Some(chunk) = ws_read.read_chunk().await? {
            local_write.write_all(&chunk).await?;
        }
        local_write.shutdown().await?;
        // Keep polling control frames (Ping/Close) while the local upload side finishes.
        loop {
            tokio::select! {
                _ = &mut local_done_rx => break,
                res = ws_read.read_chunk() => {
                    match res? {
                        Some(_) => {}
                        None => {
                            let _ = local_done_rx.await;
                            break;
                        }
                    }
                }
            }
        }
        Ok::<(), anyhow::Error>(())
    };

    tokio::try_join!(local_to_ws, ws_to_local)?;
    ws_write.close_clean().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use tokio::net::{TcpListener, TcpStream};

    use super::*;
    use crate::rex::random_conn_ref;
    use crate::rex::test_support::{accept_ws_with, bind_tcp};

    fn test_ticket() -> String {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([0x42u8; 16])
    }

    fn welcome_frame(token: [u8; 16], nonce: u64) -> Vec<u8> {
        let mut welcome = Vec::with_capacity(32);
        welcome.push(0x81);
        welcome.extend_from_slice(&token);
        welcome.extend_from_slice(&[0u8; 7]);
        welcome.extend_from_slice(&nonce.to_le_bytes());
        welcome
    }

    #[tokio::test]
    async fn bytes_stream_handshake_and_bidirectional_half_close() {
        let (listener, server) = bind_tcp().await;

        let server_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_ws_with(stream, |req| {
                assert_eq!(req.uri().path(), "/api/data");
                assert_eq!(
                    req.headers().get("Sec-WebSocket-Protocol").unwrap(),
                    SUBPROTOCOL
                );
            })
            .await;

            let Some(Ok(Message::Binary(hello))) = ws.next().await else {
                panic!("expected binary hello");
            };
            assert_eq!(hello.len(), 17);
            assert_eq!(hello[0], 0x01);
            assert_eq!(&hello[1..17], &[0x42u8; 16]);

            ws.send(Message::Binary(welcome_frame([9u8; 16], 77).into()))
                .await
                .unwrap();

            // Send a Ping before data to verify Pong handling.
            ws.send(Message::Ping(b"ping".to_vec().into()))
                .await
                .unwrap();
            ws.send(Message::Binary(b"from-server".to_vec().into()))
                .await
                .unwrap();

            // Receive client payload and EOF (skipping any Pong frame).
            let mut received = Vec::new();
            let mut saw_pong = false;
            loop {
                match ws.next().await.unwrap().unwrap() {
                    Message::Pong(p) => {
                        assert_eq!(p.as_ref(), b"ping");
                        saw_pong = true;
                    }
                    Message::Binary(b) if b.is_empty() => break,
                    Message::Binary(b) => received.extend_from_slice(&b),
                    other => panic!("unexpected frame: {other:?}"),
                }
            }
            assert!(saw_pong);
            assert_eq!(received, b"from-client");

            // Send server EOF and expect clean Close(1000, "").
            ws.send(Message::Binary(Vec::new().into())).await.unwrap();
            let Some(Ok(Message::Close(Some(frame)))) = ws.next().await else {
                panic!("expected clean close frame");
            };
            assert_eq!(frame.code, CloseCode::Normal);
            assert_eq!(frame.reason.as_str(), "");
        });

        let stream = BytesStream::open(&server, &test_ticket()).await.unwrap();

        let (mut reader, mut writer) = stream.split();
        assert_eq!(
            reader.read_chunk().await.unwrap().as_deref(),
            Some(b"from-server".as_slice())
        );

        writer.write_chunk(b"from-client").await.unwrap();
        writer.send_eof().await.unwrap();

        assert_eq!(reader.read_chunk().await.unwrap(), None);
        writer.close_clean().await.unwrap();
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn bytes_stream_reject_returns_error() {
        let (listener, server) = bind_tcp().await;

        let server_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_ws_with(stream, |_| {}).await;
            let _ = ws.next().await;
            ws.send(Message::Binary(vec![0x82, 0x07].into()))
                .await
                .unwrap();
        });

        let err = BytesStream::open(&server, &test_ticket())
            .await
            .err()
            .expect("expected reject error");
        assert!(err.to_string().contains("0x07"), "unexpected error: {err}");
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn relay_io_propagates_half_close_and_aborts_on_remote_cancel() {
        // Case A: local peer sends "hello", shuts down write half, receives "ECHO:hello" + EOF.
        let (ws_listener, server) = bind_tcp().await;
        let ws_task = tokio::spawn(async move {
            let (stream, _) = ws_listener.accept().await.unwrap();
            let mut ws = accept_ws_with(stream, |_| {}).await;
            let _ = ws.next().await; // HELLO
            ws.send(Message::Binary(welcome_frame([1u8; 16], 1).into()))
                .await
                .unwrap();

            let mut client_data = Vec::new();
            loop {
                match ws.next().await.unwrap().unwrap() {
                    Message::Binary(b) if b.is_empty() => break,
                    Message::Binary(b) => client_data.extend_from_slice(&b),
                    other => panic!("unexpected frame: {other:?}"),
                }
            }
            assert_eq!(client_data, b"hello");

            let mut reply = b"ECHO:".to_vec();
            reply.extend_from_slice(&client_data);
            ws.send(Message::Binary(reply.into())).await.unwrap();
            ws.send(Message::Binary(Vec::new().into())).await.unwrap();

            let Some(Ok(Message::Close(Some(frame)))) = ws.next().await else {
                panic!("expected clean close frame");
            };
            assert_eq!(frame.code, CloseCode::Normal);
        });

        let local_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = local_listener.local_addr().unwrap();

        let peer_task = tokio::spawn(async move {
            let mut peer = TcpStream::connect(local_addr).await.unwrap();
            peer.write_all(b"hello").await.unwrap();
            peer.shutdown().await.unwrap();
            let mut buf = Vec::new();
            peer.read_to_end(&mut buf).await.unwrap();
            buf
        });

        let (local_io, _) = local_listener.accept().await.unwrap();
        let bytes_stream = BytesStream::open(&server, &test_ticket()).await.unwrap();
        relay_io(bytes_stream, local_io).await.unwrap();

        let echoed = peer_task.await.unwrap();
        assert_eq!(echoed, b"ECHO:hello");
        ws_task.await.unwrap();

        // Case B: remote sends Close(1001, "data provider canceled") without EOF.
        let (ws_listener2, server2) = bind_tcp().await;
        let ws_task2 = tokio::spawn(async move {
            let (stream, _) = ws_listener2.accept().await.unwrap();
            let mut ws = accept_ws_with(stream, |_| {}).await;
            let _ = ws.next().await; // HELLO
            ws.send(Message::Binary(welcome_frame([2u8; 16], 2).into()))
                .await
                .unwrap();
            ws.send(Message::Close(Some(CloseFrame {
                code: CloseCode::Away,
                reason: "data provider canceled".into(),
            })))
            .await
            .unwrap();
        });

        let local_listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr2 = local_listener2.local_addr().unwrap();
        let peer_task2 = tokio::spawn(async move {
            let mut peer = TcpStream::connect(local_addr2).await.unwrap();
            let mut buf = [0u8; 16];
            // Wait for relay_io to drop the socket immediately on remote cancel.
            let _ = peer.read(&mut buf).await;
        });

        let (local_io2, _) = local_listener2.accept().await.unwrap();
        let bytes_stream2 = BytesStream::open(&server2, &test_ticket()).await.unwrap();
        let err = relay_io(bytes_stream2, local_io2)
            .await
            .expect_err("expected remote cancel error");
        let closed = err
            .downcast_ref::<BytesClose>()
            .expect("expected BytesClose error");
        assert_eq!(
            closed,
            &BytesClose::Canceled("data provider canceled".to_owned())
        );

        peer_task2.await.unwrap();
        ws_task2.await.unwrap();
    }

    #[test]
    fn random_conn_ref_format() {
        let a = random_conn_ref();
        let b = random_conn_ref();
        assert!(a.starts_with("conn:"), "missing prefix: {a}");
        assert_eq!(a.len(), 31, "unexpected length: {a}");
        assert!(
            a[5..]
                .bytes()
                .all(|c| c.is_ascii_uppercase() || (b'2'..=b'7').contains(&c)),
            "invalid base32 chars: {a}"
        );
        assert_ne!(a, b);
    }

    #[tokio::test]
    async fn bytes_writer_flushes_pending_pong_arriving_under_lock() {
        let (listener, server) = bind_tcp().await;

        let server_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_ws_with(stream, |_| {}).await;
            let _ = ws.next().await; // HELLO
            ws.send(Message::Binary(welcome_frame([5u8; 16], 99).into()))
                .await
                .unwrap();
            ws.send(Message::Ping(b"race".to_vec().into()))
                .await
                .unwrap();
            ws.send(Message::Binary(b"ok".to_vec().into()))
                .await
                .unwrap();

            let mut saw_pong = false;
            let mut saw_data = false;
            while !(saw_pong && saw_data) {
                match tokio::time::timeout(std::time::Duration::from_secs(2), ws.next())
                    .await
                    .expect("expected pong and data promptly")
                    .unwrap()
                    .unwrap()
                {
                    Message::Pong(p) => {
                        assert_eq!(p.as_ref(), b"race");
                        saw_pong = true;
                    }
                    Message::Binary(b) if b.as_ref() == b"hi" => saw_data = true,
                    other => panic!("unexpected frame: {other:?}"),
                }
            }
        });

        let stream = BytesStream::open(&server, &test_ticket()).await.unwrap();
        let (mut reader, mut writer) = stream.split();

        // Hold the sink mutex so BytesReader cannot flush the Pong itself.
        let held = Arc::clone(&writer.sink);
        let guard = held.lock().await;
        let chunk = reader.read_chunk().await.unwrap().unwrap();
        assert_eq!(chunk.as_ref(), b"ok");
        assert!(reader.pong_pending.load(Ordering::Acquire));
        drop(guard);

        writer.write_chunk(b"hi").await.unwrap();
        server_task.await.unwrap();
    }
}
