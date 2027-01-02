use super::{Failure, Peer, request, response};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, btree_map::Entry};

#[derive(Debug, Default)]
pub(crate) struct Locations {
    workspaces: BTreeMap<String, Option<String>>,
    tabs: BTreeMap<String, BTreeMap<String, Option<String>>>,
}

fn display_label(value: &Value) -> Option<String> {
    // Match the visible Herdr label, including numeric names on unnamed tabs.
    value
        .get("label")
        .and_then(Value::as_str)
        .filter(|label| !label.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| value.get("number")?.as_u64().map(|n| n.to_string()))
}

impl Locations {
    pub(crate) fn labels(
        &self,
        workspace_id: &str,
        tab_id: &str,
    ) -> (Option<String>, Option<String>) {
        let workspace = self.workspaces.get(workspace_id).cloned().flatten();
        let tab = self
            .tabs
            .get(workspace_id)
            .and_then(|tabs| tabs.get(tab_id))
            .cloned()
            .flatten();
        (workspace, tab)
    }
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum SessionSnapshotResult {
    #[serde(rename = "session_snapshot")]
    Snapshot { snapshot: Value },
}

fn insert_unique<K: Ord, V>(entries: &mut BTreeMap<K, Option<V>>, key: K, value: Option<V>) {
    match entries.entry(key) {
        Entry::Vacant(entry) => {
            entry.insert(value);
        }
        Entry::Occupied(mut entry) => {
            // A repeated ID is ambiguous even when one row has no usable label.
            entry.insert(None);
        }
    }
}

fn parse_snapshot(snapshot: &Value) -> Result<Locations, Failure> {
    let Some(snapshot) = snapshot.as_object() else {
        return Err(Failure::Invalid);
    };
    let mut locations = Locations::default();

    if let Some(workspaces) = snapshot.get("workspaces").and_then(Value::as_array) {
        for workspace in workspaces {
            let Some(workspace_id) = workspace
                .get("workspace_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            else {
                continue;
            };
            let label = display_label(workspace);
            insert_unique(&mut locations.workspaces, workspace_id.to_owned(), label);
        }
    }

    if let Some(tabs) = snapshot.get("tabs").and_then(Value::as_array) {
        for tab in tabs {
            let Some(workspace_id) = tab
                .get("workspace_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            else {
                continue;
            };
            let Some(tab_id) = tab
                .get("tab_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            else {
                continue;
            };
            insert_unique(
                locations.tabs.entry(workspace_id.to_owned()).or_default(),
                tab_id.to_owned(),
                display_label(tab),
            );
        }
    }

    Ok(locations)
}

fn parse_locations(bytes: &[u8], id: &str) -> Result<Locations, Failure> {
    let SessionSnapshotResult::Snapshot { snapshot } = response(bytes, id)?;
    parse_snapshot(&snapshot)
}

pub(crate) async fn locations(peer: &Peer) -> anyhow::Result<Locations> {
    let (id, frame) = request(peer, "session.snapshot", json!({}))
        .await
        .map_err(|_| anyhow::anyhow!("session snapshot request failed"))?;
    // Do not pass endpoint paths, server errors, or untrusted labels into diagnostics.
    parse_locations(&frame, &id).map_err(|_| anyhow::anyhow!("session snapshot response invalid"))
}

#[cfg(test)]
mod tests {
    use super::{locations, parse_locations};
    use crate::{fixtures, herdr::protocol::Peer, peer};
    use interprocess::local_socket::tokio::prelude::*;
    use serde_json::{Value, json};
    use tokio::io::AsyncWriteExt;

    #[test]
    fn unlabeled_duplicate_is_ambiguous_in_either_order() {
        let mut rows = [
            json!({"workspace_id":"w","tab_id":"t","label":"A"}),
            json!({"workspace_id":"w","tab_id":"t"}),
        ];
        for _ in 0..2 {
            let snapshot = super::parse_snapshot(&json!({"workspaces":rows,"tabs":rows})).unwrap();
            assert_eq!(snapshot.labels("w", "t"), (None, None));
            rows.reverse();
        }
    }

    #[test]
    fn workspace_and_tab_numbers_are_only_fallbacks_for_missing_names() {
        let reply = json!({
            "id": "request",
            "result": {
                "type": "session_snapshot",
                "snapshot": {
                    "workspaces": [
                        {"workspace_id": "w1", "label": "Project", "number": 1},
                        {"workspace_id": "w2", "label": "2", "number": 2},
                        {"workspace_id": "w3", "label": "Side"},
                        {"workspace_id": "w4", "number": 4}
                    ],
                    "tabs": [
                        {"workspace_id": "w1", "tab_id": "t1", "label": "Build", "number": 3},
                        {"workspace_id": "w1", "tab_id": "shared", "label": "First"},
                        {"workspace_id": "w2", "tab_id": "shared", "label": "Second", "number": 5},
                        {"workspace_id": "w3", "tab_id": "t3", "number": 6}
                    ]
                }
            }
        });
        let bytes = serde_json::to_vec(&reply).unwrap();
        let locations = parse_locations(&bytes, "request").unwrap();

        assert_eq!(
            locations.labels("w1", "t1"),
            (Some("Project".into()), Some("Build".into()))
        );
        assert_eq!(
            locations.labels("w2", "shared"),
            (Some("2".into()), Some("Second".into()))
        );
        assert_eq!(
            locations.labels("w3", "t3"),
            (Some("Side".into()), Some("6".into()))
        );
        assert_eq!(locations.labels("w4", "missing"), (Some("4".into()), None));
        assert_eq!(locations.labels("missing", "t1"), (None, None));
    }

    #[test]
    fn missing_or_malformed_optional_location_fields_do_not_reject_the_snapshot() {
        let reply = json!({
            "id": "request",
            "result": {
                "type": "session_snapshot",
                "snapshot": {
                    "workspaces": [
                        {"workspace_id": "number-only", "number": 8},
                        {"workspace_id": "bad-fields", "label": 17, "number": "9"},
                        {"workspace_id": 12, "label": "not-an-id", "number": 3},
                        ["positional", "record"]
                    ]
                }
            }
        });
        let bytes = serde_json::to_vec(&reply).unwrap();
        let locations = parse_locations(&bytes, "request").unwrap();

        assert_eq!(
            locations.labels("number-only", "anything"),
            (Some("8".into()), None)
        );
        assert_eq!(locations.labels("bad-fields", "anything"), (None, None));
        assert_eq!(locations.labels("12", "anything"), (None, None));
        assert_eq!(locations.labels("positional", "record"), (None, None));
        let empty = br#"{"id":"request","result":{"type":"session_snapshot","snapshot":{}}}"#;
        assert_eq!(
            parse_locations(empty, "request").unwrap().labels("w", "t"),
            (None, None)
        );
    }

    #[test]
    fn duplicate_ids_are_not_used_for_location_labels() {
        let reply = json!({
            "id": "request",
            "result": {
                "type": "session_snapshot",
                "snapshot": {
                    "workspaces": [
                        {"workspace_id": "w", "label": "First"},
                        {"workspace_id": "w", "label": "Second"}
                    ],
                    "tabs": [
                        {"workspace_id": "w", "tab_id": "t", "label": "First"},
                        {"workspace_id": "w", "tab_id": "t", "label": "Second"}
                    ]
                }
            }
        });
        let bytes = serde_json::to_vec(&reply).unwrap();
        assert_eq!(
            parse_locations(&bytes, "request").unwrap().labels("w", "t"),
            (None, None)
        );
    }

    #[test]
    fn malformed_or_ambiguous_snapshot_replies_are_rejected_without_echoing_server_text() {
        for reply in [
            br#"{"id":"wrong","result":{"type":"session_snapshot","snapshot":{}}}"#.as_slice(),
            br#"{"id":"request","result":{"type":"other","snapshot":{}}}"#,
            br#"{"id":"request","error":{"code":"private","message":"private server detail"}}"#,
            br#"{"id":"request","error":null,"result":{"type":"session_snapshot","snapshot":{}}}"#,
        ] {
            let error = parse_locations(reply, "request").unwrap_err();
            assert!(!format!("{error:?}").contains("private server detail"));
        }
        let non_object_snapshot =
            br#"{"id":"request","result":{"type":"session_snapshot","snapshot":[]}}"#;
        assert!(parse_locations(non_object_snapshot, "request").is_err());
    }

    #[tokio::test]
    async fn locations_uses_session_snapshot_through_the_peer_transport() {
        let dir = fixtures::tempdir();
        let endpoint = dir
            .path()
            .join("snapshot.sock")
            .to_string_lossy()
            .into_owned();
        let listener = peer::listen(&endpoint);
        let endpoint = Peer::capture(endpoint);
        let server = async {
            let mut stream = listener.accept().await.unwrap();
            let request: Value = peer::read(&mut stream).await.unwrap();
            assert_eq!(request["method"], "session.snapshot");
            assert_eq!(request["params"], json!({}));
            let reply = json!({
                "id": request["id"],
                "result": {
                    "type": "session_snapshot",
                    "snapshot": {
                        "workspaces": [{"workspace_id": "w", "label": "Development", "number": 2}],
                        "tabs": [{"workspace_id": "w", "tab_id": "t", "label": "Tests"}]
                    }
                }
            });
            stream
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
        };
        let client = async {
            assert_eq!(
                locations(&endpoint).await.unwrap().labels("w", "t"),
                (Some("Development".into()), Some("Tests".into()))
            );
        };

        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            tokio::join!(server, client)
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn locations_does_not_expose_server_error_text() {
        let dir = fixtures::tempdir();
        let endpoint = dir
            .path()
            .join("rejected.sock")
            .to_string_lossy()
            .into_owned();
        let listener = peer::listen(&endpoint);
        let endpoint = Peer::capture(endpoint);
        let server = async {
            let mut stream = listener.accept().await.unwrap();
            let request: Value = peer::read(&mut stream).await.unwrap();
            let reply = json!({
                "id": request["id"],
                "error": {"code": "rejected", "message": "private server detail"}
            });
            stream
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
        };
        let client = async {
            let error = locations(&endpoint).await.unwrap_err();
            assert!(!error.to_string().contains("private server detail"));
        };

        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            tokio::join!(server, client)
        })
        .await
        .unwrap();
    }
}
