use super::Object;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf, process::Stdio};
use tokio::io::AsyncReadExt;

pub const PLUGIN_ID: &str = "herdr-idle-inhibitor";
const ROOT_ENV: &[&str] = &[
    "HOME",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "XDG_CONFIG_HOME",
    "XDG_STATE_HOME",
    "HERDR_CONFIG_PATH",
];
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Registration {
    pub endpoint: String,
    pub herdr_bin: PathBuf,
    pub plugin_root: PathBuf,
    pub env: BTreeMap<String, String>,
    pub desktop: String,
    pub bus: Option<String>,
}
impl Registration {
    pub fn from_env() -> anyhow::Result<Self> {
        Self::for_root(
            std::env::var("HERDR_BIN_PATH")?.into(),
            std::env::var("HERDR_PLUGIN_ROOT")?.into(),
            std::env::var("HERDR_SOCKET_PATH")?,
        )
    }
    pub fn for_root(
        herdr_bin: PathBuf,
        plugin_root: PathBuf,
        endpoint: String,
    ) -> anyhow::Result<Self> {
        let r = Self {
            endpoint,
            herdr_bin,
            plugin_root,
            env: ROOT_ENV
                .iter()
                .filter_map(|k| std::env::var(k).ok().map(|v| (k.to_string(), v)))
                .collect(),
            desktop: std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default(),
            bus: std::env::var("DBUS_SESSION_BUS_ADDRESS").ok(),
        };
        r.validate()?;
        Ok(r)
    }
    pub fn validate(&self) -> anyhow::Result<()> {
        self.validate_fields()?;
        anyhow::ensure!(
            self.herdr_bin.is_file(),
            "Herdr binary must exist at an absolute path"
        );
        Ok(())
    }

    // A previously accepted endpoint can still answer while its discovery
    // CLI is missing. Retain the exact root and retry only its absolute path.
    pub(crate) fn validate_inherited(&self) -> anyhow::Result<()> {
        self.validate_fields()?;
        match std::fs::metadata(&self.herdr_bin) {
            Ok(metadata) => anyhow::ensure!(metadata.is_file(), "Herdr binary must be a file"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }

    fn validate_fields(&self) -> anyhow::Result<()> {
        validate_endpoint(&self.endpoint)?;
        anyhow::ensure!(
            self.herdr_bin.is_absolute(),
            "Herdr binary path must be absolute"
        );
        anyhow::ensure!(
            self.plugin_root.is_absolute(),
            "plugin root must be absolute"
        );
        anyhow::ensure!(
            self.env.keys().all(|k| ROOT_ENV.contains(&k.as_str())),
            "unexpected registration environment"
        );
        anyhow::ensure!(
            self.env.values().all(|s| s.len() < 32768),
            "oversized registration"
        );
        // A queued registration can supply the first monitor's environment.
        // Reject invalid OS strings before it can select the session.
        anyhow::ensure!(
            !self.desktop.contains('\0')
                && !self.bus.as_deref().is_some_and(|s| s.contains('\0'))
                && self.env.values().all(|s| !s.contains('\0')),
            "invalid registration environment"
        );
        Ok(())
    }
    pub fn root_key(&self) -> String {
        format!("{}:{:?}", self.herdr_bin.display(), self.env)
    }

    pub(crate) async fn running_endpoints(&self) -> anyhow::Result<Vec<String>> {
        let bytes =
            bounded_command(&self.herdr_bin, &["session", "list", "--json"], &self.env).await?;
        let Object(list): Object<Sessions> = serde_json::from_slice(&bytes)?;
        let mut running = Vec::new();
        for Object(session) in list.sessions {
            if session.running {
                running.push(normalize_endpoint(&session.socket_path)?);
            } else {
                // A malformed entry invalidates the whole discovery, even if stopped.
                validate_endpoint(&session.socket_path)?;
            }
        }
        Ok(running)
    }

    pub(crate) async fn running_registrations(&self) -> anyhow::Result<Vec<Self>> {
        Ok(self
            .running_endpoints()
            .await?
            .into_iter()
            .map(|endpoint| Self {
                endpoint,
                ..self.clone()
            })
            .collect())
    }
}

#[derive(Deserialize)]
struct Session {
    #[serde(rename = "name")]
    _name: String,
    running: bool,
    socket_path: String,
}
#[derive(Deserialize)]
struct Sessions {
    sessions: Vec<Object<Session>>,
}

pub(super) fn root_command(
    bin: &std::path::Path,
    args: &[&str],
    env: &BTreeMap<String, String>,
) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(bin);
    command
        .args(args)
        .env_remove("HERDR_SOCKET_PATH")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    for key in ROOT_ENV {
        command.env_remove(key);
    }
    command.envs(env);
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("HERDR_PLUGIN_") {
            command.env_remove(k);
        }
    }
    command
}

pub(crate) async fn bounded_command(
    bin: &std::path::Path,
    args: &[&str],
    env: &BTreeMap<String, String>,
) -> anyhow::Result<Vec<u8>> {
    let mut child = root_command(bin, args, env).spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("no stdout"))?;
    let result = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        let mut bytes = Vec::new();
        stdout.take(1024 * 1024 + 1).read_to_end(&mut bytes).await?;
        anyhow::ensure!(bytes.len() <= 1024 * 1024, "command output too large");
        anyhow::ensure!(child.wait().await?.success(), "Herdr command failed");
        Ok::<_, anyhow::Error>(bytes)
    })
    .await;
    match result {
        Ok(Ok(v)) => Ok(v),
        other => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            match other {
                Ok(Err(e)) => Err(e),
                Err(e) => Err(e.into()),
                _ => unreachable!(),
            }
        }
    }
}

// Herdr uses an absolute local path even on Windows. The monitor's own
// per-user pipe is a different namespace and does not use this rule.
pub(crate) fn validate_endpoint(e: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !e.contains('\0') && !e.contains("://"),
        "endpoint must be local"
    );
    anyhow::ensure!(
        std::path::Path::new(e).is_absolute(),
        "endpoint must be an absolute local path"
    );
    #[cfg(windows)]
    anyhow::ensure!(
        !e.starts_with("\\\\") && !e.starts_with("//"),
        "remote UNC endpoint rejected"
    );
    Ok(())
}

pub fn normalize_endpoint(endpoint: &str) -> anyhow::Result<String> {
    validate_endpoint(endpoint)?;
    #[cfg(unix)]
    {
        let path = std::path::Path::new(endpoint);
        let parent = path
            .parent()
            .ok_or_else(|| anyhow::anyhow!("endpoint parent missing"))?;
        match std::fs::canonicalize(parent) {
            Ok(parent) => {
                let file = path
                    .file_name()
                    .ok_or_else(|| anyhow::anyhow!("endpoint filename missing"))?;
                Ok(parent.join(file).to_string_lossy().into_owned())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(endpoint.into()),
            Err(e) => Err(e.into()),
        }
    }
    #[cfg(windows)]
    {
        Ok(endpoint.into())
    } // Herdr names its pipe from this exact string; never case-fold it.
}

#[cfg(test)]
mod tests {
    use super::{Object, Sessions};
    use serde_json::json;

    #[test]
    fn inheritance_only_tolerates_a_missing_file_at_the_original_absolute_path() {
        let dir = crate::fixtures::tempdir();
        let socket = dir.path().join("peer.sock");
        let mut r = super::Registration {
            endpoint: socket.to_string_lossy().into_owned(),
            herdr_bin: dir.path().join("absent"),
            plugin_root: dir.path().into(),
            env: Default::default(),
            desktop: String::new(),
            bus: None,
        };
        assert!(r.validate().is_err());
        r.validate_inherited().unwrap();
        r.env.insert("PATH".into(), "replacement".into());
        assert!(r.validate_inherited().is_err());
        r.env.clear();
        r.endpoint = "https://remote".into();
        assert!(r.validate_inherited().is_err());
        r.endpoint = socket.to_string_lossy().into_owned();
        r.herdr_bin = "herdr".into();
        assert!(r.validate_inherited().is_err());
        r.herdr_bin = dir.path().into();
        assert!(r.validate_inherited().is_err());
    }

    #[test]
    fn discovery_accepts_additions_but_requires_named_session_fields() {
        let parse =
            |row| serde_json::from_value::<Object<Sessions>>(json!({"sessions":[row], "extra":1}));
        let session =
            json!({"name":"default", "running":true, "socket_path":"/local", "extra":true});
        assert!(parse(session.clone()).is_ok());
        for key in ["name", "running", "socket_path"] {
            let mut bad = session.clone();
            bad.as_object_mut().unwrap().remove(key);
            assert!(parse(bad.clone()).is_err(), "missing {key}");
            bad[key] = json!(42);
            assert!(parse(bad).is_err(), "mistyped {key}");
        }
        assert!(parse(json!(["default", true, "/local"])).is_err());
        assert!(serde_json::from_value::<Object<Sessions>>(json!([[]])).is_err());
    }
}
