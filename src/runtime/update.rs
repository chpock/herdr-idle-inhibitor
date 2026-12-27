//! Update publication is distinct from monitor activation: no saved Pause changes.
use super::{
    cache::{Binary, Stamp, fingerprint},
    ipc::{self, DesktopSession, Operation, RuntimeInfo},
    paths::Paths,
    singleton::Owner,
};
use crate::herdr::{
    discovery::{Registration, normalize_endpoint},
    protocol::{Plugin, endpoint_plugin, installed_plugin},
};
use anyhow::Context;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Path, PathBuf},
    time::Duration,
};

pub const UPDATE_PROTOCOL: u32 = 2;
const SOURCE_RECHECK_MS: u64 = 60_000;
const PUBLICATION_RECHECK_MS: u64 = 1_000;
const PUBLICATION_POLL: Duration = Duration::from_millis(100);

// During publication a file may disappear or be exclusively held between the
// metadata check and the read. Do not mask permission or other I/O errors.
fn publication_in_progress(error: &io::Error) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION};
        if matches!(
            error.raw_os_error().map(|code| code as u32),
            Some(ERROR_LOCK_VIOLATION | ERROR_SHARING_VIOLATION)
        ) {
            return true;
        }
    }
    error.kind() == io::ErrorKind::NotFound
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Publication {
    pub executable: PathBuf,
    pub digest: String,
    pub plugin_root: PathBuf,
    pub expected_commit: Option<String>,
}
impl Publication {
    fn registry_matches(&self, plugin: &Plugin, linked_source: bool) -> bool {
        plugin.plugin_id == crate::herdr::discovery::PLUGIN_ID
            && Path::new(&plugin.plugin_root) == self.plugin_root
            && (linked_source
                || self.expected_commit.as_ref().is_none_or(|commit| {
                    plugin
                        .source
                        .as_ref()
                        .and_then(|s| s.resolved_commit.as_ref())
                        == Some(commit)
                }))
    }

    /// Immediate activation requires both a complete publication and an enabled source.
    pub fn ready(&self, plugin: &Plugin) -> anyhow::Result<bool> {
        if !plugin.enabled || !self.registry_matches(plugin, false) {
            return Ok(false);
        }
        match fingerprint(&self.executable) {
            Ok(digest) => Ok(digest == self.digest),
            Err(e)
                if e.downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
            {
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    // Called only after the registry matches. A mismatch can precede the
    // actual file replacement, even if the next file has the same timestamps.
    fn file_matches(
        &self,
        last_mismatch: &mut Option<Observed>,
        stamp: io::Result<Stamp>,
        now_ms: u64,
        remaining: Duration,
    ) -> anyhow::Result<bool> {
        if remaining.is_zero() {
            return Ok(false);
        }
        // Never let a cached mismatch decide the last poll before timeout.
        let cached = last_mismatch
            .as_ref()
            .filter(|_| remaining > PUBLICATION_POLL);
        let read = match stamp {
            Ok(stamp) => Observed::read_if_due(
                cached,
                &self.executable,
                stamp,
                now_ms,
                PUBLICATION_RECHECK_MS,
            ),
            Err(error) => Err(error.into()),
        };
        match read {
            Ok(None) => Ok(false),
            Ok(Some(file)) if file.image.digest == self.digest => Ok(true),
            Ok(Some(file)) => {
                *last_mismatch = Some(file);
                Ok(false)
            }
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(publication_in_progress) =>
            {
                *last_mismatch = None;
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Observed {
    pub(crate) image: Binary,
    stamp: Stamp,
    recheck_at_ms: u64,
}

impl Observed {
    // Metadata is a fast change signal, not a content identity. Only a
    // successful read starts a new interval; cache hits must not extend it.
    fn read_if_due(
        previous: Option<&Self>,
        path: &Path,
        stamp: Stamp,
        now_ms: u64,
        interval_ms: u64,
    ) -> anyhow::Result<Option<Self>> {
        if previous.is_some_and(|old| {
            old.image.path == path && old.stamp == stamp && now_ms < old.recheck_at_ms
        }) {
            return Ok(None);
        }
        Ok(Some(Self {
            image: Binary {
                path: path.into(),
                digest: fingerprint(path)?,
            },
            stamp,
            recheck_at_ms: now_ms.saturating_add(interval_ms),
        }))
    }
}

// Callers that track a named source can move it between paths. The
// controller tracks installations instead, using the same native path
// equality as the publication and retry maps (including Windows prefixes).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum SourceKey {
    Named(String),
    Installed(PathBuf),
}

#[derive(Debug)]
pub struct SourceTracker {
    loaded: String,
    source: PathBuf,
    samples: BTreeMap<SourceKey, Observed>,
    retry_paths: BTreeSet<PathBuf>,
    fingerprints_read: u64,
    rejected: BTreeSet<String>,
}

impl SourceTracker {
    pub fn new(loaded: String, source: PathBuf) -> Self {
        Self {
            loaded,
            source,
            samples: BTreeMap::new(),
            retry_paths: Default::default(),
            fingerprints_read: 0,
            rejected: Default::default(),
        }
    }
    pub fn reject(&mut self, digest: String) {
        self.rejected.insert(digest);
    }
    pub fn fingerprints_read(&self) -> u64 {
        self.fingerprints_read
    }
    pub fn retry(&mut self, path: &Path) {
        self.retry_paths.insert(path.into());
    }
    pub(crate) fn take_retry(&mut self, path: &Path) -> bool {
        self.retry_paths.remove(path)
    }

    // Keep disabled installations' baselines but not a history of relinks.
    // The running executable's source is special even before it registers.
    pub(crate) fn retain_sources(&mut self, active: impl Fn(&Path) -> bool) {
        self.samples
            .retain(|_, sample| sample.image.path == self.source || active(&sample.image.path));
        self.retry_paths.retain(|path| active(path));
    }

    pub fn inspect(&mut self, key: &str, path: &Path) -> anyhow::Result<Option<Binary>> {
        self.inspect_at(
            SourceKey::Named(key.into()),
            path,
            Stamp::read(path),
            crate::clock::now_ms(),
        )
    }

    fn inspect_at(
        &mut self,
        key: SourceKey,
        path: &Path,
        stamp: io::Result<Stamp>,
        now_ms: u64,
    ) -> anyhow::Result<Option<Binary>> {
        let Some(sample) = self.select(&key, path, stamp, now_ms)? else {
            return Ok(None);
        };
        let image = sample.image.clone();
        self.samples.insert(key, sample);
        Ok(Some(image))
    }

    // A discovery configuration can move between installations, and a new
    // configuration can name a file we have already checked. Only an actual
    // relink (explicit retry) or changed contents warrant a new selection.
    pub(crate) fn inspect_installed(&mut self, path: &Path) -> anyhow::Result<Option<Observed>> {
        self.select(
            &SourceKey::Installed(path.into()),
            path,
            Stamp::read(path),
            crate::clock::now_ms(),
        )
    }

    pub(crate) fn record_installed(&mut self, sample: Observed) {
        self.samples
            .insert(SourceKey::Installed(sample.image.path.clone()), sample);
    }

    fn select(
        &mut self,
        key: &SourceKey,
        path: &Path,
        stamp: io::Result<Stamp>,
        now_ms: u64,
    ) -> anyhow::Result<Option<Observed>> {
        let stamp = match stamp {
            Ok(s) => s,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        // Bypass the cache for a retry, but preserve its baseline until a
        // read succeeds. A relink may be withdrawn while the file is missing.
        let old = self
            .samples
            .get(key)
            .filter(|_| !self.retry_paths.contains(path));
        let Some(observed) = Observed::read_if_due(old, path, stamp, now_ms, SOURCE_RECHECK_MS)?
        else {
            return Ok(None);
        };
        self.fingerprints_read += 1;
        let digest = &observed.image.digest;
        // A retry is consumed only by a completed read, never by missing
        // metadata or a failed fingerprint. Other installations normally
        // establish a baseline on their first inspection.
        let changed = self.retry_paths.remove(path)
            || old.map_or_else(|| path == self.source, |o| o.image.digest != *digest);
        if changed && *digest != self.loaded && !self.rejected.contains(digest) {
            // Until the caller accepts the selection, keep the last baseline
            // and force a comparison even if the metadata has not changed.
            // A failed relink must neither hide a genuine edit from another
            // configuration nor force it to switch to unchanged bytes.
            if let Some(previous) = self.samples.get_mut(key) {
                previous.recheck_at_ms = 0;
            } else if path != self.source {
                // A forced read may be our very first view of this peer.
                // Compare later edits to these bytes, not to the next edit.
                // The running source already has a baseline: the loaded image.
                self.samples.insert(
                    key.clone(),
                    Observed {
                        recheck_at_ms: 0,
                        ..observed.clone()
                    },
                );
            }
            return Ok(Some(observed));
        }
        self.samples.insert(key.clone(), observed);
        Ok(None)
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Handoff {
    pub paths: super::paths::Paths,
    pub session: DesktopSession,
    pub registrations: Vec<crate::herdr::discovery::Registration>,
    pub legacy_endpoints: Vec<String>,
    pub effective_pause: Option<bool>,
    pub source: Option<PathBuf>,
    #[serde(default)]
    pub rejected_updates: BTreeSet<String>,
    // Transfer pending file identities, never the old owner's eligibility.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub deferred_updates: BTreeMap<PathBuf, String>,
}
impl Handoff {
    pub(crate) fn captured(info: RuntimeInfo) -> Self {
        Self {
            paths: info.paths,
            session: info.session,
            registrations: info.registrations,
            legacy_endpoints: info.legacy_endpoints,
            effective_pause: info.effective_pause,
            source: Some(info.source),
            rejected_updates: info.rejected_updates,
            deferred_updates: info.deferred_updates,
        }
    }

    pub(crate) fn validate_resume(&self) -> anyhow::Result<()> {
        self.validate_with(Registration::validate_inherited)
    }

    fn validate_with(
        &self,
        validate: fn(&Registration) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.paths.config.is_absolute()
                && self.paths.state.is_absolute()
                && self.paths.runtime.is_absolute(),
            "handoff paths must be absolute"
        );
        anyhow::ensure!(
            self.registrations.len() <= 1024 && self.legacy_endpoints.len() <= 1024,
            "handoff exceeds registration limit"
        );
        anyhow::ensure!(
            self.rejected_updates.len() <= 1024
                && self
                    .rejected_updates
                    .iter()
                    .all(|digest| digest.len() == 64
                        && digest.bytes().all(|b| b.is_ascii_hexdigit())),
            "invalid rejected update identities"
        );
        ipc::validate_deferred(&self.deferred_updates)?;
        for r in &self.registrations {
            validate(r)?;
        }
        for e in &self.legacy_endpoints {
            crate::herdr::discovery::validate_endpoint(e)?;
        }
        Ok(())
    }
}

const PREPARE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45);
const PUBLICATION_TIMEOUT_MS: u64 = 30_000;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub paths: super::paths::Paths,
    pub candidate: Binary,
    pub publication: Publication,
    pub base: crate::herdr::discovery::Registration,
    pub handoff: Option<Handoff>,
    pub prepare: bool,
    pub direct: bool,
    pub discover_root: bool,
    pub source_root: Option<PathBuf>,
    pub timeout_ms: u64,
}

pub struct Ticket {
    child: std::process::Child,
    pub directory: PathBuf,
}
impl Ticket {
    pub fn exited(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.child.try_wait()
    }
}

pub fn pending(paths: &super::paths::Paths) -> anyhow::Result<bool> {
    let file = match super::singleton::coordination_file(&paths.runtime, "update.lock", false) {
        Ok(f) => f,
        Err(e)
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(false);
        }
        Err(e) => return Err(e),
    };
    match file.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(std::fs::TryLockError::WouldBlock) => Ok(true),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

fn encode_private(value: &impl serde::Serialize) -> anyhow::Result<Vec<u8>> {
    let bytes = serde_json::to_vec(value)?;
    anyhow::ensure!(bytes.len() <= 1024 * 1024, "handoff is too large");
    Ok(bytes)
}

fn write_json(path: &Path, value: &impl serde::Serialize) -> anyhow::Result<()> {
    write_private(path, &encode_private(value)?)
}

fn write_private(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    use std::io::Write;
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("private file parent missing"))?;
    crate::local::private_dir(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(bytes)?;
    #[cfg(windows)]
    crate::local::windows::protect_path(file.path())?;
    file.persist(path)?;
    Ok(())
}
pub fn read_handoff(path: &Path) -> anyhow::Result<Handoff> {
    let boot: Handoff = read_json(path)?;
    boot.validate_resume()?;
    // The registration guard and the native backend must see the same bus.
    anyhow::ensure!(
        boot.session.bus == std::env::var("DBUS_SESSION_BUS_ADDRESS").ok(),
        "resumed monitor has a different session bus"
    );
    Ok(boot)
}
fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> anyhow::Result<T> {
    Ok(serde_json::from_slice(&read_private(path)?)?)
}

fn read_private(path: &Path) -> anyhow::Result<Vec<u8>> {
    use std::io::Read;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let file = options.open(path)?;
    let m = file.metadata()?;
    anyhow::ensure!(m.is_file() && m.len() <= 1024 * 1024, "unsafe handoff file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        anyhow::ensure!(
            m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o077 == 0,
            "unsafe handoff permissions"
        );
    }
    let mut bytes = Vec::new();
    file.take(1024 * 1024 + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(bytes.len() <= 1024 * 1024, "handoff is too large");
    Ok(bytes)
}

async fn queue_lock(paths: &super::paths::Paths) -> anyhow::Result<std::fs::File> {
    let file = super::singleton::coordination_file(&paths.runtime, "queue.lock", true)?;
    let deadline = tokio::time::Instant::now() + PREPARE_TIMEOUT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => (),
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "activation queue deadline expired"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}
// Under queue.lock, identical requests need only one refresh until the live ACK.
// Key the exact bytes we publish, including the session and ordered environment;
// different sockets can share a discovery root and vice versa.
fn remember_registration(paths: &Paths, registration: &Registration) -> anyhow::Result<()> {
    let bytes = encode_private(registration)?;
    let directory = paths.runtime.join("pending");
    crate::local::private_dir(&directory)?;
    let path = directory.join(format!("{:x}.json", Sha256::digest(&bytes)));
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => write_private(&path, &bytes),
        Err(e) => Err(e.into()),
        Ok(meta) => {
            anyhow::ensure!(meta.is_file(), "unsafe queued activation");
            anyhow::ensure!(
                read_private(&path)? == bytes,
                "conflicting queued activation"
            );
            Ok(())
        }
    }
}

/// A shared gate spans the whole bootstrap, closing the check/connect race.
/// An exclusive updater instead receives the activation in its persistent queue.
pub async fn activation_guard(
    paths: &super::paths::Paths,
    registration: &crate::herdr::discovery::Registration,
) -> anyhow::Result<Option<std::fs::File>> {
    registration.validate()?;
    let gate = super::singleton::coordination_file(&paths.runtime, "update.lock", true)?;
    loop {
        match gate.try_lock_shared() {
            Ok(()) => return Ok(Some(gate)),
            Err(std::fs::TryLockError::WouldBlock) => (),
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        }
        let _queue = queue_lock(paths).await?;
        if !pending(paths)? {
            continue;
        }
        remember_registration(paths, registration)?;
        return Ok(None);
    }
}
pub async fn queue_if_pending(
    paths: &super::paths::Paths,
    registration: &crate::herdr::discovery::Registration,
) -> anyhow::Result<bool> {
    Ok(activation_guard(paths, registration).await?.is_none())
}

async fn register(paths: &Paths, registration: Registration) -> anyhow::Result<String> {
    let reply = ipc::query(
        &paths.endpoint,
        Operation::RegisterAndRefresh { registration },
    )
    .await
    .map_err(|e| anyhow::anyhow!("queued activation failed: {}", e.code))?;
    anyhow::ensure!(
        reply.error.is_none() && reply.status["available"] == true,
        "queued activation was rejected"
    );
    Ok(reply.status["monitor"]["instance_id"]
        .as_str()
        .context("missing activation owner")?
        .to_owned())
}

struct ActivationDrain<'a> {
    launch: &'a Launch,
    boot: &'a mut Handoff,
    directory: &'a Path,
    running: bool,
    // Temporary and disk arrivals share a probe order for this drain only.
    // A socket here is not a registration accepted by the retiring owner.
    admission_peers: BTreeMap<String, Vec<String>>,
    // A new owner's first live requests can also be on disk. Only the
    // same instance's successful replies count, never inherited state.
    startup_acks: Vec<(String, Registration)>,
}

impl ActivationDrain<'_> {
    fn remember_startup(&mut self, instance: String, registration: Registration) {
        // Only an initially empty owner requires a live session query at
        // replay. Don't add a query or reuse replies across disabled admission.
        if matches!(self.launch, Launch::Selected { .. })
            && self.boot.registrations.is_empty()
            && self.boot.legacy_endpoints.is_empty()
        {
            self.startup_acks.push((instance, registration));
        }
    }

    // Apply the same admission rule to temporary IPC and disk records, even
    // after an earlier hook started the monitor. An inactive foreign desktop
    // must not leave the new owner's session in conflict.
    async fn deliver(&mut self, registration: Registration) -> anyhow::Result<Option<String>> {
        if let Launch::Disabled { publisher, .. } = self.launch {
            let key = registration.root_key();
            if key == publisher.key || registration.plugin_root == publisher.directory {
                return Ok(None);
            }
            let peers = self.admission_peers.entry(key).or_insert_with_key(|key| {
                self.boot
                    .registrations
                    .iter()
                    .filter(|r| r.root_key() == *key)
                    .map(|r| r.endpoint.clone())
                    .collect()
            });
            // Even a disabled reply establishes which peer answered for a
            // new configuration. Recheck it rather than caching its verdict
            // or letting another hook bypass it by using a different socket.
            if !peers.contains(&registration.endpoint) {
                peers.push(registration.endpoint.clone());
            }
            let ordered = peers.iter().map(|endpoint| (None, endpoint)).collect();
            let Some((root, _)) = enabled_installation(ordered, Duration::from_secs(1)).await?
            else {
                return Ok(None);
            };
            anyhow::ensure!(
                root == registration.plugin_root,
                "queued installation changed"
            );
            // The last enabled installation can disappear during the Herdr
            // round trip. Only a free singleton, never a failed socket call,
            // authorizes a restart for this independently verified hook.
            if self.running {
                match register(&self.boot.paths, registration.clone()).await {
                    Ok(instance) => return Ok(Some(instance)),
                    Err(error) if Owner::claim(self.boot.paths.clone())?.is_none() => {
                        return Err(error);
                    }
                    Err(_) => self.running = false,
                }
            }
        }
        if !self.running {
            self.start(&registration).await?;
            self.running = true;
        }
        register(&self.boot.paths, registration).await.map(Some)
    }

    async fn start(&mut self, registration: &Registration) -> anyhow::Result<()> {
        let staged;
        let image = match self.launch {
            Launch::Selected { image, .. } => image,
            Launch::Disabled { previous, .. } => {
                if let Some(previous) = previous {
                    // A new hook can justify restoring the previous session, but
                    // cannot replace the desktop of its inherited registrations.
                    anyhow::ensure!(
                        registration.bus == self.boot.session.bus
                            && ((self.boot.registrations.is_empty()
                                && self.boot.legacy_endpoints.is_empty())
                                || registration.desktop == self.boot.session.desktop),
                        "queued desktop differs from the previous monitor"
                    );
                    return spawn_monitor(previous, self.boot, self.directory).await;
                } else {
                    // No former owner: the enabled installation supplies its own
                    // executable. current_exe() belongs to the disabled publisher.
                    let source = super::cache::installed(&registration.plugin_root);
                    staged = super::cache::stage(&source, &self.boot.paths.state)?;
                    anyhow::ensure!(
                        probe(&source).await?,
                        "queued installation cannot resume monitoring"
                    );
                    self.boot.source = Some(source);
                    &staged
                }
            }
        };
        self.boot.session = DesktopSession::from(registration);
        spawn_monitor(image, self.boot, self.directory).await
    }
}

// The queue lock predates the live requests, so a newer hook cannot be
// covered by them. Confirm the same instance and actual socket identity:
// resolving a temporary request through a symlink can change its endpoint.
fn confirmed_startup(
    replies: &[(String, Registration)],
    instance: &str,
    current: &[Registration],
) -> anyhow::Result<BTreeSet<Vec<u8>>> {
    let mut accepted = BTreeSet::new();
    for (owner, registration) in replies {
        if owner == instance && current.contains(registration) {
            accepted.insert(serde_json::to_vec(registration)?);
        }
    }
    Ok(accepted)
}

// Called under queue.lock. A crash can leave NamedTempFile entries behind;
// accept only published names, including UUID records left by an earlier writer.
async fn replay_queued(
    paths: &Paths,
    mut drain: Option<&mut ActivationDrain<'_>>,
) -> anyhow::Result<()> {
    let entries = match std::fs::read_dir(paths.runtime.join("pending")) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let mut records = Vec::new();
    let mut failure = None;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                failure.get_or_insert(e.into());
                continue;
            }
        };
        let name = entry.file_name();
        let Some(id) = name.to_str().and_then(|s| s.strip_suffix(".json")) else {
            continue;
        };
        let keyed = id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit());
        let legacy = id.len() == 36 && uuid::Uuid::try_parse(id).is_ok();
        if !keyed && !legacy {
            continue;
        }
        if records.len() == 1024 {
            failure.get_or_insert(anyhow::anyhow!("activation queue exceeds replay limit"));
            break;
        }
        records.push((entry.path(), keyed));
    }
    // A previous writer could publish several UUID records for one request.
    // Share only successful replies within this drain, never across retries.
    let mut acknowledged = BTreeSet::new();
    let mut startup = BTreeSet::new();
    let mut replay_owner = None;
    // A stale disk request is not proof of another active desktop. Use
    // the established owner's session for the whole batch. An empty owner
    // still decides its first registration (including the bus check) live.
    let mut replay_session = if records.is_empty() || drain.as_ref().is_some_and(|d| !d.running) {
        None
    } else if let Some(d) = &drain
        && (!d.boot.registrations.is_empty() || !d.boot.legacy_endpoints.is_empty())
    {
        Some(d.boot.session.clone())
    } else {
        let reply = ipc::query(&paths.endpoint, Operation::GetStatus { details: true })
            .await
            .map_err(|e| anyhow::anyhow!("cannot verify replay owner: {}", e.code))?;
        replay_owner = reply.status["monitor"]["instance_id"]
            .as_str()
            .map(str::to_owned);
        let info = runtime_info(reply, paths)?;
        if let (Some(d), Some(instance)) = (&drain, &replay_owner) {
            startup = confirmed_startup(&d.startup_acks, instance, &info.registrations)?;
        }
        (!info.registrations.is_empty() || !info.legacy_endpoints.is_empty())
            .then_some(info.session)
    };
    for (path, keyed) in records {
        let result: anyhow::Result<()> = async {
            anyhow::ensure!(
                std::fs::symlink_metadata(&path)?.is_file(),
                "unsafe queued activation"
            );
            let bytes = read_private(&path)?;
            let key = format!("{:x}", Sha256::digest(&bytes));
            if keyed {
                anyhow::ensure!(
                    path.file_stem() == Some(key.as_ref()),
                    "queued activation does not match its key"
                );
            }
            if acknowledged.contains(&key) {
                return Ok(std::fs::remove_file(path)?);
            }
            let mut registration: Registration = serde_json::from_slice(&bytes)?;
            registration.validate()?;
            // Do not consume the first launch on a registration the
            // controller cannot normalize, even if the CLI still exists.
            registration.endpoint = normalize_endpoint(&registration.endpoint)?;
            if replay_session.as_ref().is_some_and(|session| {
                session.bus != registration.bus || session.desktop != registration.desktop
            }) {
                return Ok(()); // Leave the record for its own desktop.
            }
            let accepted_session = DesktopSession::from(&registration);
            // Match the entire normalized request, including its environment
            // and bus. An endpoint alone is not a registration identity.
            if startup.is_empty() || !startup.contains(&serde_json::to_vec(&registration)?) {
                let delivery = match &mut drain {
                    Some(drain) => drain.deliver(registration).await,
                    None => register(paths, registration).await.map(Some),
                };
                match delivery {
                    Ok(None) => return Ok(()), // Not admitted. Keep the record.
                    Ok(Some(id)) if replay_owner.as_ref() == Some(&id) => (),
                    other => {
                        // The queue lock serializes writers, not monitor lifetime.
                        // Neither a different instance nor a failed delivery
                        // can vouch for the previous instance's acceptances.
                        startup.clear();
                        acknowledged.clear();
                        replay_owner = other?;
                    }
                }
            }
            replay_session = Some(accepted_session);
            acknowledged.insert(key);
            std::fs::remove_file(path)?;
            Ok(())
        }
        .await;
        if let Err(error) = result {
            // Another startup would overwrite the first child's resume file
            // without knowing if that process can still take ownership.
            if error.is::<UnresolvedChild>() {
                return Err(error);
            }
            // Retain unacknowledged records, but do not strand valid siblings.
            failure.get_or_insert(error);
        }
    }
    failure.map_or(Ok(()), Err)
}

pub async fn replay_pending(paths: &Paths) -> anyhow::Result<()> {
    let _queue = queue_lock(paths).await?;
    replay_queued(paths, None).await
}

fn detached(
    binary: &Path,
    args: &[&std::ffi::OsStr],
    paths: &super::paths::Paths,
    context: Option<&DesktopSession>,
) -> anyhow::Result<std::process::Child> {
    use std::process::{Command, Stdio};
    crate::local::private_dir(&paths.state)?;
    let log = crate::diagnostics::open_log(&paths.state)?;
    let mut command = Command::new(binary);
    command
        .args(args)
        .current_dir(&paths.state)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log));
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("HERDR_") {
            command.env_remove(key);
        }
    }
    command
        .env("HERDR_IDLE_INHIBITOR_CONFIG", &paths.config)
        .env("HERDR_IDLE_INHIBITOR_STATE", &paths.state);
    if let Some(context) = context {
        command.env("XDG_CURRENT_DESKTOP", &context.desktop);
        if let Some(bus) = &context.bus {
            command.env("DBUS_SESSION_BUS_ADDRESS", bus);
        } else {
            command.env_remove("DBUS_SESSION_BUS_ADDRESS");
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe and this hook does not allocate.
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
    Ok(command.spawn()?)
}

pub fn launch(plan: &Plan, helper: &Path) -> anyhow::Result<Ticket> {
    plan.base.validate()?;
    let directory = plan
        .paths
        .state
        .join("updates")
        .join(uuid::Uuid::new_v4().to_string());
    let path = directory.join("plan.json");
    write_json(&path, plan)?;
    let child = detached(
        helper,
        &[std::ffi::OsStr::new("_upgrade_worker"), path.as_os_str()],
        &plan.paths,
        plan.handoff.as_ref().map(|h| &h.session),
    )?;
    Ok(Ticket { child, directory })
}

async fn probe(binary: &Path) -> anyhow::Result<bool> {
    use tokio::io::AsyncReadExt;
    async fn output(binary: &Path, argument: &str) -> anyhow::Result<(bool, Vec<u8>)> {
        let mut child = tokio::process::Command::new(binary)
            .arg(argument)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("probe stdout missing"))?;
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let mut bytes = Vec::new();
            stdout.take(4097).read_to_end(&mut bytes).await?;
            anyhow::ensure!(bytes.len() <= 4096, "oversized executable probe");
            Ok((child.wait().await?.success(), bytes))
        })
        .await?
    }
    let (success, version) = output(binary, "--version").await?;
    anyhow::ensure!(
        success
            && std::str::from_utf8(&version)?
                .trim()
                .starts_with("herdr-idle-inhibitor "),
        "replacement is not a runnable Idle Inhibitor executable"
    );
    let (success, capabilities) = output(binary, "_capabilities").await?;
    if !success {
        return Ok(false);
    }
    let capabilities: serde_json::Value = serde_json::from_slice(&capabilities)?;
    Ok(capabilities["update_protocol"] == UPDATE_PROTOCOL)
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
pub async fn prepare() -> anyhow::Result<()> {
    let source_root = std::env::current_dir()?;
    let base = crate::herdr::discovery::Registration::for_root(
        find_herdr()?,
        source_root.clone(),
        source_root
            .join("unused.sock")
            .to_string_lossy()
            .into_owned(),
    )?;
    // Linked source archives need no Git metadata. GitHub checkouts use their
    // resolved revision as an additional publication marker, even at one version.
    let mut git = tokio::process::Command::new("git");
    git.args(["rev-parse", "HEAD"]).kill_on_drop(true);
    let commit = tokio::time::timeout(std::time::Duration::from_secs(2), git.output())
        .await
        .ok()
        .and_then(Result::ok)
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|value| value.trim().to_owned());
    prepare_from(
        super::paths::Paths::get()?,
        std::env::current_exe()?,
        base,
        source_root,
        commit,
    )
    .await
}

#[derive(Debug)]
struct UnresolvedChild;
impl std::fmt::Display for UnresolvedChild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("could not confirm termination of the unready monitor")
    }
}

async fn wait_ready(
    child: &mut std::process::Child,
    endpoint: &str,
    digest: &str,
) -> anyhow::Result<()> {
    loop {
        anyhow::ensure!(
            child.try_wait()?.is_none(),
            "replacement monitor exited during startup"
        );
        if let Ok(reply) = ipc::query(endpoint, Operation::GetStatus { details: true }).await {
            anyhow::ensure!(
                reply.error.is_none()
                    && reply.status["monitor"]["pid"] == child.id()
                    && reply
                        .details
                        .and_then(|d| d.runtime)
                        .is_some_and(|i| i.digest == digest),
                "a different monitor won update activation"
            );
            anyhow::ensure!(
                child.try_wait()?.is_none(),
                "replacement monitor exited during startup"
            );
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn stop_unready(child: &mut std::process::Child) -> anyhow::Result<()> {
    if child.try_wait()?.is_some() {
        return Ok(());
    }
    if let Err(error) = child.kill()
        && child.try_wait()?.is_none()
    {
        return Err(error.into());
    }
    // Reap only our own child. Never infer death from an IPC error or kill
    // the PID of a different process that answered the shared endpoint.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while child.try_wait()?.is_none() {
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "child termination deadline expired"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    Ok(())
}

fn verify_image(image: &Binary) -> anyhow::Result<()> {
    anyhow::ensure!(
        std::fs::symlink_metadata(&image.path)?.is_file()
            && fingerprint(&image.path)? == image.digest,
        "cached executable identity changed"
    );
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(image.path.as_os_str().as_bytes())?;
        // SAFETY: path is NUL-terminated and lives through the call. A valid
        // digest does not establish permission to execute a cached file.
        if unsafe { libc::faccessat(libc::AT_FDCWD, path.as_ptr(), libc::X_OK, libc::AT_EACCESS) }
            != 0
        {
            return Err(io::Error::last_os_error().into());
        }
    }
    Ok(())
}

async fn spawn_monitor(image: &Binary, boot: &Handoff, directory: &Path) -> anyhow::Result<()> {
    boot.validate_resume()?;
    // Both the prepared image and the fallback may have sat in the cache
    // throughout publication. Never execute a substitute under the old name.
    verify_image(image)?;
    let path = directory.join("resume.json");
    write_json(&path, boot)?;
    let mut child = detached(
        &image.path,
        &[std::ffi::OsStr::new("_resume"), path.as_os_str()],
        &boot.paths,
        Some(&boot.session),
    )?;
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        wait_ready(&mut child, &boot.paths.endpoint, &image.digest),
    )
    .await
    .unwrap_or_else(|_| Err(anyhow::anyhow!("replacement startup deadline expired")));
    if let Err(error) = &result
        && let Err(cleanup) = stop_unready(&mut child).await
    {
        return Err(anyhow::anyhow!("{error}; {cleanup}").context(UnresolvedChild));
    }
    result
}

async fn claim_after_stop(paths: &Paths) -> anyhow::Result<Owner> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(40);
    loop {
        if let Some(owner) = Owner::claim(paths.clone())? {
            return Ok(owner);
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "previous monitor did not release ownership"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn runtime_info(reply: ipc::Reply, paths: &Paths) -> anyhow::Result<RuntimeInfo> {
    anyhow::ensure!(reply.error.is_none(), "monitor rejected update preparation");
    let info = reply
        .details
        .and_then(|details| details.runtime)
        .context("monitor does not support automatic-update handover")?;
    anyhow::ensure!(
        info.paths.endpoint == paths.endpoint && info.paths.runtime == paths.runtime,
        "monitor ownership namespace changed"
    );
    ipc::validate_deferred(&info.deferred_updates)?;
    Ok(info)
}

// The worker's status probe is not a reservation. Check the actual reply in
// the owner before committing to exit. The owner does not know the incoming
// digest, so reserve one additional rejection in case recovery needs it.
pub(crate) fn check_retirement(snapshot: &ipc::Reply) -> anyhow::Result<()> {
    let runtime = snapshot
        .details
        .as_ref()
        .and_then(|d| d.runtime.as_ref())
        .context("missing runtime")?;
    let bin = runtime.paths.state.join("bin");
    let previous = Binary {
        path: if runtime.executable.starts_with(&bin) {
            runtime.executable.clone()
        } else {
            bin.join(&runtime.digest).join(super::cache::FILENAME)
        },
        digest: runtime.digest.clone(),
    };
    check_recovery(snapshot.clone(), &runtime.paths, &previous, None)
}

fn check_recovery(
    mut snapshot: ipc::Reply,
    paths: &Paths,
    image: &Binary,
    rejected: Option<&str>,
) -> anyhow::Result<()> {
    let details = snapshot
        .details
        .as_mut()
        .context("missing monitor details")?;
    let info = details
        .runtime
        .as_mut()
        .context("missing monitor runtime")?;
    anyhow::ensure!(info.digest == image.digest, "monitor changed during update");
    info.executable.clone_from(&image.path);
    // A rejection adds a 64-digit hash, two quotes and at most one comma.
    // The worker has the exact identity; the owner must allow for a new one.
    let rejection_growth = if let Some(digest) = rejected {
        info.rejected_updates.insert(digest.into());
        0
    } else {
        anyhow::ensure!(
            info.rejected_updates.len() < 1024,
            "no room for recovery identity"
        );
        64 + 3
    };

    // The current reply may fit only because the controller has pruned
    // absent rows. Startup recreates every registered row, and readiness
    // needs a detailed reply (not just a PID). Check that envelope too.
    let mut rows = BTreeSet::new();
    for row in &mut details.servers {
        rows.insert(row.endpoint.clone());
        // At startup false and null can take more space than true and a
        // short age. Keep room for a version already seen by this monitor.
        row.current = false;
        row.age_ms = None;
        if row.version.as_ref().is_some_and(|v| v.len() < 2) {
            row.version = None;
        }
    }
    for endpoint in info
        .registrations
        .iter_mut()
        .map(|r| &mut r.endpoint)
        .chain(&mut info.legacy_endpoints)
    {
        *endpoint = normalize_endpoint(endpoint)?;
        if rows.insert(endpoint.clone()) {
            details.servers.push(ipc::ServerRow {
                endpoint: endpoint.clone(),
                version: None,
                current: false,
                age_ms: None,
            });
        }
    }
    // The old status may be completely healthy. Before the first polls,
    // coverage is incomplete and every restarted row is unknown. Allow for
    // discovery_failed, snapshot_stale and the four distinct failure kinds
    // per Herdr method reported by the controller (each <128 JSON bytes).
    // Counters and PID can also gain digits. This only sizes the recovery
    // projection; it does not change what the transport accepts.
    const STARTUP_ISSUES: usize = (2 + 2 * 4) * 128;
    let counters = snapshot.status["diagnostics"]["counters"]
        .as_object()
        .context("missing monitor counters")?
        .len();
    let numeric_growth = (counters + 2) * u64::MAX.ilog10() as usize + u32::MAX.ilog10() as usize;
    anyhow::ensure!(
        encode_private(&snapshot)?.len() + STARTUP_ISSUES + numeric_growth + rejection_growth
            <= 1024 * 1024,
        "restarted monitor reply is too large"
    );
    let recovery = Handoff::captured(runtime_info(snapshot, paths)?);
    // Keep a responsive owner rather than knowingly losing discovery.
    recovery.validate_with(Registration::validate)?;
    anyhow::ensure!(
        encode_private(&recovery)?.len() + rejection_growth <= 1024 * 1024,
        "recovery handoff is too large"
    );
    Ok(())
}

async fn retire(
    paths: &Paths,
    image: Binary,
    rejected: &str,
    rollback: &mut Option<(Binary, Handoff)>,
) -> anyhow::Result<Handoff> {
    // Check before asking the monitor to stop. The monitor checks its final
    // reply too, but neither side can prevent a subsequent external removal.

    verify_image(&image).context("previous executable cannot be restored")?;
    let query = async |operation| {
        ipc::query(&paths.endpoint, operation)
            .await
            .map_err(|e| anyhow::anyhow!("update control query failed: {}", e.code))
    };
    let current = query(Operation::GetStatus { details: true }).await?;
    check_recovery(current, paths, &image, Some(rejected))?;
    let final_state = runtime_info(query(Operation::PrepareUpgrade).await?, paths)?;
    anyhow::ensure!(
        final_state.digest == image.digest,
        "monitor changed during handover"
    );
    let boot = Handoff::captured(final_state);
    // Only acceptance transfers responsibility for restoration. In particular
    // a failed cached control query must not launch a speculative replacement.
    *rollback = Some((image, boot.clone()));
    Ok(boot)
}

async fn restore(
    image: Binary,
    mut boot: Handoff,
    rejected: &str,
    directory: &Path,
) -> anyhow::Result<(Binary, Handoff)> {
    boot.rejected_updates.insert(rejected.into());
    // The update gate excludes normal launches. A surviving or unrelated
    // singleton still precludes fallback even if its socket does not answer.
    let owner = Owner::claim(boot.paths.clone())?.context("monitor ownership still held")?;
    drop(owner);
    spawn_monitor(&image, &boot, directory).await?;
    Ok((image, boot))
}

async fn refresh_owner(image: &Binary, boot: &mut Handoff) -> anyhow::Result<()> {
    let reply = ipc::query(&boot.paths.endpoint, Operation::GetStatus { details: true })
        .await
        .map_err(|e| anyhow::anyhow!("cannot verify current monitor: {}", e.code))?;
    anyhow::ensure!(reply.status["available"] == true, "monitor unavailable");
    let live = runtime_info(reply, &boot.paths)?;
    anyhow::ensure!(
        live.digest == image.digest,
        "monitor changed during publication"
    );
    // The owner can exit while we check later arrivals. A Resume since
    // preparation clears a pending in-memory Pause, even when the saved
    // settings already said to run.
    boot.effective_pause = live.effective_pause;
    boot.deferred_updates = live.deferred_updates;
    for registration in &boot.registrations {
        // Do not turn an inherited endpoint back into a new registration:
        // discovery may have become unavailable since retirement.
        // Herdr can report a relinked plugin directory on the first poll.
        // It is not part of the discovery root or desktop session identity.
        if !live.registrations.iter().any(|r| {
            r.endpoint == registration.endpoint
                && r.herdr_bin == registration.herdr_bin
                && r.env == registration.env
                && r.bus == registration.bus
                && r.desktop == registration.desktop
        }) {
            register(&boot.paths, registration.clone()).await?;
        }
    }
    Ok(())
}

enum Activation {
    Running,
    AwaitingFirstSession,
}

// The optional index identifies an inherited registration. A queued or
// legacy peer can also establish demand without being in that list.
async fn enabled_installation(
    peers: Vec<(Option<usize>, &String)>,
    budget: Duration,
) -> anyhow::Result<Option<(PathBuf, Option<usize>)>> {
    use crate::herdr::protocol;
    let deadline = tokio::time::Instant::now() + budget;
    let count = peers.len();
    let mut failure = protocol::Failure::Unavailable;
    for (offset, (index, endpoint)) in peers.into_iter().enumerate() {
        // A current agent.list snapshot does not imply plugin.list works.
        // Reserve time for fallback, sharing what the first peer leaves
        // among the remaining addresses rather than skipping the tail.
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let slice = if offset == 0 && count > 1 {
            budget / 2
        } else {
            remaining / (count - offset) as u32
        };
        let poll = protocol::installation(std::slice::from_ref(endpoint));
        match tokio::time::timeout(slice, poll).await {
            Ok(Ok(Some((path, true)))) => return Ok(Some((path, index))),
            Ok(Ok(_)) => return Ok(None),
            Ok(Err(error)) => failure = error,
            Err(_) => failure = protocol::Failure::Timeout,
        }
    }
    anyhow::bail!("installation check failed: {failure:?}")
}

// A recorded endpoint identifies a possible peer, not permission to restart.
// Use fresh evidence only when the old owner is gone. Bound inactive sockets
// as a group so they cannot each hold up the queue for a full second.
async fn enabled_peer(boot: &mut Handoff, publisher: &DisabledSource) -> bool {
    use futures_util::{StreamExt, stream};
    // Different configurations can answer in parallel. Within one, the
    // first valid answer is authoritative, even if disabled or absent.
    let mut roots = BTreeMap::new();
    for (index, r) in boot.registrations.iter().enumerate() {
        // A different Herdr configuration may have relinked since the
        // snapshot. Exclude the published directory using the fresh reply.
        let key = r.root_key();
        if key != publisher.key {
            roots
                .entry(key)
                .or_insert_with(Vec::new)
                .push((Some(index), &r.endpoint));
        }
    }
    let mut groups: Vec<_> = roots.into_values().collect();
    groups.sort_unstable_by_key(|peers| peers[0].0);
    groups.extend(boot.legacy_endpoints.iter().map(|e| vec![(None, e)]));

    const SLOTS: usize = 8;
    let budget = Duration::from_secs(2);
    let per_root = budget / groups.len().div_ceil(SLOTS).max(1) as u32;
    let checks = stream::iter(groups)
        .map(|peers| async move {
            let (path, index) = enabled_installation(peers, per_root).await.ok()??;
            (path != publisher.directory).then_some(index)
        })
        .buffer_unordered(SLOTS)
        .filter_map(std::future::ready);
    let Ok(Some(responder)) = tokio::time::timeout(budget, checks.into_future())
        .await
        .map(|(result, _)| result)
    else {
        return false;
    };
    // The resumed controller must confirm eligibility itself. Preserve the
    // responding endpoint as its first choice, not as permission to inhibit.
    if let Some(index) = responder {
        boot.registrations[..=index].rotate_right(1);
    }
    true
}

async fn notify_publication(plan: &Plan, session: ActivationDrain<'_>) -> anyhow::Result<()> {
    let notice = Operation::DeferUpdate {
        plugin_root: plan.publication.plugin_root.clone(),
        digest: plan.publication.digest.clone(),
    };
    let mut result = ipc::query(&plan.paths.endpoint, notice.clone()).await;
    if matches!(&result, Err(error) if error.exit == 3)
        && Owner::claim(plan.paths.clone())?.is_some()
    {
        // The last enabled installation may have disappeared while checking
        // the queue. Only independent demand justifies restoring the owner.
        match activate(session.launch, session.boot, session.directory).await? {
            Activation::AwaitingFirstSession => return Ok(()),
            Activation::Running => result = ipc::query(&plan.paths.endpoint, notice).await,
        }
    }
    let reply = result.map_err(|e| anyhow::anyhow!("update notification failed: {}", e.code))?;
    anyhow::ensure!(
        reply.error.is_none() && reply.status["available"] == true,
        "update notification rejected"
    );
    Ok(())
}

// Neither preparation nor successful startup pins an owner while we wait
// for queue.lock. An empty session list does not imply an empty singleton.
async fn activate(
    launch: &Launch,
    boot: &mut Handoff,
    directory: &Path,
) -> anyhow::Result<Activation> {
    let image = match launch {
        Launch::Selected { image, .. }
        | Launch::Disabled {
            previous: Some(image),
            ..
        } => image,
        Launch::Disabled { previous: None, .. } => return Ok(Activation::AwaitingFirstSession),
    };
    if Owner::claim(boot.paths.clone())?.is_none() {
        match refresh_owner(image, boot).await {
            Ok(()) => return Ok(Activation::Running),
            // An IPC failure is not proof of exit. A second claim accounts
            // for an owner that exited during the query or a refresh.
            Err(error) if Owner::claim(boot.paths.clone())?.is_none() => return Err(error),
            Err(_) => (),
        }
    }
    let needed = match launch {
        Launch::Selected { required, .. } => *required,
        Launch::Disabled { publisher, .. } => enabled_peer(boot, publisher).await,
    };
    if !needed {
        return Ok(Activation::AwaitingFirstSession);
    }
    spawn_monitor(image, boot, directory).await?;
    Ok(Activation::Running)
}

// The worker's stderr is a private log. A full filesystem or broken pipe
// must not panic between accepted retirement and a replacement or recovery.
fn report(message: std::fmt::Arguments<'_>) {
    use std::io::Write;
    let _ = writeln!(io::stderr(), "update: {message}");
}

/// The install caller only waits for preparation. This cache-resident process
/// holds the stable singleton during publication, so no old hook can become owner.
pub async fn worker(path: &Path) -> anyhow::Result<()> {
    let mut plan: Plan = read_json(path)?;
    plan.base.validate()?;
    if let Some(boot) = &plan.handoff {
        ipc::validate_deferred(&boot.deferred_updates)?;
    }
    let directory = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("plan parent missing"))?;
    let lock = super::singleton::coordination_file(&plan.paths.runtime, "update.lock", true)?;
    let lock_deadline = tokio::time::Instant::now() + PREPARE_TIMEOUT;
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) => (),
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < lock_deadline,
            "another update is still in progress"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    report(format_args!("preparation lock acquired"));
    let mut rollback = None;
    let switched = switch(&mut plan, directory, &mut rollback).await;
    let mut recover = async |error: &anyhow::Error| {
        if !error.is::<UnresolvedChild>()
            && let Some((image, boot)) = rollback.take()
        {
            match restore(image, boot, &plan.candidate.digest, directory).await {
                Ok(restored) => {
                    report(format_args!("previous monitor restored"));
                    return Some(restored);
                }
                Err(e) => report(format_args!("recovery incomplete: {e:#}")),
            }
        }
        None
    };
    // Restore before waiting for a writer or writing diagnostics. Keep the
    // original update error separate from the owner that should receive the
    // queue: a restored monitor can also exit while a writer holds the lock.
    let (result, mut target) = match switched {
        Ok(selected) => (Ok(()), selected),
        Err(error) => {
            let restored = recover(&error).await.map(|(image, boot)| Selection {
                launch: Launch::Selected {
                    image,
                    required: true,
                },
                boot,
                requests: Vec::new(),
                discovered: Vec::new(),
            });
            (Err(error), restored)
        }
    };
    // Serialize the last drain with enqueue, then release update.lock *under*
    // queue.lock. The enqueue side rechecks the gate after acquiring the queue.
    let drained = async {
        // Installer discoveries are in memory, not on disk. Deliver them to
        // the verified owner even if the persistent queue cannot be locked.
        let queue = queue_lock(&plan.paths).await;
        let mut drain = None;
        let mut activation = Ok(());
        if let Some(Selection {
            launch,
            boot,
            requests,
            discovered,
        }) = &mut target
        {
            match activate(launch, boot, directory).await {
                Ok(state) => {
                    let mut session = ActivationDrain {
                        launch,
                        boot,
                        directory,
                        running: matches!(state, Activation::Running),
                        admission_peers: BTreeMap::new(),
                        startup_acks: Vec::new(),
                    };
                    // Process temporary requests first: on a first install
                    // one of them may already have selected the desktop.
                    for request in requests.drain(..) {
                        match session.deliver(request.clone()).await {
                            Ok(Some(instance)) => {
                                session.remember_startup(instance, request);
                                continue;
                            }
                            Err(error) if error.is::<UnresolvedChild>() => return Err(error),
                            Err(error) => activation = activation.and(Err(error)),
                            Ok(None) => (),
                        }
                        // The temporary listener has no live ACK. Persist what
                        // we couldn't deliver, but don't strand other hooks if
                        // a record conflicts or the queue is unavailable.
                        if queue.is_ok() {
                            activation =
                                activation.and(remember_registration(&plan.paths, &request));
                        }
                    }
                    // Installer discovery only runs with a selected image and
                    // a verified owner. A rejection is not a pending hook.
                    for registration in discovered.drain(..) {
                        match register(&plan.paths, registration.clone()).await {
                            Ok(instance) => session.remember_startup(instance, registration),
                            Err(error) => activation = activation.and(Err(error)),
                        }
                    }
                    drain = Some(session);
                }
                Err(error) => {
                    recover(&error).await;
                    activation = Err(error);
                }
            }
        }
        let replay = if queue.is_ok() {
            replay_queued(&plan.paths, drain.as_mut()).await
        } else {
            Ok(())
        };
        // The recipient may be the original owner, its restored copy, or a
        // process first started by a late independent hook. Never start one
        // for this message or allow a queue error to suppress it. The update
        // gate keeps the resident scan out until the notification arrives.
        if let Some(session) = drain
            && session.running
            && matches!(session.launch, Launch::Disabled { .. })
        {
            activation = activation.and(notify_publication(&plan, session).await);
        }
        let _queue = queue?;
        std::fs::File::unlock(&lock)?;
        // An installer session rejection must not hide an independent replay
        // failure (in particular, a batch that exceeded the scan limit).
        match (activation, replay) {
            (Err(error), Err(replay)) => Err(error.context(format!("queue replay: {replay:#}"))),
            (activation, replay) => activation.and(replay),
        }
    }
    .await;
    if let Err(e) = &drained {
        report(format_args!("activation queue incomplete: {e:#}"));
    }
    let result = result
        .and(drained)
        .and_then(|()| write_json(&directory.join("complete.json"), &true));
    let diagnostic = plan.paths.runtime.join("update-error.json");
    if let Err(error) = result {
        let message = crate::diagnostics::sanitize(&format!("{error:#}"));
        for (name, marker) in [
            ("error.json", directory.join("error.json")),
            ("update-error.json", diagnostic),
        ] {
            if let Err(write_error) = write_json(&marker, &message) {
                report(format_args!("could not write {name}: {write_error}"));
            }
        }
        return Err(error);
    }
    if let Err(error) = std::fs::remove_file(diagnostic)
        && error.kind() != io::ErrorKind::NotFound
    {
        report(format_args!("could not clear update-error.json: {error}"));
    }
    Ok(())
}

struct DisabledSource {
    key: String,
    directory: PathBuf,
}

enum Launch {
    Selected {
        image: Binary,
        required: bool,
    },
    Disabled {
        previous: Option<Binary>,
        publisher: DisabledSource,
    },
}

struct Selection {
    launch: Launch,
    boot: Handoff,
    requests: Vec<Registration>,
    discovered: Vec<Registration>,
}

async fn check_candidate(image: &Binary, probe_path: &Path) -> anyhow::Result<()> {
    anyhow::ensure!(
        probe(probe_path).await?,
        "Replacement does not support the automatic-update handoff protocol"
    );
    verify_image(image)
}

// Keep the accepted state through the final ownership check, even when
// the candidate was already running before the queue became available.
async fn switch(
    plan: &mut Plan,
    directory: &Path,
    rollback: &mut Option<(Binary, Handoff)>,
) -> anyhow::Result<Option<Selection>> {
    let mut cached = None;
    let mut same_code = false;
    if plan.prepare {
        // An installer can reject an incompatible build before contacting
        // the owner. The installed file may still be the previous version.
        check_candidate(&plan.candidate, &plan.candidate.path).await?;
    }
    let current =
        match ipc::query(&plan.paths.endpoint, Operation::GetStatus { details: true }).await {
            Ok(reply) => Some(runtime_info(reply, &plan.paths)?),
            Err(e) if e.exit == 3 => None,
            Err(e) => anyhow::bail!("cannot coordinate monitor update: {}", e.code),
        };
    let mut existing_session = plan.handoff.is_some();
    let mut boot = plan.handoff.take().unwrap_or(Handoff {
        paths: plan.paths.clone(),
        session: DesktopSession::from(&plan.base),
        registrations: vec![],
        legacy_endpoints: vec![],
        effective_pause: None,
        source: Some(plan.publication.executable.clone()),
        rejected_updates: Default::default(),
        deferred_updates: Default::default(),
    });
    if !plan.prepare {
        // An installer can win the gate after a resident scan. Either a
        // new notice or its cancellation supersedes the scan. Still drain
        // queued registrations, without probing the now unrelated file.
        let target = &plan.publication.plugin_root;
        if let Some(info) = &current
            && boot.deferred_updates.get(target) != info.deferred_updates.get(target)
        {
            report(format_args!("resident switch superseded"));
            return Ok(None);
        }
        // Respect execution policy at the installed location.
        check_candidate(&plan.candidate, &plan.publication.executable).await?;
    }
    report(format_args!("candidate verified"));
    let mut client_images = if plan.discover_root {
        vec![]
    } else {
        vec![plan.publication.executable.clone()]
    };
    if let Some(info) = current {
        existing_session = true;
        plan.paths = info.paths.clone();
        // Preparation and the resident monitor already staged and verified
        // the candidate. Only a different owner cache needs another copy.
        let bin = plan.paths.state.join("bin");
        let cache_dir = bin.join(&plan.candidate.digest);
        if plan.candidate.path == cache_dir.join(super::cache::FILENAME) {
            crate::local::private_dir(&plan.paths.state)?;
            crate::local::private_dir(&bin)?;
            crate::local::private_dir(&cache_dir)?;
            verify_image(&plan.candidate)?;
        } else {
            let candidate = super::cache::stage(&plan.candidate.path, &plan.paths.state)?;
            anyhow::ensure!(
                candidate.digest == plan.candidate.digest,
                "replacement cache identity changed"
            );
            plan.candidate = candidate;
        }
        same_code = info.digest == plan.candidate.digest;
        if info.executable.starts_with(&bin) {
            cached = Some(Binary {
                path: info.executable.clone(),
                digest: info.digest.clone(),
            });
            boot = Handoff::captured(info);
        } else {
            // The checkout can be replaced during publication. Keep a
            // restartable copy of the original image, not its old name.
            let image = super::cache::stage(&info.executable, &plan.paths.state)?;
            anyhow::ensure!(image.digest == info.digest, "previous executable changed");
            boot = retire(&plan.paths, image, &plan.candidate.digest, rollback).await?;
        }
        client_images.extend(
            boot.registrations
                .iter()
                .map(|r| super::cache::installed(&r.plugin_root)),
        );
    }
    plan.paths = boot.paths.clone();
    report(format_args!(
        "previous monitor described; cached={}",
        cached.is_some()
    ));
    let owner = if cached.is_some() {
        None
    } else {
        Some(claim_after_stop(&plan.paths).await?)
    };
    #[cfg(windows)]
    super::update_windows::close_installed_clients(&client_images).await?;
    #[cfg(not(windows))]
    let _ = client_images;
    let mut requests = Vec::new();
    write_json(&directory.join("ready.json"), &true)?;
    report(format_args!("ready for installation publication"));
    let enabled = {
        let (tx, mut incoming) = tokio::sync::mpsc::channel(16);
        let listener = async {
            if let Some(owner) = &owner {
                let _ = owner.serve(tx).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::pin!(listener);
        let deadline =
            tokio::time::Instant::now() + std::time::Duration::from_millis(plan.timeout_ms);
        let check_deadline = || -> anyhow::Result<()> {
            anyhow::ensure!(
                tokio::time::Instant::now() < deadline,
                "installation did not publish the prepared executable"
            );
            Ok(())
        };
        let mut last_mismatch = None;
        let mut poll = tokio::time::interval(PUBLICATION_POLL);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = poll.tick() => {
                    check_deadline()?;
                    let plugin = if plan.direct { endpoint_plugin(&plan.base.endpoint).await? } else { installed_plugin(&plan.base).await? };
                    let mut published = None;
                    if let Some(plugin) = plugin {
                        let linked_source = plugin.source.as_ref().and_then(|s| s.resolved_commit.as_ref()).is_none() && plan.source_root.as_ref().is_some_and(|root| root == Path::new(&plugin.plugin_root));
                        if (plan.discover_root || linked_source) && Path::new(&plugin.plugin_root).is_absolute() {
                            plan.publication.plugin_root = plugin.plugin_root.clone().into();
                            plan.publication.executable = super::cache::installed(&plan.publication.plugin_root);
                            plan.base.plugin_root = plan.publication.plugin_root.clone();
                        }
                        if plan.publication.registry_matches(&plugin, linked_source) {
                            let stamp = Stamp::read(&plan.publication.executable);
                            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                            if plan.publication.file_matches(&mut last_mismatch, stamp, crate::clock::now_ms(), remaining)? {
                                published = Some(plugin.enabled);
                            }
                        }
                    }
                    // Neither a slow registry reply nor a slow read extends the publication window.
                    check_deadline()?;
                    if let Some(enabled) = published { break enabled; }
                }
                _ = &mut listener => anyhow::bail!("update listener stopped"),
                Some(message) = incoming.recv() => {
                    if let Operation::RegisterAndRefresh { registration } = message.request.operation
                        && registration.validate().is_ok() && !requests.contains(&registration) { requests.push(registration); }
                    // Dropping the reply closes the stream: status means unavailable,
                    // never an invented available snapshot or a zero-agent observation.
                },
            }
        }
    };
    report(format_args!(
        "installation publication verified at {}",
        plan.publication.plugin_root.display()
    ));
    if !enabled {
        // A checkout owner may already have retired to let the installer
        // replace its files. Resume its staged bytes, without blacklisting
        // a perfectly good update that can become eligible after enable.
        drop(owner);
        let publisher = DisabledSource {
            key: plan.base.root_key(),
            directory: plan.publication.plugin_root.clone(),
        };
        let previous = if let Some((image, _)) = rollback.take() {
            // Do not leave another enabled installation without its monitor
            // while a writer holds queue.lock. Recheck ownership at the drain.
            if enabled_peer(&mut boot, &publisher).await {
                spawn_monitor(&image, &boot, directory).await?;
            }
            Some(image)
        } else {
            cached
        };
        return Ok(Some(Selection {
            launch: Launch::Disabled {
                previous,
                publisher,
            },
            boot,
            requests,
            discovered: Vec::new(),
        }));
    }
    let reuse_cached = same_code && cached.is_some();
    if let Some(image) = cached
        && !same_code
    {
        // Publication can outlive the initial probe. Refuse a changed or
        // no-longer-executable cache entry while the old owner still runs.
        verify_image(&plan.candidate)?;
        boot = retire(&plan.paths, image, &plan.candidate.digest, rollback).await?;
        drop(claim_after_stop(&plan.paths).await?);
    }
    drop(owner);
    // Installer discoveries and incoming requests have not passed the live
    // session guard. Mixing them into a retiring owner's state can prevent
    // startup before the controller has a chance to reject a foreign bus.
    requests.retain(|r| !boot.registrations.contains(r));
    let mut discovered = Vec::new();
    if !plan.direct {
        for r in plan.base.running_registrations().await? {
            if !boot.registrations.contains(&r) && !requests.contains(&r) {
                discovered.push(r);
            }
        }
    }
    let first = requests.first().or_else(|| discovered.first());
    if !existing_session && let Some(first) = first {
        // A first request selects the bus, but only the live controller
        // may admit it. It was never accepted by a retiring owner.
        first.validate()?;
        boot.session = DesktopSession::from(first);
    }
    boot.source = Some(plan.publication.executable.clone());
    // Only switching to different bytes supersedes earlier publications.
    // A checkout may require a restart even for identical bytes. The saved
    // rollback state is separate and must keep its pending installations.
    if !same_code {
        boot.deferred_updates.clear();
    }
    report(format_args!(
        "starting monitor with {} known roots",
        boot.registrations.len()
    ));
    // Only a first install may wait for a queued root. Even if an identical
    // cached owner exits during publication, its session still defines the bus.
    let needs_monitor = existing_session || first.is_some();
    if !reuse_cached && needs_monitor {
        spawn_monitor(&plan.candidate, &boot, directory).await?;
    }
    Ok(Some(Selection {
        launch: Launch::Selected {
            image: plan.candidate.clone(),
            required: needs_monitor,
        },
        boot,
        requests,
        discovered,
    }))
}

/// Produce an update from explicit runtime inputs; the CLI only captures these.
pub async fn prepare_from(
    paths: super::paths::Paths,
    source: PathBuf,
    mut base: crate::herdr::discovery::Registration,
    source_root: PathBuf,
    expected_commit: Option<String>,
) -> anyhow::Result<()> {
    base.validate()?;
    let installed = installed_plugin(&base).await?;
    let discover_root = installed.is_none();
    if let Some(plugin) = installed {
        base.plugin_root = plugin.plugin_root.into();
    }
    let state = paths.state.clone();
    let image = tokio::task::spawn_blocking(move || super::cache::stage(&source, &state)).await??;
    let plan = Plan {
        publication: Publication {
            executable: super::cache::installed(&base.plugin_root),
            digest: image.digest.clone(),
            plugin_root: base.plugin_root.clone(),
            expected_commit,
        },
        paths,
        candidate: image.clone(),
        base,
        handoff: None,
        prepare: true,
        direct: false,
        discover_root,
        source_root: Some(std::fs::canonicalize(source_root)?),
        timeout_ms: PUBLICATION_TIMEOUT_MS,
    };
    let mut ticket = launch(&plan, &image.path)?;
    let deadline = tokio::time::Instant::now() + PREPARE_TIMEOUT;
    loop {
        if ticket.directory.join("ready.json").is_file() {
            return Ok(());
        }
        if let Ok(error) = read_json::<String>(&ticket.directory.join("error.json")) {
            anyhow::bail!("update preparation failed: {error}");
        }
        if ticket.exited()?.is_some() {
            anyhow::bail!("update preparation process exited; inspect application logs");
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "update preparation deadline expired"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

#[cfg(test)]
mod tests;
