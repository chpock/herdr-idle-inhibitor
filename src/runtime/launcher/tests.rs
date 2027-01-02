use super::*;

fn image(number: &str) -> Vec<u8> {
    let mut bytes = MARKER[..MARKER.iter().position(|b| *b == b'=').unwrap() + 1].to_vec();
    bytes.extend_from_slice(number.as_bytes());
    bytes.push(0);
    bytes
}

#[test]
fn running_executable_is_readable_and_contains_its_revision() {
    let file = fs::File::open(std::env::current_exe().unwrap()).unwrap();
    assert_eq!(revision(file).unwrap(), LAUNCHER_REVISION);
}

#[test]
fn reads_split_records_and_rejects_invalid_or_conflicting_revisions() {
    let mut bytes = vec![0; 65536 - 7];
    bytes.extend(image("4294967295"));
    assert_eq!(revision(&bytes[..]).unwrap(), u32::MAX);
    bytes.extend(image("0"));
    assert!(revision(&bytes[..]).is_err());
    for malformed in ["", "+1", "-1", "4294967296", "1x"] {
        assert!(revision(&image(malformed)[..]).is_err());
    }
    assert!(revision(&MARKER[..MARKER.len() - 1]).is_err());
}

#[test]
fn copies_once_replaces_only_older_and_preserves_unrecognized_files() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    let bin = dir.path().join("bin");
    let target = bin.join(FILENAME);
    fs::write(&source, MARKER).unwrap();
    let publish = || publish_to(&bin, &source);
    publish().unwrap();
    assert_eq!(fs::read(&target).unwrap(), MARKER);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            target.metadata().unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
    for number in [LAUNCHER_REVISION, LAUNCHER_REVISION + 1] {
        let other_build = [b"different build".as_slice(), &image(&number.to_string())].concat();
        fs::write(&target, &other_build).unwrap();
        publish().unwrap();
        assert_eq!(fs::read(&target).unwrap(), other_build);
    }
    fs::write(&target, image("0")).unwrap();
    publish().unwrap();
    assert_eq!(fs::read(&target).unwrap(), MARKER);
    fs::write(&target, "not ours").unwrap();
    assert!(publish().is_err());
    assert_eq!(fs::read(&target).unwrap(), b"not ours");
}

#[test]
fn concurrent_registries_publish_one_complete_copy() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    let source = dir.path().join("source");
    fs::write(&source, MARKER).unwrap();
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                start.wait();
                publish_to(&bin, &source).unwrap();
            });
        }
    });
    assert_eq!(fs::read(bin.join(FILENAME)).unwrap(), MARKER);
}

#[cfg(windows)]
#[test]
fn busy_destination_can_be_read_but_failed_replacement_preserves_it() {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join(FILENAME);
    let old = image("0");
    fs::write(&target, &old).unwrap();
    let busy = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(&target)
        .unwrap();
    let source = std::env::current_exe().unwrap();
    assert_eq!(revision(fs::File::open(&target).unwrap()).unwrap(), 0);
    assert!(publish_to(dir.path(), &source).is_err());
    assert_eq!(fs::read(&target).unwrap(), old);
    drop(busy);
    publish_to(dir.path(), &source).unwrap();
    assert_eq!(
        revision(fs::File::open(target).unwrap()).unwrap(),
        LAUNCHER_REVISION
    );
}
