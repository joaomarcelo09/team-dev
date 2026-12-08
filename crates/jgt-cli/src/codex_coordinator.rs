//! `jg-team-dev codex-coordinator`: runs a Coordinator on Codex.
//!
//! Codex runs a hook only once the user has trusted it in `~/.codex/config.toml`, which
//! jg-team-dev never changes, so a Codex Coordinator has no hooks. This supervisor does their work
//! instead, one `codex exec` turn at a time on one Codex thread:
//!
//! 1. It registers the session with the hub (what Claude Code's session-start hook does), with
//!    its own pid, so the hub sees it alive while it listens.
//! 2. It runs one turn: `codex exec` the first time, then `codex exec resume <thread>`, so the
//!    Coordinator keeps one conversation and its context.
//! 3. It mirrors the turn's last reply into the chat and marks the session idle (the Stop hook).
//! 4. It takes the messages queued meanwhile, or listens for up to `[timeouts] listen_secs`. On the
//!    first message it waits [`DEBOUNCE`] more, so messages sent together go in one turn.
//! 5. With no message by then it ends the session as asleep and exits; the user's next message
//!    wakes it (`launch::reconnect`), which starts this supervisor again with `--external-id`.
//!
//! Messages that arrive during a turn wait for the next one (the Coordinator can read them sooner
//! with `chat_inbox`). The thread id is kept in `<folder>/.team/codex/threads/<external id>`,
//! which the team sandbox can write too.

use crate::auto_reset;
use anyhow::{Context, Result, bail};
use jgt_core::{
    COORDINATOR, Harness, HubClient, Message, Session, SessionStatus,
    api::{Conversation, ConversationMemoryRequest, ConversationTurn, EndRequest, MessagesResponse, OpenConversationRequest, PatchSessionRequest, RegisterRequest, SendRequest, SessionsResponse, StateRequest, TasksResponse},
    client::encode_query,
    config::Config,
    format_for_agent,
    harness::{ClaudeCode, Codex, HarnessAdapter, codex::coordinator_turn_args, skill_text},
    team,
};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

/// How long the supervisor waits after the first message before it starts a turn, so messages
/// sent together (two from the user and a worker's result) go to the Coordinator in one turn.
pub const DEBOUNCE: Duration = Duration::from_millis(1500);

#[derive(Debug, clap::Args)]
pub struct CodexCoordinatorArgs {
    /// The team's folder.
    #[arg(long)]
    pub folder: PathBuf,
    /// The hub `external_id` of a Coordinator to wake; omitted for a fresh Coordinator.
    #[arg(long)]
    pub external_id: Option<String>,
    /// A fresh Coordinator's handover note, or the reconnect prompt of a woken one.
    #[arg(long)]
    pub prompt: Option<String>,
}

/// Where the Codex thread of a Coordinator is kept, by its hub `external_id`.
fn thread_file(folder: &Path, external_id: &str) -> PathBuf {
    folder.join(".team").join("codex").join("threads").join(external_id)
}

fn reset_marker(folder: &Path, session_id: &str) -> PathBuf {
    folder.join(".team").join("codex").join("reset-notice").join(session_id)
}

fn read_thread(folder: &Path, external_id: &str) -> Option<String> {
    std::fs::read_to_string(thread_file(folder, external_id)).ok().map(|t| t.trim().to_string()).filter(|t| !t.is_empty())
}

fn write_thread(folder: &Path, external_id: &str, thread: &str) -> Result<()> {
    let path = thread_file(folder, external_id);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, thread).with_context(|| format!("writing {}", path.display()))
}

/// The first prompt of a fresh Coordinator: what Claude Code gets from the coordinator skill and
/// the session-start hook, plus the handover note after a reset.
pub fn first_prompt(files: &Path, exe: &Path, handover: Option<&str>) -> Result<String> {
    let skill = skill_text(files, COORDINATOR).context("reading the coordinator skill")?;
    let skill_dir = files.join("plugin").join("skills").join(COORDINATOR);
    let mut prompt = format!(
        "{skill}\n\n---\n\n\
         The files this skill refers to (briefs.md, git.md, reset.md, usage-limit.md) are in `{}`.\n\n\
         This session is connected to jg-team-dev, the user's desktop messenger for AI agents; it has its own \
         chat box there. Your final reply of each turn is shown to the user in that chat. To reach the user \
         during a turn use the `jg-team-dev` MCP tools: chat_send for messages, chat_notify when you finish \
         something important or need attention, chat_ask to ask and wait for an answer, chat_status for a short \
         status line. Messages the user writes in jg-team-dev (and workers' results) reach you as your next \
         prompt, marked [jg-team-dev], after you end your turn; reply normally. There is no Stop hook here: \
         ending your turn is how you wait.\n\n\
         You are the Coordinator: run `jg-team-dev worker`, `jg-team-dev workers`, `jg-team-dev run` and \
         `jg-team-dev reset` as `{exe}`. Before any commit, push or pull request (open or merge) run \
         `{exe} git-policy` to see which git actions you may do without asking. Never commit, merge or push \
         on main, and never run git write commands (commit, push, merge, rebase, reset --hard) or gh \
         yourself, not even with git -C <path>: only the git-coder worker does.",
        skill_dir.display(),
        exe = exe.display(),
    );
    if let Some(handover) = handover.map(str::trim).filter(|h| !h.is_empty()) {
        prompt.push_str("\n\n# Handover\n\n");
        prompt.push_str(handover);
    }
    Ok(prompt)
}

/// A wake-up prompt: the reconnect note, then the messages.
fn wake_prompt(note: Option<&str>, messages: &[Message]) -> String {
    let body = format_for_agent(messages);
    match note.map(str::trim).filter(|n| !n.is_empty()) {
        Some(note) if body.is_empty() => note.to_string(),
        Some(note) => format!("{note}\n\n{body}"),
        None if body.is_empty() => {
            "[jg-team-dev] You were reconnected from the jg-team-dev app. Say briefly that you are back online."
                .to_string()
        }
        None => body,
    }
}

fn reset_prompt(notice: Option<String>, messages: &[Message]) -> Option<String> {
    notice.map(|notice| {
        let body = format_for_agent(messages);
        if body.is_empty() { notice } else { format!("{notice}\n\n{body}") }
    })
}

fn pending_wake_prompt(wake: String, pending: Option<auto_reset::Notice>) -> String {
    match pending {
        Some(auto_reset::Notice::Blocked) => format!(
            "[jg-team-dev] A reset is still pending. Finish existing work and outstanding decisions; do not start a new card.\n\n{wake}"
        ),
        Some(auto_reset::Notice::Safe) => format!(
            "[jg-team-dev] A reset is still pending at the safe point. Complete the previously requested handover and reset before starting a new card.\n\n{wake}"
        ),
        None => wake,
    }
}

fn reset_transition(tokens: Option<u64>, limit: Option<u64>, previous: Option<auto_reset::Notice>, blocked: bool) -> Option<auto_reset::Notice> {
    let limit = limit.filter(|limit| *limit > 0)?;
    if auto_reset::over_limit(tokens, Some(limit)).is_none() && previous.is_none() { return None; }
    let now = if blocked { auto_reset::Notice::Blocked } else { auto_reset::Notice::Safe };
    auto_reset::should_notify(previous, now).then_some(now)
}

struct Supervisor {
    client: HubClient,
    config: Config,
    folder: PathBuf,
    program: PathBuf,
    exe: PathBuf,
    external_id: String,
}

pub(crate) async fn dispatch_claude_terminal(client: &HubClient, session: &Session) -> Result<bool> {
    let config = if jgt_core::sandbox_token::is_present() { client.get("/v1/config").await? } else { Config::load() };
    let folder = session.cwd.as_deref().map(PathBuf::from).context("Coordinator workspace is unavailable")?;
    let program = ClaudeCode.find(&config).map_err(anyhow::Error::msg)?;
    let sup = Supervisor { client: client.clone(), config, folder, program, exe: jgt_core::launch::cli_exe().map_err(anyhow::Error::msg)?, external_id: session.external_id.clone() };
    sup.terminal_turn(session, &team::files_dir()).await
}

pub(crate) async fn run_workspace_scheduler(id: &str) -> Result<()> {
    let client = HubClient::default();
    loop {
        let session: Session = client.get(&format!("/v1/sessions/{id}")).await?;
        if !session.is_coordinator() || !session.status.is_connected() { return Ok(()); }
        if matches!(session.status, SessionStatus::Listening | SessionStatus::Idle) {
            dispatch_claude_terminal(&client, &session).await?;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

impl Supervisor {
    async fn terminal_turn(&self, session: &Session, files: &Path) -> Result<bool> {
        let next: Option<ConversationTurn> = self.client.get(&format!("/v1/sessions/{}/conversations/next", session.id)).await?;
        let Some(turn) = next else { return Ok(false) };
        if turn.conversation_id == format!("desktop:{}", session.id) { return Ok(false); }
        let base = format!("/v1/sessions/{}/conversations/{}", session.id, turn.conversation_id);
        let turn_path = format!("{base}/turns/{}", turn.id);
        let claimed: Result<ConversationTurn, _> = self.client.post(&format!("{turn_path}/claim"), &()).await;
        match claimed {
            Ok(_) => {}
            Err(jgt_core::ClientError::Status { status, .. }) if status.as_u16() == 409 => return Ok(false),
            Err(error) => return Err(error.into()),
        }
        let result = self.execute_terminal(session, files, &turn, &base, &turn_path).await;
        if result.is_err() {
            let _: Result<ConversationTurn, _> = self.client.post(&format!("{turn_path}/interrupt"), &()).await;
        }
        result.map(|_| true)
    }

    async fn execute_terminal(&self, session: &Session, files: &Path, turn: &ConversationTurn, base: &str, turn_path: &str) -> Result<()> {
        let conversation: Conversation = self.client.post(&format!("/v1/sessions/{}/conversations", session.id), &OpenConversationRequest {
            workspace: self.folder.to_string_lossy().into_owned(), kind: "terminal".into(), allow_unsandboxed: true,
        }).await?;
        if conversation.id != turn.conversation_id { bail!("terminal conversation changed"); }
        let input: SendRequest = self.client.get(&format!("{turn_path}/input")).await?;
        let input = input.text;
        let grant: serde_json::Value = self.client.post(&format!("{turn_path}/executor"), &()).await?;
        let credential = grant.get("token").and_then(serde_json::Value::as_str).context("executor credential is unavailable")?;
        let prompt = if conversation.harness_thread.is_some() { input } else { format!("{}\n\n---\n\n{}", first_prompt(files, &self.exe, None)?, input) };
        let outcome = if session.harness == Harness::ClaudeCode {
            self.claude_terminal_turn(session, turn, base, conversation.harness_thread.as_deref(), &prompt, credential).await?
        } else {
            self.turn_for(&turn.conversation_id, conversation.harness_thread.as_deref(), &prompt, Some(credential)).await?
        };
        if let Some(thread) = outcome.conversation {
            let _: Conversation = self.client.post(&format!("{base}/memory"), &ConversationMemoryRequest { harness_thread: Some(thread) }).await?;
        }
        let endpoint = if outcome.ok { "reply" } else { "failure" };
        let text = if outcome.text.trim().is_empty() { "The Coordinator returned no message.".to_string() } else { outcome.text };
        let _: ConversationTurn = self.client.post(&format!("{turn_path}/{endpoint}"), &SendRequest { text }).await?;
        Ok(())
    }

    async fn claude_terminal_turn(&self, session: &Session, turn: &ConversationTurn, base: &str, thread: Option<&str>, prompt: &str, credential: &str) -> Result<jgt_core::harness::Outcome> {
        let fresh = thread.is_none();
        let thread = match thread { Some(thread) => thread.to_string(), None => crate::workers::new_uuid()? };
        if fresh {
            let _: Conversation = self.client.post(&format!("{base}/memory"), &ConversationMemoryRequest { harness_thread: Some(thread.clone()) }).await?;
        }
        let mut args = vec!["-p".to_string(), prompt.to_string()];
        args.extend([if fresh { "--session-id" } else { "--resume" }.into(), thread]);
        args.extend(["--output-format".into(), "json".into()]);
        args.extend(team::coordinator_args(&team::files_dir(), &self.folder, &self.config));
        let output = tokio::process::Command::new(&self.program)
            .args(args)
            .current_dir(&self.folder)
            .env(team::ROLE_ENV, COORDINATOR)
            .env(team::HARNESS_ENV, Harness::ClaudeCode.as_str())
            .env(team::SESSION_ENV, &session.external_id)
            .env(jgt_core::sandbox_token::EXECUTOR_ENV, credential)
            .env("JGT_EXECUTOR_SESSION", &session.id)
            .env("JGT_EXECUTOR_CONVERSATION", &turn.conversation_id)
            .env("JGT_EXECUTOR_TURN", turn.id.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .output().await.context("starting Claude Code")?;
        Ok(ClaudeCode.parse_result(&String::from_utf8_lossy(&output.stdout), &String::from_utf8_lossy(&output.stderr), output.status.success()))
    }

    async fn register(&self, source: &str) -> Result<Session> {
        let name = self.folder.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "project".into());
        let req = RegisterRequest {
            harness: Harness::Codex,
            external_id: self.external_id.clone(),
            cwd: Some(self.folder.to_string_lossy().into_owned()),
            title: Some(format!("{COORDINATOR} · {name}")),
            pid: Some(std::process::id() as i64),
            transcript_path: None,
            source: Some(source.into()),
            role: Some(COORDINATOR.into()),
            parent: None,
            token: jgt_core::sandbox_token::coordinator_credential(),
        };
        self.client.post("/v1/sessions/register", &req).await.context("registering with the hub")
    }

    async fn set_state(&self, session: &Session, status: SessionStatus, reply: Option<String>) -> Result<Session> {
        Ok(self
            .client
            .post(&format!("/v1/sessions/{}/state", session.id), &StateRequest { status, last_reply: reply })
            .await?)
    }

    async fn take(&self, session: &Session) -> Result<Vec<Message>> {
        let r: MessagesResponse = self.client.post(&format!("/v1/sessions/{}/take", session.id), &()).await?;
        Ok(r.messages)
    }

    /// Listens for up to `listen_secs`, across hub restarts, like the Stop hook.
    async fn listen(&self, session: &Session) -> Result<Vec<Message>> {
        let secs = self.config.timeouts.listen_secs.clamp(10, 3500);
        let deadline = std::time::Instant::now() + Duration::from_secs(secs);
        loop {
            if self.terminal_turn(session, &team::files_dir()).await? {
                continue;
            }
            let left = deadline.saturating_duration_since(std::time::Instant::now()).as_secs();
            if left < 5 {
                return Ok(vec![]);
            }
            let wait = left.min(5);
            match self
                .client
                .get_long::<MessagesResponse>(
                    &format!("/v1/sessions/{}/wait?timeout={wait}", session.id),
                    Duration::from_secs(wait + 30),
                )
                .await
            {
                Ok(r) if !r.messages.is_empty() => return Ok(r.messages),
                Ok(_) => continue,
                Err(e @ jgt_core::ClientError::Status { .. }) => return Err(e.into()),
                Err(_) => tokio::time::sleep(Duration::from_secs(2)).await,
            }
        }
    }

    /// One Codex turn on `thread` (or a new thread). Returns the outcome; the thread id is saved.
    async fn turn(&self, thread: Option<&str>, prompt: &str) -> Result<jgt_core::harness::Outcome> {
        self.turn_for(&self.external_id, thread, prompt, None).await
    }

    async fn turn_for(&self, conversation: &str, thread: Option<&str>, prompt: &str, credential: Option<&str>) -> Result<jgt_core::harness::Outcome> {
        let mut settings = self.config.team.for_skill(COORDINATOR, &self.folder);
        settings.effort = jgt_core::harness::codex::model_effort(&self.program, &settings.model, &settings.effort);
        let args = coordinator_turn_args(&self.exe, &settings, &self.external_id, thread, prompt);
        let mut cmd = tokio::process::Command::new(&self.program);
        cmd.args(&args)
            .current_dir(&self.folder)
            .env(team::ROLE_ENV, COORDINATOR)
            .env(team::HARNESS_ENV, Harness::Codex.as_str())
            .env(team::SESSION_ENV, &self.external_id)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(credential) = credential {
            cmd.env(jgt_core::sandbox_token::EXECUTOR_ENV, credential);
        }
        if let Some(dir) = self.program.parent() {
            let path = std::env::var_os("PATH").unwrap_or_default();
            let joined = std::env::join_paths(std::iter::once(dir.to_path_buf()).chain(std::env::split_paths(&path)));
            if let Ok(joined) = joined {
                cmd.env("PATH", joined);
            }
        }
        let out = cmd.output().await.with_context(|| format!("starting {}", self.program.display()))?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        // Codex logs to stderr; keep it in this supervisor's log.
        if !stderr.trim().is_empty() {
            eprintln!("{}", stderr.trim_end());
        }
        let outcome = Codex.parse_result(&stdout, &stderr, out.status.success());
        if let Some(id) = outcome.conversation.as_deref()
            && thread != Some(id)
        {
            write_thread(&self.folder, conversation, id)?;
        }
        Ok(outcome)
    }

    async fn record_run(&self, session: &Session, outcome: &jgt_core::harness::Outcome) {
        let settings = self.config.team.for_skill(COORDINATOR, &self.folder);
        let req = PatchSessionRequest {
            model: Some(settings.model.clone()),
            effort: Some(settings.effort.clone()),
            tokens_in: outcome.tokens_in,
            tokens_out: outcome.tokens_out,
            ..Default::default()
        };
        let _: Result<Session, _> = self.client.patch(&format!("/v1/sessions/{}?source=agent", session.id), &req).await;
    }

    /// Run after each completed turn, before waiting for another message. A notice immediately
    /// starts another turn on the same thread, just as the Claude Stop hook does.
    async fn reset_notice(&self, session: &Session, thread: &str) -> Option<String> {
        let limit = self.config.team.for_skill(COORDINATOR, &self.folder).reset_window?;
        if limit == 0 { return None; }
        let home = std::env::var_os("CODEX_HOME").map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".codex")))?;
        let marker = reset_marker(&self.folder, &session.id);
        let previous = auto_reset::read_marker(&marker);
        let measured = auto_reset::codex_context_tokens(&home.join("sessions"), thread);
        if auto_reset::over_limit(measured, Some(limit)).is_none() && previous.is_none() {
            return None;
        }
        let workspace = team::project_folder(self.folder.to_str()?);
        let tasks: TasksResponse = self.client.get(&format!("/v1/tasks?workspace={}", encode_query(&workspace))).await.ok()?;
        let sessions: SessionsResponse = self.client.get("/v1/sessions?archived=true").await.ok()?;
        let blockers = auto_reset::safe_point_blockers(&session.id, &tasks.tasks, &sessions.sessions);
        let now = reset_transition(measured, Some(limit), previous, !blockers.is_empty())?;
        auto_reset::write_marker(&marker, now).ok()?;
        let tokens = measured.unwrap_or(limit);
        let notice = auto_reset::notice_text(tokens, limit, &blockers, &self.exe.display().to_string());
        Some(if measured.is_none_or(|tokens| tokens < limit) {
            notice.replacen(
                &format!("your context is {tokens} tokens, past the reset limit of {limit}"),
                &format!("a reset is pending after your context reached the limit of {limit} tokens"),
                1,
            )
        } else { notice })
    }

    async fn notify(&self, session: &Session, text: &str) {
        let req = jgt_core::api::AgentMessageRequest {
            kind: jgt_core::MessageKind::Notify,
            body: format!("**Codex**\n\n{text}"),
            meta: serde_json::json!({ "title": "Codex", "level": "error", "source": "codex-coordinator" }),
        };
        let _: Result<Message, _> = self.client.post(&format!("/v1/sessions/{}/messages", session.id), &req).await;
    }

    async fn sleep(&self, session: &Session) -> Result<()> {
        let secs = self.config.timeouts.listen_secs.clamp(10, 3500);
        let idle = if secs < 120 { format!("{secs} s") } else { format!("{} min", secs / 60) };
        let _: Session = self
            .client
            .post(
                &format!("/v1/sessions/{}/end", session.id),
                &EndRequest { reason: format!("asleep after {idle} without messages"), gone: false },
            )
            .await?;
        Ok(())
    }
}

pub async fn run(args: CodexCoordinatorArgs) -> Result<()> {
    let config = Config::load();
    let folder = args.folder.canonicalize().with_context(|| format!("{} does not exist", args.folder.display()))?;
    let program = if jgt_core::sandbox_token::is_present() {
        let path = std::env::var_os("JGT_CODEX_PROGRAM").map(PathBuf::from).context("sandbox has no host-selected Codex program")?;
        if !path.is_file() { bail!("host-selected Codex program is unavailable inside the sandbox"); }
        path
    } else {
        Codex.find(&config).map_err(anyhow::Error::msg)?
    };
    let exe = jgt_core::launch::cli_exe().map_err(anyhow::Error::msg)?;
    let files = team::files_dir();
    let fresh = args.external_id.is_none();
    let external_id = match args.external_id {
        Some(id) => id,
        None => crate::workers::new_uuid()?,
    };
    let mut sup = Supervisor { client: HubClient::default(), config, folder, program, exe, external_id };

    let mut session = sup.register(if fresh { "startup" } else { "resume" }).await?;
    if jgt_core::sandbox_token::is_present() {
        sup.config = sup.client.get("/v1/config").await.context("reading host coordinator settings")?;
    }
    if session.is_retired() || session.status == SessionStatus::Ended {
        bail!("this Coordinator has ended; start a new one");
    }
    let mut thread = read_thread(&sup.folder, &sup.external_id);
    let mut prompt = if fresh {
        first_prompt(&files, &sup.exe, args.prompt.as_deref())?
    } else {
        let mut messages = sup.take(&session).await?;
        if messages.is_empty() && sup.terminal_turn(&session, &files).await? {
            messages = sup.take(&session).await?;
            if messages.is_empty() && session.listen {
                messages = sup.listen(&session).await?;
            }
            if messages.is_empty() {
                if session.listen { sup.sleep(&session).await?; }
                return Ok(());
            }
        }
        let wake = wake_prompt(args.prompt.as_deref(), &messages);
        let pending = sup.config.team.for_skill(COORDINATOR, &sup.folder).reset_window
            .filter(|limit| *limit > 0)
            .and_then(|_| auto_reset::read_marker(&reset_marker(&sup.folder, &session.id)));
        let wake = pending_wake_prompt(wake, pending);
        match thread {
            Some(_) => wake,
            // Its first turn never got a thread (Codex failed before starting one): start over.
            None => format!("{}\n\n---\n\n{wake}", first_prompt(&files, &sup.exe, None)?),
        }
    };

    loop {
        session = sup.set_state(&session, SessionStatus::Active, None).await?;
        let outcome = sup.turn(thread.as_deref(), &prompt).await?;
        if outcome.conversation.is_some() {
            thread = outcome.conversation.clone();
        }
        sup.record_run(&session, &outcome).await;
        let reply = if outcome.ok {
            outcome.text.clone()
        } else {
            let text = format!("Codex could not finish this turn: {}", outcome.text.trim());
            // A reply is mirrored only after the user wrote; a failure is always shown.
            sup.notify(&session, &text).await;
            text
        };
        // Fails once the session ended (a reset retired it): then this supervisor stops.
        session = match sup.set_state(&session, SessionStatus::Idle, Some(reply)).await {
            Ok(s) => s,
            Err(e) => {
                eprintln!("jg-team-dev: the Coordinator session is gone ({e}); stopping");
                return Ok(());
            }
        };
        if !session.status.is_connected() {
            return Ok(());
        }

        let notice = if outcome.ok {
            match thread.as_deref() {
                Some(thread) => sup.reset_notice(&session, thread).await,
                None => None,
            }
        } else { None };
        let mut messages = sup.take(&session).await?;
        if let Some(next) = reset_prompt(notice, &messages) {
            prompt = next;
            continue;
        }
        if messages.is_empty() && session.listen {
            messages = sup.listen(&session).await?;
        }
        if messages.is_empty() && !session.listen {
            while sup.terminal_turn(&session, &files).await? {}
        }
        if messages.is_empty() {
            if session.listen {
                sup.sleep(&session).await?;
            }
            return Ok(());
        }
        // Debounce: messages sent together go in this one turn.
        tokio::time::sleep(DEBOUNCE).await;
        messages.extend(sup.take(&session).await?);
        prompt = if thread.is_some() {
            format_for_agent(&messages)
        } else {
            format!("{}\n\n---\n\n{}", first_prompt(&files, &sup.exe, None)?, format_for_agent(&messages))
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversation_threads_are_persisted_independently() {
        let root = std::env::temp_dir().join(format!("jgt-codex-conversations-{}", std::process::id()));
        write_thread(&root, "desktop", "desktop-thread").unwrap();
        write_thread(&root, "terminal", "terminal-thread").unwrap();
        assert_eq!(read_thread(&root, "desktop").as_deref(), Some("desktop-thread"));
        assert_eq!(read_thread(&root, "terminal").as_deref(), Some("terminal-thread"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_first_prompt_carries_the_skill_its_files_and_the_handover() {
        let files = std::env::temp_dir().join(format!("jgt-codex-coord-{}", std::process::id()));
        let dir = files.join("plugin/skills/coordinator");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), "---\nname: coordinator\n---\n\n# You are the Coordinator\n").unwrap();
        let prompt = first_prompt(&files, Path::new("/bin/jg-team-dev"), Some("Take over.")).unwrap();
        assert!(prompt.starts_with("# You are the Coordinator"), "{prompt}");
        assert!(prompt.contains(&dir.display().to_string()), "{prompt}");
        assert!(prompt.contains("`/bin/jg-team-dev git-policy`"), "{prompt}");
        assert!(prompt.ends_with("# Handover\n\nTake over."), "{prompt}");
        assert!(!first_prompt(&files, Path::new("/x"), None).unwrap().contains("Handover"));
        let _ = std::fs::remove_dir_all(&files);
    }

    #[test]
    fn a_wake_prompt_without_messages_still_says_something() {
        assert!(wake_prompt(None, &[]).contains("back online"));
        assert_eq!(wake_prompt(Some("You were reconnected."), &[]), "You were reconnected.");
    }

    #[test]
    fn reset_notice_starts_an_immediate_followup_turn() {
        assert_eq!(reset_prompt(Some("reset at the safe point".into()), &[]).as_deref(), Some("reset at the safe point"));
        assert_eq!(reset_prompt(None, &[]), None);
        let message = Message {
            id: 1, session_id: "s1".into(), direction: jgt_core::Direction::ToAgent,
            kind: jgt_core::MessageKind::Text, body: "A decision arrived".into(), meta: serde_json::json!({}),
            delivery: jgt_core::Delivery::Queued, created_at: 0, delivered_at: None, read_at: None, question: None,
        };
        let prompt = reset_prompt(Some("reset pending".into()), &[message]).unwrap();
        assert!(prompt.contains("reset pending") && prompt.contains("A decision arrived"));
    }

    #[test]
    fn turn_lifecycle_waits_for_blockers_then_notifies_once_at_the_safe_point() {
        use auto_reset::Notice::{Blocked, Safe};
        assert_eq!(reset_transition(Some(79_999), Some(80_000), None, false), None);
        assert_eq!(reset_transition(Some(80_000), None, None, false), None);
        assert_eq!(reset_transition(Some(80_000), Some(0), None, false), None);
        assert_eq!(reset_transition(Some(80_000), Some(80_000), None, true), Some(Blocked));
        assert_eq!(reset_transition(Some(90_000), Some(80_000), Some(Blocked), true), None);
        assert_eq!(reset_transition(Some(50_000), Some(80_000), Some(Blocked), false), Some(Safe));
        assert_eq!(reset_transition(None, Some(80_000), Some(Blocked), false), Some(Safe));
        assert_eq!(reset_transition(Some(90_000), Some(80_000), Some(Safe), false), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn completed_codex_turn_resumes_for_reset_and_hands_over_to_a_fresh_session() {
        use std::os::unix::fs::PermissionsExt;
        use jgt_core::{Task, TaskStatus};
        let root = std::env::temp_dir().join(format!("jgt-codex-reset-turn-{}", std::process::id()));
        let files = root.join("files");
        let skill = files.join("plugin/skills/coordinator");
        let sessions = root.join("sessions/2026/12/04");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(skill.join("SKILL.md"), "---\nname: coordinator\n---\n\n# Coordinator\n").unwrap();
        let program = root.join("codex");
        std::fs::write(&program, r##"#!/bin/sh
if [ "$1" = debug ]; then printf '{}\n'; exit; fi
printf '%s\n' "$@" > turn-args
printf '%s\n' '{"type":"thread.started","thread_id":"abcd-1234"}' '{"type":"item.completed","item":{"type":"agent_message","text":"Done"}}' '{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}'
"##).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let sup = Supervisor {
            client: HubClient::default(), config: Config::default(), folder: root.clone(), program,
            exe: PathBuf::from("/bin/jg-team-dev"), external_id: "old-session".into(),
        };
        let first = sup.turn(None, "first turn").await.unwrap();
        assert!(first.ok);
        assert_eq!(first.conversation.as_deref(), Some("abcd-1234"));
        std::fs::write(sessions.join("rollout-2026-12-04-abcd-1234.jsonl"),
            r#"{"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"total_tokens":80000}}}}"#).unwrap();
        let tokens = auto_reset::codex_context_tokens(&root.join("sessions"), "abcd-1234");
        let active = [Task::new("/w", 1, "active", TaskStatus::Working)];
        let blockers = auto_reset::safe_point_blockers("old-session", &active, &[]);
        let blocked = reset_transition(tokens, Some(80_000), None, !blockers.is_empty()).unwrap();
        let marker = reset_marker(&sup.folder, "old-session");
        auto_reset::write_marker(&marker, blocked).unwrap();
        let notice = auto_reset::notice_text(tokens.unwrap(), 80_000, &blockers, "/bin/jg-team-dev");
        assert!(notice.contains("Do not start a new card"));
        let prompt = reset_prompt(Some(notice), &[]).unwrap();
        let resumed = sup.turn(first.conversation.as_deref(), &prompt).await.unwrap();
        assert!(resumed.ok);
        let args = std::fs::read_to_string(root.join("turn-args")).unwrap();
        assert!(args.contains("exec\nresume\n"));
        assert!(args.contains("abcd-1234\n"));
        // Recreate the supervisor as on reconnect; the pending state is in the project, not
        // the sandbox runtime. A lower or unavailable measurement must not cancel the reset.
        drop(sup);
        let sup = Supervisor {
            client: HubClient::default(), config: Config::default(), folder: root.clone(),
            program: root.join("codex"), exe: PathBuf::from("/bin/jg-team-dev"), external_id: "old-session".into(),
        };
        let marker = reset_marker(&sup.folder, "old-session");
        let previous = auto_reset::read_marker(&marker);
        assert_eq!(previous, Some(auto_reset::Notice::Blocked));
        assert_eq!(auto_reset::read_marker(&reset_marker(&sup.folder, "new-session")), None);
        assert_eq!(reset_transition(Some(50_000), Some(80_000), previous, true), None);
        let wake = pending_wake_prompt(wake_prompt(None, &[]), previous);
        assert!(wake.contains("do not start a new card"));
        let safe = reset_transition(None, Some(80_000), previous, false).unwrap();
        assert_eq!(safe, auto_reset::Notice::Safe);
        auto_reset::write_marker(&marker, safe).unwrap();
        assert_eq!(reset_transition(tokens, Some(80_000), auto_reset::read_marker(&marker), false), None);
        let notice = auto_reset::notice_text(tokens.unwrap(), 80_000, &[], "/bin/jg-team-dev");
        for item in ["goal", "decisions", "Board state", "worktrees", "next queued work", "reset --summary"] {
            assert!(notice.contains(item), "{item}");
        }
        let summary = Path::new(".team/tasks/task-handover.md");
        let note = jgt_core::launch::handover_note(Some(summary));
        let plan = jgt_core::launch::codex_coordinator_plan(PathBuf::from("/bin/jg-team-dev"), &root, None, Some(&note));
        assert!(!plan.args.iter().any(|arg| arg == "--external-id"));
        assert!(plan.args.contains(&note));
        let fresh_prompt = first_prompt(&files, &sup.exe, Some(&note)).unwrap();
        assert!(fresh_prompt.contains(".team/tasks/task-handover.md"));
        assert!(fresh_prompt.contains("task_list"));
        std::fs::remove_dir_all(root).unwrap();
    }
}
