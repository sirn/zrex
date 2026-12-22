mod http;
mod ssh;
mod unix;

use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::handshake::client::Request as WsRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::{Connector, client_async_tls_with_config};

use super::{CONNECT_TIME, Socket, Stream};
use http::HttpAddress;
use ssh::SshAddress;
use unix::UnixAddress;

const OPEN_TRIES: u32 = 3;
pub(super) const DEFAULT_LOOPBACK_ADDR: &str = "127.0.0.1:7297";

pub use ssh::ShutdownGuard;
pub(super) use unix::local_socket_candidates;

/// Common contract implemented by each Rex server transport (HTTP/WS, Unix
/// socket, and SSH-forwarded Unix socket).
pub(super) trait Transport {
    /// WebSocket URL passed in the HTTP upgrade handshake for `route`.
    fn ws_url(&self, route: &str) -> String;

    /// Human-readable destination used in connection error messages.
    fn display_target(&self, route: &str) -> String;

    /// Opens a single WebSocket connection for `request` within `timeout`.
    async fn open_socket(
        &self,
        request: WsRequest,
        timeout: Duration,
    ) -> std::result::Result<Socket, OpenFailure>;
}

pub(super) struct OpenFailure {
    error: anyhow::Error,
    retryable: bool,
}

impl OpenFailure {
    pub(super) fn retryable(error: anyhow::Error) -> Self {
        Self {
            error,
            retryable: true,
        }
    }

    pub(super) fn fatal(error: anyhow::Error) -> Self {
        Self {
            error,
            retryable: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ServerAddress(Kind);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Kind {
    Http(HttpAddress),
    Unix(UnixAddress),
    Ssh(SshAddress),
}

impl FromStr for ServerAddress {
    type Err = anyhow::Error;

    fn from_str(address: &str) -> Result<Self> {
        let (scheme, rest) = match address.split_once("://") {
            Some((scheme, rest)) => (scheme.to_lowercase(), rest),
            None => ("http".to_owned(), address),
        };
        let kind = match scheme.as_str() {
            "https" | "wss" => Kind::Http(HttpAddress::parse("wss", rest)?),
            "http" | "ws" => Kind::Http(HttpAddress::parse("ws", rest)?),
            "unix" => Kind::Unix(UnixAddress::parse_rest(rest)?),
            "ssh" => Kind::Ssh(SshAddress::parse_rest(rest)?),
            other => bail!("unknown server scheme {other}"),
        };
        Ok(Self(kind))
    }
}

impl Transport for ServerAddress {
    fn ws_url(&self, route: &str) -> String {
        match &self.0 {
            Kind::Http(addr) => addr.ws_url(route),
            Kind::Unix(addr) => addr.ws_url(route),
            Kind::Ssh(addr) => addr.ws_url(route),
        }
    }

    fn display_target(&self, route: &str) -> String {
        match &self.0 {
            Kind::Http(addr) => addr.display_target(route),
            Kind::Unix(addr) => addr.display_target(route),
            Kind::Ssh(addr) => addr.display_target(route),
        }
    }

    async fn open_socket(
        &self,
        request: WsRequest,
        timeout: Duration,
    ) -> std::result::Result<Socket, OpenFailure> {
        match &self.0 {
            Kind::Http(addr) => addr.open_socket(request, timeout).await,
            Kind::Unix(addr) => addr.open_socket(request, timeout).await,
            Kind::Ssh(addr) => addr.open_socket(request, timeout).await,
        }
    }
}

impl ServerAddress {
    pub fn unix(path: PathBuf) -> Self {
        Self(Kind::Unix(UnixAddress::new(path)))
    }

    pub(crate) fn loopback(addr: &str) -> Self {
        Self(Kind::Http(HttpAddress::loopback(addr)))
    }

    pub async fn local_or_loopback() -> Self {
        unix::first_reachable_local(unix::local_socket_candidates())
            .await
            .map(|addr| Self(Kind::Unix(addr)))
            .unwrap_or_else(|| Self::loopback(DEFAULT_LOOPBACK_ADDR))
    }

    fn unreachable_error(&self, route: &str, cause: Option<anyhow::Error>) -> anyhow::Error {
        let message = format!("could not reach {}", self.display_target(route));
        match cause {
            Some(error) => error.context(message),
            None => anyhow!(message),
        }
    }

    /// Retry initial socket opens because mobile links often drop the first
    /// SYN or TLS packet, and SSH gateways can briefly refuse forwards right
    /// after login.
    pub(super) async fn open(&self, route: &str, protocol: &'static str) -> Result<Socket> {
        let mut last = None;
        for try_number in 1..=OPEN_TRIES {
            if try_number > 1 {
                tokio::time::sleep(Duration::from_millis(200 * u64::from(try_number))).await;
            }
            match self.try_open(route, protocol, CONNECT_TIME).await {
                Ok(socket) => return Ok(socket),
                Err(failure) if !failure.retryable => {
                    return Err(self.unreachable_error(route, Some(failure.error)));
                }
                Err(failure) => last = Some(failure.error),
            }
        }
        Err(self.unreachable_error(route, last))
    }

    pub(super) async fn open_once(
        &self,
        route: &str,
        protocol: &'static str,
        timeout: Duration,
    ) -> Result<Socket> {
        self.try_open(route, protocol, timeout)
            .await
            .map_err(|failure| self.unreachable_error(route, Some(failure.error)))
    }

    async fn try_open(
        &self,
        route: &str,
        protocol: &'static str,
        timeout: Duration,
    ) -> std::result::Result<Socket, OpenFailure> {
        let mut request = self
            .ws_url(route)
            .as_str()
            .into_client_request()
            .map_err(|error| OpenFailure::fatal(error.into()))?;
        request
            .headers_mut()
            .insert("Sec-WebSocket-Protocol", HeaderValue::from_static(protocol));

        self.open_socket(request, timeout).await
    }
}

fn tls_connector() -> Connector {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    let config = CONFIG.get_or_init(|| {
        let root_store = rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        Arc::new(
            rustls::ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .expect("valid default TLS protocol versions")
            .with_root_certificates(root_store)
            .with_no_client_auth(),
        )
    });
    Connector::Rustls(Arc::clone(config))
}

pub(super) async fn upgrade_websocket<S: Stream + 'static>(
    request: WsRequest,
    stream: S,
) -> Result<Socket> {
    let (socket, _) = client_async_tls_with_config(
        request,
        Box::new(stream) as Box<dyn Stream>,
        None,
        Some(tls_connector()),
    )
    .await?;
    Ok(socket)
}

pub(super) fn decode_percent(text: &str) -> Result<Vec<u8>> {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = bytes
                .get(index + 1..index + 3)
                .ok_or_else(|| anyhow!("incomplete percent escape in the server address"))?;
            let hex = std::str::from_utf8(hex)
                .map_err(|_| anyhow!("invalid percent escape in the server address"))?;
            let byte = u8::from_str_radix(hex, 16)
                .map_err(|_| anyhow!("invalid percent escape %{hex} in the server address"))?;
            decoded.push(byte);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    Ok(decoded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ssh_server_addresses() {
        let address: ServerAddress = "SSH://alice@build.example.com:2222/run/rex/server.sock"
            .parse()
            .unwrap();
        assert_eq!(
            address,
            ServerAddress(Kind::Ssh(SshAddress {
                user: Some("alice".to_owned()),
                host: "build.example.com".to_owned(),
                port: Some(2222),
                socket: Some("/run/rex/server.sock".to_owned()),
            }))
        );
        assert_eq!(address.ws_url("/api/control"), "ws://localhost/api/control");
        assert_eq!(address.ws_url("/api/data"), "ws://localhost/api/data");
        assert!("ssh://".parse::<ServerAddress>().is_err());
    }
}
