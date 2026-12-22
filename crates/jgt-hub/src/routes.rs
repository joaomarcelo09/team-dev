//! HTTP API (see PLAN.md §7).

mod launch_auth;
mod conversations;
pub(crate) use launch_auth::SandboxPeer;
use launch_auth::{RequestSession, SandboxOrigin, authorize_host, check_actor, denied, require_sandbox_token};

use crate::state::{HubError, SharedHub};
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use jgt_core::{Actor, Event, Harness, api::*};
use serde::Deserialize;
use std::{convert::Infallible, sync::atomic::Ordering, time::Duration};
use tokio::sync::broadcast::error::RecvError;

impl IntoResponse for HubError {
    fn into_response(self) -> Response {
        let (status, error) = match self {
            HubError::NotFound(what) => (StatusCode::NOT_FOUND, format!("{what} not found")),
            HubError::Gone(msg) => (StatusCode::GONE, msg),
            HubError::Conflict(msg) => (StatusCode::CONFLICT, msg),
            HubError::BadRequest(msg) => (StatusCode::BAD_REQUEST, msg),
            HubError::Forbidden(msg) => (StatusCode::FORBIDDEN, msg),
            HubError::Internal(e) => {
                tracing::error!("internal error: {e:#}");
                (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
            }
        };
        (status, Json(ErrorResponse { error })).into_response()
    }
}

type ApiResult<T> = Result<Json<T>, HubError>;

const MAX_WAIT_SECS: u64 = 3600;

#[derive(Deserialize)]
struct WaitQuery {
    timeout: Option<u64>,
    /// Hand the messages out unconfirmed until `/ack` (`chat_wait`).
    #[serde(default)]
    ack: bool,
}

impl WaitQuery {
    fn duration(&self, default: u64) -> Duration {
        Duration::from_secs(self.timeout.unwrap_or(default).min(MAX_WAIT_SECS))
    }
}

pub fn router(hub: SharedHub) -> Router {
    shared_routes(hub.clone())
        .route("/v1/workers/host-start", post(host_start).with_state(hub.clone()))
        .route("/v1/workers/dispatch", get(dispatch).with_state(hub.clone()))
        .route("/v1/sessions/{id}/terminal-attach", post(conversations::attach_terminal).with_state(hub.clone()))
        .layer(axum::middleware::from_fn_with_state(hub, authorize_host))
}

fn shared_routes(hub: SharedHub) -> Router {
    Router::new()
        .merge(conversations::routes())
        .route("/v1/health", get(health))
        .route("/v1/config", get(config))
        .route("/v1/config/reload", post(reload_config))
        .route("/v1/events", get(events))
        .route("/v1/resolve", get(resolve))
        .route("/v1/sessions", get(list_sessions))
        .route("/v1/sessions/register", post(register))
        .route("/v1/sessions/{id}", get(get_session).patch(patch_session).delete(delete_session))
        .route("/v1/workspaces", delete(delete_workspace))
        .route("/v1/sessions/{id}/claim-coordinator", post(claim_coordinator_handler))
        .route("/v1/sessions/{id}/state", post(set_state))
        .route("/v1/sessions/{id}/native-submit", post(native_submit))
        .route("/v1/sessions/{id}/end", post(end_session))
        .route("/v1/sessions/{id}/messages", get(list_messages).post(agent_message))
        .route("/v1/sessions/{id}/send", post(send))
        .route("/v1/sessions/{id}/relay", post(relay))
        .route("/v1/sessions/{id}/take", post(take))
        .route("/v1/sessions/{id}/wait", get(wait))
        .route("/v1/sessions/{id}/ack", post(ack))
        .route("/v1/sessions/{id}/read", post(read))
        .route("/v1/sessions/{id}/questions", post(ask))
        .route("/v1/sessions/{id}/worker-question", post(worker_question))
        .route("/v1/sessions/{id}/reconnect", post(reconnect))
        .route("/v1/sessions/{id}/reset", post(reset))
        .route("/v1/workers/start", post(start_worker))
        .route("/v1/questions/{id}", get(get_question))
        .route("/v1/questions/{id}/wait", get(wait_question))
        .route("/v1/questions/{id}/answer", post(answer))
        .route("/v1/worker-questions/{id}/wait", get(wait_worker_question))
        .route("/v1/worker-questions/{id}/answer", post(answer_worker_question))
        .route("/v1/pids/{pid}/pending", get(pending))
        .route("/v1/tasks", get(list_tasks).post(create_task))
        .route("/v1/execution-plan", post(execution_plan))
        .route("/v1/tasks/{id}", get(get_task).patch(patch_task).delete(delete_task))
        .route("/v1/tasks/{id}/pipeline", get(task_pipeline))
        .route("/v1/tasks/{id}/move", post(move_task))
        .route("/v1/tasks/{id}/results", post(task_results))
        .route("/v1/tasks/{id}/review-boundary", get(get_review_boundary).post(set_review_boundary))
        .route("/v1/tasks/{id}/events", get(task_events).post(task_event))
        .route("/v1/ui/presence", post(presence))
        .route("/v1/ui/focus", post(focus))
        .with_state(hub)
}

pub fn sandbox_router(hub: SharedHub) -> Router {
    shared_routes(hub.clone()).route("/v1/sandbox/git-policy", get(sandbox_git_policy).with_state(hub.clone())).layer(axum::middleware::from_fn_with_state(hub, require_sandbox_token))
}

async fn sandbox_git_policy(
    State(hub): State<SharedHub>,
    Extension(SandboxOrigin(launch, _)): Extension<SandboxOrigin>,
) -> ApiResult<SandboxGitPolicyResponse> {
    Ok(Json(hub.git_policy(&launch.project)?))
}

async fn health(State(hub): State<SharedHub>) -> ApiResult<HealthResponse> {
    Ok(Json(hub.health()?))
}

async fn config(State(hub): State<SharedHub>) -> Json<jgt_core::config::Config> {
    Json(hub.config())
}

async fn reload_config(State(hub): State<SharedHub>) -> ApiResult<jgt_core::config::Config> {
    Ok(Json(hub.reload_config_checked()?))
}

#[derive(Deserialize)]
struct ResolveQuery {
    pid: Option<i64>,
    harness: Option<Harness>,
    external_id: Option<String>,
}

async fn resolve(
    State(hub): State<SharedHub>,
    session: RequestSession,
    Query(q): Query<ResolveQuery>,
) -> ApiResult<jgt_core::Session> {
    if let Some(Extension(session)) = &session
        && q.external_id.is_none()
        && q.pid.is_some()
    {
        return Ok(Json(session.clone()));
    }
    let found = match (q.harness, q.external_id.as_deref(), q.pid) {
        (Some(h), Some(ext), _) => hub.db.session_by_external(h, ext)?,
        (_, _, Some(pid)) => hub.db.session_by_pid(pid)?,
        _ => {
            return Err(HubError::BadRequest(
                "pass pid, or harness and external_id".into(),
            ));
        }
    };
    let found = found.ok_or(HubError::NotFound("session"))?;
    if let Some(Extension(s)) = session
        && s.id != found.id
        && !(s.is_coordinator() && found.parent_id.as_deref() == Some(&s.id))
    {
        return Err(denied());
    }
    Ok(Json(found))
}

#[derive(Deserialize)]
struct ListQuery {
    #[serde(default)]
    archived: bool,
}

async fn list_sessions(
    State(hub): State<SharedHub>,
    origin: Option<Extension<SandboxOrigin>>,
    actor: RequestSession,
    Query(q): Query<ListQuery>,
) -> ApiResult<SessionsResponse> {
    let mut sessions = hub.db.sessions(q.archived)?;
    if origin.is_some_and(|Extension(origin)| origin.0.executor_parent.is_some()) {
        let Extension(actor) = actor.ok_or_else(denied)?;
        sessions.retain(|session| session.id == actor.id || session.parent_id.as_deref() == Some(&actor.id));
    }
    Ok(Json(SessionsResponse { sessions }))
}

async fn register(
    State(hub): State<SharedHub>,
    origin: Option<Extension<SandboxOrigin>>,
    peer: Option<Extension<axum::extract::ConnectInfo<SandboxPeer>>>,
    Json(mut req): Json<RegisterRequest>,
) -> ApiResult<jgt_core::Session> {
    let session = match origin {
        Some(Extension(SandboxOrigin(launch, sandbox))) => {
            if req
                .token
                .as_deref()
                .and_then(|t| jgt_core::sandbox_token::launch(hub.data_dir(), t))
                .is_none_or(|other| other.id != launch.id)
            {
                return Err(denied());
            }
            if launch.supervisor {
                let pid = peer.and_then(|Extension(info)| info.0.pid()).ok_or_else(denied)?;
                if sandbox || req.pid != Some(pid) {
                    return Err(denied());
                }
            }
            let registered = if sandbox {
                req.pid = req
                    .pid
                    .and_then(|pid| peer.and_then(|Extension(info)| info.0.host_ancestor(pid)));
                hub.register_sandbox(&req, &launch.project)
            } else {
                hub.register(&req)
            };
            if registered.is_err() && launch.parent.is_some() && launch.external_id.as_deref() == Some(&req.external_id) {
                hub.db.board::<_, rusqlite::Error>(|b| b.c.execute(
                    "UPDATE worker_dispatches SET registration_refused=COALESCE(registration_refused,?2)
                     WHERE launch=?1 AND registered IS NULL AND failed IS NULL",
                    rusqlite::params![launch.id, jgt_core::now_ms()]))?;
            }
            registered?
        }
        None if req.token.is_some() => return Err(denied()),
        None => hub.register_from_peer(&req, peer.and_then(|Extension(info)| info.0.pid()))?,
    };
    Ok(Json(session))
}

async fn get_session(
    State(hub): State<SharedHub>, origin: Option<Extension<SandboxOrigin>>, actor: RequestSession,
    Path(id): Path<String>,
) -> ApiResult<jgt_core::Session> {
    let session = hub.session(&id)?;
    if origin.is_some_and(|Extension(origin)| origin.0.executor_parent.is_some()) {
        let Extension(actor) = actor.ok_or_else(denied)?;
        if session.id != actor.id && session.parent_id.as_deref() != Some(&actor.id) {
            return Err(denied());
        }
    }
    Ok(Json(session))
}

#[derive(Deserialize)]
struct PatchQuery {
    /// `agent` when the agent itself renames the session (does not lock the title).
    source: Option<String>,
}

async fn patch_session(
    State(hub): State<SharedHub>,
    session: RequestSession,
    Path(id): Path<String>,
    Query(q): Query<PatchQuery>,
    Json(req): Json<PatchSessionRequest>,
) -> ApiResult<jgt_core::Session> {
    if let Some(Extension(session)) = &session
        && session.id != id
    {
        let child = hub.session(&id)?;
        let archive = PatchSessionRequest {
            archived: Some(true),
            ..Default::default()
        };
        if child.parent_id.as_deref() != Some(&session.id)
            || child.status.is_connected()
            || req != archive
        {
            return Err(denied());
        }
    }
    if session.is_none() && (req.run_secs.is_some() || req.cost_usd.is_some() || req.model.is_some()
        || req.effort.is_some() || req.tokens_in.is_some() || req.tokens_out.is_some())
        && launch_auth::requires_credential(&hub, &hub.session(&id)?) {
        return Err(denied());
    }
    let from_user = session.is_none() && q.source.as_deref() != Some("agent");
    Ok(Json(hub.patch(&id, &req, from_user)?))
}

async fn delete_session(State(hub): State<SharedHub>, Path(id): Path<String>) -> Result<StatusCode, HubError> {
    hub.delete(&id)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct WorkspaceQuery {
    folder: String,
}

async fn delete_workspace(
    State(hub): State<SharedHub>,
    Query(q): Query<WorkspaceQuery>,
) -> Result<StatusCode, HubError> {
    hub.delete_workspace(&q.folder)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn set_state(
    State(hub): State<SharedHub>,
    Path(id): Path<String>,
    Json(req): Json<StateRequest>,
) -> ApiResult<jgt_core::Session> {
    Ok(Json(hub.set_state(&id, &req)?))
}

async fn native_submit(
    State(hub): State<SharedHub>,
    actor: RequestSession,
    Path(id): Path<String>,
    Json(req): Json<SendRequest>,
) -> ApiResult<jgt_core::Message> {
    let session = hub.session(&id)?;
    if !session.is_coordinator() || !session.status.is_connected() {
        return Err(denied());
    }
    if actor.as_ref().is_some_and(|Extension(actor)| actor.id != id) {
        return Err(denied());
    }
    Ok(Json(hub.send_from_user(&id, &req.text)?))
}

async fn end_session(
    State(hub): State<SharedHub>,
    Path(id): Path<String>,
    Json(req): Json<EndRequest>,
) -> ApiResult<jgt_core::Session> {
    Ok(Json(hub.end(&id, &req)?))
}

async fn claim_coordinator_handler(
    State(hub): State<SharedHub>,
    Path(id): Path<String>,
) -> ApiResult<jgt_core::Session> {
    Ok(Json(hub.claim_coordinator(&id)?))
}

#[derive(Deserialize)]
struct MessagesQuery {
    before: Option<i64>,
    limit: Option<i64>,
}

async fn list_messages(
    State(hub): State<SharedHub>,
    Path(id): Path<String>,
    Query(q): Query<MessagesQuery>,
) -> ApiResult<MessagesResponse> {
    Ok(Json(MessagesResponse { messages: hub.messages(&id, q.before, q.limit.unwrap_or(200))? }))
}

async fn agent_message(
    State(hub): State<SharedHub>,
    Path(id): Path<String>,
    origin: Option<Extension<SandboxOrigin>>,
    Json(req): Json<AgentMessageRequest>,
) -> ApiResult<jgt_core::Message> {
    if let Some(Extension(origin)) = origin
        && origin.0.executor_parent.is_some()
    {
        let (conversation, turn, session) = hub.db.board::<_, rusqlite::Error>(|b| b.conversation_executor(&origin.0.id))?.ok_or_else(denied)?;
        if session != id || req.body.trim().is_empty() { return Err(denied()); }
        let target = hub.db.conversation(&conversation)?.ok_or_else(denied)?;
        if target.kind == "desktop" {
            let message = hub.db.desktop_agent_message(&conversation, turn, &id, &req)?.ok_or_else(denied)?;
            hub.emit_message(&message);
            hub.emit_session(&id);
            hub.bump();
            crate::notifier::message(&hub, &hub.session(&id)?, &message);
            return Ok(Json(message));
        }
        let message = hub.db.terminal_agent_message(&conversation, turn, &id, &req)?.ok_or_else(denied)?;
        if let (Some(conversation), Some(turn)) = (hub.db.conversation(&conversation)?, hub.db.conversation_turn(&conversation, turn)?) {
            hub.emit_turn(&conversation, &turn);
        }
        hub.bump();
        return Ok(Json(message));
    }
    Ok(Json(hub.agent_message(&id, &req)?))
}

async fn send(
    State(hub): State<SharedHub>,
    Path(id): Path<String>,
    Json(req): Json<SendRequest>,
) -> ApiResult<jgt_core::Message> {
    Ok(Json(hub.send_from_user(&id, &req.text)?))
}

async fn relay(
    State(hub): State<SharedHub>,
    session: RequestSession,
    origin: Option<Extension<SandboxOrigin>>,
    Path(id): Path<String>,
    Json(req): Json<RelayRequest>,
) -> ApiResult<jgt_core::Message> {
    if let Some(Extension(origin)) = origin.filter(|o| !o.1) {
        let external = origin.0.external_id.as_deref().ok_or_else(denied)?;
        let sender = req.from_session.as_deref().ok_or_else(denied)?;
        let worker = hub.db.session(sender)?;
        if sender != external && worker.as_ref().is_none_or(|s| s.external_id != external) { return Err(denied()); }
        let parent = origin.0.parent.as_deref().ok_or_else(denied)?;
        if parent != id {
            let old = hub.session(parent)?;
            let target = hub.session(&id)?;
            let workspace = old.sandbox_project.as_deref().or(old.cwd.as_deref()).ok_or_else(denied)?;
            if !old.is_retired() || !target.is_coordinator() || target.sandbox_project.as_deref().or(target.cwd.as_deref()) != Some(workspace)
                || hub.db.current_coordinator(workspace)?.is_none_or(|s| s.id != id) { return Err(denied()); }
        }
    } else if let Some(Extension(session)) = session {
        if req.from_session.as_deref() != Some(&session.id) || !hub.worker_can_relay(&session, &id)? { return Err(denied()); }
    } else if let Some(sender) = &req.from_session {
        let worker = hub.db.session(sender)?.ok_or_else(denied)?;
        let has_origin = hub.db.board::<_, rusqlite::Error>(|b| Ok(crate::db::conversations::worker_conversation_origin(b.c, &worker.external_id, &id)?.is_some()))?;
        if worker.sandbox_project.is_some() || has_origin || !hub.worker_can_relay(&worker, &id)? { return Err(denied()); }
    }
    Ok(Json(hub.relay(&id, &req)?))
}

async fn take(
    State(hub): State<SharedHub>,
    origin: Option<Extension<SandboxOrigin>>,
    Path(id): Path<String>,
) -> ApiResult<MessagesResponse> {
    if let Some(Extension(origin)) = origin
        && origin.0.executor_parent.is_some()
    {
        let (conversation, turn, _) = hub.db.board::<_, rusqlite::Error>(|b| b.conversation_executor(&origin.0.id))?.ok_or_else(denied)?;
        if conversation != format!("desktop:{id}") {
            return Ok(Json(MessagesResponse { messages: hub.db.take_terminal_worker_messages(&conversation, turn)? }));
        }
    }
    Ok(Json(MessagesResponse { messages: hub.take(&id)? }))
}

async fn wait(
    State(hub): State<SharedHub>,
    origin: Option<Extension<SandboxOrigin>>,
    Path(id): Path<String>,
    Query(q): Query<WaitQuery>,
) -> ApiResult<MessagesResponse> {
    let timeout = q.duration(300);
    let messages = if let Some(Extension(SandboxOrigin(launch, _))) = origin {
        hub.wait_messages_with(&id, timeout, q.ack, Some(&launch))
            .await?
    } else if q.ack {
        hub.wait_messages_unacked(&id, timeout).await?
    } else {
        hub.wait_messages(&id, timeout).await?
    };
    Ok(Json(MessagesResponse { messages }))
}

async fn ack(State(hub): State<SharedHub>, Path(id): Path<String>) -> Result<StatusCode, HubError> {
    hub.ack(&id)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn read(State(hub): State<SharedHub>, Path(id): Path<String>) -> Result<StatusCode, HubError> {
    hub.mark_read(&id)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn ask(
    State(hub): State<SharedHub>,
    Path(id): Path<String>,
    Json(req): Json<QuestionRequest>,
) -> ApiResult<jgt_core::Question> {
    Ok(Json(hub.ask(&id, &req)?))
}

async fn worker_question(
    State(hub): State<SharedHub>, session: RequestSession, Path(id): Path<String>,
    Json(req): Json<WorkerQuestionRequest>,
) -> ApiResult<jgt_core::Question> {
    let Some(Extension(worker)) = session else { return Err(denied()); };
    if worker.id != id { return Err(denied()); }
    Ok(Json(hub.ask_coordinator(&worker, &req)?))
}

async fn wait_worker_question(
    State(hub): State<SharedHub>, session: RequestSession, Path(id): Path<String>, Query(q): Query<WaitQuery>,
) -> ApiResult<jgt_core::Question> {
    let Some(Extension(worker)) = session else { return Err(denied()); };
    hub.worker_question_for(&worker, &id)?;
    Ok(Json(hub.wait_answer(&id, q.duration(900)).await?))
}

async fn answer_worker_question(
    State(hub): State<SharedHub>, session: RequestSession, origin: Option<Extension<SandboxOrigin>>, Path(id): Path<String>, Json(req): Json<AnswerRequest>,
) -> ApiResult<jgt_core::Question> {
    let Some(Extension(coordinator)) = session else { return Err(denied()); };
    let conversation = if let Some(Extension(origin)) = origin {
        hub.db.board::<_, rusqlite::Error>(|b| b.conversation_executor(&origin.0.id))?.map(|(conversation, _, _)| conversation)
    } else { None };
    Ok(Json(hub.answer_worker_question(&coordinator, conversation.as_deref(), &id, &req.answer)?))
}

async fn reconnect(
    State(hub): State<SharedHub>,
    Path(id): Path<String>,
    Json(req): Json<ReconnectRequest>,
) -> ApiResult<ReconnectTicket> {
    let ticket = hub.prepare_reconnect(&id, &req)?;
    if ticket.session.is_worker() {
        hub.reconnect_worker(&ticket, &req)?;
    }
    Ok(Json(ticket))
}

async fn reset(
    State(hub): State<SharedHub>,
    session: RequestSession,
    Path(id): Path<String>,
    Json(req): Json<ResetRequest>,
) -> ApiResult<ResetResponse> {
    if session.is_none_or(|Extension(s)| s.id != id) {
        return Err(denied());
    }
    Ok(Json(hub.reset_sandboxed(&id, &req).await?))
}

fn check_start(hub: &SharedHub, origin: &SandboxOrigin, session: &jgt_core::Session, req: &WorkerStartRequest) -> Result<(), HubError> {
    if session.id != req.parent || !session.is_coordinator()
        || jgt_core::sandbox_token::launch(hub.data_dir(), &req.token).is_none_or(|l| l.id != origin.0.id)
    {
        return Err(denied());
    }
    Ok(())
}

async fn start_worker(
    State(hub): State<SharedHub>,
    session: RequestSession,
    origin: Option<Extension<SandboxOrigin>>,
    Json(req): Json<WorkerStartRequest>,
) -> ApiResult<WorkerStartResponse> {
    let (Some(Extension(session)), Some(Extension(origin))) = (session, origin) else {
        return Err(denied());
    };
    check_start(&hub, &origin, &session, &req)?;
    Ok(Json(hub.start_worker(&req)?))
}

async fn host_start(
    State(hub): State<SharedHub>,
    session: RequestSession,
    origin: Option<Extension<SandboxOrigin>>,
    Json(req): Json<HostWorkerStart>,
) -> ApiResult<WorkerStartResponse> {
    let (Some(Extension(session)), Some(Extension(origin))) = (session, origin) else {
        return Err(denied());
    };
    check_start(&hub, &origin, &session, &req.request)?;
    if origin.1 || !origin.0.host || session.sandbox_project.is_some() {
        return Err(denied());
    }
    Ok(Json(hub.start_host_worker(&req, &session, &origin.0)?))
}

async fn dispatch(
    State(hub): State<SharedHub>,
    session: RequestSession,
    origin: Option<Extension<SandboxOrigin>>,
    peer: Option<Extension<axum::extract::ConnectInfo<SandboxPeer>>>,
    Query(query): Query<DispatchQuery>,
) -> ApiResult<DispatchDiagnostic> {
    let Some(Extension(origin)) = origin else {
        let pid = peer.and_then(|Extension(info)| info.0.pid()).ok_or_else(denied)?;
        return Ok(Json(hub.terminal_dispatch(pid, &query)?));
    };
    let Some(Extension(session)) = session else { return Err(denied()); };
    if origin.1 || !session.is_coordinator() || !session.status.is_connected() {
        return Err(denied());
    }
    Ok(Json(hub.dispatch_diagnostic(&origin.0, &session.id, &query)?))
}

async fn get_question(State(hub): State<SharedHub>, Path(id): Path<String>) -> ApiResult<jgt_core::Question> {
    if hub.is_worker_question(&id)? { return Err(denied()); }
    hub.db.question(&id)?.map(Json).ok_or(HubError::NotFound("question"))
}

async fn wait_question(
    State(hub): State<SharedHub>,
    Path(id): Path<String>,
    Query(q): Query<WaitQuery>,
) -> ApiResult<jgt_core::Question> {
    if hub.is_worker_question(&id)? { return Err(denied()); }
    Ok(Json(hub.wait_answer(&id, q.duration(300)).await?))
}

async fn answer(
    State(hub): State<SharedHub>,
    Path(id): Path<String>,
    Json(req): Json<AnswerRequest>,
) -> ApiResult<jgt_core::Question> {
    if hub.is_worker_question(&id)? { return Err(denied()); }
    Ok(Json(hub.answer(&id, &req.answer)?))
}

async fn pending(
    State(hub): State<SharedHub>,
    Path(pid): Path<i64>,
    Query(q): Query<WaitQuery>,
) -> ApiResult<PendingResponse> {
    Ok(Json(PendingResponse { sessions: hub.pending_for_pid(pid, q.duration(25)).await? }))
}

// ── board ───────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct TasksQuery {
    workspace: String,
    #[serde(default)]
    archived: bool,
    #[serde(default)]
    session: Option<String>,
}

async fn list_tasks(State(hub): State<SharedHub>, Query(q): Query<TasksQuery>) -> ApiResult<TasksResponse> {
    let actor = match q.session {
        Some(session) => Actor::Worker { session },
        None => Actor::User,
    };
    Ok(Json(TasksResponse { tasks: hub.tasks_for_actor(&q.workspace, q.archived, &actor)? }))
}

async fn create_task(
    State(hub): State<SharedHub>,
    session: RequestSession,
    Json(req): Json<CreateTaskRequest>,
) -> ApiResult<jgt_core::Task> {
    check_actor(&hub, session, &req.actor)?;
    Ok(Json(hub.create_task(&req)?))
}

async fn execution_plan(
    State(hub): State<SharedHub>,
    session: RequestSession,
    Json(req): Json<ExecutionPlanRequest>,
) -> ApiResult<ExecutionPlan> {
    check_actor(&hub, session, &req.actor)?;
    Ok(Json(hub.execution_plan(req)?))
}

/// `{id}` is a task id, or a key (`JGT-12`) with `?workspace=`.
#[derive(Deserialize)]
struct TaskQuery {
    workspace: Option<String>,
}

async fn get_task(
    State(hub): State<SharedHub>,
    Path(id): Path<String>,
    Query(q): Query<TaskQuery>,
) -> ApiResult<jgt_core::Task> {
    Ok(Json(hub.task(&id, q.workspace.as_deref())?))
}

#[derive(Deserialize)]
struct PipelineQuery {
    workspace: Option<String>,
    session: String,
}

async fn task_pipeline(
    State(hub): State<SharedHub>, session: RequestSession, Path(id): Path<String>,
    Query(q): Query<PipelineQuery>,
) -> ApiResult<TaskPipelineResponse> {
    let actor = ActorRequest::Session { session: q.session.clone() };
    check_actor(&hub, session, &actor)?;
    let task = hub.task(&id, q.workspace.as_deref())?;
    let caller = hub.session(&q.session)?;
    match hub.actor(&actor, &task.workspace)? {
        Actor::Coordinator { .. } => {}
        // Worker-start events carry the launcher's external ID, not the Hub session ID.
        Actor::Worker { .. } if caller.role.as_deref() == Some("git-coder")
            && caller.status.is_connected()
            && task.current_worker.as_deref() == Some(&caller.external_id) => {
            let parent = caller.parent_id.as_ref().ok_or_else(denied)?;
            let parent_actor = ActorRequest::Session { session: parent.clone() };
            if !matches!(hub.actor(&parent_actor, &task.workspace), Ok(Actor::Coordinator { .. })) {
                return Err(denied());
            }
            if !hub.session(parent)?.status.is_connected() || task.archived
                || task.status == jgt_core::TaskStatus::Done
            {
                return Err(denied());
            }
            let started = hub.task_events(&task.id, None)?.into_iter().rev().find(|event|
                matches!(event.kind, jgt_core::TaskEventKind::WorkerStarted | jgt_core::TaskEventKind::WorkerFinished)
                    && event.meta["worker"].as_str() == Some(&caller.external_id)
            );
            if !started.is_some_and(|event| event.kind == jgt_core::TaskEventKind::WorkerStarted
                && matches!(event.actor, Actor::Coordinator { session } if session == *parent))
            {
                return Err(denied());
            }
        }
        _ => return Err(denied()),
    }
    let observation = tokio::task::spawn_blocking(move || hub.task_pipeline_diagnostic(&task.id, None))
        .await.map_err(|e| HubError::Internal(e.into()))?;
    let (outcome, head) = match observation {
        Ok(result) => result,
        Err(reason) => return Ok(Json(TaskPipelineResponse::Blocked { reason: reason.into() })),
    };
    use jgt_core::pipeline::PipelineOutcome;
    Ok(Json(match outcome {
        PipelineOutcome::Passed => TaskPipelineResponse::Passed { head },
        PipelineOutcome::Failed(checks) => TaskPipelineResponse::Failed { checks: checks.into_iter().map(|c| jgt_core::pipeline::safe_check_label(&c.name).to_owned()).collect(), head },
        PipelineOutcome::Pending => TaskPipelineResponse::Pending { head },
        PipelineOutcome::NoChecks => TaskPipelineResponse::NoChecks { head },
        PipelineOutcome::Unavailable => TaskPipelineResponse::Unavailable,
        PipelineOutcome::Timeout => TaskPipelineResponse::Timeout { head },
    }))
}

async fn patch_task(
    State(hub): State<SharedHub>, session: RequestSession,
    Path(id): Path<String>,
    Query(q): Query<TaskQuery>,
    Json(req): Json<PatchTaskRequest>,
) -> ApiResult<jgt_core::Task> {
    check_actor(&hub, session, &req.actor)?;
    Ok(Json(hub.patch_task(&id, q.workspace.as_deref(), &req)?))
}

/// `?actor=user`, or `?session=<id>` for an agent (which the hub refuses: only the user deletes).
#[derive(Deserialize)]
struct DeleteTaskQuery {
    workspace: Option<String>,
    actor: Option<String>,
    session: Option<String>,
}

async fn delete_task(
    State(hub): State<SharedHub>,
    session: RequestSession,
    Path(id): Path<String>,
    Query(q): Query<DeleteTaskQuery>,
) -> Result<StatusCode, HubError> {
    let actor = match (q.actor.as_deref(), q.session) {
        (_, Some(session)) => ActorRequest::Session { session },
        (Some("user"), None) => ActorRequest::User,
        _ => return Err(HubError::BadRequest("pass ?actor=user or ?session=<id>".into())),
    };
    check_actor(&hub, session, &actor)?;
    hub.delete_task(&id, q.workspace.as_deref(), &actor)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn move_task(
    State(hub): State<SharedHub>, session: RequestSession,
    Path(id): Path<String>,
    Query(q): Query<TaskQuery>,
    Json(req): Json<MoveTaskRequest>,
) -> ApiResult<MoveResponse> {
    check_actor(&hub, session, &req.actor)?;
    Ok(Json(hub.move_task(&id, q.workspace.as_deref(), &req)?))
}

#[derive(Deserialize)]
struct BoundaryQuery {
    workspace: Option<String>,
    round: i64,
}

async fn get_review_boundary(
    State(hub): State<SharedHub>, Path(id): Path<String>, Query(q): Query<BoundaryQuery>,
) -> ApiResult<ReviewBoundaryResponse> {
    if q.round < 1 {
        return Err(HubError::BadRequest("round must be positive".into()));
    }
    let task = hub.task(&id, q.workspace.as_deref())?;
    let branch = hub.review_task_branch(&task)?;
    let (cycle, boundary) = hub.review_boundary(&id, q.workspace.as_deref(), q.round)?;
    Ok(Json(ReviewBoundaryResponse { task_id: task.id, branch, cycle, boundary }))
}

async fn set_review_boundary(
    State(hub): State<SharedHub>, session: RequestSession, Path(id): Path<String>,
    Query(q): Query<TaskQuery>, Json(req): Json<ReviewBoundaryRequest>,
) -> ApiResult<ReviewBoundaryResponse> {
    let task = hub.task(&id, q.workspace.as_deref())?;
    if jgt_core::sandbox::is_independent_in(hub.data_dir(), std::path::Path::new(&task.workspace))
        && !session.as_ref().is_some_and(|Extension(s)| s.is_coordinator()) {
        return Err(denied());
    }
    check_actor(&hub, session, &req.actor)?;
    hub.record_review_boundary(&id, q.workspace.as_deref(), &req.actor, &req.boundary)?;
    let (cycle, boundary) = hub.review_boundary(&id, q.workspace.as_deref(), req.boundary.round)?;
    let branch = hub.review_task_branch(&task)?;
    Ok(Json(ReviewBoundaryResponse { task_id: task.id, branch, cycle, boundary }))
}

async fn task_results(
    State(hub): State<SharedHub>,
    session: RequestSession,
    Path(id): Path<String>,
    Query(q): Query<TaskQuery>,
    Json(req): Json<ResultRequest>,
) -> ApiResult<jgt_core::Task> {
    if req.review.is_some() {
        let task = hub.task(&id, q.workspace.as_deref())?;
        if jgt_core::sandbox::is_independent_in(
            hub.data_dir(),
            std::path::Path::new(&task.workspace),
        ) && !session
            .as_ref()
            .is_some_and(|Extension(s)| s.is_coordinator())
        {
            return Err(denied());
        }
    }
    check_actor(&hub, session, &req.actor)?;
    Ok(Json(hub.record_results(
        &id,
        q.workspace.as_deref(),
        &req,
    )?))
}

async fn task_events(
    State(hub): State<SharedHub>,
    Path(id): Path<String>,
    Query(q): Query<TaskQuery>,
) -> ApiResult<TaskEventsResponse> {
    Ok(Json(TaskEventsResponse { events: hub.task_events(&id, q.workspace.as_deref())? }))
}

async fn task_event(
    State(hub): State<SharedHub>,
    session: RequestSession,
    Path(id): Path<String>,
    Query(q): Query<TaskQuery>,
    Json(req): Json<TaskEventRequest>,
) -> ApiResult<jgt_core::TaskEvent> {
    if let Some(Extension(s)) = &session
        && s.is_worker()
        && (req.meta.get("worker").and_then(|v| v.as_str()) != Some(&s.external_id)
            || req.meta.get("skill").and_then(|v| v.as_str()) != s.role.as_deref())
    {
        return Err(denied());
    }
    check_actor(&hub, session, &req.actor)?;
    Ok(Json(hub.add_task_event(
        &id,
        q.workspace.as_deref(),
        &req,
    )?))
}

async fn presence(State(hub): State<SharedHub>, Json(req): Json<PresenceRequest>) -> StatusCode {
    *hub.presence.lock().unwrap_or_else(|e| e.into_inner()) =
        crate::state::Presence { focused: req.focused, session_id: req.session_id };
    StatusCode::NO_CONTENT
}

#[derive(Deserialize)]
struct FocusRequest {
    session_id: Option<String>,
}

async fn focus(State(hub): State<SharedHub>, Json(req): Json<FocusRequest>) -> StatusCode {
    match req.session_id {
        Some(id) => crate::notifier::open_app(&hub, Some(&id)),
        None => hub.focus_ui(None),
    }
    StatusCode::NO_CONTENT
}

/// Newline-delimited JSON events for the desktop app, with a blank keep-alive line every
/// few seconds (which also lets the hub notice a closed app quickly).
async fn events(State(hub): State<SharedHub>) -> Response {
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, Infallible>>(256);
    let mut events = hub.subscribe();
    hub.ui_clients.fetch_add(1, Ordering::Relaxed);
    let hub_task = hub.clone();
    tokio::spawn(async move {
        let line = |event: &Event| {
            let mut bytes = serde_json::to_vec(event).unwrap_or_default();
            bytes.push(b'\n');
            Ok(Bytes::from(bytes))
        };
        let hello = Event::Hello { version: env!("CARGO_PKG_VERSION").to_string() };
        let mut alive = tx.send(line(&hello)).await.is_ok();
        let mut keepalive = tokio::time::interval(Duration::from_secs(5));
        while alive {
            tokio::select! {
                event = events.recv() => match event {
                    Ok(event) => alive = tx.send(line(&event)).await.is_ok(),
                    Err(RecvError::Lagged(n)) => tracing::warn!("event stream lagged by {n}"),
                    Err(RecvError::Closed) => break,
                },
                _ = keepalive.tick() => alive = tx.send(Ok(Bytes::from_static(b"\n"))).await.is_ok(),
            }
        }
        if hub_task.ui_clients.fetch_sub(1, Ordering::Relaxed) == 1 {
            *hub_task.presence.lock().unwrap_or_else(|e| e.into_inner()) = Default::default();
        }
    });
    let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
    Response::builder()
        .header("content-type", "application/x-ndjson")
        .header("cache-control", "no-cache")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db::Db, state::Hub};
    use jgt_core::{
        Harness, TaskStatus,
        api::{CreateTaskRequest, MoveTaskRequest, RegisterRequest},
        config::{Config, TeamType},
    };
    use std::path::Path;

    #[tokio::test]
    async fn task_listing_allows_plain_sessions_and_filters_independent_columns() {
        let workspace = std::env::temp_dir().join(format!("jgt-list-route-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&workspace);
        std::fs::create_dir_all(&workspace).unwrap();
        let workspace = workspace.to_string_lossy().into_owned();
        let data_dir = std::env::temp_dir().join(format!("jgt-list-route-data-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data_dir);
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::write(data_dir.join("config.toml"), toml::to_string(&Config::default()).unwrap()).unwrap();
        let hub = Hub::with_data_dir(
            Db::open(Path::new(":memory:")).unwrap(),
            Config::default(),
            data_dir.clone(),
        );
        jgt_core::registry::set_team_type(&data_dir, Path::new(&workspace), TeamType::Default).unwrap();
        let coordinator = hub
            .register(&RegisterRequest {
                harness: Harness::ClaudeCode,
                external_id: "route-list-coordinator".into(),
                cwd: Some(workspace.clone()),
                title: None,
                pid: None,
                transcript_path: None,
                source: Some("startup".into()),
                role: Some(jgt_core::COORDINATOR.into()),
                parent: None,
                token: None,
            })
            .unwrap();
        assert!(coordinator.is_coordinator());
        let plain_session = hub
            .register(&RegisterRequest {
                harness: Harness::ClaudeCode,
                external_id: "route-list-plain-session".into(),
                cwd: Some(workspace.clone()),
                title: None,
                pid: None,
                transcript_path: None,
                source: Some("startup".into()),
                role: None,
                parent: None,
                token: None,
            })
            .unwrap();
        assert!(!plain_session.is_coordinator());
        assert!(!plain_session.is_worker());

        let task = hub.create_task(&CreateTaskRequest {
            actor: ActorRequest::User, workspace: workspace.clone(), title: "pipeline".into(),
            description: String::new(), priority: None, status: None, parent_id: None,
            depends_on: Vec::new(),
        }).unwrap();
        let query = |session: &str| Query(PipelineQuery { workspace: Some(workspace.clone()), session: session.into() });
        let result = task_pipeline(State(hub.clone()), None, Path(task.id.clone()), query(&coordinator.id)).await.unwrap();
        assert!(matches!(result.0, TaskPipelineResponse::Blocked { .. }));
        assert!(matches!(task_pipeline(State(hub.clone()), None, Path(task.id.clone()), query(&plain_session.id)).await, Err(HubError::Forbidden(_))));
        assert!(matches!(task_pipeline(State(hub.clone()), None, Path("missing".into()), query(&coordinator.id)).await, Err(HubError::NotFound(_))));
        hub.delete_task(&task.id, None, &ActorRequest::User).unwrap();

        for (index, status) in [
            TaskStatus::ToCommit,
            TaskStatus::ToPush,
            TaskStatus::ToOpenPr,
            TaskStatus::ToMerge,
            TaskStatus::Done,
        ]
        .into_iter()
        .enumerate()
        {
            let task = hub
                .create_task(&CreateTaskRequest {
                    actor: ActorRequest::User,
                    workspace: workspace.clone(),
                    title: format!("task-{index}"),
                    description: String::new(),
                    priority: None,
                    status: None,
                    parent_id: None,
                    depends_on: Vec::new(),
                })
                .unwrap();
            hub.move_task(
                &task.id,
                None,
                &MoveTaskRequest { actor: ActorRequest::User, to: status, position: None, reason: None },
            )
            .unwrap();
        }

        let default = list_tasks(
            State(hub.clone()),
            Query(TasksQuery { workspace: workspace.clone(), archived: false, session: Some(plain_session.id.clone()) }),
        )
        .await
        .unwrap();
        assert_eq!(default.0.tasks.len(), 5);

        Config::default()
            .team
            .set_team_type_in(&data_dir, Path::new(&workspace), TeamType::Independent)
            .unwrap();
        let user = list_tasks(
            State(hub.clone()),
            Query(TasksQuery { workspace: workspace.clone(), archived: false, session: None }),
        )
        .await
        .unwrap();
        assert_eq!(user.0.tasks.len(), 5);
        let agent = list_tasks(
            State(hub),
            Query(TasksQuery { workspace: workspace.clone(), archived: false, session: Some(plain_session.id) }),
        )
        .await
        .unwrap();
        assert_eq!(agent.0.tasks.len(), 2);
        assert!(agent.0.tasks.iter().any(|task| task.status == TaskStatus::ToMerge));
        assert!(agent.0.tasks.iter().any(|task| task.status == TaskStatus::Done));
        assert!(agent.0.tasks.iter().all(|task| {
            !matches!(task.status, TaskStatus::ToCommit | TaskStatus::ToPush | TaskStatus::ToOpenPr)
        }));
        let _ = std::fs::remove_dir_all(&workspace);
        let _ = std::fs::remove_dir_all(&data_dir);
    }
}
