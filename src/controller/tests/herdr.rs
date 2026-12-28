use super::*;
use crate::peer;
use interprocess::local_socket::tokio::{Listener, Stream, prelude::*};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

async fn receive(listener: &Listener, method: &str) -> (Stream, Value) {
    let mut stream = listener.accept().await.unwrap();
    let request: Value = peer::read(&mut stream).await.unwrap();
    assert_eq!(request["method"], method);
    (stream, request["id"].clone())
}

async fn reply((mut stream, id): (Stream, Value), mut frame: Value) {
    frame["id"] = id;
    stream
        .write_all(format!("{frame}\n").as_bytes())
        .await
        .unwrap();
}

fn agents(status: &str) -> Value {
    json!({"result":{"type":"agent_list","extra":true,"agents":[
        {"terminal_id":"private-terminal","agent_status":status,"extra":{}}
    ]}})
}

#[tokio::test]
async fn agent_observation_does_not_wait_for_ping_or_depend_on_its_result() {
    let dir = fixtures::tempdir();
    let endpoint = registration(dir.path(), "version.sock").endpoint;
    let listener = peer::listen(&endpoint);
    let mut c = controller(dir.path());
    c.scope_established = true;
    c.servers.insert(endpoint.clone(), Server::new(0, 0));
    let (tx, mut rx) = mpsc::channel(8);
    tokio::time::timeout(Duration::from_secs(5), async {
        c.schedule(0, &tx);
        reply(receive(&listener, "agent.list").await, agents("working")).await;
        c.result(rx.recv().await.unwrap(), 0);
        assert_eq!(c.observation(0).work, Work::Working);
        c.schedule(1, &tx);
        let pending = receive(&listener, "ping").await;

        // Advance the controller's poll clock while withholding the pong.
        c.schedule(2000, &tx);
        reply(receive(&listener, "agent.list").await, agents("future")).await;
        c.result(rx.recv().await.unwrap(), 2000);
        let observation = c.observation(2000);
        assert_eq!(observation.work, Work::Unknown);
        assert_eq!(observation.unknown_agents_observed, Some(1));
        assert_eq!(observation.servers_current, Some(1));
        assert_eq!(c.counters.snapshot_valid, 2);
        assert_eq!(c.counters.snapshot_failed, 0);
        reply(
            pending,
            json!({"error":{"code":"unsupported","message":"no ping"}}),
        )
        .await;
        // A failed ping leaves the version unset both before and after the
        // result is processed. Wait for that result before asserting its effects.
        while !c.version_jobs.is_empty() {
            tokio::task::yield_now().await;
            c.schedule(2001, &tx);
        }
        let status = c.status(2001);
        assert_eq!(status.observation.work, Work::Unknown);
        assert_eq!(status.observation.servers_current, Some(1));
        assert!(status.diagnostics.unwrap().issues.is_empty());
        assert_eq!(c.counters.snapshot_valid, 2);
        assert_eq!(c.counters.snapshot_failed, 0);

        c.schedule(4000, &tx);
        reply(receive(&listener, "agent.list").await, agents("idle")).await;
        c.result(rx.recv().await.unwrap(), 4000);
        assert!(
            c.version_jobs.is_empty(),
            "normal polls must not retry ping"
        );
        assert_eq!(c.observation(4000).work, Work::None);
        assert!(c.status(4000).diagnostics.unwrap().issues.is_empty());
        assert_eq!(c.counters.snapshot_valid, 3);
        assert_eq!(c.counters.snapshot_failed, 0);
        assert!(c.servers[&endpoint].version.is_none());

        c.wake(4001);
        c.schedule(4001, &tx);
        reply(receive(&listener, "agent.list").await, agents("working")).await;
        c.result(rx.recv().await.unwrap(), 4001);
        c.schedule(4002, &tx);
        reply(
            receive(&listener, "ping").await,
            json!({"result":{"type":"pong","version":"1.0"}}),
        )
        .await;
        while c.servers[&endpoint].version.is_none() {
            tokio::task::yield_now().await;
            c.schedule(4003, &tx);
        }
        assert_eq!(c.servers[&endpoint].version.as_deref(), Some("1.0"));
        assert_eq!(c.counters.snapshot_valid, 4);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_late_version_cannot_describe_a_recovered_server() {
    let dir = fixtures::tempdir();
    let endpoint = registration(dir.path(), "restart.sock").endpoint;
    let listener = peer::listen(&endpoint);
    let mut c = controller(dir.path());
    c.servers.insert(endpoint.clone(), Server::new(0, 0));
    let (tx, mut rx) = mpsc::channel(8);
    tokio::time::timeout(Duration::from_secs(5), async {
        c.schedule(0, &tx);
        reply(receive(&listener, "agent.list").await, agents("working")).await;
        c.result(rx.recv().await.unwrap(), 0);
        c.schedule(1, &tx);
        let original = receive(&listener, "ping").await;
        c.schedule(2000, &tx);
        reply(receive(&listener, "agent.list").await, json!({"error":{}})).await;
        c.result(rx.recv().await.unwrap(), 2000);
        assert_eq!(c.observation(2000).work, Work::Unknown);
        c.schedule(3000, &tx);
        reply(receive(&listener, "agent.list").await, agents("working")).await;
        c.result(rx.recv().await.unwrap(), 3000);
        c.schedule(3001, &tx);
        let current = receive(&listener, "ping").await;
        reply(original, json!({"result":{"type":"pong","version":"old"}})).await;
        // Deliver the first response after recovery, before the second pong.
        while c.version_jobs.len() > 1 {
            tokio::task::yield_now().await;
            c.schedule(3002, &tx);
        }
        assert!(c.servers[&endpoint].version.is_none());
        reply(current, json!({"result":{"type":"pong","version":"new"}})).await;
        while !c.version_jobs.is_empty() {
            tokio::task::yield_now().await;
            c.schedule(3003, &tx);
        }
        assert_eq!(c.servers[&endpoint].version.as_deref(), Some("new"));
        assert_eq!(c.counters.snapshot_failed, 1);
        assert_eq!(c.counters.snapshot_valid, 2);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_queued_pong_cannot_describe_a_readded_address() {
    let dir = fixtures::tempdir();
    let endpoint = registration(dir.path(), "alias.sock").endpoint;
    let listener = peer::listen(&endpoint);
    let mut c = controller(dir.path());
    let (tx, mut rx) = mpsc::channel(8);
    let mut config = c.config.snapshot();
    let mut configure = |c: &mut Controller, endpoints, now| {
        config.additional_endpoints = endpoints;
        std::fs::write(&c.paths.config, toml::to_string(&config).unwrap()).unwrap();
        c.config.reload().unwrap();
        c.reconcile_servers(now);
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        configure(&mut c, vec![endpoint.clone()], 0);
        c.schedule(0, &tx);
        reply(receive(&listener, "agent.list").await, agents("working")).await;
        c.result(rx.recv().await.unwrap(), 0);
        c.schedule(1, &tx);
        reply(
            receive(&listener, "ping").await,
            json!({"result":{"type":"pong","version":"old"}}),
        )
        .await;
        while !c.servers[&endpoint]
            .version_probe
            .as_ref()
            .unwrap()
            .is_finished()
        {
            tokio::task::yield_now().await;
        }
        configure(&mut c, vec![], 2);
        configure(&mut c, vec![endpoint.clone()], 3);
        c.servers
            .get_mut(&endpoint)
            .unwrap()
            .observation
            .commit(vec![], 3)
            .unwrap();
        c.probe_versions(3);
        assert!(c.servers[&endpoint].version.is_none());
        reply(
            receive(&listener, "ping").await,
            json!({"result":{"type":"pong","version":"new"}}),
        )
        .await;
        while !c.version_jobs.is_empty() {
            tokio::task::yield_now().await;
            c.probe_versions(4);
        }
        assert_eq!(c.servers[&endpoint].version.as_deref(), Some("new"));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn required_method_failures_are_distinct_private_and_clear_on_recovery() {
    let dir = fixtures::tempdir();
    let endpoint = registration(dir.path(), "private.sock").endpoint;
    let listener = peer::listen(&endpoint);
    let mut c = controller(dir.path());
    c.register_legacy(endpoint.clone(), 0).unwrap();
    let (tx, mut rx) = mpsc::channel(8);
    let rejected = json!({"error":{"code":"unknown_method","message":"/private/path"}});
    tokio::time::timeout(Duration::from_secs(5), async {
        for (now, agent, plugin, expected, work) in [
            (
                0,
                rejected.clone(),
                rejected,
                &["agent_list_rejected", "plugin_list_rejected"][..],
                Work::Unknown,
            ),
            (
                5000,
                json!({"result":{"type":"agent_list","agents":[{"terminal_id":"private"}]}}),
                json!({"result":{"type":"plugin_list","plugins":[{"enabled":"private"}]}}),
                &["agent_list_invalid", "plugin_list_invalid"],
                Work::Unknown,
            ),
            (
                10000,
                agents("working"),
                json!({"result":{"type":"plugin_list","plugins":[]}}),
                &[],
                Work::Working,
            ),
        ] {
            c.schedule(now, &tx);
            for _ in 0..2 {
                let mut stream = listener.accept().await.unwrap();
                let request: Value = peer::read(&mut stream).await.unwrap();
                let frame = match request["method"].as_str().unwrap() {
                    "agent.list" => &agent,
                    "plugin.list" => &plugin,
                    method => panic!("unexpected {method}"),
                };
                reply((stream, request["id"].clone()), frame.clone()).await;
                c.result(rx.recv().await.unwrap(), now);
            }
            let status = c.status(now);
            assert!(!serde_json::to_string(&status).unwrap().contains("private"));
            let issues = status.diagnostics.unwrap().issues;
            if expected.is_empty() {
                assert!(issues.is_empty(), "{issues:?}");
            }
            for &code in expected {
                assert!(issues.iter().any(|i| i.code == code), "{issues:?}");
            }
            assert_eq!(status.observation.work, work);
            assert_eq!(c.eligibility(now), (false, false));
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn after_wake_failed_enumeration_limits_coverage_not_direct_evidence() {
    for working in [true, false] {
        let dir = fixtures::tempdir();
        let mut c = controller(dir.path());
        c.config
            .apply_settings(ipc::SettingsPatch {
                linux_backend: Some("hypridle".into()),
                ..Default::default()
            })
            .unwrap();
        let cli = dir.path().join("herdr");
        std::fs::write(&cli, []).unwrap();
        let mut peers = vec![];
        for name in ["a", "b"] {
            let mut r = registration(dir.path(), name);
            r.herdr_bin = cli.clone();
            r.env.insert("HERDR_CONFIG_PATH".into(), name.into());
            r.plugin_root = dir.path().join(name).with_extension("plugin");
            peers.push((peer::listen(&r.endpoint), r.plugin_root.clone()));
            c.register(r, 0).unwrap();
        }
        let (native, mut commands) = mpsc::channel(4);
        c.power_event(backend::PowerEvent::Suspend, 1, &native);
        // Both session-list commands will fail, but the registered servers
        // are still reachable. Only A enables the plugin. Only B can have work.
        std::fs::remove_file(cli).unwrap();
        c.power_event(backend::PowerEvent::Resume, 2, &native);
        let (tx, mut rx) = mpsc::channel(4);
        tokio::time::timeout(Duration::from_secs(4), async {
            c.schedule(3, &tx);
            for (i, (listener, root)) in peers.iter().enumerate() {
                for _ in 0..2 {
                    let mut stream = listener.accept().await.unwrap();
                    let req: Value = peer::read(&mut stream).await.unwrap();
                    let frame = match req["method"].as_str().unwrap() {
                        "plugin.list" => json!({"result":{"type":"plugin_list","plugins":[{
                            "plugin_id":"herdr-idle-inhibitor", "enabled":i == 0, "plugin_root":root
                        }]}}),
                        "agent.list" => agents(if i == 1 && working { "working" } else { "idle" }),
                        method => panic!("unexpected method: {method}"),
                    };
                    reply((stream, req["id"].clone()), frame).await;
                    c.result(rx.recv().await.unwrap(), 4);
                    c.evaluate(4, &native);
                }
                if i == 0 {
                    assert!(
                        commands.try_recv().is_err(),
                        "eligibility alone is insufficient"
                    );
                }
            }
        })
        .await
        .unwrap();
        let status = c.status(4);
        let observed = status.observation;
        assert_eq!(c.counters.discovery_failures, 2);
        assert_eq!(c.counters.snapshot_resume, 2);
        assert_eq!(observed.servers_current, Some(2));
        assert!(!observed.complete);
        assert_eq!(observed.working_agents_observed, Some(u64::from(working)));
        assert_eq!(status.inhibition.desired, Some(working));
        if working {
            assert_eq!(observed.work, Work::Working);
            assert!(matches!(
                commands.try_recv(),
                Ok(NativeCommand::Acquire { .. })
            ));
        } else {
            assert_eq!(observed.work, Work::Unknown);
        }
        assert!(commands.try_recv().is_err());
    }
}

// Drive the controller's clock explicitly. Keep snapshot traffic out of
// the fixture so each connection witnesses an enabled-state check.
fn startup(dir: &std::path::Path) -> (Controller, String, Listener) {
    let mut c = controller(dir);
    let start = clock::now_ms();
    c.started = start;
    c.last_tick = start;
    c.revalidation_until = start + 5000;
    let r = registration(dir, "first.sock");
    let listener = peer::listen(&r.endpoint);
    let key = r.root_key();
    c.register(r, start).unwrap();
    c.roots.get_mut(&key).unwrap().legacy = true;
    (c, key, listener)
}

fn poll_roots(c: &mut Controller, elapsed: u64, tx: &mpsc::Sender<ResultEvent>) {
    for server in c.servers.values_mut() {
        server.due = u64::MAX;
    }
    c.schedule(c.started + elapsed, tx);
}

#[tokio::test]
async fn startup_retry_reuses_peer_order_and_preserves_the_ordinary_poll() {
    let dir = fixtures::tempdir();
    let (mut c, key, first) = startup(dir.path());
    let start = c.started;
    let b = registration(dir.path(), "second.sock");
    let second = peer::listen(&b.endpoint);
    c.register(b, start).unwrap();
    let (tx, mut rx) = mpsc::channel(8);
    tokio::time::timeout(Duration::from_secs(4), async {
        poll_roots(&mut c, 100, &tx);
        for peer in [&first, &second] {
            drop(receive(peer, "plugin.list").await);
        }
        c.result(rx.recv().await.unwrap(), start + 200);
        assert_eq!(c.eligibility(start + 200), (false, false));
        assert_eq!(c.roots[&key].last_check, Some(start + 200));
        assert!(c.root_jobs.is_empty());

        // A later hook sorts ahead of the second peer. It must neither
        // postpone the retry nor insert another socket into the saved round.
        let late = registration(dir.path(), "a.sock");
        let unexpected = peer::listen(&late.endpoint);
        c.register(late, start + 800).unwrap();
        poll_roots(&mut c, 1199, &tx);
        assert!(!c.roots[&key].busy);
        poll_roots(&mut c, 1200, &tx);
        assert!(c.roots[&key].busy, "missing startup retry");
        let second_request = tokio::select! {
            biased;
            _ = unexpected.accept() => panic!("retry contacted a later registration"),
            call = async {
                drop(receive(&first, "plugin.list").await);
                receive(&second, "plugin.list").await
            } => call,
        };
        let moved = dir.path().join("new");
        reply(
            second_request,
            json!({"result":{"type":"plugin_list","plugins":[{
                "plugin_id":"herdr-idle-inhibitor", "enabled":true, "plugin_root":moved,
                "source":{"resolved_commit":"abc","extra":true}
            }]}}),
        )
        .await;
        while c.roots[&key].busy {
            c.result(rx.recv().await.unwrap(), start + 1210);
        }
        assert_eq!(c.eligibility(start + 1210), (true, true));
        assert_eq!(c.roots[&key].registration.plugin_root, moved);
        assert!(!c.roots[&key].relinked);
        assert_eq!(c.roots[&key].last_check, Some(start + 200));
        assert_eq!(c.counters.discovery_attempts, 1);
        poll_roots(&mut c, 5099, &tx);
        assert!(!c.roots[&key].busy);
        poll_roots(&mut c, 5100, &tx);
        assert_eq!(c.counters.discovery_attempts, 2);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_path_change_only_forces_a_local_relink() {
    for managed in [false, true] {
        let dir = fixtures::tempdir();
        let (mut c, key, listener) = startup(dir.path());
        let start = c.started;
        let (tx, mut rx) = mpsc::channel(8);
        tokio::time::timeout(Duration::from_secs(4), async {
            poll_roots(&mut c, 100, &tx);
            let moved = dir.path().join("moved");
            let mut plugin =
                json!({"plugin_id":"herdr-idle-inhibitor", "enabled":true,"plugin_root":moved});
            if managed {
                plugin["source"] = json!({"kind":"github","extra":true});
            }
            reply(
                receive(&listener, "plugin.list").await,
                json!({"result":{"type":"plugin_list","plugins":[plugin]}}),
            )
            .await;
            while c.roots[&key].busy {
                c.result(rx.recv().await.unwrap(), start + 200);
            }
            assert_eq!(c.roots[&key].registration.plugin_root, moved);
            assert_eq!(c.roots[&key].relinked, !managed);
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn a_moved_disabled_installation_never_inherits_the_previous_paths_enablement() {
    let dir = fixtures::tempdir();
    let (mut c, key, listener) = startup(dir.path());
    let (tx, mut rx) = mpsc::channel(8);
    let moved = dir.path().join("new");
    tokio::time::timeout(Duration::from_secs(4), async {
        for (elapsed, path, enabled) in [(100, dir.path(), true), (5100, moved.as_path(), false)] {
            poll_roots(&mut c, elapsed, &tx);
            reply(
                receive(&listener, "plugin.list").await,
                json!({"result":{"type":"plugin_list","plugins":[{
                    "plugin_id":"herdr-idle-inhibitor", "enabled":enabled, "plugin_root":path
                }]}}),
            )
            .await;
            // A control request may be handled between any two results.
            while c.roots[&key].busy {
                c.result(rx.recv().await.unwrap(), c.started + elapsed + 1);
                assert!(!c.scan_eligible(&key, &moved));
            }
            assert_eq!(c.scan_eligible(&key, path), enabled);
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn switching_source_at_the_same_path_withdraws_a_staged_linked_build() {
    use super::membership::scan_update;
    use crate::runtime::cache;
    let dir = fixtures::tempdir();
    let (mut c, key, listener) = startup(dir.path());
    let start = c.started;
    let source = cache::installed(dir.path());
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::fs::write(&source, b"different bytes").unwrap();
    c.source_tracker = Some(SourceTracker::new(c.executable_digest.clone(), source));
    c.executable = dir.path().join("missing-helper");
    let (tx, mut rx) = mpsc::channel(8);
    let mut staged = None;
    tokio::time::timeout(Duration::from_secs(4), async {
        for (elapsed, managed) in [(100, false), (5100, true), (10100, false)] {
            // These are ordinary ticks, not an execution gap before the third poll.
            c.last_tick = start + elapsed;
            poll_roots(&mut c, elapsed, &tx);
            let metadata = managed.then(|| json!({"kind":"github"}));
            reply(
                receive(&listener, "plugin.list").await,
                json!({"result":{"type":"plugin_list","plugins":[{
                    "plugin_id":"herdr-idle-inhibitor", "enabled":true,
                    "plugin_root":dir.path(), "source":metadata
                }]}}),
            )
            .await;
            let now = start + elapsed + 50;
            while c.roots[&key].busy {
                c.result(rx.recv().await.unwrap(), now);
            }
            assert_eq!(c.counters.old_results_ignored, 0);
            if let Some(earlier) = staged.take() {
                c.result(earlier, now);
                assert!(
                    !c.paths.state.join("updates").exists(),
                    "launched a stale helper"
                );
            }
            let scan = scan_update(&mut c, now).await;
            let ResultEvent::Update { candidate, tracker } = &scan else {
                unreachable!()
            };
            assert_eq!(candidate.is_some(), !managed);
            if managed {
                assert_eq!(tracker.fingerprints_read(), 1, "re-read a GitHub build");
                c.result(scan, now);
            } else {
                staged = Some(scan);
            }
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_retry_finding_a_deferred_relink_preserves_the_regular_verification() {
    for enabled in [false, true] {
        let dir = fixtures::tempdir();
        let (mut c, key, listener) = startup(dir.path());
        let start = c.started;
        let moved = dir.path().join("published");
        // A publication can be known before any registration points to it.
        c.defer_update(moved.clone(), "b".repeat(64), start)
            .unwrap();
        let (tx, mut rx) = mpsc::channel(8);
        tokio::time::timeout(Duration::from_secs(4), async {
            poll_roots(&mut c, 100, &tx);
            drop(receive(&listener, "plugin.list").await);
            c.result(rx.recv().await.unwrap(), start + 200);
            poll_roots(&mut c, 1200, &tx);
            let response = |enabled: bool| {
                json!({"result":{"type":"plugin_list","plugins":[{
                    "plugin_id":"herdr-idle-inhibitor", "enabled":enabled, "plugin_root":moved
                }]}})
            };
            reply(receive(&listener, "plugin.list").await, response(enabled)).await;
            c.result(rx.recv().await.unwrap(), start + 1210);
            assert_eq!(c.eligibility(start + 1210), (enabled, enabled));
            assert_eq!(c.roots[&key].registration.plugin_root, moved);
            assert!(!c.roots[&key].eligible_for_update(&c.deferred_updates));
            poll_roots(&mut c, 1300, &tx);
            assert_eq!(c.counters.discovery_attempts, 1, "enabled={enabled}");
            if !enabled {
                assert!(c.retire_and_exit(start + 5000));
                return;
            }
            poll_roots(&mut c, 5100, &tx);
            assert_eq!(c.counters.discovery_attempts, 2);
            reply(receive(&listener, "plugin.list").await, response(true)).await;
            c.result(rx.recv().await.unwrap(), start + 5110);
            assert!(c.roots[&key].eligible_for_update(&c.deferred_updates));
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn an_expired_retry_cannot_block_or_finish_the_next_regular_check() {
    let dir = fixtures::tempdir();
    let (mut c, key, listener) = startup(dir.path());
    let start = c.started;
    let (tx, mut rx) = mpsc::channel(8);
    tokio::time::timeout(Duration::from_secs(4), async {
        poll_roots(&mut c, 0, &tx);
        drop(receive(&listener, "plugin.list").await);
        c.result(rx.recv().await.unwrap(), start + 100);

        // Another enabled installation keeps the monitor alive at five seconds.
        let other = registration(dir.path(), "other.sock").endpoint;
        let sibling = peer::listen(&other);
        c.register_legacy(other, start + 200).unwrap();
        poll_roots(&mut c, 200, &tx);
        let enabled = json!({"result":{"type":"plugin_list","plugins":[{
            "plugin_id":"herdr-idle-inhibitor", "enabled":true, "plugin_root":dir.path()
        }]}});
        reply(receive(&sibling, "plugin.list").await, enabled.clone()).await;
        while !c.root_jobs.is_empty() {
            c.result(rx.recv().await.unwrap(), start + 210);
        }
        poll_roots(&mut c, 1100, &tx);
        reply(receive(&listener, "plugin.list").await, enabled).await;
        let queued = rx.recv().await.unwrap();
        // The tick and the retry result are ready in the same select.
        poll_roots(&mut c, 5000, &tx);
        assert!(!c.retire_and_exit(start + 5000));
        assert_eq!(c.counters.discovery_attempts, 3);
        c.result(queued, start + 5000);
        assert!(c.roots[&key].busy);
        assert_eq!(c.roots[&key].enabled, None);
        assert_eq!(c.root_jobs.len(), 1);
        reply(
            receive(&listener, "plugin.list").await,
            json!({"result":{"type":"plugin_list","plugins":[]}}),
        )
        .await;
        c.result(rx.recv().await.unwrap(), start + 5010);
        assert_eq!(c.roots[&key].enabled, Some(false));
        assert!(c.root_jobs.is_empty());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn startup_retry_cannot_repeat_extend_exit_or_accept_late_or_pre_sleep_evidence() {
    for case in ["persistent", "late", "wake", "wake-before-retry"] {
        let dir = fixtures::tempdir();
        let (mut c, key, listener) = startup(dir.path());
        let start = c.started;
        let (tx, mut rx) = mpsc::channel(8);
        tokio::time::timeout(Duration::from_secs(4), async {
            poll_roots(&mut c, 100, &tx);
            drop(receive(&listener, "plugin.list").await);
            c.result(rx.recv().await.unwrap(), start + 200);
            if case == "wake-before-retry" {
                c.wake(start + 300);
                poll_roots(&mut c, 300, &tx);
                drop(receive(&listener, "plugin.list").await);
                c.result(rx.recv().await.unwrap(), start + 400);
                poll_roots(&mut c, 1400, &tx);
                assert!(!c.roots[&key].busy, "wake must not grant a startup retry");
                return;
            }
            poll_roots(&mut c, 1200, &tx);
            assert!(c.roots[&key].busy, "{case}: missing startup retry");
            let request = receive(&listener, "plugin.list").await;
            if case == "persistent" {
                drop(request);
                c.result(rx.recv().await.unwrap(), start + 1300);
                let r = c.roots[&key].registration.clone();
                c.register(r, start + 1400).unwrap();
                poll_roots(&mut c, 2300, &tx);
                assert!(!c.roots[&key].busy);
                assert!(c.retire_and_exit(start + 5000));
            } else {
                let moved = dir.path().join("stale");
                reply(
                    request,
                    json!({"result":{"type":"plugin_list","plugins":[{
                        "plugin_id":"herdr-idle-inhibitor", "enabled":true, "plugin_root":moved
                    }]}}),
                )
                .await;
                let queued = rx.recv().await.unwrap();
                let elapsed = if case == "wake" {
                    c.wake(start + 1300);
                    1400
                } else {
                    assert!(c.retire_and_exit(start + 5000));
                    5000
                };
                c.result(queued, start + elapsed);
                assert_eq!(c.roots[&key].registration.plugin_root, dir.path());
                assert!(!c.roots[&key].busy);
            }
            assert_eq!(c.eligibility(start + 5000), (false, false));
            assert_eq!(c.counters.discovery_attempts, 1);
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn startup_negative_api_error_or_late_failure_gets_no_extra_check() {
    for (frame, at) in [
        (
            Some(json!({"result":{"type":"plugin_list","plugins":[]}})),
            200,
        ),
        (
            Some(json!({"result":{"type":"plugin_list","plugins":[{
                "plugin_id":"herdr-idle-inhibitor","plugin_root":std::env::temp_dir(),"enabled":false
            }]}})),
            200,
        ),
        (
            Some(json!({"error":{"code":"unavailable","message":"refused"}})),
            200,
        ),
        (
            Some(json!({"result":{"type":"plugin_list","plugins":false}})),
            200,
        ),
        (None, 4000),
    ] {
        let dir = fixtures::tempdir();
        let (mut c, key, listener) = startup(dir.path());
        let start = c.started;
        let (tx, mut rx) = mpsc::channel(8);
        tokio::time::timeout(Duration::from_secs(4), async {
            poll_roots(&mut c, 100, &tx);
            let call = receive(&listener, "plugin.list").await;
            match frame {
                Some(response) => reply(call, response).await,
                None => drop(call),
            }
            while c.roots[&key].busy {
                c.result(rx.recv().await.unwrap(), start + at);
            }
            poll_roots(&mut c, at + 1000, &tx);
            assert!(!c.roots[&key].busy);
            assert_eq!(c.eligibility(start + at + 1000), (false, false));
            assert!(c.retire_and_exit(start + 5000));
        })
        .await
        .unwrap();
    }
}
