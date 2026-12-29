use super::*;
use crate::herdr::protocol::PluginSource;
use std::{fs, time::Duration};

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
    let mut tracker = SourceTracker::new(fingerprint(&path).unwrap());
    let inspect =
        |tracker: &mut SourceTracker, ms| tracker.sample_at(&path, stamp.clone(), ms).unwrap();
    assert_eq!(inspect(&mut tracker, 5000), None);
    overwrite(&path, b"new image", &stamp);
    for ms in (10_000..65_000).step_by(5000) {
        assert_eq!(inspect(&mut tracker, ms), None);
    }
    assert_eq!(tracker.fingerprints_read(), 1);
    let replacement = inspect(&mut tracker, 65_000).unwrap();
    assert_eq!(replacement, fingerprint(&path).unwrap());
    assert_eq!(tracker.fingerprints_read(), 2);
    assert_eq!(inspect(&mut tracker, 124_999), Some(replacement.clone()));
    assert_eq!(tracker.fingerprints_read(), 2);
    assert_eq!(inspect(&mut tracker, 125_000), Some(replacement));
    assert_eq!(tracker.fingerprints_read(), 3);
}

#[test]
fn a_relink_compares_with_the_loaded_executable_even_before_the_first_poll() {
    let dir = crate::fixtures::tempdir();
    let source = dir.path().join("source");
    let other = dir.path().join("relinked");
    fs::write(&source, b"running").unwrap();
    let mut tracker = SourceTracker::new(fingerprint(&source).unwrap());
    assert!(tracker.changed(&other, 0).is_err());
    fs::write(&other, b"new").unwrap();
    let digest = fingerprint(&other).unwrap();
    assert_eq!(tracker.changed(&other, 1).unwrap(), Some(digest.clone()));
    // Failed preflight must not consume the replacement.
    assert_eq!(tracker.changed(&other, 2).unwrap(), Some(digest));
    assert_eq!(tracker.fingerprints_read(), 1);
    assert_eq!(tracker.changed(&source, 3).unwrap(), None);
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
    let executable = cache::installed(&checkout);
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
    let target = |p: &Publication, row: &Plugin| p.target(row, &checkout, None);
    assert!(
        target(&pending, &plugin).is_none(),
        "unknown build revision"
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
            .target(
                &plugin,
                &checkout,
                Some(&Plugin {
                    source: github,
                    ..plugin.clone()
                })
            )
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
                .target(
                    &row,
                    dir.path(),
                    Some(&Plugin {
                        source: Some(source(old)),
                        ..row.clone()
                    })
                )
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
