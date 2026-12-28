use super::*;

fn apply(c: &mut Controller, now: u64, operation: Operation) -> Reply {
    let (reply, mut rx) = tokio::sync::oneshot::channel();
    let (native, _commands) = mpsc::channel(8);
    c.control(
        Incoming {
            request: ipc::Request {
                protocol_version: 1,
                request_id: "registration".into(),
                operation,
            },
            reply,
        },
        now,
        &native,
    );
    rx.try_recv().unwrap().reply
}

#[test]
fn retiring_a_rejected_startup_checks_the_instance_and_live_membership_together() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let instance_id = c.instance.clone();
    let retire = |instance_id| Operation::RetireIfEmpty {
        instance_id,
        unsaved_pause: None,
    };
    assert!(apply(&mut c, 1, retire("another".into())).error.is_some());
    assert!(c.upgrade_write.is_none());

    // A Pause not known to the worker must survive even a lost exit reply.
    c.config.inherit_pause(true);
    assert!(
        apply(&mut c, 1, retire(instance_id.clone()))
            .error
            .is_some()
    );
    assert!(c.upgrade_write.is_none());
    c.config.inherit_pause(false);

    // Another server won admission between the rejection and cleanup.
    let live = registration(dir.path(), "live.sock");
    c.register(live.clone(), 2).unwrap();
    let stop = Operation::RetireIfEmpty {
        instance_id,
        unsaved_pause: c.config.unsaved_pause(),
    };
    assert!(apply(&mut c, 3, stop).error.is_some());
    assert!(c.upgrade_write.is_none());
    assert_eq!(c.runtime_info().registrations, [live]);
}

fn checked(key: &str, eligibility: Result<bool, protocol::Failure>) -> ResultEvent {
    ResultEvent::Root {
        key: key.into(),
        generation: 0,
        discovery: Ok(vec![]),
        source_change: None,
        eligibility: eligibility.map_err(|e| (e, PeerCursor::default(), vec![])),
    }
}

pub(super) async fn scan_update(c: &mut Controller, now: u64) -> ResultEvent {
    let (tx, mut rx) = mpsc::channel(4);
    c.update_due = now;
    c.check_update(now, &tx);
    tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .unwrap()
        .unwrap()
}

#[test]
fn withdrawing_a_scan_after_approval_keeps_the_owner_alive() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let registration = registration(dir.path(), "peer.sock");
    let key = registration.root_key();
    c.register(registration, 0).unwrap();
    c.result(checked(&key, Ok(true)), 1);
    let instance_id = c.instance.clone();
    let scan = || Operation::ScanChecked {
        instance_id: instance_id.clone(),
        root_key: key.clone(),
        plugin_root: dir.path().into(),
        digest: "a".repeat(64),
        deferred: None,
    };
    let approved = apply(&mut c, 2, scan());
    assert_eq!(approved.update, Some(UpdateDecision::Replace));
    c.result(checked(&key, Ok(false)), 3);
    let transfer = apply(
        &mut c,
        4,
        Operation::TakeHandoff {
            instance_id: instance_id.clone(),
            publication_id: Some(approved.request_id),
        },
    );
    assert!(transfer.error.is_some());
    assert!(c.upgrade_write.is_none());
    assert_eq!(apply(&mut c, 5, scan()).update, Some(UpdateDecision::Keep));
}

#[tokio::test]
async fn same_image_recovery_keeps_deferred_files_until_a_scan_reads_them() {
    use crate::runtime::cache;
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let r = registration(dir.path(), "registered.sock");
    let key = r.root_key();
    let image = cache::installed(dir.path());
    std::fs::create_dir_all(image.parent().unwrap()).unwrap();
    std::fs::write(&image, b"approved").unwrap();
    let digest = cache::fingerprint(&image).unwrap();
    std::fs::remove_file(&image).unwrap();
    c.defer_update(r.plugin_root.clone(), digest.clone(), 1)
        .unwrap();
    c.register(r, 2).unwrap();
    c.result(checked(&key, Ok(true)), 3);
    let missing = scan_update(&mut c, 4).await;
    assert!(matches!(
        &missing,
        ResultEvent::Update {
            candidate: None,
            ..
        }
    ));
    // Capture while the controller is waiting for the scan result, and
    // again after it has learned that the file was temporarily absent.
    let outstanding = Handoff::captured(c.runtime_info());
    c.result(missing, 5);
    let waiting = Handoff::captured(c.runtime_info());
    assert_eq!(waiting.deferred_updates.get(dir.path()), Some(&digest));
    std::fs::write(&image, b"approved").unwrap();
    for state in [outstanding, waiting] {
        let mut resumed = Controller::new(state).unwrap();
        let early = scan_update(&mut resumed, 6).await;
        assert!(matches!(
            &early,
            ResultEvent::Update {
                candidate: None,
                ..
            }
        ));
        resumed.result(early, 7);
        assert_eq!(
            resumed.source_tracker.as_ref().unwrap().fingerprints_read(),
            0
        );
        resumed.result(checked(&key, Ok(true)), 8);
        let ResultEvent::Update { candidate, .. } = scan_update(&mut resumed, 9).await else {
            unreachable!()
        };
        let selected = candidate.expect("lost pending switch during handoff");
        assert_eq!(selected.image.digest, digest);
    }
}

#[tokio::test]
async fn failed_staging_cannot_turn_a_verified_publication_into_an_unrestricted_retry() {
    use crate::runtime::cache;
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let r = registration(dir.path(), "deferred.sock");
    let image = cache::installed(dir.path());
    std::fs::create_dir_all(image.parent().unwrap()).unwrap();
    std::fs::write(&image, b"approved").unwrap();
    let digest = cache::fingerprint(&image).unwrap();
    let blocked = c.paths.state.join("bin");
    std::fs::write(&blocked, b"not a cache directory").unwrap();
    c.defer_update(dir.path().into(), digest, 1).unwrap();
    c.register(r.clone(), 2).unwrap();
    c.result(checked(&r.root_key(), Ok(true)), 3);
    let failed = scan_update(&mut c, 4).await;
    assert!(matches!(
        &failed,
        ResultEvent::Update {
            candidate: None,
            ..
        }
    ));
    c.result(failed, 5);
    assert_eq!(c.source_tracker.as_ref().unwrap().fingerprints_read(), 1);
    std::fs::remove_file(blocked).unwrap();
    std::fs::write(&image, b"not published").unwrap();
    let different = scan_update(&mut c, 6).await;
    assert!(matches!(
        &different,
        ResultEvent::Update {
            candidate: None,
            ..
        }
    ));
    c.result(different, 7);
    assert_eq!(c.source_tracker.as_ref().unwrap().fingerprints_read(), 2);
}

#[tokio::test]
async fn repeated_publication_during_a_scan_still_needs_its_own_eligibility_check() {
    use crate::runtime::cache;
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let r = registration(dir.path(), "registered.sock");
    let key = r.root_key();
    let image = cache::installed(dir.path());
    std::fs::create_dir_all(image.parent().unwrap()).unwrap();
    std::fs::write(&image, b"approved").unwrap();
    let digest = cache::fingerprint(&image).unwrap();
    c.defer_update(r.plugin_root.clone(), digest.clone(), 1)
        .unwrap();
    c.register(r.clone(), 2).unwrap();
    c.result(checked(&key, Ok(true)), 3);
    let staged = scan_update(&mut c, 4).await;
    assert!(matches!(
        &staged,
        ResultEvent::Update {
            candidate: Some(_),
            ..
        }
    ));
    c.defer_update(r.plugin_root, digest, 5).unwrap();
    c.result(staged, 6);
    assert!(c.update_ticket.is_none());
    let blocked = scan_update(&mut c, 7).await;
    assert!(matches!(
        &blocked,
        ResultEvent::Update {
            candidate: None,
            ..
        }
    ));
    c.result(blocked, 8);
    let (tx, _rx) = mpsc::channel(8);
    c.schedule(9, &tx);
    c.root_jobs[&(key.clone(), 0)].abort();
    c.result(checked(&key, Ok(true)), 10);
    assert!(matches!(
        scan_update(&mut c, 11).await,
        ResultEvent::Update {
            candidate: Some(_),
            ..
        }
    ));
}

#[tokio::test]
async fn a_new_configuration_does_not_turn_a_known_mismatch_into_a_source_update() {
    use crate::runtime::cache;
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let source = cache::installed(dir.path());
    c.source = source.clone();
    c.source_tracker = Some(SourceTracker::new(
        c.executable_digest.clone(),
        source.clone(),
    ));
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::fs::write(&source, b"not the published bytes").unwrap();
    c.defer_update(dir.path().into(), "b".repeat(64), 0)
        .unwrap();
    let mut previous = None;
    for (i, name) in ["first", "late"].into_iter().enumerate() {
        let mut r = registration(dir.path(), name);
        if i != 0 {
            // Equivalent Path values must not get distinct fingerprint slots.
            #[cfg(unix)]
            r.plugin_root.push(".");
            #[cfg(windows)]
            {
                // Windows parses the drive letter case-insensitively, not
                // the rest of the path. Exercise a real file on that drive.
                let mut alternate = r.plugin_root.to_str().unwrap().to_owned();
                let drive = alternate.find(':').expect("local fixture drive") - 1;
                let letter = &alternate[drive..=drive];
                let other = if letter.as_bytes()[0].is_ascii_uppercase() {
                    letter.to_ascii_lowercase()
                } else {
                    letter.to_ascii_uppercase()
                };
                alternate.replace_range(drive..=drive, &other);
                r.plugin_root = alternate.into();
            }
            assert_eq!(r.plugin_root, dir.path());
            assert_ne!(r.plugin_root.as_os_str(), dir.path().as_os_str());
        }
        r.env.insert("HERDR_CONFIG_PATH".into(), name.into());
        let key = r.root_key();
        let now = i as u64 * 5000;
        c.register(r, now).unwrap();
        if let Some(previous) = previous.replace(key.clone()) {
            c.result(checked(&previous, Ok(false)), now);
        }
        c.result(checked(&key, Ok(true)), now);
        let scan = scan_update(&mut c, now).await;
        assert!(
            matches!(
                &scan,
                ResultEvent::Update {
                    candidate: None,
                    ..
                }
            ),
            "{name}"
        );
        c.result(scan, now);
        assert!(c.runtime_info().deferred_updates.is_empty());
        assert_eq!(c.source_tracker.as_ref().unwrap().fingerprints_read(), 1);
    }
    std::fs::write(&source, b"genuine edit").unwrap();
    let ResultEvent::Update { candidate, .. } = scan_update(&mut c, 10000).await else {
        unreachable!()
    };
    assert_eq!(
        candidate.unwrap().image.digest,
        cache::fingerprint(&source).unwrap()
    );
}

async fn shared_relink(
    dir: &std::path::Path,
    sampled: bool,
) -> (Controller, Registration, Registration) {
    use crate::runtime::cache;
    let mut c = controller(dir);
    let mut a = registration(dir, "a.sock");
    let mut b = registration(dir, "b.sock");
    a.env.insert("HERDR_CONFIG_PATH".into(), "a".into());
    b.env.insert("HERDR_CONFIG_PATH".into(), "b".into());
    b.plugin_root = dir.join("other");
    assert!(a.root_key() < b.root_key());
    let target = cache::installed(&a.plugin_root);
    let running = cache::installed(&b.plugin_root);
    std::fs::create_dir_all(running.parent().unwrap()).unwrap();
    std::fs::write(&running, b"running").unwrap();
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    if sampled {
        std::fs::write(&target, b"target").unwrap();
    }
    c.source_tracker = Some(SourceTracker::new(
        cache::fingerprint(&running).unwrap(),
        running,
    ));
    for r in [&a, &b] {
        c.register(r.clone(), 0).unwrap();
        c.result(checked(&r.root_key(), Ok(true)), 1);
    }
    let initial = scan_update(&mut c, 2).await;
    assert!(matches!(
        &initial,
        ResultEvent::Update {
            candidate: None,
            ..
        }
    ));
    c.result(initial, 3);
    if !sampled {
        std::fs::write(&target, b"target").unwrap();
    }
    c.result(
        ResultEvent::Root {
            key: b.root_key(),
            generation: 0,
            discovery: Ok(vec![]),
            source_change: Some((a.plugin_root.clone(), false)),
            eligibility: Ok(true),
        },
        5,
    );
    (c, a, b)
}

#[tokio::test]
async fn an_unconfirmed_relink_cannot_starve_a_new_build_at_the_shared_path() {
    use crate::runtime::cache;
    let dir = fixtures::tempdir();
    let (mut c, a, b) = shared_relink(dir.path(), true).await;
    let first = scan_update(&mut c, 6).await;
    let ResultEvent::Update { tracker, candidate } = first else {
        unreachable!()
    };
    assert_eq!(candidate.unwrap().registration.root_key(), b.root_key());
    // B's worker could not confirm its relink. The relink is still pending
    // when a developer rebuilds the checkout that A was already using.
    c.source_tracker = Some(tracker);
    c.update_after = b.root_key();
    // Another directory has an outstanding rebuild between A and B in
    // registry order. It must not let B skip A on every rotation.
    let mut other = registration(dir.path(), "other.sock");
    other.env.insert("HERDR_CONFIG_PATH".into(), "az".into());
    other.plugin_root = dir.path().join("elsewhere");
    assert!(a.root_key() < other.root_key() && other.root_key() < b.root_key());
    let file = cache::installed(&other.plugin_root);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, b"other").unwrap();
    let mut tracker = c.source_tracker.take().unwrap();
    assert!(tracker.inspect_installed(&file).unwrap().is_none());
    c.source_tracker = Some(tracker);
    c.register(other.clone(), 8).unwrap();
    c.result(checked(&other.root_key(), Ok(true)), 9);
    std::fs::write(&file, b"another independent update").unwrap();
    let target = cache::installed(&a.plugin_root);
    std::fs::write(&target, b"new developer build").unwrap();
    let ResultEvent::Update { candidate, .. } = scan_update(&mut c, 5006).await else {
        unreachable!()
    };
    let candidate = candidate.expect("lost the independent edit");
    assert_eq!(candidate.image.digest, cache::fingerprint(&target).unwrap());
    assert_eq!(candidate.registration.root_key(), a.root_key());
}

#[tokio::test]
async fn a_failed_relink_must_not_consume_an_independent_rebuild() {
    failed_relink(true).await;
}

#[tokio::test]
async fn the_first_read_on_a_failed_relink_still_detects_a_subsequent_rebuild() {
    failed_relink(false).await;
}

async fn failed_relink(sampled: bool) {
    use crate::runtime::cache;
    for staging in [true, false] {
        for changed in [false, true] {
            let dir = fixtures::tempdir();
            let (mut c, a, b) = shared_relink(dir.path(), sampled).await;
            let target = cache::installed(&a.plugin_root);
            if sampled && changed {
                std::fs::write(&target, b"rebuilt").unwrap();
            }
            let blocked = c.paths.state.join("bin");
            if staging {
                std::fs::write(&blocked, b"not a directory").unwrap();
            }
            c.executable = dir.path().join("missing-helper");
            let first = scan_update(&mut c, 6).await;
            assert_eq!(
                matches!(
                    &first,
                    ResultEvent::Update {
                        candidate: None,
                        ..
                    }
                ),
                staging
            );
            c.result(first, 7);
            if staging {
                std::fs::remove_file(blocked).unwrap();
            } else {
                assert!(c.update_error.is_some());
            }
            c.result(checked(&b.root_key(), Ok(false)), 8);
            if !sampled && changed {
                std::fs::write(&target, b"rebuilt").unwrap();
            }
            let ResultEvent::Update { candidate, .. } = scan_update(&mut c, 5006).await else {
                unreachable!()
            };
            assert_eq!(candidate.is_some(), changed, "staging: {staging}");
            if let Some(candidate) = candidate {
                assert_eq!(candidate.registration.root_key(), a.root_key());
                assert_eq!(candidate.image.digest, cache::fingerprint(&target).unwrap());
            }
        }
    }
}

#[tokio::test]
async fn returning_to_the_original_directory_cancels_the_staged_relink() {
    use crate::runtime::cache;
    let dir = fixtures::tempdir();
    let (mut c, a, b) = shared_relink(dir.path(), true).await;
    let source = cache::installed(&a.plugin_root);
    std::fs::write(&source, b"independent change").unwrap();
    let staged = scan_update(&mut c, 6).await;
    assert!(matches!(
        &staged,
        ResultEvent::Update {
            candidate: Some(_),
            ..
        }
    ));
    c.result(
        ResultEvent::Root {
            key: b.root_key(),
            generation: 0,
            discovery: Ok(vec![]),
            source_change: Some((b.plugin_root.clone(), false)),
            eligibility: Ok(true),
        },
        8,
    );
    // A worker for the superseded path would wait for the wrong registry.
    c.executable = dir.path().join("missing-helper");
    c.result(staged, 9);
    assert!(!c.paths.state.join("updates").exists());
    let ResultEvent::Update {
        candidate: Some(candidate),
        ..
    } = scan_update(&mut c, 5006).await
    else {
        panic!("lost the independent edit");
    };
    assert_eq!(candidate.registration.root_key(), a.root_key());
    assert_eq!(candidate.image.digest, cache::fingerprint(&source).unwrap());
}

#[tokio::test]
async fn a_negative_result_before_launch_withdraws_only_the_relink() {
    use crate::runtime::cache;
    for changed in [false, true] {
        let dir = fixtures::tempdir();
        let (mut c, a, b) = shared_relink(dir.path(), true).await;
        let source = cache::installed(&a.plugin_root);
        if changed {
            std::fs::write(&source, b"rebuilt").unwrap();
        }
        c.executable = dir.path().join("missing-helper");
        let first = scan_update(&mut c, 6).await;
        c.result(first, 7);
        assert!(c.update_error.take().is_some());
        let retry = scan_update(&mut c, 5006).await;
        assert!(matches!(
            &retry,
            ResultEvent::Update {
                candidate: Some(_),
                ..
            }
        ));
        c.result(checked(&b.root_key(), Ok(false)), 5007);
        c.result(retry, 5008);
        assert!(c.update_error.is_none(), "attempted an ineligible launch");
        let ResultEvent::Update { candidate, .. } = scan_update(&mut c, 10006).await else {
            unreachable!()
        };
        assert_eq!(candidate.is_some(), changed);
        if let Some(candidate) = candidate {
            assert_eq!(candidate.registration.root_key(), a.root_key());
            assert_eq!(candidate.image.digest, cache::fingerprint(&source).unwrap());
        }
    }
}

#[tokio::test]
async fn an_explicit_relink_uses_the_registry_that_changed_even_after_a_missed_read() {
    use crate::runtime::cache;
    for missing in [false, true] {
        let dir = fixtures::tempdir();
        let (mut c, a, b) = shared_relink(dir.path(), true).await;
        let target = cache::installed(&a.plugin_root);
        if missing {
            std::fs::remove_file(&target).unwrap();
            let absent = scan_update(&mut c, 6).await;
            assert!(matches!(
                &absent,
                ResultEvent::Update {
                    candidate: None,
                    ..
                }
            ));
            c.result(absent, 7);
            std::fs::write(&target, b"target").unwrap();
            // An inactive relink must not force A to switch to the same
            // bytes that A had already sampled before B moved here.
            c.result(checked(&b.root_key(), Ok(false)), 8);
            let other = scan_update(&mut c, 9).await;
            assert!(matches!(
                &other,
                ResultEvent::Update {
                    candidate: None,
                    ..
                }
            ));
            c.result(other, 10);
            c.result(checked(&b.root_key(), Ok(true)), 11);
        }
        // A successful scan is not yet a successful worker launch. A
        // missing helper must not transfer B's relink to A at the next scan.
        c.executable = dir.path().join("missing-helper");
        for now in [5006, 10006] {
            let scan = scan_update(&mut c, now).await;
            let ResultEvent::Update {
                candidate: Some(candidate),
                ..
            } = &scan
            else {
                panic!("missing relink at {now}");
            };
            assert_eq!(candidate.image.digest, cache::fingerprint(&target).unwrap());
            assert_eq!(
                candidate.registration.root_key(),
                b.root_key(),
                "missing: {missing}, now: {now}"
            );
            c.result(scan, now);
            assert!(c.update_ticket.is_none());
            assert_eq!(c.update_error.as_ref().unwrap().code, "update_failed");
        }
    }
}

#[tokio::test]
async fn a_relinked_peer_cannot_bypass_the_checksum_for_the_same_directory() {
    relinked_peer(false).await;
}

#[tokio::test]
async fn a_later_enable_must_not_compare_the_publication_to_another_directory() {
    relinked_peer(true).await;
}

async fn relinked_peer(later: bool) {
    use crate::runtime::cache;
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let mut a = registration(dir.path(), "a.sock");
    a.env.insert("HERDR_CONFIG_PATH".into(), "first".into());
    let mut b = registration(dir.path(), "b.sock");
    b.plugin_root = dir.path().join("old");
    let keys = [a.root_key(), b.root_key()];
    c.register(a, 0).unwrap();
    let old = cache::installed(&b.plugin_root);
    c.register(b, 0).unwrap();
    if later {
        // B saw its own installation before joining A's directory. A will
        // be the only enabled configuration when the new bytes are read.
        std::fs::create_dir_all(old.parent().unwrap()).unwrap();
        std::fs::write(&old, b"previous installation").unwrap();
        c.result(checked(&keys[1], Ok(true)), 0);
        let initial = scan_update(&mut c, 0).await;
        assert!(matches!(
            &initial,
            ResultEvent::Update {
                candidate: None,
                ..
            }
        ));
        c.result(initial, 0);
        assert_eq!(c.source_tracker.as_ref().unwrap().fingerprints_read(), 1);
    }
    c.result(
        ResultEvent::Root {
            key: keys[1].clone(),
            generation: 0,
            discovery: Ok(vec![]),
            source_change: Some((dir.path().into(), false)),
            eligibility: Ok(true),
        },
        1,
    );
    c.defer_update(dir.path().into(), "a".repeat(64), 2)
        .unwrap();
    let (tx, _rx) = mpsc::channel(8);
    c.schedule(3, &tx);
    for key in &keys {
        c.root_jobs[&(key.clone(), 0)].abort();
        c.result(checked(key, Ok(!later || key == &keys[0])), 4);
    }
    let source = cache::installed(dir.path());
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::fs::write(&source, b"different build").unwrap();
    for now in [5, 5005] {
        if now == 5005 && later {
            assert!(c.runtime_info().deferred_updates.is_empty());
            c.result(checked(&keys[0], Ok(false)), now);
            c.result(checked(&keys[1], Ok(true)), now);
        }
        let result = scan_update(&mut c, now).await;
        assert!(matches!(
            &result,
            ResultEvent::Update {
                candidate: None,
                ..
            }
        ));
        c.result(result, now);
    }
    assert!(c.runtime_info().deferred_updates.is_empty());
    // A subsequent real edit must still be detected, even with only B enabled.
    std::fs::write(&source, b"new developer build").unwrap();
    let ResultEvent::Update { candidate, .. } = scan_update(&mut c, 10005).await else {
        unreachable!()
    };
    let selected = candidate.unwrap();
    assert_eq!(selected.image.digest, cache::fingerprint(&source).unwrap());
    if later {
        assert_eq!(selected.registration.root_key(), keys[1]);
    }
}

#[tokio::test]
async fn deferred_update_requires_a_new_check_of_the_published_installation() {
    use crate::runtime::cache;
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let registration = registration(dir.path(), "live.sock");
    let key = registration.root_key();
    let image = cache::installed(&registration.plugin_root);
    std::fs::create_dir_all(image.parent().unwrap()).unwrap();
    std::fs::write(&image, b"verified peer").unwrap();
    let digest = cache::fingerprint(&image).unwrap();
    let notice = |digest| Operation::DeferUpdate {
        plugin_root: dir.path().into(),
        digest,
    };
    assert!(
        apply(&mut c, 0, notice("not a digest".into()))
            .error
            .is_some()
    );
    c.register(registration.clone(), 0).unwrap();
    c.result(checked(&key, Ok(true)), 0);
    let (tx, _) = mpsc::channel(8);
    let poll = |c: &mut Controller, now| {
        // Let the real scheduler start the check, but supply its answer
        // explicitly so a queued response can straddle the notification.
        c.schedule(now, &tx);
        c.root_jobs[&(key.clone(), 0)].abort();
    };
    poll(&mut c, 1);
    let before = c.runtime_info();
    assert!(apply(&mut c, 2, notice("a".repeat(64))).error.is_none());
    assert!(apply(&mut c, 3, notice(digest.clone())).error.is_none());
    assert_eq!(c.runtime_info().source, before.source);
    assert_eq!(c.runtime_info().registrations, before.registrations);
    assert_eq!(c.eligibility(3), (true, true));
    let scan = async |c: &mut Controller, now| {
        let ResultEvent::Update {
            mut tracker,
            candidate,
        } = scan_update(c, now).await
        else {
            panic!("missing update result")
        };
        // Commit the scan without actually executing the staged test bytes.
        let candidate = candidate.map(|staged| {
            tracker.record_installed(staged.sample);
            (staged.image, staged.registration)
        });
        c.result(
            ResultEvent::Update {
                tracker,
                candidate: None,
            },
            now,
        );
        candidate
    };
    c.result(checked(&key, Ok(true)), 4);
    assert!(scan(&mut c, 5).await.is_none());
    assert_eq!(c.source_tracker.as_ref().unwrap().fingerprints_read(), 0);
    poll(&mut c, 6);
    c.result(checked(&key, Ok(false)), 7);
    assert!(scan(&mut c, 8).await.is_none());
    poll(&mut c, 5010);
    c.result(checked(&key, Ok(true)), 5011);
    let (candidate, origin) = scan(&mut c, 5012).await.unwrap();
    assert_eq!(candidate.digest, digest);
    assert_eq!(origin, registration);
    assert_eq!(c.source_tracker.as_ref().unwrap().fingerprints_read(), 1);
    assert!(scan(&mut c, 5013).await.is_none());
}

#[tokio::test]
async fn a_continuously_enabled_peer_cannot_turn_a_deferral_into_a_tight_retry_loop() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let r = registration(dir.path(), "peer.sock");
    let key = r.root_key();
    c.register(r.clone(), 0).unwrap();
    c.result(checked(&key, Ok(true)), 1);
    c.update_due = 5000;
    // The CLI saw a disabled installation. The socket still repeatedly
    // answers enabled; a new worker must wait for the ordinary scan.
    let notice = Operation::DeferUpdate {
        plugin_root: r.plugin_root,
        digest: "a".repeat(64),
    };
    assert!(apply(&mut c, 10, notice).error.is_none());
    let (tx, _rx) = mpsc::channel(8);
    c.schedule(20, &tx);
    c.root_jobs[&(key.clone(), 0)].abort();
    c.result(checked(&key, Ok(true)), 30);
    c.check_update(100, &tx);
    assert!(c.source_tracker.is_some(), "started a premature scan");
    c.check_update(5000, &tx);
    assert!(c.source_tracker.is_none(), "missed the next ordinary scan");
}

#[tokio::test]
async fn a_disabled_publication_supersedes_an_already_staged_candidate() {
    use crate::runtime::cache;
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let r = registration(dir.path(), "peer.sock");
    c.register(r.clone(), 0).unwrap();
    c.result(checked(&r.root_key(), Ok(true)), 1);
    let source = cache::installed(dir.path());
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::fs::write(&source, b"published").unwrap();
    c.source_tracker = Some(SourceTracker::new(
        c.executable_digest.clone(),
        source.clone(),
    ));
    let staged = scan_update(&mut c, 1).await;
    assert!(matches!(
        &staged,
        ResultEvent::Update {
            candidate: Some(_),
            ..
        }
    ));
    let notice = Operation::DeferUpdate {
        plugin_root: r.plugin_root.clone(),
        digest: cache::fingerprint(&source).unwrap(),
    };
    assert!(apply(&mut c, 2, notice).error.is_none());
    c.result(staged, 3);
    assert!(c.update_ticket.is_none());
    assert!(!c.paths.state.join("updates").exists());
}

#[tokio::test]
async fn accepted_new_installation_gets_its_first_check_without_extending_eligibility() {
    for answer in [Ok(true), Ok(false), Err(protocol::Failure::Timeout)] {
        let dir = fixtures::tempdir();
        let mut c = controller(dir.path());
        let a = registration(dir.path(), "a.sock");
        let mut b = registration(dir.path(), "b.sock");
        b.env.insert("HERDR_CONFIG_PATH".into(), "second".into());
        let key = b.root_key();
        c.register(a.clone(), 0).unwrap();
        c.result(checked(&a.root_key(), Ok(true)), 0);
        let operation = Operation::RegisterAndRefresh { registration: b };
        let accepted = apply(&mut c, 6000, operation.clone());
        assert!(accepted.error.is_none());
        c.result(checked(&a.root_key(), Ok(false)), 6001);
        let (tx, _) = mpsc::channel(8);
        let (native, _) = mpsc::channel(8);
        assert!(
            !c.tick(6100, &tx, &native),
            "acknowledged root has not yet answered"
        );
        assert!(c.roots[&key].busy);
        assert!(!c.decision.desired);
        assert_eq!(c.eligibility(6100), (false, false));
        c.result(checked(&key, answer), 7100);
        assert!(apply(&mut c, 7101, operation).error.is_none());
        assert_eq!(c.tick(7200, &tx, &native), answer != Ok(true));
        assert_eq!(c.eligibility(7200).0, answer == Ok(true));
    }
}

#[tokio::test]
async fn queued_snapshot_cannot_cross_withdrawal_and_readdition_of_the_same_address() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let e = registration(dir.path(), "extra.sock").endpoint;
    let mut config = c.config.snapshot();
    let (tx, _) = mpsc::channel(8);
    let mut reload = |c: &mut Controller, now, endpoints| {
        config.additional_endpoints = endpoints;
        std::fs::write(&c.paths.config, toml::to_string(&config).unwrap()).unwrap();
        let result = apply(c, now, Operation::ReloadSettings);
        assert!(result.error.is_none());
        c.schedule(now, &tx);
        result.status
    };
    reload(&mut c, 0, vec![e.clone()]);
    let stale = ResultEvent::Snapshot {
        endpoint: e.clone(),
        generation: c.servers[&e].generation,
        request: c.servers[&e].request,
        result: Ok(vec![Agent {
            terminal_id: "gone".into(),
            agent_status: "working".into(),
        }]),
    };
    let removed = reload(&mut c, 1, vec![]);
    assert_eq!(
        removed["observation"]["servers_tracked"], 0,
        "reload reply must reflect withdrawal"
    );
    assert!(c.snapshot_jobs.is_empty());
    reload(&mut c, 2, vec![e.clone()]);
    c.result(stale, 3);
    assert_eq!(c.observation(3).servers_current, Some(0));
    assert_eq!(c.counters.old_results_ignored, 1);
    assert_eq!(c.snapshot_jobs.len(), 1);
    assert!(c.servers[&e].busy);
}

#[tokio::test]
async fn only_the_last_independent_address_source_can_withdraw_a_server() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let r = registration(dir.path(), "registered.sock");
    let discovered = registration(dir.path(), "discovered.sock").endpoint;
    let extra = registration(dir.path(), "configured.sock").endpoint;
    let key = r.root_key();
    c.register(r.clone(), 0).unwrap();
    c.result(
        ResultEvent::Root {
            key: key.clone(),
            generation: 0,
            discovery: Ok(vec![discovered.clone()]),
            source_change: None,
            eligibility: Ok(true),
        },
        1,
    );
    let mut config = c.config.snapshot();
    let (tx, _) = mpsc::channel(8);
    for endpoints in [
        vec![discovered.clone(), r.endpoint.clone(), extra.clone()],
        vec![],
    ] {
        config.additional_endpoints = endpoints;
        std::fs::write(&c.paths.config, toml::to_string(&config).unwrap()).unwrap();
        c.config.reload().unwrap();
        c.schedule(2, &tx);
        assert_eq!(c.runtime_info().registrations.len(), 2);
        assert!(c.servers.contains_key(&r.endpoint));
        assert!(c.servers.contains_key(&discovered));
        assert_eq!(
            c.servers.contains_key(&extra),
            !config.additional_endpoints.is_empty()
        );
        c.result(
            ResultEvent::Root {
                key: key.clone(),
                generation: 0,
                discovery: Err(anyhow::anyhow!("failed enumeration")),
                source_change: None,
                eligibility: Ok(true),
            },
            3,
        );
    }
    // Only a successful enumeration can revoke the discovery source,
    // even if the configuration was removed first.
    c.result(checked(&key, Ok(true)), 4);
    assert!(!c.servers.contains_key(&discovered));
    assert!(c.servers.contains_key(&r.endpoint));
}

#[tokio::test]
async fn first_discovery_can_prioritize_an_already_observed_address() {
    use interprocess::local_socket::tokio::prelude::*;
    use tokio::io::AsyncWriteExt;
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let mut r = registration(dir.path(), "registered.sock");
    r.herdr_bin = dir
        .path()
        .join(format!("cli{}", std::env::consts::EXE_SUFFIX));
    assert!(
        std::process::Command::new("rustc")
            .args(["tests/support/fake_cli.rs", "-o"])
            .arg(&r.herdr_bin)
            .status()
            .unwrap()
            .success()
    );
    let sessions = dir.path().join("sessions.json");
    r.env.insert(
        "HERDR_CONFIG_PATH".into(),
        sessions.to_string_lossy().into_owned(),
    );
    let peers: Vec<_> = (0..8)
        .map(|n| registration(dir.path(), &format!("peer{n}.sock")).endpoint)
        .collect();
    let list: Vec<_> = peers
        .iter()
        .map(|path| serde_json::json!({"name":"live", "socket_path":path,"running":true}))
        .collect();
    std::fs::write(&sessions, serde_json::json!({"sessions":list}).to_string()).unwrap();
    let key = r.root_key();
    c.register(r, 0).unwrap();
    c.result(
        ResultEvent::Root {
            key: key.clone(),
            generation: 0,
            discovery: Ok(peers[1..].to_vec()),
            source_change: None,
            eligibility: Ok(true),
        },
        0,
    );
    // This peer was observed independently before joining this session list.
    c.servers.insert(peers[0].clone(), Server::new(0, 0));
    for s in c.servers.values_mut() {
        s.observation.commit(vec![], 0).unwrap();
        s.due = 2000;
    }
    let listener = crate::peer::listen(&peers[0]);
    let (tx, mut rx) = mpsc::channel(8);
    let peer = tokio::spawn(async move {
        loop {
            let mut stream = listener.accept().await.unwrap();
            let req: serde_json::Value = crate::peer::read(&mut stream).await.unwrap();
            if req["method"] == "ping" {
                continue;
            }
            assert_eq!(req["method"], "plugin.list");
            let reply =
                serde_json::json!({"id":req["id"],"result":{"type":"plugin_list","plugins":[]}});
            stream
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
            break;
        }
    });
    c.schedule(1, &tx);
    let event = tokio::time::timeout(Duration::from_secs(4), rx.recv())
        .await
        .unwrap()
        .unwrap();
    peer.abort();
    c.result(event, 2);
    assert_eq!(c.roots[&key].enabled, Some(false));
}

#[test]
fn failed_rounds_cover_all_distinct_peers_even_if_agent_snapshots_keep_changing() {
    let registered: BTreeSet<_> = (0..16).map(|n| format!("registered-{n:02}")).collect();
    let mut discovered = vec!["live".to_string(), "live".into(), "registered-15".into()];
    let mut seen = BTreeSet::new();
    let mut cursor = PeerCursor::default();
    for round in 0..4 {
        let mut current = registered.clone();
        if round % 2 == 0 {
            current.insert("live".into());
        }
        let peers = eligibility_peers(
            registered.clone(),
            &discovered,
            &current,
            "registered-00",
            &mut cursor,
        );
        assert_eq!(peers.len(), 8);
        assert_eq!(peers.iter().collect::<BTreeSet<_>>().len(), 8);
        if round == 0 {
            assert!(peers.iter().all(|p| registered.contains(p)));
        }
        seen.extend(peers);
        discovered.reverse();
    }
    assert_eq!(seen.len(), 17);
    assert!(seen.contains("live"));
}

#[test]
fn a_failed_check_cannot_hide_current_peers_until_retention_expires() {
    let registered: BTreeSet<_> = (0..48).map(|n| format!("peer-{n:02}")).collect();
    for n in [1, 2, 8, 12] {
        let live: BTreeSet<_> = registered.iter().take(n).cloned().collect();
        let mut cursor = PeerCursor::default();
        eligibility_peers(registered.clone(), &[], &live, "peer-00", &mut cursor);
        let mut retried = BTreeSet::new();
        for _ in 0..5 {
            let retry = eligibility_peers(registered.clone(), &[], &live, "peer-00", &mut cursor);
            assert!(retry.iter().any(|p| live.contains(p)));
            retried.extend(retry);
        }
        assert!(live.is_subset(&retried), "starved a current peer among {n}");
    }
}

#[test]
fn changing_membership_cannot_move_a_peer_between_retry_windows() {
    let registered: BTreeSet<_> = (1..=15).map(|n| format!("peer-{n:02}")).collect();
    let mut cursor = PeerCursor::default();
    let mut seen = BTreeSet::new();
    for round in 0..4 {
        let new_peer = if round % 2 == 0 { "peer-00" } else { "peer-16" };
        let peers = eligibility_peers(
            registered.clone(),
            &[new_peer.into()],
            &registered,
            "peer-01",
            &mut cursor,
        );
        seen.extend(peers);
    }
    assert!(registered.is_subset(&seen));
}

#[tokio::test]
async fn waiting_only_for_a_first_check_cannot_retry_another_failed_startup() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    c.revalidation_until = 5000;
    let a = registration(dir.path(), "a.sock");
    let mut b = registration(dir.path(), "b.sock");
    b.env.insert("HERDR_CONFIG_PATH".into(), "second".into());
    let (tx, _) = mpsc::channel(8);
    let (native, _) = mpsc::channel(8);
    c.register(a.clone(), 0).unwrap();
    assert!(!c.tick(0, &tx, &native));
    c.result(
        checked(&a.root_key(), Err(protocol::Failure::Unavailable)),
        1,
    );
    c.register(b.clone(), 4999).unwrap();
    assert!(!c.tick(5000, &tx, &native));
    assert!(c.roots[&b.root_key()].busy);
    assert!(!c.roots[&a.root_key()].busy);
    c.result(
        checked(&b.root_key(), Err(protocol::Failure::Timeout)),
        6000,
    );
    assert!(c.tick(6100, &tx, &native));
}

#[test]
fn failed_root_checks_cannot_revive_a_confirmed_disable() {
    for disabled in [true, false] {
        let dir = fixtures::tempdir();
        let mut c = controller(dir.path());
        let a = registration(dir.path(), "a.sock");
        let mut b = registration(dir.path(), "b.sock");
        b.env.insert("HERDR_CONFIG_PATH".into(), "b".into());
        for r in [&a, &b] {
            c.register(r.clone(), 0).unwrap();
            c.result(checked(&r.root_key(), Ok(true)), 0);
        }
        let failure = Err(protocol::Failure::Timeout);
        c.result(
            checked(&a.root_key(), if disabled { Ok(false) } else { failure }),
            5000,
        );
        c.last_tick = 5000;
        c.result(checked(&a.root_key(), failure), 10000);
        c.result(checked(&b.root_key(), Ok(false)), 15000);
        assert_eq!(c.eligibility(15000), (false, !disabled));
        assert_eq!(c.retire_and_exit(15000), disabled);
        assert_eq!(c.eligibility(RETAIN_MS), (false, false));
        c.result(checked(&a.root_key(), Ok(true)), 15000);
        assert_eq!(c.eligibility(15000), (true, true));
    }
}

#[test]
fn a_short_sleep_keeps_the_remaining_recheck_window_but_not_permission_to_inhibit() {
    for first_failed in [false, true] {
        let dir = fixtures::tempdir();
        let mut c = controller(dir.path());
        let r = registration(dir.path(), "live.sock");
        let key = r.root_key();
        c.register(r.clone(), 0).unwrap();
        c.result(checked(&key, Ok(true)), 0);
        let (tx, _) = mpsc::channel(8);
        c.power_event(backend::PowerEvent::Suspend, 1000, &tx);
        c.power_event(backend::PowerEvent::Resume, 1100, &tx);
        let check = |answer| ResultEvent::Root {
            key: key.clone(),
            generation: 2,
            discovery: Ok(vec![]),
            source_change: None,
            eligibility: answer,
        };
        if first_failed {
            c.result(
                check(Err((
                    protocol::Failure::Absent,
                    PeerCursor::default(),
                    vec![],
                ))),
                1200,
            );
        }
        // The first round can be slow, or exhaust its eight attempts before
        // the next round can use the freshly observed responder.
        c.native.owned = true;
        c.native_busy = true;
        c.servers
            .get_mut(&r.endpoint)
            .unwrap()
            .observation
            .commit(
                vec![Agent {
                    terminal_id: "t".into(),
                    agent_status: "working".into(),
                }],
                6100,
            )
            .unwrap();
        c.evaluate(6100, &tx);
        assert_eq!(c.decision, Decision::off("ineligible"));
        assert!(!c.retire_and_exit(6100), "first_failed={first_failed}");
        if first_failed {
            assert!(!c.retire_and_exit(RETAIN_MS - 1));
            assert!(c.retire_and_exit(RETAIN_MS));
            continue;
        }
        c.result(check(Ok(true)), 6200);
        c.evaluate(6200, &tx);
        assert_eq!(c.decision.reason, "working");
        c.wake(6300);
        c.result(
            ResultEvent::Root {
                key: key.clone(),
                generation: 3,
                discovery: Ok(vec![]),
                source_change: None,
                eligibility: Ok(false),
            },
            6400,
        );
        assert!(
            c.retire_and_exit(11300),
            "explicit disable must end the wait"
        );
    }
}

#[test]
fn a_pending_newcomer_cannot_extend_an_already_revoked_enable() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let roots = ["a", "b", "c", "d"].map(|id| {
        let mut r = registration(dir.path(), &format!("{id}.sock"));
        r.env.insert("HERDR_CONFIG_PATH".into(), id.into());
        r
    });
    for r in &roots[..3] {
        c.register(r.clone(), 0).unwrap();
        c.result(checked(&r.root_key(), Ok(true)), 0);
    }
    c.result(checked(&roots[0].root_key(), Ok(false)), 1);
    c.result(
        checked(&roots[0].root_key(), Err(protocol::Failure::Timeout)),
        2,
    );
    c.result(checked(&roots[1].root_key(), Ok(false)), 3);
    assert_eq!(c.eligibility(3), (true, true));
    c.register(roots[3].clone(), 4).unwrap();
    c.result(checked(&roots[2].root_key(), Ok(false)), 5);
    assert_eq!(c.eligibility(5), (false, false));
    assert!(!c.retire_and_exit(5));
    c.result(checked(&roots[3].root_key(), Ok(false)), 6);
    assert!(c.retire_and_exit(6));
}

#[test]
fn disable_cancels_grace_even_if_the_native_release_is_still_pending() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let a = registration(dir.path(), "a.sock");
    c.register(a.clone(), 0).unwrap();
    c.result(checked(&a.root_key(), Ok(true)), 0);
    c.native.owned = true;
    c.native_busy = true;
    let (tx, _) = mpsc::channel(8);
    c.servers
        .get_mut(&a.endpoint)
        .unwrap()
        .observation
        .commit(
            vec![Agent {
                terminal_id: "a".into(),
                agent_status: "working".into(),
            }],
            0,
        )
        .unwrap();
    c.evaluate(0, &tx);
    c.servers
        .get_mut(&a.endpoint)
        .unwrap()
        .observation
        .commit(vec![], 1)
        .unwrap();
    c.evaluate(1, &tx);
    assert_eq!(c.decision.release_in_ms, Some(5000));
    c.result(checked(&a.root_key(), Ok(false)), 2);
    c.evaluate(2, &tx);
    assert_eq!(c.decision, Decision::off("ineligible"));
    c.result(checked(&a.root_key(), Ok(true)), 3);
    c.evaluate(3, &tx);
    assert_eq!(c.decision, Decision::off("no_work"));
}

#[tokio::test]
async fn a_first_check_waiting_for_a_slot_precedes_a_repeat_check() {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    for n in 0..9 {
        let mut r = registration(dir.path(), &format!("{n}.sock"));
        r.env.insert("HERDR_CONFIG_PATH".into(), n.to_string());
        c.register(r, 0).unwrap();
    }
    let (tx, _) = mpsc::channel(8);
    let (native, _) = mpsc::channel(8);
    assert!(!c.tick(0, &tx, &native));
    assert_eq!(c.root_jobs.len(), 8);
    let waiting = c.roots.iter().find(|(_, r)| !r.busy).unwrap().0.clone();
    let running: Vec<_> = c.root_jobs.keys().cloned().collect();
    for (key, _) in running {
        c.result(checked(&key, Ok(false)), 6000);
    }
    assert!(!c.tick(6100, &tx, &native));
    assert!(c.roots[&waiting].busy);
    c.wake(6200);
    c.result(checked(&waiting, Ok(true)), 6201);
    assert_eq!(c.eligibility(6201), (false, false));
    assert_eq!(c.counters.old_results_ignored, 1);
}

#[test]
fn withdrawing_a_peer_cannot_start_or_preserve_grace_from_its_history() {
    for resume in [false, true] {
        let dir = fixtures::tempdir();
        let mut c = controller(dir.path());
        let a = registration(dir.path(), "registered.sock");
        let b = registration(dir.path(), "extra.sock").endpoint;
        c.register(a.clone(), 0).unwrap();
        c.result(checked(&a.root_key(), Ok(true)), 0);
        let settings = |c: &mut Controller, endpoints: Vec<String>, now| {
            let mut config = c.config.snapshot();
            config.release_delay_secs = 30;
            config.additional_endpoints = endpoints;
            std::fs::write(&c.paths.config, toml::to_string(&config).unwrap()).unwrap();
            assert!(apply(c, now, Operation::ReloadSettings).error.is_none());
        };
        settings(&mut c, vec![b.clone()], 0);
        c.native.owned = true;
        let (tx, _) = mpsc::channel(8);
        let observe = |c: &mut Controller, endpoint: &str, working: bool, now| {
            let agents = if working {
                vec![Agent {
                    terminal_id: "t".into(),
                    agent_status: "working".into(),
                }]
            } else {
                vec![]
            };
            c.servers
                .get_mut(endpoint)
                .unwrap()
                .observation
                .commit(agents, now)
                .unwrap();
            c.evaluate(now, &tx);
        };
        observe(&mut c, &a.endpoint, true, 0);
        observe(&mut c, &b, true, 0);
        observe(&mut c, &a.endpoint, false, 2000);
        observe(&mut c, &b, false, 4000);
        assert_eq!(c.decision.release_in_ms, Some(30000));
        if resume {
            observe(&mut c, &b, true, 6000);
        }
        settings(&mut c, vec![], 7000);
        assert_eq!(c.decision, Decision::off("no_work"), "resume={resume}");
    }
}

#[test]
fn only_completions_from_the_current_work_interval_can_support_grace() {
    for concurrent in [true, false] {
        for withdraw_last in [false, true] {
            let dir = fixtures::tempdir();
            let mut c = controller(dir.path());
            let root = registration(dir.path(), "root.sock");
            c.register(root.clone(), 0).unwrap();
            c.result(checked(&root.root_key(), Ok(true)), 0);
            c.servers
                .get_mut(&root.endpoint)
                .unwrap()
                .observation
                .commit(vec![], 0)
                .unwrap();
            let a = registration(dir.path(), "a.sock").endpoint;
            let b = registration(dir.path(), "b.sock").endpoint;
            let configure = |c: &mut Controller, endpoints, now| {
                let mut config = c.config.snapshot();
                config.additional_endpoints = endpoints;
                std::fs::write(&c.paths.config, toml::to_string(&config).unwrap()).unwrap();
                assert!(apply(c, now, Operation::ReloadSettings).error.is_none());
            };
            configure(&mut c, vec![a.clone(), b.clone()], 0);
            c.native.owned = true;
            c.native_busy = true;
            let (tx, _) = mpsc::channel(8);
            let observe = |c: &mut Controller, endpoint: &str, working: bool| {
                let agents = working.then(|| Agent {
                    terminal_id: "t".into(),
                    agent_status: "working".into(),
                });
                c.servers
                    .get_mut(endpoint)
                    .unwrap()
                    .observation
                    .commit(agents.into_iter().collect(), 1000)
                    .unwrap();
                c.evaluate(1000, &tx);
            };
            observe(&mut c, &a, true);
            observe(&mut c, &b, concurrent);
            observe(&mut c, &a, false);
            if !concurrent {
                assert_eq!(c.decision.release_in_ms, Some(5000));
                observe(&mut c, &b, true);
            }
            observe(&mut c, &b, false);
            assert_eq!(c.decision.release_in_ms, Some(5000));
            configure(&mut c, vec![if withdraw_last { a } else { b }], 1002);
            assert_eq!(
                c.decision.release_in_ms,
                (concurrent || !withdraw_last).then_some(4998),
                "concurrent={concurrent}, withdraw_last={withdraw_last}"
            );
        }
    }
}

#[test]
fn ordinary_row_expiry_preserves_the_earned_delay() {
    completion_then_expiry(None);
}

#[test]
fn a_retired_tied_completion_still_counts_after_the_other_source_is_withdrawn() {
    completion_then_expiry(Some(1000));
}

#[test]
fn retirement_of_an_earlier_completion_cannot_keep_a_withdrawn_delay_alive() {
    completion_then_expiry(Some(1001));
}

// A finishes at 1 s, then disappears. B remains enabled and idle. If a
// configured peer also finishes, remove it after A's observation expires.
fn completion_then_expiry(extra_end: Option<u64>) {
    let dir = fixtures::tempdir();
    let mut c = controller(dir.path());
    let a = registration(dir.path(), "a.sock");
    let b = registration(dir.path(), "b.sock");
    let key = a.root_key();
    assert_eq!(key, b.root_key());
    c.register(a.clone(), 0).unwrap();
    c.register(b.clone(), 0).unwrap();
    let check = |endpoints| ResultEvent::Root {
        key: key.clone(),
        generation: 0,
        discovery: Ok(endpoints),
        source_change: None,
        eligibility: Ok(true),
    };
    let snapshot = |endpoint: &str, result| ResultEvent::Snapshot {
        endpoint: endpoint.into(),
        generation: 0,
        request: 0,
        result,
    };
    c.result(check(vec![a.endpoint.clone(), b.endpoint.clone()]), 0);

    let mut config = c.config.snapshot();
    config.release_delay_secs = 60;
    let extra = registration(dir.path(), "extra.sock").endpoint;
    if extra_end.is_some() {
        config.additional_endpoints.push(extra.clone());
    }
    std::fs::write(&c.paths.config, toml::to_string(&config).unwrap()).unwrap();
    assert!(apply(&mut c, 0, Operation::ReloadSettings).error.is_none());

    c.native.owned = true;
    c.native_busy = true;
    let (native, mut commands) = mpsc::channel(8);
    let working = || {
        Ok(vec![Agent {
            terminal_id: "a".into(),
            agent_status: "working".into(),
        }])
    };
    c.result(snapshot(&a.endpoint, working()), 0);
    if extra_end.is_some() {
        c.result(snapshot(&extra, working()), 0);
    }
    c.result(snapshot(&b.endpoint, Ok(vec![])), 0);
    c.evaluate(0, &native);
    c.native.backend = c.selected.as_ref().map(|kind| kind.name().to_owned());
    c.result(snapshot(&a.endpoint, Ok(vec![])), 1000);
    c.evaluate(1000, &native);
    if let Some(end) = extra_end {
        assert_eq!(c.decision.reason, "working");
        c.result(snapshot(&extra, Ok(vec![])), end);
        c.evaluate(end, &native);
    }
    assert_eq!(c.decision.release_in_ms, Some(60_000));

    // Keep routine native checks out of the command channel. Withdrawal must
    // still run as soon as the policy deadline expires, not when A is pruned.
    c.native_busy = false;
    c.native_due = 62_000;
    c.result(snapshot(&a.endpoint, Err(protocol::Failure::Absent)), 2000);
    let deadline = extra_end.unwrap_or(1000) + 60_000;
    // Only a later, independently withdrawn end can cancel the delay.
    let release_at = if extra_end == Some(1001) {
        37_000
    } else {
        deadline
    };
    for now in (2000..release_at)
        .step_by(5000)
        .chain([release_at - 1, release_at])
    {
        c.last_tick = now;
        c.result(check(vec![b.endpoint.clone()]), now);
        c.result(snapshot(&b.endpoint, Ok(vec![])), now);
        if now == 37_000 && extra_end.is_some() {
            config.additional_endpoints.clear();
            std::fs::write(&c.paths.config, toml::to_string(&config).unwrap()).unwrap();
            assert!(c.config.poll(now).unwrap());
        }
        c.reconcile_servers(now);
        assert_eq!(
            c.servers.contains_key(&extra),
            extra_end.is_some() && now < 37_000
        );
        assert_eq!(c.servers.contains_key(&a.endpoint), now < 32_000);
        assert!(c.roots[&key].registered.contains(&a.endpoint));
        c.evaluate(now, &native);
        if now < release_at {
            assert_eq!(
                c.decision.release_in_ms,
                Some(deadline - now),
                "at {now} ms"
            );
            assert!(commands.try_recv().is_err());
        }
    }
    assert_eq!(c.decision, Decision::off("no_work"));
    assert!(matches!(
        commands.try_recv(),
        Ok(NativeCommand::Release { .. })
    ));
    assert!(commands.try_recv().is_err());
}
