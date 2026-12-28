use super::*;
fn controller(dir: &std::path::Path) -> Controller {
    let paths = Paths {
        config: dir.join("config.toml"),
        state: dir.join("logs"),
        runtime: dir.join("runtime"),
        endpoint: dir.join("control.sock").to_string_lossy().into_owned(),
    };
    let mut c = Controller::new(initial_handoff(paths)).unwrap();
    c.started = 0;
    c.last_tick = 0;
    c.last_useful = 0;
    c.revalidation_until = 0;
    c
}
fn registration(dir: &std::path::Path, n: &str) -> Registration {
    Registration {
        endpoint: dir.join(n).to_string_lossy().into_owned(),
        herdr_bin: std::env::current_exe().unwrap(),
        plugin_root: dir.into(),
        env: Default::default(),
        desktop: std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default(),
        bus: std::env::var("DBUS_SESSION_BUS_ADDRESS").ok(),
    }
}
#[test]
fn cancelled_upgrade_keeps_the_owner_available_for_a_retry() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    c.register(registration(dir.path(), "peer"), 0).unwrap();
    let (native, _commands) = mpsc::channel(4);
    let prepare = |reply| Incoming {
        request: ipc::Request {
            protocol_version: 1,
            request_id: "retire".into(),
            operation: Operation::PrepareUpgrade,
        },
        reply,
    };

    // Expiry of the connection deadline drops the receiver even if the
    // request is still waiting in the controller's inbox.
    let (reply, expired) = tokio::sync::oneshot::channel();
    drop(expired);
    c.control(prepare(reply), 10, &native);
    assert!(c.upgrade_write.is_none());

    let (reply, mut live) = tokio::sync::oneshot::channel();
    c.control(prepare(reply), 11, &native);
    let outgoing = live.try_recv().unwrap();
    assert!(outgoing.reply.error.is_none());
    let runtime = outgoing.reply.details.unwrap().runtime.unwrap();
    assert_eq!(runtime.registrations.len(), 1);
    outgoing.written.unwrap().send(()).unwrap();
    c.upgrade_write.take().unwrap().try_recv().unwrap();
}

#[test]
fn retirement_refuses_a_final_snapshot_over_the_resume_limit() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let (native, _commands) = mpsc::channel(4);
    let prepare = |c: &mut Controller| {
        let (reply, mut rx) = tokio::sync::oneshot::channel();
        c.control(
            Incoming {
                request: ipc::Request {
                    protocol_version: 1,
                    request_id: "final".into(),
                    operation: Operation::PrepareUpgrade,
                },
                reply,
            },
            10,
            &native,
        );
        rx.try_recv().unwrap().reply
    };
    // The preparatory query succeeded. A hook can still add a registration
    // before the controller handles the request that actually stops it.
    for n in 0..=1024 {
        c.register(registration(dir.path(), &format!("peer-{n}")), 0)
            .unwrap();
    }
    assert!(prepare(&mut c).error.is_some());
    assert!(c.upgrade_write.is_none());
    assert_eq!(c.runtime_info().registrations.len(), 1025);
}

#[cfg(target_os = "linux")]
#[test]
fn idle_desktop_selection_reports_only_current_setup_and_native_problems() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    c.desktop = "unknown".into();
    let (native, mut commands) = mpsc::channel(8);
    let choose = |c: &mut Controller, backend: &str| {
        let (reply, mut rx) = tokio::sync::oneshot::channel();
        c.control(
            Incoming {
                request: ipc::Request {
                    protocol_version: 1,
                    request_id: "choose".into(),
                    operation: Operation::ApplySettings {
                        patch: ipc::SettingsPatch {
                            linux_backend: Some(backend.into()),
                            ..Default::default()
                        },
                    },
                },
                reply,
            },
            1,
            &native,
        );
        rx.try_recv().unwrap().reply
    };
    c.evaluate(0, &native);
    let selection = c.status(0).inhibition.last_error.unwrap();
    assert_eq!(selection.code, "unsupported_profile");
    let rejected = choose(&mut c, "unsupported");
    assert!(rejected.error.is_some());
    assert_eq!(
        rejected.status["inhibition"]["last_error"]["message"],
        selection.message
    );
    let acknowledged = choose(&mut c, "hypridle");
    assert!(acknowledged.error.is_none());
    assert!(acknowledged.status["inhibition"]["last_error"].is_null());
    assert!(
        !acknowledged.status["diagnostics"]["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["code"] == selection.code)
    );
    c.evaluate(2000, &native);
    assert!(c.status(2000).inhibition.last_error.is_none());
    let probe = Issue::new(
        "unsupported_profile",
        "The selected profile/version could not be qualified",
    );
    c.result(
        ResultEvent::Native {
            generation: c.native_generation,
            owned: false,
            state: "failed".into(),
            failed: true,
            acquired: false,
            released: false,
            lost: false,
            issue: Some(probe.clone()),
        },
        2001,
    );
    let old_generation = c.native_generation;
    for (now, method) in [(2100, "auto"), (4100, "hypridle")] {
        std::fs::write(&c.paths.config, format!("[linux]\nbackend = '{method}'\n")).unwrap();
        assert!(c.config.poll(now).unwrap());
        c.evaluate(now, &native);
        let s = c.status(now);
        let issues = s.diagnostics.unwrap().issues;
        assert!(issues.iter().any(|i| i.message == probe.message));
        assert_eq!(
            issues.iter().any(|i| i.message == selection.message),
            method == "auto"
        );
        let expected = if method == "auto" { &selection } else { &probe };
        assert_eq!(s.inhibition.last_error.unwrap().message, expected.message);
    }
    c.result(
        ResultEvent::Native {
            generation: old_generation,
            owned: false,
            state: "none".into(),
            failed: false,
            acquired: false,
            released: false,
            lost: false,
            issue: None,
        },
        4200,
    );
    assert_eq!(
        c.status(4200).inhibition.last_error.unwrap().message,
        probe.message
    );
    c.conflict = true;
    c.evaluate(4300, &native);
    let s = c.status(4300);
    assert_eq!(
        s.inhibition.last_error.unwrap().code,
        "desktop_context_conflict"
    );
    assert!(
        s.diagnostics
            .unwrap()
            .issues
            .iter()
            .any(|i| i.message == probe.message)
    );
    assert!(matches!(
        commands.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert_eq!(c.counters.native_acquires, 0);
    assert_eq!(c.counters.native_releases, 0);
}

#[tokio::test]
async fn relink_before_the_first_binary_sample_is_not_an_unchanged_baseline() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let old = crate::runtime::cache::installed(dir.path());
    let root = dir.path().join("replacement");
    let new = crate::runtime::cache::installed(&root);
    std::fs::create_dir_all(old.parent().unwrap()).unwrap();
    std::fs::create_dir_all(new.parent().unwrap()).unwrap();
    std::fs::write(&old, b"old code").unwrap();
    std::fs::write(&new, b"new code").unwrap();
    c.source_tracker = Some(SourceTracker::new(
        crate::runtime::cache::fingerprint(&old).unwrap(),
        old,
    ));
    let r = registration(dir.path(), "a.sock");
    let key = r.root_key();
    c.register(r, 0).unwrap();
    c.result(
        ResultEvent::Root {
            key,
            generation: 0,
            discovery: Ok(vec![]),
            source_change: Some((root, false)),
            eligibility: Ok(true),
        },
        1,
    );
    let (tx, mut rx) = mpsc::channel(8);
    c.update_due = 0;
    c.check_update(6000, &tx);
    let result = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .unwrap()
        .unwrap();
    let ResultEvent::Update { candidate, .. } = result else {
        panic!("missing update result")
    };
    assert!(
        candidate.is_some(),
        "relink before initial scan must replace loaded code"
    );
}
#[test]
fn handoff_preserves_discovered_endpoints_even_when_they_were_never_registered() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let r = registration(dir.path(), "registered.sock");
    let key = r.root_key();
    let discovered = dir
        .path()
        .join("discovered.sock")
        .to_string_lossy()
        .into_owned();
    c.register(r.clone(), 0).unwrap();
    c.roots.get_mut(&key).unwrap().endpoints =
        BTreeSet::from([r.endpoint.clone(), discovered.clone()]);
    let info = c.runtime_info();
    assert_eq!(
        info.registrations.len(),
        2,
        "handoff must deduplicate the known endpoint union"
    );
    assert!(
        info.registrations
            .iter()
            .any(|v| v.endpoint == discovered && v.root_key() == key)
    );
}
#[tokio::test]
async fn startup_and_auto_reload_errors_never_publish_config_paths_or_source_lines() {
    let dir = fixtures::tempdir();
    let path = dir.path().join("config.toml");
    let secret = "/home/alice/private-agent.sock";
    std::fs::write(
        &path,
        format!("additional_endpoints = ['{secret}'] trailing\n"),
    )
    .unwrap();
    let mut c = controller(dir.path());
    let startup = serde_json::to_string(&c.status(0)).unwrap();
    assert!(
        !startup.contains(secret),
        "startup leaked file contents: {startup}"
    );
    assert!(
        startup.contains("line 1"),
        "safe error location missing: {startup}"
    );
    std::fs::write(&path, "release_delay_secs = 7\n").unwrap();
    c.config.poll(0).unwrap();
    assert!(c.config.effective().valid);
    for (index, text) in [
        format!("additional_endpoints = ['{secret}'] trailing\n"),
        format!("release_delay_secs = '{secret}'\n"),
        format!("'{secret}' = true\n"),
    ]
    .iter()
    .enumerate()
    {
        std::fs::write(&path, text).unwrap();
        assert!(c.config.poll((index as u64 + 1) * 2000).is_err());
        let status = serde_json::to_string(&c.status(1)).unwrap();
        assert!(
            !status.contains(secret),
            "reload leaked file contents: {status}"
        );
        assert!(
            !status.contains("additional_endpoints ="),
            "raw TOML leaked: {status}"
        );
        assert!(
            status.contains("line 1"),
            "safe error location missing: {status}"
        );
        crate::status::Status::from_wire(serde_json::from_str(&status).unwrap()).unwrap();
        assert_eq!(c.config.effective().release_delay_secs, 7);
    }
}
#[tokio::test]
async fn config_timer_recovers_invalid_startup_and_queries_never_touch_the_file() {
    let dir = fixtures::tempdir();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "release_delay_secs = 99").unwrap();
    let mut c = controller(dir.path());
    assert!(!c.config.effective().valid);
    std::fs::write(
        &path,
        "paused = true\nrelease_delay_secs = 7\n[linux]\nbackend = 'kde'\n",
    )
    .unwrap();
    let initial = c.config.io;
    let (native, _) = mpsc::channel(8);
    for now in [0, 5000] {
        let (reply, rx) = tokio::sync::oneshot::channel();
        c.control(
            Incoming {
                request: ipc::Request {
                    protocol_version: 1,
                    request_id: "pure".into(),
                    operation: Operation::GetStatus { details: true },
                },
                reply,
            },
            now,
            &native,
        );
        let reply = rx.await.unwrap().reply;
        assert!(!reply.details.unwrap().config.paused);
        assert_eq!(c.config.io, initial, "status query performed config I/O");
    }
    let (results, _) = mpsc::channel(8);
    c.tick(100, &results, &native);
    let current = c.config.effective();
    assert!(current.valid);
    assert!(current.paused);
    assert_eq!(current.release_delay_secs, 7);
    #[cfg(target_os = "linux")]
    assert_eq!(c.selected, Some(Kind::Kde));
    assert_eq!(c.config.io.reads, initial.reads + 1);
    assert_eq!(c.config.io.parses, initial.parses + 1);
    assert!(
        !c.status(100)
            .diagnostics
            .unwrap()
            .issues
            .iter()
            .any(|i| i.code == "invalid_config")
    );
    std::fs::remove_file(&path).unwrap();
    let loaded = c.config.io;
    let (reply, rx) = tokio::sync::oneshot::channel();
    c.control(
        Incoming {
            request: ipc::Request {
                protocol_version: 1,
                request_id: "pure-missing".into(),
                operation: Operation::GetStatus { details: false },
            },
            reply,
        },
        10_000,
        &native,
    );
    rx.await.unwrap();
    assert!(!path.exists(), "query recreated the config file");
    assert_eq!(c.config.io, loaded);
    c.tick(2100, &results, &native);
    assert_eq!(
        crate::runtime::config::Config::parse(&std::fs::read_to_string(&path).unwrap()).unwrap(),
        c.config.snapshot()
    );
    assert_eq!(c.config.io.writes, loaded.writes + 1);
}
#[tokio::test]
async fn failed_config_operations_remain_in_shared_status_until_successful_reload() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let original = std::fs::read_to_string(&c.paths.config).unwrap();
    let (native, _) = mpsc::channel(8);
    std::fs::write(&c.paths.config, "invalid").unwrap();
    let (reply, rx) = tokio::sync::oneshot::channel();
    c.control(
        Incoming {
            request: ipc::Request {
                protocol_version: 1,
                request_id: "reload".into(),
                operation: Operation::ReloadSettings,
            },
            reply,
        },
        1,
        &native,
    );
    assert!(rx.await.unwrap().reply.error.is_some());
    for _ in 0..2 {
        let (reply, rx) = tokio::sync::oneshot::channel();
        c.control(
            Incoming {
                request: ipc::Request {
                    protocol_version: 1,
                    request_id: "status".into(),
                    operation: Operation::GetStatus { details: false },
                },
                reply,
            },
            2,
            &native,
        );
        let status = Status::from_wire(rx.await.unwrap().reply.status).unwrap();
        assert!(
            status
                .diagnostics
                .unwrap()
                .issues
                .iter()
                .any(|i| i.code == "config_write_or_reload_failed")
        );
    }
    std::fs::write(&c.paths.config, format!("{original}\n# external edit\n")).unwrap();
    let (reply, rx) = tokio::sync::oneshot::channel();
    c.control(
        Incoming {
            request: ipc::Request {
                protocol_version: 1,
                request_id: "apply".into(),
                operation: Operation::ApplySettings {
                    patch: ipc::SettingsPatch {
                        release_delay_secs: Some(6),
                        ..Default::default()
                    },
                },
            },
            reply,
        },
        3,
        &native,
    );
    assert!(rx.await.unwrap().reply.error.is_some());
    assert_eq!(c.config.effective().release_delay_secs, 5);
    assert!(
        c.status(4)
            .diagnostics
            .unwrap()
            .issues
            .iter()
            .any(|i| i.code == "config_write_or_reload_failed")
    );
    c.config.reload().unwrap();
    assert!(
        !c.status(5)
            .diagnostics
            .unwrap()
            .issues
            .iter()
            .any(|i| i.code == "config_write_or_reload_failed")
    );
}

#[tokio::test]
async fn settings_apply_together_and_do_not_discard_unsaved_pause_or_extra_endpoints() {
    let dir = fixtures::tempdir();
    let extra = dir.path().join("extra.sock").to_string_lossy().into_owned();
    let original = crate::runtime::config::Config {
        additional_endpoints: vec![extra],
        ..Default::default()
    };
    let path = dir.path().join("config.toml");
    let text = toml::to_string(&original).unwrap();
    std::fs::write(&path, &text).unwrap();
    let mut c = controller(dir.path());
    c.config.inherit_pause(true);
    let (native, _) = mpsc::channel(8);
    let mut submit = |id: &str, operation| {
        let (reply, rx) = tokio::sync::oneshot::channel();
        c.control(
            Incoming {
                request: ipc::Request {
                    protocol_version: 1,
                    request_id: id.into(),
                    operation,
                },
                reply,
            },
            1,
            &native,
        );
        rx
    };
    for (backend, accepted) in [("invalid", false), ("kde", true)] {
        let patch = ipc::SettingsPatch {
            release_delay_secs: Some(7),
            linux_backend: Some(backend.into()),
            ..Default::default()
        };
        let reply = submit(backend, Operation::ApplySettings { patch })
            .await
            .unwrap()
            .reply;
        assert_eq!(reply.error.is_none(), accepted);
        assert_eq!(reply.status["control"]["paused"], true);
        assert_eq!(reply.status["control"]["pause_persisted"], accepted);
        let reply = submit("inspect", Operation::GetStatus { details: true })
            .await
            .unwrap()
            .reply;
        let current = reply.details.unwrap().config;
        assert!(current.paused);
        assert_eq!(current.additional_endpoints, original.additional_endpoints);
        let saved = std::fs::read_to_string(&path).unwrap();
        if accepted {
            assert_eq!(current.release_delay_secs, 7);
            assert_eq!(current.linux.backend, "kde");
            assert_eq!(
                crate::runtime::config::Config::parse(&saved).unwrap(),
                current
            );
        } else {
            assert_eq!(saved, text);
            assert_eq!(current.release_delay_secs, original.release_delay_secs);
            assert_eq!(current.linux.backend, original.linux.backend);
        }
    }
}

#[tokio::test]
async fn short_suspend_resume_releases_and_requires_fresh_root_and_snapshot() {
    for prior_work in [false, true] {
        wake_with_unreachable_peer(prior_work).await;
    }
}

async fn wake_with_unreachable_peer(prior_work: bool) {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    c.config
        .apply_settings(ipc::SettingsPatch {
            release_delay_secs: Some(0),
            linux_backend: Some("hypridle".into()),
            ..Default::default()
        })
        .unwrap();
    let registration = registration(dir.path(), "a.sock");
    let endpoint = registration.endpoint.clone();
    let key = registration.root_key();
    c.register(registration, 0).unwrap();
    let old = dir.path().join("old.sock").to_string_lossy().into_owned();
    let mut peer = Server::new(0, 0);
    let agents = if prior_work {
        vec![Agent {
            terminal_id: "old".into(),
            agent_status: "working".into(),
        }]
    } else {
        vec![]
    };
    peer.observation.commit(agents, 0).unwrap();
    c.servers.insert(old, peer);
    c.result(
        ResultEvent::Root {
            key: key.clone(),
            generation: 0,
            discovery: Ok(vec![]),
            source_change: None,
            eligibility: Ok(true),
        },
        0,
    );
    let snapshot = |generation| ResultEvent::Snapshot {
        endpoint: endpoint.clone(),
        generation,
        request: 0,
        result: Ok(vec![Agent {
            terminal_id: "t".into(),
            agent_status: "working".into(),
        }]),
    };
    c.result(snapshot(0), 0);
    let (tx, mut commands) = mpsc::channel(8);
    c.evaluate(1, &tx);
    let NativeCommand::Acquire { generation, .. } =
        tokio::time::timeout(Duration::from_secs(5), commands.recv())
            .await
            .expect("expected native command within five seconds")
            .unwrap()
    else {
        panic!("initial acquire required");
    };
    let result = |generation, owned, acquired, released| ResultEvent::Native {
        generation,
        owned,
        state: if owned { "accepted" } else { "none" }.into(),
        failed: false,
        acquired,
        released,
        lost: false,
        issue: None,
    };
    c.result(result(generation, true, true, false), 2);
    // Milliseconds, not the 10-second fallback gap threshold.
    c.power_event(backend::PowerEvent::Suspend, 3, &tx);
    let NativeCommand::Release { generation } =
        tokio::time::timeout(Duration::from_secs(5), commands.recv())
            .await
            .expect("expected native command within five seconds")
            .unwrap()
    else {
        panic!("suspend must release");
    };
    c.result(result(generation, false, false, true), 4);
    c.power_event(backend::PowerEvent::Resume, 5, &tx);
    assert!(commands.try_recv().is_err());
    c.result(snapshot(0), 6);
    c.result(
        ResultEvent::Root {
            key: key.clone(),
            generation: 0,
            discovery: Ok(vec![]),
            source_change: None,
            eligibility: Ok(true),
        },
        6,
    );
    c.evaluate(6, &tx);
    assert!(commands.try_recv().is_err());
    assert_eq!(c.counters.old_results_ignored, 2);
    let root_epoch = c.roots[&key].generation;
    let server_epoch = c.servers[&endpoint].generation;
    c.result(
        ResultEvent::Root {
            key,
            generation: root_epoch,
            discovery: Ok(vec![]),
            source_change: None,
            eligibility: Ok(true),
        },
        7,
    );
    c.evaluate(7, &tx);
    assert!(commands.try_recv().is_err());
    c.result(snapshot(server_epoch), 8);
    c.evaluate(8, &tx);
    let NativeCommand::Acquire { generation, .. } =
        tokio::time::timeout(Duration::from_secs(5), commands.recv())
            .await
            .expect("expected native command within five seconds")
            .unwrap()
    else {
        panic!("fresh post-resume round must reacquire");
    };
    c.result(result(generation, true, true, false), 9);
    assert_eq!(c.counters.native_acquires, 2);
    assert_eq!(c.counters.native_releases, 1);
    c.servers
        .get_mut(&endpoint)
        .unwrap()
        .observation
        .commit(vec![], 10)
        .unwrap();
    c.evaluate(10, &tx);
    assert_eq!(c.observation(10).work, Work::Unknown);
    assert_eq!(c.decision, Decision::off("unknown"));
    let NativeCommand::Release { generation } = commands.try_recv().unwrap() else {
        panic!("pre-sleep history must not retain a new request");
    };
    c.result(result(generation, false, false, true), 11);
    assert_eq!(c.counters.native_releases, 2);
}

#[cfg(target_os = "linux")]
#[test]
fn a_reconnected_sleep_snapshot_must_be_applied_after_an_execution_gap() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let (tx, mut commands) = mpsc::channel(8);
    c.config
        .apply_settings(ipc::SettingsPatch {
            linux_backend: Some("gnome".into()),
            ..Default::default()
        })
        .unwrap();
    let r = registration(dir.path(), "gap.sock");
    let key = r.root_key();
    let endpoint = r.endpoint.clone();
    c.register(r, 0).unwrap();
    c.power_event(backend::PowerEvent::Suspend, 1, &tx);
    let suspended_generation = c.roots[&key].generation;
    c.power_event(backend::PowerEvent::Suspend, 2, &tx);
    assert_eq!(
        c.roots[&key].generation, suspended_generation,
        "duplicate suspend restarted discovery"
    );
    c.observe_gap(10001);
    assert!(!c.suspended);
    c.result(
        ResultEvent::Root {
            generation: c.roots[&key].generation,
            key,
            discovery: Ok(vec![]),
            source_change: None,
            eligibility: Ok(true),
        },
        10002,
    );
    c.servers
        .get_mut(&endpoint)
        .unwrap()
        .observation
        .commit(
            vec![Agent {
                terminal_id: "new".into(),
                agent_status: "working".into(),
            }],
            10002,
        )
        .unwrap();
    c.evaluate(10002, &tx);
    let NativeCommand::Acquire { generation, .. } = commands.try_recv().unwrap() else {
        panic!("fresh work must reacquire")
    };
    c.result(
        ResultEvent::Native {
            generation,
            owned: true,
            state: "accepted".into(),
            failed: false,
            acquired: true,
            released: false,
            lost: false,
            issue: None,
        },
        10003,
    );
    c.power_event(backend::PowerEvent::Suspend, 10004, &tx);
    assert_eq!(c.decision.reason, "shutdown");
    assert!(matches!(
        commands.try_recv(),
        Ok(NativeCommand::Release { .. })
    ));
}

#[cfg(target_os = "linux")]
#[test]
fn sleep_event_before_delayed_execution_gap_must_stay_withdrawn() {
    for already_suspended in [false, true] {
        let dir = fixtures::tempdir();
        let mut c = controller(dir.path());
        let (tx, mut commands) = mpsc::channel(8);
        c.config
            .apply_settings(ipc::SettingsPatch {
                linux_backend: Some("gnome".into()),
                ..Default::default()
            })
            .unwrap();
        let r = registration(dir.path(), "gap.sock");
        let key = r.root_key();
        let endpoint = r.endpoint.clone();
        c.register(r, 0).unwrap();

        if already_suspended {
            c.power_event(backend::PowerEvent::Suspend, 1, &tx);
        }
        let before = c.roots[&key].generation;
        c.power_event(backend::PowerEvent::Suspend, 10001, &tx);
        let suspended_generation = c.roots[&key].generation;
        assert_eq!(suspended_generation, before + 1, "reset once for this gap");
        c.power_event(backend::PowerEvent::Suspend, 10002, &tx);
        assert_eq!(c.roots[&key].generation, suspended_generation);
        c.observe_gap(10003);
        let (generation, request) = {
            let server = &c.servers[&endpoint];
            (server.generation, server.request)
        };
        let root_generation = c.roots[&key].generation;
        c.result(
            ResultEvent::Root {
                key,
                generation: root_generation,
                discovery: Ok(vec![]),
                source_change: None,
                eligibility: Ok(true),
            },
            10004,
        );
        c.result(
            ResultEvent::Snapshot {
                endpoint,
                generation,
                request,
                result: Ok(vec![Agent {
                    terminal_id: "new".into(),
                    agent_status: "working".into(),
                }]),
            },
            10004,
        );
        c.evaluate(10004, &tx);
        assert_eq!(c.observation(10004).work, Work::Working);
        assert!(
            commands.try_recv().is_err(),
            "fresh work must not reacquire while sleep is still in progress"
        );
        assert!(
            c.suspended,
            "the delayed tick cleared a new sleep notification"
        );
        assert_eq!(c.decision, Decision::off("shutdown"));
        c.observe_gap(20002);
        assert!(!c.suspended, "a later gap must still provide the fallback");
    }
}

#[test]
fn only_an_execution_gap_beyond_the_threshold_retires_history() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let r = registration(dir.path(), "gap.sock");
    let endpoint = r.endpoint.clone();
    c.register(r.clone(), 0).unwrap();
    c.result(
        ResultEvent::Root {
            key: r.root_key(),
            generation: 0,
            discovery: Ok(vec![]),
            source_change: None,
            eligibility: Ok(true),
        },
        0,
    );
    let s = c.servers.get_mut(&endpoint).unwrap();
    s.observation
        .commit(
            vec![Agent {
                terminal_id: "old".into(),
                agent_status: "working".into(),
            }],
            0,
        )
        .unwrap();
    s.observation.fail();
    c.observe_gap(10000);
    assert_eq!(
        c.servers[&endpoint].observation.retention_until(),
        Some(RETAIN_MS)
    );
    assert_eq!(c.eligibility(10000), (false, true));
    c.observe_gap(10001);
    assert_eq!(c.servers[&endpoint].observation.retention_until(), None);
    assert_eq!(c.eligibility(10001), (false, false));
}
#[tokio::test]
async fn registered_endpoints_survive_empty_discovery_and_handoff() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let a = registration(dir.path(), "a.sock");
    let b = registration(dir.path(), "b.sock");
    c.register(a.clone(), 0).unwrap();
    c.register(b.clone(), 0).unwrap();
    let key = a.root_key();
    c.result(
        ResultEvent::Root {
            key: key.clone(),
            generation: 0,
            discovery: Ok(vec![]),
            source_change: None,
            eligibility: Ok(true),
        },
        1,
    );
    assert_eq!(c.roots[&key].registered.len(), 2);
    assert!(c.roots[&key].registered.contains(&b.endpoint));
    assert!(c.roots[&key].endpoints.is_empty());
    c.servers.get_mut(&a.endpoint).unwrap().observation.fail();
    c.servers
        .get_mut(&b.endpoint)
        .unwrap()
        .observation
        .commit(
            vec![Agent {
                terminal_id: "b".into(),
                agent_status: "working".into(),
            }],
            2,
        )
        .unwrap();
    assert_eq!(c.eligibility(2), (true, true));
    assert_eq!(c.observation(2).work, Work::Working);
}
#[cfg(unix)]
#[tokio::test]
async fn configured_alias_and_canonical_bootstrap_have_one_identity() {
    let dir = fixtures::tempdir();
    let actual = dir.path().join("actual");
    std::fs::create_dir(&actual).unwrap();
    std::os::unix::fs::symlink(&actual, dir.path().join("alias")).unwrap();
    let alias = dir
        .path()
        .join("alias/a.sock")
        .to_string_lossy()
        .into_owned();
    let settings = crate::runtime::config::Config {
        additional_endpoints: vec![alias.clone()],
        ..Default::default()
    };
    std::fs::write(
        dir.path().join("config.toml"),
        toml::to_string(&settings).unwrap(),
    )
    .unwrap();
    let mut c = controller(dir.path());
    let r = registration(&actual, "a.sock");
    c.register(r, 0).unwrap();
    let (tx, _) = mpsc::channel(32);
    c.schedule(0, &tx);
    assert_eq!(c.servers.len(), 1);
    assert_eq!(c.snapshot_jobs.len(), 1);
    // Filesystem changes must be visible even if the config file is unchanged.
    let other = dir.path().join("other");
    std::fs::create_dir(&other).unwrap();
    std::fs::remove_file(dir.path().join("alias")).unwrap();
    std::os::unix::fs::symlink(&other, dir.path().join("alias")).unwrap();
    c.schedule(1, &tx);
    assert!(
        c.servers
            .contains_key(other.join("a.sock").to_str().unwrap())
    );
    assert_eq!(c.config.snapshot().additional_endpoints, [alias]);
    for h in c.snapshot_jobs.values().chain(c.root_jobs.values()) {
        h.abort();
    }
}
#[tokio::test]
async fn queued_pre_gap_results_are_invalidated_before_tick() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let r = registration(dir.path(), "a.sock");
    let e = r.endpoint.clone();
    let key = r.root_key();
    c.register(r, 0).unwrap();
    c.result(
        ResultEvent::Root {
            key: key.clone(),
            generation: 0,
            discovery: Ok(vec![]),
            source_change: None,
            eligibility: Ok(true),
        },
        40000,
    );
    c.result(
        ResultEvent::Snapshot {
            endpoint: e.clone(),
            generation: 0,
            request: 0,
            result: Ok(vec![Agent {
                terminal_id: "t".into(),
                agent_status: "working".into(),
            }]),
        },
        40000,
    );
    let (tx, mut rx) = mpsc::channel(4);
    c.evaluate(40000, &tx);
    assert!(!c.decision.desired);
    assert!(rx.try_recv().is_err());
    assert_eq!(c.counters.old_results_ignored, 2);
    assert!(c.servers[&e].observation.agents.is_empty());
    assert_eq!(c.revalidation_until, 45000);
}
#[tokio::test]
async fn pure_query_never_invalidates_generations_or_schedules_io() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let (tx, mut native) = mpsc::channel(4);
    let (reply, rx) = tokio::sync::oneshot::channel();
    c.control(
        Incoming {
            request: ipc::Request {
                protocol_version: 1,
                request_id: "q".into(),
                operation: Operation::GetStatus { details: false },
            },
            reply,
        },
        50000,
        &tx,
    );
    assert_eq!(rx.await.unwrap().reply.status["available"], true);
    assert_eq!(c.last_tick, 0);
    assert_eq!(c.native_generation, 0);
    assert!(native.try_recv().is_err());
    assert_eq!(c.counters.status_reads, 1);
}

#[test]
fn simultaneous_snapshot_replies_keep_grace_after_each_evaluation() {
    for (first, last_at) in [(0, 1000), (1, 1000), (0, 1001), (1, 1001)] {
        let dir = fixtures::tempdir();
        let mut c = controller(dir.path());
        let registrations = [
            registration(dir.path(), "a.sock"),
            registration(dir.path(), "b.sock"),
        ];
        let endpoints = [
            registrations[0].endpoint.clone(),
            registrations[1].endpoint.clone(),
        ];
        let key = registrations[0].root_key();
        for registration in registrations {
            c.register(registration, 0).unwrap();
        }
        let root = c.roots.get_mut(&key).unwrap();
        root.healthy = true;
        root.last_check = Some(0);
        root.enabled = Some(true);
        root.eligibility_checked = Some(0);
        c.scope_established = true;
        c.native.owned = true;
        c.native_busy = true;
        let snapshot = |endpoint: &str, agents| ResultEvent::Snapshot {
            endpoint: endpoint.into(),
            generation: 0,
            request: 0,
            result: Ok(agents),
        };
        let working = || {
            vec![Agent {
                terminal_id: "t".into(),
                agent_status: "working".into(),
            }]
        };
        c.result(snapshot(&endpoints[0], working()), 0);
        c.result(snapshot(&endpoints[1], working()), 0);
        let (native, mut rx) = mpsc::channel(4);
        c.evaluate(0, &native);
        assert_eq!(c.decision.reason, "working");
        c.result(snapshot(&endpoints[first], vec![]), 1000);
        c.evaluate(1000, &native);
        assert_eq!(c.decision.reason, "working");
        assert!(c.decision.desired);
        c.result(snapshot(&endpoints[1 - first], vec![]), last_at);
        c.evaluate(last_at, &native);
        assert_eq!(c.decision.reason, "release_grace");
        assert_eq!(c.decision.release_in_ms, Some(5000));
        c.native_busy = false;
        c.native.backend = c.selected.as_ref().map(|kind| kind.name().into());
        c.native_due = last_at + 6000;
        c.evaluate(last_at + 4999, &native);
        assert_eq!(c.decision.release_in_ms, Some(1));
        assert!(rx.try_recv().is_err());
        c.evaluate(last_at + 5000, &native);
        assert!(matches!(rx.try_recv(), Ok(NativeCommand::Release { .. })));
        c.evaluate(last_at + 5001, &native);
        assert!(rx.try_recv().is_err());
    }
}

mod herdr;
mod membership;
