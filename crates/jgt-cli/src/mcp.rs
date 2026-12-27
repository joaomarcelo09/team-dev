//! `jg-team-dev mcp`: the MCP server (stdio) that gives agents tools to talk to the user.
//!
//! Each harness starts one server per process. The session a tool call belongs to is found
//! from the harness process id (Claude Code: one session per process) or from the
//! `jgt_session` argument the opencode plugin fills in.

use crate::tasks::{describe as describe_event, parse_column, show};
use jgt_core::{
    ClientError, Harness, HubClient, Message, MessageKind, NotifyLevel, PipelineStatus,
    QuestionStatus, RepositoryPrMetadata, Session, Task, TaskEvent, TaskEventKind, TaskPriority,
    TaskStatus,
    api::{
        ActorRequest, AgentMessageRequest, CreateTaskRequest, MessagesResponse, MoveResponse,
        MoveTaskRequest, PatchSessionRequest, PatchTaskRequest, QuestionRequest, ResultRequest,
        ReviewBoundaryRequest, ReviewBoundaryResponse, WorkerQuestionRequest, AnswerRequest,
        TaskEventRequest, TaskEventsResponse, TasksResponse, WaitingInput,
    },
    client::encode_query,
    team::TASK_ENV,
};
use rmcp::{
    ErrorData as McpError, ServerHandler, ServiceExt,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig},
    schemars, tool, tool_handler, tool_router,
};
use serde::Deserialize;
use std::time::Duration;

const INSTRUCTIONS: &str = "jg-team-dev is the user's desktop messenger for AI agents. Each of your sessions has \
its own chat box in the jg-team-dev app. Use chat_send to tell the user something, chat_notify when you finish \
something important or need attention, chat_ask to ask a question and wait for the answer, and chat_status \
to show what you are doing. Messages the user writes in jg-team-dev reach you automatically, marked [jg-team-dev]; \
chat_inbox fetches any that are still waiting and chat_wait waits for the next one. The task_* tools read \
and (for the Coordinator only) change the folder's Board; a worker reads its task with task_get.";

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SendArgs {
    /// The message, in Markdown.
    pub text: String,
    #[schemars(description = "Internal: filled in automatically by the client. Leave empty.")]
    #[serde(default)]
    pub jgt_session: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct NotifyArgs {
    /// Short headline shown in the desktop notification.
    pub title: String,
    /// Details, in Markdown.
    #[serde(default)]
    pub body: Option<String>,
    /// One of: info, success, warning, error. Defaults to info.
    #[serde(default)]
    pub level: Option<String>,
    #[schemars(description = "Internal: filled in automatically by the client. Leave empty.")]
    #[serde(default)]
    pub jgt_session: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct AskArgs {
    /// The question, in Markdown.
    pub question: String,
    /// Optional answers shown as buttons. The user can always type a free answer too.
    #[serde(default)]
    pub options: Vec<String>,
    /// How long to wait for the answer, in seconds (default 900).
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[schemars(description = "Internal: filled in automatically by the client. Leave empty.")]
    #[serde(default)]
    pub jgt_session: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WorkerAnswerArgs {
    /// The worker question ID from its message.
    pub question_id: String,
    /// The coordinator's answer.
    pub answer: String,
    #[serde(default)]
    pub jgt_session: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WaitArgs {
    /// How long to wait for a message, in seconds (default 90, max 3600).
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[schemars(description = "Internal: filled in automatically by the client. Leave empty.")]
    #[serde(default)]
    pub jgt_session: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SessionOnlyArgs {
    #[schemars(description = "Internal: filled in automatically by the client. Leave empty.")]
    #[serde(default)]
    pub jgt_session: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct TextArgs {
    /// The text. Empty clears it.
    pub text: String,
    #[schemars(description = "Internal: filled in automatically by the client. Leave empty.")]
    #[serde(default)]
    pub jgt_session: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct TaskListArgs {
    /// Only this column: backlog, on_queue, blocked, working, testing, review, approved, to_commit, to_push, to_open_pr, to_merge or done.
    #[serde(default)]
    pub status: Option<String>,
    /// Include Done tasks (left out by default).
    #[serde(default)]
    pub include_done: bool,
    #[schemars(description = "Internal: filled in automatically by the client. Leave empty.")]
    #[serde(default)]
    pub jgt_session: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct TaskGetArgs {
    /// Include the current cycle and boundary for this completed review round.
    #[serde(default)]
    pub boundary_round: Option<i64>,
    /// The task key (JGT-12). Default: the task you were started on.
    #[serde(default)]
    pub key: Option<String>,
    #[schemars(description = "Internal: filled in automatically by the client. Leave empty.")]
    #[serde(default)]
    pub jgt_session: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WaitingArg {
    /// Why the task waits for the user (the open question).
    pub reason: String,
    /// The chat_ask question id.
    #[serde(default)]
    pub question_id: Option<String>,
}

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub enum PipelineStatusArg {
    #[default]
    #[serde(rename = "unknown")]
    Unknown,
    #[serde(rename = "pending")]
    Pending,
    #[serde(rename = "passed")]
    Passed,
    #[serde(rename = "failed")]
    Failed,
}

impl From<PipelineStatusArg> for PipelineStatus {
    fn from(status: PipelineStatusArg) -> Self {
        match status {
            PipelineStatusArg::Unknown => Self::Unknown,
            PipelineStatusArg::Pending => Self::Pending,
            PipelineStatusArg::Passed => Self::Passed,
            PipelineStatusArg::Failed => Self::Failed,
        }
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RepositoryPrMetadataArg {
    /// Display-only PR URL for this repository.
    #[serde(default)]
    pub pr_url: Option<String>,
    /// Display-only pipeline state; defaults to unknown.
    #[serde(default)]
    pub pipeline_status: PipelineStatusArg,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct TaskUpdateArgs {
    /// Record a completed review boundary: task_id, cycle, round, branch, commit_id.
    #[serde(default)]
    pub review_boundary: Option<serde_json::Value>,
    /// The task key (JGT-12).
    pub key: String,
    /// The Details: plan, files, what must not change, acceptance criteria (markdown). Never the
    /// user's description.
    #[serde(default)]
    pub details: Option<String>,
    /// Replace the list of prerequisite keys. An empty list clears it.
    #[serde(default)]
    pub depends_on: Option<Vec<String>>,
    /// True releases the WIP slot when blocked and idle. False reacquires it after prerequisites finish.
    #[serde(default)]
    pub dependency_paused: Option<bool>,
    /// Set *Waiting for you*.
    #[serde(default)]
    pub waiting: Option<WaitingArg>,
    /// Clear *Waiting for you* (the user answered).
    #[serde(default)]
    pub clear_waiting: bool,
    /// The test result of the coder: {"status": "pass"|"fail", "worker": "<coder hub id>",
    /// "summary": "…", "failures": ["…"]}. Recorded in Testing.
    #[serde(default)]
    pub test_result: Option<serde_json::Value>,
    /// The review result of the reviewer: {"decision": "approved"|"changes", "worker":
    /// "<reviewer hub id>", "findings": [{"severity": "blocking"|"high"|"medium"|"low", "critical": bool,
    /// "category": "security"|"secret"|"performance"|"patterns"|"docs"|"behavior"|null, "location": "…",
    /// "problem": "…", "required_action": "…"}]}. Recorded in Review. Findings severity is blocking|high|medium|low
    /// (critical also accepted); an approved review carries only medium/low findings; "changes" needs a blocking/high (or critical) finding.
    /// Optional scope: {"kind":"full"|"limited"|"fix_only", "reviewed":"…", "limitations":"…"}.
    /// Limited and fix-only approvals require nonempty reviewed scope and limitations.
    #[serde(default)]
    pub review_result: Option<serde_json::Value>,
    /// The run folder name (`.team/runs/<run-id>/`).
    #[serde(default)]
    pub run_id: Option<String>,
    /// The worktree name (`.team/worktrees/<name>`).
    #[serde(default)]
    pub worktree: Option<String>,
    /// Set the display-only PR URL. Omit it to leave the current URL unchanged.
    #[serde(default)]
    pub pr_url: Option<String>,
    /// Clear the display-only PR URL. Cannot be combined with `pr_url`.
    #[serde(default)]
    pub clear_pr_url: bool,
    /// Display-only pipeline state; it never authorizes Done or Git operations.
    #[serde(default)]
    pub pipeline_status: Option<PipelineStatusArg>,
    /// Replace all repository display metadata, keyed by child repository name. Use {} to clear; omit to leave unchanged.
    #[serde(default)]
    pub repository_prs: Option<std::collections::BTreeMap<String, RepositoryPrMetadataArg>>,
    #[schemars(description = "Internal: filled in automatically by the client. Leave empty.")]
    #[serde(default)]
    pub jgt_session: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct TaskMoveArgs {
    /// The task key (JGT-12).
    pub key: String,
    /// The column: backlog, on_queue, blocked, working, testing, review, approved, to_commit, to_push, to_open_pr, to_merge or done.
    pub to: String,
    /// Why, for the activity log. Use "review-only: <evidence or reopening reason>" for a verified task with no Git work.
    #[serde(default)]
    pub reason: Option<String>,
    #[schemars(description = "Internal: filled in automatically by the client. Leave empty.")]
    #[serde(default)]
    pub jgt_session: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct TaskCreateArgs {
    pub title: String,
    /// What to do (markdown).
    #[serde(default)]
    pub description: String,
    /// The task this one is a subtask or a follow-up of (key).
    #[serde(default)]
    pub parent: Option<String>,
    /// Existing prerequisite keys in this workspace.
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Queue the subtask right away (only a subtask of a task the user queued).
    #[serde(default)]
    pub queue: bool,
    #[schemars(description = "Internal: filled in automatically by the client. Leave empty.")]
    #[serde(default)]
    pub jgt_session: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct TaskLogArgs {
    /// The task key (JGT-12).
    pub key: String,
    /// question, answer, link or comment.
    pub kind: String,
    /// The text for the log.
    pub text: String,
    #[schemars(description = "Internal: filled in automatically by the client. Leave empty.")]
    #[serde(default)]
    pub jgt_session: Option<String>,
}

#[derive(Clone)]
pub struct JgtMcp {
    client: HubClient,
    harness: Harness,
    /// How the hub finds this server's session when a tool call names none
    /// (`team::caller_resolve_path`).
    caller: Option<String>,
    #[allow(dead_code)] // read by the #[tool_handler] macro
    tool_router: ToolRouter<Self>,
}

fn tool_error(text: impl Into<String>) -> Result<CallToolResult, McpError> {
    Ok(CallToolResult::error(vec![ContentBlock::text(text.into())]))
}

fn ok(text: impl Into<String>) -> Result<CallToolResult, McpError> {
    Ok(CallToolResult::success(vec![ContentBlock::text(
        text.into(),
    )]))
}

fn apply_pr_display_args(
    req: &mut PatchTaskRequest,
    pr_url: Option<String>,
    clear_pr_url: bool,
    pipeline_status: Option<PipelineStatusArg>,
) -> Result<(), String> {
    if clear_pr_url && pr_url.is_some() {
        return Err("pr_url and clear_pr_url cannot both be set".into());
    }
    if clear_pr_url {
        req.pr_url = Some(None);
    } else if let Some(pr_url) = pr_url {
        req.pr_url = Some(Some(pr_url));
    }
    if let Some(status) = pipeline_status {
        req.pipeline_status = Some(status.into());
    }
    Ok(())
}

fn repository_pr_metadata(
    repositories: std::collections::BTreeMap<String, RepositoryPrMetadataArg>,
) -> std::collections::BTreeMap<String, RepositoryPrMetadata> {
    repositories
        .into_iter()
        .map(|(key, metadata)| {
            (
                key,
                RepositoryPrMetadata {
                    pr_url: metadata.pr_url,
                    pipeline_status: metadata.pipeline_status.into(),
                },
            )
        })
        .collect()
}

fn describe(e: &ClientError) -> String {
    match e {
        ClientError::Unavailable(_) => {
            "jg-team-dev is not running, so the user cannot be reached through it right now."
                .to_string()
        }
        other => format!("jg-team-dev error: {other}"),
    }
}

/// `/v1/tasks/<task>[<tail>]?workspace=…`, so `<task>` may be a key.
fn task_path(workspace: &str, task: &str, tail: &str) -> String {
    format!(
        "/v1/tasks/{}{tail}?workspace={}",
        encode_query(task.trim()),
        encode_query(workspace)
    )
}

fn render_inbox(messages: &[Message]) -> String {
    if messages.is_empty() {
        return "No new messages from the user.".into();
    }
    jgt_core::format_for_agent(messages)
}

/// The Board for `task_list`: one line per task, in column order.
fn render_tasks(tasks: &[Task]) -> String {
    if tasks.is_empty() {
        return "No tasks.".into();
    }
    tasks
        .iter()
        .map(|t| {
            let mut line = format!("- {} [{}] {}", t.card_label(), t.status.label(), t.title);
            if t.priority != TaskPriority::Normal {
                line.push_str(&format!(" ({})", t.priority));
            }
            if t.shows_round() {
                let (round, limit) = t.round();
                line.push_str(&format!(" · round {round}/{limit}"));
            }
            if let Some(w) = &t.waiting {
                line.push_str(&format!(" · waiting: {}", w.reason));
            }
            if !t.blocked_by.is_empty() {
                line.push_str(&format!(" · blocked by {}", t.blocked_by.join(", ")));
            }
            if t.dependency_paused {
                line.push_str(" · WIP slot released");
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Short Markdown for a task after a change: key, column, round, waiting.
pub(crate) fn render_change(t: &Task) -> String {
    let mut out = format!("{} is in {}", t.key, t.status.label());
    if t.shows_round() {
        let (round, limit) = t.round();
        out.push_str(&format!(", round {round}/{limit}"));
    }
    if let Some(w) = &t.waiting {
        out.push_str(&format!(". Waiting for the user: {}", w.reason));
    }
    if !t.blocked_by.is_empty() {
        out.push_str(&format!(". Blocked by {}", t.blocked_by.join(", ")));
    }
    if t.dependency_paused {
        out.push_str(". WIP slot released");
    }
    out.push('.');
    out
}

pub(crate) fn render_move(r: &MoveResponse) -> String {
    let mut out = render_change(&r.task);
    if !r.git_steps.is_empty() {
        out.push_str(&format!(" Run now: {}.", r.git_steps.join(", ")));
    }
    if let Some(branch) = &r.branch {
        out.push_str(&format!(" Branch: {branch}."));
    }
    if r.task.status == TaskStatus::ToMerge && !r.git_steps.is_empty()
        && !r.git_steps.iter().any(|step| step == "merge_pr")
    {
        out.push_str(" Read the current auto-merge-PR policy and explicitly authorize merge in the Git-coder delivery brief when permitted.");
    }
    out
}

#[tool_router]
impl JgtMcp {
    pub fn new(harness: Harness) -> Self {
        Self {
            client: HubClient::default(),
            harness,
            caller: jgt_core::team::caller_resolve_path(),
            tool_router: Self::tool_router(),
        }
    }

    /// Finds the jg-team-dev session this call belongs to.
    async fn session(&self, explicit: Option<&str>) -> Result<Session, String> {
        let explicit = explicit.map(str::trim).filter(|s| !s.is_empty() && *s != "null");
        let result = match (explicit, self.caller.as_deref()) {
            (Some(ext), _) => {
                let path = format!(
                    "/v1/resolve?harness={}&external_id={}",
                    self.harness.as_str(),
                    encode_query(ext)
                );
                self.client.get::<Session>(&path).await
            }
            (None, Some(path)) => self.client.get::<Session>(path).await,
            (None, None) => return Err("could not identify the agent process".into()),
        };
        result.map_err(|e| {
            if e.is_not_found() {
                "This session is not registered with jg-team-dev yet (are the jg-team-dev hooks/plugin installed? \
                 run `jg-team-dev connect`)."
                    .to_string()
            } else {
                describe(&e)
            }
        })
    }

    async fn post(
        &self,
        session: &Session,
        kind: MessageKind,
        body: String,
        meta: serde_json::Value,
    ) -> Result<(), String> {
        self.client
            .post::<_, Message>(
                &format!("/v1/sessions/{}/messages", session.id),
                &AgentMessageRequest { kind, body, meta },
            )
            .await
            .map(|_| ())
            .map_err(|e| describe(&e))
    }

    #[tool(
        description = "Send a message to the user's jg-team-dev chat for this session. Use it to report \
        progress, results, or anything the user should read even when they are away from the terminal."
    )]
    async fn chat_send(
        &self,
        Parameters(args): Parameters<SendArgs>,
    ) -> Result<CallToolResult, McpError> {
        let session = match self.session(args.jgt_session.as_deref()).await {
            Ok(s) => s,
            Err(e) => return tool_error(e),
        };
        match self
            .post(
                &session,
                MessageKind::Text,
                args.text,
                serde_json::Value::Null,
            )
            .await
        {
            Ok(()) => ok("Sent."),
            Err(e) => tool_error(e),
        }
    }

    #[tool(
        description = "Send the user a desktop notification (also shown highlighted in the chat). Use it \
        when you finish a task, hit a blocker, or need the user's attention."
    )]
    async fn chat_notify(
        &self,
        Parameters(args): Parameters<NotifyArgs>,
    ) -> Result<CallToolResult, McpError> {
        let session = match self.session(args.jgt_session.as_deref()).await {
            Ok(s) => s,
            Err(e) => return tool_error(e),
        };
        let level: NotifyLevel = args
            .level
            .as_deref()
            .unwrap_or("info")
            .parse()
            .unwrap_or(NotifyLevel::Info);
        let body = match args
            .body
            .as_deref()
            .map(str::trim)
            .filter(|b| !b.is_empty())
        {
            Some(b) => format!("**{}**\n\n{b}", args.title.trim()),
            None => format!("**{}**", args.title.trim()),
        };
        let meta = serde_json::json!({ "title": args.title.trim(), "level": level.as_str() });
        match self.post(&session, MessageKind::Notify, body, meta).await {
            Ok(()) => ok("Notification sent."),
            Err(e) => tool_error(e),
        }
    }

    #[tool(
        description = "Ask the user a question in jg-team-dev and wait for the answer. Offer `options` for \
        quick replies. Returns the user's answer, or says that nobody answered in time."
    )]
    async fn chat_ask(
        &self,
        Parameters(args): Parameters<AskArgs>,
    ) -> Result<CallToolResult, McpError> {
        let session = match self.session(args.jgt_session.as_deref()).await {
            Ok(s) => s,
            Err(e) => return tool_error(e),
        };
        let timeout = args.timeout_secs.unwrap_or(900).clamp(10, 3600);
        let turn = std::env::var("JGT_EXECUTOR_CONVERSATION").ok().zip(
            std::env::var("JGT_EXECUTOR_TURN").ok().and_then(|id| id.parse::<i64>().ok()),
        );
        let base = match &turn {
            Some((conversation, turn)) => format!("/v1/sessions/{}/conversations/{conversation}/turns/{turn}/questions", session.id),
            None => format!("/v1/sessions/{}/questions", session.id),
        };
        let question = self.client.post::<_, jgt_core::Question>(&base, &QuestionRequest {
            kind: MessageKind::Question,
            prompt: args.question,
            options: args.options,
            meta: serde_json::Value::Null,
            timeout_secs: Some(timeout),
        }).await;
        let question = match question {
            Ok(q) => q,
            Err(e) => return tool_error(describe(&e)),
        };
        let answered = if turn.is_some() {
            let deadline = std::time::Instant::now() + Duration::from_secs(timeout + 2);
            loop {
                let result = self.client.get::<jgt_core::Question>(&format!("{base}/{}", question.id)).await;
                if !matches!(&result, Ok(q) if q.status == QuestionStatus::Pending)
                    || std::time::Instant::now() >= deadline
                {
                    break result;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        } else {
            self.client.get_long::<jgt_core::Question>(
                &format!("/v1/questions/{}/wait?timeout={}", question.id, timeout + 2),
                Duration::from_secs(timeout + 30),
            ).await
        };
        match answered {
            Ok(q) if q.status == QuestionStatus::Answered => ok(format!(
                "The user answered: {}",
                q.answer.unwrap_or_default()
            )),
            Ok(_) => ok(format!("The user did not answer within {timeout} seconds.")),
            Err(e) => tool_error(describe(&e)),
        }
    }

    #[tool(description = "For an independent-team worker: ask your coordinator a task question and wait for the answer. Use chat_ask only for decisions requiring the user.")]
    async fn worker_ask(&self, Parameters(args): Parameters<AskArgs>) -> Result<CallToolResult, McpError> {
        let session = match self.session(args.jgt_session.as_deref()).await { Ok(s) => s, Err(e) => return tool_error(e) };
        let task = match std::env::var(TASK_ENV) { Ok(t) if !t.trim().is_empty() => t, _ => return tool_error("worker_ask requires a task-bound worker") };
        let timeout = args.timeout_secs.unwrap_or(900).clamp(10, 3600);
        let request = WorkerQuestionRequest { task, question: args.question, timeout_secs: Some(timeout) };
        // A worker can start before its coordinator finishes recording the launch event.
        let mut attempts = 0;
        let q = loop {
            match self.client.post::<_, jgt_core::Question>(&format!("/v1/sessions/{}/worker-question", session.id), &request).await {
                Ok(q) => break q,
                Err(e) if describe(&e).contains("worker is not recorded on this task") && attempts < 10 => {
                    attempts += 1;
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                Err(e) => return tool_error(describe(&e)),
            }
        };
        match self.client.get_long::<jgt_core::Question>(&format!("/v1/worker-questions/{}/wait?timeout={}", q.id, timeout + 2), Duration::from_secs(timeout + 30)).await {
            Ok(q) if q.status == QuestionStatus::Answered => ok(format!("Coordinator answered: {}", q.answer.unwrap_or_default())),
            Ok(_) => ok(format!("Coordinator did not answer within {timeout} seconds; stop and report the blocker.")),
            Err(e) => tool_error(describe(&e)),
        }
    }

    #[tool(description = "Answer a question from one of your task workers using its question ID.")]
    async fn worker_answer(&self, Parameters(args): Parameters<WorkerAnswerArgs>) -> Result<CallToolResult, McpError> {
        let session = match self.session(args.jgt_session.as_deref()).await { Ok(s) => s, Err(e) => return tool_error(e) };
        if !session.is_coordinator() { return tool_error("only the coordinator can answer a worker question"); }
        let req = AnswerRequest { answer: args.answer };
        match self.client.post::<_, jgt_core::Question>(&format!("/v1/worker-questions/{}/answer", encode_query(&args.question_id)), &req).await {
            Ok(_) => ok("Answer sent to the worker."), Err(e) => tool_error(describe(&e)),
        }
    }

    #[tool(
        description = "Fetch messages the user sent from jg-team-dev that you have not received yet."
    )]
    async fn chat_inbox(
        &self,
        Parameters(args): Parameters<SessionOnlyArgs>,
    ) -> Result<CallToolResult, McpError> {
        let session = match self.session(args.jgt_session.as_deref()).await {
            Ok(s) => s,
            Err(e) => return tool_error(e),
        };
        match self
            .client
            .post::<_, MessagesResponse>(&format!("/v1/sessions/{}/take", session.id), &())
            .await
        {
            Ok(r) => ok(render_inbox(&r.messages)),
            Err(e) => tool_error(describe(&e)),
        }
    }

    #[tool(
        description = "Wait until the user sends a message from jg-team-dev, then return it (default 90 \
        seconds, so the call stays in the foreground). Use it when you have nothing left to do within this turn; \
        do not leave it running when your turn ends: messages that arrive between turns reach you automatically."
    )]
    async fn chat_wait(
        &self,
        Parameters(args): Parameters<WaitArgs>,
    ) -> Result<CallToolResult, McpError> {
        let session = match self.session(args.jgt_session.as_deref()).await {
            Ok(s) => s,
            Err(e) => return tool_error(e),
        };
        let timeout = args.timeout_secs.unwrap_or(90).clamp(1, 3600);
        // Claude Code may move a long call to the background and show its result only later: the
        // hub hands the messages out again until the PostToolUse hook of this call confirms them.
        let ack = if self.harness == Harness::ClaudeCode {
            "&ack=true"
        } else {
            ""
        };
        let result = self
            .client
            .get_long::<MessagesResponse>(
                &format!("/v1/sessions/{}/wait?timeout={timeout}{ack}", session.id),
                Duration::from_secs(timeout + 30),
            )
            .await;
        match result {
            Ok(r) if r.messages.is_empty() => {
                ok(format!("No message from the user in {timeout} seconds."))
            }
            Ok(r) => ok(render_inbox(&r.messages)),
            Err(e) => tool_error(describe(&e)),
        }
    }

    #[tool(
        description = "Show a short status line (what you are doing right now) in the jg-team-dev chat header. \
        An empty text clears it."
    )]
    async fn chat_status(
        &self,
        Parameters(args): Parameters<TextArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.patch(
            args.jgt_session.as_deref(),
            PatchSessionRequest {
            status_text: Some(args.text),
            ..Default::default()
            },
        )
        .await
    }

    #[tool(
        description = "Rename this session's chat box in jg-team-dev (a short title for the task)."
    )]
    async fn chat_set_title(
        &self,
        Parameters(args): Parameters<TextArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.patch(
            args.jgt_session.as_deref(),
            PatchSessionRequest {
                title: Some(args.text),
                ..Default::default()
            },
        )
            .await
    }

    // ── the Board ───────────────────────────────────────────────────────────

    /// The caller and its Board's workspace: a Coordinator's own folder, its Coordinator's for a
    /// worker.
    async fn board(&self, explicit: Option<&str>) -> Result<(Session, String), String> {
        let session = self.session(explicit).await?;
        let folder = match (&session.parent_id, session.is_coordinator()) {
            (Some(parent), false) => {
                let coordinator: Session = self
                    .client
                    .get(&format!("/v1/sessions/{parent}"))
                    .await
                    .map_err(|e| describe(&e))?;
                coordinator.cwd
            }
            _ => session.cwd.clone(),
        };
        let folder = folder.ok_or("This session has no folder, so it has no Board.")?;
        Ok((session, jgt_core::team::project_folder(&folder).to_string()))
    }

    /// The Coordinator's Board; non-coordinators get a clear error before the hub is asked.
    async fn coordinator_board(
        &self,
        explicit: Option<&str>,
    ) -> Result<(ActorRequest, String), String> {
        let (session, workspace) = self.board(explicit).await?;
        if !session.is_coordinator() {
            return Err(session.not_coordinator_error());
        }
        Ok((
            ActorRequest::Session {
                session: session.id,
            },
            workspace,
        ))
    }

    #[tool(
        description = "List this folder's Board in column order (Done left out unless include_done). \
        Filter with status: backlog, on_queue, blocked, working, testing, review, approved, to_commit, to_push, to_open_pr, to_merge or done."
    )]
    async fn task_list(
        &self,
        Parameters(args): Parameters<TaskListArgs>,
    ) -> Result<CallToolResult, McpError> {
        let (session, workspace) = match self.board(args.jgt_session.as_deref()).await {
            Ok(b) => b,
            Err(e) => return tool_error(e),
        };
        let status = match args.status.as_deref().map(parse_column).transpose() {
            Ok(s) => s,
            Err(e) => return tool_error(e),
        };
        let path = format!(
            "/v1/tasks?workspace={}&session={}",
            encode_query(&workspace),
            encode_query(&session.id)
        );
        match self.client.get::<TasksResponse>(&path).await {
            Ok(r) => {
                let tasks: Vec<Task> = r
                    .tasks
                    .into_iter()
                    .filter(|t| match status {
                        Some(s) => t.status == s,
                        None => args.include_done || t.status != TaskStatus::Done,
                    })
                    .collect();
                ok(render_tasks(&tasks))
            }
            Err(e) => tool_error(describe(&e)),
        }
    }

    #[tool(
        description = "Read a Board task: description, Details, results, round and log. Without key: the \
        task you were started on."
    )]
    async fn task_get(
        &self,
        Parameters(args): Parameters<TaskGetArgs>,
    ) -> Result<CallToolResult, McpError> {
        let (_, workspace) = match self.board(args.jgt_session.as_deref()).await {
            Ok(b) => b,
            Err(e) => return tool_error(e),
        };
        let key = args
            .key
            .filter(|k| !k.trim().is_empty())
            .or_else(|| std::env::var(TASK_ENV).ok());
        let Some(key) = key else {
            return tool_error("Name the task: key = \"JGT-12\" (you were not started on a task).");
        };
        let task = match self
            .client
            .get::<Task>(&task_path(&workspace, &key, ""))
            .await
        {
            Ok(t) => t,
            Err(e) => return tool_error(describe(&e)),
        };
        let mut text = show(&task);
        if let Some(round) = args.boundary_round {
            let path = format!("{}&round={round}", task_path(&workspace, &task.id, "/review-boundary"));
            match self.client.get::<ReviewBoundaryResponse>(&path).await {
                Ok(boundary) => text.push_str(&format!("\n## Review boundary\n{}\n", serde_json::to_string(&boundary).unwrap_or_default())),
                Err(e) => return tool_error(describe(&e)),
            }
        }
        if let Ok(r) = self
            .client
            .get::<TaskEventsResponse>(&task_path(&workspace, &task.id, "/events"))
            .await
        {
            if let Some(why) = review_skipped(&task, &r.events) {
                text.push_str(&format!("\n## Review: skipped ({why})\n"));
            }
            text.push_str("\n## Log\n");
            for e in r.events.iter().rev().take(20).rev() {
                text.push_str(&format!("- {}: {}\n", e.actor.label(), describe_event(e)));
            }
        }
        ok(text)
    }

    #[tool(
        description = "Coordinator only. Set task prerequisites (depends_on), release or reclaim a blocked task's WIP slot (dependency_paused), or write a task's Details (never the user's description), set or \
        clear Waiting for you, record the coder's or the reviewer's result, link its run and worktree, or set \
        or clear the display-only PR URL, pipeline status, and per-repository PR metadata. These display fields never authorize Done or Git operations."
    )]
    async fn task_update(
        &self,
        Parameters(args): Parameters<TaskUpdateArgs>,
    ) -> Result<CallToolResult, McpError> {
        let (actor, workspace) = match self.coordinator_board(args.jgt_session.as_deref()).await {
            Ok(b) => b,
            Err(e) => return tool_error(e),
        };
        let mut task = None;
        if let Some(value) = args.review_boundary {
            let boundary: jgt_core::ReviewBoundary = match serde_json::from_value(value) {
                Ok(boundary) => boundary,
                Err(e) => return tool_error(format!("review_boundary: {e}")),
            };
            let req = ReviewBoundaryRequest { actor: actor.clone(), boundary };
            if let Err(e) = self.client.post::<_, ReviewBoundaryResponse>(&task_path(&workspace, &args.key, "/review-boundary"), &req).await {
                return tool_error(describe(&e));
            }
            match self.client.get::<Task>(&task_path(&workspace, &args.key, "")).await {
                Ok(t) => task = Some(t),
                Err(e) => return tool_error(describe(&e)),
            }
        }
        let mut req = PatchTaskRequest::new(actor.clone());
        req.details = args.details;
        req.depends_on = args.depends_on;
        req.dependency_paused = args.dependency_paused;
        req.run_id = args.run_id;
        req.worktree = args.worktree;
        req.repository_prs = args.repository_prs.map(repository_pr_metadata);
        if let Err(e) = apply_pr_display_args(
            &mut req,
            args.pr_url,
            args.clear_pr_url,
            args.pipeline_status,
        ) {
            return tool_error(e);
        }
        req.waiting = match (args.waiting, args.clear_waiting) {
            (Some(w), _) => Some(Some(WaitingInput {
                reason: w.reason,
                question_id: w.question_id,
            })),
            (None, true) => Some(None),
            (None, false) => None,
        };
        if req.details.is_some()
            || req.depends_on.is_some()
            || req.dependency_paused.is_some()
            || req.waiting.is_some()
            || req.run_id.is_some()
            || req.worktree.is_some()
            || req.pr_url.is_some()
            || req.pipeline_status.is_some()
            || req.repository_prs.is_some()
        {
            match self
                .client
                .patch::<_, Task>(&task_path(&workspace, &args.key, ""), &req)
                .await
            {
                Ok(t) => task = Some(t),
                Err(e) => return tool_error(describe(&e)),
            }
        }
        for (test, review) in [(args.test_result, None), (None, args.review_result)] {
            if test.is_none() && review.is_none() {
                continue;
            }
            let req = ResultRequest {
                actor: actor.clone(),
                test: match test.map(serde_json::from_value).transpose() {
                    Ok(t) => t,
                    Err(e) => return tool_error(format!("test_result: {e}")),
                },
                review: match review.map(serde_json::from_value).transpose() {
                    Ok(r) => r,
                    Err(e) => return tool_error(format!("review_result: {e}")),
                },
            };
            match self
                .client
                .post::<_, Task>(&task_path(&workspace, &args.key, "/results"), &req)
                .await
            {
                Ok(t) => task = Some(t),
                Err(e) => return tool_error(describe(&e)),
            }
        }
        match task {
            Some(t) => ok(render_change(&t)),
            None => tool_error(
                "Nothing to change: pass details, depends_on, dependency_paused, waiting, clear_waiting, a result, run_id, worktree, pr_url, clear_pr_url or pipeline_status.",
            ),
        }
    }

    #[tool(
        description = "Coordinator only. Move a card in the active plan: backlog, on_queue, blocked, working, \
        testing, review, approved, to_commit, to_push, to_open_pr, to_merge or done. Use a specific reason when moving \
        to Blocked. The card's run closes and its WIP slot is released. Give reason 'cancel: <reason>' to \
        cancel and return an open card to Backlog. The answer lists the authorized Git steps \
        (commit, push, open_pr, merge_pr) and the task's branch. \
        Use reason 'review-only: <summary>' to complete a clean review-only task with a full approval \
        or return an eligible review-only task to Review. The hub checks the gates. Read the refusal \
        and the current task before taking any supported corrective action."
    )]
    async fn task_move(
        &self,
        Parameters(args): Parameters<TaskMoveArgs>,
    ) -> Result<CallToolResult, McpError> {
        let (actor, workspace) = match self.coordinator_board(args.jgt_session.as_deref()).await {
            Ok(b) => b,
            Err(e) => return tool_error(e),
        };
        let to = match parse_column(&args.to) {
            Ok(to) => to,
            Err(e) => return tool_error(e),
        };
        let req = MoveTaskRequest {
            actor,
            to,
            position: None,
            reason: args.reason,
        };
        match self
            .client
            .post::<_, MoveResponse>(&task_path(&workspace, &args.key, "/move"), &req)
            .await
        {
            Ok(r) => ok(render_move(&r)),
            Err(e) => tool_error(describe(&e)),
        }
    }

    #[tool(
        description = "Coordinator only. Create an implementation card in Backlog. Use parent for a \
        subtask or review follow-up. Activate the plan with its card keys before queueing the cards. \
        To include a new follow-up with an in-plan parent after activation, use run plan-add-follow-up."
    )]
    async fn task_create(
        &self,
        Parameters(args): Parameters<TaskCreateArgs>,
    ) -> Result<CallToolResult, McpError> {
        let (actor, workspace) = match self.coordinator_board(args.jgt_session.as_deref()).await {
            Ok(b) => b,
            Err(e) => return tool_error(e),
        };
        let parent_id = match &args.parent {
            Some(key) => match self
                .client
                .get::<Task>(&task_path(&workspace, key, ""))
                .await
            {
                Ok(t) => Some(t.id),
                Err(e) => return tool_error(describe(&e)),
            },
            None => None,
        };
        let req = CreateTaskRequest {
            actor: actor.clone(),
            workspace: workspace.clone(),
            title: args.title,
            description: args.description,
            priority: None,
            status: None,
            parent_id,
            depends_on: args.depends_on,
        };
        let task = match self.client.post::<_, Task>("/v1/tasks", &req).await {
            Ok(t) => t,
            Err(e) => return tool_error(describe(&e)),
        };
        if !args.queue {
            return ok(format!("{} created in Backlog.", task.key));
        }
        let req = MoveTaskRequest {
            actor,
            to: TaskStatus::OnQueue,
            position: None,
            reason: Some("subtask".into()),
        };
        match self
            .client
            .post::<_, MoveResponse>(&task_path(&workspace, &task.id, "/move"), &req)
            .await
        {
            Ok(r) => ok(format!(
                "{} created and queued. {}",
                r.task.key,
                render_change(&r.task)
            )),
            Err(e) => tool_error(format!(
                "{} created in Backlog, but not queued: {}",
                task.key,
                describe(&e)
            )),
        }
    }

    #[tool(
        description = "Coordinator only. Add a question, answer, link or comment to a task's activity log."
    )]
    async fn task_log(
        &self,
        Parameters(args): Parameters<TaskLogArgs>,
    ) -> Result<CallToolResult, McpError> {
        let (actor, workspace) = match self.coordinator_board(args.jgt_session.as_deref()).await {
            Ok(b) => b,
            Err(e) => return tool_error(e),
        };
        let kind = match args.kind.trim().to_lowercase().parse::<TaskEventKind>() {
            Ok(
                k @ (TaskEventKind::Question
                | TaskEventKind::Answer
                | TaskEventKind::Link
                | TaskEventKind::Comment),
            ) => k,
            _ => return tool_error("kind is one of: question, answer, link, comment."),
        };
        let req = TaskEventRequest {
            actor,
            kind,
            body: args.text,
            meta: serde_json::Value::Null,
        };
        match self
            .client
            .post::<_, TaskEvent>(&task_path(&workspace, &args.key, "/events"), &req)
            .await
        {
            Ok(_) => ok("Logged."),
            Err(e) => tool_error(describe(&e)),
        }
    }

    async fn patch(
        &self,
        explicit: Option<&str>,
        req: PatchSessionRequest,
    ) -> Result<CallToolResult, McpError> {
        let session = match self.session(explicit).await {
            Ok(s) => s,
            Err(e) => return tool_error(e),
        };
        match self
            .client
            .patch::<_, Session>(&format!("/v1/sessions/{}?source=agent", session.id), &req)
            .await
        {
            Ok(_) => ok("Updated."),
            Err(e) => tool_error(describe(&e)),
        }
    }
}

#[tool_handler]
impl ServerHandler for JgtMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                "jg-team-dev",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(INSTRUCTIONS)
    }
}

pub async fn run(harness: Harness) -> anyhow::Result<()> {
    let service = JgtMcp::new(harness).serve(rmcp::transport::stdio()).await?;
    service.waiting().await?;
    Ok(())
}

/// Why the Coordinator skipped the reviewer, when the card went past Review on a skip move:
/// the `review_skipped` of the move that took it there (whatever review the card still holds).
fn review_skipped<'a>(task: &Task, events: &'a [jgt_core::TaskEvent]) -> Option<&'a str> {
    if !task.status.is_past_review() {
        return None;
    }
    let column = |e: &jgt_core::TaskEvent, k: &str| {
        e.meta
            .get(k)
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<TaskStatus>().ok())
    };
    let entered = events
        .iter()
        .rev()
        .filter(|e| e.kind == jgt_core::TaskEventKind::Moved)
        .find(|e| {
            column(e, "to").is_some_and(|s| s.is_past_review())
                && !column(e, "from").is_some_and(|s| s.is_past_review())
    })?;
    entered.meta.get("review_skipped").and_then(|v| v.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_boundary_is_exposed_in_task_schemas() {
        let tools = JgtMcp::tool_router().list_all();
        for (name, field) in [("task_get", "boundary_round"), ("task_update", "review_boundary")] {
            let tool = tools.iter().find(|tool| tool.name == name).unwrap();
            assert!(tool.input_schema.get("properties").unwrap().get(field).is_some());
        }
    }

    #[test]
    fn review_scope_survives_mcp_result_serialization() {
        let value = serde_json::json!({"decision":"approved", "worker":"reviewer", "findings":[],
            "scope":{"kind":"fix_only", "reviewed":"fix since abc", "limitations":"rest not reviewed"}});
        let input: jgt_core::api::ReviewResultInput = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(input).unwrap(), value);
    }

    #[test]
    fn the_board_tools_are_listed() {
        let names: Vec<String> = JgtMcp::tool_router()
            .list_all()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        for tool in [
            "task_list",
            "task_get",
            "task_update",
            "task_move",
            "task_create",
            "task_log",
            "worker_ask",
            "worker_answer",
        ] {
            assert!(names.iter().any(|n| n == tool), "{tool} in {names:?}");
        }
        assert!(!names.iter().any(|n| n == "task_decide"));
    }

    #[test]
    fn task_update_schema_exposes_display_metadata() {
        let tools = JgtMcp::tool_router().list_all();
        let update = tools
            .iter()
            .find(|tool| tool.name == "task_update")
            .expect("task_update tool");
        let schema = serde_json::to_value(&update.input_schema).unwrap();
        let properties = schema["properties"].as_object().expect("tool properties");
        assert!(properties.contains_key("pr_url"));
        assert!(properties.contains_key("clear_pr_url"));
        assert!(properties.contains_key("repository_prs"));
        assert!(schema["$defs"]["RepositoryPrMetadataArg"]["properties"]["pr_url"].is_object());
        assert!(
            schema["$defs"]["RepositoryPrMetadataArg"]["properties"]["pipeline_status"].is_object()
        );
        assert_eq!(
            schema["$defs"]["PipelineStatusArg"]["enum"],
            serde_json::json!(["unknown", "pending", "passed", "failed"]),
            "{schema}"
        );
        let description = update.description.as_deref().unwrap_or("");
        assert!(
            description.contains("never authorize Done or Git operations"),
            "{description}"
        );
    }

    #[test]
    fn task_update_repository_prs_replace_clear_and_omit() {
        for (value, expected) in [
            (
                serde_json::json!({"api": {"pr_url": "https://example.test/pull/1", "pipeline_status": "passed"}, "web": {}}),
                Some(
                    serde_json::json!({"api": {"pr_url": "https://example.test/pull/1", "pipeline_status": "passed"}, "web": {"pr_url": null, "pipeline_status": "unknown"}}),
                ),
            ),
            (serde_json::json!({}), Some(serde_json::json!({}))),
            (serde_json::Value::Null, None),
        ] {
            let mut input = serde_json::json!({"key": "JGT-12"});
            if !value.is_null() {
                input["repository_prs"] = value;
            }
            let args: TaskUpdateArgs = serde_json::from_value(input).unwrap();
            let mut request = PatchTaskRequest::new(ActorRequest::Session {
                session: "coordinator".into(),
            });
            request.repository_prs = args.repository_prs.map(repository_pr_metadata);
            let body = serde_json::to_value(request).unwrap();
            assert_eq!(body.get("repository_prs"), expected.as_ref());
        }
    }

    #[test]
    fn task_update_rejects_invalid_repository_pr_metadata() {
        for value in [
            serde_json::json!({"api": {"pipeline_status": "complete"}}),
            serde_json::json!({"api": {"pipeline_status": null}}),
            serde_json::json!({"api": {"pr_url": 12}}),
            serde_json::json!(["api"]),
        ] {
            assert!(
                serde_json::from_value::<TaskUpdateArgs>(serde_json::json!({
                    "key": "JGT-12", "repository_prs": value
                }))
                .is_err()
            );
        }
    }

    #[test]
    fn task_update_accepts_display_fields_and_rejects_unknown_pipeline_status() {
        let args: TaskUpdateArgs = serde_json::from_value(serde_json::json!({
            "key": "JGT-12",
            "pr_url": "https://example.test/pull/12",
            "pipeline_status": "passed"
        }))
        .unwrap();
        assert_eq!(args.pr_url.as_deref(), Some("https://example.test/pull/12"));
        assert!(matches!(
            args.pipeline_status,
            Some(PipelineStatusArg::Passed)
        ));

        let invalid = serde_json::from_value::<TaskUpdateArgs>(serde_json::json!({
            "key": "JGT-12",
            "pipeline_status": "complete"
        }));
        assert!(invalid.is_err());
    }

    #[test]
    fn task_update_serializes_set_display_metadata_for_hub() {
        let args: TaskUpdateArgs = serde_json::from_value(serde_json::json!({
            "key": "JGT-12",
            "pr_url": "https://example.test/pull/12",
            "pipeline_status": "pending"
        }))
        .unwrap();
        let mut request = PatchTaskRequest::new(ActorRequest::Session {
            session: "coordinator".into(),
        });
        request.details = Some("keep this field".into());
        apply_pr_display_args(
            &mut request,
            args.pr_url,
            args.clear_pr_url,
            args.pipeline_status,
        )
        .unwrap();

        let body = serde_json::to_value(request).unwrap();
        assert_eq!(body["actor"]["kind"], "session");
        assert_eq!(body["pr_url"], "https://example.test/pull/12");
        assert_eq!(body["pipeline_status"], "pending");
        assert_eq!(body["details"], "keep this field");
    }

    #[test]
    fn task_update_serializes_clear_and_omission_distinctly() {
        let clear_args: TaskUpdateArgs =
            serde_json::from_value(serde_json::json!({ "key": "JGT-12", "clear_pr_url": true }))
                .unwrap();
        let mut clear_request = PatchTaskRequest::new(ActorRequest::Session {
            session: "coordinator".into(),
        });
        apply_pr_display_args(
            &mut clear_request,
            clear_args.pr_url,
            clear_args.clear_pr_url,
            clear_args.pipeline_status,
        )
        .unwrap();
        let clear_body = serde_json::to_value(clear_request).unwrap();
        assert!(clear_body["pr_url"].is_null());
        assert!(
            !clear_body
                .as_object()
                .unwrap()
                .contains_key("pipeline_status")
        );

        let omitted_args: TaskUpdateArgs =
            serde_json::from_value(serde_json::json!({ "key": "JGT-12" })).unwrap();
        let mut omitted_request = PatchTaskRequest::new(ActorRequest::Session {
            session: "coordinator".into(),
        });
        apply_pr_display_args(
            &mut omitted_request,
            omitted_args.pr_url,
            omitted_args.clear_pr_url,
            omitted_args.pipeline_status,
        )
        .unwrap();
        let omitted_body = serde_json::to_value(omitted_request).unwrap();
        assert!(!omitted_body.as_object().unwrap().contains_key("pr_url"));
        assert!(
            !omitted_body
                .as_object()
                .unwrap()
                .contains_key("pipeline_status")
        );
    }

    #[test]
    fn task_update_rejects_setting_and_clearing_pr_url_together() {
        let args: TaskUpdateArgs = serde_json::from_value(serde_json::json!({
            "key": "JGT-12",
            "pr_url": "https://example.test/pull/12",
            "clear_pr_url": true
        }))
        .unwrap();
        let mut request = PatchTaskRequest::new(ActorRequest::Session {
            session: "coordinator".into(),
        });
        let error = apply_pr_display_args(
            &mut request,
            args.pr_url,
            args.clear_pr_url,
            args.pipeline_status,
        )
        .unwrap_err();
        assert!(error.contains("cannot both be set"));
    }

    #[test]
    fn tasks_render_as_short_lines() {
        assert_eq!(render_tasks(&[]), "No tasks.");
        let mut a = Task::new("/w", 1, "fix navbar", TaskStatus::Review);
        a.priority = TaskPriority::High;
        a.review_rounds = 1;
        let b = Task::new("/w", 2, "later", TaskStatus::Backlog);
        assert_eq!(
            render_tasks(&[a.clone(), b]),
            "- JGT-1 [Review] fix navbar (high) · round 2/3\n- JGT-2 [Backlog] later"
        );
        assert_eq!(render_change(&a), "JGT-1 is in Review, round 2/3.");
        assert_eq!(
            task_path("/w", " JGT-1 ", "/move"),
            "/v1/tasks/JGT-1/move?workspace=%2Fw"
        );
    }

    #[test]
    fn render_move_shows_git_steps() {
        let a = Task::new("/w", 1, "fix navbar", TaskStatus::ToPush);
        let mut r = MoveResponse {
            task: a,
            coordinator: None,
            queued: false,
            git_steps: Vec::new(),
            branch: None,
        };
        assert_eq!(render_move(&r), "JGT-1 is in To push.");

        r.git_steps = vec!["commit".into()];
        assert_eq!(render_move(&r), "JGT-1 is in To push. Run now: commit.");

        r.task.status = TaskStatus::ToMerge;
        r.git_steps = vec!["commit".into(), "push".into(), "open_pr".into()];
        r.branch = Some("feat/jgt-1-fix-navbar".into());
        assert_eq!(
            render_move(&r),
            "JGT-1 is in To merge. Run now: commit, push, open_pr. Branch: feat/jgt-1-fix-navbar. Read the current auto-merge-PR policy and explicitly authorize merge in the Git-coder delivery brief when permitted."
        );

        // Waiting in a git column with nothing to run: the branch is still named.
        r.task.status = TaskStatus::ToCommit;
        r.git_steps.clear();
        assert_eq!(
            render_move(&r),
            "JGT-1 is in To commit. Branch: feat/jgt-1-fix-navbar."
        );

        // An answer from an older hub has no branch.
        let old: MoveResponse =
            serde_json::from_value(serde_json::json!({ "task": r.task, "git_steps": ["commit"] }))
                .unwrap();
        assert_eq!(old.branch, None);
    }

    #[test]
    fn task_list_includes_git_columns_by_default_and_filters() {
        let tasks = vec![
            Task::new("/w", 1, "backlog task", TaskStatus::Backlog),
            Task::new("/w", 2, "review task", TaskStatus::Review),
            Task::new("/w", 3, "commit task", TaskStatus::ToCommit),
            Task::new("/w", 4, "push task", TaskStatus::ToPush),
            Task::new("/w", 5, "pr task", TaskStatus::ToOpenPr),
            Task::new("/w", 7, "merge task", TaskStatus::ToMerge),
            Task::new("/w", 6, "done task", TaskStatus::Done),
        ];

        // Without filter (status = None, include_done = false), only Done is left out
        let default_view: Vec<&Task> = tasks
            .iter()
            .filter(|t| t.status != TaskStatus::Done)
            .collect();
        assert_eq!(default_view.len(), 6);
        assert!(
            default_view
                .iter()
                .any(|t| t.status == TaskStatus::ToCommit)
        );
        assert!(default_view.iter().any(|t| t.status == TaskStatus::ToMerge));
        assert!(default_view.iter().any(|t| t.status == TaskStatus::ToPush));
        assert!(
            default_view
                .iter()
                .any(|t| t.status == TaskStatus::ToOpenPr)
        );
        assert!(!default_view.iter().any(|t| t.status == TaskStatus::Done));

        // Filter by to_commit
        let filter_commit = parse_column("to_commit").unwrap();
        let commit_view: Vec<&Task> = tasks.iter().filter(|t| t.status == filter_commit).collect();
        assert_eq!(commit_view.len(), 1);
        assert_eq!(commit_view[0].key, "JGT-3");

        // Filter using alias "commit"
        let alias_commit = parse_column("commit").unwrap();
        let alias_view: Vec<&Task> = tasks.iter().filter(|t| t.status == alias_commit).collect();
        assert_eq!(alias_view.len(), 1);
        assert_eq!(alias_view[0].key, "JGT-3");

        // Filter using alias "pr"
        let alias_pr = parse_column("pr").unwrap();
        let pr_view: Vec<&Task> = tasks.iter().filter(|t| t.status == alias_pr).collect();
        assert_eq!(pr_view.len(), 1);
        assert_eq!(pr_view[0].key, "JGT-5");
    }

    #[test]
    fn tool_descriptions_mention_git_columns_and_routing() {
        let tools = JgtMcp::tool_router().list_all();
        let move_tool = tools
            .iter()
            .find(|t| t.name == "task_move")
            .expect("task_move tool");
        let desc = move_tool.description.as_deref().unwrap_or("");
        assert!(
            desc.contains("the active plan") && desc.contains("authorized Git steps"),
            "{desc}"
        );
        for col in [
            "backlog",
            "on_queue",
            "blocked",
            "working",
            "testing",
            "review",
            "to_commit",
            "to_push",
            "to_open_pr",
            "to_merge",
            "done",
        ] {
            assert!(
                desc.contains(col),
                "task_move description missing {col}: {desc}"
            );
        }

        let list_tool = tools
            .iter()
            .find(|t| t.name == "task_list")
            .expect("task_list tool");
        let desc = list_tool.description.as_deref().unwrap_or("");
        for col in [
            "backlog",
            "on_queue",
            "blocked",
            "working",
            "testing",
            "review",
            "to_commit",
            "to_push",
            "to_open_pr",
            "to_merge",
            "done",
        ] {
            assert!(
                desc.contains(col),
                "task_list description missing {col}: {desc}"
            );
        }
    }
}
