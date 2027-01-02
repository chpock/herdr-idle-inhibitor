#![cfg(target_os = "linux")]

#[path = "integration/indicator.rs"]
mod indicator;
use herdr_idle_inhibitor::runtime::{
    ipc::{self, Operation},
    paths::Paths,
};
use serde_json::Value;
use std::{
    env,
    ffi::OsString,
    fs,
    path::Path,
    process::{Child, Command, Output, Stdio},
    time::Duration,
};

static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct SavedPathsEnvironment(Vec<(&'static str, Option<OsString>)>);

impl SavedPathsEnvironment {
    fn install(
        home: &Path,
        config_home: Option<&Path>,
        state_home: Option<&Path>,
        plugin_config: Option<&Path>,
    ) -> Self {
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
            .map(|name| (name, env::var_os(name)))
            .collect();

        // These tests serialize their short environment change and restore it on drop.
        unsafe {
            env::set_var("HOME", home);
            match config_home {
                Some(path) => env::set_var("XDG_CONFIG_HOME", path),
                None => env::remove_var("XDG_CONFIG_HOME"),
            }
            match state_home {
                Some(path) => env::set_var("XDG_STATE_HOME", path),
                None => env::remove_var("XDG_STATE_HOME"),
            }
            match plugin_config {
                Some(path) => env::set_var("HERDR_PLUGIN_CONFIG_DIR", path),
                None => env::remove_var("HERDR_PLUGIN_CONFIG_DIR"),
            }
            env::remove_var("HERDR_PLUGIN_STATE_DIR");
            env::remove_var("HERDR_IDLE_INHIBITOR_CONFIG");
            env::remove_var("HERDR_IDLE_INHIBITOR_STATE");
        }
        Self(saved)
    }
}

impl Drop for SavedPathsEnvironment {
    fn drop(&mut self) {
        for (name, value) in &self.0 {
            unsafe {
                match value {
                    Some(value) => env::set_var(name, value),
                    None => env::remove_var(name),
                }
            }
        }
    }
}

fn paths_for(
    home: &Path,
    config_home: Option<&Path>,
    state_home: Option<&Path>,
    plugin_config: Option<&Path>,
) -> Paths {
    let _environment = SavedPathsEnvironment::install(home, config_home, state_home, plugin_config);
    Paths::get().unwrap()
}

fn herdr_app_dir() -> &'static str {
    "herdr"
}

fn command(
    binary: &str,
    home: &Path,
    config_home: &Path,
    state_home: &Path,
    plugin_config: Option<&Path>,
) -> Command {
    let mut command = Command::new(binary);
    for (name, _) in env::vars_os() {
        if name.to_string_lossy().starts_with("HERDR_") {
            command.env_remove(name);
        }
    }
    command
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", config_home)
        .env("XDG_STATE_HOME", state_home);
    if let Some(path) = plugin_config {
        command.env("HERDR_PLUGIN_CONFIG_DIR", path);
    }
    command
}

struct Monitors(Vec<Child>);

impl Monitors {
    fn new() -> Self {
        Self(Vec::new())
    }

    fn start(
        &mut self,
        binary: &str,
        home: &Path,
        config_home: &Path,
        state_home: &Path,
        plugin_config: Option<&Path>,
    ) -> usize {
        let child = command(binary, home, config_home, state_home, plugin_config)
            .arg("_serve")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        self.0.push(child);
        self.0.len() - 1
    }
}

impl Drop for Monitors {
    fn drop(&mut self) {
        for child in &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

async fn status(
    binary: &str,
    home: &Path,
    config_home: &Path,
    state_home: &Path,
    plugin_config: Option<&Path>,
) -> (i32, Value) {
    let mut command = tokio::process::Command::from(command(
        binary,
        home,
        config_home,
        state_home,
        plugin_config,
    ));
    let output = tokio::time::timeout(
        Duration::from_secs(5),
        command
            .args(["status", "--json"])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("status command did not exit")
    .unwrap();
    parse_status(output)
}

fn parse_status(output: Output) -> (i32, Value) {
    let code = output.status.code().unwrap_or(255);
    let value = serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "status output was not JSON (exit {code}): {error}; stdout={:?}; stderr={:?}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    (code, value)
}

async fn wait_until_available(
    binary: &str,
    home: &Path,
    config_home: &Path,
    state_home: &Path,
    plugin_config: Option<&Path>,
    child: &mut Child,
) -> Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (code, value) = status(binary, home, config_home, state_home, plugin_config).await;
            if code == 0 {
                assert_eq!(value["monitor"]["pid"], child.id());
                return value;
            }
            // Subscribe after the status process has exited. An early monitor
            // exit wakes us, but readiness still requires a successful query.
            let mut exits =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child()).unwrap();
            assert!(
                child.try_wait().unwrap().is_none(),
                "monitor exited before its selected registry became available"
            );
            let _ = tokio::time::timeout(Duration::from_millis(20), exits.recv()).await;
        }
    })
    .await
    .expect("monitor did not become available")
}

fn write_config(directory: &Path, paused: bool) {
    fs::create_dir_all(directory).unwrap();
    fs::write(
        directory.join("config.toml"),
        format!("paused = {paused}\n"),
    )
    .unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn explicit_plugin_config_controls_settings_and_status() {
    let _serial = TEST_LOCK.lock().await;
    let fixture = tempfile::Builder::new()
        .prefix("herdr-scope-config-")
        .tempdir_in(fs::canonicalize("/tmp").unwrap())
        .unwrap();
    let home = fixture.path().join("home");
    let config_home = fixture.path().join("config-home");
    let state_home = fixture.path().join("state-home");
    let registry = fixture.path().join("selected-registry");
    write_config(&registry, true);
    write_config(&config_home.join("herdr-idle-inhibitor"), false);

    let paths = paths_for(
        &home,
        Some(&config_home),
        Some(&state_home),
        Some(&registry),
    );
    let binary = env!("CARGO_BIN_EXE_herdr-idle-inhibitor");
    let mut monitors = Monitors::new();
    let owner = monitors.start(binary, &home, &config_home, &state_home, Some(&registry));
    let value = wait_until_available(
        binary,
        &home,
        &config_home,
        &state_home,
        Some(&registry),
        &mut monitors.0[owner],
    )
    .await;

    assert_eq!(
        value["control"]["paused"], true,
        "the monitor must read config.toml in HERDR_PLUGIN_CONFIG_DIR, not the prior standalone file"
    );
    let reply = ipc::query(&paths.endpoint, Operation::GetStatus { details: true })
        .await
        .unwrap();
    assert_eq!(
        reply.details.unwrap().config_path,
        paths.config.to_string_lossy()
    );
    assert_eq!(
        paths.config,
        fs::canonicalize(&registry).unwrap().join("config.toml")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn status_selects_one_registry_and_shared_state_is_scoped_by_config_root() {
    let _serial = TEST_LOCK.lock().await;
    let fixture = tempfile::Builder::new()
        .prefix("herdr-scope-routing-")
        .tempdir_in(fs::canonicalize("/tmp").unwrap())
        .unwrap();
    let home = fixture.path().join("home");
    let config_home = fixture.path().join("config-home");
    let state_home = fixture.path().join("state-home");
    let custom_registry = fixture.path().join("custom-registry");
    let default_registry = config_home
        .join(herdr_app_dir())
        .join("plugins/config/herdr-idle-inhibitor");
    write_config(&custom_registry, true);
    write_config(&default_registry, false);

    let alias = fixture.path().join("custom-registry-alias");
    std::os::unix::fs::symlink(&custom_registry, &alias).unwrap();
    let child = custom_registry.join("child");
    fs::create_dir(&child).unwrap();
    let via_child = fixture.path().join("child-alias");
    std::os::unix::fs::symlink(&child, &via_child).unwrap();
    let via_parent = paths_for(
        &home,
        Some(&config_home),
        Some(&state_home),
        Some(&via_child.join("..")),
    );
    let custom_paths = paths_for(
        &home,
        Some(&config_home),
        Some(&state_home),
        Some(&custom_registry),
    );
    let alias_paths = paths_for(&home, Some(&config_home), Some(&state_home), Some(&alias));
    assert_eq!(via_parent.endpoint, custom_paths.endpoint);
    assert_eq!(via_parent.config, custom_paths.config);
    let default_paths = paths_for(&home, Some(&config_home), Some(&state_home), None);
    let binary = env!("CARGO_BIN_EXE_herdr-idle-inhibitor");
    let mut monitors = Monitors::new();

    let custom_owner = monitors.start(
        binary,
        &home,
        &config_home,
        &state_home,
        Some(&custom_registry),
    );
    let custom_status = wait_until_available(
        binary,
        &home,
        &config_home,
        &state_home,
        Some(&custom_registry),
        &mut monitors.0[custom_owner],
    )
    .await;

    let (default_exit, _) = status(binary, &home, &config_home, &state_home, None).await;
    assert_eq!(
        default_exit, 3,
        "the default registry must not route to a monitor owned by a different explicit registry"
    );
    assert!(
        !default_paths.state.exists(),
        "a read-only status query must not create the unselected registry state directory"
    );

    let default_owner = monitors.start(binary, &home, &config_home, &state_home, None);
    let default_status = wait_until_available(
        binary,
        &home,
        &config_home,
        &state_home,
        None,
        &mut monitors.0[default_owner],
    )
    .await;
    let (alias_exit, alias_status) =
        status(binary, &home, &config_home, &state_home, Some(&alias)).await;
    assert_eq!(alias_exit, 0);
    assert_eq!(
        alias_status["monitor"]["pid"],
        custom_status["monitor"]["pid"]
    );
    assert_eq!(default_status["control"]["paused"], false);
    assert_eq!(custom_status["control"]["paused"], true);
    assert_ne!(
        default_status["monitor"]["pid"], custom_status["monitor"]["pid"],
        "separate Herdr configuration roots need independent monitor owners"
    );

    assert_eq!(alias_paths.config, custom_paths.config);
    assert_eq!(alias_paths.state, custom_paths.state);
    assert_eq!(alias_paths.runtime, custom_paths.runtime);
    assert_eq!(alias_paths.endpoint, custom_paths.endpoint);
    assert_ne!(default_paths.config, custom_paths.config);
    assert_ne!(default_paths.state, custom_paths.state);
    assert_ne!(default_paths.runtime, custom_paths.runtime);
    assert_ne!(default_paths.endpoint, custom_paths.endpoint);
    assert_eq!(
        default_paths.config,
        fs::canonicalize(&default_registry)
            .unwrap()
            .join("config.toml")
    );

    let custom_reply = ipc::query(
        &custom_paths.endpoint,
        Operation::GetStatus { details: true },
    )
    .await
    .unwrap();
    let default_reply = ipc::query(
        &default_paths.endpoint,
        Operation::GetStatus { details: true },
    )
    .await
    .unwrap();
    assert_eq!(
        custom_reply.details.unwrap().config_path,
        custom_paths.config.to_string_lossy()
    );
    assert_eq!(
        default_reply.details.unwrap().config_path,
        default_paths.config.to_string_lossy()
    );
    assert_ne!(
        custom_paths.state.join("bin"),
        default_paths.state.join("bin"),
        "each registry's update cache must live below its isolated state directory"
    );
    assert!(custom_paths.state.join("monitor.log").is_file());
    assert!(default_paths.state.join("monitor.log").is_file());
}

#[test]
fn home_fallback_uses_herdr_default_paths_without_creating_directories() {
    let _serial = TEST_LOCK.blocking_lock();
    let fixture = tempfile::Builder::new()
        .prefix("herdr-scope-home-fallback-")
        .tempdir_in(fs::canonicalize("/tmp").unwrap())
        .unwrap();
    let home = fixture.path().join("home");
    let paths = paths_for(&home, None, None, None);
    let herdr_config_dir = home
        .join(".config")
        .join(herdr_app_dir())
        .join("plugins/config/herdr-idle-inhibitor");
    let herdr_state_dir = home
        .join(".local/state")
        .join(herdr_app_dir())
        .join("plugins/herdr-idle-inhibitor");

    assert_eq!(paths.config, herdr_config_dir.join("config.toml"));
    assert!(paths.state.starts_with(herdr_state_dir));
    assert!(
        !home.exists(),
        "path resolution must not create Herdr directories"
    );
    assert!(!paths.config.exists());
    assert!(!paths.state.exists());
}
