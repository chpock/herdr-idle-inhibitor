//! The monitor is detached by the installed hook, not a child we can waitpid.
//! Keep it alive through the test and stop it before removing its cached image.
use std::time::{Duration, Instant};

pub struct Monitor {
    #[cfg(unix)]
    pid: libc::pid_t,
    #[cfg(windows)]
    handle: std::os::windows::io::OwnedHandle,
}

impl Monitor {
    pub fn track(pid: u32) -> Self {
        assert_ne!(pid, 0);
        #[cfg(unix)]
        {
            Self {
                pid: pid.try_into().unwrap(),
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::FromRawHandle;
            use windows_sys::Win32::System::Threading::{
                OpenProcess, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
            };
            // Retain the original process object across replacement, even if
            // Windows subsequently assigns its numeric ID to another process.
            let raw = unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, 0, pid) };
            assert!(
                !raw.is_null(),
                "OpenProcess({pid}): {}",
                std::io::Error::last_os_error()
            );
            // SAFETY: OpenProcess returned a new, non-null handle that we own.
            Self {
                handle: unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(raw) },
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn running(&self) -> bool {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{}/stat", self.pid)) else {
            return false;
        };
        let (_, fields) = stat.rsplit_once(") ").expect("invalid process stat");
        !matches!(fields.split_whitespace().next(), Some("Z" | "X"))
    }

    #[cfg(target_os = "macos")]
    fn running(&self) -> bool {
        // A signal-zero probe would count zombies as live monitors.
        let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
        let size = size_of::<libc::proc_bsdinfo>() as i32;
        // SAFETY: the supplied buffer is writable for `size` bytes. Only a
        // complete PROC_PIDTBSDINFO result initializes the structure.
        unsafe {
            let n = libc::proc_pidinfo(
                self.pid,
                libc::PROC_PIDTBSDINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            );
            n == size && info.assume_init().pbi_status != libc::SZOMB
        }
    }

    #[cfg(windows)]
    fn running(&self) -> bool {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::{
            Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
            System::Threading::WaitForSingleObject,
        };
        // SAFETY: the owned handle remains open for the duration of the wait.
        match unsafe { WaitForSingleObject(self.handle.as_raw_handle(), 0) } {
            WAIT_OBJECT_0 => false,
            WAIT_TIMEOUT => true,
            _ => panic!("waiting for monitor: {}", std::io::Error::last_os_error()),
        }
    }

    fn terminate(&self) -> std::io::Result<()> {
        #[cfg(unix)]
        // SAFETY: track accepts only a positive PID from this fixture's status.
        let failed = unsafe { libc::kill(self.pid, libc::SIGKILL) != 0 };
        #[cfg(windows)]
        let failed = {
            use std::os::windows::io::AsRawHandle;
            // SAFETY: the retained process handle has PROCESS_TERMINATE access.
            unsafe {
                windows_sys::Win32::System::Threading::TerminateProcess(
                    self.handle.as_raw_handle(),
                    1,
                ) == 0
            }
        };
        if failed {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    pub fn crash(&self) {
        assert!(self.running());
        self.terminate().unwrap();
        self.wait_for_exit(Duration::from_secs(5));
    }

    pub fn wait_for_exit(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while self.running() {
            assert!(Instant::now() < deadline, "monitor did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        if self.running() && self.terminate().is_ok() && !std::thread::panicking() {
            self.wait_for_exit(Duration::from_secs(5));
        }
    }
}
