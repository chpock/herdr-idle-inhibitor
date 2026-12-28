//! Update publication is distinct from monitor activation: no saved Pause changes.
use super::{
    cache::{Binary, Stamp, fingerprint},
    ipc::{self, DesktopSession, Operation, RuntimeInfo},
    paths::Paths,
    singleton::Owner,
};
use crate::herdr::{
    discovery::{Registration, normalize_endpoint},
    protocol::{Plugin, PluginSource, endpoint_plugin, installed_plugin},
};
use anyhow::Context;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io,
    path::{Path, PathBuf},
    time::Duration,
};

mod activation;
mod publication;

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
                || self.expected_commit.as_ref()
                    == plugin
                        .source
                        .as_ref()
                        .and_then(|s| s.resolved_commit.as_ref()))
    }

    // Herdr can replace the files at the registered path or publish the
    // checkout it built in place. Only a first install has no known target.
    // Keep the original path available if a poll sees a partial publication.
    fn registered_target(
        &self,
        plugin: &Plugin,
        source_root: Option<&Path>,
        discover_root: bool,
        previous: Option<&PluginSource>,
    ) -> Option<Self> {
        let root = Path::new(&plugin.plugin_root);
        let built_here = source_root.is_some_and(|prepared| {
            // Windows canonicalization adds a verbatim prefix which need not
            // appear in Herdr's registry. Keep Herdr's spelling in the notice.
            root == prepared
                || cfg!(windows) && std::fs::canonicalize(root).is_ok_and(|p| p == prepared)
        });
        let source = plugin.source.as_ref();
        let prior_commit = previous.and_then(|s| s.resolved_commit.as_ref());
        let linked = built_here
            && prior_commit.is_none()
            && source.and_then(|s| s.resolved_commit.as_ref()).is_none();
        // A different GitHub checkout must match the prepared revision,
        // not just contain a copy of the same executable.
        let prepared_checkout = built_here && self.expected_commit.is_some();
        if root != self.plugin_root && !(discover_root || linked || prepared_checkout) {
            return None;
        }
        let mut target = self.clone();
        if root != self.plugin_root {
            target.plugin_root = root.to_owned();
            target.executable = super::cache::installed(root);
        } else if self.expected_commit.is_some() && self.expected_commit.as_ref() == prior_commit {
            // Herdr publishes after the preparation command returns. The old
            // row can already have the requested revision and identical bytes.
            // Compare two known stamps, not their order: clocks can go back.
            if previous?.installed_unix_ms? == source?.installed_unix_ms? {
                return None;
            }
        }
        target.registry_matches(plugin, linked).then_some(target)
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
    stamp: Option<Stamp>,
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
            old.image.path == path
                && old.stamp.as_ref() == Some(&stamp)
                && now_ms < old.recheck_at_ms
        }) {
            return Ok(None);
        }
        Ok(Some(Self {
            image: Binary {
                path: path.into(),
                digest: fingerprint(path)?,
            },
            stamp: Some(stamp),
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

    pub(crate) fn rebuilt(&self, sample: &Observed) -> bool {
        let path = &sample.image.path;
        self.samples
            .get(&SourceKey::Installed(path.clone()))
            .map_or_else(
                || *path == self.source,
                |old| old.image.digest != sample.image.digest,
            )
    }

    pub(crate) fn record_mismatch(&mut self, root: &Path, digest: String) {
        // The helper read these bytes, not the metadata currently on disk.
        // Compare against them on the next scan without taking a cache hit.
        self.record_installed(Observed {
            image: Binary {
                path: super::cache::installed(root),
                digest,
            },
            stamp: None,
            recheck_at_ms: 0,
        });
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
    pub(crate) fn initial(paths: Paths, session: DesktopSession) -> Self {
        Self {
            paths,
            session,
            registrations: vec![],
            legacy_endpoints: vec![],
            effective_pause: None,
            source: None,
            rejected_updates: Default::default(),
            deferred_updates: Default::default(),
        }
    }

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

/// A file scan belongs to one running process. It needs no speculative
/// copy of that process's registrations, Pause or recovery state.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scan {
    pub instance_id: String,
    pub deferred: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub paths: super::paths::Paths,
    pub candidate: Binary,
    pub publication: Publication,
    pub base: crate::herdr::discovery::Registration,
    pub scan: Option<Scan>,
    pub direct: bool,
    pub discover_root: bool,
    pub source_root: Option<PathBuf>,
    /// Registry source at the original destination before Herdr publishes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_source: Option<PluginSource>,
    pub timeout_ms: u64,
}

pub struct Ticket {
    child: std::process::Child,
    digest: String,
    pub directory: PathBuf,
}
impl Ticket {
    pub fn exited(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.child.try_wait()
    }

    pub(crate) fn rejected_digest(&self, status: std::process::ExitStatus) -> Option<String> {
        (status.code() == Some(i32::from(REJECTED_IMAGE))).then(|| self.digest.clone())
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

// Neither a temporary listener nor a published queue record proves that
// this request can still supply a usable desktop for the first launch.
fn checked_endpoint(request: &Registration) -> anyhow::Result<String> {
    request.validate()?;
    normalize_endpoint(&request.endpoint)
}

async fn registration_reply(
    paths: &Paths,
    registration: Registration,
) -> anyhow::Result<ipc::Reply> {
    ipc::query(
        &paths.endpoint,
        Operation::ReplayRegistration { registration },
    )
    .await
    .map_err(|e| anyhow::anyhow!("queued activation failed: {}", e.code))
}

fn accepted_registration(reply: ipc::Reply) -> anyhow::Result<String> {
    anyhow::ensure!(
        reply.error.is_none() && reply.status["available"] == true,
        "queued activation was rejected"
    );
    Ok(reply.status["monitor"]["instance_id"]
        .as_str()
        .context("missing activation owner")?
        .to_owned())
}

// Probe independent first-session sockets in bounded waves. Consume replies
// in queue order so a fast peer cannot choose a later desktop. A positive
// reply belongs to a single check, never to a duplicate or another pass.
#[derive(Default)]
struct AdmissionChecks {
    left: Duration,
    pending: VecDeque<String>,
    silent: BTreeSet<String>,
    disabled: BTreeSet<String>,
    // A definitive reply in configuration order closes its group for this
    // batch, not for the subsequent disk scan. Speculative probes alone
    // cannot decide which peer speaks for its configuration.
    disabled_roots: BTreeSet<String>,
    replies: BTreeMap<String, anyhow::Result<Option<PathBuf>>>,
}

impl AdmissionChecks {
    fn new(left: Duration, endpoints: impl Iterator<Item = String>) -> Self {
        let mut seen = BTreeSet::new();
        let pending = endpoints.filter(|e| seen.insert(e.clone())).collect();
        Self {
            left,
            pending,
            ..Self::default()
        }
    }

    async fn direct(&mut self, endpoint: &String) -> anyhow::Result<Option<PathBuf>> {
        use futures_util::{StreamExt, stream};
        if self.disabled.contains(endpoint) {
            return Ok(None);
        }
        if let Some(reply) = self.replies.remove(endpoint) {
            return reply;
        }
        if self.silent.contains(endpoint) {
            return Ok(None);
        }
        // Small batches need no lookahead. For a full disk queue, 64 slots
        // give each of 16 waves 125 ms rather than 2 ms per serial request.
        const SLOTS: usize = 64;
        let Some(offset) = self.pending.iter().position(|peer| peer == endpoint) else {
            // Another registration at a previously enabled address needs
            // fresh evidence. Never reuse the earlier positive verdict.
            return Ok(self
                .check(vec![(true, endpoint)])
                .await?
                .map(|(path, _)| path));
        };
        // Preceding entries were already acknowledged or ineligible.
        self.pending.drain(..offset);
        let count = self.pending.len();
        let width = if count < 16 { 1 } else { SLOTS };
        let budget = self.left / count.div_ceil(width) as u32;
        let start = tokio::time::Instant::now();
        let batch = self.pending.drain(..count.min(width));
        let mut probes = stream::iter(batch)
            .map(|peer| async move {
                let answer = enabled_installation(vec![((), &peer)], budget, None).await;
                (peer, answer.map(|reply| reply.map(|(path, _)| path)))
            })
            .buffer_unordered(width);
        while let Some((peer, answer)) = probes.next().await {
            if answer.is_err() {
                self.silent.insert(peer.clone());
            } else if matches!(answer, Ok(None)) {
                self.disabled.insert(peer.clone());
            }
            self.replies.insert(peer, answer);
        }
        self.left = self.left.saturating_sub(start.elapsed().min(budget));
        self.replies
            .remove(endpoint)
            .context("missing admission check")?
    }

    async fn check(
        &mut self,
        peers: Vec<(bool, &String)>,
    ) -> anyhow::Result<Option<(PathBuf, bool)>> {
        let budget = self.left / (self.pending.len() + 1) as u32;
        let start = tokio::time::Instant::now();
        let response = enabled_installation(peers, budget, Some(self)).await;
        self.left = self.left.saturating_sub(start.elapsed().min(budget));
        response
    }
}

struct ActivationDrain<'a> {
    launch: &'a mut Launch,
    rollback: Option<(Binary, Handoff)>,
    restart_error: Option<anyhow::Error>,
    boot: &'a mut Handoff,
    directory: &'a Path,
    state: Activation,
    // An inherited empty monitor has a fixed bus but no registered desktop.
    // Process readiness alone is not evidence of a live first registration.
    established: bool,
    checks: AdmissionChecks,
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
    fn needs_probe(&self) -> bool {
        !self.state.running() || !self.established || matches!(self.launch, Launch::Disabled { .. })
    }

    async fn deliver(&mut self, registration: Registration) -> anyhow::Result<Option<String>> {
        if !self.needs_probe() {
            return self.admit(registration).await.map(Some);
        }
        if self.launch.excludes(&registration) {
            return Ok(None);
        }
        let response = if matches!(self.launch, Launch::Disabled { .. }) {
            let key = registration.root_key();
            // Preserve arrival order even when an earlier sibling closed
            // this batch. Disk replay can need that sibling's fallback if
            // the first peer disappears and files arrive in another order.
            let peers = self.admission_peers.entry(key.clone()).or_insert_with(|| {
                self.boot
                    .registrations
                    .iter()
                    .filter(|r| r.root_key() == key)
                    .map(|r| r.endpoint.clone())
                    .collect()
            });
            if !peers.contains(&registration.endpoint) {
                peers.push(registration.endpoint.clone());
            }
            // Check independent addresses in waves, but apply the first valid
            // answer in configuration order, never in completion order. A
            // duplicate negative cannot consume the next configuration's slot.
            if self.checks.silent.contains(&registration.endpoint) {
                // A wave may have finished this probe before its record was
                // visited. Surface that failure once; skip only later repeats.
                if let Some(Err(error)) = self.checks.replies.remove(&registration.endpoint) {
                    return Err(error);
                }
                return Ok(None);
            }
            if self.checks.disabled_roots.contains(&key) {
                // No probe is due for this record. Don't reserve its time
                // when sharing the remaining budget with independent roots.
                self.checks.pending.retain(|p| p != &registration.endpoint);
                return Ok(None);
            }
            let mut eligible = peers.iter().filter(|p| !self.checks.silent.contains(*p));
            let first = eligible.next().context("missing admission peer")?;
            let decision = if *first == registration.endpoint && eligible.next().is_none() {
                self.checks
                    .direct(&registration.endpoint)
                    .await?
                    .map(|path| (path, true))
            } else {
                self.checks.pending.retain(|p| p != &registration.endpoint);
                let peers = peers
                    .iter()
                    .filter(|endpoint| !self.checks.silent.contains(*endpoint))
                    .map(|endpoint| (endpoint == &registration.endpoint, endpoint))
                    .collect();
                self.checks.check(peers).await?
            };
            if decision.is_none() {
                self.checks.disabled_roots.insert(key);
            }
            decision
        } else {
            self.checks
                .direct(&registration.endpoint)
                .await?
                .map(|path| (path, true))
        };
        let Some((root, responder)) = response else {
            return Ok(None);
        };
        anyhow::ensure!(
            root == registration.plugin_root,
            "queued installation changed"
        );
        // A sibling's verdict governs the configuration, but only the
        // requesting server can supply evidence for the first desktop.
        if !self.established && !responder {
            let Some(path) = self.checks.direct(&registration.endpoint).await? else {
                return Ok(None);
            };
            anyhow::ensure!(path == root, "queued installation changed");
        }
        // The last enabled installation can disappear during the Herdr
        // round trip. Only a free singleton, never a failed socket call,
        // authorizes a restart for this independently verified hook.
        if self.state.running() {
            match self.admit(registration.clone()).await {
                Ok(instance) => return Ok(Some(instance)),
                // Discovery can preselect a bus without admitting a server.
                // If this verified request exposed the mismatch and the empty
                // child retired, use this request's bus for its one launch.
                Err(error) if !self.state.running() => {
                    if self.boot.session.bus == registration.bus {
                        return Err(error);
                    }
                }
                Err(error) if Owner::claim(self.boot.paths.clone())?.is_none() => {
                    return Err(error);
                }
                Err(_) => self.state = Activation::AwaitingFirstSession,
            }
        }
        self.start(&registration).await?;
        self.admit(registration).await.map(Some)
    }

    // A registration, a conditional exit refusal or the follow-up after a
    // lost reply can each report a newer Pause before the owner disappears.
    fn remember_pause(&mut self, reply: &ipc::Reply) -> anyhow::Result<()> {
        let control = &reply.status["control"];
        self.boot.effective_pause = if control["pause_persisted"]
            .as_bool()
            .context("missing Pause persistence")?
        {
            None
        } else {
            Some(control["paused"].as_bool().context("missing live Pause")?)
        };
        Ok(())
    }

    // A status response can refresh the handoff, but cannot acknowledge a
    // registration or authorize shutdown. Only the owner lock proves exit.
    async fn monitor_responding(&mut self) -> anyhow::Result<bool> {
        let Ok(reply) = ipc::query(
            &self.boot.paths.endpoint,
            Operation::GetStatus { details: false },
        )
        .await
        else {
            return Ok(false);
        };
        self.remember_pause(&reply)?;
        Ok(true)
    }

    async fn admit(&mut self, registration: Registration) -> anyhow::Result<String> {
        // An IPC timeout may hide an acceptance. Only an explicit rejection
        // from our own first-session child permits conditional retirement.
        let reply = match registration_reply(&self.boot.paths, registration.clone()).await {
            Ok(reply) => reply,
            Err(error) => {
                // Capture a live override while another hook can still need
                // a restart. Keep this unacknowledged record on disk.
                if self.needs_probe() {
                    self.monitor_responding().await?;
                }
                return Err(error);
            }
        };
        self.remember_pause(&reply)?;
        if let Activation::FirstSession(instance_id) = &self.state
            && reply.error.is_some()
            && reply.status["monitor"]["instance_id"] == *instance_id
        {
            // Retirement also checks that this override has not changed.
            let stop = Operation::RetireIfEmpty {
                instance_id: instance_id.clone(),
                unsaved_pause: self.boot.effective_pause,
            };
            // The child closes admission before writing the exit reply, but
            // still owns the singleton during native cleanup. A lost reply
            // must not strand the next hook. Don't wait on a serving owner
            // or infer exit from a broken connection: require the lock below.
            let retiring = match ipc::query(&self.boot.paths.endpoint, stop).await {
                Ok(stopped) => {
                    self.remember_pause(&stopped)?;
                    stopped.error.is_none()
                }
                Err(_) => !self.monitor_responding().await?,
            };
            if retiring {
                drop(claim_after_stop(&self.boot.paths).await?);
                self.state = Activation::AwaitingFirstSession;
            }
        }
        let instance = accepted_registration(reply)?;
        self.state = Activation::Running;
        if !self.established {
            // An empty owner inherits the bus, but the first accepted
            // registration selects the desktop for all later discoveries.
            self.boot.session.desktop.clone_from(&registration.desktop);
        }
        self.established = true;
        // Only disabled publication can restart its recipient while checking
        // a later request. Carry forward what that recipient actually accepted,
        // not the rest of the queue or the original rollback snapshot.
        if matches!(self.launch, Launch::Disabled { .. })
            && !self.boot.registrations.contains(&registration)
        {
            self.boot.session = DesktopSession::from(&registration);
            self.boot.registrations.push(registration);
        }
        Ok(instance)
    }

    async fn start(&mut self, registration: &Registration) -> anyhow::Result<()> {
        let staged;
        let image = match &mut *self.launch {
            // A live owner may exit during the admission probe. Even with
            // no registrations, its bus belongs to the handoff, not the hook.
            Launch::Selected {
                image,
                initial: Activation::Running,
            } => {
                if let Err(error) = spawn_monitor(image, self.boot, self.directory).await {
                    // The replacement exited after readiness but before its
                    // first admission. Restore before retrying this very hook:
                    // a second scan could miss it or exceed the replay limit.
                    if error.is::<UnresolvedChild>() {
                        return Err(error);
                    }
                    let error = error.context(RejectedImage);
                    let Some((previous, mut saved)) = self.rollback.take() else {
                        return Err(error);
                    };
                    saved.effective_pause = self.boot.effective_pause;
                    // Propagate a failed restoration too: an unresolved child
                    // must stop the drain before another hook can try to spawn.
                    let (restored, boot) =
                        restore(previous, saved, Some(&image.digest), self.directory)
                            .await
                            .with_context(|| format!("{error:#}; recovery incomplete"))?;
                    report(format_args!("previous monitor restored"));
                    *image = restored;
                    *self.boot = boot;
                    self.restart_error = Some(error);
                }
                self.state = Activation::Running;
                return Ok(());
            }
            Launch::Selected { image, .. } => &*image,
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
                    spawn_monitor(previous, self.boot, self.directory).await?;
                    self.state = Activation::Running;
                    return Ok(());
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
        self.state =
            Activation::FirstSession(spawn_monitor(image, self.boot, self.directory).await?);
        Ok(())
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

// Size probe slices only for records eligible for delivery. Read each again
// at admission rather than keeping up to 1,024 full environments in memory.
fn queued_registration(path: &Path, keyed: bool) -> anyhow::Result<(String, Registration)> {
    anyhow::ensure!(
        std::fs::symlink_metadata(path)?.is_file(),
        "unsafe queued activation"
    );
    let bytes = read_private(path)?;
    let key = format!("{:x}", Sha256::digest(&bytes));
    if keyed {
        anyhow::ensure!(
            path.file_stem() == Some(key.as_ref()),
            "queued activation does not match its key"
        );
    }
    let mut registration: Registration = serde_json::from_slice(&bytes)?;
    registration.endpoint = checked_endpoint(&registration)?;
    Ok((key, registration))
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
    let mut inherited_session = None;
    // A stale disk request is not proof of another active desktop. Use
    // the established owner's session for the whole batch. An empty owner
    // still decides its first registration (including the bus check) live.
    let mut replay_session =
        if records.is_empty() || drain.as_ref().is_some_and(|d| !d.state.running()) {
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
            let established = !info.registrations.is_empty() || !info.legacy_endpoints.is_empty();
            if let Some(d) = &mut drain {
                d.established = established;
                // An empty replacement can accept a live Pause while the
                // updater waits for the queue. Carry the latest observed
                // override into a restart or fallback during admission.
                d.boot.effective_pause = info.effective_pause;
            } else if !established {
                // Activation may have failed to refresh an empty owner that
                // still responds. Replay cannot start or retire it, but its
                // first hook must still prove it belongs to a live server.
                inherited_session = Some(info.session.clone());
            }
            if let (Some(d), Some(instance)) = (&drain, &replay_owner) {
                startup = confirmed_startup(&d.startup_acks, instance, &info.registrations)?;
            }
            established.then_some(info.session)
        };
    let needs_probe =
        inherited_session.is_some() || drain.as_ref().is_some_and(|d| d.needs_probe());
    let launch = drain.as_ref().map(|d| &*d.launch);
    let endpoints = records.iter().filter_map(|(path, keyed)| {
        let (_, registration) = queued_registration(path, *keyed).ok()?;
        if launch.is_some_and(|l| l.excludes(&registration))
            || inherited_session
                .as_ref()
                .is_some_and(|s| s.bus != registration.bus)
        {
            return None;
        }
        Some(registration.endpoint)
    });
    let mut checks = AdmissionChecks::default();
    if needs_probe {
        let budget = drain
            .as_ref()
            .map_or(PEER_BUDGET, |d| d.checks.left + PEER_BUDGET / 2);
        checks = AdmissionChecks::new(budget, endpoints);
        if let Some(d) = &mut drain {
            d.checks = std::mem::take(&mut checks);
        }
    }
    for (path, keyed) in records {
        let result: anyhow::Result<()> = async {
            let (key, registration) = queued_registration(&path, keyed)?;
            if acknowledged.contains(&key) {
                return Ok(std::fs::remove_file(path)?);
            }
            if replay_session.as_ref().is_some_and(|session| {
                session.bus != registration.bus || session.desktop != registration.desktop
            }) {
                return Ok(()); // Leave the record for its own desktop.
            }
            if let Some(session) = &inherited_session {
                if registration.bus != session.bus {
                    return Ok(());
                }
                let Some(root) = checks.direct(&registration.endpoint).await? else {
                    return Ok(());
                };
                anyhow::ensure!(
                    root == registration.plugin_root,
                    "queued installation changed"
                );
            }
            let accepted_session = DesktopSession::from(&registration);
            // Match the entire normalized request, including its environment
            // and bus. An endpoint alone is not a registration identity.
            if startup.is_empty() || !startup.contains(&serde_json::to_vec(&registration)?) {
                let delivery = match &mut drain {
                    Some(drain) => drain.deliver(registration).await,
                    None => registration_reply(paths, registration)
                        .await
                        .and_then(accepted_registration)
                        .map(Some),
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
            inherited_session = None;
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

pub fn launch(plan: &Plan, helper: &Path) -> anyhow::Result<Ticket> {
    plan.base.validate()?;
    let directory = plan
        .paths
        .state
        .join("updates")
        .join(uuid::Uuid::new_v4().to_string());
    let path = directory.join("plan.json");
    write_json(&path, plan)?;
    let child = super::bootstrap::detached(helper, &plan.paths, &DesktopSession::from(&plan.base))?
        .arg("_upgrade_worker")
        .arg(path)
        .spawn()?;
    Ok(Ticket {
        child,
        directory,
        digest: plan.candidate.digest.clone(),
    })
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
) -> anyhow::Result<String> {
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
            return reply.status["monitor"]["instance_id"]
                .as_str()
                .context("missing startup owner")
                .map(str::to_owned);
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

async fn spawn_monitor(image: &Binary, boot: &Handoff, directory: &Path) -> anyhow::Result<String> {
    boot.validate_resume()?;
    // Both the prepared image and the fallback may have sat in the cache
    // throughout publication. Never execute a substitute under the old name.
    verify_image(image)?;
    let path = directory.join("resume.json");
    write_json(&path, boot)?;
    let mut child = super::bootstrap::detached(&image.path, &boot.paths, &boot.session)?
        .arg("_resume")
        .arg(path)
        .spawn()?;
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

async fn restore(
    image: Binary,
    mut boot: Handoff,
    rejected: Option<&str>,
    directory: &Path,
) -> anyhow::Result<(Binary, Handoff)> {
    // A checkout owner can retire before publication. Restoring it after
    // a registry failure says nothing about the bytes of another install.
    if let Some(digest) = rejected {
        boot.rejected_updates.insert(digest.into());
    }
    // The update gate excludes normal launches. A surviving or unrelated
    // singleton still precludes fallback even if its socket does not answer.
    let owner = Owner::claim(boot.paths.clone())?.context("monitor ownership still held")?;
    drop(owner);
    spawn_monitor(&image, &boot, directory).await?;
    Ok((image, boot))
}

async fn recover(
    error: &anyhow::Error,
    rollback: Option<(Binary, Handoff)>,
    candidate: &str,
    directory: &Path,
) -> Option<(Binary, Handoff)> {
    if error.is::<UnresolvedChild>() {
        return None;
    }
    let (image, boot) = rollback?;
    let rejected = error.is::<RejectedImage>().then_some(candidate);
    match restore(image, boot, rejected, directory).await {
        Ok(restored) => {
            report(format_args!("previous monitor restored"));
            Some(restored)
        }
        Err(e) => {
            report(format_args!("recovery incomplete: {e:#}"));
            None
        }
    }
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
            accepted_registration(registration_reply(&boot.paths, registration.clone()).await?)?;
        }
    }
    Ok(())
}

#[derive(Clone)]
enum Activation {
    Running,
    // The only bus chosen without an inherited session. Bind cleanup to
    // the child that actually answered the startup identity check.
    FirstSession(String),
    AwaitingFirstSession,
}

impl Activation {
    fn running(&self) -> bool {
        !matches!(self, Self::AwaitingFirstSession)
    }
}

// Return the responder's identity along with its path. Restoration needs
// the inherited index, while first admission needs to know who replied.
async fn enabled_installation<T>(
    peers: Vec<(T, &String)>,
    budget: Duration,
    mut checks: Option<&mut AdmissionChecks>,
) -> anyhow::Result<Option<(PathBuf, T)>> {
    use crate::herdr::protocol;
    let deadline = tokio::time::Instant::now() + budget;
    let count = peers.len();
    let mut failure = protocol::Failure::Unavailable;
    for (offset, (index, endpoint)) in peers.into_iter().enumerate() {
        // A definitive negative also ends a fallback search. Rechecking it
        // for each sibling could turn it into a timeout and let a later,
        // stale positive override the configuration's decision.
        if checks
            .as_ref()
            .is_some_and(|c| c.disabled.contains(endpoint))
        {
            return Ok(None);
        }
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
            Ok(Ok(Some(installation))) if installation.enabled => {
                return Ok(Some((installation.path, index)));
            }
            Ok(Ok(_)) => {
                if let Some(checks) = checks {
                    // The preferred peer may itself have a later disk record.
                    // Don't let an unrelated wave reprobe it and turn this
                    // answer into a transport failure before that record.
                    checks.pending.retain(|peer| peer != endpoint);
                    checks.disabled.insert(endpoint.clone());
                }
                return Ok(None);
            }
            // The protocol's own deadline can fire before our outer slice.
            Ok(Err(protocol::Failure::Timeout)) | Err(_) => failure = protocol::Failure::Timeout,
            Ok(Err(error)) => {
                failure = error;
                continue;
            }
        }
        if let Some(checks) = checks.as_deref_mut() {
            // An ordered fallback can exhaust a peer before its own record
            // is visited. A silent peer will not be queried again this pass.
            checks.pending.retain(|peer| peer != endpoint);
            checks.silent.insert(endpoint.clone());
        }
    }
    anyhow::bail!("installation check failed: {failure:?}")
}

const PEER_BUDGET: Duration = Duration::from_secs(2);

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
    let budget = PEER_BUDGET;
    let per_root = budget / groups.len().div_ceil(SLOTS).max(1) as u32;
    let checks = stream::iter(groups)
        .map(|peers| async move {
            let (path, index) = enabled_installation(peers, per_root, None).await.ok()??;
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
            _ => result = ipc::query(&plan.paths.endpoint, notice).await,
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
            Ok(()) => {
                return Ok(match launch {
                    Launch::Selected { initial, .. } => initial.clone(),
                    Launch::Disabled { .. } => Activation::Running,
                });
            }
            // An IPC failure is not proof of exit. A second claim accounts
            // for an owner that exited during the query or a refresh.
            Err(error) if Owner::claim(boot.paths.clone())?.is_none() => return Err(error),
            Err(_) => (),
        }
    }
    let needed = match launch {
        Launch::Selected { initial, .. } => initial.running(),
        Launch::Disabled { publisher, .. } => enabled_peer(boot, publisher).await,
    };
    if !needed {
        return Ok(Activation::AwaitingFirstSession);
    }
    let result = spawn_monitor(image, boot, directory).await;
    if let Launch::Selected { initial, .. } = launch {
        let id = result.context(RejectedImage)?;
        if matches!(initial, Activation::FirstSession(_)) {
            return Ok(Activation::FirstSession(id));
        }
    } else {
        result?;
    }
    Ok(Activation::Running)
}

// The worker's stderr is a private log. A full filesystem or broken pipe
// must not panic between accepted retirement and a replacement or recovery.
fn report(message: std::fmt::Arguments<'_>) {
    use std::io::Write;
    let _ = writeln!(io::stderr(), "update: {message}");
}

/// One cached helper verifies the installation (or rechecks a local scan)
/// and executes the live owner's decision. It never orders a live upgrade.
pub async fn worker(path: &Path) -> anyhow::Result<()> {
    let mut plan: Plan = read_json(path)?;
    plan.base.validate()?;
    ipc::validate_publication(&plan.publication.plugin_root, &plan.publication.digest)?;
    anyhow::ensure!(
        plan.candidate.digest == plan.publication.digest
            && plan.publication.executable
                == super::cache::installed(&plan.publication.plugin_root),
        "update plan does not identify the prepared image"
    );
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
    let switched = activation::run(&mut plan, directory, &mut rollback).await;
    // Restore before waiting for a writer or writing diagnostics. Keep the
    // original update error separate from the owner that should receive the
    // queue: a restored monitor can also exit while a writer holds the lock.
    let (result, mut target) = match switched {
        Ok(selected) => (Ok(()), selected),
        Err(error) => {
            let restored = recover(&error, rollback.take(), &plan.candidate.digest, directory)
                .await
                .map(|(image, boot)| Selection {
                    launch: Launch::Selected {
                        image,
                        initial: Activation::Running,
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
                    let established =
                        !boot.registrations.is_empty() || !boot.legacy_endpoints.is_empty();
                    let checks = AdmissionChecks::new(
                        PEER_BUDGET / 2,
                        requests
                            .iter()
                            .filter(|r| !launch.excludes(r))
                            .filter_map(|r| checked_endpoint(r).ok()),
                    );
                    let mut session = ActivationDrain {
                        launch,
                        rollback: rollback.take(),
                        restart_error: None,
                        boot,
                        directory,
                        state,
                        established,
                        checks,
                        admission_peers: BTreeMap::new(),
                        startup_acks: Vec::new(),
                    };
                    // Temporary hooks can outlive their servers, just like disk
                    // records. An inherited session or installer discovery takes
                    // precedence, even if a hook duplicates that discovery.
                    let mut hook_session = (!discovered.is_empty() || session.established)
                        .then(|| session.boot.session.clone());
                    discovered.retain(|r| !requests.contains(r));
                    // Keep temporary hooks distinct from installer discovery:
                    // only a hook is entitled to durable replay on failure.
                    for mut request in requests.drain(..) {
                        let delivery = match checked_endpoint(&request) {
                            Ok(endpoint) => {
                                request.endpoint = endpoint;
                                if hook_session.as_ref().is_some_and(|desktop| {
                                    desktop.bus != request.bus || desktop.desktop != request.desktop
                                }) {
                                    Ok(None)
                                } else {
                                    session.deliver(request.clone()).await
                                }
                            }
                            Err(error) => Err(error),
                        };
                        match delivery {
                            Ok(Some(instance)) => {
                                // Only a live acceptance establishes the first
                                // desktop when we started without discovery.
                                hook_session.get_or_insert_with(|| DesktopSession::from(&request));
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
                        // Discovery reports the installer's desktop, not the
                        // server's. Never send a known conflict to the owner:
                        // a live conflicting registration withdraws protection.
                        if registration.bus != session.boot.session.bus
                            || session.established
                                && registration.desktop != session.boot.session.desktop
                        {
                            activation = activation
                                .and(Err(anyhow::anyhow!("queued activation was rejected")));
                            continue;
                        }
                        let admission = if session.state.running() {
                            session.admit(registration.clone()).await
                        } else {
                            match session.start(&registration).await {
                                Ok(()) => session.admit(registration.clone()).await,
                                Err(error) if error.is::<UnresolvedChild>() => return Err(error),
                                Err(error) => Err(error),
                            }
                        };
                        match admission {
                            Ok(instance) => {
                                session.remember_startup(instance, registration);
                            }
                            Err(error) => activation = activation.and(Err(error)),
                        }
                    }
                    drain = Some(session);
                }
                Err(error) => {
                    recover(&error, rollback.take(), &plan.candidate.digest, directory).await;
                    activation = Err(error);
                }
            }
        }
        let replay = if queue.is_ok() {
            replay_queued(&plan.paths, drain.as_mut()).await
        } else {
            Ok(())
        };
        if let Some(error) = drain
            .as_mut()
            .and_then(|session| session.restart_error.take())
        {
            // Successful delivery to the restored owner is not a successful upgrade.
            activation = Err(error);
        }
        // The recipient may be the original owner, its restored copy, or a
        // process first started by a late independent hook. Never start one
        // for this message or allow a queue error to suppress it. The update
        // gate keeps the resident scan out until the notification arrives.
        if let Some(session) = drain
            && session.state.running()
            && matches!(session.launch, Launch::Disabled { .. })
            && session
                .boot
                .deferred_updates
                .get(&plan.publication.plugin_root)
                != Some(&plan.publication.digest)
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

// An unsuccessful queue drain, registry lookup or handoff is not evidence
// against the executable. Only a failed probe of the still-current image
// tells the resident monitor to stop retrying those bytes. A failed launch
// after retirement carries its rejection directly in the recovery state.
const REJECTED_IMAGE: u8 = 10;

#[derive(Debug)]
struct RejectedImage;

impl std::fmt::Display for RejectedImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("replacement executable check failed")
    }
}

/// The private helper's exit status conveys the probe result even if its
/// diagnostic files cannot be written.
pub async fn worker_command(path: &Path) -> std::process::ExitCode {
    use std::process::ExitCode;
    match worker(path).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            report(format_args!(
                "{}",
                crate::diagnostics::sanitize(&format!("{error:#}"))
            ));
            if error.is::<RejectedImage>() {
                ExitCode::from(REJECTED_IMAGE)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

struct DisabledSource {
    key: String,
    directory: PathBuf,
}

enum Launch {
    Selected {
        image: Binary,
        initial: Activation,
    },
    Disabled {
        previous: Option<Binary>,
        publisher: DisabledSource,
    },
}

impl Launch {
    // An explicitly disabled publisher is not a candidate for a speculative
    // query either. Its siblings cannot overturn the installation result.
    fn excludes(&self, r: &Registration) -> bool {
        matches!(self, Self::Disabled { publisher, .. } if
            r.plugin_root == publisher.directory || r.root_key() == publisher.key)
    }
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

/// Produce an update from explicit runtime inputs; the CLI only captures these.
pub async fn prepare_from(
    paths: super::paths::Paths,
    source: PathBuf,
    base: crate::herdr::discovery::Registration,
    source_root: PathBuf,
    expected_commit: Option<String>,
) -> anyhow::Result<()> {
    base.validate()?;
    // Fail before launching a helper if Git metadata is already known to be
    // missing for a managed checkout. Only the worker can sample the actual
    // pre-publication row: another install can still own the update lock.
    if expected_commit.as_ref().is_none_or(String::is_empty) {
        publication::require_revision(
            installed_plugin(&base).await?.as_ref(),
            expected_commit.as_deref(),
        )?;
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
        scan: None,
        direct: false,
        discover_root: false,
        source_root: Some(std::fs::canonicalize(source_root)?),
        previous_source: None,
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
