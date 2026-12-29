//! Herdr 0.9.3 moves the old checkout as soon as the build command exits.
//! Give this registry's popups time to notice update.lock. Another registry
//! can use the very same executable, so never identify clients by image path.
use std::{io, path::Path, time::Duration};

pub(super) fn sharing_violation(error: &io::Error) -> bool {
    use windows_sys::Win32::Foundation::{ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION};
    matches!(
        error.raw_os_error().map(|e| e as u32),
        Some(ERROR_LOCK_VIOLATION | ERROR_SHARING_VIOLATION)
    )
}

pub(super) async fn wait_for_release(image: &Path) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        // Opening for write (without truncation) detects a mapped executable.
        // A missing image is normal when repairing an incomplete installation.
        match std::fs::OpenOptions::new().write(true).open(image) {
            Ok(_) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) if sharing_violation(&e) || e.kind() == io::ErrorKind::PermissionDenied => {
                anyhow::ensure!(
                    tokio::time::Instant::now() < deadline,
                    "installed executable is busy or not writable; close its popups and retry: {e}"
                );
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(e) => return Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Child, Command, Stdio};
    struct Children(Vec<Child>);
    impl Drop for Children {
        fn drop(&mut self) {
            for child in &mut self.0 {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
    fn ready(mut stdout: std::process::ChildStdout) {
        use std::io::Read;
        // Bound the pipe read, not the time the executable holds its image.
        // On failure the Children guard closes the pipe by reaping the child.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut signal = [0; 5];
            let _ = tx.send(stdout.read_exact(&mut signal).map(|()| signal));
        });
        let signal = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("native fixture startup deadline expired")
            .expect("fixture closed stdout before it was ready");
        assert_eq!(&signal, b"ready");
    }
    #[tokio::test]
    async fn replacement_waits_for_cooperative_exit_without_closing_other_clients() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("installed");
        let cache = dir.path().join("private-cache");
        let unrelated = dir.path().join("unrelated");
        for path in [&root, &cache, &unrelated] {
            std::fs::create_dir(path).unwrap();
        }
        let image = root.join("herdr-idle-inhibitor.exe");
        assert!(
            Command::new("rustc")
                .args(["tests/support/hold_image.rs", "-o"])
                .arg(&image)
                .status()
                .unwrap()
                .success()
        );
        let mut children = Children(vec![]);
        for (index, folder) in [&root, &cache, &unrelated].into_iter().enumerate() {
            let executable = folder.join("herdr-idle-inhibitor.exe");
            if index != 0 {
                std::fs::copy(&image, &executable).unwrap();
            }
            children.0.push(
                Command::new(executable)
                    .current_dir(folder)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap(),
            );
            ready(children.0[index].stdout.take().unwrap());
        }
        let moved = dir.path().join("replacement");
        assert!(
            std::fs::rename(&root, &moved).is_err(),
            "fixture must really lock the checkout directory"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(200), wait_for_release(&image))
                .await
                .is_err()
        );
        assert!(children.0[0].try_wait().unwrap().is_none());
        drop(children.0[0].stdin.take());
        wait_for_release(&image).await.unwrap();
        assert!(children.0[0].wait().unwrap().success());
        assert!(
            children.0[1].try_wait().unwrap().is_none(),
            "cached monitor must not be terminated"
        );
        assert!(
            children.0[2].try_wait().unwrap().is_none(),
            "unrelated same-user image must not be terminated"
        );
        std::fs::rename(&root, &moved).unwrap();
    }
}
