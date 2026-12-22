use anyhow::{Result, anyhow, bail};
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::{Bytes, Message};

use super::{CONNECT_TIME, ServerAddress, Socket, frame};

pub const SUBPROTOCOL: &str = "rex.data.terminal.v1";

const HELLO: u8 = 0x01;
const RESUME: u8 = 0x02;
const WELCOME: u8 = 0x81;
const REJECT: u8 = 0x82;
const DATA_QUEUE_CAPACITY: usize = 64;

#[derive(Debug)]
pub struct StreamClosed {
    pub code: Option<u16>,
    pub reason: String,
}

impl StreamClosed {
    /// Status 4000 means the block closed on the server, so reconnecting cannot
    /// bring it back.
    pub fn is_block_closed(&self) -> bool {
        self.code == Some(4000) || self.reason.trim() == "block closed"
    }
}

impl std::fmt::Display for StreamClosed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.code {
            Some(code) => write!(f, "the stream closed ({code}: {})", self.reason),
            None => write!(f, "the stream closed"),
        }
    }
}

impl std::error::Error for StreamClosed {}

pub struct Data {
    chunks: mpsc::Receiver<Result<Bytes>>,
    reader: JoinHandle<()>,
    pub nonce: u64,
    pub token: [u8; 16],
    pub received: u64,
}

impl Drop for Data {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

impl Data {
    pub async fn open(server: &ServerAddress, ticket: &str) -> Result<Self> {
        Self::connect(server, hello_frame(ticket)?, 0).await
    }

    pub async fn resume(server: &ServerAddress, token: [u8; 16], received: u64) -> Result<Self> {
        Self::connect(server, encode_resume(token, received), received).await
    }

    async fn connect(
        server: &ServerAddress,
        handshake: Vec<u8>,
        initial_received: u64,
    ) -> Result<Self> {
        let (mut ws, token, nonce) = open_data_socket(server, SUBPROTOCOL, handshake).await?;

        let (chunks_tx, chunks_rx) = mpsc::channel(DATA_QUEUE_CAPACITY);
        let reader = tokio::spawn(async move {
            loop {
                match ws.next().await {
                    Some(Ok(Message::Binary(bytes))) => {
                        if chunks_tx.send(Ok(bytes)).await.is_err() {
                            return;
                        }
                    }
                    Some(Ok(Message::Close(frame))) => {
                        let closed = StreamClosed {
                            code: frame.as_ref().map(|frame| u16::from(frame.code)),
                            reason: frame
                                .as_ref()
                                .map(|frame| frame.reason.to_string())
                                .unwrap_or_default(),
                        };
                        let _ = chunks_tx.send(Err(closed.into())).await;
                        return;
                    }
                    Some(Ok(Message::Ping(_))) => {
                        match tokio::time::timeout(CONNECT_TIME, ws.flush()).await {
                            Ok(Ok(())) => {}
                            Ok(Err(error)) => {
                                let _ = chunks_tx.send(Err(error.into())).await;
                                return;
                            }
                            Err(_) => {
                                let _ = chunks_tx
                                    .send(Err(anyhow!("timed out flushing data pong")))
                                    .await;
                                return;
                            }
                        }
                    }
                    Some(Ok(_)) => continue,
                    Some(Err(error)) => {
                        let _ = chunks_tx.send(Err(error.into())).await;
                        return;
                    }
                    None => {
                        let _ = chunks_tx
                            .send(Err(anyhow!("the data connection ended")))
                            .await;
                        return;
                    }
                }
            }
        });

        Ok(Self {
            chunks: chunks_rx,
            reader,
            nonce,
            token,
            received: initial_received,
        })
    }

    pub async fn next_chunk(&mut self) -> Option<Result<Bytes>> {
        let chunk = self.chunks.recv().await?;
        Some(self.record_chunk(chunk))
    }

    pub fn try_next_chunk(&mut self) -> Option<Result<Bytes>> {
        let chunk = self.chunks.try_recv().ok()?;
        Some(self.record_chunk(chunk))
    }

    fn record_chunk(&mut self, chunk: Result<Bytes>) -> Result<Bytes> {
        match chunk {
            Ok(bytes) => {
                self.received += bytes.len() as u64;
                Ok(bytes)
            }
            Err(error) => Err(error),
        }
    }
}

pub(crate) async fn open_data_socket(
    server: &ServerAddress,
    subprotocol: &'static str,
    handshake: Vec<u8>,
) -> Result<(Socket, [u8; 16], u64)> {
    let mut ws = server.open("/api/data", subprotocol).await?;
    tokio::time::timeout(CONNECT_TIME, ws.send(Message::Binary(handshake.into())))
        .await
        .map_err(|_| {
            anyhow!(
                "the server took no data hello within {}s",
                CONNECT_TIME.as_secs()
            )
        })??;

    let Some(message) = frame(&mut ws, "a data handshake").await? else {
        bail!("the server closed the data connection during the handshake");
    };
    let bytes = match message {
        Message::Binary(bytes) => bytes,
        other => bail!("the server sent {other:?} during the data handshake"),
    };
    let (token, nonce) = parse_welcome(&bytes)?;
    Ok((ws, token, nonce))
}

pub(crate) fn hello_frame(ticket: &str) -> Result<Vec<u8>> {
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(ticket)?;
    if raw.len() != 16 {
        bail!("the data ticket is {} bytes, not 16", raw.len());
    }
    let mut hello = Vec::with_capacity(17);
    hello.push(HELLO);
    hello.extend_from_slice(&raw);
    Ok(hello)
}

fn encode_resume(token: [u8; 16], received: u64) -> Vec<u8> {
    let mut message = Vec::with_capacity(25);
    message.push(RESUME);
    message.extend_from_slice(&token);
    message.extend_from_slice(&received.to_le_bytes());
    message
}

pub(crate) fn parse_welcome(bytes: &[u8]) -> Result<([u8; 16], u64)> {
    match bytes.first().copied() {
        Some(WELCOME) if bytes.len() >= 32 => {
            let mut token = [0u8; 16];
            token.copy_from_slice(&bytes[1..17]);
            // 0x81, the token, three zero bytes, the expiry in ms, then
            // the channel nonce.
            let nonce = u64::from_le_bytes(bytes[24..32].try_into().unwrap());
            Ok((token, nonce))
        }
        Some(REJECT) => {
            let reason = bytes.get(1).copied().unwrap_or(0);
            bail!("the server rejected the data connection: {reason:#04x}")
        }
        _ => bail!("the server sent an unknown data handshake"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rex::test_support::{accept_ws, bind_tcp};
    use tokio_tungstenite::tungstenite::protocol::CloseFrame;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

    #[tokio::test]
    async fn opens_and_resumes_data_stream() {
        let (listener, server) = bind_tcp().await;

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_ws(stream).await;
            let Some(Ok(Message::Binary(hello))) = ws.next().await else {
                panic!("expected binary hello");
            };
            assert_eq!(hello.len(), 17);
            assert_eq!(hello[0], HELLO);

            let mut welcome = vec![WELCOME];
            welcome.extend_from_slice(&[7u8; 16]);
            welcome.extend_from_slice(&[0u8; 7]);
            welcome.extend_from_slice(&12345u64.to_le_bytes());
            ws.send(Message::Binary(welcome.into())).await.unwrap();
            ws.send(Message::Binary(b"hello ".to_vec().into()))
                .await
                .unwrap();

            let (stream2, _) = listener.accept().await.unwrap();
            let mut ws2 = accept_ws(stream2).await;
            let Some(Ok(Message::Binary(resume))) = ws2.next().await else {
                panic!("expected binary resume");
            };
            assert_eq!(resume.len(), 25);
            assert_eq!(resume[0], RESUME);
            assert_eq!(&resume[1..17], &[7u8; 16]);
            assert_eq!(u64::from_le_bytes(resume[17..25].try_into().unwrap()), 6);

            let mut welcome2 = vec![WELCOME];
            welcome2.extend_from_slice(&[8u8; 16]);
            welcome2.extend_from_slice(&[0u8; 7]);
            welcome2.extend_from_slice(&12345u64.to_le_bytes());
            ws2.send(Message::Binary(welcome2.into())).await.unwrap();
            ws2.send(Message::Close(Some(CloseFrame {
                code: CloseCode::Library(4000),
                reason: "block closed".into(),
            })))
            .await
            .unwrap();
        });

        let ticket = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([1u8; 16]);
        let mut data = Data::open(&server, &ticket).await.unwrap();
        assert_eq!(data.nonce, 12345);
        assert_eq!(data.token, [7u8; 16]);

        let chunk = data.next_chunk().await.unwrap().unwrap();
        assert_eq!(chunk.as_ref(), b"hello ");
        assert_eq!(data.received, 6);

        let mut resumed = Data::resume(&server, data.token, data.received)
            .await
            .unwrap();
        assert_eq!(resumed.token, [8u8; 16]);
        let err = resumed.next_chunk().await.unwrap().unwrap_err();
        let closed = err.downcast_ref::<StreamClosed>().unwrap();
        assert_eq!(closed.code, Some(4000));
        assert_eq!(closed.reason, "block closed");
    }

    #[tokio::test]
    async fn second_resume_sends_cumulative_received_offset() {
        let (listener, server) = bind_tcp().await;

        let server_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_ws(stream).await;
            let _ = ws.next().await;
            let mut welcome = vec![WELCOME];
            welcome.extend_from_slice(&[7u8; 16]);
            welcome.extend_from_slice(&[0u8; 7]);
            welcome.extend_from_slice(&1u64.to_le_bytes());
            ws.send(Message::Binary(welcome.into())).await.unwrap();
            ws.send(Message::Binary(b"hello ".to_vec().into()))
                .await
                .unwrap();

            let (stream2, _) = listener.accept().await.unwrap();
            let mut ws2 = accept_ws(stream2).await;
            let Some(Ok(Message::Binary(resume1))) = ws2.next().await else {
                panic!("expected first resume");
            };
            assert_eq!(u64::from_le_bytes(resume1[17..25].try_into().unwrap()), 6);
            let mut welcome2 = vec![WELCOME];
            welcome2.extend_from_slice(&[8u8; 16]);
            welcome2.extend_from_slice(&[0u8; 7]);
            welcome2.extend_from_slice(&2u64.to_le_bytes());
            ws2.send(Message::Binary(welcome2.into())).await.unwrap();
            ws2.send(Message::Binary(b"world".to_vec().into()))
                .await
                .unwrap();

            let (stream3, _) = listener.accept().await.unwrap();
            let mut ws3 = accept_ws(stream3).await;
            let Some(Ok(Message::Binary(resume2))) = ws3.next().await else {
                panic!("expected second resume");
            };
            assert_eq!(u64::from_le_bytes(resume2[17..25].try_into().unwrap()), 11);
            let mut welcome3 = vec![WELCOME];
            welcome3.extend_from_slice(&[9u8; 16]);
            welcome3.extend_from_slice(&[0u8; 7]);
            welcome3.extend_from_slice(&3u64.to_le_bytes());
            ws3.send(Message::Binary(welcome3.into())).await.unwrap();
        });

        let ticket = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([1u8; 16]);
        let mut data = Data::open(&server, &ticket).await.unwrap();
        assert_eq!(
            data.next_chunk().await.unwrap().unwrap().as_ref(),
            b"hello "
        );
        assert_eq!(data.received, 6);

        let mut resumed1 = Data::resume(&server, data.token, data.received)
            .await
            .unwrap();
        assert_eq!(resumed1.received, 6);
        assert_eq!(
            resumed1.next_chunk().await.unwrap().unwrap().as_ref(),
            b"world"
        );
        assert_eq!(resumed1.received, 11);

        let resumed2 = Data::resume(&server, resumed1.token, resumed1.received)
            .await
            .unwrap();
        assert_eq!(resumed2.received, 11);
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn dropping_data_aborts_reader_and_closes_socket() {
        let (listener, server) = bind_tcp().await;
        let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_ws(stream).await;
            let _ = ws.next().await;
            let mut welcome = vec![WELCOME];
            welcome.extend_from_slice(&[3u8; 16]);
            welcome.extend_from_slice(&[0u8; 7]);
            welcome.extend_from_slice(&1u64.to_le_bytes());
            ws.send(Message::Binary(welcome.into())).await.unwrap();
            // Wait until client drops Data and aborts the reader task.
            let _ = ws.next().await;
            let _ = closed_tx.send(());
        });

        let ticket = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([2u8; 16]);
        let data = Data::open(&server, &ticket).await.unwrap();
        drop(data);
        tokio::time::timeout(std::time::Duration::from_secs(2), closed_rx)
            .await
            .expect("server should see socket close promptly")
            .unwrap();
    }
}
