use super::Popup;
mod agent_card;
use crate::{runtime::ipc::ServerRow, status::Issue};
use crossterm::event::KeyCode;
use ratatui::{
    style::{Color, Style, Stylize},
    text::{Line, Span},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Page {
    #[default]
    Overview,
    Agents,
    Details,
    Servers,
}

impl Page {
    pub(super) fn next(self) -> Self {
        match self {
            Self::Overview => Self::Agents,
            Self::Agents => Self::Details,
            Self::Details => Self::Servers,
            Self::Servers => Self::Overview,
        }
    }

    pub(super) fn previous(self) -> Self {
        match self {
            Self::Overview => Self::Servers,
            Self::Agents => Self::Overview,
            Self::Details => Self::Agents,
            Self::Servers => Self::Details,
        }
    }
}

#[derive(Default)]
pub struct DiagnosticState {
    pub(super) page: Page,
    pub(super) agents: super::agents::Agents,
    // A refresh may insert a server before the selected one. Likewise,
    // different active errors can share a code but not a message.
    endpoint: Option<String>,
    issue: Option<(String, String)>,
}

impl Popup {
    fn servers(&self) -> &[ServerRow] {
        self.details.as_ref().map_or(&[], |d| &d.servers)
    }

    fn server_index(&self) -> usize {
        self.servers()
            .iter()
            .position(|s| self.diagnostic.endpoint.as_ref() == Some(&s.endpoint))
            .unwrap_or(0)
    }

    fn issue_index(&self, issues: &[&Issue]) -> usize {
        issues
            .iter()
            .position(|i| {
                self.diagnostic
                    .issue
                    .as_ref()
                    .is_some_and(|(code, message)| *code == i.code && *message == i.message)
            })
            .unwrap_or(0)
    }

    pub(super) fn reconcile_diagnostic_selection(&mut self) {
        if self.details.is_some() {
            self.diagnostic.endpoint = self
                .servers()
                .get(self.server_index())
                .map(|server| server.endpoint.clone());
        }
        let issues = self.issues();
        self.diagnostic.issue = issues
            .get(self.issue_index(&issues))
            .map(|i| (i.code.clone(), i.message.clone()));
    }

    pub(super) fn viewing_agents(&self) -> bool {
        self.view == super::View::Diagnostics && self.diagnostic.page == Page::Agents
    }

    pub(super) fn agent_rows(&self) -> &[crate::runtime::ipc::AgentRow] {
        self.details
            .as_ref()
            .and_then(|d| d.agents.as_deref())
            .unwrap_or_default()
    }

    pub(super) fn poll_locations(&mut self) {
        if self.viewing_agents() && !self.agent_rows().is_empty() {
            self.diagnostic.agents.poll();
        }
    }

    pub(super) fn select_diagnostic_page(&mut self, page: Page) {
        if self.diagnostic.page == Page::Agents && page != Page::Agents {
            self.diagnostic.agents.leave();
            if let Some(details) = &mut self.details {
                details.agents = None;
            }
        }
        self.diagnostic.page = page;
        self.reconcile_diagnostic_selection();
    }

    pub(super) fn diagnostic_key(&mut self, code: KeyCode) {
        use KeyCode::*;
        use Page::*;
        let step = |index: usize, count: usize| {
            if code == Down {
                (index + 1) % count
            } else {
                (index + count - 1) % count
            }
        };
        match (self.diagnostic.page, code) {
            (page, Right | Tab) => return self.select_diagnostic_page(page.next()),
            (page, Left | BackTab) => return self.select_diagnostic_page(page.previous()),
            (Agents, Up | Down) if self.agent_rows().len() > 1 => {
                self.diagnostic.agents.step(code == Down);
            }
            (Servers, Up | Down) if self.servers().len() > 1 => {
                let next = step(self.server_index(), self.servers().len());
                self.diagnostic.endpoint = Some(self.servers()[next].endpoint.clone());
            }
            (Details, Up | Down) => {
                let issues = self.issues();
                if issues.len() > 1 {
                    let next = issues[step(self.issue_index(&issues), issues.len())];
                    self.diagnostic.issue = Some((next.code.clone(), next.message.clone()));
                }
            }
            _ => return,
        }
        self.reconcile_diagnostic_selection();
    }

    pub(super) fn working_count(&self) -> String {
        let observation = &self.status.observation;
        match observation.working_agents_observed {
            Some(n) if observation.complete => n.to_string(),
            Some(n) if n > 0 => format!("{n}+"),
            _ => "?".into(),
        }
    }

    pub(super) fn selector(&self) -> Option<String> {
        let (label, index, count) = match self.diagnostic.page {
            Page::Overview => return None,
            Page::Agents => ("", self.diagnostic.agents.index(), self.agent_rows().len()),
            Page::Servers => ("Server ", self.server_index(), self.servers().len()),
            Page::Details => {
                let issues = self.issues();
                ("Issue ", self.issue_index(&issues), issues.len())
            }
        };
        (count > 1).then(|| format!("{label}{} of {count}", index + 1))
    }

    // Compare only what the arrows can select across a blocking status read.
    // Changing ages and ordinary refreshes must not swallow rapid input.
    pub(super) fn diagnostic_choices(&self) -> Vec<(String, String)> {
        match self.diagnostic.page {
            Page::Overview => Vec::new(),
            Page::Agents if self.agent_rows().len() < 2 => Vec::new(),
            Page::Agents => self.diagnostic.agents.choices(),
            Page::Servers => self
                .servers()
                .iter()
                .map(|s| (s.endpoint.clone(), String::new()))
                .collect(),
            Page::Details => self
                .issues()
                .iter()
                .map(|i| (i.code.clone(), i.message.clone()))
                .collect(),
        }
    }
}

// Prefer directory and word boundaries. If those breaks alone would force an
// ellipsis, try the full text at grapheme boundaries before shortening it.
fn wrap(text: &str, width: usize, soft: bool) -> Vec<String> {
    let mut rows = Vec::new();
    let mut row = String::new();
    let mut used = 0;
    for word in
        text.split_inclusive(|c: char| soft && (c.is_whitespace() || matches!(c, '/' | '\\')))
    {
        let token = Span::raw(word);
        if used > 0 && used + token.width() > width {
            rows.push(std::mem::take(&mut row));
            used = 0;
        }
        for g in token.styled_graphemes(Style::default()) {
            let cells = Span::raw(g.symbol).width();
            if used > 0 && used + cells > width {
                rows.push(std::mem::take(&mut row));
                used = 0;
            }
            row.push_str(g.symbol);
            used += cells;
        }
    }
    rows.push(row);
    rows
}

fn prefix(text: &str, width: usize) -> &str {
    let span = Span::raw(text);
    let (mut cells, mut bytes) = (0, 0);
    for g in span.styled_graphemes(Style::default()) {
        cells += Span::raw(g.symbol).width();
        if cells > width {
            break;
        }
        bytes += g.symbol.len();
    }
    &text[..bytes]
}

fn fit(text: &str, width: usize, height: usize, path: bool) -> Vec<String> {
    let clean: String = text.chars().filter(|c| !c.is_control()).collect();
    let mut rows = wrap(&clean, width, true);
    if rows.len() > height && !path {
        // The error code and the explanation are at the start, unlike a filename.
        rows.truncate(height);
        let last = &mut rows[height - 1];
        *last = format!("{}…", prefix(last, width - 1).trim_end());
        return rows;
    }
    if rows.len() > height {
        rows = wrap(&clean, width, false);
    }
    if rows.len() > height {
        // Replace only the middle rows. Keep the filename and the beginning of
        // the path visible, even when just one line is available.
        let left = height / 2;
        let right = rows.len() - height + left;
        // The last physical line may contain just one character. Take the
        // suffix from the preceding line too, so the filename survives.
        let tail = rows[right - 1..=right].concat();
        let mut end = tail.as_str();
        let head_width = (width - 1) / 2;
        let mut middle = prefix(&rows[left], head_width).to_string();
        let suffix = Span::raw(end);
        let mut remaining = suffix.width();
        for g in suffix.styled_graphemes(Style::default()) {
            if remaining < width - head_width {
                break;
            }
            remaining -= Span::raw(g.symbol).width();
            end = &end[g.symbol.len()..];
        }
        middle.push('…');
        middle.push_str(end);
        rows.splice(left..=right, [middle]);
    }
    rows
}

struct Card {
    lines: Vec<Line<'static>>,
    width: usize,
    height: usize,
    heading: Color,
    label: Color,
}

impl Card {
    fn remaining(&self) -> usize {
        self.height - self.lines.len()
    }
    fn gap(&mut self) {
        self.lines.push(Line::default());
    }
    fn title(&mut self, title: &'static str) {
        self.lines.push(Line::from(title).fg(self.heading).bold());
    }
    fn field(&mut self, label: &str, value: impl AsRef<str>) {
        self.multiline_field(label, value.as_ref(), 1);
    }
    fn value_column(&self) -> usize {
        // Leave a gap after “Working agents” even with a two-cell activity marker.
        if self.width < 55 { 19 } else { 20 }
    }
    fn multiline_field(&mut self, label: &str, value: &str, max_rows: usize) {
        let column = self.value_column();
        for (index, text) in fit(value, self.width - column, max_rows, false)
            .into_iter()
            .enumerate()
        {
            let name = if index == 0 { label } else { "" };
            self.lines.push(Line::from(vec![
                Span::raw(format!("  {name:<n$}", n = column - 2)).fg(self.label),
                Span::raw(text),
            ]));
        }
    }
    fn text(&mut self, text: &str, max_rows: usize) {
        self.block(text, max_rows, false);
    }
    fn path(&mut self, text: &str, max_rows: usize) {
        self.block(text, max_rows, true);
    }
    fn block(&mut self, text: &str, max_rows: usize, path: bool) {
        let height = self.remaining().min(max_rows);
        if height > 0 {
            for row in fit(text, self.width - 2, height, path) {
                self.lines.push(Line::raw(format!("  {row}")));
            }
        }
    }

    fn overview(
        &mut self,
        p: &Popup,
        spinner: Span<'static>,
        color: impl FnOnce(super::summary::Tone) -> Color,
    ) {
        let i = &p.status.inhibition;
        let o = &p.status.observation;
        let state = p.prevention(0);
        let status = state.diagnostic;
        let ink = color(state.tone);
        let reason = match i.reason.as_str() {
            "working" => "Agents working",
            "no_work" => "No active work",
            "observation_grace" => "Waiting for fresh data",
            "release_grace" => "Release delay",
            "paused" => "Paused",
            "ineligible" if p.checking() => "Checking Herdr…",
            "ineligible" => "Prerequisites not confirmed",
            "shutdown" => "Shutting down",
            "unavailable" => "Monitor unavailable",
            _ => "Unknown",
        };
        let method = match i.backend.as_deref() {
            Some("hypridle-logind") => "Hypridle (logind)",
            Some("gnome-session") => "GNOME session manager",
            Some("kde-powerdevil") => "KDE PowerDevil",
            Some("macos-iokit") => "macOS (IOKit)",
            Some("windows-power-request") => "Windows power request",
            Some(other) => other,
            None => "Unknown",
        };
        let mut request = i.request_state.clone();
        if let Some(first) = request.get_mut(..1) {
            first.make_ascii_uppercase();
        }
        let needed = answer(i.desired);
        let held = answer(i.resource_owned);
        let data = if !p.status.available {
            "Unknown"
        } else if o.complete {
            "Complete"
        } else {
            "Incomplete"
        };
        let servers = match (o.servers_tracked, o.servers_current) {
            (Some(0), _) => "None tracked".into(),
            (Some(n), Some(current)) => format!("{current} of {n} up to date"),
            _ => "Unknown".into(),
        };
        let working = match o.working_agents_observed {
            Some(n) if o.complete => n.to_string(),
            Some(n) if n > 0 => format!("At least {n}"),
            _ => "Unknown".into(),
        };
        let timers = [
            ("Release in", i.release_in_ms),
            ("Retention left", i.retention_remaining_ms),
        ];
        let full_height = 11 + timers.iter().filter(|(_, ms)| ms.is_some()).count();
        if self.height >= full_height {
            self.title("Sleep prevention");
            self.lines.push(Line::from(vec![
                Span::raw(format!("  {:<n$}", "Status", n = self.value_column() - 2))
                    .fg(self.label),
                Span::raw(status).fg(ink).bold(),
            ]));
            self.field("Reason", reason);
            self.field("Method", method);
            self.field("Request", request);
            self.field("Needed", needed);
            self.field("Request held", held);
            for (label, ms) in timers {
                if let Some(ms) = ms {
                    self.field(label, seconds(ms));
                }
            }
            if self.remaining() > 4 {
                self.gap();
            }
            self.title("Herdr activity");
            let column = self.value_column();
            self.lines.push(Line::from(vec![
                Span::raw(format!("  {:<n$}", "Working agents", n = column - 4)).fg(self.label),
                spinner,
                Span::raw(working),
            ]));
            self.field("Agent data", data);
            self.field("Servers", servers);
        } else {
            // Keep transitions even when there is no room for separate timer
            // fields. At two rows or less the request shares this line too.
            let summary = match (state.tone, i.reason.as_str()) {
                (super::summary::Tone::Active, "release_grace") => state.detail,
                (super::summary::Tone::Active, "observation_grace") => format!(
                    "Retaining for {}s",
                    i.retention_remaining_ms.unwrap_or(0).div_ceil(1000)
                ),
                _ => status.to_owned(),
            };
            let prefix = if self.height <= 2 {
                format!("Request: {request} · ")
            } else {
                "Sleep prevention: ".into()
            };
            self.lines.push(Line::from(vec![
                Span::raw(prefix),
                Span::raw(summary).fg(ink).bold(),
            ]));
            if self.height >= 6 {
                self.field("Reason", reason);
            }
            if self.height >= 5 {
                self.field("Method", method);
            }
            if self.height >= 3 {
                let short = |value: &'static str| if value == "Unknown" { "?" } else { value };
                self.text(
                    &format!(
                        "Request: {request}  Needed: {}  Held: {}",
                        short(needed),
                        short(held)
                    ),
                    1,
                );
            }
            if self.remaining() > 0 {
                self.lines
                    .push(Line::from(vec![spinner, Span::raw(p.work_summary())]));
            }
            if self.height >= 7 {
                self.field("Agent data", data);
            }
            if self.height >= 4 {
                self.field("Servers", servers);
            }
        }
    }

    fn server(&mut self, p: &Popup) {
        let Some(s) = p.servers().get(p.server_index()) else {
            self.text(
                if p.details.is_some() {
                    "No servers tracked"
                } else {
                    "Server details unavailable"
                },
                1,
            );
            return;
        };
        let version = s.version.as_deref().unwrap_or("Unknown");
        let state = if s.current { "Current" } else { "Unknown" };
        let age = s
            .age_ms
            .map_or_else(|| "Unknown".into(), |ms| format!("{} ago", seconds(ms)));
        if self.height >= 8 {
            self.title("Server information");
        }
        if self.height >= 4 {
            let version_rows = self.height.saturating_sub(7).clamp(1, 3);
            self.multiline_field("Herdr version", version, version_rows);
            self.field("Agent list", state);
            self.field("Last update", age);
        } else if self.height >= 2 {
            self.text(&format!("Agent list: {state} · Herdr {version}"), 1);
            if self.height >= 3 {
                self.field("Last update", age);
            }
        }
        if self.height >= 8 {
            self.gap();
            self.title("Server address");
        }
        self.path(&s.endpoint, self.remaining());
    }

    fn details(&mut self, p: &Popup, appearance: &str) {
        let issues = p.issues();
        let notes = platform_notes(p);
        let spacious = self.height >= 9;
        let path = p
            .details
            .as_ref()
            .map_or("Settings path unavailable", |d| d.config_path.as_str());
        if let Some(issue) = issues.get(p.issue_index(&issues)) {
            if self.height == 1 {
                // Three warnings plus the selector leave a single shared row.
                let code = fit(&issue.code, self.width / 2, 1, false).remove(0);
                let width = self.width - Span::raw(&code).width() - 5;
                let path = fit(path, width, 1, true).remove(0);
                self.lines.push(Line::raw(format!("  {code} · {path}")));
                return;
            }
            if spacious {
                self.title(if p.checking() {
                    "Waiting for Herdr"
                } else {
                    "Current issues"
                });
            }
            let rows = if spacious { 3 } else { 1 };
            self.text(&format!("{}: {}", issue.code, issue.message), rows);
        }
        if spacious {
            if !issues.is_empty() {
                self.gap();
            }
            self.title("Configuration");
        }
        let appearance_rows = if appearance.is_empty() { 0 } else { 2 };
        // Keep one row per note even in a compact card. Spend spare rows on
        // the path before adding headings and a second line for each note.
        let minimum = notes.len() + usize::from(!appearance.is_empty());
        let reserve = usize::from(!notes.is_empty()) + notes.len() * 2 + appearance_rows;
        let path_rows = self
            .remaining()
            .saturating_sub(reserve)
            .max(self.remaining().saturating_sub(minimum).min(2))
            .max(1);
        self.path(path, path_rows);
        if !notes.is_empty() && self.remaining() > 0 {
            if self.remaining() > reserve && spacious {
                self.gap();
            }
            if self.remaining() > notes.len() + appearance_rows {
                self.title("Platform limits");
            }
            let mut remaining_notes = notes.len();
            for note in notes {
                remaining_notes -= 1;
                let reserved = remaining_notes + appearance_rows;
                self.text(note, self.remaining().saturating_sub(reserved).clamp(1, 2));
            }
        }
        if !appearance.is_empty() && self.remaining() > 0 {
            if self.remaining() > 3 {
                self.gap();
            }
            if self.remaining() > 1 {
                self.title("Appearance");
            }
            self.text(appearance, self.remaining());
        }
    }
}

fn answer(value: Option<bool>) -> &'static str {
    match value {
        Some(true) => "Yes",
        Some(false) => "No",
        None => "Unknown",
    }
}

fn seconds(ms: u64) -> String {
    match ms {
        0..=99 => "<0.1 seconds".into(),
        1000 => "1 second".into(),
        _ if ms.is_multiple_of(1000) => format!("{} seconds", ms / 1000),
        _ => format!("{:.1} seconds", ms as f64 / 1000.0),
    }
}

fn platform_notes(p: &Popup) -> Vec<&'static str> {
    let limitation = |code: &str| {
        p.status
            .diagnostics
            .as_ref()
            .is_some_and(|d| d.known_limitations.iter().any(|l| l == code))
    };
    let mut notes = vec![];
    if limitation("windows_modern_standby_battery") {
        notes.push("Windows Modern Standby may still allow sleep on battery power.");
    }
    let method = p.status.inhibition.backend.as_deref();
    if method == Some("kde-powerdevil") || limitation("kde_powerdevil_suppressed_owner_cleanup") {
        notes.push("PowerDevil 6.7.5 may keep a suppressed request after exit and reactivate it when allowed.");
    }
    if method == Some("hypridle-logind") {
        notes.push("Hypridle may also delay display-off/locking. Optional listener tuning: docs/troubleshooting.md#linux-screen-does-not-turn-off.");
    }
    notes
}

pub(super) fn rows(
    popup: &Popup,
    width: u16,
    height: u16,
    appearance: &str,
    (heading, label): (Color, Color),
    color: impl FnOnce(super::summary::Tone) -> Color,
    spinner: Span<'static>,
) -> Vec<Line<'static>> {
    let mut card = Card {
        lines: Vec::new(),
        width: width.into(),
        height: height.into(),
        heading,
        label,
    };
    match popup.diagnostic.page {
        Page::Overview => card.overview(popup, spinner, color),
        Page::Agents => card.agent(popup),
        Page::Details => card.details(popup, appearance),
        Page::Servers => card.server(popup),
    }
    card.lines
}
