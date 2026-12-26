//! Access to the current user's files and local sockets. Protocols supply
//! their own endpoint rules, deadlines and frame sizes.
use interprocess::local_socket::{
    ListenerOptions, Name,
    tokio::{Listener, Stream, prelude::*},
};
use std::{io, path::Path};
use tokio::io::{AsyncRead, AsyncReadExt};

#[cfg(windows)]
pub(crate) mod windows;

pub(crate) fn private_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        match std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
        {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e),
        }
        let m = std::fs::symlink_metadata(path)?;
        if !m.is_dir() || m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o077 != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "unsafe application directory",
            ));
        }
    }
    #[cfg(windows)]
    {
        std::fs::create_dir_all(path)?;
        windows::protect_path(path)?;
    }
    Ok(())
}
#[cfg(unix)]
pub(crate) fn check_socket(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let m = std::fs::symlink_metadata(path)?;
    if !m.file_type().is_socket() || m.uid() != unsafe { libc::geteuid() } {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "unsafe socket owner/type",
        ));
    }
    Ok(())
}

/// The owner removes its own socket under the lock. Never let a dropped
/// listener reclaim a name that might already belong to a new owner.
pub(crate) fn bind_private(endpoint: &str) -> io::Result<Listener> {
    let options = ListenerOptions::new().name(local_name(endpoint)?);
    #[cfg(unix)]
    let options = options.reclaim_name(false);
    #[cfg(windows)]
    let options = {
        use interprocess::os::windows::local_socket::ListenerOptionsExt;
        options.security_descriptor(windows::descriptor()?)
    };
    let listener = options.create_tokio()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(endpoint, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(listener)
}

pub(crate) async fn connect(endpoint: &str) -> io::Result<Stream> {
    #[cfg(unix)]
    check_socket(Path::new(endpoint))?;
    let stream = Stream::connect(local_name(endpoint)?).await?;
    check_peer(&stream)?;
    Ok(stream)
}

pub(crate) async fn read_frame(
    reader: &mut (impl AsyncRead + Unpin),
    limit: usize,
) -> io::Result<Option<Vec<u8>>> {
    let mut bytes = Vec::new();
    let mut one = [0u8; 1];
    loop {
        if reader.read(&mut one).await? == 0 {
            return if bytes.is_empty() {
                Ok(None)
            } else {
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "truncated frame",
                ))
            };
        }
        if one[0] == b'\n' {
            return Ok(Some(bytes));
        }
        if bytes.len() >= limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "frame limit exceeded",
            ));
        }
        bytes.push(one[0]);
    }
}

fn local_name(endpoint: &str) -> io::Result<Name<'_>> {
    #[cfg(unix)]
    {
        endpoint.to_fs_name::<interprocess::local_socket::GenericFilePath>()
    }
    #[cfg(windows)]
    {
        endpoint.to_ns_name::<interprocess::local_socket::GenericNamespaced>()
    }
}

pub(crate) fn check_peer(stream: &Stream) -> io::Result<()> {
    #[cfg(unix)]
    {
        use interprocess::local_socket::traits::StreamCommon;
        let uid = stream.peer_creds()?.euid();
        // SAFETY: geteuid has no pointer arguments.
        if uid != Some(unsafe { libc::geteuid() }) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "peer is not current user",
            ));
        }
    }
    #[cfg(windows)]
    {
        use interprocess::local_socket::traits::StreamCommon;
        let pid = stream.peer_creds()?.pid().ok_or_else(|| {
            io::Error::new(io::ErrorKind::PermissionDenied, "peer PID unavailable")
        })?;
        if windows::sid(Some(pid))? != windows::sid(None)? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "peer is not current user",
            ));
        }
    }
    Ok(())
}
