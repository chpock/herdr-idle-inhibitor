//! Launch long-lived plugin processes outside the replaceable checkout.
use super::{ipc::DesktopSession, paths::Paths};
use crate::local::private_dir;
use std::{
    path::Path,
    process::{Command, Stdio},
};

pub(super) fn detached(binary: &Path, paths: &Paths) -> anyhow::Result<Command> {
    let session = DesktopSession::current();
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
    if let Some(config) = std::env::var_os("HERDR_CONFIG_PATH") {
        command.env("HERDR_CONFIG_PATH", config);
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
