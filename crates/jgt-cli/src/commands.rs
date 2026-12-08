//! Terminal helpers: status, sessions, messages, send, reconnect, open, agent.

use anyhow::{Context, Result, bail};
use chrono::{Local, TimeZone};
use jgt_core::{
    Direction, Harness, HubClient, Message, MessageKind, QuestionStatus, ReconnectMode, Session,
    SessionStatus,
    api::*,
    config::{Config, Git, GitAuthor, TeamType},
    launch, procs,
    sandbox::{self as core_sandbox, SandboxSpec},
};
use std::{
    ffi::OsString,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

pub fn sandbox(project: Option<PathBuf>, command: Vec<OsString>) -> Result<()> {
    let project = crate::agents::resolve_folder(project)?;
    if !project.is_dir() {
        bail!("{} is not a folder", project.display());
    }

    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_absolute() && home != Path::new("/"))
        .unwrap_or_else(|| PathBuf::from("/home/sandbox"));
    // Validate before check(), which starts bwrap.
    let project = core_sandbox::validate_project(&project, &home).map_err(anyhow::Error::msg)?;
    let mut allowed_env = vec![(OsString::from("PATH"), OsString::from("/usr/bin:/bin"))];
    for name in ["LANG", "TERM"] {
        if let Some(value) = std::env::var_os(name) {
            allowed_env.push((OsString::from(name), value));
        }
    }

    let spec = SandboxSpec {
        project,
        home,
        command,
        allowed_env,
        ..SandboxSpec::default()
    };
    core_sandbox::validate_mounts(&spec).map_err(anyhow::Error::msg)?;
    core_sandbox::check().map_err(anyhow::Error::msg)?;
    let mut bwrap = Command::new("bwrap");
    bwrap.args(core_sandbox::build_args(&spec));
    Err(bwrap.exec()).context("executing bwrap")
}

fn client() -> HubClient {
    HubClient::default()
}

fn time(ms: i64) -> String {
    Local.timestamp_millis_opt(ms).single().map(|t| t.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default()
}

/// Finds a session by id, id prefix, external id prefix or title.
pub(crate) async fn find(query: &str) -> Result<Session> {
    let all: SessionsResponse = client().get("/v1/sessions?archived=true").await?;
    let q = query.to_lowercase();
    let mut matches: Vec<Session> = all
        .sessions
        .iter()
        .filter(|s| s.id.to_lowercase() == q || s.external_id.to_lowercase() == q)
        .cloned()
        .collect();
    if matches.is_empty() {
        matches = all
            .sessions
            .into_iter()
            .filter(|s| {
                s.id.to_lowercase().starts_with(&q)
                    || s.external_id.to_lowercase().starts_with(&q)
                    || s.display_name().to_lowercase().contains(&q)
            })
            .collect();
    }
    match matches.len() {
        0 => bail!("no session matches `{query}`"),
        1 => Ok(matches.remove(0)),
        n => bail!(
            "{n} sessions match `{query}`: {}",
            matches.iter().map(|s| format!("{} ({})", s.display_name(), &s.id[..10])).collect::<Vec<_>>().join(", ")
        ),
    }
}

pub async fn status(json: bool) -> Result<()> {
    match client().get::<HealthResponse>("/v1/health").await {
        Ok(h) => {
            if json {
                println!("{}", serde_json::to_string(&h)?);
                return Ok(());
            }
            println!("hub        running (v{}) on {}", h.version, client().socket().display());
            println!("database   {}", h.db_path);
            println!("sessions   {} ({} connected)", h.sessions, h.connected);
            println!("app        {}", if h.ui_connected { "open" } else { "closed" });
        }
        Err(e) => {
            if json {
                println!("{}", serde_json::json!({"ok": false, "error": e.to_string()}));
                return Ok(());
            }
            println!("hub        NOT running — {e}");
            println!("           start it with: systemctl --user enable --now jg-team-dev-hub");
        }
    }
    Ok(())
}

pub async fn sessions(all: bool) -> Result<()> {
    let r: SessionsResponse = client().get(&format!("/v1/sessions?archived={all}")).await?;
    if r.sessions.is_empty() {
        println!("No sessions yet. Start a team session from the app.");
        return Ok(());
    }
    println!("{:<26} {:<12} {:<13} {:>6} {:>6}  NAME", "ID", "HARNESS", "STATUS", "UNREAD", "QUEUED");
    for s in r.sessions {
        println!(
            "{:<26} {:<12} {:<13} {:>6} {:>6}  {}",
            s.id,
            s.harness.as_str(),
            s.status.as_str(),
            s.unread,
            s.queued,
            s.display_name()
        );
    }
    Ok(())
}

pub async fn messages(query: &str, count: i64) -> Result<()> {
    let session = find(query).await?;
    let r: MessagesResponse = client().get(&format!("/v1/sessions/{}/messages?limit={count}", session.id)).await?;
    println!("── {} · {} · {}", session.display_name(), session.harness.label(), session.status);
    for m in r.messages {
        print_message(&m);
    }
    Ok(())
}

fn print_message(m: &Message) {
    let who = match (m.direction, m.kind) {
        (Direction::System, _) => "·".to_string(),
        (Direction::ToAgent, _) => format!("you [{}]", m.delivery),
        (Direction::FromAgent, MessageKind::Reply) => "agent (reply)".into(),
        (Direction::FromAgent, k) if k != MessageKind::Text => format!("agent ({k})"),
        _ => "agent".into(),
    };
    println!("{} {who}: {}", time(m.created_at), m.body.trim());
    if let Some(q) = &m.question {
        match q.status {
            QuestionStatus::Answered => println!("    → answered: {}", q.answer.as_deref().unwrap_or("")),
            QuestionStatus::Expired => println!("    → expired"),
            QuestionStatus::Pending => println!("    → waiting for an answer: {}", q.options.join(" / ")),
        }
    }
}

pub async fn send(query: &str, text: &str) -> Result<()> {
    let session = find(query).await?;
    let m = queue_message(&client(), &session, text).await?;
    let note = match session.status {
        SessionStatus::Disconnected if session.role.is_some() => "",
        SessionStatus::Disconnected => " — the session is disconnected; `jg-team-dev reconnect` delivers it",
        SessionStatus::Idle if session.harness == Harness::ClaudeCode => " — delivered on the session's next turn",
        _ => "",
    };
    println!("queued message #{}{note}", m.id);
    if let Some(output) = wake_disconnected(&client(), &session).await? {
        let who = if session.is_coordinator() { "the Coordinator" } else { "the worker" };
        println!("waking {who}: {output}");
    }
    Ok(())
}

pub(crate) async fn queue_message(client: &HubClient, session: &Session, text: &str) -> Result<Message> {
    Ok(client.post(&format!("/v1/sessions/{}/send", session.id), &SendRequest { text: text.into() }).await?)
}

pub(crate) async fn wake_disconnected(client: &HubClient, session: &Session) -> Result<Option<String>> {
    if session.role.is_some() && session.status == SessionStatus::Disconnected {
        return launch::reconnect(client, session, ReconnectMode::Background).await
            .map(Some).map_err(anyhow::Error::msg);
    }
    Ok(None)
}

pub async fn reconnect(query: &str, terminal: bool) -> Result<()> {
    let session = find(query).await?;
    let mode = if terminal { ReconnectMode::Terminal } else { ReconnectMode::Background };
    let output = launch::reconnect(&client(), &session, mode).await.map_err(anyhow::Error::msg)?;
    println!("started: {output}");
    Ok(())
}

pub async fn open(query: Option<&str>) -> Result<()> {
    let session_id = match query {
        Some(q) => Some(find(q).await?.id),
        None => None,
    };
    let health: HealthResponse = client().get("/v1/health").await?;
    if health.ui_connected || session_id.is_some() {
        let _: serde_json::Value =
            client().post("/v1/ui/focus", &serde_json::json!({ "session_id": session_id })).await?;
    } else {
        std::process::Command::new("jg-team-dev-desktop").spawn().context("starting jg-team-dev-desktop")?;
    }
    Ok(())
}

// ── agent side, for your own scripts ────────────────────────────────────────

#[derive(clap::Subcommand)]
pub enum AgentCommand {
    /// Create (or reopen) a chat box; prints its session id. It disconnects when the
    /// calling process exits.
    Register {
        /// A stable name for this agent, e.g. "backup-script".
        name: String,
        /// Process to watch instead of the caller.
        #[arg(long)]
        pid: Option<i64>,
    },
    /// Send a message.
    Say { session: String, text: Vec<String> },
    /// Send a notification.
    Notify {
        session: String,
        title: String,
        body: Option<String>,
        #[arg(long, default_value = "info")]
        level: String,
    },
    /// Ask a question and print the answer (exit code 2 when unanswered).
    Ask {
        session: String,
        question: String,
        #[arg(long = "option")]
        options: Vec<String>,
        #[arg(long, default_value_t = 900)]
        timeout: u64,
    },
    /// Wait for the user's next message and print it (exit code 2 on timeout).
    Wait {
        session: String,
        #[arg(long, default_value_t = 300)]
        timeout: u64,
    },
    /// Mark the session disconnected (or ended with --gone).
    End {
        session: String,
        #[arg(long)]
        gone: bool,
    },
}

pub async fn agent(cmd: AgentCommand) -> Result<()> {
    let c = client();
    match cmd {
        AgentCommand::Register { name, pid } => {
            let pid = pid.or_else(|| Some(std::os::unix::process::parent_id() as i64));
            let session: Session = c
                .post(
                    "/v1/sessions/register",
                    &RegisterRequest {
                        harness: Harness::Custom,
                        external_id: name.clone(),
                        cwd: std::env::current_dir().ok().map(|p| p.display().to_string()),
                        title: Some(name),
                        pid: pid.filter(|p| procs::is_alive(*p, None)),
                        transcript_path: None,
                        source: None,
                        role: None,
                        parent: None,
                        token: jgt_core::sandbox_token::from_env(),
                    },
                )
                .await?;
            println!("{}", session.id);
        }
        AgentCommand::Say { session, text } => {
            let _: Message = c
                .post(
                    &format!("/v1/sessions/{session}/messages"),
                    &AgentMessageRequest {
                        kind: MessageKind::Text,
                        body: text.join(" "),
                        meta: serde_json::Value::Null,
                    },
                )
                .await?;
        }
        AgentCommand::Notify { session, title, body, level } => {
            let text = match body {
                Some(b) => format!("**{title}**\n\n{b}"),
                None => format!("**{title}**"),
            };
            let _: Message = c
                .post(
                    &format!("/v1/sessions/{session}/messages"),
                    &AgentMessageRequest {
                        kind: MessageKind::Notify,
                        body: text,
                        meta: serde_json::json!({ "title": title, "level": level }),
                    },
                )
                .await?;
        }
        AgentCommand::Ask { session, question, options, timeout } => {
            let q: jgt_core::Question = c
                .post(
                    &format!("/v1/sessions/{session}/questions"),
                    &QuestionRequest {
                        kind: MessageKind::Question,
                        prompt: question,
                        options,
                        meta: serde_json::Value::Null,
                        timeout_secs: Some(timeout),
                    },
                )
                .await?;
            let q: jgt_core::Question = c
                .get_long(&format!("/v1/questions/{}/wait?timeout={}", q.id, timeout + 1), Duration::from_secs(timeout + 30))
                .await?;
            match q.answer {
                Some(a) if q.status == QuestionStatus::Answered => println!("{a}"),
                _ => std::process::exit(2),
            }
        }
        AgentCommand::Wait { session, timeout } => {
            let r: MessagesResponse = c
                .get_long(&format!("/v1/sessions/{session}/wait?timeout={timeout}"), Duration::from_secs(timeout + 30))
                .await?;
            if r.messages.is_empty() {
                std::process::exit(2);
            }
            for m in r.messages {
                println!("{}", m.body);
            }
        }
        AgentCommand::End { session, gone } => {
            let _: Session = c
                .post(&format!("/v1/sessions/{session}/end"), &EndRequest { reason: "ended by agent".into(), gone })
                .await?;
        }
    }
    Ok(())
}

pub async fn git_policy() -> Result<()> {
    let policy = current_git_policy(None).await?;
    let (git, team_type, author) = (policy.git, policy.team_type, policy.author);
    println!("{}", git_policy_text(&git, team_type));
    if team_type == TeamType::Independent {
        println!("{}", independent_author_text(&author));
    }
    Ok(())
}

pub(crate) async fn current_git_policy(project: Option<&std::path::Path>) -> Result<SandboxGitPolicyResponse> {
    let (git, team_type, author) = if in_team_sandbox() {
        let token = jgt_core::sandbox_token::from_env()
            .ok_or_else(|| anyhow::anyhow!("sandbox git policy authentication failed; check the sandbox token"))?;
        let policy = sandbox_git_policy(PathBuf::from(core_sandbox::SANDBOX_HUB_SOCKET), token).await?;
        (policy.git, policy.team_type, policy.author)
    } else {
        let config = Config::try_load_from(&jgt_core::paths::config_path())
            .context("host settings are missing or invalid; refusing to authorize git steps")?;
        let folder = project.map(std::path::Path::to_path_buf).unwrap_or(std::env::current_dir().context("reading the current folder")?);
        let team_type = config.team.try_team_type_in(&jgt_core::paths::data_dir(), &folder)
            .context("host team registry is unavailable; refusing to authorize git steps")?;
        (config.git.for_team(team_type), team_type, config.independent_git_author)
    };
    Ok(SandboxGitPolicyResponse { git, team_type, author })
}

fn independent_author_text(author: &GitAuthor) -> String {
    if !author.is_valid() {
        return "Independent Git author missing or invalid: set name and email under [independent_git_author] in ~/.config/jg-team-dev/config.toml before committing.".into();
    }
    format!("Independent Git author (JSON): {}", serde_json::to_string(author).expect("author serialization"))
}

async fn sandbox_git_policy(socket: PathBuf, token: String) -> Result<SandboxGitPolicyResponse> {
    let policy = HubClient::new(socket)
        .with_token(Some(token))
        .get("/v1/sandbox/git-policy")
        .await
        .map_err(|error| match error {
            jgt_core::ClientError::Status { status, .. } if matches!(status.as_u16(), 401 | 403) => {
                anyhow::anyhow!("sandbox git policy authentication failed; check the sandbox token")
            }
            jgt_core::ClientError::Unavailable(_) => {
                anyhow::anyhow!("could not contact the sandbox hub for git policy")
            }
            _ => anyhow::anyhow!("could not get sandbox git policy from the hub"),
        })?;
    Ok(policy)
}

fn in_team_sandbox() -> bool {
    // Inspecting the reserved mount also identifies children that cleared their environment.
    sandbox_marker_present(Path::new(core_sandbox::SANDBOX_MARKER))
        || std::env::var_os(jgt_core::sandbox_token::ENV).is_some()
        || std::env::var_os(core_sandbox::FORCED_PROJECT_ENV).is_some()
        || std::env::var_os("JGT_SOCKET").is_some_and(|socket| {
            Path::new(&socket) == Path::new(core_sandbox::SANDBOX_HUB_SOCKET)
        })
}

fn sandbox_marker_present(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    }
}

/// Formats the effective git settings and explains the independent team's override.
pub fn git_policy_text(git: &Git, team_type: TeamType) -> String {
    let text = git.policy_text();
    match team_type {
        TeamType::Independent => {
            format!("{text}\nAll git steps are ON because this team is independent (sandbox), whatever [git] says.")
        }
        TeamType::Default => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        os::unix::net::UnixListener,
        sync::atomic::{AtomicU64, Ordering},
        thread,
    };

    #[test]
    fn independent_author_policy_reports_configured_and_missing_identity() {
        let missing = independent_author_text(&GitAuthor::default());
        assert!(missing.contains("[independent_git_author]"));
        let author = GitAuthor { name: "Ada Example".into(), email: "ada@example.com".into() };
        let output = independent_author_text(&author);
        let json = output.strip_prefix("Independent Git author (JSON): ").unwrap();
        assert_eq!(serde_json::from_str::<GitAuthor>(json).unwrap(), author);
    }

    #[test]
    fn sandbox_marker_detection_fails_closed_on_invalid_paths() {
        let root = std::env::temp_dir().join(format!("jgt-marker-test-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let marker = root.join("marker");
        assert!(!sandbox_marker_present(&marker));
        std::fs::write(&marker, "").unwrap();
        assert!(sandbox_marker_present(&marker));
        assert!(sandbox_marker_present(&marker.join("child")));
        std::fs::remove_file(&marker).unwrap();
        std::os::unix::fs::symlink("missing", &marker).unwrap();
        assert!(sandbox_marker_present(&marker));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn git_policy_text_with_non_default_config() {
        let git = Git {
            auto_commit: true,
            branch_pattern: "feat/{key}-{slug}".into(),
            auto_push: true,
            auto_open_pr: false,
            auto_merge_pr: true,
        };
        let text = git_policy_text(&git, TeamType::Default);
        assert_eq!(
            text,
            "auto-commit: ON (commit on the task's own branch without asking)\n\
             branch pattern: feat/{key}-{slug}\n\
             auto-push: ON (push the task branch without asking)\n\
             auto-open-PR: OFF (ask first)\n\
             auto-merge-PR: ON (merge the pull request once its checks pass without asking)\n\
             Always: reviewer approval (card past Review) before any commit, push or pull request, unless the Coordinator skipped the review for a simple task (card log says \"review skipped: <reason>\").\n\
             Never: commit, merge or push on main; force-push."
        );
        // The default: everything OFF, the default branch name.
        let text = git_policy_text(&Git::default(), TeamType::Default);
        assert!(text.starts_with("auto-commit: OFF (ask first)\nbranch pattern: jgt/{key}\n"), "{text}");
        assert!(!text.contains("main branch:"), "{text}");
        assert!(!text.contains("independent"), "{text}");
    }

    #[test]
    fn git_policy_text_independent_team_turns_every_step_on() {
        let git = Git { branch_pattern: "feat/{key}".into(), ..Git::default() };
        let text = git_policy_text(&git.for_team(TeamType::Independent), TeamType::Independent);
        assert_eq!(
            text,
            "auto-commit: ON (commit on the task's own branch without asking)\n\
             branch pattern: feat/{key}\n\
             auto-push: ON (push the task branch without asking)\n\
             auto-open-PR: ON (open the pull request without asking)\n\
             auto-merge-PR: ON (merge the pull request once its checks pass without asking)\n\
             Always: reviewer approval (card past Review) before any commit, push or pull request, unless the Coordinator skipped the review for a simple task (card log says \"review skipped: <reason>\").\n\
             Never: commit, merge or push on main; force-push.\n\
             All git steps are ON because this team is independent (sandbox), whatever [git] says."
        );
    }

    #[tokio::test]
    async fn sandbox_git_policy_accepts_the_scoped_hub_response() {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "jgt-policy-client-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&root).unwrap();
        let socket = root.join("hub.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let response = serde_json::to_string(&SandboxGitPolicyResponse {
            team_type: TeamType::Independent,
            author: GitAuthor { name: "Ada Example".into(), email: "ada@example.com".into() },
            git: Git {
                auto_commit: true,
                branch_pattern: "scoped/{key}".into(),
                auto_push: true,
                auto_open_pr: true,
                auto_merge_pr: true,
            },
        })
        .unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut chunk = [0; 1024];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let count = stream.read(&mut chunk).unwrap();
                assert!(count > 0);
                request.extend_from_slice(&chunk[..count]);
            }
            let request = String::from_utf8(request).unwrap();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                response.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
            request
        });

        let policy = sandbox_git_policy(socket, "fixture-sandbox-token".into())
            .await
            .unwrap();
        assert_eq!(policy.team_type, TeamType::Independent);
        assert_eq!(policy.git.branch_pattern, "scoped/{key}");
        assert_eq!(policy.author.name, "Ada Example");
        assert_eq!(policy.author.email, "ada@example.com");
        let request = server.join().unwrap().to_ascii_lowercase();
        assert!(request.starts_with("get /v1/sandbox/git-policy http/1.1\r\n"));
        assert!(request.contains("x-jgt-sandbox-token: fixture-sandbox-token\r\n"));
        std::fs::remove_dir_all(root).unwrap();
    }
}
