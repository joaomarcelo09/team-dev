use super::*;
use crate::routes;
use jgt_core::{
    HubClient,
    api::{Conversation, ConversationHistory, ConversationTurn, OpenConversationRequest},
};
use std::os::unix::fs::symlink;

#[tokio::test]
async fn two_terminal_processes_attach_to_the_same_transcript() {
    let hub = hub();
    let project = hub.data_dir().join("attachments");
    std::fs::create_dir(&project).unwrap();
    let workspace = project.canonicalize().unwrap();
    let first = hub.db.open_conversation(workspace.to_str().unwrap(), "owner", "terminal").unwrap();
    let second = hub.db.open_conversation(workspace.to_str().unwrap(), "owner", "terminal").unwrap();
    assert_eq!(first.id, second.id);
    let mut child = tokio::process::Command::new("/bin/sleep").arg("30").kill_on_drop(true).spawn().unwrap();
    let parent_pid = i64::from(std::process::id());
    let child_pid = i64::from(child.id().unwrap());
    hub.attach_terminal(parent_pid, "owner".into(), &first, None).unwrap();
    hub.attach_terminal(child_pid, "owner".into(), &second, None).unwrap();
    assert!(hub.has_terminal_attachment(parent_pid, "owner", &first.id));
    assert!(hub.has_terminal_attachment(child_pid, "owner", &first.id));
    child.kill().await.unwrap();
    child.wait().await.unwrap();
    assert!(hub.has_terminal_attachment(parent_pid, "owner", &first.id));
    assert!(!hub.has_terminal_attachment(child_pid, "owner", &first.id));
}

#[tokio::test]
async fn worker_relay_survives_terminal_detach_and_reattach() {
    let hub = hub();
    let project = hub.data_dir().join("relay-attachment");
    std::fs::create_dir(&project).unwrap();
    let project = project.canonicalize().unwrap();
    let owner = hub.register(&register_req("relay-owner", &project, Some("coordinator"), None)).unwrap();
    let workspace = project.to_str().unwrap();
    let terminal = hub.db.open_conversation(workspace, &owner.id, "terminal").unwrap();
    let desktop = hub.db.open_conversation(workspace, &owner.id, "desktop").unwrap();
    let turn = hub.db.terminal_send(&terminal.id, &owner.id, "start worker").unwrap();
    assert!(hub.db.claim_turn(&terminal.id, turn.id).unwrap());
    hub.db.board::<_, rusqlite::Error>(|board| {
        board.c.execute(
            "INSERT INTO worker_conversation_origins (launch_id,worker_external_id,coordinator_id,conversation_id,turn_id) VALUES ('relay-test','worker',?1,?2,?3)",
            rusqlite::params![owner.id, terminal.id, turn.id],
        )?;
        Ok(())
    }).unwrap();
    let mut process = tokio::process::Command::new("/bin/sleep").arg("30").kill_on_drop(true).spawn().unwrap();
    let pid = i64::from(process.id().unwrap());
    hub.attach_terminal(pid, owner.id.clone(), &terminal, None).unwrap();
    assert!(hub.has_terminal_attachment(pid, &owner.id, &terminal.id));
    assert!(hub.db.terminal_reply(&terminal.id, turn.id, &owner.id, "started").unwrap());
    process.kill().await.unwrap();
    process.wait().await.unwrap();
    assert!(!hub.has_terminal_attachment(pid, &owner.id, &terminal.id));
    let result = hub.relay(&owner.id, &RelayRequest { from_session: Some("worker".into()), text: "delayed worker result".into() }).unwrap();
    assert_eq!(result.body, "delayed worker result");
    let reattached = hub.db.open_conversation(workspace, &owner.id, "terminal").unwrap();
    assert_eq!(reattached.id, terminal.id);
    hub.attach_terminal(i64::from(std::process::id()), owner.id.clone(), &reattached, None).unwrap();
    assert!(hub.db.terminal_messages(&reattached.id, None, 100).unwrap().iter().any(|item| item.message.body == "delayed worker result"));
    assert!(!hub.db.desktop_messages(&owner.id, &desktop.id, None, 100).unwrap().iter().any(|item| item.message.body == "delayed worker result"));
    assert_eq!(hub.db.next_workspace_turn(workspace).unwrap().unwrap().conversation_id, terminal.id);
}

#[tokio::test]
async fn queued_work_waits_for_an_idle_native_coordinator_to_exit() {
    let hub = hub();
    let project = hub.data_dir().join("project");
    std::fs::create_dir(&project).unwrap();
    let workspace = project.to_str().unwrap();
    let mut native = tokio::process::Command::new("/bin/sleep")
        .arg("30").kill_on_drop(true).spawn().unwrap();
    let mut request = register_req("native-owner", &project, Some("coordinator"), None);
    request.pid = native.id().map(i64::from);
    let idle = hub.register(&request).unwrap();
    assert!(!crate::monitor::ready_for_scheduler(&hub, &idle).unwrap());

    let desktop = hub.db.open_conversation(workspace, &idle.id, "desktop").unwrap();
    let terminal = hub.db.open_conversation(workspace, &idle.id, "terminal").unwrap();
    let message = hub.send_from_user(&idle.id, "desktop first").unwrap();
    let first = hub.db.turn_for_legacy_message(&desktop.id, message.id).unwrap().unwrap();
    let second = hub.db.terminal_send(&terminal.id, &idle.id, "terminal second").unwrap();
    hub.set_state(&idle.id, &StateRequest { status: SessionStatus::Active, last_reply: None }).unwrap();
    assert!(!crate::monitor::ready_for_scheduler(&hub, &idle).unwrap());
    assert!(tokio::time::timeout(Duration::from_millis(50), native.wait()).await.is_err());
    hub.set_state(&idle.id, &StateRequest { status: SessionStatus::Idle, last_reply: None }).unwrap();
    assert!(!crate::monitor::ready_for_scheduler(&hub, &idle).unwrap());
    assert_eq!(hub.session(&idle.id).unwrap().status, SessionStatus::Idle);
    assert!(!tokio::time::timeout(Duration::from_secs(2), native.wait()).await.unwrap().unwrap().success());
    hub.mark_disconnected(&idle, "process exited").unwrap();
    let disconnected = hub.session(&idle.id).unwrap();
    assert!(crate::monitor::ready_for_scheduler(&hub, &disconnected).unwrap());
    let ticket = hub.prepare_reconnect(&idle.id, &ReconnectRequest { mode: ReconnectMode::Terminal }).unwrap();
    assert!(ticket.session.listen);

    let (token, _) = jgt_core::sandbox_token::issue_workspace_supervisor(
        hub.data_dir(), &project, &request.external_id, true, Harness::ClaudeCode, false,
    ).unwrap();
    let launch = jgt_core::sandbox_token::launch(hub.data_dir(), &token).unwrap();
    let mut supervisor = request.clone();
    supervisor.pid = Some(i64::from(std::process::id()));
    supervisor.token = Some(token);
    assert_eq!(hub.register(&supervisor).unwrap().id, idle.id);
    assert!(hub.register(&request).is_err());
    assert_eq!(hub.db.next_workspace_turn(workspace).unwrap().unwrap().id, first.id);
    assert!(!hub.db.claim_workspace_turn(&terminal.id, second.id, Some(&launch.id)).unwrap());
    assert!(hub.db.claim_workspace_turn(&desktop.id, first.id, Some(&launch.id)).unwrap());
    assert!(hub.db.next_workspace_turn(workspace).unwrap().is_none());
}

#[tokio::test]
async fn reconnect_rechecks_process_ownership_after_the_ticket() {
    let hub = hub();
    let project = hub.data_dir().join("project");
    std::fs::create_dir(&project).unwrap();
    let mut native = tokio::process::Command::new("/bin/sleep")
        .arg("30").kill_on_drop(true).spawn().unwrap();
    let native_pid = native.id().map(i64::from);
    let mut request = register_req("native-owner", &project, Some("coordinator"), None);
    request.pid = native_pid;
    let original = hub.register(&request).unwrap();
    native.kill().await.unwrap();
    hub.mark_disconnected(&original, "process exited").unwrap();
    let reconnect = ReconnectRequest { mode: ReconnectMode::Terminal };
    hub.prepare_reconnect(&original.id, &reconnect).unwrap();
    let (token, _) = jgt_core::sandbox_token::issue_workspace_supervisor(
        hub.data_dir(), &project, &request.external_id, true, Harness::ClaudeCode, false,
    ).unwrap();
    let mut supervisor = request.clone();
    supervisor.pid = Some(i64::from(std::process::id()));
    supervisor.token = Some(token);

    let mut replacement = tokio::process::Command::new("/bin/sleep")
        .arg("30").kill_on_drop(true).spawn().unwrap();
    request.pid = replacement.id().map(i64::from);
    let owner = hub.register(&request).unwrap();
    assert!(matches!(hub.register(&supervisor), Err(HubError::Conflict(_))));
    hub.mark_disconnected(&owner, crate::db::LEGACY_COORDINATOR_HANDOFF).unwrap();
    let disconnected = hub.session(&owner.id).unwrap();
    assert!(matches!(hub.prepare_reconnect(&owner.id, &reconnect), Err(HubError::Conflict(_))));
    assert!(matches!(hub.register(&supervisor), Err(HubError::Conflict(_))));
    assert!(hub.register(&request).is_err());
    assert!(!crate::monitor::ready_for_scheduler(&hub, &disconnected).unwrap());
    assert!(tokio::time::timeout(Duration::from_millis(50), replacement.wait()).await.is_err());

    hub.send_from_user(&owner.id, "keep queued during handoff").unwrap();
    assert!(!crate::monitor::ready_for_scheduler(&hub, &disconnected).unwrap());
    assert!(!tokio::time::timeout(Duration::from_secs(2), replacement.wait()).await.unwrap().unwrap().success());
    assert!(crate::monitor::ready_for_scheduler(&hub, &disconnected).unwrap());
    assert_eq!(hub.register(&supervisor).unwrap().id, owner.id);
}

#[test]
fn coordinator_without_a_recorded_process_cannot_be_handed_off() {
    let hub = hub();
    let project = hub.data_dir().join("project");
    std::fs::create_dir(&project).unwrap();
    let request = register_req("unknown-native", &project, Some("coordinator"), None);
    let owner = hub.register(&request).unwrap();
    hub.mark_disconnected(&owner, crate::db::LEGACY_COORDINATOR_HANDOFF).unwrap();
    hub.send_from_user(&owner.id, "keep queued").unwrap();
    let disconnected = hub.session(&owner.id).unwrap();
    assert!(!crate::monitor::ready_for_scheduler(&hub, &disconnected).unwrap());
    let reconnect = ReconnectRequest { mode: ReconnectMode::Terminal };
    assert!(matches!(hub.prepare_reconnect(&owner.id, &reconnect), Err(HubError::Conflict(_))));
    assert_eq!(hub.session(&owner.id).unwrap().queued, 1);
}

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
    let task: jgt_core::Task = operator.post("/v1/tasks", &CreateTaskRequest {
        actor: ActorRequest::User,
        workspace: project.to_string_lossy().into_owned(),
        title: "shared board".into(),
        description: String::new(),
        priority: None,
        status: None,
        parent_id: None,
        depends_on: Vec::new(),
    }).await.unwrap();
    let board_path = format!("/v1/tasks?workspace={}", jgt_core::client::encode_query(&project.to_string_lossy()));
    for client in [&operator, &parent] {
        let board: TasksResponse = client.get(&board_path).await.unwrap();
        assert!(board.tasks.iter().any(|item| item.id == task.id));
    }
    assert!(parent.get::<bool>(&format!("{session_path}/conversations/terminal-attached")).await.unwrap());
    assert!(operator.get::<bool>(&format!("{session_path}/conversations/terminal-attached")).await.is_err());
    let activity: jgt_core::api::ConversationTurns = operator.get(&format!("{session_path}/conversations/{}/activity", conversation.id)).await.unwrap();
    assert!(!serde_json::to_string(&activity).unwrap().contains("private"));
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
    let desktop_base = format!("{session_path}/conversations/{desktop_id}");
    for (path, thread) in [(&base, "terminal-thread"), (&desktop_base, "desktop-thread")] {
        let memory = jgt_core::api::ConversationMemoryRequest { harness_thread: Some(thread.into()) };
        let saved: Conversation = parent.post(&format!("{path}/memory"), &memory).await.unwrap();
        assert_eq!(saved.harness_thread.as_deref(), Some(thread));
    }
    let question: jgt_core::Question = child.post(
        &format!("{base}/turns/{}/questions", first.id),
        &jgt_core::api::QuestionRequest {
            kind: MessageKind::Permission,
            prompt: "allow private operation?".into(),
            options: vec!["allow".into(), "deny".into()],
            meta: serde_json::Value::Null,
            timeout_secs: Some(60),
        },
    ).await.unwrap();
    let activity: jgt_core::api::ConversationTurns = operator.get(&format!("{base}/activity")).await.unwrap();
    assert!(activity.turns.iter().any(|turn| turn.id == first.id && turn.status == "waiting_for_approval"));
    assert!(!serde_json::to_string(&activity).unwrap().contains("private operation"));
    assert!(parent.get::<Option<ConversationTurn>>(&format!("{session_path}/conversations/next")).await.unwrap().is_none());
    let _: () = operator.post(
        &format!("{base}/turns/{}/questions/{}/answer", first.id, question.id),
        &jgt_core::api::AnswerRequest { answer: "allow".into() },
    ).await.unwrap();
    let answered: jgt_core::Question = child.get(&format!("{base}/turns/{}/questions/{}", first.id, question.id)).await.unwrap();
    assert_eq!(answered.answer.as_deref(), Some("allow"));
    assert!(parent.get::<Option<ConversationTurn>>(&format!("{session_path}/conversations/next")).await.unwrap().is_none());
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
    for turn in if desktop.id < terminal.id { [&desktop, &terminal] } else { [&terminal, &desktop] } {
        let path = if turn.conversation_id == desktop_id { &desktop_base } else { &base };
        let claimed: ConversationTurn = parent.post(&format!("{path}/turns/{}/claim", turn.id), &()).await.unwrap();
        assert_eq!(claimed.status, "running");
        let reply = if turn.conversation_id == desktop_id { "desktop reply" } else { "terminal reply" };
        let completed: ConversationTurn = parent.post(&format!("{path}/turns/{}/reply", turn.id), &SendRequest { text: reply.into() }).await.unwrap();
        assert_eq!(completed.status, "completed");
    }
    let terminal_history: ConversationHistory = operator.get(&format!("{base}/messages")).await.unwrap();
    let desktop_history: ConversationHistory = parent.get(&format!("{desktop_base}/messages")).await.unwrap();
    assert!(terminal_history.messages.iter().any(|item| item.message.body == "terminal reply"));
    assert!(!terminal_history.messages.iter().any(|item| item.message.body == "desktop reply"));
    assert!(desktop_history.messages.iter().any(|item| item.message.body == "desktop reply"));
    assert!(!desktop_history.messages.iter().any(|item| item.message.body == "terminal reply"));
    for (path, thread) in [(&base, "terminal-thread"), (&desktop_base, "desktop-thread")] {
        let saved: Conversation = parent.get(path).await.unwrap();
        assert_eq!(saved.harness_thread.as_deref(), Some(thread));
    }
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
