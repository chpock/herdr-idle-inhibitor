//! Linux replacement fixture: pass the probes, then fail at a known startup stage.
use std::{
    env, fs,
    os::unix::net::UnixListener,
    path::PathBuf,
    process, thread,
    time::{Duration, Instant},
};

fn main() {
    match env::args().nth(1).as_deref() {
        Some("--version") => println!("herdr-idle-inhibitor 0.1.0"),
        Some("_capabilities") => println!(r#"{{"update_protocol":2}}"#),
        Some("_resume") => {
            let runtime = PathBuf::from(env::var_os("IDLE_TEST_RUNTIME").unwrap());
            let mode = fs::read_to_string(runtime.join("mode")).unwrap();
            if mode == "exit" {
                process::exit(71);
            }
            let lock = fs::File::options()
                .read(true)
                .write(true)
                .open(runtime.join("owner.lock"))
                .unwrap();
            if mode != "unowned" {
                lock.try_lock().unwrap();
            }
            let _listener = match mode.as_str() {
                "bound" => {
                    Some(UnixListener::bind(env::var_os("IDLE_TEST_ENDPOINT").unwrap()).unwrap())
                }
                "unbound" | "unowned" => None,
                _ => panic!("unexpected candidate mode"),
            };
            fs::write(runtime.join("stalled"), process::id().to_string()).unwrap();
            // A failing test must not leave a detached process behind indefinitely.
            let deadline = Instant::now() + Duration::from_secs(20);
            while runtime.is_dir() && !runtime.join("finish").exists() && Instant::now() < deadline
            {
                thread::sleep(Duration::from_millis(20));
            }
        }
        _ => process::exit(77),
    }
}
