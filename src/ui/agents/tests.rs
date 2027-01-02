use super::*;
use crate::{fixtures, peer, runtime::ipc::ServerRow};
use crate::{runtime::ipc::Operation, ui::Popup};
use crossterm::event::KeyCode;
use interprocess::local_socket::tokio::prelude::*;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

#[tokio::test]
async fn location_lookup_is_once_per_visited_server_and_isolated_from_navigation() {
    let dir = fixtures::tempdir();
    let endpoints =
        ["a.sock", "z.sock"].map(|name| dir.path().join(name).to_string_lossy().into_owned());
    let listeners = endpoints.each_ref().map(|e| peer::listen(e));
    let mut popup = Popup {
        view: crate::ui::View::Diagnostics,
        ..Default::default()
    };
    popup.diagnostic.agents.caller = Some(endpoints[1].clone());
    let mut details = Details {
        supports_agents: true,
        prevention_age_ms: None,
        config: Default::default(),
        config_path: String::new(),
        servers: endpoints
            .iter()
            .map(|e| ServerRow {
                endpoint: e.clone(),
                socket_id: Some(SocketId::read(e).unwrap()),
                version: None,
                current: true,
                age_ms: Some(0),
            })
            .collect(),
        agents: Some(
            (0..2)
                .map(|server| AgentRow {
                    server,
                    terminal_id: "shared".into(),
                    session: format!("server-{server}"),
                    labels: crate::model::AgentLabels {
                        workspace_id: "w".into(),
                        tab_id: "t".into(),
                        ..Default::default()
                    },
                })
                .collect(),
        ),
    };
    popup.diagnostic_key(KeyCode::Right);
    popup.diagnostic.agents.update(&mut details);
    assert_eq!(details.agents.as_ref().unwrap()[0].server, 1);
    popup.details = Some(details.clone());
    assert!(matches!(popup.read_operation(), Operation::GetAgents));
    let accept = async |server: usize| {
        let mut stream = tokio::time::timeout(Duration::from_secs(3), listeners[server].accept())
            .await
            .unwrap()
            .unwrap();
        let q: serde_json::Value = peer::read(&mut stream).await.unwrap();
        assert_eq!(q["method"], "session.snapshot");
        (stream, q["id"].clone())
    };
    let label = |p: &Popup| {
        p.diagnostic
            .agents
            .location(&p.agent_rows()[p.diagnostic.agents.index()])
            .0
    };
    popup.poll_locations();
    let (mut first, id) = accept(1).await;
    assert_eq!(label(&popup), "Loading…");
    popup.diagnostic_key(KeyCode::Down);
    popup.poll_locations();
    let (second, _) = accept(0).await;
    drop(second);
    let response = serde_json::json!({"id":id,"result":{"type":"session_snapshot","snapshot":{"workspaces":[{"workspace_id":"w","label":"Project".repeat(25),"number":1}],"tabs":[{"workspace_id":"w","tab_id":"t","number":3,"label":"Build"}]}}});
    first
        .write_all(format!("{response}\n").as_bytes())
        .await
        .unwrap();
    let settle = async |popup: &mut Popup| {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                popup.poll_locations();
                if label(popup) != "Loading…" {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    };
    settle(&mut popup).await;
    assert_eq!(label(&popup), "Unavailable");
    popup.diagnostic_key(KeyCode::Up);
    settle(&mut popup).await;
    assert_eq!(label(&popup), "Project".repeat(25));
    popup.status.available = true;
    popup.status.observation.complete = true;
    for (w, h) in [(50, 10), (74, 20)] {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
        let frame = terminal
            .draw(|f| crate::ui::draw(f, &popup, (ratatui::style::Color::Reset, "")))
            .unwrap();
        let text = frame
            .buffer
            .content
            .iter()
            .map(|c| c.symbol())
            .collect::<String>();
        if w == 50 {
            assert!(
                text.contains("server-1 · Project") && text.contains("… · Build"),
                "{text}"
            );
        } else {
            let fields = text.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(
                fields.contains("Workspace Project") && fields.contains("Tab Build"),
                "{text}"
            );
        }
    }
    for key in [KeyCode::Down, KeyCode::Up, KeyCode::Down, KeyCode::Up] {
        popup.diagnostic_key(key);
        popup.poll_locations();
        assert_ne!(label(&popup), "Loading…");
    }
    assert_eq!(popup.diagnostic.agents.lookups.len(), 2);
    popup.diagnostic_key(KeyCode::Left);
    assert!(popup.diagnostic.agents.lookups.is_empty());
    assert!(matches!(
        popup.read_operation(),
        Operation::GetStatus { details: true }
    ));
    popup.diagnostic_key(KeyCode::Tab);
    assert!(popup.diagnostic_choices().is_empty());
    popup.diagnostic.agents.update(&mut details);
    popup.details = Some(details);
    popup.poll_locations();
    let _next = accept(1).await;
    assert_eq!(label(&popup), "Loading…");
    popup.details.as_mut().unwrap().supports_agents = false;
    assert!(matches!(
        popup.read_operation(),
        Operation::GetStatus { details: true }
    ));
}
