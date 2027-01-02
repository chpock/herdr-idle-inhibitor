use super::*;
use herdr_idle_inhibitor::{herdr::protocol::SocketId, runtime::cache};
use serde_json::json;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
};

async fn respond(listener: &UnixListener, method: &str, mut body: Value) {
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut line = String::new();
    BufReader::new(&mut stream)
        .read_line(&mut line)
        .await
        .unwrap();
    let request: Value = serde_json::from_str(&line).unwrap();
    if method == "GetStatus" {
        assert_eq!(
            request["operation"],
            json!({"type":"GetStatus","details":true})
        );
        body["request_id"] = request["request_id"].clone();
    } else {
        assert_eq!(request["method"], method);
        body = json!({"id":request["id"], "result":body});
    }
    stream
        .write_all(format!("{body}\n").as_bytes())
        .await
        .unwrap();
}

#[tokio::test]
async fn indicator_refresh_checks_the_installed_build_and_socket_instance() {
    let _serial = TEST_LOCK.lock().await;
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let home = tmp.path();
    let state = home.join("state");
    let config = home.join("profile b");
    let paths = paths_for(home, Some(&config), Some(&state), None);
    let root = home.join("linked checkout");
    let target = cache::installed(&root);
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    let binary = env!("CARGO_BIN_EXE_herdr-idle-inhibitor");
    fs::copy(binary, &target).unwrap();
    let socket = config.join("herdr/sessions/second/herdr.sock");
    fs::create_dir_all(socket.parent().unwrap()).unwrap();
    let mut server = UnixListener::bind(&socket).unwrap();
    let identity = SocketId::read(socket.to_str().unwrap()).unwrap();
    fs::create_dir_all(&paths.runtime).unwrap();
    let monitor = UnixListener::bind(&paths.endpoint).unwrap();
    let plugin = json!({"type":"plugin_list","plugins":[{"plugin_id":"herdr-idle-inhibitor","enabled":true,"plugin_root":root}]});
    let mut status = herdr_idle_inhibitor::status::Status::unavailable("unused", "unused");
    status.available = true;
    status.error = None;
    status.observation = herdr_idle_inhibitor::model::aggregate([].iter(), true, 0);
    let mut wire = json!(status);
    wire["monitor"] = json!({"instance_id":"test","pid":1,"app_version":"1","uptime_ms":20000,"snapshot_seq":1,"evaluated_at_unix_ms":1});
    wire["control"] = json!({"paused":false,"pause_persisted":true});
    wire["diagnostics"] = json!({"issues":[],"known_limitations":[],"counters":herdr_idle_inhibitor::model::Counters::default()});
    wire["inhibition"] = json!({"desired":true,"resource_owned":true,"reason":"working","backend":"hypridle-logind","request_state":"accepted","release_in_ms":null,"retention_remaining_ms":null,"last_error":null});
    let mut reply = json!({"protocol_version":1,"status":wire,"details":{"config":herdr_idle_inhibitor::runtime::config::Config::default(),"config_path":paths.config,"servers":[{"endpoint":socket,"socket_id":identity,"current":true}]}});
    let poll = async |server: &UnixListener, plugin: Value, answer: Option<Value>, label: &str| {
        // A shell startup file has redirected the tab's environment away from B.
        let mut cmd = tokio::process::Command::from(command(
            binary,
            home,
            &home.join("profile a"),
            &state,
            None,
        ));
        cmd.env(
            "HERDR_SOCKET_PATH",
            server.local_addr().unwrap().as_pathname().unwrap(),
        )
        .args(["status", "--indicator"])
        .kill_on_drop(true);
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                async {
                    let out = cmd.output().await.unwrap();
                    assert!(out.status.success(), "{out:?}");
                    assert_eq!(
                        String::from_utf8(out.stdout).unwrap(),
                        format!("☕ {label}\n")
                    );
                },
                async {
                    respond(server, "plugin.list", plugin).await;
                    if let Some(answer) = answer {
                        respond(&monitor, "GetStatus", answer).await;
                    }
                }
            );
        })
        .await
        .unwrap();
    };
    poll(&server, plugin.clone(), Some(reply.clone()), "ON").await;
    let mut invalid = reply.clone();
    invalid["status"]["available"] = json!("invalid");
    poll(&server, plugin.clone(), Some(invalid), "UNKNOWN").await;
    poll(&server, plugin.clone(), Some(reply.clone()), "ON").await;
    let mut disabled = plugin.clone();
    disabled["plugins"][0]["enabled"] = json!(false);
    poll(&server, disabled, None, "UNKNOWN").await;
    poll(&server, plugin.clone(), Some(reply.clone()), "ON").await;
    fs::remove_file(&socket).unwrap();
    server = UnixListener::bind(&socket).unwrap();
    poll(&server, plugin.clone(), Some(reply.clone()), "UNKNOWN").await;
    reply["details"]["servers"][0]["socket_id"] =
        json!(SocketId::read(socket.to_str().unwrap()).unwrap());
    poll(&server, plugin.clone(), Some(reply.clone()), "ON").await;
    fs::rename(&paths.endpoint, home.join("offline")).unwrap();
    poll(&server, plugin.clone(), None, "UNKNOWN").await;
    fs::rename(home.join("offline"), &paths.endpoint).unwrap();
    poll(&server, plugin.clone(), Some(reply.clone()), "ON").await;

    // The custom server has the same checkout. Its inherited profile, not
    // the checkout, selects a candidate; only membership permits a label.
    let custom_path = home.join("custom.sock");
    let custom = UnixListener::bind(&custom_path).unwrap();
    let other = paths_for(home, Some(&home.join("profile a")), Some(&state), None);
    fs::create_dir_all(&other.runtime).unwrap();
    fs::rename(&paths.endpoint, &other.endpoint).unwrap();
    poll(&custom, plugin.clone(), Some(reply.clone()), "UNKNOWN").await;
    let mut registered = reply.clone();
    registered["details"]["servers"][0]["endpoint"] = json!(custom_path);
    registered["details"]["servers"][0]["socket_id"] =
        json!(SocketId::read(custom_path.to_str().unwrap()).unwrap());
    poll(&custom, plugin.clone(), Some(registered), "ON").await;
    fs::rename(&other.endpoint, &paths.endpoint).unwrap();
    fs::remove_dir(other.runtime).unwrap();
    let moved = home.join("updated installation");
    fs::rename(&root, &moved).unwrap();
    let mut installed = plugin.clone();
    installed["plugins"][0]["plugin_root"] = json!(moved);
    poll(&server, plugin, None, "UNKNOWN").await;
    poll(&server, installed.clone(), Some(reply), "ON").await;
    let target = cache::installed(&moved);
    for script in [
        "echo '☕ ON'; exit 1",
        "echo noise; echo '☕ ON'",
        "exec sleep 10",
    ] {
        let tmp = moved.join("replacement");
        fs::write(&tmp, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&tmp, fs::metadata(&target).unwrap().permissions()).unwrap();
        fs::rename(tmp, &target).unwrap();
        poll(&server, installed.clone(), None, "UNKNOWN").await;
    }
    assert!(!state.exists());
    assert!(!paths.config.exists());
    fs::remove_dir_all(paths.runtime).unwrap();
}
