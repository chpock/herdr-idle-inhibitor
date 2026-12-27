#[path = "support/tempdir.rs"]
mod fixtures;
#[path = "integration/membership.rs"]
mod membership;
#[path = "support/peer.rs"]
mod peer;

use herdr_idle_inhibitor::{
    backend::{Kind, OwnedRequest, PowerBackend},
    herdr::discovery::Registration,
    runtime::{
        config::{Config, SettingsPatch},
        ipc::{self, Operation},
        paths::Paths,
    },
};
use interprocess::local_socket::tokio::prelude::*;
use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{io::AsyncWriteExt, sync::Notify};

#[derive(Default)]
struct ReleaseGate {
    started: Notify,
    finish: Notify,
}

#[derive(Clone, Default)]
struct Fake {
    acquires: Arc<AtomicUsize>,
    releases: Arc<AtomicUsize>,
    release_gate: Option<Arc<ReleaseGate>>,
}
struct Held(Fake);
#[async_trait::async_trait]
impl PowerBackend for Fake {
    async fn acquire(&self, _: &Kind) -> anyhow::Result<Box<dyn OwnedRequest>> {
        self.acquires.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(Held(self.clone())))
    }
}
#[async_trait::async_trait]
impl OwnedRequest for Held {
    async fn state(&mut self) -> anyhow::Result<String> {
        Ok("accepted".into())
    }
    async fn release(&mut self) -> anyhow::Result<()> {
        if let Some(gate) = &self.0.release_gate {
            gate.started.notify_one();
            gate.finish.notified().await;
        }
        self.0.releases.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}
struct Capture {
    ping: serde_json::Value,
    ping_requests: AtomicUsize,
    agents: serde_json::Value,
}

async fn fake_server(
    endpoint: String,
    working: Arc<AtomicBool>,
    enabled: Arc<AtomicBool>,
    root: String,
    registry: Arc<AtomicUsize>,
    capture: Option<Arc<Capture>>,
) {
    let listener = peer::listen(&endpoint);
    loop {
        let Ok(mut s) = listener.accept().await else {
            break;
        };
        let (working, enabled, root, registry, capture) = (
            working.clone(),
            enabled.clone(),
            root.clone(),
            registry.clone(),
            capture.clone(),
        );
        tokio::spawn(async move {
            let Some(q) = peer::read::<serde_json::Value>(&mut s).await else {
                return;
            };
            let result = match q["method"].as_str().unwrap() {
                "ping" => match capture {
                    Some(capture) => {
                        capture.ping_requests.fetch_add(1, Ordering::SeqCst);
                        capture.ping.clone()
                    }
                    None => serde_json::json!({"type":"pong","version":"0.9.3"}),
                },
                "plugin.list" => {
                    registry.fetch_add(1, Ordering::SeqCst);
                    serde_json::json!({"type":"plugin_list","plugins":[{"plugin_id":"herdr-idle-inhibitor","plugin_root":root,"enabled":enabled.load(Ordering::SeqCst)}]})
                }
                "agent.list" => {
                    if let Some(capture) = capture {
                        let mut result = capture.agents.clone();
                        if !working.load(Ordering::SeqCst) {
                            for a in result["agents"].as_array_mut().unwrap() {
                                a["agent_status"] = serde_json::json!("done");
                            }
                        }
                        result
                    } else {
                        serde_json::json!({"type":"agent_list","agents":[{"terminal_id":"terminal","agent_status":if working.load(Ordering::SeqCst) {"working"} else {"idle"}}]})
                    }
                }
                _ => panic!("unexpected API"),
            };
            let mut b =
                serde_json::to_vec(&serde_json::json!({"id":q["id"],"result":result})).unwrap();
            b.push(b'\n');
            s.write_all(&b).await.unwrap();
        });
    }
}
async fn wait_status(
    endpoint: &str,
    predicate: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        let outcome = match ipc::query(endpoint, Operation::GetStatus { details: false }).await {
            Ok(reply) if predicate(&reply.status) => return reply.status,
            Ok(reply) => serde_json::json!({"predicate_satisfied":false,"reply":reply}),
            Err(error) => serde_json::json!({"code":error.code,"exit":error.exit}),
        };
        assert!(
            tokio::time::Instant::now() < deadline,
            "status condition timeout after 8 seconds; endpoint={endpoint}; last outcome={outcome}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
#[tokio::test]
async fn same_stamp_save_conflict_loads_on_schedule_through_private_transport() {
    let dir = fixtures::tempdir();
    let paths = Paths {
        config: dir.path().join("config.toml"),
        state: dir.path().join("logs"),
        runtime: dir.path().join("runtime"),
        endpoint: dir
            .path()
            .join("control.sock")
            .to_string_lossy()
            .into_owned(),
    };
    let edit = |delay| {
        let text = format!("release_delay_secs = {delay}\n");
        std::fs::write(&paths.config, &text).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&paths.config)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000))
            .unwrap();
        let meta = std::fs::metadata(&paths.config).unwrap();
        (text, (meta.len(), meta.modified().unwrap()))
    };
    let (_, stamp) = edit(5);

    let fake = Fake::default();
    let task = tokio::spawn(herdr_idle_inhibitor::controller::serve_with(
        paths.clone(),
        Box::new(fake.clone()),
    ));
    wait_status(&paths.endpoint, |s| {
        s["monitor"]["snapshot_seq"].as_u64().unwrap() > 0
    })
    .await;
    let (text, edited_stamp) = edit(7);
    assert_eq!(stamp, edited_stamp);
    let effective = async || {
        ipc::query(&paths.endpoint, Operation::GetStatus { details: true })
            .await
            .unwrap()
            .details
            .unwrap()
            .config
    };
    assert_eq!(effective().await, Config::default());
    let rejected = ipc::query(
        &paths.endpoint,
        Operation::ApplySettings {
            patch: SettingsPatch {
                release_delay_secs: Some(6),
                linux_backend: Some("gnome".into()),
                ..SettingsPatch::default()
            },
        },
    )
    .await
    .unwrap();
    assert_eq!(
        rejected.error.as_ref().map(|issue| issue.code.as_str()),
        Some("control_failed")
    );
    let conflicted = |s: &serde_json::Value| {
        s["diagnostics"]["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue["code"] == "config_write_or_reload_failed")
    };
    assert!(conflicted(&rejected.status));
    assert_eq!(std::fs::read_to_string(&paths.config).unwrap(), text);
    // Do not assume another client can beat the next scheduled poll. Unit
    // tests check the effective settings before that tick with a fixed clock.
    wait_status(&paths.endpoint, |s| !conflicted(s)).await;
    assert_eq!(
        effective().await,
        Config {
            release_delay_secs: 7,
            ..Default::default()
        }
    );
    assert_eq!(std::fs::read_to_string(&paths.config).unwrap(), text);
    assert_eq!(fake.acquires.load(Ordering::SeqCst), 0);
    assert_eq!(fake.releases.load(Ordering::SeqCst), 0);

    task.abort();
    let _ = task.await;
}
#[tokio::test]
async fn real_transport_controller_replay_two_servers_pause_and_read_counters() {
    let dir = fixtures::tempdir();
    let root = dir.path().to_string_lossy().into_owned();
    let endpoint = |n: &str| {
        dir.path()
            .join(format!("{n}.sock"))
            .to_string_lossy()
            .into_owned()
    };
    let a = endpoint("a");
    let b = endpoint("b");
    let discovery = dir.path().join("sessions.json");
    std::fs::write(&discovery,serde_json::json!({"sessions":[{"name":"default","running":true,"socket_path":a},{"name":"named","running":true,"socket_path":b}]}).to_string()).unwrap();
    let bin = dir.path().join(if cfg!(windows) {
        "fake-herdr.exe"
    } else {
        "fake-herdr"
    });
    assert!(
        std::process::Command::new("rustc")
            .args(["tests/support/fake_cli.rs", "-o"])
            .arg(&bin)
            .status()
            .unwrap()
            .success()
    );
    let enabled = Arc::new(AtomicBool::new(true));
    let wa = Arc::new(AtomicBool::new(true));
    let wb = Arc::new(AtomicBool::new(true));
    let registry_a = Arc::new(AtomicUsize::new(0));
    let registry_b = Arc::new(AtomicUsize::new(0));
    let sa = tokio::spawn(fake_server(
        a.clone(),
        wa.clone(),
        enabled.clone(),
        root.clone(),
        registry_a,
        None,
    ));
    let sb = tokio::spawn(fake_server(
        b.clone(),
        wb.clone(),
        enabled.clone(),
        root,
        registry_b.clone(),
        None,
    ));
    let fake = Fake::default();
    let paths = Paths {
        config: dir.path().join("config.toml"),
        state: dir.path().join("logs"),
        runtime: dir.path().join("runtime"),
        endpoint: endpoint("control"),
    };
    let mut config = herdr_idle_inhibitor::runtime::config::Config {
        release_delay_secs: 0,
        ..Default::default()
    };
    config.linux.backend = "hypridle".into();
    std::fs::write(&paths.config, toml::to_string(&config).unwrap()).unwrap();
    let task = tokio::spawn(herdr_idle_inhibitor::controller::serve_with(
        paths.clone(),
        Box::new(fake.clone()),
    ));
    let r = Registration {
        endpoint: a.clone(),
        herdr_bin: bin,
        plugin_root: dir.path().into(),
        env: BTreeMap::from([(
            "HERDR_CONFIG_PATH".into(),
            discovery.to_string_lossy().into_owned(),
        )]),
        desktop: std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default(),
        bus: std::env::var("DBUS_SESSION_BUS_ADDRESS").ok(),
    };
    wait_status(&paths.endpoint, |_| true).await;
    ipc::query(
        &paths.endpoint,
        Operation::RegisterAndRefresh {
            registration: r.clone(),
        },
    )
    .await
    .unwrap();
    wait_status(&paths.endpoint, |v| {
        v["observation"]["working_agents_observed"] == 2
            && v["inhibition"]["resource_owned"] == true
    })
    .await;
    assert_eq!(fake.acquires.load(Ordering::SeqCst), 1);
    // An already-open older popup may still send this retired setting.
    for confirmation in [true, false] {
        // Send raw old-client JSON: the new SettingsPatch serializer omits this key.
        let reply = tokio::time::timeout(Duration::from_secs(2), async {
            let name = peer::name(&paths.endpoint);
            let mut stream = interprocess::local_socket::tokio::Stream::connect(name)
                .await
                .unwrap();
            let request_id = format!("legacy-confirmation-{confirmation}");
            let mut frame = serde_json::to_vec(&serde_json::json!({
                "protocol_version": 1,
                "request_id": request_id,
                "operation": {
                    "type": "ApplySettings",
                    "patch": {"hypridle_integration_confirmed": confirmation}
                }
            }))
            .unwrap();
            frame.push(b'\n');
            stream.write_all(&frame).await.unwrap();
            let reply: ipc::Reply = peer::read(&mut stream).await.unwrap();
            assert_eq!(reply.protocol_version, 1);
            assert_eq!(reply.request_id, request_id);
            reply
        })
        .await
        .unwrap();
        assert!(reply.error.is_none());
        assert_eq!(reply.status["inhibition"]["resource_owned"], true);
        assert_eq!(fake.acquires.load(Ordering::SeqCst), 1);
        assert_eq!(fake.releases.load(Ordering::SeqCst), 0);
        assert!(
            !std::fs::read_to_string(&paths.config)
                .unwrap()
                .contains("hypridle_integration_confirmed")
        );
    }
    let before = ipc::query(&paths.endpoint, Operation::GetStatus { details: false })
        .await
        .unwrap()
        .status;
    for _ in 0..100 {
        ipc::query(&paths.endpoint, Operation::GetStatus { details: false })
            .await
            .unwrap();
    }
    let after = ipc::query(&paths.endpoint, Operation::GetStatus { details: false })
        .await
        .unwrap()
        .status;
    assert_eq!(
        after["diagnostics"]["counters"]["status_reads"]
            .as_u64()
            .unwrap()
            - before["diagnostics"]["counters"]["status_reads"]
                .as_u64()
                .unwrap(),
        101
    );
    for key in [
        "snapshot_hook",
        "snapshot_initial",
        "snapshot_resume",
        "native_acquires",
        "native_releases",
        "hints_received",
    ] {
        assert_eq!(
            before["diagnostics"]["counters"][key], after["diagnostics"]["counters"][key],
            "query changed {key}"
        );
    }
    println!(
        "{}",
        serde_json::json!({"experiment":"read_only_status","reads_before":before["diagnostics"]["counters"]["status_reads"],"reads_after":after["diagnostics"]["counters"]["status_reads"],"counters_before":before["diagnostics"]["counters"],"counters_after":after["diagnostics"]["counters"]})
    );
    wa.store(false, Ordering::SeqCst);
    ipc::query(
        &paths.endpoint,
        Operation::RegisterAndRefresh {
            registration: r.clone(),
        },
    )
    .await
    .unwrap();
    wait_status(&paths.endpoint, |v| {
        v["observation"]["working_agents_observed"] == 1
    })
    .await;
    assert_eq!(fake.releases.load(Ordering::SeqCst), 0);
    // Inject custom-endpoint handoff: discovery reports no standard servers and A exits.
    std::fs::write(&discovery, "{\"sessions\":[]}").unwrap();
    let mut registration_b = r.clone();
    registration_b.endpoint = b.clone();
    ipc::query(
        &paths.endpoint,
        Operation::RegisterAndRefresh {
            registration: registration_b,
        },
    )
    .await
    .unwrap();
    sa.abort();
    wait_status(&paths.endpoint, |v| {
        v["diagnostics"]["counters"]["discovery_attempts"]
            .as_u64()
            .unwrap()
            >= 2
            && registry_b.load(Ordering::SeqCst) > 0
            && v["inhibition"]["resource_owned"] == true
    })
    .await;
    ipc::query(&paths.endpoint, Operation::SetPaused { paused: true })
        .await
        .unwrap();
    let paused = wait_status(&paths.endpoint, |v| {
        v["inhibition"]["resource_owned"] == false
    })
    .await;
    assert_eq!(paused["observation"]["work"], "working");
    assert_eq!(fake.releases.load(Ordering::SeqCst), 1);
    ipc::query(&paths.endpoint, Operation::SetPaused { paused: false })
        .await
        .unwrap();
    wait_status(&paths.endpoint, |v| {
        v["inhibition"]["resource_owned"] == true
    })
    .await;
    assert_eq!(fake.acquires.load(Ordering::SeqCst), 2);
    wb.store(false, Ordering::SeqCst);
    ipc::query(
        &paths.endpoint,
        Operation::RegisterAndRefresh { registration: r },
    )
    .await
    .unwrap();
    wait_status(&paths.endpoint, |v| {
        v["observation"]["working_agents_observed"] == 0
            && v["inhibition"]["resource_owned"] == false
    })
    .await;
    assert_eq!(fake.releases.load(Ordering::SeqCst), 2);
    enabled.store(false, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(8), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    sa.abort();
    sb.abort();
}

#[tokio::test]
async fn minimized_live_capture_replays_through_controller_and_private_status() {
    replay_capture(
        include_str!("fixtures/herdr-0.9.3/ping.json"),
        include_str!("fixtures/herdr-0.9.3/agent-list.json"),
        2,
    )
    .await;
}

#[tokio::test]
async fn newer_herdr_capture_observes_work_and_releases_after_completion() {
    replay_capture(
        include_str!("fixtures/herdr-0.9.5/ping.json"),
        include_str!("fixtures/herdr-0.9.5/agent-list.json"),
        5,
    )
    .await;
}

async fn replay_capture(ping: &str, agents: &str, expected: usize) {
    let result = |text| serde_json::from_str::<serde_json::Value>(text).unwrap()["result"].take();
    let captured = Arc::new(Capture {
        ping: result(ping),
        ping_requests: AtomicUsize::new(0),
        agents: result(agents),
    });
    let version = captured.ping["version"].as_str().unwrap().to_owned();
    let dir = fixtures::tempdir();
    let endpoint = |n: &str| {
        dir.path()
            .join(format!("{n}.sock"))
            .to_string_lossy()
            .into_owned()
    };
    let a = endpoint("capture");
    let discovery = dir.path().join("sessions.json");
    std::fs::write(
        &discovery,
        serde_json::json!({"sessions":[{"name":"redacted","running":true,"socket_path":a}]})
            .to_string(),
    )
    .unwrap();
    let bin = dir.path().join(if cfg!(windows) {
        "fake-herdr.exe"
    } else {
        "fake-herdr"
    });
    assert!(
        std::process::Command::new("rustc")
            .args(["tests/support/fake_cli.rs", "-o"])
            .arg(&bin)
            .status()
            .unwrap()
            .success()
    );
    let working = Arc::new(AtomicBool::new(true));
    let enabled = Arc::new(AtomicBool::new(true));
    let server = tokio::spawn(fake_server(
        a.clone(),
        working.clone(),
        enabled.clone(),
        dir.path().to_string_lossy().into_owned(),
        Default::default(),
        Some(captured.clone()),
    ));
    let fake = Fake::default();
    let paths = Paths {
        config: dir.path().join("config.toml"),
        state: dir.path().join("logs"),
        runtime: dir.path().join("runtime"),
        endpoint: endpoint("control"),
    };
    let mut config = herdr_idle_inhibitor::runtime::config::Config {
        release_delay_secs: 0,
        ..Default::default()
    };
    config.linux.backend = "hypridle".into();
    std::fs::write(&paths.config, toml::to_string(&config).unwrap()).unwrap();
    let owner = tokio::spawn(herdr_idle_inhibitor::controller::serve_with(
        paths.clone(),
        Box::new(fake.clone()),
    ));
    let registration = Registration {
        endpoint: a,
        herdr_bin: bin,
        plugin_root: dir.path().into(),
        env: BTreeMap::from([(
            "HERDR_CONFIG_PATH".into(),
            discovery.to_string_lossy().into_owned(),
        )]),
        desktop: std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default(),
        bus: std::env::var("DBUS_SESSION_BUS_ADDRESS").ok(),
    };
    wait_status(&paths.endpoint, |_| true).await;
    ipc::query(
        &paths.endpoint,
        Operation::RegisterAndRefresh {
            registration: registration.clone(),
        },
    )
    .await
    .unwrap();
    let status = wait_status(&paths.endpoint, |v| {
        v["observation"]["working_agents_observed"] == expected
            && v["inhibition"]["resource_owned"] == true
    })
    .await;
    herdr_idle_inhibitor::status::Status::from_wire(status.clone()).unwrap();
    assert_eq!(status["diagnostics"]["counters"]["snapshot_failed"], 0);
    assert_eq!(fake.acquires.load(Ordering::SeqCst), 1);
    assert!(
        status["diagnostics"]["counters"]["snapshot_valid"]
            .as_u64()
            .unwrap()
            > 0
    );
    // File edits must apply without a control command, a popup or a Herdr event.
    let instance = status["monitor"]["instance_id"].clone();
    config.paused = true;
    config.release_delay_secs = 7;
    std::fs::write(&paths.config, toml::to_string(&config).unwrap()).unwrap();
    let paused = wait_status(&paths.endpoint, |v| {
        v["control"]["paused"] == true && v["inhibition"]["resource_owned"] == false
    })
    .await;
    assert_eq!(paused["monitor"]["instance_id"], instance);
    assert_eq!(fake.acquires.load(Ordering::SeqCst), 1);
    assert_eq!(fake.releases.load(Ordering::SeqCst), 1);
    assert_eq!(paused["observation"]["working_agents_observed"], expected);

    let invalid = "release_delay_secs = 999\n";
    std::fs::write(&paths.config, invalid).unwrap();
    wait_status(&paths.endpoint, |v| {
        v["diagnostics"]["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["code"] == "config_write_or_reload_failed")
    })
    .await;
    let details = ipc::query(&paths.endpoint, Operation::GetStatus { details: true })
        .await
        .unwrap()
        .details
        .unwrap();
    assert_eq!(details.servers.len(), 1);
    assert_eq!(
        details.servers[0].version.as_deref(),
        Some(version.as_str())
    );
    assert!(details.config.paused);
    assert_eq!(details.config.release_delay_secs, 7);
    assert_eq!(std::fs::read_to_string(&paths.config).unwrap(), invalid);
    assert_eq!(fake.acquires.load(Ordering::SeqCst), 1);
    assert_eq!(fake.releases.load(Ordering::SeqCst), 1);

    std::fs::remove_file(&paths.config).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while !paths.config.exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "config was not recreated"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let restored = herdr_idle_inhibitor::runtime::config::Config::parse(
        &std::fs::read_to_string(&paths.config).unwrap(),
    )
    .unwrap();
    assert_eq!(
        restored, config,
        "deletion must not reset Pause or preferences"
    );

    // Editors that save via rename must also be detected.
    config.paused = false;
    config.release_delay_secs = 0;
    let replacement = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
    std::fs::write(replacement.path(), toml::to_string(&config).unwrap()).unwrap();
    replacement.persist(&paths.config).unwrap();
    let resumed = wait_status(&paths.endpoint, |v| {
        v["control"]["paused"] == false && v["inhibition"]["resource_owned"] == true
    })
    .await;
    assert_eq!(resumed["monitor"]["instance_id"], instance);
    assert_eq!(fake.acquires.load(Ordering::SeqCst), 2);
    assert_eq!(fake.releases.load(Ordering::SeqCst), 1);

    // Recorded input above; completion below is an explicitly synthetic mutation.
    working.store(false, Ordering::SeqCst);
    ipc::query(
        &paths.endpoint,
        Operation::RegisterAndRefresh { registration },
    )
    .await
    .unwrap();
    let done = wait_status(&paths.endpoint, |v| {
        v["observation"]["work"] == "none" && v["inhibition"]["resource_owned"] == false
    })
    .await;
    assert_eq!(fake.releases.load(Ordering::SeqCst), 2);
    assert!(
        done["diagnostics"]["counters"]["snapshot_valid"]
            .as_u64()
            .unwrap()
            >= 2
    );
    let ping_requests = captured.ping_requests.load(Ordering::SeqCst);
    assert_eq!(
        ping_requests, 1,
        "polls and hooks need no new version lookup"
    );
    assert_eq!(done["diagnostics"]["counters"]["snapshot_failed"], 0);
    println!(
        "{}",
        serde_json::json!({
            "experiment":"minimized_live_capture", "herdr":version,
            "working_agents_observed":expected, "ping_requests":ping_requests,
            "initial_counters":status["diagnostics"]["counters"],
            "completion_counters":done["diagnostics"]["counters"],
            "native_acquires":fake.acquires.load(Ordering::SeqCst),
            "native_releases":fake.releases.load(Ordering::SeqCst),
        })
    );
    enabled.store(false, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(8), owner)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    server.abort();
}

#[tokio::test]
async fn handoff_preserves_unsaved_pause_and_update_identity_without_rewriting_config() {
    use herdr_idle_inhibitor::runtime::update::Handoff;
    let dir = fixtures::tempdir();
    let paths = Paths {
        config: dir.path().join("config.toml"),
        state: dir.path().join("logs"),
        runtime: dir.path().join("runtime"),
        endpoint: dir
            .path()
            .join("control.sock")
            .to_string_lossy()
            .into_owned(),
    };
    let original = "paused = false\n";
    std::fs::write(&paths.config, original).unwrap();
    let source = dir.path().join("installed");
    std::fs::write(&source, b"installed image").unwrap();
    let rejected = std::collections::BTreeSet::from(["ab".repeat(32)]);
    let boot = Handoff {
        paths: paths.clone(),
        session: ipc::DesktopSession::current(),
        registrations: vec![],
        legacy_endpoints: vec![],
        effective_pause: Some(true),
        source: Some(source.clone()),
        rejected_updates: rejected.clone(),
        deferred_updates: Default::default(),
    };
    let owner = tokio::spawn(herdr_idle_inhibitor::controller::serve_with_handoff(
        boot,
        Box::new(Fake::default()),
    ));
    let status = wait_status(&paths.endpoint, |_| true).await;
    assert_eq!(status["control"]["paused"], true);
    assert_eq!(status["control"]["pause_persisted"], false);

    // The next replacement must inherit live state even if the file still says otherwise.
    let reply = ipc::query(&paths.endpoint, Operation::PrepareUpgrade)
        .await
        .unwrap();
    let info = reply.details.unwrap().runtime.unwrap();
    assert_eq!(info.effective_pause, Some(true));
    assert_eq!(info.source, source);
    assert_eq!(info.rejected_updates, rejected);
    tokio::time::timeout(Duration::from_secs(4), owner)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(std::fs::read_to_string(paths.config).unwrap(), original);
}

/// The handoff transfers registration context, never cached agent observations.
#[tokio::test]
async fn upgrade_releases_before_unlock_and_replays_all_roots_without_changing_settings() {
    use herdr_idle_inhibitor::runtime::update::Handoff;
    let dir = fixtures::tempdir();
    let endpoint = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
    let a = endpoint("upgrade-a.sock");
    let b = endpoint("upgrade-b.sock");
    let discovered = endpoint("upgrade-discovered.sock");
    let bin = dir
        .path()
        .join(if cfg!(windows) { "herdr.exe" } else { "herdr" });
    assert!(
        std::process::Command::new("rustc")
            .args(["tests/support/fake_cli.rs", "-o"])
            .arg(&bin)
            .status()
            .unwrap()
            .success()
    );
    let enabled = Arc::new(AtomicBool::new(true));
    let registry = Arc::new(AtomicUsize::new(0));
    let mut servers = vec![];
    let mut registrations = vec![];
    for (index, address) in [a.clone(), b.clone()].into_iter().enumerate() {
        let root = dir.path().join(format!("root-{index}"));
        std::fs::create_dir(&root).unwrap();
        let discovery = dir.path().join(format!("sessions-{index}.json"));
        let mut sessions =
            vec![serde_json::json!({"name":"default","running":true,"socket_path":address})];
        if index == 0 {
            sessions.push(
                serde_json::json!({"name":"discovered","running":true,"socket_path":discovered}),
            );
        }
        std::fs::write(
            &discovery,
            serde_json::json!({"sessions":sessions}).to_string(),
        )
        .unwrap();
        registrations.push(Registration {
            endpoint: address.clone(),
            herdr_bin: bin.clone(),
            plugin_root: root.clone(),
            env: BTreeMap::from([(
                "HERDR_CONFIG_PATH".into(),
                discovery.to_string_lossy().into_owned(),
            )]),
            desktop: std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default(),
            bus: std::env::var("DBUS_SESSION_BUS_ADDRESS").ok(),
        });
        servers.push(tokio::spawn(fake_server(
            address,
            Arc::new(AtomicBool::new(true)),
            enabled.clone(),
            root.to_string_lossy().into_owned(),
            registry.clone(),
            None,
        )));
    }
    servers.push(tokio::spawn(fake_server(
        discovered.clone(),
        Arc::new(AtomicBool::new(true)),
        enabled.clone(),
        registrations[0].plugin_root.to_string_lossy().into_owned(),
        registry.clone(),
        None,
    )));
    let paths = Paths {
        config: dir.path().join("config.toml"),
        state: dir.path().join("logs"),
        runtime: dir.path().join("runtime"),
        endpoint: endpoint("upgrade-control.sock"),
    };
    let mut config = herdr_idle_inhibitor::runtime::config::Config {
        release_delay_secs: 0,
        ..Default::default()
    };
    config.linux.backend = "hypridle".into();
    std::fs::write(&paths.config, toml::to_string(&config).unwrap()).unwrap();
    let original = std::fs::read(&paths.config).unwrap();
    let fake = Fake::default();
    let gate = Arc::new(ReleaseGate::default());
    let old = tokio::spawn(herdr_idle_inhibitor::controller::serve_with(
        paths.clone(),
        Box::new(Fake {
            release_gate: Some(gate.clone()),
            ..fake.clone()
        }),
    ));
    wait_status(&paths.endpoint, |_| true).await;
    for registration in registrations.clone() {
        ipc::query(
            &paths.endpoint,
            Operation::RegisterAndRefresh { registration },
        )
        .await
        .unwrap();
    }
    let before = wait_status(&paths.endpoint, |v| {
        v["observation"]["working_agents_observed"] == 3
            && v["inhibition"]["resource_owned"] == true
    })
    .await;
    assert_eq!(fake.acquires.load(Ordering::SeqCst), 1);
    // Discovery for the non-installing root is no longer available, but its
    // previously discovered socket still responds and needs a fresh snapshot.
    std::fs::remove_file(&registrations[0].env["HERDR_CONFIG_PATH"]).unwrap();
    // A replacement must not be able to claim ownership while the previous
    // native request is still being released, regardless of reply timing.
    let check_ownership = async {
        tokio::time::timeout(Duration::from_secs(4), gate.started.notified())
            .await
            .expect("native release did not start");
        assert!(
            herdr_idle_inhibitor::runtime::singleton::Owner::claim(paths.clone())
                .unwrap()
                .is_none(),
            "another monitor claimed ownership during native release"
        );
        gate.finish.notify_one();
    };
    let (reply, ()) = tokio::join!(
        ipc::query(&paths.endpoint, Operation::PrepareUpgrade),
        check_ownership
    );
    let info = reply.unwrap().details.unwrap().runtime.unwrap();
    assert_eq!(info.registrations.len(), 3);
    assert!(info.registrations.iter().any(|r| r.endpoint == discovered));
    tokio::time::timeout(Duration::from_secs(4), old)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        fake.releases.load(Ordering::SeqCst),
        1,
        "release must precede singleton availability"
    );
    let owner = herdr_idle_inhibitor::runtime::singleton::Owner::claim(paths.clone())
        .unwrap()
        .unwrap();
    drop(owner);
    assert_eq!(std::fs::read(&paths.config).unwrap(), original);
    let boot = Handoff {
        paths: paths.clone(),
        session: info.session,
        registrations: info.registrations,
        legacy_endpoints: vec![],
        effective_pause: None,
        source: None,
        rejected_updates: Default::default(),
        deferred_updates: info.deferred_updates,
    };
    let new = tokio::spawn(herdr_idle_inhibitor::controller::serve_with_handoff(
        boot,
        Box::new(fake.clone()),
    ));
    let after = wait_status(&paths.endpoint, |v| {
        v["observation"]["working_agents_observed"] == 3
            && v["inhibition"]["resource_owned"] == true
    })
    .await;
    assert_ne!(
        before["monitor"]["instance_id"],
        after["monitor"]["instance_id"]
    );
    assert_eq!(
        after["diagnostics"]["counters"]["snapshot_valid"], 3,
        "new owner must issue real snapshots, not reuse old observations"
    );
    assert_eq!(fake.acquires.load(Ordering::SeqCst), 2);
    assert_eq!(fake.releases.load(Ordering::SeqCst), 1);
    assert_eq!(std::fs::read(&paths.config).unwrap(), original);
    ipc::query(&paths.endpoint, Operation::PrepareUpgrade)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(4), new)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(fake.releases.load(Ordering::SeqCst), 2);
    for server in servers {
        server.abort();
    }
}
