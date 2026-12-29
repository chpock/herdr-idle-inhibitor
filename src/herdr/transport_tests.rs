use super::protocol;
use crate::{fixtures, local::read_frame, peer};
use tokio::io::AsyncWriteExt;
#[tokio::test]
async fn partial_oversized_and_non_utf8_frames_are_not_empty_observations() {
    for (bytes, limit) in [
        (b"{unfinished".as_slice(), 64),
        (b"0123456789\n".as_slice(), 4),
    ] {
        let (mut writer, mut reader) = tokio::io::duplex(64);
        writer.write_all(bytes).await.unwrap();
        drop(writer);
        assert!(read_frame(&mut reader, limit).await.is_err());
    }
    let (mut writer, mut reader) = tokio::io::duplex(64);
    writer.write_all(b"\xff\n").await.unwrap();
    drop(writer);
    let frame = read_frame(&mut reader, 64).await.unwrap().unwrap();
    assert!(protocol::parse_agents(&frame, "id").is_err());
    assert!(
        protocol::parse_agents(
            b"{\"id\":\"wrong\",\"result\":{\"type\":\"agent_list\",\"agents\":[]}}",
            "id"
        )
        .is_err()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_reused_hook_address_cannot_receive_observations_or_start() {
    use interprocess::local_socket::tokio::prelude::*;
    let dir = fixtures::tempdir();
    let path = dir.path().join("custom.sock");
    let address = path.to_string_lossy().into_owned();
    let first = peer::listen(&address);
    let registered = protocol::Peer::capture(address.clone());
    std::fs::remove_file(&path).unwrap();
    let other = peer::listen(&address);
    assert_eq!(
        protocol::snapshot(&registered).await.unwrap_err(),
        protocol::Failure::Absent
    );
    assert!(
        protocol::installation(std::slice::from_ref(&registered))
            .await
            .is_err()
    );
    assert!(protocol::endpoint_plugin(&registered).await.is_err());
    assert!(protocol::start_monitor(&registered).await.is_err());
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), other.accept())
            .await
            .is_err()
    );
    drop(first);
}
#[tokio::test]
async fn stalled_native_peer_is_bounded_by_request_deadline() {
    use interprocess::local_socket::tokio::prelude::*;
    let dir = fixtures::tempdir();
    let endpoint = dir.path().join("stall.sock").to_string_lossy().into_owned();
    let listener = peer::listen(&endpoint);
    let server = async {
        let mut stream = listener.accept().await.unwrap();
        let request: serde_json::Value = peer::read(&mut stream).await.unwrap();
        assert_eq!(request["method"], "agent.list");
        // Keep the peer connected without replying until the client finishes.
        stream
    };
    let endpoint = protocol::Peer::capture(endpoint);
    let client = protocol::snapshot(&endpoint);
    let (_stream, result) = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        tokio::join!(server, client)
    })
    .await
    .expect("stalled request outlived the test deadline");
    assert_eq!(result.unwrap_err(), protocol::Failure::Timeout);
}

#[tokio::test]
async fn snapshots_and_diagnostic_ping_match_independent_requests() {
    use interprocess::local_socket::tokio::prelude::*;
    use serde_json::{Value, json};
    let dir = fixtures::tempdir();
    let endpoint = dir
        .path()
        .join("agents.sock")
        .to_string_lossy()
        .into_owned();
    let listener = peer::listen(&endpoint);
    let endpoint = protocol::Peer::capture(endpoint);
    let server = async {
        let mut ids = std::collections::BTreeSet::new();
        for method in ["agent.list", "ping", "agent.list"] {
            let mut stream = listener.accept().await.unwrap();
            let request: Value = peer::read(&mut stream).await.unwrap();
            assert_eq!(request["method"], method);
            assert_eq!(request["params"], json!({}));
            let id = request["id"].as_str().unwrap();
            assert!(ids.insert(id.to_owned()));
            let result = if method == "ping" {
                json!({"type":"pong","version":"0.9.5","protocol":22})
            } else {
                json!({"type":"agent_list","agents":[]})
            };
            let reply = json!({"id": id, "result": result});
            stream
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
        }
    };
    let client = async {
        assert!(protocol::snapshot(&endpoint).await.unwrap().is_empty());
        assert_eq!(protocol::version(&endpoint).await.as_deref(), Some("0.9.5"));
        assert!(protocol::snapshot(&endpoint).await.unwrap().is_empty());
    };
    tokio::time::timeout(std::time::Duration::from_secs(4), async {
        tokio::join!(client, server)
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn discovery_retries_malformed_replies_but_stops_on_a_valid_empty_list() {
    use interprocess::local_socket::tokio::prelude::*;
    use serde_json::{Value, json};
    let dir = fixtures::tempdir();
    let endpoint = |name| dir.path().join(name).to_string_lossy().into_owned();
    let first = endpoint("registered.sock");
    let second = endpoint("discovered.sock");
    let registered = peer::listen(&first);
    let discovered = peer::listen(&second);
    let peers = [first, second, endpoint("unreachable.sock")].map(protocol::Peer::capture);
    let invalid_path = json!({"type":"plugin_list","plugins":[{
        "plugin_id":"herdr-idle-inhibitor", "enabled":true, "plugin_root":"relative",
        "source":{"resolved_commit":{"new_format":true}}
    }]});
    let enabled = json!({"type":"plugin_list","plugins":[{
        "plugin_id":"herdr-idle-inhibitor", "enabled":true, "plugin_root":dir.path()
    }]});
    for (malformed, fallback, expected) in [
        (
            json!({"plugins":[]}),
            json!({"type":"plugin_list","plugins":[]}),
            None,
        ),
        (invalid_path, enabled, Some((dir.path().to_owned(), true))),
    ] {
        let server = async {
            for (listener, result) in [(&registered, malformed), (&discovered, fallback)] {
                let mut stream = listener.accept().await.unwrap();
                let request: Value = peer::read(&mut stream).await.unwrap();
                assert_eq!(request["method"], "plugin.list");
                let reply = json!({"id":request["id"], "result":result});
                stream
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
            }
        };
        let client = async {
            let answer = protocol::installation(&peers).await;
            assert_eq!(
                answer.map(|entry| entry.map(|i| (i.path, i.enabled))),
                Ok(expected)
            );
        };
        tokio::time::timeout(std::time::Duration::from_secs(4), async {
            tokio::join!(client, server)
        })
        .await
        .unwrap();
    }
    assert!(protocol::installation(&[]).await.is_err());
}
