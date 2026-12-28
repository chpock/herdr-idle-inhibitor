use crate::{
    backend::{self, Kind, NativeBackend, OwnedRequest, PowerBackend},
    clock,
    diagnostics::Logger,
    herdr::{discovery::Registration, protocol},
    model::*,
    policy::{Decision, Policy},
    runtime::{
        config::ConfigStore,
        ipc::{
            DesktopSession, Details, Incoming, Operation, Outgoing, ROOT_LIMIT, Reply, RuntimeInfo,
            ServerRow, UpdateDecision, validate_publication,
        },
        paths::Paths,
        singleton::Owner,
        update::{Handoff, SourceTracker},
    },
    status::*,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};
use tokio::sync::mpsc;

// A result from a poll already in flight when the publication arrived is
// still useful for monitoring, but cannot authorize this update.
#[derive(PartialEq)]
enum UpdateCheck {
    Current,
    Due,
    Running,
}

struct Root {
    registration: Registration,
    generation: u64,
    busy: bool,
    due: u64,
    healthy: bool,
    last_check: Option<u64>,
    eligibility_checked: Option<u64>,
    retry: PeerCursor,
    // Keep this marker until completion: busy with a retry is cancellable
    // at the startup deadline, busy with an ordinary check is not.
    startup_retry: Option<StartupRetry>,
    enabled: Option<bool>,
    plugin_failure: Option<protocol::Failure>,
    last_enabled: Option<(u64, u64)>, // confirmation time and wake generation
    endpoints: BTreeSet<String>,
    registered: BTreeSet<String>,
    managed: bool,
    relinked: bool,
    update_check: UpdateCheck,
    legacy: bool,
}
impl Root {
    fn peers(&self) -> impl Iterator<Item = &String> {
        self.registered.union(&self.endpoints)
    }

    fn eligible_for_update(&self, deferred: &BTreeMap<std::path::PathBuf, String>) -> bool {
        self.enabled == Some(true)
            && self.update_check == UpdateCheck::Current
            && (!self.managed || deferred.contains_key(&self.registration.plugin_root))
    }

    fn record_path(
        &mut self,
        path: std::path::PathBuf,
        managed: bool,
        deferred: bool,
        recheck_at: u64,
    ) {
        // An installation can change type without changing directory. A
        // GitHub checkout needs installer confirmation even at the old path.
        self.managed = managed;
        if managed {
            self.relinked = false;
        }
        if self.registration.plugin_root != path {
            // Herdr may report a GitHub checkout long after another build
            // superseded it. Only a local relink is itself an update request.
            self.relinked = !managed && !deferred;
            if deferred {
                self.update_check = UpdateCheck::Due;
                self.due = recheck_at;
            }
            self.registration.plugin_root = path;
        }
    }

    fn record_enabled(&mut self, enabled: bool, now: u64) {
        if self.update_check == UpdateCheck::Running {
            self.update_check = UpdateCheck::Current;
        }
        self.enabled = Some(enabled);
        self.plugin_failure = None;
        self.retry = PeerCursor::default();
        // A later error cannot restore permission revoked by a valid
        // negative, including an authoritative empty list.
        self.last_enabled = enabled.then_some((now, self.generation));
    }

    // A short sleep need not end the process while it retries silent peers.
    // It never renews this interval or lets old evidence authorize a request.
    fn recently_enabled(&self, now: u64) -> bool {
        self.last_enabled
            .is_some_and(|(at, _)| now < at.saturating_add(RETAIN_MS))
    }
}

const ROOT_SLOTS: usize = 8;
const PEER_ATTEMPTS: usize = 8;
const STARTUP_MS: u64 = 5000;

struct StartupRetry {
    due: u64,
    peers: Vec<String>,
}

// Only failed rounds need a cursor. Names, unlike indices, survive inserts
// and removals in the next enumeration.
#[derive(Clone, Default)]
struct PeerCursor {
    current: Option<String>,
    any: Option<String>,
}

fn eligibility_peers(
    registered: BTreeSet<String>,
    discovered: &[String],
    current: &BTreeSet<String>,
    first_registered: &str,
    cursor: &mut PeerCursor,
) -> Vec<String> {
    let mut order: Vec<_> = registered.iter().collect();
    let mut seen = BTreeSet::new();
    order.extend(
        discovered
            .iter()
            .filter(|e| !registered.contains(*e) && seen.insert(*e)),
    );
    if let Some(after) = &cursor.any
        && order.len() > PEER_ATTEMPTS
    {
        // Rotate through responders and through *all* peers independently.
        // A successful agent.list does not imply plugin.list works, and
        // changing snapshot freshness must not restart either traversal.
        order.sort_unstable();
        let rotate = |order: &mut Vec<&String>, after: &String| {
            let start = order.partition_point(|e| *e <= after);
            order.rotate_left(start);
        };
        let mut preferred: Vec<_> = order
            .iter()
            .copied()
            .filter(|e| current.contains(*e))
            .collect();
        if let Some(last) = &cursor.current {
            rotate(&mut preferred, last);
        }
        preferred.truncate(PEER_ATTEMPTS / 2);
        if let Some(last) = preferred.last() {
            cursor.current = Some((*last).clone());
        }
        rotate(&mut order, after);
        order.retain(|e| !preferred.contains(e));
        preferred.extend(order);
        order = preferred;
    } else {
        // The updater puts its verified plugin.list responder first in
        // the handoff. BTreeSet ordering must not bury it under snapshots
        // from peers that never answer the eligibility query.
        order.sort_by_key(|e| (!current.contains(*e), e.as_str() != first_registered));
        cursor.current = order
            .iter()
            .take(PEER_ATTEMPTS)
            .copied()
            .take_while(|e| current.contains(*e))
            .last()
            .cloned();
    }
    order.truncate(PEER_ATTEMPTS);
    cursor.any = order.last().copied().cloned();
    order.into_iter().cloned().collect()
}

#[derive(PartialEq)]
enum ConfigSource {
    Never,
    Present,
    Withdrawn,
}

struct Server {
    observation: ServerObservation,
    generation: u64,
    request: u64,
    busy: bool,
    dirty: bool,
    due: u64,
    trigger: &'static str,
    errors: u32,
    version: Option<String>,
    version_probe: Option<tokio::task::AbortHandle>,
    config_source: ConfigSource,
    failure: Option<protocol::Failure>,
    absent_since: Option<u64>,
}
impl Server {
    fn new(now: u64, generation: u64) -> Self {
        Self {
            observation: ServerObservation::default(),
            generation,
            request: 0,
            busy: false,
            dirty: false,
            due: now,
            trigger: "initial",
            errors: 0,
            version: None,
            version_probe: None,
            config_source: ConfigSource::Never,
            failure: None,
            absent_since: None,
        }
    }
}
struct StagedUpdate {
    image: crate::runtime::cache::Binary,
    sample: crate::runtime::update::Observed,
    registration: Registration,
    direct: bool,
}

struct Approval {
    request_id: String,
    scan: Option<(String, std::path::PathBuf)>,
}

enum ResultEvent {
    Root {
        key: String,
        generation: u64,
        discovery: anyhow::Result<Vec<String>>,
        // The directory and the enabled flag come from one plugin.list row.
        // A switch must never use the old flag for a newly reported path.
        source_change: Option<(std::path::PathBuf, bool)>,
        eligibility: Result<bool, (protocol::Failure, PeerCursor, Vec<String>)>,
    },
    StartupRetry {
        key: String,
        generation: u64,
        installation: Result<Option<protocol::Installation>, protocol::Failure>,
    },
    Snapshot {
        endpoint: String,
        generation: u64,
        request: u64,
        result: Result<Vec<Agent>, protocol::Failure>,
    },
    Update {
        tracker: SourceTracker,
        candidate: Option<Box<StagedUpdate>>,
    },
    Native {
        generation: u64,
        owned: bool,
        state: String,
        failed: bool,
        acquired: bool,
        released: bool,
        lost: bool,
        issue: Option<Issue>,
    },
}
enum NativeCommand {
    Acquire {
        generation: u64,
        kind: Kind,
    },
    Release {
        generation: u64,
    },
    Check {
        generation: u64,
    },
    Stop {
        done: tokio::sync::oneshot::Sender<()>,
    },
}
fn native_worker(
    tx: mpsc::Sender<ResultEvent>,
    backend: Box<dyn PowerBackend>,
) -> mpsc::Sender<NativeCommand> {
    let (commands, mut rx) = mpsc::channel(2);
    tokio::spawn(async move {
        let mut resource: Option<Box<dyn OwnedRequest>> = None;
        while let Some(command) = rx.recv().await {
            let explicit_release = matches!(&command, NativeCommand::Release { .. });
            let (generation, mut acquired, mut failed) = (
                match command {
                    NativeCommand::Acquire { generation, .. }
                    | NativeCommand::Release { generation }
                    | NativeCommand::Check { generation } => generation,
                    NativeCommand::Stop { .. } => 0,
                },
                false,
                false,
            );
            let mut issue = None;
            match command {
                NativeCommand::Acquire { kind, .. } => {
                    if resource.is_none() {
                        match backend.probe(&kind).await {
                            Err(i) => {
                                failed = true;
                                issue = Some(i);
                            }
                            Ok(()) => match backend.acquire(&kind).await {
                                Ok(r) => {
                                    resource = Some(r);
                                    acquired = true;
                                }
                                Err(_) => failed = true,
                            },
                        }
                    }
                }
                NativeCommand::Release { .. } | NativeCommand::Check { .. } => (),
                NativeCommand::Stop { done } => {
                    if let Some(mut r) = resource.take() {
                        let _ = r.release().await;
                    }
                    let _ = done.send(());
                    break;
                }
            }
            let state = if let Some(request) = &mut resource {
                // A failed health check requires the same cleanup as an
                // explicit withdrawal. Never issue a second release just
                // because the first one's outcome is uncertain.
                let checked = if explicit_release {
                    None
                } else {
                    let state = request.state().await;
                    failed = state.is_err();
                    state.ok()
                };
                if let Some(state) = checked {
                    state
                } else if request.release().await.is_ok() {
                    "none".into()
                } else {
                    // Linux may have closed its connection despite a failed
                    // method, while macOS may still own the assertion ID.
                    failed = true;
                    request.state().await.unwrap_or_else(|_| "unknown".into())
                }
            } else if failed {
                "failed".into()
            } else {
                "none".into()
            };
            let released = state == "none" && resource.take().is_some();
            // Only an unrequested disappearance is a loss. A failed check
            // alone does not prove the request was relinquished.
            let lost = released && !explicit_release;
            let _ = tx
                .send(ResultEvent::Native {
                    generation,
                    owned: resource.is_some(),
                    state,
                    failed,
                    acquired,
                    released,
                    lost,
                    issue,
                })
                .await;
        }
        if let Some(mut r) = resource {
            let _ = r.release().await;
        }
    });
    commands
}
struct Native {
    owned: bool,
    backend: Option<String>,
    request_state: String,
    last_error: Option<Issue>,
}
impl Default for Native {
    fn default() -> Self {
        Self {
            owned: false,
            backend: None,
            request_state: "none".into(),
            last_error: None,
        }
    }
}
pub struct Controller {
    paths: Paths,
    config: ConfigStore,
    roots: BTreeMap<String, Root>,
    servers: BTreeMap<String, Server>,
    policy: Policy,
    decision: Decision,
    counters: Counters,
    native: Native,
    selected: Option<Kind>,
    selection_error: Option<Issue>,
    native_generation: u64,
    native_busy: bool,
    native_due: u64,
    native_errors: u32,
    native_obsolete: bool,
    suspended: bool,
    started: u64,
    last_tick: u64,
    revalidation_until: u64,
    last_useful: u64,
    gone_since: Option<u64>,
    scope_established: bool,
    instance: String,
    seq: u64,
    evaluated_at: u64,
    desktop: String,
    bus: Option<String>,
    conflict: bool,
    logger: Logger,
    server_epoch: u64,
    snapshot_jobs: BTreeMap<(String, u64, u64), tokio::task::AbortHandle>,
    root_jobs: BTreeMap<(String, u64), tokio::task::AbortHandle>,
    version_jobs: tokio::task::JoinSet<(String, u64, Option<String>)>,
    // The helper must refer to this instance's latest positive decision.
    // A publication notice alone never stops the monitor.
    approved_publication: Option<Approval>,
    upgrade_write: Option<tokio::sync::oneshot::Receiver<()>>,
    executable: std::path::PathBuf,
    executable_digest: String,
    source: std::path::PathBuf,
    source_tracker: Option<SourceTracker>,
    update_due: u64,
    update_after: String,
    update_ticket: Option<crate::runtime::update::Ticket>,
    deferred_updates: BTreeMap<std::path::PathBuf, String>,
    // Track the initiating registration for each forced check. A new
    // notification cancels the claim even if it names the same bytes again.
    updates_in_scan: BTreeMap<std::path::PathBuf, String>,
    rejected_updates: BTreeSet<String>,
    update_error: Option<Issue>,
}
impl Controller {
    fn new(boot: Handoff) -> anyhow::Result<Self> {
        let paths = boot.paths;
        let now = clock::now_ms();
        let mut config = ConfigStore::open(paths.config.clone());
        let logger = Logger::new(&paths.state)?;
        let executable = std::env::current_exe()?;
        let executable_digest = crate::runtime::cache::fingerprint(&executable)?;
        // The running image may be a cached copy. Track the installed source
        // supplied by the previous monitor or, on first start, by bootstrap.
        let source = boot
            .source
            .or_else(|| std::env::var_os("HERDR_IDLE_INHIBITOR_SOURCE_EXE").map(Into::into))
            .unwrap_or_else(|| executable.clone());
        let mut tracker = SourceTracker::new(executable_digest.clone(), source.clone());
        for digest in &boot.rejected_updates {
            tracker.reject(digest.clone());
        }
        if let Some(paused) = boot.effective_pause {
            config.inherit_pause(paused);
        }
        let mut controller = Self {
            paths,
            config,
            roots: BTreeMap::new(),
            servers: BTreeMap::new(),
            policy: Policy::default(),
            decision: Decision::off("unknown"),
            counters: Counters::default(),
            native: Native::default(),
            selected: None,
            selection_error: None,
            native_generation: 0,
            native_busy: false,
            native_due: now,
            native_errors: 0,
            native_obsolete: false,
            suspended: false,
            started: now,
            last_tick: now,
            revalidation_until: now + STARTUP_MS,
            last_useful: now,
            gone_since: None,
            scope_established: false,
            instance: uuid::Uuid::new_v4().to_string(),
            seq: 0,
            evaluated_at: clock::unix_ms(),
            desktop: boot.session.desktop,
            bus: boot.session.bus,
            conflict: false,
            logger,
            server_epoch: 0,
            snapshot_jobs: BTreeMap::new(),
            root_jobs: BTreeMap::new(),
            version_jobs: tokio::task::JoinSet::new(),
            approved_publication: None,
            upgrade_write: None,
            executable,
            executable_digest,
            source_tracker: Some(tracker),
            source,
            update_due: now,
            update_after: String::new(),
            update_ticket: None,
            deferred_updates: boot.deferred_updates,
            updates_in_scan: BTreeMap::new(),
            rejected_updates: boot.rejected_updates,
            update_error: None,
        };
        for registration in boot.registrations {
            controller.insert_registration(registration, clock::now_ms())?;
        }
        for endpoint in boot.legacy_endpoints {
            controller.register_legacy(endpoint, clock::now_ms())?;
        }
        Ok(controller)
    }
    fn coverage(&self, now: u64) -> bool {
        self.scope_established
            && self.roots.values().all(|r| {
                r.healthy
                    && r.last_check
                        .is_some_and(|t| now.saturating_sub(t) < CHECK_FRESH_MS)
            })
    }
    fn observation(&self, now: u64) -> Observation {
        aggregate(
            self.servers.values().map(|s| &s.observation),
            self.coverage(now),
            now,
        )
    }
    fn eligibility(&self, now: u64) -> (bool, bool) {
        let fresh = self.roots.values().any(|r| {
            r.enabled == Some(true)
                && r.eligibility_checked
                    .is_some_and(|t| now.saturating_sub(t) < CHECK_FRESH_MS)
        });
        let retained = self.roots.values().any(|r| {
            r.recently_enabled(now)
                && r.last_enabled
                    .is_some_and(|(_, generation)| generation == r.generation)
        });
        (fresh, retained)
    }
    fn status(&self, now: u64) -> Status {
        let mut issues = vec![];
        let settings = self.config.effective();
        if !settings.valid {
            issues.push(Issue::new(
                "invalid_config",
                &crate::status::sanitized(&format!(
                    "Correct the configuration; changes load automatically. {}",
                    settings.error.unwrap_or("")
                )),
            ));
        }
        if !settings.pause_persisted {
            issues.push(Issue::new(
                "pause_not_persisted",
                "Pause is active but could not be saved; restart may restore the previous setting",
            ));
        }
        if let Some(error) = settings.error
            && settings.valid
        {
            issues.push(Issue::new(
                "config_write_or_reload_failed",
                &crate::status::sanitized(&format!("Configuration: {error}")),
            ));
        }
        if let Some(issue) = &self.selection_error {
            issues.push(issue.clone());
        }
        if !self.coverage(now) {
            issues.push(Issue::new(
                "discovery_failed",
                "No current, complete session list; check herdr session list --json",
            ));
        }
        report_failures(
            &mut issues,
            "plugin.list",
            self.roots.values().filter_map(|root| root.plugin_failure),
        );
        let observation = self.observation(now);
        if observation.servers_unknown.is_some_and(|n| n > 0) {
            report_failures(
                &mut issues,
                "agent.list",
                self.servers.values().filter_map(|server| server.failure),
            );
            issues.push(Issue::new(
                "snapshot_stale",
                "Some endpoints have no current valid observation",
            ));
        }
        if let Some(i) = &self.native.last_error {
            issues.push(i.clone());
        }
        if let Some(i) = &self.update_error {
            issues.push(i.clone());
        }
        Status {
            schema_version: 1,
            available: true,
            error: None,
            monitor: Some(Monitor {
                instance_id: self.instance.clone(),
                pid: std::process::id(),
                app_version: env!("CARGO_PKG_VERSION").into(),
                uptime_ms: now.saturating_sub(self.started),
                snapshot_seq: self.seq,
                evaluated_at_unix_ms: self.evaluated_at,
            }),
            control: Some(Control {
                paused: settings.paused,
                pause_persisted: settings.pause_persisted,
            }),
            observation,
            inhibition: Inhibition {
                desired: Some(self.decision.desired),
                reason: self.decision.reason.clone(),
                backend: self.native.backend.clone(),
                resource_owned: if self.native.request_state == "unknown"
                    || self.native_busy && !self.native.owned
                {
                    None
                } else {
                    Some(self.native.owned)
                },
                request_state: self.native.request_state.clone(),
                release_in_ms: self.decision.release_in_ms,
                retention_remaining_ms: self.decision.retention_remaining_ms,
                last_error: self
                    .selection_error
                    .as_ref()
                    .or(self.native.last_error.as_ref())
                    .cloned(),
            },
            diagnostics: Some(Diagnostics {
                issues,
                known_limitations: if cfg!(windows) {
                    vec!["windows_modern_standby_battery".into()]
                } else if self.selected == Some(Kind::Kde) {
                    vec!["kde_powerdevil_suppressed_owner_cleanup".into()]
                } else {
                    vec![]
                },
                counters: self.counters.clone(),
            }),
        }
    }
    fn register(&mut self, r: Registration, now: u64) -> anyhow::Result<bool> {
        r.validate()?;
        self.insert_registration(r, now)
    }

    fn conflicts_with(&self, r: &Registration) -> bool {
        !self.roots.is_empty() && (self.desktop != r.desktop || self.bus != r.bus)
    }

    // Live requests require a present CLI. A validated handoff can also
    // contain known sockets whose CLI disappeared after retirement.
    fn insert_registration(&mut self, mut r: Registration, now: u64) -> anyhow::Result<bool> {
        r.endpoint = crate::herdr::discovery::normalize_endpoint(&r.endpoint)?;
        anyhow::ensure!(
            self.roots.len() < ROOT_LIMIT || self.roots.contains_key(&r.root_key()),
            "too many roots"
        );
        if self.conflicts_with(&r) {
            self.conflict = true;
            anyhow::bail!("conflicting desktop session context");
        }
        if self.roots.is_empty() {
            anyhow::ensure!(
                self.bus == r.bus,
                "bootstrap desktop bus differs from owner"
            );
            self.desktop = r.desktop.clone();
        }
        let key = r.root_key();
        let endpoint = r.endpoint.clone();
        let added = if let Some(root) = self.roots.get_mut(&key) {
            root.registered.insert(endpoint.clone())
        } else {
            self.scope_established = false;
            self.roots.insert(
                key,
                Root {
                    registration: r,
                    generation: 0,
                    busy: false,
                    due: now,
                    healthy: false,
                    last_check: None,
                    eligibility_checked: None,
                    retry: PeerCursor::default(),
                    startup_retry: None,
                    plugin_failure: None,
                    enabled: None,
                    last_enabled: None,
                    endpoints: BTreeSet::new(),
                    registered: BTreeSet::from([endpoint.clone()]),
                    managed: false,
                    relinked: false,
                    update_check: UpdateCheck::Current,
                    legacy: false,
                },
            );
            true
        };
        self.servers
            .entry(endpoint.clone())
            .or_insert_with(|| Server::new(now, self.server_epoch));
        self.counters.hints_received += 1;
        for s in self.servers.values_mut() {
            if s.busy || s.trigger == "hook" {
                s.dirty |= s.busy;
                self.counters.hints_coalesced += 1;
            } else {
                s.due = s.due.min(now + 100);
                s.trigger = "hook";
            }
        }
        Ok(added)
    }
    fn control(&mut self, incoming: Incoming, now: u64, native: &mpsc::Sender<NativeCommand>) {
        let mut details = false;
        let readonly = matches!(incoming.request.operation, Operation::GetStatus { .. });
        let mut update = None;
        let mut scan = None;
        let mut registration_added = false;
        let mut retiring = false;
        if !readonly {
            self.observe_gap(now);
        }
        let result = match incoming.request.operation {
            Operation::GetStatus { details: d } => {
                self.counters.status_reads += 1;
                details = d;
                Ok(())
            }
            // A live hook can win the first registration while the installer
            // waits for the queue, or its ACK can be lost. Check and admit in
            // one controller turn: stale discovery must not disable that owner.
            Operation::ReplayRegistration { ref registration }
                if self.conflicts_with(registration) =>
            {
                Err(anyhow::anyhow!("conflicting desktop session context"))
            }
            Operation::RegisterAndRefresh { registration }
            | Operation::ReplayRegistration { registration } => self
                .register(registration, now)
                .map(|added| registration_added = added),
            Operation::SetPaused { paused } => self.config.set_paused(paused),
            Operation::ApplySettings { patch } => self.config.apply_settings(patch),
            Operation::ReloadSettings => self.config.reload().map(|()| self.reconcile_servers(now)),
            Operation::DeferUpdate {
                plugin_root,
                digest,
            } => self.defer_update(plugin_root, digest, now),
            Operation::UpdatePublished {
                instance_id,
                plugin_root,
                digest,
                enabled,
            } => self
                .published(&instance_id, plugin_root, digest, enabled, now)
                .map(|decision| update = Some(decision)),
            Operation::ScanChecked {
                instance_id,
                root_key,
                plugin_root,
                digest,
                deferred,
            } => self
                .checked_image(&instance_id, &root_key, &plugin_root, digest, deferred)
                .map(|decision| {
                    scan = Some((root_key, plugin_root));
                    update = Some(decision);
                }),
            Operation::TakeHandoff {
                instance_id,
                publication_id,
            } => {
                let accepted = match publication_id {
                    Some(id) => self.approved_publication.as_ref().is_some_and(|approval| {
                        approval.request_id == id
                            && approval
                                .scan
                                .as_ref()
                                .is_none_or(|(key, path)| self.scan_eligible(key, path))
                    }),
                    None => !self.executable.starts_with(self.paths.state.join("bin")),
                };
                if instance_id != self.instance || !accepted {
                    Err(anyhow::anyhow!("no matching handoff decision"))
                } else {
                    retiring = true;
                    details = true;
                    Ok(())
                }
            }
            Operation::RetireIfEmpty {
                instance_id,
                unsaved_pause,
            } => {
                // A hook or a Pause change may have arrived since the worker
                // saw the rejection. Never discard state it cannot restore.
                if instance_id != self.instance
                    || !self.roots.is_empty()
                    || self.config.unsaved_pause() != unsaved_pause
                {
                    Err(anyhow::anyhow!("startup owner changed or already in use"))
                } else {
                    retiring = true;
                    details = true;
                    Ok(())
                }
            }
            Operation::PrepareUpgrade => {
                retiring = true;
                details = true;
                Ok(())
            }
        };
        if let Some(decision) = update {
            self.approved_publication = (decision == UpdateDecision::Replace).then(|| Approval {
                request_id: incoming.request.request_id.clone(),
                scan,
            });
            details = true;
        }
        if !readonly && !retiring {
            self.evaluate(now, native);
        }
        let error = result.err().map(|_| {
            Issue::new(
                "control_failed",
                "Operation rejected; check configuration, external edits, and desktop context",
            )
        });
        let details = details.then(|| Details {
            runtime: Some(self.runtime_info()),
            config: self.config.snapshot(),
            config_path: self.paths.config.to_string_lossy().into_owned(),
            servers: self
                .servers
                .iter()
                .map(|(e, s)| ServerRow {
                    endpoint: e.clone(),
                    version: s.version.clone(),
                    current: s.observation.current(now),
                    age_ms: s.observation.snapshot_at.map(|t| now.saturating_sub(t)),
                })
                .collect(),
        });
        let mut reply = Reply {
            protocol_version: 1,
            request_id: incoming.request.request_id,
            status: serde_json::to_value(self.status(now)).unwrap(),
            error,
            details,
            update,
            registration_added,
        };
        if retiring {
            if crate::runtime::update::check_retirement(&reply).is_ok() {
                let (done, wait) = tokio::sync::oneshot::channel();
                let outgoing = Outgoing {
                    reply,
                    written: Some(done),
                };
                // The connection can expire while the snapshot is checked.
                // Without a writer the updater cannot take over recovery.
                if incoming.reply.send(outgoing).is_ok() {
                    self.upgrade_write = Some(wait);
                }
                return;
            }
            reply.error = Some(Issue::new(
                "control_failed",
                "Monitor state cannot be restored; update cancelled",
            ));
            reply.details = None;
            reply.update = None;
        }
        let _ = incoming.reply.send(Outgoing {
            reply,
            written: None,
        });
    }
    fn register_legacy(&mut self, endpoint: String, now: u64) -> anyhow::Result<()> {
        let registration = Registration {
            endpoint: endpoint.clone(),
            herdr_bin: self.executable.clone(),
            plugin_root: self.paths.state.clone(),
            env: BTreeMap::from([("HERDR_CONFIG_PATH".into(), endpoint)]),
            desktop: self.desktop.clone(),
            bus: self.bus.clone(),
        };
        let key = registration.root_key();
        self.register(registration, now)?;
        self.roots.get_mut(&key).unwrap().legacy = true;
        Ok(())
    }
    // Multiple Herdr configurations can name the same installed file. A
    // local link cannot authorize a GitHub checkout on another one's behalf.
    fn can_scan(&self, r: &Root) -> bool {
        r.eligible_for_update(&self.deferred_updates)
            && (r.managed
                || !self.roots.values().any(|other| {
                    other.managed && other.registration.plugin_root == r.registration.plugin_root
                }))
    }

    fn scan_eligible(&self, key: &str, root: &std::path::Path) -> bool {
        self.roots
            .get(key)
            .is_some_and(|r| r.registration.plugin_root == root && self.can_scan(r))
    }

    fn checked_image(
        &mut self,
        instance: &str,
        key: &str,
        root: &std::path::Path,
        digest: String,
        deferred: Option<String>,
    ) -> anyhow::Result<UpdateDecision> {
        anyhow::ensure!(instance == self.instance, "scan for another monitor");
        validate_publication(root, &digest)?;
        if self.deferred_updates.get(root) != deferred.as_ref() {
            return Ok(UpdateDecision::Keep);
        }
        if deferred.is_some_and(|expected| expected != digest) {
            if let Some(tracker) = &mut self.source_tracker {
                tracker.record_mismatch(root, digest);
                self.deferred_updates.remove(root);
            }
            return Ok(UpdateDecision::Keep);
        }
        // The controller can learn about a withdrawal or relink while the
        // helper waits for the gate or reads a stale CLI snapshot.
        if !self.scan_eligible(key, root) || digest == self.executable_digest {
            return Ok(UpdateDecision::Keep);
        }
        Ok(UpdateDecision::Replace)
    }

    // Installation and local file detection provide evidence, not a stop
    // command. Only this instance can authorize transfer of its final state.
    fn published(
        &mut self,
        instance: &str,
        root: std::path::PathBuf,
        digest: String,
        enabled: bool,
        now: u64,
    ) -> anyhow::Result<UpdateDecision> {
        anyhow::ensure!(instance == self.instance, "publication for another monitor");
        validate_publication(&root, &digest)?;
        if !enabled {
            self.defer_update(root, digest, now)?;
            return Ok(UpdateDecision::Defer);
        }
        if digest == self.executable_digest {
            self.deferred_updates.remove(&root);
            self.updates_in_scan.remove(&root);
            return Ok(UpdateDecision::Keep);
        }
        Ok(UpdateDecision::Replace)
    }
    fn defer_update(
        &mut self,
        plugin_root: std::path::PathBuf,
        digest: String,
        now: u64,
    ) -> anyhow::Result<()> {
        validate_publication(&plugin_root, &digest)?;
        // A disabled installation may not have sent its first hook yet. Keep
        // the latest result per directory without registering it or reading
        // any path until Herdr independently identifies that installation.
        anyhow::ensure!(
            self.deferred_updates.len() < ROOT_LIMIT
                || self.deferred_updates.contains_key(&plugin_root),
            "too many deferred installations"
        );
        self.approved_publication = None;
        for r in self
            .roots
            .values_mut()
            .filter(|r| r.registration.plugin_root == plugin_root)
        {
            r.update_check = UpdateCheck::Due;
            // The publication supersedes even an earlier, not-yet-scanned relink.
            r.relinked = false;
            r.due = now;
        }
        self.updates_in_scan.remove(&plugin_root);
        self.deferred_updates.insert(plugin_root, digest);
        Ok(())
    }
    fn check_update(&mut self, now: u64, tx: &mpsc::Sender<ResultEvent>) {
        if let Some(ticket) = &mut self.update_ticket {
            if let Ok(Some(status)) = ticket.exited() {
                if !status.success() {
                    self.update_error = Some(Issue::new(
                        "update_failed",
                        "Automatic monitor replacement failed; inspect application logs",
                    ));
                    if let Some(digest) = ticket.rejected_digest(status) {
                        self.rejected_updates.insert(digest.clone());
                        if let Some(tracker) = &mut self.source_tracker {
                            tracker.reject(digest);
                        }
                    }
                }
                self.update_ticket = None;
            } else {
                return;
            }
        }
        if now < self.update_due || crate::runtime::update::pending(&self.paths).unwrap_or(true) {
            return;
        }
        let Some(mut tracker) = self.source_tracker.take() else {
            return;
        };
        self.update_due = now + 5000;
        // Inspect each installed file once. If B has just relinked to the
        // file already used by A, B's registry must authorize that switch.
        // Only one worker can run at a time. Start after the last attempt
        // so a temporarily unconfirmable edit cannot starve other updates.
        use std::ops::Bound::{Excluded, Unbounded};
        let after = &self.update_after;
        let order = self
            .roots
            .range::<String, _>((Excluded(after), Unbounded))
            .chain(self.roots.range::<String, _>(..=after));
        let mut sources = BTreeSet::new();
        let mut relinks = BTreeSet::new();
        let mut roots = Vec::new();
        for (key, r) in order {
            let root = &r.registration.plugin_root;
            let source = crate::runtime::cache::installed(root);
            sources.insert(source.clone());
            if !self.can_scan(r) {
                continue;
            }
            let expected = self.deferred_updates.get(root).cloned();
            if r.relinked {
                relinks.insert(source.clone());
            }
            if r.relinked || expected.is_some() {
                self.updates_in_scan
                    .entry(root.clone())
                    .or_insert_with(|| key.clone());
                tracker.retry(&source);
            }
            roots.push((
                source,
                r.registration.clone(),
                r.legacy,
                expected,
                r.relinked,
            ));
        }
        tracker.retain_sources(|path| sources.contains(path));
        let rotating = !after.is_empty();
        let state = self.paths.state.clone();
        let tx = tx.clone();
        tokio::task::spawn_blocking(move || {
            let mut candidate = None;
            let mut samples = BTreeMap::new();
            for (source, registration, direct, expected, relinked) in roots {
                let slot = samples
                    .entry(source.clone())
                    .or_insert_with(|| tracker.inspect_installed(&source).ok().flatten());
                let Some(sample) = slot.take() else { continue };
                // Keep the registration order even for a shared path. Only
                // the initiator may switch to an unchanged relink. After a
                // failed attempt any eligible peer can confirm a real edit.
                let relink = relinks.contains(&source);
                if relink && !relinked && (!rotating || !tracker.rebuilt(&sample)) {
                    *slot = Some(sample);
                    tracker.retry(&source);
                    continue;
                }
                if expected
                    .as_ref()
                    .is_some_and(|digest| *digest != sample.image.digest)
                {
                    // Remember the mismatch, so a peer cannot later select
                    // these same bytes as a new developer build.
                    tracker.record_installed(sample);
                    continue;
                }
                // Staging reopens the file. Don't accept substituted bytes.
                if let Ok(image) = crate::runtime::cache::stage(&source, &state)
                    && image.digest == sample.image.digest
                {
                    candidate = Some(Box::new(StagedUpdate {
                        image,
                        sample,
                        registration,
                        direct,
                    }));
                    break;
                }
                if relink || expected.is_some() {
                    tracker.retry(&source);
                }
            }
            let _ = tx.blocking_send(ResultEvent::Update { tracker, candidate });
        });
    }
    fn launch_staged(&mut self, staged: StagedUpdate) {
        let StagedUpdate {
            image,
            sample,
            registration,
            direct,
        } = staged;
        let key = registration.root_key();
        // Herdr can report a relink or withdrawal while we copy the file.
        // A worker for an obsolete registration could reject an image still
        // valid for another configuration.
        if !self.scan_eligible(&key, &registration.plugin_root) {
            return;
        }
        let deferred = self
            .deferred_updates
            .get(&registration.plugin_root)
            .cloned();
        let plan = crate::runtime::update::Plan {
            paths: self.paths.clone(),
            publication: crate::runtime::update::Publication {
                executable: sample.image.path.clone(),
                digest: image.digest.clone(),
                plugin_root: registration.plugin_root.clone(),
                expected_commit: None,
            },
            candidate: image,
            base: registration,
            scan: Some(crate::runtime::update::Scan {
                instance_id: self.instance.clone(),
                deferred,
            }),
            direct,
            discover_root: false,
            source_root: None,
            previous_source: None,
            timeout_ms: 30_000,
        };
        match crate::runtime::update::launch(&plan, &self.executable) {
            Ok(ticket) => {
                // Staging does not confirm publication. Keep the previous
                // baseline and any relink with its initiating registration:
                // a missing registry row must not consume an edit. A verified
                // switch starts a new tracker; a failed probe rejects its bytes.
                self.update_after = key;
                self.update_ticket = Some(ticket);
            }
            Err(_) => {
                self.update_error = Some(Issue::new(
                    "update_failed",
                    "Automatic monitor replacement failed; inspect application logs",
                ));
            }
        }
    }
    fn runtime_info(&self) -> RuntimeInfo {
        // The retiring monitor knows which sockets still respond. Preserve
        // that information as probe order, not as permission to restart.
        let now = clock::now_ms();
        let mut registrations: Vec<_> = self
            .roots
            .values()
            .filter(|r| !r.legacy)
            .flat_map(|r| {
                // At equal freshness keep the same first peer as the resident
                // check. Sorting all names again could reverse a valid answer.
                let first = &r.registration;
                std::iter::once(first.clone()).chain(
                    r.peers()
                        .filter(move |e| **e != first.endpoint)
                        .map(move |endpoint| Registration {
                            endpoint: endpoint.clone(),
                            ..first.clone()
                        }),
                )
            })
            .collect();
        registrations.sort_by_key(|r| {
            !self
                .servers
                .get(&r.endpoint)
                .is_some_and(|s| s.observation.current(now))
        });
        RuntimeInfo {
            paths: self.paths.clone(),
            executable: self.executable.clone(),
            source: self.source.clone(),
            digest: self.executable_digest.clone(),
            session: DesktopSession {
                desktop: self.desktop.clone(),
                bus: self.bus.clone(),
            },
            registrations,
            legacy_endpoints: self
                .roots
                .values()
                .filter(|r| r.legacy)
                .flat_map(|r| r.peers().cloned())
                .collect(),
            effective_pause: self.config.unsaved_pause(),
            rejected_updates: self.rejected_updates.clone(),
            deferred_updates: self.deferred_updates.clone(),
        }
    }
    fn reconcile_servers(&mut self, now: u64) {
        for server in self.servers.values_mut() {
            if server.config_source == ConfigSource::Present {
                server.config_source = ConfigSource::Withdrawn;
            }
        }
        for endpoint in self.config.additional_endpoints() {
            self.servers
                .entry(endpoint)
                .or_insert_with(|| Server::new(now, self.server_epoch))
                .config_source = ConfigSource::Present;
        }
        self.prune_servers(now);
    }
    fn prune_servers(&mut self, now: u64) {
        let complete = self.coverage(now);
        self.servers.retain(|endpoint, server| {
            // Keep the withdrawal until the last independent source is gone.
            let configured = server.config_source == ConfigSource::Present;
            let discovered = (server.config_source == ConfigSource::Withdrawn
                || server.failure == Some(protocol::Failure::Absent))
                && self.roots.values().any(|r| r.endpoints.contains(endpoint));
            let withdrawn = server.config_source == ConfigSource::Withdrawn
                && !discovered
                && !self.roots.values().any(|r| r.registered.contains(endpoint));
            // An explicit withdrawal is not a transient absence. Registrations
            // can outlive a socket: retire the row, not the root's fallback.
            let expired = if !complete {
                false
            } else if !configured
                && !discovered
                && server.failure == Some(protocol::Failure::Absent)
            {
                now.saturating_sub(*server.absent_since.get_or_insert(now)) >= RETAIN_MS
            } else {
                server.absent_since = None;
                false
            };
            if !withdrawn {
                if !expired {
                    return true;
                }
                self.policy.retire_absent(&server.observation);
            }
            if let Some(job) =
                self.snapshot_jobs
                    .remove(&(endpoint.clone(), server.generation, server.request))
            {
                job.abort();
            }
            if let Some(job) = &server.version_probe {
                job.abort();
            }
            // Aborting cannot retract a queued result. Future incarnations of
            // this address must not reuse its snapshot or version identity.
            self.server_epoch = self.server_epoch.max(server.generation + 1);
            false
        });
    }
    fn schedule(&mut self, now: u64, tx: &mpsc::Sender<ResultEvent>) {
        self.reconcile_servers(now);
        // Waiting for a newcomer must not give an unsuccessful startup an
        // extra retry just because that other configuration has not replied.
        let first_only = now >= self.revalidation_until
            && !self.roots.values().any(|r| r.recently_enabled(now))
            && self.roots.values().any(|r| r.eligibility_checked.is_none());
        // Bounded jobs must also get a turn when earlier keys are due again.
        let mut due = Vec::new();
        for (key, r) in &mut self.roots {
            // A tick can win the race with a queued retry result. Reclaim
            // its slot before selecting ordinary work, even for other roots.
            if r.startup_retry.is_some() && now >= self.started + STARTUP_MS {
                r.startup_retry = None;
                if r.busy {
                    self.root_jobs
                        .remove(&(key.clone(), r.generation))
                        .expect("busy retry owns a root job")
                        .abort();
                    r.busy = false;
                }
            }
            if !r.busy && r.due <= now && (!first_only || r.eligibility_checked.is_none()) {
                due.push((key, r));
            }
        }
        due.sort_by_key(|(_, r)| r.due);
        // Discovery can return a peer already observed via a different
        // source. Share the snapshot across due jobs; each intersects it
        // with its own registrations and newly enumerated endpoints.
        let mut responders = None;
        for (key, r) in due.into_iter().take(ROOT_SLOTS - self.root_jobs.len()) {
            if r.update_check == UpdateCheck::Due {
                r.update_check = UpdateCheck::Running;
            }
            r.busy = true;
            r.startup_retry = None; // A fresh poll supersedes an outstanding retry.
            r.due = now + 5000;
            self.counters.discovery_attempts += 1;
            let (key, generation, registration, tx) = (
                key.clone(),
                r.generation,
                r.registration.clone(),
                tx.clone(),
            );
            let current = responders
                .get_or_insert_with(|| {
                    std::sync::Arc::new(
                        self.servers
                            .iter()
                            .filter(|(_, server)| server.observation.current(now))
                            .map(|(endpoint, _)| endpoint.clone())
                            .collect::<BTreeSet<_>>(),
                    )
                })
                .clone();
            let registered = r.registered.clone();
            let previous: Vec<_> = r.endpoints.iter().cloned().collect();
            let mut retry = r.retry.clone();
            let job_key = (key.clone(), generation);
            let legacy = r.legacy;
            let was_managed = r.managed;
            let job = tokio::spawn(async move {
                let discovery = if legacy {
                    Ok(vec![registration.endpoint.clone()])
                } else {
                    registration.running_endpoints().await
                };
                // An unsuccessful enumeration does not revoke previously known peers.
                let discovered = discovery.as_deref().unwrap_or(&previous);
                let peers = eligibility_peers(
                    registered,
                    discovered,
                    &current,
                    &registration.endpoint,
                    &mut retry,
                );
                let (source_change, eligibility) = match protocol::installation(&peers).await {
                    Ok(Some(protocol::Installation {
                        path,
                        enabled,
                        managed,
                    })) => {
                        let changed = path != registration.plugin_root || managed != was_managed;
                        (changed.then_some((path, managed)), Ok(enabled))
                    }
                    // Removal also releases the checkout for a developer link.
                    Ok(None) => (
                        was_managed.then_some((registration.plugin_root, false)),
                        Ok(false),
                    ),
                    Err(e) => (None, Err((e, retry, peers))),
                };
                let _ = tx
                    .send(ResultEvent::Root {
                        key,
                        generation,
                        discovery,
                        source_change,
                        eligibility,
                    })
                    .await;
            });
            self.root_jobs.insert(job_key, job.abort_handle());
        }
        self.retry_startup(now, tx);
        self.probe_versions(now);
        for (endpoint, s) in &mut self.servers {
            if s.busy || s.due > now || self.snapshot_jobs.len() >= 8 {
                continue;
            }
            s.busy = true;
            s.request += 1;
            match s.trigger {
                "initial" => self.counters.snapshot_initial += 1,
                "hook" => self.counters.snapshot_hook += 1,
                "resume" => self.counters.snapshot_resume += 1,
                _ => self.counters.snapshot_poll += 1,
            }
            let (endpoint, generation, request, tx) =
                (endpoint.clone(), s.generation, s.request, tx.clone());
            let job_key = (endpoint.clone(), generation, request);
            let job = tokio::spawn(async move {
                let result = protocol::snapshot(&endpoint).await;
                let _ = tx
                    .send(ResultEvent::Snapshot {
                        endpoint,
                        generation,
                        request,
                        result,
                    })
                    .await;
            });
            self.snapshot_jobs.insert(job_key, job.abort_handle());
        }
    }
    // Sleeping inside the original job would occupy one of eight slots
    // and delay the first check of other registrations. Only use free slots
    // after regular work, without moving the next discovery or its cursor.
    fn retry_startup(&mut self, now: u64, tx: &mpsc::Sender<ResultEvent>) {
        let deadline = self.started + STARTUP_MS;
        if now >= deadline {
            return;
        }
        for (key, root) in &mut self.roots {
            if self.root_jobs.len() == ROOT_SLOTS {
                break;
            }
            let Some(retry) = &mut root.startup_retry else {
                continue;
            };
            if root.busy || retry.due > now {
                continue;
            }
            let peers = std::mem::take(&mut retry.peers);
            root.busy = true;
            let generation = root.generation;
            let job_key = (key.clone(), generation);
            let key = key.clone();
            let tx = tx.clone();
            let job = tokio::spawn(async move {
                let remaining = deadline.saturating_sub(clock::now_ms());
                let installation = if remaining == 0 {
                    Err(protocol::Failure::Timeout)
                } else {
                    tokio::select! {
                        biased;
                        _ = tokio::time::sleep(Duration::from_millis(remaining)) => Err(protocol::Failure::Timeout),
                        result = protocol::installation(&peers) => result,
                    }
                };
                let _ = tx
                    .send(ResultEvent::StartupRetry {
                        key,
                        generation,
                        installation,
                    })
                    .await;
            });
            self.root_jobs.insert(job_key, job.abort_handle());
        }
    }

    // Probe once per uninterrupted series of valid observations. These jobs
    // have their own limit so a stalled ping never occupies a snapshot slot.
    fn probe_versions(&mut self, now: u64) {
        while let Some(job) = self.version_jobs.try_join_next() {
            if let Ok((endpoint, generation, version)) = job
                && let Some(server) = self.servers.get_mut(&endpoint)
                && server.generation == generation
                && server.observation.current(now)
            {
                server.version = version;
            }
        }
        for (endpoint, server) in &mut self.servers {
            if self.version_jobs.len() >= 8 {
                break;
            }
            if server.version_probe.is_some() || !server.observation.current(now) {
                continue;
            }
            let (endpoint, generation) = (endpoint.clone(), server.generation);
            server.version_probe = Some(self.version_jobs.spawn(async move {
                let version = protocol::version(&endpoint).await;
                (endpoint, generation, version)
            }));
        }
    }
    fn result(&mut self, result: ResultEvent, now: u64) {
        self.observe_gap(now);
        match result {
            ResultEvent::Root {
                key,
                generation,
                discovery,
                source_change,
                eligibility,
            } => {
                self.root_jobs.remove(&(key.clone(), generation));
                let Some(r) = self.roots.get_mut(&key) else {
                    return;
                };
                if r.generation != generation {
                    self.counters.old_results_ignored += 1;
                    return;
                }
                r.busy = false;
                let mut removed = false;
                match discovery {
                    Ok(endpoints) => {
                        r.healthy = true;
                        r.last_check = Some(now);
                        let next = endpoints.into_iter().collect();
                        removed = !r.endpoints.is_subset(&next);
                        r.endpoints = next;
                        self.last_useful = now;
                        for e in &r.endpoints {
                            self.servers
                                .entry(e.clone())
                                .or_insert_with(|| Server::new(now, self.server_epoch));
                        }
                    }
                    Err(_) => {
                        r.healthy = false;
                        self.counters.discovery_failures += 1;
                    }
                }
                // A failed first check ends the registration wait too. Only
                // enabled == Some(true) can make this time positive evidence.
                let first = r.eligibility_checked.is_none();
                r.eligibility_checked = Some(now);
                match eligibility {
                    Ok(enabled) => {
                        if let Some((path, managed)) = source_change {
                            let deferred = self.deferred_updates.contains_key(&path);
                            r.record_path(path, managed, deferred, now);
                        }
                        // A socket can keep answering enabled while the CLI
                        // disagrees. Only an actual transition warrants an
                        // early scan; otherwise keep the five-second cadence.
                        if enabled && r.enabled == Some(false) {
                            self.update_due = now;
                        }
                        r.record_enabled(enabled, now);
                    }
                    Err((failure, retry, peers)) => {
                        let due = now + 1000;
                        if first
                            && generation == 0
                            && due < self.started + STARTUP_MS
                            && matches!(
                                failure,
                                protocol::Failure::Absent
                                    | protocol::Failure::Unavailable
                                    | protocol::Failure::Timeout
                            )
                        {
                            r.startup_retry = Some(StartupRetry { due, peers });
                        }
                        r.enabled = None;
                        r.plugin_failure = Some(failure);
                        r.retry = retry;
                    }
                }
                self.scope_established = self.roots.values().all(|r| r.last_check.is_some());
                if removed {
                    // Policy runs immediately after a result, before the next tick.
                    self.prune_servers(now);
                }
            }
            ResultEvent::StartupRetry {
                key,
                generation,
                installation,
            } => {
                let Some(r) = self.roots.get_mut(&key) else {
                    return;
                };
                // The next regular job may already own this (key, generation).
                if r.generation != generation || r.startup_retry.is_none() {
                    self.counters.old_results_ignored += 1;
                    return;
                }
                self.root_jobs.remove(&(key, generation));
                r.startup_retry = None;
                r.busy = false;
                // The reply may have waited in the channel past the deadline.
                // A wake resets revalidation_until, not the process start time.
                if now >= self.started + STARTUP_MS {
                    self.counters.old_results_ignored += 1;
                    return;
                }
                r.eligibility_checked = Some(now);
                match installation {
                    Ok(Some(protocol::Installation {
                        path,
                        enabled,
                        managed,
                    })) => {
                        let deferred = self.deferred_updates.contains_key(&path);
                        // A deferred publication still needs verification, but
                        // the retry itself must not trigger another discovery.
                        r.record_path(path, managed, deferred, r.due);
                        r.record_enabled(enabled, now);
                    }
                    Ok(None) => {
                        r.managed = false;
                        r.record_enabled(false, now);
                    }
                    Err(failure) => r.plugin_failure = Some(failure),
                }
            }
            ResultEvent::Snapshot {
                endpoint,
                generation,
                request,
                result,
            } => {
                self.snapshot_jobs
                    .remove(&(endpoint.clone(), generation, request));
                let Some(s) = self.servers.get_mut(&endpoint) else {
                    self.counters.old_results_ignored += 1;
                    return;
                };
                if s.generation != generation || s.request != request {
                    self.counters.old_results_ignored += 1;
                    return;
                }
                s.busy = false;
                s.failure = result
                    .and_then(|agents| {
                        s.observation
                            .commit(agents, now)
                            .map_err(|_| protocol::Failure::Invalid)
                    })
                    .err();
                let valid = s.failure.is_none();
                if valid {
                    s.errors = 0;
                    s.absent_since = None;
                    self.counters.snapshot_valid += 1;
                    self.last_useful = now;
                } else {
                    s.observation.fail();
                    s.version = None;
                    s.version_probe = None;
                    s.generation += 1;
                    s.errors += 1;
                    self.counters.snapshot_failed += 1;
                }
                if s.dirty {
                    s.dirty = false;
                    s.due = now;
                    s.trigger = "hook";
                } else {
                    s.due = now + if valid { 2000 } else { backoff(s.errors) };
                    s.trigger = "poll";
                }
            }
            ResultEvent::Update {
                mut tracker,
                candidate,
            } => {
                // Keep a complete snapshot during the scan and while a staged
                // switch is waiting for update.lock. Only a completed check
                // with no switch (e.g. different bytes) consumes a notice here.
                let scanned = std::mem::take(&mut self.updates_in_scan);
                for (root, key) in &scanned {
                    if tracker.take_retry(&crate::runtime::cache::installed(root))
                        || candidate
                            .as_ref()
                            .is_some_and(|c| c.registration.plugin_root == *root)
                    {
                        continue;
                    }
                    self.deferred_updates.remove(root);
                    if let Some(r) = self.roots.get_mut(key)
                        && r.registration.plugin_root == *root
                    {
                        r.relinked = false;
                    }
                }
                if let Some(staged) = candidate {
                    // A new publication during the scan withdraws its claim,
                    // even if the new notification names the same digest.
                    let root = &staged.registration.plugin_root;
                    if !self.deferred_updates.contains_key(root) || scanned.contains_key(root) {
                        self.launch_staged(*staged);
                    }
                }
                self.source_tracker = Some(tracker);
            }
            ResultEvent::Native {
                generation,
                owned,
                state,
                failed,
                acquired,
                released,
                lost,
                issue,
            } => {
                self.native_busy = false;
                let was_owned = self.native.owned;
                let current = generation == self.native_generation;
                self.native.owned = owned;
                self.native.request_state = state;
                if acquired {
                    self.counters.native_acquires += 1;
                }
                if released {
                    self.counters.native_releases += 1;
                }
                // A change of intent cannot replace the one outstanding request.
                // Even a late release can resolve its failure, but it does not
                // qualify a desktop, and an unrequested loss is not a success.
                if self
                    .native
                    .last_error
                    .as_ref()
                    .is_some_and(|issue| match issue.code.as_str() {
                        "desktop_suppressed" => {
                            released
                                || matches!(
                                    self.native.request_state.as_str(),
                                    "accepted" | "pending"
                                )
                        }
                        "backend_unavailable" => released && !failed && !lost,
                        _ => false,
                    })
                {
                    self.native.last_error = None;
                }
                if failed {
                    self.counters.native_failures += 1;
                    // A late check or release still describes the resource we
                    // held. A failed probe for an obsolete acquisition does not.
                    if current || was_owned {
                        self.native.last_error = issue.or_else(|| {
                            Some(Issue::new(
                                "backend_unavailable",
                                "Native operation failed; request is not confirmed",
                            ))
                        });
                    }
                }
                if lost {
                    self.counters.backend_losses += 1;
                }
                if !owned {
                    self.native_obsolete = false;
                }
                if !current {
                    self.native_obsolete = owned;
                    self.counters.old_results_ignored += 1;
                    self.native_due = now;
                } else if failed {
                    // Only repeat a failure streak while trying the same
                    // operation. A failed first check with successful cleanup
                    // leaves us unowned, so it is still an acquisition retry.
                    if owned != was_owned {
                        self.native_errors = 0;
                    } else {
                        self.native_errors += 1;
                    }
                    self.native_due = now + backoff(self.native_errors);
                } else {
                    self.native.last_error = None;
                    self.native_errors = 0;
                    self.native_due = now + 1000;
                }
                if self.native.request_state == "suppressed" {
                    self.native.last_error = Some(Issue::new(
                        "desktop_suppressed",
                        "Desktop user suppression is respected; allow the existing request in desktop settings",
                    ));
                }
            }
        }
    }
    fn power_event(
        &mut self,
        event: backend::PowerEvent,
        now: u64,
        native: &mpsc::Sender<NativeCommand>,
    ) {
        // A fresh notification can beat the overdue timer. Consume the gap
        // first so it cannot undo this event on the next tick or result.
        let reset = self.observe_gap(now);
        let suspended = matches!(event, backend::PowerEvent::Suspend);
        // A repeated sleep snapshot must not keep restarting discovery.
        // Always honor an explicit resume: its suspend may have been missed.
        if suspended && self.suspended {
            return;
        }
        self.suspended = suspended;
        if !reset {
            self.wake(now);
        }
        self.evaluate(now, native);
    }
    fn observe_gap(&mut self, now: u64) -> bool {
        if now.saturating_sub(self.last_tick) <= CHECK_FRESH_MS {
            return false;
        }
        self.suspended = false;
        self.wake(now);
        self.last_tick = now;
        true
    }
    fn change_native_intent(&mut self, now: u64) {
        self.native_generation += 1;
        self.native_due = now;
        self.native_errors = 0;
    }
    fn wake(&mut self, now: u64) {
        // This is a new observation period, not an ordinary read failure.
        // Old work, completed work and permission to retain an earlier request
        // must not outlive release and extend a different post-wake request.
        self.policy = Policy::default();
        self.revalidation_until = now + 5000;
        // Fresh work may arrive before a failed release is retried. It
        // needs a new request, not a health check on the pre-sleep one.
        self.native_obsolete |= self.native.owned;
        self.change_native_intent(now);
        for job in std::mem::take(&mut self.snapshot_jobs).values() {
            job.abort();
        }
        for job in std::mem::take(&mut self.root_jobs).values() {
            job.abort();
        }
        self.version_jobs.abort_all();
        for r in self.roots.values_mut() {
            r.generation += 1;
            r.busy = false;
            r.healthy = false;
            r.enabled = None;
            r.startup_retry = None;
            r.plugin_failure = None;
            r.due = now;
        }
        for s in self.servers.values_mut() {
            s.generation += 1;
            s.busy = false;
            s.version = None;
            s.version_probe = None;
            s.failure = None;
            s.observation = ServerObservation::default();
            s.due = now;
            s.trigger = "resume";
        }
        self.logger.transition("revalidate_after_execution_gap");
    }
    fn evaluate(&mut self, now: u64, native: &mpsc::Sender<NativeCommand>) {
        let settings = self.config.effective();
        let selected = if self.conflict {
            Err(Issue::new(
                "desktop_context_conflict",
                "Registered desktop contexts conflict; only one active desktop session is supported",
            ))
        } else {
            backend::select(settings.linux_backend, &self.desktop)
        };
        let observation = self.observation(now);
        let (fresh, retained) = self.eligibility(now);
        let decision = if self.suspended {
            Decision::off("shutdown")
        } else if !settings.valid || !fresh && !(retained && self.native.owned) {
            self.policy = Policy::default();
            Decision::off("ineligible")
        } else {
            self.policy.evaluate(
                &observation,
                self.servers.values_mut().map(|s| &mut s.observation),
                now,
                settings.paused,
                fresh,
                self.native.owned,
                settings.release_delay_secs,
            )
        };
        // During revalidation, loss of fresh eligibility invalidates even a
        // request the ordinary retention policy would keep. Start withdrawal
        // now and keep retrying it past the window until ownership ends.
        let changing = self.native.backend.as_deref() != selected.as_ref().ok().map(Kind::name);
        let invalidate =
            decision.desired && !fresh && now < self.revalidation_until && !self.native_obsolete;
        self.native_obsolete |= invalidate;
        if selected.as_ref().ok() != self.selected.as_ref()
            || decision.desired != self.decision.desired
            // A backend mismatch already started this withdrawal.
            || invalidate && !changing
        {
            self.change_native_intent(now);
            self.selected = selected.as_ref().ok().cloned();
        }
        if decision.desired != self.decision.desired {
            self.logger.transition(if decision.desired {
                "request_desired"
            } else {
                "request_withdrawn"
            });
        }
        self.decision = decision;
        self.seq += 1;
        self.evaluated_at = clock::unix_ms();
        // Selection can recover while idle, with no native result to clear
        // its warning. A real failed probe can have the same error code.
        self.selection_error = selected.err();
        if self.native_busy {
            return;
        }
        // New intent, backend, wake or obsolete completion makes native_due
        // immediate. Only a retry of the same withdrawal waits for backoff.
        let operation = if self.native.owned
            && now >= self.native_due
            && (!self.decision.desired || changing || self.native_obsolete)
        {
            // A retry cannot resolve an inconclusive ownership result until it returns.
            if self.native.request_state != "unknown" {
                self.native.request_state = "releasing".into();
            }
            Some(NativeCommand::Release {
                generation: self.native_generation,
            })
        } else if self.decision.desired
            && !self.native.owned
            && now >= self.native_due
            && let Some(kind) = self.selected.clone()
        {
            self.native.backend = Some(kind.name().into());
            self.native.request_state = "pending".into();
            Some(NativeCommand::Acquire {
                generation: self.native_generation,
                kind,
            })
        } else if self.native.owned && now >= self.native_due {
            Some(NativeCommand::Check {
                generation: self.native_generation,
            })
        } else {
            None
        };
        if let Some(operation) = operation
            && native.try_send(operation).is_ok()
        {
            self.native_busy = true;
        }
    }
    fn tick(
        &mut self,
        now: u64,
        tx: &mpsc::Sender<ResultEvent>,
        native: &mpsc::Sender<NativeCommand>,
    ) -> bool {
        self.observe_gap(now);
        self.last_tick = now;
        let _ = self.config.poll(now);
        self.check_update(now, tx);
        self.schedule(now, tx);
        self.evaluate(now, native);
        self.retire_and_exit(now)
    }
    fn retire_and_exit(&mut self, now: u64) -> bool {
        let complete = self.coverage(now);
        // Acknowledging a new root commits us to one check (2 s discovery,
        // up to eight 1 s calls). Queue order is oldest due first, with at most
        // 128 roots and eight slots. Hooks never reset this wait or grant work.
        if self.roots.values().any(|r| r.eligibility_checked.is_none()) {
            return false;
        }
        if now < self.revalidation_until {
            return false;
        }
        if !self.roots.is_empty() && !self.roots.values().any(|r| r.recently_enabled(now)) {
            return true;
        }
        if complete && self.servers.is_empty() {
            let t = self.gone_since.get_or_insert(now);
            if now.saturating_sub(*t) >= 30000 {
                return true;
            }
        } else {
            self.gone_since = None;
        }
        now.saturating_sub(self.last_useful) >= 120000
    }

    async fn run(mut self, owner: &Owner, backend: Box<dyn PowerBackend>) -> anyhow::Result<()> {
        let (incoming_tx, mut incoming_rx) = mpsc::channel(16);
        let (result_tx, mut results) = mpsc::channel(64);
        let mut power = backend::power_events_with_log(Some(&self.logger))?;
        let native = native_worker(result_tx.clone(), backend);
        let mut tick = tokio::time::interval(Duration::from_millis(100));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        #[cfg(unix)]
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let stop = async {
            #[cfg(unix)]
            {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => (),
                    _ = terminate.recv() => (),
                }
            }
            #[cfg(windows)]
            {
                let _ = tokio::signal::ctrl_c().await;
            }
        };
        tokio::pin!(stop);
        let listener = owner.serve(incoming_tx);
        tokio::pin!(listener);
        loop {
            tokio::select! {
                _ = &mut stop => break,
                _ = &mut listener => break,
                Some(message) = incoming_rx.recv() => {
                    self.control(message, clock::now_ms(), &native);
                    if self.upgrade_write.is_some() {
                        break;
                    }
                }
                Some(result) = results.recv() => {
                    self.result(result, clock::now_ms());
                    self.evaluate(clock::now_ms(), &native);
                }
                Some(event) = power.recv() => self.power_event(event, clock::now_ms(), &native),
                _ = tick.tick() => {
                    if self.tick(clock::now_ms(), &result_tx, &native) {
                        break;
                    }
                }
            }
        }
        // Wait for native cleanup before the caller releases singleton ownership.
        self.logger.transition("monitor_stopping");
        let (done, wait) = tokio::sync::oneshot::channel();
        let _ = native.send(NativeCommand::Stop { done }).await;
        let _ = wait.await;
        // The writer runs concurrently with native release. Returning sooner
        // could tear down Tokio while the updater is still draining the socket.
        if let Some(written) = self.upgrade_write {
            written
                .await
                .map_err(|_| anyhow::anyhow!("failed to write upgrade handoff reply"))?;
        }
        Ok(())
    }
}

fn report_failures(
    issues: &mut Vec<Issue>,
    method: &str,
    failures: impl Iterator<Item = protocol::Failure>,
) {
    use protocol::Failure;
    // A shared status response reports each condition once, without exposing
    // endpoint paths or repeating the same issue for every disconnected peer.
    let reasons = failures
        .map(|failure| match failure {
            Failure::Rejected => ("rejected", "request rejected by Herdr; check API support"),
            Failure::Invalid => ("invalid", "invalid response; check Herdr API compatibility"),
            Failure::Timeout => ("timeout", "request timed out; check the Herdr server"),
            Failure::Absent | Failure::Unavailable => (
                "unavailable",
                "no reply; check the Herdr server and local socket",
            ),
        })
        .collect::<BTreeSet<_>>();
    for (reason, message) in reasons {
        issues.push(Issue::new(
            &format!("{}_{reason}", method.replace('.', "_")),
            &format!("{method}: {message}"),
        ));
    }
}

fn backoff(errors: u32) -> u64 {
    match errors {
        0 | 1 => 1000,
        2 => 2000,
        _ => 5000,
    }
}

fn initial_handoff(paths: Paths) -> Handoff {
    Handoff::initial(paths, DesktopSession::current())
}

pub async fn serve(paths: Paths) -> anyhow::Result<()> {
    serve_with(paths, Box::new(NativeBackend)).await
}
/// Test injection preserves the real scheduler, parser, policy, and status transport.
pub async fn serve_with(paths: Paths, backend: Box<dyn PowerBackend>) -> anyhow::Result<()> {
    serve_with_handoff(initial_handoff(paths), backend).await
}

pub async fn serve_with_handoff(
    boot: Handoff,
    backend: Box<dyn PowerBackend>,
) -> anyhow::Result<()> {
    boot.validate_resume()?;
    let Some(owner) = Owner::claim(boot.paths.clone())? else {
        return Ok(());
    };
    Controller::new(boot)?.run(&owner, backend).await
}

#[cfg(test)]
use crate::{fixtures, runtime::ipc};

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) mod native_tests;
