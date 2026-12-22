use super::{ApiResult, HubError, SharedHub, SandboxOrigin, denied};
use axum::{Extension, Json, Router, extract::{Path, Query, State}, routing::{get, post}};
use jgt_core::{Delivery, Direction, MessageKind, Question, api::{AnswerRequest, Conversation, ConversationHistory as History, ConversationMemoryRequest, ConversationTurn as Turn, ConversationTurns as Turns, OpenConversationRequest as OpenRequest, QuestionRequest, SendRequest}, config::TeamType};
use std::path::Path as FilePath;
use serde::Deserialize;

pub(super) fn routes() -> Router<SharedHub> {
    Router::new()
        .route("/v1/sessions/{id}/conversations", post(open))
        .route("/v1/sessions/{id}/conversations/next", get(next))
        .route("/v1/sessions/{id}/conversations/terminal-attached", get(terminal_attached))
        .route("/v1/sessions/{id}/conversations/reconcile", post(reconcile))
        .route("/v1/sessions/{id}/conversations/{conversation}", get(get_conversation))
        .route("/v1/sessions/{id}/conversations/{conversation}/memory", post(memory))
        .route("/v1/sessions/{id}/conversations/{conversation}/messages", get(history).post(send))
        .route("/v1/sessions/{id}/conversations/{conversation}/turns", get(turns))
        .route("/v1/sessions/{id}/conversations/{conversation}/activity", get(activity))
        .route("/v1/sessions/{id}/conversations/{conversation}/turns/{turn}/claim", post(claim))
        .route("/v1/sessions/{id}/conversations/{conversation}/turns/{turn}/input", get(input))
        .route("/v1/sessions/{id}/conversations/{conversation}/turns/{turn}/memory", post(turn_memory))
        .route("/v1/sessions/{id}/conversations/{conversation}/turns/{turn}/executor", post(executor))
        .route("/v1/sessions/{id}/conversations/{conversation}/turns/{turn}/ack", post(ack))
        .route("/v1/sessions/{id}/conversations/{conversation}/turns/{turn}/interrupt", post(interrupt))
        .route("/v1/sessions/{id}/conversations/{conversation}/turns/{turn}/reply", post(reply))
        .route("/v1/sessions/{id}/conversations/{conversation}/turns/{turn}/fail", post(fail))
        .route("/v1/sessions/{id}/conversations/{conversation}/turns/{turn}/failure", post(failure))
        .route("/v1/sessions/{id}/conversations/{conversation}/turns/{turn}/read", post(read))
        .route("/v1/sessions/{id}/conversations/{conversation}/turns/{turn}/questions", post(question))
        .route("/v1/sessions/{id}/conversations/{conversation}/turns/{turn}/workers", post(worker_origin))
        .route("/v1/sessions/{id}/conversations/{conversation}/turns/{turn}/questions/{question}", get(question_status))
        .route("/v1/sessions/{id}/conversations/{conversation}/turns/{turn}/questions/{question}/answer", post(answer))
}

async fn worker_origin(State(hub): State<SharedHub>, Extension(origin): Extension<SandboxOrigin>, Path((session,id,turn)): Path<(String,String,i64)>, Json(req): Json<SendRequest>) -> ApiResult<SendRequest> {
    let (conversation, active, owner) = hub.db.board::<_, rusqlite::Error>(|b| b.conversation_executor(&origin.0.id))?.ok_or_else(denied)?;
    if !origin.0.host || conversation != id || active != turn || owner != session || req.text.is_empty() || req.text.len() > 128 {
        return Err(denied());
    }
    let (token, launch) = jgt_core::sandbox_token::issue_launch(hub.data_dir(), &origin.0.project, Some("reporter"), Some(&session), Some(&req.text), false)
        .map_err(|_| HubError::Internal(anyhow::anyhow!("could not issue worker report credential")))?;
    if let Err(error) = hub.db.board(|b| {
        if b.conversation_executor(&origin.0.id)? != Some((id.clone(), turn, session.clone()))
            || b.c.query_row("SELECT EXISTS(SELECT 1 FROM worker_dispatches WHERE worker=?1)", [&req.text], |r| r.get::<_, bool>(0))?
        {
            return Err(denied());
        }
        b.c.execute("INSERT INTO worker_conversation_origins (launch_id,worker_external_id,coordinator_id,conversation_id,turn_id) VALUES (?1,?2,?3,?4,?5)", rusqlite::params![launch.id,req.text,session,id,turn])?;
        Ok(())
    }) {
        let _ = std::fs::remove_file(jgt_core::sandbox_token::file(hub.data_dir(), &token));
        return Err(error);
    }
    Ok(Json(SendRequest { text: token }))
}

fn supervisor(origin: &SandboxOrigin) -> Result<(), HubError> {
    if !origin.0.supervisor || origin.1 { return Err(denied()); }
    Ok(())
}

async fn terminal_attached(State(hub): State<SharedHub>, Extension(origin): Extension<SandboxOrigin>, Path(session): Path<String>) -> ApiResult<bool> {
    supervisor(&origin)?;
    workspace(&hub, &session)?;
    Ok(Json(hub.has_attached_terminal(&session)))
}

async fn next(State(hub): State<SharedHub>, Extension(origin): Extension<SandboxOrigin>, Path(session): Path<String>) -> ApiResult<Option<Turn>> {
    supervisor(&origin)?;
    let workspace = workspace(&hub, &session)?;
    Ok(Json(hub.db.next_workspace_turn(&workspace)?))
}

async fn reconcile(State(hub): State<SharedHub>, Extension(origin): Extension<SandboxOrigin>, Path(session): Path<String>) -> Result<axum::http::StatusCode, HubError> {
    supervisor(&origin)?;
    let workspace = workspace(&hub, &session)?;
    hub.db.reconcile_workspace(Some(&workspace))?;
    hub.bump();
    Ok(axum::http::StatusCode::NO_CONTENT)
}

async fn get_conversation(State(hub): State<SharedHub>, Path((session,id)): Path<(String,String)>) -> ApiResult<Conversation> {
    Ok(Json(authorized(&hub, &session, &id)?))
}

fn workspace(hub: &SharedHub, session_id: &str) -> Result<String, HubError> {
    let session = hub.session(session_id)?;
    if !session.is_coordinator() || !session.status.accepts_messages() {
        return Err(denied());
    }
    let cwd = session.cwd.as_deref().ok_or_else(denied)?;
    let path = FilePath::new(cwd).canonicalize().map_err(|_| denied())?;
    let project = jgt_core::registry::project_root(hub.data_dir(), &path).map_err(|_| denied())?;
    let mode = jgt_core::registry::registered_team_type(hub.data_dir(), &project).map_err(|_| denied())?;
    if let Some(origin) = session.sandbox_project.as_deref() {
        if FilePath::new(origin) != project { return Err(denied()); }
    } else if mode == Some(TeamType::Independent) {
        return Err(denied());
    }
    let mut current = None;
    for candidate in hub.db.sessions(true)? {
        if !candidate.is_coordinator() || !candidate.status.accepts_messages() { continue; }
        let Some(cwd) = candidate.cwd.as_deref() else { continue; };
        let Ok(path) = FilePath::new(cwd).canonicalize() else { continue; };
        let Ok(owner) = jgt_core::registry::project_root(hub.data_dir(), &path) else { continue; };
        if owner == project && current.as_ref().is_none_or(|s: &jgt_core::Session| (candidate.created_at, &candidate.id) > (s.created_at, &s.id)) {
            current = Some(candidate);
        }
    }
    if current.as_ref().is_none_or(|s| s.id != session_id) { return Err(denied()); }
    Ok(project.to_string_lossy().into_owned())
}

fn authorized(hub: &SharedHub, session: &str, id: &str) -> Result<Conversation, HubError> {
    let workspace = workspace(hub, session)?;
    let conversation = hub.db.conversation(id)?.ok_or(HubError::NotFound("conversation"))?;
    if conversation.workspace != workspace || (conversation.kind == "desktop" && conversation.session_id.as_deref() != Some(session)) {
        return Err(denied());
    }
    Ok(conversation)
}

fn scoped_turn(hub: &SharedHub, session: &str, id: &str, turn: i64) -> Result<Conversation, HubError> {
    let conversation = authorized(hub, session, id)?;
    if hub.db.conversation_turn(id, turn)?.is_none() { return Err(HubError::NotFound("turn")); }
    Ok(conversation)
}

async fn open(State(hub): State<SharedHub>, Path(id): Path<String>, Json(req): Json<OpenRequest>) -> ApiResult<Conversation> {
    let (conversation, _) = open_conversation(&hub, &id, req)?;
    Ok(Json(conversation))
}

pub(super) async fn attach_terminal(
    State(hub): State<SharedHub>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<super::SandboxPeer>,
    Path(id): Path<String>,
    Json(req): Json<OpenRequest>,
) -> ApiResult<Conversation> {
    if req.kind != "terminal" { return Err(denied()); }
    let pid = peer.pid().ok_or_else(denied)?;
    let (conversation, mode) = open_conversation(&hub, &id, req)?;
    hub.attach_terminal(pid, id, &conversation, mode)?;
    Ok(Json(conversation))
}

fn open_conversation(hub: &SharedHub, id: &str, req: OpenRequest) -> Result<(Conversation, Option<TeamType>), HubError> {
    if req.kind != "desktop" && req.kind != "terminal" { return Err(HubError::BadRequest("kind must be desktop or terminal".into())); }
    let owner = workspace(hub, id)?;
    let requested = FilePath::new(&req.workspace).canonicalize().map_err(|_| denied())?;
    let requested = jgt_core::registry::project_root(hub.data_dir(), &requested).map_err(|_| denied())?;
    if requested != FilePath::new(&owner) { return Err(denied()); }
    let mode = jgt_core::registry::registered_team_type(hub.data_dir(), &requested).map_err(|_| denied())?;
    if req.kind == "terminal" && mode != Some(TeamType::Independent)
        && jgt_core::registry::independent_only(hub.data_dir()).map_err(|_| denied())?
    {
        return Err(HubError::Forbidden("terminal chat requires an Independent workspace".into()));
    }
    if req.kind == "terminal" && !req.allow_unsandboxed && mode != Some(TeamType::Independent) {
        return Err(HubError::Forbidden("pass --allow-unsandboxed to attach to a Default team".into()));
    }
    Ok((hub.db.open_conversation(&owner, id, &req.kind)?, mode))
}

#[derive(Deserialize)]
struct HistoryQuery {
    before: Option<i64>,
    limit: Option<i64>,
}

async fn history(State(hub): State<SharedHub>, Path((session,id)): Path<(String,String)>, Query(query): Query<HistoryQuery>) -> ApiResult<History> {
    let conversation = authorized(&hub, &session, &id)?;
    let limit = query.limit.unwrap_or(200).clamp(1, 1000);
    let messages = if conversation.kind == "desktop" { hub.db.desktop_messages(&session,&id,query.before,limit)? } else { hub.db.terminal_messages(&id,query.before,limit)? };
    Ok(Json(History { messages }))
}

async fn memory(State(hub): State<SharedHub>, Extension(origin): Extension<SandboxOrigin>, Path((session,id)): Path<(String,String)>, Json(req): Json<ConversationMemoryRequest>) -> ApiResult<Conversation> {
    supervisor(&origin)?;
    authorized(&hub, &session, &id)?;
    if req.harness_thread.as_ref().is_some_and(|thread| thread.trim().is_empty() || thread.len() > 512) {
        return Err(HubError::BadRequest("invalid harness conversation id".into()));
    }
    hub.db.set_conversation_memory(&id, req.harness_thread.as_deref())?;
    Ok(Json(hub.db.conversation(&id)?.ok_or(HubError::NotFound("conversation"))?))
}

async fn turn_memory(
    State(hub): State<SharedHub>,
    Extension(origin): Extension<SandboxOrigin>,
    Path((session,id,turn)): Path<(String,String,i64)>,
    Json(req): Json<ConversationMemoryRequest>,
) -> ApiResult<Conversation> {
    supervisor(&origin)?;
    scoped_turn(&hub, &session, &id, turn)?;
    if req.harness_thread.as_ref().is_some_and(|thread| thread.trim().is_empty() || thread.len() > 512) {
        return Err(HubError::BadRequest("invalid harness conversation id".into()));
    }
    if !hub.db.set_turn_memory(&id, turn, &origin.0.id, req.harness_thread.as_deref())? {
        return Err(HubError::Conflict("turn is not running".into()));
    }
    Ok(Json(hub.db.conversation(&id)?.ok_or(HubError::NotFound("conversation"))?))
}

async fn activity(State(hub): State<SharedHub>, Path((session,id)): Path<(String,String)>) -> ApiResult<Turns> {
    let conversation = authorized(&hub, &session, &id)?;
    Ok(Json(Turns { turns: hub.db.workspace_activity(&conversation.workspace)? }))
}

async fn turns(State(hub): State<SharedHub>, Path((session,id)): Path<(String,String)>) -> ApiResult<Turns> {
    authorized(&hub, &session, &id)?;
    Ok(Json(Turns { turns: hub.db.conversation_turns(&id)? }))
}

async fn send(State(hub): State<SharedHub>, Path((session,id)): Path<(String,String)>, Json(req): Json<SendRequest>) -> ApiResult<Turn> {
    let conversation = authorized(&hub, &session, &id)?;
    if req.text.trim().is_empty() { return Err(HubError::BadRequest("message is empty".into())); }
    let turn = if conversation.kind == "desktop" {
        let message = hub.db.insert_message(&session, Direction::ToAgent, MessageKind::Text, &req.text, &serde_json::Value::Null, Delivery::Queued)?;
        hub.emit_message(&message);
        hub.emit_session(&session);
        hub.db.turn_for_legacy_message(&id, message.id)?.ok_or(HubError::NotFound("turn"))?
    } else { hub.db.terminal_send(&id, &session, &req.text)? };
    hub.emit_turn(&conversation, &turn);
    hub.bump();
    crate::monitor::wake(hub.session(&session)?);
    Ok(Json(turn))
}

async fn claim(State(hub): State<SharedHub>, Extension(origin): Extension<SandboxOrigin>, Path((session,id,turn)): Path<(String,String,i64)>) -> ApiResult<Turn> {
    supervisor(&origin)?;
    let conversation = scoped_turn(&hub, &session, &id, turn)?;
    if !hub.db.claim_workspace_turn(&id, turn, Some(&origin.0.id))? { return Err(HubError::Conflict("turn is not next in the workspace queue".into())); }
    let turn = hub.db.conversation_turn(&id, turn)?.ok_or(HubError::NotFound("turn"))?;
    if conversation.kind == "desktop" {
        if let Some(message) = hub.db.desktop_claim_message(&id, turn.id)? {
            hub.emit_message(&message);
        }
        hub.emit_session(&session);
    }
    hub.emit_turn(&conversation, &turn);
    hub.bump();
    Ok(Json(turn))
}

async fn input(State(hub): State<SharedHub>, Path((session,id,turn)): Path<(String,String,i64)>) -> ApiResult<SendRequest> {
    let conversation = scoped_turn(&hub, &session, &id, turn)?;
    let text = if conversation.kind == "desktop" { hub.db.desktop_input(&id, turn)? } else { hub.db.terminal_input(&id, turn)? }.ok_or(HubError::NotFound("turn input"))?;
    Ok(Json(SendRequest { text }))
}

async fn executor(State(hub): State<SharedHub>, Path((session,id,turn)): Path<(String,String,i64)>, Extension(origin): Extension<SandboxOrigin>) -> ApiResult<serde_json::Value> {
    supervisor(&origin)?;
    scoped_turn(&hub, &session, &id, turn)?;
    let coordinator = hub.sandbox_session(&origin.0)?;
    if coordinator.id != session || origin.0.executor_parent.is_some() { return Err(denied()); }
    let (token, launch) = jgt_core::sandbox_token::issue_conversation_executor(hub.data_dir(), &origin.0, &coordinator.external_id)
        .map_err(|error| HubError::Internal(anyhow::anyhow!(error)))?;
    if let Err(error) = hub.db.board(|board| board.reserve_conversation_executor(&launch, &origin.0, &coordinator, &id, turn)) {
        let _ = std::fs::remove_file(jgt_core::sandbox_token::file(hub.data_dir(), &token));
        return Err(error);
    }
    Ok(Json(serde_json::json!({ "token": token })))
}

async fn ack(State(hub): State<SharedHub>, Path((session,id,turn)): Path<(String,String,i64)>) -> ApiResult<Turn> {
    scoped_turn(&hub, &session, &id, turn)?;
    if !hub.db.ack_turn(&id, turn)? { return Err(HubError::Conflict("turn is not running".into())); }
    Ok(Json(hub.db.conversation_turn(&id, turn)?.ok_or(HubError::NotFound("turn"))?))
}

async fn interrupt(State(hub): State<SharedHub>, Extension(origin): Extension<SandboxOrigin>, Path((session,id,turn)): Path<(String,String,i64)>) -> ApiResult<Turn> {
    supervisor(&origin)?;
    let conversation = scoped_turn(&hub, &session, &id, turn)?;
    if !hub.db.interrupt_turn(&id, turn)? { return Err(HubError::Conflict("turn is not running".into())); }
    let turn = hub.db.conversation_turn(&id, turn)?.ok_or(HubError::NotFound("turn"))?;
    hub.emit_turn(&conversation, &turn);
    hub.bump();
    Ok(Json(turn))
}

async fn reply(State(hub): State<SharedHub>, Extension(origin): Extension<SandboxOrigin>, Path((session,id,turn)): Path<(String,String,i64)>, Json(req): Json<SendRequest>) -> ApiResult<Turn> {
    supervisor(&origin)?;
    let conversation = scoped_turn(&hub, &session, &id, turn)?;
    if req.text.trim().is_empty() { return Err(HubError::BadRequest("message is empty".into())); }
    let done = if conversation.kind == "desktop" { hub.db.desktop_reply(&id,turn,&session,&req.text)? } else { hub.db.terminal_reply(&id,turn,&session,&req.text)? };
    if !done { return Err(HubError::Conflict("turn is not running".into())); }
    if conversation.kind == "desktop" {
        if let Some(message) = hub.db.messages(&session, None, 1)?.into_iter().next() { hub.emit_message(&message); }
        hub.emit_session(&session);
    }
    let turn = hub.db.conversation_turn(&id, turn)?.ok_or(HubError::NotFound("turn"))?;
    hub.emit_turn(&conversation, &turn);
    hub.bump();
    Ok(Json(turn))
}

async fn fail(State(hub): State<SharedHub>, Path((session,id,turn)): Path<(String,String,i64)>) -> ApiResult<Turn> {
    let conversation = scoped_turn(&hub, &session, &id, turn)?;
    if !hub.db.fail_conversation_turn(&id, turn)? { return Err(HubError::Conflict("turn is already finished".into())); }
    let turn = hub.db.conversation_turn(&id, turn)?.ok_or(HubError::NotFound("turn"))?;
    hub.emit_turn(&conversation, &turn);
    hub.emit_session(&session);
    hub.bump();
    Ok(Json(turn))
}

async fn failure(State(hub): State<SharedHub>, Extension(origin): Extension<SandboxOrigin>, Path((session,id,turn)): Path<(String,String,i64)>, Json(req): Json<SendRequest>) -> ApiResult<Turn> {
    supervisor(&origin)?;
    let conversation = scoped_turn(&hub, &session, &id, turn)?;
    if req.text.trim().is_empty() { return Err(HubError::BadRequest("failure text is required".into())); }
    let done = if conversation.kind == "desktop" {
        hub.db.desktop_outcome(&id, turn, &session, &req.text, false)?
    } else {
        hub.db.terminal_failure(&id, turn, &session, &req.text)?
    };
    if !done { return Err(HubError::Conflict("turn is not running".into())); }
    if conversation.kind == "desktop" {
        if let Some(message) = hub.db.messages(&session, None, 1)?.into_iter().next() { hub.emit_message(&message); }
        hub.emit_session(&session);
    }
    let turn = hub.db.conversation_turn(&id, turn)?.ok_or(HubError::NotFound("turn"))?;
    hub.emit_turn(&conversation, &turn);
    hub.bump();
    Ok(Json(turn))
}

async fn read(State(hub): State<SharedHub>, Path((session,id,turn)): Path<(String,String,i64)>) -> Result<axum::http::StatusCode, HubError> {
    let conversation = scoped_turn(&hub, &session, &id, turn)?;
    if conversation.kind == "desktop" {
        hub.db.desktop_read(&id,turn,&session)?;
        hub.emit_session(&session);
    } else {
        hub.db.terminal_read(&id,turn)?;
    }
    hub.bump();
    Ok(axum::http::StatusCode::NO_CONTENT)
}

async fn question(State(hub): State<SharedHub>, Path((session,id,turn)): Path<(String,String,i64)>, Json(req): Json<QuestionRequest>) -> ApiResult<Question> {
    let conversation = scoped_turn(&hub, &session, &id, turn)?;
    hub.require_planning_for_question(&hub.session(&session)?)?;
    if !matches!(req.kind, MessageKind::Question | MessageKind::Permission) || req.prompt.trim().is_empty() { return Err(HubError::BadRequest("a question or permission prompt is required".into())); }
    let config = hub.config();
    let timeout = req.timeout_secs.unwrap_or(if req.kind == MessageKind::Permission { config.timeouts.permission_secs } else { config.timeouts.question_secs });
    let question = if conversation.kind == "desktop" { hub.db.desktop_question(&id,turn,&session,&req,timeout)? } else { hub.db.terminal_question(&id,turn,&session,&req,timeout)? };
    let question = question.ok_or_else(|| HubError::Conflict("turn is not running".into()))?;
    if conversation.kind == "desktop" {
        if let Some(message) = hub.db.message(question.message_id)? { hub.emit_message(&message); }
        hub.emit_session(&session);
    }
    if let Some(mut state) = hub.db.conversation_turn(&id, turn)? {
        state.status = "waiting_for_approval".into();
        hub.emit_turn(&conversation, &state);
    }
    hub.bump();
    Ok(Json(question))
}

async fn answer(State(hub): State<SharedHub>, Path((session,id,turn,question)): Path<(String,String,i64,String)>, Json(req): Json<AnswerRequest>) -> Result<axum::http::StatusCode, HubError> {
    let conversation = scoped_turn(&hub, &session, &id, turn)?;
    if req.answer.trim().is_empty() { return Err(HubError::BadRequest("answer is empty".into())); }
    let answered = if conversation.kind == "desktop" { hub.db.desktop_answer(&id,turn,&question,&req.answer)? } else { hub.db.terminal_answer(&id,turn,&question,&req.answer)? };
    if !answered { return Err(HubError::Conflict("question is not pending in this turn".into())); }
    if conversation.kind == "desktop" {
        if let Some(question) = hub.db.question(&question)? { hub.emit_question(&question); }
        hub.emit_session(&session);
    }
    if let Some(mut state) = hub.db.conversation_turn(&id, turn)? {
        if hub.db.turn_waiting(&id, turn)? {
            state.status = "waiting_for_approval".into();
        }
        hub.emit_turn(&conversation, &state);
    }
    hub.bump();
    Ok(axum::http::StatusCode::NO_CONTENT)
}

async fn question_status(State(hub): State<SharedHub>, Path((session,id,turn,question)): Path<(String,String,i64,String)>) -> ApiResult<Question> {
    let conversation = scoped_turn(&hub, &session, &id, turn)?;
    let question = if conversation.kind == "desktop" { hub.db.desktop_question_status(&id, turn, &question)? } else { hub.db.terminal_question_status(&id, turn, &question)? };
    Ok(Json(question.ok_or(HubError::NotFound("question"))?))
}
