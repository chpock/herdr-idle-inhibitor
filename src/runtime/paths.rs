use sha2::{Digest, Sha256};
use std::{
    env,
    ffi::OsString,
    path::{Component, Path, PathBuf},
};

const PLUGIN_ID: &str = "herdr-idle-inhibitor";

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Paths {
    pub config: PathBuf,
    pub state: PathBuf,
    pub runtime: PathBuf,
    pub endpoint: String,
}
impl Paths {
    pub fn get() -> anyhow::Result<Self> {
        let config_dir = plugin_config_dir()?;
        let registry_id = registry_id(&config_dir);
        let config = config_dir.join("config.toml");

        // Herdr's plugin-state base can be shared by configuration roots, so
        // key this plugin's logs and update cache by the selected registry too.
        let state_base = canonical_directory(&herdr_state_dir().join("plugins").join(PLUGIN_ID))?;
        let state = state_base.join(&registry_id);

        #[cfg(unix)]
        let runtime = std::fs::canonicalize("/tmp")?
            .join(format!("herdr-idle-inhibitor-{}", unsafe {
                libc::geteuid()
            }))
            .join(&registry_id);
        #[cfg(windows)]
        let runtime = local_app_data()?
            .join("herdr-idle-inhibitor/runtime")
            .join(&registry_id);

        #[cfg(unix)]
        let endpoint = runtime.join("control.sock").to_string_lossy().into_owned();
        #[cfg(windows)]
        let endpoint = format!(
            "herdr-idle-inhibitor-{}-{registry_id}",
            crate::local::windows::sid(None)?
        );

        anyhow::ensure!(
            config.is_absolute() && state.is_absolute() && runtime.is_absolute(),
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

fn plugin_config_dir() -> anyhow::Result<PathBuf> {
    let dir = env::var_os("HERDR_PLUGIN_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| herdr_config_dir().join("plugins/config").join(PLUGIN_ID));
    canonical_directory(&dir)
}

#[cfg(target_os = "linux")]
pub(crate) fn kde_config_tag() -> anyhow::Result<Option<String>> {
    let home = env::var_os("HOME").map(PathBuf::from);
    Ok(kde_tag_for(&plugin_config_dir()?, home.as_deref()))
}

#[cfg(target_os = "linux")]
fn kde_tag_for(config_dir: &Path, home: Option<&Path>) -> Option<String> {
    // Only the KDE label has a fixed default. Keep XDG settings lookup above:
    // monitors on the same KDE bus can have different XDG_CONFIG_HOME values.
    // If each treated its own directory as the default, PowerDevil would see
    // identical requests and apply the same saved choice to both monitors.
    if let Some(home) = home.filter(|path| path.is_absolute()) {
        let standard = home.join(".config/herdr/plugins/config").join(PLUGIN_ID);
        // An inaccessible default must not prevent a custom request.
        if canonical_directory(&standard).is_ok_and(|dir| dir == config_dir) {
            return None;
        }
    }
    Some(registry_id(config_dir)[..12].to_owned())
}

// Hook and popup processes receive the exact directory from Herdr. A
// standalone query targets ordinary Herdr regardless of the plugin's build
// profile. A development Herdr can be selected via HERDR_PLUGIN_CONFIG_DIR.
fn herdr_app_dir_name() -> &'static str {
    "herdr"
}

#[cfg(not(windows))]
fn herdr_config_dir() -> PathBuf {
    if let Ok(dir) = env::var("XDG_CONFIG_HOME") {
        return PathBuf::from(dir).join(herdr_app_dir_name());
    }
    if let Ok(home) = env::var("HOME") {
        return PathBuf::from(home)
            .join(".config")
            .join(herdr_app_dir_name());
    }
    env::temp_dir().join(herdr_app_dir_name())
}

#[cfg(windows)]
fn herdr_config_dir() -> PathBuf {
    if let Ok(dir) = env::var("XDG_CONFIG_HOME") {
        return PathBuf::from(dir).join(herdr_app_dir_name());
    }
    if let Ok(dir) = env::var("APPDATA") {
        return PathBuf::from(dir).join(herdr_app_dir_name());
    }
    if let Ok(profile) = env::var("USERPROFILE") {
        return PathBuf::from(profile)
            .join("AppData/Roaming")
            .join(herdr_app_dir_name());
    }
    if let Ok(home) = env::var("HOME") {
        return PathBuf::from(home)
            .join(".config")
            .join(herdr_app_dir_name());
    }
    env::temp_dir().join(herdr_app_dir_name())
}

#[cfg(not(windows))]
pub(crate) fn herdr_state_dir() -> PathBuf {
    if let Ok(dir) = env::var("XDG_STATE_HOME") {
        return PathBuf::from(dir).join(herdr_app_dir_name());
    }
    if let Ok(home) = env::var("HOME") {
        return PathBuf::from(home)
            .join(".local/state")
            .join(herdr_app_dir_name());
    }
    env::temp_dir().join(format!("{}-state", herdr_app_dir_name()))
}

#[cfg(windows)]
pub(crate) fn herdr_state_dir() -> PathBuf {
    if let Ok(dir) = env::var("XDG_STATE_HOME") {
        return PathBuf::from(dir).join(herdr_app_dir_name());
    }
    if let Ok(dir) = env::var("LOCALAPPDATA") {
        return PathBuf::from(dir).join(herdr_app_dir_name());
    }
    if let Ok(profile) = env::var("USERPROFILE") {
        return PathBuf::from(profile)
            .join("AppData/Local")
            .join(herdr_app_dir_name());
    }
    if let Ok(home) = env::var("HOME") {
        return PathBuf::from(home)
            .join(".local/state")
            .join(herdr_app_dir_name());
    }
    env::temp_dir().join(format!("{}-state", herdr_app_dir_name()))
}

/// Resolve existing symlinks without creating a missing registry directory.
fn canonical_directory(path: &Path) -> anyhow::Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()?.join(path)
    };
    // Resolve the existing prefix before interpreting `..`: a symlink's
    // parent is the parent of its target, not the directory of the link.
    let mut unresolved = Vec::<OsString>::new();
    let mut candidate = absolute.as_path();
    loop {
        match std::fs::canonicalize(candidate) {
            Ok(mut resolved) => {
                anyhow::ensure!(
                    std::fs::metadata(&resolved)?.is_dir(),
                    "application path is not a directory"
                );
                for name in unresolved.iter().rev() {
                    if name == ".." {
                        resolved.pop();
                    } else {
                        resolved.push(name);
                    }
                }
                return Ok(resolved);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let Some(component @ (Component::Normal(_) | Component::ParentDir)) =
                    candidate.components().next_back()
                else {
                    return Err(error.into());
                };
                unresolved.push(component.as_os_str().to_os_string());
                candidate = candidate
                    .parent()
                    .ok_or_else(|| anyhow::anyhow!("cannot resolve application directory"))?;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

/// A 128-bit digest keeps Unix socket names short and paths stable per registry.
fn registry_id(config_dir: &Path) -> String {
    let mut hash = Sha256::new();
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        hash.update(config_dir.as_os_str().as_bytes());
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        for unit in config_dir.as_os_str().encode_wide() {
            hash.update(unit.to_le_bytes());
        }
    }
    let digest = hash.finalize();
    let mut id = String::with_capacity(32);
    for byte in &digest[..16] {
        use std::fmt::Write as _;
        write!(id, "{byte:02x}").unwrap();
    }
    id
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn only_the_home_registry_omits_the_kde_tag() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let registry = |base: &Path| base.join("herdr/plugins/config").join(PLUGIN_ID);
    let default = registry(&home.join(".config"));
    let work = registry(&home.join("work"));
    let dev = registry(&home.join("dev"));
    assert_eq!(kde_tag_for(&default, Some(&home)), None);
    assert!(kde_tag_for(&default, None).is_some());
    let label = kde_tag_for(&work, Some(&home)).unwrap();
    assert_eq!(label, &registry_id(&work)[..12]);
    assert_ne!(kde_tag_for(&dev, Some(&home)), Some(label));
    assert!(!default.exists());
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
