use herdr_idle_inhibitor::runtime::config::{Config, ConfigStore, SettingsPatch};
#[test]
fn strict_config_and_defaults() {
    assert_eq!(Config::default().release_delay_secs, 5);
    let endpoint = std::env::temp_dir()
        .join("agent.sock")
        .to_string_lossy()
        .into_owned();
    let populated = format!("additional_endpoints = [{}]", toml::Value::String(endpoint));
    for text in [
        "bogus = true",
        "release_delay_secs = 61",
        "release_delay_secs = -1",
        "additional_endpoints = []",
        populated.as_str(),
        "additional_endpoints = ['ssh://host']",
        "[linux]\nbackend = 'sleep'",
    ] {
        assert!(Config::parse(text).is_err(), "accepted {text}");
    }
}
#[test]
fn removed_additional_endpoints_are_rejected_at_startup_and_reload() {
    let endpoint = std::env::temp_dir()
        .join("agent.sock")
        .to_string_lossy()
        .into_owned();
    let populated = format!(
        "additional_endpoints = [{}]\n",
        toml::Value::String(endpoint)
    );
    for old in ["additional_endpoints = []\n".to_owned(), populated] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, &old).unwrap();
        let mut store = ConfigStore::open(path.clone());
        assert!(!store.effective().valid, "accepted startup file {old:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), old);

        let corrected = "paused = true\nrelease_delay_secs = 7\n[linux]\nbackend = 'gnome'\n";
        std::fs::write(&path, corrected).unwrap();
        store.reload().unwrap();
        assert!(store.effective().valid);
        assert!(store.effective().paused);
        assert_eq!(store.effective().release_delay_secs, 7);

        let invalid_reload = format!("{old}paused = false\n");
        std::fs::write(&path, &invalid_reload).unwrap();
        assert!(store.reload().is_err(), "accepted reload file {old:?}");
        assert!(store.effective().paused, "reload discarded saved Pause");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), invalid_reload);

        std::fs::write(&path, corrected).unwrap();
        store.reload().unwrap();
        store
            .apply_settings(SettingsPatch {
                release_delay_secs: Some(9),
                linux_backend: Some("kde".into()),
                ..Default::default()
            })
            .unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(!saved.contains("additional_endpoints"));
        assert_eq!(Config::parse(&saved).unwrap(), store.snapshot());
    }
}
#[test]
fn invalid_reload_keeps_last_valid_and_external_edit_blocks_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let mut s = ConfigStore::open(path.clone());
    assert!(s.effective().valid);
    let before = s.snapshot();
    std::fs::write(&path, "invalid").unwrap();
    assert!(s.reload().is_err());
    assert_eq!(s.snapshot(), before);
    assert!(s.set_paused(false).is_err());
    assert!(s.set_paused(true).is_err());
    assert!(s.effective().paused);
    assert!(!s.effective().pause_persisted);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "invalid");
}
#[test]
fn persisted_pause_and_no_overwrite_of_invalid_startup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let mut s = ConfigStore::open(path.clone());
    s.set_paused(true).unwrap();
    assert!(ConfigStore::open(path.clone()).effective().paused);
    std::fs::write(&path, "release_delay_secs = 99").unwrap();
    let s = ConfigStore::open(path.clone());
    assert!(!s.effective().valid);
    assert_eq!(
        std::fs::read_to_string(path).unwrap(),
        "release_delay_secs = 99"
    );
}

#[test]
fn rejected_reload_and_apply_are_retained_until_success_without_losing_valid_settings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let mut store = ConfigStore::open(path.clone());
    let original = std::fs::read_to_string(&path).unwrap();
    let good = store.snapshot();
    std::fs::write(&path, "invalid").unwrap();
    assert!(store.reload().is_err());
    assert!(
        store.effective().error.is_some(),
        "rejected reload must remain observable"
    );
    assert_eq!(store.snapshot(), good);
    assert!(store.effective().valid);
    std::fs::write(&path, &original).unwrap();
    store.reload().unwrap();
    assert!(store.effective().error.is_none());
    std::fs::write(&path, format!("{original}\n# external edit\n")).unwrap();
    assert!(store.apply_settings(SettingsPatch::default()).is_err());
    assert!(
        store.effective().error.is_some(),
        "rejected save must remain observable"
    );
    assert_eq!(store.snapshot(), good);
    store.reload().unwrap();
    assert!(store.effective().error.is_none());
    let invalid = SettingsPatch {
        release_delay_secs: Some(61),
        ..Default::default()
    };
    assert!(store.apply_settings(invalid).is_err());
    assert!(store.effective().error.is_some());
    assert_eq!(store.snapshot(), good);
    store.apply_settings(SettingsPatch::default()).unwrap();
    assert!(store.effective().error.is_none());
}

#[test]
fn legacy_hypridle_confirmation_is_readable_but_not_written() {
    for confirmation in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = format!(
            "paused = true\nrelease_delay_secs = 7\n[linux]\nbackend = 'hypridle'\nhypridle_integration_confirmed = {confirmation}\n"
        );
        std::fs::write(&path, &original).unwrap();
        let mut store = ConfigStore::open(path.clone());
        let current = store.effective();
        assert!(current.valid, "legacy flag {confirmation} rejected");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert!(current.paused);
        assert_eq!(current.release_delay_secs, 7);
        assert_eq!(current.linux_backend, "hypridle");
        store.set_paused(false).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(!saved.contains("hypridle_integration_confirmed"));
        let reloaded = ConfigStore::open(path);
        let current = reloaded.effective();
        assert!(current.valid);
        assert!(!current.paused);
        assert_eq!(current.release_delay_secs, 7);
        assert_eq!(current.linux_backend, "hypridle");
    }
    assert!(Config::parse("[linux]\nhypridle_integration_confirmed = 'true'").is_err());
    assert!(Config::parse("[linux]\nhypridle_integration_confirmed_typo = true").is_err());
}

#[test]
fn new_config_and_details_omit_obsolete_hypridle_confirmation() {
    let config = Config::default();
    assert!(
        !toml::to_string(&config)
            .unwrap()
            .contains("hypridle_integration_confirmed")
    );
    assert!(
        serde_json::to_value(&config).unwrap()["linux"]
            .get("hypridle_integration_confirmed")
            .is_none()
    );
    let patch: herdr_idle_inhibitor::runtime::ipc::SettingsPatch =
        serde_json::from_value(serde_json::json!({"hypridle_integration_confirmed": true}))
            .unwrap();
    assert!(
        serde_json::to_value(patch)
            .unwrap()
            .get("hypridle_integration_confirmed")
            .is_none()
    );
}

#[test]
fn configuration_is_unversioned_on_disk_and_in_details() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let mut store = ConfigStore::open(path.clone());
    assert!(store.effective().valid);
    let initial = std::fs::read_to_string(&path).unwrap();
    let document: toml::Value = toml::from_str(&initial).unwrap();
    assert!(document.get("schema_version").is_none());
    assert_eq!(Config::parse(&initial).unwrap(), Config::default());
    assert!(
        serde_json::to_value(store.snapshot())
            .unwrap()
            .get("schema_version")
            .is_none()
    );
    store.set_paused(true).unwrap();
    let mut changed = store.snapshot();
    changed.release_delay_secs = 7;
    changed.linux.backend = "hypridle".into();
    store
        .apply_settings(SettingsPatch {
            release_delay_secs: Some(7),
            linux_backend: Some("hypridle".into()),
            ..Default::default()
        })
        .unwrap();
    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(!saved.contains("schema_version"));
    let reloaded = ConfigStore::open(path);
    assert!(reloaded.effective().valid);
    assert_eq!(reloaded.snapshot(), changed);
    assert_eq!(Config::parse("").unwrap(), Config::default());
}

#[test]
fn removed_configuration_version_is_an_unknown_key_not_a_legacy_format() {
    for version in [1, 0, 2, 99] {
        let text = format!("schema_version = {version}\npaused = true\n");
        let error = Config::parse(&text).expect_err("removed field must not be accepted");
        assert!(
            error.to_string().contains("unknown field `schema_version`"),
            "{error}"
        );
    }
}
