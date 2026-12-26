use super::Object;
use super::discovery::{PLUGIN_ID, Registration, bounded_command, validate_endpoint};
use crate::{local, model::Agent};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use std::{path::PathBuf, time::Duration};
use tokio::io::{AsyncWriteExt, BufReader};

async fn request(endpoint: &str, method: &str, params: Value) -> anyhow::Result<(String, Vec<u8>)> {
    validate_endpoint(endpoint)?;
    let id = uuid::Uuid::new_v4().to_string();
    tokio::time::timeout(Duration::from_secs(1), async {
        let mut stream = local::connect(endpoint).await?;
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

// Publication verifies the source revision. A monitor checking whether the
// plugin is enabled must not depend on the shape of that extra metadata.
#[derive(Deserialize)]
pub(super) struct ListedPlugin {
    plugin_id: String,
    pub(super) enabled: bool,
    plugin_root: String,
}
#[derive(Debug, Clone, Deserialize)]
pub struct Plugin {
    pub plugin_id: String,
    pub enabled: bool,
    pub plugin_root: String,
    #[serde(default, deserialize_with = "plugin_source")]
    pub source: Option<PluginSource>,
}
#[derive(Debug, Clone, Deserialize)]
pub struct PluginSource {
    pub resolved_commit: Option<String>,
}

// A local installation can lack source metadata. A revision, when provided,
// must come from a named field rather than an array position.
fn plugin_source<'de, D: Deserializer<'de>>(input: D) -> Result<Option<PluginSource>, D::Error> {
    Option::<Object<PluginSource>>::deserialize(input).map(|source| source.map(|Object(s)| s))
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

pub(crate) async fn version(endpoint: &str) -> Option<String> {
    let (id, frame) = request(endpoint, "ping", json!({})).await.ok()?;
    parse_ping(&frame, &id).ok()
}

pub(crate) async fn snapshot(endpoint: &str) -> Result<Vec<Agent>, Failure> {
    let (id, frame) = request(endpoint, "agent.list", json!({})).await?;
    parse_agents(&frame, &id)
}

async fn plugin_list(endpoint: &str) -> anyhow::Result<(String, Vec<u8>)> {
    request(endpoint, "plugin.list", json!({"plugin_id": PLUGIN_ID})).await
}

async fn installation_at(endpoint: &str) -> Result<Option<(PathBuf, bool)>, Failure> {
    let (id, frame) = plugin_list(endpoint).await?;
    let plugins = parse_plugins(&frame, &id)?;
    let Some(plugin) = plugins.into_iter().find(|p| p.plugin_id == PLUGIN_ID) else {
        return Ok(None);
    };
    let path = PathBuf::from(plugin.plugin_root);
    if !path.is_absolute() {
        return Err(Failure::Invalid);
    }
    Ok(Some((path, plugin.enabled)))
}

/// Registered endpoints are already in freshness order. A valid empty list is
/// authoritative; only a failed call or malformed reply allows another peer.
pub(crate) async fn installation(
    mut registered: Vec<String>,
    discovered: &[String],
) -> Result<Option<(PathBuf, bool)>, Failure> {
    for endpoint in discovered {
        if !registered.contains(endpoint) {
            registered.push(endpoint.clone());
        }
    }
    let mut failure = Failure::Unavailable;
    for endpoint in registered.into_iter().take(8) {
        match installation_at(&endpoint).await {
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

pub(crate) async fn endpoint_plugin(endpoint: &str) -> anyhow::Result<Option<Plugin>> {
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
