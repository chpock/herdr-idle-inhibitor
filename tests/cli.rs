#[path = "support/diagnostics.rs"]
mod diagnostics;
#[path = "support/tempdir.rs"]
mod fixtures;

use diagnostics::Diagnostics;
use herdr_idle_inhibitor::runtime::{
    ipc::{self, Operation},
    paths::Paths,
};
use std::{ffi::OsString, path::Path, process::Command, time::Duration};

#[cfg(windows)]
fn wait_for_contender_exit(children: &mut [std::process::Child]) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::{
        Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
        System::Threading::WaitForMultipleObjects,
    };
    let handles: Vec<_> = children
        .iter_mut()
        .filter_map(|child| {
            child
                .try_wait()
                .unwrap()
                .is_none()
                .then(|| child.as_raw_handle())
        })
        .collect();
    assert!(!handles.is_empty(), "all monitor contenders exited");
    let count = handles.len() as u32;
    // SAFETY: The test retains the four children and waits only on live handles.
    let result = unsafe { WaitForMultipleObjects(count, handles.as_ptr(), 0, 20) };
    assert!(
        result == WAIT_TIMEOUT || (WAIT_OBJECT_0..WAIT_OBJECT_0 + count).contains(&result),
        "waiting for monitor contenders: {}",
        std::io::Error::last_os_error()
    );
}

struct ScopedPathsEnvironment(Vec<(&'static str, Option<OsString>)>);

impl ScopedPathsEnvironment {
    fn install(home: &Path, config_home: &Path, state_home: &Path, plugin_config: &Path) -> Self {
        let names = [
            "HOME",
            "XDG_CONFIG_HOME",
            "XDG_STATE_HOME",
            "HERDR_PLUGIN_CONFIG_DIR",
            "HERDR_PLUGIN_STATE_DIR",
            "HERDR_IDLE_INHIBITOR_CONFIG",
            "HERDR_IDLE_INHIBITOR_STATE",
        ];
        let saved = names
            .into_iter()
            .map(|name| (name, std::env::var_os(name)))
            .collect();
        // The integration test uses one scoped environment and restores it on drop.
        unsafe {
            std::env::set_var("HOME", home);
            std::env::set_var("XDG_CONFIG_HOME", config_home);
            std::env::set_var("XDG_STATE_HOME", state_home);
            std::env::set_var("HERDR_PLUGIN_CONFIG_DIR", plugin_config);
            std::env::remove_var("HERDR_PLUGIN_STATE_DIR");
            std::env::remove_var("HERDR_IDLE_INHIBITOR_CONFIG");
            std::env::remove_var("HERDR_IDLE_INHIBITOR_STATE");
        }
        Self(saved)
    }
}

impl Drop for ScopedPathsEnvironment {
    fn drop(&mut self) {
        for (name, value) in &self.0 {
            unsafe {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn actual_status_is_read_only_and_concurrent_processes_have_one_owner() {
    let mut diagnostics = Diagnostics::new(fixtures::tempdir(), None);
    let directory = diagnostics.path().to_owned();
    let home = directory.join("home");
    let config_home = directory.join("config");
    let state_home = directory.join("state");
    let plugin_config = directory.join("plugin-config");
    let _paths_environment =
        ScopedPathsEnvironment::install(&home, &config_home, &state_home, &plugin_config);
    let binary = env!("CARGO_BIN_EXE_herdr-idle-inhibitor");
    let command = || {
        let mut c = Command::new(binary);
        for (k, _) in std::env::vars_os() {
            if k.to_string_lossy().starts_with("HERDR_") {
                c.env_remove(k);
            }
        }
        c.env("HOME", &home)
            .env("XDG_CONFIG_HOME", &config_home)
            .env("XDG_STATE_HOME", &state_home)
            .env("HERDR_PLUGIN_CONFIG_DIR", &plugin_config);
        c
    };
    for args in [vec!["status"], vec!["status", "--json", "--indicator"]] {
        assert_eq!(
            command().args(args).output().unwrap().status.code(),
            Some(2)
        );
    }
    let indicator = command().args(["status", "--indicator"]).output().unwrap();
    assert!(indicator.status.success(), "{indicator:?}");
    assert_eq!(indicator.stdout, "☕ UNKNOWN\n".as_bytes());
    assert!(indicator.stderr.is_empty());
    let before = command().args(["status", "--json"]).output().unwrap();
    diagnostics.record("initial_status", serde_json::json!({"exit":before.status.code(), "stdout":String::from_utf8_lossy(&before.stdout), "stderr":String::from_utf8_lossy(&before.stderr)}));
    assert_eq!(
        before.status.code(),
        Some(3),
        "This test requires no existing production monitor"
    );
    let value: serde_json::Value = serde_json::from_slice(&before.stdout).unwrap();
    assert_eq!(
        value["observation"]["working_agents_observed"],
        serde_json::Value::Null
    );
    assert_eq!(value["available"], false);
    assert!(!directory.as_path().join("config").exists());
    assert!(!directory.as_path().join("state").exists());
    #[cfg(unix)]
    {
        // A fully contextual SHOW must not bootstrap an owner; context is optional too.
        check_popup_open_path(directory.as_path(), &command);
        let after_show = command().args(["status", "--json"]).output().unwrap();
        assert_eq!(after_show.status.code(), Some(3));
        assert!(!directory.as_path().join("config").exists());
        assert!(!directory.as_path().join("state").exists());
        let without_registration = command()
            .arg("_open")
            .env("HERDR_BIN_PATH", "/usr/bin/true")
            .env_remove("HERDR_SOCKET_PATH")
            .env_remove("HERDR_PLUGIN_ROOT")
            .output()
            .unwrap();
        assert!(
            without_registration.status.success(),
            "{}",
            String::from_utf8_lossy(&without_registration.stderr)
        );
        assert!(!directory.as_path().join("config").exists());
        assert!(!directory.as_path().join("state").exists());
    }
    #[cfg(unix)]
    {
        // Herdr, not the monitor, owns the plugin settings directory.
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir(&plugin_config).unwrap();
        std::fs::set_permissions(&plugin_config, std::fs::Permissions::from_mode(0o750)).unwrap();
    }
    // Simulate another registry holding the shared publication lock. The
    // winning monitor must still serve requests before we release it.
    let bin = state_home.join("herdr/bin");
    std::fs::create_dir_all(&bin).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let publication = std::fs::File::create(bin.join(".herdr-idle-inhibitor.lock")).unwrap();
    publication.lock().unwrap();
    #[cfg(unix)]
    let mut exits = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child()).unwrap();
    for _ in 0..4 {
        diagnostics
            .spawn("monitor", command().arg("_serve"))
            .unwrap();
    }
    let endpoint = Paths::get().unwrap().endpoint;
    let mut attempts = 0;
    diagnostics.record("phase", serde_json::json!({"operation":"start four monitors; await one responding owner", "endpoint":endpoint,"deadline_seconds":5}));
    let startup = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            attempts += 1;
            match ipc::query(&endpoint, Operation::GetStatus { details: false }).await {
                Ok(reply) => {
                    diagnostics.record("status.last_reply", serde_json::json!(reply));
                    let owner = reply.status["monitor"]["pid"].as_u64().unwrap();
                    // A responsive socket need not mean all three losing
                    // processes have finished. Check their actual exit states.
                    let mut running = Vec::new();
                    for child in diagnostics.children_mut() {
                        if child.try_wait().unwrap().is_none() {
                            running.push(u64::from(child.id()));
                        }
                    }
                    if running == [owner] {
                        break;
                    }
                }
                Err(error) => diagnostics.record("status.last_error", serde_json::json!({"endpoint":endpoint,"code":error.code,"exit":error.exit,"attempt":attempts})),
            }
            // A losing child can exit before the winner starts serving. Retry
            // on an exit, or probe for readiness if no more children exit.
            #[cfg(unix)]
            let _ = tokio::time::timeout(Duration::from_millis(20), exits.recv()).await;
            #[cfg(windows)]
            wait_for_contender_exit(diagnostics.children_mut());
        }
    }).await;
    diagnostics.check(
        startup.is_ok(),
        "expected one responding child and three exits within 5 seconds",
    );
    let launcher = bin.join(herdr_idle_inhibitor::runtime::cache::FILENAME);
    assert!(!launcher.try_exists().unwrap());
    drop(publication);
    tokio::time::timeout(Duration::from_secs(5), async {
        while !launcher.try_exists().unwrap() {
            #[cfg(unix)]
            let _ = tokio::time::timeout(Duration::from_millis(20), exits.recv()).await;
            #[cfg(windows)]
            wait_for_contender_exit(diagnostics.children_mut());
        }
    })
    .await
    .expect("launcher was not published");
    assert_eq!(
        herdr_idle_inhibitor::runtime::cache::fingerprint(&launcher).unwrap(),
        herdr_idle_inhibitor::runtime::cache::fingerprint(Path::new(binary)).unwrap(),
        "the elected monitor must install a copy of the ordinary executable"
    );
    let installed_at = launcher.metadata().unwrap().modified().unwrap();
    for _ in 0..100 {
        let output = command().args(["status", "--json"]).output().unwrap();
        diagnostics.record("standalone_status", serde_json::json!({"exit":output.status.code(),"stdout":String::from_utf8_lossy(&output.stdout),"stderr":String::from_utf8_lossy(&output.stderr)}));
        assert_eq!(output.status.code(), Some(0));
        assert_eq!(output.stdout.iter().filter(|b| **b == b'\n').count(), 1);
        let v: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(v["observation"]["work"], "unknown");
        let counters = &v["diagnostics"]["counters"];
        for key in [
            "discovery_attempts",
            "snapshot_initial",
            "snapshot_poll",
            "snapshot_hook",
            "native_acquires",
            "native_releases",
        ] {
            assert_eq!(counters[key], 0, "status induced {key}");
        }
    }
    let missing = Command::new(&launcher)
        .env_remove("HERDR_SOCKET_PATH")
        .env("XDG_STATE_HOME", &state_home)
        .args(["status", "--indicator"])
        .output()
        .unwrap();
    assert!(missing.status.success());
    assert_eq!(missing.stdout, "☕ UNKNOWN\n".as_bytes());
    assert_eq!(
        launcher.metadata().unwrap().modified().unwrap(),
        installed_at
    );
    diagnostics.record(
        "phase",
        serde_json::json!("verify passive SHOW, explicit START and shared Pause"),
    );
    let paused = ipc::query(&endpoint, Operation::SetPaused { paused: true })
        .await
        .unwrap();
    assert_eq!(paused.status["control"]["paused"], true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = plugin_config.join("config.toml");
        let settings = std::fs::read_to_string(&path).unwrap();
        let saved = herdr_idle_inhibitor::runtime::config::Config::parse(&settings).unwrap();
        assert!(saved.paused);
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&plugin_config), 0o750);
        // The process umask may further restrict the default 0600 file.
        assert_eq!(mode(&path) & !0o600, 0);

        let before_popup = ipc::query(&endpoint, Operation::GetStatus { details: true })
            .await
            .unwrap();
        check_popup_open_path(directory.as_path(), &command);
        let after_popup = ipc::query(&endpoint, Operation::GetStatus { details: true })
            .await
            .unwrap();
        assert_eq!(after_popup.status["control"]["paused"], true);
        for key in [
            "hints_received",
            "discovery_attempts",
            "snapshot_initial",
            "snapshot_poll",
            "snapshot_hook",
            "native_acquires",
            "native_releases",
        ] {
            assert_eq!(
                after_popup.status["diagnostics"]["counters"][key],
                before_popup.status["diagnostics"]["counters"][key],
                "SHOW induced {key}"
            );
        }
        assert!(after_popup.details.unwrap().servers.is_empty());

        // Only the separately named START action may register and refresh this root.
        let manifest: toml::Value = toml::from_str(include_str!("../herdr-plugin.toml")).unwrap();
        let start = manifest["actions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|action| action["id"].as_str() == Some("start"))
            .expect("an explicit start action must be available independently of SHOW");
        let arguments = directory.as_path().join("popup-arguments");
        std::fs::remove_file(&arguments).unwrap();
        let _server = std::os::unix::net::UnixListener::bind(directory.join("herdr.sock")).unwrap();
        let _second = std::os::unix::net::UnixListener::bind(directory.join("new.sock")).unwrap();
        let started = command()
            .args(
                start["command"].as_array().unwrap()[1..]
                    .iter()
                    .map(|arg| arg.as_str().unwrap()),
            )
            .env("HERDR_BIN_PATH", directory.as_path().join("fake-herdr"))
            .env("HERDR_SOCKET_PATH", directory.as_path().join("herdr.sock"))
            .env("HERDR_PLUGIN_ROOT", directory.as_path())
            .output()
            .unwrap();
        assert!(
            started.status.success(),
            "{}",
            String::from_utf8_lossy(&started.stderr)
        );
        assert!(!arguments.exists(), "START opened the popup");
        let after_start = ipc::query(&endpoint, Operation::GetStatus { details: true })
            .await
            .unwrap();
        assert_eq!(after_start.status["control"]["paused"], true);
        assert_eq!(after_start.status["control"]["pause_persisted"], true);
        assert_eq!(
            after_start.status["diagnostics"]["counters"]["hints_received"],
            1
        );
        assert_eq!(
            after_start.status["diagnostics"]["counters"]["native_acquires"],
            0
        );
        assert_eq!(
            after_start.status["diagnostics"]["counters"]["native_releases"],
            0
        );
        let servers = after_start.details.unwrap().servers;
        assert_eq!(servers.len(), 1);
        assert_eq!(
            servers[0].endpoint,
            directory.join("herdr.sock").to_str().unwrap()
        );
        // Hooks are delivered to the live owner, never exported for replay.
        let paths = Paths::get().unwrap();
        let hook = |socket: &str| {
            let result = command()
                .arg("_ensure")
                .env("HERDR_BIN_PATH", directory.join("fake-herdr"))
                .env("HERDR_PLUGIN_ROOT", &directory)
                .env("HERDR_SOCKET_PATH", directory.join(socket))
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
        };
        hook("herdr.sock");
        assert!(!paths.runtime.join("pending").exists());
        hook("new.sock");
        hook("new.sock");
        let reply = ipc::query(&endpoint, Operation::GetStatus { details: true })
            .await
            .unwrap();
        let servers = reply.details.unwrap().servers;
        assert_eq!(servers.len(), 2);
        assert_eq!(
            servers
                .iter()
                .filter(|s| s.endpoint.ends_with("new.sock"))
                .count(),
            1
        );
        assert!(!paths.runtime.join("pending").exists());
    }
    diagnostics.record(
        "phase",
        serde_json::json!("terminate owned monitors; verify unavailable status"),
    );
    for child in diagnostics.children_mut() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let after = command().args(["status", "--json"]).output().unwrap();
    diagnostics.record("after_shutdown", serde_json::json!({"exit":after.status.code(),"stdout":String::from_utf8_lossy(&after.stdout),"stderr":String::from_utf8_lossy(&after.stderr)}));
    assert_eq!(after.status.code(), Some(3));
    #[cfg(unix)]
    {
        // A hook that nobody acknowledged must fail, not persist an address.
        let paths = Paths::get().unwrap();
        let _starting = herdr_idle_inhibitor::runtime::singleton::Owner::claim(paths.clone())
            .unwrap()
            .unwrap();
        let late = directory.join("late.sock");
        let hook = command()
            .arg("_ensure")
            .env("HERDR_BIN_PATH", directory.join("fake-herdr"))
            .env("HERDR_PLUGIN_ROOT", &directory)
            .env("HERDR_SOCKET_PATH", &late)
            .output()
            .unwrap();
        assert!(!hook.status.success());
        assert!(!paths.runtime.join("pending").exists());
    }
}

#[cfg(windows)]
#[test]
fn source_manifest_extensionless_windows_entrypoint_resolves_native_exe() {
    let binary = env!("CARGO_BIN_EXE_herdr-idle-inhibitor");
    let output = std::process::Command::new(binary.strip_suffix(".exe").unwrap())
        .arg("--version")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        format!("herdr-idle-inhibitor {}", env!("CARGO_PKG_VERSION"))
    );
}

#[cfg(unix)]
fn check_popup_open_path(directory: &std::path::Path, command: &impl Fn() -> Command) {
    use std::os::unix::fs::PermissionsExt;

    let herdr = directory.join("fake-herdr");
    let arguments = directory.join("popup-arguments");
    std::fs::write(
        &herdr,
        r#"#!/bin/sh
if [ "$1 $2 $3" != "plugin pane open" ]; then
    exit 1
fi
printf '%s\n' "$@" > "$POPUP_TEST_ARGUMENTS"
if [ "$#" -ne 7 ] || [ "$4" != "--plugin" ] || \
   [ "$5" != "herdr-idle-inhibitor" ] || [ "$6" != "--entrypoint" ] || \
   [ "$7" != "status" ]; then
    printf '%s\n' 'fixture: Herdr requires --plugin and --entrypoint' >&2
    exit 2
fi
if [ "$POPUP_TEST_EXIT" != "0" ]; then
    printf '%s\n' 'fixture: popup request rejected' >&2
fi
exit "$POPUP_TEST_EXIT"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&herdr, std::fs::Permissions::from_mode(0o700)).unwrap();
    let invoke = |exit: &str| {
        command()
            .arg("_open")
            .env("HERDR_BIN_PATH", &herdr)
            .env("HERDR_SOCKET_PATH", directory.join("herdr.sock"))
            .env("HERDR_PLUGIN_ROOT", directory)
            .env("POPUP_TEST_ARGUMENTS", &arguments)
            .env("POPUP_TEST_EXIT", exit)
            .output()
            .unwrap()
    };

    let success = invoke("0");
    assert!(
        success.status.success(),
        "{}",
        String::from_utf8_lossy(&success.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(&arguments)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        [
            "plugin",
            "pane",
            "open",
            "--plugin",
            "herdr-idle-inhibitor",
            "--entrypoint",
            "status",
        ]
    );

    let rejected = invoke("7");
    assert!(!rejected.status.success());
    let error = String::from_utf8(rejected.stderr).unwrap();
    assert!(error.contains("fixture: popup request rejected"), "{error}");
    assert!(
        error.contains("Herdr popup command failed (exit status: 7)"),
        "{error}"
    );
    assert!(!error.contains("another popup may be open"), "{error}");
    assert!(!error.contains("no Herdr UI is attached"), "{error}");

    // The file still passes registration validation, but its missing interpreter
    // makes process creation fail even when the test is run as root.
    std::fs::write(&herdr, "#!/herdr-popup-test-missing-interpreter\n").unwrap();
    let not_executable = invoke("0");
    assert!(!not_executable.status.success());
    let error = String::from_utf8(not_executable.stderr).unwrap();
    assert!(
        error.contains("Cannot execute Herdr popup command"),
        "{error}"
    );
    assert!(
        error.contains(&format!("os error {}", libc::ENOENT)),
        "{error}"
    );
}
