//! One tab command per Herdr state directory, shared across plugin registries.
use super::{cache::FILENAME, paths::herdr_state_dir};
use anyhow::{Context, ensure};
use std::{
    fs,
    io::{BufRead, Read},
    path::Path,
};

// Keep the number and the on-disk representation in sync at compile time.
// Only changes to the shared dispatcher warrant increasing this revision.
macro_rules! launcher_revision {
    ($revision:literal) => {
        const LAUNCHER_REVISION: u32 = $revision;
        static MARKER: &[u8] = concat!(
            "@HERDR_IDLE_INHIBITOR_LAUNCHER_REVISION=",
            stringify!($revision),
            "\0"
        )
        .as_bytes();
    };
}
launcher_revision!(1);

fn revision(mut file: impl Read) -> anyhow::Result<u32> {
    // Use the embedded record itself as the search key. A separate literal
    // prefix in the executable could be mistaken for a damaged second record.
    let marker = std::hint::black_box(MARKER);
    let prefix = &marker[..=marker.iter().position(|b| *b == b'=').unwrap()];
    let mut found = None;
    // A u32 needs at most ten decimal digits. Retain enough trailing bytes
    // across reads to recognize a record split anywhere between two chunks.
    let overlap = prefix.len() + 10;
    let mut buffer = [0u8; 65536];
    let mut buffered = 0;
    loop {
        let n = file.read(&mut buffer[buffered..])?;
        buffered += n;
        let keep = if n == 0 { 0 } else { buffered.min(overlap) };
        let mut remaining = &buffer[..buffered];
        while remaining.len() > keep {
            remaining.skip_until(prefix[0])?;
            if remaining.len() < keep {
                break;
            }
            if let Some(tail) = remaining.strip_prefix(&prefix[1..]) {
                let end = tail
                    .iter()
                    .take(11)
                    .position(|b| *b == 0)
                    .context("invalid launcher marker")?;
                ensure!(
                    tail[..end].iter().all(u8::is_ascii_digit),
                    "invalid launcher revision"
                );
                let value = std::str::from_utf8(&tail[..end])?.parse::<u32>()?;
                ensure!(
                    found.is_none_or(|old| old == value),
                    "conflicting launcher revisions"
                );
                found = Some(value);
            }
        }
        if n == 0 {
            break;
        }
        buffer.copy_within(buffered - keep..buffered, 0);
        buffered = keep;
    }
    found.context("unrecognized launcher")
}

pub(crate) fn publish() -> anyhow::Result<()> {
    let directory = herdr_state_dir().join("bin");
    ensure!(directory.is_absolute(), "relative launcher directory");
    publish_to(&directory, &std::env::current_exe()?)
}

fn publish_to(directory: &Path, source: &Path) -> anyhow::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(true).create(directory)?;
    let metadata = directory.symlink_metadata()?;
    ensure!(metadata.is_dir(), "invalid launcher directory");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o022 == 0,
            "unsafe launcher directory"
        );
    }
    // The monitor lock is per configuration, but two configurations can
    // Only the one-shot installer waits here, never the serving loop.
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let guard = options.open(directory.join(".herdr-idle-inhibitor.lock"))?;
    guard.lock()?;
    install(directory, source)
}

fn install(directory: &Path, source: &Path) -> anyhow::Result<()> {
    let target = directory.join(FILENAME);
    let existing = match target.symlink_metadata() {
        Ok(meta) => {
            ensure!(meta.is_file(), "unexpected launcher file type");
            if revision(fs::File::open(&target)?)? >= LAUNCHER_REVISION {
                return Ok(());
            }
            true
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };
    let mut staged = tempfile::NamedTempFile::new_in(directory)?;
    std::io::copy(&mut fs::File::open(source)?, &mut staged)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        staged
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(windows)]
    crate::local::windows::protect_path(staged.path())?;
    if existing {
        // Windows may briefly deny replacement while the tab command runs.
        // Retry the same staged file, without unlinking the working copy.
        #[cfg(windows)]
        for _ in 0..5 {
            match staged.persist(&target) {
                Ok(_) => return Ok(()),
                Err(e) if matches!(e.error.raw_os_error(), Some(5 | 32)) => {
                    staged = e.file;
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Err(e) => return Err(e.into()),
            }
        }
        staged.persist(target)?;
    } else {
        staged.persist_noclobber(target)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
