use std::env;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Result, bail};
use tokio::net::UnixStream;
use tokio_tungstenite::tungstenite::handshake::client::Request as WsRequest;

use super::{OpenFailure, Transport, decode_percent, upgrade_websocket};
use crate::rex::{LOCAL_PROBE_TIME, Socket, with_timeout};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct UnixAddress(PathBuf);

impl UnixAddress {
    pub(super) fn new(path: PathBuf) -> Self {
        Self(path)
    }

    pub(super) fn parse_rest(rest: &str) -> Result<Self> {
        if rest.is_empty() {
            bail!("no server address");
        }
        Ok(Self(OsString::from_vec(decode_percent(rest)?).into()))
    }
}

impl Transport for UnixAddress {
    fn ws_url(&self, route: &str) -> String {
        // The host is only used in the WebSocket handshake over Unix sockets.
        format!("ws://localhost{route}")
    }

    fn display_target(&self, _route: &str) -> String {
        self.0.display().to_string()
    }

    async fn open_socket(
        &self,
        request: WsRequest,
        timeout: Duration,
    ) -> std::result::Result<Socket, OpenFailure> {
        with_timeout(timeout, connect_unix_websocket(request, &self.0))
            .await
            .map_err(OpenFailure::retryable)
    }
}

pub(super) async fn connect_unix_websocket(request: WsRequest, path: &Path) -> Result<Socket> {
    let stream = UnixStream::connect(path).await?;
    upgrade_websocket(request, stream).await
}

/// Finds the local server's socket even outside a terminal started by Rex.
pub(in crate::rex) fn local_socket_candidates() -> Vec<PathBuf> {
    local_socket_candidates_from(env::var_os("HOME"), env::var_os("XDG_RUNTIME_DIR"))
}

fn local_socket_candidates_from(
    home: Option<OsString>,
    xdg_runtime_dir: Option<OsString>,
) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    #[cfg(target_os = "macos")]
    if let Some(home) = home.map(PathBuf::from).filter(|path| path.is_absolute()) {
        candidates.push(home.join("Library/Application Support/rex/server.sock"));
    }
    #[cfg(not(target_os = "macos"))]
    let _ = home;
    if let Some(runtime) = xdg_runtime_dir
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        candidates.push(runtime.join("rex/server.sock"));
    }
    #[cfg(not(target_os = "macos"))]
    {
        candidates.push(PathBuf::from("/run/rex/server.sock"));
        candidates.push(PathBuf::from("/var/run/rex/server.sock"));
    }
    candidates
}

pub(super) async fn first_reachable_local(
    candidates: impl IntoIterator<Item = PathBuf>,
) -> Option<UnixAddress> {
    for path in candidates {
        if path.metadata().is_ok_and(|m| m.file_type().is_socket())
            && with_timeout(LOCAL_PROBE_TIME, UnixStream::connect(&path))
                .await
                .is_ok()
        {
            return Some(UnixAddress(path));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use tokio::net::UnixListener;
    use tokio_tungstenite::tungstenite::Message;

    use crate::rex::test_support::accept_ws_with;
    use crate::rex::{ServerAddress, control, frame};

    #[test]
    fn ignores_empty_or_relative_socket_env_dirs() {
        let empty = local_socket_candidates_from(Some(OsString::new()), Some(OsString::new()));
        assert!(empty.iter().all(|path| path.is_absolute()));

        let relative = local_socket_candidates_from(
            Some(OsString::from("relative/home")),
            Some(OsString::from("relative/run")),
        );
        assert!(relative.iter().all(|path| path.is_absolute()));

        let absolute = local_socket_candidates_from(
            Some(OsString::from("/Users/test")),
            Some(OsString::from("/run/user/1000")),
        );
        assert!(absolute.contains(&PathBuf::from("/run/user/1000/rex/server.sock")));
    }

    #[test]
    fn decodes_unix_socket_paths() {
        let address: ServerAddress = "unix:///tmp/100%25%20rex.sock".parse().unwrap();
        assert_eq!(
            address,
            ServerAddress::unix(PathBuf::from("/tmp/100% rex.sock"))
        );
        assert_eq!(address.ws_url("/api/control"), "ws://localhost/api/control");
        assert_eq!(address.ws_url("/api/data"), "ws://localhost/api/data");
        assert!("unix://".parse::<ServerAddress>().is_err());
        assert!("unix:///tmp/bad%2.sock".parse::<ServerAddress>().is_err());
    }

    #[tokio::test]
    async fn skips_stale_local_socket_files() {
        let path = env::temp_dir().join(format!("zrex-stale-{}.sock", std::process::id()));
        let listener = UnixListener::bind(&path).unwrap();
        let live = first_reachable_local([path.clone()]).await;
        drop(listener);
        // Another test can fork while this listener is open, and the child keeps a
        // copy of the descriptor until it execs. The stale file therefore stays
        // reachable for a moment, so probe until the last copy is gone.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let stale = loop {
            let probe = first_reachable_local([path.clone()]).await;
            if probe.is_none() || tokio::time::Instant::now() >= deadline {
                break probe;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        std::fs::remove_file(&path).unwrap();
        assert_eq!(live, Some(UnixAddress::new(path)));
        assert_eq!(stale, None);
    }

    #[tokio::test]
    async fn exchanges_websocket_frames_over_a_unix_socket() {
        let socket_path = env::temp_dir().join(format!("zrex-{} %.sock", std::process::id()));
        let listener = UnixListener::bind(&socket_path).unwrap();
        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_ws_with(stream, |req| {
                assert_eq!(req.uri().path(), "/api/control");
                assert_eq!(
                    req.headers()["Sec-WebSocket-Protocol"],
                    control::SUBPROTOCOL
                );
            })
            .await;
            assert_eq!(
                socket.next().await.unwrap().unwrap(),
                Message::text("hello")
            );
            socket.send(Message::text("welcome")).await.unwrap();
        });

        let address = ServerAddress::unix(socket_path.clone());
        let result = address.open("/api/control", control::SUBPROTOCOL).await;
        std::fs::remove_file(socket_path).unwrap();
        let mut socket = result.unwrap();
        socket.send(Message::text("hello")).await.unwrap();
        assert_eq!(
            frame(&mut socket, "welcome").await.unwrap(),
            Some(Message::text("welcome"))
        );
        peer.await.unwrap();
    }
}
