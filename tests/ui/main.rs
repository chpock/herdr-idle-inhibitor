use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use herdr_idle_inhibitor::{
    model::Work,
    runtime::{
        config::Config,
        ipc::{Details, Reply, ServerRow},
    },
    status::{Control as StatusControl, Diagnostics, Issue, Monitor, Status},
    ui::{Control, Effect, Popup, View, draw},
};
use ratatui::{Terminal, backend::TestBackend, style::Color};

fn live() -> Popup {
    let mut status = Status::unavailable("monitor_unavailable", "Monitor unavailable");
    status.available = true;
    status.error = None;
    status.monitor = Some(Monitor {
        instance_id: "test".into(),
        pid: 1,
        app_version: "0.1.0".into(),
        uptime_ms: 0,
        snapshot_seq: 1,
        evaluated_at_unix_ms: 0,
    });
    status.control = Some(StatusControl {
        paused: false,
        pause_persisted: true,
    });
    status.observation = herdr_idle_inhibitor::model::aggregate([].iter(), true, 0);
    status.inhibition.desired = Some(false);
    status.inhibition.resource_owned = Some(false);
    status.inhibition.reason = "no_work".into();
    status.inhibition.request_state = "none".into();
    status.diagnostics = Some(Diagnostics {
        issues: vec![],
        known_limitations: vec![],
        counters: Default::default(),
    });
    Popup {
        status,
        details: Some(Details {
            supports_agents: true,
            agents: None,
            prevention_age_ms: Some(0),
            config: Config::default(),
            config_path: "private-config".into(),
            servers: vec![],
        }),
        focus: Control::Pause,
        ..Default::default()
    }
}
fn screen(popup: &Popup, width: u16, height: u16, appearance: &str) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|f| draw(f, popup, (Color::Reset, appearance)))
        .unwrap();
    terminal
        .backend()
        .buffer()
        .content
        .chunks(width as usize)
        .map(|row| row.iter().map(|c| c.symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}
fn press(popup: &mut Popup, code: KeyCode) -> Effect {
    popup.handle_key(KeyEvent::new(code, KeyModifiers::NONE), 80, 20, "")
}
fn reply(status: &Status, details: Option<Details>, error: Option<Issue>) -> Reply {
    Reply {
        protocol_version: 1,
        request_id: "test".into(),
        status: serde_json::to_value(status).unwrap(),
        details,
        error,
    }
}
#[test]
fn main_explains_sleep_prevention_without_a_developer_dashboard() {
    let mut popup = live();
    popup.status.observation.work = Work::Working;
    popup.status.observation.working_agents_observed = Some(3);
    popup.status.inhibition.desired = Some(true);
    popup.status.inhibition.resource_owned = Some(true);
    popup.status.inhibition.reason = "working".into();
    popup.status.inhibition.request_state = "accepted".into();
    let screen = screen(&popup, 80, 20, "Herdr theme invalid; terminal background");
    assert!(
        screen.contains("3 agents working"),
        "missing novice work summary: {screen}"
    );
    assert!(screen.contains("● Sleep prevention: ON"), "{screen}");
    assert!(screen.contains("▸ Pause sleep prevention"));
    assert!(screen.contains("Settings") && screen.contains("Diagnostics"));
    assert!(!screen.contains('['));
    for technical in [
        "servers",
        "Desired:",
        "Owned:",
        "accepted",
        "Backend:",
        "Status",
        "idle sleep only",
        "private-config",
        "theme invalid",
        "┌",
        "[Close]",
    ] {
        assert!(
            !screen.contains(technical),
            "technical main content {technical}: {screen}"
        );
    }
}
#[test]
fn escape_navigates_back_and_main_closes_even_while_tiny() {
    for view in [View::Main, View::Settings, View::Diagnostics] {
        for (width, height) in [(73, 10), (73, 12), (73, 20), (50, 10), (8, 3)] {
            let mut popup = live();
            popup.view = view;
            let effect = popup.handle_key(
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                width,
                height,
                "",
            );
            if view == View::Main {
                assert!(matches!(effect, Effect::Close));
            } else {
                assert!(matches!(effect, Effect::Navigate(View::Main)));
            }
            assert_eq!(
                popup.view, view,
                "navigation must leave the old popup unchanged until helper spawn succeeds"
            );
            for key in [
                KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            ] {
                assert!(matches!(
                    popup.handle_key(key, width, height, ""),
                    Effect::Close
                ));
            }
        }
    }
}
#[test]
fn window_controls_and_hotkeys_are_passive_and_focus_is_local() {
    let mut popup = live();
    let before = serde_json::to_value(&popup.status).unwrap();
    press(&mut popup, KeyCode::BackTab);
    assert_eq!(popup.focus, Control::Diagnostics);
    assert!(matches!(
        press(&mut popup, KeyCode::Enter),
        Effect::Navigate(View::Diagnostics)
    ));
    press(&mut popup, KeyCode::Up);
    assert_eq!(popup.focus, Control::Settings);
    assert!(matches!(
        press(&mut popup, KeyCode::Enter),
        Effect::Navigate(View::Settings)
    ));
    for (key, view) in [('s', View::Settings), ('d', View::Diagnostics)] {
        assert!(
            matches!(press(&mut popup, KeyCode::Char(key)), Effect::Navigate(target) if target == view)
        );
        assert_eq!(popup.view, View::Main);
    }
    popup.view = View::Settings;
    popup.focus = Control::Delay;
    press(&mut popup, KeyCode::Down);
    assert_eq!(
        popup.focus,
        if cfg!(target_os = "linux") {
            Control::Method
        } else {
            Control::Delay
        }
    );
    popup.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT), 73, 12, "");
    assert_eq!(popup.focus, Control::Delay);
    for view in [View::Settings, View::Diagnostics] {
        popup.view = view;
        for key in ['p', if view == View::Settings { 's' } else { 'd' }] {
            assert!(matches!(
                press(&mut popup, KeyCode::Char(key)),
                Effect::None
            ));
        }
    }
    assert_eq!(serde_json::to_value(&popup.status).unwrap(), before);
}
#[test]
fn resize_only_mode_has_no_hidden_mutations_or_navigation() {
    for view in [View::Main, View::Settings, View::Diagnostics] {
        for (width, height) in [(8, 3), (24, 8), (49, 20), (50, 9)] {
            let mut popup = live();
            popup.view = view;
            popup.focus = Control::Delay;
            for code in [
                KeyCode::Enter,
                KeyCode::Char('p'),
                KeyCode::Char('s'),
                KeyCode::Char('d'),
                KeyCode::Right,
                KeyCode::Tab,
                KeyCode::Down,
            ] {
                assert!(matches!(
                    popup.handle_key(KeyEvent::new(code, KeyModifiers::NONE), width, height, ""),
                    Effect::None
                ));
                assert_eq!(popup.view, view);
                assert_eq!(popup.focus, Control::Delay);
                assert_eq!(popup.details.as_ref().unwrap().config.release_delay_secs, 5);
            }
            let text = screen(&popup, 49, 9, "");
            assert!(text.contains(if view == View::Main {
                "Esc: close"
            } else {
                "Esc: back"
            }));
        }
    }
}
#[test]
fn selected_local_controls_stay_visible_at_supported_sizes() {
    for (width, height) in [(50, 10), (73, 10), (73, 12), (73, 20)] {
        for view in [View::Main, View::Settings, View::Diagnostics] {
            let mut popup = live();
            popup.view = view;
            let controls = match view {
                View::Main => vec![
                    (Control::Pause, "Pause sleep prevention"),
                    (Control::Settings, "Settings"),
                    (Control::Diagnostics, "Diagnostics"),
                ],
                View::Settings => vec![
                    (Control::Delay, "Release delay"),
                    (Control::Method, "Linux method"),
                ],
                View::Diagnostics => vec![],
            };
            for (focus, label) in controls {
                if focus == Control::Method && !cfg!(target_os = "linux") {
                    continue;
                }
                popup.focus = focus;
                let text = screen(&popup, width, height, "");
                assert!(
                    text.contains(&format!("▸ {label}")),
                    "selected {focus:?} hidden: {text}"
                );
                assert_eq!(text.contains("No agents working"), view == View::Main);
            }
            popup.unavailable("monitor_unavailable");
            if view == View::Main {
                popup.focus = Control::Start;
                assert!(screen(&popup, width, height, "").contains("▸ Start monitoring"));
            } else if view == View::Settings {
                assert!(screen(&popup, width, height, "").contains("Settings unavailable"));
            }
        }
    }
}
#[test]
fn disconnect_never_arms_start_and_p_never_bootstraps() {
    let mut popup = live();
    assert!(matches!(
        press(&mut popup, KeyCode::Char('p')),
        Effect::SetPaused(true)
    ));
    popup.unavailable("monitor_unavailable");
    assert_eq!(popup.focus, Control::Settings);
    assert!(matches!(
        press(&mut popup, KeyCode::Enter),
        Effect::Navigate(View::Settings)
    ));
    assert!(matches!(
        press(&mut popup, KeyCode::Char('p')),
        Effect::None
    ));
    press(&mut popup, KeyCode::Up);
    assert_eq!(popup.focus, Control::Start);
    assert!(matches!(
        press(&mut popup, KeyCode::Char(' ')),
        Effect::Start
    ));
    popup
        .accept_snapshot(reply(&live().status, live().details, None))
        .unwrap();
    assert_eq!(
        popup.focus,
        Control::Settings,
        "Start must not turn into Pause either"
    );
}
#[test]
fn effective_settings_only_change_after_acknowledgement_and_read_only_requery() {
    let mut popup = live();
    popup.view = View::Settings;
    popup.focus = Control::Delay;
    let edit = press(&mut popup, KeyCode::Right);
    assert!(matches!(&edit, Effect::ApplySettings(patch) if patch.release_delay_secs == Some(6)));
    assert_eq!(popup.details.as_ref().unwrap().config.release_delay_secs, 5);
    assert!(
        screen(&popup, 80, 20, "")
            .lines()
            .any(|line| line.contains("Release delay") && line.contains("5s"))
    );
    // A failed setting change retains its acknowledged effective value, not the requested 6.
    popup
        .accept_mutation(
            edit,
            Ok(reply(
                &popup.status,
                None,
                Some(Issue::new("config_write_or_reload_failed", "Cannot save")),
            )),
        )
        .unwrap();
    assert!(popup.details.is_none());
    assert!(matches!(press(&mut popup, KeyCode::Right), Effect::None));
    popup
        .accept_snapshot(reply(&live().status, live().details, None))
        .unwrap();
    assert!(
        screen(&popup, 80, 20, "")
            .lines()
            .any(|line| line.contains("Release delay") && line.contains("5s"))
    );
    assert_eq!(
        popup.focus,
        Control::Delay,
        "acknowledgement must not move an adjusted control"
    );
    // Pause is effective even when persistence failed; Resume failure must not clear it.
    popup.view = View::Main;
    let mut paused = popup.status.clone();
    paused.control.as_mut().unwrap().paused = true;
    paused.control.as_mut().unwrap().pause_persisted = false;
    paused.inhibition.reason = "paused".into();
    popup
        .accept_mutation(
            Effect::SetPaused(true),
            Ok(reply(
                &paused,
                None,
                Some(Issue::new("save_failed", "Cannot save")),
            )),
        )
        .unwrap();
    for view in [View::Main, View::Settings, View::Diagnostics] {
        popup.view = view;
        let text = screen(&popup, 50, 10, "");
        assert_eq!(text.contains("Resume sleep prevention"), view == View::Main);
        assert!(
            text.contains("Pause not saved") && text.contains("restart may undo it"),
            "{text}"
        );
    }
    popup.view = View::Main;
    assert!(matches!(
        press(&mut popup, KeyCode::Char('p')),
        Effect::SetPaused(false)
    ));
    assert!(popup.status.control.as_ref().unwrap().paused);
    popup
        .accept_mutation(
            Effect::SetPaused(false),
            Ok(reply(
                &paused,
                None,
                Some(Issue::new("save_failed", "Resume failed")),
            )),
        )
        .unwrap();
    assert!(popup.status.control.as_ref().unwrap().paused);
}
#[test]
fn delay_bounds_backend_cycles_and_settings_are_not_hidden_hotkeys() {
    let mut popup = live();
    popup.view = View::Settings;
    popup.focus = Control::Delay;
    for (n, key, expected) in [
        (0, KeyCode::Right, 1),
        (60, KeyCode::Left, 59),
        (5, KeyCode::Left, 4),
    ] {
        popup.details.as_mut().unwrap().config.release_delay_secs = n;
        assert!(
            matches!(press(&mut popup, key), Effect::ApplySettings(patch) if patch.release_delay_secs == Some(expected))
        );
    }
    if cfg!(target_os = "linux") {
        popup.focus = Control::Method;
        for (current, next) in [
            ("auto", "hypridle"),
            ("hypridle", "gnome"),
            ("gnome", "kde"),
            ("kde", "auto"),
        ] {
            popup.details.as_mut().unwrap().config.linux.backend = current.into();
            assert!(
                matches!(press(&mut popup, KeyCode::Right), Effect::ApplySettings(patch) if patch.linux_backend.as_deref() == Some(next))
            );
        }
        assert!(
            matches!(press(&mut popup, KeyCode::Left), Effect::ApplySettings(patch) if patch.linux_backend.as_deref() == Some("gnome"))
        );
    }
    popup.view = View::Main;
    assert!(matches!(press(&mut popup, KeyCode::Right), Effect::None));
}
#[test]
fn spinner_tracks_observed_work_even_while_paused() {
    for (view, w, h) in [
        (View::Main, 50, 10),
        (View::Main, 74, 10),
        (View::Diagnostics, 50, 10),
        (View::Diagnostics, 73, 20),
    ] {
        let mut p = live();
        p.view = view;
        let frames = "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏";
        for (work, count, complete) in [
            (Work::Working, 1, true),
            (Work::Working, 2, false),
            (Work::None, 0, true),
            (Work::Unknown, 0, false),
        ] {
            p.status.observation.work = work;
            p.status.observation.working_agents_observed = Some(count);
            p.status.observation.complete = complete;
            for paused in [false, true] {
                p.status.control.as_mut().unwrap().paused = paused;
                let text = screen(&p, w, h, "");
                let markers = text.chars().filter(|&c| frames.contains(c)).count();
                assert_eq!(markers, usize::from(count > 0), "{text}");
            }
        }
    }
}

#[test]
fn working_none_partial_and_unavailable_are_not_conflated() {
    let mut popup = live();
    for (complete, work, count, expected) in [
        (true, Work::Working, 3, "3 agents working"),
        (true, Work::Working, 1, "1 agent working"),
        (false, Work::Working, 3, "At least 3 agents working"),
        (true, Work::None, 0, "No agents working"),
        (false, Work::Unknown, 0, "Agent activity is unknown"),
    ] {
        popup.status.observation.complete = complete;
        popup.status.observation.work = work;
        popup.status.observation.working_agents_observed = Some(count);
        assert!(screen(&popup, 74, 10, "").contains(expected));
        let compact = match (complete, &popup.status.observation.work) {
            (false, Work::Working) => "≥3 working",
            (false, Work::Unknown) => "Activity unknown",
            _ => expected,
        };
        assert!(screen(&popup, 50, 10, "").contains(compact));
    }
    popup.unavailable("permission_denied");
    let text = screen(&popup, 50, 10, "");
    assert!(text.contains("Activity unknown") && text.contains(": UNKNOWN"));
    assert!(!text.contains("No agents working") && !text.contains(": OFF"));
}
#[test]
fn header_times_the_observed_state_and_prioritizes_transitions() {
    let mut p = live();
    for (ms, expected) in [
        (7000, "7s"),
        (65000, "1m 05s"),
        (299999, "4m 59s"),
        (300000, "5m"),
        (312000, "5m"),
        (7620000, "2h 07m"),
        (102720000, "1d 4h 32m"),
    ] {
        p.details.as_mut().unwrap().prevention_age_ms = Some(ms);
        let text = screen(&p, 50, 10, "");
        assert_eq!(
            text.lines().nth(1).unwrap().trim(),
            format!("Inactive for {expected}")
        );
    }
    p.status.control.as_mut().unwrap().paused = true;
    assert!(screen(&p, 74, 10, "").contains("Paused for 1d 4h 32m"));
    p.status.control.as_mut().unwrap().paused = false;
    p.status.inhibition.desired = Some(true);
    p.status.inhibition.resource_owned = Some(true);
    p.status.inhibition.request_state = "accepted".into();
    assert!(screen(&p, 74, 10, "").contains("Active for 1d 4h 32m"));
    p.status.inhibition.reason = "release_grace".into();
    p.status.inhibition.release_in_ms = Some(4500);
    let text = screen(&p, 74, 10, "");
    assert!(text.contains("Switching off in 5s") && !text.contains("Active for"));
}

#[test]
fn native_states_intent_and_ownership_are_distinct_from_work() {
    let mut popup = live();
    for (state, desired, owned, expected) in [
        ("none", false, Some(false), ": OFF"),
        ("none", true, Some(false), "Starting sleep prevention"),
        ("pending", true, Some(true), "Waiting for approval"),
        ("accepted", true, Some(true), ": ON"),
        ("accepted", true, Some(false), "Starting sleep prevention"),
        ("accepted", false, Some(true), "Sleep request remains"),
        ("accepted", true, None, ": UNKNOWN"),
        ("releasing", false, Some(true), "Switching off"),
        ("suppressed", true, Some(true), ": DECLINED"),
        ("failed", true, Some(false), ": FAILED"),
        ("unknown", true, None, ": UNKNOWN"),
    ] {
        let i = &mut popup.status.inhibition;
        i.request_state = state.into();
        i.desired = Some(desired);
        i.resource_owned = owned;
        let text = screen(&popup, 50, 10, "");
        assert!(
            text.contains(expected),
            "{state} {desired} {owned:?}: {text}"
        );
        if !(state == "accepted" && desired && owned == Some(true)) {
            assert!(!text.contains(": ON"));
        }
        assert!(text.contains("No agents working"));
    }
    let i = &mut popup.status.inhibition;
    i.request_state = "accepted".into();
    i.desired = Some(true);
    i.resource_owned = Some(true);
    i.reason = "release_grace".into();
    i.release_in_ms = Some(4200);
    let text = screen(&popup, 50, 10, "");
    assert!(
        text.contains("Switching off in 5s")
            && text.contains(": ON")
            && !text.contains("system will sleep")
    );
    popup.status.inhibition.reason = "observation_grace".into();
    popup.status.inhibition.retention_remaining_ms = Some(9000);
    assert!(screen(&popup, 50, 10, "").contains("Data unavailable. Retaining request for 9s"));
    popup.status.inhibition.reason = "ineligible".into();
    popup.status.inhibition.desired = Some(false);
    popup.status.inhibition.resource_owned = Some(false);
    popup.status.inhibition.request_state = "none".into();
    assert!(screen(&popup, 50, 10, "").contains("Sleep prevention cannot start"));
    popup.status.control.as_mut().unwrap().paused = true;
    popup.status.inhibition.resource_owned = Some(true);
    popup.status.inhibition.request_state = "failed".into();
    assert!(screen(&popup, 50, 10, "").contains("Sleep request not yet cleared"));
}
#[test]
fn unavailable_preconditions_never_imply_the_installation_is_disabled() {
    for (code, message) in [
        ("invalid_config", "Configuration could not be loaded"),
        (
            "discovery_failed",
            "Current session eligibility could not be checked",
        ),
    ] {
        let mut popup = live();
        popup.status.inhibition.reason = "ineligible".into();
        popup.status.observation.work = Work::Unknown;
        popup.status.observation.complete = false;
        let d = popup.status.diagnostics.as_mut().unwrap();
        d.issues = vec![Issue::new(code, message)];
        if code == "discovery_failed" {
            d.counters.discovery_failures = 1;
        }
        popup.status = Status::from_wire(serde_json::to_value(&popup.status).unwrap()).unwrap();
        for (width, height) in [(50, 10), (80, 20)] {
            let text = screen(&popup, width, height, "");
            assert!(
                text.contains("Sleep prevention cannot start"),
                "{code}: {text}"
            );
            assert!(
                !text.contains("not enabled") && !text.contains("disabled"),
                "{code}: {text}"
            );
            assert!(text.contains("▸ Pause sleep prevention"), "{code}: {text}");
            assert!(!text.contains(": ON"), "{code}: {text}");
        }
    }
}
#[test]
fn operational_problems_are_shared_and_never_hidden_by_toasts_or_cosmetic_notes() {
    for (code, message, expected) in [
        ("invalid_config", "Fix file", "Invalid settings file"),
        (
            "config_write_or_reload_failed",
            "Cannot save",
            "Settings file error",
        ),
        (
            "discovery_failed",
            "Discovery stale",
            "Monitoring incomplete",
        ),
        ("update_failed", "Upgrade failed", "Update failed"),
    ] {
        let mut popup = live();
        popup
            .status
            .diagnostics
            .as_mut()
            .unwrap()
            .issues
            .push(Issue::new(code, message));
        for unsaved in [false, true] {
            popup.status.control.as_mut().unwrap().pause_persisted = !unsaved;
            for view in [View::Main, View::Settings, View::Diagnostics] {
                popup.view = view;
                let text = screen(
                    &popup,
                    50,
                    10,
                    "Herdr theme unreadable; terminal background",
                );
                if !(unsaved && code == "config_write_or_reload_failed") {
                    assert!(text.contains(expected), "{text}");
                }
                if view != View::Diagnostics {
                    assert!(text.contains("Diagnostics"));
                }
                if unsaved {
                    assert!(text.contains("Pause not saved"));
                }
                assert!(
                    !text.contains("Change applied"),
                    "toast obscured problem: {text}"
                );
            }
        }
    }
}

fn diagnostic_details(p: &mut Popup, width: u16, height: u16, appearance: &str) -> String {
    p.view = View::Diagnostics;
    assert!(matches!(press(p, KeyCode::Right), Effect::None));
    assert!(matches!(press(p, KeyCode::Right), Effect::None));
    let text = screen(p, width, height, appearance);
    assert!(matches!(press(p, KeyCode::Left), Effect::None));
    assert!(matches!(press(p, KeyCode::Left), Effect::None));
    text
}

fn servers(endpoints: &[&str]) -> Popup {
    let mut p = live();
    p.view = View::Diagnostics;
    let n = endpoints.len() as u64;
    p.status.observation.servers_tracked = Some(n);
    p.status.observation.servers_current = Some(n);
    p.details.as_mut().unwrap().servers = endpoints
        .iter()
        .map(|endpoint| ServerRow {
            endpoint: (*endpoint).into(),
            socket_id: None,
            current: true,
            age_ms: Some(1600),
            version: Some("0.9.5".into()),
        })
        .collect();
    p
}

mod agents;
mod diagnostics;

#[test]
fn background_covers_every_cell_on_all_sections_and_resizes_and_text_is_safe() {
    let mut popup = live();
    popup.status.control.as_mut().unwrap().pause_persisted = false;
    popup
        .status
        .diagnostics
        .as_mut()
        .unwrap()
        .issues
        .push(Issue::new("invalid_config", "bad\x1b[2J\x07"));
    popup.details.as_mut().unwrap().config_path = "path\x1b\x07unsafe".into();
    for background in [
        Color::Rgb(40, 40, 40),
        Color::Rgb(239, 241, 245),
        Color::Reset,
    ] {
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        for (width, height) in [(80, 20), (8, 3), (50, 10), (100, 35), (49, 9), (80, 20)] {
            terminal.backend_mut().resize(width, height);
            terminal
                .resize(ratatui::layout::Rect::new(0, 0, width, height))
                .unwrap();
            for view in [View::Main, View::Settings, View::Diagnostics] {
                popup.view = view;
                popup.focus = if view == View::Settings {
                    Control::Delay
                } else {
                    Control::Pause
                };
                terminal
                    .draw(|f| draw(f, &popup, (background, "theme\x1b\x07warning")))
                    .unwrap();
                let cells = &terminal.backend().buffer().content;
                for (y, row) in cells.chunks(width as usize).enumerate() {
                    let highlighted = row.iter().any(|c| c.symbol() == "▸");
                    for (x, cell) in row.iter().enumerate() {
                        let active_tab = view == View::Diagnostics
                            && width >= 50
                            && height >= 10
                            && y == 1
                            && (2..12).contains(&x);
                        if !active_tab && (!highlighted || x < 2 || x >= width as usize - 2) {
                            assert_eq!(cell.bg, background, "cell {x} at {width}x{height}");
                        }
                        assert!(!cell.symbol().chars().any(char::is_control));
                    }
                }
                assert!(cells.iter().any(|c| c.symbol() == " "));
                if width >= 50 && height >= 10 {
                    assert!(cells.iter().any(|c| c.symbol() == "!"));
                    assert_eq!(
                        cells.iter().any(|c| c.symbol() == "▸"),
                        view != View::Diagnostics
                    );
                }
            }
        }
    }
    let all = diagnostic_details(&mut popup, 80, 20, "theme\x1b\x07warning");
    assert!(all.contains("pathunsafe") && all.contains("themewarning"));
}

#[test]
fn last_operation_failure_remains_visible_with_unresolved_problem_and_unsaved_pause() {
    let mut popup = live();
    popup.status.control.as_mut().unwrap().paused = true;
    popup.status.control.as_mut().unwrap().pause_persisted = false;
    popup
        .status
        .diagnostics
        .as_mut()
        .unwrap()
        .issues
        .push(Issue::new("invalid_config", "Fix config"));
    popup.fail("Start failed: reopen via Herdr action.", Effect::Start);
    for view in [View::Main, View::Settings, View::Diagnostics] {
        popup.view = view;
        for (width, height) in [(50, 10), (80, 20)] {
            let text = screen(&popup, width, height, "theme note");
            for expected in [
                "Pause not saved",
                "restart may undo it",
                "Invalid settings file",
                "Start failed: reopen via Herdr action.",
            ] {
                assert!(
                    text.contains(expected),
                    "missing {expected} at {width}x{height}: {text}"
                );
            }
            assert_eq!(text.contains("Resume sleep prevention"), view == View::Main);
            // The reason field can also mention no work. Only Main has the live overview.
            if view == View::Main {
                assert!(
                    text.lines()
                        .take(2)
                        .any(|row| row.contains("No agents working")),
                    "{text}"
                );
            }
        }
    }
    popup.view = View::Settings;
    popup.focus = Control::Delay;
    assert!(screen(&popup, 50, 10, "").contains("▸ Release delay"));
    if cfg!(target_os = "linux") {
        popup.focus = Control::Method;
        assert!(screen(&popup, 50, 10, "").contains("▸ Linux method"));
    }
    // A read-only refresh must not erase explicit failure feedback.
    popup
        .accept_snapshot(reply(&popup.status, popup.details.clone(), None))
        .unwrap();
    assert!(screen(&popup, 50, 10, "").contains("Start failed:"));
    popup.unavailable("monitor_unavailable");
    let text = screen(&popup, 50, 10, "");
    assert!(
        text.contains("Settings unavailable")
            && text.contains("Start failed:")
            && text.contains("reopen via Herdr")
    );
    assert!(!text.contains("▸ Start monitoring"));
    popup
        .accept_snapshot(reply(&live().status, live().details, None))
        .unwrap();
    assert!(!screen(&popup, 50, 10, "").contains("Start failed:"));
}
#[test]
fn diagnostics_include_observation_counts_grace_deadlines_and_hypridle_caveat() {
    let mut popup = servers(&["/one", "/two"]);
    popup.status.observation.work = Work::Working;
    popup.status.observation.complete = false;
    popup.status.observation.working_agents_observed = Some(3);
    popup.status.observation.servers_tracked = Some(2);
    popup.status.observation.servers_current = Some(1);
    popup.status.observation.servers_unknown = Some(1);
    popup.status.inhibition.backend = Some("hypridle-logind".into());
    popup.status.inhibition.release_in_ms = Some(4200);
    popup.status.inhibition.retention_remaining_ms = Some(9000);
    let overview = screen(&popup, 73, 20, "");
    let all = (overview + &diagnostic_details(&mut popup, 73, 20, ""))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    for expected in [
        "Herdr activity",
        "Incomplete",
        "Working agents ⠋ At least 3",
        "1 of 2 up to date",
        "Release in 4.2 seconds",
        "Retention left 9 seconds",
        "Hypridle may also delay display-off/locking",
    ] {
        assert!(all.contains(expected), "missing {expected}: {all}");
    }
    popup.view = View::Main;
    let main = screen(&popup, 80, 20, "");
    assert!(
        !main.contains("tracked servers")
            && !main.contains("complete:")
            && !main.contains("Hypridle")
    );
}
#[test]
fn paused_cleanup_unknown_and_observation_grace_without_a_resource_do_not_claim_prevention() {
    let mut popup = live();
    popup.status.inhibition.reason = "observation_grace".into();
    popup.status.inhibition.desired = Some(true);
    popup.status.inhibition.retention_remaining_ms = Some(9000);
    let text = screen(&popup, 50, 10, "");
    assert!(text.contains("Starting sleep prevention") && !text.contains("Retaining request"));
    popup.status.control.as_mut().unwrap().paused = true;
    popup.status.inhibition.resource_owned = None;
    assert!(screen(&popup, 50, 10, "").contains("Request cleanup is unconfirmed"));
}

#[test]
fn successful_settings_acknowledgement_reads_effective_values_without_predicting_them() {
    let mut popup = live();
    popup.view = View::Settings;
    popup.focus = Control::Delay;
    let edit = press(&mut popup, KeyCode::Right);
    assert!(matches!(&edit, Effect::ApplySettings(patch) if patch.release_delay_secs == Some(6)));
    assert!(screen(&popup, 50, 10, "").contains("5s"));
    popup
        .accept_mutation(edit, Ok(reply(&popup.status, None, None)))
        .unwrap();
    let pending = screen(&popup, 50, 10, "");
    assert!(pending.contains("Reading settings"));
    assert!(!pending.contains("6s"));
    assert!(matches!(press(&mut popup, KeyCode::Right), Effect::None));
    let mut effective = live().details.unwrap();
    effective.config.release_delay_secs = 6;
    effective.config.linux.backend = "kde".into();
    popup
        .accept_snapshot(reply(&popup.status, Some(effective), None))
        .unwrap();
    assert_eq!(popup.focus, Control::Delay);
    assert!(
        screen(&popup, 50, 10, "")
            .lines()
            .any(|line| line.contains("▸ Release delay") && line.contains("6s"))
    );
    if cfg!(target_os = "linux") {
        popup.focus = Control::Method;
        assert!(
            screen(&popup, 50, 10, "")
                .lines()
                .any(|line| line.contains("▸ Linux method") && line.contains("KDE"))
        );
    }
}

#[test]
fn diagnostic_wrapping_preserves_wide_joined_and_combining_characters() {
    let mut popup = live();
    let path = format!("{}👩‍💻e\u{301}終-END", "x".repeat(40));
    popup.details.as_mut().unwrap().config_path = path;
    let all = diagnostic_details(&mut popup, 50, 10, "");
    assert!(
        all.contains("👩‍💻"),
        "joined glyph was split at a row boundary: {all}"
    );
    assert!(all.contains("e\u{301}") && all.contains("終") && all.contains("-END"));
}

#[test]
fn main_menu_is_compact_vertical_and_footer_is_anchored() {
    for (width, height) in [(73, 10), (73, 12), (73, 20), (50, 10)] {
        let text = screen(&live(), width, height, "");
        let rows: Vec<_> = text.lines().collect();
        let y = |needle: &str| rows.iter().position(|row| row.contains(needle)).unwrap();
        assert_eq!(
            y("Diagnostics"),
            y("Settings") + 1,
            "menu must be vertical: {text}"
        );
        assert_eq!(y("Settings"), y("Pause sleep prevention") + 1);
        assert_eq!(y("Esc Close"), height as usize - 1);
        assert_eq!(y("Enter Select"), y("Esc Close"));
        if height == 10 {
            assert!(y("Esc Close") - y("Diagnostics") <= 4);
        }
    }
}

#[test]
fn dedicated_popup_navigation_is_an_effect_not_an_inline_view_change() {
    let mut popup = live();
    let effect = press(&mut popup, KeyCode::Char('s'));
    assert_eq!(format!("{effect:?}"), "Navigate(Settings)");
    assert_eq!(popup.view, View::Main);
    popup.view = View::Settings;
    let effect = popup.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), 8, 3, "");
    assert_eq!(format!("{effect:?}"), "Navigate(Main)");
    assert_eq!(popup.view, View::Settings);
}

#[test]
fn dedicated_popup_settings_and_diagnostics_do_not_repeat_main_controls() {
    for view in [View::Settings, View::Diagnostics] {
        let mut popup = live();
        popup.view = view;
        let text = screen(&popup, 73, if view == View::Settings { 12 } else { 20 }, "");
        for forbidden in [
            "Sleep prevention: OFF",
            "Pause sleep prevention",
            "Resume sleep prevention",
            "Start monitoring",
            "Enter Select",
        ] {
            assert!(!text.contains(forbidden), "repeated {forbidden}: {text}");
        }
    }
}

#[test]
fn opening_snapshot_focuses_pause_only_when_live_and_spawn_failure_keeps_old_window() {
    let source = live();
    for view in [View::Main, View::Settings, View::Diagnostics] {
        let mut popup =
            Popup::from_snapshot(view, reply(&source.status, source.details.clone(), None))
                .unwrap();
        assert_eq!(
            popup.focus,
            match view {
                View::Main => Control::Pause,
                View::Settings => Control::Delay,
                View::Diagnostics => Control::Diagnostics,
            }
        );
        assert!(!popup.navigate_with(View::Settings, |target| {
            assert_eq!(target, View::Settings);
            anyhow::bail!("/private/secret launch error")
        }));
        assert_eq!(popup.view, view);
        let text = screen(&popup, 50, 10, "");
        assert!(text.contains("Could not open window. Try again."));
        assert!(!text.contains("private") && !text.contains("secret"));
        assert!(popup.navigate_with(View::Main, |_| Ok(())));
        assert_eq!(popup.view, view);
    }
    let unavailable = Status::unavailable("monitor_unavailable", "Monitor unavailable");
    let popup = Popup::from_snapshot(View::Main, reply(&unavailable, None, None)).unwrap();
    assert_eq!(popup.focus, Control::Settings);
    assert!(!screen(&popup, 73, 10, "").contains("▸ Start monitoring"));
}

#[test]
fn problem_navigation_instructions_match_each_separate_window() {
    for code in ["invalid_config", "discovery_failed"] {
        for view in [View::Main, View::Settings, View::Diagnostics] {
            let mut popup = live();
            popup.view = view;
            popup
                .status
                .diagnostics
                .as_mut()
                .unwrap()
                .issues
                .push(Issue::new(code, "Problem explanation"));
            let text = screen(&popup, 73, 20, "");
            match view {
                View::Main | View::Settings => {
                    assert!(
                        text.contains("Check Diagnostics.")
                            && text
                                .lines()
                                .any(|row| row.contains("Diagnostics") && row.contains('d')),
                        "{text}"
                    );
                    assert!(matches!(
                        press(&mut popup, KeyCode::Char('d')),
                        Effect::Navigate(View::Diagnostics)
                    ));
                }
                View::Diagnostics => assert!(
                    !text.contains("open Diagnostics") && !text.contains("see Diagnostics"),
                    "{text}"
                ),
            }
        }
    }
}

#[test]
fn local_mutation_failure_explains_the_problem_before_leaving_its_process() {
    for view in [View::Main, View::Settings] {
        let mut source =
            Popup::from_snapshot(view, reply(&live().status, live().details, None)).unwrap();
        let action = press(
            &mut source,
            if view == View::Main {
                KeyCode::Char('p')
            } else {
                KeyCode::Right
            },
        );
        source
            .accept_mutation(action, Ok(reply(
                &source.status,
                None,
                Some(Issue::new(
                    "control_failed",
                    "Operation rejected; check configuration, external edits, and desktop context",
                )),
            )))
            .unwrap();
        source
            .accept_snapshot(reply(&source.status, live().details, None))
            .unwrap();
        let text = screen(&source, 50, 10, "");
        assert!(
            text.contains(if view == View::Settings {
                "Could not save release delay"
            } else {
                "Pause failed"
            }),
            "{text}"
        );
        assert!(!text.contains("see Diagnostics"), "{text}");
        let mut destination = Popup::from_snapshot(
            View::Diagnostics,
            reply(&source.status, source.details.clone(), None),
        )
        .unwrap();
        let diagnostics = diagnostic_details(&mut destination, 73, 20, "");
        assert!(!diagnostics.contains("Last operation:"), "{diagnostics}");
        assert!(
            !text.contains("Operation rejected"),
            "Prefer an actionable summary: {text}"
        );
    }
}

#[test]
fn bound_keys_never_write_and_settings_cannot_be_changed_with_enter() {
    let mut popup = live();
    popup.view = View::Settings;
    popup.focus = Control::Delay;
    for (limit, key) in [(0, KeyCode::Left), (60, KeyCode::Right)] {
        popup.details.as_mut().unwrap().config.release_delay_secs = limit;
        assert!(matches!(press(&mut popup, key), Effect::None));
    }
    for focus in [Control::Delay, Control::Method] {
        popup.focus = focus;
        for key in [KeyCode::Enter, KeyCode::Char(' ')] {
            assert!(matches!(press(&mut popup, key), Effect::None));
        }
    }
}

#[test]
fn success_is_shown_by_the_value_not_a_message_and_the_footer_stays_put() {
    let mut popup = live();
    popup.view = View::Settings;
    popup.focus = Control::Delay;
    let before = screen(&popup, 74, 12, "");
    let mut updated = popup.details.clone().unwrap();
    updated.config.release_delay_secs = 6;
    let edit = press(&mut popup, KeyCode::Right);
    popup
        .accept_mutation(edit, Ok(reply(&popup.status, None, None)))
        .unwrap();
    popup
        .accept_snapshot(reply(&popup.status, Some(updated), None))
        .unwrap();
    let after = screen(&popup, 74, 12, "");
    assert!(!after.contains("Change applied"), "{after}");
    assert!(after.contains("6s"));
    let edit = press(&mut popup, KeyCode::Right);
    let current = popup.details.clone();
    popup.accept_mutation(edit, Err(lost_reply())).unwrap();
    popup
        .accept_snapshot(reply(&live().status, current, None))
        .unwrap();
    let failed = screen(&popup, 74, 12, "");
    assert!(failed.contains("Release delay not confirmed"));
    for frame in [&before, &after, &failed] {
        assert!(frame.lines().last().unwrap().contains("Esc"), "{frame}");
        assert_eq!(frame.lines().last(), before.lines().last());
    }
}

#[test]
fn an_unsaved_pause_and_a_rejected_resume_have_distinct_consequences() {
    let mut popup = live();
    let mut paused = popup.status.clone();
    paused.control.as_mut().unwrap().paused = true;
    paused.control.as_mut().unwrap().pause_persisted = false;
    paused.inhibition.reason = "paused".into();
    paused.diagnostics.as_mut().unwrap().issues = vec![
        Issue::new("config_write_or_reload_failed", "Cannot write"),
        Issue::new("pause_not_persisted", "Cannot persist Pause"),
    ];
    let failed = reply(
        &paused,
        None,
        Some(Issue::new("control_failed", "Cannot save")),
    );
    assert!(matches!(
        press(&mut popup, KeyCode::Char('p')),
        Effect::SetPaused(true)
    ));
    popup
        .accept_mutation(Effect::SetPaused(true), Ok(failed.clone()))
        .unwrap();
    let accepted = screen(&popup, 50, 10, "");
    assert!(matches!(
        press(&mut popup, KeyCode::Char('p')),
        Effect::SetPaused(false)
    ));
    popup
        .accept_mutation(Effect::SetPaused(false), Ok(failed))
        .unwrap();
    let refused = screen(&popup, 50, 10, "");
    assert_ne!(accepted, refused);
    assert!(!accepted.contains("failed") && !accepted.contains("Settings problem"));
    assert!(accepted.contains("not saved") && accepted.contains("restart"));
    assert!(refused.contains("Resume failed") && refused.contains("not saved"));
    assert_eq!(accepted.lines().last(), refused.lines().last());
}

#[test]
fn startup_without_a_completed_poll_is_not_a_failure() {
    let mut popup = live();
    popup.status.observation.complete = false;
    popup.status.observation.work = Work::Unknown;
    popup.status.inhibition.reason = "ineligible".into();
    popup.status.diagnostics.as_mut().unwrap().issues = vec![
        Issue::new("discovery_failed", "No session list yet"),
        Issue::new("snapshot_stale", "No observation yet"),
    ];
    let starting = screen(&popup, 50, 10, "");
    assert!(
        starting.contains("Checking Herdr") && !starting.contains("cannot start"),
        "{starting}"
    );
    assert!(!starting.contains("problem") && !starting.contains("No agents working"));
    popup
        .status
        .diagnostics
        .as_mut()
        .unwrap()
        .counters
        .discovery_failures = 1;
    assert!(screen(&popup, 50, 10, "").contains("cannot start"));
    popup
        .status
        .diagnostics
        .as_mut()
        .unwrap()
        .counters
        .discovery_failures = 0;
    popup.status.monitor.as_mut().unwrap().uptime_ms = 6_000;
    assert!(screen(&popup, 50, 10, "").contains("cannot start"));
}

#[test]
fn offline_views_do_not_advertise_inoperative_controls() {
    let mut popup = live();
    popup.unavailable("monitor_unavailable");
    let main = screen(&popup, 74, 10, "");
    assert!(
        !main.contains("Pause") && main.contains("Start monitoring"),
        "{main}"
    );
    popup.view = View::Settings;
    let settings = screen(&popup, 74, 12, "");
    for word in ["loading", "adjust", "automatically", "Adjust"] {
        assert!(!settings.contains(word), "{settings}");
    }
    let tiny = screen(&popup, 48, 9, "");
    assert_eq!(tiny.matches("Resize").count(), 1);
}

#[test]
fn neighboring_views_have_shortcuts_and_diagnostics_ignore_vertical_arrows() {
    let mut popup = live();
    popup.view = View::Settings;
    assert!(matches!(
        press(&mut popup, KeyCode::Char('d')),
        Effect::Navigate(View::Diagnostics)
    ));
    popup.view = View::Diagnostics;
    assert!(matches!(
        press(&mut popup, KeyCode::Char('s')),
        Effect::Navigate(View::Settings)
    ));
    let text = screen(&popup, 50, 10, "");
    assert!(!text.contains("Some(") && !text.contains("Observation: None"));
    popup.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), 50, 10, "");
    assert_eq!(screen(&popup, 50, 10, ""), text);
    press(&mut popup, KeyCode::Up);
    assert_eq!(screen(&popup, 50, 10, ""), text);
}

fn luminance(color: Color) -> f64 {
    let Color::Rgb(r, g, b) = color else {
        panic!("uncontrolled foreground or background: {color:?}")
    };
    let linear = |v: u8| {
        let x = f64::from(v) / 255.0;
        if x < 0.04045 {
            x / 12.92
        } else {
            ((x + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
}

#[test]
fn explanatory_hints_are_quieter_than_footer_labels_but_still_readable() {
    for bg in [
        Color::Rgb(24, 24, 37),
        Color::Rgb(239, 241, 245),
        Color::Rgb(46, 52, 64),
        Color::Rgb(64, 64, 64),
    ] {
        let mut t = Terminal::new(TestBackend::new(74, 12)).unwrap();
        let mut p = live();
        p.status.inhibition.reason = "working".into();
        for (view, hints, label) in [
            (
                View::Main,
                &["Pausing does not stop your agents."][..],
                "Select",
            ),
            (
                View::Settings,
                &["Keep preventing sleep", "Changes are saved automatically."][..],
                "Back",
            ),
        ] {
            p.view = view;
            t.draw(|frame| draw(frame, &p, (bg, ""))).unwrap();
            let contrast = |text: &str| {
                let cell = t
                    .backend()
                    .buffer()
                    .content
                    .chunks(74)
                    .find_map(|row| {
                        let line: String = row.iter().map(|cell| cell.symbol()).collect();
                        let (prefix, _) = line.split_once(text)?;
                        Some(&row[ratatui::text::Span::raw(prefix).width()])
                    })
                    .unwrap_or_else(|| panic!("missing {text}"));
                let x = luminance(cell.fg);
                let y = luminance(cell.bg);
                (x.max(y) + 0.05) / (x.min(y) + 0.05)
            };
            for hint in hints {
                assert!(
                    (4.5..contrast(label)).contains(&contrast(hint)),
                    "{hint} on {bg:?}"
                );
            }
        }
    }
}

#[test]
fn light_and_dark_panels_have_readable_foregrounds_and_full_row_selection() {
    let mut popup = live();
    popup.status.control.as_mut().unwrap().pause_persisted = false;
    for bg in [
        Color::Rgb(24, 24, 37),
        Color::Rgb(239, 241, 245),
        Color::Rgb(120, 120, 120),
    ] {
        let mut terminal = Terminal::new(TestBackend::new(74, 10)).unwrap();
        terminal
            .draw(|frame| draw(frame, &popup, (bg, "")))
            .unwrap();
        let cells = &terminal.backend().buffer().content;
        for cell in cells
            .iter()
            .filter(|cell| !cell.symbol().trim().is_empty() && cell.symbol() != "─")
        {
            let x = luminance(cell.fg);
            let y = luminance(cell.bg);
            assert!((x.max(y) + 0.05) / (x.min(y) + 0.05) >= 4.5, "{cell:?}");
        }
        assert!(
            cells
                .chunks(74)
                .any(|row| row.iter().filter(|cell| cell.bg != bg).count() >= 68)
        );
    }
}

#[test]
fn pointer_uses_the_rendered_targets_and_respects_offline_and_tiny_mode() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    let click = |popup: &mut Popup, text: &str, width, height| {
        let view = screen(popup, width, height, "");
        let (row, line) = view
            .lines()
            .enumerate()
            .find(|(_, line)| line.contains(text))
            .unwrap_or_else(|| panic!("{text} not in {view}"));
        let column = ratatui::text::Span::raw(line.split_once(text).unwrap().0).width();
        popup.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: column as u16,
                row: row as u16,
                modifiers: KeyModifiers::NONE,
            },
            width,
            height,
            "",
        )
    };
    for (w, h) in [(50, 10), (74, 11), (74, 12)] {
        let mut p = live();
        let text = screen(&p, w, h, "");
        let mut rows = text.lines();
        if h > 10 {
            assert!(rows.next().unwrap().trim().is_empty(), "{text}");
        }
        assert!(rows.next().unwrap().contains(": OFF"), "{text}");
        assert!(rows.next().unwrap().contains("Inactive for"), "{text}");
        assert!(rows.next().unwrap().contains('─'), "{text}");
        if h >= 12 {
            assert!(rows.next().unwrap().trim().is_empty(), "{text}");
            assert!(matches!(
                p.handle_mouse(
                    MouseEvent {
                        kind: MouseEventKind::Down(MouseButton::Left),
                        column: 6,
                        row: 4,
                        modifiers: KeyModifiers::NONE,
                    },
                    w,
                    h,
                    ""
                ),
                Effect::None
            ));
        }
        assert!(rows.next().unwrap().contains("Pause sleep"), "{text}");
        assert!(matches!(
            click(&mut p, "Pause sleep", w, h),
            Effect::SetPaused(true)
        ));
        assert!(matches!(
            click(&mut p, "Settings", w, h),
            Effect::Navigate(View::Settings)
        ));
        p.view = View::Settings;
        assert!(matches!(click(&mut p, "Release delay", w, h), Effect::None));
        assert_eq!(p.focus, Control::Delay);
        assert!(
            matches!(click(&mut p, "›", w,h), Effect::ApplySettings(patch) if patch.release_delay_secs == Some(6))
        );
        assert!(matches!(
            click(&mut p, "Back", w, h),
            Effect::Navigate(View::Main)
        ));
        p.view = View::Diagnostics;
        assert!(matches!(click(&mut p, "Details", w, h), Effect::None));
        assert!(screen(&p, w, h, "").contains("private-config"));
        let server_tab = if w < 72 { "Servers" } else { "Herdr servers" };
        assert!(matches!(click(&mut p, server_tab, w, h), Effect::None));
        assert!(screen(&p, w, h, "").contains("No servers"));
        assert!(matches!(click(&mut p, "Overview", w, h), Effect::None));
        assert!(screen(&p, w, h, "").contains("agents working"));
        assert!(matches!(click(&mut p, "Working", w, h), Effect::None));
        press(&mut p, KeyCode::Right);
        assert!(screen(&p, w, h, "").contains("private-config"));
        p.view = View::Main;
        p.unavailable("monitor_unavailable");
        assert!(matches!(
            click(&mut p, "Start monitoring", w, h),
            Effect::Start
        ));
        assert!(matches!(click(&mut p, "Resize", 42, 8), Effect::None));
    }
}

#[test]
fn returning_to_the_menu_reopens_the_same_screen_instead_of_toggling_pause() {
    for target in [View::Settings, View::Diagnostics] {
        for online in [true, false] {
            let mut p = live();
            if !online {
                p.unavailable("monitor_unavailable");
            }
            p.restore_focus(target);
            assert!(matches!(press(&mut p, KeyCode::Enter),Effect::Navigate(next) if next==target));
        }
    }
}

#[test]
fn work_count_cannot_recolor_the_sleep_indicator_or_menu_labels() {
    let mut popup = live();
    let mut terminal = Terminal::new(TestBackend::new(74, 10)).unwrap();
    let mut indicator = || {
        terminal
            .draw(|frame| draw(frame, &popup, (Color::Rgb(24, 24, 37), "")))
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .find(|c| c.symbol() == "○")
            .unwrap()
            .fg
    };
    let off = indicator();
    popup.status.observation.work = Work::Working;
    popup.status.observation.working_agents_observed = Some(1);
    popup.status.inhibition.desired = Some(true);
    popup.status.inhibition.resource_owned = Some(true);
    popup.status.inhibition.reason = "working".into();
    popup.status.inhibition.request_state = "accepted".into();
    terminal
        .draw(|frame| draw(frame, &popup, (Color::Rgb(24, 24, 37), "")))
        .unwrap();
    let cells = &terminal.backend().buffer().content;
    let on = cells.iter().find(|c| c.symbol() == "●").unwrap().fg;
    assert_ne!(off, on);
    let row = cells
        .chunks(74)
        .find(|row| {
            row.iter()
                .map(|c| c.symbol())
                .collect::<String>()
                .contains("Settings")
        })
        .unwrap();
    assert_ne!(
        row.iter().find(|c| c.symbol() == "S").unwrap().fg,
        row.iter().rev().find(|c| c.symbol() == "s").unwrap().fg
    );
}

#[test]
fn short_diagnostics_hide_scroll_hints_and_unknown_counts_are_not_numbers() {
    let mut p = live();
    p.view = View::Diagnostics;
    let short = screen(&p, 74, 28, "");
    assert!(!short.contains("Scroll") && !short.contains("PgUp"));
    p.unavailable("monitor_unavailable");
    let offline = screen(&p, 74, 28, "");
    assert!(!offline.contains("unknown unknown"));
    assert!(!offline.contains("0 of 0") && offline.contains("Monitoring unavailable"));
    assert!(diagnostic_details(&mut p, 74, 20, "").contains("monitor_unavailable"));
}

#[test]
fn startup_waits_for_both_agent_and_session_checks_in_either_order() {
    let mut p = live();
    p.status.observation.complete = false;
    p.status.observation.work = Work::Working;
    p.status.observation.working_agents_observed = Some(1);
    p.status.inhibition.reason = "ineligible".into();
    let d = p.status.diagnostics.as_mut().unwrap();
    d.counters.snapshot_valid = 1;
    d.issues.push(Issue::new(
        "discovery_failed",
        "No current, complete session list",
    ));
    let early = screen(&p, 74, 10, "");
    assert!(
        early.contains("Checking Herdr") && early.contains("At least 1 agent working"),
        "{early}"
    );
    assert!(!early.contains("cannot start") && !early.contains("Monitoring incomplete"));
    p.status
        .diagnostics
        .as_mut()
        .unwrap()
        .issues
        .push(Issue::new(
            "plugin_list_rejected",
            "Herdr rejected the request",
        ));
    assert!(screen(&p, 74, 10, "").contains("cannot start"));
    let d = p.status.diagnostics.as_mut().unwrap();
    d.counters.snapshot_valid = 0;
    d.issues = vec![Issue::new("snapshot_stale", "No fresh data yet")];
    p.status.observation.work = Work::Unknown;
    p.status.observation.working_agents_observed = Some(0);
    p.status.inhibition.reason = "unknown".into();
    assert!(screen(&p, 74, 10, "").contains("Checking Herdr"));
    p.status
        .diagnostics
        .as_mut()
        .unwrap()
        .counters
        .snapshot_failed = 1;
    assert!(!screen(&p, 74, 10, "").contains("Checking Herdr"));
}

#[test]
fn suppression_and_setup_errors_are_not_failed_requests() {
    let mut p = live();
    for (code, state, expected) in [
        ("desktop_suppressed", "suppressed", "declined"),
        ("unsupported_profile", "none", "Desktop setup"),
        ("desktop_context_conflict", "none", "Desktop session"),
    ] {
        p.status.inhibition.last_error = Some(Issue::new(code, "desktop issue"));
        p.status.inhibition.request_state = state.into();
        for view in [View::Main, View::Settings, View::Diagnostics] {
            p.view = view;
            let text = screen(&p, 50, 10, "");
            assert!(
                text.contains(expected) && !text.contains("request failed"),
                "{text}"
            );
        }
    }
}

#[test]
fn hidden_settings_never_acquire_focus() {
    let mut p = live();
    p.view = View::Settings;
    p.focus = Control::Delay;
    p.unavailable("monitor_unavailable");
    press(&mut p, KeyCode::Down);
    p.accept_snapshot(reply(&live().status, live().details, None))
        .unwrap();
    assert_eq!(p.focus, Control::Delay);
    let edit = press(&mut p, KeyCode::Right);
    p.accept_mutation(edit, Ok(reply(&p.status, None, None)))
        .unwrap();
    press(&mut p, KeyCode::Tab);
    p.accept_snapshot(reply(&live().status, live().details, None))
        .unwrap();
    assert_eq!(p.focus, Control::Delay);
}

#[test]
fn failed_adjustment_identifies_the_value_and_clears_on_external_repair() {
    let mut p = live();
    p.view = View::Settings;
    p.focus = Control::Delay;
    let mut status = p.status.clone();
    status
        .diagnostics
        .as_mut()
        .unwrap()
        .issues
        .push(Issue::new("config_write_or_reload_failed", "Cannot write"));
    let edit = press(&mut p, KeyCode::Right);
    p.accept_mutation(
        edit,
        Ok(reply(
            &status,
            None,
            Some(Issue::new("control_failed", "Rejected")),
        )),
    )
    .unwrap();
    p.accept_snapshot(reply(&status, live().details, None))
        .unwrap();
    press(&mut p, KeyCode::Down);
    let text = screen(&p, 74, 12, "");
    assert!(text.contains("Could not save release delay"), "{text}");
    let mut repaired = live();
    repaired.details.as_mut().unwrap().config.release_delay_secs = 6;
    p.accept_snapshot(reply(&repaired.status, repaired.details, None))
        .unwrap();
    let text = screen(&p, 74, 12, "");
    assert!(
        text.contains("6s") && !text.contains("Could not save"),
        "{text}"
    );
}

fn lost_reply() -> herdr_idle_inhibitor::runtime::ipc::QueryError {
    herdr_idle_inhibitor::runtime::ipc::QueryError {
        code: "query_timeout",
        exit: 4,
    }
}

#[test]
fn a_successful_read_is_not_confirmation_of_a_lost_edit() {
    let mut p = live();
    p.view = View::Settings;
    p.focus = Control::Delay;
    let edit = press(&mut p, KeyCode::Right);
    p.accept_mutation(edit, Err(lost_reply())).unwrap();
    p.accept_snapshot(reply(&live().status, live().details, None))
        .unwrap();
    let text = screen(&p, 74, 12, "");
    assert!(
        text.contains("not confirmed") && text.contains("5s"),
        "{text}"
    );
    let mut changed = live();
    changed.status.control.as_mut().unwrap().paused = true;
    changed.status.inhibition.reason = "paused".into();
    p.accept_snapshot(reply(&changed.status, changed.details.clone(), None))
        .unwrap();
    assert!(screen(&p, 74, 12, "").contains("not confirmed"));
    changed.details.as_mut().unwrap().config.release_delay_secs = 6;
    p.accept_snapshot(reply(&changed.status, changed.details, None))
        .unwrap();
    assert!(!screen(&p, 74, 12, "").contains("not confirmed"));
}

#[test]
fn pause_and_resume_lost_replies_require_the_requested_state() {
    for paused in [false, true] {
        let mut old = live();
        old.status.control.as_mut().unwrap().paused = paused;
        let mut p = Popup::from_snapshot(View::Main, reply(&old.status, old.details.clone(), None))
            .unwrap();
        let action = press(&mut p, KeyCode::Char('p'));
        p.accept_mutation(action, Err(lost_reply())).unwrap();
        p.accept_snapshot(reply(&old.status, old.details.clone(), None))
            .unwrap();
        assert!(screen(&p, 50, 10, "").contains(if paused {
            "Resume not confirmed"
        } else {
            "Pause not confirmed"
        }));
        old.status.control.as_mut().unwrap().paused = !paused;
        p.accept_snapshot(reply(&old.status, old.details, None))
            .unwrap();
        assert!(!screen(&p, 50, 10, "").contains("not confirmed"));
    }
}

#[test]
fn a_read_error_after_unsaved_pause_keeps_the_warning_but_not_the_live_claim() {
    let mut p = live();
    let mut paused = p.status.clone();
    paused.control = Some(StatusControl {
        paused: true,
        pause_persisted: false,
    });
    paused.inhibition.reason = "paused".into();
    p.accept_mutation(
        Effect::SetPaused(true),
        Ok(reply(
            &paused,
            None,
            Some(Issue::new("control_failed", "Write failed")),
        )),
    )
    .unwrap();
    for code in ["query_timeout", "monitor_unavailable"] {
        p.unavailable(code);
        let text = screen(&p, 50, 10, "");
        assert!(
            text.contains("Pause not saved") && text.contains("Monitoring unavailable"),
            "{text}"
        );
        assert!(!text.contains("is paused") && !text.contains("Resume sleep"));
    }
    p.accept_snapshot(reply(&live().status, live().details, None))
        .unwrap();
    assert!(!screen(&p, 50, 10, "").contains("Pause not saved"));
}

#[test]
fn suppression_during_withdrawal_is_not_a_failed_release() {
    let mut p = live();
    p.status.control.as_mut().unwrap().paused = true;
    p.status.inhibition.reason = "paused".into();
    p.status.inhibition.request_state = "releasing".into();
    p.status.inhibition.resource_owned = Some(true);
    let suppression = Issue::new("desktop_suppressed", "Desktop declined");
    p.status.inhibition.last_error = Some(suppression.clone());
    p.status
        .diagnostics
        .as_mut()
        .unwrap()
        .issues
        .push(suppression);
    let text = screen(&p, 74, 10, "");
    assert!(
        text.contains("not yet cleared")
            && !text.contains("request failed")
            && !text.contains("Monitoring incomplete"),
        "{text}"
    );
    p.status.inhibition.last_error = Some(Issue::new("backend_unavailable", "Release failed"));
    p.status.inhibition.request_state = "failed".into();
    assert!(screen(&p, 74, 10, "").contains("request failed"));
}

#[test]
fn losing_the_command_reply_does_not_offer_start_or_stale_controls_during_readback() {
    let mut p = live();
    p.view = View::Settings;
    p.focus = Control::Delay;
    let edit = press(&mut p, KeyCode::Right);
    p.accept_mutation(edit, Err(lost_reply())).unwrap();
    let pending = screen(&p, 74, 12, "");
    assert!(
        pending.contains("Reading settings") && pending.contains("not confirmed"),
        "{pending}"
    );
    assert!(!pending.contains("Start monitoring") && !pending.contains("Adjust"));
    p.unavailable("query_timeout");
    assert!(screen(&p, 74, 12, "").contains("Settings unavailable"));
}

#[test]
fn failed_navigation_does_not_erase_a_live_configuration_warning() {
    let mut p = live();
    p.status
        .diagnostics
        .as_mut()
        .unwrap()
        .issues
        .push(Issue::new(
            "config_write_or_reload_failed",
            "Cannot load file",
        ));
    assert!(!p.navigate_with(View::Diagnostics, |_| anyhow::bail!("failed spawn")));
    p.accept_snapshot(reply(&p.status, p.details.clone(), None))
        .unwrap();
    let text = screen(&p, 50, 10, "");
    assert!(
        text.contains("Settings file error") && text.contains("Could not open window"),
        "{text}"
    );
}
