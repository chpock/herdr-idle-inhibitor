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
    pub fn ready(&self, plugin: &Plugin) -> anyhow::Result<bool> {
        if plugin.plugin_id != crate::herdr::discovery::PLUGIN_ID
            || !plugin.enabled
            || Path::new(&plugin.plugin_root) != self.plugin_root
            || self.expected_commit.as_ref().is_some_and(|commit| {
                plugin
                    .source
                    .as_ref()
                    .and_then(|s| s.resolved_commit.as_ref())
                    != Some(commit)
            })
        {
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

#[derive(Debug)]
struct Observed {
    image: Binary,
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

#[derive(Debug)]
pub struct SourceTracker {
    loaded: String,
    source: PathBuf,
    roots: BTreeMap<String, Observed>,
    retry_paths: std::collections::BTreeSet<PathBuf>,
    fingerprints_read: u64,
    rejected: BTreeSet<String>,
}
impl SourceTracker {
    pub fn new(loaded: String, source: PathBuf) -> Self {
        Self {
            loaded,
            source,
            roots: BTreeMap::new(),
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
        self.roots.retain(|_, root| root.image.path != path);
        self.retry_paths.insert(path.into());
    }
    pub fn inspect(&mut self, key: &str, path: &Path) -> anyhow::Result<Option<Binary>> {
        let stamp = match Stamp::read(path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        self.inspect_at(key, path, stamp, crate::clock::now_ms())
    }

    fn inspect_at(
        &mut self,
        key: &str,
        path: &Path,
        stamp: Stamp,
        now_ms: u64,
    ) -> anyhow::Result<Option<Binary>> {
        let old = self.roots.get(key);
        let Some(observed) = Observed::read_if_due(old, path, stamp, now_ms, SOURCE_RECHECK_MS)?
        else {
            return Ok(None);
        };
        self.fingerprints_read += 1;
        let digest = &observed.image.digest;
        let changed = old.map_or_else(
            || path == self.source || self.retry_paths.contains(path),
            |o| o.image.digest != *digest,
        );
        let candidate = (changed && *digest != self.loaded && !self.rejected.contains(digest))
            .then(|| observed.image.clone());
        self.roots.insert(key.into(), observed);
        Ok(candidate)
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

async fn register(paths: &Paths, registration: Registration) -> anyhow::Result<()> {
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
    Ok(())
}

// Called under queue.lock. A crash can leave NamedTempFile entries behind;
// accept only published names, including UUID records left by an earlier writer.
async fn replay_queued(
    paths: &Paths,
    mut first_install: Option<(&Binary, &mut Handoff, &Path)>,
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
            // An installation with no running sessions may have its very
            // first one in the queue. Startup does not replace a live ACK.
            if let Some((image, boot, directory)) = first_install.take() {
                boot.session = DesktopSession::from(&registration);
                spawn_monitor(image, boot, directory).await?;
            }
            register(paths, registration).await?;
            acknowledged.insert(key);
            std::fs::remove_file(path)?;
            Ok(())
        }
        .await;
        if let Err(error) = result {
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

async fn refresh_owner(image: &Binary, boot: &Handoff) -> anyhow::Result<()> {
    let reply = ipc::query(&boot.paths.endpoint, Operation::GetStatus { details: true })
        .await
        .map_err(|e| anyhow::anyhow!("cannot verify current monitor: {}", e.code))?;
    anyhow::ensure!(reply.status["available"] == true, "monitor unavailable");
    let live = runtime_info(reply, &boot.paths)?;
    anyhow::ensure!(
        live.digest == image.digest,
        "monitor changed during publication"
    );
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

// Neither preparation nor successful startup pins an owner while we wait
// for queue.lock. An empty session list does not imply an empty singleton.
async fn activate(
    image: &Binary,
    boot: &Handoff,
    directory: &Path,
    needs_monitor: bool,
) -> anyhow::Result<Activation> {
    if Owner::claim(boot.paths.clone())?.is_none() {
        match refresh_owner(image, boot).await {
            Ok(()) => return Ok(Activation::Running),
            // An IPC failure is not proof of exit. A second claim accounts
            // for an owner that exited during the query or a refresh.
            Err(error) if Owner::claim(boot.paths.clone())?.is_none() => return Err(error),
            Err(_) => (),
        }
    }
    if !needs_monitor {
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
    let (result, mut target, requests, needs_monitor) = match switched {
        Ok((boot, requests, needs_monitor)) => (
            Ok(()),
            Some((plan.candidate.clone(), boot)),
            requests,
            needs_monitor,
        ),
        Err(error) => {
            let restored = recover(&error).await;
            (Err(error), restored, Vec::new(), true)
        }
    };
    // Serialize the last drain with enqueue, then release update.lock *under*
    // queue.lock. The enqueue side rechecks the gate after acquiring the queue.
    let drained = async {
        // Installer discoveries are in memory, not on disk. Deliver them to
        // the verified owner even if the persistent queue cannot be locked.
        let queue = queue_lock(&plan.paths).await;
        let mut first_install = None;
        let activation = if let Some((image, boot)) = &mut target {
            match activate(image, boot, directory, needs_monitor).await {
                Ok(Activation::Running) => {
                    // Reject a foreign session without rejecting a healthy
                    // executable or blocking other requests in the queue.
                    let mut result = Ok(());
                    for registration in requests {
                        result = result.and(register(&boot.paths, registration).await);
                    }
                    result
                }
                Ok(Activation::AwaitingFirstSession) => {
                    first_install = Some((&*image, boot, directory));
                    Ok(())
                }
                Err(error) => {
                    recover(&error).await;
                    Err(error)
                }
            }
        } else {
            Ok(())
        };
        let _queue = queue?;
        let replay = replay_queued(&plan.paths, first_install).await;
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

// Keep the accepted state through the final ownership check, even when
// the candidate was already running before the queue became available.
async fn switch(
    plan: &mut Plan,
    directory: &Path,
    rollback: &mut Option<(Binary, Handoff)>,
) -> anyhow::Result<(Handoff, Vec<Registration>, bool)> {
    let mut cached = None;
    let mut same_code = false;
    // Probe the source, not just the cache copy: respect source execution policy.
    let candidate_modern = if plan.prepare {
        // The installed executable may still be the previous version.
        probe(&plan.candidate.path).await?
    } else {
        probe(&plan.publication.executable).await?
    };
    anyhow::ensure!(
        candidate_modern,
        "Replacement does not support the automatic-update handoff protocol"
    );
    verify_image(&plan.candidate)?;
    let mut existing_session = plan.handoff.is_some();
    let mut boot = plan.handoff.take().unwrap_or(Handoff {
        paths: plan.paths.clone(),
        session: DesktopSession::from(&plan.base),
        registrations: vec![],
        legacy_endpoints: vec![],
        effective_pause: None,
        source: Some(plan.publication.executable.clone()),
        rejected_updates: Default::default(),
    });
    report(format_args!("candidate verified"));
    let mut client_images = if plan.discover_root {
        vec![]
    } else {
        vec![plan.publication.executable.clone()]
    };
    match ipc::query(&plan.paths.endpoint, Operation::GetStatus { details: true }).await {
        Ok(reply) => {
            let info = runtime_info(reply, &plan.paths)?;
            existing_session = true;
            plan.paths = info.paths.clone();
            let candidate = super::cache::stage(&plan.candidate.path, &plan.paths.state)?;
            anyhow::ensure!(
                candidate.digest == plan.candidate.digest,
                "replacement cache identity changed"
            );
            plan.candidate = candidate;
            if info.executable.starts_with(plan.paths.state.join("bin")) {
                same_code = info.digest == plan.candidate.digest;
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
        Err(e) if e.exit == 3 => (),
        Err(e) => anyhow::bail!("cannot coordinate monitor update: {}", e.code),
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
    {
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
                    let mut published = false;
                    if let Some(plugin) = plugin {
                        let linked_source = plugin.source.as_ref().and_then(|s| s.resolved_commit.as_ref()).is_none() && plan.source_root.as_ref().is_some_and(|root| root == Path::new(&plugin.plugin_root));
                        if (plan.discover_root || linked_source) && Path::new(&plugin.plugin_root).is_absolute() {
                            plan.publication.plugin_root = plugin.plugin_root.clone().into();
                            plan.publication.executable = super::cache::installed(&plan.publication.plugin_root);
                            plan.base.plugin_root = plan.publication.plugin_root.clone();
                        }
                        let registry_matches = Path::new(&plugin.plugin_root) == plan.publication.plugin_root && (linked_source || plan.publication.expected_commit.as_ref().is_none_or(|commit| plugin.source.as_ref().and_then(|s| s.resolved_commit.as_ref()) == Some(commit)));
                        if registry_matches {
                            let stamp = Stamp::read(&plan.publication.executable);
                            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                            published = plan.publication.file_matches(&mut last_mismatch, stamp, crate::clock::now_ms(), remaining)?;
                        }
                    }
                    // Neither a slow registry reply nor a slow read extends the publication window.
                    check_deadline()?;
                    if published { break; }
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
    }
    report(format_args!(
        "installation publication verified at {}",
        plan.publication.plugin_root.display()
    ));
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
    if !plan.direct {
        for r in plan.base.running_registrations().await? {
            if !requests.contains(&r) {
                requests.push(r);
            }
        }
    }
    requests.retain(|r| !boot.registrations.contains(r));
    if !existing_session && !requests.is_empty() {
        // A first request selects the bus, but only the live controller
        // may admit it. It was never accepted by a retiring owner.
        requests[0].validate()?;
        boot.session = DesktopSession::from(&requests[0]);
    }
    boot.source = Some(plan.publication.executable.clone());
    report(format_args!(
        "starting monitor with {} known roots",
        boot.registrations.len()
    ));
    // Only a first install may wait for a queued root. Even if an identical
    // cached owner exits during publication, its session still defines the bus.
    let needs_monitor = existing_session || !requests.is_empty();
    if !same_code && needs_monitor {
        spawn_monitor(&plan.candidate, &boot, directory).await?;
    }
    Ok((boot, requests, needs_monitor))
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
