use std::{
    fs::{File, OpenOptions},
    io::Write,
    path::Path,
};
pub fn open_log(root: &Path) -> std::io::Result<File> {
    crate::local::private_dir(root)?;
    let path = root.join("monitor.log");
    if std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(std::io::Error::other("log symlink rejected"));
    }
    if std::fs::metadata(&path).is_ok_and(|m| m.len() >= 1024 * 1024) {
        let previous = root.join("monitor.log.1");
        match std::fs::remove_file(&previous) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
        std::fs::rename(&path, previous)?;
    }
    let mut o = OpenOptions::new();
    o.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    o.open(path)
}
// The controller and Linux sleep watcher must follow the same file across
// rotations. A duplicated descriptor would keep writing to the old inode.
#[derive(Clone)]
pub struct Logger {
    root: std::path::PathBuf,
    file: std::sync::Arc<std::sync::Mutex<File>>,
}
impl Logger {
    pub fn new(root: &Path) -> std::io::Result<Self> {
        Ok(Self {
            root: root.into(),
            file: std::sync::Arc::new(std::sync::Mutex::new(open_log(root)?)),
        })
    }
    pub fn transition(&mut self, code: &str) {
        let Ok(mut file) = self.file.lock() else {
            return;
        };
        if file.metadata().is_ok_and(|m| m.len() >= 1024 * 1024)
            && let Ok(f) = open_log(&self.root)
        {
            *file = f;
        }
        let _ = writeln!(file, "{} {}", crate::clock::unix_ms(), code);
    }
}
pub fn sanitize(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() && *c != '\u{7f}')
        .take(512)
        .collect()
}
