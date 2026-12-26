use super::discovery::{PLUGIN_ID, Registration, bounded_command, validate_endpoint};
use crate::{local, model::Agent};
use serde::Deserialize;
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

#[derive(Deserialize)]
struct Envelope<T> {
    id: String,
    result: T,
}
#[derive(Deserialize)]
#[serde(tag = "type")]
enum AgentsResult {
    #[serde(rename = "agent_list")]
    List { agents: Vec<Agent> },
}
pub(super) fn parse_agents(bytes: &[u8], id: &str) -> anyhow::Result<Vec<Agent>> {
    let e: Envelope<AgentsResult> = serde_json::from_slice(bytes)?;
    anyhow::ensure!(e.id == id, "mismatched request identity");
    let AgentsResult::List { agents } = e.result;
    Ok(agents)
}
#[derive(Debug, Clone, Deserialize)]
pub struct Plugin {
    pub plugin_id: String,
    pub enabled: bool,
    pub plugin_root: String,
    #[serde(default)]
    pub source: Option<PluginSource>,
}
#[derive(Debug, Clone, Deserialize)]
pub struct PluginSource {
    pub resolved_commit: Option<String>,
}
#[derive(Deserialize)]
#[serde(tag = "type")]
enum PluginsResult {
    #[serde(rename = "plugin_list")]
    List { plugins: Vec<Plugin> },
}
pub(super) fn parse_plugins(bytes: &[u8], id: &str) -> anyhow::Result<Vec<Plugin>> {
    let e: Envelope<PluginsResult> = serde_json::from_slice(bytes)?;
    anyhow::ensure!(e.id == id, "mismatched request identity");
    let PluginsResult::List { plugins } = e.result;
    Ok(plugins)
}
#[derive(Deserialize)]
#[serde(tag = "type")]
enum Ping {
    #[serde(rename = "pong")]
    Pong { version: String },
}
pub(super) fn parse_ping(bytes: &[u8], id: &str) -> anyhow::Result<String> {
    let e: Envelope<Ping> = serde_json::from_slice(bytes)?;
    anyhow::ensure!(e.id == id, "mismatched ping");
    let Ping::Pong { version } = e.result;
    anyhow::ensure!(version == "0.9.3", "unqualified Herdr version");
    Ok(version)
}

/// Reuse the qualified version only while the caller's observation remains valid.
pub(crate) async fn snapshot(
    endpoint: &str,
    version: Option<String>,
) -> anyhow::Result<(Vec<Agent>, String)> {
    let version = match version {
        Some(version) => version,
        None => {
            let (id, frame) = request(endpoint, "ping", json!({})).await?;
            parse_ping(&frame, &id)?
        }
    };
    let (id, frame) = request(endpoint, "agent.list", json!({})).await?;
    Ok((parse_agents(&frame, &id)?, version))
}

async fn plugin_list(endpoint: &str) -> anyhow::Result<(String, Vec<u8>)> {
    request(endpoint, "plugin.list", json!({"plugin_id": PLUGIN_ID})).await
}

fn our_plugin(plugins: Vec<Plugin>) -> Option<Plugin> {
    plugins
        .into_iter()
        .find(|plugin| plugin.plugin_id == PLUGIN_ID)
}

/// Registered endpoints are already in freshness order. A valid empty list is
/// authoritative; only a failed call or malformed reply allows another peer.
pub(crate) async fn installation(
    mut registered: Vec<String>,
    discovered: &[String],
) -> anyhow::Result<Option<(PathBuf, bool)>> {
    for endpoint in discovered {
        if !registered.contains(endpoint) {
            registered.push(endpoint.clone());
        }
    }
    for endpoint in registered.into_iter().take(8) {
        if let Ok((id, frame)) = plugin_list(&endpoint).await
            && let Ok(plugins) = parse_plugins(&frame, &id)
        {
            let Some(plugin) = our_plugin(plugins) else {
                return Ok(None);
            };
            let path = PathBuf::from(plugin.plugin_root);
            anyhow::ensure!(path.is_absolute(), "invalid installation root");
            return Ok(Some((path, plugin.enabled)));
        }
    }
    anyhow::bail!("no installation endpoint answered")
}

// Publication accepts an untagged result from the CLI or the direct update
// peer. Do not relax the monitor's typed plugin_list check to match it.
fn published_plugin(value: Value) -> anyhow::Result<Option<Plugin>> {
    Ok(our_plugin(serde_json::from_value(
        value["result"]["plugins"].clone(),
    )?))
}

pub(crate) async fn endpoint_plugin(endpoint: &str) -> anyhow::Result<Option<Plugin>> {
    let (id, frame) = plugin_list(endpoint).await?;
    let value: Value = serde_json::from_slice(&frame)?;
    anyhow::ensure!(
        value["id"] == id && value.get("error").is_none(),
        "Herdr rejected update coordination"
    );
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
