//! Herdr runs the build command before it updates its registry. The cached
//! helper may observe that publication, but does not choose a running image.
use super::*;

/// A local scan was already performed against the installed file. Do not
/// wait for a displaced path to come back or probe a different executable
/// under that name. In particular, a move is not a failed launch.
pub(super) async fn current(plan: &Plan, scan: &Scan) -> anyhow::Result<Option<String>> {
    let first = scan_target(plan, scan).await?;
    if first.as_ref() != Some(&plan.publication.digest) {
        return Ok(first);
    }
    // The installed executable must be runnable under the local execution
    // policy. Its probes can outlive the file or Herdr's enable decision.
    let probe = check_candidate(&plan.candidate, &plan.publication.executable).await;
    let current = scan_target(plan, scan).await?;
    if current.as_ref() == Some(&plan.publication.digest) {
        probe.context(RejectedImage)?;
    }
    Ok(current)
}

async fn scan_target(plan: &Plan, scan: &Scan) -> anyhow::Result<Option<String>> {
    let Some(plugin) = registry(plan).await? else {
        return Ok(None);
    };
    if !plugin.enabled || Path::new(&plugin.plugin_root) != plan.publication.plugin_root {
        return Ok(None);
    }
    // The registry can change from linked to GitHub while a worker waits.
    // Only an installer-confirmed digest can authorize those bytes.
    if plugin
        .source
        .is_some_and(|source| source.resolved_commit.is_some())
        && scan.deferred.as_ref() != Some(&plan.publication.digest)
    {
        return Ok(None);
    }
    let source = &plan.publication.executable;
    match fingerprint(source) {
        // Different bytes end a deferred check. A file that is temporarily
        // unavailable provides no new baseline and must leave it pending.
        Ok(digest) => Ok(Some(digest)),
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(publication_in_progress) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

async fn registry(plan: &Plan) -> anyhow::Result<Option<Plugin>> {
    if plan.direct {
        endpoint_plugin(&plan.base.endpoint).await
    } else {
        installed_plugin(&plan.base).await
    }
}

pub(super) fn require_revision(
    plugin: Option<&Plugin>,
    revision: Option<&str>,
) -> anyhow::Result<()> {
    // A failed git lookup is not evidence that a managed install is a link.
    if plugin
        .and_then(|p| p.source.as_ref())
        .is_some_and(|s| s.resolved_commit.is_some())
    {
        anyhow::ensure!(
            revision.is_some_and(|rev| !rev.is_empty()),
            "cannot determine the Git revision of the prepared checkout"
        );
    }
    Ok(())
}

/// Take the destination and stamp together, under update.lock and before
/// ready.json lets Herdr publish. A preceding installer can change either
/// while this one's executable is being staged or waiting for the lock.
pub(super) async fn capture_destination(plan: &mut Plan) -> anyhow::Result<()> {
    let installed = registry(plan).await?;
    require_revision(
        installed.as_ref(),
        plan.publication.expected_commit.as_deref(),
    )?;
    plan.discover_root = installed.is_none();
    if let Some(plugin) = installed {
        plan.base.plugin_root = plugin.plugin_root.into();
        plan.publication
            .plugin_root
            .clone_from(&plan.base.plugin_root);
        plan.publication.executable = super::super::cache::installed(&plan.base.plugin_root);
        plan.previous_source = plugin.source;
    }
    Ok(())
}

pub(super) async fn wait(
    plan: &mut Plan,
    owner: Option<&Owner>,
    requests: &mut Vec<Registration>,
) -> anyhow::Result<bool> {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(plan.timeout_ms);
    let check_deadline = || -> anyhow::Result<()> {
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "installation did not publish the prepared executable"
        );
        Ok(())
    };
    let (tx, mut incoming) = tokio::sync::mpsc::channel(16);
    let listener = async {
        if let Some(owner) = owner {
            let _ = owner.serve(tx).await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    tokio::pin!(listener);
    let mut last_mismatch = None;
    let mut poll = tokio::time::interval(PUBLICATION_POLL);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = poll.tick() => {
                check_deadline()?;
                if let Some(plugin) = registry(plan).await?
                    && let Some(target) = plan.publication.registered_target(
                        &plugin, plan.source_root.as_deref(), plan.discover_root,
                        plan.previous_source.as_ref(),
                    )
                {
                    let stamp = Stamp::read(&target.executable);
                    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if target.file_matches(&mut last_mismatch, stamp, crate::clock::now_ms(), remaining)? {
                        check_deadline()?;
                        // Reading the installed image can outlive an enable
                        // decision or a move. Bind the verdict to a fresh row
                        // for the checkout whose bytes we just verified.
                        let Some(current) = registry(plan).await? else { continue };
                        check_deadline()?;
                        if Path::new(&current.plugin_root) != target.plugin_root
                            || plan.publication.registered_target(
                                &current, plan.source_root.as_deref(), plan.discover_root,
                                plan.previous_source.as_ref(),
                            ).is_none() {
                            continue;
                        }
                        plan.base.plugin_root = target.plugin_root.clone();
                        plan.publication = target;
                        return Ok(current.enabled);
                    }
                }
                check_deadline()?;
            }
            _ = &mut listener => anyhow::bail!("update listener stopped"),
            Some(message) = incoming.recv() => {
                // A temporary listener has no live state to acknowledge.
                // Closing the connection leaves status unavailable, not idle.
                if let Operation::RegisterAndRefresh { registration } = message.request.operation
                    && registration.validate().is_ok() && !requests.contains(&registration) {
                    requests.push(registration);
                }
            },
        }
    }
}
