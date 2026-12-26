use super::{ipc, paths::Paths};
#[cfg(unix)]
use crate::local::check_socket;
use crate::local::{bind_private, private_dir};
use interprocess::local_socket::tokio::{Listener, prelude::*};
use std::{
    fs::{File, OpenOptions},
    path::Path,
};

pub struct Owner {
    listener: Listener,
    _lock: File,
    #[cfg(unix)]
    paths: Paths,
}
impl Owner {
    pub fn claim(paths: Paths) -> anyhow::Result<Option<Self>> {
        private_dir(&paths.runtime)?;
        let path = paths.runtime.join("owner.lock");
        let mut options = OpenOptions::new();
        options.create(true).read(true).write(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        }
        let lock = options.open(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let m = lock.metadata()?;
            anyhow::ensure!(
                m.is_file() && m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o077 == 0,
                "unsafe lock file"
            );
        }
        #[cfg(windows)]
        crate::local::windows::protect_path(&path)?;
        match lock.try_lock() {
            Ok(()) => (),
            Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        }
        #[cfg(unix)]
        {
            match std::fs::symlink_metadata(&paths.endpoint) {
                Ok(_) => {
                    check_socket(Path::new(&paths.endpoint))?;
                    std::fs::remove_file(&paths.endpoint)?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
        let listener = bind_private(&paths.endpoint)?;
        Ok(Some(Self {
            listener,
            _lock: lock,
            #[cfg(unix)]
            paths,
        }))
    }

    /// Accept only while this process owns the monitor socket. Slow or invalid
    /// clients lose their connection, not the shared listener.
    pub(crate) async fn serve(
        &self,
        tx: tokio::sync::mpsc::Sender<ipc::Incoming>,
    ) -> std::io::Result<()> {
        let permits = std::sync::Arc::new(tokio::sync::Semaphore::new(16));
        loop {
            let stream = self.listener.accept().await?;
            let Ok(permit) = permits.clone().try_acquire_owned() else {
                continue;
            };
            let tx = tx.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    ipc::serve_request(stream, tx),
                )
                .await;
            });
        }
    }
}
impl Drop for Owner {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            if check_socket(Path::new(&self.paths.endpoint)).is_ok() {
                let _ = std::fs::remove_file(&self.paths.endpoint);
            }
        }
    }
}

/// Stable coordination inode; never unlink a live lock to force ownership.
pub(crate) fn coordination_file(
    directory: &Path,
    name: &str,
    create: bool,
) -> anyhow::Result<File> {
    if create {
        private_dir(directory)?;
    }
    let path = directory.join(name);
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create(create)
        .truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let file = options.open(&path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = file.metadata()?;
        anyhow::ensure!(
            m.is_file() && m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o077 == 0,
            "unsafe coordination file"
        );
    }
    #[cfg(windows)]
    if create {
        crate::local::windows::protect_path(&path)?;
    }
    Ok(file)
}
