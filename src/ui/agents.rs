//! Selection survives tab changes, but location lookups belong to just one visit.
use crate::{
    herdr::{
        discovery::normalize_endpoint,
        protocol::{self, Locations, Peer, SocketId},
    },
    model::clean_label,
    runtime::ipc::{AgentRow, Details},
};
use std::collections::BTreeMap;
use tokio::sync::oneshot;

#[derive(Clone, PartialEq, Eq)]
struct Key {
    endpoint: String,
    socket: Option<SocketId>,
    terminal: String,
}

struct Lookup {
    socket: SocketId,
    response: Option<oneshot::Receiver<Option<Locations>>>,
    locations: Option<Locations>,
}

#[derive(Default)]
pub(super) struct Agents {
    caller: Option<String>,
    order: Vec<Key>,
    index: usize,
    lookups: BTreeMap<String, Lookup>,
}

impl Agents {
    pub(super) fn leave(&mut self) {
        self.lookups.clear();
    }

    pub(super) fn index(&self) -> usize {
        self.index
    }

    pub(super) fn step(&mut self, down: bool) {
        self.index = if down {
            (self.index + 1).min(self.order.len() - 1)
        } else {
            self.index.saturating_sub(1)
        };
    }

    pub(super) fn choices(&self) -> Vec<(String, String)> {
        self.order
            .iter()
            .map(|key| {
                (
                    format!("{:?}:{}", key.socket, key.endpoint),
                    key.terminal.clone(),
                )
            })
            .collect()
    }

    pub(super) fn update(&mut self, details: &mut Details) {
        let Some(rows) = details.agents.as_mut() else {
            return;
        };
        let servers = &details.servers;
        rows.retain(|row| servers.get(row.server).is_some_and(|s| s.current));
        // The monitor already orders each session by terminal ID. Keep that
        // order even when titles or location labels change.
        rows.sort_by(|a, b| {
            let rank = |r: &AgentRow| self.caller.as_ref() != Some(&servers[r.server].endpoint);
            rank(a)
                .cmp(&rank(b))
                .then_with(|| a.session.cmp(&b.session))
                .then(a.server.cmp(&b.server))
        });
        let next: Vec<_> = rows
            .iter()
            .map(|row| {
                let server = &servers[row.server];
                Key {
                    endpoint: server.endpoint.clone(),
                    socket: server.socket_id,
                    terminal: row.terminal_id.clone(),
                }
            })
            .collect();
        // Prefer the selected terminal, then its old successors, then predecessors.
        self.index = self.order[self.index..]
            .iter()
            .chain(self.order[..self.index].iter().rev())
            .find_map(|key| next.iter().position(|k| k == key))
            .unwrap_or(0);
        self.order = next;
        self.lookups.retain(|path, l| {
            servers
                .iter()
                .any(|s| &s.endpoint == path && s.socket_id == Some(l.socket))
        });
    }

    pub(super) fn poll(&mut self) {
        let Some(key) = self.order.get(self.index) else {
            return;
        };
        let Some(socket) = key.socket else { return };
        let lookup = self.lookups.entry(key.endpoint.clone()).or_insert_with(|| {
            let peer = Peer { address: key.endpoint.clone(), identity: Some(socket), session: String::new() };
            let (mut tx, rx) = oneshot::channel();
            tokio::spawn(async move {
                // Dropping the receiver cancels the request and isolates late replies.
                tokio::select! {
                    _ = tx.closed() => (),
                    result = protocol::locations(&peer) => {
                        let value = result.ok().filter(|_| SocketId::read(&peer.address).ok() == peer.identity);
                        let _ = tx.send(value);
                    }
                }
            });
            Lookup { socket, response: Some(rx), locations: None }
        });
        if let Some(rx) = &mut lookup.response {
            lookup.locations = match rx.try_recv() {
                Ok(value) => value,
                Err(oneshot::error::TryRecvError::Empty) => return,
                Err(oneshot::error::TryRecvError::Closed) => None,
            };
            lookup.response = None;
        }
    }

    pub(super) fn location(&self, row: &AgentRow) -> (String, String) {
        let lookup = self
            .order
            .get(self.index)
            .and_then(|key| self.lookups.get(&key.endpoint));
        if lookup.is_some_and(|l| l.response.is_some()) {
            return ("Loading…".into(), "Loading…".into());
        }
        let (workspace, tab) = lookup
            .and_then(|l| l.locations.as_ref())
            .map(|l| l.labels(&row.labels.workspace_id, &row.labels.tab_id))
            .unwrap_or_default();
        let display = |value: Option<String>| {
            value
                .map(|v| clean_label(&v))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "Unavailable".into())
        };
        (display(workspace), display(tab))
    }
}

impl Agents {
    pub(super) fn init_session(&mut self) {
        self.caller = std::env::var("HERDR_SOCKET_PATH")
            .ok()
            .and_then(|s| normalize_endpoint(&s).ok());
    }
}

#[cfg(test)]
mod tests;
