use super::{Popup, View};
use crate::{
    model::Work,
    runtime::ipc::Details,
    status::{Issue, Status},
};

#[derive(Clone, Copy)]
pub(super) enum Tone {
    Normal,
    Active,
    Waiting,
    Warning,
    Paused,
    Error,
    Unknown,
}

pub(super) struct Prevention {
    pub tone: Tone,
    pub token: &'static str,
    pub detail: String,
    pub diagnostic: &'static str,
}

fn duration(ms: u64) -> String {
    let s = ms / 1000;
    let m = s / 60;
    match s {
        0..60 => format!("{s}s"),
        60..300 => format!("{m}m {:02}s", s % 60),
        300..3600 => format!("{m}m"),
        3600..86400 => format!("{}h {:02}m", m / 60, m % 60),
        _ => format!("{}d {}h {:02}m", m / 1440, m / 60 % 24, m % 60),
    }
}
// Session discovery and agent snapshots finish independently. A missing
// result can have the same issue code as stale data. Don't call it a
// startup check after an actual error or an unknown agent state.
fn checking_status(status: &Status) -> bool {
    let Some(d) = &status.diagnostics else {
        return false;
    };
    status.monitor.as_ref().is_some_and(|m| m.uptime_ms < 5_000)
        && !status.observation.complete
        && status.inhibition.last_error.is_none()
        && d.counters.discovery_failures == 0
        && d.counters.snapshot_failed == 0
        && status.observation.unknown_agents_observed == Some(0)
        && !d.issues.is_empty()
        && d.issues
            .iter()
            .all(|i| matches!(i.code.as_str(), "discovery_failed" | "snapshot_stale"))
}

pub(super) fn classify_prevention(
    status: &Status,
    details: Option<&Details>,
    since_sample_ms: u64,
) -> Prevention {
    use Tone::*;
    let i = &status.inhibition;
    let paused = status.control.as_ref().is_some_and(|c| c.paused);
    // Readbacks carry the monitor's interval, never the popup's lifetime.
    // Without a sample (including after a lost reply), don't invent a duration.
    let age = |label: &str| {
        details
            .and_then(|d| d.prevention_age_ms)
            .map(|ms| {
                format!(
                    "{label} for {}",
                    duration(ms.saturating_add(since_sample_ms))
                )
            })
            .unwrap_or_default()
    };
    let (tone, token, detail, diagnostic) = if !status.available {
        (Unknown, "UNKNOWN", "Monitor unavailable".into(), "Unknown")
    } else if paused {
        match i.resource_owned {
            Some(false) => (Paused, "PAUSED", age("Paused"), "Paused"),
            Some(true) => (
                Warning,
                "PAUSED",
                "Sleep request not yet cleared".into(),
                "Paused, request held",
            ),
            None => (
                Warning,
                "PAUSED",
                "Request cleanup is unconfirmed".into(),
                "Paused, cleanup unconfirmed",
            ),
        }
    } else {
        match i.request_state.as_str() {
            "failed" => (Error, "FAILED", "Sleep request failed".into(), "Failed"),
            "suppressed" => (
                Error,
                "DECLINED",
                "Request declined by the desktop".into(),
                "Declined",
            ),
            "releasing" => (Waiting, "PENDING", "Switching off".into(), "Switching off"),
            "pending" => (
                Waiting,
                "PENDING",
                "Waiting for approval".into(),
                "Waiting for approval",
            ),
            state if state == "unknown" || i.resource_owned.is_none() => (
                Unknown,
                "UNKNOWN",
                "Request state unconfirmed".into(),
                "Unknown",
            ),
            "accepted" if i.resource_owned == Some(true) && i.desired == Some(true) => {
                match i.reason.as_str() {
                    "observation_grace" => (
                        Active,
                        "ON",
                        format!(
                            "Data unavailable. Retaining request for {}s",
                            i.retention_remaining_ms.unwrap_or(0).div_ceil(1000)
                        ),
                        "Retaining request",
                    ),
                    "release_grace" => (
                        Active,
                        "ON",
                        format!(
                            "Switching off in {}s",
                            i.release_in_ms.unwrap_or(0).div_ceil(1000)
                        ),
                        "Active, release scheduled",
                    ),
                    _ => (Active, "ON", age("Active"), "Active"),
                }
            }
            _ if i.resource_owned == Some(true) => (
                Warning,
                "HELD",
                "Sleep request remains".into(),
                "Request still held",
            ),
            _ if checking_status(status) => (
                Waiting,
                "PENDING",
                "Checking Herdr".into(),
                "Checking Herdr…",
            ),
            _ if i.reason == "ineligible" => (
                Error,
                "FAILED",
                "Sleep prevention cannot start".into(),
                "Cannot start",
            ),
            _ if i.desired == Some(true) => (
                Waiting,
                "PENDING",
                "Starting sleep prevention".into(),
                "Waiting",
            ),
            _ => (Normal, "OFF", age("Inactive"), "Inactive"),
        }
    };
    Prevention {
        tone,
        token,
        detail,
        diagnostic,
    }
}
pub(super) fn has_additional_warning(status: &Status, token: &str) -> bool {
    if !status.available {
        return false;
    }
    let unsaved_pause = status
        .control
        .as_ref()
        .is_some_and(|control| !control.pause_persisted);
    let incomplete_observation = !status.observation.complete && token != "UNKNOWN";
    let paused_request_not_cleared =
        token == "PAUSED" && status.inhibition.resource_owned != Some(false);
    // Request tokens already carry their native failure or desktop decline.
    let represented_native_failure = if token == "FAILED" {
        status.inhibition.last_error.as_ref()
    } else {
        None
    };
    let represented_native_decline = token == "DECLINED";
    let independent_issue = status
        .error
        .iter()
        .chain(status.inhibition.last_error.iter())
        .chain(
            status
                .diagnostics
                .iter()
                .flat_map(|diagnostics| &diagnostics.issues),
        )
        .any(|issue| {
            let native_failure = represented_native_failure.is_some_and(|failure| {
                issue.code == failure.code && issue.message == failure.message
            });
            let native_decline = represented_native_decline && issue.code == "desktop_suppressed";
            let unknown_incomplete_issue = token == "UNKNOWN"
                && !status.observation.complete
                && matches!(issue.code.as_str(), "discovery_failed" | "snapshot_stale");
            !native_failure && !native_decline && !unknown_incomplete_issue
        });
    unsaved_pause || incomplete_observation || paused_request_not_cleared || independent_issue
}

impl Popup {
    pub(super) fn paused(&self) -> bool {
        self.status.control.as_ref().is_some_and(|c| c.paused)
    }

    pub(super) fn unsaved(&self) -> bool {
        self.status
            .control
            .as_ref()
            .map_or(self.unsaved_at_disconnect, |c| !c.pause_persisted)
    }

    pub(super) fn issues(&self) -> Vec<&Issue> {
        let mut issues = vec![];
        for issue in self
            .status
            .error
            .iter()
            .chain(self.status.inhibition.last_error.iter())
            .chain(self.status.diagnostics.iter().flat_map(|d| d.issues.iter()))
        {
            if !issues
                .iter()
                .any(|other: &&Issue| other.code == issue.code && other.message == issue.message)
            {
                issues.push(issue);
            }
        }
        issues
    }

    pub(super) fn checking(&self) -> bool {
        checking_status(&self.status)
    }

    pub(super) fn work_summary(&self) -> String {
        let observation = &self.status.observation;
        let count = observation.working_agents_observed.unwrap_or(0);
        if count > 0 {
            format!(
                "{}{} agent{} working",
                if observation.complete {
                    ""
                } else {
                    "At least "
                },
                count,
                if count == 1 { "" } else { "s" }
            )
        } else if observation.complete && observation.work == Work::None {
            "No agents working".into()
        } else {
            "Agent activity is unknown".into()
        }
    }

    // Main and Diagnostics use the same status classification as the indicator.
    pub(super) fn prevention(&self, since_sample_ms: u64) -> Prevention {
        classify_prevention(&self.status, self.details.as_ref(), since_sample_ms)
    }

    pub(super) fn warning_rows(&self) -> Vec<&'static str> {
        let mut rows = Vec::new();
        if self.unsaved() {
            rows.push(if self.status.available {
                "Pause not saved. A restart may undo it."
            } else {
                "Pause not saved before disconnect."
            });
        }
        if let Some(failure) = &self.operation_failure {
            rows.push(failure.message);
        }
        let status = &self.status;
        let issues = self.issues();
        let has = |code: &str| issues.iter().any(|i| i.code == code);
        // A write failure can appear in the reply, control state and issue list.
        // Prefer the specific consequence over three warnings about one operation.
        let problem = if !status.available {
            (self.view != View::Settings).then_some("Monitoring unavailable")
        } else if has("invalid_config") {
            Some("Invalid settings file. Check Diagnostics.")
        } else if has("config_write_or_reload_failed")
            && !self.unsaved()
            && !self
                .operation_failure
                .as_ref()
                .is_some_and(|f| f.rejected_edit)
        {
            Some("Settings file error. Check Diagnostics.")
        } else if status.inhibition.request_state == "suppressed" {
            Some("Desktop declined request. Check Diagnostics.")
        } else if has("desktop_context_conflict") {
            Some("Desktop session conflict. Check Diagnostics.")
        } else if has("unsupported_profile") {
            Some("Desktop setup unsupported. See Diagnostics.")
        } else if status.inhibition.request_state == "failed"
            // PowerDevil can still report the previous suppression while
            // the controller withdraws the request. Withdrawal hasn't failed.
            || status.inhibition.last_error.as_ref().is_some_and(|e| e.code != "desktop_suppressed")
        {
            Some("Sleep request failed. Check Diagnostics.")
        } else if has("update_failed") {
            Some("Update failed. Check Diagnostics.")
        } else if !self.checking()
            && (!status.observation.complete
                || issues.iter().any(|i| {
                    !matches!(
                        i.code.as_str(),
                        "config_write_or_reload_failed"
                            | "pause_not_persisted"
                            | "desktop_suppressed"
                    )
                }))
        {
            Some("Monitoring incomplete. Check Diagnostics.")
        } else {
            None
        };
        if let Some(problem) = problem {
            // Diagnostic tabs keep a short summary above the footer.
            rows.push(if self.view == View::Diagnostics {
                problem
                    .split_once('.')
                    .map_or(problem, |(summary, _)| summary)
            } else {
                problem
            });
        }
        if let Some(rows_shown) = self.details.as_ref().and_then(|d| d.agents.as_ref()) {
            let clipped = self.status.observation.working_agents_observed.unwrap_or(0)
                > rows_shown.len() as u64;
            if clipped || (!self.status.observation.complete && !rows_shown.is_empty()) {
                rows.retain(|s| *s != "Monitoring incomplete");
                if rows.len() < 3 {
                    rows.push("Agent list incomplete");
                } else {
                    // With all three warning rows occupied the first is always
                    // an unsaved Pause. Keep both facts in the same 50-column view.
                    rows[0] = "Pause not saved. Agent list incomplete.";
                }
            }
        }
        rows
    }
}
