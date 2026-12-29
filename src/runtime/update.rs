//! The running monitor checks its own installation. Only Herdr runs Start.
use super::{
    cache::{self, Stamp, fingerprint},
    ipc::{self, Operation},
    paths::Paths,
    singleton::coordination_file,
};
use crate::herdr::{
    discovery::Registration,
    protocol::{Dispatch, Peer, Plugin, endpoint_plugin, installed_plugin, start_monitor},
};
use anyhow::Context;
use std::{
    io,
    path::{Path, PathBuf},
    time::Duration,
};
mod publication;
pub use publication::Publication;

#[derive(Debug)]
struct Sample {
    path: PathBuf,
    stamp: Stamp,
    digest: String,
    expires: u64,
}

#[derive(Debug)]
pub struct SourceTracker {
    loaded: String,
    sample: Option<Sample>,
    reads: u64,
}
impl SourceTracker {
    pub fn new(loaded: String) -> Self {
        Self {
            loaded,
            sample: None,
            reads: 0,
        }
    }
    pub fn fingerprints_read(&self) -> u64 {
        self.reads
    }

    // Metadata is a fast change signal, not a content identity. Only a
    // successful read starts a new interval; hits must not extend it.
    fn changed(&mut self, path: &Path, now: u64) -> anyhow::Result<Option<String>> {
        self.sample_at(path, Stamp::read(path)?, now)
    }
    fn sample_at(&mut self, path: &Path, stamp: Stamp, now: u64) -> anyhow::Result<Option<String>> {
        if !self
            .sample
            .as_ref()
            .is_some_and(|s| s.path == path && s.stamp == stamp && now < s.expires)
        {
            self.sample = Some(Sample {
                path: path.into(),
                stamp,
                digest: fingerprint(path)?,
                expires: now.saturating_add(60_000),
            });
            self.reads += 1;
        }
        let digest = &self.sample.as_ref().unwrap().digest;
        Ok((digest != &self.loaded).then(|| digest.clone()))
    }

    pub(crate) async fn check(
        &mut self,
        paths: &Paths,
        registration: Registration,
        peers: Vec<Peer>,
        expected: Option<String>,
    ) -> anyhow::Result<Option<Candidate>> {
        let root = registration.plugin_root.clone();
        let path = cache::installed(&root);
        let Some(digest) = self.changed(&path, crate::clock::now_ms())? else {
            return Ok(None);
        };
        if expected.as_ref().is_some_and(|d| d != &digest) {
            return Ok(None);
        }
        for endpoint in peers {
            let plugin = match endpoint_plugin(&endpoint).await {
                Err(_) => continue,
                Ok(None) => return Ok(None),
                Ok(Some(plugin)) => plugin,
            };
            if !plugin.enabled
                || Path::new(&plugin.plugin_root) != root
                || (revision(&plugin).is_some() && expected.is_none())
            {
                return Ok(None);
            }
            // Check both the Herdr command target and the exact executable
            // that ordinary bootstrap will run outside the checkout.
            probe(&path).await?;
            let state = paths.state.clone();
            let source = path.clone();
            let staged =
                tokio::task::spawn_blocking(move || cache::stage(&source, &state)).await??;
            anyhow::ensure!(digest == staged.digest, "executable changed during staging");
            probe(&staged.path).await?;
            let gate = activation_guard(paths).await?;
            // A server can still advertise the previous enablement after the
            // installer has published a disabled registry entry. Check that
            // entry as well as the server that will actually run Start.
            let Some(row) = installed_plugin(&registration).await? else {
                return Ok(None);
            };
            if !row.enabled
                || Path::new(&row.plugin_root) != root
                || revision(&row) != revision(&plugin)
            {
                return Ok(None);
            }
            let Some(current) = endpoint_plugin(&endpoint).await? else {
                return Ok(None);
            };
            if !current.enabled
                || Path::new(&current.plugin_root) != root
                || revision(&current) != revision(&plugin)
                || fingerprint(&path)? != digest
            {
                return Ok(None);
            }
            return Ok(Some(Candidate {
                revision: revision(&current).map(str::to_owned),
                endpoint,
                root,
                digest,
                gate,
            }));
        }
        Ok(None)
    }
}

fn revision(plugin: &Plugin) -> Option<&str> {
    plugin.source.as_ref()?.resolved_commit.as_deref()
}

/// Serialize the last image check and native shutdown with bootstrap. Herdr's
/// own _ensure needs this lock and must never wait on the retiring process.
pub(crate) async fn activation_guard(paths: &Paths) -> anyhow::Result<std::fs::File> {
    let file = coordination_file(&paths.runtime, "activation.lock", true)?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => (),
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "monitor activation is busy"
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

pub fn pending(paths: &Paths) -> anyhow::Result<bool> {
    match coordination_file(&paths.runtime, "update.lock", false) {
        Ok(file) => match file.try_lock_shared() {
            Ok(()) => Ok(false),
            Err(std::fs::TryLockError::WouldBlock) => Ok(true),
            Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
        },
        Err(e)
            if e.downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
        {
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

pub(crate) struct Candidate {
    pub root: PathBuf,
    pub digest: String,
    endpoint: Peer,
    revision: Option<String>,
    gate: std::fs::File,
}
impl Candidate {
    pub async fn start(self, paths: &Paths) -> anyhow::Result<()> {
        drop(self.gate);
        let dispatch = start_monitor(&self.endpoint).await;
        // Even a lost response may have launched the action. Never resend
        // it or start a cached monitor on our own initiative.
        let check = Operation::CheckStart {
            endpoint: self.endpoint.address.clone(),
            plugin_root: self.root.clone(),
            digest: self.digest,
        };
        let ready = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if ipc::query(&paths.endpoint, check.clone())
                    .await
                    .is_ok_and(|r| r.error.is_none())
                {
                    // An ordinary hook can win while the installation moves
                    // or is disabled. The digest alone cannot detect a relink.
                    if endpoint_plugin(&self.endpoint).await.is_ok_and(|entry| {
                        entry.is_some_and(|plugin| {
                            plugin.enabled
                                && Path::new(&plugin.plugin_root) == self.root
                                && revision(&plugin) == self.revision.as_deref()
                        })
                    }) {
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await;
        if ready.is_err() {
            let reason = match dispatch {
                Ok(Dispatch::Rejected) => Some("Herdr rejected monitor start"),
                Err(reason) => Some(reason),
                Ok(Dispatch::Accepted) => None,
            };
            if let Some(reason) = reason {
                anyhow::bail!(
                    "Herdr start failed: {reason}; repair the installation and run Start"
                );
            }
            anyhow::bail!(
                "New monitor did not confirm the installed image, registration and fresh observations; inspect diagnostics and run Start"
            )
        }
        if matches!(dispatch, Ok(Dispatch::Rejected)) {
            anyhow::bail!(
                "Herdr rejected monitor start; another hook already established a ready monitor"
            );
        }
        Ok(())
    }
}

async fn probe(binary: &Path) -> anyhow::Result<()> {
    use tokio::io::AsyncReadExt;
    let mut command = tokio::process::Command::new(binary);
    let mut child = command
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let stdout = child.stdout.take().context("probe stdout missing")?;
    tokio::time::timeout(Duration::from_secs(2), async {
        let mut bytes = Vec::new();
        stdout.take(4097).read_to_end(&mut bytes).await?;
        anyhow::ensure!(
            bytes.len() <= 4096
                && child.wait().await?.success()
                && std::str::from_utf8(&bytes)?
                    .trim()
                    .starts_with("herdr-idle-inhibitor "),
            "replacement is not a runnable Idle Inhibitor executable"
        );
        Ok(())
    })
    .await?
}

fn find_herdr() -> anyhow::Result<PathBuf> {
    if let Some(bin) = std::env::var_os("HERDR_BIN_PATH") {
        return Ok(std::fs::canonicalize(bin)?);
    }
    for directory in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
        for name in ["herdr", "herdr.exe"] {
            let path = directory.join(name);
            if path.is_file() {
                return Ok(std::fs::canonicalize(path)?);
            }
        }
    }
    anyhow::bail!("Herdr must be available on PATH during source installation")
}

fn installer(root: &Path) -> anyhow::Result<Registration> {
    Registration::for_root(
        find_herdr()?,
        root.into(),
        root.join("unused.sock").to_string_lossy().into_owned(),
    )
}

pub async fn prepare() -> anyhow::Result<()> {
    let root = std::env::current_dir()?;
    let mut git = tokio::process::Command::new("git");
    git.args(["rev-parse", "HEAD"]).kill_on_drop(true);
    let commit = tokio::time::timeout(Duration::from_secs(2), git.output())
        .await
        .ok()
        .and_then(Result::ok)
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|value| value.trim().to_owned());
    prepare_from(
        Paths::get()?,
        std::env::current_exe()?,
        installer(&root)?,
        root,
        commit,
    )
    .await
}

pub async fn prepare_from(
    paths: Paths,
    source: PathBuf,
    base: Registration,
    source_root: PathBuf,
    commit: Option<String>,
) -> anyhow::Result<()> {
    base.validate()?;
    let state = paths.state.clone();
    let image = tokio::task::spawn_blocking(move || cache::stage(&source, &state)).await??;
    // The installer cannot publish until preparation returns. Synchronize on
    // a unique empty marker, not a file containing process or server data.
    crate::local::private_dir(&paths.runtime)?;
    let marker = paths.runtime.join(uuid::Uuid::new_v4().to_string());
    let mut command =
        super::bootstrap::detached(&image.path, &paths, &ipc::DesktopSession::current())?;
    command
        .arg("_upgrade_worker")
        .arg(source_root)
        .arg(&marker)
        .env("HERDR_BIN_PATH", base.herdr_bin);
    if let Some(commit) = commit {
        command.arg(commit);
    }
    if let Some(config) = std::env::var_os("HERDR_CONFIG_PATH") {
        command.env("HERDR_CONFIG_PATH", config);
    }
    let mut child = command.spawn()?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(45);
    loop {
        if child.try_wait()?.is_some() {
            anyhow::bail!("publication worker failed; inspect application logs")
        }
        if marker.is_file() {
            std::fs::remove_file(marker)?;
            return Ok(());
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "publication worker timed out"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

pub async fn watch_publication(
    root: PathBuf,
    marker: PathBuf,
    commit: Option<String>,
) -> anyhow::Result<()> {
    let paths = Paths::get()?;
    let lock = coordination_file(&paths.runtime, "update.lock", true)?;
    let _lock = tokio::task::spawn_blocking(move || {
        lock.lock()?;
        Ok::<_, io::Error>(lock)
    })
    .await??;
    let base = installer(&root)?;
    let previous = installed_plugin(&base).await?;
    if previous.as_ref().and_then(revision).is_some() {
        anyhow::ensure!(
            commit.as_ref().is_some_and(|v| !v.is_empty()),
            "missing prepared revision"
        );
    }
    let target = previous
        .as_ref()
        .map_or_else(|| root.clone(), |p| PathBuf::from(&p.plugin_root));
    let publication = Publication {
        executable: cache::installed(&target),
        digest: fingerprint(&std::env::current_exe()?)?,
        plugin_root: target,
        expected_commit: commit,
    };
    #[cfg(windows)]
    if previous.as_ref().and_then(revision).is_some() && publication.plugin_root != root {
        super::update_windows::wait_for_release(&publication.executable).await?;
    }
    std::fs::File::create_new(marker)?;
    let published = publication::wait(&base, &root, &publication, previous.as_ref()).await?;
    match ipc::query(
        &paths.endpoint,
        Operation::Published {
            plugin_root: published.plugin_root,
            digest: published.digest,
        },
    )
    .await
    {
        Ok(reply) => anyhow::ensure!(reply.error.is_none(), "monitor rejected publication"),
        Err(e) if e.exit == 3 => (),
        Err(e) => anyhow::bail!("publication failed: {}", e.code),
    }
    Ok(())
}

#[cfg(test)]
mod tests;
