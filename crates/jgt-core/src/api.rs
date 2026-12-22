//! Request and response bodies of the hub HTTP API (see PLAN.md §7).

use crate::{
    config::{Git, GitAuthor, TeamType},
    model::*,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterRequest {
    pub harness: Harness,
    pub external_id: String,
    pub cwd: Option<String>,
    pub title: Option<String>,
    /// PID of the harness process (used for liveness checks and MCP routing).
    pub pid: Option<i64>,
    pub transcript_path: Option<String>,
    /// Why the session (re)started: startup, resume, clear, compact, …
    pub source: Option<String>,
    /// Team role from the `JGT_ROLE` environment variable set by `jg-team-dev start`.
    #[serde(default)]
    pub role: Option<String>,
    /// Hub id of the Coordinator that started this worker (`JGT_PARENT`).
    #[serde(default)]
    pub parent: Option<String>,
    /// Host-issued launch proof, echoed from the authenticated client during registration.
    #[serde(default)]
    pub token: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateRequest {
    pub status: SessionStatus,
    /// The final assistant text of the turn that just ended, if any.
    #[serde(default)]
    pub last_reply: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EndRequest {
    pub reason: String,
    /// The context is gone for good (the session can never be resumed).
    #[serde(default)]
    pub gone: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentMessageRequest {
    #[serde(default = "default_kind")]
    pub kind: MessageKind,
    pub body: String,
    #[serde(default)]
    pub meta: serde_json::Value,
}

fn default_kind() -> MessageKind {
    MessageKind::Text
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MessagesResponse {
    pub messages: Vec<Message>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Conversation {
    pub id: String,
    pub workspace: String,
    pub kind: String,
    pub session_id: Option<String>,
    pub created_at: i64,
    #[serde(default)]
    pub harness_thread: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationMemoryRequest {
    pub harness_thread: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationTurn {
    pub id: i64,
    pub conversation_id: String,
    pub status: String,
    pub acknowledged: bool,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationMessage {
    pub turn_id: Option<i64>,
    pub message: Message,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenConversationRequest {
    pub workspace: String,
    pub kind: String,
    #[serde(default)]
    pub allow_unsandboxed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationHistory {
    pub messages: Vec<ConversationMessage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationTurns {
    pub turns: Vec<ConversationTurn>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuestionRequest {
    pub kind: MessageKind,
    pub prompt: String,
    #[serde(default)]
    pub options: Vec<String>,
    #[serde(default)]
    pub meta: serde_json::Value,
    /// Seconds before the question expires (hub default when absent).
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnswerRequest {
    pub answer: String,
}

/// A task-bound worker question, answered by its own coordinator rather than the user.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerQuestionRequest {
    pub task: String,
    pub question: String,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingSession {
    pub id: String,
    pub external_id: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PendingResponse {
    pub sessions: Vec<PendingSession>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayRequest {
    /// The session the message comes from (a worker).
    pub from_session: Option<String>,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendRequest {
    pub text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PatchSessionRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listen: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived: Option<bool>,
    /// A worker's run finished: how long it took, and its cost when known. Set together.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_secs: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    /// A worker's model and effort (PRD H7).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// The tokens a finished worker's harness reported (PRD H8).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_in: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_out: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReconnectRequest {
    pub mode: ReconnectMode,
}

/// How a reconnecting client should start the agent again.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReconnectTicket {
    pub session: Session,
    /// The first prompt, when messages are waiting. The messages themselves are handed over
    /// by the agent's hooks/plugin once it is really running, so a crash cannot lose them.
    pub prompt: Option<String>,
}

/// A reset asked for by a Coordinator running inside a team sandbox. The hub checks `token`
/// against the host-side launch record and takes the project from it; the reported `cwd` is never
/// used to choose where the replacement starts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResetRequest {
    pub token: String,
    /// The summary file to hand over, relative to the project (or absolute inside it).
    #[serde(default)]
    pub summary: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResetResponse {
    /// The project the replacement Coordinator was started for.
    pub project: String,
    /// What was started, for the CLI to print.
    pub started: String,
}

/// An authenticated Coordinator asks the host to launch a worker in its project.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerStartRequest {
    pub token: String,
    /// Hub id of the Coordinator that starts the worker.
    pub parent: String,
    /// Our id for the worker: its Claude Code session id, the hub's `external_id`.
    pub session_id: String,
    /// Hub identity of the worker whose conversation is being continued.
    #[serde(default)]
    pub resume_worker: Option<String>,
    /// coder, reviewer, git-coder or spec-builder.
    pub skill: String,
    /// Short task title, as `worker-run --task`.
    pub task: String,
    /// The brief file, relative to the project (or absolute inside it).
    pub brief_file: String,
    /// Folder the worker works in (its worktree), relative to the project or absolute inside it.
    pub cwd: String,
    /// The run folder, relative to the project or absolute inside it.
    pub run_dir: String,
    /// Worktree name, for validation only: the folder in `cwd` is already prepared.
    #[serde(default)]
    pub worktree: Option<String>,
    #[serde(default)]
    pub task_id: Option<String>,
    #[serde(default)]
    pub review_round: Option<i64>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerStartResponse {
    #[serde(default)]
    pub generation: String,
    /// The project the worker was started for.
    pub project: String,
    /// The standard "Started …" line, for the sandboxed CLI to print.
    pub started: String,
}

#[derive(Serialize, Deserialize)]
pub struct HostWorkerStart {
    pub request: WorkerStartRequest,
    pub brief: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DispatchQuery {
    pub worker: String,
    pub generation: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct WorkerAccounting {
    pub starts: Vec<i64>,
    pub finishes: Vec<i64>,
    pub incomplete: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchDisposition {
    #[default]
    LegacyUnknown,
    PreStartFailure,
    Interrupted,
    ProcessIdentityChanged,
    Running,
    Completed,
    Indeterminate,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct DispatchDiagnostic {
    pub phases: Vec<(String, i64)>,
    pub failed: Option<i64>,
    pub worker: String,
    pub generation: Option<String>,
    pub coordinator: Option<String>,
    pub conversation: Option<String>,
    pub turn: Option<i64>,
    pub role: Option<String>,
    pub direct: Option<bool>,
    pub continuation: Option<String>,
    pub task: Option<String>,
    pub task_version: Option<i64>,
    pub cycle: Option<i64>,
    pub review_round: Option<i64>,
    pub snapshot: Option<i64>,
    pub run: Option<String>,
    pub created: Option<i64>,
    pub phase: String,
    pub failure: Option<String>,
    pub registration_refused: Option<i64>,
    pub supervisor_pid: Option<i64>,
    pub supervisor_start: Option<i64>,
    pub runner_pid: Option<i64>,
    pub runner_start: Option<i64>,
    pub harness_pid: Option<i64>,
    pub harness_start: Option<i64>,
    pub harness_status: Option<i32>,
    pub runner_status: Option<i32>,
    pub exited: Option<i64>,
    pub group_live: Option<bool>,
    pub reservation: String,
    pub session: Option<String>,
    pub session_status: Option<String>,
    pub registered: Option<i64>,
    pub board: WorkerAccounting,
    pub run_events: WorkerAccounting,
    pub disposition: DispatchDisposition,
    pub blockers: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PresenceRequest {
    pub focused: bool,
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionsResponse {
    pub sessions: Vec<Session>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthResponse {
    pub ok: bool,
    pub version: String,
    pub db_path: String,
    pub sessions: i64,
    pub connected: i64,
    pub ui_connected: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SandboxGitPolicyResponse {
    pub team_type: TeamType,
    pub git: Git,
    #[serde(default)]
    pub author: GitAuthor,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub error: String,
}

// ── board ───────────────────────────────────────────────────────────────────

/// Who sends a Board write. The hub resolves a session to the workspace's Coordinator or to a
/// worker (read-only); `user` is the desktop app, or the CLI run outside any agent session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ActorRequest {
    User,
    Session { session: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateTaskRequest {
    pub actor: ActorRequest,
    pub workspace: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<TaskPriority>,
    /// `backlog` (default) or `on_queue`; the Coordinator may only create in Backlog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<TaskStatus>,
    /// Id or key of the task this one belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// Existing prerequisite keys in the same workspace.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
}

/// The *Waiting for you* flag as a client sets it; the hub adds `since`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WaitingInput {
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question_id: Option<String>,
}

/// Changes to a task; absent fields stay. The hub checks scope for Coordinator edits.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PatchTaskRequest {
    pub actor: ActorRequest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<TaskPriority>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
    /// Replace the prerequisite list. An empty list clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depends_on: Option<Vec<String>>,
    /// Release or reacquire the WIP slot of a Working task blocked by a prerequisite.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dependency_paused: Option<bool>,
    /// `null` clears the flag; absent leaves it.
    #[serde(
        default,
        deserialize_with = "some_or_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub waiting: Option<Option<WaitingInput>>,
    /// Coordinator-managed display link; `null` clears it and omission leaves it unchanged.
    #[serde(
        default,
        deserialize_with = "some_or_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub pr_url: Option<Option<String>>,
    /// Coordinator-managed display state; use `unknown` when no status is available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipeline_status: Option<crate::PipelineStatus>,
    /// Replace all repository display metadata; an empty map clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository_prs: Option<std::collections::BTreeMap<String, crate::RepositoryPrMetadata>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
}

impl PatchTaskRequest {
    /// A request that changes nothing yet.
    pub fn new(actor: ActorRequest) -> Self {
        Self {
            actor,
            title: None,
            description: None,
            priority: None,
            details: None,
            depends_on: None,
            dependency_paused: None,
            waiting: None,
            pr_url: None,
            pipeline_status: None,
            repository_prs: None,
            run_id: None,
            worktree: None,
        }
    }
}

/// Tells a present `null` (`Some(None)`) from an absent field (`None`).
fn some_or_null<'de, D, T>(de: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(de).map(Some)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoveTaskRequest {
    pub actor: ActorRequest,
    pub to: TaskStatus,
    /// Index in the target column (default: the end).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoveResponse {
    pub task: Task,
    /// The Coordinator told about the move, for the caller to wake (`jgt_core::team::wake`).
    #[serde(default)]
    pub coordinator: Option<Session>,
    /// Whether the move put the task on the queue: with no `coordinator`, nobody will take it.
    #[serde(default)]
    pub queued: bool,
    #[serde(default)]
    pub git_steps: Vec<String>,
    /// The task's branch (`Git::branch_name`), set when there are `git_steps` or the task is in a
    /// git column.
    #[serde(default)]
    pub branch: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestResultInput {
    pub status: TestStatus,
    /// Hub id of the coder session.
    pub worker: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub failures: Vec<String>,
}

/// A finding as the reviewer reports it. `critical` is required on every finding, and a
/// critical finding needs a `category` (K17); the hub rejects anything else.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FindingInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub critical: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<FindingCategory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity: Option<String>,
    #[serde(default)]
    pub location: String,
    pub problem: String,
    #[serde(default)]
    pub required_action: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewResultInput {
    pub decision: ReviewDecision,
    /// Hub id of the reviewer session.
    pub worker: String,
    #[serde(default)]
    pub findings: Vec<FindingInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<ReviewScope>,
}

/// A commit boundary reported by the Coordinator.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewBoundaryRequest {
    pub actor: ActorRequest,
    pub boundary: crate::ReviewBoundary,
}

/// The current cycle and its boundary for a requested round.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewBoundaryResponse {
    pub task_id: String,
    pub branch: String,
    pub cycle: i64,
    pub boundary: Option<crate::ReviewBoundary>,
}

/// Records the test or the review of the current pass.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResultRequest {
    pub actor: ActorRequest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test: Option<TestResultInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<ReviewResultInput>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskEventRequest {
    pub actor: ActorRequest,
    /// `comment`, `question`, `answer`, `link`, `worker_started` or `worker_finished`.
    pub kind: TaskEventKind,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub meta: serde_json::Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TasksResponse {
    pub tasks: Vec<Task>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutionPlanRequest {
    pub actor: ActorRequest,
    pub workspace: String,
    #[serde(flatten)]
    pub action: ExecutionPlanAction,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ExecutionPlanAction {
    Show { run: Option<String> },
    Activate { run: String, tasks: Vec<String> },
    AddFollowUp { run: String, task: String },
    Finish { run: String, summary: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutionPlan {
    pub run: String,
    pub tasks: Vec<Task>,
    pub summary: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TaskEventsResponse {
    pub events: Vec<TaskEvent>,
}

/// Safe, task-bound CI observation.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TaskPipelineResponse {
    Passed { #[serde(default, skip_serializing_if = "Option::is_none")] head: Option<String> },
    Failed { checks: Vec<String>, #[serde(default, skip_serializing_if = "Option::is_none")] head: Option<String> },
    Pending { #[serde(default, skip_serializing_if = "Option::is_none")] head: Option<String> },
    NoChecks { #[serde(default, skip_serializing_if = "Option::is_none")] head: Option<String> },
    Unavailable,
    Blocked { reason: String },
    Timeout { #[serde(default, skip_serializing_if = "Option::is_none")] head: Option<String> },
}
