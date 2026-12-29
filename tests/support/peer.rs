//! Independent wire peers for the monitor and Herdr. Fixtures read a single
//! bounded JSON line without using the client's framing or protocol decoder.
use interprocess::local_socket::{
    ListenerOptions, Name,
    tokio::{Listener, Stream, prelude::*},
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

pub fn name(endpoint: &str) -> Name<'_> {
    #[cfg(unix)]
    {
        endpoint
            .to_fs_name::<interprocess::local_socket::GenericFilePath>()
            .unwrap()
    }
    #[cfg(windows)]
    {
        endpoint
            .to_ns_name::<interprocess::local_socket::GenericNamespaced>()
            .unwrap()
    }
}

pub fn listen(endpoint: &str) -> Listener {
    #[cfg(windows)]
    std::fs::write(endpoint, format!("{}:1", std::process::id())).unwrap();
    ListenerOptions::new()
        .name(name(endpoint))
        .create_tokio()
        .unwrap()
}

pub async fn read<T: serde::de::DeserializeOwned>(stream: &mut Stream) -> Option<T> {
    let mut line = Vec::new();
    let mut reader = BufReader::new(stream.take(1024 * 1024 + 1));
    if reader.read_until(b'\n', &mut line).await.unwrap() == 0 {
        return None;
    }
    assert_eq!(
        line.last(),
        Some(&b'\n'),
        "truncated or oversized fixture frame"
    );
    Some(serde_json::from_slice(&line).unwrap())
}
