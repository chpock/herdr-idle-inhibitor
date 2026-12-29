#[path = "support/tempdir.rs"]
mod fixtures;
#[path = "support/peer.rs"]
mod peer;

use herdr_idle_inhibitor::runtime::{
    ipc::{self, Operation},
    paths::Paths,
    singleton::Owner,
};

#[tokio::test]
async fn full_registration_request_preserves_the_herdr_socket_identity() {
    use herdr_idle_inhibitor::herdr::{discovery::Registration, protocol::SocketId};

    let dir = fixtures::tempdir();
    let endpoint = dir.path().join("herdr.sock").display().to_string();
    let _server = peer::listen(&endpoint);
    #[cfg(windows)]
    {
        // Unix nanoseconds need more than 32 bits and must not wrap on input.
        std::fs::write(&endpoint, format!("123:{}", u128::from(u64::MAX) + 1)).unwrap();
        assert_eq!(
            SocketId::read(&endpoint).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        std::fs::write(&endpoint, "123:1798566000000000001").unwrap();
    }
    let mut registration = Registration::for_root(
        std::env::current_exe().unwrap(),
        dir.path().to_owned(),
        endpoint,
    )
    .unwrap();
    registration.socket_id = Some(SocketId::read(&registration.endpoint).unwrap());

    // Decoding Registration alone bypasses the tagged operation used by the monitor.
    let request = ipc::Request {
        protocol_version: 1,
        request_id: "register".into(),
        operation: Operation::RegisterAndRefresh {
            registration: registration.clone(),
        },
    };
    let frame = serde_json::to_vec(&request).unwrap();
    let received: ipc::Request = serde_json::from_slice(&frame).unwrap();
    let Operation::RegisterAndRefresh {
        registration: actual,
    } = received.operation
    else {
        panic!("not a registration");
    };
    assert_eq!(actual, registration);
}

#[tokio::test]
async fn lock_inode_survives_and_loser_cannot_remove_socket() {
    let dir = fixtures::tempdir();
    let endpoint = dir
        .path()
        .join("control.sock")
        .to_string_lossy()
        .into_owned();
    let paths = Paths {
        config: dir.path().join("config.toml"),
        state: dir.path().join("logs"),
        runtime: dir.path().join("runtime"),
        endpoint,
    };
    let owner = Owner::claim(paths.clone()).unwrap().unwrap();
    assert!(Owner::claim(paths.clone()).unwrap().is_none());
    let lock = std::fs::metadata(paths.runtime.join("owner.lock")).unwrap();
    drop(owner);
    assert!(paths.runtime.join("owner.lock").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            lock.ino(),
            std::fs::metadata(paths.runtime.join("owner.lock"))
                .unwrap()
                .ino()
        );
    }
    #[cfg(windows)]
    let _ = lock;
    drop(Owner::claim(paths).unwrap().unwrap());
}
#[cfg(unix)]
#[tokio::test]
async fn unsafe_socket_substitution_is_not_deleted() {
    use std::os::unix::fs::symlink;
    let dir = fixtures::tempdir();
    let socket = dir.path().join("not-a-socket");
    let target = dir.path().join("target");
    std::fs::write(&target, "valuable").unwrap();
    symlink(&target, &socket).unwrap();
    let p = Paths {
        config: dir.path().join("config"),
        state: dir.path().join("logs"),
        runtime: dir.path().join("runtime"),
        endpoint: socket.to_string_lossy().into_owned(),
    };
    assert!(Owner::claim(p).is_err());
    assert_eq!(std::fs::read_to_string(target).unwrap(), "valuable");
    assert!(
        std::fs::symlink_metadata(socket)
            .unwrap()
            .file_type()
            .is_symlink()
    );
}
#[tokio::test]
async fn malformed_and_empty_responses_are_not_empty_work() {
    use interprocess::local_socket::tokio::prelude::*;
    use tokio::io::AsyncWriteExt;
    let dir = fixtures::tempdir();
    for (data, code) in [(b"".as_slice(), 3), (b"{}", 5), (b"{}\n", 5)] {
        let endpoint = dir
            .path()
            .join(format!("{}.sock", uuid::Uuid::new_v4()))
            .to_string_lossy()
            .into_owned();
        let listener = peer::listen(&endpoint);
        tokio::spawn(async move {
            let mut s = listener.accept().await.unwrap();
            let _: ipc::Request = peer::read(&mut s).await.unwrap();
            s.write_all(data).await.unwrap();
        });
        assert_eq!(
            ipc::query(&endpoint, Operation::GetStatus { details: false })
                .await
                .unwrap_err()
                .exit,
            code
        );
    }
}
