use super::{
    ipc::{DesktopSession, Operation, Reply, query},
    paths::Paths,
};
use crate::{herdr::discovery::Registration, local::private_dir};
use std::{
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

pub async fn ensure(r: Registration) -> anyhow::Result<Reply> {
    r.validate()?;
    let paths = Paths::get()?;
    let operation = Operation::RegisterAndRefresh {
        registration: r.clone(),
    };
    // Keep live refreshes off disk. A connection first admitted during an
    // update also needs to survive an independent exit before handoff: the
    // updater may have to restart from a snapshot taken before this hook.
    let mut admitted = None;
    if super::update::pending(&paths)? {
        match query(&paths.endpoint, operation.clone()).await {
            Ok(reply) => {
                let reply = accepted(reply)?;
                if !reply.registration_added {
                    return Ok(reply);
                }
                admitted = Some(reply);
            }
            Err(e) if matches!(e.exit, 3 | 4) => (),
            Err(e) => anyhow::bail!("monitor activation failed: {}", e.code),
        }
    }
    let Some(_activation) = super::update::activation_guard(&paths, &r).await? else {
        if let Some(reply) = admitted {
            return Ok(reply);
        }
        anyhow::bail!("Update in progress; monitoring will resume automatically");
    };
    // The update may have finished while queue.lock was busy. In that
    // case register under the shared gate with the owner that survived.
    let reply = match query(&paths.endpoint, operation.clone()).await {
        Ok(reply) => reply,
        Err(e) if e.exit == 3 => start(&paths, operation).await?,
        Err(e) => anyhow::bail!("monitor activation failed: {}", e.code),
    };
    let reply = accepted(reply)?;
    super::update::replay_pending(&paths).await?;
    Ok(reply)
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

/// Ordinary startup, replacement and recovery must all leave the checkout
/// and use the selected session, not an installer's unrelated desktop bus.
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
        .env("HERDR_IDLE_INHIBITOR_CONFIG", &paths.config)
        .env("HERDR_IDLE_INHIBITOR_STATE", &paths.state)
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
