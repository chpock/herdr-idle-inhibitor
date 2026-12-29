use super::*;
use herdr_idle_inhibitor::controller::serve_with;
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
    let mut owner = tokio::spawn(serve_with(paths.clone(), Box::new(fake.clone())));
    wait_status(&paths.endpoint, |_| true).await;
    register(
        &paths,
        Registration {
            socket_id: None,
            endpoint,
            herdr_bin: std::env::current_exe().unwrap(),
            plugin_root: dir.path().into(),
            env: Default::default(),
            desktop: std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default(),
            bus: std::env::var("DBUS_SESSION_BUS_ADDRESS").ok(),
        },
    )
    .await;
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
    owner.abort();
    let _ = owner.await;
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
            socket_id: None,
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
    let owner = tokio::spawn(serve_with(paths.clone(), Box::new(fake.clone())));
    wait_status(&paths.endpoint, |_| true).await;
    for r in registrations {
        register(&paths, r).await;
    }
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
    let details = ipc::query(&paths.endpoint, Operation::GetStatus { details: true })
        .await
        .unwrap()
        .details
        .unwrap();
    assert!(
        details
            .servers
            .iter()
            .any(|row| row.endpoint == active && row.current)
    );
    owner.abort();
    let _ = owner.await;
    survivor.abort();
}

#[tokio::test]
async fn linked_update_keeps_singleton_until_native_release_finishes() {
    use herdr_idle_inhibitor::runtime::{cache, singleton::Owner};

    let dir = fixtures::tempdir();
    let root = dir.path();
    let paths = Paths {
        config: root.join("config.toml"),
        state: root.join("state"),
        runtime: root.join("runtime"),
        endpoint: root.join("control.sock").to_string_lossy().into_owned(),
    };
    std::fs::write(&paths.config, "[linux]\nbackend='hypridle'\n").unwrap();
    let cli = root.join(format!("herdr{}", std::env::consts::EXE_SUFFIX));
    assert!(
        std::process::Command::new("rustc")
            .args(["tests/support/fake_cli.rs", "-o"])
            .arg(&cli)
            .status()
            .unwrap()
            .success()
    );
    let endpoint = root.join("active.sock").to_string_lossy().into_owned();
    let sessions = root.join("sessions.json");
    std::fs::write(
        &sessions,
        json!({"sessions":[{"name":"live","running":true,"socket_path":endpoint}]}).to_string(),
    )
    .unwrap();
    let listing = json!({"type":"plugin_list","plugins":[{
        "plugin_id":"herdr-idle-inhibitor", "enabled":true,"plugin_root":root
    }]});
    std::fs::write(
        sessions.with_extension("json.plugins"),
        json!({"result":listing}).to_string(),
    )
    .unwrap();
    let listener = peer::listen(&endpoint);
    let gate = Arc::new(ReleaseGate::default());
    let fake = Fake {
        release_gate: Some(gate.clone()),
        ..Fake::default()
    };
    let releases = fake.releases.clone();
    let next = paths.clone();
    let dispatch = tokio::spawn(async move {
        loop {
            let mut stream = listener.accept().await.unwrap();
            let q: Value = peer::read(&mut stream).await.unwrap();
            let result = match q["method"].as_str().unwrap() {
                "ping" => json!({"type":"pong","version":"0.9.5"}),
                "agent.list" => {
                    json!({"type":"agent_list","agents":[{"terminal_id":"t","agent_status":"working"}]})
                }
                "plugin.list" => listing.clone(),
                "plugin.action.invoke" => {
                    assert_eq!(q["params"]["action_id"], "start");
                    assert_eq!(releases.load(Ordering::SeqCst), 1);
                    return Owner::claim(next)
                        .unwrap()
                        .expect("owner still held at Start");
                }
                method => panic!("unexpected method: {method}"),
            };
            let reply = json!({"id":q["id"],"result":result});
            stream
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
        }
    });
    let monitor = tokio::spawn(serve_with(paths.clone(), Box::new(fake.clone())));
    wait_status(&paths.endpoint, |_| true).await;
    register(
        &paths,
        Registration {
            socket_id: None,
            endpoint,
            herdr_bin: cli,
            plugin_root: root.into(),
            env: BTreeMap::from([(
                "HERDR_CONFIG_PATH".into(),
                sessions.to_string_lossy().into_owned(),
            )]),
            desktop: std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default(),
            bus: std::env::var("DBUS_SESSION_BUS_ADDRESS").ok(),
        },
    )
    .await;
    wait_status(&paths.endpoint, |v| {
        v["inhibition"]["resource_owned"] == true
    })
    .await;

    // Publish only after acquisition so the update must retire a live request.
    let installed = cache::installed(root);
    std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
    let staged = root.join(cache::FILENAME);
    std::fs::copy(env!("CARGO_BIN_EXE_herdr-idle-inhibitor"), &staged).unwrap();
    std::fs::rename(staged, installed).unwrap();
    tokio::time::timeout(Duration::from_secs(20), gate.started.notified())
        .await
        .unwrap();
    assert_eq!(fake.releases.load(Ordering::SeqCst), 0);
    assert!(
        Owner::claim(paths).unwrap().is_none(),
        "second owner during release"
    );
    gate.finish.notify_one();
    let _successor = tokio::time::timeout(Duration::from_secs(5), dispatch)
        .await
        .unwrap()
        .unwrap();
    // We only claim ownership. Successor readiness belongs to process tests.
    monitor.abort();
    let _ = monitor.await;
}

async fn register(paths: &Paths, registration: Registration) {
    let reply = ipc::query(
        &paths.endpoint,
        Operation::RegisterAndRefresh { registration },
    )
    .await
    .unwrap();
    assert!(reply.error.is_none(), "{:?}", reply.error);
}
