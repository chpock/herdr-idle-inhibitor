pub use super::config::SettingsPatch;
use crate::{
    herdr::discovery::Registration,
    local::{check_peer, connect, read_frame},
    status::{Issue, Status},
};
use interprocess::local_socket::tokio::Stream;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};
use tokio::{io::AsyncWriteExt, sync::oneshot};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub protocol_version: u32,
    pub request_id: String,
    pub operation: Operation,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", deny_unknown_fields)]
pub enum Operation {
    GetStatus {
        #[serde(default)]
        details: bool,
    },
    RegisterAndRefresh {
        registration: Registration,
    },
    /// Delayed installer delivery is not evidence of a second live session.
    ReplayRegistration {
        registration: Registration,
    },
    SetPaused {
        paused: bool,
    },
    ApplySettings {
        patch: SettingsPatch,
    },
    ReloadSettings,
    /// A verified publication, not permission to run it or register a server.
    DeferUpdate {
        plugin_root: PathBuf,
        digest: String,
    },
    /// Herdr has published the installed file. The installation may not
    /// have registered any servers with this owner yet.
    UpdatePublished {
        instance_id: String,
        plugin_root: PathBuf,
        digest: String,
        enabled: bool,
    },
    /// A resident scan can only confirm the original registration. A
    /// completed read may also disprove its pending publication.
    ScanChecked {
        instance_id: String,
        root_key: String,
        plugin_root: PathBuf,
        digest: String,
        deferred: Option<String>,
    },
    /// Confirm an accepted publication after checking recovery. The only
    /// transfer before publication is to vacate a mapped checkout.
    TakeHandoff {
        instance_id: String,
        #[serde(deserialize_with = "Option::deserialize")]
        publication_id: Option<String>,
    },
    /// Release a newly launched desktop after its first live request failed.
    RetireIfEmpty {
        instance_id: String,
        #[serde(deserialize_with = "Option::deserialize")]
        unsaved_pause: Option<bool>,
    },
    PrepareUpgrade,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpdateDecision {
    Keep,
    Defer,
    Replace,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Reply {
    pub protocol_version: u32,
    pub request_id: String,
    pub status: serde_json::Value,
    pub error: Option<Issue>,
    pub details: Option<Details>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update: Option<UpdateDecision>,
    /// During publication only a new connection can be missing from the
    /// updater's earlier snapshot if this process exits on its own.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub registration_added: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Details {
    pub config: crate::runtime::config::Config,
    pub config_path: String,
    pub servers: Vec<ServerRow>,
    #[serde(default)]
    pub runtime: Option<RuntimeInfo>,
}

/// The monitor has a desktop session even before it knows any Herdr servers.
/// An absent bus address must not be replaced by the installer's address.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesktopSession {
    pub desktop: String,
    // Require the field: `null` explicitly clears the address on resume.
    #[serde(deserialize_with = "Option::deserialize")]
    pub bus: Option<String>,
}

impl DesktopSession {
    pub fn current() -> Self {
        Self {
            desktop: std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default(),
            bus: std::env::var("DBUS_SESSION_BUS_ADDRESS").ok(),
        }
    }
}

impl From<&Registration> for DesktopSession {
    fn from(r: &Registration) -> Self {
        Self {
            desktop: r.desktop.clone(),
            bus: r.bus.clone(),
        }
    }
}

pub(crate) const ROOT_LIMIT: usize = 128;

pub(crate) fn validate_publication(root: &Path, digest: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        root.is_absolute()
            && !root.as_os_str().as_encoded_bytes().contains(&0)
            && digest.len() == 64
            && digest.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid published image"
    );
    Ok(())
}

pub(crate) fn validate_deferred(updates: &BTreeMap<PathBuf, String>) -> anyhow::Result<()> {
    anyhow::ensure!(
        updates.len() <= ROOT_LIMIT,
        "too many deferred installations"
    );
    for (root, digest) in updates {
        validate_publication(root, digest)?;
    }
    Ok(())
}

/// Monitor identity and live state carried only in private, detailed replies.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeInfo {
    pub paths: super::paths::Paths,
    pub executable: PathBuf,
    pub source: PathBuf,
    pub digest: String,
    pub session: DesktopSession,
    pub registrations: Vec<Registration>,
    pub legacy_endpoints: Vec<String>,
    pub effective_pause: Option<bool>,
    #[serde(default)]
    pub rejected_updates: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub deferred_updates: BTreeMap<PathBuf, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerRow {
    pub endpoint: String,
    pub version: Option<String>,
    pub current: bool,
    pub age_ms: Option<u64>,
}
pub(crate) struct Incoming {
    pub request: Request,
    pub reply: oneshot::Sender<Outgoing>,
}

/// Only the reply crosses the wire. A stopping controller also needs to know
/// when the connection task has finished writing its final frame.
pub(crate) struct Outgoing {
    pub reply: Reply,
    pub written: Option<oneshot::Sender<()>>,
}
#[derive(Debug)]
pub struct QueryError {
    pub code: &'static str,
    pub exit: u8,
}
impl QueryError {
    fn io(e: std::io::Error) -> Self {
        match e.kind() {
            std::io::ErrorKind::NotFound
            | std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::BrokenPipe => Self {
                code: "monitor_unavailable",
                exit: 3,
            },
            std::io::ErrorKind::PermissionDenied => Self {
                code: "permission_denied",
                exit: 5,
            },
            std::io::ErrorKind::InvalidData => Self {
                code: "protocol_error",
                exit: 5,
            },
            _ => Self {
                code: "query_io_error",
                exit: 5,
            },
        }
    }
    fn protocol() -> Self {
        Self {
            code: "protocol_error",
            exit: 5,
        }
    }
}
pub async fn query(endpoint: &str, operation: Operation) -> Result<Reply, QueryError> {
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        let mut s = connect(endpoint).await.map_err(QueryError::io)?;
        let request = Request {
            protocol_version: 1,
            request_id: uuid::Uuid::new_v4().to_string(),
            operation,
        };
        let mut frame = serde_json::to_vec(&request).map_err(|_| QueryError::protocol())?;
        frame.push(b'\n');
        s.write_all(&frame).await.map_err(QueryError::io)?;
        let bytes = read_frame(&mut tokio::io::BufReader::new(s), 1024 * 1024)
            .await
            .map_err(QueryError::io)?
            .ok_or(QueryError {
                code: "monitor_unavailable",
                exit: 3,
            })?;
        let value: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|_| QueryError::protocol())?;
        if value["protocol_version"] != 1 {
            return Err(QueryError {
                code: "incompatible_monitor",
                exit: 5,
            });
        }
        if value["request_id"] != request.request_id {
            return Err(QueryError::protocol());
        }
        Status::from_wire(value["status"].clone()).map_err(|_| QueryError::protocol())?;
        serde_json::from_value(value).map_err(|_| QueryError::protocol())
    })
    .await
    .unwrap_or(Err(QueryError {
        code: "query_timeout",
        exit: 4,
    }))
}

pub(super) async fn serve_request(
    mut s: Stream,
    tx: tokio::sync::mpsc::Sender<Incoming>,
) -> std::io::Result<()> {
    check_peer(&s)?;
    let frame = read_frame(&mut tokio::io::BufReader::new(&mut s), 1024 * 1024)
        .await?
        .ok_or_else(|| std::io::Error::other("empty request"))?;
    let req: Request =
        serde_json::from_slice(&frame).map_err(|_| std::io::Error::other("invalid request"))?;
    if req.protocol_version != 1 || req.request_id.is_empty() || req.request_id.len() > 128 {
        return Err(std::io::Error::other("invalid protocol"));
    }
    let (reply, rx) = oneshot::channel();
    tx.send(Incoming {
        request: req,
        reply,
    })
    .await
    .map_err(|_| std::io::Error::other("owner stopped"))?;
    let Outgoing { reply, written } = rx
        .await
        .map_err(|_| std::io::Error::other("owner stopped"))?;
    let mut bytes =
        serde_json::to_vec(&reply).map_err(|_| std::io::Error::other("reply serialization"))?;
    if bytes.len() > 1024 * 1024 {
        return Err(std::io::Error::other("reply limit exceeded"));
    }
    bytes.push(b'\n');
    s.write_all(&bytes).await?;
    // An error or expiry of the existing connection timeout drops the sender
    // without signalling success. This is write completion, not a peer ACK.
    if let Some(written) = written {
        let _ = written.send(());
    }
    Ok(())
}
