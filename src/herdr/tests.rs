use super::protocol::{Failure, endpoint_plugin, parse_agents, parse_ping, parse_plugins};
use crate::peer;
use interprocess::local_socket::tokio::prelude::*;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

#[test]
fn strict_envelope_and_minimal_dto() {
    let good=br#"{"id":"x","result":{"type":"agent_list","agents":[{"terminal_id":"t","agent_status":"working","title":"discard","tokens":123}]}}"#;
    assert_eq!(parse_agents(good, "x").unwrap().len(), 1);
    for bad in [
        br#"{"id":"wrong","result":{"type":"agent_list","agents":[]}}"#.as_slice(),
        br#"{"id":"x","result":{"type":"agent_list"}}"#,
        br#"{"id":"x","result":{"type":"agent_list","agents":[{"terminal_id":"t"}]}}"#,
        br#"{"id":"x","error":{"code":"bad","message":"secret"}}"#,
        br#"{"id":"x","error":{"code":"unsupported","message":"no"},"result":{"type":"agent_list","agents":[]}}"#,
        br#"{"id":"x","error":null,"result":{"type":"agent_list","agents":[]}}"#,
        br#"{"id":"x","result":{"type":"agent_list","agents":[{"agent_status":"working"}]}}"#,
        br#"{"id":"x","result":{"type":"agent_list","agents":[{"terminal_id":1,"agent_status":"working"}]}}"#,
        br#"{"id":"x","result":{"type":"agent_list","agents":[{"terminal_id":"t","agent_status":false}]}}"#,
    ] {
        assert!(parse_agents(bad, "x").is_err());
    }
    assert!(parse_plugins(br#"{"id":"p","result":{"type":"plugin_list","plugins":[{"plugin_id":"herdr-idle-inhibitor","enabled":true,"plugin_root":"/test"}]}}"#,"p").unwrap()[0].enabled);
}

#[test]
fn only_a_well_formed_error_is_a_herdr_rejection() {
    let failure = |error| {
        let bytes = serde_json::to_vec(&json!({"id":"x","error":error})).unwrap();
        parse_agents(&bytes, "x").unwrap_err()
    };
    assert_eq!(
        failure(json!({"code":"unknown_method","message":"private","extra":true})),
        Failure::Rejected
    );
    for error in [
        json!(true),
        json!("bad"),
        json!(["bad", "message"]),
        json!({}),
        json!({"code":1,"message":"private"}),
        json!({"code":"bad"}),
        json!({"message":"private"}),
        json!({"code":"bad","message":false}),
    ] {
        assert_eq!(failure(error), Failure::Invalid);
    }
}

#[test]
fn lists_must_identify_fields_by_name_not_position() {
    let agent = br#"{"id":"x","result":{"type":"agent_list","agents":[["t","working"]]}}"#;
    let plugin = br#"{"id":"x","result":{"type":"plugin_list","plugins":[["herdr-idle-inhibitor",true,"/root"]]}}"#;
    assert!(parse_agents(agent, "x").is_err());
    assert!(parse_plugins(plugin, "x").is_err());
    assert!(parse_agents(br#"["x",{"type":"agent_list","agents":[]},null]"#, "x").is_err());
    assert!(parse_agents(br#"{"id":"x","result":["agent_list",[]]}"#, "x").is_err());
}

#[test]
fn discovery_requires_a_matching_typed_plugin_list_even_when_empty() {
    let empty = br#"{"id":"p","result":{"type":"plugin_list","plugins":[]}}"#;
    assert!(parse_plugins(empty, "p").unwrap().is_empty());
    assert!(parse_plugins(empty, "wrong").is_err());
    assert!(parse_plugins(br#"{"id":"p","result":{"plugins":[]}}"#, "p").is_err());
    assert!(parse_plugins(br#"{"id":"p","error":{}}"#, "p").is_err());
    assert!(
        parse_plugins(
            br#"{"id":"p","error":{},"result":{"type":"plugin_list","plugins":[]}}"#,
            "p"
        )
        .is_err()
    );
    let disabled = br#"{"id":"p","result":{"type":"plugin_list","plugins":[{"plugin_id":"herdr-idle-inhibitor","plugin_root":"/root","enabled":false}]}}"#;
    assert!(!parse_plugins(disabled, "p").unwrap()[0].enabled);
}

#[test]
fn monitoring_requires_registry_fields_but_not_publication_metadata() {
    let frame = |plugin: Value| {
        serde_json::to_vec(&json!({"id":"p","extension":true,
            "result":{"type":"plugin_list","plugins":[plugin],"next":[]}}))
        .unwrap()
    };
    let plugin = json!({"plugin_id":"herdr-idle-inhibitor","plugin_root":"/root",
        "enabled":true,"source":{"resolved_commit":{"new_format":true},"installed_unix_ms":"unknown"}});
    assert!(parse_plugins(&frame(plugin.clone()), "p").unwrap()[0].enabled);
    for (source, managed) in [
        (json!({"kind": "github", "extra": true}), true),
        (json!({"resolved_commit": "abc", "extra": true}), true),
        (json!(null), false),
        (json!("not an object"), false),
        (json!(["abc"]), false),
        (json!({"kind": 1, "resolved_commit": false}), false),
        (json!({"resolved_commit": ""}), false),
    ] {
        let mut record = plugin.clone();
        record["source"] = source;
        assert_eq!(
            parse_plugins(&frame(record), "p").unwrap()[0].managed,
            managed
        );
    }
    for key in ["plugin_id", "enabled", "plugin_root"] {
        let mut bad = plugin.clone();
        bad.as_object_mut().unwrap().remove(key);
        assert!(
            parse_plugins(&frame(bad.clone()), "p").is_err(),
            "missing {key}"
        );
        bad[key] = json!(123);
        assert!(parse_plugins(&frame(bad), "p").is_err(), "mistyped {key}");
    }
}
#[tokio::test]
async fn bounded_framing_distinguishes_empty_and_truncated() {
    use crate::local::read_frame;
    assert_eq!(read_frame(&mut &b""[..], 32).await.unwrap(), None);
    assert!(read_frame(&mut &b"{}"[..], 32).await.is_err());
    assert!(read_frame(&mut &b"123456\n"[..], 4).await.is_err());
    assert_eq!(
        read_frame(&mut &b"{}\n"[..], 32).await.unwrap(),
        Some(b"{}".to_vec())
    );
}

#[test]
fn root_discovery_removes_inherited_custom_xdg_for_default_root() {
    use std::{collections::BTreeMap, path::Path};
    let env = BTreeMap::from([("HOME".into(), "/default-home".into())]);
    let command =
        super::discovery::root_command(Path::new("herdr"), &["session", "list", "--json"], &env);
    let values: BTreeMap<_, _> = command
        .as_std()
        .get_envs()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.map(|v| v.to_string_lossy().into_owned()),
            )
        })
        .collect();
    assert_eq!(values.get("XDG_CONFIG_HOME"), Some(&None));
    assert_eq!(values.get("HOME"), Some(&Some("/default-home".into())));
    assert_eq!(values.get("HERDR_CONFIG_PATH"), Some(&None));
    // Any custom XDG_CONFIG_HOME inherited from the owner is explicitly unset.
}

#[test]
fn reported_version_is_display_metadata_not_a_compatibility_rule() {
    for version in ["0.9.2", "0.9.3", "0.9.5", "1.0.0", "next+local"] {
        let frame = json!({"id":"ping","result":{"type":"pong","version":version,
            "protocol":999,"capabilities":{"new":true}}});
        assert_eq!(
            parse_ping(frame.to_string().as_bytes(), "ping").unwrap(),
            version
        );
    }
    for frame in [
        json!({"id":"other","result":{"type":"pong","version":"0.9.3"}}),
        json!({"id":"ping","result":{"type":"other","version":"0.9.3"}}),
        json!({"id":"ping","result":{"type":"pong"}}),
        json!({"id":"ping","result":{"type":"pong","version":2}}),
        json!({"id":"ping","result":{"type":"pong","version":""}}),
        json!({"id":"ping","result":{"type":"pong","version":"bad\u{1b}[0m"}}),
        json!({"id":"ping","result":{"type":"pong","version":"x".repeat(4096)}}),
    ] {
        assert!(parse_ping(frame.to_string().as_bytes(), "ping").is_err());
    }
}

#[tokio::test]
async fn direct_publication_checks_id_and_error_without_requiring_a_result_tag() {
    let dir = crate::fixtures::tempdir();
    let endpoint = dir
        .path()
        .join("direct.sock")
        .to_string_lossy()
        .into_owned();
    let listener = peer::listen(&endpoint);
    let endpoint = super::protocol::Peer::capture(endpoint);
    let root = dir.path().to_str().unwrap();
    let plugin = json!({"plugin_id":"herdr-idle-inhibitor","enabled":false,"plugin_root":root,
        "source":{"resolved_commit":"abc","extra":true}});
    let mut relative = plugin.clone();
    relative["plugin_root"] = json!("relative");
    let mut positional_source = plugin.clone();
    positional_source["source"] = json!(["abc"]);
    let mut invalid_stamp = plugin.clone();
    invalid_stamp["source"]["installed_unix_ms"] = json!(-1);
    let mut github_without_revision = plugin.clone();
    github_without_revision["source"] = json!({"kind":"github", "installed_unix_ms":42});
    for (mut reply, valid) in [
        (
            json!({"result":{"plugins":[{"plugin_id":"other","enabled":true,"plugin_root":root},plugin]}}),
            true,
        ),
        (json!({"result":{"plugins":[]}}), true),
        (json!({"id":"wrong","result":{"plugins":[]}}), false),
        (json!({"error":null,"result":{"plugins":[]}}), false),
        (
            json!({"result":{"plugins":[["herdr-idle-inhibitor",false,root]]}}),
            false,
        ),
        (json!({"result":{"plugins":[positional_source]}}), false),
        (json!({"result":{"plugins":[invalid_stamp]}}), false),
        (
            json!({"result":{"plugins":[github_without_revision]}}),
            false,
        ),
        (json!({"result":{"plugins":[relative]}}), false),
    ] {
        let client = endpoint_plugin(&endpoint);
        let peer = async {
            let mut stream = listener.accept().await.unwrap();
            let request: Value = peer::read(&mut stream).await.unwrap();
            assert_eq!(request["method"], "plugin.list");
            assert_eq!(
                request["params"],
                json!({"plugin_id":"herdr-idle-inhibitor"})
            );
            if reply.get("id").is_none() {
                reply["id"] = request["id"].clone();
            }
            stream
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            tokio::join!(client, peer)
        })
        .await
        .unwrap();
        if !valid {
            assert!(result.is_err(), "accepted malformed publication: {reply}");
        } else if reply["result"]["plugins"] == json!([]) {
            assert!(result.unwrap().is_none());
        } else {
            let matched = result.unwrap().unwrap();
            assert!(!matched.enabled);
            assert_eq!(matched.plugin_root, root);
            assert_eq!(
                matched.source.unwrap().resolved_commit.as_deref(),
                Some("abc")
            );
        }
    }
}
