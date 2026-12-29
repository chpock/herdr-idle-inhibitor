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
        keep_hook_pipes_local()?;
        command.creation_flags(0x00000008 | 0x08000000);
    }
    Ok(command)
}

#[cfg(windows)]
fn keep_hook_pipes_local() -> std::io::Result<()> {
    use std::{io, os::windows::io::AsRawHandle};
    use windows_sys::Win32::{
        Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation},
        Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType},
    };

    // Redirecting the child's stdio to the log does not stop CreateProcess
    // from also copying inheritable pipe handles. Herdr waits for EOF on
    // both command outputs, not just for _ensure or _prepare_update to exit.
    for handle in [io::stdout().as_raw_handle(), io::stderr().as_raw_handle()] {
        // SAFETY: borrow the process's standard handles without closing them.
        // Only the inheritance flag changes; the hook can still report errors.
        if !handle.is_null()
            && unsafe { GetFileType(handle) } == FILE_TYPE_PIPE
            && unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}
