use super::*;

fn apply(c: &mut Controller, now: u64, operation: Operation) -> Reply {
    let (reply, mut rx) = tokio::sync::oneshot::channel();
    let (native, _commands) = mpsc::channel(8);
    c.control(
        Incoming {
            request: ipc::Request {
                protocol_version: 1,
                request_id: "registration".into(),
                operation,
            },
            reply,
        },
        now,
        &native,
    );
    rx.try_recv().unwrap().reply
}

fn checked(eligibility: Result<bool, protocol::Failure>) -> ResultEvent {
    ResultEvent::Root {
        generation: 0,
        discovery: Ok(vec![]),
        source_change: None,
        eligibility: eligibility.map_err(|e| (e, PeerCursor::default(), vec![])),
    }
}

#[test]
fn new_hooks_share_one_enablement_and_cannot_revive_a_disabled_registry() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let a = registration(dir.path(), "a.sock");
    let mut b = registration(dir.path(), "b.sock");
    b.env.insert("HERDR_CONFIG_PATH".into(), "second".into());
    c.register(a.clone(), 0).unwrap();
    c.result(checked(Ok(true)), 0);
    c.result(checked(Ok(false)), 6001);
    c.register(b.clone(), 6002).unwrap();
    assert_eq!(c.eligibility(6003), (false, false));
    let root = c.root.as_ref().unwrap();
    assert_eq!(root.registered, BTreeSet::from([a.endpoint, b.endpoint]));
    assert_eq!(root.registration.env, b.env);
    assert!(c.retire_and_exit(6003));
}

#[test]
fn changing_only_discovery_context_preserves_registry_permission() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let a = registration(dir.path(), "a.sock");
    let mut b = registration(dir.path(), "b.sock");
    b.env.insert("HERDR_CONFIG_PATH".into(), "second".into());
    c.register(a.clone(), 0).unwrap();
    c.result(checked(Ok(true)), 1);
    assert_eq!(c.eligibility(2), (true, true));
    c.register(b, 3).unwrap();
    assert_eq!(c.eligibility(3), (true, true));
    assert_eq!(c.root.as_ref().unwrap().eligibility_checked, Some(1));
}

#[test]
fn a_late_custom_hook_requires_a_check_before_startup_expiry() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let a = registration(dir.path(), "a.sock");
    let b = registration(dir.path(), "b.sock");
    c.register(a.clone(), 0).unwrap();
    c.result(checked(Err(protocol::Failure::Unavailable)), 1000);
    c.result(
        ResultEvent::StartupRetry {
            generation: 0,
            installation: Err(protocol::Failure::Unavailable),
        },
        2100,
    );
    c.root.as_mut().unwrap().due = 5000;
    c.register(b.clone(), 3000).unwrap();
    assert!(c.root.as_ref().unwrap().due <= 3000);
    assert!(!c.retire_and_exit(5000));
    c.result(checked(Ok(true)), 5100);
    assert_eq!(c.eligibility(5100), (true, true));
}

#[tokio::test]
async fn delayed_hook_must_not_replace_the_new_socket_owner() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let mut old = registration(dir.path(), "custom.sock");
    #[cfg(unix)]
    let _old_listener = crate::peer::listen(&old.endpoint);
    #[cfg(windows)]
    std::fs::write(&old.endpoint, "123:1").unwrap();
    old.socket_id = Some(protocol::SocketId::read(&old.endpoint).unwrap());
    // Keep the old Unix inode alive until the next bind, even on tmpfs.
    // On Windows, Herdr replaces the pipe's marker with a new start time.
    #[cfg(unix)]
    let _new_listener = {
        std::fs::remove_file(&old.endpoint).unwrap();
        crate::peer::listen(&old.endpoint)
    };
    #[cfg(windows)]
    std::fs::write(&old.endpoint, "123:2").unwrap();
    let mut live = old.clone();
    live.socket_id = Some(protocol::SocketId::read(&live.endpoint).unwrap());
    assert_ne!(old.socket_id, live.socket_id);
    let old_identity = old.socket_id;
    c.register(live.clone(), 0).unwrap();
    assert!(c.register(old, 1).is_err());
    assert_eq!(c.servers[&live.endpoint].socket_id, live.socket_id);
    // An enumeration can also finish after a hook has rebound this address.
    let mut queued = checked(Ok(true));
    let ResultEvent::Root { discovery, .. } = &mut queued else {
        unreachable!()
    };
    *discovery = Ok(vec![protocol::Peer {
        address: live.endpoint.clone(),
        identity: old_identity,
        session: String::new(),
    }]);
    c.result(queued, 2);
    assert_eq!(c.servers[&live.endpoint].socket_id, live.socket_id);
    assert_eq!(c.root.unwrap().registration, live);
}

#[test]
fn publication_and_registry_move_can_arrive_in_either_order() {
    for first in [true, false] {
        let dir = fixtures::tempdir();
        let mut c = controller(dir.path());
        let a = registration(dir.path(), "a.sock");
        let target = dir.path().join("new");
        let publish = Operation::Published {
            plugin_root: target.clone(),
            digest: "verified".into(),
        };
        c.register(a.clone(), 0).unwrap();
        if first {
            assert!(apply(&mut c, 1, publish.clone()).error.is_none());
            let mut hook = a.clone();
            hook.plugin_root = target.clone();
            c.register(hook, 1).unwrap();
            // The first query of the previous installation can still be in
            // flight when the installer reports publication of the new one.
            let mut old = checked(Ok(true));
            let ResultEvent::Root { source_change, .. } = &mut old else {
                unreachable!()
            };
            *source_change = Some((a.plugin_root.clone(), true));
            c.result(old, 1);
        }
        let mut changed = checked(Ok(true));
        let ResultEvent::Root { source_change, .. } = &mut changed else {
            unreachable!()
        };
        *source_change = Some((target.clone(), true));
        c.result(changed, 2);
        if !first {
            assert!(apply(&mut c, 3, publish).error.is_none());
        }
        assert_eq!(c.publication, Some((target, "verified".into())));
    }
}

#[tokio::test]
async fn queued_snapshot_cannot_cross_withdrawal_and_readdition_of_the_same_address() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let r = registration(dir.path(), "other.sock");
    let e = registration(dir.path(), "extra.sock").endpoint;
    c.register(r.clone(), 0).unwrap();
    let discover = |endpoints: Vec<String>| ResultEvent::Root {
        generation: 0,
        discovery: Ok(endpoints.into_iter().map(protocol::Peer::capture).collect()),
        source_change: None,
        eligibility: Ok(true),
    };
    let (tx, _) = mpsc::channel(8);
    c.result(discover(vec![e.clone()]), 0);
    c.root.as_mut().unwrap().due = u64::MAX;
    c.servers.get_mut(&r.endpoint).unwrap().due = u64::MAX;
    c.schedule(0, &tx);
    let stale = ResultEvent::Snapshot {
        endpoint: e.clone(),
        generation: c.servers[&e].generation,
        request: c.servers[&e].request,
        result: Ok(vec![Agent {
            terminal_id: "gone".into(),
            agent_status: "working".into(),
            labels: Default::default(),
        }]),
    };
    c.result(discover(vec![]), 1);
    // A disappearing address must actually be absent for the retention period.
    c.servers.get_mut(&e).unwrap().failure = Some(protocol::Failure::Absent);
    c.prune_servers(1);
    c.last_tick = 30_000;
    c.result(discover(vec![]), 30_001);
    c.prune_servers(30_001);
    assert!(!c.servers.contains_key(&e));
    assert!(c.snapshot_jobs.is_empty());
    c.result(discover(vec![e.clone()]), 30_002);
    c.schedule(30_002, &tx);
    c.result(stale, 30_003);
    assert_eq!(c.observation(30_003).servers_current, Some(0));
    assert_eq!(c.counters.old_results_ignored, 1);
    assert_eq!(c.snapshot_jobs.len(), 1);
    assert!(c.servers[&e].busy);
}

#[test]
fn failed_discovery_retains_peers_and_empty_discovery_keeps_the_invoker() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let r = registration(dir.path(), "registered.sock");
    let discovered = registration(dir.path(), "discovered.sock").endpoint;
    c.register(r.clone(), 0).unwrap();
    c.result(
        ResultEvent::Root {
            generation: 0,
            discovery: Ok(vec![protocol::Peer::capture(discovered.clone())]),
            source_change: None,
            eligibility: Ok(true),
        },
        1,
    );
    c.result(
        ResultEvent::Root {
            generation: 0,
            discovery: Err(anyhow::anyhow!("failed enumeration")),
            source_change: None,
            eligibility: Ok(true),
        },
        3,
    );
    assert!(c.root.as_ref().unwrap().endpoints.contains(&discovered));
    assert!(!c.coverage(3));
    c.result(checked(Ok(true)), 4);
    assert!(c.root.as_ref().unwrap().endpoints.is_empty());
    assert!(c.root.as_ref().unwrap().registered.contains(&r.endpoint));
    assert!(c.servers.contains_key(&r.endpoint));
}

#[tokio::test]
async fn first_discovery_can_prioritize_an_already_observed_address() {
    use interprocess::local_socket::tokio::prelude::*;
    use tokio::io::AsyncWriteExt;
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let mut r = registration(dir.path(), "registered.sock");
    r.herdr_bin = dir
        .path()
        .join(format!("cli{}", std::env::consts::EXE_SUFFIX));
    assert!(
        std::process::Command::new("rustc")
            .args(["tests/support/fake_cli.rs", "-o"])
            .arg(&r.herdr_bin)
            .status()
            .unwrap()
            .success()
    );
    let sessions = dir.path().join("sessions.json");
    r.env.insert(
        "HERDR_CONFIG_PATH".into(),
        sessions.to_string_lossy().into_owned(),
    );
    let peers: Vec<_> = (0..8)
        .map(|n| registration(dir.path(), &format!("peer{n}.sock")).endpoint)
        .collect();
    let list: Vec<_> = peers
        .iter()
        .map(|path| serde_json::json!({"name":"live", "socket_path":path,"running":true}))
        .collect();
    std::fs::write(&sessions, serde_json::json!({"sessions":list}).to_string()).unwrap();
    c.register(r, 0).unwrap();
    c.result(
        ResultEvent::Root {
            generation: 0,
            discovery: Ok(peers[1..]
                .iter()
                .cloned()
                .map(protocol::Peer::capture)
                .collect()),
            source_change: None,
            eligibility: Ok(true),
        },
        0,
    );
    // This peer was observed independently before joining this session list.
    c.servers.insert(peers[0].clone(), Server::new(0, 0));
    for s in c.servers.values_mut() {
        s.observation.commit(vec![], 0).unwrap();
        s.due = 2000;
    }
    let listener = crate::peer::listen(&peers[0]);
    let (tx, mut rx) = mpsc::channel(8);
    let peer = tokio::spawn(async move {
        loop {
            let mut stream = listener.accept().await.unwrap();
            let req: serde_json::Value = crate::peer::read(&mut stream).await.unwrap();
            if req["method"] == "ping" {
                continue;
            }
            assert_eq!(req["method"], "plugin.list");
            let reply =
                serde_json::json!({"id":req["id"],"result":{"type":"plugin_list","plugins":[]}});
            stream
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
            break;
        }
    });
    c.schedule(1, &tx);
    let event = tokio::time::timeout(Duration::from_secs(4), rx.recv())
        .await
        .unwrap()
        .unwrap();
    peer.abort();
    c.result(event, 2);
    assert_eq!(c.root.unwrap().enabled, Some(false));
}

#[test]
fn failed_rounds_cover_all_distinct_peers_even_if_agent_snapshots_keep_changing() {
    let registered: BTreeSet<_> = (0..16).map(|n| format!("registered-{n:02}")).collect();
    let mut discovered = vec!["live".to_string(), "live".into(), "registered-15".into()];
    let mut seen = BTreeSet::new();
    let mut cursor = PeerCursor::default();
    for round in 0..4 {
        let mut current = registered.clone();
        if round % 2 == 0 {
            current.insert("live".into());
        }
        let peers = eligibility_peers(
            registered.clone(),
            &discovered,
            &current,
            "registered-00",
            &mut cursor,
        );
        assert_eq!(peers.len(), 8);
        assert_eq!(peers.iter().collect::<BTreeSet<_>>().len(), 8);
        if round == 0 {
            assert!(peers.iter().all(|p| registered.contains(p)));
        }
        seen.extend(peers);
        discovered.reverse();
    }
    assert_eq!(seen.len(), 17);
    assert!(seen.contains("live"));
}

#[test]
fn a_failed_check_cannot_hide_current_peers_until_retention_expires() {
    let registered: BTreeSet<_> = (0..48).map(|n| format!("peer-{n:02}")).collect();
    for n in [1, 2, 8, 12] {
        let live: BTreeSet<_> = registered.iter().take(n).cloned().collect();
        let mut cursor = PeerCursor::default();
        eligibility_peers(registered.clone(), &[], &live, "peer-00", &mut cursor);
        let mut retried = BTreeSet::new();
        for _ in 0..5 {
            let retry = eligibility_peers(registered.clone(), &[], &live, "peer-00", &mut cursor);
            assert!(retry.iter().any(|p| live.contains(p)));
            retried.extend(retry);
        }
        assert!(live.is_subset(&retried), "starved a current peer among {n}");
    }
}

#[test]
fn changing_membership_cannot_move_a_peer_between_retry_windows() {
    let registered: BTreeSet<_> = (1..=15).map(|n| format!("peer-{n:02}")).collect();
    let mut cursor = PeerCursor::default();
    let mut seen = BTreeSet::new();
    for round in 0..4 {
        let new_peer = if round % 2 == 0 { "peer-00" } else { "peer-16" };
        let peers = eligibility_peers(
            registered.clone(),
            &[new_peer.into()],
            &registered,
            "peer-01",
            &mut cursor,
        );
        seen.extend(peers);
    }
    assert!(registered.is_subset(&seen));
}

#[test]
fn failed_root_checks_cannot_revive_a_confirmed_disable() {
    for disabled in [true, false] {
        let dir = fixtures::tempdir();
        let mut c = controller(dir.path());
        let a = registration(dir.path(), "a.sock");
        c.register(a.clone(), 0).unwrap();
        c.result(checked(Ok(true)), 0);
        let failure = Err(protocol::Failure::Timeout);
        c.result(checked(if disabled { Ok(false) } else { failure }), 5000);
        c.last_tick = 5000;
        c.result(checked(failure), 10000);
        assert_eq!(c.eligibility(15000), (false, !disabled));
        assert_eq!(c.retire_and_exit(15000), disabled);
        assert_eq!(c.eligibility(RETAIN_MS), (false, false));
        c.result(checked(Ok(true)), 15000);
        assert_eq!(c.eligibility(15000), (true, true));
    }
}

#[test]
fn a_short_sleep_keeps_the_remaining_recheck_window_but_not_permission_to_inhibit() {
    for first_failed in [false, true] {
        let dir = fixtures::tempdir();
        let mut c = controller(dir.path());
        let r = registration(dir.path(), "live.sock");
        c.register(r.clone(), 0).unwrap();
        c.result(checked(Ok(true)), 0);
        let (tx, _) = mpsc::channel(8);
        c.power_event(backend::PowerEvent::Suspend, 1000, &tx);
        c.power_event(backend::PowerEvent::Resume, 1100, &tx);
        let check = |answer| ResultEvent::Root {
            generation: 2,
            discovery: Ok(vec![]),
            source_change: None,
            eligibility: answer,
        };
        if first_failed {
            c.result(
                check(Err((
                    protocol::Failure::Absent,
                    PeerCursor::default(),
                    vec![],
                ))),
                1200,
            );
        }
        // The first round can be slow, or exhaust its eight attempts before
        // the next round can use the freshly observed responder.
        c.native.owned = true;
        c.native_busy = true;
        c.servers
            .get_mut(&r.endpoint)
            .unwrap()
            .observation
            .commit(
                vec![Agent {
                    terminal_id: "t".into(),
                    agent_status: "working".into(),
                    labels: Default::default(),
                }],
                6100,
            )
            .unwrap();
        c.evaluate(6100, &tx);
        assert_eq!(c.decision, Decision::off("ineligible"));
        assert!(!c.retire_and_exit(6100), "first_failed={first_failed}");
        if first_failed {
            assert!(!c.retire_and_exit(RETAIN_MS - 1));
            assert!(c.retire_and_exit(RETAIN_MS));
            continue;
        }
        c.result(check(Ok(true)), 6200);
        c.evaluate(6200, &tx);
        assert_eq!(c.decision.reason, "working");
        c.wake(6300);
        c.result(
            ResultEvent::Root {
                generation: 3,
                discovery: Ok(vec![]),
                source_change: None,
                eligibility: Ok(false),
            },
            6400,
        );
        assert!(
            c.retire_and_exit(11300),
            "explicit disable must end the wait"
        );
    }
}

#[test]
fn disable_cancels_grace_even_if_the_native_release_is_still_pending() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let a = registration(dir.path(), "a.sock");
    c.register(a.clone(), 0).unwrap();
    c.result(checked(Ok(true)), 0);
    c.native.owned = true;
    c.native_busy = true;
    let (tx, _) = mpsc::channel(8);
    c.servers
        .get_mut(&a.endpoint)
        .unwrap()
        .observation
        .commit(
            vec![Agent {
                terminal_id: "a".into(),
                agent_status: "working".into(),
                labels: Default::default(),
            }],
            0,
        )
        .unwrap();
    c.evaluate(0, &tx);
    c.servers
        .get_mut(&a.endpoint)
        .unwrap()
        .observation
        .commit(vec![], 1)
        .unwrap();
    c.evaluate(1, &tx);
    assert_eq!(c.decision.release_in_ms, Some(5000));
    c.result(checked(Ok(false)), 2);
    c.evaluate(2, &tx);
    assert_eq!(c.decision, Decision::off("ineligible"));
    c.result(checked(Ok(true)), 3);
    c.evaluate(3, &tx);
    assert_eq!(c.decision, Decision::off("no_work"));
}

#[test]
fn ordinary_row_expiry_preserves_the_earned_delay() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let a = registration(dir.path(), "a.sock");
    let b = registration(dir.path(), "b.sock");
    c.register(a.clone(), 0).unwrap();
    c.register(b.clone(), 0).unwrap();
    let check = |endpoints: Vec<String>| ResultEvent::Root {
        generation: 0,
        discovery: Ok(endpoints.into_iter().map(protocol::Peer::capture).collect()),
        source_change: None,
        eligibility: Ok(true),
    };
    let snapshot = |endpoint: &str, result| ResultEvent::Snapshot {
        endpoint: endpoint.into(),
        generation: 0,
        request: 0,
        result,
    };
    c.result(check(vec![a.endpoint.clone(), b.endpoint.clone()]), 0);

    let mut config = c.config.snapshot();
    config.release_delay_secs = 60;
    std::fs::write(&c.paths.config, toml::to_string(&config).unwrap()).unwrap();
    assert!(apply(&mut c, 0, Operation::ReloadSettings).error.is_none());

    c.native.owned = true;
    c.native_busy = true;
    let (native, mut commands) = mpsc::channel(8);
    let working = || {
        Ok(vec![Agent {
            terminal_id: "a".into(),
            agent_status: "working".into(),
            labels: Default::default(),
        }])
    };
    c.result(snapshot(&a.endpoint, working()), 0);
    c.result(snapshot(&b.endpoint, Ok(vec![])), 0);
    c.evaluate(0, &native);
    c.native.backend = c.selected.as_ref().map(|kind| kind.name().to_owned());
    c.result(snapshot(&a.endpoint, Ok(vec![])), 1000);
    c.evaluate(1000, &native);
    assert_eq!(c.decision.release_in_ms, Some(60_000));

    // Keep routine native checks out of the command channel. Withdrawal must
    // still run as soon as the policy deadline expires, not when A is pruned.
    c.native_busy = false;
    c.native_due = 62_000;
    c.result(snapshot(&a.endpoint, Err(protocol::Failure::Absent)), 2000);
    let deadline = 61_000;
    let release_at = deadline;
    for now in (2000..release_at)
        .step_by(5000)
        .chain([release_at - 1, release_at])
    {
        c.last_tick = now;
        c.result(check(vec![b.endpoint.clone()]), now);
        c.result(snapshot(&b.endpoint, Ok(vec![])), now);
        c.prune_servers(now);
        assert_eq!(c.servers.contains_key(&a.endpoint), now < 32_000);
        assert_eq!(
            c.root.as_ref().unwrap().registered.contains(&a.endpoint),
            now < 32_000
        );
        c.evaluate(now, &native);
        if now < release_at {
            assert_eq!(
                c.decision.release_in_ms,
                Some(deadline - now),
                "at {now} ms"
            );
            assert!(commands.try_recv().is_err());
        }
    }
    assert_eq!(c.decision, Decision::off("no_work"));
    assert!(matches!(
        commands.try_recv(),
        Ok(NativeCommand::Release { .. })
    ));
    assert!(commands.try_recv().is_err());
}
