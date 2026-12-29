//! Herdr publishes its registry row only after the build command returns.
use super::*;

#[derive(Debug, Clone)]
pub struct Publication {
    pub executable: PathBuf,
    pub digest: String,
    pub plugin_root: PathBuf,
    pub expected_commit: Option<String>,
}
impl Publication {
    fn matches(&self, plugin: &Plugin, linked: bool) -> bool {
        plugin.plugin_id == crate::herdr::discovery::PLUGIN_ID
            && Path::new(&plugin.plugin_root) == self.plugin_root
            && (linked || self.expected_commit.as_deref() == revision(plugin))
    }

    pub fn ready(&self, plugin: &Plugin) -> anyhow::Result<bool> {
        if !plugin.enabled || !self.matches(plugin, false) {
            return Ok(false);
        }
        match fingerprint(&self.executable) {
            Ok(digest) => Ok(digest == self.digest),
            Err(e) if e.downcast_ref::<io::Error>().is_some_and(in_progress) => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub(super) fn target(
        &self,
        plugin: &Plugin,
        checkout: &Path,
        previous: Option<&Plugin>,
    ) -> Option<Self> {
        let root = Path::new(&plugin.plugin_root);
        let built_here = root == checkout
            || cfg!(windows) && std::fs::canonicalize(root).is_ok_and(|p| p == checkout);
        let prior = previous.and_then(revision);
        let linked = built_here && prior.is_none() && revision(plugin).is_none();
        let mut target = self.clone();
        if root != self.plugin_root {
            if !linked && (!built_here || self.expected_commit.is_none()) {
                return None;
            }
            target.plugin_root = root.into();
            target.executable = cache::installed(root);
        } else if prior.is_some() && self.expected_commit.as_deref() == prior {
            // Before publication the previous row can already match both
            // revision and bytes. Require an actual change in Herdr's stamp.
            if previous?.source.as_ref()?.installed_unix_ms?
                == plugin.source.as_ref()?.installed_unix_ms?
            {
                return None;
            }
        }
        target.matches(plugin, linked).then_some(target)
    }

    // A digest mismatch is common while Herdr replaces the checkout. Recheck
    // once per second, immediately on a path or metadata change, and once
    // more on the last eligible poll even if the stamp did not change.
    pub(super) fn file_matches(
        &self,
        last: &mut Option<Sample>,
        stamp: io::Result<Stamp>,
        now: u64,
        remaining: Duration,
    ) -> anyhow::Result<bool> {
        if remaining.is_zero() {
            return Ok(false);
        }
        let stamp = match stamp {
            Ok(s) => s,
            Err(e) if in_progress(&e) => {
                *last = None;
                return Ok(false);
            }
            Err(e) => return Err(e.into()),
        };
        if remaining > Duration::from_millis(100)
            && last
                .as_ref()
                .is_some_and(|s| s.path == self.executable && s.stamp == stamp && now < s.expires)
        {
            return Ok(false);
        }
        let digest = match fingerprint(&self.executable) {
            Ok(value) => value,
            Err(e) if e.downcast_ref::<io::Error>().is_some_and(in_progress) => {
                *last = None;
                return Ok(false);
            }
            Err(e) => return Err(e),
        };
        if digest == self.digest {
            *last = None;
            return Ok(true);
        }
        *last = Some(Sample {
            path: self.executable.clone(),
            stamp,
            digest,
            expires: now.saturating_add(1000),
        });
        Ok(false)
    }
}

fn in_progress(error: &io::Error) -> bool {
    #[cfg(windows)]
    if crate::runtime::update_windows::sharing_violation(error) {
        return true;
    }
    error.kind() == io::ErrorKind::NotFound
}

pub(super) async fn wait(
    base: &Registration,
    checkout: &Path,
    publication: &Publication,
    previous: Option<&Plugin>,
) -> anyhow::Result<Publication> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut last: Option<Sample> = None;
    let poll = Duration::from_millis(100);
    loop {
        tokio::time::sleep(poll).await;
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "installation did not publish the prepared executable"
        );
        let Some(plugin) = installed_plugin(base).await? else {
            continue;
        };
        let Some(target) = publication.target(&plugin, checkout, previous) else {
            continue;
        };
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if !target.file_matches(
            &mut last,
            Stamp::read(&target.executable),
            crate::clock::now_ms(),
            remaining,
        )? {
            continue;
        }
        let Some(current) = installed_plugin(base).await? else {
            continue;
        };
        if Path::new(&current.plugin_root) == target.plugin_root
            && publication.target(&current, checkout, previous).is_some()
        {
            anyhow::ensure!(
                tokio::time::Instant::now() < deadline,
                "installation verification expired"
            );
            // The running owner can miss a brief disable/enable cycle. Report
            // verified bytes even then; only fresh enabled evidence can switch.
            return Ok(target);
        }
    }
}
