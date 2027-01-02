use crate::{
    backend::{self, Kind, NativeBackend, OwnedRequest, PowerBackend},
    clock,
    diagnostics::Logger,
    herdr::{
        discovery::Registration,
        protocol::{self, PEER_ATTEMPTS},
    },
    model::*,
    policy::{Decision, Policy},
    runtime::{
        config::ConfigStore,
        ipc::{AgentRow, DesktopSession, Details, Incoming, Operation, Outgoing, Reply, ServerRow},
        paths::Paths,
        singleton::Owner,
        update::{Candidate, SourceTracker},
    },
    status::*,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};
use tokio::sync::mpsc;

struct Root {
    registration: Registration,
    generation: u64,
    busy: bool,
    due: u64,
    healthy: bool,
    last_check: Option<u64>,
    eligibility_checked: Option<u64>,
    retry: PeerCursor,
    update_cursor: PeerCursor,
    // Keep this marker until completion: busy with a retry is cancellable
    // at the startup deadline, busy with an ordinary check is not.
    startup_retry: Option<StartupRetry>,
    enabled: Option<bool>,
    plugin_failure: Option<protocol::Failure>,
    last_enabled: Option<(u64, u64)>, // confirmation time and wake generation
    endpoints: BTreeSet<String>,
    registered: BTreeSet<String>,
    pending_peers: BTreeSet<String>,
    managed: bool,
}
impl Root {
    fn record_path(
        &mut self,
        path: std::path::PathBuf,
        managed: bool,
        publication: &mut Option<(std::path::PathBuf, String)>,
    ) {
        // A delayed result for the previous checkout must not invalidate
        // publication of its successor. Only revoke a proof we're leaving.
        if publication.as_ref().is_some_and(|(target, _)| {
            *target == self.registration.plugin_root && (*target != path || !managed)
        }) {
            *publication = None;
        }
        self.managed = managed;
        self.registration.plugin_root = path;
    }

    fn record_enabled(&mut self, enabled: bool, now: u64) {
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

const STARTUP_MS: u64 = 5000;

struct StartupRetry {
    due: u64,
    peers: Vec<protocol::Peer>,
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
        // Prefer the invoking server on a fresh start, then rotate on failure.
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

// Only a fresh hook or successful enumeration may admit a new socket at
// an old address. A transport failure never grants that permission.
fn bind_server(
    servers: &mut BTreeMap<String, Server>,
    epoch: &mut u64,
    address: &str,
    identity: Option<protocol::SocketId>,
    now: u64,
) {
    let server = servers.entry(address.to_owned()).or_insert_with(|| Server {
        socket_id: identity,
        ..Server::new(now, *epoch)
    });
    if server.socket_id != identity {
        *epoch = (*epoch).max(server.generation + 1);
        *server = Server {
            socket_id: identity,
            ..Server::new(now, *epoch)
        };
    }
}

struct Server {
    socket_id: Option<protocol::SocketId>,
    session: String,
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
    failure: Option<protocol::Failure>,
    absent_since: Option<u64>,
}
impl Server {
    fn new(now: u64, generation: u64) -> Self {
        Self {
            socket_id: None,
            session: String::new(),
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
            failure: None,
            absent_since: None,
        }
    }
}
enum ResultEvent {
    Root {
        generation: u64,
        discovery: anyhow::Result<Vec<protocol::Peer>>,
        // The directory and the enabled flag come from one plugin.list row.
        // A switch must never use the old flag for a newly reported path.
        source_change: Option<(std::path::PathBuf, bool)>,
        eligibility: Result<bool, (protocol::Failure, PeerCursor, Vec<protocol::Peer>)>,
    },
    StartupRetry {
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
        candidate: anyhow::Result<Option<Candidate>>,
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

#[derive(Clone, Copy, PartialEq)]
enum PreventionInterval {
    Active,
    Inactive,
    Paused,
}

pub struct Controller {
    paths: Paths,
    config: ConfigStore,
    // The control endpoint already selects one Herdr registry. All sessions
    // share its plugin state, discovery command, and eligibility check.
    root: Option<Root>,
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
    prevention_since: Option<(PreventionInterval, u64)>,
    last_tick: u64,
    revalidation_until: u64,
    last_useful: u64,
    gone_since: Option<u64>,
    instance: String,
    seq: u64,
    evaluated_at: u64,
    desktop: String,
    bus: Option<String>,
    conflict: bool,
    logger: Logger,
    server_epoch: u64,
    snapshot_jobs: BTreeMap<(String, u64, u64), tokio::task::AbortHandle>,
    root_job: Option<tokio::task::AbortHandle>,
    version_jobs: tokio::task::JoinSet<(String, u64, Option<String>)>,
    executable_digest: String,
    source_tracker: Option<SourceTracker>,
    update_due: u64,
    publication: Option<(std::path::PathBuf, String)>,
    restart: Option<Candidate>,
    update_error: Option<Issue>,
}
impl Controller {
    fn install_launcher(&mut self) {
        // The first registration already has an IPC deadline. A blocked
        // filesystem must not hold up serving it or shutting down the owner.
        let mut logger = self.logger.clone();
        let worker = std::thread::Builder::new()
            .name("indicator-install".into())
            .spawn(move || {
                if let Err(error) = crate::runtime::launcher::publish() {
                    logger.transition(&crate::diagnostics::sanitize(&format!(
                        "indicator_install_failed: {error:#}"
                    )));
                }
            });
        if worker.is_err() {
            self.logger.transition("indicator_install_worker_failed");
        }
    }

    fn new(paths: Paths) -> anyhow::Result<Self> {
        let session = DesktopSession::current();
        let now = clock::now_ms();
        let config = ConfigStore::open(paths.config.clone());
        let logger = Logger::new(&paths.state)?;
        let executable = std::env::current_exe()?;
        let executable_digest = crate::runtime::cache::fingerprint(&executable)?;
        let tracker = SourceTracker::new(executable_digest.clone());
        Ok(Self {
            paths,
            config,
            root: None,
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
            prevention_since: None,
            last_tick: now,
            revalidation_until: now + STARTUP_MS,
            last_useful: now,
            gone_since: None,
            instance: uuid::Uuid::new_v4().to_string(),
            seq: 0,
            evaluated_at: clock::unix_ms(),
            desktop: session.desktop,
            bus: session.bus,
            conflict: false,
            logger,
            server_epoch: 0,
            snapshot_jobs: BTreeMap::new(),
            root_job: None,
            version_jobs: tokio::task::JoinSet::new(),
            executable_digest,
            source_tracker: Some(tracker),
            update_due: now,
            publication: None,
            restart: None,
            update_error: None,
        })
    }
    fn coverage(&self, now: u64) -> bool {
        self.root.as_ref().is_some_and(|r| {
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
        let fresh = self.root.as_ref().is_some_and(|r| {
            r.enabled == Some(true)
                && r.eligibility_checked
                    .is_some_and(|t| now.saturating_sub(t) < CHECK_FRESH_MS)
        });
        let retained = self.root.as_ref().is_some_and(|r| {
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
            self.root.iter().filter_map(|root| root.plugin_failure),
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
    fn conflicts_with(&self, r: &Registration) -> bool {
        self.root.is_some() && (self.desktop != r.desktop || self.bus != r.bus)
    }

    fn register(&mut self, r: Registration, now: u64) -> anyhow::Result<bool> {
        let (mut r, socket_id) = r.checked_for_registration()?;
        if self.conflicts_with(&r) {
            self.conflict = true;
            anyhow::bail!("conflicting desktop session context");
        }
        if self.root.is_none() {
            anyhow::ensure!(
                self.bus == r.bus,
                "bootstrap desktop bus differs from owner"
            );
            self.desktop = r.desktop.clone();
        }
        let endpoint = r.endpoint.clone();
        let added = if let Some(root) = self.root.as_mut() {
            // Herdr can be upgraded or relinked without changing registries.
            // Different hooks of one registry can alternate CLI contexts.
            // Complete the current check to avoid starving plugin.list; use
            // the latest discovery context for the next one.
            let new_peer = !root.registered.contains(&endpoint)
                || self
                    .servers
                    .get(&endpoint)
                    .is_none_or(|s| s.socket_id != socket_id);
            // A hook supplies the session and CLI context, not a new registry
            // observation. Keep the installation path paired with its source
            // until plugin.list confirms a move, even during publication.
            r.plugin_root = std::mem::take(&mut root.registration.plugin_root);
            root.registration = r;
            if new_peer && root.enabled.is_none() && (root.busy || root.plugin_failure.is_some()) {
                // Never alter the captured startup retry. If it too fails,
                // give the new peer its own turn before startup expiry.
                root.pending_peers.insert(endpoint.clone());
                if !root.busy && root.startup_retry.is_none() {
                    root.due = now;
                    root.eligibility_checked = None;
                }
            }
            root.registered.insert(endpoint.clone())
        } else {
            self.root = Some(Root {
                registration: r,
                generation: 0,
                busy: false,
                due: now,
                healthy: false,
                last_check: None,
                eligibility_checked: None,
                retry: PeerCursor::default(),
                update_cursor: PeerCursor::default(),
                pending_peers: BTreeSet::new(),
                startup_retry: None,
                plugin_failure: None,
                enabled: None,
                last_enabled: None,
                endpoints: BTreeSet::new(),
                registered: BTreeSet::from([endpoint.clone()]),
                managed: false,
            });
            true
        };
        bind_server(
            &mut self.servers,
            &mut self.server_epoch,
            &endpoint,
            socket_id,
            now,
        );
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
    fn agent_rows(&self, now: u64) -> Vec<AgentRow> {
        let mut rows = Vec::new();
        // Use the same server order, freshness and deduplicated IDs as the status
        // in this reply. Retention after a failed poll is not observed work.
        for (server, s) in self.servers.values().enumerate() {
            if !s.observation.current(now) {
                continue;
            }
            for (id, state) in &s.observation.agents {
                if state == "working" && id.len() <= 1024 {
                    rows.push(AgentRow {
                        server,
                        session: s.session.clone(),
                        terminal_id: id.clone(),
                        labels: s.observation.labels.get(id).cloned().unwrap_or_default(),
                    });
                    if rows.len() == 4096 {
                        return rows;
                    }
                }
            }
        }
        rows
    }

    fn control(&mut self, incoming: Incoming, now: u64, native: &mpsc::Sender<NativeCommand>) {
        let mut details = false;
        let agents = matches!(incoming.request.operation, Operation::GetAgents);
        let readonly = matches!(
            incoming.request.operation,
            Operation::GetStatus { .. } | Operation::GetAgents | Operation::CheckStart { .. }
        );
        if !readonly {
            self.observe_gap(now);
        }
        let result = match incoming.request.operation {
            Operation::GetStatus { details: d } => {
                self.counters.status_reads += 1;
                details = d;
                Ok(())
            }
            Operation::GetAgents => {
                self.counters.status_reads += 1;
                details = true;
                Ok(())
            }
            Operation::RegisterAndRefresh { registration } => {
                self.register(registration, now).map(|_| ())
            }
            Operation::Published {
                plugin_root,
                digest,
            } => {
                self.publication = Some((plugin_root, digest));
                self.update_due = now;
                Ok(())
            }
            Operation::CheckStart {
                endpoint,
                plugin_root,
                digest,
            } => {
                let ready = self.executable_digest == digest
                    && self.root.as_ref().is_some_and(|r| {
                        r.enabled == Some(true)
                            && r.registration.plugin_root == plugin_root
                            && r.registered.contains(&endpoint)
                    })
                    && self
                        .servers
                        .get(&endpoint)
                        .is_some_and(|s| s.observation.current(now));
                if ready {
                    Ok(())
                } else {
                    Err(anyhow::anyhow!("monitor not ready"))
                }
            }
            Operation::SetPaused { paused } => self.config.set_paused(paused),
            Operation::ApplySettings { patch } => self.config.apply_settings(patch),
            Operation::ReloadSettings => self.config.reload(),
        };
        if !readonly {
            self.evaluate(now, native);
        }
        let error = result.err().map(|_| {
            Issue::new(
                "control_failed",
                "Operation rejected; check configuration, external edits, and desktop context",
            )
        });
        let details = details.then(|| Details {
            supports_agents: true,
            agents: agents.then(|| self.agent_rows(now)),
            prevention_age_ms: self
                .prevention_since
                .map(|(_, since)| now.saturating_sub(since)),
            config: self.config.snapshot(),
            config_path: self.paths.config.to_string_lossy().into_owned(),
            servers: self
                .servers
                .iter()
                .map(|(e, s)| ServerRow {
                    endpoint: e.clone(),
                    socket_id: s.socket_id,
                    version: s.version.clone(),
                    current: s.observation.current(now),
                    age_ms: s.observation.snapshot_at.map(|t| now.saturating_sub(t)),
                })
                .collect(),
        });
        let reply = Reply {
            protocol_version: 1,
            request_id: incoming.request.request_id,
            status: serde_json::to_value(self.status(now)).unwrap(),
            error,
            details,
        };
        let _ = incoming.reply.send(Outgoing { reply });
    }

    fn check_update(&mut self, now: u64, tx: &mpsc::Sender<ResultEvent>) {
        if now < self.update_due {
            return;
        }
        let Some(root) = self.root.as_mut().filter(|r| r.enabled == Some(true)) else {
            return;
        };
        let expected = self
            .publication
            .as_ref()
            .filter(|(p, _)| root.managed && *p == root.registration.plugin_root)
            .map(|(_, d)| d.clone());
        if root.managed && expected.is_none() {
            return;
        }
        let Some(mut tracker) = self.source_tracker.take() else {
            return;
        };
        self.update_due = now + 5000;
        let current = self
            .servers
            .iter()
            .filter(|(_, server)| server.observation.current(now))
            .map(|(e, _)| e.clone())
            .collect();
        let peers = eligibility_peers(
            root.registered.clone(),
            &root.endpoints.iter().cloned().collect::<Vec<_>>(),
            &current,
            &root.registration.endpoint,
            &mut root.update_cursor,
        );
        let peers = peers
            .into_iter()
            .map(|address| protocol::Peer {
                identity: self.servers[&address].socket_id,
                session: String::new(),
                address,
            })
            .collect();
        let registration = root.registration.clone();
        let paths = self.paths.clone();
        let tx = tx.clone();
        tokio::spawn(async move {
            let candidate = tracker.check(&paths, registration, peers, expected).await;
            let _ = tx.send(ResultEvent::Update { tracker, candidate }).await;
        });
    }
    fn prune_servers(&mut self, now: u64) {
        let complete = self.coverage(now);
        self.servers.retain(|endpoint, server| {
            // An address from a hook can be a custom socket, invisible to
            // enumeration. Retire its observation only after sustained absence.
            let discovered = self
                .root
                .as_ref()
                .is_some_and(|r| r.endpoints.contains(endpoint));
            let expired =
                if complete && !discovered && server.failure == Some(protocol::Failure::Absent) {
                    now.saturating_sub(*server.absent_since.get_or_insert(now)) >= RETAIN_MS
                } else {
                    server.absent_since = None;
                    false
                };
            if !expired {
                return true;
            }
            if let Some(root) = &mut self.root {
                root.registered.remove(endpoint);
                root.pending_peers.remove(endpoint);
            }
            self.policy.retire_absent(&server.observation);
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
        self.prune_servers(now);
        if let Some(r) = self.root.as_mut() {
            // A tick may win the race with a queued startup retry. Invalidate
            // its result before scheduling the ordinary five-second check.
            if r.startup_retry.is_some() && now >= self.started + STARTUP_MS {
                r.startup_retry = None;
                if let Some(job) = self.root_job.take() {
                    job.abort();
                }
                r.busy = false;
                if !r.pending_peers.is_empty() {
                    r.due = now;
                    r.eligibility_checked = None;
                }
            }
        }
        if let Some(r) = self.root.as_mut().filter(|r| !r.busy && r.due <= now) {
            r.busy = true;
            let pending = std::mem::take(&mut r.pending_peers);
            r.startup_retry = None; // A fresh poll supersedes an outstanding retry.
            r.due = now + 5000;
            self.counters.discovery_attempts += 1;
            let (generation, registration, tx) = (r.generation, r.registration.clone(), tx.clone());
            let current = self
                .servers
                .iter()
                .filter(|(_, server)| server.observation.current(now))
                .map(|(endpoint, _)| endpoint.clone())
                .collect::<BTreeSet<_>>();
            let registered = r.registered.clone();
            let known: BTreeMap<_, _> = self
                .servers
                .iter()
                .map(|(path, s)| (path.clone(), s.socket_id))
                .collect();
            let previous: Vec<_> = r.endpoints.iter().cloned().collect();
            let mut retry = r.retry.clone();
            let was_managed = r.managed;
            let job = tokio::spawn(async move {
                let discovery = registration.running_peers().await;
                // An unsuccessful enumeration does not revoke previously known peers.
                let listed = discovery.as_deref().unwrap_or_default();
                let addresses = listed.iter().map(|p| p.address.clone()).collect::<Vec<_>>();
                let discovered = if discovery.is_ok() {
                    &addresses
                } else {
                    &previous
                };
                let mut peers = eligibility_peers(
                    registered,
                    discovered,
                    &current,
                    &registration.endpoint,
                    &mut retry,
                );
                // Late hooks can fall outside the rotation window. Prioritize
                // this batch without granting extra attempts or another retry.
                if !pending.is_empty() {
                    peers.retain(|p| !pending.contains(p));
                    peers = pending
                        .into_iter()
                        .chain(peers)
                        .take(PEER_ATTEMPTS)
                        .collect();
                }
                let peers = peers
                    .into_iter()
                    .map(|address| {
                        listed
                            .iter()
                            .find(|p| p.address == address)
                            .cloned()
                            .unwrap_or_else(|| protocol::Peer {
                                identity: known[&address],
                                session: String::new(),
                                address,
                            })
                    })
                    .collect::<Vec<_>>();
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
                        generation,
                        discovery,
                        source_change,
                        eligibility,
                    })
                    .await;
            });
            self.root_job = Some(job.abort_handle());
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
            let peer = protocol::Peer {
                address: endpoint.clone(),
                identity: s.socket_id,
                session: String::new(),
            };
            let job = tokio::spawn(async move {
                let result = protocol::snapshot(&peer).await;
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
    // Retry plugin.list only, without moving the next discovery or its cursor.
    fn retry_startup(&mut self, now: u64, tx: &mpsc::Sender<ResultEvent>) {
        let deadline = self.started + STARTUP_MS;
        if now >= deadline {
            return;
        }
        let Some(root) = &mut self.root else {
            return;
        };
        let Some(retry) = &mut root.startup_retry else {
            return;
        };
        if root.busy || retry.due > now {
            return;
        }
        let peers = std::mem::take(&mut retry.peers);
        root.busy = true;
        let generation = root.generation;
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
                    generation,
                    installation,
                })
                .await;
        });
        self.root_job = Some(job.abort_handle());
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
            let peer = protocol::Peer {
                address: endpoint.clone(),
                identity: server.socket_id,
                session: String::new(),
            };
            server.version_probe = Some(self.version_jobs.spawn(async move {
                let version = protocol::version(&peer).await;
                (endpoint, generation, version)
            }));
        }
    }
    fn result(&mut self, result: ResultEvent, now: u64) {
        self.observe_gap(now);
        match result {
            ResultEvent::Root {
                generation,
                discovery,
                source_change,
                eligibility,
            } => {
                let Some(r) = &mut self.root else {
                    return;
                };
                if r.generation != generation {
                    self.counters.old_results_ignored += 1;
                    return;
                }
                self.root_job = None;
                r.busy = false;
                let mut removed = false;
                match discovery {
                    Ok(endpoints) => {
                        r.healthy = true;
                        r.last_check = Some(now);
                        let next = endpoints.iter().map(|p| p.address.clone()).collect();
                        removed = !r.endpoints.is_subset(&next);
                        r.endpoints = next;
                        self.last_useful = now;
                        for peer in endpoints {
                            // A hook may have registered a replacement while
                            // plugin.list was in flight. Don't undo its bind.
                            if self
                                .servers
                                .get(&peer.address)
                                .is_some_and(|s| peer.superseded_by(s.socket_id))
                            {
                                continue;
                            }
                            bind_server(
                                &mut self.servers,
                                &mut self.server_epoch,
                                &peer.address,
                                peer.identity,
                                now,
                            );
                            self.servers.get_mut(&peer.address).unwrap().session = peer.session;
                        }
                    }
                    Err(_) => {
                        r.healthy = false;
                        self.counters.discovery_failures += 1;
                    }
                }
                // A newly bound peer can extend the registration wait by
                // clearing eligibility_checked. A recorded failure still
                // rules out a second retry of the captured startup round.
                let first = r.eligibility_checked.is_none() && r.plugin_failure.is_none();
                r.eligibility_checked = Some(now);
                match eligibility {
                    Ok(enabled) => {
                        if let Some((path, managed)) = source_change {
                            r.record_path(path, managed, &mut self.publication);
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
                        if !r.pending_peers.is_empty() && r.startup_retry.is_none() {
                            r.due = now;
                            r.eligibility_checked = None;
                        }
                    }
                }
                if removed {
                    // Policy runs immediately after a result, before the next tick.
                    self.prune_servers(now);
                }
            }
            ResultEvent::StartupRetry {
                generation,
                installation,
            } => {
                let Some(r) = &mut self.root else {
                    return;
                };
                // The regular job may already have superseded this retry.
                if r.generation != generation || r.startup_retry.is_none() {
                    self.counters.old_results_ignored += 1;
                    return;
                }
                self.root_job = None;
                r.startup_retry = None;
                r.busy = false;
                // The reply may have waited in the channel past the deadline.
                // A wake resets revalidation_until, not the process start time.
                if now >= self.started + STARTUP_MS {
                    self.counters.old_results_ignored += 1;
                    if !r.pending_peers.is_empty() {
                        r.due = now;
                        r.eligibility_checked = None;
                    }
                    return;
                }
                r.eligibility_checked = Some(now);
                match installation {
                    Ok(Some(protocol::Installation {
                        path,
                        enabled,
                        managed,
                    })) => {
                        r.record_path(path, managed, &mut self.publication);
                        r.record_enabled(enabled, now);
                    }
                    Ok(None) => {
                        r.managed = false;
                        self.publication = None;
                        r.record_enabled(false, now);
                    }
                    Err(failure) => {
                        r.plugin_failure = Some(failure);
                        if !r.pending_peers.is_empty() {
                            r.due = now;
                            r.eligibility_checked = None;
                        }
                    }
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
            ResultEvent::Update { tracker, candidate } => {
                self.source_tracker = Some(tracker);
                match candidate {
                    Ok(Some(candidate))
                        if self.root.as_ref().is_some_and(|r| {
                            r.enabled == Some(true)
                                && r.registration.plugin_root == candidate.root
                                && (!r.managed
                                    || self.publication.as_ref().is_some_and(|(root, digest)| {
                                        root == &candidate.root && digest == &candidate.digest
                                    }))
                        }) =>
                    {
                        self.restart = Some(candidate)
                    }
                    Err(_) => {
                        self.update_error = Some(Issue::new(
                            "update_failed",
                            "Update check failed; the current monitor is still running",
                        ))
                    }
                    Ok(_) => self.update_error = None,
                }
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
        if let Some(job) = self.root_job.take() {
            job.abort();
        }
        self.version_jobs.abort_all();
        if let Some(r) = &mut self.root {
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
        self.schedule_native(now, native, changing);
        // Track the confirmed interval, not the policy's current reason. Both
        // grace periods can end without ever releasing the same request.
        let interval = if self.config.effective().paused {
            Some(PreventionInterval::Paused)
        } else if self.decision.desired
            && self.native.owned
            && self.native.request_state == "accepted"
        {
            Some(PreventionInterval::Active)
        } else if !self.decision.desired
            && !self.native.owned
            && !self.native_busy
            && self.native.request_state == "none"
            && matches!(self.decision.reason.as_str(), "no_work" | "unknown")
        {
            Some(PreventionInterval::Inactive)
        } else {
            None
        };
        if self.prevention_since.map(|(state, _)| state) != interval {
            self.prevention_since = interval.map(|state| (state, now));
        }
    }

    fn schedule_native(&mut self, now: u64, native: &mpsc::Sender<NativeCommand>, changing: bool) {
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
        // The first eligibility check may still be running at the startup deadline.
        if self
            .root
            .as_ref()
            .is_some_and(|r| r.eligibility_checked.is_none())
        {
            return false;
        }
        if now < self.revalidation_until {
            return false;
        }
        if self.root.as_ref().is_some_and(|r| !r.recently_enabled(now)) {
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

    async fn run(
        mut self,
        owner: &Owner,
        backend: Box<dyn PowerBackend>,
    ) -> anyhow::Result<Option<Candidate>> {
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
                }
                Some(result) = results.recv() => {
                    self.result(result, clock::now_ms());
                    if self.restart.is_some() { break; }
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
        Ok(self.restart)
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

pub async fn serve(paths: Paths) -> anyhow::Result<()> {
    serve_monitor(paths, Box::new(NativeBackend), true).await
}
/// Test injection preserves the real scheduler, parser, policy, and status transport.
pub async fn serve_with(paths: Paths, backend: Box<dyn PowerBackend>) -> anyhow::Result<()> {
    serve_monitor(paths, backend, false).await
}

async fn serve_monitor(
    paths: Paths,
    backend: Box<dyn PowerBackend>,
    install_launcher: bool,
) -> anyhow::Result<()> {
    let Some(owner) = Owner::claim(paths.clone())? else {
        return Ok(());
    };
    let mut controller = Controller::new(paths.clone())?;
    // Injected controllers have no installed executable or Herdr state root.
    if install_launcher {
        controller.install_launcher();
    }
    let replacement = controller.run(&owner, backend).await?;
    // The native worker has released its request. A hook must now see
    // either an unowned socket or the new instance, never this listener.
    drop(owner);
    if let Some(candidate) = replacement {
        candidate.start(&paths).await?;
    }
    Ok(())
}

#[cfg(test)]
use crate::{fixtures, runtime::ipc};

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) mod native_tests;
