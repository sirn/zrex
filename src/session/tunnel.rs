use anyhow::{Result, anyhow, bail};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::rex::BlockRef;
use crate::rex::control::{Control, PendingCall};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TunnelFlavor {
    Dial,
    Listen,
}

impl TunnelFlavor {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw {
            "dial" => Ok(Self::Dial),
            "listen" => Ok(Self::Listen),
            other => bail!("unknown tunnel flavor `{other}`"),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dial => "dial",
            Self::Listen => "listen",
        }
    }

    pub fn is_dial(self) -> bool {
        matches!(self, Self::Dial)
    }

    pub fn is_listen(self) -> bool {
        matches!(self, Self::Listen)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TunnelInfo {
    pub flavor: TunnelFlavor,
    pub target: Option<String>,
    pub address: Option<String>,
    pub requested_path: Option<String>,
    pub ssh_agent: bool,
    pub client_address: Option<String>,
    pub client_target: Option<String>,
    pub last_owner: Option<String>,
    pub connections: u64,
}

#[derive(Debug, Default, Deserialize)]
struct RawTunnelInfo {
    #[serde(default)]
    flavor: Option<String>,
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    address: Option<String>,
    #[serde(default)]
    requested_path: Option<String>,
    #[serde(default)]
    ssh_agent: bool,
    #[serde(default)]
    client_address: Option<String>,
    #[serde(default)]
    client_target: Option<String>,
    #[serde(default)]
    last_owner: Option<String>,
    #[serde(default)]
    connections: u64,
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|text| !text.is_empty())
}

pub fn start_tunnel_info(ctrl: &mut Control, block: BlockRef<'_>) -> Result<PendingCall> {
    ctrl.start_call_guarded(
        "com.superlogical.tunnel.info",
        json!({
            "session_id": block.session_id,
            "block_id": block.block_id,
            "args": {},
        }),
    )
}

pub async fn tunnel_info(ctrl: &mut Control, block: BlockRef<'_>) -> Result<TunnelInfo> {
    let reply = start_tunnel_info(ctrl, block)?.finish().await?;
    parse_tunnel_info(&reply)
}

pub fn parse_tunnel_info(reply: &Value) -> Result<TunnelInfo> {
    let raw: RawTunnelInfo = serde_json::from_value(reply.clone())
        .map_err(|err| anyhow!("invalid com.superlogical.tunnel.info response: {err}"))?;
    let raw_flavor = raw
        .flavor
        .as_deref()
        .ok_or_else(|| anyhow!("com.superlogical.tunnel.info returned no flavor"))?;
    let flavor = TunnelFlavor::parse(raw_flavor)?;
    Ok(TunnelInfo {
        flavor,
        target: non_empty(raw.target),
        address: non_empty(raw.address),
        requested_path: non_empty(raw.requested_path),
        ssh_agent: raw.ssh_agent,
        client_address: non_empty(raw.client_address),
        client_target: non_empty(raw.client_target),
        last_owner: non_empty(raw.last_owner),
        connections: raw.connections,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tunnel_info() {
        let dial = parse_tunnel_info(&json!({
            "flavor": "dial",
            "target": "localhost:3000",
            "client_address": "127.0.0.1:8080",
            "last_owner": "client:1",
            "connections": 3
        }))
        .unwrap();
        assert_eq!(
            dial,
            TunnelInfo {
                flavor: TunnelFlavor::Dial,
                target: Some("localhost:3000".to_owned()),
                address: None,
                requested_path: None,
                ssh_agent: false,
                client_address: Some("127.0.0.1:8080".to_owned()),
                client_target: None,
                last_owner: Some("client:1".to_owned()),
                connections: 3,
            }
        );

        let listen = parse_tunnel_info(&json!({
            "flavor": "listen",
            "address": "/run/user/1000/rex-agent.sock",
            "requested_path": "~/agent.sock",
            "ssh_agent": true,
            "client_target": "/tmp/ssh.sock",
            "connections": 1
        }))
        .unwrap();
        assert_eq!(
            listen,
            TunnelInfo {
                flavor: TunnelFlavor::Listen,
                target: None,
                address: Some("/run/user/1000/rex-agent.sock".to_owned()),
                requested_path: Some("~/agent.sock".to_owned()),
                ssh_agent: true,
                client_address: None,
                client_target: Some("/tmp/ssh.sock".to_owned()),
                last_owner: None,
                connections: 1,
            }
        );
        assert!(parse_tunnel_info(&json!({"connections": 0})).is_err());
        assert!(parse_tunnel_info(&json!({"flavor": "bogus"})).is_err());
    }
}
