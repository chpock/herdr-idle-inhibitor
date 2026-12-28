use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use herdr_idle_inhibitor::{
    model::Work,
    runtime::{
        config::Config,
        ipc::{Details, Operation, Reply, ServerRow},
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
            config: Config::default(),
            config_path: "private-config".into(),
            servers: vec![],
            runtime: None,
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
        update: None,
        registration_added: false,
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
    assert!(screen.contains("Idle sleep prevention is on"), "{screen}");
    assert!(screen.contains("[Pause sleep prevention]"));
    assert!(screen.contains("[Settings]") && screen.contains("[Diagnostics]"));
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
        for key in ['p', 's', 'd'] {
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
                    (
                        Control::Delay,
                        "Keep sleep prevention after agents finish: 5s",
                    ),
                    (Control::Method, "Advanced sleep-prevention method: auto"),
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
                    text.contains(&format!("> [{label}")),
                    "selected {focus:?} hidden: {text}"
                );
                assert_eq!(text.contains("No agents working"), view == View::Main);
            }
            popup.unavailable("monitor_unavailable");
            if view == View::Main {
                popup.focus = Control::Start;
                assert!(screen(&popup, width, height, "").contains("> [Start monitoring]"));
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
        Effect::Operation(Operation::SetPaused { paused: true })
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
    assert!(
        matches!(press(&mut popup, KeyCode::Right), Effect::Operation(Operation::ApplySettings { patch }) if patch.release_delay_secs == Some(6))
    );
    assert_eq!(popup.details.as_ref().unwrap().config.release_delay_secs, 5);
    assert!(screen(&popup, 80, 20, "").contains("agents finish: 5s"));
    // A failed setting change retains its acknowledged effective value, not the requested 6.
    popup
        .accept_mutation(reply(
            &popup.status,
            None,
            Some(Issue::new("config_write_or_reload_failed", "Cannot save")),
        ))
        .unwrap();
    assert!(popup.details.is_none());
    assert!(matches!(press(&mut popup, KeyCode::Right), Effect::None));
    popup
        .accept_snapshot(reply(&live().status, live().details, None))
        .unwrap();
    assert!(screen(&popup, 80, 20, "").contains("agents finish: 5s"));
    assert_eq!(
        popup.focus,
        Control::Delay,
        "acknowledgement must not move an adjusted control"
    );
    // Pause is effective even when persistence failed; Resume failure must not clear it.
    let mut paused = popup.status.clone();
    paused.control.as_mut().unwrap().paused = true;
    paused.control.as_mut().unwrap().pause_persisted = false;
    paused.inhibition.reason = "paused".into();
    popup
        .accept_mutation(reply(
            &paused,
            None,
            Some(Issue::new("save_failed", "Cannot save")),
        ))
        .unwrap();
    for view in [View::Main, View::Settings, View::Diagnostics] {
        popup.view = view;
        let text = screen(&popup, 50, 10, "");
        assert_eq!(text.contains("Resume sleep prevention"), view == View::Main);
        assert!(
            text.contains("PAUSE NOT SAVED") && text.contains("restart may undo Pause"),
            "{text}"
        );
    }
    popup.view = View::Main;
    assert!(matches!(
        press(&mut popup, KeyCode::Char('p')),
        Effect::Operation(Operation::SetPaused { paused: false })
    ));
    assert!(popup.status.control.as_ref().unwrap().paused);
    popup
        .accept_mutation(reply(
            &paused,
            None,
            Some(Issue::new("save_failed", "Resume failed")),
        ))
        .unwrap();
    assert!(popup.status.control.as_ref().unwrap().paused);
}
#[test]
fn delay_bounds_backend_cycles_and_settings_are_not_hidden_hotkeys() {
    let mut popup = live();
    popup.view = View::Settings;
    popup.focus = Control::Delay;
    for (n, key, expected) in [
        (0, KeyCode::Left, 0),
        (60, KeyCode::Right, 60),
        (5, KeyCode::Left, 4),
    ] {
        popup.details.as_mut().unwrap().config.release_delay_secs = n;
        assert!(
            matches!(press(&mut popup, key), Effect::Operation(Operation::ApplySettings { patch }) if patch.release_delay_secs == Some(expected))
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
                matches!(press(&mut popup, KeyCode::Right), Effect::Operation(Operation::ApplySettings { patch }) if patch.linux_backend.as_deref() == Some(next))
            );
        }
        assert!(
            matches!(press(&mut popup, KeyCode::Left), Effect::Operation(Operation::ApplySettings { patch }) if patch.linux_backend.as_deref() == Some("gnome"))
        );
    }
    popup.view = View::Main;
    assert!(matches!(press(&mut popup, KeyCode::Right), Effect::None));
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
        assert!(screen(&popup, 50, 10, "").contains(expected));
    }
    popup.unavailable("permission_denied");
    let text = screen(&popup, 50, 10, "");
    assert!(
        text.contains("Agent activity is unknown")
            && text.contains("Sleep prevention status is unknown")
    );
    assert!(!text.contains("No agents working") && !text.contains("prevention is off"));
}
#[test]
fn native_states_intent_and_ownership_are_distinct_from_work() {
    let mut popup = live();
    for (state, desired, owned, expected) in [
        ("none", false, Some(false), "Idle sleep prevention is off"),
        ("none", true, Some(false), "Sleep prevention is not yet on"),
        ("pending", true, Some(true), "waiting for approval"),
        ("accepted", true, Some(true), "Idle sleep prevention is on"),
        (
            "accepted",
            true,
            Some(false),
            "Sleep prevention is not yet on",
        ),
        ("accepted", false, Some(true), "Sleep request remains"),
        ("accepted", true, None, "Sleep prevention status is unknown"),
        ("releasing", false, Some(true), "switching off"),
        ("suppressed", true, Some(true), "declined by the desktop"),
        ("failed", true, Some(false), "Sleep prevention failed"),
        ("unknown", true, None, "Sleep prevention status is unknown"),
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
            assert!(!text.contains("Idle sleep prevention is on"));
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
        text.contains("Sleep prevention switches off in 5s") && !text.contains("system will sleep")
    );
    popup.status.inhibition.reason = "observation_grace".into();
    popup.status.inhibition.retention_remaining_ms = Some(9000);
    assert!(screen(&popup, 50, 10, "").contains("Data unavailable; retaining request 9s"));
    popup.status.inhibition.reason = "ineligible".into();
    popup.status.inhibition.desired = Some(false);
    popup.status.inhibition.resource_owned = Some(false);
    popup.status.inhibition.request_state = "none".into();
    assert!(screen(&popup, 50, 10, "").contains("Sleep prevention cannot start"));
    popup.status.control.as_mut().unwrap().paused = true;
    popup.status.inhibition.resource_owned = Some(true);
    popup.status.inhibition.request_state = "failed".into();
    assert!(screen(&popup, 50, 10, "").contains("Paused; sleep request not yet cleared"));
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
        popup.status.diagnostics.as_mut().unwrap().issues = vec![Issue::new(code, message)];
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
            assert!(text.contains("[Pause sleep prevention]"), "{code}: {text}");
            assert!(
                !text.contains("Idle sleep prevention is on"),
                "{code}: {text}"
            );
        }
    }
}
#[test]
fn operational_problems_are_shared_and_never_hidden_by_toasts_or_cosmetic_notes() {
    for (code, message, expected) in [
        ("invalid_config", "Fix file", "Settings problem"),
        (
            "config_write_or_reload_failed",
            "Cannot save",
            "Settings problem",
        ),
        ("discovery_failed", "Discovery stale", "Monitoring problem"),
        ("update_failed", "Upgrade failed", "Monitoring problem"),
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
                popup.notice = "Change applied".into();
                let text = screen(
                    &popup,
                    50,
                    10,
                    "Herdr theme unreadable; terminal background",
                );
                assert!(text.contains(expected), "{text}");
                if view != View::Diagnostics {
                    assert!(text.contains("Diagnostics"));
                }
                if unsaved {
                    assert!(text.contains("PAUSE NOT SAVED"));
                }
                assert!(
                    !text.contains("Change applied"),
                    "toast obscured problem: {text}"
                );
            }
        }
    }
}
fn read_diagnostics(popup: &mut Popup, width: u16, height: u16, appearance: &str) -> String {
    popup.view = View::Diagnostics;
    popup.scroll = 0;
    let mut all = String::new();
    for _ in 0..10_000 {
        all.push_str(&screen(popup, width, height, appearance));
        let old = popup.scroll;
        assert!(matches!(
            popup.handle_key(
                KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
                width,
                height,
                appearance
            ),
            Effect::None
        ));
        if old == popup.scroll {
            return all;
        }
    }
    panic!("Diagnostics scrolling did not reach its end");
}
#[test]
fn diagnostics_retain_full_wrapped_records_each_server_and_all_distinct_issues() {
    let mut popup = live();
    popup.status.inhibition.last_error = Some(Issue::new("native_code", "native message"));
    let d = popup.status.diagnostics.as_mut().unwrap();
    d.issues = vec![
        Issue::new("native_code", "native message"),
        Issue::new("same_code", "first message"),
        Issue::new("same_code", "different message"),
    ];
    let long_path = format!("/{}-END-OF-CONFIG", "private".repeat(150));
    let long_message = format!("{}-END-OF-ISSUE", "long-record".repeat(150));
    d.issues.push(Issue::new("long_issue", &long_message));
    let details = popup.details.as_mut().unwrap();
    details.config_path = long_path.clone();
    details.servers = vec![
        ServerRow {
            endpoint: "/first/socket".into(),
            current: true,
            age_ms: Some(12),
            version: Some("0.9.5".into()),
        },
        ServerRow {
            endpoint: "/second/socket".into(),
            current: false,
            age_ms: None,
            version: None,
        },
    ];
    popup.status.inhibition.backend = Some("kde-powerdevil".into());
    popup
        .status
        .diagnostics
        .as_mut()
        .unwrap()
        .known_limitations
        .push("windows_modern_standby_battery".into());
    for (width, height) in [(50, 10), (80, 20)] {
        let all = read_diagnostics(
            &mut popup,
            width,
            height,
            "Herdr auto_switch: background may differ",
        );
        // Reassemble physical diagnostic rows without shared chrome, preserving full values.
        popup.scroll = 0;
        let mut records = String::new();
        let mut reached_end = false;
        for _ in 0..10_000 {
            let text = screen(
                &popup,
                width,
                height,
                "Herdr auto_switch: background may differ",
            );
            records.push_str(
                &text
                    .lines()
                    .skip(1)
                    .take(height as usize - 3)
                    .collect::<String>(),
            );
            let old = popup.scroll;
            popup.handle_key(
                KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
                width,
                height,
                "Herdr auto_switch: background may differ",
            );
            if old == popup.scroll {
                reached_end = true;
                break;
            }
        }
        assert!(reached_end, "Diagnostics scrolling did not reach its end");
        // Page overlaps at the last page are harmless; endpoints and record tails cannot be clipped.
        for expected in [
            "Policy wants prevention",
            "resource owned",
            "kde-powerdevil",
            "native_code: native message",
            "first message",
            "different message",
            "END-OF-CONFIG",
            "END-OF-ISSUE",
            "/first/socket",
            "/second/socket",
            "current; age: 12ms",
            "unknown; age: unknown",
            "Herdr: 0.9.5",
            "Herdr: unknown",
            "automatically",
            "Windows Modern Standby",
            "PowerDevil 6.7.5",
            "Appearance only:",
            "auto_switch",
        ] {
            assert!(records.contains(expected), "missing {expected}: {records}");
        }
        assert!(
            records.contains(&long_path),
            "configuration path was clipped"
        );
        assert!(records.contains(&long_message), "issue message was clipped");
        assert!(all.contains("PgUp/PgDn/Home/End"));
        popup.handle_key(
            KeyEvent::new(KeyCode::Home, KeyModifiers::NONE),
            width,
            height,
            "",
        );
        assert_eq!(popup.scroll, 0);
        popup.handle_key(
            KeyEvent::new(KeyCode::End, KeyModifiers::NONE),
            width,
            height,
            "",
        );
        assert!(popup.scroll > 0);
        let last_page = screen(&popup, width, height, "");
        let end = popup.scroll;
        popup.handle_key(
            KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE),
            width,
            height,
            "",
        );
        assert!(popup.scroll < end);
        assert_ne!(screen(&popup, width, height, ""), last_page);
    }
    popup = live();
    popup.view = View::Diagnostics;
    popup.status.inhibition.last_error = Some(Issue::new("native_code", "native message"));
    popup
        .status
        .diagnostics
        .as_mut()
        .unwrap()
        .issues
        .push(Issue::new("native_code", "native message"));
    assert_eq!(
        screen(&popup, 120, 35, "")
            .matches("native_code: native message")
            .count(),
        1
    );
    popup.unavailable("permission_denied");
    let all = read_diagnostics(&mut popup, 80, 20, "");
    assert!(all.contains("permission_denied: Monitor unavailable"));
}
#[test]
fn static_limitations_and_appearance_notes_are_not_current_operational_failures() {
    let mut popup = live();
    popup.status.inhibition.backend = Some("kde-powerdevil".into());
    popup
        .status
        .diagnostics
        .as_mut()
        .unwrap()
        .known_limitations
        .push("windows_modern_standby_battery".into());
    let text = screen(&popup, 50, 10, "Unknown Herdr theme; Catppuccin background");
    assert!(!text.contains("problem") && !text.contains("theme") && !text.contains("limitation"));
    let all = read_diagnostics(
        &mut popup,
        80,
        20,
        "Unknown Herdr theme; Catppuccin background",
    );
    assert!(all.contains("not a detected problem") && all.contains("Appearance only:"));
}
#[test]
fn background_covers_every_cell_on_all_sections_and_resizes_and_text_is_safe() {
    let mut popup = live();
    popup.status.control.as_mut().unwrap().pause_persisted = false;
    popup.notice = "bad\x1b[2J\x07".into();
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
                for (index, cell) in cells.iter().enumerate() {
                    assert_eq!(cell.bg, background, "cell {index} at {width}x{height}");
                    assert!(!cell.symbol().chars().any(char::is_control));
                }
                assert!(cells.iter().any(|c| c.symbol() == " "));
                if width >= 50 && height >= 10 {
                    assert!(cells.iter().any(|c| c.fg == Color::Yellow));
                    if view != View::Diagnostics {
                        assert!(cells.iter().any(|c| c.fg == Color::Cyan));
                    }
                }
            }
        }
    }
    let all = read_diagnostics(&mut popup, 80, 20, "theme\x1b\x07warning");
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
    popup.record_operation(
        "No Herdr invocation context; reopen through its plugin action",
        Some("Start failed: reopen via Herdr plugin action."),
    );
    for view in [View::Main, View::Settings, View::Diagnostics] {
        popup.view = view;
        for (width, height) in [(50, 10), (80, 20)] {
            let text = screen(&popup, width, height, "theme note");
            for expected in [
                "PAUSE NOT SAVED",
                "restart may undo Pause",
                "Settings problem",
                "Start failed: reopen via Herdr plugin action.",
            ] {
                assert!(
                    text.contains(expected),
                    "missing {expected} at {width}x{height}: {text}"
                );
            }
            assert_eq!(text.contains("Resume sleep prevention"), view == View::Main);
            assert_eq!(text.contains("No agents working"), view == View::Main);
        }
    }
    popup.view = View::Settings;
    popup.focus = Control::Delay;
    assert!(
        screen(&popup, 50, 10, "").contains("> [Keep sleep prevention after agents finish: 5s]")
    );
    if cfg!(target_os = "linux") {
        popup.focus = Control::Method;
        assert!(screen(&popup, 50, 10, "").contains("> [Advanced sleep-prevention method: auto]"));
    }
    // A read-only refresh must not erase explicit failure feedback.
    popup
        .accept_snapshot(reply(&popup.status, popup.details.clone(), None))
        .unwrap();
    assert!(screen(&popup, 50, 10, "").contains("Start failed:"));
    popup.unavailable("monitor_unavailable");
    let text = screen(&popup, 50, 10, "");
    assert!(
        text.contains("Monitoring unavailable")
            && text.contains("Start failed:")
            && text.contains("reopen via Herdr")
    );
    assert!(!text.contains("Start monitoring"));
    popup.record_operation("Monitoring started", None);
    assert!(!screen(&popup, 50, 10, "").contains("Start failed:"));
}
#[test]
fn diagnostics_include_observation_counts_grace_deadlines_and_hypridle_caveat() {
    let mut popup = live();
    popup.status.observation.complete = false;
    popup.status.observation.working_agents_observed = Some(3);
    popup.status.observation.servers_tracked = Some(2);
    popup.status.observation.servers_current = Some(1);
    popup.status.observation.servers_unknown = Some(1);
    popup.status.inhibition.backend = Some("hypridle-logind".into());
    popup.status.inhibition.release_in_ms = Some(4200);
    popup.status.inhibition.retention_remaining_ms = Some(9000);
    let all = read_diagnostics(&mut popup, 120, 35, "");
    for expected in [
        "Observation:",
        "complete: false",
        "Working agents: 3",
        "tracked servers: 2",
        "Current servers: 1",
        "unknown servers: 1",
        "Prevention release in: 4200ms",
        "Observation-loss retention remaining: 9000ms",
        "Hypridle may also delay display-off/locking",
        "Optional listener tuning",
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
    assert!(text.contains("Sleep prevention is not yet on") && !text.contains("retaining request"));
    popup.status.control.as_mut().unwrap().paused = true;
    popup.status.inhibition.resource_owned = None;
    assert!(screen(&popup, 50, 10, "").contains("Paused; request cleanup is unconfirmed"));
}

#[test]
fn successful_settings_acknowledgement_reads_effective_values_without_predicting_them() {
    let mut popup = live();
    popup.view = View::Settings;
    popup.focus = Control::Delay;
    assert!(
        matches!(press(&mut popup, KeyCode::Right), Effect::Operation(Operation::ApplySettings { patch }) if patch.release_delay_secs == Some(6))
    );
    assert!(screen(&popup, 50, 10, "").contains("agents finish: 5s"));
    popup
        .accept_mutation(reply(&popup.status, None, None))
        .unwrap();
    let pending = screen(&popup, 50, 10, "");
    assert!(
        pending
            .lines()
            .map(str::trim_end)
            .collect::<String>()
            .contains("> [Keep sleep prevention after agents finish: loading]")
    );
    assert!(!pending.contains("agents finish: 6s"));
    assert!(matches!(press(&mut popup, KeyCode::Right), Effect::None));
    let mut effective = live().details.unwrap();
    effective.config.release_delay_secs = 6;
    effective.config.linux.backend = "kde".into();
    popup
        .accept_snapshot(reply(&popup.status, Some(effective), None))
        .unwrap();
    assert_eq!(popup.focus, Control::Delay);
    assert!(
        screen(&popup, 50, 10, "").contains("> [Keep sleep prevention after agents finish: 6s]")
    );
    if cfg!(target_os = "linux") {
        popup.focus = Control::Method;
        assert!(screen(&popup, 50, 10, "").contains("> [Advanced sleep-prevention method: kde]"));
    }
}

#[test]
fn diagnostic_wrapping_preserves_wide_joined_and_combining_characters() {
    let mut popup = live();
    let path = format!("{}👩‍💻e\u{301}終-END", "x".repeat(40));
    popup.details.as_mut().unwrap().config_path = path;
    let all = read_diagnostics(&mut popup, 50, 10, "");
    assert!(
        all.contains("👩‍💻"),
        "joined glyph was split at a row boundary: {all}"
    );
    assert!(all.contains("e\u{301}") && all.contains("終") && all.contains("-END"));
}

#[test]
fn dedicated_popup_main_layout_is_compact_vertical_and_help_adjacent() {
    for (width, height) in [(73, 10), (73, 12), (73, 20), (50, 10)] {
        let text = screen(&live(), width, height, "");
        let rows: Vec<_> = text.lines().collect();
        let y = |needle: &str| rows.iter().position(|row| row.contains(needle)).unwrap();
        assert_eq!(
            y("[Diagnostics]"),
            y("[Settings]") + 1,
            "menu must be vertical: {text}"
        );
        assert!(
            y("[Settings]") <= y("[Pause sleep prevention]") + 2,
            "menu too distant: {text}"
        );
        assert!(
            y("Enter/Space") <= y("[Diagnostics]") + 2,
            "help too distant: {text}"
        );
        let occupied: Vec<_> = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| !row.trim().is_empty())
            .map(|(y, _)| y)
            .collect();
        assert!(
            occupied.windows(2).all(|pair| pair[1] - pair[0] <= 2),
            "stretch gap: {text}"
        );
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
            "No agents working",
            "Idle sleep prevention is off",
            "[Pause sleep prevention]",
            "[Settings]",
            "[Diagnostics]",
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
        assert!(text.contains("Window could not open; old window kept open."));
        assert!(!text.contains("private") && !text.contains("secret"));
        assert!(popup.navigate_with(View::Main, |_| Ok(())));
        assert_eq!(popup.view, view);
    }
    let unavailable = Status::unavailable("monitor_unavailable", "Monitor unavailable");
    let popup = Popup::from_snapshot(View::Main, reply(&unavailable, None, None)).unwrap();
    assert_eq!(popup.focus, Control::Settings);
    assert!(!screen(&popup, 73, 10, "").contains("> [Start monitoring]"));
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
                View::Main => assert!(text.contains("Diagnostics (d)"), "{text}"),
                View::Settings => {
                    assert!(text.contains("Esc, then Diagnostics"), "{text}");
                    assert!(!text.contains("Diagnostics (d)"), "{text}");
                    assert!(matches!(
                        press(&mut popup, KeyCode::Char('d')),
                        Effect::None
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
        source
            .accept_mutation(reply(
                &source.status,
                None,
                Some(Issue::new(
                    "control_failed",
                    "Operation rejected; check configuration, external edits, and desktop context",
                )),
            ))
            .unwrap();
        source
            .accept_snapshot(reply(&source.status, live().details, None))
            .unwrap();
        let text = screen(&source, 50, 10, "");
        assert!(
            text.contains("Change failed; check config and current values."),
            "{text}"
        );
        assert!(!text.contains("see Diagnostics"), "{text}");
        let mut destination = Popup::from_snapshot(
            View::Diagnostics,
            reply(&source.status, source.details.clone(), None),
        )
        .unwrap();
        let diagnostics = read_diagnostics(&mut destination, 73, 20, "");
        assert!(!diagnostics.contains("Last operation:"), "{diagnostics}");
        assert!(source.notice.contains("Operation rejected"));
    }
}
