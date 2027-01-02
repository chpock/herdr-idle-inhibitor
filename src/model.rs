use ratatui::{style::Style, text::Span};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const SNAPSHOT_FRESH_MS: u64 = 6_000;
pub const CHECK_FRESH_MS: u64 = 10_000;
pub const RETAIN_MS: u64 = 30_000;
pub fn age(now: u64, then: u64) -> u64 {
    now.saturating_sub(then)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Work {
    Working,
    None,
    Unknown,
}
const MAX_LABEL_BYTES: usize = 256;
const MAX_ID_BYTES: usize = 256;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentLabels {
    #[serde(rename = "agent", deserialize_with = "deserialize_label")]
    pub kind: String,
    #[serde(
        rename = "terminal_title_stripped",
        deserialize_with = "deserialize_label"
    )]
    pub title: String,
    #[serde(rename = "cwd", deserialize_with = "deserialize_directory")]
    pub directory: String,
    #[serde(deserialize_with = "deserialize_id")]
    pub workspace_id: String,
    #[serde(deserialize_with = "deserialize_id")]
    pub tab_id: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Agent {
    pub terminal_id: String,
    pub agent_status: String,
    #[serde(flatten, deserialize_with = "optional_labels")]
    pub labels: AgentLabels,
}

// Serde has already separated the mandatory fields. An ambiguous label
// (for example, a repeated cwd) must not invalidate the working state.
fn optional_labels<'de, D: serde::Deserializer<'de>>(input: D) -> Result<AgentLabels, D::Error> {
    Ok(AgentLabels::deserialize(input).unwrap_or_default())
}

#[derive(Debug, Clone, Default)]
pub struct ServerObservation {
    pub agents: BTreeMap<String, String>,
    pub labels: BTreeMap<String, AgentLabels>,
    pub snapshot_at: Option<u64>,
    pub failed: bool,
    pub positive: BTreeMap<String, u64>,
    pub ended_at: Option<u64>,
}

impl ServerObservation {
    pub fn commit(&mut self, agents: Vec<Agent>, now: u64) -> anyhow::Result<()> {
        let mut map = BTreeMap::new();
        let mut labels = BTreeMap::<String, AgentLabels>::new();
        let mut conflicting_labels = BTreeSet::new();
        for agent in agents {
            let Agent {
                terminal_id: id,
                agent_status: status,
                labels: agent_labels,
            } = agent;
            anyhow::ensure!(!id.is_empty(), "empty terminal identity");
            if let Some(old) = map.insert(id.clone(), status.clone()) {
                anyhow::ensure!(old == status, "conflicting projections");
            }
            if status == "working" && !conflicting_labels.contains(&id) {
                let consistent = if let Some(existing) = labels.get_mut(&id) {
                    merge_labels(existing, &agent_labels)
                } else {
                    labels.insert(id.clone(), agent_labels);
                    true
                };
                if !consistent {
                    labels.remove(&id);
                    conflicting_labels.insert(id);
                }
            }
        }
        let had_positive = self
            .positive
            .values()
            .any(|t| now < t.saturating_add(RETAIN_MS));
        self.positive.retain(|id, t| {
            now < t.saturating_add(RETAIN_MS)
                && map
                    .get(id)
                    .is_some_and(|s| s == "working" || !known_nonworking(s))
        });
        for (id, s) in &map {
            if s == "working" {
                self.positive.insert(id.clone(), now);
                // A new working interval supersedes the previous completion,
                // even if the next observation has the same millisecond stamp.
                self.ended_at = None;
            }
        }
        if had_positive && self.positive.is_empty() {
            self.ended_at = Some(now);
        }
        self.agents = map;
        self.labels = labels;
        self.snapshot_at = Some(now);
        self.failed = false;
        Ok(())
    }
    pub fn fail(&mut self) {
        self.failed = true;
    }
    pub fn current(&self, now: u64) -> bool {
        !self.failed
            && self
                .snapshot_at
                .is_some_and(|t| age(now, t) <= SNAPSHOT_FRESH_MS)
    }
    pub fn retention_until(&self) -> Option<u64> {
        self.positive
            .values()
            .map(|t| t.saturating_add(RETAIN_MS))
            .max()
    }
}

fn known_nonworking(s: &str) -> bool {
    matches!(s, "idle" | "blocked" | "done")
}

fn merge_labels(existing: &mut AgentLabels, incoming: &AgentLabels) -> bool {
    if label_conflicts(&existing.kind, &incoming.kind)
        || label_conflicts(&existing.title, &incoming.title)
        || label_conflicts(&existing.directory, &incoming.directory)
        || label_conflicts(&existing.workspace_id, &incoming.workspace_id)
        || label_conflicts(&existing.tab_id, &incoming.tab_id)
    {
        return false;
    }
    fill_missing(&mut existing.kind, &incoming.kind);
    fill_missing(&mut existing.title, &incoming.title);
    fill_missing(&mut existing.directory, &incoming.directory);
    fill_missing(&mut existing.workspace_id, &incoming.workspace_id);
    fill_missing(&mut existing.tab_id, &incoming.tab_id);
    true
}

fn label_conflicts(existing: &str, incoming: &str) -> bool {
    !existing.is_empty() && !incoming.is_empty() && existing != incoming
}

fn fill_missing(existing: &mut String, incoming: &str) {
    if existing.is_empty() {
        existing.push_str(incoming);
    }
}

pub(crate) fn clean_label(raw: &str) -> String {
    let clean = strip_ansi_controls(raw);
    let mut bounded = String::with_capacity(clean.len().min(MAX_LABEL_BYTES));
    for grapheme in Span::raw(clean.as_str()).styled_graphemes(Style::default()) {
        if bounded.len() + grapheme.symbol.len() > MAX_LABEL_BYTES {
            break;
        }
        bounded.push_str(grapheme.symbol);
    }
    bounded
}

fn strip_ansi_controls(raw: &str) -> String {
    let mut chars = raw.chars().peekable();
    let mut clean = String::with_capacity(raw.len().min(MAX_LABEL_BYTES));
    while let Some(ch) = chars.next() {
        match ch {
            '\u{001b}' => skip_escape(&mut chars),
            '\u{009b}' => skip_csi(&mut chars),
            '\u{0090}' | '\u{0098}' | '\u{009d}' | '\u{009e}' | '\u{009f}' => {
                skip_control_string(&mut chars)
            }
            _ if !ch.is_control() => clean.push(ch),
            _ => {}
        }
    }
    clean
}

fn skip_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    match chars.next() {
        Some('[') => skip_csi(chars),
        Some(']' | 'P' | 'X' | '^' | '_') => skip_control_string(chars),
        Some(ch) if (' '..='/').contains(&ch) => loop {
            match chars.next() {
                Some(ch) if ('0'..='~').contains(&ch) => break,
                Some(ch) if (' '..='/').contains(&ch) => {}
                Some(_) | None => break,
            }
        },
        Some(_) | None => {}
    }
}

fn skip_csi(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    for ch in chars.by_ref() {
        if ('@'..='~').contains(&ch) {
            break;
        }
    }
}

fn skip_control_string(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while let Some(ch) = chars.next() {
        if ch == '\u{0007}' || ch == '\u{009c}' {
            break;
        }
        if ch == '\u{001b}' && chars.peek() == Some(&'\\') {
            chars.next();
            break;
        }
    }
}

fn deserialize_label<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value.as_str().map(clean_label).unwrap_or_default())
}

fn deserialize_directory<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    let Some(path) = value.as_str() else {
        return Ok(String::new());
    };
    let clean = strip_ansi_controls(path);
    Ok(clean
        .rsplit(['/', '\\'])
        .find(|part| !part.is_empty())
        .map(clean_label)
        .unwrap_or_default())
}

fn deserialize_id<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    let id = match value {
        serde_json::Value::String(id) => id,
        serde_json::Value::Number(number) if number.is_i64() || number.is_u64() => {
            number.to_string()
        }
        _ => return Ok(String::new()),
    };
    Ok(if id.len() <= MAX_ID_BYTES {
        id
    } else {
        String::new()
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Observation {
    pub scope: String,
    pub work: Work,
    pub complete: bool,
    pub working_agents_observed: Option<u64>,
    pub servers_tracked: Option<u64>,
    pub servers_current: Option<u64>,
    pub servers_unknown: Option<u64>,
    pub unknown_agents_observed: Option<u64>,
    pub oldest_snapshot_age_ms: Option<u64>,
}
pub fn aggregate<'a>(
    servers: impl Iterator<Item = &'a ServerObservation>,
    coverage: bool,
    now: u64,
) -> Observation {
    let (mut working, mut unknown, mut total, mut current) = (0, 0, 0, 0);
    let mut oldest = None;
    for s in servers {
        total += 1;
        if let Some(t) = s.snapshot_at {
            oldest = Some(oldest.unwrap_or(0).max(age(now, t)));
        }
        if s.current(now) {
            current += 1;
            for v in s.agents.values() {
                if v == "working" {
                    working += 1;
                } else if !known_nonworking(v) {
                    unknown += 1;
                }
            }
        }
    }
    let complete = coverage && total == current && unknown == 0;
    Observation {
        scope: "registered_local_herdr_roots_and_endpoints".into(),
        work: if working > 0 {
            Work::Working
        } else if complete {
            Work::None
        } else {
            Work::Unknown
        },
        complete,
        working_agents_observed: Some(working),
        servers_tracked: Some(total),
        servers_current: Some(current),
        servers_unknown: Some(total - current),
        unknown_agents_observed: Some(unknown),
        oldest_snapshot_age_ms: oldest,
    }
}
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct Counters {
    pub status_reads: u64,
    pub discovery_attempts: u64,
    pub discovery_failures: u64,
    pub snapshot_initial: u64,
    pub snapshot_poll: u64,
    pub snapshot_hook: u64,
    pub snapshot_resume: u64,
    pub snapshot_valid: u64,
    pub snapshot_failed: u64,
    pub old_results_ignored: u64,
    pub hints_received: u64,
    pub hints_coalesced: u64,
    pub native_acquires: u64,
    pub native_releases: u64,
    pub native_failures: u64,
    pub backend_losses: u64,
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn repeated_display_fields_do_not_reject_observed_work() {
        let raw = r#"{"terminal_id":"t","agent_status":"working","cwd":"a","cwd":"b"}"#;
        let row: Agent = serde_json::from_str(raw).unwrap();
        assert_eq!(row.agent_status, "working");
        assert!(row.labels.directory.is_empty());
        let invalid = r#"{"terminal_id":"t","agent_status":"working","agent_status":"idle"}"#;
        assert!(serde_json::from_str::<Agent>(invalid).is_err());
    }

    #[test]
    fn agent_list_labels_round_trip_without_renaming_wire_fields() {
        let labels = AgentLabels {
            kind: "worker".into(),
            title: "Build docs".into(),
            directory: "herdr".into(),
            workspace_id: "workspace-17".into(),
            tab_id: "tab-3".into(),
        };

        let wire = serde_json::to_value(&labels).unwrap();
        assert_eq!(wire["agent"], "worker");
        assert_eq!(wire["cwd"], "herdr");
        assert_eq!(wire["terminal_title_stripped"], "Build docs");
        let fields = wire.as_object().unwrap();
        assert!(!fields.contains_key("kind"));
        assert!(!fields.contains_key("directory"));
        assert!(!fields.contains_key("title"));
        assert_eq!(serde_json::from_value::<AgentLabels>(wire).unwrap(), labels);
    }

    #[test]
    fn agent_list_optional_labels_are_sanitized_and_bad_types_are_ignored() {
        let absent: Agent =
            serde_json::from_value(json!({"terminal_id":"t","agent_status":"idle"})).unwrap();
        assert_eq!(absent.labels, AgentLabels::default());
        let agent: Agent = serde_json::from_value(json!({
            "terminal_id": "terminal-1",
            "agent_status": "working",
            "agent": "worker",
            "terminal_title_stripped": "Build\u{001b}[31m docs\u{001b}[0m",
            "cwd": "/tmp/checkouts/herdr/",
            "workspace_id": 17,
            "tab_id": "tab-3"
        }))
        .unwrap();
        assert_eq!(agent.labels.kind, "worker");
        assert_eq!(agent.labels.title, "Build docs");
        assert_eq!(agent.labels.directory, "herdr");
        assert_eq!(agent.labels.workspace_id, "17");
        assert_eq!(agent.labels.tab_id, "tab-3");

        let malformed: Agent = serde_json::from_value(json!({
            "terminal_id": "terminal-2",
            "agent_status": "working",
            "agent": 42,
            "terminal_title_stripped": ["not a string"],
            "cwd": false,
            "workspace_id": {"id": 17},
            "tab_id": null
        }))
        .unwrap();
        assert_eq!(malformed.labels, AgentLabels::default());
    }

    #[test]
    fn clean_label_strips_ansi_and_controls_and_keeps_graphemes_bounded() {
        assert_eq!(
            clean_label("Build\u{001b}[31m docs\u{001b}[0m\u{0007}"),
            "Build docs"
        );

        let whole = "x".repeat(250);
        let cut = clean_label(&format!("{whole}👩‍👩‍👧‍👦tail"));
        assert_eq!(cut, whole);
        assert!(cut.len() <= 256);
    }

    #[test]
    fn commit_keeps_only_unambiguous_labels_for_working_agents() {
        let mut observation = ServerObservation::default();
        observation
            .commit(
                vec![
                    Agent {
                        terminal_id: "working".into(),
                        agent_status: "working".into(),
                        labels: AgentLabels {
                            kind: "worker".into(),
                            title: "Build docs".into(),
                            directory: "herdr".into(),
                            workspace_id: "17".into(),
                            tab_id: "3".into(),
                        },
                    },
                    Agent {
                        terminal_id: "working".into(),
                        agent_status: "working".into(),
                        labels: AgentLabels {
                            kind: "worker".into(),
                            title: "Build docs".into(),
                            directory: "herdr".into(),
                            workspace_id: "17".into(),
                            tab_id: "3".into(),
                        },
                    },
                    Agent {
                        terminal_id: "idle".into(),
                        agent_status: "idle".into(),
                        labels: AgentLabels {
                            kind: "worker".into(),
                            title: "Idle title".into(),
                            directory: "herdr".into(),
                            workspace_id: "17".into(),
                            tab_id: "4".into(),
                        },
                    },
                ],
                100,
            )
            .unwrap();

        assert_eq!(observation.agents.len(), 2);
        assert_eq!(observation.labels.len(), 1);
        assert_eq!(
            observation.labels["working"],
            AgentLabels {
                kind: "worker".into(),
                title: "Build docs".into(),
                directory: "herdr".into(),
                workspace_id: "17".into(),
                tab_id: "3".into(),
            }
        );
    }
    #[test]
    fn conflicting_duplicate_labels_are_not_stored() {
        let mut observation = ServerObservation::default();
        let labels = AgentLabels {
            kind: "worker".into(),
            title: "Build docs".into(),
            directory: "herdr".into(),
            workspace_id: "17".into(),
            tab_id: "3".into(),
        };
        let mut conflicting = labels.clone();
        conflicting.title = "Write tests".into();

        observation
            .commit(
                vec![
                    Agent {
                        terminal_id: "working".into(),
                        agent_status: "working".into(),
                        labels,
                    },
                    Agent {
                        terminal_id: "working".into(),
                        agent_status: "working".into(),
                        labels: conflicting,
                    },
                ],
                100,
            )
            .unwrap();

        assert_eq!(observation.agents.len(), 1);
        assert!(observation.labels.is_empty());
    }
}
