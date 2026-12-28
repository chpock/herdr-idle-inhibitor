use super::*;
use herdr_idle_inhibitor::runtime::{singleton::Owner, update};
use std::{fs, os::unix::fs::OpenOptionsExt};

impl Fixture {
    pub(super) async fn hold_queue(&self) -> fs::File {
        let path = self.paths.runtime.join("queue.lock");
        let writer = fs::File::options()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        wait_for_writer(&writer).await;
        writer
    }

    async fn wait_for_drain(&mut self) {
        let path = self.paths.runtime.join("queue.lock");
        let worker = self._dir.children_mut().last().unwrap().id();
        tokio::time::timeout(Duration::from_secs(8), async {
            while !fs::read_dir(format!("/proc/{worker}/fd"))
                .unwrap()
                .flatten()
                .any(|fd| fs::read_link(fd.path()).is_ok_and(|target| target == path))
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
    }

    pub(super) fn extra(&mut self, label: &str) -> (Registration, Arc<AtomicUsize>) {
        self.extra_at(label, self.root.clone())
    }
    pub(super) fn extra_at(
        &mut self,
        label: &str,
        root: PathBuf,
    ) -> (Registration, Arc<AtomicUsize>) {
        let r = self.extra_registration(label, root);
        let calls = Arc::new(AtomicUsize::new(0));
        let plugin = serde_json::json!({"plugin_id":"herdr-idle-inhibitor","enabled":true,"plugin_root":r.plugin_root});
        self.servers.push(spawn_peer(
            &r.endpoint,
            move || plugin.clone(),
            calls.clone(),
        ));
        (r, calls)
    }
    pub(super) fn extra_registration(&self, label: &str, root: PathBuf) -> Registration {
        let mut r = self.registration.clone();
        r.plugin_root = root;
        let dir = self._dir.path();
        r.herdr_bin = dir.join(label);
        fs::copy(&self.registration.herdr_bin, &r.herdr_bin).unwrap();
        r.endpoint = dir
            .join(format!("{label}.sock"))
            .to_string_lossy()
            .into_owned();
        let sessions = dir.join(format!("{label}.json"));
        private_json(
            &sessions,
            &serde_json::json!({"sessions":[{"name":label,"running":true,"socket_path":r.endpoint}]}),
        );
        r.env.insert(
            "HERDR_CONFIG_PATH".into(),
            sessions.to_string_lossy().into_owned(),
        );
        r
    }

    pub(super) async fn prepare(&mut self, failure: Option<&str>) -> PathBuf {
        if let Some(mode) = failure {
            let executable = self._dir.path().join("test-candidate");
            assert!(
                Command::new("rustc")
                    .args(["--edition=2024", "tests/support/update_candidate.rs", "-o"])
                    .arg(&executable)
                    .status()
                    .unwrap()
                    .success()
            );
            self.candidate = cache::stage(&executable, &self.paths.state).unwrap();
            fs::write(self.paths.runtime.join("mode"), mode).unwrap();
        }
        let directory = self.worker(&self.plan(5000));
        marker(&mut self._dir, &directory.join("ready.json")).await;
        directory
    }

    pub(super) async fn finished(&mut self, success: bool) {
        let index = self._dir.children_mut().len() - 1;
        self.finished_child(index, success).await;
    }

    async fn finished_child(&mut self, index: usize, success: bool) {
        let worker = &mut self._dir.children_mut()[index];
        let exit = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(code) = worker.try_wait().unwrap() {
                    return code;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("fixture child failed to exit");
        assert_eq!(exit.success(), success, "{exit}");
        assert!(!update::pending(&self.paths).unwrap());
    }

    pub(super) async fn observed(&mut self, servers: u64) -> ipc::Reply {
        status(&mut self._dir, &self.paths.endpoint, |v| {
            v["observation"]["servers_current"] == servers
                && v["observation"]["working_agents_observed"] == 2 * servers
        })
        .await
    }

    pub(super) async fn verify_owner(
        &mut self,
        servers: u64,
        previous: bool,
        config: &[u8],
    ) -> ipc::RuntimeInfo {
        let after = self.observed(servers).await;
        let info = after.details.unwrap().runtime.unwrap();
        assert_eq!(
            info.digest,
            if previous { &self.old } else { &self.candidate }.digest
        );
        assert_eq!(after.status["control"]["paused"], true);
        assert_eq!(
            after.status["diagnostics"]["counters"]["native_acquires"],
            0
        );
        assert_eq!(fs::read(&self.paths.config).unwrap(), config);
        assert!(Owner::claim(self.paths.clone()).unwrap().is_none());
        ipc::query(&self.paths.endpoint, Operation::PrepareUpgrade)
            .await
            .unwrap();
        owner_stopped(&mut self._dir, &self.paths.endpoint, Duration::from_secs(5)).await;
        info
    }
}

async fn wait_for_writer(writer: &fs::File) {
    // A parallel fixture can fork while queue_if_pending holds the lock.
    // Its child keeps the open file description until exec, even with CLOEXEC.
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match writer.try_lock() {
                Ok(()) => break,
                Err(fs::TryLockError::WouldBlock) => tokio::task::yield_now().await,
                Err(fs::TryLockError::Error(error)) => panic!("queue writer: {error}"),
            }
        }
    })
    .await
    .expect("fixture could not acquire the queue before publication");
}

// A successful PrepareUpgrade reply precedes singleton cleanup. In a
// replacement test the child we can wait on is the retired predecessor,
// not the process spawned by the updater that now holds the lock.
async fn wait_for_ownership(paths: &Paths) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while Owner::claim(paths.clone()).unwrap().is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("monitor did not release ownership");
}

#[tokio::test]
async fn publication_ignores_unfinished_files_and_drains_the_committed_activation() {
    let mut f = Fixture::new().await;
    let config = fs::read(&f.paths.config).unwrap();
    let (queued, calls) = f.extra("queued");
    let directory = f.prepare(None).await;
    let lock = fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(f.paths.runtime.join("queue.lock"))
        .unwrap();
    lock.try_lock().unwrap();
    let pending = f.paths.runtime.join("pending");
    fs::create_dir(&pending).unwrap();
    fs::set_permissions(&pending, fs::Permissions::from_mode(0o700)).unwrap();
    let partial = tempfile::NamedTempFile::new_in(&pending).unwrap();
    fs::write(partial.path(), b"{").unwrap();
    let orphan = pending.join(".tmp-abandoned");
    fs::write(&orphan, b"{").unwrap();
    f.publish("new-commit");
    // Wait for the new image itself, not just the announcement of publication.
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if directory.join("error.json").exists() {
                break;
            }
            if let Ok(reply) =
                ipc::query(&f.paths.endpoint, Operation::GetStatus { details: true }).await
                && reply.details.unwrap().runtime.unwrap().digest == f.candidate.digest
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    assert!(update::pending(&f.paths).unwrap());
    private_json(partial.path(), &queued);
    let committed = pending.join(format!("{}.json", uuid::Uuid::new_v4()));
    partial.persist(&committed).unwrap();
    drop(lock);
    f.finished(true).await;
    let info = f.verify_owner(2, false, &config).await;
    assert!(directory.join("complete.json").is_file());
    assert!(info.registrations.contains(&queued));
    assert!(calls.load(Ordering::SeqCst) > 0);
    assert!(!committed.exists());
    assert_eq!(fs::read(orphan).unwrap(), b"{");
}

#[tokio::test]
async fn a_ready_replacement_can_exit_while_a_queue_writer_is_still_active() {
    restart_after_queue_wait(Restart::Candidate).await;
}

#[tokio::test]
async fn failed_restart_after_the_queue_wait_still_restores_the_previous_image() {
    restart_after_queue_wait(Restart::CandidateFails).await;
}

#[tokio::test]
async fn a_restored_monitor_can_exit_before_the_writer_releases_the_queue() {
    restart_after_queue_wait(Restart::Restored).await;
}

enum Restart {
    Candidate,
    CandidateFails,
    Restored,
}

async fn restart_after_queue_wait(case: Restart) {
    let restored = matches!(case, Restart::Restored);
    let expect_previous = !matches!(case, Restart::Candidate);
    let mut f = Fixture::new().await;
    let config = fs::read(&f.paths.config).unwrap();
    let (queued, calls) = f.extra("waiting");
    let directory = f.prepare(restored.then_some("exit")).await;
    assert!(update::queue_if_pending(&f.paths, &queued).await.unwrap());
    let writer = f.hold_queue().await;
    if restored {
        // The restored owner starts successfully but cannot verify its
        // inherited registration. Its normal startup deadline still applies.
        f.servers[0].abort();
    }
    f.publish("new-commit");
    // Wait for the worker's drain, not merely for a socket to appear. The
    // fixture owns the writer lock, so the worker cannot pass this point.
    f.wait_for_drain().await;
    if restored {
        let ready = status(&mut f._dir, &f.paths.endpoint, |_| true).await;
        let runtime = ready.details.unwrap().runtime.unwrap();
        assert_eq!(runtime.digest, f.old.digest);
        assert!(runtime.rejected_updates.contains(&f.candidate.digest));
        owner_stopped(&mut f._dir, &f.paths.endpoint, Duration::from_secs(8)).await;
    } else {
        let ready = f.observed(1).await;
        assert_eq!(
            ready.details.unwrap().runtime.unwrap().digest,
            f.candidate.digest
        );
        ipc::query(&f.paths.endpoint, Operation::PrepareUpgrade)
            .await
            .unwrap();
        owner_stopped(&mut f._dir, &f.paths.endpoint, Duration::from_secs(5)).await;
    }
    wait_for_ownership(&f.paths).await;
    if matches!(case, Restart::CandidateFails) {
        fs::set_permissions(&f.candidate.path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    writer.unlock().unwrap();
    f.finished(!expect_previous).await;
    assert_eq!(directory.join("complete.json").is_file(), !expect_previous);
    assert_eq!(directory.join("error.json").is_file(), expect_previous);
    assert!(
        Owner::claim(f.paths.clone()).unwrap().is_none(),
        "no owner after drain"
    );
    let runtime = f
        .verify_owner(if restored { 1 } else { 2 }, expect_previous, &config)
        .await;
    assert!(runtime.registrations.contains(&queued));
    assert!(runtime.registrations.contains(&f.registration));
    assert_eq!(
        runtime.rejected_updates.contains(&f.candidate.digest),
        expect_previous
    );
    assert!(calls.load(Ordering::SeqCst) > 0);
    assert_eq!(
        fs::read_dir(f.paths.runtime.join("pending"))
            .unwrap()
            .count(),
        0
    );
}

#[tokio::test]
async fn retirement_refuses_a_cli_lost_after_the_last_status_query() {
    let mut f = Fixture::new().await;
    let before = f.observed(1).await;
    let cli = f.registration.herdr_bin.clone();
    let hidden = cli.with_extension("absent");
    fs::rename(&cli, &hidden).unwrap();
    let reply = ipc::query(&f.paths.endpoint, Operation::PrepareUpgrade)
        .await
        .unwrap();
    fs::rename(hidden, cli).unwrap();
    assert!(
        reply.error.is_some(),
        "the final handoff was not restartable"
    );
    let after = f.observed(1).await;
    assert_eq!(
        after.status["monitor"]["instance_id"],
        before.status["monitor"]["instance_id"]
    );
    ipc::query(&f.paths.endpoint, Operation::PrepareUpgrade)
        .await
        .unwrap();
    assert!(f.monitor_exit().await.success());
}

#[tokio::test]
async fn disappearing_cli_before_retirement_preserves_the_responding_instance() {
    let mut f = Fixture::new().await;
    let (b, calls) = f.extra("obsolete");
    let config = fs::read(&f.paths.config).unwrap();
    let directory = f.prepare(None).await;
    let reply = ipc::query(
        &f.paths.endpoint,
        Operation::RegisterAndRefresh {
            registration: b.clone(),
        },
    )
    .await
    .unwrap();
    assert!(reply.error.is_none());
    let before = f.observed(2).await;
    fs::remove_file(&b.herdr_bin).unwrap();
    f.publish("new-commit");
    f.finished(false).await;
    assert!(directory.join("error.json").is_file());
    let count = calls.load(Ordering::SeqCst);
    let after = status(&mut f._dir, &f.paths.endpoint, |_| {
        calls.load(Ordering::SeqCst) > count
    })
    .await;
    assert_eq!(
        before.status["monitor"]["instance_id"],
        after.status["monitor"]["instance_id"]
    );
    fs::copy(&f.registration.herdr_bin, &b.herdr_bin).unwrap();
    assert!(
        f.verify_owner(2, true, &config)
            .await
            .registrations
            .contains(&b)
    );
}

#[tokio::test]
async fn losing_discovery_after_retirement_keeps_both_servers_on_replacement() {
    resume_without_discovery(false, false).await;
}

#[tokio::test]
async fn losing_discovery_after_retirement_keeps_both_servers_on_rollback() {
    resume_without_discovery(true, false).await;
}

#[tokio::test]
async fn inherited_socket_can_relink_before_the_activation_queue_drains() {
    resume_without_discovery(false, true).await;
}

async fn resume_without_discovery(recover: bool, relink: bool) {
    // A noncached owner retires before the worker signals readiness. Holding
    // publication here puts removal strictly between retirement and launch.
    let mut f = Fixture::launch(0, false, false).await;
    let config = fs::read(&f.paths.config).unwrap();
    let (mut other, traffic) = f.extra("second");
    let reply = ipc::query(
        &f.paths.endpoint,
        Operation::RegisterAndRefresh {
            registration: other.clone(),
        },
    )
    .await
    .unwrap();
    assert!(reply.error.is_none());
    let before = status(&mut f._dir, &f.paths.endpoint, |v| {
        v["observation"]["complete"] == true
            && v["observation"]["servers_current"] == 2
            && v["observation"]["working_agents_observed"] == 4
    })
    .await;
    let directory = f.prepare(recover.then_some("exit")).await;
    assert!(f.monitor_exit().await.success());
    let first = f.snapshots.load(Ordering::SeqCst);
    let second = traffic.load(Ordering::SeqCst);
    assert!(first > 0 && second > 0);
    fs::remove_file(&other.herdr_bin).unwrap();
    // Force the final live-owner query to see the new installation path.
    let writer = if relink {
        let writer = fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(f.paths.runtime.join("queue.lock"))
            .unwrap();
        writer.try_lock().unwrap();
        let server = f.servers.pop().unwrap();
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        if Path::new(&other.endpoint).exists() {
            fs::remove_file(&other.endpoint).unwrap();
        }
        other.plugin_root = f._dir.path().join("relinked");
        let plugin = serde_json::json!({"plugin_id":"herdr-idle-inhibitor","enabled":true,"plugin_root":other.plugin_root});
        f.servers.push(spawn_peer(
            &other.endpoint,
            move || plugin.clone(),
            traffic.clone(),
        ));
        Some(writer)
    } else {
        None
    };
    f.publish("new-commit");
    let reply = status(&mut f._dir, &f.paths.endpoint, |v| {
        v["observation"]["servers_current"] == 2
            && v["observation"]["working_agents_observed"] == 4
            && v["diagnostics"]["counters"]["discovery_failures"]
                .as_u64()
                .is_some_and(|n| n > 0)
    })
    .await;
    assert!(
        reply
            .details
            .as_ref()
            .unwrap()
            .runtime
            .as_ref()
            .unwrap()
            .registrations
            .contains(&other)
    );
    drop(writer);
    f.finished(!recover).await;
    assert_eq!(directory.join("complete.json").exists(), !recover);
    assert_ne!(
        before.status["monitor"]["instance_id"],
        reply.status["monitor"]["instance_id"]
    );
    assert_eq!(reply.status["control"]["paused"], true);
    assert_eq!(reply.status["observation"]["complete"], false);
    assert!(
        reply.status["diagnostics"]["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["code"] == "discovery_failed")
    );
    assert!(f.snapshots.load(Ordering::SeqCst) > first);
    assert!(traffic.load(Ordering::SeqCst) > second);
    let info = reply.details.unwrap().runtime.unwrap();
    assert_eq!(
        info.digest,
        if recover { &f.old } else { &f.candidate }.digest
    );
    assert_eq!(info.effective_pause, Some(true));
    assert!(info.registrations.contains(&other));

    // The same registration presented as a new request still needs a CLI.
    let rejected = ipc::query(
        &f.paths.endpoint,
        Operation::RegisterAndRefresh {
            registration: other.clone(),
        },
    )
    .await
    .unwrap();
    assert!(rejected.error.is_some());
    fs::copy(&f.registration.herdr_bin, &other.herdr_bin).unwrap();
    status(&mut f._dir, &f.paths.endpoint, |v| {
        v["observation"]["complete"] == true
    })
    .await;
    let info = f.verify_owner(2, recover, &config).await;
    assert!(info.registrations.contains(&other));
    assert_eq!(info.rejected_updates.contains(&f.candidate.digest), recover);
}

#[tokio::test]
async fn stale_activation_is_retained_without_blocking_valid_siblings_or_restoration() {
    for recover in [false, true] {
        let mut f = Fixture::new().await;
        let config = fs::read(&f.paths.config).unwrap();
        let (bad, bad_calls) = f.extra("obsolete");
        let (good, good_calls) = f.extra("valid");
        let directory = f.prepare(recover.then_some("exit")).await;
        for registration in if recover {
            [&bad, &good]
        } else {
            [&good, &bad]
        } {
            assert!(
                update::queue_if_pending(&f.paths, registration)
                    .await
                    .unwrap()
            );
        }
        fs::remove_file(&bad.herdr_bin).unwrap();
        if recover {
            fs::create_dir(directory.join("error.json")).unwrap();
        }
        f.publish("new-commit");
        f.finished(false).await;
        let reply = f.observed(2).await;
        let info = reply.details.unwrap().runtime.unwrap();
        assert!(info.registrations.contains(&good));
        assert!(!info.registrations.contains(&bad));
        assert!(good_calls.load(Ordering::SeqCst) > 0);
        assert_eq!(bad_calls.load(Ordering::SeqCst), 0);
        let pending = f.paths.runtime.join("pending");
        let remaining: Vec<_> = fs::read_dir(&pending)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(remaining.len(), 1);
        assert_eq!(
            fs::read(&remaining[0]).unwrap(),
            serde_json::to_vec(&bad).unwrap()
        );
        assert!(f.paths.runtime.join("update-error.json").is_file());
        fs::copy(&f.registration.herdr_bin, &bad.herdr_bin).unwrap();
        update::replay_pending(&f.paths).await.unwrap();
        assert!(!remaining[0].exists());
        let info = f.verify_owner(3, recover, &config).await;
        assert!(info.registrations.contains(&bad));
        assert!(bad_calls.load(Ordering::SeqCst) > 0);
    }
}

#[tokio::test]
async fn diagnostic_write_errors_do_not_prevent_recovery() {
    for (block_ticket, block_runtime) in [(true, false), (false, true), (true, true)] {
        let mut f = Fixture::new().await;
        let config = fs::read(&f.paths.config).unwrap();
        let directory = f.prepare(Some("exit")).await;
        let markers = [
            (block_ticket, directory.join("error.json")),
            (block_runtime, f.paths.runtime.join("update-error.json")),
        ];
        for (block, path) in &markers {
            if *block {
                fs::create_dir(path).unwrap();
            }
        }
        f.publish("new-commit");
        f.finished(false).await;
        let info = f.verify_owner(1, true, &config).await;
        assert!(info.rejected_updates.contains(&f.candidate.digest));
        for (block, path) in markers {
            if block {
                assert!(path.is_dir());
            } else {
                assert!(
                    fs::read_to_string(path)
                        .unwrap()
                        .contains("exited during startup")
                );
            }
        }
        assert!(!directory.join("complete.json").exists());
    }
}

#[tokio::test]
async fn an_unwritable_resume_file_after_retirement_is_not_a_successful_update() {
    // A noncached owner has already retired by the time publication starts.
    let mut f = Fixture::launch(0, false, true).await;
    let directory = f.prepare(None).await;
    assert!(f.monitor_exit().await.success());
    let resume = directory.join("resume.json");
    fs::create_dir(&resume).unwrap();
    f.publish("new-commit");
    f.finished(false).await;
    assert!(resume.is_dir());
    assert!(!directory.join("complete.json").exists());
    let error = fs::read_to_string(directory.join("error.json")).unwrap();
    assert!(error.contains("directory"), "{error}");
    assert_eq!(
        fs::read_to_string(f.paths.runtime.join("update-error.json")).unwrap(),
        error
    );
    assert!(Owner::claim(f.paths.clone()).unwrap().is_some());
}

#[tokio::test]
async fn delayed_matching_readiness_keeps_the_candidate_alive() {
    use std::io::Write;
    let mut f = Fixture::launch(0, false, true).await;
    let config = fs::read(&f.paths.config).unwrap();
    let directory = f.prepare(None).await;
    assert!(f.monitor_exit().await.success());
    let mut writer = gate_startup(&f).await;
    assert!(Owner::claim(f.paths.clone()).unwrap().is_none());
    assert!(
        tokio::time::timeout(
            Duration::from_millis(100),
            ipc::query(&f.paths.endpoint, Operation::GetStatus { details: true })
        )
        .await
        .is_err()
    );
    assert!(update::pending(&f.paths).unwrap());
    assert!(!directory.join("complete.json").exists());
    writer.write_all(&config).unwrap();
    drop(writer);
    f.finished(true).await;
    f.verify_owner(1, false, &config).await;
}

// Hold the real candidate after binding the socket and reading its launch
// state but before the controller accepts registrations.
async fn gate_startup(f: &Fixture) -> fs::File {
    let saved = f.paths.config.with_extension("saved");
    fs::rename(&f.paths.config, &saved).unwrap();
    assert!(
        Command::new("mkfifo")
            .arg(&f.paths.config)
            .status()
            .unwrap()
            .success()
    );
    f.publish("new-commit");
    let writer = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match fs::File::options()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&f.paths.config)
            {
                Ok(writer) => break writer,
                Err(e) if e.raw_os_error() == Some(libc::ENXIO) => {
                    tokio::time::sleep(Duration::from_millis(10)).await
                }
                Err(e) => panic!("opening startup gate: {e}"),
            }
        }
    })
    .await
    .unwrap();
    fs::rename(saved, &f.paths.config).unwrap();
    writer
}

#[tokio::test]
async fn failed_log_writes_cannot_abort_non_cached_handover() {
    let mut f = Fixture::launch(0, false, true).await;
    let config = fs::read(&f.paths.config).unwrap();
    let directory = f._dir.path().join("log-failure");
    fs::create_dir(&directory).unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
    let plan = directory.join("plan.json");
    private_json(&plan, &f.plan(5000));
    // The process harness captures stderr. Redirect only the worker's log
    // to simulate ENOSPC while its handoff directory remains writable.
    f._dir
        .spawn(
            "log-failure",
            Command::new("/bin/sh")
                .args(["-c", "exec \"$@\" 2>/dev/full", "worker"])
                .arg(&f.old.path)
                .arg("_upgrade_worker")
                .arg(&plan),
        )
        .unwrap();
    marker(&mut f._dir, &directory.join("ready.json")).await;
    assert!(f.monitor_exit().await.success());
    f.publish("new-commit");
    f.finished(true).await;
    f.verify_owner(1, false, &config).await;
}

#[tokio::test]
async fn a_different_responsive_owner_survives_candidate_startup() {
    let mut f = Fixture::new().await;
    let config = fs::read(&f.paths.config).unwrap();
    let worker = f._dir.children_mut().len();
    let directory = f.prepare(Some("unowned")).await;
    f.publish("new-commit");
    let stalled = f.paths.runtime.join("stalled");
    marker(&mut f._dir, &stalled).await;
    let candidate_pid: u32 = fs::read_to_string(stalled).unwrap().parse().unwrap();
    assert!(f.monitor_exit().await.success());
    // The candidate has not claimed ownership. A different process answers
    // the same readiness query using the old image. Mark the installed
    // candidate as rejected for this fixture owner so its next source scan
    // cannot race the assertions by starting an update of its own.
    let mut boot = update::read_handoff(&directory.join("resume.json")).unwrap();
    boot.rejected_updates.insert(f.candidate.digest.clone());
    let competitor = directory.join("competitor.json");
    private_json(&competitor, &boot);
    let other = f._dir.children_mut().len();
    f._dir
        .spawn(
            "competing-owner",
            Command::new(&f.old.path).arg("_resume").arg(&competitor),
        )
        .unwrap();
    let owner_pid = f._dir.children_mut()[other].id();
    assert_ne!(candidate_pid, owner_pid);
    f.finished_child(worker, false).await;
    assert!(!Path::new(&format!("/proc/{candidate_pid}")).exists());
    assert!(
        fs::read_to_string(directory.join("error.json"))
            .unwrap()
            .contains("a different monitor won update activation")
    );
    let competing = f.observed(1).await;
    assert!(
        competing
            .details
            .unwrap()
            .runtime
            .unwrap()
            .rejected_updates
            .contains(&f.candidate.digest)
    );
    assert!(!f.paths.state.join("updates").exists());
    assert_eq!(competing.status["monitor"]["pid"], owner_pid);
    f.verify_owner(1, true, &config).await;
    f.finished_child(other, true).await;
}

async fn stalled_candidate(mode: &str) {
    let mut f = Fixture::new().await;
    let config = fs::read(&f.paths.config).unwrap();
    let directory = f.prepare(Some(mode)).await;
    f.publish("new-commit");
    let stalled = f.paths.runtime.join("stalled");
    marker(&mut f._dir, &stalled).await;
    f.finished(false).await;
    let pid: u32 = fs::read_to_string(stalled).unwrap().parse().unwrap();
    let alive = Path::new(&format!("/proc/{pid}")).exists();
    if alive {
        fs::write(f.paths.runtime.join("finish"), b"").unwrap();
    }
    assert!(!alive, "unready candidate still holds the fixture lock");
    let info = f.verify_owner(1, true, &config).await;
    assert!(info.rejected_updates.contains(&f.candidate.digest));
    assert!(
        fs::read_to_string(directory.join("error.json"))
            .unwrap()
            .contains("startup deadline")
    );
}

#[tokio::test]
async fn stalled_before_socket_bind_is_reaped_before_restoration() {
    stalled_candidate("unbound").await;
}

#[tokio::test]
async fn stalled_with_silent_listener_is_reaped_before_restoration() {
    stalled_candidate("bound").await;
}

#[tokio::test]
async fn a_missing_or_changed_recovery_image_must_not_retire_the_owner() {
    for replace in [true, false] {
        let mut f = Fixture::new().await;
        let before = f.observed(1).await;
        let config = fs::read(&f.paths.config).unwrap();
        let directory = f.prepare(None).await;
        // The running program and its update worker still have their original
        // executable mapped. The path used for recovery is no longer viable.
        fs::remove_file(&f.old.path).unwrap();
        if replace {
            fs::copy(&f.candidate.path, &f.old.path).unwrap();
        }
        f.publish("new-commit");
        f.finished(false).await;
        let after = f.observed(1).await;
        assert_eq!(
            after.status["monitor"]["instance_id"],
            before.status["monitor"]["instance_id"]
        );
        assert!(directory.join("error.json").is_file());
        f.verify_owner(1, true, &config).await;
    }
}

#[tokio::test]
async fn first_install_rechecks_installer_cli_at_live_admission() {
    first_launch_cli_loss(FirstRequest::Discovery, false).await;
}

#[tokio::test]
async fn first_install_rechecks_queued_cli_at_live_admission() {
    first_launch_cli_loss(FirstRequest::Queued, false).await;
}

#[tokio::test]
async fn a_failed_first_admission_does_not_strand_the_next_live_desktop() {
    first_launch_cli_loss(FirstRequest::Queued, true).await;
}

#[tokio::test]
async fn a_stale_hook_matching_discovery_cannot_strand_the_only_live_queued_desktop() {
    first_launch_cli_loss(FirstRequest::DuplicateHook, true).await;
}

#[tokio::test]
async fn a_lost_first_registration_reply_does_not_retire_an_admitted_monitor() {
    first_launch_lost_reply(LostReply::Registration).await;
}

#[tokio::test]
async fn a_lost_empty_exit_reply_does_not_strand_the_next_live_desktop() {
    first_launch_lost_reply(LostReply::Exit).await;
}

#[tokio::test]
async fn a_lost_exit_rejection_keeps_the_server_admitted_before_retirement() {
    first_launch_lost_reply(LostReply::Busy).await;
}

#[tokio::test]
async fn a_first_session_retry_preserves_unsaved_pause_even_without_an_exit_reply() {
    first_launch_lost_reply(LostReply::PausedExit).await;
}

#[tokio::test]
async fn a_retry_preserves_pause_changed_before_conditional_exit_was_rejected() {
    first_launch_lost_reply(LostReply::LatePause).await;
}

#[tokio::test]
async fn a_retry_preserves_pause_observed_only_in_the_exit_follow_up() {
    first_launch_lost_reply(LostReply::PausedRefusal).await;
}

#[derive(PartialEq)]
enum LostReply {
    Registration,
    Exit,
    PausedExit,
    LatePause,
    PausedRefusal,
    Busy,
}

async fn first_launch_lost_reply(case: LostReply) {
    use std::io::Write;
    let mut f = Fixture::new().await;
    let config = fs::read(&f.paths.config).unwrap();
    ipc::query(&f.paths.endpoint, Operation::PrepareUpgrade)
        .await
        .unwrap();
    assert!(f.monitor_exit().await.success());
    private_json(
        Path::new(&f.registration.env["HERDR_CONFIG_PATH"]),
        &serde_json::json!({"sessions":[]}),
    );
    f.prepare(None).await;
    let (mut next, _) = f.extra("later");
    let unsaved = matches!(
        case,
        LostReply::PausedExit | LostReply::LatePause | LostReply::PausedRefusal
    );
    let retirement = unsaved || case == LostReply::Exit;
    let concurrent = (case == LostReply::Busy).then(|| f.extra("concurrent").0);
    if concurrent.is_none() {
        next.bus = Some("new-session".into());
    }
    let pending = f.paths.runtime.join("pending");
    let records = queue_in_replay_order(&pending, &[&f.registration, &next]);
    let mut writer = gate_startup(&f).await;
    if case != LostReply::Registration {
        fs::remove_file(&f.registration.herdr_bin).unwrap();
    }
    // Relay the real child's responses up to the one we deliberately lose.
    // The child has applied the operation before disconnection.
    let socket = f.paths.endpoint.clone();
    let backend = f._dir.path().join("child.sock");
    fs::rename(&socket, &backend).unwrap();
    let listener = peer::listen(&socket);
    if unsaved {
        // The first child cannot save Pause. Its successor reads the real
        // unpaused file, so only a handoff can preserve the user's action.
        fs::write(&f.paths.config, b"invalid = [").unwrap();
        writer.write_all(b"invalid = [").unwrap();
    } else {
        writer.write_all(&config).unwrap();
    }
    drop(writer);
    let paths = f.paths.clone();
    let relay = async {
        let mut serving = None;
        loop {
            let mut stream = listener.accept().await.unwrap();
            let req: ipc::Request = peer::read(&mut stream).await.unwrap();
            if serving.is_some() {
                assert!(matches!(req.operation, Operation::GetStatus { .. }));
            }
            let replay = matches!(req.operation, Operation::ReplayRegistration { .. });
            let stop = matches!(req.operation, Operation::RetireIfEmpty { .. });
            if (replay && case == LostReply::PausedExit)
                || (stop && matches!(case, LostReply::LatePause | LostReply::PausedRefusal))
            {
                let pause = ipc::query(
                    backend.to_str().unwrap(),
                    Operation::SetPaused { paused: true },
                )
                .await
                .unwrap();
                assert!(pause.error.is_some());
                assert_eq!(pause.status["control"]["paused"], true);
                assert_eq!(pause.status["control"]["pause_persisted"], false);
                fs::write(&f.paths.config, b"paused = false\n").unwrap();
            }
            let lost = match req.operation {
                Operation::GetStatus { .. } => false,
                Operation::ReplayRegistration { .. } => case == LostReply::Registration,
                Operation::RetireIfEmpty { .. } => {
                    if let Some(registration) = concurrent.clone() {
                        // Insert a real acceptance between the live rejection
                        // and the controller's decision on conditional exit.
                        let registered = ipc::query(
                            backend.to_str().unwrap(),
                            Operation::RegisterAndRefresh { registration },
                        )
                        .await
                        .unwrap();
                        assert!(registered.error.is_none());
                    }
                    case != LostReply::LatePause
                }
                op => panic!("unexpected operation: {op:?}"),
            };
            let last_pause = (case == LostReply::LatePause && stop)
                || (case == LostReply::PausedRefusal && serving.is_some());
            let mut reply = ipc::query(backend.to_str().unwrap(), req.operation)
                .await
                .unwrap();
            if lost {
                if concurrent.is_some() || case == LostReply::PausedRefusal {
                    assert!(reply.error.is_some());
                    serving = Some(
                        reply.status["monitor"]["instance_id"]
                            .as_str()
                            .unwrap()
                            .to_owned(),
                    );
                    drop(stream);
                    // Keep the relay until the serving owner has answered
                    // the installer's follow-up, then restore normal routing.
                    continue;
                }
                assert!(reply.error.is_none());
                drop(listener);
                if retirement {
                    // Keep the singleton busy beyond EOF as during native
                    // cleanup. Only release it after the worker sees the loss.
                    let held = fs::File::options()
                        .read(true)
                        .write(true)
                        .open(paths.runtime.join("owner.lock"))
                        .unwrap();
                    while let Err(error) = held.try_lock() {
                        assert!(matches!(error, fs::TryLockError::WouldBlock));
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    drop(stream);
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    drop(held);
                } else {
                    // The accepted monitor keeps serving on the usual socket.
                    fs::rename(backend, socket).unwrap();
                }
                return;
            }
            reply.request_id = req.request_id;
            let mut frame = serde_json::to_vec(&reply).unwrap();
            frame.push(b'\n');
            if last_pause {
                assert_eq!(reply.error.is_some(), stop);
                assert_eq!(reply.status["control"]["paused"], true);
                // An independent retirement after the conditional refusal
                // leaves the worker only the last control state it observed.
                let exit = ipc::query(backend.to_str().unwrap(), Operation::PrepareUpgrade)
                    .await
                    .unwrap();
                assert!(exit.error.is_none());
                while Owner::claim(paths.clone()).unwrap().is_none() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                drop(listener);
                stream.write_all(&frame).await.unwrap();
                return;
            }
            if let Some(ref id) = serving {
                assert_eq!(reply.status["monitor"]["instance_id"], *id);
                // Dropping the relay unlinks its path, so do this before
                // restoring the serving monitor's usual socket name.
                drop(listener);
                fs::rename(&backend, &socket).unwrap();
                stream.write_all(&frame).await.unwrap();
                return;
            }
            stream.write_all(&frame).await.unwrap();
        }
    };
    tokio::time::timeout(Duration::from_secs(6), relay)
        .await
        .unwrap();
    f.finished(false).await;
    assert!(records[0].is_file());
    assert_eq!(records[1].exists(), case == LostReply::Registration);
    if let Some(other) = concurrent {
        let info = f.observed(2).await.details.unwrap().runtime.unwrap();
        assert_eq!(info.registrations.len(), 2);
        assert!(info.registrations.contains(&other));
        assert!(info.registrations.contains(&next));
        return;
    }
    assert_ne!(
        f.observed(1).await.status["inhibition"]["last_error"]["code"],
        "desktop_context_conflict",
        "a later request must not disable the admitted desktop"
    );
    let owner = f.observed(1).await;
    let info = owner.details.unwrap().runtime.unwrap();
    let accepted = if retirement {
        next
    } else {
        f.registration.clone()
    };
    assert_eq!(info.session.bus, accepted.bus);
    assert_eq!(info.registrations, [accepted]);
    if unsaved {
        assert_eq!(owner.status["control"]["paused"], true);
        assert_eq!(
            owner.status["diagnostics"]["counters"]["native_acquires"],
            0
        );
        assert_eq!(info.effective_pause, Some(true));
        assert_eq!(fs::read(&f.paths.config).unwrap(), b"paused = false\n");
    }
}

enum FirstRequest {
    Discovery,
    Queued,
    DuplicateHook,
}

async fn first_launch_cli_loss(first: FirstRequest, fallback: bool) {
    use std::io::Write;
    let mut f = Fixture::new().await;
    let config = fs::read(&f.paths.config).unwrap();
    ipc::query(&f.paths.endpoint, Operation::PrepareUpgrade)
        .await
        .unwrap();
    assert!(f.monitor_exit().await.success());
    if matches!(first, FirstRequest::Queued) {
        private_json(
            Path::new(&f.registration.env["HERDR_CONFIG_PATH"]),
            &serde_json::json!({"sessions":[]}),
        );
    }
    let directory = f.prepare(None).await;
    if matches!(first, FirstRequest::DuplicateHook) {
        // The listener sees the same server as installer discovery. Its
        // missing live ACK must not consume the next server's admission.
        let reply = ipc::query(
            &f.paths.endpoint,
            Operation::RegisterAndRefresh {
                registration: f.registration.clone(),
            },
        )
        .await;
        assert!(matches!(reply, Err(e) if e.exit == 3));
    }
    let next = fallback.then(|| {
        let (mut next, _) = f.extra("later");
        next.bus = Some("new-session".into());
        next
    });
    let pending = f.paths.runtime.join("pending");
    if let Some(next) = &next {
        if matches!(first, FirstRequest::DuplicateHook) {
            assert!(update::queue_if_pending(&f.paths, next).await.unwrap());
        } else {
            queue_in_replay_order(&pending, &[&f.registration, next]);
        }
    } else if matches!(first, FirstRequest::Queued) {
        assert!(
            update::queue_if_pending(&f.paths, &f.registration)
                .await
                .unwrap()
        );
    }
    // The candidate has read its launch file but not admitted its first
    // live IPC request. Removing the CLI here must leave no accepted root.
    let mut writer = gate_startup(&f).await;
    fs::remove_file(&f.registration.herdr_bin).unwrap();
    writer.write_all(&config).unwrap();
    drop(writer);
    f.finished(false).await;
    assert!(directory.join("error.json").is_file());
    if let Some(next) = next {
        let owner = f.observed(1).await;
        let info = owner.details.unwrap().runtime.unwrap();
        assert_eq!(info.session.bus, next.bus);
        assert_eq!(info.registrations, [next]);
    }
    let remaining = match fs::read_dir(pending) {
        Ok(entries) => entries
            .map(|entry| {
                serde_json::from_slice::<Registration>(&fs::read(entry.unwrap().path()).unwrap())
                    .unwrap()
            })
            .collect::<Vec<_>>(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => panic!("cannot inspect queued registrations: {e}"),
    };
    if matches!(first, FirstRequest::Discovery) {
        assert!(remaining.is_empty());
    } else {
        assert_eq!(remaining, std::slice::from_ref(&f.registration));
    }
    if fallback {
        ipc::query(&f.paths.endpoint, Operation::PrepareUpgrade)
            .await
            .unwrap();
    }
    // A rejected first request must not tie later hooks to its session,
    // even if no sibling was already pending during this replay.
    owner_stopped(&mut f._dir, &f.paths.endpoint, Duration::from_secs(5)).await;
}

enum ExpiredRequest {
    MissingCli,
    InvalidSocket,
    StoppedServer,
    StoppedBeforeLiveHook,
}

#[tokio::test]
async fn an_expired_temporary_request_cannot_block_first_install_discovery() {
    stale_first_request(ExpiredRequest::MissingCli).await;
}

#[tokio::test]
async fn an_unusable_temporary_socket_cannot_choose_the_first_queued_desktop() {
    stale_first_request(ExpiredRequest::InvalidSocket).await;
}

#[tokio::test]
async fn a_stopped_temporary_peer_cannot_choose_the_desktop_over_running_discovery() {
    stale_first_request(ExpiredRequest::StoppedServer).await;
}

#[tokio::test]
async fn a_matching_hook_does_not_hide_the_running_installers_desktop() {
    stale_first_request(ExpiredRequest::StoppedBeforeLiveHook).await;
}

async fn stale_first_request(case: ExpiredRequest) {
    let mut f = Fixture::new().await;
    let config = fs::read(&f.paths.config).unwrap();
    ipc::query(&f.paths.endpoint, Operation::PrepareUpgrade)
        .await
        .unwrap();
    assert!(f.monitor_exit().await.success());
    let (mut stale, _) = f.extra("expired");
    stale.bus = Some("different".into());
    if matches!(case, ExpiredRequest::InvalidSocket) {
        private_json(
            Path::new(&f.registration.env["HERDR_CONFIG_PATH"]),
            &serde_json::json!({"sessions":[]}),
        );
        // Absolute, but not a socket path the controller can normalize.
        stale.endpoint = "/".into();
    }
    let job = f.prepare(None).await;
    let receipt = ipc::query(
        &f.paths.endpoint,
        Operation::RegisterAndRefresh {
            registration: stale.clone(),
        },
    )
    .await;
    assert!(matches!(receipt, Err(e) if e.exit == 3));
    assert!(update::queue_if_pending(&f.paths, &stale).await.unwrap());
    match case {
        ExpiredRequest::InvalidSocket => assert!(
            update::queue_if_pending(&f.paths, &f.registration)
                .await
                .unwrap()
        ),
        ExpiredRequest::MissingCli => fs::remove_file(&stale.herdr_bin).unwrap(),
        ExpiredRequest::StoppedServer | ExpiredRequest::StoppedBeforeLiveHook => {
            let server = f.servers.pop().unwrap();
            server.abort();
            assert!(server.await.unwrap_err().is_cancelled());
            assert!(stale.herdr_bin.is_file());
            private_json(
                Path::new(&stale.env["HERDR_CONFIG_PATH"]),
                &serde_json::json!({"sessions":[]}),
            );
            if matches!(case, ExpiredRequest::StoppedBeforeLiveHook) {
                let hook = Operation::RegisterAndRefresh {
                    registration: f.registration.clone(),
                };
                assert!(matches!(ipc::query(&f.paths.endpoint, hook).await, Err(e) if e.exit == 3));
                assert!(
                    update::queue_if_pending(&f.paths, &f.registration)
                        .await
                        .unwrap()
                );
            }
        }
    }
    f.publish("new-commit");
    let stopped = matches!(
        case,
        ExpiredRequest::StoppedServer | ExpiredRequest::StoppedBeforeLiveHook
    );
    f.finished(stopped).await;
    assert_eq!(job.join("error.json").is_file(), !stopped);
    assert_eq!(
        fs::read_dir(f.paths.runtime.join("pending"))
            .unwrap()
            .count(),
        1
    );
    assert!(
        Owner::claim(f.paths.clone()).unwrap().is_none(),
        "stale request prevented first startup"
    );
    assert_ne!(
        f.observed(1).await.status["inhibition"]["last_error"]["code"],
        "desktop_context_conflict"
    );
    let info = f.verify_owner(1, false, &config).await;
    assert_eq!(info.session.bus, f.registration.bus);
    assert_eq!(info.registrations, [f.registration.clone()]);
}

#[tokio::test]
async fn first_install_ignores_a_stopped_temporary_peer_before_a_live_queued_desktop() {
    stopped_first_hook(FirstHook::Temporary).await;
}

#[tokio::test]
async fn first_install_keeps_a_stopped_foreign_hook_pending_after_a_live_temporary_hook() {
    stopped_first_hook(FirstHook::LiveFirst).await;
}

#[tokio::test]
async fn first_install_does_not_start_for_a_stopped_disk_peer_alone() {
    stopped_first_hook(FirstHook::Alone).await;
}

#[tokio::test]
async fn first_install_skips_stopped_disk_peers_before_the_live_desktop() {
    stopped_first_hook(FirstHook::Disk).await;
}

#[tokio::test]
async fn first_install_silent_hooks_share_the_wait_before_the_last_live_peer_in_a_full_batch() {
    stopped_first_hook(FirstHook::Full).await;
}

#[tokio::test]
async fn first_install_slow_live_peer_before_duplicate_silent_hooks_gets_a_fair_wait() {
    stopped_first_hook(FirstHook::SlowFirst).await;
}

#[tokio::test]
async fn first_install_reaches_a_live_server_after_distinct_silent_endpoints() {
    stopped_first_hook(FirstHook::SilentEndpoints).await;
}

#[tokio::test]
async fn first_install_reaches_the_last_live_server_in_a_full_distinct_batch() {
    stopped_first_hook(FirstHook::FullDistinct).await;
}

#[tokio::test]
async fn first_install_reaches_a_live_server_after_repeated_disabled_replies() {
    stopped_first_hook(FirstHook::RepeatedDisabled).await;
}

#[tokio::test]
async fn a_missing_cli_cannot_reduce_the_live_first_servers_probe_time() {
    stopped_first_hook(FirstHook::MissingCli).await;
}

#[tokio::test]
async fn first_install_silent_temporary_hook_leaves_time_for_a_live_disk_peer() {
    stopped_first_hook(FirstHook::SilentTemporary).await;
}

#[tokio::test]
async fn first_install_skips_a_reused_socket_for_a_different_directory() {
    stopped_first_hook(FirstHook::Moved).await;
}

#[tokio::test]
async fn first_install_skips_a_disabled_server_before_the_live_desktop() {
    stopped_first_hook(FirstHook::Disabled).await;
}

#[derive(Clone, Copy)]
enum FirstHook {
    Temporary,
    LiveFirst,
    Alone,
    Disk,
    SilentTemporary,
    Full,
    SlowFirst,
    SilentEndpoints,
    FullDistinct,
    RepeatedDisabled,
    MissingCli,
    Moved,
    Disabled,
}

async fn stopped_first_hook(case: FirstHook) {
    let mut f = Fixture::new().await;
    let config = fs::read(&f.paths.config).unwrap();
    ipc::query(&f.paths.endpoint, Operation::PrepareUpgrade)
        .await
        .unwrap();
    assert!(f.monitor_exit().await.success());
    private_json(
        Path::new(&f.registration.env["HERDR_CONFIG_PATH"]),
        &serde_json::json!({"sessions":[]}),
    );
    // The server stopped after its hook. A different session of the same
    // Herdr configuration can still reply, but cannot vouch for this bus.
    let mut stale = f.registration.clone();
    stale.bus = Some("old-bus".into());
    stale.endpoint = f._dir.path().join("expired.sock").display().to_string();
    if matches!(
        case,
        FirstHook::Moved | FirstHook::Disabled | FirstHook::RepeatedDisabled
    ) {
        let enabled = matches!(case, FirstHook::Moved);
        let directory = if enabled {
            f._dir.path().join("moved")
        } else {
            f.root.clone()
        };
        let plugin = serde_json::json!({
            "plugin_id": "herdr-idle-inhibitor", "enabled": enabled, "plugin_root": directory
        });
        f.servers.push(spawn_peer(
            &stale.endpoint,
            move || {
                if matches!(case, FirstHook::RepeatedDisabled) {
                    std::thread::sleep(Duration::from_millis(20));
                }
                plugin.clone()
            },
            Arc::new(AtomicUsize::new(0)),
        ));
    }
    let job = f.prepare(None).await;
    let mut unconfirmed = vec![stale.clone()];
    let mut silent = Vec::new();
    let idle_probes = Arc::new(AtomicUsize::new(0));
    if matches!(
        case,
        FirstHook::SilentTemporary
            | FirstHook::SlowFirst
            | FirstHook::MissingCli
            | FirstHook::SilentEndpoints
            | FirstHook::FullDistinct
            | FirstHook::RepeatedDisabled
    ) {
        f.registration.endpoint = f._dir.path().join("live.sock").display().to_string();
        let root = f.root.clone();
        f.servers.push(spawn_peer(
            &f.registration.endpoint,
            move || {
                std::thread::sleep(Duration::from_millis(40));
                serde_json::json!({
                    "plugin_id": "herdr-idle-inhibitor", "enabled": true, "plugin_root": root
                })
            },
            f.snapshots.clone(),
        ));
    }
    match case {
        FirstHook::LiveFirst => {
            for r in [&f.registration, &stale] {
                let hook = Operation::RegisterAndRefresh {
                    registration: r.clone(),
                };
                assert!(matches!(ipc::query(&f.paths.endpoint, hook).await, Err(e) if e.exit == 3));
                assert!(update::queue_if_pending(&f.paths, r).await.unwrap());
            }
        }
        FirstHook::Temporary | FirstHook::SilentTemporary => {
            if matches!(case, FirstHook::SilentTemporary) {
                silent.push(peer::listen(&stale.endpoint));
                let mut other = stale.clone();
                other.endpoint = f._dir.path().join("temporary.sock").display().to_string();
                silent.push(peer::listen(&other.endpoint));
                let hook = Operation::RegisterAndRefresh {
                    registration: other.clone(),
                };
                assert!(matches!(ipc::query(&f.paths.endpoint, hook).await, Err(e) if e.exit == 3));
                unconfirmed.push(other);
            }
            let hook = Operation::RegisterAndRefresh {
                registration: stale.clone(),
            };
            assert!(matches!(ipc::query(&f.paths.endpoint, hook).await, Err(e) if e.exit == 3));
            assert!(
                update::queue_if_pending(&f.paths, &f.registration)
                    .await
                    .unwrap()
            );
            assert!(update::queue_if_pending(&f.paths, &stale).await.unwrap());
        }
        FirstHook::Alone => assert!(update::queue_if_pending(&f.paths, &stale).await.unwrap()),
        FirstHook::Disk
        | FirstHook::Full
        | FirstHook::SilentEndpoints
        | FirstHook::FullDistinct
        | FirstHook::RepeatedDisabled
        | FirstHook::SlowFirst
        | FirstHook::MissingCli
        | FirstHook::Moved
        | FirstHook::Disabled => {
            if matches!(case, FirstHook::SilentEndpoints | FirstHook::FullDistinct) {
                unconfirmed.clear();
                let count = if matches!(case, FirstHook::FullDistinct) {
                    1023
                } else {
                    63
                };
                for i in 0..count {
                    let mut idle = stale.clone();
                    idle.endpoint = f
                        ._dir
                        .path()
                        .join(format!("idle-{i}.sock"))
                        .display()
                        .to_string();
                    silent.push(peer::listen(&idle.endpoint));
                    unconfirmed.push(idle);
                }
            }
            if matches!(case, FirstHook::RepeatedDisabled) {
                unconfirmed.resize(128, stale.clone());
            }
            if matches!(case, FirstHook::Full | FirstHook::SlowFirst) {
                // Repeated legacy records for a socket that never answers
                // plugin.list must not each consume a full RPC timeout.
                let mut idle = stale.clone();
                idle.endpoint = f._dir.path().join("idle.sock").display().to_string();
                let listener = peer::listen(&idle.endpoint);
                let probes = idle_probes.clone();
                f.servers.push(tokio::spawn(async move {
                    while let Ok(mut stream) = listener.accept().await {
                        probes.fetch_add(1, Ordering::SeqCst);
                        // Drain the backlog, but don't send a plugin.list reply.
                        tokio::spawn(async move {
                            let mut request = Vec::new();
                            let _ = tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut request)
                                .await;
                        });
                    }
                }));
                unconfirmed.extend(std::iter::repeat_n(idle, 1022));
            }
            if matches!(case, FirstHook::MissingCli) {
                unconfirmed.clear();
                // These addresses are distinct, but none can reach a probe:
                // their Herdr executable disappeared after enqueue.
                for i in 0..63 {
                    let mut removed = stale.clone();
                    removed.endpoint = f
                        ._dir
                        .path()
                        .join(format!("old-{i}.sock"))
                        .display()
                        .to_string();
                    removed.herdr_bin = f._dir.path().join("uninstalled");
                    unconfirmed.push(removed);
                }
            }
            let mut batch = unconfirmed.iter().collect::<Vec<_>>();
            if matches!(case, FirstHook::SlowFirst | FirstHook::MissingCli) {
                batch.insert(0, &f.registration);
            } else {
                batch.push(&f.registration);
            }
            queue_in_replay_order(&f.paths.runtime.join("pending"), &batch);
        }
    }
    f.publish("new-commit");
    // A disabled reply is definitive; a missing reply or a moved
    // installation leaves an explicit delivery error.
    // With the working peer first, all stale requests belong to a different
    // bus and stay pending without a probe or a delivery error.
    let success = matches!(
        case,
        FirstHook::Disabled
            | FirstHook::RepeatedDisabled
            | FirstHook::LiveFirst
            | FirstHook::SlowFirst
    );
    if matches!(case, FirstHook::LiveFirst) {
        gate_released(&mut f._dir, &f.paths, Duration::from_secs(10)).await;
        assert_ne!(
            f.observed(1).await.status["inhibition"]["last_error"]["code"],
            "desktop_context_conflict"
        );
    }
    f.finished(success).await;
    assert_eq!(job.join("error.json").is_file(), !success);
    if matches!(case, FirstHook::Full) {
        // The 1,022 records are still pending, but only one Herdr socket
        // had to time out before we could select the working desktop.
        assert_eq!(idle_probes.load(Ordering::SeqCst), 1);
    } else if matches!(case, FirstHook::SlowFirst) {
        assert_eq!(idle_probes.load(Ordering::SeqCst), 0);
    }
    drop(silent);
    let pending = fs::read_dir(f.paths.runtime.join("pending"))
        .unwrap()
        .map(|entry| {
            serde_json::from_slice::<Registration>(&fs::read(entry.unwrap().path()).unwrap())
                .unwrap()
        })
        .collect::<Vec<_>>();
    assert_eq!(pending.len(), unconfirmed.len());
    assert!(unconfirmed.iter().all(|r| pending.contains(r)));
    if !matches!(case, FirstHook::Alone) {
        let info = f.verify_owner(1, false, &config).await;
        assert_eq!(info.session.bus, f.registration.bus);
        assert_eq!(info.registrations, [f.registration.clone()]);
    } else {
        assert!(Owner::claim(f.paths.clone()).unwrap().is_some());
    }
}

#[tokio::test]
async fn first_install_reuses_live_acceptance_of_a_discovered_registration() {
    first_install_overlap(false).await;
}

#[tokio::test]
async fn first_install_reuses_live_acceptance_of_a_temporary_request() {
    first_install_overlap(true).await;
}

async fn first_install_overlap(temporary: bool) {
    let mut f = Fixture::new().await;
    let config = fs::read(&f.paths.config).unwrap();
    ipc::query(&f.paths.endpoint, Operation::PrepareUpgrade)
        .await
        .unwrap();
    assert!(f.monitor_exit().await.success());
    f.prepare(None).await;
    if temporary {
        let reply = ipc::query(
            &f.paths.endpoint,
            Operation::RegisterAndRefresh {
                registration: f.registration.clone(),
            },
        )
        .await;
        assert!(matches!(reply, Err(e) if e.exit == 3));
    }
    // Another registration for the same socket is not necessarily a duplicate.
    let mut other = f.registration.clone();
    other
        .env
        .insert("XDG_STATE_HOME".into(), "/different-state".into());
    for r in [&f.registration, &other] {
        assert!(update::queue_if_pending(&f.paths, r).await.unwrap());
    }
    let pending = f.paths.runtime.join("pending");
    assert_eq!(fs::read_dir(&pending).unwrap().count(), 2);
    f.publish("new-commit");
    f.finished(true).await;
    let hints = hints_received(&mut f).await;
    let info = f.verify_owner(1, false, &config).await;
    assert!(info.registrations.contains(&f.registration));
    assert!(info.registrations.contains(&other));
    assert_eq!(fs::read_dir(pending).unwrap().count(), 0);
    assert_eq!(hints, 2, "one live acceptance per distinct registration");
}

#[tokio::test]
async fn a_different_replay_owner_must_accept_the_remaining_registrations_itself() {
    replay_loses_owner(false).await;
}

#[tokio::test]
async fn a_lost_replay_connection_cannot_acknowledge_the_remaining_registrations() {
    replay_loses_owner(true).await;
}

async fn replay_loses_owner(disconnect: bool) {
    let mut f = Fixture::new().await;
    let mut reply = f.observed(1).await;
    ipc::query(&f.paths.endpoint, Operation::PrepareUpgrade)
        .await
        .unwrap();
    assert!(f.monitor_exit().await.success());
    // Model a cached, initially empty owner using a real status frame. Its
    // first registration comes from installer discovery. Another request
    // on disk exposes the change of owner before we reach either duplicate.
    reply
        .details
        .as_mut()
        .unwrap()
        .runtime
        .as_mut()
        .unwrap()
        .registrations
        .clear();
    let lock = fs::File::options()
        .read(true)
        .write(true)
        .open(f.paths.runtime.join("owner.lock"))
        .unwrap();
    lock.try_lock().unwrap();
    let listener = peer::listen(&f.paths.endpoint);
    f.candidate = f.old.clone();
    let startup = f.registration.clone();
    let (disk, _) = f.extra("disk");
    let (change, _) = f.extra("change");
    let pending = f.paths.runtime.join("pending");
    let mut confirmed = false;
    let mut changed = false;
    let mut received = Vec::new();
    let serve = async {
        loop {
            let mut stream = listener.accept().await.unwrap();
            let req: ipc::Request = peer::read(&mut stream).await.unwrap();
            let info = reply.details.as_mut().unwrap().runtime.as_mut().unwrap();
            reply.update = None;
            match req.operation {
                Operation::GetStatus { details: true } => {
                    confirmed |= info.registrations.contains(&startup)
                }
                Operation::UpdatePublished {
                    instance_id,
                    digest,
                    enabled: true,
                    ..
                } => {
                    assert_eq!(instance_id, reply.status["monitor"]["instance_id"]);
                    assert_eq!(digest, info.digest);
                    reply.update = Some(ipc::UpdateDecision::Keep);
                }
                Operation::ReplayRegistration { registration } => {
                    if registration == change {
                        assert!(confirmed && info.registrations.contains(&disk));
                        changed = true;
                        info.registrations.clear();
                        reply.status["monitor"]["instance_id"] = "replacement".into();
                    }
                    if changed {
                        if disconnect {
                            continue;
                        }
                        received.push(registration.clone());
                    }
                    info.registrations.push(registration);
                }
                op => panic!("unexpected operation: {op:?}"),
            }
            reply.request_id = req.request_id;
            let mut frame = serde_json::to_vec(&reply).unwrap();
            frame.push(b'\n');
            stream.write_all(&frame).await.unwrap();
        }
    };
    let records = tokio::select! {
        _ = serve => unreachable!(),
        records = async {
            f.prepare(None).await;
            let files = queue_in_replay_order(&pending, &[&disk, &change, &startup, &disk]);
            f.publish_registry("new-commit");
            f.finished(!disconnect).await;
            files
        } => records,
    };
    assert!(changed);
    assert!(!records[0].exists());
    if disconnect {
        assert!(records[1..].iter().all(|path| path.is_file()));
    } else {
        assert_eq!(received, [change, startup, disk]);
        assert_eq!(fs::read_dir(pending).unwrap().count(), 0);
    }
}

#[tokio::test]
async fn inherited_state_is_not_a_live_acknowledgment_of_a_queued_hook() {
    let mut f = Fixture::new().await;
    let config = fs::read(&f.paths.config).unwrap();
    f.prepare(None).await;
    assert!(
        update::queue_if_pending(&f.paths, &f.registration)
            .await
            .unwrap()
    );
    f.publish("new-commit");
    f.finished(true).await;
    let hints = hints_received(&mut f).await;
    let info = f.verify_owner(1, false, &config).await;
    assert_eq!(info.registrations, std::slice::from_ref(&f.registration));
    assert_eq!(hints, 2, "restoration plus one live refresh");
    assert_eq!(
        fs::read_dir(f.paths.runtime.join("pending"))
            .unwrap()
            .count(),
        0
    );
}

#[tokio::test]
async fn an_existing_candidate_must_still_be_in_a_private_cache_directory() {
    let mut f = Fixture::new().await;
    let config = fs::read(&f.paths.config).unwrap();
    let before = f.observed(1).await.status["monitor"]["instance_id"].clone();
    fs::set_permissions(
        f.candidate.path.parent().unwrap(),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let directory = f.worker(&f.plan(5000));
    f.finished(false).await;
    assert!(!directory.join("ready.json").exists());
    assert_eq!(f.observed(1).await.status["monitor"]["instance_id"], before);
    f.verify_owner(1, true, &config).await;
}

#[tokio::test]
async fn first_install_with_only_a_queued_session_starts_and_acknowledges_it() {
    let mut f = Fixture::new().await;
    let config = fs::read(&f.paths.config).unwrap();
    ipc::query(&f.paths.endpoint, Operation::PrepareUpgrade)
        .await
        .unwrap();
    assert!(f.monitor_exit().await.success());
    let (mut queued, calls) = f.extra("new-owner");
    queued.bus = Some("unix:path=/not-the-installer".into());
    f.registration.bus = None;
    private_json(
        Path::new(&f.registration.env["HERDR_CONFIG_PATH"]),
        &serde_json::json!({"sessions":[]}),
    );
    let directory = f.prepare(None).await;
    assert!(update::queue_if_pending(&f.paths, &queued).await.unwrap());
    f.publish("new-commit");
    f.finished(true).await;
    let info = f.verify_owner(1, false, &config).await;
    assert_eq!(info.registrations, [queued]);
    assert!(calls.load(Ordering::SeqCst) > 0);
    assert!(directory.join("complete.json").is_file());
    assert_eq!(
        fs::read_dir(f.paths.runtime.join("pending"))
            .unwrap()
            .count(),
        0
    );
}

#[tokio::test]
async fn first_live_hook_during_publication_takes_precedence_over_installer_discovery() {
    queued_session_for_empty_owner(EmptyUpdate::LiveHook).await;
}

#[tokio::test]
async fn empty_cached_owner_receives_the_first_queued_registration_without_restart() {
    queued_session_for_empty_owner(EmptyUpdate::Reuse).await;
}

#[tokio::test]
async fn empty_owner_accepts_both_installer_endpoints_on_the_first_admitted_desktop() {
    queued_session_for_empty_owner(EmptyUpdate::TwoDiscoveries).await;
}

#[tokio::test]
async fn replacing_an_empty_owner_preserves_its_bus_without_trusting_the_installer() {
    queued_session_for_empty_owner(EmptyUpdate::Replace).await;
}

#[tokio::test]
async fn retiring_an_empty_owner_still_protects_the_first_queued_session_on_failure() {
    queued_session_for_empty_owner(EmptyUpdate::Restore).await;
}

#[tokio::test]
async fn the_installer_cannot_register_its_own_bus_first_after_replacement() {
    queued_session_for_empty_owner(EmptyUpdate::Foreign).await;
}

#[tokio::test]
async fn installer_discovery_on_another_bus_cannot_abort_the_empty_owner_switch() {
    queued_session_for_empty_owner(EmptyUpdate::ForeignDiscovery).await;
}

#[tokio::test]
async fn empty_cached_owner_exit_during_publication_does_not_create_a_new_session() {
    queued_session_for_empty_owner(EmptyUpdate::ReuseAfterExit).await;
}

#[tokio::test]
async fn empty_owner_exit_during_admission_preserves_the_bus_and_the_foreign_request() {
    queued_session_for_empty_owner(EmptyUpdate::ExitDuringProbe).await;
}

#[tokio::test]
async fn failed_restart_during_admission_restores_the_retired_owner_and_delivers_the_hook() {
    queued_session_for_empty_owner(EmptyUpdate::RestartFailure).await;
}

#[tokio::test]
async fn rollback_with_no_bus_cannot_adopt_a_hook_with_an_explicit_bus() {
    queued_session_for_empty_owner(EmptyUpdate::RestoreForeign).await;
}

#[tokio::test]
async fn a_disabled_update_allows_the_first_desktop_on_the_original_bus() {
    queued_session_for_empty_owner(EmptyUpdate::Disabled).await;
}

#[tokio::test]
async fn a_stopped_hook_cannot_set_the_desktop_of_an_empty_cached_monitor() {
    queued_session_for_empty_owner(EmptyUpdate::StoppedFirst).await;
}

#[tokio::test]
async fn replay_without_a_launch_plan_cannot_assign_an_empty_owner_to_a_stopped_hook() {
    queued_session_for_empty_owner(EmptyUpdate::ReplayOnly).await;
}

#[tokio::test]
async fn installer_discovery_cannot_disable_a_registered_desktop() {
    for reuse in [true, false] {
        let mut f = Fixture::new().await;
        let config = fs::read(&f.paths.config).unwrap();
        let original = f.registration.clone();
        f.registration.bus = Some("unix:path=/another-installer-bus".into());
        if reuse {
            f.candidate = f.old.clone();
        }
        let directory = f.prepare(None).await;
        if reuse {
            f.publish_registry("new-commit");
        } else {
            f.publish("new-commit");
        }
        f.finished(false).await;
        assert!(directory.join("error.json").is_file());
        let reply = f.observed(1).await;
        assert_ne!(
            reply.status["inhibition"]["last_error"]["code"],
            "desktop_context_conflict"
        );
        assert_eq!(
            f.verify_owner(1, reuse, &config).await.registrations,
            [original]
        );
    }
}

#[derive(PartialEq)]
enum EmptyUpdate {
    Reuse,
    LiveHook,
    TwoDiscoveries,
    StoppedFirst,
    ReplayOnly,
    ReuseAfterExit,
    ExitDuringProbe,
    RestartFailure,
    Replace,
    Foreign,
    ForeignDiscovery,
    Restore,
    RestoreForeign,
    Disabled,
}

async fn queued_session_for_empty_owner(mode: EmptyUpdate) {
    let fail = matches!(mode, EmptyUpdate::Restore | EmptyUpdate::RestoreForeign);
    let disabled = mode == EmptyUpdate::Disabled;
    let restart_failure = mode == EmptyUpdate::RestartFailure;
    let exit_during_probe = mode == EmptyUpdate::ExitDuringProbe || restart_failure;
    let live_hook = mode == EmptyUpdate::LiveHook;
    let reuse = matches!(
        mode,
        EmptyUpdate::Reuse
            | EmptyUpdate::ReuseAfterExit
            | EmptyUpdate::StoppedFirst
            | EmptyUpdate::ExitDuringProbe
    );
    let foreign = matches!(
        mode,
        EmptyUpdate::Foreign | EmptyUpdate::ReuseAfterExit | EmptyUpdate::RestoreForeign
    ) || mode == EmptyUpdate::ExitDuringProbe;
    let foreign_discovery = mode == EmptyUpdate::ForeignDiscovery;
    let mut f = Fixture::launch(0, true, !restart_failure).await;
    let config = fs::read(&f.paths.config).unwrap();
    ipc::query(&f.paths.endpoint, Operation::PrepareUpgrade)
        .await
        .unwrap();
    assert!(f.monitor_exit().await.success());
    let two = mode == EmptyUpdate::TwoDiscoveries;
    if !foreign_discovery && !two && !live_hook {
        private_json(
            Path::new(&f.registration.env["HERDR_CONFIG_PATH"]),
            &serde_json::json!({"sessions":[]}),
        );
    }
    let boot = f._dir.path().join("empty.json");
    // Exercise both directions without relying on the host's D-Bus environment.
    let address = format!("unix:path={}", f._dir.path().join("session-bus").display());
    let owner_bus = (!fail).then_some(address.clone());
    f.registration.bus = fail.then_some(address);
    private_json(
        &boot,
        &Handoff {
            paths: f.paths.clone(),
            session: ipc::DesktopSession {
                desktop: "owner-desktop".into(),
                bus: owner_bus.clone(),
            },
            registrations: vec![],
            legacy_endpoints: vec![],
            effective_pause: None,
            source: Some(cache::installed(&f.root)),
            rejected_updates: Default::default(),
            deferred_updates: Default::default(),
        },
    );
    f._dir
        .spawn(
            "empty-monitor",
            Command::new(&f.old.path)
                .env("XDG_CURRENT_DESKTOP", "owner-desktop")
                .env_remove("DBUS_SESSION_BUS_ADDRESS")
                .envs(
                    owner_bus
                        .iter()
                        .map(|bus| ("DBUS_SESSION_BUS_ADDRESS", bus)),
                )
                .arg("_resume")
                .arg(&boot),
        )
        .unwrap();
    let before = f.observed(0).await;
    assert_eq!(
        before.details.unwrap().runtime.unwrap().session.bus,
        owner_bus
    );
    if mode == EmptyUpdate::ReplayOnly {
        // After a failed activation check the updater has no launch plan,
        // but replay can reach the empty child again. Both hooks use its bus.
        let (mut live, _) = f.extra("live");
        live.bus = owner_bus;
        let mut expired = live.clone();
        expired.desktop = "obsolete-desktop".into();
        expired.endpoint = f._dir.path().join("expired.sock").display().to_string();
        let pending = f.paths.runtime.join("pending");
        queue_in_replay_order(&pending, &[&expired, &live]);
        let replay = update::replay_pending(&f.paths).await;
        let info = f.verify_owner(1, true, &config).await;
        assert_eq!(info.session.desktop, live.desktop);
        assert_eq!(info.registrations, [live]);
        assert!(replay.is_err());
        let files = fs::read_dir(pending)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(
            serde_json::from_slice::<Registration>(&fs::read(files[0].path()).unwrap()).unwrap(),
            expired
        );
        return;
    }
    let (mut queued, calls) = if disabled {
        f.independent()
    } else {
        f.extra("first")
    };
    if mode == EmptyUpdate::RestoreForeign {
        queued.bus.clone_from(&f.registration.bus);
        assert!(owner_bus.is_none() && queued.bus.is_some());
    }
    if !foreign {
        queued.bus = owner_bus.clone();
    }
    // Delay the first plugin.list; after the reply the monitor uses the
    // same endpoint for normal observation.
    let listener = exit_during_probe.then(|| {
        queued.endpoint = f._dir.path().join("admission.sock").display().to_string();
        peer::listen(&queued.endpoint)
    });
    if live_hook {
        f.registration.bus = owner_bus.clone();
        queued.desktop = "live-desktop".into();
    } else if two {
        f.registration.bus = owner_bus.clone();
        private_json(
            Path::new(&f.registration.env["HERDR_CONFIG_PATH"]),
            &serde_json::json!({"sessions":[
                {"name":"default","running":true,"socket_path":f.registration.endpoint},
                {"name":"first","running":true,"socket_path":queued.endpoint}
            ]}),
        );
    }
    if reuse {
        f.candidate = f.old.clone();
    }
    let directory = f.prepare(fail.then_some("exit")).await;
    if mode == EmptyUpdate::ReuseAfterExit || disabled {
        ipc::query(&f.paths.endpoint, Operation::PrepareUpgrade)
            .await
            .unwrap();
        assert!(f.wait_for_exit(1).await.success());
    }
    let stopped = mode == EmptyUpdate::StoppedFirst;
    if stopped {
        let mut expired = queued.clone();
        expired.desktop = "obsolete-desktop".into();
        expired.endpoint = f._dir.path().join("expired.sock").display().to_string();
        queue_in_replay_order(&f.paths.runtime.join("pending"), &[&expired, &queued]);
    } else if live_hook || restart_failure {
        if restart_failure {
            assert!(update::queue_if_pending(&f.paths, &queued).await.unwrap());
        }
        // Hold the updater behind the hook writer so the new owner can
        // accept a change before the updater reads the disk queue.
        let writer = fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(f.paths.runtime.join("queue.lock"))
            .unwrap();
        wait_for_writer(&writer).await;
        f.publish("new-commit");
        f.wait_for_drain().await;
        let replacement = status(&mut f._dir, &f.paths.endpoint, |_| true).await;
        assert_ne!(
            replacement.status["monitor"]["instance_id"],
            before.status["monitor"]["instance_id"]
        );
        if restart_failure {
            // Interpose on the refresh after queue.lock. Change Pause after
            // the worker took its snapshot, before the detailed replay query.
            let socket = &f.paths.endpoint;
            let backend = f._dir.path().join("replacement.sock");
            fs::rename(socket, &backend).unwrap();
            let relay = peer::listen(socket);
            drop(writer);
            let mut client = tokio::time::timeout(Duration::from_secs(5), relay.accept())
                .await
                .unwrap()
                .unwrap();
            let request: ipc::Request = peer::read(&mut client).await.unwrap();
            assert!(matches!(
                request.operation,
                Operation::GetStatus { details: true }
            ));
            drop(relay);
            fs::rename(backend, socket).unwrap();
            let mut observed = ipc::query(socket, request.operation).await.unwrap();
            assert_eq!(observed.status["control"]["paused"], false);
            fs::write(&f.paths.config, b"invalid = [").unwrap();
            let pause = ipc::query(&f.paths.endpoint, Operation::SetPaused { paused: true })
                .await
                .unwrap();
            assert!(pause.error.is_some());
            assert_eq!(pause.status["control"]["paused"], true);
            assert_eq!(pause.status["control"]["pause_persisted"], false);
            fs::write(&f.paths.config, &config).unwrap();
            observed.request_id = request.request_id;
            let mut frame = serde_json::to_vec(&observed).unwrap();
            frame.push(b'\n');
            client.write_all(&frame).await.unwrap();
        } else {
            let reply = ipc::query(
                &f.paths.endpoint,
                Operation::RegisterAndRefresh {
                    registration: queued.clone(),
                },
            )
            .await
            .unwrap();
            assert!(reply.error.is_none() && reply.registration_added);
            drop(writer);
        }
    } else if !two {
        assert!(update::queue_if_pending(&f.paths, &queued).await.unwrap());
    }
    if foreign_discovery {
        // A rejected installer and an overflowing disk queue are independent
        // failures. The accepted session must still receive the bounded batch.
        let pending = f.paths.runtime.join("pending");
        for _ in 0..1024 {
            private_json(
                &pending.join(format!("{}.json", uuid::Uuid::new_v4())),
                &queued,
            );
        }
    }
    if live_hook {
        f.finished(false).await;
        let reason = fs::read_to_string(directory.join("error.json")).unwrap();
        assert!(reason.contains("activation was rejected"), "{reason}");
        let after = f.observed(1).await;
        let issue = &after.status["inhibition"]["last_error"];
        assert!(issue.is_null() || issue["code"].is_string(), "{after:?}");
        assert_ne!(issue["code"], "desktop_context_conflict", "{issue}");
        // The same desktop mismatch from a current hook is still evidence of
        // a live conflict. Only an installer's delayed admission is conditional.
        let direct = ipc::query(
            &f.paths.endpoint,
            Operation::RegisterAndRefresh {
                registration: f.registration.clone(),
            },
        )
        .await
        .unwrap();
        assert!(direct.error.is_some());
        assert_eq!(
            direct.status["inhibition"]["last_error"]["code"], "desktop_context_conflict",
            "{direct:?}"
        );
        let info = f.verify_owner(1, false, &config).await;
        assert_eq!(info.registrations, [queued]);
        assert_eq!(info.session.desktop, "live-desktop");
        return;
    }
    if !restart_failure {
        if reuse {
            f.publish_registry("new-commit");
        } else {
            f.publish_with_state("new-commit", !disabled);
        }
    }
    if let Some(listener) = listener {
        // Stop the inherited owner after the worker found it running but
        // before the request can be delivered to that instance.
        let mut client = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let request: serde_json::Value = peer::read(&mut client).await.unwrap();
        assert_eq!(request["method"], "plugin.list");
        ipc::query(&f.paths.endpoint, Operation::PrepareUpgrade)
            .await
            .unwrap();
        if restart_failure {
            // Child 1 was the retired owner. The upgrade worker spawned
            // the replacement, so synchronize on its actual singleton.
            wait_for_ownership(&f.paths).await;
            fs::set_permissions(&f.candidate.path, fs::Permissions::from_mode(0o600)).unwrap();
            fs::remove_file(&queued.endpoint).unwrap();
        } else {
            assert!(f.wait_for_exit(1).await.success());
        }
        let reply = serde_json::json!({"id":request["id"],"result":{"type":"plugin_list","plugins":[{
            "plugin_id":"herdr-idle-inhibitor","enabled":true,"plugin_root":queued.plugin_root
        }]}});
        client
            .write_all(format!("{reply}\n").as_bytes())
            .await
            .unwrap();
        if restart_failure {
            drop(listener);
            let plugin = serde_json::json!({
                "plugin_id":"herdr-idle-inhibitor", "enabled":true, "plugin_root":queued.plugin_root
            });
            f.servers.push(spawn_peer(
                &queued.endpoint,
                move || plugin.clone(),
                calls.clone(),
            ));
            private_json(
                Path::new(&queued.env["HERDR_CONFIG_PATH"]),
                &serde_json::json!({"sessions":[{"name":"first","running":true,"socket_path":queued.endpoint}]}),
            );
        }
    }
    let error = fail || foreign || foreign_discovery || stopped || restart_failure;
    f.finished(!error).await;
    assert_eq!(directory.join("error.json").exists(), error);
    if foreign_discovery {
        let error = fs::read_to_string(directory.join("error.json")).unwrap();
        assert!(error.contains("activation was rejected"), "{error}");
        assert!(
            error.contains("activation queue exceeds replay limit"),
            "{error}"
        );
        let pending = f.paths.runtime.join("pending");
        assert_eq!(fs::read_dir(pending).unwrap().count(), 1);
        update::replay_pending(&f.paths).await.unwrap();
    }
    assert!(
        Owner::claim(f.paths.clone()).unwrap().is_none(),
        "lost empty owner"
    );
    if foreign {
        let info = f.verify_owner(0, reuse || fail, &config).await;
        assert_eq!(info.session.bus, owner_bus);
        assert_eq!(info.session.desktop, "owner-desktop");
        assert!(info.registrations.is_empty());
        assert_eq!(
            fs::read_dir(f.paths.runtime.join("pending"))
                .unwrap()
                .count(),
            1
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        return;
    }
    let count = if two { 2 } else { 1 };
    assert_eq!(
        before.status["monitor"]["instance_id"]
            == f.observed(count).await.status["monitor"]["instance_id"],
        matches!(mode, EmptyUpdate::Reuse | EmptyUpdate::StoppedFirst)
    );
    let info = f
        .verify_owner(count, reuse || fail || disabled || restart_failure, &config)
        .await;
    assert_eq!(info.session.bus, owner_bus);
    if restart_failure {
        assert!(info.rejected_updates.contains(&f.candidate.digest));
        assert_eq!(info.effective_pause, Some(true));
    }
    if two {
        assert_eq!(info.session.desktop, f.registration.desktop);
        assert!(
            info.registrations
                .iter()
                .any(|r| r.endpoint == f.registration.endpoint)
        );
        assert!(
            info.registrations
                .iter()
                .any(|r| r.endpoint == queued.endpoint)
        );
    } else {
        assert_eq!(info.registrations, [queued]);
    }
    let pending = f.paths.runtime.join("pending");
    if two {
        assert!(!pending.exists()); // Both requests came from discovery, not disk.
    } else {
        assert_eq!(fs::read_dir(pending).unwrap().count(), usize::from(stopped));
    }
    if mode == EmptyUpdate::Reuse {
        assert!(!directory.join("resume.json").exists());
    }
    assert!(calls.load(Ordering::SeqCst) > 0);
}

#[tokio::test]
async fn queue_lock_errors_cannot_prevent_recovery_or_undo_activation() {
    for recover in [false, true] {
        let mut f = Fixture::new().await;
        let config = fs::read(&f.paths.config).unwrap();
        let (installer, traffic) = f.extra("installer");
        f.registration = installer.clone();
        f.publish_registry("old-commit");
        let directory = f.prepare(recover.then_some("exit")).await;
        let lock = f.paths.runtime.join("queue.lock");
        fs::create_dir(&lock).unwrap();
        f.publish("new-commit");
        f.finished(false).await;
        assert!(directory.join("error.json").is_file());
        assert!(!directory.join("complete.json").exists());
        assert!(lock.is_dir());
        let info = f
            .verify_owner(if recover { 1 } else { 2 }, recover, &config)
            .await;
        if !recover {
            assert!(info.registrations.contains(&installer));
            assert!(traffic.load(Ordering::SeqCst) > 0);
        }
    }
}

#[tokio::test]
async fn final_accepted_sessions_and_unsaved_pause_survive_activation_and_fallback() {
    for recover in [false, true] {
        let mut f = Fixture::launch(0, true, false).await;
        let config = fs::read(&f.paths.config).unwrap();
        let (late, traffic) = f.extra("late");
        f.prepare(recover.then_some("exit")).await;
        // The initial worker status did not contain this accepted registration.
        let reply = ipc::query(
            &f.paths.endpoint,
            Operation::RegisterAndRefresh {
                registration: late.clone(),
            },
        )
        .await
        .unwrap();
        assert!(reply.error.is_none());
        let before = f.observed(2).await;
        let calls = traffic.load(Ordering::SeqCst);
        f.publish("new-commit");
        f.finished(!recover).await;
        let after = f.observed(2).await;
        assert_ne!(
            after.status["monitor"]["instance_id"],
            before.status["monitor"]["instance_id"]
        );
        assert_eq!(after.status["control"]["pause_persisted"], false);
        assert!(traffic.load(Ordering::SeqCst) > calls);
        let info = f.verify_owner(2, recover, &config).await;
        assert!(info.registrations.contains(&late));
        assert_eq!(info.effective_pause, Some(true));
    }
}

#[tokio::test]
async fn noncached_owner_moves_to_the_cache_even_for_identical_bytes_and_can_recover() {
    for recover in [false, true] {
        let mut f = Fixture::launch(0, false, false).await;
        let config = fs::read(&f.paths.config).unwrap();
        let before = f.observed(1).await;
        assert_eq!(
            before.details.unwrap().runtime.unwrap().executable,
            cache::installed(&f.root)
        );
        if !recover {
            f.candidate = f.old.clone();
        }
        f.prepare(recover.then_some("exit")).await;
        assert!(f.monitor_exit().await.success());
        f.publish("new-commit");
        f.finished(!recover).await;
        let after = f.observed(1).await;
        assert_ne!(
            after.status["monitor"]["instance_id"],
            before.status["monitor"]["instance_id"]
        );
        let info = f.verify_owner(1, true, &config).await;
        assert_eq!(info.effective_pause, Some(true));
        assert_eq!(info.executable, f.old.path);
        assert_eq!(info.source, cache::installed(&f.root));
    }
}

#[tokio::test]
async fn same_image_starts_a_queued_session_if_the_old_monitor_exits_during_publication() {
    let mut f = Fixture::new().await;
    let config = fs::read(&f.paths.config).unwrap();
    let (other, calls) = f.extra("waiting");
    f.candidate = f.old.clone();
    let directory = f.prepare(None).await;
    assert!(update::queue_if_pending(&f.paths, &other).await.unwrap());
    // The updater never requested a handoff. Simulate independent exit
    // while it waits for the same bytes to be published.
    f._dir.children_mut()[0].kill().unwrap();
    assert!(!f.monitor_exit().await.success());
    f.publish_registry("new-commit");
    f.finished(true).await;
    assert!(directory.join("complete.json").is_file());
    let info = f.verify_owner(2, true, &config).await;
    assert!(info.registrations.contains(&other));
    assert!(calls.load(Ordering::SeqCst) > 0);
    assert_eq!(
        fs::read_dir(f.paths.runtime.join("pending"))
            .unwrap()
            .count(),
        0
    );
}

#[tokio::test]
async fn same_image_exit_during_final_query_requires_confirmed_free_ownership() {
    disconnect_during_final_query(true).await;
}

#[tokio::test]
async fn same_image_disconnect_with_ownership_held_must_not_start_a_competitor() {
    disconnect_during_final_query(false).await;
}

async fn disconnect_during_final_query(release: bool) {
    let mut f = Fixture::new().await;
    let config = fs::read(&f.paths.config).unwrap();
    f.candidate = f.old.clone();
    let directory = f.prepare(None).await;
    ipc::query(&f.paths.endpoint, Operation::PrepareUpgrade)
        .await
        .unwrap();
    assert!(f.monitor_exit().await.success());
    let owner = fs::File::options()
        .read(true)
        .write(true)
        .open(f.paths.runtime.join("owner.lock"))
        .unwrap();
    owner.try_lock().unwrap();
    let listener = peer::listen(&f.paths.endpoint);
    f.publish_registry("new-commit");
    let mut stream = tokio::time::timeout(Duration::from_secs(4), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let req: ipc::Request = peer::read(&mut stream).await.unwrap();
    assert!(
        matches!(req.operation, Operation::UpdatePublished { digest, enabled: true, .. } if digest == f.old.digest)
    );
    drop(listener);
    if release {
        // Closing this descriptor need not release the lock: a parallel
        // fixture's child can share it until exec. Signal exit before EOF.
        owner.unlock().unwrap();
    }
    drop(stream);
    f.finished(release).await;
    if release {
        f.verify_owner(1, true, &config).await;
    } else {
        assert!(directory.join("error.json").is_file());
        assert!(!directory.join("resume.json").exists());
        assert!(Owner::claim(f.paths.clone()).unwrap().is_none());
    }
}

#[tokio::test]
async fn candidate_losing_execute_permission_during_publication_leaves_the_owner_alone() {
    let mut f = Fixture::new().await;
    let before = f.observed(1).await;
    let config = fs::read(&f.paths.config).unwrap();
    f.prepare(None).await;
    fs::set_permissions(&f.candidate.path, fs::Permissions::from_mode(0o600)).unwrap();
    f.publish("new-commit");
    f.finished(false).await;
    let after = f.observed(1).await;
    assert_eq!(
        before.status["monitor"]["instance_id"],
        after.status["monitor"]["instance_id"]
    );
    f.verify_owner(1, true, &config).await;
}

#[tokio::test]
async fn non_executable_recovery_image_cannot_retire_a_live_owner() {
    let mut f = Fixture::new().await;
    let config = fs::read(&f.paths.config).unwrap();
    let before = f.observed(1).await;
    let directory = f.prepare(Some("exit")).await;
    fs::set_permissions(&f.old.path, fs::Permissions::from_mode(0o600)).unwrap();
    f.publish("new-commit");
    f.finished(false).await;
    assert!(directory.join("error.json").is_file());
    let after = ipc::query(&f.paths.endpoint, Operation::GetStatus { details: false })
        .await
        .unwrap();
    assert_eq!(
        before.status["monitor"]["instance_id"],
        after.status["monitor"]["instance_id"]
    );
    assert_eq!(
        fs::metadata(&f.old.path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    f.verify_owner(1, true, &config).await;
}

#[tokio::test]
async fn unresolvable_registered_parent_prevents_retirement() {
    let mut f = Fixture::new().await;
    let config = fs::read(&f.paths.config).unwrap();
    let directory = f.prepare(None).await;
    let parent = f._dir.path().join("socket-root");
    let mut r = f.registration.clone();
    r.endpoint = parent.join("run/peer.sock").to_string_lossy().into_owned();
    fs::create_dir_all(parent.join("run")).unwrap();
    let before = ipc::query(
        &f.paths.endpoint,
        Operation::RegisterAndRefresh { registration: r },
    )
    .await
    .unwrap();
    assert!(before.error.is_none());
    fs::remove_dir_all(&parent).unwrap();
    fs::write(&parent, b"not a directory").unwrap();
    f.publish("new-commit");
    f.finished(false).await;
    assert!(directory.join("error.json").is_file());
    let after = ipc::query(&f.paths.endpoint, Operation::GetStatus { details: false })
        .await
        .unwrap();
    assert_eq!(
        before.status["monitor"]["instance_id"],
        after.status["monitor"]["instance_id"]
    );
    fs::remove_file(parent).unwrap();
    f.verify_owner(1, true, &config).await;
}

#[tokio::test]
async fn a_pruned_snapshot_that_would_overflow_on_restart_must_not_request_retirement() {
    check_rehydrated_reply(false).await;
}

#[tokio::test]
async fn rehydrated_rows_require_room_for_their_startup_diagnostics() {
    check_rehydrated_reply(true).await;
}

async fn check_rehydrated_reply(near_limit: bool) {
    let mut f = Fixture::new().await;
    let mut reply = f.observed(1).await;
    ipc::query(&f.paths.endpoint, Operation::PrepareUpgrade)
        .await
        .unwrap();
    assert!(f.monitor_exit().await.success());
    // Model a monitor that pruned the server rows for departed peers but
    // still has their registered fallback addresses. Size the real wire
    // envelope, including this fixture's paths, not just the transfer file.
    if near_limit {
        // Account for pending publications even for unregistered directories.
        // Omitting these from the recovery projection would make it fit.
        let info = reply.details.as_mut().unwrap().runtime.as_mut().unwrap();
        for n in 0..32 {
            info.deferred_updates.insert(
                f.root.join(format!("pending-{n}")),
                f.candidate.digest.clone(),
            );
        }
    }
    let mut r = f.registration.clone();
    r.endpoint = f
        ._dir
        .path()
        .join("absent-000.sock")
        .to_string_lossy()
        .into_owned();
    r.env.insert("XDG_STATE_HOME".into(), String::new());
    let padding = 1000 - serde_json::to_vec(&r).unwrap().len();
    r.env.insert("XDG_STATE_HOME".into(), "x".repeat(padding));
    let mut restored = vec![];
    for i in 0..1000 {
        r.endpoint = f
            ._dir
            .path()
            .join(format!("absent-{i:03}.sock"))
            .to_string_lossy()
            .into_owned();
        reply
            .details
            .as_mut()
            .unwrap()
            .runtime
            .as_mut()
            .unwrap()
            .registrations
            .push(r.clone());
        restored.push(ipc::ServerRow {
            endpoint: r.endpoint.clone(),
            version: None,
            current: false,
            age_ms: None,
        });
    }
    assert!(serde_json::to_vec(&reply).unwrap().len() < 1024 * 1024);
    let mut restarted = reply.clone();
    restarted.details.as_mut().unwrap().servers.extend(restored);
    let size = |value: &ipc::Reply| serde_json::to_vec(value).unwrap().len();
    if near_limit {
        // The rows themselves and the rejected digest fit, but even the
        // mandatory stale-snapshot issue for the missing peers will not.
        let details = restarted.details.as_mut().unwrap();
        details
            .runtime
            .as_mut()
            .unwrap()
            .rejected_updates
            .insert(f.candidate.digest.clone());
        let excess = size(&restarted) - (1024 * 1024 - 16);
        for frame in [&mut reply, &mut restarted] {
            let rows = &mut frame
                .details
                .as_mut()
                .unwrap()
                .runtime
                .as_mut()
                .unwrap()
                .registrations;
            for (i, r) in rows[1..].iter_mut().enumerate() {
                let remove = excess / 1000 + usize::from(i < excess % 1000);
                r.env
                    .get_mut("XDG_STATE_HOME")
                    .unwrap()
                    .truncate(padding - remove);
            }
        }
        assert_eq!(size(&restarted), 1024 * 1024 - 16);
        restarted.status["diagnostics"]["issues"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "code": "snapshot_stale",
                "message": "Some endpoints have no current valid observation"
            }));
    }
    assert!(size(&restarted) > 1024 * 1024);
    reject_handoff(&mut f, reply, true).await;
}

#[tokio::test]
async fn failed_cached_prepare_query_does_not_start_a_speculative_monitor() {
    let mut f = Fixture::new().await;
    let reply = f.observed(1).await;
    ipc::query(&f.paths.endpoint, Operation::PrepareUpgrade)
        .await
        .unwrap();
    assert!(f.monitor_exit().await.success());
    reject_handoff(&mut f, reply, false).await;
}

async fn reject_handoff(f: &mut Fixture, mut reply: ipc::Reply, oversized: bool) {
    let listener = peer::listen(&f.paths.endpoint);
    let stop_requested = Arc::new(AtomicUsize::new(0));
    let count = stop_requested.clone();
    let server = tokio::spawn(async move {
        loop {
            let mut stream = listener.accept().await.unwrap();
            let req: ipc::Request = peer::read(&mut stream).await.unwrap();
            if let Operation::TakeHandoff { publication_id, .. } = req.operation {
                assert_eq!(publication_id.as_ref(), Some(&reply.request_id));
                count.fetch_add(1, Ordering::SeqCst);
                break;
            }
            if matches!(
                req.operation,
                Operation::UpdatePublished { enabled: true, .. }
            ) {
                reply.update = Some(ipc::UpdateDecision::Replace);
            }
            reply.request_id = req.request_id;
            let mut frame = serde_json::to_vec(&reply).unwrap();
            frame.push(b'\n');
            stream.write_all(&frame).await.unwrap();
        }
    });
    let directory = f.prepare(None).await;
    f.publish("new-commit");
    f.finished(false).await;
    server.abort();
    if let Err(error) = server.await {
        assert!(error.is_cancelled());
    }
    assert_eq!(
        stop_requested.load(Ordering::SeqCst),
        usize::from(!oversized)
    );
    let reason = fs::read_to_string(directory.join("error.json")).unwrap();
    assert!(
        reason.contains(if oversized {
            "too large"
        } else {
            "monitor_unavailable"
        }),
        "{reason}"
    );
    assert!(!directory.join("resume.json").exists());
    assert!(Owner::claim(f.paths.clone()).unwrap().is_some());
}

// Assign contents in the fixture directory's iteration order. UUID names
// don't encode the payload, unlike the current content-keyed records.
pub(super) fn queue_in_replay_order(pending: &Path, records: &[&Registration]) -> Vec<PathBuf> {
    // A temporary IPC hook may publish an additional keyed record here.
    // Use the same private directory permissions as the real queue writer.
    std::os::unix::fs::DirBuilderExt::mode(&mut fs::DirBuilder::new(), 0o700)
        .create(pending)
        .unwrap();
    for _ in records {
        private_json(
            &pending.join(format!("{}.json", uuid::Uuid::new_v4())),
            &false,
        );
    }
    let files: Vec<_> = fs::read_dir(pending)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(files.len(), records.len());
    for (path, record) in files.iter().zip(records) {
        private_json(path, record);
    }
    files
}

#[tokio::test]
async fn queued_only_startup_skips_invalid_endpoints_and_session_environment() {
    let mut f = Fixture::new().await;
    let config = fs::read(&f.paths.config).unwrap();
    ipc::query(&f.paths.endpoint, Operation::PrepareUpgrade)
        .await
        .unwrap();
    assert!(f.monitor_exit().await.success());
    private_json(
        Path::new(&f.registration.env["HERDR_CONFIG_PATH"]),
        &serde_json::json!({"sessions":[]}),
    );
    let (good, calls) = f.extra("good");
    let mut invalid = f.registration.clone();
    let parent = f._dir.path().join("invalid-parent");
    invalid.endpoint = parent.join("run/b.sock").to_string_lossy().into_owned();
    let mut bad_desktop = good.clone();
    bad_desktop.desktop = "invalid\0desktop".into();
    let mut bad_bus = good.clone();
    bad_bus.bus = Some("invalid\0bus".into());
    let mut bad_env = good.clone();
    bad_env
        .env
        .insert("HERDR_CONFIG_PATH".into(), "invalid\0config".into());
    let pending = f.paths.runtime.join("pending");
    let directory = f.prepare(None).await;
    let files = queue_in_replay_order(
        &pending,
        &[&invalid, &bad_desktop, &bad_bus, &bad_env, &good],
    );
    fs::write(parent, b"not a directory").unwrap();
    f.publish("new-commit");
    f.finished(false).await;
    assert!(directory.join("error.json").is_file());
    let (accepted, rejected) = files.split_last().unwrap();
    assert!(rejected.iter().all(|p| p.is_file()));
    assert!(!accepted.exists());
    let info = f.verify_owner(1, false, &config).await;
    assert_eq!(info.registrations, [good]);
    assert!(calls.load(Ordering::SeqCst) > 0);
}
