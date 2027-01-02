use super::*;
use herdr_idle_inhibitor::{model::AgentLabels, runtime::ipc::AgentRow};

fn agent(server: usize, id: &str, title: &str) -> AgentRow {
    AgentRow {
        server,
        session: ["zeta", "alpha"][server].into(),
        terminal_id: id.into(),
        labels: AgentLabels {
            kind: "Pi".into(),
            title: title.into(),
            directory: "backend".into(),
            ..Default::default()
        },
    }
}

fn accept(p: &mut Popup, rows: Vec<AgentRow>, count: u64) {
    let mut d = p.details.clone().unwrap();
    d.agents = Some(rows);
    p.status.observation.working_agents_observed = Some(count);
    p.status.observation.work = if count > 0 {
        Work::Working
    } else if p.status.observation.complete {
        Work::None
    } else {
        Work::Unknown
    };
    p.accept_snapshot(reply(&p.status, Some(d), None)).unwrap();
}

fn three_agents() -> Popup {
    let mut p = servers(&["/z"]);
    press(&mut p, KeyCode::Tab);
    accept(
        &mut p,
        vec![
            agent(0, "a", "First"),
            agent(0, "b", "Second"),
            agent(0, "c", "Third"),
        ],
        3,
    );
    p
}

#[test]
fn agent_keys_stop_at_both_ends() {
    let mut p = three_agents();
    use KeyCode::{Down, Up};
    for (key, title) in [
        (Up, "First"),
        (Down, "Second"),
        (Down, "Third"),
        (Down, "Third"),
        (Up, "Second"),
    ] {
        press(&mut p, key);
        assert!(screen(&p, 50, 10, "").contains(title));
    }
}

#[test]
fn agent_arrows_have_blank_noninteractive_rows_and_stop_at_the_ends() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    let mut p = three_agents();
    for (arrow, title) in [
        ('↑', "First"),
        ('↓', "Second"),
        ('↓', "Third"),
        ('↓', "Third"),
        ('↑', "Second"),
    ] {
        let text = screen(&p, 74, 20, "");
        let lines: Vec<_> = text.lines().collect();
        let y = lines.iter().position(|s| s.contains(" of 3")).unwrap();
        let column = lines[y].chars().position(|c| c == arrow).unwrap() as u16;
        for row in [y - 1, y + 1, y] {
            if row != y {
                assert!(lines[row].trim().is_empty(), "{text}");
            }
            p.handle_mouse(
                MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column,
                    row: row as u16,
                    modifiers: KeyModifiers::NONE,
                },
                74,
                20,
                "",
            );
            if row != y {
                assert_eq!(screen(&p, 74, 20, ""), text);
            }
        }
        assert!(screen(&p, 74, 20, "").contains(title));
    }
}

#[test]
fn agents_follow_the_terminal_across_refreshes_tabs_and_disappearing_neighbors() {
    let mut p = servers(&["/z", "/a"]);
    press(&mut p, KeyCode::Tab);
    let a = agent(1, "same", "First");
    let b = agent(0, "same", "Second");
    let c = agent(0, "third", "Third");
    accept(&mut p, vec![b.clone(), a.clone(), c.clone()], 3);
    let text = screen(&p, 74, 20, "");
    assert!(
        text.contains("First") && text.contains("↑  1 of 3  ↓"),
        "{text}"
    );
    press(&mut p, KeyCode::Down);
    assert!(screen(&p, 74, 20, "").contains("Second"));
    press(&mut p, KeyCode::Right);
    press(&mut p, KeyCode::Left);
    accept(&mut p, vec![c.clone(), agent(0, "same", "Renamed")], 2);
    assert!(screen(&p, 74, 20, "").contains("Renamed"));
    accept(&mut p, vec![a.clone(), c], 2);
    assert!(screen(&p, 74, 20, "").contains("Third"));
    accept(&mut p, vec![a], 1);
    let text = screen(&p, 74, 20, "");
    assert!(
        text.contains("First") && !text.contains("1 of 1") && !text.contains("↑↓"),
        "{text}"
    );
}

#[test]
fn one_line_titles_and_fallbacks_do_not_displace_locations() {
    let mut p = servers(&["/z"]);
    press(&mut p, KeyCode::Tab);
    for size in [(50, 10), (74, 20)] {
        let mut line = None;
        for title in ["Task".into(), "Task界".repeat(40)] {
            accept(&mut p, vec![agent(0, "private-id", &title)], 1);
            let text = screen(&p, size.0, size.1, "");
            assert_eq!(text.matches("Task").count() > 1, title.len() > 4, "{text}");
            assert_eq!(text.contains('…'), title.len() > 4, "{text}");
            assert!(!text.contains("private-id"));
            let location = text.lines().position(|s| s.contains("zeta")).unwrap();
            assert_eq!(*line.get_or_insert(location), location);
        }
    }
    accept(&mut p, vec![agent(0, "id", "")], 1);
    let text = screen(&p, 74, 20, "");
    assert!(
        text.contains("Pi · backend") && text.matches("backend").count() == 1,
        "{text}"
    );
}

#[test]
fn distinguishes_empty_partial_truncated_paused_and_unavailable() {
    let mut p = servers(&["/z"]);
    press(&mut p, KeyCode::Tab);
    accept(&mut p, vec![], 0);
    assert!(screen(&p, 50, 10, "").contains("No agents are currently working"));
    p.status.observation.complete = false;
    accept(&mut p, vec![], 0);
    assert!(screen(&p, 50, 10, "").contains("Agent activity is unknown"));
    p.status.control.as_mut().unwrap().paused = true;
    accept(&mut p, vec![agent(0, "id", "Build")], 1);
    let text = screen(&p, 74, 20, "");
    assert!(
        text.contains("incomplete")
            && text.contains("Build")
            && text.contains("Sleep prevention is paused"),
        "{text}"
    );
    p.status.observation.complete = true;
    accept(&mut p, vec![agent(0, "id", "Build")], 3);
    let text = screen(&p, 50, 10, "");
    assert!(
        text.contains("Build") && text.contains("incomplete"),
        "{text}"
    );
    p.unavailable("monitor_unavailable");
    let text = screen(&p, 50, 10, "");
    assert!(
        !text.contains("Build") && text.contains("Monitoring unavailable"),
        "{text}"
    );
}

#[test]
fn compact_card_keeps_identity_and_partial_notice_under_three_warnings() {
    let mut p = servers(&["/z"]);
    press(&mut p, KeyCode::Tab);
    p.status.control.as_mut().unwrap().pause_persisted = false;
    p.status.diagnostics.as_mut().unwrap().issues =
        vec![Issue::new("invalid_config", "Fix settings")];
    p.fail("Cannot open Main", Effect::Navigate(View::Main));
    accept(&mut p, vec![agent(0, "id", "   ")], 3);
    let text = screen(&p, 50, 10, "");
    for item in [
        "Pi · backend",
        "incomplete",
        "Cannot open Main",
        "Invalid settings",
        "Pause not saved",
    ] {
        assert!(text.contains(item), "{item}: {text}");
    }
}
