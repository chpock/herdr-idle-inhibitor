use super::*;
use std::{fs, time::Duration};

#[test]
fn resume_requires_a_session_even_when_the_bus_is_unset() {
    let mut state = serde_json::json!({
        "paths": {"config":"config","state":"state","runtime":"runtime","endpoint":"control"},
        "registrations":[], "legacy_endpoints":[]
    });
    assert!(serde_json::from_value::<Handoff>(state.clone()).is_err());
    state["session"] = serde_json::json!({"desktop":"test"});
    assert!(serde_json::from_value::<Handoff>(state.clone()).is_err());
    state["session"]["bus"] = serde_json::Value::Null;
    let boot: Handoff = serde_json::from_value(state).unwrap();
    assert!(boot.session.bus.is_none());
}

#[test]
fn resume_validates_unregistered_publications_without_opening_them() {
    let dir = crate::fixtures::tempdir();
    let root = dir.path().join("not-yet-registered");
    let digest = "ab".repeat(32);
    let accepts = |updates: BTreeMap<PathBuf, String>| {
        let state = serde_json::json!({
            "paths": {"config":dir.path().join("config"),"state":dir.path().join("state"),
                      "runtime":dir.path().join("runtime"),"endpoint":"unused"},
            "session":{"desktop":"test", "bus":null}, "registrations":[], "legacy_endpoints":[],
            "deferred_updates": updates,
        });
        serde_json::from_value::<Handoff>(state).is_ok_and(|boot| boot.validate_resume().is_ok())
    };
    assert!(accepts(BTreeMap::from([(root.clone(), digest.clone())])));
    assert!(!accepts(BTreeMap::from([(root.clone(), "z".repeat(64))])));
    assert!(!accepts(BTreeMap::from([(
        PathBuf::from("relative"),
        digest.clone()
    )])));
    assert!(!accepts(
        (0..129)
            .map(|i| (root.join(i.to_string()), digest.clone()))
            .collect()
    ));
    assert!(!root.exists());
}

#[test]
fn startup_acceptance_is_specific_to_the_instance_and_its_actual_endpoint() {
    let dir = crate::fixtures::tempdir();
    let registration = Registration {
        endpoint: dir.path().join("original").display().to_string(),
        herdr_bin: std::env::current_exe().unwrap(),
        plugin_root: dir.path().into(),
        env: Default::default(),
        desktop: "test".into(),
        bus: None,
    };
    let mut other = registration.clone();
    other.endpoint = dir.path().join("other").display().to_string();
    let acks = [("first".into(), registration.clone())];
    let current = std::slice::from_ref(&registration);
    assert!(
        confirmed_startup(&acks, "second", current)
            .unwrap()
            .is_empty()
    );
    assert!(
        confirmed_startup(&acks, "first", &[other])
            .unwrap()
            .is_empty()
    );
    assert!(confirmed_startup(&[], "first", current).unwrap().is_empty());
    assert_eq!(confirmed_startup(&acks, "first", current).unwrap().len(), 1);
}

#[tokio::test]
async fn unfinished_queue_files_do_not_count_as_committed_activations() {
    let dir = crate::fixtures::tempdir();
    let paths = super::super::paths::Paths {
        config: dir.path().join("config"),
        state: dir.path().join("state"),
        runtime: dir.path().join("runtime"),
        endpoint: dir.path().join("unused").to_string_lossy().into_owned(),
    };
    let pending = paths.runtime.join("pending");
    crate::local::private_dir(&pending).unwrap();
    use std::io::Write;
    let mut unfinished = tempfile::NamedTempFile::new_in(&pending).unwrap();
    unfinished.write_all(b"{").unwrap();
    replay_pending(&paths).await.unwrap();
    assert_eq!(fs::read(unfinished.path()).unwrap(), b"{");
    let published = pending.join(format!("{}.json", uuid::Uuid::new_v4()));
    write_json(&published, &false).unwrap();
    assert!(replay_pending(&paths).await.is_err());
    assert!(published.is_file());
}

// Restore the write time after a same-size overwrite. On Windows this produces
// an actual stamp collision. Unix also tracks ctime, so pass the original stamp
// to the checks below to model the same filesystem observation on every host.
fn overwrite(image: &Path, bytes: &[u8], stamp: &Stamp) {
    let before = fs::metadata(image).unwrap();
    assert_eq!(before.len(), bytes.len() as u64);
    fs::write(image, bytes).unwrap();
    fs::File::options()
        .write(true)
        .open(image)
        .unwrap()
        .set_modified(before.modified().unwrap())
        .unwrap();
    if cfg!(windows) {
        assert_eq!(&Stamp::read(image).unwrap(), stamp);
    }
}

#[test]
fn metadata_hits_do_not_postpone_content_verification() {
    let dir = crate::fixtures::tempdir();
    let path = dir.path().join("app");
    fs::write(&path, b"old image").unwrap();
    let stamp = Stamp::read(&path).unwrap();
    let mut tracker = SourceTracker::new(fingerprint(&path).unwrap(), path.clone());
    let inspect = |tracker: &mut SourceTracker, ms| {
        tracker
            .inspect_at(
                SourceKey::Installed(path.clone()),
                &path,
                Ok(stamp.clone()),
                ms,
            )
            .unwrap()
    };
    assert_eq!(inspect(&mut tracker, 5000), None);
    overwrite(&path, b"new image", &stamp);
    for ms in (10_000..65_000).step_by(5000) {
        assert_eq!(inspect(&mut tracker, ms), None);
    }
    assert_eq!(tracker.fingerprints_read(), 1);
    let replacement = inspect(&mut tracker, 65_000).unwrap();
    assert_eq!(replacement.digest, fingerprint(&path).unwrap());
    assert_eq!(tracker.fingerprints_read(), 2);
    assert_eq!(inspect(&mut tracker, 124_999), None);
    assert_eq!(tracker.fingerprints_read(), 2);
    assert_eq!(inspect(&mut tracker, 125_000), None);
    assert_eq!(tracker.fingerprints_read(), 3);
}

#[test]
fn revalidation_keeps_other_installations_baselines_and_rejected_digests() {
    let dir = crate::fixtures::tempdir();
    let source = dir.path().join("source");
    let path = dir.path().join("other");
    fs::write(&source, b"loaded").unwrap();
    fs::write(&path, b"older").unwrap();
    let stamp = Stamp::read(&path).unwrap();
    let mut tracker = SourceTracker::new(fingerprint(&source).unwrap(), source);
    let inspect = |tracker: &mut SourceTracker, ms| {
        tracker
            .inspect_at(
                SourceKey::Installed(path.clone()),
                &path,
                Ok(stamp.clone()),
                ms,
            )
            .unwrap()
    };
    assert_eq!(inspect(&mut tracker, 0), None);
    assert_eq!(inspect(&mut tracker, 60_000), None);
    overwrite(&path, b"fault", &stamp);
    tracker.reject(fingerprint(&path).unwrap());
    assert_eq!(inspect(&mut tracker, 120_000), None);
    overwrite(&path, b"fixed", &stamp);
    let replacement = inspect(&mut tracker, 180_000).unwrap();
    assert_eq!(replacement.digest, fingerprint(&path).unwrap());
    assert_eq!(tracker.fingerprints_read(), 4);
}

#[test]
fn a_retry_requires_a_completed_read_and_still_respects_rejected_bytes() {
    let dir = crate::fixtures::tempdir();
    let source = dir.path().join("loaded");
    let peer = dir.path().join("peer");
    fs::write(&source, b"running").unwrap();
    fs::write(&peer, b"published").unwrap();
    let digest = fingerprint(&peer).unwrap();
    let mut tracker = SourceTracker::new(fingerprint(&source).unwrap(), source);
    // Neither an ordinary first encounter nor an unchanged later check is
    // grounds for switching to a different installation.
    assert!(tracker.inspect("peer", &peer).unwrap().is_none());
    tracker.retry(&peer);
    fs::remove_file(&peer).unwrap();
    assert!(tracker.inspect("peer", &peer).unwrap().is_none());
    assert!(tracker.retry_paths.contains(&peer));
    fs::write(&peer, b"published").unwrap();
    assert_eq!(
        tracker.inspect("peer", &peer).unwrap().unwrap().digest,
        digest
    );
    assert!(!tracker.retry_paths.contains(&peer));
    assert!(tracker.inspect("peer", &peer).unwrap().is_none());
    assert_eq!(tracker.fingerprints_read(), 2);

    fs::write(&peer, b"another build").unwrap();
    assert_eq!(
        tracker.inspect("peer", &peer).unwrap().unwrap().digest,
        fingerprint(&peer).unwrap()
    );

    tracker.reject(digest.clone());
    fs::write(&peer, b"published").unwrap();
    tracker.retry(&peer);
    assert!(tracker.inspect("peer", &peer).unwrap().is_none());
}

fn pending_publication(root: &Path) -> (Publication, Stamp) {
    let executable = root.join("app");
    fs::write(&executable, b"new image").unwrap();
    let digest = fingerprint(&executable).unwrap();
    fs::write(&executable, b"old image").unwrap();
    let stamp = Stamp::read(&executable).unwrap();
    let publication = Publication {
        executable,
        digest,
        plugin_root: root.into(),
        expected_commit: None,
    };
    (publication, stamp)
}

#[test]
fn moving_a_github_install_requires_the_prepared_checkout_revision_and_contents() {
    let dir = crate::fixtures::tempdir();
    let (mut pending, _) = pending_publication(dir.path());
    let checkout = dir.path().join("new-checkout");
    let executable = super::super::cache::installed(&checkout);
    fs::create_dir_all(executable.parent().unwrap()).unwrap();
    fs::write(&executable, b"other build").unwrap();
    let mut plugin = Plugin {
        plugin_id: crate::herdr::discovery::PLUGIN_ID.into(),
        plugin_root: checkout.to_string_lossy().into_owned(),
        enabled: true,
        source: Some(PluginSource {
            resolved_commit: Some("new".into()),
            installed_unix_ms: None,
        }),
    };
    let built = fs::canonicalize(&checkout).unwrap();
    let target =
        |p: &Publication, row: &Plugin| p.registered_target(row, Some(&built), false, None);
    assert!(
        target(&pending, &plugin).is_none(),
        "unknown build revision"
    );
    assert!(
        pending
            .registered_target(&plugin, Some(&built), true, None)
            .is_none(),
        "first GitHub installation with no known build revision"
    );
    pending.expected_commit = Some("old".into());
    assert!(target(&pending, &plugin).is_none(), "wrong revision");
    pending.expected_commit = Some("new".into());
    let moved = target(&pending, &plugin).unwrap();
    assert_eq!(moved.executable, executable);
    assert!(!moved.ready(&plugin).unwrap());
    fs::write(&executable, b"new image").unwrap();
    assert!(moved.ready(&plugin).unwrap());

    plugin.plugin_root = dir.path().join("unrelated").to_string_lossy().into_owned();
    assert!(target(&pending, &plugin).is_none(), "unrelated checkout");
    plugin.plugin_root = dir.path().to_string_lossy().into_owned();
    assert_eq!(
        target(&pending, &plugin).unwrap().executable,
        pending.executable
    );
    // Do not reinterpret a missing GitHub revision as a developer link
    // when replacing a previously registered GitHub installation.
    let github = plugin.source.take();
    plugin.plugin_root = checkout.to_string_lossy().into_owned();
    assert!(
        pending
            .registered_target(&plugin, Some(&built), false, github.as_ref())
            .is_none()
    );
    // An actual link to the build directory has no revision in either row.
    assert_eq!(target(&pending, &plugin).unwrap().executable, executable);
}

#[test]
fn reinstall_at_the_old_path_requires_two_distinct_known_stamps() {
    let dir = crate::fixtures::tempdir();
    let (mut pending, _) = pending_publication(dir.path());
    pending.expected_commit = Some("same".into());
    let source = |stamp| PluginSource {
        resolved_commit: Some("same".into()),
        installed_unix_ms: stamp,
    };
    for (old, current, published) in [
        (None, None, false),
        (Some(1), None, false),
        (None, Some(2), false),
        (Some(1), Some(1), false),
        (Some(1), Some(2), true),
        (Some(2), Some(1), true),
    ] {
        let row = Plugin {
            plugin_id: crate::herdr::discovery::PLUGIN_ID.into(),
            plugin_root: dir.path().to_string_lossy().into_owned(),
            enabled: true,
            source: Some(source(current)),
        };
        assert_eq!(
            pending
                .registered_target(&row, None, false, Some(&source(old)))
                .is_some(),
            published,
            "{old:?} -> {current:?}"
        );
    }
}

#[test]
fn publication_rechecks_a_mismatch_without_hashing_every_registry_poll() {
    let dir = crate::fixtures::tempdir();
    let (pending, stamp) = pending_publication(dir.path());
    let mut mismatch = None;
    let budget = Duration::from_secs(10);
    let mut matches = |ms| {
        pending
            .file_matches(&mut mismatch, Ok(stamp.clone()), ms, budget)
            .unwrap()
    };
    assert!(!matches(500));
    overwrite(&pending.executable, b"new image", &stamp);
    for ms in (600..1500).step_by(100) {
        assert!(!matches(ms));
    }
    assert!(matches(1500));
}

#[test]
fn publication_rechecks_a_new_path_even_with_matching_metadata() {
    let dir = crate::fixtures::tempdir();
    let (mut pending, stamp) = pending_publication(dir.path());
    let mut mismatch = None;
    let budget = Duration::from_secs(2);
    assert!(
        !pending
            .file_matches(&mut mismatch, Ok(stamp.clone()), 100, budget)
            .unwrap()
    );
    let new_path = dir.path().join("relinked");
    fs::write(&new_path, b"new image").unwrap();
    pending.executable = new_path;
    assert!(
        pending
            .file_matches(&mut mismatch, Ok(stamp), 200, budget)
            .unwrap()
    );
}

#[test]
fn publication_checks_the_last_poll_but_rejects_a_match_after_expiry() {
    let dir = crate::fixtures::tempdir();
    for (remaining, expected) in [(100, true), (0, false)] {
        let (pending, stamp) = pending_publication(dir.path());
        let mut mismatch = None;
        let mut poll = |ms| {
            let budget = Duration::from_millis(300 - ms);
            pending
                .file_matches(&mut mismatch, Ok(stamp.clone()), ms, budget)
                .unwrap()
        };
        assert!(!poll(100));
        overwrite(&pending.executable, b"new image", &stamp);
        assert_eq!(poll(300 - remaining), expected, "remaining: {remaining} ms");
    }
}

#[test]
fn publication_forgets_a_mismatch_on_missing_metadata_but_surfaces_denied_access() {
    let dir = crate::fixtures::tempdir();
    let (pending, stamp) = pending_publication(dir.path());
    let mut mismatch = None;
    let budget = Duration::from_secs(2);
    let mut poll = |ms, metadata| pending.file_matches(&mut mismatch, metadata, ms, budget);
    assert!(!poll(0, Ok(stamp.clone())).unwrap());
    fs::remove_file(&pending.executable).unwrap();
    assert!(!poll(100, Stamp::read(&pending.executable)).unwrap());
    fs::write(&pending.executable, b"new image").unwrap();
    assert!(poll(200, Ok(stamp)).unwrap());
    let denied = io::ErrorKind::PermissionDenied;
    let error = poll(300, Err(denied.into())).unwrap_err();
    assert_eq!(error.downcast_ref::<io::Error>().unwrap().kind(), denied);
}

#[test]
fn publication_retries_if_the_file_disappears_between_stat_and_open() {
    let dir = crate::fixtures::tempdir();
    let (pending, stamp) = pending_publication(dir.path());
    let mut mismatch = None;
    let mut matches =
        |ms| pending.file_matches(&mut mismatch, Ok(stamp.clone()), ms, Duration::from_secs(2));
    assert!(!matches(0).unwrap());
    fs::remove_file(&pending.executable).unwrap();
    assert!(!matches(1000).unwrap());
    fs::write(&pending.executable, b"new image").unwrap();
    assert!(matches(1100).unwrap());
}

#[test]
fn publication_does_not_treat_a_directory_as_a_pending_file() {
    let dir = crate::fixtures::tempdir();
    let (pending, _) = pending_publication(dir.path());
    fs::remove_file(&pending.executable).unwrap();
    fs::create_dir(&pending.executable).unwrap();
    let stamp = Stamp::read(&pending.executable).unwrap();
    assert!(
        pending
            .file_matches(&mut None, Ok(stamp), 0, Duration::from_secs(2))
            .is_err()
    );
}

#[cfg(windows)]
#[test]
fn publication_retries_after_an_exclusive_writer_closes() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = crate::fixtures::tempdir();
    let (pending, stamp) = pending_publication(dir.path());
    overwrite(&pending.executable, b"new image", &stamp);
    let writer = fs::File::options()
        .write(true)
        .share_mode(0)
        .open(&pending.executable)
        .unwrap();
    let mut mismatch = None;
    let mut matches =
        |ms| pending.file_matches(&mut mismatch, Ok(stamp.clone()), ms, Duration::from_secs(2));
    assert!(!matches(0).unwrap());
    drop(writer);
    assert!(matches(100).unwrap());
}
