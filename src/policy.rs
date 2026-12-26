use crate::model::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub desired: bool,
    pub reason: String,
    pub release_in_ms: Option<u64>,
    pub retention_remaining_ms: Option<u64>,
}
impl Decision {
    pub fn off(reason: &str) -> Self {
        Self {
            desired: false,
            reason: reason.into(),
            release_in_ms: None,
            retention_remaining_ms: None,
        }
    }
}
#[derive(Debug, Default)]
pub struct Policy {
    normal_deadline: Option<u64>,
    witnessed_work: bool,
    // Several servers may finish during the same clock tick. Track how many
    // have reported that end, not a separate timer for every server.
    ending_seen: Option<(u64, usize)>,
}
impl Policy {
    pub(crate) fn starts_work(&self, observation: &Observation) -> bool {
        observation.work == Work::Working && !self.witnessed_work
    }

    #[allow(clippy::too_many_arguments)]
    pub fn evaluate(
        &mut self,
        o: &Observation,
        servers: &[ServerObservation],
        now: u64,
        paused: bool,
        eligible_to_acquire: bool,
        owned: bool,
        release_secs: u64,
    ) -> Decision {
        self.evaluate_borrowed(
            o,
            servers.iter(),
            now,
            paused,
            eligible_to_acquire,
            owned,
            release_secs,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn evaluate_borrowed<'a>(
        &mut self,
        o: &Observation,
        servers: impl Iterator<Item = &'a ServerObservation>,
        now: u64,
        paused: bool,
        eligible_to_acquire: bool,
        owned: bool,
        release_secs: u64,
    ) -> Decision {
        if paused {
            *self = Self::default();
            return Decision::off("paused");
        }
        if !eligible_to_acquire && !owned {
            *self = Self::default();
            return Decision::off("ineligible");
        }
        let mut latest_end = None;
        let mut retained_until = None;
        for s in servers {
            if let Some(end) = s.ended_at {
                latest_end = Some(match latest_end {
                    Some((last, count)) if last == end => (last, count + 1),
                    Some(previous) if previous.0 > end => previous,
                    _ => (end, 1),
                });
            }
            if owned && o.work != Work::Working {
                retained_until = retained_until.max(s.retention_until());
            }
        }
        if o.work == Work::Working {
            self.normal_deadline = None;
            self.witnessed_work = true;
            self.ending_seen = latest_end;
            return Decision {
                desired: true,
                reason: "working".into(),
                release_in_ms: None,
                retention_remaining_ms: None,
            };
        }
        if let Some(end) = retained_until.filter(|t| *t > now) {
            // A different server completing is not the end of the last retained work.
            // Consume that event now; retention expiry must not later manufacture grace.
            self.ending_seen = latest_end;
            self.normal_deadline = None;
            return Decision {
                desired: true,
                reason: "observation_grace".into(),
                release_in_ms: None,
                retention_remaining_ms: Some(end - now),
            };
        }
        // A smaller count at the same time still supports the deadline.
        // Only withdrawal of its last source cancels it.
        if latest_end.map(|(t, _)| t) < self.ending_seen.map(|(t, _)| t) {
            self.normal_deadline = None;
        }
        if owned && self.witnessed_work && latest_end > self.ending_seen {
            // Anchor to confirmed completion, never to a later error-retention expiry.
            self.normal_deadline =
                latest_end.map(|(end, _)| end.saturating_add(release_secs * 1000));
            self.ending_seen = latest_end;
            self.witnessed_work = false;
        }
        if owned
            && let Some(end) = self.normal_deadline
            && end > now
        {
            return Decision {
                desired: true,
                reason: "release_grace".into(),
                release_in_ms: Some(end - now),
                retention_remaining_ms: None,
            };
        }
        self.normal_deadline = None;
        if !owned {
            self.witnessed_work = false;
        }
        Decision::off(if o.work == Work::None {
            "no_work"
        } else {
            "unknown"
        })
    }
}
