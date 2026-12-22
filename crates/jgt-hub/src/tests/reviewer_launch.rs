use super::*;
use crate::routes;
use jgt_core::{HubClient, Session, Task, TaskEventKind, sandbox_token};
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
        use std::os::unix::fs::PermissionsExt;
        let runner = self.data.join("test-worker-runner");
        // The trusted runner receives the one-time handoff. Its hashed storage filename
        // cannot be used as the credential.
        fs::write(&runner, r#"#!/bin/sh
set -eu
umask 077
observe() {
    printf '%s\n' "$1" >&0
    test "$(dd bs=1 count=1 2>/dev/null | wc -c)" -eq 1
}
observe '"entry"'
observe '"binding"'
observe '"wrapping"'
while test -f "$JGT_DATA_DIR/pause"; do sleep 0.01; done
observe '"starting"'
if test -f "$JGT_DATA_DIR/interrupt"; then exit 1; fi
(
    for i in $(seq 1 1000); do
        test -d "$JGT_DATA_DIR" || exit 0
        test ! -e "$JGT_DATA_DIR/finish" || exit 0
        sleep 0.01
    done
    exit 1
) </dev/null &
child=$!
observe "{\"spawned\":$child}"
printf '%s' "${JGT_WORKER_LAUNCH:-direct}" > "$JGT_DATA_DIR/worker-handoff.tmp"
mv "$JGT_DATA_DIR/worker-handoff.tmp" "$JGT_DATA_DIR/worker-handoff"
wait "$child"
observe '{"waited":0}'
observe '"finished"'
"#).unwrap();
        fs::set_permissions(&runner, fs::Permissions::from_mode(0o700)).unwrap();

        Hub::with_data_dir_and_cli(
            Db::open(&self.data.join("hub.db")).unwrap(),
            Config::default(),
            self.data.clone(),
            Some(runner),
        )
    }

    // Stand in for the host worker runner in this isolated fixture. No value is returned
    // to the coordinator, written into the project, or included in assertion output.
    fn finish(&self, hub: &Hub) {
        let path = self.data.join("finish");
        fs::write(&path, "").unwrap();
        self.wait_for(hub, "exited IS NOT NULL");
        fs::remove_file(path).unwrap();
    }

    fn wait_for(&self, hub: &Hub, condition: &str) {
        for _ in 0..500 {
            let found = hub.db.board::<_, rusqlite::Error>(|b| b.c.query_row(
                &format!("SELECT {condition} FROM worker_dispatches ORDER BY rowid DESC LIMIT 1"),
                [], |r| r.get::<_, bool>(0))).unwrap();
            if found { return; }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("runner did not reach {condition}");
    }

    fn handoff(&self, external: &str, resume: bool) -> String {
        let path = self.data.join("worker-handoff");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !path.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let grant = fs::read_to_string(&path).unwrap();
        fs::remove_file(path).unwrap();
        let launch = sandbox_token::launch(&self.data, &grant).unwrap();
        assert_eq!(launch.external_id.as_deref(), Some(external));
        assert_eq!(launch.resume, resume);
        assert!(launch.harness.is_none());
        grant
    }

    fn register_credential(&self, external: &str) -> String {
        let grant = self.handoff(external, false);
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
                depends_on: Vec::new(),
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

#[tokio::test]
async fn git_worker_pipeline_uses_launched_external_identity() {
    let fixture = Fixture::new();
    let hub = fixture.open();
    let task = fixture.task(&hub);
    let socket = fixture.data.join("pipeline.sock");
    let server = serve_hub(routes::sandbox_router(hub.clone()), &socket).await;
    let coord_token = coordinator_token(&fixture.data, &fixture.project);
    let coordinator = requester(&socket, &coord_token);
    let parent: Session = coordinator.post("/v1/sessions/register", &register_req("parent", &fixture.project, Some("coordinator"), Some(coord_token.clone()))).await.unwrap();
    let req = WorkerStartRequest {
        token: coord_token, parent: parent.id.clone(), session_id: "git-worker".into(),
        resume_worker: None, skill: "git-coder".into(), task: "fixture".into(),
        brief_file: ".team/runs/check/brief".into(), cwd: ".".into(),
        run_dir: ".team/runs/check".into(), worktree: None, task_id: Some(task.id.clone()),
        review_round: None, model: None, effort: None,
    };
    coordinator.post::<_, WorkerStartResponse>("/v1/workers/start", &req).await.unwrap();
    let token = fixture.register_credential(&req.session_id);
    let client = requester(&socket, &token);
    let mut registration = register_req(&req.session_id, &fixture.project, Some("git-coder"), Some(token));
    registration.parent = Some(parent.id.clone());
    let worker: Session = client.post("/v1/sessions/register", &registration).await.unwrap();
    let resolved: Session = client.get("/v1/resolve?harness=claude-code&external_id=git-worker").await.unwrap();
    assert_eq!(resolved.id, worker.id);
    assert_ne!(worker.id, worker.external_id);
    let event = TaskEventRequest { actor: ActorRequest::Session { session: parent.id.clone() }, kind: TaskEventKind::WorkerStarted, body: "started".into(), meta: serde_json::json!({"worker": req.session_id, "skill": "git-coder", "generation": "current"}) };
    hub.add_task_event(&task.id, None, &event).unwrap();
    let mut delayed = TaskEventRequest { kind: TaskEventKind::WorkerFinished, ..event.clone() };
    delayed.meta["generation"] = "prior".into();
    hub.add_task_event(&task.id, None, &delayed).unwrap();
    set_status(&hub, &task.id, "to_merge");
    let mut pr = PatchTaskRequest::new(ActorRequest::Session { session: worker.id.clone() });
    pr.pr_url = Some(Some("https://github.com/example/repo/pull/1".into()));
    let updated: Task = client.patch(&format!("/v1/tasks/{}", task.id), &pr).await.unwrap();
    assert_eq!(updated.pr_url.as_deref(), Some("https://github.com/example/repo/pull/1"));
    let mut forged_pr = pr.clone();
    forged_pr.actor = ActorRequest::Session { session: parent.id.clone() };
    assert!(client.patch::<_, Task>(&format!("/v1/tasks/{}", task.id), &forged_pr).await.is_err());
    let path = format!("/v1/tasks/{}/pipeline?session={}", task.id, worker.id);
    let result: jgt_core::api::TaskPipelineResponse = client.get(&path).await.unwrap();
    assert!(matches!(result, jgt_core::api::TaskPipelineResponse::Blocked { .. }));
    let wrong = format!("/v1/tasks/{}/pipeline?session={}", task.id, parent.id);
    assert!(client.get::<jgt_core::api::TaskPipelineResponse>(&wrong).await.is_err());
    let other = fixture.task(&hub);
    let wrong_task = format!("/v1/tasks/{}/pipeline?session={}", other.id, worker.id);
    assert!(client.get::<jgt_core::api::TaskPipelineResponse>(&wrong_task).await.is_err());
    let forged = TaskEventRequest { actor: ActorRequest::Session { session: worker.id.clone() }, ..event.clone() };
    hub.add_task_event(&other.id, None, &forged).unwrap();
    assert!(client.get::<jgt_core::api::TaskPipelineResponse>(&wrong_task).await.is_err());
    hub.db.set_status(&parent.id, SessionStatus::Disconnected, None).unwrap();
    assert!(client.get::<jgt_core::api::TaskPipelineResponse>(&path).await.is_err());
    hub.db.set_status(&parent.id, SessionStatus::Active, None).unwrap();
    hub.db.set_status(&worker.id, SessionStatus::Disconnected, None).unwrap();
    assert!(client.get::<jgt_core::api::TaskPipelineResponse>(&path).await.is_err());
    hub.db.set_status(&worker.id, SessionStatus::Active, None).unwrap();
    let finished = TaskEventRequest { kind: TaskEventKind::WorkerFinished, ..event };
    hub.add_task_event(&task.id, None, &finished).unwrap();
    assert!(client.get::<jgt_core::api::TaskPipelineResponse>(&path).await.is_err());
    server.abort();
}

#[tokio::test]
async fn host_coordinator_can_resume_in_its_own_newly_independent_sandbox() {
    let fixture = Fixture::new();
    Config::default().team.set_team_type_in(&fixture.data, &fixture.project, TeamType::Default).unwrap();
    let hub = fixture.open();
    let host_socket = fixture.data.join("host-switch.sock");
    let sandbox_socket = fixture.data.join("sandbox-switch.sock");
    let host_server = serve_hub(routes::router(hub.clone()), &host_socket).await;
    let sandbox_server = serve_hub(routes::sandbox_router(hub.clone()), &sandbox_socket).await;
    let host_token = sandbox_token::issue_host_coordinator(&fixture.data, &fixture.project, None, Harness::Codex).unwrap();
    let mut first = register_req("switch-coordinator", &fixture.project, Some("coordinator"), Some(host_token.clone()));
    first.harness = Harness::Codex;
    let original: Session = requester(&host_socket, &host_token).post("/v1/sessions/register", &first).await.unwrap();
    assert!(original.sandbox_project.is_none());
    Config::default().team.set_team_type_in(&fixture.data, &fixture.project, TeamType::Independent).unwrap();
    let other_project = fixture.data.join("other-project");
    fs::create_dir_all(&other_project).unwrap();
    let wrong_token = sandbox_token::issue_launch_for_harness(&fixture.data, &other_project, Some("coordinator"), None, Some("switch-coordinator"), true, Harness::Codex).unwrap().0;
    let mut wrong = register_req("switch-coordinator", &other_project, Some("coordinator"), Some(wrong_token.clone()));
    wrong.harness = Harness::Codex;
    assert!(requester(&sandbox_socket, &wrong_token).post::<_, Session>("/v1/sessions/register", &wrong).await.is_err());
    let new_token = sandbox_token::issue_launch_for_harness(&fixture.data, &fixture.project, Some("coordinator"), None, Some("switch-coordinator"), true, Harness::Codex).unwrap().0;
    let mut resumed = register_req("switch-coordinator", &fixture.project, Some("coordinator"), Some(new_token.clone()));
    resumed.harness = Harness::Codex;
    let migrated: Session = requester(&sandbox_socket, &new_token).post("/v1/sessions/register", &resumed).await.unwrap();
    assert_eq!(migrated.id, original.id);
    assert_eq!(migrated.sandbox_project.as_deref(), fixture.project.to_str());
    host_server.abort(); sandbox_server.abort();
}

#[tokio::test]
async fn worker_question_is_task_bound_and_only_its_coordinator_can_answer() {
    let fixture = Fixture::new();
    let hub = fixture.open();
    let host_socket = fixture.data.join("host-question.sock");
    let sandbox_socket = fixture.data.join("sandbox-question.sock");
    let host_server = serve_hub(routes::router(hub.clone()), &host_socket).await;
    let sandbox_server = serve_hub(routes::sandbox_router(hub.clone()), &sandbox_socket).await;
    let parent_token = sandbox_token::issue_host_coordinator(&fixture.data, &fixture.project, None, Harness::ClaudeCode).unwrap();
    let parent_client = requester(&host_socket, &parent_token);
    let parent_req = register_req("question-parent", &fixture.project, Some("coordinator"), Some(parent_token));
    let parent: Session = parent_client.post("/v1/sessions/register", &parent_req).await.unwrap();
    let task = fixture.task(&hub);
    let worker_token = sandbox_token::issue_launch(&fixture.data, &fixture.project, Some("coder"), Some(&parent.id), Some("question-worker"), false).unwrap().0;
    let worker_client = requester(&sandbox_socket, &worker_token);
    let mut worker_req = register_req("question-worker", &fixture.project, Some("coder"), Some(worker_token));
    worker_req.parent = Some(parent.id.clone());
    let worker: Session = worker_client.post("/v1/sessions/register", &worker_req).await.unwrap();
    let ask = WorkerQuestionRequest { task: task.key.clone(), question: "Which behavior should I use?".into(), timeout_secs: Some(30) };
    let ask_url = format!("/v1/sessions/{}/worker-question", worker.id);
    assert!(worker_client.post::<_, jgt_core::Question>(&ask_url, &ask).await.is_err());
    let log = |kind, generation: &str| {
        hub.add_task_event(&task.id, None, &TaskEventRequest {
            actor: as_session_for_test(&parent), kind, body: String::new(),
            meta: serde_json::json!({"worker":worker.external_id,"skill":"coder","generation":generation}),
        }).unwrap();
    };
    log(TaskEventKind::WorkerStarted, "current");
    log(TaskEventKind::WorkerFinished, "prior");
    let question: jgt_core::Question = worker_client.post(&ask_url, &ask).await.unwrap();
    let restarted = fixture.open();
    assert_eq!(restarted.worker_question_for(&worker, &question.id).unwrap().id, question.id);
    drop(restarted);
    let queued = hub.messages(&parent.id, None, 100).unwrap();
    assert!(queued.iter().any(|m| m.body.contains(&question.id) && m.body.contains("Which behavior")));
    let answer_url = format!("/v1/worker-questions/{}/answer", question.id);
    let answer = AnswerRequest { answer: "Use the existing behavior.".into() };
    assert!(worker_client.post::<_, jgt_core::Question>(&answer_url, &answer).await.is_err());
    assert!(HubClient::new(host_socket.clone()).post::<_, jgt_core::Question>(&format!("/v1/questions/{}/answer", question.id), &answer).await.is_err());
    let _: jgt_core::Question = parent_client.post(&answer_url, &answer).await.unwrap();
    assert!(parent_client.post::<_, jgt_core::Question>(&answer_url, &answer).await.is_err());
    let answered: jgt_core::Question = worker_client.get(&format!("/v1/worker-questions/{}/wait?timeout=1", question.id)).await.unwrap();
    assert_eq!(answered.answer.as_deref(), Some("Use the existing behavior."));
    let events = hub.task_events(&task.id, None).unwrap();
    assert!(events.iter().any(|e| e.kind == jgt_core::TaskEventKind::Question && e.body == "Worker asked a question"));
    assert!(events.iter().any(|e| e.kind == jgt_core::TaskEventKind::Answer && e.body == "Worker question answered"));
    assert!(!serde_json::to_string(&events).unwrap().contains(&ask.question));
    assert!(!serde_json::to_string(&events).unwrap().contains(&answer.answer));
    // Agent-supplied metadata on an ordinary question cannot forge a worker question.
    let forged_req = QuestionRequest { kind: jgt_core::MessageKind::Question, prompt: "forged".into(), options: vec![], meta: serde_json::json!({"worker_question":true,"task_id":task.id,"coordinator_id":parent.id}), timeout_secs: Some(30) };
    let forged: jgt_core::Question = worker_client.post(&format!("/v1/sessions/{}/questions", worker.id), &forged_req).await.unwrap();
    assert!(parent_client.post::<_, jgt_core::Question>(&format!("/v1/worker-questions/{}/answer", forged.id), &answer).await.is_err());
    let expired: jgt_core::Question = worker_client.post(&ask_url, &ask).await.unwrap();
    hub.db.board::<_, rusqlite::Error>(|b| b.c.execute("UPDATE questions SET expires_at=0 WHERE id=?1", [&expired.id])).unwrap();
    assert!(parent_client.post::<_, jgt_core::Question>(&format!("/v1/worker-questions/{}/answer", expired.id), &answer).await.is_err());
    let timed_out: jgt_core::Question = worker_client.get(&format!("/v1/worker-questions/{}/wait?timeout=1", expired.id)).await.unwrap();
    assert_eq!(timed_out.status, jgt_core::QuestionStatus::Expired);
    let terminal = hub.db.open_conversation(fixture.project.to_str().unwrap(), &parent.id, "terminal").unwrap();
    let desktop = hub.db.open_conversation(fixture.project.to_str().unwrap(), &parent.id, "desktop").unwrap();
    let turn = hub.db.terminal_send(&terminal.id, &parent.id, "start worker").unwrap();
    hub.db.board::<_, rusqlite::Error>(|b| b.c.execute("INSERT INTO worker_conversation_origins VALUES ('question-launch',?1,?2,?3,?4)", rusqlite::params![worker.external_id,parent.id,terminal.id,turn.id])).unwrap();
    let mut activity = hub.subscribe();
    let isolated: jgt_core::Question = worker_client.post(&ask_url, &ask).await.unwrap();
    assert!(parent_client.post::<_, jgt_core::Question>(&format!("/v1/worker-questions/{}/answer", isolated.id), &answer).await.is_err());
    assert!(hub.answer_worker_question(&parent, Some(&desktop.id), &isolated.id, &answer.answer).is_err());
    assert!(hub.answer_worker_question(&parent, Some(&terminal.id), &isolated.id, &answer.answer).is_ok());
    assert!(hub.answer_worker_question(&parent, Some(&terminal.id), &isolated.id, &answer.answer).is_err());
    let terminal_expired: jgt_core::Question = worker_client.post(&ask_url, &ask).await.unwrap();
    hub.db.board::<_, rusqlite::Error>(|b| b.c.execute("UPDATE questions SET expires_at=0 WHERE id=?1", [&terminal_expired.id])).unwrap();
    let _: jgt_core::Question = worker_client.get(&format!("/v1/worker-questions/{}/wait?timeout=1", terminal_expired.id)).await.unwrap();
    assert!(hub.answer_worker_question(&parent, Some(&terminal.id), &terminal_expired.id, &answer.answer).is_err());
    while let Ok(event) = activity.try_recv() {
        let text = serde_json::to_string(&event).unwrap();
        assert!(!text.contains(&ask.question));
        assert!(!text.contains(&answer.answer));
    }
    log(TaskEventKind::WorkerFinished, "current");
    assert!(worker_client.post::<_, jgt_core::Question>(&ask_url, &ask).await.is_err());
    host_server.abort(); sandbox_server.abort();
}

#[tokio::test]
async fn relay_requires_launch_proof_before_registration_and_for_board_workers() {
    let fixture = Fixture::new();
    let hub = fixture.open();
    let socket = fixture.data.join("relay-proof.sock");
    let server = serve_hub(routes::router(hub.clone()), &socket).await;
    let parent_token = sandbox_token::issue_host_coordinator(&fixture.data, &fixture.project, None, Harness::ClaudeCode).unwrap();
    let parent_client = requester(&socket, &parent_token);
    let parent: Session = parent_client.post("/v1/sessions/register", &register_req("relay-parent", &fixture.project, Some("coordinator"), Some(parent_token))).await.unwrap();
    let terminal = hub.db.open_conversation(fixture.project.to_str().unwrap(), &parent.id, "terminal").unwrap();
    let turn = hub.db.terminal_send(&terminal.id, &parent.id, "start").unwrap();
    let (token, launch) = sandbox_token::issue_launch(&fixture.data, &fixture.project, Some("coder"), Some(&parent.id), Some("relay-worker"), false).unwrap();
    hub.db.board(|b| b.reserve_worker(&launch, None, None)).unwrap();
    hub.db.board::<_, rusqlite::Error>(|b| b.c.execute("INSERT INTO worker_conversation_origins VALUES (?1,'relay-worker',?2,?3,?4)", rusqlite::params![launch.id,parent.id,terminal.id,turn.id])).unwrap();
    let request = RelayRequest { from_session: Some("relay-worker".into()), text: "could not start".into() };
    let path = format!("/v1/sessions/{}/relay", parent.id);
    assert!(HubClient::new(socket.clone()).post::<_, jgt_core::Message>(&path, &request).await.is_err());
    assert!(requester(&socket, &token).post::<_, jgt_core::Message>(&path, &request).await.is_ok());
    assert!(hub.db.terminal_messages(&terminal.id, None, 100).unwrap().iter().any(|m| m.message.body == "could not start"));
    let (board_token, board_launch) = sandbox_token::issue_launch(&fixture.data, &fixture.project, Some("coder"), Some(&parent.id), Some("board-worker"), false).unwrap();
    hub.db.board(|b| b.reserve_worker(&board_launch, None, None)).unwrap();
    let board = RelayRequest { from_session: Some("board-worker".into()), text: "board result".into() };
    assert!(requester(&socket, &board_token).post::<_, jgt_core::Message>(&path, &board).await.is_ok());
    assert!(hub.messages(&parent.id, None, 100).unwrap().iter().any(|m| m.body == "board result"));
    assert!(requester(&socket, &token).post::<_, jgt_core::Message>(&path, &board).await.is_err());
    server.abort();
}

fn as_session_for_test(session: &Session) -> ActorRequest {
    ActorRequest::Session { session: session.id.clone() }
}

fn check_resume_dispatch(
    fixture: &Fixture, hub: &SharedHub, request: &WorkerStartRequest, worker: &Session, prior_id: &str,
) {
    let runner = fixture.data.join("test-worker-runner");
    let unavailable = fixture.data.join("runner-offline");
    fs::rename(&runner, &unavailable).unwrap();
    assert!(hub.start_worker(request).is_err());
    let prior = hub.db.board::<_, rusqlite::Error>(|b| b.c.query_row(
        "SELECT id FROM sandbox_launches WHERE session_id=?1 AND retired=0 AND reported=0",
        [&worker.id], |r| r.get::<_, String>(0))).unwrap();
    assert_eq!(prior, prior_id);
    fs::rename(&unavailable, &runner).unwrap();
    let dispatch = hub.start_worker(request).unwrap();
    assert!(hub.start_worker(request).is_err());
    let evidence = hub.db.board::<_, rusqlite::Error>(|b| b.c.query_row(
        "SELECT continuation,prior,snapshot FROM worker_dispatches WHERE generation=?1", [&dispatch.generation],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))).unwrap();
    assert_eq!(evidence, (worker.id.clone(), prior_id.to_owned(), 1));
}

#[test]
fn sandbox_coder_continuation_reuses_identity_and_rejects_duplicate_launches() {
    let fixture = Fixture::new();
    let hub = fixture.open();
    let project = fixture.project.canonicalize().unwrap();
    let worktree = project.join(".team/worktrees/jgt-1");
    fs::create_dir_all(&worktree).unwrap();
    let token = coordinator_token(&fixture.data, &project);
    let parent = hub.register(&register_req("resume-parent", &project, Some("coordinator"), Some(token.clone()))).unwrap();
    let task = hub.create_task(&CreateTaskRequest { actor: ActorRequest::User, workspace: project.to_string_lossy().into_owned(),
        title: "fixture".into(), description: String::new(), priority: None, status: None, parent_id: None, depends_on: Vec::new() }).unwrap();
    hub.db.board::<_, rusqlite::Error>(|b| b.c.execute("UPDATE tasks SET status='working', run_id='check' WHERE id=?1", [&task.id])).unwrap();
    let (grant, launch) = sandbox_token::issue_launch(&fixture.data, &project, Some("coder"), Some(&parent.id), Some("resume-worker"), false).unwrap();
    hub.db.board(|b| b.reserve_worker(&launch, None, None)).unwrap();
    let credential = sandbox_token::worker_credential(&fixture.data, &grant, Harness::Codex).unwrap();
    let mut registration = register_req("resume-worker", &worktree, Some("coder"), Some(credential));
    registration.parent = Some(parent.id.clone()); registration.harness = Harness::Codex;
    let worker = hub.register(&registration).unwrap();
    hub.end(&worker.id, &EndRequest { reason: "finished".into(), gone: false }).unwrap();
    let mut record = jgt_core::coder_resume::CoderResume { worker:worker.external_id.clone(), role:"coder".into(), coordinator:parent.id.clone(), task:Some(task.id.clone()),
        project:project.clone(), worktree:worktree.clone(), run:project.join(".team/runs/check"), round:1,
        thread:"original-thread".into(), model:"model".into(), effort:"low".into(), resumable:true };
    jgt_core::coder_resume::save(&fixture.data, &record).unwrap();
    let request = WorkerStartRequest { token, parent:parent.id.clone(), session_id:worker.external_id.clone(), resume_worker:Some(worker.id.clone()),
        skill:"coder".into(), task:"fixture".into(), brief_file:".team/runs/check/brief".into(),
        cwd:".team/worktrees/jgt-1".into(), run_dir:".team/runs/check".into(), worktree:Some("jgt-1".into()),
        task_id:Some(task.id.clone()), review_round:None, model:None, effort:None };
    let plan = hub.worker_start_plan(&request).unwrap();
    assert!(plan.plan.args.windows(2).any(|args| args == ["--resume-thread", "original-thread"]));
    let wrong = WorkerStartRequest { cwd:".".into(), ..request.clone() };
    assert!(hub.worker_start_plan(&wrong).is_err());
    record.resumable = false;
    jgt_core::coder_resume::save(&fixture.data, &record).unwrap();
    assert!(hub.worker_start_plan(&request).is_err(), "completed turn needs Board history");
    let started = |external: &str, run: &str| {
        hub.add_task_event(&task.id, None, &TaskEventRequest {
            actor: as_session_for_test(&parent),
            kind: TaskEventKind::WorkerStarted,
            body: String::new(),
            meta: serde_json::json!({"worker": external, "skill": "coder", "run": run}),
        }).unwrap();
    };
    let finished = |ok| {
        hub.add_task_event(&task.id, None, &TaskEventRequest {
            actor: as_session_for_test(&worker),
            kind: TaskEventKind::WorkerFinished,
            body: String::new(),
            meta: serde_json::json!({"worker": worker.external_id, "skill": "coder", "ok": ok}),
        }).unwrap();
    };
    let tracked = |kind, generation: &str| {
        let actor = if kind == TaskEventKind::WorkerStarted { &parent } else { &worker };
        hub.add_task_event(&task.id, None, &TaskEventRequest {
            actor: as_session_for_test(actor), kind, body: String::new(),
            meta: serde_json::json!({"worker": worker.external_id, "skill": "coder",
                "ok": true, "run": "check", "generation": generation}),
        }).unwrap();
        hub.task(&task.id, None).unwrap().current_worker
    };
    tracked(TaskEventKind::WorkerStarted, "prior");
    tracked(TaskEventKind::WorkerStarted, "current");
    assert_eq!(tracked(TaskEventKind::WorkerFinished, "prior"), Some(worker.external_id.clone()));
    finished(true);
    assert!(hub.worker_start_plan(&request).is_err());
    assert_eq!(tracked(TaskEventKind::WorkerFinished, "current"), None);
    assert!(hub.worker_start_plan(&request).is_ok());
    tracked(TaskEventKind::WorkerFinished, "late");
    assert_eq!(tracked(TaskEventKind::WorkerStarted, "late"), None);
    assert!(hub.worker_start_plan(&request).is_err());
    started(&worker.external_id, "other-run");
    finished(true);
    assert!(hub.worker_start_plan(&request).is_err(), "completed turn belongs to a different run");
    started(&worker.external_id, "check");
    finished(false);
    assert!(hub.worker_start_plan(&request).is_err(), "completed record must match a successful turn");
    started(&worker.external_id, "check");
    finished(true);
    set_status(&hub, &task.id, "review");
    assert!(hub.worker_start_plan(&request).is_err(), "review must use its own flow");
    set_status(&hub, &task.id, "working");
    let plan = hub.worker_start_plan(&request).unwrap();
    assert!(plan.plan.args.windows(2).any(|args| args == ["--resume-thread", "original-thread"]));
    check_resume_dispatch(&fixture, &hub, &request, &worker, &launch.id);
    let grant = fixture.handoff("resume-worker", true);
    let token = sandbox_token::worker_credential(&fixture.data, &grant, Harness::Codex).unwrap();
    registration.token = Some(token);
    let resumed = hub.register(&registration).unwrap();
    assert_eq!(resumed.id, worker.id);
    hub.end(&worker.id, &EndRequest { reason: "finished".into(), gone: false }).unwrap();
    started("other-coder", "check");
    hub.add_task_event(&task.id, None, &TaskEventRequest {
        actor: as_session_for_test(&parent),
        kind: TaskEventKind::WorkerFinished,
        body: String::new(),
        meta: serde_json::json!({"worker": "other-coder", "skill": "coder", "ok": true}),
    }).unwrap();
    assert!(hub.worker_start_plan(&request).is_err(), "a later coder superseded the completed turn");
}

#[test]
fn sandbox_git_coder_continuation_reuses_identity_and_rejects_duplicate_launches() {
    git_continuation(false, None);
}

#[test]
fn continuations_recheck_run_stage_and_record_before_execution() {
    for direct in [true, false] {
        for change in ["stage", "run", "record"] {
            git_continuation(direct, Some(change));
        }
    }
}

fn git_continuation(direct: bool, change: Option<&str>) {
    let fixture = Fixture::new();
    if direct {
        Config::default().team.set_team_type_in(&fixture.data, &fixture.project, TeamType::Default).unwrap();
    }
    let hub = fixture.open();
    let project = fixture.project.canonicalize().unwrap();
    let worktree = project.join(".team/worktrees/jgt-1");
    fs::create_dir_all(&worktree).unwrap();
    let token = if direct {
        sandbox_token::issue_host_coordinator(&fixture.data, &project, None, Harness::ClaudeCode).unwrap()
    } else { coordinator_token(&fixture.data, &project) };
    let parent = hub.register(&register_req("resume-parent", &project, Some("coordinator"), Some(token.clone()))).unwrap();
    let task = hub.create_task(&CreateTaskRequest { actor: ActorRequest::User, workspace: project.to_string_lossy().into_owned(),
        title: "fixture".into(), description: String::new(), priority: None, status: None, parent_id: None, depends_on: Vec::new() }).unwrap();
    hub.db.board::<_, rusqlite::Error>(|b| b.c.execute("UPDATE tasks SET status='to_merge', run_id='check' WHERE id=?1", [&task.id])).unwrap();
    let (grant, launch) = sandbox_token::issue_launch(&fixture.data, &project, Some("git-coder"), Some(&parent.id), Some("resume-worker"), false).unwrap();
    let credential = if direct {
        None
    } else {
        hub.db.board(|b| b.reserve_worker(&launch, None, None)).unwrap();
        Some(sandbox_token::worker_credential(&fixture.data, &grant, Harness::Codex).unwrap())
    };
    let mut registration = register_req("resume-worker", &worktree, Some("git-coder"), credential);
    registration.parent = Some(parent.id.clone()); registration.harness = Harness::Codex;
    let worker = hub.register(&registration).unwrap();
    hub.end(&worker.id, &EndRequest { reason: "finished".into(), gone: false }).unwrap();
    let record = jgt_core::coder_resume::CoderResume { worker:worker.external_id.clone(), role:"git-coder".into(), coordinator:parent.id.clone(), task:Some(task.id.clone()),
        project:project.clone(), worktree:worktree.clone(), run:project.join(".team/runs/check"), round:1,
        thread:"original-thread".into(), model:"model".into(), effort:"low".into(), resumable:true };
    jgt_core::coder_resume::save(&fixture.data, &record).unwrap();
    let request = WorkerStartRequest { token, parent:parent.id.clone(), session_id:worker.external_id.clone(), resume_worker:Some(worker.id.clone()),
        skill:"git-coder".into(), task:"fixture".into(), brief_file:".team/runs/check/brief".into(),
        cwd:".team/worktrees/jgt-1".into(), run_dir:".team/runs/check".into(), worktree:Some("jgt-1".into()),
        task_id:Some(task.id.clone()), review_round:None, model:None, effort:None };
    if let Some(change) = change {
        let pause = fixture.data.join("pause");
        fs::write(&pause, "").unwrap();
        if direct {
            let origin = sandbox_token::launch(&fixture.data, &request.token).unwrap();
            let start = HostWorkerStart { request, brief: "fixture".into() };
            hub.start_host_worker(&start, &parent, &origin).unwrap();
        } else {
            hub.start_worker(&request).unwrap();
        }
        fixture.wait_for(&hub, "phase='wrapping'");
        match change {
            "stage" => set_status(&hub, &task.id, "working"),
            "run" => {
                hub.db.board::<_, rusqlite::Error>(|b| b.c.execute(
                    "UPDATE tasks SET run_id='other' WHERE id=?1", [&task.id])).unwrap();
            }
            _ => {
                let changed = jgt_core::coder_resume::CoderResume { thread: "replacement".into(), ..record };
                jgt_core::coder_resume::save(&fixture.data, &changed).unwrap();
            }
        }
        fs::remove_file(pause).unwrap();
        fixture.wait_for(&hub, "exited IS NOT NULL AND harness_pid IS NULL AND phase='execution_refused' AND failure='execution_refused'");
        assert!(!fixture.data.join("worker-handoff").exists());
        return;
    }
    let plan = hub.worker_start_plan(&request).unwrap();
    assert!(plan.plan.args.windows(2).any(|args| args == ["--resume-thread", "original-thread"]));
    let wrong = WorkerStartRequest { cwd:".".into(), ..request.clone() };
    assert!(hub.worker_start_plan(&wrong).is_err());
    check_resume_dispatch(&fixture, &hub, &request, &worker, &launch.id);
    let grant = fixture.handoff("resume-worker", true);
    let token = sandbox_token::worker_credential(&fixture.data, &grant, Harness::Codex).unwrap();
    registration.token = Some(token);
    let resumed = hub.register(&registration).unwrap();
    assert_eq!(resumed.id, worker.id);
}


#[test]
fn completed_git_handoff_resumes_only_the_latest_worker_while_awaiting_merge() {
    let fixture = Fixture::new();
    let hub = fixture.open();
    let project = fixture.project.canonicalize().unwrap();
    let worktree = project.join(".team/worktrees/jgt-1");
    fs::create_dir_all(&worktree).unwrap();
    let token = coordinator_token(&fixture.data, &project);
    let parent = hub.register(&register_req("handoff-parent", &project, Some("coordinator"), Some(token.clone()))).unwrap();
    let task = fixture.task(&hub);
    hub.db.board::<_, rusqlite::Error>(|b| b.c.execute(
        "UPDATE tasks SET status='to_merge', run_id='check', pr_url='https://github.com/example/repo/pull/86' WHERE id=?1",
        [&task.id],
    )).unwrap();
    let (grant, launch) = sandbox_token::issue_launch(&fixture.data, &project, Some("git-coder"), Some(&parent.id), Some("handoff-worker"), false).unwrap();
    hub.db.board(|b| b.reserve_worker(&launch, None, None)).unwrap();
    let credential = sandbox_token::worker_credential(&fixture.data, &grant, Harness::Codex).unwrap();
    let mut registration = register_req("handoff-worker", &worktree, Some("git-coder"), Some(credential));
    registration.parent = Some(parent.id.clone());
    registration.harness = Harness::Codex;
    let worker = hub.register(&registration).unwrap();
    let log = |kind, actor, external: &str| {
        let generation = hub.db.board::<_, rusqlite::Error>(|b| b.c.query_row(
            "SELECT MAX(generation) FROM worker_dispatches WHERE worker=?1", [external],
            |r| r.get::<_, Option<String>>(0))).unwrap();
        hub.add_task_event(&task.id, None, &TaskEventRequest {
            actor: ActorRequest::Session { session: actor }, kind, body: String::new(),
            meta: serde_json::json!({"worker": external, "skill": "git-coder", "ok": true, "generation": generation}),
        }).unwrap();
    };
    hub.end(&worker.id, &EndRequest { reason: "finished".into(), gone: false }).unwrap();
    let legacy_record = jgt_core::coder_resume::CoderResume {
        worker: worker.external_id.clone(), role: "git-coder".into(), coordinator: parent.id.clone(),
        task: Some(task.id.clone()), project: project.clone(), worktree: worktree.clone(),
        run: project.join(".team/runs/check"), round: 1, thread: "handoff-thread".into(),
        model: "model".into(), effort: "low".into(), resumable: false,
    };
    jgt_core::coder_resume::save(&fixture.data, &legacy_record).unwrap();
    let req = WorkerStartRequest {
        token, parent: parent.id.clone(), session_id: worker.external_id.clone(), resume_worker: Some(worker.id.clone()),
        skill: "git-coder".into(), task: "Resume PR handoff".into(), brief_file: ".team/runs/check/brief".into(),
        cwd: ".team/worktrees/jgt-1".into(), run_dir: ".team/runs/check".into(), worktree: Some("jgt-1".into()),
        task_id: Some(task.id.clone()), review_round: None, model: None, effort: None,
    };
    assert!(hub.worker_start_plan(&req).is_err(), "closed record requires a matching handoff in task history");
    for _ in 0..2 {
        log(TaskEventKind::WorkerStarted, parent.id.clone(), &worker.external_id);
        log(TaskEventKind::WorkerFinished, worker.id.clone(), &worker.external_id);
        let set_pr = |url| {
            hub.db.board::<_, rusqlite::Error>(|b| b.c.execute("UPDATE tasks SET pr_url=?2 WHERE id=?1", rusqlite::params![task.id, url])).unwrap();
        };
        set_pr("https://github.com/example/repo/pull/new/jgt/jgt-1");
        assert!(hub.worker_start_plan(&req).is_err(), "a creation shortcut is not a recorded PR");
        set_pr("https://github.com/example/repo/pull/86");
        let plan = hub.worker_start_plan(&req).unwrap();
        assert!(plan.plan.args.windows(2).any(|args| args == ["--resume-thread", "handoff-thread"]));
        hub.start_worker(&req).unwrap();
        assert!(hub.start_worker(&req).is_err(), "an unused continuation reservation excludes duplicates");
        let unused = fixture.handoff("handoff-worker", true);
        registration.token = Some(sandbox_token::worker_credential(&fixture.data, &unused, Harness::Codex).unwrap());
        assert_eq!(hub.register(&registration).unwrap().id, worker.id);
        fixture.finish(&hub);
        hub.end(&worker.id, &EndRequest { reason: "finished".into(), gone: false }).unwrap();
    }
    set_status(&hub, &task.id, "done");
    assert!(hub.worker_start_plan(&req).is_err());
    set_status(&hub, &task.id, "to_merge");
    log(TaskEventKind::WorkerStarted, parent.id.clone(), "new-git-worker");
    assert!(hub.worker_start_plan(&req).is_err(), "a newer worker supersedes the completed handoff");
}


#[test]
fn hub_refuses_worker_dispatch_for_a_task_with_unfinished_prerequisites() {
    let fixture = Fixture::new();
    let hub = fixture.open();
    let project = fixture.project.canonicalize().unwrap();
    let token = coordinator_token(&fixture.data, &project);
    let parent = hub.register(&register_req("dependency-parent", &project, Some("coordinator"), Some(token.clone()))).unwrap();
    let prerequisite = fixture.task(&hub);
    let task = hub.create_task(&CreateTaskRequest {
        actor: ActorRequest::User, workspace: project.to_string_lossy().into_owned(),
        title: "dependent".into(), description: String::new(), priority: None,
        status: Some(jgt_core::TaskStatus::OnQueue), parent_id: None, depends_on: vec![prerequisite.key.clone()],
    }).unwrap();
    let req = WorkerStartRequest {
        token, parent: parent.id, session_id: "blocked-coder".into(), resume_worker: None,
        skill: "coder".into(), task: "implement".into(), brief_file: ".team/runs/check/brief".into(),
        cwd: ".".into(), run_dir: ".team/runs/check".into(), worktree: None,
        task_id: Some(task.id), review_round: None, model: None, effort: None,
    };
    assert!(matches!(hub.worker_start_plan(&req), Err(crate::state::HubError::Conflict(reason)) if reason.contains(&prerequisite.key)));
}

#[test]
fn spec_builder_resumes_repeatedly_in_its_planning_run_without_a_task() {
    let fixture = Fixture::new();
    let hub = fixture.open();
    let project = fixture.project.canonicalize().unwrap();
    let token = coordinator_token(&fixture.data, &project);
    let parent = hub.register(&register_req("planning-parent", &project, Some("coordinator"), Some(token.clone()))).unwrap();
    let mut request = WorkerStartRequest {
        token, parent: parent.id.clone(), session_id: "planning-worker".into(), resume_worker: None,
        skill: "spec-builder".into(), task: "Plan feature".into(), brief_file: ".team/runs/check/brief".into(),
        cwd: ".".into(), run_dir: ".team/runs/check".into(), worktree: None, task_id: None,
        review_round: None, model: None, effort: None,
    };
    let register = |resume| {
        let grant = fixture.handoff("planning-worker", resume);
        let token = sandbox_token::worker_credential(&fixture.data, &grant, Harness::Codex).unwrap();
        let mut registration = register_req("planning-worker", &project, Some("spec-builder"), Some(token));
        registration.parent = Some(parent.id.clone());
        registration.harness = Harness::Codex;
        hub.register(&registration).unwrap()
    };
    hub.start_worker(&request).unwrap();
    let worker = register(false);
    hub.end(&worker.id, &EndRequest { reason: "finished".into(), gone: false }).unwrap();
    request.resume_worker = Some(worker.id.clone());
    let mut record = jgt_core::coder_resume::CoderResume {
        worker: worker.external_id.clone(), role: "spec-builder".into(), coordinator: parent.id.clone(),
        task: None, project: project.clone(), worktree: project.clone(), run: project.join(".team/runs/check"),
        round: 0, thread: "original-thread".into(), model: "model".into(), effort: "low".into(), resumable: true,
    };
    jgt_core::coder_resume::save(&fixture.data, &record).unwrap();
    assert!(hub.start_worker(&request).is_err(), "a disconnected session still has a live runner");
    for _ in 0..2 {
        fixture.finish(&hub);
        hub.end(&worker.id, &EndRequest { reason: "finished".into(), gone: false }).unwrap();
        let task_bound = WorkerStartRequest { task_id: Some("unexpected-task".into()), ..request.clone() };
        assert!(hub.worker_start_plan(&task_bound).is_err());
        let plan = hub.worker_start_plan(&request).unwrap();
        assert!(plan.plan.args.windows(2).any(|args| args == ["--resume-thread", "original-thread"]));
        hub.start_worker(&request).unwrap();
        assert!(hub.start_worker(&request).is_err());
        assert_eq!(register(true).id, worker.id);
    }
    hub.end(&worker.id, &EndRequest { reason: "finished".into(), gone: false }).unwrap();
    fixture.finish(&hub);
    hub.db.board::<_, rusqlite::Error>(|b| b.c.execute(
        "UPDATE worker_dispatches SET harness_status=NULL WHERE rowid=(SELECT MAX(rowid) FROM worker_dispatches)", [])).unwrap();
    assert!(hub.start_worker(&request).is_err(), "runner exit alone cannot release the worker");
    record.resumable = false;
    jgt_core::coder_resume::save(&fixture.data, &record).unwrap();
    assert!(hub.worker_start_plan(&request).is_err(), "context limit retires the thread");
}

#[tokio::test]
async fn codex_coordinator_registers_and_reconnects_on_both_listeners() {
    for host in [true, false] {
        let fixture = Fixture::new();
        let hub = fixture.open();
        let socket = fixture.data.join("coord.sock");
        let server = serve_hub(if host { routes::router(hub.clone()) } else { routes::sandbox_router(hub.clone()) }, &socket).await;
        for resume in [false, true] {
            let token = if host {
                sandbox_token::issue_host_coordinator(&fixture.data, &fixture.project, resume.then_some("codex-parent"), Harness::Codex).unwrap()
            } else {
                sandbox_token::issue_launch_for_harness(&fixture.data, &fixture.project, Some("coordinator"), None, resume.then_some("codex-parent"), resume, Harness::Codex).unwrap().0
            };
            let mut req = register_req("codex-parent", &fixture.project, Some("coordinator"), Some(token.clone()));
            req.harness = Harness::Codex;
            let _: Session = requester(&socket, &token).post("/v1/sessions/register", &req).await.unwrap();
        }
        server.abort();
    }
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
        sandbox_token::issue_host_coordinator(&fixture.data, &fixture.project, None, Harness::ClaudeCode).unwrap()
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
        resume_worker: None,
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
            depends_on: Vec::new(),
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
    let generation = first.or(duplicate).unwrap().generation;
    let registered = hub.db.board::<_, rusqlite::Error>(|b| b.c.query_row(
        "SELECT session,task,review_round FROM worker_dispatches WHERE generation=?1 AND registered IS NOT NULL",
        [&generation], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))).unwrap();
    assert_eq!(registered, (worker.id.clone(), task.id.clone(), 1));
    let path = format!("/v1/workers/dispatch?worker={}&generation={generation}", req.session_id);
    assert!(reviewer.get::<DispatchDiagnostic>(&path).await.is_err());
    if host {
        let evidence: DispatchDiagnostic = coord_client.get(&path).await.unwrap();
        assert_eq!(evidence.direct, Some(false));
        assert_eq!(evidence.session.as_ref(), Some(&worker.id));
        assert!(evidence.board.starts.is_empty());
    } else {
        assert!(coord_client.get::<DispatchDiagnostic>(&path).await.is_err());
        assert!(requester(&host_socket, &coord_token).get::<DispatchDiagnostic>(&path).await.is_err());
    }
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
        resume_worker: None,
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

fn host_request(token: &str, parent: &Session, worker: &str) -> HostWorkerStart {
    HostWorkerStart {
        request: WorkerStartRequest {
            token: token.into(), parent: parent.id.clone(), session_id: worker.into(),
            resume_worker: None, skill: "spec-builder".into(), task: "planning".into(),
            brief_file: String::new(), cwd: ".".into(), run_dir: ".team/runs/check".into(),
            worktree: None, task_id: None, review_round: None, model: None, effort: None,
        },
        brief: "fixture private brief".into(),
    }
}

async fn wait_dispatch(client: &HubClient, worker: &str, phase: &str) -> DispatchDiagnostic {
    let path = format!("/v1/workers/dispatch?worker={worker}");
    for _ in 0..200 {
        let evidence: DispatchDiagnostic = client.get(&path).await.unwrap();
        if evidence.phase == phase && (phase == "harness_spawned" || evidence.exited.is_some()) {
            return evidence;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("dispatch did not reach {phase}");
}

#[tokio::test]
async fn host_dispatch_tracks_the_executor_and_waits_for_the_trusted_runner() {
    let fixture = Fixture::new();
    Config::default().team.set_team_type_in(&fixture.data, &fixture.project, TeamType::Default).unwrap();
    let hub = fixture.open();
    let runner = fixture.data.join("test-worker-runner");
    fs::write(&runner, r#"#!/bin/sh
set -eu
test -n "$JGT_WORKER_REPORT"
test -z "${JGT_WORKER_LAUNCH+x}${JGT_SANDBOX_PROJECT+x}"
observe() {
    printf '%s\n' "$1" >&0
    dd bs=1 count=1 2>/dev/null >/dev/null
}
observe '"entry"'
observe '"binding"'
observe '"wrapping"'
observe '"starting"'
(
    for i in $(seq 1 500); do
        test -e "$JGT_DATA_DIR/finish" && exit 0
        sleep 0.01
    done
    exit 1
) </dev/null &
child=$!
observe "{\"spawned\":$child}"
wait "$child"
observe '{"waited":0}'
observe '"finished"'
"#).unwrap();
    let socket = fixture.data.join("dispatch.sock");
    let server = serve_hub(routes::router(hub.clone()), &socket).await;
    let (token, parent) = sandbox_token::issue_workspace_supervisor(
        &fixture.data, &fixture.project, "dispatch-parent", false, Harness::ClaudeCode, false).unwrap();
    let mut registration = register_req("dispatch-parent", &fixture.project, Some("coordinator"), Some(token.clone()));
    registration.pid = Some(i64::from(std::process::id()));
    let supervisor = requester(&socket, &token);
    let session: Session = supervisor.post("/v1/sessions/register", &registration).await.unwrap();
    let terminal = hub.db.open_conversation(fixture.project.to_str().unwrap(), &session.id, "terminal").unwrap();
    let turn = hub.db.terminal_send(&terminal.id, &session.id, "fixture").unwrap();
    assert!(hub.db.claim_workspace_turn(&terminal.id, turn.id, Some(&parent.id)).unwrap());
    let (executor_token, executor) = sandbox_token::issue_conversation_executor(
        &fixture.data, &parent, &session.external_id).unwrap();
    hub.db.board(|b| b.reserve_conversation_executor(&executor, &parent, &session, &terminal.id, turn.id)).unwrap();
    let client = requester(&socket, &executor_token);
    let legacy = format!("/v1/sessions/{}/conversations/{}/turns/{}/workers", session.id, terminal.id, turn.id);
    let arbitrary = SendRequest { text: "untracked".into() };
    assert!(client.post::<_, SendRequest>(&legacy, &arbitrary).await.is_err());
    let (_, reporter) = sandbox_token::issue_launch(&fixture.data, &fixture.project, Some("reporter"),
        Some(&session.id), Some("untracked"), false).unwrap();
    assert!(!hub.valid_reporter(&reporter, registration.pid));
    let request = host_request(&executor_token, &session, "tracked");
    let start = "/v1/workers/host-start";
    assert!(supervisor.post::<_, WorkerStartResponse>(start, &request).await.is_err());
    let answer: WorkerStartResponse = client.post(start, &request).await.unwrap();
    let active = wait_dispatch(&client, "tracked", "harness_spawned").await;
    assert_eq!(active.generation.as_ref(), Some(&answer.generation));
    assert_eq!(active.turn, Some(turn.id));
    assert_eq!(active.conversation.as_ref(), Some(&terminal.id));
    assert_eq!(active.reservation, "reporter");
    assert!(active.runner_start.is_some());
    assert!(active.harness_start.is_some());
    let mut tracked = reporter.clone();
    tracked.external_id = Some("tracked".into());
    tracked.id = hub.db.board::<_, rusqlite::Error>(|b| b.c.query_row(
        "SELECT launch FROM worker_dispatches WHERE generation=?1", [&answer.generation], |row| row.get(0))).unwrap();
    assert!(hub.valid_reporter(&tracked, active.runner_pid));
    assert!(!hub.valid_reporter(&tracked, active.harness_pid));
    assert!(client.post::<_, WorkerStartResponse>(start, &request).await.is_err());
    let mut worker = register_req("tracked", &fixture.project, Some("spec-builder"), None);
    worker.parent = Some(session.id.clone());
    worker.pid = active.harness_pid;
    worker.harness = Harness::Codex;
    assert!(hub.register_from_peer(&worker, registration.pid).is_err());
    let registered = hub.register_from_peer(&worker, active.runner_pid).unwrap();
    fs::write(fixture.data.join("finish"), "").unwrap();
    let result = wait_dispatch(&client, "tracked", "finished").await;
    assert!(!hub.valid_reporter(&tracked, active.runner_pid));
    assert_eq!(result.runner_status, Some(0));
    assert_eq!(result.harness_status, Some(0));
    assert!(matches!(result.disposition, DispatchDisposition::Completed));
    assert_eq!(result.session, Some(registered.id));
    assert_eq!(result.phases.len(), 7);
    let path = "/v1/workers/dispatch?worker=tracked";
    let before = hub.db.board::<_, rusqlite::Error>(|b| b.c.query_row("SELECT phase,registered,exited FROM worker_dispatches", [],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)))).unwrap();
    let json = client.get::<serde_json::Value>(path).await.unwrap().to_string();
    assert!(!json.contains(&executor_token) && !json.contains("fixture private") && !json.contains("dispatch-parent"));
    let after = hub.db.board::<_, rusqlite::Error>(|b| b.c.query_row("SELECT phase,registered,exited FROM worker_dispatches", [],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)))).unwrap();
    assert_eq!(before, after);
    assert!(HubClient::new(socket.clone()).get::<DispatchDiagnostic>(path).await.is_err());
    assert!(hub.db.interrupt_turn(&terminal.id, turn.id).unwrap());
    assert!(client.get::<DispatchDiagnostic>(path).await.is_err());
    assert!(client.post::<_, WorkerStartResponse>(start, &request).await.is_err());
    server.abort();
}

#[tokio::test]
async fn synchronous_failure_and_early_exit_have_distinct_evidence() {
    let fixture = Fixture::new();
    Config::default().team.set_team_type_in(&fixture.data, &fixture.project, TeamType::Default).unwrap();
    let hub = fixture.open();
    let socket = fixture.data.join("dispatch.sock");
    let server = serve_hub(routes::router(hub.clone()), &socket).await;
    let token = sandbox_token::issue_host_coordinator(&fixture.data, &fixture.project, None, Harness::ClaudeCode).unwrap();
    let client = requester(&socket, &token);
    let parent: Session = client.post("/v1/sessions/register",
        &register_req("parent", &fixture.project, Some("coordinator"), Some(token.clone()))).await.unwrap();
    let start = "/v1/workers/host-start";
    let request = host_request(&token, &parent, "retry");
    let runner = fixture.data.join("test-worker-runner");
    fs::write(&runner, "#!/missing/fixture-interpreter\n").unwrap();
    fs::write(fixture.data.join("briefs"), "obstruction").unwrap();
    assert!(client.post::<_, WorkerStartResponse>(start, &request).await.is_err());
    let path = "/v1/workers/dispatch?worker=retry";
    let brief: DispatchDiagnostic = client.get(path).await.unwrap();
    assert_eq!(brief.phase, "brief_failed");
    fs::remove_file(fixture.data.join("briefs")).unwrap();
    assert!(client.post::<_, WorkerStartResponse>(start, &request).await.is_err());
    let spawn: DispatchDiagnostic = client.get(path).await.unwrap();
    assert_eq!(spawn.phase, "spawn_failed");
    assert_eq!(spawn.reservation, "absent");
    assert!(spawn.runner_pid.is_none());
    assert_ne!(spawn.generation, brief.generation);
    fs::write(&runner, "#!/bin/sh\nexit 37\n").unwrap();
    let answer: WorkerStartResponse = client.post(start, &request).await.unwrap();
    let early = wait_dispatch(&client, "retry", "spawned").await;
    assert_eq!(early.runner_status, Some(37 << 8));
    assert_eq!(early.generation, Some(answer.generation));
    assert!(matches!(early.disposition, DispatchDisposition::Indeterminate | DispatchDisposition::ProcessIdentityChanged));
    let first: DispatchDiagnostic = client.get(&format!("{path}&generation={}", brief.generation.unwrap())).await.unwrap();
    assert_eq!(first.phase, "brief_failed");
    let other = fixture.data.join("other");
    fs::create_dir_all(&other).unwrap();
    let token = sandbox_token::issue_host_coordinator(&fixture.data, &other, None, Harness::ClaudeCode).unwrap();
    let foreign = requester(&socket, &token);
    let _: Session = foreign.post("/v1/sessions/register", &register_req("other", &other, Some("coordinator"), Some(token))).await.unwrap();
    assert!(foreign.get::<DispatchDiagnostic>(path).await.is_err());
    server.abort();
}

#[tokio::test]
async fn sandbox_runner_failures_are_observed_without_worker_api_reports() {
    let fixture = Fixture::new();
    let hub = fixture.open();
    let socket = fixture.data.join("dispatch.sock");
    let server = serve_hub(routes::router(hub.clone()), &socket).await;
    let token = sandbox_token::issue_host_coordinator(&fixture.data, &fixture.project, None, Harness::ClaudeCode).unwrap();
    let client = requester(&socket, &token);
    let parent: Session = client.post("/v1/sessions/register",
        &register_req("parent", &fixture.project, Some("coordinator"), Some(token.clone()))).await.unwrap();
    let runner = fixture.data.join("test-worker-runner");
    for (worker, steps, expected) in [
        ("bind", "entry binding", "binding"),
        ("wrap", "entry binding wrapping", "wrapping"),
        ("child", "entry binding wrapping starting", "starting"),
    ] {
        let task = fixture.task(&hub);
        let mut request = host_request(&token, &parent, worker).request;
        request.skill = "reviewer".into();
        request.task_id = Some(task.id.clone());
        request.review_round = Some(1);
        request.brief_file = ".team/runs/check/brief".into();
        fs::write(&runner, format!(r#"#!/bin/sh
set -eu
printf '%s' "$JGT_WORKER_LAUNCH" > "$JGT_DATA_DIR/worker-handoff"
for step in {steps} start_failed; do
    printf '"%s"\n' "$step" >&0
    dd bs=1 count=1 2>/dev/null >/dev/null
done
exit 11
"#)).unwrap();
        let _: WorkerStartResponse = client.post("/v1/workers/start", &request).await.unwrap();
        let failed = wait_dispatch(&client, worker, "start_failed").await;
        assert_eq!(failed.failure.as_deref(), Some(expected));
        assert_eq!(failed.runner_status, Some(11 << 8));
        assert_eq!(failed.reservation, "reserved");
        let credential = fixture.register_credential(worker);
        let mut late = register_req(worker, &fixture.project, Some("reviewer"), Some(credential));
        late.parent = Some(parent.id.clone());
        assert!(hub.register(&late).is_err());
        assert!(hub.db.session_by_external(Harness::ClaudeCode, worker).unwrap().is_none());
        assert_eq!(failed.task.as_ref(), Some(&task.id));
        assert!(failed.registered.is_none() && failed.harness_pid.is_none());
        assert!(matches!(failed.disposition, DispatchDisposition::PreStartFailure));
        assert!(client.post::<_, WorkerStartResponse>("/v1/workers/start", &request).await.is_err());
    }
    server.abort();
}

#[test]
fn reviewer_grants_retired_during_wrapping_release_capacity_after_exit() {
    let fixture = Fixture::new();
    let hub = fixture.open();
    let token = coordinator_token(&fixture.data, &fixture.project);
    let parent = hub.register(&register_req("parent", &fixture.project, Some("coordinator"), Some(token.clone()))).unwrap();
    let task = fixture.task(&hub);
    let mut fresh = host_request(&token, &parent, "fresh").request;
    fresh.skill = "reviewer".into();
    fresh.task_id = Some(task.id.clone());
    fresh.review_round = Some(1);
    fresh.brief_file = ".team/runs/check/brief".into();
    let pause = fixture.data.join("pause");
    fs::write(&pause, "").unwrap();
    let limit = jgt_core::config::WIP_LIMIT_RANGE.1;
    for index in 0..limit {
        let request = WorkerStartRequest { session_id: format!("review-{index}"), ..fresh.clone() };
        hub.start_worker(&request).unwrap();
        fixture.wait_for(&hub, "phase='wrapping'");
    }
    set_status(&hub, &task.id, "working");
    set_status(&hub, &task.id, "review");
    assert!(hub.start_worker(&fresh).is_err());
    fs::remove_file(pause).unwrap();
    fixture.wait_for(&hub, "NOT EXISTS(SELECT 1 FROM worker_dispatches WHERE exited IS NULL)");
    let refused = hub.db.board::<_, rusqlite::Error>(|b| b.c.query_row(
        "SELECT COUNT(*) FROM worker_dispatches d JOIN sandbox_launches l ON l.id=d.launch
         WHERE l.retired=1 AND d.phase='execution_refused' AND d.failure='execution_refused'
         AND d.runner_status IS NOT NULL AND d.harness_pid IS NULL AND d.registered IS NULL",
        [], |r| r.get::<_, u8>(0))).unwrap();
    assert_eq!(refused, limit);
    assert!(!fixture.data.join("worker-handoff").exists());
    hub.start_worker(&fresh).unwrap();
    fixture.handoff("fresh", false);
    fixture.finish(&hub);
}

#[test]
fn only_verified_pre_start_refusal_releases_coder_capacity() {
    for interrupted in [false, true] {
        let fixture = Fixture::new();
        let hub = fixture.open();
        let token = coordinator_token(&fixture.data, &fixture.project);
        let parent = hub.register(&register_req("parent", &fixture.project, Some("coordinator"), Some(token.clone()))).unwrap();
        let task = fixture.task(&hub);
        set_status(&hub, &task.id, "working");
        let mut first = host_request(&token, &parent, "first").request;
        first.skill = "coder".into();
        first.brief_file = ".team/runs/check/brief".into();
        first.task_id = Some(task.id.clone());
        let fresh = WorkerStartRequest { session_id: "fresh".into(), ..first.clone() };
        let pause = fixture.data.join("pause");
        fs::write(&pause, "").unwrap();
        hub.start_worker(&first).unwrap();
        fixture.wait_for(&hub, "phase='wrapping'");
        assert!(hub.start_worker(&fresh).is_err());
        if interrupted {
            fs::write(fixture.data.join("interrupt"), "").unwrap();
        } else {
            hub.db.board::<_, rusqlite::Error>(|b| b.c.execute("UPDATE tasks SET archived=1 WHERE id=?1", [&task.id])).unwrap();
        }
        fs::remove_file(pause).unwrap();
        fixture.wait_for(&hub, "exited IS NOT NULL AND runner_status IS NOT NULL AND harness_pid IS NULL");
        assert!(!fixture.data.join("worker-handoff").exists());
        if interrupted {
            fixture.wait_for(&hub, "phase='starting' AND failure='supervision_interrupted'");
            fs::remove_file(fixture.data.join("interrupt")).unwrap();
            assert!(hub.start_worker(&fresh).is_err());
        } else {
            fixture.wait_for(&hub, "phase='execution_refused' AND failure='execution_refused'");
            hub.db.board::<_, rusqlite::Error>(|b| b.c.execute("UPDATE tasks SET archived=0 WHERE id=?1", [&task.id])).unwrap();
            hub.start_worker(&fresh).unwrap();
            fixture.handoff("fresh", false);
            fixture.finish(&hub);
        }
    }
}

#[test]
fn concurrent_coder_reservations_and_late_registration_are_refused() {
    let fixture = Fixture::new();
    let hub = fixture.open();
    let token = coordinator_token(&fixture.data, &fixture.project);
    let parent = hub.register(&register_req("parent", &fixture.project, Some("coordinator"), Some(token.clone()))).unwrap();
    let task = fixture.task(&hub);
    set_status(&hub, &task.id, "working");
    let mut first = host_request(&token, &parent, "first").request;
    first.skill = "coder".into();
    first.brief_file = ".team/runs/check/brief".into();
    first.task_id = Some(task.id);
    let second = WorkerStartRequest { session_id: "second".into(), ..first.clone() };
    let (a, b) = std::thread::scope(|scope| {
        let a = scope.spawn(|| hub.start_worker(&first));
        let b = scope.spawn(|| hub.start_worker(&second));
        (a.join().unwrap(), b.join().unwrap())
    });
    assert_ne!(a.is_ok(), b.is_ok());
    let worker = if a.is_ok() { "first" } else { "second" };
    let credential = fixture.register_credential(worker);
    let mut registration = register_req(worker, &fixture.project, Some("coder"), Some(credential));
    registration.parent = Some(parent.id);
    let restarted = Hub::with_data_dir(Db::open(&fixture.data.join("hub.db")).unwrap(), Config::default(), fixture.data.clone());
    assert!(restarted.register(&registration).is_err());
    fixture.finish(&hub);
    assert!(hub.register(&registration).is_err());
    assert!(hub.db.session_by_external(Harness::ClaudeCode, worker).unwrap().is_none());
}

#[tokio::test]
async fn worker_reconnect_reserves_and_rebinds_both_routes() {
    for direct in [false, true] {
        let fixture = Fixture::new();
        if direct {
            Config::default().team.set_team_type_in(&fixture.data, &fixture.project, TeamType::Default).unwrap();
        }
        let hub = fixture.open();
        let parent_token = if direct { None } else { Some(coordinator_token(&fixture.data, &fixture.project)) };
        let parent = hub.register(&register_req("parent", &fixture.project, Some("coordinator"), parent_token)).unwrap();
        let token = if direct {
            None
        } else {
            let (grant, launch) = sandbox_token::issue_launch(&fixture.data, &fixture.project, Some("coder"),
                Some(&parent.id), Some("reconnect-worker"), false).unwrap();
            hub.db.board(|b| b.reserve_worker(&launch, None, None)).unwrap();
            Some(sandbox_token::worker_credential(&fixture.data, &grant, Harness::ClaudeCode).unwrap())
        };
        let mut registration = register_req("reconnect-worker", &fixture.project, Some("coder"), token);
        registration.parent = Some(parent.id.clone());
        let worker = hub.register(&registration).unwrap();
        if !direct {
            hub.end(&worker.id, &EndRequest { reason: "finished".into(), gone: false }).unwrap();
            let (grant, _) = sandbox_token::issue_launch(&fixture.data, &fixture.project, Some("coder"),
                Some(&parent.id), Some("reconnect-worker"), true).unwrap();
            let mut untracked = registration.clone();
            untracked.token = Some(sandbox_token::worker_credential(&fixture.data, &grant, Harness::ClaudeCode).unwrap());
            assert!(hub.register(&untracked).is_err());
        }
        let socket = fixture.data.join("reconnect.sock");
        let server = serve_hub(routes::router(hub.clone()), &socket).await;
        let client = HubClient::new(socket);
        for _ in 0..2 {
            let disconnected = hub.end(&worker.id, &EndRequest { reason: "finished".into(), gone: false }).unwrap();
            jgt_core::launch::reconnect(&client, &disconnected, ReconnectMode::Background).await.unwrap();
            fixture.wait_for(&hub, "phase='harness_spawned'");
            let pid = hub.db.board::<_, rusqlite::Error>(|b| b.c.query_row(
                "SELECT runner_pid FROM worker_dispatches WHERE continuation=?1 AND direct=?2 AND exited IS NULL",
                rusqlite::params![worker.id,direct], |r| r.get::<_, i64>(0))).unwrap();
            if !direct {
                let grant = fixture.handoff("reconnect-worker", true);
                registration.token = Some(sandbox_token::worker_credential(&fixture.data, &grant, Harness::ClaudeCode).unwrap());
            }
            assert_eq!(hub.register_from_peer(&registration, Some(pid)).unwrap().id, worker.id);
            fixture.finish(&hub);
        }
        server.abort();
    }
}
