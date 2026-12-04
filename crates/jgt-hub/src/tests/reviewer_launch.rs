use super::*;
use crate::routes;
use jgt_core::{HubClient, Session, Task, sandbox_token};
use std::{
    fs,
    path::{Path, PathBuf},
};

struct Fixture {
    data: PathBuf,
    project: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let data = std::env::temp_dir().join(format!("review-{}", ulid::Ulid::generate()));
        let project = data.join("project");
        fs::create_dir_all(project.join(".team/runs/check")).unwrap();
        fs::write(project.join(".team/runs/check/brief"), "review fixture").unwrap();
        Config::default()
            .team
            .set_team_type_in(&data, &project, TeamType::Independent)
            .unwrap();
        Self { data, project }
    }

    fn open(&self) -> SharedHub {
        Hub::with_data_dir_and_cli(
            Db::open(&self.data.join("hub.db")).unwrap(),
            Config::default(),
            self.data.clone(),
            Some(PathBuf::from("/bin/true")),
        )
    }

    // Stand in for the host worker runner in this isolated fixture. No value is returned
    // to the coordinator, written into the project, or included in assertion output.
    fn register_credential(&self, external: &str) -> String {
        let grant = fs::read_dir(sandbox_token::dir(&self.data))
            .unwrap()
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .find(|name| {
                sandbox_token::launch(&self.data, name)
                    .is_some_and(|l| l.external_id.as_deref() == Some(external))
            })
            .unwrap();
        let token =
            sandbox_token::worker_credential(&self.data, &grant, Harness::ClaudeCode).unwrap();
        assert!(sandbox_token::worker_credential(&self.data, &grant, Harness::ClaudeCode).is_err());
        token
    }

    fn task(&self, hub: &Hub) -> Task {
        let task = hub
            .create_task(&CreateTaskRequest {
                actor: ActorRequest::User,
                workspace: self.project.to_str().unwrap().into(),
                title: "fixture".into(),
                description: String::new(),
                priority: None,
                status: None,
                parent_id: None,
            })
            .unwrap();
        set_status(hub, &task.id, "review");
        task
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.data);
    }
}

fn set_status(hub: &Hub, id: &str, status: &str) {
    hub.db
        .board::<_, rusqlite::Error>(|b| {
            b.c.execute("UPDATE tasks SET status=?1 WHERE id=?2", [status, id])
        })
        .unwrap();
}

fn requester(socket: &Path, token: &str) -> HubClient {
    HubClient::new(socket.into()).with_token(Some(token.into()))
}

async fn state_status(socket: &Path, path: &str, token: &str, request: &str) -> u16 {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let mut connection = tokio::net::UnixStream::connect(socket).await.unwrap();
    let body = r#"{"status":"idle"}"#;
    let wire = format!(
        "POST {path} HTTP/1.1\r\nHost: fixture\r\nContent-Type: application/json\r\n{}: {token}\r\n{}: {request}\r\nContent-Length: {}\r\n\r\n{body}",
        sandbox_token::HEADER,
        sandbox_token::REQUEST_HEADER,
        body.len()
    );
    connection.write_all(wire.as_bytes()).await.unwrap();
    let mut status = String::new();
    tokio::io::BufReader::new(connection)
        .read_line(&mut status)
        .await
        .unwrap();
    status.split_whitespace().nth(1).unwrap().parse().unwrap()
}

async fn launch_flow(host: bool) {
    let fixture = Fixture::new();
    let hub = fixture.open();
    let task = fixture.task(&hub);
    let host_socket = fixture.data.join("host.sock");
    let sandbox_socket = fixture.data.join("sandbox.sock");
    let host_server = serve_hub(routes::router(hub.clone()), &host_socket).await;
    let sandbox_server = serve_hub(routes::sandbox_router(hub.clone()), &sandbox_socket).await;
    let coord_token = if host {
        sandbox_token::issue_host_coordinator(&fixture.data, &fixture.project, None).unwrap()
    } else {
        coordinator_token(&fixture.data, &fixture.project)
    };
    let coord_client = requester(
        if host { &host_socket } else { &sandbox_socket },
        &coord_token,
    );
    let register = "/v1/sessions/register";
    let coord_req = register_req(
        "parent",
        &fixture.project,
        Some("coordinator"),
        Some(coord_token.clone()),
    );
    let parent: Session = coord_client.post(register, &coord_req).await.unwrap();
    let req = WorkerStartRequest {
        token: coord_token.clone(),
        parent: parent.id.clone(),
        session_id: "first-review".into(),
        skill: "reviewer".into(),
        task: "fixture".into(),
        brief_file: ".team/runs/check/brief".into(),
        cwd: ".".into(),
        run_dir: ".team/runs/check".into(),
        worktree: None,
        task_id: Some(task.id.clone()),
        review_round: Some(1),
        model: None,
        effort: None,
    };
    let start = "/v1/workers/start";
    // A project-only file from before the upgrade cannot authenticate even a known parent.
    let old = "0".repeat(64);
    fs::write(
        sandbox_token::file(&fixture.data, &old),
        fixture.project.as_os_str().as_encoded_bytes(),
    )
    .unwrap();
    assert!(
        requester(&sandbox_socket, &old)
            .post::<_, WorkerStartResponse>(start, &req)
            .await
            .is_err()
    );
    assert!(
        HubClient::new(host_socket.clone())
            .post::<_, WorkerStartResponse>(start, &req)
            .await
            .is_err()
    );
    let foreign = hub
        .create_task(&CreateTaskRequest {
            actor: ActorRequest::User,
            workspace: fixture
                .data
                .join("another-project")
                .to_string_lossy()
                .into_owned(),
            title: "foreign".into(),
            description: String::new(),
            priority: None,
            status: None,
            parent_id: None,
        })
        .unwrap();
    set_status(&hub, &foreign.id, "review");
    let cross_project = WorkerStartRequest {
        task_id: Some(foreign.id),
        ..req.clone()
    };
    assert!(
        coord_client
            .post::<_, WorkerStartResponse>(start, &cross_project)
            .await
            .is_err()
    );
    for round in [None, Some(2)] {
        let wrong = WorkerStartRequest {
            review_round: round,
            ..req.clone()
        };
        assert!(
            coord_client
                .post::<_, WorkerStartResponse>(start, &wrong)
                .await
                .is_err()
        );
    }
    let (first, duplicate) = tokio::join!(
        coord_client.post::<_, WorkerStartResponse>(start, &req),
        coord_client.post::<_, WorkerStartResponse>(start, &req)
    );
    assert_ne!(first.is_ok(), duplicate.is_ok());
    let token = fixture.register_credential(&req.session_id);
    let reviewer = requester(&sandbox_socket, &token);
    let mut registration = register_req(
        &req.session_id,
        &fixture.project,
        Some("reviewer"),
        Some(token.clone()),
    );
    registration.parent = Some(parent.id.clone());
    for forged in [
        RegisterRequest {
            external_id: parent.external_id.clone(),
            ..registration.clone()
        },
        RegisterRequest {
            parent: None,
            ..registration.clone()
        },
        RegisterRequest {
            role: Some("coder".into()),
            ..registration.clone()
        },
        RegisterRequest {
            harness: Harness::Opencode,
            ..registration.clone()
        },
        RegisterRequest {
            token: Some(coord_token.clone()),
            ..registration.clone()
        },
    ] {
        assert!(
            reviewer
                .post::<_, Session>(register, &forged)
                .await
                .is_err()
        );
    }
    let (a, b) = tokio::join!(
        reviewer.post::<_, Session>(register, &registration),
        reviewer.post::<_, Session>(register, &registration)
    );
    assert_ne!(a.is_ok(), b.is_ok());
    let worker = a.or(b).unwrap();
    let reconnect = ReconnectRequest {
        mode: ReconnectMode::Background,
    };
    let host_client = HubClient::new(host_socket.clone());
    assert!(
        host_client
            .post::<_, ReconnectTicket>(
                &format!("/v1/sessions/{}/reconnect", worker.id),
                &reconnect
            )
            .await
            .is_err()
    );
    let own = format!("/v1/sessions/{}/state", worker.id);
    let other = format!("/v1/sessions/{}/state", parent.id);
    let state = StateRequest {
        status: SessionStatus::Active,
        last_reply: None,
    };
    assert!(reviewer.post::<_, Session>(&own, &state).await.is_ok());
    assert!(reviewer.post::<_, Session>(&other, &state).await.is_err());
    assert!(coord_client.post::<_, Session>(&own, &state).await.is_err());
    assert!(
        reviewer
            .post::<_, WorkerStartResponse>(start, &req)
            .await
            .is_err()
    );
    assert!(
        HubClient::new(host_socket.clone())
            .post::<_, Session>(&own, &state)
            .await
            .is_err()
    );
    let report = ResultRequest {
        actor: ActorRequest::Session {
            session: parent.id.clone(),
        },
        test: None,
        review: Some(ReviewResultInput {
            scope: None,
            decision: jgt_core::ReviewDecision::Approved,
            worker: worker.id.clone(),
            findings: vec![],
        }),
    };
    let results = format!("/v1/tasks/{}/results", task.id);
    assert!(reviewer.post::<_, Task>(&results, &report).await.is_err());
    let pending = WorkerStartRequest {
        session_id: "pending-review".into(),
        ..req.clone()
    };
    coord_client
        .post::<_, WorkerStartResponse>(start, &pending)
        .await
        .unwrap();
    let pending_token = fixture.register_credential(&pending.session_id);
    let stale = RegisterRequest {
        external_id: pending.session_id,
        token: Some(pending_token.clone()),
        ..registration.clone()
    };
    let other_task = fixture.task(&hub);
    assert!(
        coord_client
            .post::<_, Task>(&format!("/v1/tasks/{}/results", other_task.id), &report)
            .await
            .is_err()
    );
    let nonce = sandbox_token::request_id().unwrap();
    assert_eq!(
        state_status(&sandbox_socket, &own, &token, &nonce).await,
        200
    );
    host_server.abort();
    sandbox_server.abort();
    let _ = tokio::join!(host_server, sandbox_server);
    drop(hub);
    let hub = fixture.open();
    let host_server = serve_hub(routes::router(hub.clone()), &host_socket).await;
    let sandbox_server = serve_hub(routes::sandbox_router(hub.clone()), &sandbox_socket).await;
    assert_eq!(
        state_status(&sandbox_socket, &own, &token, &nonce).await,
        403
    );
    assert!(
        reviewer
            .post::<_, Session>(register, &registration)
            .await
            .is_err()
    );
    assert!(reviewer.post::<_, Session>(&own, &state).await.is_ok());
    assert!(
        coord_client
            .post::<_, Task>(&results, &report)
            .await
            .is_ok()
    );
    assert!(
        coord_client
            .post::<_, Task>(&results, &report)
            .await
            .is_ok()
    );
    hub.end(
        &worker.id,
        &EndRequest {
            reason: "fixture completed".into(),
            gone: false,
        },
    )
    .unwrap();
    assert!(
        hub.db
            .set_status(&worker.id, SessionStatus::Active, None)
            .is_err()
    );
    assert!(reviewer.post::<_, Session>(&own, &state).await.is_err());
    set_status(&hub, &task.id, "working");
    assert!(reviewer.post::<_, Session>(&own, &state).await.is_err());
    assert!(
        requester(&sandbox_socket, &pending_token)
            .post::<_, Session>(register, &stale)
            .await
            .is_err()
    );
    // A reopened task can reach the same numeric round again.
    set_status(&hub, &task.id, "review");
    assert!(reviewer.post::<_, Session>(&own, &state).await.is_err());
    assert!(
        coord_client
            .post::<_, WorkerStartResponse>(start, &req)
            .await
            .is_err()
    );
    host_server.abort();
    sandbox_server.abort();
}

#[tokio::test]
async fn host_coordinator_reviewer_launch() {
    launch_flow(true).await;
}

#[tokio::test]
async fn sandbox_coordinator_reviewer_launch() {
    launch_flow(false).await;
}
