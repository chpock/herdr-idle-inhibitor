use super::{
    ipc::{DesktopSession, Operation, Reply, query},
    paths::Paths,
};
use crate::{
    herdr::{
        discovery::Registration,
        protocol::{self, Failure, Peer},
    },
    local::private_dir,
};
use futures_util::{StreamExt, stream::FuturesOrdered};
use std::{
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

async fn verify_installation(r: &Registration) -> anyhow::Result<()> {
    let caller = Peer {
        address: r.endpoint.clone(),
        identity: r.socket_id,
    };
    let transient =
        |e: &Failure| matches!(e, Failure::Absent | Failure::Unavailable | Failure::Timeout);
    let mut result = protocol::installation_at(&caller).await;
    if result.as_ref().is_err_and(transient) {
        tokio::time::sleep(Duration::from_secs(1)).await;
        result = protocol::installation_at(&caller).await;
    }
    // A transport failure alone cannot authorize startup. Only then consult
    // siblings, without giving a newly-bound caller socket a second identity.
    // Discovery is bounded to two seconds and each plugin.list to one. Run
    // sibling checks together so even seven silent peers cost one timeout.
    if result.as_ref().is_err_and(transient) {
        let mut seen = std::collections::BTreeSet::from([caller.address]);
        let peers = r
            .running_endpoints()
            .await?
            .into_iter()
            .filter(|address| seen.insert(address.clone()))
            .take(protocol::PEER_ATTEMPTS - 1)
            .map(Peer::capture)
            .collect::<Vec<_>>();
        // Consume replies in discovery order: a fast positive must not override
        // a preceding disable, removal, malformed response or API rejection.
        let mut checks: FuturesOrdered<_> = peers.iter().map(protocol::installation_at).collect();
        while let Some(reply) = checks.next().await {
            result = reply;
            if !result.as_ref().is_err_and(transient) {
                break;
            }
        }
    }
    let plugin = result.map_err(|_| anyhow::anyhow!("cannot verify plugin enablement"))?;
    anyhow::ensure!(
        plugin.is_some_and(|p| p.enabled && p.path == r.plugin_root),
        "plugin disabled, absent or no longer installed here"
    );
    Ok(())
}

pub async fn ensure(r: Registration) -> anyhow::Result<Reply> {
    r.validate()?;
    let paths = Paths::get()?;
    let operation = Operation::RegisterAndRefresh {
        registration: r.clone(),
    };
    // Hooks racing a restart wait in their own Herdr process, never in a
    // persistent queue. The replacement is an ordinary singleton start.
    let _gate = super::update::activation_guard(&paths).await?;
    let reply = match query(&paths.endpoint, operation.clone()).await {
        Ok(reply) => reply,
        Err(e) if e.exit == 3 => {
            // A queued hook may outlive the server or an enabled installation.
            verify_installation(&r).await?;
            start(&paths, operation).await?
        }
        Err(e) => anyhow::bail!("monitor activation failed: {}", e.code),
    };
    accepted(reply)
}

fn accepted(reply: Reply) -> anyhow::Result<Reply> {
    if let Some(e) = &reply.error {
        anyhow::bail!("{}: {}", e.code, e.message);
    }
    Ok(reply)
}

async fn start(paths: &Paths, operation: Operation) -> anyhow::Result<Reply> {
    let source = std::env::current_exe()?;
    let image = super::cache::stage(&source, &paths.state)?;
    let mut command = detached(&image.path, paths, &DesktopSession::current())?;
    command
        .arg("_serve")
        .env("HERDR_IDLE_INHIBITOR_SOURCE_EXE", source);
    if let Some(config) = std::env::var_os("HERDR_CONFIG_PATH") {
        command.env("HERDR_CONFIG_PATH", config);
    }
    let mut child = command.spawn()?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        match query(&paths.endpoint, operation.clone()).await {
            Ok(reply) => return Ok(reply),
            Err(e) if e.exit == 3 => (),
            Err(e) => anyhow::bail!("monitor activation failed: {}", e.code),
        }
        // A race loser can have exited while the winner becomes ready.
        if child.try_wait()?.is_some() && tokio::time::Instant::now() >= deadline {
            anyhow::bail!("monitor startup failed");
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "monitor startup deadline expired"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Run long-lived processes outside the replaceable checkout.
pub(super) fn detached(
    binary: &Path,
    paths: &Paths,
    session: &DesktopSession,
) -> anyhow::Result<Command> {
    private_dir(&paths.state)?;
    let log = crate::diagnostics::open_log(&paths.state)?;
    let mut command = Command::new(binary);
    command
        .current_dir(&paths.state)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log));
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("HERDR_") {
            command.env_remove(key);
        }
    }
    command
        .env(
            "HERDR_PLUGIN_CONFIG_DIR",
            paths
                .config
                .parent()
                .ok_or_else(|| anyhow::anyhow!("missing plugin config directory"))?,
        )
        .env("XDG_CURRENT_DESKTOP", &session.desktop);
    if let Some(bus) = &session.bus {
        command.env("DBUS_SESSION_BUS_ADDRESS", bus);
    } else {
        command.env_remove("DBUS_SESSION_BUS_ADDRESS");
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe; no allocation or locks in the post-fork hook.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x00000008 | 0x08000000);
    }
    Ok(command)
}
