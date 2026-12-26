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

fn checked(key: &str, eligibility: Result<bool, protocol::Failure>) -> ResultEvent {
    ResultEvent::Root {
        key: key.into(),
        generation: 0,
        discovery: Ok(vec![]),
        eligibility: eligibility.map_err(|e| (e, PeerCursor::default())),
    }
}

#[tokio::test]
async fn accepted_new_installation_gets_its_first_check_without_extending_eligibility() {
    for answer in [Ok(true), Ok(false), Err(protocol::Failure::Timeout)] {
        let dir = fixtures::tempdir();
        let mut c = controller(dir.path());
        let a = registration(dir.path(), "a.sock");
        let mut b = registration(dir.path(), "b.sock");
        b.env.insert("HERDR_CONFIG_PATH".into(), "second".into());
        let key = b.root_key();
        c.register(a.clone(), 0).unwrap();
        c.result(checked(&a.root_key(), Ok(true)), 0);
        let operation = Operation::RegisterAndRefresh { registration: b };
        let accepted = apply(&mut c, 6000, operation.clone());
        assert!(accepted.error.is_none());
        c.result(checked(&a.root_key(), Ok(false)), 6001);
        let (tx, _) = mpsc::channel(8);
        let (native, _) = mpsc::channel(8);
        assert!(
            !c.tick(6100, &tx, &native),
            "acknowledged root has not yet answered"
        );
        assert!(c.roots[&key].busy);
        assert!(!c.decision.desired);
        assert_eq!(c.eligibility(6100), (false, false));
        c.result(checked(&key, answer), 7100);
        assert!(apply(&mut c, 7101, operation).error.is_none());
        assert_eq!(c.tick(7200, &tx, &native), answer != Ok(true));
        assert_eq!(c.eligibility(7200).0, answer == Ok(true));
    }
}

#[tokio::test]
async fn queued_snapshot_cannot_cross_withdrawal_and_readdition_of_the_same_address() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let e = registration(dir.path(), "extra.sock").endpoint;
    let mut config = c.config.snapshot();
    let (tx, _) = mpsc::channel(8);
    let mut reload = |c: &mut Controller, now, endpoints| {
        config.additional_endpoints = endpoints;
        std::fs::write(&c.paths.config, toml::to_string(&config).unwrap()).unwrap();
        let result = apply(c, now, Operation::ReloadSettings);
        assert!(result.error.is_none());
        c.schedule(now, &tx);
        result.status
    };
    reload(&mut c, 0, vec![e.clone()]);
    let stale = ResultEvent::Snapshot {
        endpoint: e.clone(),
        generation: c.servers[&e].generation,
        request: c.servers[&e].request,
        result: Ok(vec![Agent {
            terminal_id: "gone".into(),
            agent_status: "working".into(),
        }]),
    };
    let removed = reload(&mut c, 1, vec![]);
    assert_eq!(
        removed["observation"]["servers_tracked"], 0,
        "reload reply must reflect withdrawal"
    );
    assert!(c.snapshot_jobs.is_empty());
    reload(&mut c, 2, vec![e.clone()]);
    c.result(stale, 3);
    assert_eq!(c.observation(3).servers_current, Some(0));
    assert_eq!(c.counters.old_results_ignored, 1);
    assert_eq!(c.snapshot_jobs.len(), 1);
    assert!(c.servers[&e].busy);
}

#[tokio::test]
async fn only_the_last_independent_address_source_can_withdraw_a_server() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let r = registration(dir.path(), "registered.sock");
    let discovered = registration(dir.path(), "discovered.sock").endpoint;
    let extra = registration(dir.path(), "configured.sock").endpoint;
    let key = r.root_key();
    c.register(r.clone(), 0).unwrap();
    c.result(
        ResultEvent::Root {
            key: key.clone(),
            generation: 0,
            discovery: Ok(vec![discovered.clone()]),
            eligibility: Ok(true),
        },
        1,
    );
    let mut config = c.config.snapshot();
    let (tx, _) = mpsc::channel(8);
    for endpoints in [
        vec![discovered.clone(), r.endpoint.clone(), extra.clone()],
        vec![],
    ] {
        config.additional_endpoints = endpoints;
        std::fs::write(&c.paths.config, toml::to_string(&config).unwrap()).unwrap();
        c.config.reload().unwrap();
        c.schedule(2, &tx);
        assert_eq!(c.runtime_info().registrations.len(), 2);
        assert!(c.servers.contains_key(&r.endpoint));
        assert!(c.servers.contains_key(&discovered));
        assert_eq!(
            c.servers.contains_key(&extra),
            !config.additional_endpoints.is_empty()
        );
        c.result(
            ResultEvent::Root {
                key: key.clone(),
                generation: 0,
                discovery: Err(anyhow::anyhow!("failed enumeration")),
                eligibility: Ok(true),
            },
            3,
        );
    }
    // Only a successful enumeration can revoke the discovery source,
    // even if the configuration was removed first.
    c.result(checked(&key, Ok(true)), 4);
    assert!(!c.servers.contains_key(&discovered));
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
    let key = r.root_key();
    c.register(r, 0).unwrap();
    c.result(
        ResultEvent::Root {
            key: key.clone(),
            generation: 0,
            discovery: Ok(peers[1..].to_vec()),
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
    assert_eq!(c.roots[&key].enabled, Some(false));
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
        let peers = eligibility_peers(registered.clone(), &discovered, &current, &mut cursor);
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
        eligibility_peers(registered.clone(), &[], &live, &mut cursor);
        let mut retried = BTreeSet::new();
        for _ in 0..5 {
            let retry = eligibility_peers(registered.clone(), &[], &live, &mut cursor);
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
            &mut cursor,
        );
        seen.extend(peers);
    }
    assert!(registered.is_subset(&seen));
}

#[tokio::test]
async fn waiting_only_for_a_first_check_cannot_retry_another_failed_startup() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    c.revalidation_until = 5000;
    let a = registration(dir.path(), "a.sock");
    let mut b = registration(dir.path(), "b.sock");
    b.env.insert("HERDR_CONFIG_PATH".into(), "second".into());
    let (tx, _) = mpsc::channel(8);
    let (native, _) = mpsc::channel(8);
    c.register(a.clone(), 0).unwrap();
    assert!(!c.tick(0, &tx, &native));
    c.result(
        checked(&a.root_key(), Err(protocol::Failure::Unavailable)),
        1,
    );
    c.register(b.clone(), 4999).unwrap();
    assert!(!c.tick(5000, &tx, &native));
    assert!(c.roots[&b.root_key()].busy);
    assert!(!c.roots[&a.root_key()].busy);
    c.result(
        checked(&b.root_key(), Err(protocol::Failure::Timeout)),
        6000,
    );
    assert!(c.tick(6100, &tx, &native));
}

#[tokio::test]
async fn a_first_check_waiting_for_a_slot_precedes_a_repeat_check() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    for n in 0..9 {
        let mut r = registration(dir.path(), &format!("{n}.sock"));
        r.env.insert("HERDR_CONFIG_PATH".into(), n.to_string());
        c.register(r, 0).unwrap();
    }
    let (tx, _) = mpsc::channel(8);
    let (native, _) = mpsc::channel(8);
    assert!(!c.tick(0, &tx, &native));
    assert_eq!(c.root_jobs.len(), 8);
    let waiting = c.roots.iter().find(|(_, r)| !r.busy).unwrap().0.clone();
    let running: Vec<_> = c.root_jobs.keys().cloned().collect();
    for (key, _) in running {
        c.result(checked(&key, Ok(false)), 6000);
    }
    assert!(!c.tick(6100, &tx, &native));
    assert!(c.roots[&waiting].busy);
    c.wake(6200);
    c.result(checked(&waiting, Ok(true)), 6201);
    assert_eq!(c.eligibility(6201), (false, false));
    assert_eq!(c.counters.old_results_ignored, 1);
}

#[test]
fn withdrawing_a_peer_cannot_start_or_preserve_grace_from_its_history() {
    for resume in [false, true] {
        let dir = fixtures::tempdir();
        let mut c = controller(dir.path());
        let a = registration(dir.path(), "registered.sock");
        let b = registration(dir.path(), "extra.sock").endpoint;
        c.register(a.clone(), 0).unwrap();
        c.result(checked(&a.root_key(), Ok(true)), 0);
        let settings = |c: &mut Controller, endpoints: Vec<String>, now| {
            let mut config = c.config.snapshot();
            config.release_delay_secs = 30;
            config.additional_endpoints = endpoints;
            std::fs::write(&c.paths.config, toml::to_string(&config).unwrap()).unwrap();
            assert!(apply(c, now, Operation::ReloadSettings).error.is_none());
        };
        settings(&mut c, vec![b.clone()], 0);
        c.native.owned = true;
        let (tx, _) = mpsc::channel(8);
        let observe = |c: &mut Controller, endpoint: &str, working: bool, now| {
            let agents = if working {
                vec![Agent {
                    terminal_id: "t".into(),
                    agent_status: "working".into(),
                }]
            } else {
                vec![]
            };
            c.servers
                .get_mut(endpoint)
                .unwrap()
                .observation
                .commit(agents, now)
                .unwrap();
            c.evaluate(now, &tx);
        };
        observe(&mut c, &a.endpoint, true, 0);
        observe(&mut c, &b, true, 0);
        observe(&mut c, &a.endpoint, false, 2000);
        observe(&mut c, &b, false, 4000);
        assert_eq!(c.decision.release_in_ms, Some(30000));
        if resume {
            observe(&mut c, &b, true, 6000);
        }
        settings(&mut c, vec![], 7000);
        assert_eq!(c.decision, Decision::off("no_work"), "resume={resume}");
    }
}
