use super::*;
use crate::routes;
use jgt_core::{
    HubClient,
    api::{Conversation, ConversationHistory, ConversationTurn, OpenConversationRequest},
};
use std::os::unix::fs::symlink;

#[tokio::test]
async fn supervisor_orders_dual_client_input_and_fences_executor_grants() {
    for harness in [Harness::ClaudeCode, Harness::Codex] {
        for mode in [TeamType::Default, TeamType::Independent] {
            exercise_supervisor(harness, mode).await;
        }
    }
}

async fn exercise_supervisor(harness: Harness, mode: TeamType) {
    let sandboxed = mode == TeamType::Independent;
    let (hub, data) = token_test_hub("conversation-executor");
    let project = data.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let project = project.canonicalize().unwrap();
    hub.config()
        .team
        .set_team_type_in(&data, &project, mode)
        .unwrap();
    let (token, _) = jgt_core::sandbox_token::issue_workspace_supervisor(
        &data, &project, "owner", false, harness, sandboxed,
    )
    .unwrap();
    let socket = jgt_core::paths::sandbox_socket_path(&data);
    let sandbox_server = serve_hub(routes::sandbox_router(hub.clone()), &socket).await;
    let host_socket = data.join("host.sock");
    let server = serve_hub(routes::router(hub.clone()), &host_socket).await;
    let parent = HubClient::new(host_socket.clone()).with_token(Some(token.clone()));
    let mut request = register_req("owner", &project, Some("coordinator"), Some(token.clone()));
    request.harness = harness;
    request.pid = Some(i64::from(std::process::id()));
    let sandbox_parent = HubClient::new(socket.clone()).with_token(Some(token));
    assert!(
        sandbox_parent
            .post::<_, jgt_core::Session>("/v1/sessions/register", &request)
            .await
            .is_err()
    );
    let session: jgt_core::Session = parent
        .post("/v1/sessions/register", &request)
        .await
        .unwrap();
    let session_path = format!("/v1/sessions/{}", session.id);
    let mut open = OpenConversationRequest {
        workspace: project.to_string_lossy().into_owned(),
        kind: "terminal".into(),
        allow_unsandboxed: false,
    };
    let operator = HubClient::new(host_socket.clone());
    let attach = format!("{session_path}/terminal-attach");
    if !sandboxed {
        assert!(
            operator
                .post::<_, Conversation>(&attach, &open)
                .await
                .is_err()
        );
        open.allow_unsandboxed = true;
    }
    let conversation: Conversation = operator.post(&attach, &open).await.unwrap();
    assert!(
        operator
            .get::<ConversationHistory>(&format!(
                "{session_path}/conversations/desktop:{}/messages",
                session.id
            ))
            .await
            .is_err()
    );
    let base = format!("{session_path}/conversations/{}", conversation.id);
    let first: ConversationTurn = operator
        .post(
            &format!("{base}/messages"),
            &SendRequest {
                text: "first".into(),
            },
        )
        .await
        .unwrap();
    let _: ConversationTurn = parent
        .post(&format!("{base}/turns/{}/claim", first.id), &())
        .await
        .unwrap();
    let grant: serde_json::Value = parent
        .post(&format!("{base}/turns/{}/executor", first.id), &())
        .await
        .unwrap();
    let token = grant["token"].as_str().unwrap().to_string();
    let (executor_socket, wrong_socket) = if sandboxed {
        (socket, host_socket)
    } else {
        (host_socket, socket)
    };
    let child = HubClient::new(executor_socket).with_token(Some(token.clone()));
    let wrong_client = HubClient::new(wrong_socket).with_token(Some(token));
    assert!(
        wrong_client
            .get::<ConversationHistory>(&format!("{base}/messages"))
            .await
            .is_err()
    );
    assert!(child.post::<_, Conversation>(&attach, &open).await.is_err());
    assert!(
        operator
            .post::<_, serde_json::Value>(&format!("{base}/turns/{}/executor", first.id), &())
            .await
            .is_err()
    );
    let _: ConversationTurn = child
        .post(&format!("{base}/turns/{}/ack", first.id), &())
        .await
        .unwrap();
    assert!(
        child
            .post::<_, ConversationTurn>(&format!("{base}/turns/{}/ack", first.id + 1), &())
            .await
            .is_err()
    );
    assert!(
        child
            .post::<_, jgt_core::Session>("/v1/sessions/register", &request)
            .await
            .is_err()
    );
    assert!(
        child
            .post::<_, serde_json::Value>(&format!("{base}/turns/{}/executor", first.id), &())
            .await
            .is_err()
    );
    assert!(
        parent
            .get::<Option<ConversationTurn>>(&format!("{session_path}/conversations/next"))
            .await
            .unwrap()
            .is_none()
    );
    let native = format!("{session_path}/native-submit");
    let terminal = format!("{base}/messages");
    let desktop_input = SendRequest {
        text: "desktop".into(),
    };
    let terminal_input = SendRequest {
        text: "later".into(),
    };
    let (desktop, terminal) = tokio::join!(
        parent.post::<_, jgt_core::Message>(&native, &desktop_input),
        operator.post::<_, ConversationTurn>(&terminal, &terminal_input),
    );
    let desktop = desktop.unwrap();
    let terminal = terminal.unwrap();
    let desktop_id = format!("desktop:{}", session.id);
    let desktop = hub
        .db
        .turn_for_legacy_message(&desktop_id, desktop.id)
        .unwrap()
        .unwrap();
    assert!(first.id < desktop.id && first.id < terminal.id);
    let _: () = parent
        .post(&format!("{session_path}/conversations/reconcile"), &())
        .await
        .unwrap();
    assert!(
        child
            .post::<_, ConversationTurn>(&format!("{base}/turns/{}/ack", first.id), &())
            .await
            .is_err()
    );
    let next: Option<ConversationTurn> = parent
        .get(&format!("{session_path}/conversations/next"))
        .await
        .unwrap();
    let next = next.unwrap();
    assert_eq!(next.id, desktop.id.min(terminal.id));
    assert!(
        hub.db
            .conversation_turn(&conversation.id, first.id)
            .unwrap()
            .is_some_and(|turn| turn.status == "interrupted")
    );
    assert_eq!(
        hub.db
            .current_coordinator(project.to_str().unwrap())
            .unwrap()
            .unwrap()
            .id,
        session.id
    );
    server.abort();
    sandbox_server.abort();
    let _ = std::fs::remove_dir_all(data);
}

#[tokio::test]
async fn terminal_aliases_share_history_and_foreign_launches_are_denied() {
    let (hub, data) = token_test_hub("conversation-routing");
    let project = data.join("project");
    let other = data.join("other");
    std::fs::create_dir_all(project.join("nested")).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    let project = project.canonicalize().unwrap();
    let other = other.canonicalize().unwrap();
    let alias = data.join("alias");
    symlink(project.join("nested"), &alias).unwrap();
    for path in [&project, &other] {
        hub.config().team.set_team_type_in(&data, path, TeamType::Independent).unwrap();
    }
    let token = coordinator_token(&data, &project);
    let other_token = coordinator_token(&data, &other);
    let socket = jgt_core::paths::sandbox_socket_path(&data);
    let sandbox_server = serve_hub(routes::sandbox_router(hub.clone()), &socket).await;
    let sandbox_client = HubClient::new(socket.clone()).with_token(Some(token.clone()));
    let sandbox_foreign = HubClient::new(socket).with_token(Some(other_token.clone()));
    let session: jgt_core::Session = sandbox_client.post("/v1/sessions/register", &register_req("conversation-owner", &project, Some("coordinator"), Some(token.clone()))).await.unwrap();
    let outsider: jgt_core::Session = sandbox_foreign.post("/v1/sessions/register", &register_req("conversation-foreign", &other, Some("coordinator"), Some(other_token.clone()))).await.unwrap();
    let socket = data.join("host.sock");
    let server = serve_hub(routes::router(hub.clone()), &socket).await;
    let client = HubClient::new(socket.clone()).with_token(Some(token));
    let foreign = HubClient::new(socket.clone()).with_token(Some(other_token));
    let open_path = format!("/v1/sessions/{}/conversations", session.id);
    let open = |path: &std::path::Path| OpenConversationRequest { workspace: path.to_string_lossy().into_owned(), kind: "terminal".into(), allow_unsandboxed: false };
    let conversation: Conversation = client.post(&open_path, &open(&project)).await.unwrap();
    let from_alias: Conversation = client.post(&open_path, &open(&alias)).await.unwrap();
    assert_eq!(conversation.id, from_alias.id);
    assert!(client.post::<_, Conversation>(&open_path, &open(&other)).await.is_err());
    let base = format!("/v1/sessions/{}/conversations/{}", session.id, conversation.id);
    let turn: ConversationTurn = client.post(&format!("{base}/messages"), &SendRequest { text: "terminal only".into() }).await.unwrap();
    assert!(foreign.get::<ConversationHistory>(&format!("{base}/messages")).await.is_err());
    let foreign_base = format!("/v1/sessions/{}/conversations/{}", outsider.id, conversation.id);
    assert!(foreign.get::<ConversationHistory>(&format!("{foreign_base}/messages")).await.is_err());
    assert!(foreign.post::<_, ConversationTurn>(&format!("{foreign_base}/turns/{}/claim", turn.id), &serde_json::json!({})).await.is_err());
    let anonymous = HubClient::new(socket.clone());
    for client in [&anonymous, &foreign] {
        assert!(matches!(client.post::<_, Conversation>(&open_path, &open(&project)).await, Err(jgt_core::client::ClientError::Status { status, .. }) if status == axum::http::StatusCode::FORBIDDEN));
        for path in [format!("{base}/messages"), format!("{base}/turns")] {
            assert!(matches!(client.get::<serde_json::Value>(&path).await, Err(jgt_core::client::ClientError::Status { status, .. }) if status == axum::http::StatusCode::FORBIDDEN));
        }
        for path in [
            format!("{base}/messages"), format!("{base}/memory"),
            format!("{base}/turns/{}/claim", turn.id), format!("{base}/turns/{}/ack", turn.id),
            format!("{base}/turns/{}/reply", turn.id), format!("{base}/turns/{}/fail", turn.id),
            format!("{base}/turns/{}/read", turn.id), format!("{base}/turns/{}/questions", turn.id),
            format!("{base}/turns/{}/questions/q/answer", turn.id),
        ] {
            assert!(matches!(client.post::<_, serde_json::Value>(&path, &serde_json::json!({})).await, Err(jgt_core::client::ClientError::Status { status, .. }) if status == axum::http::StatusCode::FORBIDDEN));
        }
    }
    let invalid = HubClient::new(socket).with_token(Some("invalid-token".into()));
    assert!(invalid.get::<ConversationHistory>(&format!("{base}/messages")).await.is_err());
    assert_eq!(hub.db.current_coordinator(project.to_str().unwrap()).unwrap().unwrap().id, session.id);
    assert!(hub.messages(&session.id, None, 100).unwrap().iter().all(|message| message.body != "terminal only"));
    server.abort();
    sandbox_server.abort();
    let _ = std::fs::remove_dir_all(data);
}
