use std::path::PathBuf;
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Paths {
    pub config: PathBuf,
    pub state: PathBuf,
    pub runtime: PathBuf,
    pub endpoint: String,
}
impl Paths {
    pub fn get() -> anyhow::Result<Self> {
        #[cfg(unix)]
        let runtime = std::fs::canonicalize("/tmp")?
            .join(format!("herdr-idle-inhibitor-{}", unsafe {
                libc::geteuid()
            }));
        #[cfg(target_os = "linux")]
        let (config, state) = {
            let home = PathBuf::from(
                std::env::var_os("HOME").ok_or_else(|| anyhow::anyhow!("HOME missing"))?,
            );
            (
                std::env::var_os("XDG_CONFIG_HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| home.join(".config"))
                    .join("herdr-idle-inhibitor/config.toml"),
                std::env::var_os("XDG_STATE_HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| home.join(".local/state"))
                    .join("herdr-idle-inhibitor"),
            )
        };
        #[cfg(target_os = "macos")]
        let (config, state) = {
            let home = directories::BaseDirs::new()
                .ok_or_else(|| anyhow::anyhow!("home missing"))?
                .home_dir()
                .to_path_buf();
            (
                home.join("Library/Application Support/herdr-idle-inhibitor/config.toml"),
                home.join("Library/Logs/herdr-idle-inhibitor"),
            )
        };
        #[cfg(windows)]
        let (config, state, runtime) = {
            let base = local_app_data()?.join("herdr-idle-inhibitor");
            (
                base.join("config.toml"),
                base.join("logs"),
                base.join("runtime"),
            )
        };
        #[cfg(unix)]
        let endpoint = runtime.join("control.sock").to_string_lossy().into_owned();
        #[cfg(windows)]
        let endpoint = format!("herdr-idle-inhibitor-{}", crate::local::windows::sid(None)?);
        let config = std::env::var_os("HERDR_IDLE_INHIBITOR_CONFIG")
            .map(PathBuf::from)
            .unwrap_or(config);
        let state = std::env::var_os("HERDR_IDLE_INHIBITOR_STATE")
            .map(PathBuf::from)
            .unwrap_or(state);
        anyhow::ensure!(
            config.is_absolute() && state.is_absolute(),
            "application paths must be absolute"
        );
        Ok(Self {
            config,
            state,
            runtime,
            endpoint,
        })
    }
}

#[cfg(windows)]
fn local_app_data() -> std::io::Result<PathBuf> {
    use std::{io, ptr};
    use windows_sys::Win32::{
        System::Com::CoTaskMemFree,
        UI::Shell::{FOLDERID_LocalAppData, SHGetKnownFolderPath},
    };

    // The shell allocates a wide string on success. Copy it before freeing it.
    let mut text = ptr::null_mut();
    let result =
        unsafe { SHGetKnownFolderPath(&FOLDERID_LocalAppData, 0, ptr::null_mut(), &mut text) };
    if result < 0 {
        return Err(io::Error::other("LocalAppData unavailable"));
    }
    let path = PathBuf::from(unsafe { widestring::U16CStr::from_ptr_str(text) }.to_os_string());
    unsafe {
        CoTaskMemFree(text.cast());
    }
    Ok(path)
}
