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
