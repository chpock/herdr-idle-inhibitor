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
    // While work is live, count completions at the same timestamp. During
    // release grace the timestamp identifies the supporting rows, or None
    // if a normally retired peer already justifies the deadline on its own.
    ending_seen: Option<(u64, usize)>,
}
impl Policy {
    /// A confirmed end still supports its original deadline when the monitor
    /// retires an absent server. Even one such end among ties makes the
    /// deadline independent of the remaining rows. Never start a delay here.
    pub(crate) fn retire_absent(&mut self, server: &ServerObservation) {
        if self.normal_deadline.is_some()
            && let Some((end, _)) = self.ending_seen
            && server.ended_at == Some(end)
        {
            self.ending_seen = None;
        }
    }

    /// Evaluate after each observation change, using the rows that produced `o`.
    /// A new period of work clears prior `ended_at` markers even if the clock
    /// hasn't advanced.
    ///
    /// Keep each row for as long as its endpoint is monitored. On a failed
    /// read, call [`ServerObservation::fail`] and continue passing the row.
    /// Omitting a row withdraws it. If the endpoint returns, start with a new
    /// `ServerObservation::default()` before committing its first snapshot:
    /// even a fresh idle snapshot can retain an old completion marker.
    #[allow(clippy::too_many_arguments)]
    pub fn evaluate<'a>(
        &mut self,
        o: &Observation,
        servers: impl IntoIterator<Item = &'a mut ServerObservation>,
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
        let starts_work = o.work == Work::Working && !self.witnessed_work;
        let mut latest_end = None;
        let mut retained_until = None;
        for s in servers {
            if starts_work {
                s.ended_at = None;
            }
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
        // Only withdrawal of the last required source cancels it.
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
        // The work interval is over even if the native release is still pending.
        *self = Self::default();
        Decision::off(if o.work == Work::None {
            "no_work"
        } else {
            "unknown"
        })
    }
}
