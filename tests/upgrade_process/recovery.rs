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
        writer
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
    let path = f.paths.runtime.join("queue.lock");
    if restored {
        // The restored owner starts successfully but cannot verify its
        // inherited registration. Its normal startup deadline still applies.
        f.servers[0].abort();
    }
    f.publish("new-commit");
    // Wait for the worker's drain, not merely for a socket to appear. The
    // fixture owns the writer lock, so the worker cannot pass this point.
    let worker = f._dir.children_mut().last().unwrap().id();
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
    tokio::time::timeout(Duration::from_secs(2), async {
        while Owner::claim(f.paths.clone()).unwrap().is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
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
    first_launch_cli_loss(false).await;
}

#[tokio::test]
async fn first_install_rechecks_queued_cli_at_live_admission() {
    first_launch_cli_loss(true).await;
}

async fn first_launch_cli_loss(queued: bool) {
    use std::io::Write;
    let mut f = Fixture::new().await;
    let config = fs::read(&f.paths.config).unwrap();
    ipc::query(&f.paths.endpoint, Operation::PrepareUpgrade)
        .await
        .unwrap();
    assert!(f.monitor_exit().await.success());
    if queued {
        private_json(
            Path::new(&f.registration.env["HERDR_CONFIG_PATH"]),
            &serde_json::json!({"sessions":[]}),
        );
    }
    let directory = f.prepare(None).await;
    if queued {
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
    let owner = status(&mut f._dir, &f.paths.endpoint, |_| true).await;
    assert!(
        owner
            .details
            .unwrap()
            .runtime
            .unwrap()
            .registrations
            .is_empty()
    );
    assert_eq!(
        fs::read_dir(f.paths.runtime.join("pending"))
            .map(|d| d.count())
            .unwrap_or(0),
        usize::from(queued)
    );
    ipc::query(&f.paths.endpoint, Operation::PrepareUpgrade)
        .await
        .unwrap();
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
                Operation::RegisterAndRefresh { registration } => {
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
async fn empty_cached_owner_receives_the_first_queued_registration_without_restart() {
    queued_session_for_empty_owner(EmptyUpdate::Reuse).await;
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
async fn a_disabled_update_allows_the_first_desktop_on_the_original_bus() {
    queued_session_for_empty_owner(EmptyUpdate::Disabled).await;
}

#[derive(PartialEq)]
enum EmptyUpdate {
    Reuse,
    ReuseAfterExit,
    Replace,
    Foreign,
    ForeignDiscovery,
    Restore,
    Disabled,
}

async fn queued_session_for_empty_owner(mode: EmptyUpdate) {
    let fail = mode == EmptyUpdate::Restore;
    let disabled = mode == EmptyUpdate::Disabled;
    let reuse = matches!(mode, EmptyUpdate::Reuse | EmptyUpdate::ReuseAfterExit);
    let foreign = matches!(mode, EmptyUpdate::Foreign | EmptyUpdate::ReuseAfterExit);
    let foreign_discovery = mode == EmptyUpdate::ForeignDiscovery;
    let mut f = Fixture::new().await;
    let config = fs::read(&f.paths.config).unwrap();
    ipc::query(&f.paths.endpoint, Operation::PrepareUpgrade)
        .await
        .unwrap();
    assert!(f.monitor_exit().await.success());
    if !foreign_discovery {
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
    let (mut queued, calls) = if disabled {
        f.independent()
    } else {
        f.extra("first")
    };
    if !foreign {
        queued.bus = owner_bus.clone();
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
    assert!(update::queue_if_pending(&f.paths, &queued).await.unwrap());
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
    if !reuse {
        f.publish_with_state("new-commit", !disabled);
    } else {
        f.publish_registry("new-commit");
    }
    let error = fail || foreign || foreign_discovery;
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
        let info = f.verify_owner(0, reuse, &config).await;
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
    assert_eq!(
        before.status["monitor"]["instance_id"]
            == f.observed(1).await.status["monitor"]["instance_id"],
        mode == EmptyUpdate::Reuse
    );
    let info = f.verify_owner(1, reuse || fail || disabled, &config).await;
    assert_eq!(info.session.bus, owner_bus);
    assert_eq!(info.registrations, [queued]);
    assert_eq!(info.rejected_updates.contains(&f.candidate.digest), fail);
    assert_eq!(
        fs::read_dir(f.paths.runtime.join("pending"))
            .unwrap()
            .count(),
        0
    );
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
fn queue_in_replay_order(pending: &Path, records: &[&Registration]) -> Vec<PathBuf> {
    fs::create_dir(pending).unwrap();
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
