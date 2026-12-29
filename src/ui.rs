mod background;
pub mod popup;

use crate::{
    model::Work,
    runtime::{
        bootstrap,
        ipc::{self, Details, Operation, Reply, SettingsPatch},
        paths::Paths,
    },
    status::{Issue, Status},
};
use crossterm::{
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute,
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Block, Paragraph},
};
use std::{io, time::Duration};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Main,
    Settings,
    Diagnostics,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    Pause,
    Start,
    Settings,
    Diagnostics,
    Delay,
    Method,
}
#[derive(Debug)]
pub enum Effect {
    None,
    Close,
    Navigate(View),
    Start,
    SetPaused(bool),
    ApplySettings(SettingsPatch),
}

/// Shared by the terminal loop and render/input tests. Only explicit controls emit effects.
pub struct Popup {
    pub status: Status,
    pub details: Option<Details>,
    pub view: View,
    pub focus: Control,
    pub scroll: usize,
    pub notice: String,
    pub operation_failure: Option<&'static str>,
}
impl Default for Popup {
    fn default() -> Self {
        Self {
            status: Status::unavailable("monitor_unavailable", "Monitor unavailable"),
            details: None,
            view: View::Main,
            focus: Control::Settings,
            scroll: 0,
            notice: String::new(),
            operation_failure: None,
        }
    }
}
fn usable(width: u16, height: u16) -> bool {
    width >= 50 && height >= 10
}
fn closes(key: &KeyEvent) -> bool {
    key.code == KeyCode::Char('q')
        || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
}
pub fn can_handle_key(width: u16, height: u16, key: &KeyEvent) -> bool {
    closes(key) || key.code == KeyCode::Esc || usable(width, height)
}
// Unlike the bounded log sanitizer, Diagnostics retains the entire message/path.
fn safe(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}
impl Popup {
    fn controls(&self) -> Vec<Control> {
        if self.view == View::Diagnostics {
            return vec![];
        }
        if self.view == View::Settings {
            return if cfg!(target_os = "linux") {
                vec![Control::Delay, Control::Method]
            } else {
                vec![Control::Delay]
            };
        }
        vec![
            if self.status.available {
                Control::Pause
            } else {
                Control::Start
            },
            Control::Settings,
            Control::Diagnostics,
        ]
    }
    fn reconcile_focus(&mut self) {
        if !self.controls().contains(&self.focus) {
            // A focused Pause must never silently turn into an armed Start on disconnect.
            self.focus = match self.view {
                View::Main => Control::Settings,
                View::Settings => Control::Delay,
                View::Diagnostics => Control::Diagnostics,
            };
        }
    }
    pub fn accept_snapshot(&mut self, reply: Reply) -> anyhow::Result<()> {
        self.status = Status::from_wire(reply.status)?;
        self.details = reply.details;
        self.reconcile_focus();
        Ok(())
    }
    pub fn accept_mutation(&mut self, reply: Reply) -> anyhow::Result<()> {
        self.operation_failure = reply
            .error
            .as_ref()
            .map(|_| "Change failed; check config and current values.");
        self.notice = reply
            .error
            .map(|i| i.message)
            .unwrap_or_else(|| "Change applied".into());
        self.status = Status::from_wire(reply.status)?;
        // Mutation replies normally omit Details. Do not predict settings from the keypress.
        // Disable editing until the following read-only snapshot supplies effective settings.
        self.details = None;
        self.reconcile_focus();
        Ok(())
    }
    pub fn record_operation(&mut self, message: &str, failure: Option<&'static str>) {
        self.notice = message.into();
        self.operation_failure = failure;
    }
    pub fn unavailable(&mut self, code: &str) {
        self.status = Status::unavailable(code, "Monitor unavailable");
        self.details = None;
        self.reconcile_focus();
    }
    pub fn navigate_with(
        &mut self,
        target: View,
        spawn: impl FnOnce(View) -> anyhow::Result<()>,
    ) -> bool {
        match spawn(target) {
            Ok(()) => true,
            Err(_) => {
                self.record_operation(
                    "Window could not open; try again or close and run show",
                    Some("Window could not open; old window kept open."),
                );
                false
            }
        }
    }
    pub fn from_snapshot(view: View, reply: Reply) -> anyhow::Result<Self> {
        let mut popup = Self {
            view,
            ..Self::default()
        };
        popup.accept_snapshot(reply)?;
        if view == View::Main && popup.status.available {
            popup.focus = Control::Pause;
        }
        Ok(popup)
    }
    pub fn handle_key(
        &mut self,
        key: KeyEvent,
        width: u16,
        height: u16,
        appearance: &str,
    ) -> Effect {
        if key.kind != KeyEventKind::Press || !can_handle_key(width, height, &key) {
            return Effect::None;
        }
        if closes(&key) {
            return Effect::Close;
        }
        if key.code == KeyCode::Esc {
            return match self.view {
                View::Main => Effect::Close,
                _ => Effect::Navigate(View::Main),
            };
        }
        self.reconcile_focus();
        let controls = self.controls();
        match key.code {
            KeyCode::Tab | KeyCode::Down | KeyCode::BackTab | KeyCode::Up
                if !controls.is_empty() =>
            {
                let index = controls.iter().position(|c| *c == self.focus).unwrap_or(0);
                let backwards = matches!(key.code, KeyCode::BackTab | KeyCode::Up)
                    || key.modifiers.contains(KeyModifiers::SHIFT);
                self.focus = controls
                    [(index + if backwards { controls.len() - 1 } else { 1 }) % controls.len()];
            }
            KeyCode::Char('s') if self.view == View::Main => {
                return Effect::Navigate(View::Settings);
            }
            KeyCode::Char('d') if self.view == View::Main => {
                return Effect::Navigate(View::Diagnostics);
            }
            KeyCode::Char('p') if self.view == View::Main && self.status.available => {
                return self.pause();
            }
            KeyCode::PageUp | KeyCode::PageDown | KeyCode::Home | KeyCode::End
                if self.view == View::Diagnostics =>
            {
                let height = self.content_height(height) as usize;
                let max = self
                    .diagnostic_rows(width, appearance)
                    .len()
                    .saturating_sub(height);
                let current = self.scroll.min(max);
                self.scroll = match key.code {
                    KeyCode::Home => 0,
                    KeyCode::End => max,
                    KeyCode::PageUp => current.saturating_sub(height),
                    _ => current.saturating_add(height).min(max),
                };
            }
            KeyCode::Left | KeyCode::Right => return self.adjust(key.code == KeyCode::Right),
            KeyCode::Enter | KeyCode::Char(' ') if controls.contains(&self.focus) => {
                match self.focus {
                    Control::Pause if self.status.available => return self.pause(),
                    Control::Start if !self.status.available => return Effect::Start,
                    Control::Settings => return Effect::Navigate(View::Settings),
                    Control::Diagnostics => return Effect::Navigate(View::Diagnostics),
                    Control::Method => return self.adjust(true),
                    _ => (),
                }
            }
            _ => (),
        }
        Effect::None
    }
    fn pause(&self) -> Effect {
        match &self.status.control {
            Some(c) => Effect::SetPaused(!c.paused),
            None => Effect::None,
        }
    }
    fn adjust(&self, forward: bool) -> Effect {
        if self.view != View::Settings || !self.status.available {
            return Effect::None;
        }
        let Some(details) = &self.details else {
            return Effect::None;
        };
        let patch = match self.focus {
            Control::Delay => SettingsPatch {
                release_delay_secs: Some(if forward {
                    details.config.release_delay_secs.saturating_add(1).min(60)
                } else {
                    details.config.release_delay_secs.saturating_sub(1)
                }),
                ..Default::default()
            },
            Control::Method if cfg!(target_os = "linux") => {
                let options = ["auto", "hypridle", "gnome", "kde"];
                let index = options
                    .iter()
                    .position(|s| *s == details.config.linux.backend)
                    .unwrap_or(0);
                SettingsPatch {
                    linux_backend: Some(options[(index + if forward { 1 } else { 3 }) % 4].into()),
                    ..Default::default()
                }
            }
            _ => return Effect::None,
        };
        Effect::ApplySettings(patch)
    }
    fn issues(&self) -> Vec<&Issue> {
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
    fn problem(&self) -> Option<String> {
        let issues = self.issues();
        let problem = if !self.status.available {
            "Monitoring unavailable"
        } else if issues.iter().any(|i| {
            matches!(
                i.code.as_str(),
                "invalid_config" | "config_write_or_reload_failed"
            )
        }) {
            "Settings problem"
        } else if self.status.inhibition.request_state == "failed"
            || self.status.inhibition.last_error.is_some()
        {
            "Sleep prevention problem"
        } else if self.status.inhibition.request_state == "suppressed" {
            "Desktop declined prevention"
        } else if issues.iter().any(|i| i.code != "pause_not_persisted") {
            "Monitoring problem"
        } else if !self.status.observation.complete {
            "Agent data incomplete"
        } else {
            return None;
        };
        Some(match self.view {
            View::Main => format!("{problem}; Diagnostics (d)."),
            View::Settings => format!("{problem}; Esc, then Diagnostics."),
            View::Diagnostics => problem.into(),
        })
    }
    fn warning_rows(&self) -> Vec<String> {
        let mut rows = vec![];
        if self
            .status
            .control
            .as_ref()
            .is_some_and(|c| !c.pause_persisted)
        {
            rows.push("PAUSE NOT SAVED: restart may undo Pause.".into());
        }
        if let Some(problem) = self.problem() {
            rows.push(problem);
        }
        if let Some(failure) = self.operation_failure {
            rows.push(failure.into());
        }
        rows
    }
    fn content_height(&self, height: u16) -> u16 {
        height.saturating_sub(self.warning_rows().len() as u16 + 2)
    }
    fn diagnostic_rows(&self, width: u16, appearance: &str) -> Vec<String> {
        let s = &self.status;
        let count = |n: Option<u64>| n.map(|n| n.to_string()).unwrap_or_else(|| "unknown".into());
        let mut records = vec![
            format!(
                "Observation: {:?}; complete: {}",
                s.observation.work, s.observation.complete
            ),
            format!(
                "Working agents: {}; tracked servers: {}",
                count(s.observation.working_agents_observed),
                count(s.observation.servers_tracked)
            ),
            format!(
                "Current servers: {}; unknown servers: {}",
                count(s.observation.servers_current),
                count(s.observation.servers_unknown)
            ),
            format!(
                "Policy wants prevention: {:?}; resource owned: {:?}",
                s.inhibition.desired, s.inhibition.resource_owned
            ),
            format!(
                "Request: {}; reason: {}",
                s.inhibition.request_state, s.inhibition.reason
            ),
            format!(
                "Actual sleep-prevention method: {}",
                s.inhibition.backend.as_deref().unwrap_or("unknown")
            ),
        ];
        if let Some(ms) = s.inhibition.release_in_ms {
            records.push(format!(
                "Prevention release in: {ms}ms (not a sleep countdown)"
            ));
        }
        if let Some(ms) = s.inhibition.retention_remaining_ms {
            records.push(format!("Observation-loss retention remaining: {ms}ms"));
        }
        for issue in self.issues() {
            records.push(format!("{}: {}", issue.code, issue.message));
        }
        if !self.notice.is_empty() {
            records.push(format!("Last operation: {}", self.notice));
        }
        if let Some(d) = &self.details {
            records.push(format!("Config: {}", d.config_path));
            for server in &d.servers {
                records.push(format!(
                    "Server: {} — {}; age: {}; Herdr: {}",
                    server.endpoint,
                    if server.current { "current" } else { "unknown" },
                    server
                        .age_ms
                        .map(|age| format!("{age}ms"))
                        .unwrap_or_else(|| "unknown".into()),
                    server.version.as_deref().unwrap_or("unknown")
                ));
            }
        } else {
            records.push("Settings and server details unavailable.".into());
        }
        records.push("Configuration edits load automatically (checked every 2s). Invalid edits keep the last valid settings; correct and save the file to retry.".into());
        if s.diagnostics.as_ref().is_some_and(|d| {
            d.known_limitations
                .iter()
                .any(|l| l == "windows_modern_standby_battery")
        }) {
            records.push("Platform limitation (not a detected problem): Windows Modern Standby on battery may still sleep despite a request.".into());
        }
        if s.inhibition.backend.as_deref() == Some("kde-powerdevil")
            || s.diagnostics.as_ref().is_some_and(|d| {
                d.known_limitations
                    .iter()
                    .any(|l| l == "kde_powerdevil_suppressed_owner_cleanup")
            })
        {
            records.push("Platform limitation (not a detected problem): PowerDevil 6.7.5 can lose ownership of a user-suppressed request; it can outlive the monitor and reactivate when allowed. See docs/compatibility.md.".into());
        }
        if s.inhibition.backend.as_deref() == Some("hypridle-logind") {
            records.push("Hypridle may also delay display-off/locking while honoring an idle request. Optional listener tuning: docs/troubleshooting.md#linux-screen-does-not-turn-off.".into());
        }
        if !appearance.is_empty() {
            records.push(format!("Appearance only: {appearance}"));
        }
        records
            .into_iter()
            .flat_map(|r| wrap(&safe(&r), width))
            .collect()
    }
}

fn work_summary(status: &Status) -> String {
    if !status.available {
        return "Agent activity is unknown".into();
    }
    let count = status.observation.working_agents_observed.unwrap_or(0);
    if count > 0 {
        format!(
            "{}{} agent{} working",
            if status.observation.complete {
                ""
            } else {
                "At least "
            },
            count,
            if count == 1 { "" } else { "s" }
        )
    } else if status.observation.complete && status.observation.work == Work::None {
        "No agents working".into()
    } else {
        "Agent activity is unknown".into()
    }
}
fn prevention_summary(status: &Status) -> String {
    let i = &status.inhibition;
    if !status.available {
        return "Sleep prevention status is unknown".into();
    }
    let paused = status.control.as_ref().is_some_and(|c| c.paused);
    if paused {
        return match i.resource_owned {
            Some(false) => "Sleep prevention is paused",
            Some(true) => "Paused; sleep request not yet cleared",
            None => "Paused; request cleanup is unconfirmed",
        }
        .into();
    }
    match i.request_state.as_str() {
        "failed" => return "Sleep prevention failed; see Diagnostics".into(),
        "suppressed" => return "Sleep prevention declined by the desktop".into(),
        "releasing" => return "Sleep prevention is switching off".into(),
        "pending" => return "Sleep prevention is waiting for approval".into(),
        "unknown" => return "Sleep prevention status is unknown".into(),
        _ => (),
    }
    if i.resource_owned.is_none() {
        return "Sleep prevention status is unknown".into();
    }
    if i.reason == "observation_grace" && i.resource_owned == Some(true) {
        return format!(
            "Data unavailable; retaining request {}s",
            i.retention_remaining_ms.unwrap_or(0).div_ceil(1000)
        );
    }
    if i.desired == Some(true) && i.resource_owned == Some(true) && i.request_state == "accepted" {
        return if i.reason == "release_grace" {
            format!(
                "Sleep prevention switches off in {}s",
                i.release_in_ms.unwrap_or(0).div_ceil(1000)
            )
        } else {
            "Idle sleep prevention is on".into()
        };
    }
    if i.reason == "ineligible" {
        return "Sleep prevention cannot start; see Diagnostics".into();
    }
    if i.resource_owned == Some(true) {
        return "Sleep request remains; see Diagnostics".into();
    }
    if i.desired == Some(true) {
        "Sleep prevention is not yet on".into()
    } else {
        "Idle sleep prevention is off".into()
    }
}
// Wrap by terminal-cell width, retaining every character, including unbroken paths.
fn wrap(text: &str, width: u16) -> Vec<String> {
    let mut rows = vec![];
    let mut row = String::new();
    let mut used = 0;
    let span = Span::raw(text);
    for grapheme in span.styled_graphemes(Style::default()) {
        let cells = Span::raw(grapheme.symbol).width();
        if used + cells > usize::from(width) && !row.is_empty() {
            rows.push(std::mem::take(&mut row));
            used = 0;
        }
        row.push_str(grapheme.symbol);
        used += cells;
    }
    rows.push(row);
    rows
}
fn control(label: &str, selected: bool) -> Span<'static> {
    Span::styled(
        format!("{}[{label}]", if selected { "> " } else { "  " }),
        if selected {
            Style::default().fg(Color::Cyan)
        } else {
            Style::default()
        },
    )
}
pub fn draw(f: &mut Frame, popup: &Popup, (background, appearance): (Color, &str)) {
    let area = f.area();
    f.render_widget(
        Block::default().style(Style::default().bg(background)),
        area,
    );
    let warnings = popup.warning_rows();
    if !usable(area.width, area.height) {
        let heading = if popup
            .status
            .control
            .as_ref()
            .is_some_and(|c| !c.pause_persisted)
        {
            "PAUSE NOT SAVED"
        } else {
            "Resize to 50x10"
        };
        let escape = if popup.view == View::Main {
            "Esc: close"
        } else {
            "Esc: back"
        };
        f.render_widget(
            Paragraph::new(format!(
                "{heading}\nResize to 50x10\n{escape}; q/CtrlC: close"
            )),
            area,
        );
        return;
    }
    if popup.view == View::Diagnostics {
        let warning_height = warnings.len() as u16;
        for (y, warning) in warnings.iter().enumerate() {
            f.render_widget(
                Paragraph::new(warning.as_str()).style(Style::default().fg(Color::Yellow)),
                Rect::new(area.x, area.y + y as u16, area.width, 1),
            );
        }
        let height = popup.content_height(area.height);
        let rows = popup.diagnostic_rows(area.width, appearance);
        let scroll = popup.scroll.min(rows.len().saturating_sub(height as usize));
        let lines: Vec<_> = rows
            .into_iter()
            .skip(scroll)
            .take(height as usize)
            .map(Line::from)
            .collect();
        f.render_widget(
            Paragraph::new(lines),
            Rect::new(area.x, area.y + warning_height, area.width, height),
        );
        f.render_widget(
            Paragraph::new("PgUp/PgDn/Home/End: scroll\nEsc: back; q/CtrlC: close"),
            Rect::new(area.x, area.bottom() - 2, area.width, 2),
        );
        return;
    }
    let mut lines = vec![];
    match popup.view {
        View::Main => {
            lines.push(Line::from(work_summary(&popup.status)));
            lines.push(Line::from(prevention_summary(&popup.status)));
            let primary = if !popup.status.available {
                "Start monitoring"
            } else if popup.status.control.as_ref().is_some_and(|c| c.paused) {
                "Resume sleep prevention"
            } else {
                "Pause sleep prevention"
            };
            // Spend spare rows on small separation, never on a stretch region or warning placeholders.
            if area.height >= 9 + warnings.len() as u16 {
                lines.push(Line::from(""));
            }
            lines.push(Line::from(control(
                primary,
                matches!(popup.focus, Control::Pause | Control::Start),
            )));
            lines.push(Line::from(control(
                "Settings",
                popup.focus == Control::Settings,
            )));
            lines.push(Line::from(control(
                "Diagnostics",
                popup.focus == Control::Diagnostics,
            )));
        }
        View::Settings => {
            let config = popup
                .details
                .as_ref()
                .filter(|_| popup.status.available)
                .map(|d| &d.config);
            let delay = config
                .map(|c| format!("{}s", c.release_delay_secs))
                .unwrap_or_else(|| "loading".into());
            let label = format!("Keep sleep prevention after agents finish: {delay}");
            let selected = popup.focus == Control::Delay;
            let text = control(&label, selected).content.into_owned();
            lines.extend(wrap(&text, area.width).into_iter().map(|row| {
                Line::styled(
                    row,
                    if selected {
                        Style::default().fg(Color::Cyan)
                    } else {
                        Style::default()
                    },
                )
            }));
            if cfg!(target_os = "linux") {
                let method = config
                    .map(|c| c.linux.backend.as_str())
                    .unwrap_or("loading");
                lines.push(Line::from(control(
                    &format!("Advanced sleep-prevention method: {method}"),
                    popup.focus == Control::Method,
                )));
            }
            if !popup.status.available {
                lines.push(Line::from("Settings unavailable until monitoring answers."));
            }
            lines.push(Line::from(
                "Left/Right adjusts (0–60s); saves automatically.",
            ));
        }
        View::Diagnostics => unreachable!(),
    }
    lines.extend(
        warnings
            .iter()
            .map(|warning| Line::styled(warning.clone(), Style::default().fg(Color::Yellow))),
    );
    if warnings.is_empty() && !popup.notice.is_empty() {
        lines.push(Line::from(safe(&popup.notice)));
    }
    if area.height as usize > lines.len() + 2 {
        lines.push(Line::from(""));
    }
    if popup.view == View::Main {
        lines.push(Line::from("Enter/Space: select; Tab/Up/Down: focus"));
        lines.push(Line::from("p: Pause/Resume; s/d: open; Esc/q/CtrlC: close"));
    } else {
        lines.push(Line::from("Tab/Up/Down: focus; Left/Right: adjust"));
        lines.push(Line::from("Esc: back; q/CtrlC: close"));
    }
    f.render_widget(Paragraph::new(lines), area);
}
struct TerminalGuard;
impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
    }
}
fn panic_restore() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = terminal::disable_raw_mode();
            let _ = execute!(io::stdout(), LeaveAlternateScreen);
            previous(info);
        }));
    });
}
pub async fn run() -> anyhow::Result<()> {
    let background = background::load();
    let view = View::from_env()?;
    let paths = Paths::get()?;
    // Leave a replaceable Windows checkout without creating a state
    // directory just to display an unavailable monitor.
    #[cfg(windows)]
    std::env::set_current_dir(std::env::temp_dir())?;
    panic_restore();
    terminal::enable_raw_mode()?;
    let _guard = TerminalGuard;
    execute!(io::stdout(), EnterAlternateScreen)?;
    let backend = ratatui::backend::CrosstermBackend::new(io::stdout());
    let mut terminal = ratatui::Terminal::new(backend)?;
    let mut popup = Popup {
        view,
        ..Popup::default()
    };
    let mut opening = true;
    let mut refresh = tokio::time::Instant::now();
    loop {
        if crate::runtime::update::pending(&paths)? {
            break;
        }
        if tokio::time::Instant::now() >= refresh {
            match ipc::query(&paths.endpoint, Operation::GetStatus { details: true }).await {
                Ok(reply) if opening => popup = Popup::from_snapshot(view, reply)?,
                Ok(reply) => popup.accept_snapshot(reply)?,
                Err(e) => popup.unavailable(e.code),
            }
            opening = false;
            refresh = tokio::time::Instant::now() + Duration::from_secs(1);
        }
        terminal.draw(|f| draw(f, &popup, background))?;
        if !event::poll(Duration::from_millis(100))? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        let size = terminal.size()?;
        let operation = match popup.handle_key(key, size.width, size.height, background.1) {
            Effect::None => continue,
            Effect::Close => break,
            Effect::Navigate(target) => {
                if popup.navigate_with(target, popup::spawn_transition) {
                    break;
                }
                continue;
            }
            Effect::Start => {
                let (message, failure) = match crate::herdr::discovery::Registration::from_env() {
                    Ok(registration) => match bootstrap::ensure(registration).await {
                        Ok(_) => ("Monitoring started", None),
                        Err(_) => (
                            "Start failed; inspect Herdr plugin logs",
                            Some("Start failed: inspect Herdr plugin logs."),
                        ),
                    },
                    Err(_) => (
                        "No Herdr invocation context; reopen through its plugin action",
                        Some("Start failed: reopen via Herdr plugin action."),
                    ),
                };
                popup.record_operation(message, failure);
                refresh = tokio::time::Instant::now();
                continue;
            }
            Effect::SetPaused(paused) => Operation::SetPaused { paused },
            Effect::ApplySettings(patch) => Operation::ApplySettings { patch },
        };
        match ipc::query(&paths.endpoint, operation).await {
            Ok(reply) => popup.accept_mutation(reply)?,
            Err(e) => {
                popup.record_operation(
                    "Operation not acknowledged; check status before retrying",
                    Some("Change not confirmed; check state before retrying."),
                );
                popup.unavailable(e.code);
            }
        }
        // Acknowledgements carry Status, not effective Settings. Requery read-only.
        refresh = tokio::time::Instant::now();
    }
    Ok(())
}
