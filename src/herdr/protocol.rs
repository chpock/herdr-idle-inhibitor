use super::Object;
use super::discovery::{PLUGIN_ID, Registration, bounded_command, validate_endpoint};
use crate::{local, model::Agent};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use std::{path::PathBuf, time::Duration};
use tokio::io::{AsyncWriteExt, BufReader};

pub(crate) const PEER_ATTEMPTS: usize = 8;

// A custom address learned from a hook may later be bound by an unrelated
// registry. Match the socket instance, not the plugin checkout or user ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, Deserialize)]
pub struct SocketId {
    #[cfg(unix)]
    file: (u64, u64, i64, i64),
    #[cfg(windows)]
    marker: (u32, u128),
}

impl SocketId {
    pub fn read(path: &str) -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let m = std::fs::symlink_metadata(path)?;
            Ok(Self {
                file: (m.dev(), m.ino(), m.ctime(), m.ctime_nsec()),
            })
        }
        #[cfg(windows)]
        {
            // Herdr writes PID:creation-time beside its named pipe.
            use std::io::{Error, ErrorKind, Read};
            let mut text = String::new();
            std::fs::File::open(path)?
                .take(64)
                .read_to_string(&mut text)?;
            let marker = text
                .split_once(':')
                .and_then(|(pid, stamp)| Some((pid.parse().ok()?, stamp.parse().ok()?)))
                .ok_or_else(|| Error::from(ErrorKind::InvalidData))?;
            Ok(Self { marker })
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Peer {
    pub address: String,
    pub identity: Option<SocketId>,
}
impl Peer {
    pub fn capture(address: String) -> Self {
        Self {
            identity: SocketId::read(&address).ok(),
            address,
        }
    }

    fn verify(&self) -> std::io::Result<()> {
        if Some(SocketId::read(&self.address)?) != self.identity {
            return Err(std::io::ErrorKind::NotFound.into());
        }
        Ok(())
    }
}

async fn request(
    endpoint: &Peer,
    method: &str,
    params: Value,
) -> anyhow::Result<(String, Vec<u8>)> {
    validate_endpoint(&endpoint.address)?;
    let id = uuid::Uuid::new_v4().to_string();
    tokio::time::timeout(Duration::from_secs(1), async {
        endpoint.verify()?;
        let mut stream = local::connect(&endpoint.address).await?;
        // Connect can yield. Do not send even the first request to a
        // replacement that appeared while the connection was being opened.
        endpoint.verify()?;
        let mut bytes = serde_json::to_vec(&json!({"id":id, "method":method, "params":params}))?;
        bytes.push(b'\n');
        stream.write_all(&bytes).await?;
        let frame = local::read_frame(&mut BufReader::new(stream), 8 * 1024 * 1024)
            .await?
            .ok_or_else(|| anyhow::anyhow!("empty response"))?;
        Ok((id, frame))
    })
    .await?
}

// Only these categories cross into monitor diagnostics. Never forward a
// server's error text or a deserializer's description of the offending value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    Absent,
    Unavailable,
    Timeout,
    Rejected,
    Invalid,
}

impl From<anyhow::Error> for Failure {
    fn from(error: anyhow::Error) -> Self {
        use std::io::ErrorKind;
        match error.downcast_ref::<std::io::Error>().map(|e| e.kind()) {
            Some(ErrorKind::NotFound | ErrorKind::ConnectionRefused) => Self::Absent,
            Some(ErrorKind::InvalidData) => Self::Invalid,
            _ if error.is::<tokio::time::error::Elapsed>() => Self::Timeout,
            _ => Self::Unavailable,
        }
    }
}

// A reply has exactly one of result or error. Serde's usual Option decoding
// would also treat an explicit null as an absent key.
fn present_object<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    input: D,
) -> Result<Option<T>, D::Error> {
    Object::deserialize(input).map(|Object(value)| Some(value))
}

#[derive(Deserialize)]
struct ErrorBody {
    #[serde(rename = "code")]
    _code: String,
    #[serde(rename = "message")]
    _message: String,
}

#[derive(Deserialize)]
#[serde(bound(deserialize = "T: Deserialize<'de>"))]
struct Envelope<T> {
    id: String,
    #[serde(default, deserialize_with = "present_object")]
    result: Option<T>,
    #[serde(default, deserialize_with = "present_object")]
    error: Option<ErrorBody>,
}

fn response<'a, T: Deserialize<'a>>(bytes: &'a [u8], id: &str) -> Result<T, Failure> {
    let Object(reply): Object<Envelope<T>> =
        serde_json::from_slice(bytes).map_err(|_| Failure::Invalid)?;
    if reply.id != id {
        return Err(Failure::Invalid);
    }
    match (reply.result, reply.error) {
        (Some(result), None) => Ok(result),
        (None, Some(_)) => Err(Failure::Rejected),
        _ => Err(Failure::Invalid),
    }
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum AgentsResult {
    #[serde(rename = "agent_list")]
    List { agents: Vec<Object<Agent>> },
}
pub(super) fn parse_agents(bytes: &[u8], id: &str) -> Result<Vec<Agent>, Failure> {
    let AgentsResult::List { agents } = response(bytes, id)?;
    Ok(agents.into_iter().map(|Object(agent)| agent).collect())
}

// Source is optional evidence for distinguishing an installation from a
// local relink. Its shape must not prevent normal monitoring.
#[derive(Deserialize)]
pub(super) struct ListedPlugin {
    plugin_id: String,
    pub(super) enabled: bool,
    plugin_root: String,
    #[serde(rename = "source", default, deserialize_with = "managed_source")]
    pub(super) managed: bool,
}

fn managed_source<'de, D: Deserializer<'de>>(input: D) -> Result<bool, D::Error> {
    let source = Value::deserialize(input)?;
    Ok(source.get("kind").and_then(Value::as_str) == Some("github")
        || source
            .get("resolved_commit")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty()))
}

#[derive(Debug, Clone, Deserialize)]
pub struct Plugin {
    pub plugin_id: String,
    pub enabled: bool,
    pub plugin_root: String,
    #[serde(default, deserialize_with = "plugin_source")]
    pub source: Option<PluginSource>,
}
#[derive(Debug, Clone, Deserialize, serde::Serialize)]
pub struct PluginSource {
    pub resolved_commit: Option<String>,
    pub installed_unix_ms: Option<u64>,
}

// A local installation can lack source metadata. A revision, when provided,
// must come from a named field rather than an array position.
fn plugin_source<'de, D: Deserializer<'de>>(input: D) -> Result<Option<PluginSource>, D::Error> {
    #[derive(Deserialize)]
    struct Source {
        kind: Option<String>,
        #[serde(flatten)]
        fields: PluginSource,
    }
    let Some(Object(source)) = Option::<Object<Source>>::deserialize(input)? else {
        return Ok(None);
    };
    // Unlike monitoring, publication must never treat an incomplete GitHub
    // record as evidence of a revisionless developer link.
    let revision = source.fields.resolved_commit.as_deref();
    if revision == Some("") || (source.kind.as_deref() == Some("github") && revision.is_none()) {
        return Err(serde::de::Error::custom("missing published revision"));
    }
    Ok(Some(source.fields))
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum PluginsResult {
    #[serde(rename = "plugin_list")]
    List { plugins: Vec<Object<ListedPlugin>> },
}
pub(super) fn parse_plugins(bytes: &[u8], id: &str) -> Result<Vec<ListedPlugin>, Failure> {
    let PluginsResult::List { plugins } = response(bytes, id)?;
    Ok(plugins.into_iter().map(|Object(plugin)| plugin).collect())
}
#[derive(Deserialize)]
#[serde(tag = "type")]
enum Ping {
    #[serde(rename = "pong")]
    Pong { version: String },
}
pub(super) fn parse_ping(bytes: &[u8], id: &str) -> Result<String, Failure> {
    let Ping::Pong { version } = response(bytes, id)?;
    // A version is untrusted display text, not a compatibility identifier.
    if version.is_empty() || version.len() > 64 || !version.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(Failure::Invalid);
    }
    Ok(version)
}

pub(crate) async fn version(endpoint: &Peer) -> Option<String> {
    let (id, frame) = request(endpoint, "ping", json!({})).await.ok()?;
    parse_ping(&frame, &id).ok()
}

pub(crate) async fn snapshot(endpoint: &Peer) -> Result<Vec<Agent>, Failure> {
    let (id, frame) = request(endpoint, "agent.list", json!({})).await?;
    parse_agents(&frame, &id)
}

async fn plugin_list(endpoint: &Peer) -> anyhow::Result<(String, Vec<u8>)> {
    request(endpoint, "plugin.list", json!({"plugin_id": PLUGIN_ID})).await
}

pub(crate) struct Installation {
    pub(crate) path: PathBuf,
    pub(crate) enabled: bool,
    pub(crate) managed: bool,
}

pub(crate) async fn installation_at(endpoint: &Peer) -> Result<Option<Installation>, Failure> {
    let (id, frame) = plugin_list(endpoint).await?;
    let plugins = parse_plugins(&frame, &id)?;
    let Some(plugin) = plugins.into_iter().find(|p| p.plugin_id == PLUGIN_ID) else {
        return Ok(None);
    };
    let path = PathBuf::from(plugin.plugin_root);
    if !path.is_absolute() {
        return Err(Failure::Invalid);
    }
    Ok(Some(Installation {
        path,
        enabled: plugin.enabled,
        managed: plugin.managed,
    }))
}

/// The controller selects a bounded, ordered set of distinct peers. A valid
/// empty list is authoritative; only failed or malformed replies allow fallback.
pub(crate) async fn installation(peers: &[Peer]) -> Result<Option<Installation>, Failure> {
    let mut failure = Failure::Unavailable;
    for endpoint in peers {
        match installation_at(endpoint).await {
            Ok(installation) => return Ok(installation),
            Err(error) => {
                // Don't mask an actual API error with an unreachable fallback.
                if !matches!(failure, Failure::Invalid | Failure::Rejected) {
                    failure = error;
                }
            }
        }
    }
    Err(failure)
}

// Publication accepts an untagged result from the CLI or the direct update
// peer. Do not relax the monitor's typed plugin_list check to match it.
fn published_plugin(value: Value) -> anyhow::Result<Option<Plugin>> {
    anyhow::ensure!(
        value.get("error").is_none(),
        "Herdr rejected update coordination"
    );
    let plugins = Vec::<Object<Plugin>>::deserialize(&value["result"]["plugins"])?;
    let Some(Object(plugin)) = plugins
        .into_iter()
        .find(|Object(p)| p.plugin_id == PLUGIN_ID)
    else {
        return Ok(None);
    };
    anyhow::ensure!(
        std::path::Path::new(&plugin.plugin_root).is_absolute(),
        "invalid installation root"
    );
    Ok(Some(plugin))
}

pub(crate) async fn endpoint_plugin(endpoint: &Peer) -> anyhow::Result<Option<Plugin>> {
    let (id, frame) = plugin_list(endpoint).await?;
    let value: Value = serde_json::from_slice(&frame)?;
    anyhow::ensure!(value["id"] == id, "mismatched update response");
    published_plugin(value)
}

pub(crate) async fn installed_plugin(base: &Registration) -> anyhow::Result<Option<Plugin>> {
    let bytes = bounded_command(
        &base.herdr_bin,
        &["plugin", "list", "--plugin", PLUGIN_ID, "--json"],
        &base.env,
    )
    .await?;
    published_plugin(serde_json::from_slice(&bytes)?)
}

pub(crate) enum Dispatch {
    Accepted,
    Rejected,
}

/// Herdr acknowledges dispatch, not the completion of the startup hook.
pub(crate) async fn start_monitor(endpoint: &Peer) -> Result<Dispatch, &'static str> {
    let (id, bytes) = request(
        endpoint,
        "plugin.action.invoke",
        json!({
            "plugin_id": PLUGIN_ID, "action_id": "start"
        }),
    )
    .await
    .map_err(|_| "launch unconfirmed (no dispatch reply)")?;
    let reply: Value = serde_json::from_slice(&bytes)
        .map_err(|_| "launch unconfirmed (invalid dispatch reply)")?;
    if reply["id"] != id {
        return Err("launch unconfirmed (unexpected dispatch reply)");
    }
    if reply.get("error").is_some() {
        return Ok(Dispatch::Rejected);
    }
    if !reply["result"].is_object() {
        return Err("launch unconfirmed (invalid dispatch reply)");
    }
    Ok(Dispatch::Accepted)
}
