use anyhow::{Context, Result, bail};
use jgt_core::{
    Direction, HubClient, Message, MessageKind, QuestionStatus, Session,
    api::{
        AnswerRequest, Conversation, ConversationHistory, ConversationMessage, ConversationTurn,
        ConversationTurns, OpenConversationRequest, SendRequest, SessionsResponse, TasksResponse,
    },
    config::TeamType,
    paths, registry,
};
use std::{
    collections::{BTreeMap, HashMap},
    io::{self, IsTerminal},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::sync::mpsc;

fn require_tty(input: bool, output: bool) -> Result<()> {
    if !input || !output {
        bail!(
            "terminal chat needs an interactive TTY; run `jg-team-dev chat [folder]` in a terminal, or use `jg-team-dev send` and `jg-team-dev messages` from scripts"
        );
    }
    Ok(())
}

pub async fn run(folder: Option<PathBuf>, allow_unsandboxed: bool, theme: Option<crate::terminal_ui::ThemeName>) -> Result<()> {
    require_tty(io::stdin().is_terminal(), io::stdout().is_terminal())?;
    if jgt_core::sandbox_token::is_present()
        || Path::new(jgt_core::sandbox::SANDBOX_MARKER).exists()
    {
        bail!("terminal chat must run on the host, outside the team sandbox");
    }
    let folder = folder.map(Ok).unwrap_or_else(std::env::current_dir)?;
    let (workspace, mode) = registry::register_terminal_workspace(&paths::data_dir(), &folder)
        .context("resolving the workspace and its sandbox mode")?;
    if mode == TeamType::Default && !allow_unsandboxed {
        bail!(
            "this Default team runs without a sandbox; use `jg-team-dev chat --allow-unsandboxed` to attach for this invocation"
        );
    }
    let client = HubClient::new(paths::socket_path()).with_timeout(Duration::from_secs(3));
    crate::team::start_for_terminal(workspace.clone()).await?;
    let session = coordinator(&client, &workspace).await?;
    let conversation = attach(&client, &workspace, &session.id, allow_unsandboxed).await?;
    let (command_tx, command_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let network_task = tokio::spawn(network(
        client.clone(), workspace.clone(), session.id.clone(), conversation.id,
        allow_unsandboxed, command_rx, event_tx,
    ));
    let final_notice = crate::terminal_ui::run(client, workspace, session, mode, theme, command_tx, event_rx).await;
    network_task.await.context("terminal network task failed")?;
    if let Some(notice) = final_notice? {
        eprintln!("{}", clean(&notice));
    }
    Ok(())
}

pub(crate) async fn coordinator(client: &HubClient, workspace: &Path) -> Result<jgt_core::Session> {
    crate::team::existing_coordinators(client, workspace)
        .await?
        .into_iter()
        .filter(|s| s.status.accepts_messages())
        .max_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)))
        .context("the workspace Coordinator is unavailable; run `jg-team-dev start` and retry")
}

async fn attach(
    client: &HubClient,
    workspace: &Path,
    session: &str,
    allow_unsandboxed: bool,
) -> Result<Conversation> {
    Ok(client
        .post(
            &format!("/v1/sessions/{session}/terminal-attach"),
            &OpenConversationRequest {
                workspace: workspace.to_string_lossy().into_owned(),
                kind: "terminal".into(),
                allow_unsandboxed,
            },
        )
        .await?)
}

pub(crate) fn clean(text: &str) -> String {
    text.chars().filter(|c| !c.is_control() && !matches!(*c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChatActivity {
    TaskCreated,
    TaskCompleted,
    Blocked,
    Approval,
    Question,
    Error,
}

pub(crate) enum UiEvent {
    Notice(String),
    Activity(ChatActivity, String),
    Message(Message),
    Workspace {
        coordinator: Option<Session>,
        workers: Vec<Session>,
        tasks: Option<Vec<jgt_core::Task>>,
    },
    Connection(bool),
}

pub(crate) enum UiCommand {
    Coordinator(String),
    Worker(Session, String),
}

#[derive(Default)]
struct TurnActivity {
    initialized: bool,
    statuses: HashMap<i64, String>,
}

async fn history(client: &HubClient, base: &str, cursor: i64) -> Result<Vec<ConversationMessage>> {
    let mut before = None;
    let mut pages = Vec::new();
    loop {
        let query = before.map_or_else(
            || "?limit=1000".to_string(),
            |id| format!("?limit=1000&before={id}"),
        );
        let page: ConversationHistory = client.get(&format!("{base}/messages{query}")).await?;
        let count = page.messages.len();
        let oldest = page.messages.first().map(|m| m.message.id);
        pages.extend(page.messages.into_iter().filter(|m| m.message.id > cursor));
        if count < 1000 || oldest.is_none_or(|id| id <= cursor) {
            break;
        }
        before = oldest;
    }
    pages.sort_by_key(|m| m.message.id);
    pages.dedup_by_key(|m| m.message.id);
    Ok(pages)
}

async fn network(
    client: HubClient,
    workspace: PathBuf,
    mut session: String,
    mut conversation: String,
    allow_unsandboxed: bool,
    mut commands: mpsc::UnboundedReceiver<UiCommand>,
    events: mpsc::UnboundedSender<UiEvent>,
) {
    let mut cursor = 0;
    let mut activity = TurnActivity::default();
    let mut questions: BTreeMap<String, i64> = BTreeMap::new();
    let mut connected = true;
    let mut interval = tokio::time::interval(Duration::from_millis(700));
    loop {
        let base = format!("/v1/sessions/{session}/conversations/{conversation}");
        tokio::select! {
            biased;
            command = commands.recv() => {
                let Some(command) = command else { break; };
                let command = match command {
                    UiCommand::Coordinator(text) => text,
                    UiCommand::Worker(worker, text) => {
                        let result = crate::commands::queue_message(&client, &worker, &text).await;
                        let notice = match result {
                            Ok(message) => match crate::commands::wake_disconnected(&client, &worker).await {
                                Ok(_) => UiEvent::Notice(format!("Message #{} queued for {}.", message.id, worker.display_name())),
                                Err(error) => UiEvent::Activity(ChatActivity::Error, format!("Message #{} queued. Could not wake the worker: {error:#}", message.id)),
                            },
                            Err(error) => UiEvent::Activity(ChatActivity::Error, format!("Could not send: {error:#}. Check history before retrying.")),
                        };
                        let _ = events.send(notice);
                        continue;
                    }
                };
                match submit(&client, &base, &command, &questions).await {
                    Ok(Some(turn)) => {
                        activity.statuses.insert(turn.id, turn.status);
                    }
                    Ok(None) => { let _ = events.send(UiEvent::Notice("Answer accepted.".into())); }
                    Err(error) => { let _ = events.send(UiEvent::Activity(ChatActivity::Error, format!("Could not send: {error:#}. If the connection failed, check history before retrying."))); }
                }
            }
            _ = interval.tick() => {
                if !connected {
                    if let Ok(found) = coordinator(&client, &workspace).await {
                        if let Ok(attached) = attach(&client, &workspace, &found.id, allow_unsandboxed).await {
                            if conversation != attached.id {
                                cursor = 0;
                                activity = TurnActivity::default();
                                questions.clear();
                            }
                            session = found.id;
                            conversation = attached.id;
                            connected = true;
                            let _ = events.send(UiEvent::Connection(true));
                            continue;
                        }
                    }
                    continue;
                }
                match refresh(&client, &base, &conversation, &mut cursor, &mut activity, &mut questions, &events).await {
                    Ok(()) => {
                        let _ = workspace_activity(&client, &workspace, &session, &events).await;
                    }
                    Err(_) => { connected = false; let _ = events.send(UiEvent::Connection(false)); }
                }
            }
        }
    }
}

async fn workspace_activity(
    client: &HubClient,
    workspace: &Path,
    session: &str,
    events: &mpsc::UnboundedSender<UiEvent>,
) -> Result<()> {
    let tasks_path = format!("/v1/tasks?workspace={}", jgt_core::client::encode_query(&workspace.to_string_lossy()));
    let (sessions, tasks) = tokio::join!(
        client.get::<SessionsResponse>("/v1/sessions?archived=true"),
        client.get::<TasksResponse>(&tasks_path),
    );
    let sessions = sessions?.sessions;
    let coordinator = sessions.iter().find(|s| s.id == session).cloned();
    let parents: std::collections::HashSet<_> = sessions.iter()
        .filter(|s| s.is_coordinator() && s.cwd.as_deref()
            .is_some_and(|cwd| Path::new(jgt_core::team::project_folder(cwd)) == workspace))
        .map(|s| s.id.as_str()).collect();
    let mut workers: Vec<_> = sessions.iter().filter(|s| {
        s.is_worker() && s.parent_id.as_deref().is_some_and(|id| id == session || parents.contains(id))
    }).cloned().collect();
    workers.sort_by(|a, b| (b.created_at, &b.id).cmp(&(a.created_at, &a.id)));
    let _ = events.send(UiEvent::Workspace { coordinator, workers, tasks: tasks.ok().map(|r| r.tasks) });
    Ok(())
}

async fn submit(
    client: &HubClient,
    base: &str,
    text: &str,
    questions: &BTreeMap<String, i64>,
) -> Result<Option<ConversationTurn>> {
    if let Some(rest) = text.strip_prefix("/answer ") {
        let (id, answer) = rest.split_once(' ').context("use /answer <id> <text>")?;
        let turn = questions.get(id).context("question is not pending")?;
        let _: () = client
            .post(
                &format!("{base}/turns/{turn}/questions/{id}/answer"),
                &AnswerRequest {
                    answer: answer.to_owned(),
                },
            )
            .await?;
        Ok(None)
    } else {
        let turn: ConversationTurn = client
            .post(
                &format!("{base}/messages"),
                &SendRequest {
                    text: text.to_owned(),
                },
            )
            .await?;
        Ok(Some(turn))
    }
}

async fn refresh(
    client: &HubClient,
    base: &str,
    conversation: &str,
    cursor: &mut i64,
    activity: &mut TurnActivity,
    questions: &mut BTreeMap<String, i64>,
    events: &mpsc::UnboundedSender<UiEvent>,
) -> Result<()> {
    for item in history(client, base, *cursor).await? {
        *cursor = (*cursor).max(item.message.id);
        let message = item.message;
        if message.meta.get("relay_from").is_some()
            && message.direction == Direction::ToAgent
            && message.kind == MessageKind::Text
        {
            let _ = events.send(UiEvent::Message(message));
            continue;
        }
        if let (Some(question), Some(turn)) = (&message.question, item.turn_id) {
            if question.status == QuestionStatus::Pending {
                questions.insert(question.id.clone(), turn);
                let activity = if question.kind == MessageKind::Permission { ChatActivity::Approval } else { ChatActivity::Question };
                let _ = events.send(UiEvent::Activity(activity, format!(
                    "Question [{}]: {}\nOptions: {}\nAnswer with /answer {} <text>",
                    question.id,
                    question.prompt,
                    question.options.join(", "),
                    question.id
                )));
            }
        } else if matches!(
            message.kind,
            MessageKind::Text | MessageKind::Reply | MessageKind::Notify
        ) {
            let _ = events.send(UiEvent::Message(message));
        }
    }
    let pending: Vec<_> = questions
        .iter()
        .map(|(id, turn)| (id.clone(), *turn))
        .collect();
    for (id, turn) in pending {
        let question: jgt_core::Question = client
            .get(&format!("{base}/turns/{turn}/questions/{id}"))
            .await?;
        if question.status != QuestionStatus::Pending {
            questions.remove(&id);
            let _ = events.send(UiEvent::Notice(format!(
                "Question [{id}]: {}",
                question.status
            )));
        }
    }
    let turns: ConversationTurns = client.get(&format!("{base}/activity")).await?;
    for turn in turns.turns {
        let previous = activity.statuses.get(&turn.id);
        if previous == Some(&turn.status) {
            continue;
        }
        // The first snapshot includes historical outcomes alongside any turns we just submitted.
        if (activity.initialized || previous.is_some())
            && matches!(turn.status.as_str(), "failed" | "interrupted")
        {
            let source = if turn.conversation_id == conversation {
                "Terminal"
            } else {
                "Workspace"
            };
            let _ = events.send(UiEvent::Activity(ChatActivity::Error, format!(
                "{source} turn {} {}.", turn.id, turn.status
            )));
        }
        activity.statuses.insert(turn.id, turn.status);
    }
    activity.initialized = true;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_controls_are_sanitized() {
        assert_eq!(clean("\x1b[31mhello\x07\u{202e}"), "[31mhello");
    }

    #[test]
    fn entry_requires_both_ttys() {
        assert!(require_tty(true, true).is_ok());
        assert!(require_tty(false, true).is_err());
        assert!(require_tty(true, false).is_err());
    }

    #[tokio::test]
    async fn history_replays_every_page_once_after_cursor() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let socket = std::env::temp_dir().join(format!("jgt-history-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&socket);
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = vec![0; 4096];
                let len = stream.read(&mut request).await.unwrap();
                let request = String::from_utf8_lossy(&request[..len]);
                let range = if request.contains("before=101") {
                    1..102
                } else {
                    101..1101
                };
                let messages: Vec<_> = range.map(|id| serde_json::json!({
                    "turn_id": id,
                    "message": { "id": id, "session_id": "s", "direction": "to_agent", "kind": "text", "body": format!("message {id}"), "delivery": "queued", "created_at": id, "delivered_at": null, "read_at": null }
                })).collect();
                let body = serde_json::json!({"messages": messages}).to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let client = HubClient::new(socket.clone());
        let messages = history(&client, "/conversation", 40).await.unwrap();
        assert_eq!(messages.len(), 1060);
        assert_eq!(messages.first().unwrap().message.id, 41);
        assert_eq!(messages.last().unwrap().message.id, 1100);
        assert!(
            messages
                .windows(2)
                .all(|pair| pair[0].message.id + 1 == pair[1].message.id)
        );
        server.await.unwrap();
        std::fs::remove_file(socket).unwrap();
    }

    #[tokio::test]
    async fn approval_targets_the_pending_turn() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let socket = std::env::temp_dir().join(format!("jgt-answer-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&socket);
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = vec![0; 4096];
            let len = stream.read(&mut bytes).await.unwrap();
            let request = String::from_utf8_lossy(&bytes[..len]).to_string();
            stream
                .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            request
        });
        let client = HubClient::new(socket.clone());
        let questions = BTreeMap::from([("q1".to_string(), 7)]);
        assert!(
            submit(&client, "/conversation", "/answer missing yes", &questions)
                .await
                .is_err()
        );
        submit(&client, "/conversation", "/answer q1 yes", &questions)
            .await
            .unwrap();
        let request = server.await.unwrap();
        assert!(request.starts_with("POST /conversation/turns/7/questions/q1/answer "));
        assert!(request.contains("\"answer\":\"yes\""));
        std::fs::remove_file(socket).unwrap();
    }

    #[tokio::test]
    async fn refresh_reports_live_turn_failures_without_replaying_historical_outcomes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let socket = std::env::temp_dir().join(format!("jgt-relay-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&socket);
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            let mut snapshots = 0;
            for _ in 0..6 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut bytes = vec![0; 4096];
                let len = stream.read(&mut bytes).await.unwrap();
                let request = String::from_utf8_lossy(&bytes[..len]);
                let body = if request.contains("/messages?") {
                    serde_json::json!({"messages": [{"turn_id": 1, "message": {
                        "id": 1, "session_id": "s", "direction": "to_agent", "kind": "text",
                        "body": "worker result", "meta": {"relay_from": "w"}, "delivery": "queued",
                        "created_at": 1, "delivered_at": null, "read_at": null
                    }}]}).to_string()
                } else {
                    let turn = |id, conversation, status| serde_json::json!({
                        "id": id, "conversation_id": conversation, "status": status,
                        "acknowledged": false, "created_at": 1
                    });
                    let mut turns = vec![
                        turn(1, "desktop", "interrupted"),
                        turn(2, "terminal", "failed"),
                        turn(3, "terminal", "failed"),
                    ];
                    if snapshots == 0 {
                        turns.push(turn(4, "desktop", "running"));
                        turns.push(turn(5, "desktop", "queued"));
                    } else {
                        turns.push(turn(4, "desktop", "interrupted"));
                        turns.push(turn(5, "desktop", "completed"));
                        turns.push(turn(6, "terminal", "failed"));
                    }
                    snapshots += 1;
                    serde_json::json!({"turns": turns}).to_string()
                };
                let response = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let client = HubClient::new(socket.clone());
        let (events, mut received) = mpsc::unbounded_channel();
        let mut cursor = 0;
        let mut activity = TurnActivity::default();
        // This turn was submitted before the first poll and failed before it appeared there.
        activity.statuses.insert(3, "queued".into());
        let mut questions = BTreeMap::new();
        for _ in 0..3 {
            refresh(&client, "/conversation", "terminal", &mut cursor, &mut activity, &mut questions, &events).await.unwrap();
        }
        let mut notices = Vec::new();
        let mut worker_messages = 0;
        while let Ok(event) = received.try_recv() {
            match event {
                UiEvent::Notice(text) | UiEvent::Activity(_, text) => notices.push(text),
                UiEvent::Message(message) if message.body == "worker result" => worker_messages += 1,
                _ => {}
            }
        }
        assert_eq!(worker_messages, 1);
        assert_eq!(notices, [
            "Terminal turn 3 failed.",
            "Workspace turn 4 interrupted.",
            "Terminal turn 6 failed.",
        ]);
        server.await.unwrap();
        std::fs::remove_file(socket).unwrap();
    }

    #[tokio::test]
    async fn immediate_detach_drains_prompts_and_answers_in_order() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let socket = std::env::temp_dir().join(format!("jgt-detach-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&socket);
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            let question = serde_json::json!({"id":"q1", "session_id":"s", "message_id":1, "kind":"permission", "prompt":"allow?", "options":[], "answer":null, "status":"pending", "created_at":1, "answered_at":null, "expires_at":null});
            let mut posts = Vec::new();
            while posts.len() < 3 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut bytes = vec![0; 8192];
                let len = stream.read(&mut bytes).await.unwrap();
                let request = String::from_utf8_lossy(&bytes[..len]).to_string();
                let body = if request.starts_with("POST ") {
                    posts.push(request.clone());
                    if request.contains("/answer ") { String::new() } else {
                        serde_json::json!({"id": 8, "conversation_id":"c", "status":"queued", "acknowledged":false, "created_at":1}).to_string()
                    }
                } else if request.contains("/messages?") {
                    serde_json::json!({"messages":[{"turn_id":7,"message":{"id":1,"session_id":"s","direction":"from_agent","kind":"permission","body":"allow?","delivery":"delivered","created_at":1,"delivered_at":1,"read_at":null,"question":question}}]}).to_string()
                } else if request.contains("/questions/q1 ") {
                    question.to_string()
                } else if request.contains("/activity ") {
                    "{\"turns\":[]}".to_string()
                } else {
                    "{\"sessions\":[]}".to_string()
                };
                let response = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
                stream.write_all(response.as_bytes()).await.unwrap();
            }
            posts
        });
        let (commands, command_rx) = mpsc::unbounded_channel();
        let (events, mut received) = mpsc::unbounded_channel();
        let task = tokio::spawn(network(HubClient::new(socket.clone()), PathBuf::from("/workspace"), "s".into(), "c".into(), false, command_rx, events));
        loop {
            if let Some(UiEvent::Activity(ChatActivity::Approval, text)) = received.recv().await {
                if text.starts_with("Question [q1]") { break; }
            }
        }
        commands.send(UiCommand::Coordinator("first".into())).unwrap();
        commands.send(UiCommand::Coordinator("/answer q1 yes".into())).unwrap();
        commands.send(UiCommand::Coordinator("second".into())).unwrap();
        drop(commands);
        let mut notices = Vec::new();
        while let Some(event) = received.recv().await {
            if let UiEvent::Notice(text) | UiEvent::Activity(_, text) = event { notices.push(text); }
        }
        task.await.unwrap();
        let posts = server.await.unwrap();
        assert!(posts[0].contains("\"text\":\"first\""));
        assert!(posts[1].starts_with("POST /v1/sessions/s/conversations/c/turns/7/questions/q1/answer "));
        assert!(posts[2].contains("\"text\":\"second\""));
        assert_eq!(notices, ["Answer accepted."]);
        std::fs::remove_file(socket).unwrap();
    }

    #[tokio::test]
    async fn immediate_detach_reports_failed_submission() {
        let (commands, command_rx) = mpsc::unbounded_channel();
        let (events, mut received) = mpsc::unbounded_channel();
        commands.send(UiCommand::Coordinator("/answer missing yes".into())).unwrap();
        drop(commands);
        let task = tokio::spawn(network(HubClient::new(PathBuf::from("/nonexistent")), PathBuf::from("/workspace"), "s".into(), "c".into(), false, command_rx, events));
        let mut notices = Vec::new();
        while let Some(event) = received.recv().await {
            if let UiEvent::Notice(text) | UiEvent::Activity(_, text) = event { notices.push(text); }
        }
        task.await.unwrap();
        assert!(notices.iter().any(|text| text.contains("Could not send:") && text.contains("question is not pending")));
    }
}
