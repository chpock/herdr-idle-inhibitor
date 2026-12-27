use super::*;
use herdr_idle_inhibitor::{controller::serve_with_handoff, runtime::update::Handoff};
use serde_json::{Value, json};

#[tokio::test]
async fn a_single_lost_plugin_reply_recovers_without_a_second_start() {
    let dir = fixtures::tempdir();
    let path = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
    let paths = Paths {
        config: dir.path().join("config.toml"),
        state: dir.path().join("state"),
        runtime: dir.path().join("runtime"),
        endpoint: path("control.sock"),
    };
    std::fs::write(&paths.config, "[linux]\nbackend='hypridle'\n").unwrap();
    let endpoint = path("active.sock");
    let root = path("");
    let listener = peer::listen(&endpoint);
    let checks = Arc::new(AtomicUsize::new(0));
    let requests = checks.clone();
    let server = tokio::spawn(async move {
        let agents: Value =
            serde_json::from_str(include_str!("../fixtures/herdr-0.9.5/agent-list.json")).unwrap();
        loop {
            let mut stream = listener.accept().await.unwrap();
            let req: Value = peer::read(&mut stream).await.unwrap();
            let result = match req["method"].as_str().unwrap() {
                "agent.list" => agents["result"].clone(),
                "ping" => json!({"type":"pong","version":"0.9.5"}),
                "plugin.list" => {
                    if requests.fetch_add(1, Ordering::SeqCst) == 0 {
                        continue; // Close just the first enabled-state request without replying.
                    }
                    json!({"type":"plugin_list","plugins":[{
                        "plugin_id":"herdr-idle-inhibitor","enabled":true,"plugin_root":root
                    }]})
                }
                method => panic!("unexpected method: {method}"),
            };
            let frame = json!({"id":req["id"], "result":result});
            stream
                .write_all(format!("{frame}\n").as_bytes())
                .await
                .unwrap();
        }
    });
    let fake = Fake::default();
    let mut owner = tokio::spawn(serve_with_handoff(
        Handoff {
            paths: paths.clone(),
            session: ipc::DesktopSession::current(),
            registrations: vec![],
            legacy_endpoints: vec![endpoint],
            effective_pause: None,
            source: None,
            rejected_updates: Default::default(),
            deferred_updates: Default::default(),
        },
        Box::new(fake.clone()),
    ));
    let unavailable = |s: &Value| {
        s["diagnostics"]["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["code"] == "plugin_list_unavailable")
    };
    let first = wait_status(&paths.endpoint, |s| {
        unavailable(s) && s["observation"]["working_agents_observed"] == 5
    })
    .await;
    assert_eq!(first["inhibition"]["desired"], false);
    assert_eq!(fake.acquires.load(Ordering::SeqCst), 0);
    let after = tokio::select! {
        result = &mut owner => panic!("monitor exited after {} plugin checks: {result:?}", checks.load(Ordering::SeqCst)),
        status = wait_status(&paths.endpoint, |s| s["inhibition"]["resource_owned"] == true) => status,
    };
    assert_eq!(
        first["monitor"]["instance_id"],
        after["monitor"]["instance_id"]
    );
    assert_eq!(checks.load(Ordering::SeqCst), 2);
    assert_eq!(after["diagnostics"]["counters"]["discovery_attempts"], 1);
    assert!(!unavailable(&after));
    assert_eq!(fake.acquires.load(Ordering::SeqCst), 1);
    assert!(
        ipc::query(&paths.endpoint, Operation::PrepareUpgrade)
            .await
            .unwrap()
            .error
            .is_none()
    );
    tokio::time::timeout(Duration::from_secs(4), owner)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(fake.releases.load(Ordering::SeqCst), 1);
    assert!(!server.is_finished());
    server.abort();
}

#[tokio::test]
async fn discovered_survivor_can_verify_the_installation_after_eight_registrations_depart() {
    let dir = fixtures::tempdir();
    let path = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
    let paths = Paths {
        config: dir.path().join("config.toml"),
        state: dir.path().join("state"),
        runtime: dir.path().join("runtime"),
        endpoint: path("control.sock"),
    };
    let cli = dir
        .path()
        .join(format!("herdr{}", std::env::consts::EXE_SUFFIX));
    assert!(
        std::process::Command::new("rustc")
            .args(["tests/support/fake_cli.rs", "-o"])
            .arg(&cli)
            .status()
            .unwrap()
            .success()
    );
    let active = path("active.sock");
    let sessions = path("sessions.json");
    std::fs::write(
        &sessions,
        json!({"sessions":[{"name":"live", "running":true, "socket_path":active}]}).to_string(),
    )
    .unwrap();
    let enabled = Arc::new(AtomicBool::new(true));
    let mut old = vec![];
    let mut registrations = vec![];
    let initial_checks = Arc::new(AtomicUsize::new(0));
    for n in 0..8 {
        let endpoint = path(&format!("old{n}.sock"));
        old.push(tokio::spawn(fake_server(
            endpoint.clone(),
            Default::default(),
            enabled.clone(),
            path(""),
            initial_checks.clone(),
            None,
        )));
        registrations.push(Registration {
            endpoint,
            herdr_bin: cli.clone(),
            plugin_root: dir.path().into(),
            env: BTreeMap::from([("HERDR_CONFIG_PATH".into(), sessions.clone())]),
            desktop: std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default(),
            bus: std::env::var("DBUS_SESSION_BUS_ADDRESS").ok(),
        });
    }
    let checks = Arc::new(AtomicUsize::new(0));
    let survivor = tokio::spawn(fake_server(
        active.clone(),
        Arc::new(AtomicBool::new(true)),
        enabled,
        path(""),
        checks.clone(),
        None,
    ));
    std::fs::write(&paths.config, "[linux]\nbackend='hypridle'\n").unwrap();
    let fake = Fake::default();
    let owner = tokio::spawn(serve_with_handoff(
        Handoff {
            paths: paths.clone(),
            session: ipc::DesktopSession::current(),
            registrations,
            legacy_endpoints: vec![],
            effective_pause: None,
            source: None,
            rejected_updates: Default::default(),
            deferred_updates: Default::default(),
        },
        Box::new(fake.clone()),
    ));
    let before = wait_status(&paths.endpoint, |s| {
        s["observation"]["servers_current"] == 9 && s["inhibition"]["resource_owned"] == true
    })
    .await;
    assert_eq!(initial_checks.load(Ordering::SeqCst), 1);
    for server in old {
        server.abort();
        let _ = server.await;
    }
    let after = wait_status(&paths.endpoint, |s| {
        checks.load(Ordering::SeqCst) > 0
            && s["observation"]["servers_current"] == 1
            && s["observation"]["work"] == "working"
            && !s["diagnostics"]["issues"]
                .as_array()
                .unwrap()
                .iter()
                .any(|i| i["code"] == "plugin_list_unavailable")
    })
    .await;
    assert_eq!(
        before["monitor"]["instance_id"],
        after["monitor"]["instance_id"]
    );
    assert_eq!(fake.releases.load(Ordering::SeqCst), 0);
    let info = ipc::query(&paths.endpoint, Operation::PrepareUpgrade)
        .await
        .unwrap()
        .details
        .unwrap()
        .runtime
        .unwrap();
    assert_eq!(info.registrations.len(), 9);
    assert!(info.registrations.iter().any(|r| r.endpoint == active));
    tokio::time::timeout(Duration::from_secs(4), owner)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    survivor.abort();
}

#[tokio::test]
async fn removed_config_only_peer_cannot_supply_work_or_be_exported() {
    let dir = fixtures::tempdir();
    let path = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
    let paths = Paths {
        config: dir.path().join("config.toml"),
        state: dir.path().join("state"),
        runtime: dir.path().join("runtime"),
        endpoint: path("control.sock"),
    };
    let active = path("registered.sock");
    let extra = path("extra.sock");
    let listener = peer::listen(&extra);
    let requests = Arc::new(AtomicUsize::new(0));
    let reads = requests.clone();
    let extra_peer = tokio::spawn(async move {
        let agents: Value =
            serde_json::from_str(include_str!("../fixtures/herdr-0.9.5/agent-list.json")).unwrap();
        loop {
            let mut stream = listener.accept().await.unwrap();
            let req: Value = peer::read(&mut stream).await.unwrap();
            let result = match req["method"].as_str().unwrap() {
                "agent.list" => {
                    reads.fetch_add(1, Ordering::SeqCst);
                    agents["result"].clone()
                }
                "ping" => json!({"type":"pong","version":"0.9.5"}),
                _ => panic!("configuration alone cannot verify an installation"),
            };
            let reply = json!({"id":req["id"], "result":result});
            let _ = stream.write_all(format!("{reply}\n").as_bytes()).await;
        }
    });
    let registered = tokio::spawn(fake_server(
        active.clone(),
        Default::default(),
        Arc::new(AtomicBool::new(true)),
        path(""),
        Default::default(),
        None,
    ));
    let mut config = herdr_idle_inhibitor::runtime::config::Config {
        additional_endpoints: vec![extra],
        ..Default::default()
    };
    config.linux.backend = "hypridle".into();
    std::fs::write(&paths.config, toml::to_string(&config).unwrap()).unwrap();
    let fake = Fake::default();
    let owner = tokio::spawn(serve_with_handoff(
        Handoff {
            paths: paths.clone(),
            session: ipc::DesktopSession::current(),
            registrations: vec![],
            legacy_endpoints: vec![active.clone()],
            effective_pause: None,
            source: None,
            rejected_updates: Default::default(),
            deferred_updates: Default::default(),
        },
        Box::new(fake.clone()),
    ));
    wait_status(&paths.endpoint, |s| {
        s["observation"]["working_agents_observed"] == 5
            && s["inhibition"]["resource_owned"] == true
    })
    .await;
    config.additional_endpoints.clear();
    std::fs::write(&paths.config, toml::to_string(&config).unwrap()).unwrap();
    let after = wait_status(&paths.endpoint, |s| {
        s["observation"]["servers_tracked"] == 1 && s["inhibition"]["resource_owned"] == false
    })
    .await;
    assert_eq!(after["observation"]["work"], "none");
    assert_eq!(after["inhibition"]["release_in_ms"], Value::Null);
    let count = requests.load(Ordering::SeqCst);
    let valid = after["diagnostics"]["counters"]["snapshot_valid"]
        .as_u64()
        .unwrap();
    wait_status(&paths.endpoint, |s| {
        s["diagnostics"]["counters"]["snapshot_valid"]
            .as_u64()
            .unwrap()
            >= valid + 2
    })
    .await;
    assert_eq!(requests.load(Ordering::SeqCst), count);
    assert_eq!(fake.acquires.load(Ordering::SeqCst), 1);
    assert_eq!(fake.releases.load(Ordering::SeqCst), 1);
    let details = ipc::query(&paths.endpoint, Operation::PrepareUpgrade)
        .await
        .unwrap()
        .details
        .unwrap();
    assert!(details.config.additional_endpoints.is_empty());
    assert_eq!(details.servers.len(), 1);
    assert_eq!(details.servers[0].endpoint, active);
    let info = details.runtime.unwrap();
    assert!(info.registrations.is_empty());
    assert_eq!(info.legacy_endpoints, [active]);
    tokio::time::timeout(Duration::from_secs(4), owner)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    registered.abort();
    assert!(
        !extra_peer.is_finished(),
        "extra peer rejected an unexpected request"
    );
    extra_peer.abort();
}
