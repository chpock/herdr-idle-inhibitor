use super::*;
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

struct SlowFactory {
    started: Arc<tokio::sync::Notify>,
    gate: Arc<tokio::sync::Notify>,
    live: Arc<AtomicUsize>,
    acquire_fails: Arc<AtomicUsize>,
    acquires: Arc<AtomicUsize>,
    fails: Arc<AtomicUsize>,
    releases: Arc<AtomicUsize>,
}
struct FakeRequest {
    live: Arc<AtomicUsize>,
    fails: Arc<AtomicUsize>,
    releases: Arc<AtomicUsize>,
    owned: bool,
}
#[async_trait::async_trait]
impl PowerBackend for SlowFactory {
    async fn acquire(&self, _: &Kind) -> anyhow::Result<Box<dyn OwnedRequest>> {
        self.acquires.fetch_add(1, Ordering::SeqCst);
        if self
            .acquire_fails
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            anyhow::bail!("injected acquisition failure");
        }
        self.started.notify_one();
        self.gate.notified().await;
        self.live.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(FakeRequest {
            live: self.live.clone(),
            fails: self.fails.clone(),
            releases: self.releases.clone(),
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
        self.releases.fetch_add(1, Ordering::SeqCst);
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

fn controller(dir: &std::path::Path) -> Controller {
    let paths = Paths {
        config: dir.join("config.toml"),
        state: dir.join("state"),
        runtime: dir.join("runtime"),
        endpoint: dir.join("control.sock").to_string_lossy().into_owned(),
    };
    let mut controller = Controller::new(paths).unwrap();
    controller.started = 0;
    controller.last_tick = 0;
    controller.last_useful = 0;
    controller.revalidation_until = 0;
    controller.update_due = u64::MAX;
    controller
}

fn request(dir: &std::path::Path, desktop: &str, bus: Option<String>) -> Registration {
    Registration {
        socket_id: None,
        endpoint: dir.join("a.sock").to_string_lossy().into_owned(),
        herdr_bin: std::env::current_exe().unwrap(),
        plugin_root: dir.into(),
        env: Default::default(),
        desktop: desktop.into(),
        bus,
    }
}
fn prepare_eligible_work(c: &mut Controller, dir: &std::path::Path, now: u64) {
    c.desktop = "Hyprland".into();
    c.config
        .apply_settings(ipc::SettingsPatch {
            linux_backend: Some("hypridle".into()),
            ..Default::default()
        })
        .unwrap();
    let registration = request(dir, "Hyprland", c.bus.clone());
    let endpoint = registration.endpoint.clone();
    c.register(registration, now).unwrap();
    c.result(
        ResultEvent::Root {
            generation: c.root.as_ref().unwrap().generation,
            discovery: Ok(vec![]),
            source_change: None,
            eligibility: Ok(true),
        },
        now,
    );
    c.servers
        .get_mut(&endpoint)
        .unwrap()
        .observation
        .commit(
            vec![Agent {
                terminal_id: "t".into(),
                agent_status: "working".into(),
                labels: Default::default(),
            }],
            now,
        )
        .unwrap();
}

#[test]
fn prevention_age_tracks_confirmed_intervals_without_open_popups() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let (commands, _rx) = mpsc::channel(16);
    let age = |c: &mut Controller, now| {
        let (reply, mut rx) = tokio::sync::oneshot::channel();
        c.control(
            Incoming {
                request: ipc::Request {
                    protocol_version: 1,
                    request_id: "age".into(),
                    operation: Operation::GetStatus { details: true },
                },
                reply,
            },
            now,
            &commands,
        );
        let r = rx.try_recv().unwrap().reply;
        assert!(r.status["inhibition"].get("prevention_age_ms").is_none());
        r.details.unwrap().prevention_age_ms
    };
    prepare_eligible_work(&mut c, dir.path(), 0);
    c.evaluate(0, &commands);
    assert_eq!(age(&mut c, 50), None);
    let result = |c: &mut Controller, now, state: &str, owned| {
        c.result(
            ResultEvent::Native {
                generation: c.native_generation,
                owned,
                state: state.into(),
                failed: false,
                acquired: owned && !c.native.owned,
                released: !owned,
                lost: false,
                issue: None,
            },
            now,
        );
        c.evaluate(now, &commands);
    };
    result(&mut c, 100, "pending", true);
    assert_eq!(age(&mut c, 200), None);
    result(&mut c, 300, "accepted", true);
    c.servers
        .values_mut()
        .next()
        .unwrap()
        .observation
        .commit(vec![], 400)
        .unwrap();
    c.evaluate(400, &commands);
    assert_eq!(c.decision.reason, "release_grace");
    c.servers
        .values_mut()
        .next()
        .unwrap()
        .observation
        .commit(
            vec![Agent {
                terminal_id: "t".into(),
                agent_status: "working".into(),
                labels: Default::default(),
            }],
            500,
        )
        .unwrap();
    c.evaluate(500, &commands);
    assert_eq!(age(&mut c, 800), Some(500));
    // Losing the selected method during a check does not itself release the request.
    c.native_due = 810;
    c.evaluate(810, &commands);
    assert!(c.native_busy);
    let generation = c.native_generation;
    c.conflict = true;
    c.evaluate(820, &commands);
    assert_eq!(c.status(830).inhibition.request_state, "accepted");
    assert_eq!(age(&mut c, 830), Some(530));
    c.result(
        ResultEvent::Native {
            generation,
            owned: true,
            state: "accepted".into(),
            failed: false,
            acquired: false,
            released: false,
            lost: false,
            issue: None,
        },
        850,
    );
    c.evaluate(850, &commands);
    assert_eq!(c.status(860).inhibition.request_state, "releasing");
    assert_eq!(age(&mut c, 860), None);
    c.config.set_paused(true).unwrap();
    c.evaluate(900, &commands);
    result(&mut c, 950, "none", false);
    assert_eq!(age(&mut c, 1000), Some(100));
    let mut restarted = controller(dir.path());
    restarted.evaluate(0, &commands);
    assert_eq!(age(&mut restarted, 20), Some(20));
    c.servers
        .values_mut()
        .next()
        .unwrap()
        .observation
        .commit(vec![], 1100)
        .unwrap();
    c.config.set_paused(false).unwrap();
    c.evaluate(1100, &commands);
    assert_eq!(age(&mut c, 1500), Some(400));
}

async fn stop_worker(commands: &mpsc::Sender<NativeCommand>) {
    let (done, wait) = tokio::sync::oneshot::channel();
    commands.try_send(NativeCommand::Stop { done }).unwrap();
    tokio::time::timeout(Duration::from_secs(5), wait)
        .await
        .expect("native worker did not stop")
        .unwrap();
}

#[tokio::test]
async fn delayed_acquire_is_released_after_pause_invalidates_generation() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    prepare_eligible_work(&mut c, dir.path(), 0);

    let started = Arc::new(tokio::sync::Notify::new());
    let gate = Arc::new(tokio::sync::Notify::new());
    let live = Arc::new(AtomicUsize::new(0));
    let releases = Arc::new(AtomicUsize::new(0));
    let (tx, mut results) = mpsc::channel(8);
    let commands = native_worker(
        tx,
        Box::new(SlowFactory {
            started: started.clone(),
            gate: gate.clone(),
            live: live.clone(),
            acquire_fails: Default::default(),
            acquires: Arc::new(AtomicUsize::new(0)),
            fails: Default::default(),
            releases: releases.clone(),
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
    c.result(next_result(&mut results).await, 3);
    c.evaluate(3, &commands);
    c.result(next_result(&mut results).await, 4);
    assert_eq!(live.load(Ordering::SeqCst), 0);
    assert_eq!(releases.load(Ordering::SeqCst), 1);
    assert!(!c.native.owned);
    assert_eq!(c.counters.native_acquires, 1);
    assert_eq!(c.counters.native_releases, 1);
    assert!(c.counters.old_results_ignored > 0);
    stop_worker(&commands).await;
}

#[derive(Default)]
struct Script {
    states: VecDeque<Option<&'static str>>,
    acquire_fails: bool,
    release_fails: bool,
    releases: usize,
    release_gate: Option<(usize, Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
}

#[derive(Clone, Default)]
struct ScriptBackend(Arc<Mutex<Script>>);

#[async_trait::async_trait]
impl PowerBackend for ScriptBackend {
    async fn acquire(&self, _: &Kind) -> anyhow::Result<Box<dyn OwnedRequest>> {
        anyhow::ensure!(
            !self.0.lock().unwrap().acquire_fails,
            "injected acquisition failure"
        );
        Ok(Box::new(self.clone()))
    }
}

#[async_trait::async_trait]
impl OwnedRequest for ScriptBackend {
    async fn state(&mut self) -> anyhow::Result<String> {
        let mut script = self.0.lock().unwrap();
        let state = script.states.pop_front().expect("unexpected state call");
        state
            .map(String::from)
            .ok_or_else(|| anyhow::anyhow!("injected state failure"))
    }

    async fn release(&mut self) -> anyhow::Result<()> {
        let gate = {
            let mut script = self.0.lock().unwrap();
            script.releases += 1;
            let attempt = script.releases;
            script
                .release_gate
                .as_ref()
                .filter(|(at, _, _)| *at == attempt)
                .map(|(_, started, gate)| (started.clone(), gate.clone()))
        };
        if let Some((started, gate)) = gate {
            started.notify_one();
            gate.notified().await;
        }
        anyhow::ensure!(
            !self.0.lock().unwrap().release_fails,
            "injected release failure"
        );
        Ok(())
    }
}

async fn run_command(
    commands: &mpsc::Sender<NativeCommand>,
    results: &mut mpsc::Receiver<ResultEvent>,
    command: NativeCommand,
) -> ResultEvent {
    commands.try_send(command).unwrap();
    next_result(results).await
}

async fn next_result(results: &mut mpsc::Receiver<ResultEvent>) -> ResultEvent {
    tokio::time::timeout(Duration::from_secs(5), results.recv())
        .await
        .expect("native operation did not complete")
        .expect("native worker exited without a result")
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn obsolete_release_retires_suppression_only_with_the_request() {
    check_suppression_during_withdrawal(None).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn obsolete_check_can_confirm_the_desktop_lifted_suppression() {
    for state in ["accepted", "pending", "suppressed"] {
        check_suppression_during_withdrawal(Some(state)).await;
    }
}

#[cfg(target_os = "linux")]
async fn check_suppression_during_withdrawal(check: Option<&'static str>) {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    prepare_eligible_work(&mut c, dir.path(), 0);
    c.desktop = "unknown".into();
    let started = Arc::new(tokio::sync::Notify::new());
    let gate = Arc::new(tokio::sync::Notify::new());
    let backend = ScriptBackend::default();
    {
        let mut script = backend.0.lock().unwrap();
        script.states.push_back(Some("suppressed"));
        if let Some(state) = check {
            script.states.push_back(Some(state));
        }
        script.release_gate = Some((1, started.clone(), gate.clone()));
    }
    let (tx, mut results) = mpsc::channel(2);
    let commands = native_worker(tx, Box::new(backend.clone()));
    let select = |c: &mut Controller, method: &str, now| {
        c.config
            .apply_settings(ipc::SettingsPatch {
                linux_backend: Some(method.into()),
                ..Default::default()
            })
            .unwrap();
        c.evaluate(now, &commands);
    };
    select(&mut c, "kde", 0);
    c.result(next_result(&mut results).await, 0);
    assert_eq!(
        c.status(0).inhibition.last_error.unwrap().code,
        "desktop_suppressed"
    );
    if check.is_some() {
        // Delay delivery of the health check until selection has changed.
        c.evaluate(1000, &commands);
        let result = next_result(&mut results).await;
        select(&mut c, "auto", 1001);
        c.result(result, 1002);
        c.evaluate(1002, &commands);
    } else {
        select(&mut c, "auto", 1);
    }
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    let now = if check.is_some() { 1003 } else { 2 };
    if check.is_none() {
        c.config.set_paused(true).unwrap();
        c.evaluate(now, &commands);
    }
    let pending = c.status(now);
    assert_eq!(pending.inhibition.resource_owned, Some(true));
    assert_eq!(
        pending.inhibition.last_error.unwrap().code,
        "unsupported_profile"
    );
    assert_eq!(
        pending
            .diagnostics
            .unwrap()
            .issues
            .iter()
            .any(|i| i.code == "desktop_suppressed"),
        check.is_none_or(|state| state == "suppressed"),
        "latest observation: {check:?}"
    );
    gate.notify_one();
    c.result(next_result(&mut results).await, now + 1);
    assert_eq!(c.counters.old_results_ignored, 1);
    assert_eq!(c.status(now + 1).inhibition.resource_owned, Some(false));
    if check.is_some() {
        c.config.set_paused(true).unwrap();
    }
    select(&mut c, "kde", now + 2);
    let cleared = c.status(now + 2);
    assert!(
        cleared.inhibition.last_error.is_none(),
        "{:?}",
        cleared.inhibition.last_error
    );
    assert!(
        !cleared
            .diagnostics
            .unwrap()
            .issues
            .iter()
            .any(|i| i.code == "desktop_suppressed")
    );
    assert_eq!(c.counters.native_acquires, 1);
    assert_eq!(c.counters.native_releases, 1);
    stop_worker(&commands).await;
}

#[tokio::test]
async fn native_worker_reconciles_release_and_failed_check_from_post_operation_state() {
    // Exercise both cleanup paths. None in the script is an error, while
    // Some("none") is positive evidence of relinquishment.
    for check in [false, true] {
        for (release_fails, after, expected) in [
            (false, None, "none"),
            (true, Some("none"), "none"),
            (true, Some("accepted"), "accepted"),
            (true, None, "unknown"),
        ] {
            let backend = ScriptBackend::default();
            {
                let mut script = backend.0.lock().unwrap();
                script.release_fails = release_fails;
                script.states.push_back(Some("accepted"));
                if check {
                    script.states.push_back(None);
                }
                if release_fails {
                    script.states.push_back(after);
                }
            }
            let (tx, mut results) = mpsc::channel(4);
            let commands = native_worker(tx, Box::new(backend.clone()));
            let acquire = NativeCommand::Acquire {
                generation: 0,
                kind: Kind::Hypridle,
            };
            assert!(matches!(
                run_command(&commands, &mut results, acquire).await,
                ResultEvent::Native {
                    owned: true,
                    acquired: true,
                    failed: false,
                    ..
                }
            ));
            let command = if check {
                NativeCommand::Check { generation: 0 }
            } else {
                NativeCommand::Release { generation: 0 }
            };
            let event = run_command(&commands, &mut results, command).await;
            let ResultEvent::Native {
                owned,
                state,
                failed,
                released,
                lost,
                ..
            } = &event
            else {
                unreachable!()
            };
            assert_eq!(state, expected);
            assert_eq!(*owned, expected != "none");
            assert_eq!(*released, expected == "none");
            assert_eq!(*failed, check || release_fails);
            assert_eq!(
                *lost,
                check && expected == "none",
                "check={check}, state={expected}"
            );
            let dir = fixtures::tempdir();
            let mut c = controller(dir.path());
            c.result(event, 2);
            assert_eq!(
                c.counters.backend_losses,
                u64::from(check && expected == "none")
            );
            let reported = c.status(2).inhibition.resource_owned;
            assert_eq!(
                reported,
                (expected != "unknown").then_some(expected != "none")
            );
            {
                let script = backend.0.lock().unwrap();
                assert!(script.states.is_empty());
                assert_eq!(script.releases, 1);
            }
            stop_worker(&commands).await;
        }
    }
}

#[tokio::test]
async fn a_check_that_confirms_loss_needs_no_cleanup_call() {
    let backend = ScriptBackend::default();
    backend
        .0
        .lock()
        .unwrap()
        .states
        .extend([Some("accepted"), Some("none")]);
    let (tx, mut results) = mpsc::channel(2);
    let commands = native_worker(tx, Box::new(backend.clone()));
    let acquire = NativeCommand::Acquire {
        generation: 0,
        kind: Kind::Hypridle,
    };
    run_command(&commands, &mut results, acquire).await;
    let check = run_command(
        &commands,
        &mut results,
        NativeCommand::Check { generation: 0 },
    )
    .await;
    assert!(matches!(
        check,
        ResultEvent::Native {
            owned: false,
            failed: false,
            released: true,
            lost: true,
            ..
        }
    ));
    stop_worker(&commands).await;
    assert_eq!(backend.0.lock().unwrap().releases, 0);
}

#[tokio::test]
async fn failed_check_relinquishes_closed_request_once_in_controller_status() {
    let backend = ScriptBackend::default();
    backend
        .0
        .lock()
        .unwrap()
        .states
        .extend([Some("accepted"), None, Some("none")]);
    backend.0.lock().unwrap().release_fails = true;
    assert_lost_request(Box::new(backend), async {}).await;
}

pub(crate) async fn assert_lost_request(
    backend: Box<dyn PowerBackend>,
    lose_service: impl std::future::Future<Output = ()>,
) {
    let dir = fixtures::tempdir();
    let (tx, mut results) = mpsc::channel(4);
    let commands = native_worker(tx, backend);
    let mut c = controller(dir.path());
    prepare_eligible_work(&mut c, dir.path(), 0);
    c.config
        .apply_settings(ipc::SettingsPatch {
            linux_backend: Some("gnome".into()),
            ..Default::default()
        })
        .unwrap();
    c.evaluate(0, &commands);
    let acquired_event = next_result(&mut results).await;
    assert!(
        matches!(&acquired_event, ResultEvent::Native {owned: true, acquired: true, failed: false, state, ..} if state == "accepted")
    );
    c.result(acquired_event, 0);
    lose_service.await;
    c.evaluate(1000, &commands);
    let failed_check = next_result(&mut results).await;
    assert!(matches!(
        &failed_check,
        ResultEvent::Native {
            owned: false,
            failed: true,
            lost: true,
            released: true,
            ..
        }
    ));
    c.result(failed_check, 1000);
    let status = c.status(1000);
    assert_eq!(status.inhibition.resource_owned, Some(false));
    assert_eq!(status.inhibition.request_state, "none");
    assert!(status.inhibition.last_error.is_some());
    assert_eq!(c.counters.native_acquires, 1);
    assert_eq!(c.counters.native_releases, 1);
    assert_eq!(c.counters.native_failures, 1);
    assert_eq!(c.counters.backend_losses, 1);

    c.evaluate(1999, &commands);
    assert!(!c.native_busy);
    assert_eq!(c.counters.native_releases, 1);
    assert_eq!(c.counters.native_failures, 1);
    assert_eq!(c.counters.backend_losses, 1);
    assert_eq!(
        c.status(1999).inhibition.last_error.unwrap().code,
        "backend_unavailable"
    );
    stop_worker(&commands).await;
}

#[tokio::test]
async fn repeated_acquisitions_lost_during_verification_keep_the_retry_schedule() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    prepare_eligible_work(&mut c, dir.path(), 0);
    let backend = ScriptBackend::default();
    backend.0.lock().unwrap().states.extend([None, None, None]);
    let (tx, mut results) = mpsc::channel(2);
    let commands = native_worker(tx, Box::new(backend.clone()));
    for (now, next, count) in [(0, 1000, 1), (1000, 3000, 2), (3000, 8000, 3)] {
        c.evaluate(now, &commands);
        c.result(next_result(&mut results).await, now);
        assert_eq!(c.counters.native_acquires, count);
        assert_eq!(c.counters.backend_losses, count);
        assert_eq!(c.counters.native_releases, count);
        assert_eq!(c.counters.native_failures, count);
        assert_eq!(c.native_due, next);
        c.evaluate(next - 1, &commands);
        assert!(!c.native_busy);
    }
    stop_worker(&commands).await;
    assert_eq!(backend.0.lock().unwrap().releases, 3);
}

#[tokio::test]
async fn relinquished_resource_does_not_inflate_a_later_acquisition_retry() {
    for explicit in [true, false] {
        let dir = fixtures::tempdir();
        let mut c = controller(dir.path());
        prepare_eligible_work(&mut c, dir.path(), 0);
        let backend = ScriptBackend::default();
        let (tx, mut results) = mpsc::channel(2);
        let commands = native_worker(tx, Box::new(backend.clone()));
        {
            let mut script = backend.0.lock().unwrap();
            script.states.push_back(Some("accepted"));
            if !explicit {
                script.states.push_back(None);
            }
            script.states.extend([Some("none"), Some("accepted")]);
            script.release_fails = true;
        }
        c.evaluate(0, &commands);
        c.result(next_result(&mut results).await, 0);
        if explicit {
            c.config.set_paused(true).unwrap();
        }
        c.evaluate(1000, &commands);
        c.result(next_result(&mut results).await, 1000);
        assert_eq!(c.counters.native_releases, 1);
        assert_eq!(c.counters.backend_losses, u64::from(!explicit));
        assert_eq!(c.status(1000).inhibition.resource_owned, Some(false));
        assert!(c.status(1000).inhibition.last_error.is_some());
        if explicit {
            c.config.set_paused(false).unwrap();
        }
        backend.0.lock().unwrap().acquire_fails = true;
        c.evaluate(2000, &commands);
        c.result(next_result(&mut results).await, 2000);
        assert_eq!(c.native_due, 3000, "explicit={explicit}");
        assert_eq!(c.counters.native_failures, 2);
        c.evaluate(2999, &commands);
        assert!(!c.native_busy);
        assert!(c.status(2999).inhibition.last_error.is_some());
        backend.0.lock().unwrap().acquire_fails = false;
        c.evaluate(3000, &commands);
        c.result(next_result(&mut results).await, 3000);
        assert_eq!(c.counters.native_acquires, 2);
        assert_eq!(c.counters.native_releases, 1);
        assert_eq!(c.status(3000).inhibition.resource_owned, Some(true));
        assert!(c.status(3000).inhibition.last_error.is_none());
        backend.0.lock().unwrap().release_fails = false;
        stop_worker(&commands).await;
    }
}

#[tokio::test]
async fn retained_after_failed_check_gets_a_new_retry_schedule_on_pause() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    prepare_eligible_work(&mut c, dir.path(), 0);
    let backend = ScriptBackend::default();
    {
        let mut script = backend.0.lock().unwrap();
        script
            .states
            .extend([Some("accepted"), None, Some("accepted"), Some("accepted")]);
        script.release_fails = true;
    }
    let (tx, mut results) = mpsc::channel(2);
    let commands = native_worker(tx, Box::new(backend.clone()));
    for now in [0, 1000] {
        c.evaluate(now, &commands);
        c.result(next_result(&mut results).await, now);
    }
    c.config.set_paused(true).unwrap();
    c.evaluate(1001, &commands);
    c.result(next_result(&mut results).await, 1001);
    assert_eq!(backend.0.lock().unwrap().releases, 2);
    assert_eq!(c.native_due, 2001);
    assert_eq!(c.counters.backend_losses, 0);
    assert_eq!(c.counters.native_failures, 2);
    backend.0.lock().unwrap().release_fails = false;
    stop_worker(&commands).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn post_wake_work_cannot_reuse_a_request_whose_release_failed() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    prepare_eligible_work(&mut c, dir.path(), 0);
    let backend = ScriptBackend::default();
    backend
        .0
        .lock()
        .unwrap()
        .states
        .extend([Some("accepted"); 4]);
    let (tx, mut results) = mpsc::channel(4);
    let commands = native_worker(tx, Box::new(backend.clone()));
    c.evaluate(0, &commands);
    c.result(next_result(&mut results).await, 0);
    assert!(c.native.owned);

    backend.0.lock().unwrap().release_fails = true;
    let wake = CHECK_FRESH_MS + 1;
    assert!(c.observe_gap(wake));
    c.evaluate(wake, &commands);
    c.result(next_result(&mut results).await, wake);
    assert!(c.native.owned);
    assert_eq!(backend.0.lock().unwrap().releases, 1);
    assert_eq!(c.native_due, wake + 1000);

    // Herdr replies during the retry delay. The same backend is wanted,
    // but a successful state check would only confirm the pre-sleep request.
    backend.0.lock().unwrap().release_fails = false;
    let fresh = wake + 100;
    prepare_eligible_work(&mut c, dir.path(), fresh);
    c.evaluate(fresh, &commands);
    assert!(c.decision.desired);
    assert_eq!(c.native_due, fresh);
    c.result(next_result(&mut results).await, fresh);
    assert_eq!(backend.0.lock().unwrap().releases, 2);
    assert!(!c.native.owned);
    c.evaluate(c.native_due, &commands);
    c.result(next_result(&mut results).await, c.native_due);
    assert_eq!(c.counters.native_acquires, 2);
    assert!(c.native.owned);
    stop_worker(&commands).await;
}

#[tokio::test]
async fn deferred_publication_withdraws_before_health_check_without_hot_retry() {
    revalidation_withdrawal(false, false).await;
}

#[tokio::test]
async fn revalidation_does_not_restart_withdrawal_for_a_desktop_conflict() {
    revalidation_withdrawal(true, false).await;
}

#[tokio::test]
async fn pause_during_release_retry_does_not_preserve_the_resolved_failure() {
    revalidation_withdrawal(false, true).await;
}

fn lose_eligibility_during_revalidation(
    c: &mut Controller,
    commands: &mpsc::Sender<NativeCommand>,
) {
    c.result(
        ResultEvent::Root {
            generation: 0,
            discovery: Ok(vec![]),
            source_change: None,
            eligibility: Err((
                protocol::Failure::Unavailable,
                PeerCursor::default(),
                vec![],
            )),
        },
        4400,
    );
    assert_eq!(c.eligibility(4400), (false, true));
    c.evaluate(4400, commands);
    assert!(
        c.decision.desired,
        "retained eligibility keeps intent desired"
    );
}

#[tokio::test]
async fn a_late_failed_check_still_reports_loss_during_revalidation() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    c.revalidation_until = 5000;
    prepare_eligible_work(&mut c, dir.path(), 3200);
    let backend = ScriptBackend::default();
    {
        let mut script = backend.0.lock().unwrap();
        script.states.extend([Some("accepted"), None, Some("none")]);
        script.release_fails = true;
    }
    let (tx, mut results) = mpsc::channel(4);
    let commands = native_worker(tx, Box::new(backend.clone()));
    c.evaluate(3200, &commands);
    c.result(next_result(&mut results).await, 3200);
    c.evaluate(4200, &commands);
    let check = next_result(&mut results).await;
    lose_eligibility_during_revalidation(&mut c, &commands);
    c.result(check, 4401);
    c.evaluate(4401, &commands);
    assert_eq!(backend.0.lock().unwrap().releases, 1);
    assert_eq!(c.counters.native_failures, 1);
    assert_eq!(c.counters.backend_losses, 1);
    assert!(!c.native_busy);
    let status = c.status(4401);
    assert_eq!(status.inhibition.resource_owned, Some(false));
    assert_eq!(
        status
            .inhibition
            .last_error
            .as_ref()
            .map(|i| i.code.as_str()),
        Some("backend_unavailable")
    );
    assert!(
        status
            .diagnostics
            .unwrap()
            .issues
            .iter()
            .any(|i| i.code == "backend_unavailable")
    );
    stop_worker(&commands).await;
}

async fn revalidation_withdrawal(conflict: bool, pause_during_retry: bool) {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    c.revalidation_until = 5000;
    prepare_eligible_work(&mut c, dir.path(), 3200);

    let backend = ScriptBackend::default();
    {
        let mut script = backend.0.lock().unwrap();
        script
            .states
            .extend([Some("accepted"), Some("accepted"), Some("accepted")]);
        script.release_fails = true;
    }
    let (tx, mut results) = mpsc::channel(4);
    let commands = native_worker(tx, Box::new(backend.clone()));

    // Late startup admission makes the first routine check due at 4.2 s.
    c.evaluate(3200, &commands);
    c.result(next_result(&mut results).await, 3200);
    assert!(c.native.owned);
    assert_eq!(c.counters.native_acquires, 1);
    c.evaluate(4200, &commands);
    c.result(next_result(&mut results).await, 4200);
    assert_eq!(c.native_due, 5200);

    if conflict {
        let other = request(dir.path(), "another desktop", c.bus.clone());
        assert!(c.register(other, 4300).is_err());
        c.evaluate(4300, &commands);
        c.result(next_result(&mut results).await, 4300);
        assert_eq!(backend.0.lock().unwrap().releases, 1);
        assert_eq!(c.native_due, 5300);
    }

    lose_eligibility_during_revalidation(&mut c, &commands);
    if !conflict {
        assert!(
            c.native_busy,
            "the first withdrawal must not wait for the health check"
        );
        c.result(next_result(&mut results).await, 4400);
    }
    assert_eq!(backend.0.lock().unwrap().releases, 1);
    assert!(c.native.owned, "failed release still owns the same request");
    assert_eq!(c.status(4400).inhibition.resource_owned, Some(true));
    let due = if conflict { 5300 } else { 5400 };
    assert_eq!(c.native_due, due);

    for now in [4400, 5000, due - 1] {
        c.evaluate(now, &commands);
        assert!(
            !c.native_busy,
            "release retried before its deadline at {now}"
        );
        assert_eq!(backend.0.lock().unwrap().releases, 1);
    }
    // The five-second revalidation window has ended, but the failed release
    // still has to finish. A routine Check here would retain the request.
    backend.0.lock().unwrap().release_fails = false;
    c.evaluate(due, &commands);
    let result = next_result(&mut results).await;
    if pause_during_retry {
        c.config.set_paused(true).unwrap();
        c.evaluate(due + 1, &commands);
        assert_eq!(
            c.status(due + 1).inhibition.last_error.unwrap().code,
            "backend_unavailable"
        );
    }
    c.result(result, due + 2);
    assert_eq!(backend.0.lock().unwrap().releases, 2);
    assert_eq!(c.counters.native_releases, 1);
    assert!(!c.native.owned);
    c.evaluate(due + 3, &commands);
    let status = c.status(due + 3);
    assert_eq!(
        status
            .inhibition
            .last_error
            .as_ref()
            .map(|i| i.code.as_str()),
        conflict.then_some("desktop_context_conflict")
    );
    assert!(
        !status
            .diagnostics
            .unwrap()
            .issues
            .iter()
            .any(|i| i.code == "backend_unavailable")
    );
    assert!(!c.decision.desired);
    assert!(!c.native_busy);
    stop_worker(&commands).await;
}

#[tokio::test]
async fn release_retry_schedule_throttles_retained_resource_until_each_due_time() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    prepare_eligible_work(&mut c, dir.path(), 0);

    let started = Arc::new(tokio::sync::Notify::new());
    let gate = Arc::new(tokio::sync::Notify::new());
    gate.notify_one();
    let live = Arc::new(AtomicUsize::new(0));
    let acquire_fails = Arc::new(AtomicUsize::new(0));
    let acquires = Arc::new(AtomicUsize::new(0));
    let releases = Arc::new(AtomicUsize::new(0));
    let (tx, mut results) = mpsc::channel(16);
    let commands = native_worker(
        tx.clone(),
        Box::new(SlowFactory {
            started,
            gate,
            live: live.clone(),
            acquire_fails,
            acquires: acquires.clone(),
            fails: Arc::new(AtomicUsize::new(3)),
            releases: releases.clone(),
        }),
    );
    c.evaluate(0, &commands);
    assert!(
        c.decision.desired,
        "fresh working evidence must be eligible"
    );
    assert!(c.native_busy, "eligible work should start acquisition");
    c.result(next_result(&mut results).await, 0);
    assert!(c.native.owned);
    assert_eq!(acquires.load(Ordering::SeqCst), 1);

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
        10,
        &commands,
    );
    assert!(rx.await.unwrap().reply.error.is_none());
    assert!(
        c.native_busy,
        "Pause must start the first release immediately"
    );
    c.result(next_result(&mut results).await, 10);
    assert_eq!(releases.load(Ordering::SeqCst), 1);
    assert!(c.native.owned);
    assert_eq!(c.native_due, 1010);
    c.evaluate(10, &commands);
    assert!(
        !c.native_busy,
        "a repeated evaluation must not bypass release backoff"
    );
    assert_eq!(releases.load(Ordering::SeqCst), 1);

    // Keep discovery and snapshots out of the shared result channel so the
    // next result can only come from a native command issued by the controller.
    if let Some(root) = &mut c.root {
        root.due = u64::MAX;
    }
    for server in c.servers.values_mut() {
        server.due = u64::MAX;
    }
    assert!(!c.tick(10, &tx, &commands));
    assert!(
        !c.native_busy,
        "a repeated tick must not bypass release backoff"
    );
    let hint = request(dir.path(), "Hyprland", c.bus.clone());
    let (reply, rx) = tokio::sync::oneshot::channel();
    c.control(
        Incoming {
            request: ipc::Request {
                protocol_version: 1,
                request_id: "hint".into(),
                operation: Operation::RegisterAndRefresh { registration: hint },
            },
            reply,
        },
        10,
        &commands,
    );
    assert!(rx.await.unwrap().reply.error.is_none());
    assert_eq!(c.counters.hints_received, 2);
    assert!(
        !c.native_busy,
        "an unchanged registration hint must not bypass release backoff"
    );
    assert_eq!(releases.load(Ordering::SeqCst), 1);

    for (due, next_due, attempts_before) in [(1010, 3010, 1), (3010, 8010, 2)] {
        c.evaluate(due - 1, &commands);
        assert!(!c.native_busy, "release ran before due at {due}");
        assert_eq!(releases.load(Ordering::SeqCst), attempts_before);
        c.evaluate(due, &commands);
        assert!(c.native_busy, "release did not run at due {due}");
        c.result(next_result(&mut results).await, due);
        assert_eq!(releases.load(Ordering::SeqCst), attempts_before + 1);
        assert!(c.native.owned);
        assert_eq!(c.native_due, next_due);
        c.evaluate(due, &commands);
        assert!(!c.native_busy, "release ran twice at due {due}");
    }

    c.evaluate(8009, &commands);
    assert!(
        !c.native_busy,
        "release ran before the capped retry at 8010"
    );
    c.evaluate(8010, &commands);
    assert!(c.native_busy);
    c.result(next_result(&mut results).await, 8010);
    assert_eq!(releases.load(Ordering::SeqCst), 4);
    assert_eq!(live.load(Ordering::SeqCst), 0);
    assert!(!c.native.owned);
    assert_eq!(c.counters.native_releases, 1);
    assert_eq!(c.counters.native_failures, 3);
    assert_eq!(c.status(8010).inhibition.resource_owned, Some(false));
    assert!(c.status(8010).inhibition.last_error.is_none());
    c.evaluate(8010, &commands);
    assert!(!c.native_busy);
    stop_worker(&commands).await;
    assert_eq!(releases.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn obsolete_successful_acquisition_does_not_inflate_the_first_release_retry() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    prepare_eligible_work(&mut c, dir.path(), 0);

    let started = Arc::new(tokio::sync::Notify::new());
    let gate = Arc::new(tokio::sync::Notify::new());
    let live = Arc::new(AtomicUsize::new(0));
    let acquire_fails = Arc::new(AtomicUsize::new(1));
    let acquires = Arc::new(AtomicUsize::new(0));
    let releases = Arc::new(AtomicUsize::new(0));
    let (tx, mut results) = mpsc::channel(8);
    let commands = native_worker(
        tx,
        Box::new(SlowFactory {
            started: started.clone(),
            gate: gate.clone(),
            live: live.clone(),
            acquire_fails,
            acquires: acquires.clone(),
            fails: Arc::new(AtomicUsize::new(1)),
            releases: releases.clone(),
        }),
    );

    c.evaluate(0, &commands);
    assert!(
        c.decision.desired,
        "fresh working evidence must be eligible"
    );
    assert!(c.native_busy);
    c.result(next_result(&mut results).await, 0);
    assert_eq!(acquires.load(Ordering::SeqCst), 1);
    assert!(!c.native.owned);
    assert_eq!(c.native_errors, 1);
    assert_eq!(c.native_due, 1000);

    c.evaluate(999, &commands);
    assert!(!c.native_busy, "failed acquisition retry ran before due");
    assert_eq!(acquires.load(Ordering::SeqCst), 1);
    c.evaluate(1000, &commands);
    assert!(c.native_busy);
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("successful retry acquisition should start");
    assert_eq!(acquires.load(Ordering::SeqCst), 2);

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
        1001,
        &commands,
    );
    assert!(rx.await.unwrap().reply.error.is_none());
    assert!(!c.decision.desired);
    assert!(
        c.native_busy,
        "Pause must not interrupt the in-flight acquisition"
    );

    gate.notify_one();
    c.result(next_result(&mut results).await, 1002);
    assert!(!c.decision.desired, "obsolete work must not restore intent");
    assert!(c.native.owned);
    assert!(c.native_obsolete);
    assert_eq!(
        c.native_errors, 0,
        "actual acquisition success resets failures"
    );
    c.evaluate(1002, &commands);
    assert!(
        c.native_busy,
        "obsolete ownership must be cleaned up immediately"
    );
    c.result(next_result(&mut results).await, 1002);
    assert_eq!(releases.load(Ordering::SeqCst), 1);
    assert!(
        c.native.owned,
        "injected first release failure must retain ownership"
    );
    assert_eq!(c.native_errors, 1);
    assert_eq!(
        c.native_due, 2002,
        "first release retry is one second later"
    );

    c.evaluate(2001, &commands);
    assert!(
        !c.native_busy,
        "withdrawal retry ran before its one-second deadline"
    );
    assert_eq!(releases.load(Ordering::SeqCst), 1);
    c.evaluate(2002, &commands);
    assert!(c.native_busy);
    c.result(next_result(&mut results).await, 2002);
    assert_eq!(releases.load(Ordering::SeqCst), 2);
    assert!(!c.native.owned);
    assert_eq!(c.counters.native_acquires, 1);
    assert_eq!(c.counters.native_releases, 1);
    assert_eq!(c.counters.native_failures, 2);
    stop_worker(&commands).await;
    assert_eq!(live.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn uncertain_ownership_stays_unknown_during_a_gated_release_retry() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    c.desktop = "Hyprland".into();
    c.config
        .apply_settings(ipc::SettingsPatch {
            linux_backend: Some("hypridle".into()),
            ..Default::default()
        })
        .unwrap();
    let kind = backend::select("hypridle", "Hyprland").unwrap();
    c.selected = Some(kind.clone());
    c.native.backend = Some(kind.name().into());

    let started = Arc::new(tokio::sync::Notify::new());
    let gate = Arc::new(tokio::sync::Notify::new());
    let backend = ScriptBackend::default();
    {
        let mut script = backend.0.lock().unwrap();
        script
            .states
            .extend([Some("accepted"), None, Some("accepted")]);
        script.release_fails = true;
        script.release_gate = Some((2, started.clone(), gate.clone()));
    }
    let (tx, mut results) = mpsc::channel(4);
    let commands = native_worker(tx, Box::new(backend.clone()));
    c.native_busy = true;
    c.result(
        run_command(
            &commands,
            &mut results,
            NativeCommand::Acquire {
                generation: 0,
                kind,
            },
        )
        .await,
        0,
    );
    assert!(c.native.owned);
    c.native_busy = true;
    c.result(
        run_command(
            &commands,
            &mut results,
            NativeCommand::Release { generation: 0 },
        )
        .await,
        10,
    );
    assert_eq!(c.native.request_state, "unknown");
    assert_eq!(c.status(10).inhibition.resource_owned, None);
    assert_eq!(c.native_due, 1010);
    assert_eq!(backend.0.lock().unwrap().releases, 1);

    c.evaluate(1009, &commands);
    assert!(
        !c.native_busy,
        "unknown release retry ran before its deadline"
    );
    c.evaluate(1010, &commands);
    assert!(c.native_busy);
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("second release should reach its gate");
    assert_eq!(backend.0.lock().unwrap().releases, 2);
    let pending = c.status(1010);
    assert_eq!(pending.inhibition.resource_owned, None);
    assert_eq!(pending.inhibition.request_state, "unknown");

    gate.notify_one();
    c.result(next_result(&mut results).await, 1010);
    assert_eq!(c.status(1010).inhibition.resource_owned, Some(true));
    assert_eq!(c.status(1010).inhibition.request_state, "accepted");
    stop_worker(&commands).await;
}

#[tokio::test]
async fn stop_attempts_cleanup_during_release_backoff() {
    let (tx, mut results) = mpsc::channel(8);
    let live = Arc::new(AtomicUsize::new(0));
    let releases = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(tokio::sync::Notify::new());
    gate.notify_one();
    let commands = native_worker(
        tx,
        Box::new(SlowFactory {
            started: Default::default(),
            gate,
            live: live.clone(),
            acquire_fails: Default::default(),
            acquires: Arc::new(AtomicUsize::new(0)),
            fails: Arc::new(AtomicUsize::new(1)),
            releases: releases.clone(),
        }),
    );
    run_command(
        &commands,
        &mut results,
        NativeCommand::Acquire {
            generation: 0,
            kind: Kind::Hypridle,
        },
    )
    .await;
    assert!(matches!(
        run_command(
            &commands,
            &mut results,
            NativeCommand::Release { generation: 1 }
        )
        .await,
        ResultEvent::Native {
            owned: true,
            failed: true,
            released: false,
            ..
        }
    ));
    assert_eq!(releases.load(Ordering::SeqCst), 1);

    stop_worker(&commands).await;
    assert_eq!(releases.load(Ordering::SeqCst), 2);
    assert_eq!(live.load(Ordering::SeqCst), 0);
}
