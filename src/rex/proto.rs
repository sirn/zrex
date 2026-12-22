use serde::Deserialize;
use serde_json::{Value, json};

pub const API_MIN_REVISION: u64 = 8;
pub const API_REVISION: u64 = 31;

const MAX_CLIENT_LABEL_BYTES: usize = 64;

#[derive(Debug, Deserialize)]
pub struct Welcome {
    #[serde(default)]
    pub api_revision: Option<u64>,
    #[serde(default)]
    pub client: Option<WelcomeClient>,
}

#[derive(Debug, Deserialize)]
pub struct WelcomeClient {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub reconnect_token: String,
}

#[derive(Debug, Deserialize)]
pub struct ApiError {
    pub code: String,
    pub message: String,
    #[serde(default)]
    pub status: i64,
}

impl ApiError {
    pub fn is_not_found(&self) -> bool {
        self.status == 404
            || matches!(
                self.code.as_str(),
                "not_found" | "session_not_found" | "window_not_found" | "block_not_found"
            )
    }

    pub fn is_conflict(&self) -> bool {
        self.status == 409 || self.code == "conflict"
    }

    pub fn is_missing_target(&self) -> bool {
        self.is_not_found() || self.code == "block_closed"
    }

    pub fn is_method_not_found(&self) -> bool {
        self.code == "method_not_found"
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {} ({})", self.code, self.message, self.status)
    }
}

impl std::error::Error for ApiError {}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Incoming {
    Welcome(Welcome),
    Response {
        id: String,
        #[serde(default)]
        payload: Value,
        #[serde(default)]
        error: Option<ApiError>,
    },
    /// The event kind is in `payload`, not on the outer envelope.
    Event {
        #[serde(default)]
        payload: Value,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Deserialize)]
pub struct PerformRequest {
    pub call_id: String,
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub args: Value,
}

#[derive(Debug, Deserialize)]
pub struct BlockEventEnvelope {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub payload: Value,
}

#[derive(Debug, Default, Deserialize)]
pub struct ClipboardWrittenPayload {
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub id: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
pub struct DesktopNotificationPayload {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub body: String,
}

#[derive(Debug, Default, Deserialize)]
pub struct TunnelConnectionPayload {
    #[serde(default)]
    pub client: Option<String>,
    #[serde(rename = "ref", default)]
    pub data_ref: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct TunnelConnectionEvent {
    #[serde(default)]
    pub creator_name: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub block_id: Option<String>,
    #[serde(default)]
    pub payload: TunnelConnectionPayload,
}

#[derive(Debug, Default, Deserialize)]
pub struct SelectedSession {
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub view: Option<Value>,
}

#[derive(Debug, Default, Deserialize)]
pub struct BootstrapReply {
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub selected_session: Option<SelectedSession>,
}

pub fn local_client_label() -> Option<String> {
    static LABEL: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    LABEL
        .get_or_init(|| {
            #[cfg(unix)]
            {
                if let Some(name) = unix_gethostname().and_then(|raw| sanitize_client_label(&raw)) {
                    return Some(name);
                }
                if let Some(name) = std::fs::read_to_string("/proc/sys/kernel/hostname")
                    .ok()
                    .and_then(|raw| sanitize_client_label(&raw))
                {
                    return Some(name);
                }
            }
            #[cfg(windows)]
            {
                if let Some(name) = std::env::var("COMPUTERNAME")
                    .ok()
                    .and_then(|raw| sanitize_client_label(&raw))
                {
                    return Some(name);
                }
            }
            std::env::var("HOSTNAME")
                .ok()
                .and_then(|raw| sanitize_client_label(&raw))
        })
        .clone()
}

#[cfg(unix)]
fn unix_gethostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: `buf` is a valid writable buffer of `buf.len()` bytes.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return None;
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    std::str::from_utf8(&buf[..len]).ok().map(str::to_owned)
}

fn sanitize_client_label(raw: &str) -> Option<String> {
    let cleaned = crate::text::clean_one_line(raw);
    if cleaned.is_empty() {
        return None;
    }
    let mut end = cleaned.len().min(MAX_CLIENT_LABEL_BYTES);
    while end > 0 && !cleaned.is_char_boundary(end) {
        end -= 1;
    }
    let truncated = cleaned[..end].trim_end();
    if truncated.is_empty() {
        None
    } else {
        Some(truncated.to_owned())
    }
}

pub fn hello(reconnect_token: Option<&str>) -> Value {
    let mut msg = json!({
        "type": "hello",
        "api_revision": API_REVISION,
        "api_min_revision": API_MIN_REVISION,
        "client": {
            "kind": "cli",
            "platform": std::env::consts::OS,
            "name": "zrex",
            "version": env!("CARGO_PKG_VERSION"),
        },
    });
    if let Some(label) = local_client_label() {
        msg["client"]["label"] = json!(label);
    }
    if let Some(token) = reconnect_token {
        msg["reconnect_token"] = json!(token);
    }
    msg
}

pub fn request(id: &str, method: &str, payload: Value) -> Value {
    json!({"type": "request", "id": id, "method": method, "payload": payload})
}

/// Session events arrive nested inside `session_event` with `session_id` on
/// the outer payload; server events carry their fields directly in `payload`.
pub fn unwrap_event(payload: &Value) -> Option<(String, Value)> {
    let name = payload.get("type").and_then(Value::as_str)?;
    let inner = payload.get("payload").cloned().unwrap_or(Value::Null);
    if name != "session_event" {
        return Some((name.to_owned(), inner));
    }
    let event = inner.get("event")?;
    let event_name = event.get("type").and_then(Value::as_str)?.to_owned();
    let mut body = event.get("payload").cloned().unwrap_or(Value::Null);
    if let Some(session_id) = inner.get("session_id") {
        match &mut body {
            Value::Object(map) => {
                map.insert("session_id".to_owned(), session_id.clone());
            }
            Value::Null => {
                let mut map = serde_json::Map::new();
                map.insert("session_id".to_owned(), session_id.clone());
                body = Value::Object(map);
            }
            _ => {}
        }
    }
    Some((event_name, body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_hello_and_request_messages() {
        let msg = hello(None);
        assert_eq!(msg["type"], "hello");
        assert_eq!(msg["api_revision"], API_REVISION);
        assert!(msg.get("reconnect_token").is_none());

        let resumed = hello(Some("secret-token"));
        assert_eq!(resumed["reconnect_token"], "secret-token");

        let req = request("7", "session.list", Value::Null);
        assert_eq!(
            req,
            json!({"type": "request", "id": "7", "method": "session.list", "payload": null})
        );
    }

    #[test]
    fn unwraps_session_and_server_events() {
        let wrapped = json!({
            "type": "session_event",
            "payload": {
                "session_id": "session:1",
                "event": {
                    "type": "block_closed",
                    "payload": {"block_id": "block:2"}
                }
            }
        });
        let (name, body) = unwrap_event(&wrapped).unwrap();
        assert_eq!(name, "block_closed");
        assert_eq!(body["session_id"], "session:1");
        assert_eq!(body["block_id"], "block:2");

        let server_event = json!({
            "type": "session_destroyed",
            "payload": {
                "session_id": "session:other"
            }
        });
        let (name, body) = unwrap_event(&server_event).unwrap();
        assert_eq!(name, "session_destroyed");
        assert_eq!(body["session_id"], "session:other");

        for payload in [json!([1, 2]), json!("text"), json!(42), json!(true)] {
            let malformed = json!({
                "type": "session_event",
                "payload": {
                    "session_id": "session:1",
                    "event": {
                        "type": "odd",
                        "payload": payload,
                    }
                }
            });
            let (name, body) = unwrap_event(&malformed).unwrap();
            assert_eq!(name, "odd");
            assert_eq!(body, payload);
        }

        let null_payload = json!({
            "type": "session_event",
            "payload": {
                "session_id": "session:1",
                "event": {
                    "type": "empty",
                    "payload": null,
                }
            }
        });
        let (name, body) = unwrap_event(&null_payload).unwrap();
        assert_eq!(name, "empty");
        assert_eq!(body["session_id"], "session:1");
    }

    #[test]
    fn classifies_api_errors() {
        let err = |code: &str, status: i64| ApiError {
            code: code.to_owned(),
            message: "msg".to_owned(),
            status,
        };

        for (code, status) in [
            ("unknown", 404),
            ("not_found", 400),
            ("session_not_found", 400),
            ("window_not_found", 400),
            ("block_not_found", 400),
        ] {
            let api = err(code, status);
            assert!(api.is_not_found(), "expected not_found for {code} {status}");
            assert!(
                api.is_missing_target(),
                "expected missing_target for {code} {status}"
            );
            assert!(
                !api.is_conflict(),
                "expected not conflict for {code} {status}"
            );
        }

        let closed = err("block_closed", 410);
        assert!(!closed.is_not_found());
        assert!(closed.is_missing_target());
        assert!(!closed.is_conflict());

        for (code, status) in [("unknown", 409), ("conflict", 400), ("conflict", 409)] {
            let api = err(code, status);
            assert!(api.is_conflict(), "expected conflict for {code} {status}");
            assert!(!api.is_not_found());
            assert!(!api.is_missing_target());
        }

        for (code, status) in [("forbidden", 403), ("internal", 500)] {
            let api = err(code, status);
            assert!(!api.is_not_found());
            assert!(!api.is_conflict());
            assert!(!api.is_missing_target());
            assert!(!api.is_method_not_found());
        }
    }

    #[test]
    fn hello_advertises_revision_range_and_client_label() {
        let msg = hello(None);
        assert_eq!(msg["api_revision"], 31);
        assert_eq!(msg["api_min_revision"], 8);
        if let Some(label) = msg["client"].get("label").and_then(Value::as_str) {
            assert!(!label.is_empty());
            assert!(label.len() <= MAX_CLIENT_LABEL_BYTES);
        }
    }

    #[test]
    fn parses_welcome_client_id_and_method_not_found_error() {
        let incoming: Incoming = serde_json::from_value(json!({
            "type": "welcome",
            "api_revision": 31,
            "client": { "id": "client:abc", "reconnect_token": "tok" }
        }))
        .unwrap();
        match incoming {
            Incoming::Welcome(w) => {
                assert_eq!(w.api_revision, Some(31));
                assert_eq!(
                    w.client.as_ref().and_then(|c| c.id.as_deref()),
                    Some("client:abc")
                );
                assert_eq!(
                    w.client.as_ref().map(|c| c.reconnect_token.as_str()),
                    Some("tok")
                );
            }
            other => panic!("expected welcome, got {other:?}"),
        }

        let err = ApiError {
            code: "method_not_found".to_owned(),
            message: "unknown".to_owned(),
            status: 404,
        };
        assert!(err.is_method_not_found());
    }

    #[test]
    fn sanitizes_and_truncates_client_label_at_utf8_boundary() {
        assert_eq!(
            sanitize_client_label("  my-host\n"),
            Some("my-host".to_owned())
        );
        assert_eq!(sanitize_client_label("\x1b\n  "), None);

        let multibyte = format!("a{}", "é".repeat(40));
        let label = sanitize_client_label(&multibyte).unwrap();
        assert_eq!(label.len(), 63);
        assert!(label.starts_with('a'));
    }
}
