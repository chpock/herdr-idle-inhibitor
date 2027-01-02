use super::*;
#[test]
fn details_reserve_headings_and_notes_before_fitting_a_long_path() {
    let mut p = servers(&[]);
    p.status.inhibition.backend = Some("hypridle-logind".into());
    p.details.as_mut().unwrap().config_path = format!("/tmp/{}/config.toml", "long/".repeat(200));
    for height in [14, 20] {
        let text = diagnostic_details(&mut p, 73, height, "Theme unavailable");
        for item in [
            "/tmp/",
            "config.toml",
            "Platform limits",
            "Hypridle",
            "Appearance",
            "Theme unavailable",
        ] {
            assert!(text.contains(item), "{text}");
        }
    }
}

#[test]
fn compact_request_survives_multiple_warnings_and_unknown_values() {
    let mut p = servers(&[]);
    p.status.inhibition.request_state = "suppressed".into();
    p.status.inhibition.desired = None;
    p.status.inhibition.resource_owned = None;
    let text = screen(&p, 50, 10, "");
    assert!(
        text.contains("Suppressed") && text.contains("Held") && !text.contains('…'),
        "{text}"
    );
    p.status.control.as_mut().unwrap().pause_persisted = false;
    p.status.control.as_mut().unwrap().paused = true;
    for failed in [false, true] {
        if failed {
            p.fail("Cannot open Main", Effect::Navigate(View::Main));
        }
        let text = screen(&p, 50, 10, "");
        assert!(
            text.contains("Request")
                && text.contains("Suppressed")
                && text.contains("agents working"),
            "{text}"
        );
    }
}

#[test]
fn compact_details_keep_path_and_clickable_issues_with_three_warnings() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    let mut p = servers(&[]);
    p.status.control.as_mut().unwrap().pause_persisted = false;
    p.status.diagnostics.as_mut().unwrap().issues = vec![
        Issue::new("invalid_config", "Fix settings"),
        Issue::new("update_failed", "Cannot update"),
    ];
    p.details.as_mut().unwrap().config_path = "/home/test/config.toml".into();
    p.fail("Cannot open Main", Effect::Navigate(View::Main));
    press(&mut p, KeyCode::Right);
    press(&mut p, KeyCode::Right);
    for (label, expected) in [
        ("↓", "invalid_config"),
        ("↑", "update_failed"),
        ("Overview", "invalid_config"),
    ] {
        let text = screen(&p, 50, 10, "");
        assert!(
            text.contains("config.toml") && text.contains(expected),
            "{text}"
        );
        let (row, line) = text
            .lines()
            .enumerate()
            .find(|(_, l)| l.contains(label))
            .unwrap();
        let column = ratatui::text::Span::raw(line.split_once(label).unwrap().0).width();
        p.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: column as u16,
                row: row as u16,
                modifiers: KeyModifiers::NONE,
            },
            50,
            10,
            "",
        );
    }
    assert!(screen(&p, 50, 10, "").contains("agents working"));
}

#[test]
fn compact_overview_keeps_countdowns_and_unconfirmed_cleanup() {
    let mut p = servers(&["/one.sock"]);
    let i = &mut p.status.inhibition;
    i.request_state = "accepted".into();
    i.reason = "release_grace".into();
    i.desired = Some(true);
    i.resource_owned = Some(true);
    i.release_in_ms = Some(4200);
    assert!(screen(&p, 50, 10, "").contains("Switching off in 5s"));
    p.status.control.as_mut().unwrap().paused = true;
    p.status.control.as_mut().unwrap().pause_persisted = false;
    p.status.inhibition.request_state = "unknown".into();
    p.status.inhibition.resource_owned = None;
    p.status.inhibition.release_in_ms = None;
    p.status.inhibition.reason = "paused".into();
    p.status.inhibition.desired = Some(false);
    p.status
        .diagnostics
        .as_mut()
        .unwrap()
        .issues
        .push(Issue::new("update_failed", "Update failed"));
    let text = screen(&p, 50, 10, "");
    assert!(
        text.contains("cleanup unconfirmed") && text.contains("Unknown"),
        "{text}"
    );
}

#[test]
fn overview_matches_the_sleep_request_and_separates_technical_details() {
    let mut p = servers(&["/one.sock", "/two.sock"]);
    p.status.observation.work = Work::Working;
    p.status.observation.working_agents_observed = Some(3);
    let i = &mut p.status.inhibition;
    i.backend = Some("hypridle-logind".into());
    i.request_state = "accepted".into();
    i.reason = "working".into();
    i.desired = Some(true);
    i.resource_owned = Some(true);
    let text = screen(&p, 73, 20, "note");
    let compact = text.split_whitespace().collect::<Vec<_>>().join(" ");
    for item in [
        "Overview Working agents (3) Details",
        "Herdr servers (2)",
        "Sleep prevention",
        "Status Active",
        "Reason Agents working",
        "Method Hypridle (logind)",
        "Request Accepted",
        "Needed Yes",
        "Request held Yes",
        "Herdr activity",
        "Working agents ⠋ 3",
        "Agent data Complete",
        "Servers 2 of 2 up to date",
        "←→ Switch tab",
        "Esc Back",
        "q Close",
    ] {
        assert!(compact.contains(item), "missing {item}: {text}");
    }
    for item in [
        ".sock",
        "private-config",
        "Platform limits",
        "note",
        "Scroll",
        "PgUp",
    ] {
        assert!(!text.contains(item), "{text}");
    }
    let details = diagnostic_details(&mut p, 73, 20, "note");
    for item in [
        "private-config",
        "Platform limits",
        "Hypridle",
        "Appearance",
        "note",
    ] {
        assert!(details.contains(item), "{details}");
    }
    assert_eq!(screen(&p, 73, 20, "note"), text);
    p.status.inhibition.request_state = "suppressed".into();
    let text = screen(&p, 73, 20, "");
    assert!(
        text.contains("Suppressed") && !text.contains("Active"),
        "{text}"
    );
}

#[test]
fn tabs_share_the_main_highlight_and_switch_without_a_frame() {
    let mut p = servers(&["/one.sock"]);
    for bg in [Color::Rgb(255, 255, 255), Color::Rgb(20, 20, 20)] {
        let render = |popup: &Popup| {
            let mut t = Terminal::new(TestBackend::new(50, 10)).unwrap();
            t.draw(|f| draw(f, popup, (bg, ""))).unwrap();
            t.backend().buffer().clone()
        };
        let main = render(&live());
        let selected = main.content.iter().find(|c| c.symbol() == "▸").unwrap();
        for (key, active) in [
            (KeyCode::Right, "Working"),
            (KeyCode::Tab, "Details"),
            (KeyCode::Right, "Servers"),
            (KeyCode::Right, "Overview"),
            (KeyCode::BackTab, "Servers"),
            (KeyCode::Left, "Details"),
            (KeyCode::BackTab, "Working"),
            (KeyCode::Left, "Overview"),
        ] {
            press(&mut p, key);
            let text = screen(&p, 50, 10, "");
            let line = text.lines().nth(1).unwrap();
            assert!(
                !line.contains('▸')
                    && text
                        .lines()
                        .nth(2)
                        .unwrap()
                        .trim()
                        .chars()
                        .all(|c| c == '─')
                    && text.lines().nth(2).unwrap().contains("───"),
                "{text}"
            );
            let b = render(&p);
            for title in ["Overview", "Working", "Details", "Servers"] {
                let cell = &b[(line.find(title).unwrap() as u16, 1)];
                assert_eq!(cell.bg == selected.bg, active == title, "{text}");
                if active == title {
                    assert_eq!(cell.fg, selected.fg);
                }
            }
        }
        let mut multiple = servers(&["/one.sock", "/two.sock"]);
        press(&mut multiple, KeyCode::Left);
        let b = render(&multiple);
        let label = (0..50).find(|&x| b[(x, 2)].symbol() == "S").unwrap();
        assert_eq!(
            b[(label, 2)].fg,
            b[(3, 1)].fg,
            "Selector must not inherit the divider color"
        );
    }
}

#[test]
fn tab_positions_survive_server_count_changes_and_compact_at_50_columns() {
    let one = screen(&servers(&["/one.sock"]), 73, 20, "");
    let two = screen(&servers(&["/one.sock", "/two.sock"]), 73, 20, "");
    let one_tabs = one.lines().nth(1).unwrap();
    let two_tabs = two.lines().nth(1).unwrap();
    for title in ["Overview", "Working agents", "Details", "Herdr servers"] {
        assert_eq!(one_tabs.find(title), two_tabs.find(title), "{one}\n{two}");
    }
    assert!(one_tabs.contains("Herdr servers (1)"), "{one}");
    assert!(two_tabs.contains("Herdr servers (2)"), "{two}");

    let compact = screen(&servers(&["/one.sock", "/two.sock"]), 50, 10, "");
    let compact_tabs = compact.lines().nth(1).unwrap();
    assert!(
        compact_tabs.contains("Servers (2)") && !compact_tabs.contains("Herdr"),
        "{compact}"
    );
}

#[test]
fn working_tab_counts_observed_agents_without_opening_the_cards() {
    for (width, name, server) in [
        (50, "Working", "Servers (2)"),
        (72, "Working agents", "Herdr servers (2)"),
        (74, "Working agents", "Herdr servers (2)"),
    ] {
        let mut p = servers(&["/one", "/two"]);
        let mut positions = None;
        for (count, complete, label) in [
            (0, true, "0"),
            (3, true, "3"),
            (123, false, "123+"),
            (123456, true, if width == 50 { "999+" } else { "9999+" }),
            (0, false, "?"),
        ] {
            p.status.observation.complete = complete;
            p.status.observation.working_agents_observed = Some(count);
            let text = screen(&p, width, 20, "");
            let tabs = text.lines().nth(1).unwrap();
            assert!(tabs.contains(&format!("{name} ({label})")), "{tabs}");
            let starts = [name, "Details", server].map(|s| tabs.find(s).unwrap());
            assert_eq!(*positions.get_or_insert(starts), starts);
        }
        p.unavailable("monitor_unavailable");
        assert!(screen(&p, width, 20, "").contains(&format!("{name} (?)")));
    }
}

#[test]
fn clicking_a_non_adjacent_tab_selects_it_directly() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    let mut p = servers(&["/one.sock"]);
    let text = screen(&p, 50, 10, "");
    let (row, line) = text
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains("Servers"))
        .unwrap();
    let column = ratatui::text::Span::raw(line.split_once("Servers").unwrap().0).width();
    assert!(matches!(
        p.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: column as u16,
                row: row as u16,
                modifiers: KeyModifiers::NONE,
            },
            50,
            10,
            ""
        ),
        Effect::None
    ));
    assert!(screen(&p, 50, 10, "").contains("/one.sock"));
}

#[test]
fn diagnostics_have_fixed_padding_and_no_scroll_or_paging_in_any_view() {
    use crossterm::event::{MouseEvent, MouseEventKind};
    for (width, height) in [(50, 10), (52, 15), (73, 20)] {
        let mut p = servers(&["/one.sock", "/two.sock"]);
        p.status.control.as_mut().unwrap().pause_persisted = false;
        for action in [KeyCode::Null, KeyCode::Right, KeyCode::Tab] {
            press(&mut p, action);
            let text = screen(&p, width, height, "");
            let rows: Vec<_> = text.lines().map(str::trim).collect();
            assert!(
                rows[0].is_empty() && rows[rows.len() - 3].is_empty(),
                "{text}"
            );
            assert!(rows[rows.len() - 2].starts_with('─'), "{text}");
            assert!(rows.last().unwrap().contains("Esc Back"), "{text}");
            assert!(
                text.contains("Pause not saved") && text.contains("←→ Switch tab"),
                "{text}"
            );
            assert!(!text.contains("Scroll") && !text.contains("PgUp"), "{text}");
            for key in [
                KeyCode::Home,
                KeyCode::End,
                KeyCode::PageUp,
                KeyCode::PageDown,
            ] {
                assert!(matches!(
                    p.handle_key(KeyEvent::new(key, KeyModifiers::NONE), width, height, ""),
                    Effect::None
                ));
                assert_eq!(screen(&p, width, height, ""), text);
            }
            for kind in [MouseEventKind::ScrollUp, MouseEventKind::ScrollDown] {
                let mouse = MouseEvent {
                    kind,
                    column: 4,
                    row: 3,
                    modifiers: KeyModifiers::NONE,
                };
                assert!(matches!(
                    p.handle_mouse(mouse, width, height, ""),
                    Effect::None
                ));
                assert_eq!(screen(&p, width, height, ""), text);
            }
            assert!(matches!(
                press(&mut p, KeyCode::Esc),
                Effect::Navigate(View::Main)
            ));
            assert!(matches!(press(&mut p, KeyCode::Char('q')), Effect::Close));
        }
    }
}

#[test]
fn one_line_addresses_keep_the_filename_even_if_the_final_wrapped_row_is_short() {
    // At 50 columns the address has 44 cells, plus the right and left margins.
    let path = format!("/tmp/{}/herdr.sock", "a".repeat(74));
    let mut p = servers(&[&path, "/other.sock"]);
    press(&mut p, KeyCode::Left);
    let text = screen(&p, 50, 10, "");
    assert!(
        text.contains("/tmp/") && text.contains('…') && text.contains("herdr.sock"),
        "{text}"
    );
}

#[test]
fn a_long_herdr_version_fits_on_multiple_rows_without_displacing_the_address() {
    let mut p = servers(&["/home/alex/herdr.sock"]);
    let version = "0.9.5-nightly.20261230+build.12345";
    p.details.as_mut().unwrap().servers[0].version = Some(version.into());
    press(&mut p, KeyCode::Left);
    let text = screen(&p, 50, 20, "");
    assert!(
        text.lines()
            .map(str::trim)
            .collect::<String>()
            .contains(version),
        "{text}"
    );
    assert!(text.contains("/home/alex/herdr.sock"), "{text}");
}

#[test]
fn server_card_follows_the_address_across_reordering_removal_and_disconnect() {
    let mut p = servers(&["/b.sock", "/c.sock"]);
    assert!(matches!(press(&mut p, KeyCode::BackTab), Effect::None));
    let first = screen(&p, 73, 20, "");
    for item in [
        "Herdr servers (2)",
        "Server 1 of 2",
        "Server information",
        "Herdr version",
        "0.9.5",
        "Agent list",
        "Current",
        "Last update",
        "1.6 seconds ago",
        "Server address",
        "/b.sock",
        "↑↓ Server",
    ] {
        assert!(first.contains(item), "missing {item}: {first}");
    }
    assert!(!first.contains("/c.sock"));
    press(&mut p, KeyCode::Down);
    let next = servers(&["/a.sock", "/b.sock", "/c.sock"]);
    p.accept_snapshot(reply(&next.status, next.details, None))
        .unwrap();
    let third = screen(&p, 73, 20, "");
    assert!(
        third.contains("Server 3 of 3") && third.contains("/c.sock"),
        "{third}"
    );
    press(&mut p, KeyCode::Tab);
    assert!(screen(&p, 50, 10, "").contains("agents working"));
    press(&mut p, KeyCode::BackTab);
    assert!(screen(&p, 50, 10, "").contains("/c.sock"));
    press(&mut p, KeyCode::Up);
    assert!(screen(&p, 50, 10, "").contains("/b.sock"));
    let last = servers(&["/a.sock"]);
    p.accept_snapshot(reply(&last.status, last.details, None))
        .unwrap();
    let one = screen(&p, 73, 20, "");
    assert!(
        one.contains("/a.sock")
            && !one.contains("Server 1 of")
            && !one.contains("↑↓")
            && !one.contains('↓'),
        "{one}"
    );
    press(&mut p, KeyCode::Down);
    assert_eq!(screen(&p, 73, 20, ""), one);
    let empty = servers(&[]);
    p.accept_snapshot(reply(&empty.status, empty.details, None))
        .unwrap();
    assert!(screen(&p, 50, 10, "").contains("No servers"));
    p.unavailable("monitor_unavailable");
    let offline = screen(&p, 50, 10, "");
    assert!(
        offline.contains("unavailable")
            && !offline.contains("No servers")
            && !offline.contains("(0)"),
        "{offline}"
    );
}

#[test]
fn server_card_distinguishes_stale_data_from_downtime_and_wraps_only_its_own_path() {
    let path = "/home/user/.config/herdr/sessions/a-long-session/herdr.sock";
    let mut p = servers(&[path]);
    let row = &mut p.details.as_mut().unwrap().servers[0];
    row.current = false;
    row.age_ms = Some(9200);
    row.version = None;
    press(&mut p, KeyCode::Left);
    for width in [50, 52, 74] {
        let text = screen(&p, width, 20, "");
        let fields = text.split_whitespace().collect::<Vec<_>>().join(" ");
        for marker in [
            "Agent list Unknown",
            "Last update 9.2 seconds ago",
            "Herdr version Unknown",
        ] {
            assert!(fields.contains(marker), "{text}");
        }
        assert!(!text.to_lowercase().contains("offline"));
        let mut lines = text.lines().skip_while(|l| !l.contains("/home/user"));
        let first = lines.next().unwrap().trim();
        if width <= 52 {
            assert!(first.ends_with('/'), "{text}");
            assert_eq!(format!("{first}{}", lines.next().unwrap().trim()), path);
        } else {
            assert_eq!(first, path);
        }
    }
    p.details.as_mut().unwrap().servers[0].age_ms = None;
    let text = screen(&p, 50, 20, "");
    assert!(
        text.lines()
            .any(|s| s.contains("Last update") && s.contains("Unknown")),
        "{text}"
    );
}

#[test]
fn fixed_details_keep_both_path_ends_and_bound_technical_messages() {
    for (w, h) in [(50, 10), (73, 20)] {
        let path = format!("/home/alex/{}/last.sock", "very-long".repeat(180));
        let mut p = servers(&[&path]);
        p.details.as_mut().unwrap().config_path = path.replace("last.sock", "config.toml");
        p.status
            .diagnostics
            .as_mut()
            .unwrap()
            .issues
            .push(Issue::new(
                "invalid_config",
                &format!("Invalid syntax {}", "x".repeat(1700)),
            ));
        let text = diagnostic_details(&mut p, w, h, "");
        for item in [
            "Invalid settings file",
            "invalid_config",
            "Invalid syntax",
            "/home/alex/",
            "…",
            "config.toml",
            "Esc Back",
        ] {
            assert!(text.contains(item), "missing {item}: {text}");
        }
        press(&mut p, KeyCode::Left);
        let text = screen(&p, w, h, "");
        for item in [
            "Invalid settings file",
            "/home/alex/",
            "…",
            "last.sock",
            "Esc Back",
        ] {
            assert!(text.contains(item), "missing {item}: {text}");
        }
    }
}

#[test]
fn details_deduplicate_identical_issues_and_keep_distinct_messages_available() {
    let mut p = servers(&[]);
    p.status.inhibition.last_error = Some(Issue::new("native_code", "native message"));
    p.status.diagnostics.as_mut().unwrap().issues = vec![
        Issue::new("native_code", "native message"),
        Issue::new("same_code", "first message"),
        Issue::new("same_code", "different message"),
    ];
    press(&mut p, KeyCode::Right);
    press(&mut p, KeyCode::Right);
    let first = screen(&p, 73, 20, "");
    assert_eq!(first.matches("native_code").count(), 1, "{first}");
    let mut text = first;
    for _ in 0..2 {
        press(&mut p, KeyCode::Down);
        text.push_str(&screen(&p, 73, 20, ""));
    }
    for message in ["native message", "first message", "different message"] {
        assert!(text.contains(message), "{text}");
    }
    let mut incoming = p.status.clone();
    incoming.diagnostics.as_mut().unwrap().issues.reverse();
    p.accept_snapshot(reply(&incoming, p.details.clone(), None))
        .unwrap();
    let retained = screen(&p, 73, 20, "");
    assert!(
        retained.contains("different message") && !retained.contains("first message"),
        "{retained}"
    );
    p.unavailable("permission_denied");
    let text = screen(&p, 73, 20, "");
    assert!(
        text.contains("permission_denied") && text.contains("Monitor unavailable"),
        "{text}"
    );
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
    let all = diagnostic_details(
        &mut popup,
        80,
        20,
        "Unknown Herdr theme; Catppuccin background",
    );
    assert!(all.contains("Platform limits") && all.contains("Appearance"));
    assert!(!all.contains("Current issues"));
}

#[test]
fn server_click_targets_match_the_selector_and_disappear_when_only_one_remains() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    for (w, h) in [(50, 10), (73, 20)] {
        let mut p = servers(&["/one.sock", "/two.sock"]);
        press(&mut p, KeyCode::Left);
        let first = screen(&p, w, h, "");
        let click = |label: &str| {
            let (y, line) = first
                .lines()
                .enumerate()
                .find(|(_, s)| s.contains(label))
                .unwrap();
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: ratatui::text::Span::raw(line.split_once(label).unwrap().0).width() as u16,
                row: y as u16,
                modifiers: KeyModifiers::NONE,
            }
        };
        for label in ["↓", "↓ Server"] {
            assert!(matches!(
                p.handle_mouse(click(label), w, h, ""),
                Effect::None
            ));
            assert!(screen(&p, w, h, "").contains("/two.sock"));
            p.handle_mouse(click("↑"), w, h, "");
            assert_eq!(screen(&p, w, h, ""), first);
        }
        let last = servers(&["/one.sock"]);
        p.accept_snapshot(reply(&last.status, last.details, None))
            .unwrap();
        let only = screen(&p, w, h, "");
        for label in ["↓", "↓ Server"] {
            assert!(matches!(
                p.handle_mouse(click(label), w, h, ""),
                Effect::None
            ));
            assert_eq!(screen(&p, w, h, ""), only);
        }
    }
}
