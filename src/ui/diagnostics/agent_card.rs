use super::{Card, Popup, prefix};
use ratatui::{
    style::Stylize,
    text::{Line, Span},
};

fn clipped(value: &str, width: usize) -> String {
    if Span::raw(value).width() <= width {
        value.into()
    } else {
        format!("{}…", prefix(value, width.saturating_sub(1)).trim_end())
    }
}

fn join(parts: &[&str]) -> String {
    parts
        .iter()
        .copied()
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

impl Card {
    pub(super) fn agent(&mut self, popup: &Popup) {
        if self.height == 0 {
            return;
        }
        let Some(details) = popup.details.as_ref() else {
            return;
        };
        let agents = &popup.diagnostic.agents;
        let Some(row) = popup.agent_rows().get(agents.index()) else {
            let o = &popup.status.observation;
            let message = if !details.supports_agents {
                "Agent details unavailable."
            } else if details.agents.is_none() {
                "Loading agents…"
            } else if o.working_agents_observed.unwrap_or(0) > 0 {
                "Agent details unavailable."
            } else if o.complete {
                "No agents are currently working."
            } else {
                "Agent activity is unknown."
            };
            self.lines.push(Line::raw(message));
            return;
        };
        let labels = &row.labels;
        let kind = match labels.kind.as_str() {
            "pi" => "Pi",
            "codex" => "Codex",
            "claude" => "Claude",
            other => other,
        };
        let identity = join(&[kind, &labels.directory]);
        let name = labels.title.trim();
        let titled = !name.is_empty() && !name.eq_ignore_ascii_case(kind) && name != identity;
        let title = if titled {
            name
        } else if !identity.is_empty() {
            &identity
        } else {
            "Working agent"
        };
        self.lines
            .push(Line::raw(clipped(title, self.width)).bold());
        if self.remaining() == 0 {
            return;
        }
        let session = if row.session.is_empty() {
            format!("Server {}", row.server + 1)
        } else {
            row.session.clone()
        };
        let (workspace, tab) = agents.location(row);
        let paused = popup.paused();
        if self.remaining() >= 8 + usize::from(paused) {
            let width = self.width - self.value_column();
            self.gap();
            if titled && !identity.is_empty() {
                if !kind.is_empty() {
                    self.field("Agent", clipped(kind, width));
                }
                if !labels.directory.is_empty() {
                    self.field("Directory", clipped(&labels.directory, width));
                }
                self.gap();
            }
            self.title("Location");
            self.field("Session", clipped(&session, width));
            self.field("Workspace", clipped(&workspace, width));
            self.field("Tab", clipped(&tab, width));
        } else {
            if titled && !identity.is_empty() && self.remaining() > 1 + usize::from(paused) {
                self.lines.push(Line::raw(clipped(&identity, self.width)));
            }
            // Share space without letting a long workspace hide the tab.
            let mut parts = vec![session, workspace];
            if parts[1] != tab || !matches!(tab.as_str(), "Loading…" | "Unavailable") {
                parts.push(tab);
            }
            let mut cells = self.width - 3 * (parts.len() - 1);
            let mut order: Vec<_> = (0..parts.len()).collect();
            order.sort_by_key(|&i| Span::raw(&parts[i]).width());
            for (n, i) in order.into_iter().enumerate() {
                parts[i] = clipped(&parts[i], cells / (parts.len() - n));
                cells -= Span::raw(&parts[i]).width();
            }
            self.lines.push(Line::raw(parts.join(" · ")));
        }
        if paused && self.remaining() > 0 {
            if self.remaining() > 1 {
                self.gap();
            }
            self.lines
                .push(Line::raw("Sleep prevention is paused.").fg(self.label));
        }
    }
}
