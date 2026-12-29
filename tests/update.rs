#[path = "support/tempdir.rs"]
mod fixtures;

use herdr_idle_inhibitor::{
    herdr::protocol::{Plugin, PluginSource},
    runtime::{
        cache::{fingerprint, stage},
        update::Publication,
    },
};

#[test]
fn artifact_identity_detects_different_code_with_the_same_package_version() {
    let dir = fixtures::tempdir();
    let old = dir.path().join("old");
    let new = dir.path().join("new");
    std::fs::write(&old, b"version=0.1.0; implementation=old").unwrap();
    std::fs::write(&new, b"version=0.1.0; implementation=new").unwrap();
    assert_ne!(fingerprint(&old).unwrap(), fingerprint(&new).unwrap());
    assert_eq!(fingerprint(&old).unwrap(), fingerprint(&old).unwrap());
}

#[test]
fn cached_images_are_outside_the_installation_and_never_overwritten() {
    let dir = fixtures::tempdir();
    let installed = dir.path().join("installed/app");
    std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
    std::fs::write(&installed, b"old image").unwrap();
    let state = dir.path().join("state");
    let old = stage(&installed, &state).unwrap();
    assert!(old.path.starts_with(&state));
    assert!(!old.path.starts_with(installed.parent().unwrap()));
    assert_eq!(stage(&installed, &state).unwrap().path, old.path);
    std::fs::write(&installed, b"new image").unwrap();
    let new = stage(&installed, &state).unwrap();
    assert_ne!(new.path, old.path);
    assert_eq!(std::fs::read(&old.path).unwrap(), b"old image");
    assert_eq!(std::fs::read(&new.path).unwrap(), b"new image");
}

#[test]
fn concurrent_cache_writers_publish_one_matching_complete_image() {
    let dir = fixtures::tempdir();
    let image = dir.path().join("app");
    std::fs::write(&image, vec![42; 128 * 1024]).unwrap();
    let state = dir.path().join("state");
    let images: Vec<_> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..4)
            .map(|_| scope.spawn(|| stage(&image, &state).unwrap()))
            .collect();
        workers.into_iter().map(|w| w.join().unwrap()).collect()
    });
    for cached in &images {
        assert_eq!(cached.path, images[0].path);
        assert_eq!(
            fingerprint(&cached.path).unwrap(),
            fingerprint(&image).unwrap()
        );
    }
}

#[test]
fn publication_requires_matching_files_and_committed_registry_not_just_a_new_path() {
    let dir = fixtures::tempdir();
    let root = dir.path().join("plugin");
    let image = root.join("target/release/app");
    std::fs::create_dir_all(image.parent().unwrap()).unwrap();
    std::fs::write(&image, b"old image").unwrap();
    let new = dir.path().join("candidate");
    std::fs::write(&new, b"new image").unwrap();
    let publication = Publication {
        executable: image.clone(),
        digest: fingerprint(&new).unwrap(),
        plugin_root: root.clone(),
        expected_commit: Some("new-commit".into()),
    };
    let mut plugin = Plugin {
        plugin_id: "herdr-idle-inhibitor".into(),
        plugin_root: root.to_string_lossy().into_owned(),
        enabled: true,
        source: Some(PluginSource {
            resolved_commit: Some("old-commit".into()),
            installed_unix_ms: None,
        }),
    };
    assert!(!publication.ready(&plugin).unwrap());
    std::fs::copy(&new, &image).unwrap();
    assert!(
        !publication.ready(&plugin).unwrap(),
        "files are not an install commit"
    );
    plugin.source.as_mut().unwrap().resolved_commit = Some("new-commit".into());
    assert!(publication.ready(&plugin).unwrap());
    plugin.enabled = false;
    assert!(!publication.ready(&plugin).unwrap());
    plugin.enabled = true;
    plugin.plugin_root = dir.path().join("unrelated").to_string_lossy().into_owned();
    assert!(!publication.ready(&plugin).unwrap());
}
