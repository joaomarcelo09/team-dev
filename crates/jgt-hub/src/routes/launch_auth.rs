//! Authentication for agent requests arriving on the host and sandbox listeners.
use crate::state::{HubError, SharedHub};
use axum::{
    extract::{Extension, Request, State},
    middleware::Next,
    response::{IntoResponse, Response},
};
use jgt_core::api::ActorRequest;

#[derive(Clone)]
pub(super) struct SandboxOrigin(pub(super) jgt_core::sandbox_token::Launch, pub(super) bool);

pub(super) fn denied() -> HubError {
    HubError::Forbidden("request does not belong to this session launch".into())
}

/// Kernel-supplied process id as seen by the host. A hook reports a pid in its sandbox's
/// namespace, which is useful for liveness only after mapping it to one of its own ancestors.
#[derive(Clone, Copy)]
pub(crate) struct SandboxPeer(Option<i64>);

impl
    axum::extract::connect_info::Connected<
        axum::serve::IncomingStream<'_, tokio::net::UnixListener>,
    > for SandboxPeer
{
    fn connect_info(stream: axum::serve::IncomingStream<'_, tokio::net::UnixListener>) -> Self {
        Self(
            stream
                .io()
                .peer_cred()
                .ok()
                .and_then(|peer| peer.pid())
                .map(i64::from),
        )
    }
}

impl SandboxPeer {
    pub(super) fn pid(self) -> Option<i64> { self.0 }

    pub(super) fn host_ancestor(&self, reported: i64) -> Option<i64> {
        let peer = self.0?;
        let namespace = std::fs::read_link(format!("/proc/{peer}/ns/pid")).ok()?;
        for pid in
            std::iter::successors(Some(peer), |pid| jgt_core::procs::parent_pid(*pid)).take(128)
        {
            if std::fs::read_link(format!("/proc/{pid}/ns/pid")).ok()? != namespace {
                break;
            }
            let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
            let inner = status
                .lines()
                .find_map(|line| line.strip_prefix("NSpid:"))?
                .split_whitespace()
                .last()?
                .parse::<i64>()
                .ok()?;
            if inner == reported {
                return Some(pid);
            }
        }
        None
    }
}

pub(super) async fn require_sandbox_token(
    State(hub): State<SharedHub>,
    request: Request,
    next: Next,
) -> Response {
    authorize_launch(hub, request, next, true).await
}

pub(super) async fn authorize_host(
    State(hub): State<SharedHub>,
    request: Request,
    next: Next,
) -> Response {
    if !request.headers().contains_key(jgt_core::sandbox_token::HEADER)
        && terminal_operator_request(&hub, &request)
    {
        return next.run(request).await;
    }
    if matches!(request.uri().path().split('/').collect::<Vec<_>>().as_slice(), ["", "v1", "sessions", _, "conversations", ..]) {
        return authorize_launch(hub, request, next, false).await;
    }
    if let Some(header) = request.headers().get(jgt_core::sandbox_token::HEADER) {
        let Some(launch) = header
            .to_str()
            .ok()
            .and_then(|t| jgt_core::sandbox_token::launch(hub.data_dir(), t))
        else {
            return denied().into_response();
        };
        if launch.executor_parent.is_some() {
            return authorize_launch(hub, request, next, false).await;
        }
        match hub.db.board::<_, rusqlite::Error>(|b| b.is_conversation_executor(&launch.id)) {
            Ok(true) => return authorize_launch(hub, request, next, false).await,
            Err(_) => return denied().into_response(),
            Ok(false) => {}
        }
        // Default teams retain the host API for ordinary operations. Registration and
        // worker starts still authenticate the Coordinator that issued the request.
        if launch.supervisor || !launch.host
            || matches!(
                request.uri().path(),
                "/v1/sessions/register" | "/v1/workers/start" | "/v1/workers/host-start" | "/v1/workers/dispatch"
            )
            || jgt_core::sandbox::is_independent_in(hub.data_dir(), &launch.project)
        {
            return authorize_launch(hub, request, next, false).await;
        }
    }
    // The host listener also serves the desktop's operator actions. Agent messages, state,
    // inbox delivery and reports for a scoped reviewer require its session credential here too.
    let parts: Vec<_> = request.uri().path().split('/').collect();
    let agent_target = match (request.method().as_str(), parts.as_slice()) {
        ("POST", ["", "v1", "sessions", id, "conversations", _, "turns", _, "claim" | "ack" | "interrupt" | "reply" | "fail" | "failure" | "questions"]) => Some(id),
        ("POST", ["", "v1", "sessions", id, "conversations", _, "memory"]) => Some(id),
        (
            "POST",
            [
                "",
                "v1",
                "sessions",
                id,
                "state" | "native-submit" | "end" | "take" | "ack" | "messages" | "questions",
            ],
        )
        | ("GET" | "HEAD", ["", "v1", "sessions", id, "wait"]) => Some(id),
        ("PATCH", ["", "v1", "sessions", id]) if request.uri().query().is_some() => Some(id),
        _ => None,
    };
    if let Some(id) = agent_target {
        // Encoded session IDs cannot bypass the comparison with the decoded handler parameter.
        if id.contains('%') {
            return denied().into_response();
        }
        match hub.session(id) {
            Ok(s) if requires_credential(&hub, &s) => {
                return denied().into_response();
            }
            Err(e) => return e.into_response(),
            _ => {}
        }
    }
    next.run(request).await
}

fn terminal_operator_request(hub: &SharedHub, request: &Request) -> bool {
    let parts: Vec<_> = request.uri().path().split('/').collect();
    let (session, conversation) = match (request.method().as_str(), parts.as_slice()) {
        ("GET", ["", "v1", "sessions", session, "conversations", conversation])
        | ("GET", ["", "v1", "sessions", session, "conversations", conversation, "messages" | "turns" | "activity"])
        | ("POST", ["", "v1", "sessions", session, "conversations", conversation, "messages"])
        | ("POST", ["", "v1", "sessions", session, "conversations", conversation, "turns", _, "read"])
        | ("GET", ["", "v1", "sessions", session, "conversations", conversation, "turns", _, "questions", _])
        | ("POST", ["", "v1", "sessions", session, "conversations", conversation, "turns", _, "questions", _, "answer"]) => (*session, *conversation),
        _ => return false,
    };
    request.extensions().get::<axum::extract::ConnectInfo<SandboxPeer>>()
        .and_then(|peer| peer.0.pid())
        .is_some_and(|pid| hub.has_terminal_attachment(pid, session, conversation))
}

async fn authorize_launch(
    hub: SharedHub,
    mut request: Request,
    next: Next,
    sandbox: bool,
) -> Response {
    // Finish reading the body before checking launch state. A slow sender cannot retain
    // authorization across a round change or a coordinator replacement.
    if matches!(request.method().as_str(), "POST" | "PATCH") {
        let (parts, body) = request.into_parts();
        let bytes = match axum::body::to_bytes(body, 2 * 1024 * 1024).await {
            Ok(bytes) => bytes,
            Err(_) => return axum::http::StatusCode::PAYLOAD_TOO_LARGE.into_response(),
        };
        request = Request::from_parts(parts, axum::body::Body::from(bytes));
    }
    let Some(launch) = request
        .headers()
        .get(jgt_core::sandbox_token::HEADER)
        .and_then(|v| v.to_str().ok())
        .and_then(|token| jgt_core::sandbox_token::launch(hub.data_dir(), token))
    else {
        return denied().into_response();
    };
    if (sandbox && (launch.supervisor || launch.host)) || (launch.executor_parent.is_some() && launch.host == sandbox) {
        return denied().into_response();
    }
    let path = request.uri().path();
    let delegated = match hub.db.board::<_, rusqlite::Error>(|b| b.is_conversation_executor(&launch.id)) {
        Ok(delegated) => delegated,
        Err(_) => return denied().into_response(),
    };
    if launch.executor_parent.is_some() != delegated || (delegated && path == "/v1/sessions/register") {
        return denied().into_response();
    }
    if request.method() != "GET" || path.ends_with("/wait") || path == "/v1/workers/dispatch" {
        let Some(nonce) = request
            .headers()
            .get(jgt_core::sandbox_token::REQUEST_HEADER)
            .and_then(|h| h.to_str().ok())
        else {
            return denied().into_response();
        };
        if let Err(e) = hub.db.board(|b| b.accept_request(&launch.id, nonce)) {
            return e.into_response();
        }
    }
    if !sandbox && request.method() == "POST" && path.ends_with("/relay") && launch.parent.is_some() && launch.external_id.is_some() {
        let valid = hub.db.board::<_, rusqlite::Error>(|b| b.c.query_row(
            "SELECT EXISTS(SELECT 1 FROM worker_conversation_origins o WHERE o.launch_id=?1 AND o.worker_external_id=?2 AND o.coordinator_id=?3 AND o.rowid=(SELECT MAX(newer.rowid) FROM worker_conversation_origins newer WHERE newer.worker_external_id=o.worker_external_id)) OR EXISTS(SELECT 1 FROM sandbox_launches l WHERE l.id=?1 AND l.external_id=?2 AND l.retired=0 AND NOT EXISTS(SELECT 1 FROM worker_conversation_origins o WHERE o.worker_external_id=l.external_id))",
            rusqlite::params![launch.id, launch.external_id, launch.parent], |r| r.get::<_, bool>(0)))
            .unwrap_or(false);
        let reserved = if launch.role.as_deref() == Some("reporter") {
            let peer = request.extensions().get::<axum::extract::ConnectInfo<SandboxPeer>>().and_then(|info| info.0.pid());
            hub.valid_reporter(&launch, peer)
        } else {
            hub.db.board::<_, rusqlite::Error>(|b| b.c.query_row(
                "SELECT EXISTS(SELECT 1 FROM sandbox_launches l WHERE l.id=?1 AND l.external_id=?2 AND l.retired=0 AND (l.task_id IS NULL OR EXISTS(SELECT 1 FROM tasks t WHERE t.id=l.task_id AND t.status='review' AND t.archived=0 AND t.review_rounds+1=l.review_round)))",
                rusqlite::params![launch.id, launch.external_id], |r| r.get::<_, bool>(0))).unwrap_or(false)
        };
        if !valid || !reserved { return denied().into_response(); }
        request.extensions_mut().insert(SandboxOrigin(launch, sandbox));
        return next.run(request).await;
    }
    if launch.role.as_deref() == Some("reporter") {
        return denied().into_response();
    }
    if path != "/v1/sessions/register" {
        let executor = match hub.db.board::<_, rusqlite::Error>(|b| b.conversation_executor(&launch.id)) {
            Ok(executor) => executor,
            Err(_) => return denied().into_response(),
        };
        if let Some((conversation, turn, session_id)) = executor {
            let session = match hub.session(&session_id) {
                Ok(session) => session,
                Err(_) => return denied().into_response(),
            };
            let project = if launch.host { session.cwd.as_deref() } else { session.sandbox_project.as_deref() };
            if session.role != launch.role || session.parent_id != launch.parent
                || project.map(std::path::Path::new) != Some(launch.project.as_path())
                || launch.external_id.as_deref() != Some(session.external_id.as_str())
                || !executor_request_allowed(request.method().as_str(), path, &session_id, &conversation, turn)
            {
                return denied().into_response();
            }
            request.extensions_mut().insert(session);
            request.extensions_mut().insert(SandboxOrigin(launch, sandbox));
            return next.run(request).await;
        }
        if delegated {
            return denied().into_response();
        }
        let session = match hub.sandbox_session(&launch) {
            Ok(session) => session,
            Err(error) => return error.into_response(),
        };
        if launch.supervisor {
            let peer = request.extensions().get::<axum::extract::ConnectInfo<SandboxPeer>>().and_then(|info| info.0.pid());
            if peer.is_none() || peer != session.pid || !peer.is_some_and(|pid| jgt_core::procs::is_alive(pid, session.pid_start)) {
                return denied().into_response();
            }
        }
        let supervisor_report = !sandbox
            && (request.method() == "GET" && path == "/v1/resolve"
                || path.ends_with("/messages")
                || path.ends_with("/relay")
                || path.ends_with("/events")
                || request.method() == "PATCH");
        if !supervisor_report
            && launch.role.as_deref() == Some("reviewer")
            && !session.status.is_connected()
        {
            return denied().into_response();
        }
        let segments: Vec<_> = path.split('/').collect();
        let allowed = match (request.method().as_str(), segments.as_slice()) {
            (_, ["", "v1", "sessions", id, "conversations", ..]) => session.is_coordinator() && *id == session.id,
            ("GET", ["", "v1", "sessions", id, "wait"]) => *id == session.id,
            ("GET", _) => true,
            ("PATCH", ["", "v1", "sessions", id]) => *id == session.id || session.is_coordinator(),
            ("POST", ["", "v1", "sessions", id, "claim-coordinator" | "reset"]) => {
                session.is_coordinator() && *id == session.id
            }
            ("POST", ["", "v1", "sessions", id, "relay"]) => {
                hub.worker_can_relay(&session, id).unwrap_or(false)
            }
            ("POST", ["", "v1", "sessions", id, "worker-question"]) => *id == session.id && session.is_worker(),
            ("POST", ["", "v1", "worker-questions", _, "answer"]) => session.is_coordinator(),
            (
                "POST",
                [
                    "",
                    "v1",
                    "sessions",
                    id,
                    "state" | "native-submit" | "end" | "messages" | "take" | "ack" | "read" | "questions",
                ],
            ) => *id == session.id,
            ("POST", ["", "v1", "workers", "start" | "host-start"]) => session.is_coordinator(),
            ("POST" | "PATCH", ["", "v1", "tasks", ..]) => true, // typed handlers check the actor
            _ => false,
        };
        if !allowed {
            return denied().into_response();
        }
        request.extensions_mut().insert(session);
    }
    request
        .extensions_mut()
        .insert(SandboxOrigin(launch, sandbox));
    next.run(request).await
}

fn executor_request_allowed(method: &str, path: &str, session: &str, conversation: &str, turn: i64) -> bool {
    let parts: Vec<_> = path.split('/').collect();
    match (method, parts.as_slice()) {
        ("GET", ["", "v1", "resolve"] | ["", "v1", "workers", "dispatch"]) => true,
        ("GET", ["", "v1", "config" | "sessions"]) | ("GET", ["", "v1", "sessions", _]) => true,
        ("POST", ["", "v1", "sessions", id, "messages" | "reset" | "take"]) => *id == session,
        ("GET", ["", "v1", "sandbox", "git-policy"]) => true,
        ("GET", ["", "v1", "sessions", id, "wait"]) => *id == session,
        ("GET", ["", "v1", "sessions", id, "conversations", conv, "messages" | "turns"]) => *id == session && *conv == conversation,
        ("POST", ["", "v1", "sessions", id, "conversations", conv, "turns", requested, "ack" | "questions"]) => *id == session && *conv == conversation && requested.parse::<i64>() == Ok(turn),
        ("GET", ["", "v1", "sessions", id, "conversations", conv, "turns", requested, "questions", _]) => *id == session && *conv == conversation && requested.parse::<i64>() == Ok(turn),
        ("GET" | "POST" | "PATCH", ["", "v1", "tasks", ..]) => true,
        ("DELETE", ["", "v1", "tasks", _]) => true,
        ("POST", ["", "v1", "execution-plan"]) => true,
        ("POST", ["", "v1", "workers", "start" | "host-start"]) => true,
        ("POST", ["", "v1", "worker-questions", _, "answer"]) => true,
        _ => false,
    }
}

#[cfg(test)]
mod executor_tests {
    use super::executor_request_allowed;

    #[test]
    fn executor_requests_are_confined_to_the_assigned_turn() {
        assert!(executor_request_allowed("POST", "/v1/sessions/s/conversations/c/turns/7/ack", "s", "c", 7));
        assert!(!executor_request_allowed("POST", "/v1/sessions/s/conversations/c/turns/7/reply", "s", "c", 7));
        assert!(!executor_request_allowed("POST", "/v1/sessions/s/conversations/c/turns/7/executor", "s", "c", 7));
        assert!(!executor_request_allowed("POST", "/v1/sessions/s/conversations/reconcile", "s", "c", 7));
        assert!(!executor_request_allowed("POST", "/v1/sessions/s/conversations/c/turns/8/reply", "s", "c", 7));
        assert!(!executor_request_allowed("POST", "/v1/sessions/s/conversations/c/turns/7/workers", "s", "c", 7));
        assert!(!executor_request_allowed("POST", "/v1/sessions/s/conversations/c/turns/8/workers", "s", "c", 7));
        assert!(!executor_request_allowed("POST", "/v1/sessions/s/conversations/other/turns/7/workers", "s", "c", 7));
        assert!(!executor_request_allowed("POST", "/v1/sessions/s/conversations/other/turns/7/reply", "s", "c", 7));
        assert!(executor_request_allowed("POST", "/v1/sessions/s/messages", "s", "c", 7));
        assert!(!executor_request_allowed("POST", "/v1/sessions/other/messages", "s", "c", 7));
        assert!(executor_request_allowed("GET", "/v1/sessions/s/conversations/c/turns/7/questions/q", "s", "c", 7));
        assert!(!executor_request_allowed("GET", "/v1/sessions/s/conversations/c/turns/8/questions/q", "s", "c", 7));
        assert!(!executor_request_allowed("POST", "/v1/sessions/register", "s", "c", 7));
    }
}

pub(super) type RequestSession = Option<Extension<jgt_core::Session>>;

pub(super) fn requires_credential(hub: &SharedHub, session: &jgt_core::Session) -> bool {
    hub.db.board::<_, rusqlite::Error>(|board| board.supervised(&session.id)).unwrap_or(true)
        || session.sandbox_project.is_some()
        || (session.is_coordinator()
            && session.cwd.as_deref().is_some_and(|cwd| {
                jgt_core::sandbox::is_independent_in(hub.data_dir(), std::path::Path::new(cwd))
            }))
}

pub(super) fn check_actor(
    hub: &SharedHub,
    session: RequestSession,
    actor: &ActorRequest,
) -> Result<(), HubError> {
    if session.is_none()
        && let ActorRequest::Session { session: id } = actor
    {
        let s = hub.session(id)?;
        if requires_credential(hub, &s) {
            return Err(denied());
        }
    }
    if let Some(Extension(s)) = session
        && !matches!(actor, ActorRequest::Session { session } if session == &s.id)
    {
        return Err(denied());
    }
    Ok(())
}
