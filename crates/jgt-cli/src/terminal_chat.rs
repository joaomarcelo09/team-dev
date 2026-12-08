use anyhow::{Context, Result, bail};
use jgt_core::{
    Direction, HubClient, MessageKind, QuestionStatus,
    api::{
        AnswerRequest, Conversation, ConversationHistory, ConversationMessage, ConversationTurn,
        ConversationTurns, OpenConversationRequest, SendRequest, SessionsResponse,
    },
    config::TeamType,
    paths, registry,
};
use std::{
    collections::{BTreeMap, HashMap},
    io::{self, IsTerminal, Read, Write},
    os::unix::io::AsRawFd,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::sync::mpsc;

struct Terminal(libc::termios);

impl Terminal {
    fn enter() -> Result<Self> {
        let fd = io::stdin().as_raw_fd();
        let mut original = std::mem::MaybeUninit::<libc::termios>::uninit();
        if unsafe { libc::tcgetattr(fd, original.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        let original = unsafe { original.assume_init() };
        let mut raw = original;
        raw.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG);
        raw.c_cc[libc::VMIN] = 1;
        raw.c_cc[libc::VTIME] = 0;
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(Self(original))
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        unsafe {
            libc::tcsetattr(io::stdin().as_raw_fd(), libc::TCSANOW, &self.0);
        }
        let _ = writeln!(io::stdout(), "\r\x1b[2K");
    }
}

fn require_tty(input: bool, output: bool) -> Result<()> {
    if !input || !output {
        bail!(
            "terminal chat needs an interactive TTY; run `jg-team-dev chat [folder]` in a terminal, or use `jg-team-dev send` and `jg-team-dev messages` from scripts"
        );
    }
    Ok(())
}

pub async fn run(folder: Option<PathBuf>, allow_unsandboxed: bool) -> Result<()> {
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
    println!(
        "Workspace: {} | Harness: {} | Sandbox: {}",
        clean(&workspace.display().to_string()),
        session.harness.label(),
        if mode == TeamType::Independent {
            "independent"
        } else {
            "default (unsandboxed)"
        }
    );
    println!("Enter a prompt; /answer <id> <text> answers a question; /exit detaches.");
    let _terminal = Terminal::enter()?;
    let (input_tx, mut input_rx) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        let mut input = io::stdin().lock();
        let mut byte = [0];
        loop {
            match input.read(&mut byte) {
                Ok(0) | Err(_) => {
                    let _ = input_tx.send(None);
                    break;
                }
                Ok(_) if input_tx.send(Some(byte[0])).is_err() => break,
                Ok(_) => {}
            }
        }
    });
    let (command_tx, command_rx) = mpsc::unbounded_channel();
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let network_task = tokio::spawn(network(
        client,
        workspace,
        session.id,
        conversation.id,
        allow_unsandboxed,
        command_rx,
        event_tx,
    ));
    let mut editor = Editor::default();
    draw(&editor.draft)?;
    loop {
        tokio::select! {
            input = input_rx.recv() => {
                let Some(Some(byte)) = input else { break; };
                match editor.input(byte) {
                    Edit::Detach => break,
                    Edit::Submit(text) => {
                        if detach_command(&text) { break; }
                        if !text.trim().is_empty() {
                            command_tx.send(text).map_err(|_| anyhow::anyhow!("Could not send: network task stopped"))?;
                        }
                    }
                    Edit::Changed => {}
                }
                draw(&editor.draft)?;
            }
            event = event_rx.recv() => {
                let Some(event) = event else { break; };
                match event {
                    UiEvent::Notice(text) => display(&text, &editor.draft)?,
                    UiEvent::Prompt(text) => {
                        editor.history.push(text.clone());
                        display(&format!("You: {text}"), &editor.draft)?;
                    }
                }
            }
        }
    }
    drop(command_tx);
    while let Some(event) = event_rx.recv().await {
        match event {
            UiEvent::Notice(text) => display(&text, &editor.draft)?,
            UiEvent::Prompt(text) => display(&format!("You: {text}"), &editor.draft)?,
        }
    }
    network_task.await.context("terminal network task failed")?;
    Ok(())
}

fn detach_command(text: &str) -> bool {
    text == "/exit"
}

async fn coordinator(client: &HubClient, workspace: &Path) -> Result<jgt_core::Session> {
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

fn display(text: &str, draft: &str) -> io::Result<()> {
    let mut out = io::stdout().lock();
    write!(out, "\r\x1b[2K")?;
    for line in text.lines() {
        writeln!(out, "{}\r", clean(line))?;
    }
    drop(out);
    draw(draft)
}

fn draw(draft: &str) -> io::Result<()> {
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    let width = if unsafe { libc::ioctl(io::stdout().as_raw_fd(), libc::TIOCGWINSZ, &mut size) }
        == 0
        && size.ws_col > 4
    {
        size.ws_col as usize
    } else {
        80
    };
    let visible: String = draft
        .chars()
        .rev()
        .take((width - 4) / 2)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let mut out = io::stdout().lock();
    write!(out, "\r\x1b[2K> {}", clean(&visible))?;
    out.flush()
}

#[derive(Default)]
struct Editor {
    draft: String,
    utf8: Vec<u8>,
    escape: u8,
    history: Vec<String>,
    history_pos: Option<usize>,
    saved: String,
}

enum Edit {
    Changed,
    Submit(String),
    Detach,
}
enum UiEvent {
    Notice(String),
    Prompt(String),
}

impl Editor {
    fn input(&mut self, byte: u8) -> Edit {
        if self.escape == 1 {
            self.escape = if byte == b'[' { 2 } else { 0 };
            return Edit::Changed;
        }
        if self.escape == 2 {
            self.escape = 0;
            if byte == b'A' && !self.history.is_empty() {
                let pos = self.history_pos.map_or_else(
                    || {
                        self.saved = self.draft.clone();
                        self.history.len() - 1
                    },
                    |p| p.saturating_sub(1),
                );
                self.history_pos = Some(pos);
                self.draft = self.history[pos].clone();
            } else if byte == b'B' {
                if let Some(pos) = self.history_pos {
                    if pos + 1 < self.history.len() {
                        self.history_pos = Some(pos + 1);
                        self.draft = self.history[pos + 1].clone();
                    } else {
                        self.history_pos = None;
                        self.draft = self.saved.clone();
                    }
                }
            }
            return Edit::Changed;
        }
        match byte {
            3 if self.draft.is_empty() => return Edit::Detach,
            3 => {
                self.draft.clear();
                self.utf8.clear();
            }
            4 => return Edit::Detach,
            27 => self.escape = 1,
            8 | 127 => {
                self.draft.pop();
            }
            b'\r' | b'\n' => {
                let text = std::mem::take(&mut self.draft);
                self.history_pos = None;
                return Edit::Submit(text);
            }
            32..=255 => {
                self.utf8.push(byte);
                match std::str::from_utf8(&self.utf8) {
                    Ok(value) => {
                        self.draft.push_str(value);
                        self.utf8.clear();
                    }
                    Err(error) if error.error_len().is_some() => self.utf8.clear(),
                    Err(_) => {}
                }
            }
            _ => {}
        }
        Edit::Changed
    }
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
    mut commands: mpsc::UnboundedReceiver<String>,
    events: mpsc::UnboundedSender<UiEvent>,
) {
    let mut cursor = 0;
    let mut activity = HashMap::new();
    let mut questions: BTreeMap<String, i64> = BTreeMap::new();
    let mut workers = HashMap::new();
    let mut connected = true;
    let mut interval = tokio::time::interval(Duration::from_millis(700));
    loop {
        let base = format!("/v1/sessions/{session}/conversations/{conversation}");
        tokio::select! {
            biased;
            command = commands.recv() => {
                let Some(command) = command else { break; };
                match submit(&client, &base, &command, &questions).await {
                    Ok(Some(turn)) => {
                        let _ = events.send(UiEvent::Notice(format!("Terminal turn {}: {}", turn.id, turn.status)));
                        activity.insert(turn.id, turn.status);
                    }
                    Ok(None) => { let _ = events.send(UiEvent::Notice("Answer accepted.".into())); }
                    Err(error) => { let _ = events.send(UiEvent::Notice(format!("Could not send: {error:#}. If the connection failed, check history before retrying."))); }
                }
            }
            _ = interval.tick() => {
                if !connected {
                    if let Ok(found) = coordinator(&client, &workspace).await {
                        if let Ok(attached) = attach(&client, &workspace, &found.id, allow_unsandboxed).await {
                            session = found.id;
                            conversation = attached.id;
                            connected = true;
                            let _ = events.send(UiEvent::Notice("Reconnected; catching up.".into()));
                            continue;
                        }
                    }
                    continue;
                }
                match refresh(&client, &base, &conversation, &mut cursor, &mut activity, &mut questions, &events).await {
                    Ok(()) => {
                        let _ = worker_activity(&client, &session, &mut workers, &events).await;
                    }
                    Err(_) => { connected = false; let _ = events.send(UiEvent::Notice("Connection lost; reconnecting. Your draft is preserved.".into())); }
                }
            }
        }
    }
}

async fn worker_activity(
    client: &HubClient,
    session: &str,
    workers: &mut HashMap<String, String>,
    events: &mpsc::UnboundedSender<UiEvent>,
) -> Result<()> {
    let sessions: SessionsResponse = client.get("/v1/sessions?archived=true").await?;
    for worker in sessions
        .sessions
        .into_iter()
        .filter(|s| s.parent_id.as_deref() == Some(session) && s.is_worker())
    {
        let state = worker.status.to_string();
        if workers.get(&worker.id) != Some(&state) {
            let _ = events.send(UiEvent::Notice(format!("Worker {}: {state}", worker.id)));
            workers.insert(worker.id, state);
        }
    }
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
    activity: &mut HashMap<i64, String>,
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
            let _ = events.send(UiEvent::Notice(format!("Worker: {}", message.body)));
            continue;
        }
        if let (Some(question), Some(turn)) = (&message.question, item.turn_id) {
            if question.status == QuestionStatus::Pending {
                questions.insert(question.id.clone(), turn);
                let _ = events.send(UiEvent::Notice(format!(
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
            let event = if message.direction == Direction::ToAgent {
                UiEvent::Prompt(message.body)
            } else {
                UiEvent::Notice(format!("Coordinator: {}", message.body))
            };
            let _ = events.send(event);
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
        if activity.get(&turn.id) != Some(&turn.status) {
            let source = if turn.conversation_id == conversation {
                "Terminal"
            } else {
                "Workspace"
            };
            let _ = events.send(UiEvent::Notice(format!(
                "{source} turn {}: {}",
                turn.id,
                turn.status.replace('_', " ")
            )));
            activity.insert(turn.id, turn.status);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_controls_and_draft() {
        let mut editor = Editor::default();
        for byte in "draft".bytes() {
            editor.input(byte);
        }
        assert_eq!(clean("\x1b[31mhello\x07\u{202e}"), "[31mhello");
        assert_eq!(editor.draft, "draft");
        assert!(matches!(editor.input(3), Edit::Changed));
        assert!(editor.draft.is_empty());
        assert!(matches!(editor.input(3), Edit::Detach));
        assert!(matches!(editor.input(4), Edit::Detach));
        assert!(detach_command("/exit"));
        assert!(!detach_command("/exit later"));
    }

    #[test]
    fn entry_requires_both_ttys() {
        assert!(require_tty(true, true).is_ok());
        assert!(require_tty(false, true).is_err());
        assert!(require_tty(true, false).is_err());
    }

    #[test]
    fn editing_and_history_restore_draft() {
        let mut editor = Editor::default();
        editor.history.push("first".into());
        for byte in b"draft\x1b[A\x1b[B" {
            editor.input(*byte);
        }
        assert_eq!(editor.draft, "draft");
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
    async fn worker_results_render_once_during_refresh_and_replay() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let socket = std::env::temp_dir().join(format!("jgt-relay-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&socket);
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..4 {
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
                    serde_json::json!({"turns": [{"id": 2, "conversation_id": "desktop", "status": "running", "acknowledged": false, "created_at": 1}]}).to_string()
                };
                let response = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let client = HubClient::new(socket.clone());
        let (events, mut received) = mpsc::unbounded_channel();
        let mut cursor = 0;
        let mut activity = HashMap::new();
        let mut questions = BTreeMap::new();
        for _ in 0..2 {
            refresh(&client, "/conversation", "terminal", &mut cursor, &mut activity, &mut questions, &events).await.unwrap();
        }
        let mut notices = Vec::new();
        while let Ok(event) = received.try_recv() {
            if let UiEvent::Notice(text) = event { notices.push(text); }
        }
        assert_eq!(notices.iter().filter(|text| text.as_str() == "Worker: worker result").count(), 1);
        assert!(notices.iter().any(|text| text == "Workspace turn 2: running"));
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
            if let Some(UiEvent::Notice(text)) = received.recv().await {
                if text.starts_with("Question [q1]") { break; }
            }
        }
        commands.send("first".into()).unwrap();
        commands.send("/answer q1 yes".into()).unwrap();
        commands.send("second".into()).unwrap();
        drop(commands);
        let mut notices = Vec::new();
        while let Some(event) = received.recv().await {
            if let UiEvent::Notice(text) = event { notices.push(text); }
        }
        task.await.unwrap();
        let posts = server.await.unwrap();
        assert!(posts[0].contains("\"text\":\"first\""));
        assert!(posts[1].starts_with("POST /v1/sessions/s/conversations/c/turns/7/questions/q1/answer "));
        assert!(posts[2].contains("\"text\":\"second\""));
        assert!(notices.iter().any(|text| text == "Answer accepted."));
        assert_eq!(notices.iter().filter(|text| text.starts_with("Terminal turn ")).count(), 2);
        std::fs::remove_file(socket).unwrap();
    }

    #[tokio::test]
    async fn immediate_detach_reports_failed_submission() {
        let (commands, command_rx) = mpsc::unbounded_channel();
        let (events, mut received) = mpsc::unbounded_channel();
        commands.send("/answer missing yes".into()).unwrap();
        drop(commands);
        let task = tokio::spawn(network(HubClient::new(PathBuf::from("/nonexistent")), PathBuf::from("/workspace"), "s".into(), "c".into(), false, command_rx, events));
        let mut notices = Vec::new();
        while let Some(event) = received.recv().await {
            if let UiEvent::Notice(text) = event { notices.push(text); }
        }
        task.await.unwrap();
        assert!(notices.iter().any(|text| text.contains("Could not send:") && text.contains("question is not pending")));
    }
}
