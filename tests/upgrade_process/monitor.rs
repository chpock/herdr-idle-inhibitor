//! The monitor is detached by the installed hook, not a child we can waitpid.
//! Keep it alive through the test and stop it before removing its cached image.
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::{io, time::Duration};

pub struct Monitor {
    #[cfg(unix)]
    exit: OwnedFd,
    #[cfg(target_os = "macos")]
    pid: libc::pid_t,
    #[cfg(windows)]
    handle: std::os::windows::io::OwnedHandle,
}

impl Monitor {
    pub fn track(pid: u32) -> Self {
        assert_ne!(pid, 0);
        #[cfg(unix)]
        {
            let pid: libc::pid_t = pid.try_into().unwrap();
            #[cfg(target_os = "linux")]
            // SAFETY: the syscall takes a positive PID and zero flags.
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) as i32 };
            #[cfg(target_os = "macos")]
            // SAFETY: kqueue takes no arguments and returns a new descriptor.
            let fd = unsafe { libc::kqueue() };
            assert!(
                fd >= 0,
                "tracking monitor {pid}: {}",
                io::Error::last_os_error()
            );
            // SAFETY: the successful call above transferred ownership to us.
            let exit = unsafe { OwnedFd::from_raw_fd(fd) };
            #[cfg(target_os = "macos")]
            {
                // Register while the monitor is live, before triggering a
                // restart. NOTE_EXITSTATUS would require a child process.
                let change = libc::kevent {
                    ident: pid as usize,
                    filter: libc::EVFILT_PROC,
                    flags: libc::EV_ADD,
                    fflags: libc::NOTE_EXIT,
                    data: 0,
                    udata: std::ptr::null_mut(),
                };
                // SAFETY: one valid change; no event output buffer requested.
                let rc = unsafe {
                    libc::kevent(fd, &change, 1, std::ptr::null_mut(), 0, std::ptr::null())
                };
                assert_eq!(
                    rc,
                    0,
                    "watching monitor {pid}: {}",
                    io::Error::last_os_error()
                );
            }
            Self {
                exit,
                #[cfg(target_os = "macos")]
                pid,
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

    #[cfg(unix)]
    fn exited(&self, timeout: Duration) -> io::Result<bool> {
        use herdr_idle_inhibitor::clock;
        // A pidfd and a kqueue watching just NOTE_EXIT both become readable
        // on exit. Don't consume the event: Drop must see it too.
        let mut event = libc::pollfd {
            fd: self.exit.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let mut remaining = i32::try_from(timeout.as_millis()).unwrap();
        let deadline = clock::now_ms() + remaining as u64;
        loop {
            // SAFETY: event is writable for one entry and self owns the fd.
            match unsafe { libc::poll(&mut event, 1, remaining) } {
                0 => return Ok(false),
                1 if event.revents & libc::POLLIN != 0 => return Ok(true),
                1 => {
                    return Err(io::Error::other(format!(
                        "unexpected process events: {}",
                        event.revents
                    )));
                }
                _ => {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error);
                    }
                    // Unrelated children can signal SIGCHLD during this wait.
                    remaining = deadline.saturating_sub(clock::now_ms()) as i32;
                }
            }
        }
    }

    #[cfg(windows)]
    fn exited(&self, timeout: Duration) -> io::Result<bool> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::{
            Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
            System::Threading::WaitForSingleObject,
        };
        let millis = timeout.as_millis().try_into().unwrap();
        // SAFETY: the owned handle remains open for the duration of the wait.
        match unsafe { WaitForSingleObject(self.handle.as_raw_handle(), millis) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            _ => Err(io::Error::last_os_error()),
        }
    }

    fn terminate(&self) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        // SAFETY: signal only the process referenced by our open pidfd, even
        // if a new monitor has already reused the same PID.
        let failed = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.exit.as_raw_fd(),
                libc::SIGKILL,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            ) != 0
        };
        #[cfg(target_os = "macos")]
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
        assert!(!self.exited(Duration::ZERO).unwrap());
        self.terminate().unwrap();
        self.wait_for_exit(Duration::from_secs(5));
    }

    pub fn wait_for_exit(&self, timeout: Duration) {
        assert!(self.exited(timeout).unwrap(), "monitor did not exit");
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        let stopped = self.exited(Duration::ZERO).and_then(|done| {
            if done {
                return Ok(true);
            }
            // A normal exit can race with cleanup. Confirm it even if the
            // process was already gone by the time we tried to stop it.
            let signal = self.terminate();
            if self.exited(Duration::from_secs(5))? {
                return Ok(true);
            }
            signal.map(|()| false)
        });
        if !std::thread::panicking() {
            assert!(stopped.unwrap(), "monitor did not exit during cleanup");
        }
    }
}
