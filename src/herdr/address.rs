//! Herdr addresses identify both a local endpoint and the server observed there.
//! The monitor's own control socket follows different naming rules.
use serde::{Deserialize, Serialize};
use std::{io, path::Path};

pub(super) fn validate_endpoint(endpoint: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !endpoint.contains('\0') && !endpoint.contains("://"),
        "endpoint must be local"
    );
    anyhow::ensure!(
        Path::new(endpoint).is_absolute(),
        "endpoint must be an absolute local path"
    );
    #[cfg(windows)]
    anyhow::ensure!(
        !endpoint.starts_with("\\\\") && !endpoint.starts_with("//"),
        "remote UNC endpoint rejected"
    );
    Ok(())
}

pub fn normalize_endpoint(endpoint: &str) -> anyhow::Result<String> {
    validate_endpoint(endpoint)?;
    #[cfg(unix)]
    {
        let path = Path::new(endpoint);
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
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(endpoint.into()),
            Err(e) => Err(e.into()),
        }
    }
    #[cfg(windows)]
    {
        // Herdr names its pipe from this exact string; never case-fold it.
        Ok(endpoint.into())
    }
}

// A custom address learned from a hook may later be bound by an unrelated
// registry. Match the socket instance, not the plugin checkout or user ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SocketId {
    #[cfg(unix)]
    file: (u64, u64, i64, i64),
    #[cfg(windows)]
    marker: (u32, u64),
}

impl SocketId {
    pub fn read(path: &str) -> io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let m = std::fs::symlink_metadata(path)?;
            Ok(Self {
                file: (m.dev(), m.ino(), m.ctime(), m.ctime_nsec()),
            })
        }
        #[cfg(windows)]
        {
            // Herdr writes PID:Unix-nanoseconds. Serde's tagged IPC decoder rejects u128.
            use io::{Error, ErrorKind, Read};
            let mut text = String::new();
            std::fs::File::open(path)?
                .take(64)
                .read_to_string(&mut text)?;
            let marker = text
                .split_once(':')
                .and_then(|(pid, stamp)| Some((pid.parse().ok()?, stamp.parse().ok()?)))
                .ok_or_else(|| Error::from(ErrorKind::InvalidData))?;
            Ok(Self { marker })
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Peer {
    pub address: String,
    pub identity: Option<SocketId>,
    /// Display hint from session.list only; never used for routing or identity.
    pub session: String,
}
impl Peer {
    pub(crate) fn capture(address: String) -> Self {
        Self {
            identity: SocketId::read(&address).ok(),
            session: String::new(),
            address,
        }
    }

    pub(crate) fn superseded_by(&self, registered: Option<SocketId>) -> bool {
        registered != self.identity
            && registered.is_some()
            && registered == SocketId::read(&self.address).ok()
    }

    fn verify(&self) -> io::Result<()> {
        if Some(SocketId::read(&self.address)?) != self.identity {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(())
    }

    pub(super) async fn connect(&self) -> io::Result<interprocess::local_socket::tokio::Stream> {
        self.verify()?;
        let stream = crate::local::connect(&self.address).await?;
        // Connect can yield. Do not send even the first request to a
        // replacement that appeared while the connection was being opened.
        self.verify()?;
        Ok(stream)
    }
}
