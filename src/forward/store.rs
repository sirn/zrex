use std::collections::HashSet;
use std::env;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::forward::spec::{Direction, Endpoint, ForwardSpec, format_host_port};
use crate::forward::tunnel::{ForwardEntry, ForwardRequest};
use crate::fs_util;

const STORE_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PersistedEndpoint {
    Tcp { host: String, port: u16 },
    Unix { path: String },
}

impl From<&Endpoint> for PersistedEndpoint {
    fn from(endpoint: &Endpoint) -> Self {
        match endpoint {
            Endpoint::Tcp { host, port } => Self::Tcp {
                host: host.clone(),
                port: *port,
            },
            Endpoint::Unix { path } => Self::Unix { path: path.clone() },
        }
    }
}

impl PersistedEndpoint {
    fn to_endpoint(&self) -> Endpoint {
        match self {
            Self::Tcp { host, port } => Endpoint::Tcp {
                host: host.clone(),
                port: *port,
            },
            Self::Unix { path } => Endpoint::Unix { path: path.clone() },
        }
    }

    fn display_string(&self) -> String {
        match self {
            Self::Tcp { host, port } => format_host_port(host, *port),
            Self::Unix { path } => path.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PersistedKind {
    Local {
        listen: PersistedEndpoint,
        target: PersistedEndpoint,
        #[serde(default)]
        prefer_port: bool,
    },
    Remote {
        listen: PersistedEndpoint,
        target: PersistedEndpoint,
    },
    SshAgent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedForward {
    pub server_name: String,
    pub session_id: String,
    pub kind: PersistedKind,
}

impl PersistedForward {
    pub fn from_request(server_name: String, session_id: String, request: &ForwardRequest) -> Self {
        let kind = match request {
            ForwardRequest::Spec(spec) if spec.direction == Direction::Local => {
                PersistedKind::Local {
                    listen: PersistedEndpoint::from(&spec.listen),
                    target: PersistedEndpoint::from(&spec.target),
                    prefer_port: false,
                }
            }
            ForwardRequest::LocalPreferPort(spec) if spec.direction == Direction::Local => {
                PersistedKind::Local {
                    listen: PersistedEndpoint::from(&spec.listen),
                    target: PersistedEndpoint::from(&spec.target),
                    prefer_port: true,
                }
            }
            ForwardRequest::Spec(spec) | ForwardRequest::LocalPreferPort(spec) => {
                PersistedKind::Remote {
                    listen: PersistedEndpoint::from(&spec.listen),
                    target: PersistedEndpoint::from(&spec.target),
                }
            }
            ForwardRequest::SshAgent { .. } => PersistedKind::SshAgent,
        };
        Self {
            server_name,
            session_id,
            kind,
        }
    }

    pub fn to_request(&self, ssh_auth_sock: Option<&Path>) -> Option<ForwardRequest> {
        match &self.kind {
            PersistedKind::Local {
                listen,
                target,
                prefer_port,
            } => {
                let spec = ForwardSpec {
                    direction: Direction::Local,
                    listen: listen.to_endpoint(),
                    target: target.to_endpoint(),
                };
                Some(if *prefer_port {
                    ForwardRequest::LocalPreferPort(spec)
                } else {
                    ForwardRequest::Spec(spec)
                })
            }
            PersistedKind::Remote { listen, target } => Some(ForwardRequest::Spec(ForwardSpec {
                direction: Direction::Remote,
                listen: listen.to_endpoint(),
                target: target.to_endpoint(),
            })),
            PersistedKind::SshAgent => ssh_auth_sock.map(|path| ForwardRequest::SshAgent {
                socket_path: path.to_path_buf(),
            }),
        }
    }

    pub fn matches_entry(&self, server_name: &str, entry: &ForwardEntry) -> bool {
        if self.server_name != server_name || self.session_id != entry.session_id {
            return false;
        }
        match &self.kind {
            PersistedKind::SshAgent => entry.ssh_agent,
            PersistedKind::Local { target, .. } => {
                entry.flavor.is_dial()
                    && entry.connect.as_deref() == Some(target.display_string().as_str())
            }
            PersistedKind::Remote { listen, target } => {
                entry.flavor.is_listen()
                    && !entry.ssh_agent
                    && entry.listen.as_deref() == Some(listen.display_string().as_str())
                    && entry.connect.as_deref() == Some(target.display_string().as_str())
            }
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct StoreFile {
    version: u32,
    #[serde(default)]
    forwards: Vec<PersistedForward>,
}

pub struct ForwardLock {
    _file: File,
}

impl ForwardLock {
    pub fn try_acquire() -> Result<Option<Self>> {
        let Some(dir) = state_dir() else {
            return Ok(None);
        };
        Self::try_acquire_at(&dir.join("forwards.lock"))
    }

    pub fn try_acquire_at(path: &Path) -> Result<Option<Self>> {
        ensure_parent_dir(path)?;
        let mut opts = OpenOptions::new();
        opts.create(true).read(true).write(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts
            .open(path)
            .with_context(|| format!("could not open forward lock {}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
        }
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { _file: file })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(err)) => {
                Err(err).with_context(|| format!("could not lock {}", path.display()))
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct ForwardStore {
    path: Option<PathBuf>,
    forwards: Vec<PersistedForward>,
}

impl ForwardStore {
    pub fn empty() -> Self {
        Self {
            path: None,
            forwards: Vec::new(),
        }
    }

    pub fn load_default() -> Result<Self> {
        let Some(dir) = state_dir() else {
            return Ok(Self {
                path: None,
                forwards: Vec::new(),
            });
        };
        Self::load_from(dir.join("forwards.json"))
    }

    pub fn load_from(path: PathBuf) -> Result<Self> {
        let forwards = match fs::read_to_string(&path) {
            Ok(text) => {
                let file: StoreFile = serde_json::from_str(&text)
                    .with_context(|| format!("invalid {}", path.display()))?;
                file.forwards
            }
            Err(err) if err.kind() == ErrorKind::NotFound => Vec::new(),
            Err(err) => {
                return Err(err).with_context(|| format!("could not read {}", path.display()));
            }
        };
        Ok(Self {
            path: Some(path),
            forwards,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.forwards.is_empty()
    }

    pub fn for_server(&self, server_name: &str) -> Vec<PersistedForward> {
        self.forwards
            .iter()
            .filter(|item| item.server_name == server_name)
            .cloned()
            .collect()
    }

    pub fn upsert(&mut self, forward: PersistedForward) -> Result<()> {
        if !self.forwards.contains(&forward) {
            self.forwards.push(forward);
            self.save()?;
        }
        Ok(())
    }

    pub fn remove(&mut self, forward: &PersistedForward) -> Result<bool> {
        let before = self.forwards.len();
        self.forwards.retain(|item| item != forward);
        if self.forwards.len() != before {
            self.save()?;
            return Ok(true);
        }
        Ok(false)
    }

    pub fn remove_matching_entry(
        &mut self,
        server_name: &str,
        entry: &ForwardEntry,
    ) -> Result<bool> {
        let before = self.forwards.len();
        self.forwards
            .retain(|item| !item.matches_entry(server_name, entry));
        if self.forwards.len() != before {
            self.save()?;
            return Ok(true);
        }
        Ok(false)
    }

    pub fn prune_missing_sessions(
        &mut self,
        server_name: &str,
        live_sessions: &HashSet<&str>,
    ) -> Result<bool> {
        let before = self.forwards.len();
        self.forwards.retain(|item| {
            item.server_name != server_name || live_sessions.contains(item.session_id.as_str())
        });
        if self.forwards.len() != before {
            self.save()?;
            return Ok(true);
        }
        Ok(false)
    }

    fn save(&self) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        ensure_parent_dir(path)?;
        let payload = StoreFile {
            version: STORE_VERSION,
            forwards: self.forwards.clone(),
        };
        let mut bytes = serde_json::to_vec_pretty(&payload)?;
        bytes.push(b'\n');

        fs_util::write_file_atomic(path, &bytes, Some(0o600))
    }
}

fn state_dir() -> Option<PathBuf> {
    env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| env::home_dir().map(|home| home.join(".local/state")))
        .map(|dir| dir.join("zrex"))
}

fn ensure_parent_dir(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs_util::ensure_private_dir(parent)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};

        static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!(
            "zrex-forward-store-{label}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn store_round_trips_deduplicates_and_prunes() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("forwards.json");
        let mut store = ForwardStore::load_from(path.clone()).unwrap();
        assert!(store.is_empty());

        let req = ForwardRequest::LocalPreferPort(ForwardSpec {
            direction: Direction::Local,
            listen: Endpoint::Tcp {
                host: "127.0.0.1".to_owned(),
                port: 3000,
            },
            target: Endpoint::Tcp {
                host: "127.0.0.1".to_owned(),
                port: 3000,
            },
        });
        let saved = PersistedForward::from_request("dev".to_owned(), "sess-1".to_owned(), &req);
        store.upsert(saved.clone()).unwrap();
        store.upsert(saved.clone()).unwrap();
        assert_eq!(store.for_server("dev").len(), 1);

        let agent = PersistedForward::from_request(
            "dev".to_owned(),
            "sess-2".to_owned(),
            &ForwardRequest::SshAgent {
                socket_path: PathBuf::from("/tmp/agent.sock"),
            },
        );
        store.upsert(agent).unwrap();

        let reloaded = ForwardStore::load_from(path).unwrap();
        assert_eq!(reloaded.for_server("dev").len(), 2);
        assert_eq!(reloaded.for_server("dev")[0].to_request(None), Some(req));
        assert_eq!(
            reloaded.for_server("dev")[1].to_request(Some(Path::new("/tmp/new.sock"))),
            Some(ForwardRequest::SshAgent {
                socket_path: PathBuf::from("/tmp/new.sock"),
            })
        );

        let mut store = reloaded;
        let live: HashSet<&str> = HashSet::from(["sess-1"]);
        assert!(store.prune_missing_sessions("dev", &live).unwrap());
        assert_eq!(store.for_server("dev").len(), 1);
        assert!(store.remove(&saved).unwrap());
        assert!(store.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn forward_lock_allows_only_one_holder_at_a_time() {
        let dir = temp_dir("lock");
        let lock_path = dir.join("forwards.lock");

        let first = ForwardLock::try_acquire_at(&lock_path).unwrap();
        assert!(first.is_some());

        let second = ForwardLock::try_acquire_at(&lock_path).unwrap();
        assert!(second.is_none());

        drop(first);
        let third = ForwardLock::try_acquire_at(&lock_path).unwrap();
        assert!(third.is_some());

        drop(third);
        let _ = fs::remove_dir_all(&dir);
    }
}
