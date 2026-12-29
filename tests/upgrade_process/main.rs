#[path = "../support/tempdir.rs"]
mod fixtures;
mod monitor;
#[path = "../support/peer.rs"]
mod peer;

use herdr_idle_inhibitor::runtime::paths::Paths;
use interprocess::local_socket::tokio::prelude::*;
use monitor::Monitor;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::io::AsyncWriteExt;

const PLUGIN_ID: &str = "herdr-idle-inhibitor";

// Resolve the relative manifest command before setting the hook's working
// directory: Windows resolves a relative program against the parent's cwd.
fn manifest_image(root: &Path) -> PathBuf {
    root.join("target/release")
        .join(format!("{PLUGIN_ID}{}", std::env::consts::EXE_SUFFIX))
}

#[derive(Default)]
struct HerdrCalls {
    action_invokes: AtomicUsize,
    action_was_start: AtomicBool,
    owner_free_at_action: AtomicBool,
    action_started: tokio::sync::Notify,
    hooks_finished: tokio::sync::Notify,
    traffic: tokio::sync::Notify,
    hooks_succeeded: AtomicBool,
    post_action_agent_lists: AtomicUsize,
    action_executable: Mutex<Option<PathBuf>>,
    reject_start: AtomicBool,
    lose_reply: AtomicBool,
    drop_after_launch: AtomicBool,
    reject_with_event: AtomicBool,
    relink_at_dispatch: AtomicBool,
    no_fresh_poll: AtomicBool,
    unavailable: AtomicBool,
    silent: bool,
    reject_list: bool,
    lose_next_check: AtomicBool,
    action_retry: AtomicBool,
    concurrent_endpoint: Option<String>,
    disabled: AtomicBool,
    managed: AtomicBool,
    revision_published: AtomicBool,
    plugin_lists: AtomicUsize,
}

impl HerdrCalls {
    async fn assert_hooks_succeeded(&self) {
        tokio::time::timeout(Duration::from_secs(5), self.hooks_finished.notified())
            .await
            .expect("replacement appeared without a completed hook");
        assert!(self.hooks_succeeded.load(Ordering::SeqCst));
    }
}

struct FakeHerdr(tokio::task::JoinHandle<()>);

impl Drop for FakeHerdr {
    fn drop(&mut self) {
        self.0.abort();
    }
}

// Even a rejected hook can create activation.lock before it creates state.
// Mirror the registry key for this existing, unique config directory without
// changing the environment of other scenarios in the test runner.
fn fixture_runtime(config: &Path) -> PathBuf {
    use sha2::{Digest, Sha256};
    let config = config.canonicalize().unwrap();
    let mut hash = Sha256::new();
    #[cfg(unix)]
    hash.update(config.as_os_str().as_encoded_bytes());
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        for unit in config.as_os_str().encode_wide() {
            hash.update(unit.to_le_bytes());
        }
    }
    let registry = format!("{:x}", hash.finalize());
    Paths::get()
        .unwrap()
        .runtime
        .with_file_name(&registry[..32])
}

// Runtime files live outside TempDir, including in LocalAppData on Windows.
// Clean up after the monitor guards even when a scenario assertion unwinds.
struct RuntimeDir {
    path: PathBuf,
    fixture_cli: PathBuf,
}

impl Drop for RuntimeDir {
    fn drop(&mut self) {
        if let Err(error) = self.clean() {
            // Keep the original failure rather than panicking twice.
            if !std::thread::panicking() {
                panic!("clean {}: {error}", self.path.display());
            }
        }
    }
}

impl RuntimeDir {
    fn clean(&self) -> std::io::Result<()> {
        // Moving the checkout at Start can leave a detached worker polling the
        // old path for its full 30-second publication window. This allowance
        // applies only to teardown, never to restart or readiness assertions.
        for name in ["update.lock", "activation.lock", "owner.lock"] {
            let timeout = if name == "update.lock" { 35 } else { 5 };
            let path = self.path.join(name);
            if !path.try_exists()? {
                continue;
            }
            let _guard = match try_claim(&path)? {
                Some(lock) => lock,
                None => self.wait_for_lock(&path, Duration::from_secs(timeout))?,
            };
            fs::remove_file(path)?;
        }
        #[cfg(unix)]
        if self.path.join("control.sock").try_exists()? {
            fs::remove_file(self.path.join("control.sock"))?;
        }
        fs::remove_dir(&self.path)
    }

    fn wait_for_lock(&self, path: &Path, timeout: Duration) -> std::io::Result<fs::File> {
        // A thread stuck in File::lock cannot be cancelled. On contention
        // only, let the fixture process wait for the OS lock; it never removes
        // anything. The test still has to claim the lock before unlinking it.
        // Drop runs inside the scenario's multithreaded Tokio runtime.
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async {
                let mut waiter = tokio::process::Command::new(&self.fixture_cli)
                    .arg("wait-for-lock")
                    .arg(path)
                    .kill_on_drop(true)
                    .spawn()?;
                let Ok(exit) = tokio::time::timeout(timeout, waiter.wait()).await else {
                    waiter.kill().await?;
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("still locked: {}", path.display()),
                    ));
                };
                if !exit?.success() {
                    return Err(std::io::Error::other(format!(
                        "could not wait for {}",
                        path.display()
                    )));
                }
                try_claim(path)?
                    .ok_or_else(|| std::io::Error::other(format!("relocked: {}", path.display())))
            })
        })
    }
}

fn try_claim(path: &Path) -> std::io::Result<Option<fs::File>> {
    let lock = fs::OpenOptions::new().read(true).write(true).open(path)?;
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(e)) => Err(e),
    }
}

fn spawn_fake_herdr(
    endpoint: String,
    plugin_root: PathBuf,
    hook_env: BTreeMap<String, String>,
    owner_lock: PathBuf,
    calls: Arc<HerdrCalls>,
) -> FakeHerdr {
    let listener = peer::listen(&endpoint);
    FakeHerdr(tokio::spawn(async move {
        loop {
            let Ok(mut stream) = listener.accept().await else {
                break;
            };
            let plugin_root = plugin_root.clone();
            let hook_env = hook_env.clone();
            let owner_lock = owner_lock.clone();
            let calls = calls.clone();
            tokio::spawn(async move {
                let Some(request) = peer::read::<Value>(&mut stream).await else {
                    return;
                };
                calls.traffic.notify_one();
                let id = request["id"].clone();
                let response = match request["method"].as_str() {
                    Some("plugin.list") if calls.reject_list => {
                        json!({"id":id,"error":{"code":"rejected","message":"plugin list refused"}})
                    }
                    Some("plugin.list") => {
                        if calls.silent {
                            std::future::pending::<()>().await;
                        }
                        if calls.unavailable.load(Ordering::SeqCst) {
                            return;
                        }
                        calls.plugin_lists.fetch_add(1, Ordering::SeqCst);
                        if calls.lose_next_check.swap(false, Ordering::SeqCst) {
                            return;
                        }
                        let plugin_root = if calls.relink_at_dispatch.load(Ordering::SeqCst)
                            && calls.action_invokes.load(Ordering::SeqCst) > 0
                        {
                            plugin_root.with_file_name("moved")
                        } else {
                            plugin_root
                        };
                        let source = calls.managed.load(Ordering::SeqCst).then(|| json!({
                            "kind":"github", "resolved_commit": if calls.revision_published.load(Ordering::SeqCst) {"new"} else {"old"}
                        }));
                        json!({
                            "id": id,
                            "result": {
                                "type": "plugin_list",
                                "plugins": [{
                                    "plugin_id": PLUGIN_ID,
                                    "enabled": !calls.disabled.load(Ordering::SeqCst),
                                    "source": source,
                                    "plugin_root": plugin_root,
                                }]
                            }
                        })
                    }
                    Some("agent.list") => {
                        let after_action = calls.action_invokes.load(Ordering::SeqCst) > 0;
                        let agents = if after_action {
                            calls.post_action_agent_lists.fetch_add(1, Ordering::SeqCst);
                            if calls.no_fresh_poll.load(Ordering::SeqCst) {
                                return;
                            }
                            json!([{"terminal_id":"fresh-agent","agent_status":"working"}])
                        } else {
                            json!([{"terminal_id":"before-update","agent_status":"idle"}])
                        };
                        json!({
                            "id": id,
                            "result": {"type": "agent_list", "agents": agents}
                        })
                    }
                    Some("plugin.action.invoke") => {
                        calls.action_invokes.fetch_add(1, Ordering::SeqCst);
                        calls.action_started.notify_one();
                        let is_start = request["params"]["plugin_id"] == PLUGIN_ID
                            && request["params"]["action_id"] == "start";
                        calls.action_was_start.store(is_start, Ordering::SeqCst);
                        // The retired process can still be waiting for confirmation.
                        // It must already have released exclusive monitor ownership.
                        let released = try_claim(&owner_lock).unwrap().is_some();
                        calls.owner_free_at_action.store(released, Ordering::SeqCst);
                        let action_path = manifest_image(&plugin_root);
                        *calls.action_executable.lock().unwrap() = Some(action_path);
                        if calls.lose_reply.load(Ordering::SeqCst) {
                            return;
                        }
                        if calls.action_retry.swap(false, Ordering::SeqCst) {
                            calls.lose_next_check.store(true, Ordering::SeqCst);
                        }
                        if !is_start || calls.reject_start.load(Ordering::SeqCst) {
                            json!({
                                "id": id,
                                "error": {"code": "invalid_action", "message": "expected start"}
                            })
                        } else {
                            // Herdr replies to the dispatch, not to the eventual hook exit.
                            // On rejection an ordinary event can still launch the same hook.
                            let dispatch = if calls.reject_with_event.load(Ordering::SeqCst) {
                                json!({"id":id,"error":{"code":"rejected","message":"action refused"}})
                            } else {
                                json!({"id":id,"result":{"accepted":true}})
                            };
                            if !calls.drop_after_launch.load(Ordering::SeqCst) {
                                stream
                                    .write_all(format!("{dispatch}\n").as_bytes())
                                    .await
                                    .unwrap();
                            }
                            // The registry moved between preflight and Start.
                            // Both checkouts have exactly the same executable.
                            let mut hook_env = hook_env;
                            let mut plugin_root = plugin_root;
                            if calls.relink_at_dispatch.load(Ordering::SeqCst) {
                                let target = plugin_root.with_file_name("moved");
                                #[cfg(unix)]
                                fs::rename(&plugin_root, &target).unwrap();
                                #[cfg(windows)]
                                {
                                    // The checkout can still be a process's working directory.
                                    // Move the release directory, not the in-use parent.
                                    fs::create_dir_all(target.join("target")).unwrap();
                                    fs::rename(
                                        plugin_root.join("target/release"),
                                        target.join("target/release"),
                                    )
                                    .unwrap();
                                }
                                hook_env.insert(
                                    "HERDR_PLUGIN_ROOT".into(),
                                    target.display().to_string(),
                                );
                                plugin_root = target;
                            }
                            let ensure = |env: &BTreeMap<String, String>| {
                                let mut hook =
                                    tokio::process::Command::new(manifest_image(&plugin_root));
                                hook.current_dir(&plugin_root)
                                    .arg("_ensure")
                                    .env_clear()
                                    .envs(env)
                                    .kill_on_drop(true);
                                hook
                            };
                            let mut start = ensure(&hook_env);
                            let succeeded = if let Some(other) = &calls.concurrent_endpoint {
                                // A second server receives an ordinary event while Herdr
                                // dispatches Start. Discovery cannot see its custom socket.
                                let mut event = ensure(&hook_env);
                                event.env("HERDR_SOCKET_PATH", other);
                                let (a, b) = tokio::join!(start.output(), event.output());
                                [a, b]
                                    .iter()
                                    .all(|r| r.as_ref().is_ok_and(|o| o.status.success()))
                            } else {
                                start.output().await.is_ok_and(|o| o.status.success())
                            };
                            calls.hooks_succeeded.store(succeeded, Ordering::SeqCst);
                            calls.hooks_finished.notify_one();
                            return;
                        }
                    }
                    _ => json!({
                        "id": id,
                        "error": {"code": "unsupported", "message": "unsupported fixture method"}
                    }),
                };
                let mut bytes = serde_json::to_vec(&response).unwrap();
                bytes.push(b'\n');
                let _ = stream.write_all(&bytes).await;
            });
        }
    }))
}

async fn initial_hook(
    binary: &Path,
    root: &Path,
    env: &BTreeMap<String, String>,
) -> anyhow::Result<std::process::Output> {
    let mut hook = tokio::process::Command::new(binary)
        .current_dir(root)
        .arg("_ensure")
        .env_clear()
        .envs(env)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    // Herdr collects both output streams. A detached monitor must not keep
    // those pipes open after the short-lived command itself has exited.
    let Ok(exit) = tokio::time::timeout(Duration::from_secs(15), hook.wait()).await else {
        hook.kill().await?;
        anyhow::bail!("initial _ensure did not exit");
    };
    let exit = exit?;
    match tokio::time::timeout(Duration::from_secs(5), hook.wait_with_output()).await {
        Ok(output) => Ok(output?),
        Err(_) => anyhow::bail!("_ensure exited with {exit}, but stdout/stderr stayed open"),
    }
}

async fn public_status(binary: &Path, env: &BTreeMap<String, String>) -> Option<Value> {
    let mut command = tokio::process::Command::new(binary);
    command
        .args(["status", "--json"])
        .env_clear()
        .envs(env)
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(5), command.output())
        .await
        .expect("status command did not exit")
        .ok()?;
    serde_json::from_slice(&output.stdout).ok()
}

async fn wait_for_status(
    calls: &HerdrCalls,
    binary: &Path,
    env: &BTreeMap<String, String>,
    timeout: Duration,
    reason: &str,
    mut matches: impl FnMut(&Value) -> bool,
) -> Value {
    let mut latest = Value::Null;
    tokio::time::timeout(timeout, async {
        loop {
            if let Some(status) = public_status(binary, env).await {
                if matches(&status) {
                    return status;
                }
                latest = status;
            }
            // Recheck on Herdr activity. Local changes (e.g. a failed image
            // probe) can also change status without another server request.
            let _ = tokio::time::timeout(Duration::from_millis(25), calls.traffic.notified()).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{reason}; last public status: {latest}"))
}

async fn assert_no_start_during_poll(
    calls: &HerdrCalls,
    evidence: impl Fn() -> bool,
    missing: &str,
) {
    let before = calls.plugin_lists.load(Ordering::SeqCst);
    let no_start = calls.action_started.notified();
    tokio::pin!(no_start);
    // Observe the entire original negative window. A five-second scheduling
    // interval does not guarantee that discovery and the CLI finish in six.
    assert!(
        tokio::time::timeout(Duration::from_secs(6), &mut no_start)
            .await
            .is_err(),
        "Herdr received Start before the update was eligible"
    );
    let observed = tokio::time::timeout(Duration::from_secs(5), async {
        while calls.plugin_lists.load(Ordering::SeqCst) == before || !evidence() {
            tokio::select! {
                _ = &mut no_start => panic!("Herdr received Start while waiting for {missing}"),
                // Registry reads need not coincide with socket traffic.
                _ = tokio::time::timeout(Duration::from_millis(25), calls.traffic.notified()) => (),
            }
        }
    })
    .await;
    assert!(
        calls.plugin_lists.load(Ordering::SeqCst) > before,
        "no plugin.list during the protected interval"
    );
    assert!(observed.is_ok(), "missing evidence: {missing}");
    assert_eq!(calls.action_invokes.load(Ordering::SeqCst), 0);
}

#[derive(Clone, Copy, PartialEq)]
enum Scenario {
    Linked,
    Concurrent,
    GitHub,
    Reenabled,
    Rejected,
    RejectedWithEvent,
    MovedAtDispatch,
    Lost,
    LostAfterLaunch,
    Unready,
    Unavailable,
    HealthySibling,
    RejectedSibling,
    Retry,
    StaleRoot,
    Preflight,
    Disabled,
    Crash,
    Identical,
}

// Always prepare a new file: the monitor may be reading the installed image.
// On Linux a fork in a parallel scenario can inherit a writable descriptor
// until exec (even with CLOEXEC), causing ETXTBSY. Keep the final writer in
// a separate process so the runner never passes that descriptor to a sibling.
fn publish_image(installed: &Path, mut bytes: Vec<u8>, rebuild: bool) {
    if rebuild && !cfg!(target_os = "macos") {
        bytes.extend_from_slice(b"\nordinary linked rebuild bytes\n");
    }
    let next = installed.with_extension("next");
    #[cfg(unix)]
    {
        let input = installed.with_extension("input");
        fs::write(&input, bytes).unwrap();
        assert!(
            Command::new("install")
                .args(["-m", "700"])
                .arg(&input)
                .arg(&next)
                .status()
                .unwrap()
                .success()
        );
        fs::remove_file(input).unwrap();
    }
    #[cfg(windows)]
    fs::write(&next, bytes).unwrap();
    #[cfg(target_os = "macos")]
    if rebuild {
        // Appending arbitrary bytes would invalidate the Mach-O signature.
        // Give the same build a different valid ad-hoc signature instead.
        assert!(
            Command::new("codesign")
                .args([
                    "--force",
                    "--sign",
                    "-",
                    "--identifier",
                    "herdr-idle-inhibitor.rebuilt"
                ])
                .arg(&next)
                .status()
                .unwrap()
                .success()
        );
    }
    fs::rename(next, installed).unwrap();
}

async fn exercise(case: Scenario) {
    let fixture = fixtures::tempdir();
    let plugin_config = fixture.path().join("herdr-plugin-config");
    fs::create_dir(&plugin_config).unwrap();
    let runtime = fixture_runtime(&plugin_config);
    assert!(!runtime.try_exists().unwrap());
    let runtime = RuntimeDir {
        path: runtime,
        fixture_cli: fixture
            .path()
            .join("fake-bin")
            .join(format!("herdr{}", std::env::consts::EXE_SUFFIX)),
    };
    run_scenario(case, &fixture, &plugin_config, &runtime).await;
}

async fn run_scenario(
    case: Scenario,
    fixture: &tempfile::TempDir,
    plugin_config: &Path,
    runtime: &RuntimeDir,
) {
    let lock = runtime.path.join("owner.lock");
    let plugin_root = fixture.path().join("linked-plugin");
    let installed = manifest_image(&plugin_root);
    fs::create_dir_all(installed.parent().unwrap()).unwrap();

    let home = fixture.path().join("home");
    let xdg_config = fixture.path().join("xdg/config");
    let xdg_state = fixture.path().join("xdg/state");
    let xdg_data = fixture.path().join("xdg/data");
    let xdg_cache = fixture.path().join("xdg/cache");
    let herdr = &runtime.fixture_cli;
    let fake_bin = herdr.parent().unwrap();
    let herdr_config = fixture.path().join("sessions.json");
    let endpoint = fixture
        .path()
        .join("herdr.sock")
        .to_string_lossy()
        .into_owned();
    for directory in [
        &home,
        &xdg_config,
        &xdg_state,
        &xdg_data,
        &xdg_cache,
        fake_bin,
    ] {
        fs::create_dir_all(directory).unwrap();
    }

    assert!(
        Command::new("rustc")
            .args(["tests/support/fake_cli.rs", "-o"])
            .arg(herdr)
            .status()
            .unwrap()
            .success()
    );

    fs::write(
        plugin_config.join("config.toml"),
        "paused = true\nrelease_delay_secs = 7\n",
    )
    .unwrap();
    fs::write(
        &herdr_config,
        serde_json::to_vec(&json!({
            "sessions": [{"name": "default", "running": true, "socket_path": endpoint}]
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        PathBuf::from(format!("{}.plugins", herdr_config.display())),
        serde_json::to_vec(&json!({
            "result": {"plugins": [{
                "plugin_id": PLUGIN_ID,
                "enabled": true,
                "plugin_root": plugin_root,
            }]}
        }))
        .unwrap(),
    )
    .unwrap();

    let env = BTreeMap::from([
        ("HOME".into(), home.to_string_lossy().into_owned()),
        (
            "XDG_CONFIG_HOME".into(),
            xdg_config.to_string_lossy().into_owned(),
        ),
        (
            "XDG_STATE_HOME".into(),
            xdg_state.to_string_lossy().into_owned(),
        ),
        (
            "XDG_DATA_HOME".into(),
            xdg_data.to_string_lossy().into_owned(),
        ),
        (
            "XDG_CACHE_HOME".into(),
            xdg_cache.to_string_lossy().into_owned(),
        ),
        ("XDG_CURRENT_DESKTOP".into(), "GNOME".into()),
        (
            "DBUS_SESSION_BUS_ADDRESS".into(),
            format!(
                "unix:path={}",
                fixture.path().join("no-session-bus").display()
            ),
        ),
        (
            "HERDR_BIN_PATH".into(),
            herdr.to_string_lossy().into_owned(),
        ),
        (
            "HERDR_CONFIG_PATH".into(),
            herdr_config.to_string_lossy().into_owned(),
        ),
        (
            "HERDR_PLUGIN_CONFIG_DIR".into(),
            plugin_config.to_string_lossy().into_owned(),
        ),
        (
            "HERDR_PLUGIN_ROOT".into(),
            plugin_root.to_string_lossy().into_owned(),
        ),
        ("HERDR_SOCKET_PATH".into(), endpoint.clone()),
        ("PATH".into(), fake_bin.display().to_string()),
        #[cfg(windows)]
        ("SystemRoot".into(), std::env::var("SystemRoot").unwrap()),
    ]);
    assert!(!env.contains_key("HERDR_IDLE_INHIBITOR_CONFIG"));
    assert!(!env.contains_key("HERDR_IDLE_INHIBITOR_STATE"));

    fs::copy(env!("CARGO_BIN_EXE_herdr-idle-inhibitor"), &installed).unwrap();
    #[cfg(target_os = "linux")]
    assert!(
        Command::new("strip")
            .arg("--strip-debug")
            .arg(&installed)
            .status()
            .unwrap()
            .success()
    );

    let custom = (case == Scenario::Concurrent).then(|| {
        fixture
            .path()
            .join("custom.sock")
            .to_string_lossy()
            .into_owned()
    });
    let calls = Arc::new(HerdrCalls {
        concurrent_endpoint: custom.clone(),
        ..Default::default()
    });
    let extra = custom.map(|address| {
        let mut hook = env.clone();
        hook.insert("HERDR_SOCKET_PATH".into(), address.clone());
        spawn_fake_herdr(
            address,
            plugin_root.clone(),
            hook,
            lock.clone(),
            calls.clone(),
        )
    });
    calls
        .disabled
        .store(case == Scenario::Disabled, Ordering::SeqCst);
    calls
        .lose_reply
        .store(case == Scenario::Lost, Ordering::SeqCst);
    calls
        .drop_after_launch
        .store(case == Scenario::LostAfterLaunch, Ordering::SeqCst);
    calls
        .no_fresh_poll
        .store(case == Scenario::Unready, Ordering::SeqCst);
    calls
        .unavailable
        .store(case == Scenario::Unavailable, Ordering::SeqCst);
    calls
        .lose_next_check
        .store(case == Scenario::Retry, Ordering::SeqCst);
    calls.managed.store(
        matches!(case, Scenario::GitHub | Scenario::Reenabled),
        Ordering::SeqCst,
    );
    calls
        .reject_start
        .store(case == Scenario::Rejected, Ordering::SeqCst);
    calls
        .reject_with_event
        .store(case == Scenario::RejectedWithEvent, Ordering::SeqCst);
    calls
        .relink_at_dispatch
        .store(case == Scenario::MovedAtDispatch, Ordering::SeqCst);
    // The invoking session can dispatch a hook but lose both plugin.list
    // replies. Only the sibling is able to confirm this installation.
    let mut earlier = Vec::new();
    let sibling = matches!(
        case,
        Scenario::HealthySibling | Scenario::RejectedSibling | Scenario::Disabled
    )
    .then(|| {
        let other = fixture.path().join("work.sock").display().to_string();
        let mut sessions = vec![json!({"name":"default", "running":true, "socket_path":endpoint})];
        if matches!(case, Scenario::HealthySibling | Scenario::RejectedSibling) {
            // Two silent sockets would exhaust a sequential two-second check
            // before it could reach the healthy peer, even on a local bus.
            for name in ["a", "b"] {
                let address = fixture
                    .path()
                    .join(format!("{name}.sock"))
                    .display()
                    .to_string();
                sessions.push(json!({"name":name, "running":true, "socket_path":address}));
                earlier.push(spawn_fake_herdr(
                    address,
                    plugin_root.clone(),
                    env.clone(),
                    lock.clone(),
                    Arc::new(HerdrCalls {
                        silent: name == "a" || case == Scenario::HealthySibling,
                        reject_list: name == "b" && case == Scenario::RejectedSibling,
                        ..Default::default()
                    }),
                ));
            }
        }
        sessions.push(json!({"name":"work", "running":true, "socket_path":other}));
        fs::write(
            &herdr_config,
            serde_json::to_vec(&json!({"sessions": sessions})).unwrap(),
        )
        .unwrap();
        calls
            .unavailable
            .store(case != Scenario::Disabled, Ordering::SeqCst);
        spawn_fake_herdr(
            other,
            plugin_root.clone(),
            env.clone(),
            lock.clone(),
            Arc::new(HerdrCalls::default()),
        )
    });
    let fake_herdr = spawn_fake_herdr(
        endpoint,
        plugin_root.clone(),
        env.clone(),
        lock.clone(),
        calls.clone(),
    );

    let mut first_env = env.clone();
    if case == Scenario::StaleRoot {
        first_env.insert(
            "HERDR_PLUGIN_ROOT".into(),
            fixture.path().join("old-checkout").display().to_string(),
        );
    }
    let initial_start = initial_hook(&installed, &plugin_root, &first_env).await;
    let expect_rejection = matches!(
        case,
        Scenario::Disabled
            | Scenario::Unavailable
            | Scenario::StaleRoot
            | Scenario::RejectedSibling
    );
    if expect_rejection || !initial_start.as_ref().is_ok_and(|o| o.status.success()) {
        // Even a failed or timed-out hook can leave a responsive detached
        // owner. Track it before asserting so unwinding cleans up this fixture.
        let status = public_status(&installed, &env).await;
        let pid = status.as_ref().and_then(|s| s["monitor"]["pid"].as_u64());
        let _monitor = pid.map(|pid| Monitor::track(pid as u32));
        let output = initial_start.unwrap_or_else(|e| panic!("{e}; monitor PID {pid:?}"));
        assert!(
            expect_rejection,
            "manifest startup hook failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !output.status.success(),
            "startup without verified enablement succeeded"
        );
        assert!(status.is_some_and(|s| s["available"] == false));
        assert_eq!(calls.action_invokes.load(Ordering::SeqCst), 0);
        return;
    }
    let before = wait_for_status(
        &calls,
        &installed,
        &env,
        Duration::from_secs(10),
        "the initial installed start hook did not establish an owner",
        |status| status["available"] == true && status["monitor"]["instance_id"].is_string(),
    )
    .await;
    let before_pid = before["monitor"]["pid"].as_u64().unwrap() as u32;
    let retired = Monitor::track(before_pid);
    assert!(
        try_claim(&lock).unwrap().is_none(),
        "initial monitor must hold the lock"
    );
    if case == Scenario::HealthySibling {
        let status = wait_for_status(
            &calls,
            &installed,
            &env,
            Duration::from_secs(10),
            "a healthy named session must qualify this registry and be polled",
            |s| s["observation"]["servers_current"] == 4 && s["observation"]["work"] == "none",
        )
        .await;
        assert_eq!(status["monitor"]["pid"], before_pid);
        drop(sibling);
        return;
    }

    let old_instance = before["monitor"]["instance_id"].clone();
    let settings = plugin_config.join("config.toml");
    let saved = fs::read(&settings).unwrap();
    // A transport retry takes at least the whole dispatch deadline. Herdr's
    // immediate acceptance or rejection must still reach the retiring owner.
    calls.action_retry.store(
        matches!(
            case,
            Scenario::Retry | Scenario::RejectedWithEvent | Scenario::MovedAtDispatch
        ),
        Ordering::SeqCst,
    );
    if case == Scenario::Crash {
        retired.crash();
        assert_eq!(
            public_status(&installed, &env).await.unwrap()["available"],
            false
        );
        let new = tokio::process::Command::new(&installed)
            .arg("_ensure")
            .env_clear()
            .envs(&env)
            .output()
            .await
            .unwrap();
        assert!(new.status.success());
        let restarted = wait_for_status(
            &calls,
            &installed,
            &env,
            Duration::from_secs(5),
            "restart after forced termination",
            |s| {
                s["available"] == true
                    && s["control"]["paused"] == true
                    && s["observation"]["work"] == "none"
                    && s["observation"]["servers_current"] == 1
            },
        )
        .await;
        let _replacement = Monitor::track(restarted["monitor"]["pid"].as_u64().unwrap() as u32);
        assert_ne!(old_instance, restarted["monitor"]["instance_id"]);
        assert_eq!(calls.action_invokes.load(Ordering::SeqCst), 0);
        return;
    }
    if case == Scenario::Preflight {
        let original = fs::read(&installed).unwrap();
        publish_image(&installed, b"not executable".to_vec(), false);
        let running = wait_for_status(
            &calls,
            Path::new(env!("CARGO_BIN_EXE_herdr-idle-inhibitor")),
            &env,
            Duration::from_secs(15),
            "probe failure not reported",
            |s| {
                s["diagnostics"]["issues"]
                    .as_array()
                    .is_some_and(|issues| issues.iter().any(|i| i["code"] == "update_failed"))
            },
        )
        .await;
        assert_eq!(running["monitor"]["instance_id"], old_instance);
        assert_eq!(calls.action_invokes.load(Ordering::SeqCst), 0);
        publish_image(&installed, original, false);
        let healthy = wait_for_status(
            &calls,
            &installed,
            &env,
            Duration::from_secs(12),
            "stale update failure after restoring the old image",
            |s| {
                s["diagnostics"]["issues"]
                    .as_array()
                    .is_some_and(|issues| issues.iter().all(|i| i["code"] != "update_failed"))
            },
        )
        .await;
        assert_eq!(healthy["monitor"]["instance_id"], old_instance);
        return;
    }
    let managed = matches!(case, Scenario::GitHub | Scenario::Reenabled);
    let original = fs::read(&installed).unwrap();
    publish_image(&installed, original, case != Scenario::Identical);
    let registry = PathBuf::from(format!("{}.plugins", herdr_config.display()));
    let reads = herdr_config.with_extension("json.plugins.reads");
    if managed || case == Scenario::Identical {
        fs::write(&reads, []).unwrap();
    }
    let publish = |revision: &str, enabled: bool| {
        let mut value: Value = serde_json::from_slice(&fs::read(&registry).unwrap()).unwrap();
        value["result"]["plugins"][0]["enabled"] = json!(enabled);
        value["result"]["plugins"][0]["source"] =
            json!({"kind":"github","resolved_commit":revision});
        let next = registry.with_extension("new");
        fs::write(&next, serde_json::to_vec(&value).unwrap()).unwrap();
        fs::rename(next, &registry).unwrap();
    };
    if managed {
        publish("old", true);
    }

    let assert_original_owner = async || {
        assert_eq!(
            public_status(&installed, &env).await.unwrap()["monitor"]["instance_id"],
            old_instance
        );
        // The CLI can return a snapshot taken just before a premature Start.
        // Check the dispatch count after it exits, before changing the fixture.
        assert_eq!(calls.action_invokes.load(Ordering::SeqCst), 0);
    };
    let mut prepared = tokio::process::Command::new(&installed)
        .current_dir(&plugin_root)
        .arg(if managed {
            "_upgrade_worker"
        } else {
            "_prepare_update"
        })
        .env_clear()
        .envs(&env)
        .args(if managed {
            vec![
                plugin_root.clone(),
                fixture.path().join("ready"),
                PathBuf::from("new"),
            ]
        } else {
            vec![]
        })
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    if managed {
        let ready = fixture.path().join("ready");
        tokio::time::timeout(Duration::from_secs(10), async {
            while !ready.try_exists().unwrap() {
                if let Ok(exit) =
                    tokio::time::timeout(Duration::from_millis(20), prepared.wait()).await
                {
                    panic!("worker exited before publishing its ready marker: {exit:?}");
                }
            }
        })
        .await
        .expect("worker did not signal readiness");
        // Even when the server sees a new commit, the CLI still reports the old registry stamp.
        calls.revision_published.store(true, Ordering::SeqCst);
        let previous = fs::metadata(&reads).unwrap().len();
        assert_no_start_during_poll(
            &calls,
            || fs::metadata(&reads).unwrap().len() > previous,
            "worker recheck of the old registry",
        )
        .await;
        assert!(
            prepared.try_wait().unwrap().is_none(),
            "worker accepted the old registry"
        );
        assert_original_owner().await;
        publish("new", case != Scenario::Reenabled);
    }
    let prepared = prepared.wait_with_output().await.unwrap();
    assert!(
        prepared.status.success(),
        "manifest build preparation failed: {}",
        String::from_utf8_lossy(&prepared.stderr)
    );
    if case == Scenario::Reenabled {
        // The worker has exited. Only the monitor can read the disabled
        // registry now, despite the live socket still advertising enabled.
        let previous = fs::metadata(&reads).unwrap().len();
        assert_no_start_during_poll(
            &calls,
            || fs::metadata(&reads).unwrap().len() > previous,
            "monitor check of the disabled registry",
        )
        .await;
        assert_original_owner().await;
        publish("new", true);
    }
    if case == Scenario::Identical {
        assert_no_start_during_poll(
            &calls,
            || {
                fs::metadata(&reads).unwrap().len() >= 3
                    && try_claim(&lock.with_file_name("update.lock"))
                        .unwrap()
                        .is_some()
            },
            "registry recheck and publication worker completion",
        )
        .await;
        assert_original_owner().await;
        // A no-op publication must not pin a developer link to the old bytes.
        publish_image(&installed, fs::read(&installed).unwrap(), true);
    }
    if matches!(
        case,
        Scenario::Rejected
            | Scenario::Lost
            | Scenario::Unready
            | Scenario::LostAfterLaunch
            | Scenario::RejectedWithEvent
            | Scenario::MovedAtDispatch
    ) {
        retired.wait_for_exit(Duration::from_secs(25));
        assert_eq!(calls.action_invokes.load(Ordering::SeqCst), 1);
        assert!(calls.owner_free_at_action.load(Ordering::SeqCst));
        let query_image = if case == Scenario::MovedAtDispatch {
            assert!(!installed.exists());
            manifest_image(&plugin_root.with_file_name("moved"))
        } else {
            installed.clone()
        };
        let status = public_status(&query_image, &env).await.unwrap();
        let _replacement;
        if matches!(case, Scenario::Rejected | Scenario::Lost) {
            assert_eq!(status["available"], false);
        } else {
            assert_eq!(status["available"], true);
            _replacement = Monitor::track(status["monitor"]["pid"].as_u64().unwrap() as u32);
            assert_ne!(status["monitor"]["instance_id"], old_instance);
            calls.assert_hooks_succeeded().await;
            assert!(calls.post_action_agent_lists.load(Ordering::SeqCst) > 0);
        }
        let logs = fs::read_dir(xdg_state.join("herdr/plugins/herdr-idle-inhibitor"))
            .unwrap()
            .flatten()
            .map(|dir| fs::read_to_string(dir.path().join("monitor.log")).unwrap_or_default())
            .collect::<String>();
        match case {
            Scenario::Lost => assert!(logs.contains("launch unconfirmed"), "{logs}"),
            Scenario::Rejected => assert!(logs.contains("rejected monitor start"), "{logs}"),
            Scenario::RejectedWithEvent => {
                assert!(
                    logs.contains("rejected monitor start") && logs.contains("ready"),
                    "{logs}"
                );
                assert!(!logs.contains("repair the installation"), "{logs}");
            }
            Scenario::MovedAtDispatch => {
                assert!(
                    logs.contains("did not confirm the installed image"),
                    "{logs}"
                );
                assert_eq!(status["observation"]["work"], "working");
            }
            Scenario::Unready => {
                assert!(
                    logs.contains("did not confirm the installed image"),
                    "{logs}"
                );
                assert_ne!(status["observation"]["work"], "working");
            }
            Scenario::LostAfterLaunch => {
                assert!(!logs.contains("start failed"), "{logs}");
                assert!(!logs.contains("did not confirm"), "{logs}");
                assert_eq!(status["observation"]["work"], "working");
            }
            _ => unreachable!(),
        }
        return;
    }
    let after = wait_for_status(
        &calls,
        &installed,
        &env,
        Duration::from_secs(30),
        "the changed linked image did not establish a replacement owner",
        |status| {
            status["available"] == true
                && status["monitor"]["instance_id"].is_string()
                && status["monitor"]["instance_id"] != old_instance
        },
    )
    .await;
    let after_pid = after["monitor"]["pid"].as_u64().unwrap() as u32;
    let replacement = Monitor::track(after_pid);

    calls.assert_hooks_succeeded().await;

    assert_eq!(calls.action_invokes.load(Ordering::SeqCst), 1);
    assert!(calls.action_was_start.load(Ordering::SeqCst));
    assert!(calls.owner_free_at_action.load(Ordering::SeqCst));
    assert_eq!(
        calls.action_executable.lock().unwrap().as_ref(),
        Some(&installed),
        "Herdr must execute the start hook from the installed manifest path"
    );
    assert_ne!(after_pid, before_pid);

    let final_status = wait_for_status(
        &calls,
        &installed,
        &env,
        Duration::from_secs(10),
        "the replacement did not report saved Pause and fresh agent data",
        |status| {
            status["monitor"]["instance_id"] == after["monitor"]["instance_id"]
                && status["control"]["paused"] == true
                && status["observation"]["work"] == "working"
                && status["observation"]["servers_current"] == if extra.is_some() { 2 } else { 1 }
                && calls.post_action_agent_lists.load(Ordering::SeqCst) > 0
        },
    )
    .await;
    assert_eq!(final_status["control"]["paused"], true);
    assert_eq!(final_status["observation"]["work"], "working");
    assert!(calls.post_action_agent_lists.load(Ordering::SeqCst) > 0);
    assert_eq!(fs::read(&settings).unwrap(), saved);

    drop(fake_herdr);
    drop(replacement);
}

macro_rules! scenario {
    ($test:ident, $case:ident) => {
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn $test() {
            exercise(Scenario::$case).await;
        }
    };
}
scenario!(linked_restart_via_herdr_reloads_pause_and_agents, Linked);
scenario!(
    concurrent_custom_hook_and_start_join_one_replacement,
    Concurrent
);
scenario!(github_waits_for_confirmed_publication, GitHub);
scenario!(confirmed_publication_survives_brief_disable, Reenabled);
scenario!(
    unrunnable_candidate_leaves_current_owner_in_place,
    Preflight
);
scenario!(rejected_start_is_logged_without_fallback, Rejected);
scenario!(
    a_ready_hook_does_not_hide_dispatch_rejection,
    RejectedWithEvent
);
scenario!(
    same_bytes_from_a_different_checkout_cannot_confirm_the_switch,
    MovedAtDispatch
);
scenario!(identical_image_does_not_restart, Identical);
scenario!(
    ordinary_hook_recovers_after_forced_exit_without_a_final_reply,
    Crash
);
scenario!(disabled_registry_does_not_start, Disabled);
scenario!(unknown_installation_does_not_start, Unavailable);
scenario!(
    startup_respects_named_session_api_rejection,
    RejectedSibling
);
scenario!(
    startup_checks_named_session_when_invoking_peer_is_unavailable,
    HealthySibling
);
scenario!(lost_first_check_on_initial_and_replacement_bootstrap, Retry);
scenario!(stale_plugin_root_does_not_start, StaleRoot);
scenario!(missing_dispatch_reply_is_not_a_rejection, Lost);
scenario!(
    lost_dispatch_reply_with_a_ready_owner_is_success,
    LostAfterLaunch
);
scenario!(accepted_hook_without_a_fresh_poll_is_not_ready, Unready);
