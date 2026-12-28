//! Execute the current monitor's decision. Neither Herdr's build command
//! nor an earlier file scan is authority to terminate a running monitor.
use super::*;
use ipc::UpdateDecision;

struct Live {
    instance: String,
    image: Binary,
    state: Handoff,
}

impl Live {
    async fn get(paths: &Paths) -> anyhow::Result<Option<Self>> {
        let reply = match ipc::query(&paths.endpoint, Operation::GetStatus { details: true }).await
        {
            Ok(reply) => reply,
            Err(e) if e.exit == 3 => return Ok(None),
            Err(e) => anyhow::bail!("cannot coordinate monitor update: {}", e.code),
        };
        let instance = reply.status["monitor"]["instance_id"]
            .as_str()
            .context("missing monitor identity")?
            .to_owned();
        let info = runtime_info(reply, paths)?;
        let image = Binary {
            path: info.executable.clone(),
            digest: info.digest.clone(),
        };
        Ok(Some(Self {
            instance,
            image,
            state: Handoff::captured(info),
        }))
    }

    async fn query(&self, operation: Operation) -> anyhow::Result<ipc::Reply> {
        let reply = ipc::query(&self.state.paths.endpoint, operation)
            .await
            .map_err(|e| anyhow::anyhow!("update control query failed: {}", e.code))?;
        anyhow::ensure!(reply.error.is_none(), "monitor rejected update request");
        anyhow::ensure!(
            reply.status["monitor"]["instance_id"] == self.instance,
            "monitor changed during handover"
        );
        Ok(reply)
    }

    /// Only the final response transfers responsibility for recovery. A
    /// registration or Pause accepted after the notice is part of it too.
    async fn transfer(&mut self, snapshot: ipc::Reply, candidate: &Binary) -> anyhow::Result<()> {
        let publication_id = snapshot.update.map(|_| snapshot.request_id.clone());
        if !self
            .image
            .path
            .starts_with(self.state.paths.state.join("bin"))
        {
            let cached = super::super::cache::stage(&self.image.path, &self.state.paths.state)?;
            anyhow::ensure!(
                cached.digest == self.image.digest,
                "previous executable changed"
            );
            self.image = cached;
        }
        verify_image(&self.image).context("previous executable cannot be restored")?;
        check_recovery(
            snapshot,
            &self.state.paths,
            &self.image,
            Some(&candidate.digest),
        )?;
        let reply = self
            .query(Operation::TakeHandoff {
                instance_id: self.instance.clone(),
                publication_id,
            })
            .await?;
        self.capture(reply)
    }

    fn capture(&mut self, reply: ipc::Reply) -> anyhow::Result<()> {
        let current = runtime_info(reply, &self.state.paths)?;
        anyhow::ensure!(
            current.digest == self.image.digest,
            "monitor changed during handover"
        );
        self.state = Handoff::captured(current);
        Ok(())
    }
}

// A build can run with a different XDG_STATE_HOME. The owner selects the
// cache location. Never recopy a verified candidate within the same cache.
fn in_owner_cache(candidate: &mut Binary, paths: &Paths) -> anyhow::Result<()> {
    let bin = paths.state.join("bin");
    let cache_dir = bin.join(&candidate.digest);
    if candidate.path == cache_dir.join(super::super::cache::FILENAME) {
        crate::local::private_dir(&paths.state)?;
        crate::local::private_dir(&bin)?;
        crate::local::private_dir(&cache_dir)?;
        verify_image(candidate)?;
    } else {
        let staged = super::super::cache::stage(&candidate.path, &paths.state)?;
        anyhow::ensure!(
            staged.digest == candidate.digest,
            "replacement cache identity changed"
        );
        *candidate = staged;
    }
    Ok(())
}

/// Reserve the checkout during Herdr's build. Cached owners keep serving
/// hooks; only a first install or an already released checkout needs the
/// temporary listener. There is no replacement decision in this phase.
async fn install(
    plan: &mut Plan,
    directory: &Path,
    live: &mut Option<Live>,
    rollback: &mut Option<(Binary, Handoff)>,
    requests: &mut Vec<Registration>,
) -> anyhow::Result<bool> {
    if let Some(mut owner) = live.take() {
        plan.paths = owner.state.paths.clone();
        in_owner_cache(&mut plan.candidate, &plan.paths)?;
        if owner.image.path.starts_with(plan.paths.state.join("bin")) {
            *live = Some(owner);
        } else {
            let snapshot = owner.query(Operation::GetStatus { details: true }).await?;
            owner.transfer(snapshot, &plan.candidate).await?;
            *rollback = Some((owner.image, owner.state));
        }
    }
    let listener = if live.is_none() {
        Some(claim_after_stop(&plan.paths).await?)
    } else {
        None
    };
    #[cfg(windows)]
    if !plan.discover_root {
        super::super::update_windows::close_installed_clients(std::slice::from_ref(
            &plan.publication.executable,
        ))
        .await?;
    }
    write_json(&directory.join("ready.json"), &true)?;
    report(format_args!("ready for installation publication"));
    publication::wait(plan, listener.as_ref(), requests).await
}

pub(super) async fn run(
    plan: &mut Plan,
    directory: &Path,
    rollback: &mut Option<(Binary, Handoff)>,
) -> anyhow::Result<Option<Selection>> {
    if plan.scan.is_none() {
        check_candidate(&plan.candidate, &plan.candidate.path).await?;
        if plan.source_root.is_some() {
            publication::capture_destination(plan).await?;
        }
    }
    let mut live = Live::get(&plan.paths).await?;
    let mut requests = Vec::new();
    let mut checked = None;
    let enabled = if let Some(scan) = &plan.scan {
        // A waiting scan cannot make a decision on behalf of a successor.
        let Some(owner) = &live else { return Ok(None) };
        if owner.instance != scan.instance_id
            || scan.deferred.as_ref()
                != owner
                    .state
                    .deferred_updates
                    .get(&plan.publication.plugin_root)
        {
            return Ok(None);
        }
        // A scan may retry an existing notice, never create one. If the
        // source is disabled, leave its baseline and any notice intact.
        let Some(digest) = publication::current(plan, scan).await? else {
            return Ok(None);
        };
        let result = Operation::ScanChecked {
            instance_id: owner.instance.clone(),
            root_key: plan.base.root_key(),
            plugin_root: plan.publication.plugin_root.clone(),
            digest: digest.clone(),
            deferred: scan.deferred.clone(),
        };
        if digest != plan.candidate.digest {
            if scan.deferred.is_some() {
                owner.query(result).await?;
            }
            return Ok(None);
        }
        checked = Some(result);
        true
    } else {
        install(plan, directory, &mut live, rollback, &mut requests).await?
    };
    report(format_args!(
        "installation publication verified at {}",
        plan.publication.plugin_root.display()
    ));
    if enabled && live.is_none() {
        verify_image(&plan.candidate)?;
    }
    let existing_session = live.is_some() || rollback.is_some();
    let mut keep = None;
    let mut boot = if let Some(mut owner) = live {
        let notice = checked.unwrap_or_else(|| Operation::UpdatePublished {
            instance_id: owner.instance.clone(),
            plugin_root: plan.publication.plugin_root.clone(),
            digest: plan.candidate.digest.clone(),
            enabled,
        });
        let reply = match owner.query(notice).await {
            Ok(reply) => reply,
            // No transfer was requested. Only an independently confirmed
            // exit permits restarting the previous image for this session.
            Err(_)
                if (!enabled || owner.image.digest == plan.candidate.digest)
                    && Owner::claim(plan.paths.clone())?.is_some() =>
            {
                if !enabled {
                    return Ok(Some(deferred(
                        plan,
                        Some(owner.image),
                        owner.state,
                        requests,
                    )));
                }
                return selected(plan, directory, owner.state, requests, true, None)
                    .await
                    .map(Some);
            }
            Err(error) => return Err(error),
        };
        match reply
            .update
            .context("monitor did not authorize an update action")?
        {
            UpdateDecision::Replace => {
                anyhow::ensure!(enabled, "disabled publication cannot replace a monitor");
                verify_image(&plan.candidate)?;
                owner.transfer(reply, &plan.candidate).await?;
                *rollback = Some((owner.image, owner.state.clone()));
                drop(claim_after_stop(&plan.paths).await?);
            }
            UpdateDecision::Keep if plan.scan.is_some() => return Ok(None),
            UpdateDecision::Keep => {
                owner.capture(reply)?;
                keep = Some(owner.image);
            }
            UpdateDecision::Defer => {
                owner.capture(reply)?;
                return Ok(Some(deferred(
                    plan,
                    Some(owner.image),
                    owner.state,
                    requests,
                )));
            }
        }
        owner.state
    } else {
        let state = match rollback {
            Some((_, state)) => state.clone(),
            None => Handoff::initial(plan.paths.clone(), DesktopSession::from(&plan.base)),
        };
        if !enabled {
            let previous = rollback.take().map(|(image, _)| image);
            let mut selection = deferred(plan, previous, state, requests);
            // Do not strand an enabled installation behind a busy queue writer.
            // Recheck the recipient again at delivery, as for any other launch.
            activate(&selection.launch, &mut selection.boot, directory).await?;
            return Ok(Some(selection));
        }
        state
    };
    if rollback
        .as_ref()
        .is_some_and(|(old, _)| old.digest != plan.candidate.digest)
    {
        boot.deferred_updates.clear();
    }
    selected(plan, directory, boot, requests, existing_session, keep)
        .await
        .map(Some)
}

async fn selected(
    plan: &Plan,
    directory: &Path,
    mut boot: Handoff,
    mut requests: Vec<Registration>,
    existing_session: bool,
    keep: Option<Binary>,
) -> anyhow::Result<Selection> {
    requests.retain(|r| !boot.registrations.contains(r));
    let mut discovered = if plan.direct {
        Vec::new()
    } else {
        plan.base.running_registrations().await?
    };
    // Only discovery can supply the initial desktop here. A hook can outlive
    // its server; verify it at delivery, just like a request from disk.
    // Never replace a previous owner's desktop with the installer's.
    let mut required = existing_session;
    if !existing_session
        && let Some(first) = discovered.iter().find(|r| checked_endpoint(r).is_ok())
    {
        boot.session = DesktopSession::from(first);
        required = true;
    }
    discovered.retain(|r| !boot.registrations.contains(r));
    let (image, initial) = if let Some(running) = keep {
        (running, Activation::Running)
    } else {
        boot.source = Some(plan.publication.executable.clone());
        let state = if required {
            let id = spawn_monitor(&plan.candidate, &boot, directory)
                .await
                .context(RejectedImage)?;
            if existing_session {
                Activation::Running
            } else {
                Activation::FirstSession(id)
            }
        } else {
            Activation::AwaitingFirstSession
        };
        (plan.candidate.clone(), state)
    };
    Ok(Selection {
        launch: Launch::Selected { image, initial },
        boot,
        requests,
        discovered,
    })
}

fn deferred(
    plan: &Plan,
    previous: Option<Binary>,
    boot: Handoff,
    requests: Vec<Registration>,
) -> Selection {
    let publisher = DisabledSource {
        key: plan.base.root_key(),
        directory: plan.publication.plugin_root.clone(),
    };
    Selection {
        launch: Launch::Disabled {
            previous,
            publisher,
        },
        boot,
        requests,
        discovered: Vec::new(),
    }
}
