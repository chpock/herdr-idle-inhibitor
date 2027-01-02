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
    owner: &mut tokio::task::JoinHandle<anyhow::Result<()>>,
    endpoint: &str,
    predicate: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    let mut outcome = serde_json::Value::Null;
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            outcome = match ipc::query(endpoint, Operation::GetStatus { details: false }).await {
                Ok(reply) if predicate(&reply.status) => return reply.status,
                Ok(reply) => serde_json::json!({"predicate_satisfied":false,"reply":reply}),
                Err(error) => serde_json::json!({"code":error.code,"exit":error.exit}),
            };
            // Status is a one-shot query. Watch for early controller exit
            // between probes rather than flooding its IPC queue with reads.
            if let Ok(exit) = tokio::time::timeout(Duration::from_millis(20), &mut *owner).await {
                panic!("monitor exited while awaiting status: {exit:?}; endpoint={endpoint}; last outcome={outcome}");
            }
        }
    }).await.unwrap_or_else(|_| panic!(
        "status condition timeout after 8 seconds; endpoint={endpoint}; last outcome={outcome}"
    ))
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
    let mut task = tokio::spawn(herdr_idle_inhibitor::controller::serve_with(
        paths.clone(),
        Box::new(fake.clone()),
    ));
    wait_status(&mut task, &paths.endpoint, |s| {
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
    wait_status(&mut task, &paths.endpoint, |s| !conflicted(s)).await;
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
    let mut task = tokio::spawn(herdr_idle_inhibitor::controller::serve_with(
        paths.clone(),
        Box::new(fake.clone()),
    ));
    let r = Registration {
        socket_id: None,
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
    wait_status(&mut task, &paths.endpoint, |_| true).await;
    ipc::query(
        &paths.endpoint,
        Operation::RegisterAndRefresh {
            registration: r.clone(),
        },
    )
    .await
    .unwrap();
    wait_status(&mut task, &paths.endpoint, |v| {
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
    wait_status(&mut task, &paths.endpoint, |v| {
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
    wait_status(&mut task, &paths.endpoint, |v| {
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
    let paused = wait_status(&mut task, &paths.endpoint, |v| {
        v["inhibition"]["resource_owned"] == false
    })
    .await;
    assert_eq!(paused["observation"]["work"], "working");
    assert_eq!(fake.releases.load(Ordering::SeqCst), 1);
    ipc::query(&paths.endpoint, Operation::SetPaused { paused: false })
        .await
        .unwrap();
    wait_status(&mut task, &paths.endpoint, |v| {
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
    wait_status(&mut task, &paths.endpoint, |v| {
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
    let mut sample = result(agents);
    for row in sample["agents"].as_array_mut().unwrap() {
        row["terminal_title_stripped"] = "Private task".into();
        row["cwd"] = "/private/location/backend".into();
    }
    let captured = Arc::new(Capture {
        ping: result(ping),
        ping_requests: AtomicUsize::new(0),
        agents: sample,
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
    let mut owner = tokio::spawn(herdr_idle_inhibitor::controller::serve_with(
        paths.clone(),
        Box::new(fake.clone()),
    ));
    let registration = Registration {
        socket_id: None,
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
    wait_status(&mut owner, &paths.endpoint, |_| true).await;
    ipc::query(
        &paths.endpoint,
        Operation::RegisterAndRefresh {
            registration: registration.clone(),
        },
    )
    .await
    .unwrap();
    let status = wait_status(&mut owner, &paths.endpoint, |v| {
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
    let paused = wait_status(&mut owner, &paths.endpoint, |v| {
        v["control"]["paused"] == true && v["inhibition"]["resource_owned"] == false
    })
    .await;
    assert_eq!(paused["monitor"]["instance_id"], instance);
    assert_eq!(fake.acquires.load(Ordering::SeqCst), 1);
    assert_eq!(fake.releases.load(Ordering::SeqCst), 1);
    assert_eq!(paused["observation"]["working_agents_observed"], expected);
    let cards = ipc::query(&paths.endpoint, Operation::GetAgents)
        .await
        .unwrap();
    assert_eq!(
        cards.status["observation"]["working_agents_observed"],
        expected
    );
    assert!(!cards.status.to_string().contains("Private task"));
    let rows = cards.details.unwrap().agents.unwrap();
    assert_eq!(rows.len(), expected);
    for row in rows {
        assert_eq!(row.labels.title, "Private task");
        assert_eq!(row.labels.directory, "backend");
        assert_eq!(row.session, "redacted");
    }

    let invalid = "release_delay_secs = 999\n";
    std::fs::write(&paths.config, invalid).unwrap();
    wait_status(&mut owner, &paths.endpoint, |v| {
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
    assert!(details.agents.is_none());
    assert!(
        !serde_json::to_string(&details)
            .unwrap()
            .contains("Private task")
    );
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
    // Re-creation must clear the live parse error as well as restoring the file.
    wait_status(&mut owner, &paths.endpoint, |s| {
        paths.config.is_file()
            && s["diagnostics"]["issues"]
                .as_array()
                .unwrap()
                .iter()
                .all(|i| i["code"] != "config_write_or_reload_failed")
    })
    .await;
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
    let resumed = wait_status(&mut owner, &paths.endpoint, |v| {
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
    let done = wait_status(&mut owner, &paths.endpoint, |v| {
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
