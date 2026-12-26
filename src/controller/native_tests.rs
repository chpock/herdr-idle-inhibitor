use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
struct SlowFactory {
    started: Arc<tokio::sync::Notify>,
    gate: Arc<tokio::sync::Notify>,
    live: Arc<AtomicUsize>,
    fails: Arc<AtomicUsize>,
}
struct FakeRequest {
    live: Arc<AtomicUsize>,
    fails: Arc<AtomicUsize>,
    owned: bool,
}
#[async_trait::async_trait]
impl PowerBackend for SlowFactory {
    async fn acquire(&self, _: &Kind) -> anyhow::Result<Box<dyn OwnedRequest>> {
        self.started.notify_one();
        self.gate.notified().await;
        self.live.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(FakeRequest {
            live: self.live.clone(),
            fails: self.fails.clone(),
            owned: true,
        }))
    }
}
#[async_trait::async_trait]
impl OwnedRequest for FakeRequest {
    async fn state(&mut self) -> anyhow::Result<String> {
        Ok(if self.owned { "accepted" } else { "none" }.into())
    }
    async fn release(&mut self) -> anyhow::Result<()> {
        if self
            .fails
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            anyhow::bail!("injected release failure");
        }
        if self.owned {
            self.owned = false;
            self.live.fetch_sub(1, Ordering::SeqCst);
        }
        Ok(())
    }
}
impl Drop for FakeRequest {
    fn drop(&mut self) {
        if self.owned {
            self.live.fetch_sub(1, Ordering::SeqCst);
        }
    }
}
#[tokio::test]
async fn delayed_acquire_is_released_after_pause_invalidates_generation() {
    let dir = fixtures::tempdir();
    let paths = Paths {
        config: dir.path().join("config.toml"),
        state: dir.path().join("state"),
        runtime: dir.path().join("runtime"),
        endpoint: dir
            .path()
            .join("control.sock")
            .to_string_lossy()
            .into_owned(),
    };
    let mut c = Controller::new(initial_handoff(paths)).unwrap();
    c.started = 0;
    c.last_tick = 0;
    c.desktop = "Hyprland".into();
    c.config
        .apply_settings(ipc::SettingsPatch {
            linux_backend: Some("hypridle".into()),
            ..Default::default()
        })
        .unwrap();
    let r = Registration {
        endpoint: dir.path().join("a.sock").to_string_lossy().into_owned(),
        herdr_bin: std::env::current_exe().unwrap(),
        plugin_root: dir.path().into(),
        env: Default::default(),
        desktop: "Hyprland".into(),
        bus: std::env::var("DBUS_SESSION_BUS_ADDRESS").ok(),
    };
    let key = r.root_key();
    let endpoint = r.endpoint.clone();
    c.register(r, 0).unwrap();
    c.result(
        ResultEvent::Root {
            key,
            generation: 0,
            discovery: Ok(vec![]),
            eligibility: Ok(true),
        },
        0,
    );
    c.servers
        .get_mut(&endpoint)
        .unwrap()
        .observation
        .commit(
            vec![Agent {
                terminal_id: "t".into(),
                agent_status: "working".into(),
            }],
            0,
        )
        .unwrap();
    let started = Arc::new(tokio::sync::Notify::new());
    let gate = Arc::new(tokio::sync::Notify::new());
    let live = Arc::new(AtomicUsize::new(0));
    let (tx, mut results) = mpsc::channel(8);
    let commands = native_worker(
        tx,
        Box::new(SlowFactory {
            started: started.clone(),
            gate: gate.clone(),
            live: live.clone(),
            fails: Default::default(),
        }),
    );
    c.evaluate(1, &commands);
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("acquisition should start within five seconds");
    let (reply, rx) = tokio::sync::oneshot::channel();
    c.control(
        Incoming {
            request: ipc::Request {
                protocol_version: 1,
                request_id: "pause".into(),
                operation: Operation::SetPaused { paused: true },
            },
            reply,
        },
        2,
        &commands,
    );
    assert!(rx.await.unwrap().reply.error.is_none());
    assert!(!c.decision.desired);
    assert_eq!(c.status(2).inhibition.resource_owned, None);
    gate.notify_one();
    let event = results.recv().await.unwrap();
    c.result(event, 3);
    c.evaluate(3, &commands);
    let event = results.recv().await.unwrap();
    c.result(event, 4);
    assert_eq!(live.load(Ordering::SeqCst), 0);
    assert!(!c.native.owned);
    assert_eq!(c.counters.native_acquires, 1);
    assert_eq!(c.counters.native_releases, 1);
    assert!(c.counters.old_results_ignored > 0);
    let (done, rx) = tokio::sync::oneshot::channel();
    commands.send(NativeCommand::Stop { done }).await.unwrap();
    rx.await.unwrap();
}
#[tokio::test]
async fn failed_release_retains_ownership_until_confirmed_cleanup() {
    let (tx, mut results) = mpsc::channel(8);
    let gate = Arc::new(tokio::sync::Notify::new());
    gate.notify_one();
    let live = Arc::new(AtomicUsize::new(0));
    let commands = native_worker(
        tx,
        Box::new(SlowFactory {
            started: Default::default(),
            gate,
            live: live.clone(),
            fails: Arc::new(AtomicUsize::new(1)),
        }),
    );
    commands
        .send(NativeCommand::Acquire {
            generation: 0,
            kind: Kind::Hypridle,
        })
        .await
        .unwrap();
    results.recv().await.unwrap();
    commands
        .send(NativeCommand::Release { generation: 1 })
        .await
        .unwrap();
    assert!(matches!(
        results.recv().await.unwrap(),
        ResultEvent::Native {
            owned: true,
            failed: true,
            released: false,
            ..
        }
    ));
    assert_eq!(live.load(Ordering::SeqCst), 1);
    commands
        .send(NativeCommand::Release { generation: 2 })
        .await
        .unwrap();
    assert!(matches!(
        results.recv().await.unwrap(),
        ResultEvent::Native {
            owned: false,
            failed: false,
            released: true,
            ..
        }
    ));
    assert_eq!(live.load(Ordering::SeqCst), 0);
    let (done, rx) = tokio::sync::oneshot::channel();
    commands.send(NativeCommand::Stop { done }).await.unwrap();
    rx.await.unwrap();
}
