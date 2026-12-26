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
    let client = protocol::snapshot(&endpoint, Some("0.9.3".into()));
    let (_stream, result) = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        tokio::join!(server, client)
    })
    .await
    .expect("stalled request outlived the test deadline");
    let error = result.unwrap_err();
    assert!(error.is::<tokio::time::error::Elapsed>(), "{error:#}");
}

#[tokio::test]
async fn snapshots_ping_once_per_qualified_version_and_match_each_request() {
    use interprocess::local_socket::tokio::prelude::*;
    use serde_json::{Value, json};
    let dir = fixtures::tempdir();
    let endpoint = dir
        .path()
        .join("agents.sock")
        .to_string_lossy()
        .into_owned();
    let listener = peer::listen(&endpoint);
    let server = async {
        let mut ids = std::collections::BTreeSet::new();
        for method in ["ping", "agent.list", "agent.list"] {
            let mut stream = listener.accept().await.unwrap();
            let request: Value = peer::read(&mut stream).await.unwrap();
            assert_eq!(request["method"], method);
            assert_eq!(request["params"], json!({}));
            let id = request["id"].as_str().unwrap();
            assert!(ids.insert(id.to_owned()));
            let result = if method == "ping" {
                json!({"type":"pong","version":"0.9.3"})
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
        let (agents, version) = protocol::snapshot(&endpoint, None).await.unwrap();
        assert!(agents.is_empty());
        assert_eq!(version, "0.9.3");
        let (agents, version) = protocol::snapshot(&endpoint, Some(version)).await.unwrap();
        assert!(agents.is_empty());
        assert_eq!(version, "0.9.3");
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
    let server = async {
        for (listener, result) in [
            (registered, json!({"plugins":[]})),
            (discovered, json!({"type":"plugin_list","plugins":[]})),
        ] {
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
    let peers = [second, endpoint("unreachable.sock")];
    let (answer, ()) = tokio::time::timeout(std::time::Duration::from_secs(4), async {
        tokio::join!(protocol::installation(vec![first], &peers), server)
    })
    .await
    .unwrap();
    assert!(answer.unwrap().is_none());
    assert!(protocol::installation(vec![], &[]).await.is_err());
}
