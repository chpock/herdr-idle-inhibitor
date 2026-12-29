use super::{
    ipc::{Operation, Reply, query},
    paths::Paths,
};
use crate::herdr::{self, discovery::Registration};
use std::time::Duration;

pub async fn ensure(r: Registration) -> anyhow::Result<Reply> {
    r.validate()?;
    let paths = Paths::get()?;
    let operation = Operation::RegisterAndRefresh {
        registration: r.clone(),
    };
    // Hooks racing a restart wait in their own Herdr process, never in a
    // persistent queue. The replacement is an ordinary singleton start.
    let _gate = super::update::activation_guard(&paths).await?;
    let reply = match query(&paths.endpoint, operation.clone()).await {
        Ok(reply) => reply,
        Err(e) if e.exit == 3 => {
            // A queued hook may outlive the server or an enabled installation.
            herdr::verify_start(&r).await?;
            start(&paths, operation).await?
        }
        Err(e) => anyhow::bail!("monitor activation failed: {}", e.code),
    };
    accepted(reply)
}

fn accepted(reply: Reply) -> anyhow::Result<Reply> {
    if let Some(e) = &reply.error {
        anyhow::bail!("{}: {}", e.code, e.message);
    }
    Ok(reply)
}

async fn start(paths: &Paths, operation: Operation) -> anyhow::Result<Reply> {
    let source = std::env::current_exe()?;
    let image = super::cache::stage(&source, &paths.state)?;
    let mut command = super::process::detached(&image.path, paths)?;
    command
        .arg("_serve")
        .env("HERDR_IDLE_INHIBITOR_SOURCE_EXE", source);
    let mut child = command.spawn()?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        match query(&paths.endpoint, operation.clone()).await {
            Ok(reply) => return Ok(reply),
            Err(e) if e.exit == 3 => (),
            Err(e) => anyhow::bail!("monitor activation failed: {}", e.code),
        }
        // A race loser can have exited while the winner becomes ready.
        if child.try_wait()?.is_some() && tokio::time::Instant::now() >= deadline {
            anyhow::bail!("monitor startup failed");
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "monitor startup deadline expired"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
