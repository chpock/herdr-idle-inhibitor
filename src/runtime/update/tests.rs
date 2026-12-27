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
            .inspect_at("root", &path, stamp.clone(), ms)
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
            .inspect_at("other", &path, stamp.clone(), ms)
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
