fn main() {
    let args:Vec<_>=std::env::args().skip(1).collect();
    if args==["session","list","--json"] {
        let path=std::env::var("HERDR_CONFIG_PATH").unwrap();
        print!("{}",std::fs::read_to_string(path).unwrap());
    } else if args==["plugin","list","--plugin","herdr-idle-inhibitor","--json"] {
        let path=std::env::var("HERDR_CONFIG_PATH").unwrap()+".plugins";
        let reply = std::fs::read_to_string(&path).unwrap();
        // A registry change after Herdr took its snapshot but before the
        // installer receives it must be visible to the next query.
        let next = format!("{path}.next");
        if std::path::Path::new(&next).exists() && reply.contains("new-commit") {
            std::fs::rename(next, &path).unwrap();
        }
        // A reinstall fixture waits until the worker actually read the old
        // publication before replacing it. Ordinary fixtures have no counter.
        let reads = format!("{path}.reads");
        if std::path::Path::new(&reads).exists() {
            use std::io::Write;
            std::fs::OpenOptions::new().append(true).open(reads).unwrap().write_all(b"+").unwrap();
        }
        print!("{reply}");
    } else if args.len() == 2 && args[0] == "wait-for-lock" {
        // The test can cancel this process if a detached worker never exits.
        let file = std::fs::OpenOptions::new().read(true).write(true).open(&args[1]).unwrap();
        file.lock().unwrap();
    } else {std::process::exit(2);}
}
