pub use super::config::SettingsPatch;
use crate::{
    herdr::discovery::Registration,
    local::{check_peer, connect, read_frame},
    status::{Issue, Status},
};
use interprocess::local_socket::tokio::Stream;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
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
    /// Only the Agents tab needs terminal metadata.
    GetAgents,
    RegisterAndRefresh {
        registration: Registration,
    },
    SetPaused {
        paused: bool,
    },
    ApplySettings {
        patch: SettingsPatch,
    },
    ReloadSettings,
    /// Sent only after Herdr's registry and installed bytes agree.
    Published {
        plugin_root: PathBuf,
        digest: String,
    },
    /// Private launch confirmation. Never used to initialize a process.
    CheckStart {
        endpoint: String,
        plugin_root: PathBuf,
        digest: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Reply {
    pub protocol_version: u32,
    pub request_id: String,
    pub status: serde_json::Value,
    pub error: Option<Issue>,
    pub details: Option<Details>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Details {
    /// Continuous interval observed by this monitor. Absent on older monitors.
    #[serde(default)]
    pub prevention_age_ms: Option<u64>,
    pub config: crate::runtime::config::Config,
    pub config_path: String,
    pub servers: Vec<ServerRow>,
    #[serde(default)]
    pub supports_agents: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents: Option<Vec<AgentRow>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentRow {
    /// Index into this reply's servers, not a persistent server identity.
    pub server: usize,
    pub session: String,
    pub terminal_id: String,
    pub labels: crate::model::AgentLabels,
}

/// The monitor has a desktop session even before it knows any Herdr servers.
/// An absent bus address must not be replaced by the installer's address.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesktopSession {
    pub desktop: String,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerRow {
    pub endpoint: String,
    /// An address can be reused before the next discovery pass.
    #[serde(default)]
    pub socket_id: Option<crate::herdr::protocol::SocketId>,
    pub version: Option<String>,
    pub current: bool,
    pub age_ms: Option<u64>,
}
pub(crate) struct Incoming {
    pub request: Request,
    pub reply: oneshot::Sender<Outgoing>,
}

pub(crate) struct Outgoing {
    pub reply: Reply,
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
    let Outgoing { reply } = rx
        .await
        .map_err(|_| std::io::Error::other("owner stopped"))?;
    let mut bytes = encode(reply)?;
    bytes.push(b'\n');
    s.write_all(&bytes).await?;
    Ok(())
}

fn encode(mut reply: Reply) -> std::io::Result<Vec<u8>> {
    let serialize = |reply: &Reply| {
        serde_json::to_vec(reply).map_err(|_| std::io::Error::other("reply serialization"))
    };
    let mut bytes = serialize(&reply)?;
    // The observation total remains authoritative. The UI reports incomplete
    // cards when fewer rows fit, rather than losing the entire status reply.
    while bytes.len() > 1024 * 1024 {
        let Some(rows) = reply
            .details
            .as_mut()
            .and_then(|d| d.agents.as_mut())
            .filter(|r| !r.is_empty())
        else {
            break;
        };
        rows.truncate(rows.len() / 2);
        bytes = serialize(&reply)?;
    }
    if bytes.len() > 1024 * 1024 {
        return Err(std::io::Error::other("reply limit exceeded"));
    }
    Ok(bytes)
}

#[test]
fn oversized_cards_preserve_status_and_fit_the_private_frame() {
    let row = AgentRow {
        server: 0,
        session: "default".into(),
        terminal_id: "terminal".into(),
        labels: crate::model::AgentLabels {
            title: "\"".repeat(512),
            ..Default::default()
        },
    };
    let reply = Reply {
        protocol_version: 1,
        request_id: "test".into(),
        error: None,
        status: serde_json::json!({"observation":{"working_agents_observed":1024}}),
        details: Some(Details {
            supports_agents: true,
            agents: Some(vec![row; 1024]),
            servers: vec![],
            config: Default::default(),
            config_path: String::new(),
            prevention_age_ms: None,
        }),
    };
    assert!(serde_json::to_vec(&reply).unwrap().len() > 1024 * 1024);
    let bytes = encode(reply).unwrap();
    assert!(bytes.len() <= 1024 * 1024);
    let decoded: Reply = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        decoded.status["observation"]["working_agents_observed"],
        1024
    );
    assert!((1..1024).contains(&decoded.details.unwrap().agents.unwrap().len()));
}
