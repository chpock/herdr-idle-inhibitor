use super::*;
use herdr_idle_inhibitor::runtime::{singleton::Owner, update};
use std::fs;

impl Fixture {
    pub(super) fn independent(&mut self) -> (Registration, Arc<AtomicUsize>) {
        let root = self._dir.path().join("other-install");
        let installed = cache::installed(&root);
        fs::create_dir_all(installed.parent().unwrap()).unwrap();
        fs::copy(&self.old.path, installed).unwrap();
        self.extra_at("independent", root)
    }

    async fn stop_before_install(&mut self) {
        ipc::query(&self.paths.endpoint, Operation::PrepareUpgrade)
            .await
            .unwrap();
        assert!(self.monitor_exit().await.success());
    }

    async fn finish_disabled(&mut self, directory: &Path) {
        self.publish_with_state("new-commit", false);
        self.finished(true).await;
        assert!(directory.join("complete.json").is_file());
        assert!(!directory.join("error.json").exists());
        assert!(!self.paths.runtime.join("update-error.json").exists());
    }
}

#[tokio::test]
async fn disabled_publication_leaves_the_shared_cached_owner_and_its_pause_intact() {
    shared_owner(true, false).await;
}

#[tokio::test]
async fn disabled_publication_resumes_the_retired_image_for_an_enabled_peer() {
    shared_owner(false, false).await;
}

#[tokio::test]
async fn restoration_does_not_lose_a_disabled_publication_from_a_different_installation() {
    shared_owner(false, true).await;
}

#[tokio::test]
async fn a_cached_peer_can_activate_a_disabled_publication_after_enable() {
    shared_owner(true, true).await;
}

async fn shared_owner(cached: bool, other_source: bool) {
    let mut f = Fixture::launch_from(0, cached, false, other_source).await;
    let config = fs::read(&f.paths.config).unwrap();
    let (other, calls) = f.independent();
    let reply = ipc::query(
        &f.paths.endpoint,
        Operation::RegisterAndRefresh {
            registration: other.clone(),
        },
    )
    .await
    .unwrap();
    assert!(reply.error.is_none());
    let before = f.observed(2).await;
    let directory = f.prepare(None).await;
    if !cached {
        assert!(f.monitor_exit().await.success());
    }
    let traffic = calls.load(Ordering::SeqCst);
    f.finish_disabled(&directory).await;
    let after = status(&mut f._dir, &f.paths.endpoint, |_| true).await;
    assert_eq!(
        after.status["monitor"]["instance_id"] == before.status["monitor"]["instance_id"],
        cached
    );
    let info = after.details.unwrap().runtime.unwrap();
    assert_eq!(info.digest, f.old.digest);
    if other_source {
        assert_eq!(info.source, cache::installed(&other.plugin_root));
    }
    assert!(!info.rejected_updates.contains(&f.candidate.digest));
    assert_eq!(info.effective_pause, Some(true));
    assert!(info.registrations.contains(&other));
    assert_eq!(fs::read(&f.paths.config).unwrap(), config);
    assert_eq!(
        after.status["diagnostics"]["counters"]["native_acquires"],
        0
    );
    assert!(Owner::claim(f.paths.clone()).unwrap().is_none());
    // The old owner can keep polling the other installation. A later enable
    // lets the resident scan select the published image, without another install.
    status(&mut f._dir, &f.paths.endpoint, |_| {
        calls.load(Ordering::SeqCst) > traffic
    })
    .await;
    f.set_registry("new-commit", true);
    status(&mut f._dir, &f.paths.endpoint, |v| {
        v["monitor"]["instance_id"] != after.status["monitor"]["instance_id"]
    })
    .await;
    // The status socket becomes usable before the update worker finishes
    // verifying ownership. Do not retire its child during that check.
    gate_released(&mut f._dir, &f.paths, Duration::from_secs(5)).await;
    f.verify_owner(2, false, &config).await;
}

#[derive(Clone, Copy, PartialEq)]
enum InterveningUpdate {
    Reuse,
    Restart,
    MoveToCache,
    Rollback,
    Replace,
}

#[tokio::test]
async fn pending_switch_survives_same_image_publication() {
    pending_switch(InterveningUpdate::Reuse).await;
}

#[tokio::test]
async fn pending_switch_survives_same_image_restart() {
    pending_switch(InterveningUpdate::Restart).await;
}

#[tokio::test]
async fn pending_switch_survives_moving_the_same_image_to_cache() {
    pending_switch(InterveningUpdate::MoveToCache).await;
}

#[tokio::test]
async fn pending_switch_survives_rollback_from_the_final_snapshot() {
    pending_switch(InterveningUpdate::Rollback).await;
}

#[tokio::test]
async fn pending_switch_is_superseded_by_a_successful_image_change() {
    pending_switch(InterveningUpdate::Replace).await;
}

#[tokio::test]
async fn delayed_discovery_of_a_moved_checkout_cannot_undo_a_successful_switch() {
    use std::io::Write;
    let mut f = Fixture::new().await;
    let config = fs::read(&f.paths.config).unwrap();
    let mut peer = f.extra_registration("moved", f._dir.path().join("original"));
    let previous = peer.plugin_root.clone();
    let checkout = f._dir.path().join("published");
    let source = cache::installed(&checkout);
    fs::create_dir_all(source.parent().unwrap()).unwrap();
    fs::copy(&f.old.path, &source).unwrap();
    fs::OpenOptions::new()
        .append(true)
        .open(&source)
        .unwrap()
        .write_all(b"peer")
        .unwrap();
    let digest = cache::fingerprint(&source).unwrap();
    let registry = PathBuf::from(format!("{}.plugins", peer.env["HERDR_CONFIG_PATH"]));
    let row = |path: &Path, enabled| serde_json::json!({"plugin_id":"herdr-idle-inhibitor", "enabled":enabled, "plugin_root":path,"source":{"resolved_commit":"moved"}});
    let live = Arc::new(std::sync::Mutex::new(row(&previous, false)));
    let reply = live.clone();
    f.servers.push(spawn_peer(
        &peer.endpoint,
        move || reply.lock().unwrap().clone(),
        Arc::default(),
    ));
    let accepted = ipc::query(
        &f.paths.endpoint,
        Operation::RegisterAndRefresh {
            registration: peer.clone(),
        },
    )
    .await
    .unwrap();
    assert!(accepted.error.is_none());
    f.observed(2).await;

    // The installer sees the new directory before this server's next successful poll.
    let mut publication = f.plan(5000);
    publication.base = peer.clone();
    publication.source_root = Some(checkout.clone());
    publication.candidate = cache::stage(&source, &f.paths.state).unwrap();
    publication.publication = Publication {
        plugin_root: previous.clone(),
        executable: cache::installed(&previous),
        digest: digest.clone(),
        expected_commit: Some("moved".into()),
    };
    private_json(
        &registry,
        &serde_json::json!({"result":{"plugins":[row(&checkout, false)]}}),
    );
    f.worker(&publication);
    f.finished(true).await;
    let before = f.observed(2).await.details.unwrap().runtime.unwrap();
    assert_eq!(before.deferred_updates.get(&checkout), Some(&digest));
    f.prepare(None).await;
    f.publish("new-commit");
    f.finished(true).await;
    let switched = f.observed(2).await.details.unwrap().runtime.unwrap();
    assert_eq!(switched.digest, f.candidate.digest);
    assert!(switched.deferred_updates.is_empty());

    // Enabling the moved installation is the first time the new monitor can
    // learn its published path. It must not treat it as a fresh developer relink.
    peer.plugin_root = checkout.clone();
    let enabled = row(&checkout, true);
    private_json(
        &registry,
        &serde_json::json!({"result":{"plugins":[enabled]}}),
    );
    *live.lock().unwrap() = enabled;
    let endpoint = &f.paths.endpoint;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let info = ipc::query(endpoint, Operation::GetStatus { details: true })
                .await
                .unwrap()
                .details
                .unwrap()
                .runtime
                .unwrap();
            if info.registrations.contains(&peer) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("moved checkout was not observed");
    let marker = ipc::query(
        endpoint,
        Operation::DeferUpdate {
            plugin_root: f.root.clone(),
            digest: f.candidate.digest.clone(),
        },
    )
    .await
    .unwrap();
    assert!(marker.error.is_none());
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            assert!(
                !f.paths.state.join("updates").exists(),
                "superseded publication started another worker"
            );
            let info = ipc::query(endpoint, Operation::GetStatus { details: true })
                .await
                .unwrap()
                .details
                .unwrap()
                .runtime
                .unwrap();
            assert_eq!(info.digest, f.candidate.digest);
            if info.deferred_updates.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("resident scan did not complete");
    assert!(!f.paths.state.join("updates").exists());
    f.verify_owner(2, false, &config).await;
}

fn deferred_peer(f: &mut Fixture) -> (Registration, Arc<AtomicUsize>, PathBuf, String) {
    use std::io::Write;
    let (a, calls) = f.independent();
    let source = cache::installed(&a.plugin_root);
    fs::OpenOptions::new()
        .append(true)
        .open(&source)
        .unwrap()
        .write_all(b"A build")
        .unwrap();
    let digest = cache::fingerprint(&source).unwrap();
    assert_ne!(digest, f.old.digest);
    assert_ne!(digest, f.candidate.digest);
    private_json(
        &PathBuf::from(format!("{}.plugins", a.env["HERDR_CONFIG_PATH"])),
        &serde_json::json!({"result":{"plugins":[{"plugin_id":"herdr-idle-inhibitor","enabled":true,"plugin_root":a.plugin_root}]}}),
    );
    (a, calls, source, digest)
}

async fn pending_switch(mode: InterveningUpdate) {
    let mut f = Fixture::launch(0, mode != InterveningUpdate::MoveToCache, false).await;
    let config = fs::read(&f.paths.config).unwrap();
    let before = f.observed(1).await;
    // A has published but has never registered. Its first fingerprint cannot
    // trigger a switch unless the owner remembers this exact notification.
    let (a, calls, source, digest) = deferred_peer(&mut f);
    let endpoint = f.paths.endpoint.clone();
    let notify = async || {
        let response = ipc::query(
            &endpoint,
            Operation::DeferUpdate {
                plugin_root: a.plugin_root.clone(),
                digest: digest.clone(),
            },
        )
        .await
        .unwrap();
        assert!(response.error.is_none());
    };
    let rollback = mode == InterveningUpdate::Rollback;
    if !rollback {
        notify().await;
    }
    if matches!(
        mode,
        InterveningUpdate::Reuse | InterveningUpdate::Restart | InterveningUpdate::MoveToCache
    ) {
        f.candidate = f.old.clone();
    }
    let directory = f.prepare(rollback.then_some("exit")).await;
    if rollback {
        // The status probe has already completed. Only the accepted final
        // snapshot can carry a notification received at this point.
        notify().await;
    } else if mode == InterveningUpdate::Restart {
        f.stop_before_install().await;
    } else if mode == InterveningUpdate::MoveToCache {
        assert!(f.monitor_exit().await.success());
    }
    f.publish("new-commit");
    f.finished(!rollback).await;
    assert_eq!(directory.join("error.json").exists(), rollback);
    let after = f.observed(1).await;
    assert_eq!(
        before.status["monitor"]["instance_id"] == after.status["monitor"]["instance_id"],
        mode == InterveningUpdate::Reuse
    );
    let info = after.details.unwrap().runtime.unwrap();
    assert_eq!(
        info.digest,
        if rollback { &f.old } else { &f.candidate }.digest
    );
    assert_eq!(info.registrations, [f.registration.clone()]);
    let replaced = mode == InterveningUpdate::Replace;
    assert_eq!(
        info.deferred_updates.get(&a.plugin_root),
        (!replaced).then_some(&digest)
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let reply = ipc::query(
        &endpoint,
        Operation::RegisterAndRefresh {
            registration: a.clone(),
        },
    )
    .await
    .unwrap();
    assert!(reply.error.is_none());
    if replaced {
        // Receipt of A's registration does not mean the resident scan has
        // run. Once both roots have replied, mark the running B bytes for
        // inspection. Consuming that notice witnesses a completed scan;
        // switching to A instead would also change the instance or start a worker.
        status(&mut f._dir, &endpoint, |s| {
            s["observation"]["servers_current"] == 2 && s["observation"]["complete"] == true
        })
        .await;
        let marker = ipc::query(
            &endpoint,
            Operation::DeferUpdate {
                plugin_root: f.root.clone(),
                digest: info.digest,
            },
        )
        .await
        .unwrap();
        assert!(marker.error.is_none());
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let reply = ipc::query(&endpoint, Operation::GetStatus { details: true })
                    .await
                    .unwrap();
                assert_eq!(
                    reply.status["monitor"]["instance_id"],
                    after.status["monitor"]["instance_id"]
                );
                if reply
                    .details
                    .unwrap()
                    .runtime
                    .unwrap()
                    .deferred_updates
                    .is_empty()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("resident scan did not complete");
        assert!(!f.paths.state.join("updates").exists());
    } else {
        status(&mut f._dir, &endpoint, |s| {
            s["monitor"]["instance_id"] != after.status["monitor"]["instance_id"]
        })
        .await;
        gate_released(&mut f._dir, &f.paths, Duration::from_secs(5)).await;
        f.candidate = cache::stage(&source, &f.paths.state).unwrap();
    }
    let owner = f.verify_owner(2, false, &config).await;
    assert_eq!(owner.digest == digest, !replaced);
    assert_eq!(
        owner.source,
        if replaced {
            cache::installed(&f.root)
        } else {
            source
        }
    );
    assert!(owner.registrations.contains(&a));
    assert!(owner.registrations.contains(&f.registration));
    assert_eq!(owner.effective_pause, Some(true));
    assert!(owner.deferred_updates.is_empty());
    assert_eq!(owner.rejected_updates.len(), usize::from(rollback));
    assert!(calls.load(Ordering::SeqCst) > 0);
}

#[tokio::test]
async fn a_deferred_worker_waiting_for_the_gate_cannot_undo_a_newer_switch() {
    let mut f = Fixture::launch(0, true, false).await;
    let config = fs::read(&f.paths.config).unwrap();
    let (a, _, source, _) = deferred_peer(&mut f);
    let image = cache::stage(&source, &f.paths.state).unwrap();
    let reply = ipc::query(
        &f.paths.endpoint,
        Operation::DeferUpdate {
            plugin_root: a.plugin_root.clone(),
            digest: image.digest.clone(),
        },
    )
    .await
    .unwrap();
    assert!(reply.error.is_none());
    // The scan started on the old owner. B wins the installation lock
    // before the already selected A worker gets to inspect the owner.
    f.prepare(None).await;
    let accepted = ipc::query(
        &f.paths.endpoint,
        Operation::RegisterAndRefresh {
            registration: a.clone(),
        },
    )
    .await
    .unwrap();
    assert!(accepted.error.is_none());
    let before = f.observed(2).await;
    let info = before.details.unwrap().runtime.unwrap();
    assert_eq!(
        info.deferred_updates.get(&a.plugin_root),
        Some(&image.digest)
    );
    let mut pending = f.plan(5000);
    pending.scan = Some(update::Scan {
        instance_id: before.status["monitor"]["instance_id"]
            .as_str()
            .unwrap()
            .into(),
        deferred: info.deferred_updates.get(&a.plugin_root).cloned(),
    });
    pending.base = a.clone();
    pending.publication = Publication {
        executable: source,
        digest: image.digest.clone(),
        plugin_root: a.plugin_root.clone(),
        expected_commit: None,
    };
    pending.candidate = image;
    let late = f.worker(&pending);
    f.publish("new-commit");
    assert!(f.wait_for_exit(1).await.success());
    f.finished(true).await;
    assert!(late.join("complete.json").exists());
    let info = f.verify_owner(2, false, &config).await;
    assert_eq!(info.source, cache::installed(&f.root));
    assert!(info.registrations.contains(&a));
}

#[tokio::test]
async fn an_ordinary_scan_cannot_replace_a_new_owner_after_waiting_for_installation() {
    let mut f = Fixture::new().await;
    let config = fs::read(&f.paths.config).unwrap();
    let (a, _, source, _) = deferred_peer(&mut f);
    let before = f.observed(1).await;
    let info = before.details.unwrap().runtime.unwrap();
    assert!(info.deferred_updates.is_empty());
    let mut pending = f.plan(5000);
    pending.scan = Some(update::Scan {
        instance_id: before.status["monitor"]["instance_id"]
            .as_str()
            .unwrap()
            .into(),
        deferred: None,
    });
    pending.candidate = cache::stage(&source, &f.paths.state).unwrap();
    pending.publication = Publication {
        executable: source,
        digest: pending.candidate.digest.clone(),
        plugin_root: a.plugin_root.clone(),
        expected_commit: None,
    };
    pending.base = a.clone();
    let response = ipc::query(
        &f.paths.endpoint,
        Operation::RegisterAndRefresh { registration: a },
    )
    .await
    .unwrap();
    assert!(response.error.is_none());
    f.observed(2).await;
    f.prepare(None).await;
    let late = f.worker(&pending);
    f.publish("new-commit");
    assert!(f.wait_for_exit(1).await.success());
    f.finished(true).await;
    assert!(late.join("complete.json").exists());
    let current = f.verify_owner(2, false, &config).await;
    assert_eq!(current.source, cache::installed(&f.root));
}

async fn waiting_resident_update(f: &mut Fixture) -> (fs::File, PathBuf) {
    let (other, _) = f.independent();
    let accepted = ipc::query(
        &f.paths.endpoint,
        Operation::RegisterAndRefresh {
            registration: other,
        },
    )
    .await
    .unwrap();
    assert!(accepted.error.is_none());
    f.observed(2).await;

    // A shared bootstrap lock permits the real resident scan, but the
    // resulting worker must wait for exclusive access. Supply the notice
    // and stale disk record that an intervening installer would leave.
    let gate = update::activation_guard(&f.paths, &f.registration)
        .await
        .unwrap()
        .unwrap();
    f.replace_file();
    let updates = f.paths.state.join("updates");
    status(&mut f._dir, &f.paths.endpoint, |_| {
        fs::read_dir(&updates)
            .is_ok_and(|mut dirs| dirs.any(|d| d.unwrap().path().join("plan.json").is_file()))
    })
    .await;
    let job = fs::read_dir(updates)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let plan: Plan = serde_json::from_slice(&fs::read(job.join("plan.json")).unwrap()).unwrap();
    assert_eq!(plan.candidate.digest, f.candidate.digest);
    assert!(plan.scan.is_some());
    (gate, job)
}

#[tokio::test]
async fn a_late_registry_reply_cannot_reverse_a_move_seen_by_the_monitor() {
    let mut f = Fixture::linked(true).await;
    let config = fs::read(&f.paths.config).unwrap();
    let (gate, job) = waiting_resident_update(&mut f).await;
    let before = f.observed(2).await;
    let server = f.servers.remove(0);
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    if Path::new(&f.registration.endpoint).exists() {
        fs::remove_file(&f.registration.endpoint).unwrap();
    }
    // The server already reports a new directory. Both CLI reads still
    // see the old, enabled row and the old path remains executable.
    let moved = f._dir.path().join("moved");
    let row = serde_json::json!({"plugin_id":"herdr-idle-inhibitor", "enabled":true, "plugin_root":moved});
    f.servers.push(spawn_peer(
        &f.registration.endpoint,
        move || row.clone(),
        f.snapshots.clone(),
    ));
    wait_for_directory(&mut f, &moved).await;
    gate.unlock().unwrap();
    marker(&mut f._dir, &job.join("complete.json")).await;
    let after = f.observed(2).await;
    assert_eq!(
        after.status["monitor"]["instance_id"],
        before.status["monitor"]["instance_id"]
    );
    f.verify_owner(2, true, &config).await;
}

#[tokio::test]
async fn a_queued_linked_scan_cannot_activate_a_github_installation() {
    let mut f = Fixture::linked(true).await;
    let config = fs::read(&f.paths.config).unwrap();
    let (gate, job) = waiting_resident_update(&mut f).await;
    let initial = f.observed(2).await;
    // The server hasn't learned of the new GitHub source yet, but the
    // installer's registry now describes it at the very same path.
    f.publish_registry("managed");
    gate.unlock().unwrap();
    marker(&mut f._dir, &job.join("complete.json")).await;
    let after = f.observed(2).await;
    assert_eq!(
        after.status["monitor"]["instance_id"],
        initial.status["monitor"]["instance_id"]
    );
    f.verify_owner(2, true, &config).await;
}

#[tokio::test]
async fn a_retrying_linked_scan_cannot_starve_an_independent_publication() {
    use std::io::Write;
    let mut f = Fixture::linked(true).await;
    let config = fs::read(&f.paths.config).unwrap();
    let (gate, job) = waiting_resident_update(&mut f).await;
    let initial = f.observed(2).await;
    let peer = initial
        .details
        .unwrap()
        .runtime
        .unwrap()
        .registrations
        .into_iter()
        .find(|r| r.plugin_root != f.root)
        .unwrap();
    assert!(f.registration.root_key() < peer.root_key());
    let registry = format!("{}.plugins", f.registration.env["HERDR_CONFIG_PATH"]);
    private_json(
        Path::new(&registry),
        &serde_json::json!({"result":{"plugins":[]}}),
    );
    let source = cache::installed(&peer.plugin_root);
    fs::OpenOptions::new()
        .append(true)
        .open(&source)
        .unwrap()
        .write_all(b"peer")
        .unwrap();
    f.candidate = cache::stage(&source, &f.paths.state).unwrap();
    private_json(
        Path::new(&format!("{}.plugins", peer.env["HERDR_CONFIG_PATH"])),
        &serde_json::json!({"result":{"plugins":[{"plugin_id":"herdr-idle-inhibitor","enabled":true,"plugin_root":peer.plugin_root,"source":{"kind":"github","resolved_commit":"verified"}}]}}),
    );
    let reply = ipc::query(
        &f.paths.endpoint,
        Operation::DeferUpdate {
            plugin_root: peer.plugin_root,
            digest: f.candidate.digest.clone(),
        },
    )
    .await
    .unwrap();
    assert!(reply.error.is_none());
    gate.unlock().unwrap();
    marker(&mut f._dir, &job.join("complete.json")).await;
    status(&mut f._dir, &f.paths.endpoint, |s| {
        s["monitor"]["instance_id"] != initial.status["monitor"]["instance_id"]
    })
    .await;
    gate_released(&mut f._dir, &f.paths, Duration::from_secs(5)).await;
    assert_eq!(f.verify_owner(2, false, &config).await.source, source);
}

#[tokio::test]
async fn an_empty_registry_read_cannot_consume_a_linked_rebuild() {
    let mut f = Fixture::linked(true).await;
    let config = fs::read(&f.paths.config).unwrap();
    let (gate, _) = waiting_resident_update(&mut f).await;
    let previous = f._dir.children_mut()[0].id();
    let registry = format!("{}.plugins", f.registration.env["HERDR_CONFIG_PATH"]);
    let reads = format!("{registry}.reads");
    fs::write(&reads, b"").unwrap();
    private_json(
        Path::new(&registry),
        &serde_json::json!({"result":{"plugins":[]}}),
    );
    gate.unlock().unwrap();
    status(&mut f._dir, &f.paths.endpoint, |_| {
        fs::metadata(&reads).unwrap().len() > 0
    })
    .await;
    f.set_source(serde_json::Value::Null, true);
    status(&mut f._dir, &f.paths.endpoint, |s| {
        s["monitor"]["pid"] != previous
    })
    .await;
    gate_released(&mut f._dir, &f.paths, Duration::from_secs(5)).await;
    f.verify_owner(2, false, &config).await;
}

#[tokio::test]
async fn an_incompatible_linked_image_is_rejected_but_registry_errors_are_not() {
    let mut f = Fixture::linked(true).await;
    let config = fs::read(&f.paths.config).unwrap();
    let bad = f._dir.path().join("unsupported");
    fs::write(&bad, "#!/bin/sh\ncase \"$1\" in\n--version) echo 'herdr-idle-inhibitor 0.1.0';;\n_capabilities) echo '{\"update_protocol\":1}';;\n*) exit 77;;\nesac\n").unwrap();
    fs::set_permissions(&bad, fs::Permissions::from_mode(0o700)).unwrap();
    f.candidate = cache::stage(&bad, &f.paths.state).unwrap();
    let (gate, _) = waiting_resident_update(&mut f).await;
    let registry = format!("{}.plugins", f.registration.env["HERDR_CONFIG_PATH"]);
    fs::write(&registry, "invalid").unwrap();
    gate.unlock().unwrap();
    let failure = status(&mut f._dir, &f.paths.endpoint, |s| {
        s["diagnostics"]["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["code"] == "update_failed")
    })
    .await;
    assert!(
        failure
            .details
            .unwrap()
            .runtime
            .unwrap()
            .rejected_updates
            .is_empty()
    );
    f.set_source(serde_json::Value::Null, true);
    tokio::time::timeout(Duration::from_secs(9), async {
        loop {
            let reply = ipc::query(&f.paths.endpoint, Operation::GetStatus { details: true })
                .await
                .unwrap();
            if reply
                .details
                .unwrap()
                .runtime
                .unwrap()
                .rejected_updates
                .contains(&f.candidate.digest)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("incompatible bytes not rejected");
    f.verify_owner(2, true, &config).await;
}

fn stale_hook(f: &mut Fixture) -> (PathBuf, Registration) {
    let (stale, _) = f.extra("obsolete");
    let pending = f.paths.runtime.join("pending");
    fs::create_dir(&pending).unwrap();
    fs::set_permissions(&pending, fs::Permissions::from_mode(0o700)).unwrap();
    let record = pending.join(format!("{}.json", uuid::Uuid::new_v4()));
    private_json(&record, &stale);
    fs::remove_file(&stale.herdr_bin).unwrap();
    (record, stale)
}

#[tokio::test]
async fn a_displaced_resident_worker_cannot_reject_the_moved_image() {
    displaced_scan(false).await;
}

#[tokio::test]
async fn a_displaced_scan_cannot_reject_the_moved_image_for_a_queue_error() {
    displaced_scan(true).await;
}

async fn displaced_scan(queue_error: bool) {
    let mut f = Fixture::linked(true).await;
    let config = fs::read(&f.paths.config).unwrap();
    let (gate, job) = waiting_resident_update(&mut f).await;
    let stale = queue_error.then(|| stale_hook(&mut f));
    let published = f._dir.path().join("published");
    fs::rename(&f.root, &published).unwrap();
    f.root = published.clone();
    f.set_registry("moved", false);
    let notice = ipc::query(
        &f.paths.endpoint,
        Operation::DeferUpdate {
            plugin_root: published.clone(),
            digest: f.candidate.digest.clone(),
        },
    )
    .await
    .unwrap();
    assert!(notice.error.is_none());
    gate.unlock().unwrap();
    status(&mut f._dir, &f.paths.endpoint, |s| {
        job.join("complete.json").is_file()
            || s["diagnostics"]["issues"]
                .as_array()
                .unwrap()
                .iter()
                .any(|i| i["code"] == "update_failed")
    })
    .await;
    let info = f.observed(2).await.details.unwrap().runtime.unwrap();
    assert_eq!(
        info.deferred_updates.get(&published),
        Some(&f.candidate.digest)
    );
    assert!(
        !info.rejected_updates.contains(&f.candidate.digest),
        "failure probing the old path rejected the verified new checkout"
    );
    if let Some((record, registration)) = stale {
        assert!(
            fs::read_to_string(job.join("error.json"))
                .unwrap()
                .contains("Herdr binary")
        );
        assert_eq!(
            fs::read(&record).unwrap(),
            serde_json::to_vec(&registration).unwrap()
        );
        // Isolate the subsequent real activation from this injected fault.
        fs::remove_file(record).unwrap();
    } else {
        assert!(job.join("complete.json").is_file());
    }
    assert!(!job.join("ready.json").exists());
    let server = f.servers.remove(0);
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    if Path::new(&f.registration.endpoint).exists() {
        fs::remove_file(&f.registration.endpoint).unwrap();
    }
    f.set_registry("moved", true);
    let row = serde_json::json!({"plugin_id":"herdr-idle-inhibitor", "enabled":true,"plugin_root":published});
    f.servers.push(spawn_peer(
        &f.registration.endpoint,
        move || row.clone(),
        f.snapshots.clone(),
    ));
    // The monitor first has to learn the new directory on its ordinary
    // Herdr poll. A later file scan must see an enable check for that path,
    // not the old result. Observe both milestones independently.
    wait_for_directory(&mut f, &published).await;
    status(&mut f._dir, &f.paths.endpoint, |s| {
        s["monitor"]["instance_id"] != notice.status["monitor"]["instance_id"]
    })
    .await;
    gate_released(&mut f._dir, &f.paths, Duration::from_secs(5)).await;
    let owner = f.verify_owner(2, false, &config).await;
    assert_eq!(owner.source, cache::installed(&published));
}

async fn wait_for_directory(f: &mut Fixture, path: &Path) {
    let mut moved = f.registration.clone();
    moved.plugin_root = path.to_owned();
    tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            let reply = ipc::query(&f.paths.endpoint, Operation::GetStatus { details: true })
                .await
                .unwrap();
            if reply
                .details
                .unwrap()
                .runtime
                .unwrap()
                .registrations
                .contains(&moved)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("new installation path was never observed");
}

#[tokio::test]
async fn a_superseded_resident_ticket_cannot_reject_its_image_for_a_queue_error() {
    let mut f = Fixture::linked(true).await;
    let config = fs::read(&f.paths.config).unwrap();
    let (gate, job) = waiting_resident_update(&mut f).await;
    let (record, stale) = stale_hook(&mut f);
    let superseded = f.candidate.digest.clone();
    f.candidate = f.old.clone();
    f.publish_with_state("disabled", false);
    let notice = ipc::query(
        &f.paths.endpoint,
        Operation::DeferUpdate {
            plugin_root: f.root.clone(),
            digest: f.old.digest.clone(),
        },
    )
    .await
    .unwrap();
    assert!(notice.error.is_none());
    gate.unlock().unwrap();
    let after = status(&mut f._dir, &f.paths.endpoint, |s| {
        s["diagnostics"]["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue["code"] == "update_failed")
    })
    .await;
    assert!(!job.join("ready.json").exists());
    assert!(
        fs::read_to_string(job.join("error.json"))
            .unwrap()
            .contains("Herdr binary")
    );
    assert_eq!(
        fs::read(record).unwrap(),
        serde_json::to_vec(&stale).unwrap()
    );
    assert!(
        !after
            .details
            .unwrap()
            .runtime
            .unwrap()
            .rejected_updates
            .contains(&superseded)
    );
    f.verify_owner(2, true, &config).await;
}

#[tokio::test]
async fn a_new_disabled_publication_supersedes_an_ordinary_worker_waiting_for_the_gate() {
    use std::io::Write;
    let mut f = Fixture::launch(0, true, false).await;
    let config = fs::read(&f.paths.config).unwrap();
    let (other, _) = f.independent();
    let reply = ipc::query(
        &f.paths.endpoint,
        Operation::RegisterAndRefresh {
            registration: other.clone(),
        },
    )
    .await
    .unwrap();
    assert!(reply.error.is_none());
    let before = f.observed(2).await;
    let info = before.details.unwrap().runtime.unwrap();
    assert!(info.deferred_updates.is_empty());
    let mut pending = f.plan(5000);
    pending.publication.expected_commit = None;
    pending.scan = Some(update::Scan {
        instance_id: before.status["monitor"]["instance_id"]
            .as_str()
            .unwrap()
            .into(),
        deferred: None,
    });
    // The ordinary scan selected X. An installer holds the gate and
    // publishes Y to the same directory before the X worker can proceed.
    let install = f.prepare(None).await;
    let source = cache::installed(&f.root);
    fs::OpenOptions::new()
        .append(true)
        .open(&source)
        .unwrap()
        .write_all(b"X")
        .unwrap();
    pending.candidate = cache::stage(&source, &f.paths.state).unwrap();
    pending.publication.digest = pending.candidate.digest.clone();
    let late = f.worker(&pending);
    f.publish_with_state("new-commit", false);
    assert!(f.wait_for_exit(1).await.success());
    assert!(install.join("complete.json").exists());
    f.finished(true).await;
    assert!(late.join("complete.json").exists());
    assert!(!late.join("ready.json").exists());
    assert!(!f.paths.runtime.join("update-error.json").exists());
    let owner = f.verify_owner(2, true, &config).await;
    assert_eq!(
        owner.deferred_updates.get(&f.root),
        Some(&f.candidate.digest)
    );
    assert!(owner.registrations.contains(&other));
    assert!(owner.rejected_updates.is_empty());
}

#[tokio::test]
async fn a_resident_scan_that_loses_enable_before_the_final_check_can_try_again() {
    let mut f = Fixture::linked(false).await;
    let config = fs::read(&f.paths.config).unwrap();
    let (other, calls) = f.independent();
    let reply = ipc::query(
        &f.paths.endpoint,
        Operation::RegisterAndRefresh {
            registration: other,
        },
    )
    .await
    .unwrap();
    assert!(reply.error.is_none());
    let before = f.observed(2).await;
    // The resident scan still has positive evidence. Only the real worker's
    // final registry check sees the concurrent disable. No second file write.
    f.replace_file();
    f.set_source(serde_json::Value::Null, false);
    f.enabled.store(true, Ordering::SeqCst);
    let updates = f.paths.state.join("updates");
    status(&mut f._dir, &f.paths.endpoint, |_| {
        fs::read_dir(&updates)
            .is_ok_and(|mut dirs| dirs.any(|d| d.unwrap().path().join("complete.json").is_file()))
    })
    .await;
    let after = status(&mut f._dir, &f.paths.endpoint, |_| true).await;
    assert_eq!(
        after.status["monitor"]["instance_id"],
        before.status["monitor"]["instance_id"]
    );
    let runtime = after.details.unwrap().runtime.unwrap();
    assert_eq!(runtime.digest, f.old.digest);
    assert!(!runtime.rejected_updates.contains(&f.candidate.digest));
    assert!(
        runtime.deferred_updates.is_empty(),
        "a local scan claimed to confirm an installation"
    );
    f.set_source(serde_json::Value::Null, true);
    status(&mut f._dir, &f.paths.endpoint, |v| {
        v["monitor"]["instance_id"] != before.status["monitor"]["instance_id"]
    })
    .await;
    gate_released(&mut f._dir, &f.paths, Duration::from_secs(5)).await;
    f.verify_owner(2, false, &config).await;
    assert!(calls.load(Ordering::SeqCst) > 0);
}

#[tokio::test]
async fn a_busy_queue_writer_cannot_delay_restoration_for_an_enabled_peer() {
    let mut f = Fixture::launch_from(0, false, false, true).await;
    let config = fs::read(&f.paths.config).unwrap();
    let (other, _) = f.independent();
    let registered = ipc::query(
        &f.paths.endpoint,
        Operation::RegisterAndRefresh {
            registration: other,
        },
    )
    .await
    .unwrap();
    assert!(registered.error.is_none());
    f.observed(2).await;
    let directory = f.prepare(None).await;
    assert!(f.monitor_exit().await.success());
    assert!(
        update::queue_if_pending(&f.paths, &f.registration)
            .await
            .unwrap()
    );
    let writer = f.hold_queue().await;
    f.publish_with_state("new-commit", false);
    let restored = f.observed(2).await;
    assert_eq!(
        restored.details.unwrap().runtime.unwrap().digest,
        f.old.digest
    );
    assert!(!directory.join("complete.json").exists());
    // The first restored process exits while the worker waits. The owner
    // that survives the drain must receive the publication, not that process.
    ipc::query(&f.paths.endpoint, Operation::PrepareUpgrade)
        .await
        .unwrap();
    owner_stopped(&mut f._dir, &f.paths.endpoint, Duration::from_secs(5)).await;
    writer.unlock().unwrap();
    f.finished(true).await;
    assert!(directory.join("complete.json").exists());
    let owner = f.observed(2).await;
    assert_ne!(
        owner.status["monitor"]["instance_id"],
        restored.status["monitor"]["instance_id"]
    );
    assert_eq!(owner.details.unwrap().runtime.unwrap().digest, f.old.digest);
    f.set_registry("new-commit", true);
    status(&mut f._dir, &f.paths.endpoint, |v| {
        v["monitor"]["instance_id"] != owner.status["monitor"]["instance_id"]
    })
    .await;
    gate_released(&mut f._dir, &f.paths, Duration::from_secs(5)).await;
    f.verify_owner(2, false, &config).await;
}

#[tokio::test]
async fn silent_addresses_cannot_hide_a_responsive_enabled_peer_during_retirement() {
    let mut f = Fixture::launch(0, false, false).await;
    let config = fs::read(&f.paths.config).unwrap();
    let (other, _) = f.independent();
    let mut listeners = vec![];
    for i in 0..16 {
        let mut silent = other.clone();
        silent.endpoint = f
            ._dir
            .path()
            .join(format!("a-{i}.sock"))
            .to_string_lossy()
            .into_owned();
        listeners.push(peer::listen(&silent.endpoint));
        let reply = ipc::query(
            &f.paths.endpoint,
            Operation::RegisterAndRefresh {
                registration: silent,
            },
        )
        .await
        .unwrap();
        assert!(reply.error.is_none());
    }
    let reply = ipc::query(
        &f.paths.endpoint,
        Operation::RegisterAndRefresh {
            registration: other.clone(),
        },
    )
    .await
    .unwrap();
    assert!(reply.error.is_none());
    let before = f.observed(2).await;
    let info = before.details.unwrap().runtime.unwrap();
    assert_eq!(info.registrations.len(), 18);
    let directory = f.prepare(None).await;
    assert!(f.monitor_exit().await.success());
    f.finish_disabled(&directory).await;
    assert!(Owner::claim(f.paths.clone()).unwrap().is_none());
    drop(listeners);
    let info = f.verify_owner(2, true, &config).await;
    assert!(info.registrations.contains(&other));
}

#[tokio::test]
async fn disabled_first_install_never_starts_a_monitor() {
    let mut f = Fixture::new().await;
    f.stop_before_install().await;
    let directory = f.prepare(None).await;
    f.finish_disabled(&directory).await;
    assert!(!directory.join("resume.json").exists());
    assert!(Owner::claim(f.paths.clone()).unwrap().is_some());
}

#[tokio::test]
async fn a_second_disabled_peer_does_not_require_restoring_a_retired_owner() {
    disabled_configuration_with_stale_sibling(false).await;
}

#[tokio::test]
async fn a_queued_sibling_cannot_override_the_configurations_disabled_reply() {
    disabled_configuration_with_stale_sibling(true).await;
}

async fn disabled_configuration_with_stale_sibling(queued: bool) {
    let mut f = Fixture::launch(0, false, false).await;
    let mut other = f.registration.clone();
    other.plugin_root = f._dir.path().join("other-install");
    other.env.insert(
        "HERDR_CONFIG_PATH".into(),
        f._dir.path().join("disabled.json").display().to_string(),
    );
    private_json(
        &PathBuf::from(&other.env["HERDR_CONFIG_PATH"]),
        &serde_json::json!({"sessions":[]}),
    );
    other.endpoint = f._dir.path().join("z-disabled.sock").display().to_string();
    let plugin = serde_json::json!({"plugin_id":"herdr-idle-inhibitor","enabled":false,"plugin_root":other.plugin_root});
    f.servers.push(spawn_peer(
        &other.endpoint,
        move || plugin.clone(),
        Arc::default(),
    ));
    // Both sockets serve the same configuration. A valid negative from
    // its first peer ends the check, even if a stale sibling sorts earlier.
    let mut sibling = other.clone();
    sibling.endpoint = f._dir.path().join("stale.sock").display().to_string();
    let stale = serde_json::json!({"plugin_id":"herdr-idle-inhibitor","enabled":true,"plugin_root":other.plugin_root});
    f.servers.push(spawn_peer(
        &sibling.endpoint,
        move || stale.clone(),
        Arc::default(),
    ));
    for registration in [other, sibling.clone()] {
        let reply = ipc::query(
            &f.paths.endpoint,
            Operation::RegisterAndRefresh { registration },
        )
        .await
        .unwrap();
        assert!(reply.error.is_none());
    }
    f.observed(3).await;
    let directory = f.prepare(None).await;
    assert!(f.monitor_exit().await.success());
    if queued {
        assert!(update::queue_if_pending(&f.paths, &sibling).await.unwrap());
    }
    f.finish_disabled(&directory).await;
    assert!(!directory.join("resume.json").exists());
    assert!(Owner::claim(f.paths.clone()).unwrap().is_some());
    if queued {
        assert_eq!(
            fs::read_dir(f.paths.runtime.join("pending"))
                .unwrap()
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn a_new_configuration_keeps_its_first_responder_across_temporary_and_disk_requests() {
    let mut f = Fixture::launch(0, false, false).await;
    let (stale, _) = f.independent();
    let mut first = stale.clone();
    first.endpoint = f
        ._dir
        .path()
        .join("new-disabled.sock")
        .display()
        .to_string();
    let disabled = serde_json::json!({"plugin_id":"herdr-idle-inhibitor","enabled":false,"plugin_root":first.plugin_root});
    f.servers.push(spawn_peer(
        &first.endpoint,
        move || disabled.clone(),
        Arc::default(),
    ));
    let directory = f.prepare(None).await;
    assert!(f.monitor_exit().await.success());
    // A temporary request is processed before the disk batch. The order
    // of the files themselves is not evidence of the order of arrival.
    let reply = ipc::query(
        &f.paths.endpoint,
        Operation::RegisterAndRefresh {
            registration: first.clone(),
        },
    )
    .await;
    assert!(matches!(reply, Err(e) if e.exit == 3));
    assert!(update::queue_if_pending(&f.paths, &stale).await.unwrap());
    f.finish_disabled(&directory).await;
    assert!(!directory.join("resume.json").exists());
    assert!(Owner::claim(f.paths.clone()).unwrap().is_some());
    let pending: Vec<Registration> = fs::read_dir(f.paths.runtime.join("pending"))
        .unwrap()
        .map(|entry| serde_json::from_slice(&fs::read(entry.unwrap().path()).unwrap()).unwrap())
        .collect();
    assert_eq!(pending.len(), 2);
    assert!(pending.contains(&first) && pending.contains(&stale));
}

#[tokio::test]
async fn another_configuration_can_relink_away_from_the_disabled_directory() {
    let mut f = Fixture::launch(0, false, false).await;
    let config = fs::read(&f.paths.config).unwrap();
    let (mut other, calls) = f.extra("previously-shared");
    let accepted = ipc::query(
        &f.paths.endpoint,
        Operation::RegisterAndRefresh {
            registration: other.clone(),
        },
    )
    .await
    .unwrap();
    assert!(accepted.error.is_none());
    f.observed(2).await;
    let directory = f.prepare(None).await;
    assert!(f.monitor_exit().await.success());
    let server = f.servers.pop().unwrap();
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    if Path::new(&other.endpoint).exists() {
        fs::remove_file(&other.endpoint).unwrap();
    }
    other.plugin_root = f._dir.path().join("new-location");
    let executable = cache::installed(&other.plugin_root);
    fs::create_dir_all(executable.parent().unwrap()).unwrap();
    fs::copy(&f.old.path, executable).unwrap();
    let plugin = serde_json::json!({"plugin_id":"herdr-idle-inhibitor","enabled":true,"plugin_root":other.plugin_root});
    f.servers.push(spawn_peer(
        &other.endpoint,
        move || plugin.clone(),
        calls.clone(),
    ));
    let baseline = calls.load(Ordering::SeqCst);
    f.finish_disabled(&directory).await;
    assert!(
        Owner::claim(f.paths.clone()).unwrap().is_none(),
        "no owner for the relinked installation"
    );
    status(&mut f._dir, &f.paths.endpoint, |s| {
        s["observation"]["complete"] == true
    })
    .await;
    let runtime = f.verify_owner(2, true, &config).await;
    assert!(runtime.registrations.contains(&other));
    assert!(calls.load(Ordering::SeqCst) > baseline);
}

#[tokio::test]
async fn disabled_retired_owner_does_not_launch_for_its_own_queued_hook() {
    let mut f = Fixture::launch(0, false, false).await;
    let directory = f.prepare(None).await;
    assert!(f.monitor_exit().await.success());
    assert!(
        update::queue_if_pending(&f.paths, &f.registration)
            .await
            .unwrap()
    );
    f.finish_disabled(&directory).await;
    assert!(!directory.join("resume.json").exists());
    assert!(Owner::claim(f.paths.clone()).unwrap().is_some());
    assert_eq!(
        fs::read_dir(f.paths.runtime.join("pending"))
            .unwrap()
            .count(),
        1
    );
}

#[tokio::test]
async fn queued_peer_restores_the_previous_session_after_checkout_retirement() {
    let mut f = Fixture::launch(0, false, false).await;
    let config = fs::read(&f.paths.config).unwrap();
    let (other, calls) = f.independent();
    let directory = f.prepare(None).await;
    assert!(f.monitor_exit().await.success());
    assert!(update::queue_if_pending(&f.paths, &other).await.unwrap());
    f.finish_disabled(&directory).await;
    let info = f.verify_owner(2, true, &config).await;
    assert!(info.registrations.contains(&other));
    assert_eq!(info.source, cache::installed(&f.root));
    assert!(calls.load(Ordering::SeqCst) > 0);
}

#[tokio::test]
async fn disabled_request_cannot_block_an_independent_queued_installation() {
    let mut f = Fixture::new().await;
    let config = fs::read(&f.paths.config).unwrap();
    f.stop_before_install().await;
    let (other, calls) = f.independent();
    let directory = f.prepare(None).await;
    let mut foreign = f.registration.clone();
    foreign.bus = Some("unix:path=/different-session".into());
    for r in [&foreign, &other] {
        assert!(update::queue_if_pending(&f.paths, r).await.unwrap());
    }
    f.finish_disabled(&directory).await;
    let after = status(&mut f._dir, &f.paths.endpoint, |_| {
        calls.load(Ordering::SeqCst) > 0
    })
    .await;
    let info = after.details.unwrap().runtime.unwrap();
    assert_eq!(info.digest, f.old.digest);
    assert_eq!(info.source, cache::installed(&other.plugin_root));
    assert!(info.registrations.contains(&other));
    assert_eq!(fs::read(&f.paths.config).unwrap(), config);
    assert_eq!(
        fs::read_dir(f.paths.runtime.join("pending"))
            .unwrap()
            .count(),
        1
    );
    for entry in fs::read_dir(f.paths.runtime.join("pending")).unwrap() {
        let bytes = fs::read(entry.unwrap().path()).unwrap();
        assert_eq!(
            serde_json::from_slice::<Registration>(&bytes).unwrap(),
            foreign
        );
    }
    // A later ordinary hook also drains the queue. The still-disabled
    // foreign request cannot poison the desktop of the healthy owner.
    let replay = update::replay_pending(&f.paths).await;
    let after = f.observed(1).await;
    assert_ne!(
        after.status["inhibition"]["last_error"]["code"],
        "desktop_context_conflict"
    );
    replay.unwrap();
    assert_eq!(
        fs::read_dir(f.paths.runtime.join("pending"))
            .unwrap()
            .count(),
        1
    );
    // A subsequent worker draining the same disk queue for a different,
    // enabled installation must also keep the foreign record inactive.
    let mut plan = f.plan(5000);
    plan.base = other.clone();
    plan.publication.plugin_root = other.plugin_root.clone();
    plan.publication.executable = cache::installed(&other.plugin_root);
    plan.publication.digest = f.old.digest.clone();
    plan.candidate = f.old.clone();
    let registry = PathBuf::from(format!("{}.plugins", other.env["HERDR_CONFIG_PATH"]));
    private_json(
        &registry,
        &serde_json::json!({"result":{"plugins":[{
            "plugin_id":"herdr-idle-inhibitor", "enabled":true, "plugin_root":other.plugin_root,
            "source":{"resolved_commit":"new-commit"}
        }]}}),
    );
    let again = f.worker(&plan);
    marker(&mut f._dir, &again.join("ready.json")).await;
    gate_released(&mut f._dir, &f.paths, Duration::from_secs(5)).await;
    let owner = f.observed(1).await;
    assert_ne!(
        owner.status["inhibition"]["last_error"]["code"],
        "desktop_context_conflict"
    );
    f.finished(true).await;
    assert_eq!(
        fs::read_dir(f.paths.runtime.join("pending"))
            .unwrap()
            .count(),
        1
    );
    // An actual registration from another desktop is still rejected and
    // must retain the existing single-desktop diagnostic.
    let direct = ipc::query(
        &f.paths.endpoint,
        Operation::RegisterAndRefresh {
            registration: foreign,
        },
    )
    .await
    .unwrap();
    assert!(direct.error.is_some());
    assert_eq!(
        direct.status["inhibition"]["last_error"]["code"],
        "desktop_context_conflict"
    );
}

#[tokio::test]
async fn an_independent_hook_received_during_publication_survives_queue_lock_failure() {
    let mut f = Fixture::new().await;
    f.stop_before_install().await;
    let (other, calls) = f.independent();
    let directory = f.prepare(None).await;
    let _ = ipc::query(
        &f.paths.endpoint,
        Operation::RegisterAndRefresh {
            registration: other.clone(),
        },
    )
    .await;
    fs::create_dir(f.paths.runtime.join("queue.lock")).unwrap();
    f.publish_with_state("new-commit", false);
    f.finished(false).await;
    assert!(directory.join("error.json").exists());
    let after = status(&mut f._dir, &f.paths.endpoint, |_| {
        calls.load(Ordering::SeqCst) > 0
    })
    .await;
    let info = after.details.unwrap().runtime.unwrap();
    assert_eq!(info.digest, f.old.digest);
    assert_eq!(info.registrations, vec![other]);
    f.stop_before_install().await;
}

#[tokio::test]
async fn disabled_first_install_uses_the_queued_enabled_installations_own_code() {
    let mut f = Fixture::new().await;
    let config = fs::read(&f.paths.config).unwrap();
    f.stop_before_install().await;
    let (other, calls) = f.independent();
    let directory = f.prepare(None).await;
    assert!(update::queue_if_pending(&f.paths, &other).await.unwrap());
    f.finish_disabled(&directory).await;
    let info = f.verify_owner(1, true, &config).await;
    assert_eq!(info.source, cache::installed(&other.plugin_root));
    assert_eq!(info.registrations, [other]);
    assert!(calls.load(Ordering::SeqCst) > 0);
    assert_eq!(
        fs::read_dir(f.paths.runtime.join("pending"))
            .unwrap()
            .count(),
        0
    );
}

#[tokio::test]
async fn an_installation_can_register_after_its_disabled_publication() {
    let mut f = Fixture::new().await;
    let config = fs::read(&f.paths.config).unwrap();
    f.stop_before_install().await;
    let (other, _) = f.independent();
    let directory = f.prepare(None).await;
    assert!(update::queue_if_pending(&f.paths, &other).await.unwrap());
    f.finish_disabled(&directory).await;
    let before = f.observed(1).await;
    let runtime = before.details.unwrap().runtime.unwrap();
    assert_eq!(runtime.digest, f.old.digest);
    assert_eq!(runtime.registrations, [other]);
    f.set_registry("new-commit", true);
    let reply = ipc::query(
        &f.paths.endpoint,
        Operation::RegisterAndRefresh {
            registration: f.registration.clone(),
        },
    )
    .await
    .unwrap();
    assert!(reply.error.is_none());
    status(&mut f._dir, &f.paths.endpoint, |v| {
        v["monitor"]["instance_id"] != before.status["monitor"]["instance_id"]
    })
    .await;
    gate_released(&mut f._dir, &f.paths, Duration::from_secs(5)).await;
    f.verify_owner(2, false, &config).await;
}

#[tokio::test]
async fn a_different_discovery_environment_cannot_launch_the_disabled_directory() {
    let mut f = Fixture::new().await;
    f.stop_before_install().await;
    let directory = f.prepare(None).await;
    let mut alias = f.registration.clone();
    alias
        .env
        .insert("XDG_STATE_HOME".into(), "/other-state".into());
    assert!(update::queue_if_pending(&f.paths, &alias).await.unwrap());
    // The server's last view of the same directory disagrees with the
    // authoritative disabled publication in the installer registry.
    f.publish_with_state("new-commit", false);
    f.enabled.store(true, Ordering::SeqCst);
    f.finished(true).await;
    assert!(!directory.join("resume.json").exists());
    assert!(Owner::claim(f.paths.clone()).unwrap().is_some());
    assert_eq!(
        fs::read_dir(f.paths.runtime.join("pending"))
            .unwrap()
            .count(),
        1
    );
}

#[tokio::test]
async fn restart_during_admission_retains_the_first_acknowledged_peer() {
    let mut f = Fixture::new().await;
    let config = fs::read(&f.paths.config).unwrap();
    let root = f._dir.path().join("other-install");
    let peers = ["left", "right"].map(|name| f.extra_registration(name, root.clone()));
    let listeners = peers.each_ref().map(|r| peer::listen(&r.endpoint));
    f.prepare(None).await;
    for r in &peers {
        assert!(update::queue_if_pending(&f.paths, r).await.unwrap());
    }
    f.publish_with_state("new-commit", false);
    // The queue has no defined order. Hold whichever eligibility query
    // comes second, after the original owner has accepted the first.
    let counters = peers.each_ref().map(|_| Arc::new(AtomicUsize::new(0)));
    let mut listeners = listeners.map(Some);
    let mut first = None;
    for _ in 0..2 {
        let (i, mut client) = tokio::time::timeout(Duration::from_secs(5), async {
            let accept = async |i: usize| match &listeners[i] {
                Some(listener) => (i, listener.accept().await.unwrap()),
                None => std::future::pending().await,
            };
            tokio::select! { a = accept(0) => a, b = accept(1) => b }
        })
        .await
        .unwrap();
        let request: serde_json::Value = peer::read(&mut client).await.unwrap();
        assert_eq!(request["method"], "plugin.list");
        drop(listeners[i].take());
        let row = serde_json::json!({"plugin_id":"herdr-idle-inhibitor", "enabled":true, "plugin_root":root});
        let response =
            serde_json::json!({"id":request["id"],"result":{"type":"plugin_list","plugins":[row]}});
        f.servers.push(spawn_peer(
            &peers[i].endpoint,
            move || row.clone(),
            counters[i].clone(),
        ));
        if let Some(registration) = first.replace(peers[i].clone()) {
            let reply = ipc::query(
                &f.paths.endpoint,
                Operation::RegisterAndRefresh { registration },
            )
            .await
            .unwrap();
            assert!(reply.error.is_none() && !reply.registration_added);
            f.stop_before_install().await;
            for counter in &counters {
                counter.store(0, Ordering::SeqCst);
            }
        }
        client
            .write_all(format!("{response}\n").as_bytes())
            .await
            .unwrap();
    }
    f.finished(true).await;
    let reply = status(&mut f._dir, &f.paths.endpoint, |_| true).await;
    let info = reply.details.unwrap().runtime.unwrap();
    assert_eq!(
        fs::read_dir(f.paths.runtime.join("pending"))
            .unwrap()
            .count(),
        0
    );
    for registration in peers {
        assert!(
            info.registrations.contains(&registration),
            "missing {}",
            registration.endpoint
        );
    }
    f.verify_owner(3, true, &config).await;
    assert!(
        counters
            .iter()
            .all(|calls| calls.load(Ordering::SeqCst) > 0)
    );
}

#[tokio::test]
async fn a_cached_owner_can_exit_during_the_queued_installation_check() {
    exit_during_admission(true, false).await;
}

#[tokio::test]
async fn publication_needs_no_recipient_if_the_last_owner_and_demand_are_gone() {
    exit_during_admission(false, false).await;
}

#[tokio::test]
async fn restart_during_admission_keeps_the_resume_acknowledged_after_preparation() {
    exit_during_admission(true, true).await;
}

async fn exit_during_admission(enabled: bool, resume: bool) {
    // An unsupported test profile keeps Resume away from real desktop services.
    let mut f = Fixture::on_desktop(
        0,
        true,
        !resume,
        false,
        "fixture-only".into(),
        Some("old-commit"),
    )
    .await;
    let (mut queued, calls) = f.independent();
    // Discovery still returns the normal peer. Hold only the worker's
    // admission query so the old owner's exit is deterministic.
    queued.endpoint = f._dir.path().join("admission.sock").display().to_string();
    let listener = peer::listen(&queued.endpoint);
    let directory = f.prepare(None).await;
    if resume {
        let before = f.observed(1).await;
        assert_eq!(
            before.details.unwrap().runtime.unwrap().effective_pause,
            Some(true)
        );
        let reply = ipc::query(&f.paths.endpoint, Operation::SetPaused { paused: false })
            .await
            .unwrap();
        assert!(reply.error.is_none());
        assert_eq!(reply.status["control"]["paused"], false);
        assert_eq!(reply.status["control"]["pause_persisted"], true);
    }
    let config = fs::read(&f.paths.config).unwrap();
    assert!(update::queue_if_pending(&f.paths, &queued).await.unwrap());
    f.publish_with_state("new-commit", false);
    let (mut client, request) = tokio::time::timeout(Duration::from_secs(5), async {
        let mut client = listener.accept().await.unwrap();
        let request: serde_json::Value = peer::read(&mut client).await.unwrap();
        (client, request)
    })
    .await
    .unwrap();
    assert_eq!(request["method"], "plugin.list");
    f.stop_before_install().await;
    let response = serde_json::json!({"id":request["id"],"result":{"type":"plugin_list","plugins":[{
        "plugin_id":"herdr-idle-inhibitor","enabled":enabled,"plugin_root":queued.plugin_root
    }]}});
    client
        .write_all(format!("{response}\n").as_bytes())
        .await
        .unwrap();
    drop(listener);
    f.finished(true).await;
    assert!(directory.join("complete.json").exists());
    if !enabled {
        assert!(!directory.join("resume.json").exists());
        assert!(Owner::claim(f.paths.clone()).unwrap().is_some());
        assert_eq!(
            fs::read_dir(f.paths.runtime.join("pending"))
                .unwrap()
                .count(),
            1
        );
        return;
    }
    let info = if resume {
        let after = f.observed(2).await;
        let info = after.details.unwrap().runtime.unwrap();
        assert_eq!(after.status["control"]["paused"], false);
        assert_eq!(info.effective_pause, None);
        assert_eq!(info.digest, f.old.digest);
        assert_eq!(fs::read(&f.paths.config).unwrap(), config);
        ipc::query(&f.paths.endpoint, Operation::PrepareUpgrade)
            .await
            .unwrap();
        owner_stopped(&mut f._dir, &f.paths.endpoint, Duration::from_secs(5)).await;
        info
    } else {
        f.verify_owner(2, true, &config).await
    };
    assert!(info.registrations.contains(&queued));
    assert!(calls.load(Ordering::SeqCst) > 0);
    assert_eq!(
        fs::read_dir(f.paths.runtime.join("pending"))
            .unwrap()
            .count(),
        0
    );
}

#[tokio::test]
async fn snapshot_only_peers_cannot_hide_the_enabled_installation_during_restoration() {
    restore_past_stalled_peers(true).await;
}

#[tokio::test]
async fn restoration_reaches_an_enabled_peer_not_yet_checked_by_the_old_owner() {
    restore_past_stalled_peers(false).await;
}

async fn restore_past_stalled_peers(known: bool) {
    let mut f = Fixture::launch(0, false, false).await;
    let config = fs::read(&f.paths.config).unwrap();
    let (other, _) = f.independent();
    let register = async |r| {
        let reply = ipc::query(
            &f.paths.endpoint,
            Operation::RegisterAndRefresh { registration: r },
        )
        .await
        .unwrap();
        assert!(reply.error.is_none());
    };
    if known {
        register(other.clone()).await;
        status(&mut f._dir, &f.paths.endpoint, |v| {
            v["observation"]["servers_current"] == 2 && v["observation"]["complete"] == true
        })
        .await;
    }
    for n in 0..24 {
        let mut r = other.clone();
        r.endpoint = f
            ._dir
            .path()
            .join(format!("a{n}.sock"))
            .display()
            .to_string();
        let listener = peer::listen(&r.endpoint);
        f.servers.push(tokio::spawn(async move {
            while let Ok(mut client) = listener.accept().await {
                tokio::spawn(async move {
                    let Some(request) = peer::read::<serde_json::Value>(&mut client).await else {
                        return;
                    };
                    if request["method"] == "plugin.list" {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    } else if request["method"] == "agent.list" {
                        let mut row: serde_json::Value = serde_json::from_str(include_str!(
                            "../fixtures/herdr-0.9.3/agent-list.json"
                        ))
                        .unwrap();
                        row["id"] = request["id"].clone();
                        let _ = client.write_all(format!("{row}\n").as_bytes()).await;
                    }
                });
            }
        }));
        register(r).await;
    }
    if !known {
        // No preferred socket yet. The update must reach the responder at
        // the end of the list and the resumed owner must verify it again.
        register(other.clone()).await;
    }
    f.observed(26).await;
    let directory = f.prepare(None).await;
    assert!(f.monitor_exit().await.success());
    f.finish_disabled(&directory).await;
    assert!(
        Owner::claim(f.paths.clone()).unwrap().is_none(),
        "enabled installation was never reached"
    );
    status(&mut f._dir, &f.paths.endpoint, |v| {
        v["observation"]["complete"] == true
    })
    .await;
    let info = f.verify_owner(26, true, &config).await;
    assert!(info.registrations.contains(&other));
}
