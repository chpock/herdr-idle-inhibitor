//! The shared launcher resolves the installed plugin for every poll. Only the
//! installed `_indicator` understands its monitor's private protocol.
use crate::herdr::{
    discovery::{PLUGIN_ID, normalize_endpoint},
    protocol::{self, Peer, SocketId},
};
use crate::{
    runtime::{
        cache,
        ipc::{self, Operation},
        paths::Paths,
    },
    status::Status,
    ui,
};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, process::Command};

pub async fn dispatch() -> Option<String> {
    // Bound BOTH stages together, leaving headroom for Herdr's 3 s timeout.
    tokio::time::timeout(Duration::from_millis(2500), launch())
        .await
        .ok()?
}

async fn launch() -> Option<String> {
    let socket = std::env::var("HERDR_SOCKET_PATH").ok()?;
    let peer = Peer::capture(normalize_endpoint(&socket).ok()?);
    let plugin = protocol::installation(std::slice::from_ref(&peer))
        .await
        .ok()??;
    if !plugin.enabled || SocketId::read(&peer.address).ok()? != peer.identity? {
        return None;
    }
    let mut command = Command::new(cache::installed(&plugin.path));
    command
        .arg("_indicator")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if let Some(config) = standard_root(Path::new(&socket)) {
        // Login shells may redirect XDG_CONFIG_HOME away from the calling server.
        command.env(
            "HERDR_PLUGIN_CONFIG_DIR",
            config.join("plugins/config").join(PLUGIN_ID),
        );
    }
    let mut child = command.spawn().ok()?;
    let mut bytes = Vec::new();
    child
        .stdout
        .take()?
        .take(65)
        .read_to_end(&mut bytes)
        .await
        .ok()?;
    if bytes.len() > 64
        || !child.wait().await.ok()?.success()
        || SocketId::read(&peer.address).ok()? != peer.identity?
    {
        return None;
    }
    let label = std::str::from_utf8(&bytes).ok()?.strip_suffix('\n')?;
    let token = label.strip_prefix("☕ ")?;
    match token.strip_suffix('!').unwrap_or(token) {
        "ON" | "OFF" | "PAUSED" | "PENDING" | "DECLINED" | "FAILED" | "HELD" | "UNKNOWN" => {
            Some(label.to_owned())
        }
        _ => None,
    }
}

// Interpret the original spelling, before resolving symlinks. A nonstandard
// address only supplies a candidate via the environment, never proof of scope.
fn standard_root(socket: &Path) -> Option<&Path> {
    if !socket.ends_with("herdr.sock") {
        return None;
    }
    let dir = socket.parent()?;
    if let Some(sessions) = dir.parent().filter(|p| p.ends_with("sessions")) {
        return sessions.parent().filter(|root| root.ends_with("herdr"));
    }
    dir.ends_with("herdr").then_some(dir)
}

pub async fn sample() -> Option<String> {
    let address = normalize_endpoint(&std::env::var("HERDR_SOCKET_PATH").ok()?).ok()?;
    let identity = SocketId::read(&address).ok()?;
    let paths = Paths::get().ok()?;
    let reply = ipc::query(&paths.endpoint, Operation::GetStatus { details: true })
        .await
        .ok()?;
    // Two registries can link the same checkout. Never accept an answer on
    // the basis of a path alone, even when it looks like a standard address.
    if reply.error.is_some()
        || !reply
            .details?
            .servers
            .iter()
            .any(|s| s.endpoint == address && s.socket_id == Some(identity))
    {
        return None;
    }
    let status = Status::from_wire(reply.status).ok()?;
    Some(ui::indicator_label(&status))
}
