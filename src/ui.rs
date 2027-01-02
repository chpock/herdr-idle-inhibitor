//! Popup input and monitor interaction. Rendering and pointer hit testing share one layout.
mod agents;
mod background;
mod diagnostics;
pub mod indicator;
pub mod popup;
mod render;
mod summary;

use crate::{
    herdr::discovery::Registration,
    runtime::{
        bootstrap,
        ipc::{self, Details, Operation, Reply, SettingsPatch},
        paths::Paths,
    },
    status::Status,
};
use crossterm::{
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
        KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    },
    execute,
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};
pub use render::draw;
use std::{io, time::Duration};

/// Formats the shared prevention state and any independent monitor warning.
pub fn indicator_label(status: &Status) -> String {
    let prevention = summary::classify_prevention(status, None, 0);
    let warning = summary::has_additional_warning(status, prevention.token);
    format!("☕ {}{}", prevention.token, if warning { "!" } else { "" })
}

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
/// Only the latest action in this popup can have local feedback. Keep the
/// requested value, not the selection, which may move while the error is shown.
pub struct ActionFailure {
    action: Effect,
    message: &'static str,
    rejected_edit: bool,
}

impl Effect {
    fn observed(&self, status: &Status, details: Option<&Details>) -> bool {
        match self {
            Self::Start => status.available,
            Self::SetPaused(paused) => status.control.as_ref().is_some_and(|c| c.paused == *paused),
            Self::ApplySettings(patch) => details.is_some_and(|d| {
                patch
                    .release_delay_secs
                    .is_none_or(|secs| secs == d.config.release_delay_secs)
                    && patch
                        .linux_backend
                        .as_ref()
                        .is_none_or(|method| *method == d.config.linux.backend)
            }),
            _ => false,
        }
    }

    fn failure_message(&self, lost_reply: bool) -> &'static str {
        match self {
            Self::SetPaused(true) if lost_reply => "Pause not confirmed. Check status.",
            Self::SetPaused(false) if lost_reply => "Resume not confirmed. Check status.",
            Self::SetPaused(true) => "Pause failed. Check the settings file.",
            Self::SetPaused(false) => "Resume failed. Check the settings file.",
            Self::ApplySettings(p) if p.release_delay_secs.is_some() => {
                if lost_reply {
                    "Release delay not confirmed. Check value."
                } else {
                    "Could not save release delay. Check file."
                }
            }
            Self::ApplySettings(_) if lost_reply => "Linux method not confirmed. Check value.",
            Self::ApplySettings(_) => "Could not save Linux method. Check file.",
            _ => unreachable!("only pause and settings send edits"),
        }
    }
}

pub struct Popup {
    pub status: Status,
    pub details: Option<Details>,
    pub view: View,
    pub focus: Control,
    pub diagnostic: diagnostics::DiagnosticState,
    pub operation_failure: Option<ActionFailure>,
    /// The last monitor reported a failed Pause save. This says nothing
    /// about the current Pause state while the monitor is unreachable.
    pub unsaved_at_disconnect: bool,
}
impl Default for Popup {
    fn default() -> Self {
        Self {
            status: Status::unavailable("monitor_unavailable", "Monitor unavailable"),
            details: None,
            view: View::Main,
            focus: Control::Settings,
            diagnostic: Default::default(),
            operation_failure: None,
            unsaved_at_disconnect: false,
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

impl Popup {
    fn read_operation(&self) -> Operation {
        // Older monitors reject unknown operations instead of replying with a capability error.
        if self.viewing_agents() && self.details.as_ref().is_some_and(|d| d.supports_agents) {
            Operation::GetAgents
        } else {
            Operation::GetStatus { details: true }
        }
    }

    fn controls(&self) -> &'static [Control] {
        use Control::*;
        match self.view {
            View::Main if self.status.available => &[Pause, Settings, Diagnostics],
            View::Main => &[Start, Settings, Diagnostics],
            View::Settings if !self.status.available || self.details.is_none() => &[],
            View::Settings if cfg!(target_os = "linux") => &[Delay, Method],
            View::Settings => &[Delay],
            View::Diagnostics => &[],
        }
    }

    fn reconcile_focus(&mut self) {
        // Readback temporarily hides the settings. Keep the adjusted row selected.
        if self.view == View::Settings
            && self.controls().is_empty()
            && matches!(self.focus, Control::Delay | Control::Method)
        {
            return;
        }
        if !self.controls().contains(&self.focus) {
            // A lost connection must never turn Enter on Pause into Start (or vice versa).
            self.focus = match self.view {
                View::Main => Control::Settings,
                View::Settings => Control::Delay,
                View::Diagnostics => Control::Diagnostics,
            };
        }
    }

    pub fn restore_focus(&mut self, origin: View) {
        if self.view == View::Main {
            match origin {
                View::Settings => self.focus = Control::Settings,
                View::Diagnostics => self.focus = Control::Diagnostics,
                View::Main => (),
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

    pub fn accept_snapshot(&mut self, reply: Reply) -> anyhow::Result<()> {
        let was_available = self.status.available;
        self.status = Status::from_wire(reply.status)?;
        self.details = reply.details;
        if self.view == View::Diagnostics {
            if self.viewing_agents()
                && let Some(details) = &mut self.details
            {
                self.diagnostic.agents.update(details);
            }
            self.reconcile_diagnostic_selection();
        }
        if self.operation_failure.as_ref().is_some_and(|failure| {
            (!matches!(failure.action, Effect::Start) || !was_available)
                && failure.action.observed(&self.status, self.details.as_ref())
        }) {
            self.operation_failure = None;
        }
        self.reconcile_focus();
        Ok(())
    }

    pub fn accept_mutation(
        &mut self,
        action: Effect,
        response: Result<Reply, ipc::QueryError>,
    ) -> anyhow::Result<()> {
        let reply = match response {
            Ok(reply) => reply,
            Err(e) => {
                self.fail(action.failure_message(true), action);
                // Missing an edit reply does not mean the following read has
                // failed too. Wait for it before suggesting a manual Start.
                if self.view == View::Settings {
                    self.details = None;
                } else {
                    self.unavailable(e.code);
                }
                return Ok(());
            }
        };
        self.status = Status::from_wire(reply.status)?;
        // Saving Pause can fail *after* it takes effect. The persistent unsaved
        // warning explains that case; a refused Resume needs its own explanation.
        if reply.error.is_some()
            && !(matches!(action, Effect::SetPaused(true)) && self.paused() && self.unsaved())
        {
            self.operation_failure = Some(ActionFailure {
                message: action.failure_message(false),
                action,
                rejected_edit: true,
            });
        } else {
            self.operation_failure = None;
        }
        // Mutation replies omit details. Do not predict a setting from the keypress
        // or allow another adjustment before reading back the effective value.
        self.details = None;
        self.reconcile_focus();
        Ok(())
    }

    pub fn fail(&mut self, message: &'static str, action: Effect) {
        self.operation_failure = Some(ActionFailure {
            message,
            action,
            rejected_edit: false,
        });
    }

    pub fn unavailable(&mut self, code: &str) {
        if self.status.available {
            self.unsaved_at_disconnect = self.unsaved();
        }
        self.status = Status::unavailable(code, "Monitor unavailable");
        self.details = None;
        self.reconcile_focus();
    }

    pub fn navigate_with(
        &mut self,
        target: View,
        spawn: impl FnOnce(View) -> anyhow::Result<()>,
    ) -> bool {
        if spawn(target).is_ok() {
            return true;
        }
        self.fail(
            "Could not open window. Try again.",
            Effect::Navigate(target),
        );
        false
    }

    pub fn handle_key(
        &mut self,
        key: KeyEvent,
        width: u16,
        height: u16,
        _appearance: &str,
    ) -> Effect {
        use KeyCode::*;
        if key.kind != KeyEventKind::Press || !can_handle_key(width, height, &key) {
            return Effect::None;
        }
        if closes(&key) {
            return Effect::Close;
        }
        self.reconcile_focus();
        let controls = self.controls();
        match key.code {
            Esc if self.view == View::Main => Effect::Close,
            Esc => Effect::Navigate(View::Main),
            Char('s') if self.view != View::Settings => Effect::Navigate(View::Settings),
            Char('d') if self.view != View::Diagnostics => Effect::Navigate(View::Diagnostics),
            Char('p') if self.view == View::Main && self.status.available => self.pause(),
            code if self.view == View::Diagnostics => {
                self.diagnostic_key(
                    if code == Tab && key.modifiers.contains(KeyModifiers::SHIFT) {
                        BackTab
                    } else {
                        code
                    },
                );
                Effect::None
            }
            Tab | Down | BackTab | Up if !controls.is_empty() => {
                let index = controls.iter().position(|c| *c == self.focus).unwrap();
                let backwards =
                    matches!(key.code, BackTab | Up) || key.modifiers.contains(KeyModifiers::SHIFT);
                self.focus = controls
                    [(index + if backwards { controls.len() - 1 } else { 1 }) % controls.len()];
                Effect::None
            }
            Left | Right => self.adjust(key.code == Right),
            Enter | Char(' ') if self.view == View::Main => match self.focus {
                Control::Pause => self.pause(),
                Control::Start => Effect::Start,
                Control::Settings => Effect::Navigate(View::Settings),
                Control::Diagnostics => Effect::Navigate(View::Diagnostics),
                _ => Effect::None,
            },
            _ => Effect::None,
        }
    }

    pub fn handle_mouse(
        &mut self,
        mouse: MouseEvent,
        width: u16,
        height: u16,
        appearance: &str,
    ) -> Effect {
        if !usable(width, height) || mouse.column >= width || mouse.row >= height {
            return Effect::None;
        }
        if mouse.kind != MouseEventKind::Down(MouseButton::Left) {
            return Effect::None;
        }
        let Some(hit) = self.hit(width, height, mouse.column, mouse.row) else {
            return Effect::None;
        };
        match hit {
            render::Hit::Tab(page) => {
                self.select_diagnostic_page(page);
                Effect::None
            }
            render::Hit::Key(focus, key) => {
                if let Some(control) = focus {
                    self.focus = control;
                }
                self.handle_key(
                    KeyEvent::new(key, KeyModifiers::NONE),
                    width,
                    height,
                    appearance,
                )
            }
        }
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
        let mut patch = SettingsPatch::default();
        match self.focus {
            Control::Delay => {
                let n = details.config.release_delay_secs;
                patch.release_delay_secs = Some(match (forward, n) {
                    (false, 0) | (true, 60) => return Effect::None,
                    (true, _) => n + 1,
                    (false, _) => n - 1,
                });
            }
            Control::Method if cfg!(target_os = "linux") => {
                let options = ["auto", "hypridle", "gnome", "kde"];
                let Some(index) = options
                    .iter()
                    .position(|s| *s == details.config.linux.backend)
                else {
                    return Effect::None;
                };
                let step = if forward { 1 } else { options.len() - 1 };
                patch.linux_backend = Some(options[(index + step) % options.len()].into());
            }
            _ => return Effect::None,
        }
        Effect::ApplySettings(patch)
    }
}

struct TerminalGuard;
impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = execute!(
            io::stdout(),
            DisableMouseCapture,
            LeaveAlternateScreen,
            crossterm::cursor::Show
        );
        let _ = terminal::disable_raw_mode();
    }
}
fn panic_restore() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            drop(TerminalGuard);
            previous(info);
        }));
    });
}

// The first menu row can mean Start, Pause or Resume at the same coordinates.
// A redraw with a different action must not reinterpret input buffered by the
// terminal during IPC. Ordinary polls and rapid adjustments keep their input.
#[derive(Debug, PartialEq, Eq)]
enum Targets {
    Menu(Option<bool>),
    Adjust { delay: u64, method: String },
    ReadOnly,
    StaleSelection,
}

impl Targets {
    fn visible(popup: &Popup) -> Self {
        match popup.view {
            View::Main => Self::Menu(popup.status.control.as_ref().map(|c| c.paused)),
            View::Settings if !popup.controls().is_empty() => {
                let config = &popup.details.as_ref().unwrap().config;
                Self::Adjust {
                    delay: config.release_delay_secs,
                    method: config.linux.backend.clone(),
                }
            }
            _ => Self::ReadOnly,
        }
    }

    // Repeated arrows are relative to our own successful adjustment, even
    // when leaving 0 or 60. This only admits more input if readback agrees;
    // it never supplies the value rendered on screen.
    fn adjusted(&mut self, edit: &Effect) {
        if let (Self::Adjust { delay, method }, Effect::ApplySettings(patch)) = (self, edit) {
            if let Some(n) = patch.release_delay_secs {
                *delay = n;
            }
            if let Some(name) = &patch.linux_backend {
                method.clone_from(name);
            }
        }
    }
}

type InputContext = (ratatui::layout::Size, Targets);

fn buffered_shortcut(
    popup: &mut Popup,
    previous: Option<&InputContext>,
    current: &InputContext,
    mut next: impl FnMut() -> io::Result<Option<Event>>,
) -> io::Result<Option<Event>> {
    if previous == Some(current) {
        return Ok(None);
    }
    let view = popup.view;
    let size = current.0;
    let mut shortcut = None;
    while let Some(event) = next()? {
        // A changed list invalidates vertical arrows, not tab navigation or Back/Close.
        if let Event::Mouse(mouse) = &event
            && view == View::Diagnostics
            && previous.is_some_and(|old| old.0 == size)
            && usable(size.width, size.height)
            && mouse.kind == MouseEventKind::Down(MouseButton::Left)
            && let Some(hit) = popup.hit(size.width, size.height, mouse.column, mouse.row)
        {
            match hit {
                render::Hit::Tab(page) if shortcut.is_none() => {
                    popup.select_diagnostic_page(page);
                }
                render::Hit::Key(_, code) => match code {
                    KeyCode::Left | KeyCode::Right if shortcut.is_none() => {
                        popup.diagnostic_key(code);
                    }
                    KeyCode::Esc | KeyCode::Char('q') => {
                        shortcut.get_or_insert(event);
                    }
                    _ => (),
                },
                render::Hit::Tab(_) => (),
            }
            continue;
        }

        if let Event::Key(key) = event
            && key.kind == KeyEventKind::Press
        {
            if closes(&key) {
                return Ok(Some(Event::Key(key)));
            }
            if key.code == KeyCode::Esc
                || key.code == KeyCode::Char('s') && view != View::Settings
                || key.code == KeyCode::Char('d') && view != View::Diagnostics
            {
                shortcut.get_or_insert(Event::Key(key));
            } else if view == View::Diagnostics
                && shortcut.is_none()
                && matches!(
                    key.code,
                    KeyCode::Tab | KeyCode::BackTab | KeyCode::Left | KeyCode::Right
                )
            {
                // Tab changes are local. Apply them in order before redrawing,
                // leaving the shortcut slot for a subsequent Back or Close.
                popup.handle_key(key, size.width, size.height, "");
            }
        }
    }
    Ok(shortcut)
}

pub async fn run() -> anyhow::Result<()> {
    let background = background::load();
    let view = View::from_env()?;
    let paths = Paths::get()?;
    // Leave a replaceable Windows checkout without creating a state directory just to display status.
    #[cfg(windows)]
    std::env::set_current_dir(std::env::temp_dir())?;
    panic_restore();
    terminal::enable_raw_mode()?;
    let _guard = TerminalGuard;
    execute!(io::stdout(), EnterAlternateScreen, EnableMouseCapture)?;
    let backend = ratatui::backend::CrosstermBackend::new(io::stdout());
    let mut terminal = ratatui::Terminal::new(backend)?;
    let mut popup = Popup {
        view,
        ..Popup::default()
    };
    let mut opening = true;
    let mut displayed: Option<InputContext> = None;
    let opened = tokio::time::Instant::now();
    let mut refresh = opened;
    let mut sampled = opened;
    loop {
        if crate::runtime::update::pending(&paths)? {
            break;
        }
        if tokio::time::Instant::now() >= refresh {
            let mut read = std::pin::pin!(ipc::query(&paths.endpoint, popup.read_operation()));
            let response =
                if view == View::Settings && popup.status.available && popup.details.is_none() {
                    // Avoid flashing a loading screen between fast consecutive edits.
                    // Keep the original query (and its deadline) on a slow readback.
                    match tokio::time::timeout(Duration::from_millis(100), &mut read).await {
                        Ok(reply) => reply,
                        Err(_) => {
                            terminal.draw(|f| draw(f, &popup, background))?;
                            displayed = None;
                            read.await
                        }
                    }
                } else {
                    read.await
                };
            let choices = popup.diagnostic_choices();
            match response {
                Ok(reply) if opening => popup = Popup::from_snapshot(view, reply)?,
                Ok(reply) => popup.accept_snapshot(reply)?,
                Err(e) => popup.unavailable(e.code),
            }
            if let Some((_, targets)) = &mut displayed
                && choices != popup.diagnostic_choices()
            {
                *targets = Targets::StaleSelection;
            }
            if opening && view == View::Diagnostics {
                popup.diagnostic.agents.init_session();
            }
            if opening
                && let Ok(value) = std::env::var("IDLE_INHIBITOR_RETURN")
                && let Ok(origin) = value.parse()
            {
                popup.restore_focus(origin);
            }
            opening = false;
            let delay = if popup.checking() { 150 } else { 1000 };
            sampled = tokio::time::Instant::now();
            refresh = sampled + Duration::from_millis(delay);
        }
        let size = terminal.size()?;
        let targets = (size, Targets::visible(&popup));
        let shortcut = buffered_shortcut(&mut popup, displayed.as_ref(), &targets, || {
            event::poll(Duration::ZERO)?.then(event::read).transpose()
        })?;
        popup.poll_locations();
        terminal.draw(|f| {
            render::draw_at(
                f,
                &popup,
                background,
                opened.elapsed().as_millis(),
                sampled.elapsed().as_millis() as u64,
            )
        })?;
        displayed = Some(targets);
        let input = match shortcut {
            Some(event) => event,
            None if event::poll(Duration::from_millis(100))? => event::read()?,
            None => continue,
        };
        if terminal.size()? != size
            && !matches!(&input, Event::Key(k) if closes(k) || k.code == KeyCode::Esc)
        {
            continue;
        }
        let effect = match input {
            Event::Key(key) => popup.handle_key(key, size.width, size.height, background.1),
            Event::Mouse(mouse) => popup.handle_mouse(mouse, size.width, size.height, background.1),
            _ => continue,
        };
        let operation = match &effect {
            Effect::None => continue,
            Effect::Close => break,
            Effect::Navigate(target) => {
                if popup.navigate_with(*target, popup::spawn_transition) {
                    break;
                }
                continue;
            }
            Effect::Start => {
                terminal.draw(|f| render::starting(f, background.0))?;
                displayed = None;
                let failure = match Registration::from_env() {
                    Ok(registration) => bootstrap::ensure(registration)
                        .await
                        .err()
                        .map(|_| "Start failed. Check the Herdr plugin log."),
                    Err(_) => Some("Start failed. Open via Herdr's show action."),
                };
                popup.operation_failure = None;
                if let Some(message) = failure {
                    popup.fail(message, Effect::Start);
                }
                refresh = tokio::time::Instant::now();
                continue;
            }
            Effect::SetPaused(paused) => Operation::SetPaused { paused: *paused },
            Effect::ApplySettings(patch) => Operation::ApplySettings {
                patch: patch.clone(),
            },
        };
        let response = ipc::query(&paths.endpoint, operation).await;
        if response.as_ref().is_ok_and(|reply| reply.error.is_none()) {
            if let Some((_, targets)) = &mut displayed {
                targets.adjusted(&effect);
            }
        } else {
            displayed = None;
        }
        popup.accept_mutation(effect, response)?;
        refresh = tokio::time::Instant::now();
    }
    Ok(())
}

#[cfg(test)]
mod input_tests {
    use super::*;
    use ratatui::layout::Size;

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn membership_refresh_keeps_navigation_clicks_but_not_selector_input() {
        let size = Size::new(74, 20);
        let prior = (size, Targets::StaleSelection);
        let current = (size, Targets::ReadOnly);
        let mut popup = Popup {
            view: View::Diagnostics,
            ..Popup::default()
        };
        popup.details = Some(crate::runtime::ipc::Details {
            supports_agents: true,
            agents: None,
            prevention_age_ms: None,
            config: Default::default(),
            config_path: String::new(),
            servers: ["/b.sock", "/a.sock"]
                .map(|endpoint| crate::runtime::ipc::ServerRow {
                    endpoint: endpoint.into(),
                    socket_id: None,
                    current: true,
                    age_ms: None,
                    version: None,
                })
                .into(),
        });
        popup.diagnostic_key(KeyCode::Left);
        assert!(matches!(
            popup.hit(74, 20, 45, 3),
            Some(render::Hit::Key(None, KeyCode::Down))
        ));
        for (column, row, keep) in [(5, 1, true), (68, 19, true), (54, 19, true), (45, 3, false)] {
            popup.diagnostic.page = diagnostics::Page::Servers;
            let click = Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column,
                row,
                modifiers: KeyModifiers::NONE,
            });
            let mut events = [key(KeyCode::Down), click.clone()].into_iter();
            let result =
                buffered_shortcut(&mut popup, Some(&prior), &current, || Ok(events.next()))
                    .unwrap();
            if row == 1 {
                assert_eq!(popup.diagnostic.page, diagnostics::Page::Overview);
            } else {
                assert_eq!(result, keep.then_some(click));
            }
        }
        for second in [KeyCode::Tab, KeyCode::Esc] {
            popup.diagnostic.page = diagnostics::Page::Servers;
            let mut events = [key(KeyCode::Tab), key(second)].into_iter();
            let result =
                buffered_shortcut(&mut popup, Some(&prior), &current, || Ok(events.next()))
                    .unwrap();
            if second == KeyCode::Tab {
                assert_eq!(popup.diagnostic.page, diagnostics::Page::Agents);
            } else {
                assert_eq!(result, Some(key(KeyCode::Esc)));
            }
        }
    }

    #[test]
    fn stale_click_and_keys_cannot_start_pause_or_resume_after_a_wait() {
        let size = Size::new(74, 10);
        let pause = (size, Targets::Menu(Some(false)));
        let resume = (size, Targets::Menu(Some(true)));
        let start = (size, Targets::Menu(None));
        let click = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 5,
            row: 3,
            modifiers: KeyModifiers::NONE,
        });
        for (old, new) in [
            (Some(&pause), &start),
            (Some(&start), &pause),
            (Some(&pause), &resume),
            (None, &pause),
        ] {
            for exit in [KeyCode::Esc, KeyCode::Char('q'), KeyCode::Char('d')] {
                let mut events = [
                    click.clone(),
                    key(KeyCode::Enter),
                    key(KeyCode::Char('p')),
                    key(exit),
                ]
                .into_iter();
                let retained =
                    buffered_shortcut(&mut Popup::default(), old, new, || Ok(events.next()))
                        .unwrap();
                assert_eq!(retained, Some(key(exit)));
                assert!(events.next().is_none());
            }
        }
    }

    #[test]
    fn rapid_arrows_continue_from_a_limit_only_after_matching_readback() {
        let size = Size::new(74, 12);
        let edit_at = |delay| {
            (
                size,
                Targets::Adjust {
                    delay,
                    method: "auto".into(),
                },
            )
        };
        for (from, to, direction) in [(0, 1, KeyCode::Right), (60, 59, KeyCode::Left)] {
            let mut prior = edit_at(from);
            prior.1.adjusted(&Effect::ApplySettings(SettingsPatch {
                release_delay_secs: Some(to),
                ..Default::default()
            }));
            for (next, keep) in [
                (edit_at(to), true),
                (edit_at(30), false),
                ((size, Targets::ReadOnly), false),
            ] {
                let mut events = [key(direction), key(direction)].into_iter();
                assert!(
                    buffered_shortcut(
                        &mut Popup {
                            view: View::Settings,
                            ..Popup::default()
                        },
                        Some(&prior),
                        &next,
                        || Ok(events.next())
                    )
                    .unwrap()
                    .is_none()
                );
                assert_eq!(events.len(), if keep { 2 } else { 0 });
            }
        }
    }
}
#[cfg(test)]
mod indicator_tests {
    use super::indicator_label;
    use crate::status::{Control as StatusControl, Diagnostics, Issue, Status};

    fn add_issue(status: &mut Status, issue: Issue) {
        status
            .diagnostics
            .get_or_insert_with(|| Diagnostics {
                issues: Vec::new(),
                known_limitations: Vec::new(),
                counters: Default::default(),
            })
            .issues
            .push(issue);
    }

    fn live_status() -> Status {
        let mut status = Status::unavailable("monitor_unavailable", "Monitor unavailable");
        status.available = true;
        status.error = None;
        status.control = Some(StatusControl {
            paused: false,
            pause_persisted: true,
        });
        status.observation.complete = true;
        status.inhibition.desired = Some(false);
        status.inhibition.resource_owned = Some(false);
        status.inhibition.request_state = "none".into();
        status
    }

    #[test]
    fn formats_each_shared_prevention_token() {
        let mut status = live_status();
        assert_eq!(indicator_label(&status), "☕ OFF");

        status.control.as_mut().unwrap().paused = true;
        assert_eq!(indicator_label(&status), "☕ PAUSED");
        status.control.as_mut().unwrap().paused = false;

        status.inhibition.request_state = "pending".into();
        assert_eq!(indicator_label(&status), "☕ PENDING");
        status.inhibition.request_state = "suppressed".into();
        assert_eq!(indicator_label(&status), "☕ DECLINED");
        status.inhibition.request_state = "failed".into();
        assert_eq!(indicator_label(&status), "☕ FAILED");

        status.inhibition.request_state = "none".into();
        status.inhibition.resource_owned = Some(true);
        assert_eq!(indicator_label(&status), "☕ HELD");
        status.inhibition.request_state = "accepted".into();
        status.inhibition.desired = Some(true);
        assert_eq!(indicator_label(&status), "☕ ON");

        status.inhibition.request_state = "unknown".into();
        status.inhibition.resource_owned = None;
        assert_eq!(indicator_label(&status), "☕ UNKNOWN");
        status.available = false;
        assert_eq!(indicator_label(&status), "☕ UNKNOWN");
    }

    #[test]
    fn marks_incomplete_observation_and_unsaved_pause_without_repeating_unknown() {
        let mut status = live_status();
        status.observation.complete = false;
        assert_eq!(indicator_label(&status), "☕ OFF!");

        status.inhibition.request_state = "unknown".into();
        status.inhibition.resource_owned = None;
        assert_eq!(indicator_label(&status), "☕ UNKNOWN");

        status.control.as_mut().unwrap().pause_persisted = false;
        assert_eq!(indicator_label(&status), "☕ UNKNOWN!");
    }

    #[test]
    fn incomplete_observation_is_additional_to_held_failed_and_declined() {
        let mut status = live_status();
        status.observation.complete = false;

        status.inhibition.resource_owned = Some(true);
        assert_eq!(indicator_label(&status), "☕ HELD!");
        status.inhibition.resource_owned = Some(false);
        status.inhibition.request_state = "failed".into();
        assert_eq!(indicator_label(&status), "☕ FAILED!");
        status.inhibition.request_state = "suppressed".into();
        assert_eq!(indicator_label(&status), "☕ DECLINED!");
    }

    #[test]
    fn native_failure_and_decline_are_not_signaled_twice() {
        let mut status = live_status();
        status.inhibition.request_state = "failed".into();
        let failure = Issue::new("backend_failed", "Request failed");
        status.inhibition.last_error = Some(failure.clone());
        add_issue(&mut status, failure);
        assert_eq!(indicator_label(&status), "☕ FAILED");
        add_issue(
            &mut status,
            Issue::new("invalid_config", "Configuration could not be read"),
        );
        assert_eq!(indicator_label(&status), "☕ FAILED!");
        let mut status = live_status();
        status.inhibition.request_state = "suppressed".into();
        let decline = Issue::new("desktop_suppressed", "Request declined");
        status.inhibition.last_error = Some(decline.clone());
        add_issue(&mut status, decline);
        assert_eq!(indicator_label(&status), "☕ DECLINED");
    }

    #[test]
    fn marks_held_pause_and_independent_monitor_issues() {
        let mut status = live_status();
        status.control.as_mut().unwrap().paused = true;
        status.inhibition.resource_owned = Some(true);
        assert_eq!(indicator_label(&status), "☕ PAUSED!");
        status.inhibition.resource_owned = None;
        assert_eq!(indicator_label(&status), "☕ PAUSED!");
        status.inhibition.resource_owned = Some(false);
        assert_eq!(indicator_label(&status), "☕ PAUSED");
        status.inhibition.request_state = "none".into();
        add_issue(
            &mut status,
            Issue::new("invalid_config", "Configuration could not be read"),
        );
        assert_eq!(indicator_label(&status), "☕ PAUSED!");
        add_issue(&mut status, Issue::new("future_warning", "Unknown issue"));
        assert_eq!(indicator_label(&status), "☕ PAUSED!");
        status.error = Some(Issue::new("monitor_warning", "Independent monitor issue"));
        assert_eq!(indicator_label(&status), "☕ PAUSED!");
    }

    #[test]
    fn unavailable_status_is_always_unknown_without_a_warning_suffix() {
        let mut status = Status::unavailable("monitor_unavailable", "Monitor unavailable");
        status.control = Some(StatusControl {
            paused: true,
            pause_persisted: false,
        });
        add_issue(&mut status, Issue::new("future_warning", "Unknown issue"));
        assert_eq!(indicator_label(&status), "☕ UNKNOWN");
    }

    #[test]
    fn unknown_token_does_not_repeat_incomplete_diagnostics() {
        let mut status = live_status();
        status.observation.complete = false;
        status.inhibition.request_state = "unknown".into();
        status.inhibition.resource_owned = None;
        add_issue(
            &mut status,
            Issue::new("snapshot_stale", "An observation is stale"),
        );
        assert_eq!(indicator_label(&status), "☕ UNKNOWN");
        add_issue(&mut status, Issue::new("future_warning", "Unknown issue"));
        assert_eq!(indicator_label(&status), "☕ UNKNOWN!");
    }
}
