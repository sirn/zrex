use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use futures_util::StreamExt;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

pub mod bytes;
pub mod control;
pub mod data;
pub mod proto;
pub mod stream;
#[cfg(test)]
pub(crate) mod test_support;
pub mod transport;

pub use transport::ServerAddress;

pub(crate) trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

pub(crate) type Socket = WebSocketStream<MaybeTlsStream<Box<dyn Stream>>>;

/// A network can drop packets without telling either end, so every handshake
/// step has a timeout.
pub const CONNECT_TIME: Duration = Duration::from_secs(10);

/// Local Unix socket and loopback probes should fail quickly so a wedged local
/// server never stalls startup.
pub const LOCAL_PROBE_TIME: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockRef<'a> {
    pub session_id: &'a str,
    pub block_id: &'a str,
}

impl<'a> BlockRef<'a> {
    pub fn new(session_id: &'a str, block_id: &'a str) -> Self {
        Self {
            session_id,
            block_id,
        }
    }
}

pub fn random_conn_ref() -> String {
    let bytes = random_bytes::<16>();
    let mut out = String::with_capacity(5 + 26);
    out.push_str("conn:");
    encode_base32_upper(&bytes, &mut out);
    out
}

fn encode_base32_upper(bytes: &[u8], out: &mut String) {
    const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut acc: u16 = 0;
    let mut bits: u8 = 0;
    for &byte in bytes {
        acc = (acc << 8) | u16::from(byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            let idx = ((acc >> bits) & 0x1f) as usize;
            out.push(ALPHABET[idx] as char);
        }
    }
    if bits > 0 {
        let idx = ((acc << (5 - bits)) & 0x1f) as usize;
        out.push(ALPHABET[idx] as char);
    }
}

pub(crate) fn random_bytes<const N: usize>() -> [u8; N] {
    use ring::rand::{SecureRandom as _, SystemRandom};
    use std::sync::OnceLock;

    static RNG: OnceLock<SystemRandom> = OnceLock::new();
    let mut buf = [0u8; N];
    RNG.get_or_init(SystemRandom::new)
        .fill(&mut buf)
        .expect("OS CSPRNG failed");
    buf
}

pub(crate) fn random_hex(byte_len: usize) -> String {
    use ring::rand::{SecureRandom as _, SystemRandom};
    use std::fmt::Write as _;
    use std::sync::OnceLock;

    static RNG: OnceLock<SystemRandom> = OnceLock::new();
    let mut buf = vec![0u8; byte_len];
    RNG.get_or_init(SystemRandom::new)
        .fill(&mut buf)
        .expect("OS CSPRNG failed");
    let mut out = String::with_capacity(byte_len * 2);
    for byte in buf {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

pub(super) fn format_timeout(timeout: Duration) -> String {
    if timeout.subsec_millis() == 0 && timeout.as_secs() > 0 {
        format!("{}s", timeout.as_secs())
    } else {
        format!("{}ms", timeout.as_millis())
    }
}

pub(crate) async fn with_timeout<T, E: Into<anyhow::Error>>(
    timeout: Duration,
    operation: impl Future<Output = std::result::Result<T, E>>,
) -> Result<T> {
    tokio::time::timeout(timeout, operation)
        .await
        .map_err(|_| {
            anyhow!(
                "the server did not answer within {}",
                format_timeout(timeout)
            )
        })?
        .map_err(Into::into)
}

async fn frame(socket: &mut Socket, what: &str) -> Result<Option<Message>> {
    frame_with_timeout(socket, what, CONNECT_TIME).await
}

async fn frame_with_timeout(
    socket: &mut Socket,
    what: &str,
    timeout: Duration,
) -> Result<Option<Message>> {
    match tokio::time::timeout(timeout, socket.next()).await {
        Ok(Some(frame)) => Ok(Some(frame?)),
        Ok(None) => Ok(None),
        Err(_) => bail!(
            "the server sent no {what} within {}",
            format_timeout(timeout)
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::env;

    use futures_util::SinkExt;
    use tokio::net::UnixListener;

    use super::*;

    async fn serve_one_rex_client<S>(stream: S)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let mut ws = test_support::accept_ws(stream).await;
        if test_support::handshake_control(&mut ws, None)
            .await
            .is_none()
        {
            return;
        }

        while let Some(Ok(msg)) = ws.next().await {
            if let Message::Text(text) = msg {
                let req: serde_json::Value = serde_json::from_str(&text).unwrap();
                ws.send(Message::text(
                    serde_json::json!({
                        "type": "response",
                        "id": req["id"],
                        "seq": 1,
                        "payload": {"ok": true}
                    })
                    .to_string(),
                ))
                .await
                .unwrap();
            }
        }
    }

    #[tokio::test]
    async fn connect_local_if_running_handles_unix_tcp_stale_excluded_and_absent() {
        let unix_path =
            env::temp_dir().join(format!("zrex-ctrl-local-{}.sock", std::process::id()));
        let stale_path =
            env::temp_dir().join(format!("zrex-ctrl-stale-{}.sock", std::process::id()));
        let non_rex_path =
            env::temp_dir().join(format!("zrex-ctrl-nonrex-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&unix_path);
        let _ = std::fs::remove_file(&stale_path);
        let _ = std::fs::remove_file(&non_rex_path);

        // Create a stale Unix socket file (listener dropped).
        drop(UnixListener::bind(&stale_path).unwrap());

        // Create a non-Rex Unix socket that accepts and immediately closes.
        let non_rex_listener = UnixListener::bind(&non_rex_path).unwrap();
        let non_rex_task = tokio::spawn(async move {
            while let Ok((stream, _)) = non_rex_listener.accept().await {
                drop(stream);
            }
        });

        let unix_listener = UnixListener::bind(&unix_path).unwrap();
        let unix_task = tokio::spawn(async move {
            while let Ok((stream, _)) = unix_listener.accept().await {
                tokio::spawn(serve_one_rex_client(stream));
            }
        });

        let tcp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tcp_addr = tcp_listener.local_addr().unwrap().to_string();
        let tcp_task = tokio::spawn(async move {
            while let Ok((stream, _)) = tcp_listener.accept().await {
                tokio::spawn(serve_one_rex_client(stream));
            }
        });

        // 1. Skips stale and non-Rex sockets and connects cleanly to the live Unix Rex server.
        let candidates = vec![stale_path.clone(), non_rex_path.clone(), unix_path.clone()];
        let (addr, mut ctrl, _events) =
            control::Control::connect_local_in(candidates.clone(), &tcp_addr, &[])
                .await
                .unwrap();
        assert_eq!(addr, ServerAddress::unix(unix_path.clone()));
        assert_eq!(
            ctrl.call("server.version", serde_json::Value::Null)
                .await
                .unwrap()["ok"],
            true
        );
        drop(ctrl);

        // 2. Excluding the configured local Unix socket stops without falling
        // through to loopback TCP (avoiding duplicate entries when Rex listens
        // on both).
        let exclude_unix = [ServerAddress::unix(unix_path.clone())];
        assert!(
            control::Control::connect_local_in(candidates.clone(), &tcp_addr, &exclude_unix)
                .await
                .is_none()
        );

        // 3. When only stale/non-Rex sockets exist, falls back to loopback TCP.
        let (addr, mut ctrl, _events) = control::Control::connect_local_in(
            [stale_path.clone(), non_rex_path.clone()],
            &tcp_addr,
            &[],
        )
        .await
        .unwrap();
        let expected_tcp = ServerAddress::loopback(&tcp_addr);
        assert_eq!(addr, expected_tcp);
        assert_eq!(
            ctrl.call("server.version", serde_json::Value::Null)
                .await
                .unwrap()["ok"],
            true
        );
        drop(ctrl);

        // 4. Excluding loopback TCP when no live Unix socket exists returns None.
        assert!(
            control::Control::connect_local_in(
                [stale_path.clone()],
                &tcp_addr,
                std::slice::from_ref(&expected_tcp),
            )
            .await
            .is_none()
        );

        // 5. Returns None when no Rex servers are listening.
        unix_task.abort();
        tcp_task.abort();
        non_rex_task.abort();
        assert!(
            control::Control::connect_local_in([stale_path.clone()], &tcp_addr, &[])
                .await
                .is_none()
        );

        let _ = std::fs::remove_file(&unix_path);
        let _ = std::fs::remove_file(&stale_path);
        let _ = std::fs::remove_file(&non_rex_path);
    }

    #[test]
    fn formats_whole_and_subsecond_timeouts() {
        assert_eq!(format_timeout(Duration::from_secs(10)), "10s");
        assert_eq!(format_timeout(Duration::from_secs(1)), "1s");
        assert_eq!(format_timeout(Duration::from_millis(200)), "200ms");
        assert_eq!(format_timeout(Duration::from_millis(1500)), "1500ms");
        assert_eq!(format_timeout(Duration::ZERO), "0ms");
    }
}
