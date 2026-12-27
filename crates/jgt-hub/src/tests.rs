//! Behaviour tests for the hub's message routing rules.

use crate::{
    db::Db,
    state::{Hub, HubError, SharedHub},
};
use jgt_core::{
    Delivery, Direction, Harness, MessageKind, QuestionStatus, ReconnectMode, SessionStatus,
    api::*,
    config::{Config, TeamType},
};
use std::time::Duration;

mod reviewer_launch;
mod conversations;
mod two_client_e2e;

/// The hub tests' registry folder: a per-process temp dir, emptied once per run, so tests never
/// touch the user's data directory.
fn test_data_dir() -> &'static std::path::Path {
    static DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("jgt-hub-registry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    })
}

fn hub_with(db: Db, config: Config) -> SharedHub {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let data_dir = test_data_dir().join(format!("hub-{}", NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::write(data_dir.join("config.toml"), toml::to_string(&config).unwrap()).unwrap();
    Hub::with_data_dir(db, config, data_dir)
}

fn save_test_config(hub: &Hub, config: Config) {
    std::fs::write(hub.data_dir().join("config.toml"), toml::to_string(&config).unwrap()).unwrap();
    *hub.config.write().unwrap() = config;
}

fn hub() -> SharedHub {
    let mut config = Config::default();
    config.notifications.enabled = false;
    config.git.auto_commit = true;
    config.git.auto_push = true;
    config.git.auto_open_pr = true;
    config.git.auto_merge_pr = true;
    hub_with(Db::open(std::path::Path::new(":memory:")).unwrap(), config)
}

fn register(hub: &Hub, harness: Harness, ext: &str, pid: Option<i64>) -> jgt_core::Session {
    hub.register(&RegisterRequest {
        harness,
        external_id: ext.into(),
        cwd: Some("/tmp/project".into()),
        title: None,
        pid,
        transcript_path: None,
        source: Some("startup".into()),
        role: None,
        parent: None,
        token: None,
    })
    .unwrap()
}

fn say(hub: &Hub, id: &str, kind: MessageKind, body: &str) {
    hub.agent_message(
        id,
        &AgentMessageRequest {
            kind,
            body: body.into(),
            meta: serde_json::Value::Null,
        },
    )
    .unwrap();
}

#[test]
fn register_is_idempotent_and_keeps_the_same_chat() {
    let hub = hub();
    let a = register(&hub, Harness::ClaudeCode, "abc", None);
    let b = register(&hub, Harness::ClaudeCode, "abc", None);
    assert_eq!(a.id, b.id);
    let other = register(&hub, Harness::Opencode, "abc", None);
    assert_ne!(
        a.id, other.id,
        "the same id in another harness is another session"
    );
    assert_eq!(hub.db.sessions(true).unwrap().len(), 2);
}

#[test]
fn workflow_migration_preserves_cards_and_live_workers() {
    use crate::db::NewTask;
    use jgt_core::{Actor, TaskEventKind, TaskPriority, TaskStatus};
    use serde_json::json;

    let hub = hub();
    let worker = register(&hub, Harness::ClaudeCode, "legacy-worker", None);
    hub.db.set_role(&worker.id, "git-coder").unwrap();
    let (testing, pushing, merging) = hub.db.board::<_, rusqlite::Error>(|b| {
        let task = |title, status| b.insert_task(&NewTask {
            workspace: "/tmp/project", title, description: "", priority: TaskPriority::Normal,
            status, parent_id: None,
        });
        let testing = task("Verify", TaskStatus::Testing)?;
        let mut pushing = task("Ship", TaskStatus::ToPush)?;
        pushing.run_id = Some("recorded-run".into());
        pushing.worktree = Some("existing-worktree".into());
        b.save(&pushing)?;
        b.insert_event(&pushing.id, TaskEventKind::WorkerStarted, &Actor::Hub, "Launched Git-coder",
            &json!({"worker": worker.external_id, "skill": "git-coder"}))?;
        let merging = task("Already waiting for merge", TaskStatus::ToMerge)?;
        Ok((testing, pushing, merging))
    }).unwrap();

    for _ in 0..2 {
        hub.db.migrate_independent_workflow().unwrap();
    }

    assert_ne!(hub.session(&worker.id).unwrap().status, SessionStatus::Ended);
    assert_eq!(hub.task(&testing.id, None).unwrap().status, TaskStatus::Working);
    assert_eq!(hub.task(&merging.id, None).unwrap().status, TaskStatus::ToMerge);
    let migrated = hub.task(&pushing.id, None).unwrap();
    assert_eq!(migrated.status, TaskStatus::Review);
    assert_eq!(migrated.run_id, pushing.run_id);
    assert_eq!(migrated.worktree, pushing.worktree);
    assert!(migrated.current_worker.is_some());
    let events = hub.db.board::<_, rusqlite::Error>(|b| b.events(&pushing.id)).unwrap();
    assert_eq!(events.iter().filter(|event| event.kind == TaskEventKind::WorkerFinished).count(), 0);
    assert_eq!(events.iter().filter(|event| event.kind == TaskEventKind::Moved).count(), 1);
}

fn token_test_hub(name: &str) -> (SharedHub, std::path::PathBuf) {
    token_test_hub_with_cli(name, None)
}

fn token_test_hub_with_cli(
    name: &str,
    worker_cli: Option<std::path::PathBuf>,
) -> (SharedHub, std::path::PathBuf) {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let data_dir = std::env::temp_dir().join(format!(
        "jgt-hub-{name}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&data_dir);
    std::fs::create_dir_all(&data_dir).unwrap();
    let hub = Hub::with_data_dir_and_cli(
        Db::open(std::path::Path::new(":memory:")).unwrap(),
        Config::default(),
        data_dir.clone(),
        worker_cli,
    );
    (hub, data_dir)
}

fn coordinator_token(data: &std::path::Path, project: &std::path::Path) -> String {
    jgt_core::sandbox_token::issue_launch(data, project, Some(jgt_core::COORDINATOR), None, None, false).unwrap().0
}

fn register_req(
    external_id: &str,
    cwd: &std::path::Path,
    role: Option<&str>,
    token: Option<String>,
) -> RegisterRequest {
    RegisterRequest {
        harness: Harness::ClaudeCode,
        external_id: external_id.into(),
        cwd: Some(cwd.to_string_lossy().into_owned()),
        title: None,
        pid: None,
        transcript_path: None,
        source: Some("startup".into()),
        role: role.map(str::to_owned),
        parent: None,
        token,
    }
}

fn policy_test_token(hub: &Hub, data: &std::path::Path, project: &std::path::Path) -> String {
    let id = ulid::Ulid::generate().to_string();
    let parent = hub.db.current_coordinator(project.to_str().unwrap()).unwrap();
    let role = if parent.is_some() { "coder" } else { "coordinator" };
    let token = jgt_core::sandbox_token::issue_launch(data, project, Some(role), parent.as_ref().map(|s| s.id.as_str()), Some(&id), false).unwrap().0;
    let mut req = register_req(&id, project, Some(role), Some(token.clone()));
    req.parent = parent.map(|s| s.id);
    hub.register_sandbox(&req, project).unwrap();
    token
}

#[test]
fn a_sandbox_token_tags_the_session_with_its_project_and_not_the_reported_cwd() {
    let (hub, data_dir) = token_test_hub("sandbox-tag");
    let project = data_dir.join("team-project");
    let worktree = project.join(".team/worktrees/jgt-1");
    let foreign = data_dir.join("default-project");
    std::fs::create_dir_all(&worktree).unwrap();
    std::fs::create_dir_all(&foreign).unwrap();
    let project = project.canonicalize().unwrap();
    let token = coordinator_token(&data_dir, &project);

    // A sandboxed agent reporting a folder inside another (default) project is tagged with its
    // own project; the foreign cwd is not kept.
    let session = hub
        .register(&register_req(
            "sandbox-coord",
            &foreign,
            Some(jgt_core::COORDINATOR),
            Some(token.clone()),
        ))
        .unwrap();
    assert_eq!(
        session.sandbox_project.as_deref(),
        Some(project.to_string_lossy().as_ref())
    );
    assert_eq!(
        session.cwd.as_deref(),
        Some(project.to_string_lossy().as_ref())
    );

    // A worktree inside the tagged project is kept, so a worker still resumes where it ran.
    let worker = hub
        .register(&register_req(
            "sandbox-worker",
            &worktree,
            Some("coder"),
            Some(jgt_core::sandbox_token::issue_launch(&data_dir, &project, Some("coder"), None, Some("sandbox-worker"), false).unwrap().0),
        ))
        .unwrap();
    assert_eq!(
        worker.sandbox_project.as_deref(),
        Some(project.to_string_lossy().as_ref())
    );
    assert_eq!(
        worker.cwd.as_deref(),
        Some(worktree.to_string_lossy().as_ref())
    );

    // No list API output may carry the token (only the project tag, which is not secret).
    let list = SessionsResponse {
        sessions: hub.db.sessions(true).unwrap(),
    };
    let json = serde_json::to_string(&list).unwrap();
    assert!(!json.contains(&token), "{json}");
    assert!(json.contains(session.sandbox_project.as_deref().unwrap()));
    assert!(!jgt_core::sandbox_token::file(&data_dir, &token).starts_with(&project));
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[test]
fn a_register_with_an_unknown_or_malformed_token_is_rejected() {
    let (hub, data_dir) = token_test_hub("bad-token");
    let project = data_dir.join("project");
    std::fs::create_dir_all(&project).unwrap();

    let zero = "0".repeat(64);
    for token in ["not-a-token", "", zero.as_str()] {
        let error = hub
            .register(&register_req(
                "sandbox-coord",
                &project,
                Some(jgt_core::COORDINATOR),
                Some(token.into()),
            ))
            .unwrap_err();
        assert!(
            matches!(error, HubError::Forbidden(_)),
            "{token}: {error:?}"
        );
    }
    assert!(
        hub.db.sessions(true).unwrap().is_empty(),
        "a rejected register creates no session"
    );

    // A request without a token is the unchanged default-team flow.
    let untagged = hub
        .register(&register_req("plain", &project, None, None))
        .unwrap();
    assert_eq!(untagged.sandbox_project, None);
    let _ = std::fs::remove_dir_all(&data_dir);
}

/// Serves `router` on `socket` until the handle is aborted.
async fn serve_hub(router: axum::Router, socket: &std::path::Path) -> tokio::task::JoinHandle<()> {
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    let _ = std::fs::remove_file(socket);
    let listener = tokio::net::UnixListener::bind(socket).unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router.into_make_service_with_connect_info::<crate::routes::SandboxPeer>()).await;
    })
}

#[tokio::test]
async fn the_sandbox_socket_rejects_untagged_registers_and_tags_token_registers() {
    use crate::routes;
    use axum::http::StatusCode;
    use jgt_core::{ClientError, HubClient};

    let (hub, data_dir) = token_test_hub("sandbox-socket");
    let project = data_dir.join("team-project");
    std::fs::create_dir_all(&project).unwrap();
    let project = project.canonicalize().unwrap();
    let token = coordinator_token(&data_dir, &project);
    let host_socket = data_dir.join("host.sock");
    let sandbox_socket = jgt_core::paths::sandbox_socket_path(&data_dir);
    let host_server = serve_hub(routes::router(hub.clone()), &host_socket).await;
    let sandbox_server = serve_hub(routes::sandbox_router(hub.clone()), &sandbox_socket).await;
    let forbidden = |error: ClientError| matches!(error, ClientError::Status { status, .. } if status == StatusCode::FORBIDDEN);

    // No launch token at all: rejected before any route runs.
    let anonymous = HubClient::new(sandbox_socket.clone());
    let error = anonymous
        .get::<jgt_core::api::HealthResponse>("/v1/health")
        .await
        .unwrap_err();
    let text = error.to_string();
    assert!(forbidden(error), "{text}");

    // A cleared sandbox token cannot establish trusted Hub session state either.
    let error = anonymous
        .get::<SessionsResponse>("/v1/sessions?archived=true")
        .await
        .unwrap_err();
    let text = error.to_string();
    assert!(forbidden(error), "{text}");

    // A token in the body does not help without the header: every request needs it.
    let body_token = register_req("sandbox-body-only", &project, None, Some(token.clone()));
    let error = anonymous
        .post::<_, jgt_core::Session>("/v1/sessions/register", &body_token)
        .await
        .unwrap_err();
    let text = error.to_string();
    assert!(forbidden(error), "{text}");

    // A valid header but no register token is rejected, never stored as an untagged session.
    let with_token = HubClient::new(sandbox_socket.clone()).with_token(Some(token.clone()));
    let untagged = register_req(
        "sandbox-untagged",
        &project,
        Some(jgt_core::COORDINATOR),
        None,
    );
    let error = with_token
        .post::<_, jgt_core::Session>("/v1/sessions/register", &untagged)
        .await
        .unwrap_err();
    let text = error.to_string();
    assert!(forbidden(error), "{text}");
    assert!(
        hub.db.sessions(true).unwrap().is_empty(),
        "rejected registers create no session"
    );

    // With its launch token the session is tagged with the token's project.
    let tagged = register_req(
        "sandbox-tagged",
        &project,
        Some(jgt_core::COORDINATOR),
        Some(token),
    );
    let session = with_token
        .post::<_, jgt_core::Session>("/v1/sessions/register", &tagged)
        .await
        .unwrap();
    assert_eq!(
        session.sandbox_project.as_deref(),
        Some(project.to_string_lossy().as_ref())
    );

    // The original socket still accepts an untagged registration (the default-team flow).
    let host = HubClient::new(host_socket.clone());
    let untagged = register_req("default-team", &project, None, None);
    let session = host
        .post::<_, jgt_core::Session>("/v1/sessions/register", &untagged)
        .await
        .unwrap();
    assert_eq!(session.sandbox_project, None);

    host_server.abort();
    sandbox_server.abort();
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn the_sandbox_git_policy_is_authorized_scoped_and_live() {
    use crate::routes;
    use axum::http::StatusCode;
    use jgt_core::{ClientError, HubClient};

    let (hub, data_dir) = token_test_hub("sandbox-git-policy");
    let mut config = hub.config();
    config.git.branch_pattern = "feature/{key}-{slug}".into();
    config.git.auto_commit = false;
    config.git.auto_push = false;
    config.git.auto_open_pr = true;
    config.git.auto_merge_pr = false;
    let configured_git = config.git.clone();
    config.independent_git_author.name = "Ada Example".into();
    config.independent_git_author.email = "ada@example.com".into();
    std::fs::write(data_dir.join("config.toml"), toml::to_string(&config).unwrap()).unwrap();

    let independent_project = data_dir.join("independent-project");
    let default_project = data_dir.join("default-project");
    std::fs::create_dir_all(&independent_project).unwrap();
    std::fs::create_dir_all(&default_project).unwrap();
    let independent_project = independent_project.canonicalize().unwrap();
    let default_project = default_project.canonicalize().unwrap();
    hub.config()
        .team
        .set_team_type_in(&data_dir, &independent_project, TeamType::Independent)
        .unwrap();
    hub.config()
        .team
        .set_team_type_in(&data_dir, &default_project, TeamType::Default)
        .unwrap();
    let independent_token = policy_test_token(&hub, &data_dir, &independent_project);
    let default_token = policy_test_token(&hub, &data_dir, &default_project);
    let sandbox_socket = jgt_core::paths::sandbox_socket_path(&data_dir);
    let host_socket = data_dir.join("host.sock");
    let sandbox_server = serve_hub(routes::sandbox_router(hub.clone()), &sandbox_socket).await;
    let host_server = serve_hub(routes::router(hub.clone()), &host_socket).await;

    let anonymous = HubClient::new(sandbox_socket.clone());
    let error = anonymous
        .get::<SandboxGitPolicyResponse>("/v1/sandbox/git-policy")
        .await
        .unwrap_err();
    assert!(matches!(error, ClientError::Status { status, .. } if status == StatusCode::FORBIDDEN));

    let invalid = HubClient::new(sandbox_socket.clone()).with_token(Some("invalid-token".into()));
    let error = invalid
        .get::<SandboxGitPolicyResponse>("/v1/sandbox/git-policy")
        .await
        .unwrap_err();
    assert!(matches!(error, ClientError::Status { status, .. } if status == StatusCode::FORBIDDEN));

    let independent = HubClient::new(sandbox_socket.clone()).with_token(Some(independent_token));
    let independent_policy = independent
        .get::<SandboxGitPolicyResponse>("/v1/sandbox/git-policy")
        .await
        .unwrap();
    assert_eq!(independent_policy.team_type, TeamType::Independent);
    assert_eq!(independent_policy.author, config.independent_git_author);
    assert_eq!(independent_policy.git.branch_pattern, configured_git.branch_pattern);
    assert!(independent_policy.git.auto_commit);
    assert!(independent_policy.git.auto_push);
    assert!(independent_policy.git.auto_open_pr);
    assert!(!independent_policy.git.auto_merge_pr);

    let default = HubClient::new(sandbox_socket.clone()).with_token(Some(default_token));
    let default_policy = default
        .get::<SandboxGitPolicyResponse>("/v1/sandbox/git-policy?project=independent-project")
        .await
        .unwrap();
    assert_eq!(default_policy.team_type, TeamType::Default);
    assert!(!default_policy.author.is_valid());
    assert_eq!(default_policy.git, configured_git);

    // A request arriving on the ordinary host socket has no sandbox origin and cannot read policy.
    let error = HubClient::new(host_socket.clone())
        .get::<SandboxGitPolicyResponse>("/v1/sandbox/git-policy")
        .await
        .unwrap_err();
    assert!(matches!(error, ClientError::Status { status, .. } if status == StatusCode::NOT_FOUND));

    // The still-running sandbox sees a host-side team-type change on its next request.
    hub.config()
        .team
        .set_team_type_in(&data_dir, &independent_project, TeamType::Default)
        .unwrap();
    let changed_type = independent
        .get::<SandboxGitPolicyResponse>("/v1/sandbox/git-policy")
        .await
        .unwrap();
    assert_eq!(changed_type.team_type, TeamType::Default);
    assert_eq!(changed_type.git, configured_git);

    // A direct host settings edit is visible without changing the hub's cached config.
    config.git.branch_pattern = "review/{key}-{title}".into();
    config.git.auto_commit = true;
    config.git.auto_push = true;
    config.git.auto_open_pr = false;
    config.git.auto_merge_pr = true;
    std::fs::write(data_dir.join("config.toml"), toml::to_string(&config).unwrap()).unwrap();
    let changed_config = independent
        .get::<SandboxGitPolicyResponse>("/v1/sandbox/git-policy")
        .await
        .unwrap();
    assert_eq!(changed_config.team_type, TeamType::Default);
    assert_eq!(changed_config.git.branch_pattern, "review/{key}-{title}");
    assert!(changed_config.git.auto_commit);
    assert!(changed_config.git.auto_push);
    assert!(!changed_config.git.auto_open_pr);
    assert!(changed_config.git.auto_merge_pr);

    sandbox_server.abort();
    host_server.abort();
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn sandbox_git_policy_rejects_bad_registry_without_migrating_or_rewriting_it() {
    use crate::routes;
    use axum::http::StatusCode;
    use jgt_core::{ClientError, HubClient};

    let (hub, data_dir) = token_test_hub("sandbox-policy-registry");
    std::fs::write(data_dir.join("config.toml"), toml::to_string(&Config::default()).unwrap()).unwrap();
    let project = data_dir.join("project");
    std::fs::create_dir_all(project.join(".team")).unwrap();
    std::fs::write(project.join(".team/config.toml"), "[team]\ntype = 'independent'\n").unwrap();
    let token = policy_test_token(&hub, &data_dir, &project);
    let socket = jgt_core::paths::sandbox_socket_path(&data_dir);
    let server = serve_hub(routes::sandbox_router(hub), &socket).await;
    let client = HubClient::new(socket).with_token(Some(token));
    let registry = jgt_core::registry::file(&data_dir);

    let error = client.get::<SandboxGitPolicyResponse>("/v1/sandbox/git-policy").await.unwrap_err();
    assert!(matches!(error, ClientError::Status { status, .. } if status == StatusCode::INTERNAL_SERVER_ERROR));
    assert!(!registry.exists());

    jgt_core::registry::set_team_type(&data_dir, &project, TeamType::Default).unwrap();
    let before = std::fs::read(&registry).unwrap();
    let policy = client.get::<SandboxGitPolicyResponse>("/v1/sandbox/git-policy").await.unwrap();
    assert_eq!(policy.team_type, TeamType::Default);
    assert_eq!(policy.git, jgt_core::config::Git::default());
    assert_eq!(std::fs::read(&registry).unwrap(), before);

    jgt_core::registry::set_team_type(&data_dir, &project, TeamType::Independent).unwrap();
    let before = std::fs::read(&registry).unwrap();
    let policy = client.get::<SandboxGitPolicyResponse>("/v1/sandbox/git-policy").await.unwrap();
    assert_eq!(policy.team_type, TeamType::Independent);
    assert!(policy.git.auto_commit && policy.git.auto_push && policy.git.auto_open_pr);
    assert!(!policy.git.auto_merge_pr);
    assert_eq!(std::fs::read(&registry).unwrap(), before);

    for invalid in ["[teams\n", "[other]\nvalue = 1\n", "[teams]\n'/other' = 'unknown'\n"] {
        std::fs::write(&registry, invalid).unwrap();
        let error = client.get::<SandboxGitPolicyResponse>("/v1/sandbox/git-policy").await.unwrap_err();
        assert!(matches!(error, ClientError::Status { status, .. } if status == StatusCode::INTERNAL_SERVER_ERROR));
        assert_eq!(std::fs::read_to_string(&registry).unwrap(), invalid);
    }

    std::fs::remove_file(&registry).unwrap();
    std::fs::create_dir(&registry).unwrap();
    let error = client.get::<SandboxGitPolicyResponse>("/v1/sandbox/git-policy").await.unwrap_err();
    assert!(matches!(error, ClientError::Status { status, .. } if status == StatusCode::INTERNAL_SERVER_ERROR));
    assert!(registry.is_dir());
    std::fs::remove_dir(&registry).unwrap();

    let other = data_dir.join("other");
    assert_eq!(
        jgt_core::registry::set_team_type(&data_dir, &other, TeamType::Independent).unwrap_err().kind(),
        std::io::ErrorKind::InvalidData
    );
    assert!(!registry.exists());
    let error = client.get::<SandboxGitPolicyResponse>("/v1/sandbox/git-policy").await.unwrap_err();
    assert!(matches!(error, ClientError::Status { status, .. } if status == StatusCode::INTERNAL_SERVER_ERROR));

    server.abort();
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn sandbox_git_policy_persists_trusted_first_run_settings_and_rejects_loss() {
    use crate::routes;
    use axum::http::StatusCode;
    use jgt_core::{ClientError, HubClient};

    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let data_dir = std::env::temp_dir().join(format!(
        "jgt-hub-policy-settings-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&data_dir);
    let hub = Hub::with_data_dir(
        Db::open(std::path::Path::new(":memory:")).unwrap(),
        Config::default(),
        data_dir.clone(),
    );
    let project = data_dir.join("project");
    std::fs::create_dir_all(&project).unwrap();
    jgt_core::registry::set_team_type(&data_dir, &project, TeamType::Default).unwrap();
    let token = policy_test_token(&hub, &data_dir, &project);
    let socket = jgt_core::paths::sandbox_socket_path(&data_dir);
    let server = serve_hub(routes::sandbox_router(hub), &socket).await;
    let client = HubClient::new(socket).with_token(Some(token));
    let settings = data_dir.join("config.toml");

    let initial = client.get::<SandboxGitPolicyResponse>("/v1/sandbox/git-policy").await.unwrap();
    assert_eq!(initial.git, jgt_core::config::Git::default());
    assert_eq!(Config::try_load_from(&settings).unwrap().git, jgt_core::config::Git::default());
    assert!(data_dir.join("config.toml.initialized").is_file());

    std::fs::write(&settings, "[git]\nauto_commit = true\nauto_push = false\nauto_open_pr = false\nauto_merge_pr = false\nbranch_pattern = 'host/{key}'\n[team]\nmodel = 'unrelated-placeholder'\n").unwrap();
    let edited = client.get::<SandboxGitPolicyResponse>("/v1/sandbox/git-policy").await.unwrap();
    assert!(edited.git.auto_commit);
    assert_eq!(edited.git.branch_pattern, "host/{key}");
    assert!(!edited.git.auto_push && !edited.git.auto_open_pr && !edited.git.auto_merge_pr);
    let response = client.get::<serde_json::Value>("/v1/sandbox/git-policy").await.unwrap();
    assert!(!response.to_string().contains("unrelated-placeholder"));

    for invalid in ["[git\n", "[git]\nauto_commit = 'true'\n", "[notifications]\nenabled = 'private-placeholder'\n"] {
        std::fs::write(&settings, invalid).unwrap();
        let error = client.get::<SandboxGitPolicyResponse>("/v1/sandbox/git-policy").await.unwrap_err();
        assert!(matches!(error, ClientError::Status { status, .. } if status == StatusCode::INTERNAL_SERVER_ERROR));
        assert!(!error.to_string().contains("private-placeholder"));
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), invalid);
    }

    let unreadable = [0xff, 0xfe];
    std::fs::write(&settings, unreadable).unwrap();
    let error = client.get::<SandboxGitPolicyResponse>("/v1/sandbox/git-policy").await.unwrap_err();
    assert!(matches!(error, ClientError::Status { status, .. } if status == StatusCode::INTERNAL_SERVER_ERROR));
    assert_eq!(std::fs::read(&settings).unwrap(), unreadable);

    std::fs::write(&settings, "[git]\nauto_commit = true\nauto_push = false\nauto_open_pr = false\nauto_merge_pr = false\nbranch_pattern = 'configured/{key}'\n").unwrap();
    let configured = client.get::<SandboxGitPolicyResponse>("/v1/sandbox/git-policy").await.unwrap();
    assert!(configured.git.auto_commit);
    assert_eq!(configured.git.branch_pattern, "configured/{key}");
    std::fs::remove_file(&settings).unwrap();
    let error = client.get::<SandboxGitPolicyResponse>("/v1/sandbox/git-policy").await.unwrap_err();
    assert!(matches!(error, ClientError::Status { status, .. } if status == StatusCode::INTERNAL_SERVER_ERROR));
    std::fs::create_dir(&settings).unwrap();
    let error = client.get::<SandboxGitPolicyResponse>("/v1/sandbox/git-policy").await.unwrap_err();
    assert!(matches!(error, ClientError::Status { status, .. } if status == StatusCode::INTERNAL_SERVER_ERROR));
    assert!(settings.is_dir());
    std::fs::remove_dir(&settings).unwrap();

    server.abort();
    let restarted = Hub::with_data_dir(
        Db::open(std::path::Path::new(":memory:")).unwrap(),
        Config::default(),
        data_dir.clone(),
    );
    assert!(matches!(restarted.git_policy_if_registered(&project), Err(HubError::Internal(_))));
    assert!(!settings.exists());

    let _ = std::fs::remove_dir_all(&data_dir);
}

#[test]
fn sandbox_git_policy_initializes_defaults_concurrently() {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let data_dir = std::env::temp_dir().join(format!(
        "jgt-hub-policy-concurrent-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&data_dir);
    let hub = Hub::with_data_dir(
        Db::open(std::path::Path::new(":memory:")).unwrap(),
        Config::default(),
        data_dir.clone(),
    );
    let project = data_dir.join("project");
    std::fs::create_dir_all(&project).unwrap();
    jgt_core::registry::set_team_type(&data_dir, &project, TeamType::Default).unwrap();

    std::thread::scope(|scope| {
        let workers = (0..8)
            .map(|_| {
                let hub = hub.clone();
                let project = project.clone();
                scope.spawn(move || hub.git_policy_if_registered(&project).unwrap().unwrap().git)
            })
            .collect::<Vec<_>>();
        for worker in workers {
            assert_eq!(worker.join().unwrap(), jgt_core::config::Git::default());
        }
    });

    let settings = data_dir.join("config.toml");
    assert_eq!(Config::try_load_from(&settings).unwrap().git, jgt_core::config::Git::default());
    assert!(data_dir.join("config.toml.initialized").is_file());
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[test]
fn sandbox_git_policy_fails_closed_for_ambiguous_missing_settings() {
    let (initial_hub, data_dir) = token_test_hub("sandbox-policy-ambiguous-missing");
    drop(initial_hub);
    let project = data_dir.join("project");
    std::fs::create_dir_all(&project).unwrap();
    jgt_core::registry::set_team_type(&data_dir, &project, TeamType::Default).unwrap();
    std::fs::write(data_dir.join("jg-team-dev.db"), b"existing installation").unwrap();
    let hub = Hub::with_data_dir_and_cli(Db::open(std::path::Path::new(":memory:")).unwrap(), Config::default(), data_dir.clone(), None);
    let settings = data_dir.join("config.toml");

    let error = hub.git_policy_if_registered(&project).unwrap_err();
    let HubError::Internal(error) = error else { panic!("expected an internal host-settings error") };
    assert!(error.to_string().contains("restore a valid host config.toml"));
    assert!(!settings.exists());
    assert!(data_dir.join("config.toml.initialized").is_file());

    let _ = std::fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn sandbox_git_policy_does_not_default_after_an_initial_invalid_settings_file() {
    use crate::routes;
    use axum::http::StatusCode;
    use jgt_core::{ClientError, HubClient};

    let (hub, data_dir) = token_test_hub("sandbox-policy-first-invalid");
    let project = data_dir.join("project");
    std::fs::create_dir_all(&project).unwrap();
    jgt_core::registry::set_team_type(&data_dir, &project, TeamType::Default).unwrap();
    let token = policy_test_token(&hub, &data_dir, &project);
    let socket = jgt_core::paths::sandbox_socket_path(&data_dir);
    let server = serve_hub(routes::sandbox_router(hub), &socket).await;
    let client = HubClient::new(socket).with_token(Some(token));
    let settings = data_dir.join("config.toml");

    std::os::unix::fs::symlink("missing-settings", &settings).unwrap();
    let error = client.get::<SandboxGitPolicyResponse>("/v1/sandbox/git-policy").await.unwrap_err();
    assert!(matches!(error, ClientError::Status { status, .. } if status == StatusCode::INTERNAL_SERVER_ERROR));
    std::fs::remove_file(&settings).unwrap();
    let error = client.get::<SandboxGitPolicyResponse>("/v1/sandbox/git-policy").await.unwrap_err();
    assert!(matches!(error, ClientError::Status { status, .. } if status == StatusCode::INTERNAL_SERVER_ERROR));

    server.abort();
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[test]
fn sandbox_session_registration_waits_for_host_identity_registration_lock() {
    let (hub, data_dir) = token_test_hub("sandbox-registration-lock");
    let project = data_dir.join("team-project");
    std::fs::create_dir_all(&project).unwrap();
    let project = project.canonicalize().unwrap();
    let token = coordinator_token(&data_dir, &project);
    let lock = jgt_core::repository_identity::RepositoryIdentityStore::new(&data_dir)
        .registration_lock()
        .unwrap();
    let req = register_req(
        "locked-sandbox-session",
        &project,
        Some(jgt_core::COORDINATOR),
        Some(token),
    );
    let hub_for_thread = hub.clone();
    let project_for_thread = project.clone();
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        started_tx.send(()).unwrap();
        done_tx
            .send(hub_for_thread.register_sandbox(&req, &project_for_thread))
            .unwrap();
    });

    started_rx.recv().unwrap();
    assert!(done_rx.recv_timeout(Duration::from_millis(25)).is_err());
    assert!(hub.db.sessions(true).unwrap().is_empty());
    drop(lock);
    let session = done_rx
        .recv_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap();
    assert_eq!(
        session.sandbox_project.as_deref(),
        Some(project.to_string_lossy().as_ref())
    );
    thread.join().unwrap();

    let _ = std::fs::remove_dir_all(&data_dir);
}

#[test]
fn a_sandboxed_reset_plans_the_replacement_in_the_tokens_project() {
    let (hub, data_dir) = token_test_hub("sandbox-reset");
    let project = data_dir.join("team-project");
    let foreign = data_dir.join("default-project");
    std::fs::create_dir_all(project.join(".team/tasks")).unwrap();
    std::fs::create_dir_all(&foreign).unwrap();
    std::fs::write(project.join(".team/tasks/task-1.md"), "the summary").unwrap();
    let project = project.canonicalize().unwrap();

    // Planning must not depend on a real harness installed on the test machine.
    let claude = data_dir.join("claude");
    std::fs::write(&claude, "").unwrap();
    let mut config = hub.config();
    config.commands.claude = Some(claude.to_string_lossy().into_owned());
    *hub.config.write().unwrap() = config;

    let token = coordinator_token(&data_dir, &project);
    // The session reports another (default) project's cwd; only the token decides the project.
    let session = hub
        .register(&register_req(
            "sandbox-coord",
            &foreign,
            Some(jgt_core::COORDINATOR),
            Some(token.clone()),
        ))
        .unwrap();
    let prepared = hub
        .reset_plan(
            &session.id,
            &ResetRequest {
                token: token.clone(),
                summary: Some(".team/tasks/task-1.md".into()),
            },
        )
        .unwrap();

    assert_eq!(prepared.project, project);
    assert_eq!(prepared.plan.cwd.as_deref(), Some(project.as_path()));
    assert_eq!(
        prepared.plan.args.first().map(String::as_str),
        Some("workspace-scheduler"),
        "the host supervises the sandboxed Coordinator"
    );
    assert!(
        !prepared.plan.wait,
        "the replacement is detached from the hub"
    );
    assert!(
        prepared.plan.log.is_some(),
        "the replacement keeps the team's log"
    );
    assert!(!prepared.plan.args.iter().any(|arg| arg == "--sandboxed"));
    let prompt = prepared.plan.args.windows(2).find(|pair| pair[0] == "--prompt").unwrap()[1].as_str();
    assert!(prompt.contains(".team/tasks/task-1.md"), "{prompt}");
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[test]
fn a_sandboxed_reset_rejects_a_missing_or_foreign_token() {
    let (hub, data_dir) = token_test_hub("sandbox-reset-token");
    let project = data_dir.join("project-a");
    let other = data_dir.join("project-b");
    std::fs::create_dir_all(project.join(".team/tasks")).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(project.join(".team/tasks/x.md"), "x").unwrap();
    let project = project.canonicalize().unwrap();
    let other = other.canonicalize().unwrap();
    let token_a = coordinator_token(&data_dir, &project);
    let token_b = coordinator_token(&data_dir, &other);

    let session = hub
        .register(&register_req(
            "sandbox-coord",
            &project,
            Some(jgt_core::COORDINATOR),
            Some(token_b.clone()),
        ))
        .unwrap();
    let unknown = "0".repeat(64);
    for token in ["", "not-a-token", unknown.as_str()] {
        let error = hub
            .reset_plan(
                &session.id,
                &ResetRequest {
                    token: token.into(),
                    summary: None,
                },
            )
            .unwrap_err();
        assert!(
            matches!(error, HubError::Forbidden(_)),
            "{token}: {error:?}"
        );
    }
    // A valid token for another project cannot reset this session.
    let error = hub
        .reset_plan(
            &session.id,
            &ResetRequest {
                token: token_a,
                summary: None,
            },
        )
        .unwrap_err();
    assert!(matches!(error, HubError::Forbidden(_)), "{error:?}");
    // A summary outside the token's project is refused before anything starts.
    let error = hub
        .reset_plan(
            &session.id,
            &ResetRequest {
                token: token_b.clone(),
                summary: Some("/etc/passwd".into()),
            },
        )
        .unwrap_err();
    assert!(matches!(error, HubError::BadRequest(_)), "{error:?}");
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[test]
fn a_sandboxed_worker_start_plans_the_host_run_in_the_tokens_project() {
    let (hub, data_dir) = token_test_hub_with_cli(
        "sandbox-worker",
        Some(std::path::PathBuf::from("/fake/jg-team-dev")),
    );
    let project = data_dir.join("team-project");
    let foreign = data_dir.join("default-project");
    std::fs::create_dir_all(project.join(".team/briefs")).unwrap();
    std::fs::create_dir_all(project.join(".team/runs/r1")).unwrap();
    std::fs::create_dir_all(&foreign).unwrap();
    std::fs::write(project.join(".team/briefs/fix.md"), "fix it").unwrap();
    let project = project.canonicalize().unwrap();
    let token = coordinator_token(&data_dir, &project);
    // The Coordinator reports another project's cwd; only the token decides the project.
    let parent = hub
        .register(&register_req(
            "sandbox-coord",
            &foreign,
            Some(jgt_core::COORDINATOR),
            Some(token.clone()),
        ))
        .unwrap();
    let task = hub.create_task(&CreateTaskRequest {
        actor: ActorRequest::User,
        workspace: project.to_string_lossy().into_owned(),
        title: "fix navbar".into(),
        description: String::new(),
        priority: None,
        status: None,
        parent_id: None,
        depends_on: Vec::new(),
    }).unwrap();
    let req = WorkerStartRequest {
        token: token.clone(),
        parent: parent.id.clone(),
        session_id: "worker-1".into(),
        resume_worker: None,
        skill: "coder".into(),
        task: "fix navbar".into(),
        brief_file: ".team/briefs/fix.md".into(),
        cwd: ".".into(),
        run_dir: ".team/runs/r1".into(),
        worktree: Some("jgt-12".into()),
        review_round: None,
        task_id: Some(task.id.clone()),
        model: Some("opus".into()),
        effort: Some("high".into()),
    };

    let prepared = hub.worker_start_plan(&req).unwrap();
    assert_eq!(prepared.project, project);
    assert_eq!(prepared.run, "r1");
    assert_eq!(
        prepared.plan.program,
        std::path::PathBuf::from("/fake/jg-team-dev")
    );
    assert_eq!(prepared.plan.cwd.as_deref(), Some(project.as_path()));
    let brief = project.join(".team/briefs/fix.md");
    let args = prepared.plan.args.join(" ");
    assert!(
        args.starts_with("worker-run --skill coder --task fix navbar"),
        "{args}"
    );
    // `worker-run` reads the hub's private copy; the sandboxed worker is shown the project's file.
    let copy = data_dir.join("briefs/worker-1.md");
    assert!(
        args.contains(&format!("--brief-file {}", copy.display())),
        "{args}"
    );
    assert!(
        args.contains(&format!("--project-brief {}", brief.display())),
        "{args}"
    );
    assert_eq!(prepared.brief, "fix it");
    assert_eq!(prepared.brief_copy, copy);
    assert!(!copy.exists(), "planning writes nothing");
    assert!(args.contains(&format!("--parent {}", parent.id)), "{args}");
    assert!(
        args.contains(&format!("--cwd {}", project.display())),
        "{args}"
    );
    assert!(
        args.contains(&format!(
            "--run-dir {}",
            project.join(".team/runs/r1").display()
        )),
        "{args}"
    );
    assert!(args.contains(&format!("--task-id {}", task.id)), "{args}");
    assert!(
        args.contains("--model opus") && args.contains("--effort high"),
        "{args}"
    );
    assert!(
        !args.contains(&token),
        "the launch token never reaches the host command line"
    );
    let env = |name: &str| {
        prepared
            .plan
            .env
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    assert_eq!(
        env(jgt_core::workspace::FORCED_PROJECT_ENV),
        Some(project.to_string_lossy().as_ref())
    );
    assert_eq!(
        env("JGT_DATA_DIR"),
        Some(data_dir.to_string_lossy().as_ref())
    );
    assert!(
        prepared
            .plan
            .env_remove
            .iter()
            .any(|name| name == jgt_core::sandbox_token::ENV)
    );

    // A folder, brief or run folder outside the token's project is refused before anything starts.
    let outside = WorkerStartRequest {
        cwd: foreign.to_string_lossy().into_owned(),
        ..req.clone()
    };
    assert!(matches!(
        hub.worker_start_plan(&outside).unwrap_err(),
        HubError::BadRequest(_)
    ));
    let outside = WorkerStartRequest {
        brief_file: "/etc/passwd".into(),
        ..req.clone()
    };
    assert!(matches!(
        hub.worker_start_plan(&outside).unwrap_err(),
        HubError::BadRequest(_)
    ));
    let outside = WorkerStartRequest {
        run_dir: foreign.to_string_lossy().into_owned(),
        ..req.clone()
    };
    assert!(matches!(
        hub.worker_start_plan(&outside).unwrap_err(),
        HubError::BadRequest(_)
    ));
    let outside = WorkerStartRequest {
        session_id: "../escape".into(),
        ..req
    };
    assert!(matches!(
        hub.worker_start_plan(&outside).unwrap_err(),
        HubError::BadRequest(_)
    ));
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[test]
fn a_sandboxed_worker_start_rejects_a_missing_or_foreign_token() {
    let (hub, data_dir) = token_test_hub("sandbox-worker-token");
    let project = data_dir.join("project-a");
    let other = data_dir.join("project-b");
    std::fs::create_dir_all(project.join(".team/briefs")).unwrap();
    std::fs::create_dir_all(project.join(".team/runs/r1")).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(project.join(".team/briefs/fix.md"), "fix it").unwrap();
    let project = project.canonicalize().unwrap();
    let other = other.canonicalize().unwrap();
    let token_a = coordinator_token(&data_dir, &project);
    let token_b = coordinator_token(&data_dir, &other);
    let parent = hub
        .register(&register_req(
            "sandbox-coord",
            &project,
            Some(jgt_core::COORDINATOR),
            Some(token_b.clone()),
        ))
        .unwrap();
    let req = WorkerStartRequest {
        token: token_b,
        parent: parent.id.clone(),
        session_id: "worker-1".into(),
        resume_worker: None,
        skill: "reviewer".into(),
        task: "review".into(),
        brief_file: ".team/briefs/fix.md".into(),
        cwd: ".".into(),
        run_dir: ".team/runs/r1".into(),
        worktree: None,
        review_round: None,
        task_id: None,
        model: None,
        effort: None,
    };

    let zero = "0".repeat(64);
    for token in ["", "not-a-token", zero.as_str()] {
        let error = hub
            .worker_start_plan(&WorkerStartRequest {
                token: token.into(),
                ..req.clone()
            })
            .unwrap_err();
        assert!(
            matches!(error, HubError::Forbidden(_)),
            "{token}: {error:?}"
        );
    }
    // A valid token for another project cannot start a worker for this Coordinator.
    let error = hub
        .worker_start_plan(&WorkerStartRequest {
            token: token_a,
            ..req.clone()
        })
        .unwrap_err();
    assert!(matches!(error, HubError::Forbidden(_)), "{error:?}");
    // A worker cannot be the parent: only a Coordinator starts workers.
    let worker = hub
        .register(&register_req(
            "sandbox-worker",
            &project,
            Some("coder"),
            Some(jgt_core::sandbox_token::issue_launch(&data_dir, &project, Some("coder"), None, Some("sandbox-worker"), false).unwrap().0),
        ))
        .unwrap();
    let error = hub
        .worker_start_plan(&WorkerStartRequest {
            parent: worker.id,
            ..req
        })
        .unwrap_err();
    assert!(matches!(error, HubError::Forbidden(_)), "{error:?}");
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[test]
fn a_sandboxed_worker_start_enforces_the_limits_on_the_host() {
    let (hub, data_dir) = token_test_hub("sandbox-worker-limits");
    let project = data_dir.join("project");
    std::fs::create_dir_all(project.join(".team/briefs")).unwrap();
    std::fs::create_dir_all(project.join(".team/runs/r1")).unwrap();
    std::fs::write(project.join(".team/briefs/fix.md"), "fix it").unwrap();
    let project = project.canonicalize().unwrap();
    let token = coordinator_token(&data_dir, &project);
    let parent = hub
        .register(&register_req(
            "sandbox-coord",
            &project,
            Some(jgt_core::COORDINATOR),
            Some(token.clone()),
        ))
        .unwrap();
    let request = |skill: &str| WorkerStartRequest {
        token: token.clone(),
        parent: parent.id.clone(),
        session_id: "worker-1".into(),
        resume_worker: None,
        skill: skill.into(),
        task: "work".into(),
        brief_file: ".team/briefs/fix.md".into(),
        cwd: ".".into(),
        run_dir: ".team/runs/r1".into(),
        worktree: None,
        review_round: None,
        task_id: None,
        model: None,
        effort: None,
    };
    let worker = |id: &str, role: &str| {
        let mut req = register_req(id, &project, Some(role), None);
        req.parent = Some(parent.id.clone());
        hub.register(&req).unwrap()
    };

    // One coder at a time, as on the host.
    worker("w1", "coder");
    let error = hub.worker_start_plan(&request("coder")).unwrap_err();
    assert!(
        matches!(error, HubError::Conflict(ref why) if why.contains("only one coder")),
        "{error:?}"
    );

    // At most three workers at a time, any roles.
    worker("w2", "git-coder");
    worker("w3", "git-coder");
    let error = hub.worker_start_plan(&request("reviewer")).unwrap_err();
    assert!(
        matches!(error, HubError::Conflict(ref why) if why.contains("at most 3 workers")),
        "{error:?}"
    );
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[test]
fn a_sandboxed_worker_start_runs_the_host_worker_in_the_tokens_project() {
    use std::os::unix::fs::PermissionsExt;

    let data_dir =
        std::env::temp_dir().join(format!("jgt-hub-sandbox-worker-run-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data_dir);
    std::fs::create_dir_all(&data_dir).unwrap();
    let project = data_dir.join("project");
    std::fs::create_dir_all(project.join(".team/briefs")).unwrap();
    std::fs::create_dir_all(project.join(".team/runs/r1")).unwrap();
    std::fs::write(project.join(".team/briefs/fix.md"), "fix it").unwrap();
    let project = project.canonicalize().unwrap();
    let marker = data_dir.join("seen.txt");
    let cli = data_dir.join("jg-team-dev");
    std::fs::write(
        &cli,
        format!(
            "#!/bin/sh\n{{ pwd; printf '%s\\n' \"$@\"; if [ -n \"${{JGT_SANDBOX_TOKEN+x}}\" ]; then echo token=present; else echo token=unset; fi; \
             printf 'project=%s\\n' \"${{JGT_SANDBOX_PROJECT-unset}}\"; printf 'data=%s\\n' \"${{JGT_DATA_DIR-unset}}\"; \
             }} > '{0}.tmp' && mv '{0}.tmp' '{0}'\n",
            marker.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
    let hub = Hub::with_data_dir_and_cli(
        Db::open(std::path::Path::new(":memory:")).unwrap(),
        Config::default(),
        data_dir.clone(),
        Some(cli),
    );
    let token = coordinator_token(&data_dir, &project);
    let parent = hub
        .register(&register_req(
            "sandbox-coord",
            &project,
            Some(jgt_core::COORDINATOR),
            Some(token.clone()),
        ))
        .unwrap();
    let req = WorkerStartRequest {
        token,
        parent: parent.id.clone(),
        session_id: "abc-123".into(),
        resume_worker: None,
        skill: "coder".into(),
        task: "review".into(),
        brief_file: ".team/briefs/fix.md".into(),
        cwd: ".".into(),
        run_dir: ".team/runs/r1".into(),
        worktree: None,
        review_round: None,
        task_id: None,
        model: None,
        effort: None,
    };

    let answer = hub.start_worker(&req).unwrap();
    assert_eq!(answer.project, project.to_string_lossy());
    assert_eq!(
        answer.started,
        jgt_core::team::worker_started_line("coder", "abc-123", "review", "r1")
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !marker.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let seen = std::fs::read_to_string(&marker).expect("the host worker-run started");
    let project_text = project.to_string_lossy().into_owned();
    let mut lines = seen.lines();
    assert_eq!(
        lines.next(),
        Some(project_text.as_str()),
        "worker-run starts in the worktree"
    );
    let args: Vec<&str> = lines.collect();
    assert!(
        args.windows(2).any(|w| w == ["worker-run", "--skill"]),
        "{seen}"
    );
    assert!(
        args.windows(2).any(|w| w == ["--skill", "coder"]),
        "{seen}"
    );
    let copy = data_dir.join("briefs/abc-123.md");
    assert!(
        args.windows(2)
            .any(|w| w == ["--brief-file", copy.to_string_lossy().as_ref()]),
        "{seen}"
    );
    assert!(
        args.windows(2)
            .any(|w| w[0] == "--project-brief" && w[1].ends_with(".team/briefs/fix.md")),
        "{seen}"
    );
    assert_eq!(
        std::fs::read_to_string(&copy).unwrap(),
        "fix it",
        "the hub hands over the brief it read"
    );
    let mode = std::fs::metadata(&copy).unwrap().permissions();
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777,
        0o600,
        "the copy is host-private"
    );
    assert!(
        args.windows(2)
            .any(|w| w == ["--parent", parent.id.as_str()]),
        "{seen}"
    );
    assert!(
        args.windows(2)
            .any(|w| w == ["--run-dir", ".team/runs/r1"] || w[1].ends_with(".team/runs/r1")),
        "{seen}"
    );
    assert!(
        seen.contains("token=unset"),
        "the sandbox token is not passed to the host worker: {seen}"
    );
    assert!(
        seen.contains(&format!("project={}", project.display())),
        "the hub tells the worker to stay wrapped in the token's project: {seen}"
    );
    assert!(
        seen.contains(&format!("data={}", data_dir.display())),
        "the host worker uses the host data directory: {seen}"
    );
    std::thread::sleep(Duration::from_millis(50));
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[test]
fn a_sandboxed_brief_swapped_for_a_symlink_after_the_check_is_refused() {
    use std::os::unix::fs::symlink;

    let (hub, data_dir) = token_test_hub("sandbox-worker-brief-swap");
    let project = data_dir.join("project");
    let host = data_dir.join("host");
    std::fs::create_dir_all(project.join(".team/briefs")).unwrap();
    std::fs::create_dir_all(project.join(".team/runs/r1")).unwrap();
    std::fs::create_dir_all(&host).unwrap();
    std::fs::write(project.join(".team/briefs/fix.md"), "fix it").unwrap();
    std::fs::write(host.join("id_ed25519"), "host secret").unwrap();
    let project = project.canonicalize().unwrap();
    let token = coordinator_token(&data_dir, &project);
    let parent = hub
        .register(&register_req(
            "sandbox-coord",
            &project,
            Some(jgt_core::COORDINATOR),
            Some(token.clone()),
        ))
        .unwrap();
    let req = WorkerStartRequest {
        token,
        parent: parent.id.clone(),
        session_id: "worker-1".into(),
        resume_worker: None,
        skill: "reviewer".into(),
        task: "review".into(),
        brief_file: ".team/briefs/fix.md".into(),
        cwd: ".".into(),
        run_dir: ".team/runs/r1".into(),
        worktree: None,
        review_round: None,
        task_id: None,
        model: None,
        effort: None,
    };
    let brief = project.join(".team/briefs/fix.md");
    assert_eq!(
        crate::state::read_sandbox_brief(&project, &brief).unwrap(),
        "fix it"
    );

    // The path was checked; now the sandbox swaps the brief for a link to a host file.
    std::fs::remove_file(&brief).unwrap();
    symlink(host.join("id_ed25519"), &brief).unwrap();
    let error = crate::state::read_sandbox_brief(&project, &brief).unwrap_err();
    assert!(matches!(error, HubError::BadRequest(_)), "{error:?}");
    // Or swaps a folder on the way for a link to a host folder.
    std::fs::remove_file(&brief).unwrap();
    std::fs::remove_dir(project.join(".team/briefs")).unwrap();
    symlink(&host, project.join(".team/briefs")).unwrap();
    std::fs::write(host.join("fix.md"), "host file").unwrap();
    let error = crate::state::read_sandbox_brief(&project, &brief).unwrap_err();
    assert!(matches!(error, HubError::BadRequest(_)), "{error:?}");
    let error = hub.worker_start_plan(&req).unwrap_err();
    assert!(matches!(error, HubError::BadRequest(_)), "{error:?}");

    // A brief over the size cap is refused too.
    std::fs::remove_file(project.join(".team/briefs")).unwrap();
    std::fs::create_dir_all(project.join(".team/briefs")).unwrap();
    std::fs::write(&brief, "x".repeat(1024 * 1024 + 1)).unwrap();
    let error = hub.worker_start_plan(&req).unwrap_err();
    assert!(
        matches!(error, HubError::BadRequest(ref why) if why.contains("too large")),
        "{error:?}"
    );
    assert!(
        !data_dir.join("briefs").exists(),
        "nothing was handed to worker-run"
    );
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[test]
fn sessions_by_prefix_matches_alphanumeric_prefix_only() {
    let hub = hub();
    let s = register(&hub, Harness::ClaudeCode, "s1", None);
    // Exact match
    let matches = hub.db.sessions_by_prefix(&s.id).unwrap();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].id, s.id);

    // 10-char prefix match
    let matches = hub.db.sessions_by_prefix(&s.id[..10]).unwrap();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].id, s.id);

    // Non-alphanumeric rejected (returns empty)
    assert!(hub.db.sessions_by_prefix("").unwrap().is_empty());
    assert!(hub.db.sessions_by_prefix("%").unwrap().is_empty());
    assert!(hub.db.sessions_by_prefix("_").unwrap().is_empty());
    assert!(
        hub.db
            .sessions_by_prefix(&format!("{}%", &s.id[..5]))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn messages_queue_until_taken_and_are_taken_once() {
    let hub = hub();
    let s = register(&hub, Harness::ClaudeCode, "s1", None);
    hub.send_from_user(&s.id, "first").unwrap();
    hub.send_from_user(&s.id, "second").unwrap();
    assert_eq!(hub.session(&s.id).unwrap().queued, 2);

    let taken = hub.take(&s.id).unwrap();
    assert_eq!(
        taken.iter().map(|m| m.body.as_str()).collect::<Vec<_>>(),
        ["first", "second"]
    );
    assert!(taken.iter().all(|m| m.delivery == Delivery::Delivered));
    assert!(hub.take(&s.id).unwrap().is_empty());
    let s = hub.session(&s.id).unwrap();
    assert_eq!(s.queued, 0);
    assert!(s.awaiting_reply);
}

#[test]
fn messages_to_a_disconnected_session_are_kept() {
    let hub = hub();
    let s = register(&hub, Harness::ClaudeCode, "s1", None);
    hub.end(
        &s.id,
        &EndRequest {
            reason: "exit".into(),
            gone: false,
        },
    )
    .unwrap();
    assert_eq!(
        hub.session(&s.id).unwrap().status,
        SessionStatus::Disconnected
    );
    hub.send_from_user(&s.id, "while away").unwrap();
    // The agent comes back (resume) and receives it.
    let back = register(&hub, Harness::ClaudeCode, "s1", None);
    assert_eq!(back.id, s.id);
    assert_eq!(back.status, SessionStatus::Idle);
    assert_eq!(hub.take(&s.id).unwrap()[0].body, "while away");
}

#[test]
fn ended_sessions_are_read_only_and_fail_queued_messages() {
    let hub = hub();
    let s = register(&hub, Harness::ClaudeCode, "s1", None);
    let queued = hub.send_from_user(&s.id, "never delivered").unwrap();
    hub.end(
        &s.id,
        &EndRequest {
            reason: "context deleted".into(),
            gone: true,
        },
    )
    .unwrap();

    let s = hub.session(&s.id).unwrap();
    assert_eq!(s.status, SessionStatus::Ended);
    assert_eq!(
        hub.db.message(queued.id).unwrap().unwrap().delivery,
        Delivery::Undeliverable
    );
    assert!(matches!(
        hub.send_from_user(&s.id, "hello?"),
        Err(HubError::Gone(_))
    ));
    assert!(matches!(
        hub.prepare_reconnect(
            &s.id,
            &ReconnectRequest {
                mode: ReconnectMode::Background
            }
        ),
        Err(HubError::Gone(_))
    ));
}

#[test]
fn mirrored_idle_reply_keeps_initial_turn_with_pending_question() {
    let hub = hub();
    let s = register(&hub, Harness::ClaudeCode, "s1", None);
    let question = hub.ask(&s.id, &QuestionRequest {
        kind: MessageKind::Permission,
        prompt: "Allow?".into(),
        options: vec!["Yes".into(), "No".into()],
        meta: serde_json::Value::Null,
        timeout_secs: Some(60),
    }).unwrap();
    hub.claim_coordinator(&s.id).unwrap();
    hub.patch(&s.id, &PatchSessionRequest { mirror: Some(true), ..Default::default() }, true).unwrap();
    let conversation = format!("desktop:{}", s.id);
    let turn = hub.db.conversation_turns(&conversation).unwrap().into_iter().find(|t| t.status == "running").unwrap();
    let queued = hub.send_from_user(&s.id, "queued input").unwrap();

    hub.set_state(&s.id, &StateRequest { status: SessionStatus::Idle, last_reply: Some("intermediate reply".into()) }).unwrap();
    assert_eq!(hub.db.conversation_turn(&conversation, turn.id).unwrap().unwrap().status, "running");
    assert_eq!(hub.db.turn_for_legacy_message(&conversation, queued.id).unwrap().unwrap().status, "queued");
    assert!(hub.messages(&s.id, None, 100).unwrap().iter().any(|m| m.kind == MessageKind::Reply && m.body == "intermediate reply"));

    hub.answer(&question.id, "Yes").unwrap();
    hub.set_state(&s.id, &StateRequest { status: SessionStatus::Idle, last_reply: Some("final reply".into()) }).unwrap();
    assert_eq!(hub.db.conversation_turn(&conversation, turn.id).unwrap().unwrap().status, "completed");
}

#[test]
fn coordinator_initial_turn_completes_without_mirrored_reply() {
    let hub = hub();
    let session = register(&hub, Harness::ClaudeCode, "initial-turn", None);
    hub.claim_coordinator(&session.id).unwrap();
    hub.set_state(&session.id, &StateRequest { status: SessionStatus::Active, last_reply: None }).unwrap();
    let conversation = hub.db.open_conversation("/tmp/project", &session.id, "desktop").unwrap();
    let initial = hub.db.conversation_turns(&conversation.id).unwrap()[0].clone();
    let queued = hub.send_from_user(&session.id, "next").unwrap();
    let next = hub.db.turn_for_legacy_message(&conversation.id, queued.id).unwrap().unwrap();
    assert_eq!(initial.status, "running");
    assert!(!hub.db.claim_turn(&conversation.id, next.id).unwrap());
    hub.set_state(&session.id, &StateRequest { status: SessionStatus::Idle, last_reply: Some("finished".into()) }).unwrap();
    hub.set_state(&session.id, &StateRequest { status: SessionStatus::Active, last_reply: None }).unwrap();
    assert_eq!(hub.db.conversation_turn(&conversation.id, initial.id).unwrap().unwrap().status, "completed");
    assert!(!hub.db.claim_turn(&conversation.id, next.id).unwrap());
    hub.set_state(&session.id, &StateRequest { status: SessionStatus::Idle, last_reply: None }).unwrap();
    assert!(hub.db.claim_turn(&conversation.id, next.id).unwrap());
}

#[test]
fn coordinator_initial_turn_completes_without_final_reply() {
    let hub = hub();
    let session = register(&hub, Harness::ClaudeCode, "initial-no-reply", None);
    hub.claim_coordinator(&session.id).unwrap();
    hub.set_state(&session.id, &StateRequest { status: SessionStatus::Active, last_reply: None }).unwrap();
    let conversation = hub.db.open_conversation("/tmp/project", &session.id, "desktop").unwrap();
    let initial = hub.db.conversation_turns(&conversation.id).unwrap()[0].clone();
    let queued = hub.send_from_user(&session.id, "next").unwrap();
    let next = hub.db.turn_for_legacy_message(&conversation.id, queued.id).unwrap().unwrap();
    assert!(!hub.db.claim_turn(&conversation.id, next.id).unwrap());
    hub.set_state(&session.id, &StateRequest { status: SessionStatus::Idle, last_reply: None }).unwrap();
    assert_eq!(hub.db.conversation_turn(&conversation.id, initial.id).unwrap().unwrap().status, "completed");
    assert!(hub.db.claim_turn(&conversation.id, next.id).unwrap());
    hub.set_state(&session.id, &StateRequest { status: SessionStatus::Active, last_reply: None }).unwrap();
    let message = hub.agent_message(&session.id, &AgentMessageRequest { kind: MessageKind::Text, body: "next turn".into(), meta: serde_json::Value::Null }).unwrap();
    let history = hub.db.desktop_messages(&session.id, &conversation.id, None, 100).unwrap();
    assert_eq!(history.iter().find(|m| m.message.id == message.id).unwrap().turn_id, Some(next.id));
}

#[test]
fn coordinator_idle_without_reply_preserves_pending_question() {
    let hub = hub();
    let session = register(&hub, Harness::ClaudeCode, "initial-question", None);
    hub.claim_coordinator(&session.id).unwrap();
    hub.set_state(&session.id, &StateRequest { status: SessionStatus::Active, last_reply: None }).unwrap();
    let conversation = hub.db.open_conversation("/tmp/project", &session.id, "desktop").unwrap();
    let initial = hub.db.conversation_turns(&conversation.id).unwrap()[0].clone();
    let queued = hub.send_from_user(&session.id, "next").unwrap();
    let next = hub.db.turn_for_legacy_message(&conversation.id, queued.id).unwrap().unwrap();
    let question = hub.ask(&session.id, &QuestionRequest { kind: MessageKind::Question, prompt: "Continue?".into(), options: vec![], meta: serde_json::Value::Null, timeout_secs: Some(60) }).unwrap();
    hub.set_state(&session.id, &StateRequest { status: SessionStatus::Idle, last_reply: None }).unwrap();
    assert_eq!(hub.db.conversation_turn(&conversation.id, initial.id).unwrap().unwrap().status, "running");
    assert!(!hub.db.claim_turn(&conversation.id, next.id).unwrap());
    hub.answer(&question.id, "yes").unwrap();
    hub.set_state(&session.id, &StateRequest { status: SessionStatus::Active, last_reply: None }).unwrap();
    hub.set_state(&session.id, &StateRequest { status: SessionStatus::Idle, last_reply: None }).unwrap();
    assert_eq!(hub.db.conversation_turn(&conversation.id, initial.id).unwrap().unwrap().status, "completed");
    assert!(hub.db.claim_turn(&conversation.id, next.id).unwrap());
}

#[test]
fn final_reply_is_mirrored_only_for_turns_started_from_the_app() {
    let hub = hub();
    let s = register(&hub, Harness::ClaudeCode, "s1", None);
    let idle = |reply: &str| StateRequest {
        status: SessionStatus::Idle,
        last_reply: Some(reply.into()),
    };
    let replies = |hub: &Hub| {
        hub.messages(&s.id, None, 100)
            .unwrap()
            .into_iter()
            .filter(|m| m.kind == MessageKind::Reply)
            .count()
    };

    // A turn the user started in the terminal: not mirrored.
    hub.set_state(&s.id, &idle("terminal answer")).unwrap();
    assert_eq!(replies(&hub), 0);

    // A turn started by a jg-team-dev message: mirrored once.
    hub.send_from_user(&s.id, "question from the app").unwrap();
    hub.take(&s.id).unwrap();
    hub.set_state(&s.id, &idle("app answer")).unwrap();
    assert_eq!(replies(&hub), 1);
    hub.set_state(&s.id, &idle("next terminal answer")).unwrap();
    assert_eq!(replies(&hub), 1);

    // The agent already answered through chat_send: no duplicate.
    hub.send_from_user(&s.id, "another").unwrap();
    hub.take(&s.id).unwrap();
    say(&hub, &s.id, MessageKind::Text, "answered with chat_send");
    hub.set_state(&s.id, &idle("answered with chat_send")).unwrap();
    assert_eq!(replies(&hub), 1);

    // A progress message does not replace the final answer.
    hub.send_from_user(&s.id, "please investigate").unwrap();
    hub.take(&s.id).unwrap();
    say(&hub, &s.id, MessageKind::Text, "I will check that");
    hub.set_state(&s.id, &idle("Here is what I found")).unwrap();
    assert_eq!(replies(&hub), 2);

    // "All replies" mirrors everything.
    hub.patch(
        &s.id,
        &PatchSessionRequest {
            mirror: Some(true),
            ..Default::default()
        },
        true,
    )
    .unwrap();
    hub.set_state(&s.id, &idle("mirrored anyway")).unwrap();
    assert_eq!(replies(&hub), 3);
}

#[tokio::test]
async fn wait_returns_as_soon_as_the_user_writes() {
    let hub = hub();
    let s = register(&hub, Harness::ClaudeCode, "s1", None);
    let waiter = {
        let hub = hub.clone();
        let id = s.id.clone();
        tokio::spawn(async move { hub.wait_messages(&id, Duration::from_secs(10)).await })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(hub.session(&s.id).unwrap().status, SessionStatus::Listening);
    hub.send_from_user(&s.id, "ping").unwrap();
    let got = tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(got[0].body, "ping");
    assert_eq!(hub.session(&s.id).unwrap().status, SessionStatus::Active);
}

#[tokio::test]
async fn wait_times_out_back_to_idle() {
    let hub = hub();
    let s = register(&hub, Harness::ClaudeCode, "s1", None);
    let got = hub
        .wait_messages(&s.id, Duration::from_millis(200))
        .await
        .unwrap();
    assert!(got.is_empty());
    assert_eq!(hub.session(&s.id).unwrap().status, SessionStatus::Idle);
}

#[tokio::test]
async fn message_taken_by_an_abandoned_chat_wait_reaches_the_next_take() {
    // JGT-52: the harness moved chat_wait to the background, so the agent never saw its result.
    let hub = hub();
    let s = register(&hub, Harness::ClaudeCode, "s1", None);
    let waiter = {
        let hub = hub.clone();
        let id = s.id.clone();
        tokio::spawn(async move {
            hub.wait_messages_unacked(&id, Duration::from_secs(10))
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    hub.send_from_user(&s.id, "build the pkg please").unwrap();
    let got = tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(got[0].body, "build the pkg please");
    // No ack came: the Stop hook / chat_inbox still gets it, once.
    let taken = hub.take(&s.id).unwrap();
    assert_eq!(taken.len(), 1);
    assert_eq!(taken[0].body, "build the pkg please");
    assert!(hub.take(&s.id).unwrap().is_empty());
}

#[tokio::test]
async fn acked_chat_wait_gets_the_message_exactly_once() {
    let hub = hub();
    let s = register(&hub, Harness::ClaudeCode, "s1", None);
    let waiter = {
        let hub = hub.clone();
        let id = s.id.clone();
        tokio::spawn(async move {
            hub.wait_messages_unacked(&id, Duration::from_secs(10))
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    hub.send_from_user(&s.id, "ping").unwrap();
    let got = tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].body, "ping");
    hub.ack(&s.id).unwrap();
    assert!(hub.take(&s.id).unwrap().is_empty());
    // A plain wait (the Stop hook) still confirms on hand-out.
    hub.send_from_user(&s.id, "pong").unwrap();
    assert_eq!(
        hub.wait_messages(&s.id, Duration::from_secs(1))
            .await
            .unwrap()[0]
            .body,
        "pong"
    );
    assert!(hub.take(&s.id).unwrap().is_empty());
}

#[tokio::test]
async fn questions_are_answered_once() {
    let hub = hub();
    let s = register(&hub, Harness::ClaudeCode, "s1", None);
    let q = hub
        .ask(
            &s.id,
            &QuestionRequest {
            kind: MessageKind::Permission,
            prompt: "Allow Bash?".into(),
            options: vec!["Allow".into(), "Deny".into()],
            meta: serde_json::Value::Null,
            timeout_secs: Some(60),
            },
        )
        .unwrap();
    let waiter = {
        let hub = hub.clone();
        let id = q.id.clone();
        tokio::spawn(async move { hub.wait_answer(&id, Duration::from_secs(10)).await })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    hub.answer(&q.id, "Allow").unwrap();
    let answered = waiter.await.unwrap().unwrap();
    assert_eq!(answered.status, QuestionStatus::Answered);
    assert_eq!(answered.answer.as_deref(), Some("Allow"));
    assert!(matches!(
        hub.answer(&q.id, "Deny"),
        Err(HubError::Conflict(_))
    ));
}

#[test]
fn disconnecting_expires_pending_questions() {
    let hub = hub();
    let s = register(&hub, Harness::ClaudeCode, "s1", None);
    let q = hub
        .ask(
            &s.id,
            &QuestionRequest {
            kind: MessageKind::Question,
            prompt: "Deploy?".into(),
            options: vec![],
            meta: serde_json::Value::Null,
            timeout_secs: None,
            },
        )
        .unwrap();
    hub.end(
        &s.id,
        &EndRequest {
            reason: "exit".into(),
            gone: false,
        },
    )
        .unwrap();
    assert_eq!(
        hub.db.question(&q.id).unwrap().unwrap().status,
        QuestionStatus::Expired
    );
}

#[test]
fn reconnect_needs_a_disconnected_session_and_keeps_messages_queued() {
    let hub = hub();
    let s = register(&hub, Harness::ClaudeCode, "s1", None);
    let req = ReconnectRequest {
        mode: ReconnectMode::Background,
    };
    assert!(matches!(
        hub.prepare_reconnect(&s.id, &req),
        Err(HubError::Conflict(_))
    ));

    hub.end(
        &s.id,
        &EndRequest {
            reason: "exit".into(),
            gone: false,
        },
    )
    .unwrap();
    let ticket = hub.prepare_reconnect(&s.id, &req).unwrap();
    assert!(ticket.prompt.is_none(), "nothing waiting, no prompt");
    assert!(ticket.session.listen, "background sessions keep listening");

    hub.send_from_user(&s.id, "hi").unwrap();
    assert!(matches!(hub.prepare_reconnect(&s.id, &req), Err(HubError::Conflict(_))));
    assert_eq!(register(&hub, Harness::ClaudeCode, "s1", None).id, s.id);
    hub.end(&s.id, &EndRequest { reason: "exit".into(), gone: false }).unwrap();
    let ticket = hub.prepare_reconnect(&s.id, &req).unwrap();
    assert!(ticket.prompt.unwrap().contains("1 message"));
    // Delivery happens only when the restarted agent takes them.
    assert_eq!(hub.session(&s.id).unwrap().queued, 1);

    let custom = register(&hub, Harness::Custom, "script", None);
    hub.end(
        &custom.id,
        &EndRequest {
            reason: "exit".into(),
            gone: false,
        },
    )
    .unwrap();
    assert!(matches!(
        hub.prepare_reconnect(&custom.id, &req),
        Err(HubError::BadRequest(_))
    ));
}

#[tokio::test]
async fn pending_lists_idle_sessions_of_a_process() {
    let hub = hub();
    let pid = std::process::id() as i64;
    let a = register(&hub, Harness::Opencode, "a", Some(pid));
    let b = register(&hub, Harness::Opencode, "b", Some(pid));
    hub.set_state(
        &b.id,
        &StateRequest {
            status: SessionStatus::Active,
            last_reply: None,
        },
    )
    .unwrap();
    hub.send_from_user(&a.id, "for a").unwrap();
    hub.send_from_user(&b.id, "for busy b").unwrap();
    let pending = hub
        .pending_for_pid(pid, Duration::from_millis(100))
        .await
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].external_id, "a");
}

#[test]
fn unread_counts_agent_messages_until_read() {
    let hub = hub();
    let s = register(&hub, Harness::ClaudeCode, "s1", None);
    say(&hub, &s.id, MessageKind::Text, "one");
    say(&hub, &s.id, MessageKind::Notify, "two");
    assert_eq!(hub.session(&s.id).unwrap().unread, 2);
    hub.mark_read(&s.id).unwrap();
    assert_eq!(hub.session(&s.id).unwrap().unread, 0);
    let last = hub.messages(&s.id, None, 10).unwrap().pop().unwrap();
    assert_eq!(last.direction, Direction::FromAgent);
    assert!(last.read_at.is_some());
}

#[test]
fn coordinators_listen_from_the_start() {
    let hub = hub();
    let req = |ext: &str, role: Option<&str>| RegisterRequest {
        harness: Harness::ClaudeCode,
        external_id: ext.into(),
        cwd: Some("/tmp/project".into()),
        title: None,
        pid: None,
        transcript_path: None,
        source: Some("startup".into()),
        role: role.map(str::to_owned),
        parent: None,
        token: None,
    };
    let coordinator = hub
        .register(&req("coord", Some(jgt_core::COORDINATOR)))
        .unwrap();
    assert!(coordinator.is_coordinator());
    assert!(
        coordinator.listen,
        "the Coordinator only hears the user through the app"
    );

    let plain = hub.register(&req("plain", None)).unwrap();
    assert_eq!(plain.role, None);
    assert!(!plain.listen);

    // A resume registers again without the env var; the role stays.
    let again = hub.register(&req("coord", None)).unwrap();
    assert!(again.is_coordinator());
}

#[test]
    fn empty_registration_keeps_role_coordinator() {
        let hub = hub();
        let req = |role| RegisterRequest {
            harness: Harness::ClaudeCode,
            external_id: "coord-session".into(),
            cwd: Some("/tmp/folder-x".into()),
            title: Some("coord · folder-x".into()),
            pid: None,
            transcript_path: None,
            source: Some("startup".into()),
            role,
            parent: None,
            token: None,
        };
    let s = hub
        .register(&req(Some(jgt_core::COORDINATOR.into())))
        .unwrap();
        assert_eq!(s.role.as_deref(), Some(jgt_core::COORDINATOR));

        // Re-register with empty role:
        let s2 = hub.register(&req(None)).unwrap();
        assert_eq!(s2.role.as_deref(), Some(jgt_core::COORDINATOR));
    }

    #[test]
    fn claim_coordinator_sets_role_and_refuses_second_live_coordinator() {
        let hub = hub();
        let make_sess = |ext: &str, cwd: &str, role: Option<&str>| {
            hub.register(&RegisterRequest {
                harness: Harness::ClaudeCode,
                external_id: ext.into(),
                cwd: Some(cwd.into()),
                title: Some(format!("coord · {ext}")),
                pid: None,
                transcript_path: None,
                source: Some("startup".into()),
                role: role.map(str::to_owned),
                parent: None,
                token: None,
            })
            .unwrap()
        };

        let folder_a = "/tmp/test-folder-a";
        let folder_b = "/tmp/test-folder-b";

        // Session 1 in folder A with no role claims coordinator:
        let s1 = make_sess("s1", folder_a, None);
        assert_eq!(s1.role, None);
        let s1_claimed = hub.claim_coordinator(&s1.id).unwrap();
        assert_eq!(s1_claimed.role.as_deref(), Some(jgt_core::COORDINATOR));
        assert!(s1_claimed.listen);

        // Re-claiming coordinator on an existing Coordinator session is allowed:
        let s1_reclaimed = hub.claim_coordinator(&s1.id).unwrap();
        assert_eq!(s1_reclaimed.role.as_deref(), Some(jgt_core::COORDINATOR));

        // Session 2 in folder A with no role tries to claim coordinator while s1 is live (idle/listening):
        let s2 = make_sess("s2", folder_a, None);
        let err = hub.claim_coordinator(&s2.id).unwrap_err();
        match err {
            HubError::Forbidden(msg) => {
                assert!(msg.contains("another Coordinator is already running for /tmp/test-folder-a"));
            }
            other => panic!("expected Forbidden, got {other:?}"),
        }

        // Session 3 in folder B (different folder) succeeds:
        let s3 = make_sess("s3", folder_b, None);
        let s3_claimed = hub.claim_coordinator(&s3.id).unwrap();
        assert_eq!(s3_claimed.role.as_deref(), Some(jgt_core::COORDINATOR));

        // If Session 1 in folder A ends, Session 2 can now claim coordinator:
    hub.end(
        &s1.id,
        &EndRequest {
            reason: "ended".into(),
            gone: false,
        },
    )
    .unwrap();
        let s2_claimed = hub.claim_coordinator(&s2.id).unwrap();
        assert_eq!(s2_claimed.role.as_deref(), Some(jgt_core::COORDINATOR));

        // A worker session (e.g. coder) cannot claim coordinator even in an uncoordinated folder:
        let w = make_sess("w1", "/tmp/test-folder-c", Some("coder"));
        assert!(w.is_worker());
        let err = hub.claim_coordinator(&w.id).unwrap_err();
        match err {
            HubError::Forbidden(msg) => {
            assert!(
                msg.contains("coder worker, not a Coordinator"),
                "unexpected message: {msg}"
            );
            }
            other => panic!("expected Forbidden, got {other:?}"),
        }

        // A reviewer worker is also refused:
        let w2 = make_sess("w2", "/tmp/test-folder-d", Some("reviewer"));
        assert!(w2.is_worker());
        let err2 = hub.claim_coordinator(&w2.id).unwrap_err();
        match err2 {
            HubError::Forbidden(msg) => {
            assert!(
                msg.contains("reviewer worker, not a Coordinator"),
                "unexpected message: {msg}"
            );
            }
            other => panic!("expected Forbidden, got {other:?}"),
        }
    }

/// The sessions schema before version 7 added what a worker runs on (`model`, `effort`, tokens).
fn schema_6() -> String {
    [
        "model           TEXT",
        "effort          TEXT",
        "tokens_in       INTEGER",
        "tokens_out      INTEGER",
    ]
        .iter()
    .fold(crate::db::SCHEMA.to_string(), |s, col| {
        s.replace(&format!("    {col},\n"), "")
    })
        .replace("    sandbox_project TEXT,\n", "")
}

/// The sessions schema before version 11 added the sandbox origin tag.
fn schema_before_11() -> String {
    crate::db::SCHEMA.replace("    sandbox_project TEXT,\n", "")
}

#[test]
fn schema_1_databases_are_upgraded() {
    let dir = std::env::temp_dir().join(format!("jgt-migrate-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("old.db");
    let _ = std::fs::remove_file(&path);
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        let v1 = schema_6()
            .replace("    role            TEXT,\n", "")
            .replace("    parent_id       TEXT,\n", "")
            .replace("    cost_usd        REAL,\n", "")
            .replace("    run_secs        INTEGER,\n", "");
        conn.execute_batch(&v1).unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
        conn.execute(
            "INSERT INTO sessions (id, harness, external_id, status, created_at, updated_at, last_seen_at)
             VALUES ('s1', 'claude-code', 'ext', 'idle', 0, 0, 0)",
            [],
        )
        .unwrap();
    }
    let db = Db::open(&path).unwrap();
    let session = db.session("s1").unwrap().unwrap();
    assert_eq!(session.role, None);
    assert_eq!(session.parent_id, None);
    let version: i64 = rusqlite::Connection::open(&path)
        .unwrap()
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(version, crate::db::SCHEMA_VERSION);
    assert_eq!((session.cost_usd, session.run_secs), (None, None));
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn workers_link_to_their_coordinator_and_relay_results() {
    let hub = hub();
    let req = |ext: &str, role: &str, parent: Option<String>| RegisterRequest {
        harness: Harness::ClaudeCode,
        external_id: ext.into(),
        cwd: Some("/tmp/project".into()),
        title: None,
        pid: None,
        transcript_path: None,
        source: Some("startup".into()),
        role: Some(role.into()),
        parent,
        token: None,
    };
    let coordinator = hub
        .register(&req("coord", jgt_core::COORDINATOR, None))
        .unwrap();
    let worker = hub
        .register(&req("w1", "coder", Some(coordinator.id.clone())))
        .unwrap();
    assert!(worker.is_worker());
    assert!(!worker.listen, "workers never listen");
    assert_eq!(worker.parent_id.as_deref(), Some(coordinator.id.as_str()));

    say(&hub, &coordinator.id, MessageKind::Text, "unread greeting");
    let relayed = hub
        .relay(
            &coordinator.id,
            &RelayRequest {
                from_session: Some(worker.id.clone()),
                text: "Worker finished".into(),
            },
        )
        .unwrap();
    assert_eq!(relayed.direction, Direction::ToAgent);
    assert_eq!(relayed.meta_str("relay_from"), Some(worker.id.as_str()));
    assert_eq!(
        hub.session(&coordinator.id).unwrap().unread,
        1,
        "a relay does not mark the chat read"
    );

    let taken = hub.take(&coordinator.id).unwrap();
    assert_eq!(taken.len(), 1);
    assert_eq!(taken[0].body, "Worker finished");
    assert!(
        hub.relay(
            &coordinator.id,
            &RelayRequest {
                from_session: None,
                text: "  ".into()
            }
        )
        .is_err()
    );
}

#[test]
fn a_reset_retires_the_old_coordinator() {
    let hub = hub();
    let old = hub
        .register(&RegisterRequest {
            harness: Harness::ClaudeCode,
            external_id: "old".into(),
            cwd: Some("/tmp/project".into()),
            title: None,
            pid: None,
            transcript_path: None,
            source: Some("startup".into()),
            role: Some(jgt_core::COORDINATOR.into()),
            parent: None,
            token: None,
        })
        .unwrap();
    assert!(!old.is_retired());
    let retired = hub
        .end(
            &old.id,
            &EndRequest {
                reason: format!("{}: a fresh Coordinator took over", jgt_core::RETIRED),
                gone: true,
            },
        )
        .unwrap();
    assert!(retired.is_retired());
    assert_eq!(retired.status, SessionStatus::Ended);
    // A plain end is not a retirement.
    let other = register(&hub, Harness::ClaudeCode, "plain", None);
    let ended = hub
        .end(
            &other.id,
            &EndRequest {
                reason: "transcript deleted".into(),
                gone: true,
            },
        )
        .unwrap();
    assert!(!ended.is_retired());
}

#[test]
fn a_finished_run_records_cost_and_duration() {
    let hub = hub();
    let worker = register(&hub, Harness::ClaudeCode, "w", None);
    let patched = hub
        .patch(
            &worker.id,
            &PatchSessionRequest {
                run_secs: Some(95),
                cost_usd: Some(0.42),
                ..Default::default()
            },
            false,
        )
        .unwrap();
    assert_eq!((patched.cost_usd, patched.run_secs), (Some(0.42), Some(95)));
    // Other patches leave them alone.
    let patched = hub
        .patch(
            &worker.id,
            &PatchSessionRequest {
                archived: Some(true),
                ..Default::default()
            },
            false,
        )
        .unwrap();
    assert_eq!(
        (patched.cost_usd, patched.run_secs, patched.archived),
        (Some(0.42), Some(95), true)
    );
}

#[test]
fn schema_4_databases_are_upgraded_without_data_loss() {
    let dir = std::env::temp_dir().join(format!("jgt-migrate4-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("v4.db");
    let _ = std::fs::remove_file(&path);
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(&schema_6()).unwrap();
        conn.pragma_update(None, "user_version", 4).unwrap();
        conn.execute_batch(
            "INSERT INTO sessions (id, harness, external_id, cwd, status, created_at, updated_at, last_seen_at, role)
                VALUES ('s1', 'claude-code', 'ext', '/work/app', 'idle', 1, 2, 3, 'coordinator');
             INSERT INTO messages (id, session_id, direction, kind, body, delivery, created_at)
                VALUES (7, 's1', 'from_agent', 'question', 'Deploy?', 'delivered', 4);
             INSERT INTO questions (id, session_id, message_id, kind, prompt, status, created_at)
                VALUES ('q1', 's1', 7, 'question', 'Deploy?', 'pending', 4);",
        )
        .unwrap();
    }
    let before = |conn: &rusqlite::Connection| -> Vec<String> {
        ["SELECT id || harness || external_id || cwd || status || created_at || role FROM sessions",
         "SELECT id || session_id || direction || kind || body || delivery || created_at FROM messages",
         "SELECT id || session_id || message_id || kind || prompt || status || created_at FROM questions"]
        .iter()
        .map(|q| conn.query_row(q, [], |r| r.get::<_, String>(0)).unwrap())
        .collect()
    };
    let rows = before(&rusqlite::Connection::open(&path).unwrap());
    for _ in 0..2 {
        // The second open is a no-op.
        let db = Db::open(&path).unwrap();
        let hub = hub_with(db, Config::default());
        let conn = rusqlite::Connection::open(&path).unwrap();
        assert_eq!(
            conn.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
                .unwrap(),
            crate::db::SCHEMA_VERSION
        );
        assert_eq!(before(&conn), rows);
        assert_eq!(
            hub.session("s1").unwrap().role.as_deref(),
            Some("coordinator")
        );
        assert_eq!(hub.db.question("q1").unwrap().unwrap().prompt, "Deploy?");
        let task = hub
            .create_task(&CreateTaskRequest {
                actor: ActorRequest::User,
                workspace: "/work/app".into(),
                title: "After the upgrade".into(),
                description: String::new(),
                priority: None,
                status: None,
                parent_id: None,
                depends_on: Vec::new(),
            })
            .unwrap();
        assert!(task.key.starts_with("JGT-"));
    }
    let hub = hub_with(Db::open(&path).unwrap(), Config::default());
    assert_eq!(hub.tasks("/work/app", false).unwrap().len(), 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn round_limit_tasks_move_to_review_on_upgrade() {
    let dir = std::env::temp_dir().join(format!("jgt-upgrade6-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("hub.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(&schema_6()).unwrap();
        conn.execute_batch(crate::db::TASKS_SCHEMA).unwrap();
        let waiting =
            r#"{"kind":"round_limit","reason":"1 critical finding(s) after round 3","since":1}"#;
        conn.execute(
            "INSERT INTO tasks (id, workspace, number, title, status, position, waiting, review_rounds, created_at, updated_at)
             VALUES ('t1', '/w', 1, 'stuck', 'review', 0, ?1, 2, 1, 1),
                    ('t2', '/w', 2, 'asking', 'working', 0, '{\"kind\":\"question\",\"reason\":\"which?\",\"since\":1}', 0, 1, 1)",
            [waiting],
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 5).unwrap();
    }
    let hub = hub_with(Db::open(&path).unwrap(), Config::default());
    let stuck = hub.task("t1", None).unwrap();
    assert_eq!(
        (stuck.status, stuck.waiting),
        (jgt_core::TaskStatus::Review, None)
    );
    let asking = hub.task("t2", None).unwrap();
    assert_eq!(
        asking.waiting.map(|w| w.kind),
        Some(jgt_core::WaitingKind::Question)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn schema_7_orchestrator_review_tasks_move_to_review_on_upgrade() {
    let dir = std::env::temp_dir().join(format!("jgt-upgrade8-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("hub.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(&schema_before_11()).unwrap();
        conn.execute_batch(crate::db::TASKS_SCHEMA).unwrap();
        conn.execute(
            "INSERT INTO tasks (id, workspace, number, title, status, position, created_at, updated_at)
             VALUES ('t1', '/w', 1, 'in_orch_review', 'orchestrator_review', 0, 1, 1)",
            [],
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 7).unwrap();
    }
    let hub = hub_with(Db::open(&path).unwrap(), Config::default());
    let task = hub.task("t1", None).unwrap();
    assert_eq!(task.status, jgt_core::TaskStatus::Review);
    let conn = rusqlite::Connection::open(&path).unwrap();
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(version, crate::db::SCHEMA_VERSION);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn schema_8_database_with_review_task_opens_at_the_current_version_with_task_unchanged() {
    let dir = std::env::temp_dir().join(format!("jgt-upgrade9-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("hub.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(&schema_before_11()).unwrap();
        conn.execute_batch(crate::db::TASKS_SCHEMA).unwrap();
        conn.execute(
            "INSERT INTO tasks (id, workspace, number, title, status, position, created_at, updated_at)
             VALUES ('t1', '/w', 1, 'in_review_task', 'review', 0, 1, 1)",
            [],
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 8).unwrap();
    }
    let hub = hub_with(Db::open(&path).unwrap(), Config::default());
    let task = hub.task("t1", None).unwrap();
    assert_eq!(task.status, jgt_core::TaskStatus::Review);
    assert_eq!(task.title, "in_review_task");
    let conn = rusqlite::Connection::open(&path).unwrap();
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(version, crate::db::SCHEMA_VERSION);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn schema_9_to_merge_tasks_move_to_to_push_on_upgrade() {
    let dir = std::env::temp_dir().join(format!("jgt-upgrade10-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("hub.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(&schema_before_11()).unwrap();
        conn.execute_batch(crate::db::TASKS_SCHEMA).unwrap();
        conn.execute(
            "INSERT INTO tasks (id, workspace, number, title, status, position, created_at, updated_at)
             VALUES ('t1', '/w', 1, 'committed, not merged', 'to_merge', 0, 1, 1),
                    ('t2', '/w', 2, 'merged, not pushed', 'to_push', 0, 1, 1),
                    ('t3', '/w', 3, 'waits for the commit', 'to_commit', 0, 1, 1)",
            [],
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 9).unwrap();
    }
    let hub = hub_with(Db::open(&path).unwrap(), Config::default());
    // The old To merge card was committed but not merged: its next step is now the push.
    assert_eq!(
        hub.task("t1", None).unwrap().status,
        jgt_core::TaskStatus::ToPush
    );
    assert_eq!(
        hub.task("t2", None).unwrap().status,
        jgt_core::TaskStatus::ToPush
    );
    assert_eq!(
        hub.task("t3", None).unwrap().status,
        jgt_core::TaskStatus::ToCommit
    );
    let conn = rusqlite::Connection::open(&path).unwrap();
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(version, crate::db::SCHEMA_VERSION);
    drop(conn);
    // Opening it again changes nothing: a card the user later puts in To merge stays there.
    hub.move_task(
        "t1",
        None,
        &MoveTaskRequest {
            actor: ActorRequest::User,
            to: jgt_core::TaskStatus::ToMerge,
            position: None,
            reason: None,
        },
    )
    .unwrap();
    drop(hub);
    let hub = hub_with(Db::open(&path).unwrap(), Config::default());
    assert_eq!(
        hub.task("t1", None).unwrap().status,
        jgt_core::TaskStatus::ToMerge
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn upgrade_restores_three_review_limit_on_existing_tasks() {
    let dir = std::env::temp_dir().join(format!("jgt-round-limit-upgrade-{}", ulid::Ulid::generate()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("hub.db");
    drop(Db::open(&path).unwrap());
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute("INSERT INTO tasks (id, workspace, number, title, status, position, round_limit, created_at, updated_at) VALUES ('t1', '/w', 1, 'existing', 'working', 0, 1, 1, 1)", []).unwrap();
    conn.pragma_update(None, "user_version", 23).unwrap();
    drop(conn);
    let hub = hub_with(Db::open(&path).unwrap(), Config::default());
    assert_eq!(hub.task("t1", None).unwrap().round_limit, 3);
    drop(hub);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn completed_review_rounds_upgrade_counts_only_retained_results() {
    let dir = std::env::temp_dir().join(format!("jgt-review-upgrade-{}", ulid::Ulid::generate()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("hub.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(crate::db::SCHEMA).unwrap();
        conn.execute_batch(crate::db::TASKS_SCHEMA).unwrap();
        conn.execute_batch("ALTER TABLE tasks ADD COLUMN pr_url TEXT; ALTER TABLE tasks ADD COLUMN pipeline_status TEXT NOT NULL DEFAULT 'unknown'; ALTER TABLE tasks ADD COLUMN repository_prs TEXT NOT NULL DEFAULT '{}';").unwrap();
        conn.execute("INSERT INTO tasks (id, workspace, number, title, status, position, review_rounds, review_result, created_at, updated_at) VALUES
            ('t1', '/w', 1, 'failed tests', 'working', 0, 5, NULL, 1, 1),
            ('t2', '/w', 2, 'reviewed', 'review', 0, 5, ?1, 1, 1)",
            [r#"{"decision":"approved","round":6,"worker":"r","findings":[],"at":1}"#]).unwrap();
        conn.execute_batch(crate::db::LAUNCH_SCHEMA).unwrap();
        conn.pragma_update(None, "user_version", 16).unwrap();
    }
    for _ in 0..2 {
        let hub = hub_with(Db::open(&path).unwrap(), Config::default());
        assert_eq!(hub.task("t1", None).unwrap().completed_review_rounds, 0);
        let reviewed = hub.task("t2", None).unwrap();
        assert_eq!(reviewed.completed_review_rounds, 1);
        assert_eq!(reviewed.review_history, vec![reviewed.review_result.unwrap()]);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn schema_11_adds_display_metadata_without_changing_old_column_cards_or_history() {
    let dir = std::env::temp_dir().join(format!("jgt-upgrade12-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("hub.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(crate::db::SCHEMA).unwrap();
        conn.execute_batch(crate::db::TASKS_SCHEMA).unwrap();
        conn.execute(
            "INSERT INTO tasks (id, workspace, number, title, status, position, created_at, updated_at)
             VALUES ('t1', '/w', 1, 'commit', 'to_commit', 0, 1, 1),
                    ('t2', '/w', 2, 'push', 'to_push', 0, 1, 1),
                    ('t3', '/w', 3, 'open PR', 'to_open_pr', 0, 1, 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO task_events (task_id, kind, actor, body, meta, created_at)
             VALUES ('t1', 'comment', '{\"kind\":\"user\"}', 'keep this note', '{}', 2)",
            [],
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 11).unwrap();
    }

    let hub = hub_with(Db::open(&path).unwrap(), Config::default());
    let tasks = hub.tasks("/w", false).unwrap();
    assert_eq!(tasks.len(), 3);
    for (id, status) in [
        ("t1", jgt_core::TaskStatus::ToCommit),
        ("t2", jgt_core::TaskStatus::ToPush),
        ("t3", jgt_core::TaskStatus::ToOpenPr),
    ] {
        let task = hub.task(id, None).unwrap();
        assert_eq!(task.status, status);
        assert_eq!(task.pr_url, None);
        assert_eq!(task.pipeline_status, jgt_core::PipelineStatus::Unknown);
        assert!(task.repository_prs.is_empty());
    }
    assert_eq!(
        hub.task_events("t1", None).unwrap()[0].body,
        "keep this note"
    );
    drop(hub);

    let hub = hub_with(Db::open(&path).unwrap(), Config::default());
    assert_eq!(hub.tasks("/w", false).unwrap().len(), 3);
    assert_eq!(
        hub.task("t1", None).unwrap().status,
        jgt_core::TaskStatus::ToCommit
    );
    drop(hub);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn schema_13_upgrades_repository_metadata_without_changing_legacy_pr() {
    let dir = std::env::temp_dir().join(format!("jgt-upgrade14-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("hub.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(crate::db::SCHEMA).unwrap();
        conn.execute_batch(crate::db::TASKS_SCHEMA).unwrap();
        conn.execute_batch("ALTER TABLE tasks ADD COLUMN pr_url TEXT; ALTER TABLE tasks ADD COLUMN pipeline_status TEXT NOT NULL DEFAULT 'unknown';").unwrap();
        conn.execute("INSERT INTO tasks (id, workspace, number, title, status, position, created_at, updated_at, pr_url, pipeline_status) VALUES ('t1', '/w', 1, 'old card', 'to_merge', 0, 1, 1, 'https://example.test/pull/1', 'passed')", []).unwrap();
        conn.pragma_update(None, "user_version", 13).unwrap();
    }
    let hub = hub_with(Db::open(&path).unwrap(), Config::default());
    let task = hub.task("t1", None).unwrap();
    assert!(task.repository_prs.is_empty());
    assert_eq!(task.pr_url.as_deref(), Some("https://example.test/pull/1"));
    assert_eq!(task.pipeline_status, jgt_core::PipelineStatus::Passed);
    drop(hub);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn schema_11_partial_display_metadata_upgrade_resumes() {
    let dir = std::env::temp_dir().join(format!("jgt-upgrade12-partial-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("hub.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(crate::db::SCHEMA).unwrap();
        conn.execute_batch(crate::db::TASKS_SCHEMA).unwrap();
        conn.execute(
            "INSERT INTO tasks (id, workspace, number, title, status, position, created_at, updated_at)
             VALUES ('t1', '/w', 1, 'old card', 'to_commit', 0, 1, 1)",
            [],
        )
        .unwrap();
        // Simulate a process stopping after the first added column but before the version bump.
        conn.execute_batch("ALTER TABLE tasks ADD COLUMN pr_url TEXT")
            .unwrap();
        conn.pragma_update(None, "user_version", 11).unwrap();
    }

    let hub = hub_with(Db::open(&path).unwrap(), Config::default());
    let task = hub.task("t1", None).unwrap();
    assert_eq!(task.status, jgt_core::TaskStatus::ToCommit);
    assert_eq!(task.pr_url, None);
    assert_eq!(task.pipeline_status, jgt_core::PipelineStatus::Unknown);
    drop(hub);
    let _ = std::fs::remove_dir_all(&dir);
}

// ── board ───────────────────────────────────────────────────────────────────

mod board {
    use super::*;
    use crate::state::merge_verification::{
        ExpectedPullRequest, HostingProvider, MergeVerificationError, MergeVerifier,
        ObservedPullRequest, ProviderCommand, PullRequestVerification, TrustedRepository,
        TrustedRepositoryResolver, ReviewedTree, cli_merge_verifier_for_test,
    };
    use TaskStatus::*;
    use jgt_core::{
        Actor, Event, FindingCategory, ROUND_LIMIT, ReviewDecision, Session, Task, TaskEvent,
        TaskEventKind, TaskPriority, TaskStatus, TestStatus, WaitingKind,
    };

    const WS: &str = "/tmp/jgt-board-test/app";

    fn session(hub: &Hub, ext: &str, role: &str, cwd: &str, parent: Option<&str>) -> Session {
        hub.register(&RegisterRequest {
            harness: Harness::ClaudeCode,
            external_id: ext.into(),
            cwd: Some(cwd.into()),
            title: None,
            pid: None,
            transcript_path: None,
            source: Some("startup".into()),
            role: Some(role.into()),
            parent: parent.map(str::to_owned),
            token: None,
        })
        .unwrap()
    }

    fn session_with_id(
        hub: &Hub,
        id: &str,
        ext: &str,
        role: &str,
        cwd: &str,
        parent: Option<&str>,
    ) -> Session {
        let s = hub
            .db
            .insert_session_with_id(id, Harness::ClaudeCode, ext, Some(role), Some(cwd), parent)
            .unwrap();
        hub.emit_session(id);
        s
    }

    fn as_session(s: &Session) -> ActorRequest {
        ActorRequest::Session {
            session: s.id.clone(),
        }
    }

    /// A hub with a Coordinator for `WS`, its coder and its reviewer.
    struct Team {
        hub: SharedHub,
        coord: Session,
        coder: Session,
        reviewer: Session,
        /// The folder its tasks are created in.
        ws: String,
    }

    struct FakeMergeVerifier {
        workspace: String,
        repository: Result<Option<String>, MergeVerificationError>,
        result: Result<Option<PullRequestVerification>, MergeVerificationError>,
        requests: std::sync::Mutex<Vec<ExpectedPullRequest>>,
        on_verify: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
        tree: std::sync::Mutex<Option<ReviewedTree>>,
        pipeline_state: std::sync::Mutex<Option<jgt_core::pipeline::CheckState>>,
        conflict_heads: Option<(String, String)>,
    }

    struct FakeRepositoryResolver {
        workspace: String,
        repository: TrustedRepository,
    }

    impl TrustedRepositoryResolver for FakeRepositoryResolver {
        fn resolve(
            &self,
            workspace: &str,
        ) -> Result<Option<TrustedRepository>, MergeVerificationError> {
            if workspace == self.workspace {
                Ok(Some(self.repository.clone()))
            } else {
                Ok(None)
            }
        }
    }

    impl FakeMergeVerifier {
        fn new(
            workspace: &str,
            repository: Result<Option<String>, MergeVerificationError>,
            result: Result<Option<PullRequestVerification>, MergeVerificationError>,
        ) -> Self {
            Self {
                workspace: workspace.into(),
                repository,
                result,
                requests: std::sync::Mutex::new(Vec::new()),
                on_verify: std::sync::Mutex::new(None),
                tree: std::sync::Mutex::new(None),
                pipeline_state: std::sync::Mutex::new(None),
                conflict_heads: None,
            }
        }
    }

    impl MergeVerifier for FakeMergeVerifier {
        fn merge_conflict(&self, expected: &ExpectedPullRequest, head: &str, base: &str, base_branch: &str) -> Result<bool, MergeVerificationError> {
            Ok(expected.number == 109 && base_branch == "main"
                && self.conflict_heads.as_ref().is_some_and(|(h, b)| h == head && b == base))
        }

        fn pipeline(&self, expected: &ExpectedPullRequest, head: &str) -> jgt_core::pipeline::PipelineObservation {
            use jgt_core::pipeline::{PipelineCheck, PipelineEvidence, PipelineIdentity, PipelineObservation};
            let state = *self.pipeline_state.lock().unwrap();
            let Some(state) = state else { return PipelineObservation::Unavailable; };
            PipelineObservation::Checks(PipelineEvidence {
                identity: PipelineIdentity {
                    provider: "github".into(), host: expected.hostname.clone(),
                    repository: expected.repository.clone(), pull_request: expected.number, head: head.into(),
                },
                complete: true, fresh: true,
                checks: vec![PipelineCheck { name: "build".into(), head: head.into(), state, log_excerpt: None }],
            })
        }
        fn verify_tree(&self, _expected: &ExpectedPullRequest, tree: &ReviewedTree) -> Result<(), MergeVerificationError> {
            if self.tree.lock().unwrap().as_ref() == Some(tree) { Ok(()) } else { Err(MergeVerificationError::ProviderError) }
        }
        fn trusted_repository(
            &self,
            workspace: &str,
        ) -> Result<Option<TrustedRepository>, MergeVerificationError> {
            if workspace != self.workspace {
                return Ok(None);
            }
            let Some(repository) = self.repository.clone()? else {
                return Ok(None);
            };
            TrustedRepository::new(HostingProvider::GitHub, "example.test", repository)
                .map(Some)
                .map_err(|_| MergeVerificationError::ProviderError)
        }

        fn verify(
            &self,
            expected: &ExpectedPullRequest,
        ) -> Result<Option<PullRequestVerification>, MergeVerificationError> {
            self.requests.lock().unwrap().push(expected.clone());
            if let Some(on_verify) = self.on_verify.lock().unwrap().take() {
                on_verify();
            }
            self.result.clone()
        }
    }

    fn team() -> Team {
        team_in(WS)
    }

    #[test]
    fn grouped_plan_delivers_two_approved_cards_with_one_verified_pr() {
        let folder = temp_project("grouped-delivery");
        assert!(std::process::Command::new("git").current_dir(&folder)
            .args(["init", "-q", "-b", "main"]).status().unwrap().success());
        let t = team_in(folder.to_str().unwrap());
        let api = t.create(t.coordinator(), "API", None).unwrap();
        let ui = t.create(t.coordinator(), "UI", None).unwrap();
        let next = t.create(t.coordinator(), "Dependent feature", None).unwrap();
        jgt_core::registry::enable_independent_only(t.hub.data_dir()).unwrap();
        let dir = folder.join(".team/runs/grouped");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("events.jsonl"), "{\"event\":\"run_started\",\"planning\":true,\"implementation_manifest\":1}\n{\"event\":\"run_finished\"}\n").unwrap();
        assert!(t.hub.execution_plan(ExecutionPlanRequest {
            actor: t.coordinator(), workspace: t.ws.clone(),
            action: ExecutionPlanAction::Activate {
                run: "grouped".into(), tasks: vec![api.key.clone(), ui.key.clone()],
            },
        }).is_err());
        let activate = |keys: Vec<String>| t.hub.execution_plan(ExecutionPlanRequest {
            actor: t.coordinator(), workspace: t.ws.clone(),
            action: ExecutionPlanAction::ActivateGrouped {
                run:"grouped".into(), tasks: keys,
                manifest: serde_json::from_value(serde_json::json!({"implementations":[
                    {"id":"feature","type":"feature","outcome":"Deliver feature","acceptance":["works"],"validation":["check"],
                     "tasks":[{"key":ui.key,"kind":"frontend","requires":[api.key]}, {"key":api.key,"kind":"backend"}]},
                    {"id":"other","type":"fix","outcome":"Next","acceptance":["works"],"validation":["check"],
                     "depends_on":["feature"],"tasks":[{"key":next.key,"kind":"code"}]}
                ]})).unwrap()
            },
        });
        assert!(activate(vec![api.key.clone(),ui.key.clone()]).is_err());
        assert!(t.get(&api).group.is_none(), "partial activation must roll back");
        let keys = vec![api.key.clone(),ui.key.clone(),next.key.clone()];
        let plan = activate(keys.clone()).unwrap();
        let owner = plan.tasks.iter().find(|x| x.integration()).unwrap();
        assert_eq!(plan.tasks.iter().map(|x| &x.id).collect::<Vec<_>>(),
            [&api.id, &ui.id, &owner.id, &next.id]);
        assert_eq!(activate(keys).unwrap().tasks.len(), 4);
        for card in &plan.tasks { t.mv(card, OnQueue).unwrap(); }
        assert!(t.mv(&ui, Working).is_err());
        assert!(t.mv(owner, Working).is_err());
        assert!(t.mv(&api, ToMerge).is_err());
        assert!(t.hub.delete_task(&ui.id, None, &t.coordinator()).is_err());
        let mut change = PatchTaskRequest::new(t.coordinator());
        change.depends_on = Some(vec![]);
        assert!(t.hub.patch_task(&ui.id, None, &change).is_err());
        let branch = owner.configured_branch(&t.hub.config().git);
        let path = bound_worktree(owner, &branch);
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git").arg("-C").arg(&path).args(args).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        for card in [&api, &ui, owner] {
            let working = t.mv(card, Working).unwrap();
            assert_eq!(working.branch_owner(), owner.id);
            assert_eq!(working.configured_branch(&t.hub.config().git), branch);
            let base = git(&["rev-parse","HEAD"]);
            let start = git(&["rev-parse","HEAD^{tree}"]);
            if !working.integration() {
                std::fs::write(path.join(&card.key), &card.title).unwrap();
                git(&["add", &card.key]);
                git(&["-c","user.name=Test","-c","user.email=test@example.test","commit","-qm",&card.title]);
            }
            let end = git(&["rev-parse","HEAD^{tree}"]);
            let prefix = jgt_core::commit_plan::epoch_prefix(&card.key, 1);
            for (suffix, value) in [("base",base), ("rounds/000001-000001/start",start), ("rounds/000001-000001/end",end)] {
                git(&["update-ref", &format!("{prefix}{suffix}"), &value]);
            }
            t.mv(card, Review).unwrap();
            t.review_with_scope(card, ReviewDecision::Approved, vec![], Some(jgt_core::ReviewScope {
                kind: jgt_core::ReviewScopeKind::Full, reviewed:"complete diff".into(), limitations:String::new()
            })).unwrap();
            assert!(t.mv(card, Done).is_err(), "missing boundary");
            let boundary = jgt_core::ReviewBoundary {
                task_id:card.id.clone(),cycle:1,round:1,branch:branch.clone(),
                commit_id:git(&["rev-parse","HEAD"]),repositories:Default::default(),
            };
            t.hub.record_review_boundary(&card.id, None, &t.coordinator(), &boundary).unwrap();
            std::fs::write(path.join("extra"), "unreviewed").unwrap();
            assert!(t.mv(card, Done).is_err());
            std::fs::remove_file(path.join("extra")).unwrap();
            let result = t.mv_full(card, Done).unwrap();
            if working.integration() {
                assert_eq!(result.task.status, ToMerge);
                assert!(result.git_steps.iter().any(|s| s == "open_pr"));
                assert!(!result.git_steps.iter().any(|s| s == "commit"));
            } else {
                assert_eq!(result.task.status, TaskStatus::Approved);
                assert!(result.git_steps.is_empty());
            }
            assert!(t.mv(&next, Working).is_err());
        }
        let mut patch = PatchTaskRequest::new(t.coordinator());
        patch.pr_url = Some(Some("https://example.test/org/project/pull/42".into()));
        assert!(t.hub.patch_task(&api.id, None, &patch).is_err());
        let published = t.hub.patch_task(&owner.id, None, &patch).unwrap();
        let expected = expected_merge_identity(&t, &published);
        let verifier = std::sync::Arc::new(FakeMergeVerifier::new(&t.ws, Ok(Some(expected.repository.clone())),
            Ok(Some(PullRequestVerification { verified_for: expected.clone(), pull_request: observed_merge(&expected) }))));
        t.hub.set_merge_verifier_for_test(verifier.clone());
        assert!(t.mv(owner, Done).is_err());
        assert_eq!(t.get(&api).status, TaskStatus::Approved);
        *verifier.tree.lock().unwrap() = Some(ReviewedTree::new(&git(&["rev-parse","HEAD^{tree}"])).unwrap());
        t.mv(owner, Done).unwrap();
        for card in [&api, &ui, owner] {
            let done = t.get(card);
            assert_eq!(done.status, Done);
            assert_eq!(done.pr_url, published.pr_url);
        }
        t.mv(&next, Working).unwrap();
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn execution_plan_controls_its_cards_and_releases_blocked_runs() {
        let folder = temp_project("execution-plan");
        let t = team_in(folder.to_str().unwrap());
        let feature = t.create(t.coordinator(), "Feature", None).unwrap();
        let fix = t.create(t.coordinator(), "Unrelated fix", None).unwrap();
        let follow_on = t.create(t.coordinator(), "Use the feature", None).unwrap();
        let outsider = t.create(ActorRequest::User, "Unplanned work", None).unwrap();
        let delete_me = t.create(t.coordinator(), "Abandoned approach", None).unwrap();
        jgt_core::registry::enable_independent_only(t.hub.data_dir()).unwrap();

        let new_run = |id: &str, events: &str| {
            let dir = folder.join(".team/runs").join(id);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("events.jsonl"), events).unwrap();
            dir
        };
        let planning = new_run("feature-stack", "{\"event\":\"run_started\",\"planning\":true}\n");
        let plan = |action| t.hub.execution_plan(ExecutionPlanRequest {
            actor: t.coordinator(), workspace: t.ws.clone(), action,
        });
        let activate = ExecutionPlanAction::Activate {
            run: "feature-stack".into(),
            tasks: [&feature, &fix, &follow_on, &delete_me].into_iter().map(|t| t.key.clone()).collect(),
        };
        assert!(plan(activate.clone()).is_err());
        let resumed = concat!(
            "{\"event\":\"run_started\",\"planning\":true}\n",
            "{\"event\":\"worker_started\",\"worker\":\"spec\"}\n",
            "{\"event\":\"worker_started\",\"worker\":\"spec\"}\n",
            "{\"event\":\"run_finished\"}\n",
        );
        std::fs::write(planning.join("events.jsonl"), resumed).unwrap();
        assert!(plan(activate.clone()).is_err(), "the resumed planning turn is still running");
        std::fs::write(planning.join("events.jsonl"),
            resumed.replace("{\"event\":\"run_finished\"}", "{\"event\":\"worker_finished\",\"worker\":\"spec\"}\n{\"event\":\"run_finished\"}")).unwrap();
        assert_eq!(plan(activate).unwrap().tasks.len(), 4);
        assert!(t.hub.require_planning_for_question(&t.coord).is_err());
        forbidden(t.mv(&outsider, OnQueue));
        forbidden(t.hub.delete_task(&outsider.id, None, &t.coordinator()));
        t.hub.delete_task(&delete_me.id, None, &t.coordinator()).unwrap();

        let mut details = PatchTaskRequest::new(t.coordinator());
        details.title = Some("Updated feature title".into());
        assert_eq!(t.hub.patch_task(&feature.id, None, &details).unwrap().title, "Updated feature title");
        details.title = None;
        details.depends_on = Some(vec![feature.key.clone()]);
        t.hub.patch_task(&follow_on.id, None, &details).unwrap();
        for task in [&feature, &fix, &follow_on] {
            let queued = t.mv_full(task, OnQueue).unwrap();
            assert!(queued.queued);
            assert!(queued.coordinator.is_none(), "the Coordinator already knows which cards it queued");
        }
        assert!(inbox(&t.hub, &t.coord).iter().all(|message| !message.body.contains("is on the queue")));
        t.mv(&feature, Working).unwrap();
        let run = new_run("feature-run", "{\"event\":\"run_started\"}\n");
        let mut link = PatchTaskRequest::new(t.coordinator());
        link.run_id = Some("feature-run".into());
        t.hub.patch_task(&feature.id, None, &link).unwrap();
        assert!(t.hub.patch_task(&fix.id, None, &link).is_err());
        assert!(t.mv(&fix, Working).is_err(), "Working still occupies the WIP slot");
        assert!(t.mv(&feature, Blocked).is_err(), "a blocker needs its reason");
        t.mv_with_reason(&feature, Blocked, "Build dependency unavailable").unwrap();
        assert!(std::fs::read_to_string(run.join("final-report.md")).unwrap().contains("Build dependency unavailable"));
        assert!(std::fs::read_to_string(run.join("events.jsonl")).unwrap().contains("run_finished"));
        assert!(t.mv(&feature, Done).is_err(), "the blocked card still needs its review and Git gates");
        assert!(t.mv(&follow_on, Working).is_err(), "a real prerequisite still needs to merge");
        t.mv(&fix, Working).unwrap();
        assert_eq!(t.get(&fix).depends_on, Vec::<String>::new());
        assert!(t.mv_with_reason(&feature, Working, "Dependency restored").is_err(), "resume needs a WIP slot");
        t.mv_with_reason(&fix, Backlog, "cancel: superseded").unwrap();

        let finish = ExecutionPlanAction::Finish { run: "feature-stack".into(), summary: "Recorded blockers and cancellation.".into() };
        assert!(plan(finish.clone()).unwrap().summary.is_some());
        assert!(plan(finish).unwrap().summary.is_some(), "finishing can be retried");
        assert!(t.hub.require_planning_for_question(&t.coord).is_ok());
        assert_eq!(t.get(&outsider).status, Backlog);
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn execution_plan_adds_only_new_follow_ups_of_scoped_parents() {
        let folder = temp_project("execution-plan-follow-up");
        let t = team_in(folder.to_str().unwrap());
        jgt_core::registry::enable_independent_only(t.hub.data_dir()).unwrap();
        let run = "feature-stack";
        let planning = folder.join(".team/runs").join(run);
        std::fs::create_dir_all(&planning).unwrap();
        std::fs::write(planning.join("events.jsonl"),
            "{\"event\":\"run_started\",\"planning\":true}\n{\"event\":\"run_finished\"}\n").unwrap();

        let parent = t.create(t.coordinator(), "Feature", None).unwrap();
        let outsider = t.create(t.coordinator(), "Outside feature", None).unwrap();
        let follow_up = |parent: &Task| t.hub.create_task(&CreateTaskRequest {
            actor: t.coordinator(), workspace: t.ws.clone(), title: "Implementation correction".into(),
            description: "Fix the same feature".into(), parent_id: Some(parent.id.clone()),
            priority: None, status: None, depends_on: Vec::new(),
        }).unwrap();
        let correction = follow_up(&parent);
        let outside_correction = follow_up(&outsider);
        let after_closure = follow_up(&parent);
        let plan_as = |actor, action| t.hub.execution_plan(ExecutionPlanRequest {
            actor, workspace: t.ws.clone(), action,
        });
        let plan = |action| plan_as(t.coordinator(), action);
        let activate = |tasks: &[&Task]| ExecutionPlanAction::Activate {
            run: run.into(), tasks: tasks.iter().map(|t| t.key.clone()).collect(),
        };
        let add = |task: &Task| ExecutionPlanAction::AddFollowUp { run: run.into(), task: task.key.clone() };
        assert!(plan(add(&correction)).is_err());
        assert_eq!(plan(activate(&[&parent])).unwrap().tasks.len(), 1);
        assert!(plan(activate(&[&parent, &correction])).is_err());
        forbidden(plan_as(ActorRequest::User, add(&correction)));
        assert!(plan(add(&outsider)).is_err());
        assert!(plan(add(&outside_correction)).is_err());
        forbidden(t.mv(&correction, OnQueue));

        let tasks = plan(add(&correction)).unwrap().tasks;
        assert_eq!(tasks.len(), 2);
        assert!(tasks.iter().any(|task| task.id == parent.id));
        assert!(tasks.iter().any(|task| task.id == correction.id));
        t.mv(&parent, OnQueue).unwrap();
        t.mv(&correction, OnQueue).unwrap();
        assert_eq!(plan(add(&correction)).unwrap().tasks.len(), 2, "a retry keeps the same scope");
        assert_eq!(t.events(&correction).iter().filter(|event| event.meta["plan"] == run).count(), 1);
        forbidden(t.mv(&outside_correction, OnQueue));
        t.mv_with_reason(&correction, Backlog, "cancel: no longer needed").unwrap();
        t.mv_with_reason(&parent, Backlog, "cancel: no longer needed").unwrap();
        plan(ExecutionPlanAction::Finish { run: run.into(), summary: "Closed stack".into() }).unwrap();
        assert!(plan(add(&after_closure)).is_err());
        assert_eq!(plan(activate(&[&parent, &correction])).unwrap().tasks.len(), 2);
        std::fs::remove_dir_all(folder).unwrap();
    }

    /// A team whose workspace is `ws`.
    fn team_in(ws: &str) -> Team {
        let hub = hub();
        team_for_hub(hub, ws)
    }

    fn unregistered_team_in(ws: &str) -> Team {
        let hub = hub();
        let team = team_for_hub(hub, ws);
        std::fs::write(jgt_core::registry::file(team.hub.data_dir()), "[teams]\n").unwrap();
        team
    }

    fn team_with_verifier_in(
        ws: &str,
        data_dir: &std::path::Path,
        db_path: &std::path::Path,
        verifier: std::sync::Arc<dyn MergeVerifier>,
    ) -> Team {
        let mut config = Config::default();
        config.notifications.enabled = false;
        config.git.auto_commit = true;
        config.git.auto_push = true;
        config.git.auto_open_pr = true;
        config.git.auto_merge_pr = true;
        config.git.branch_pattern = "feature/{key}-{slug}".into();
        if !data_dir.join("config.toml").exists() {
            std::fs::write(data_dir.join("config.toml"), toml::to_string(&config).unwrap()).unwrap();
        }
        let hub = Hub::with_data_dir_and_verifier_for_test(
            Db::open(db_path).unwrap(),
            config,
            data_dir.to_path_buf(),
            verifier,
        );
        team_for_hub(hub, ws)
    }

    fn team_with_host_verifier_in(
        ws: &str,
        data_dir: &std::path::Path,
        db_path: &std::path::Path,
    ) -> Team {
        let mut config = Config::default();
        config.notifications.enabled = false;
        config.git.auto_commit = true;
        config.git.auto_push = true;
        config.git.auto_open_pr = true;
        config.git.auto_merge_pr = true;
        let hub = Hub::with_data_dir(Db::open(db_path).unwrap(), config, data_dir.to_path_buf());
        team_for_hub(hub, ws)
    }

    fn team_for_hub(hub: SharedHub, ws: &str) -> Team {
        jgt_core::registry::register_team_type(hub.data_dir(), std::path::Path::new(ws), TeamType::Default).unwrap();
        let coord = session(&hub, "coord", jgt_core::COORDINATOR, ws, None);
        let coder = session(&hub, "coder", "coder", ws, Some(&coord.id));
        let reviewer = hub.db.session_by_external(Harness::ClaudeCode, "reviewer").unwrap()
            .unwrap_or_else(|| session(&hub, "reviewer", "reviewer", ws, Some(&coord.id)));
        Team {
            hub,
            coord,
            coder,
            reviewer,
            ws: ws.into(),
        }
    }

    fn temp_project(name: &str) -> std::path::PathBuf {
        let folder = std::env::temp_dir().join(format!("jgt-board-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        folder
    }

    fn boundary_fixture(task: &Task, round: i64) -> String {
        use std::process::Command;
        let workspace = std::path::Path::new(&task.workspace);
        let git = |dir: &std::path::Path, args: &[&str]| {
            let output = Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
            assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };
        let worktree = workspace.join(".team/worktrees").join(task.key.to_lowercase());
        if !worktree.exists() {
            git(workspace, &["init", "-q", "-b", "main"]);
            git(workspace, &["config", "user.name", "Test"]);
            git(workspace, &["config", "user.email", "test@example.com"]);
            git(workspace, &["commit", "--allow-empty", "-qm", "base"]);
            std::fs::create_dir_all(worktree.parent().unwrap()).unwrap();
            git(workspace, &["worktree", "add", "-q", "-b", &format!("jgt/{}", task.key.to_lowercase()), worktree.to_str().unwrap()]);
        }
        let head = git(&worktree, &["rev-parse", "HEAD"]);
        let tree = git(&worktree, &["rev-parse", "HEAD^{tree}"]);
        let prefix = jgt_core::commit_plan::epoch_prefix(&task.key, round);
        git(&worktree, &["update-ref", &format!("{prefix}base"), &head]);
        for field in ["start", "end"] {
            git(&worktree, &["update-ref", &format!("{prefix}rounds/{round:06}-{round:06}/{field}"), &tree]);
        }
        head
    }

    fn bound_worktree(task: &Task, branch: &str) -> std::path::PathBuf {
        let workspace = std::path::Path::new(&task.workspace);
        let worktree = workspace.join(".team/worktrees").join(task.key.to_lowercase());
        std::fs::create_dir_all(worktree.parent().unwrap()).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git").arg("-C").arg(workspace).args(args).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["-c", "user.name=Test", "-c", "user.email=test@example.test", "commit", "--allow-empty", "-qm", "base"]);
        git(&["worktree", "add", "-q", "-b", branch, worktree.to_str().unwrap()]);
        jgt_core::task_branch::resolve(workspace, workspace, &worktree, &task.key.to_lowercase(), &task.id, Some(branch)).unwrap();
        worktree
    }

    fn set_team_type(team: &Team, team_type: TeamType) {
        Config::default()
            .team
            .set_team_type_in(team.hub.data_dir(), std::path::Path::new(&team.ws), team_type)
            .unwrap();
    }

    fn set_team_type_at(team: &Team, data_dir: &std::path::Path, team_type: TeamType) {
        Config::default()
            .team
            .set_team_type_in(data_dir, std::path::Path::new(&team.ws), team_type)
            .unwrap();
    }

    fn provider_resolver(
        workspace: &str,
        provider: HostingProvider,
        repository: &str,
    ) -> std::sync::Arc<dyn TrustedRepositoryResolver> {
        std::sync::Arc::new(FakeRepositoryResolver {
            workspace: workspace.into(),
            repository: TrustedRepository::new(provider, "example.test", repository).unwrap(),
        })
    }

    fn recording_cli_verifier(
        workspace: &str,
        provider: HostingProvider,
        repository: &str,
        response: std::sync::Arc<std::sync::Mutex<Option<String>>>,
        commands: std::sync::Arc<std::sync::Mutex<Vec<ProviderCommand>>>,
    ) -> std::sync::Arc<dyn MergeVerifier> {
        cli_merge_verifier_for_test(
            provider_resolver(workspace, provider, repository),
            move |command| {
                commands.lock().unwrap().push(command.clone());
                response.lock().unwrap().clone()
            },
        )
    }

    fn synthetic_provider_response(
        provider: HostingProvider,
        repository: &str,
        observed_repository: &str,
        branch: &str,
        observed_branch: &str,
        merged: bool,
    ) -> String {
        match provider {
            HostingProvider::GitHub => serde_json::json!({
                "number": 42,
                "state": if merged { "closed" } else { "open" },
                "merged": merged,
                "merged_at": if merged { serde_json::json!("2026-12-03T12:00:00Z") } else { serde_json::Value::Null },
                "head": {
                    "ref": observed_branch,
                    "repo": { "full_name": observed_repository }
                },
                "base": { "repo": { "full_name": repository } }
            })
            .to_string(),
            HostingProvider::GitLab => serde_json::json!({
                "iid": 42,
                "state": if merged { "merged" } else { "opened" },
                "source_branch": observed_branch,
                "source_project_id": 17,
                "target_project_id": 17,
                "references": { "full": format!("{observed_repository}!42") },
                "source_project": { "path_with_namespace": observed_repository },
                "target_project": { "path_with_namespace": observed_repository }
            })
            .to_string(),
        }
    }

    fn expected_merge_identity(team: &Team, task: &Task) -> ExpectedPullRequest {
        ExpectedPullRequest {
            task_id: task.id.clone(),
            task_updated_at: task.updated_at,
            workspace: task.workspace.clone(),
            provider: HostingProvider::GitHub,
            hostname: "example.test".into(),
            repository: "org/project".into(),
            branch: team.hub.config().git.branch_name(&task.key, &task.title),
            number: 42,
        }
    }

    fn observed_merge(identity: &ExpectedPullRequest) -> ObservedPullRequest {
        ObservedPullRequest {
            number: Some(identity.number),
            repository: Some(identity.repository.clone()),
            head_branch: Some(identity.branch.clone()),
            merged: Some(true),
        }
    }

    fn task_in_to_merge(team: &Team, title: &str, include_pr_url: bool) -> Task {
        let working = team.working(title);
        let reviewed = team.pass(&working, ReviewDecision::Approved, vec![]);
        let mut task = team.mv_full(&reviewed, Done).unwrap().task;
        assert_eq!(task.status, ToMerge);
        if include_pr_url {
            let mut patch = PatchTaskRequest::new(team.coordinator());
            patch.pr_url = Some(Some("https://example.test/org/project/pull/42".into()));
            patch.pipeline_status = Some(jgt_core::PipelineStatus::Failed);
            task = team.hub.patch_task(&task.id, None, &patch).unwrap();
        }
        task
    }

    fn finding(critical: Option<bool>, category: Option<FindingCategory>) -> FindingInput {
        FindingInput {
            critical,
            category,
            severity: None,
            location: "src/lib.rs:1".into(),
            problem: "a problem".into(),
            required_action: "fix it".into(),
        }
    }

    fn minor() -> FindingInput {
        finding(Some(false), None)
    }

    fn critical() -> FindingInput {
        finding(Some(true), Some(FindingCategory::Security))
    }

    /// A high finding: not critical, but it starts the fix round (PRD E3, Q13).
    fn high() -> FindingInput {
        FindingInput {
            severity: Some("high".into()),
            ..finding(Some(false), Some(FindingCategory::Behavior))
        }
    }

    fn medium_finding() -> FindingInput {
        FindingInput {
            severity: Some("medium".into()),
            ..finding(Some(false), None)
        }
    }

    fn low_finding() -> FindingInput {
        FindingInput {
            severity: Some("low".into()),
            ..finding(Some(false), None)
        }
    }

    fn conflict<T: std::fmt::Debug>(r: Result<T, HubError>) -> String {
        match r {
            Err(HubError::Conflict(why)) => why,
            other => panic!("expected 409, got {other:?}"),
        }
    }

    fn forbidden<T: std::fmt::Debug>(r: Result<T, HubError>) {
        assert!(
            matches!(r, Err(HubError::Forbidden(_))),
            "expected 403, got {r:?}"
        );
    }

    fn bad_request<T: std::fmt::Debug>(r: Result<T, HubError>) {
        assert!(
            matches!(r, Err(HubError::BadRequest(_))),
            "expected 400, got {r:?}"
        );
    }

    impl Team {
        fn coordinator(&self) -> ActorRequest {
            as_session(&self.coord)
        }

        fn create(
            &self,
            actor: ActorRequest,
            title: &str,
            status: Option<TaskStatus>,
        ) -> Result<Task, HubError> {
            self.hub.create_task(&CreateTaskRequest {
                actor,
                workspace: self.ws.clone(),
                title: title.into(),
                description: "the user's words".into(),
                priority: None,
                status,
                parent_id: None,
                depends_on: Vec::new(),
            })
        }

        /// A task the user created and queued.
        fn queued(&self, title: &str) -> Task {
            let t = self.create(ActorRequest::User, title, None).unwrap();
            self.user_move(&t, OnQueue);
            self.get(&t)
        }

        fn get(&self, t: &Task) -> Task {
            self.hub.task(&t.id, None).unwrap()
        }

        fn events(&self, t: &Task) -> Vec<TaskEvent> {
            self.hub.task_events(&t.id, None).unwrap()
        }

        fn move_as(&self, actor: ActorRequest, t: &Task, to: TaskStatus) -> Result<Task, HubError> {
            self.hub
                .move_task(
                    &t.id,
                    None,
                    &MoveTaskRequest {
                        actor,
                        to,
                        position: None,
                        reason: None,
                    },
                )
                .map(|r| r.task)
        }

        fn mv(&self, t: &Task, to: TaskStatus) -> Result<Task, HubError> {
            self.move_as(self.coordinator(), t, to)
        }

        fn mv_full(&self, t: &Task, to: TaskStatus) -> Result<MoveResponse, HubError> {
            self.hub.move_task(
                &t.id,
                None,
                &MoveTaskRequest {
                actor: self.coordinator(),
                to,
                position: None,
                reason: None,
                },
            )
        }

        fn mv_with_reason(
            &self,
            t: &Task,
            to: TaskStatus,
            reason: &str,
        ) -> Result<MoveResponse, HubError> {
            self.hub.move_task(
                &t.id,
                None,
                &MoveTaskRequest {
                actor: self.coordinator(),
                to,
                position: None,
                reason: Some(reason.into()),
                },
            )
        }

        fn user_move(&self, t: &Task, to: TaskStatus) -> Task {
            self.move_as(ActorRequest::User, t, to).unwrap()
        }

        fn user_mv_full(&self, t: &Task, to: TaskStatus) -> Result<MoveResponse, HubError> {
            self.hub.move_task(
                &t.id,
                None,
                &MoveTaskRequest {
                actor: ActorRequest::User,
                to,
                position: None,
                reason: None,
                },
            )
        }

        /// The `[git]` switches, in the order of their steps.
        fn set_git_switches(
            &self,
            auto_commit: bool,
            auto_push: bool,
            auto_open_pr: bool,
            auto_merge_pr: bool,
        ) {
            let mut config = self.hub.config();
            config.git.auto_commit = auto_commit;
            config.git.auto_push = auto_push;
            config.git.auto_open_pr = auto_open_pr;
            config.git.auto_merge_pr = auto_merge_pr;
            save_test_config(&self.hub, config);
        }

        fn test(&self, t: &Task, status: TestStatus) -> Result<Task, HubError> {
            self.hub.record_results(
                &t.id,
                None,
                &ResultRequest {
                actor: self.coordinator(),
                test: Some(TestResultInput {
                    status,
                    worker: self.coder.id.clone(),
                    summary: format!("tests {status}"),
                    failures: vec![],
                }),
                review: None,
                },
            )
        }

        fn review(
            &self,
            t: &Task,
            decision: ReviewDecision,
            findings: Vec<FindingInput>,
        ) -> Result<Task, HubError> {
            self.review_with_scope(t, decision, findings, None)
        }

        fn review_with_scope(
            &self,
            t: &Task,
            decision: ReviewDecision,
            findings: Vec<FindingInput>,
            scope: Option<jgt_core::ReviewScope>,
        ) -> Result<Task, HubError> {
            let reviewer = if self.hub.config().team.team_type_in(self.hub.data_dir(), std::path::Path::new(&self.ws))
                == TeamType::Independent {
                let ext = ulid::Ulid::generate().to_string();
                let project = std::path::Path::new(&self.ws);
                let (token, launch) = jgt_core::sandbox_token::issue_launch(self.hub.data_dir(), project,
                    Some("reviewer"), Some(&self.coord.id), Some(&ext), false).unwrap();
                let round = self.get(t).review_rounds + 1;
                self.hub.db.board(|b| b.reserve_worker(&launch, Some(&t.id), Some(round)))?;
                let token = jgt_core::sandbox_token::worker_credential(self.hub.data_dir(), &token, Harness::ClaudeCode).unwrap();
                let mut req = super::register_req(&ext, project, Some("reviewer"), Some(token));
                req.parent = Some(self.coord.id.clone());
                self.hub.register(&req)?
            } else {
                self.reviewer.clone()
            };
            self.hub.record_results(
                &t.id,
                None,
                &ResultRequest {
                actor: self.coordinator(),
                test: None,
                    review: Some(ReviewResultInput {
                        scope,
                        decision,
                        worker: reviewer.id,
                        findings,
                    }),
                },
            )
        }

        /// From Working: a green test, then the review.
        fn pass(&self, t: &Task, decision: ReviewDecision, findings: Vec<FindingInput>) -> Task {
            if self.hub.config().team.team_type_in(self.hub.data_dir(), std::path::Path::new(&self.ws)) != TeamType::Independent {
                self.mv(t, Testing).unwrap();
                self.test(t, TestStatus::Pass).unwrap();
            }
            self.mv(t, Review).unwrap();
            self.review(t, decision, findings).unwrap()
        }

        /// A queued task the Coordinator took to Working.
        fn working(&self, title: &str) -> Task {
            let t = self.queued(title);
            self.mv(&t, Working).unwrap()
        }
    }

    #[test]
    fn board_insights_keep_repaired_categories_and_count_only_reported_cost() {
        let t = team();
        for _ in 0..3 {
            let task = t.working("fix");
            t.pass(&task, ReviewDecision::Changes, vec![critical()]);
            t.user_move(&task, Working);
            t.pass(&task, ReviewDecision::Approved, vec![]);
            t.user_move(&task, Done);
            for meta in [serde_json::json!({"ok":true,"cost_usd":0.25}), serde_json::json!({"ok":false})] {
                t.hub.db.board(|b| b.insert_event(&task.id, TaskEventKind::WorkerFinished,
                    &jgt_core::Actor::Hub, "fixture", &meta)).unwrap();
            }
        }
        let tasks = t.hub.tasks(&t.ws, false).unwrap();
        let insights = jgt_core::insights::Insights::from_tasks(&t.ws, &tasks);
        assert_eq!((insights.reviewed, insights.first_pass, insights.reviews), (3, 0, 6));
        assert_eq!(insights.execution.runs, 6);
        assert_eq!(insights.execution.successes, 3);
        assert_eq!(insights.execution.reported, 3);
        assert_eq!(insights.execution.usd, 0.75);
        assert!(insights.guidance("coder", "").contains("authorization"));
        assert!(tasks.iter().all(|task| task.review_history.is_empty()));
    }

    #[test]
    fn task_keys_count_per_workspace_and_are_never_reused() {
        let t = team();
        let one = t.create(ActorRequest::User, "one", None).unwrap();
        let two = t.create(ActorRequest::User, "two", None).unwrap();
        assert_eq!((one.key.as_str(), two.key.as_str()), ("JGT-1", "JGT-2"));
        let other = t
            .hub
            .create_task(&CreateTaskRequest {
                actor: ActorRequest::User,
                workspace: "/tmp/jgt-board-test/other/".into(),
                title: "elsewhere".into(),
                description: String::new(),
                priority: None,
                status: None,
                parent_id: None,
                depends_on: Vec::new(),
            })
            .unwrap();
        assert_eq!(
            (other.key.as_str(), other.workspace.as_str()),
            ("JGT-1", "/tmp/jgt-board-test/other")
        );
        t.hub
            .delete_task(&two.id, None, &ActorRequest::User)
            .unwrap();
        let three = t.create(ActorRequest::User, "three", None).unwrap();
        assert_eq!(
            three.key, "JGT-3",
            "a deleted key is never handed out again"
        );
        assert_eq!(
            t.hub.task("jgt-3", Some(&format!("{WS}/"))).unwrap().id,
            three.id
        );
        assert!(matches!(
            t.hub.task("JGT-2", Some(WS)),
            Err(HubError::NotFound(_))
        ));
    }

    #[test]
    fn tasks_list_in_column_and_position_order() {
        let t = team();
        let a = t.create(ActorRequest::User, "a", None).unwrap();
        let b = t.create(ActorRequest::User, "b", Some(OnQueue)).unwrap();
        let c = t.create(ActorRequest::User, "c", None).unwrap();
        let d = t.create(ActorRequest::User, "d", Some(OnQueue)).unwrap();
        let order: Vec<_> = t
            .hub
            .tasks(WS, false)
            .unwrap()
            .into_iter()
            .map(|x| (x.title, x.status, x.position))
            .collect();
        assert_eq!(
            order,
            [
            ("c".to_string(), Backlog, 0),
            ("a".to_string(), Backlog, 1),
            ("d".to_string(), OnQueue, 0),
            ("b".to_string(), OnQueue, 1),
            ]
        );
        let _ = (a, b, c, d);
    }

    #[test]
    fn independent_team_lists_hide_git_columns_only_from_agents_and_type_switch_keeps_cards() {
        let folder = temp_project("independent-list");
        let t = team_in(folder.to_str().unwrap());
        for (index, status) in [
            Backlog, OnQueue, Working, Testing, Review, ToCommit, ToPush, ToOpenPr, ToMerge, Done,
        ]
        .into_iter()
        .enumerate()
        {
            let task = t
                .create(ActorRequest::User, &format!("card-{index}"), None)
                .unwrap();
            if status != Backlog {
                t.user_move(&task, status);
            }
        }
        let before = t.hub.tasks(&t.ws, true).unwrap();
        let coordinator = t.hub.actor(&t.coordinator(), &t.ws).unwrap();
        let worker = t
            .hub
            .actor(
                &ActorRequest::Session {
                    session: t.coder.id.clone(),
                },
                &t.ws,
            )
            .unwrap();

        set_team_type(&t, TeamType::Independent);
        assert_eq!(t.hub.tasks(&t.ws, true).unwrap(), before);
        assert_eq!(
            t.hub.tasks_for_actor(&t.ws, true, &Actor::User).unwrap(),
            before
        );
        for actor in [&coordinator, &worker] {
            let listed = t.hub.tasks_for_actor(&t.ws, true, actor).unwrap();
            assert_eq!(listed.len(), 7);
            assert!(listed.iter().any(|task| task.status == ToMerge));
            assert!(listed.iter().any(|task| task.status == Done));
            assert!(
                listed
                    .iter()
                    .all(|task| !matches!(task.status, ToCommit | ToPush | ToOpenPr))
            );
        }

        set_team_type(&t, TeamType::Default);
        assert_eq!(t.hub.tasks(&t.ws, true).unwrap(), before);
        assert_eq!(
            t.hub.tasks_for_actor(&t.ws, true, &coordinator).unwrap(),
            before
        );
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn new_task_lands_at_top_and_renumbers() {
        let t = team();
        let first = t.create(ActorRequest::User, "first", None).unwrap();
        assert_eq!(first.position, 0);

        let second = t.create(ActorRequest::User, "second", None).unwrap();
        assert_eq!(second.position, 0);
        assert_eq!(t.get(&first).position, 1);

        let third = t.create(ActorRequest::User, "third", None).unwrap();
        assert_eq!(third.position, 0);
        assert_eq!(t.get(&second).position, 1);
        assert_eq!(t.get(&first).position, 2);

        let backlog: Vec<(String, i64)> = t
            .hub
            .tasks(WS, false)
            .unwrap()
            .into_iter()
            .filter(|x| x.status == Backlog)
            .map(|x| (x.title, x.position))
            .collect();
        assert_eq!(
            backlog,
            [
            ("third".to_string(), 0),
            ("second".to_string(), 1),
            ("first".to_string(), 2),
            ]
        );
    }

    #[test]
    fn moving_renumbers_positions() {
        let t = team();
        let a = t.create(ActorRequest::User, "a", None).unwrap();
        let b = t.create(ActorRequest::User, "b", None).unwrap();
        let c = t.create(ActorRequest::User, "c", Some(OnQueue)).unwrap();
        // Into On Queue, before c.
        t.hub
            .move_task(
                &a.id,
                None,
                &MoveTaskRequest {
                    actor: ActorRequest::User,
                    to: OnQueue,
                    position: Some(0),
                    reason: None,
                },
            )
            .unwrap();
        // Reorder inside On Queue: c to the top.
        t.hub
            .move_task(
                &c.id,
                None,
                &MoveTaskRequest {
                    actor: ActorRequest::User,
                    to: OnQueue,
                    position: Some(0),
                    reason: None,
                },
            )
            .unwrap();
        let titles = |status| -> Vec<(String, i64)> {
            t.hub
                .tasks(WS, false)
                .unwrap()
                .into_iter()
                .filter(|x| x.status == status)
                .map(|x| (x.title, x.position))
                .collect()
        };
        assert_eq!(
            titles(OnQueue),
            [("c".to_string(), 0), ("a".to_string(), 1)]
        );
        assert_eq!(titles(Backlog), [("b".to_string(), 0)]);
        let _ = b;
    }

    #[test]
    fn leaving_a_column_keeps_its_positions_contiguous() {
        let t = team();
        let [a, b, c, d, e] =
            ["a", "b", "c", "d", "e"].map(|x| t.create(ActorRequest::User, x, None).unwrap());
        let column = |status| -> Vec<(String, i64)> {
            t.hub
                .tasks(WS, false)
                .unwrap()
                .into_iter()
                .filter(|x| x.status == status)
                .map(|x| (x.title, x.position))
                .collect()
        };
        let expect = |titles: &[&str]| -> Vec<(String, i64)> {
            titles
                .iter()
                .enumerate()
                .map(|(i, x)| (x.to_string(), i as i64))
                .collect()
        };
        // A move out of Backlog.
        t.user_move(&b, OnQueue);
        assert_eq!(column(Backlog), expect(&["e", "d", "c", "a"]));
        // An edit of c keeps its place, as the app shows it.
        let mut req = PatchTaskRequest::new(ActorRequest::User);
        req.priority = Some(jgt_core::TaskPriority::High);
        t.hub.patch_task(&c.id, None, &req).unwrap();
        assert_eq!(column(Backlog), expect(&["e", "d", "c", "a"]));
        // A delete.
        t.hub.delete_task(&a.id, None, &ActorRequest::User).unwrap();
        assert_eq!(column(Backlog), expect(&["e", "d", "c"]));
        // Archived tasks take no position: new tasks and moves number the others from 0.
        t.hub
            .db
            .board::<_, rusqlite::Error>(|bd| {
                bd.set_columns(&d.id, &[("archived", &true as &dyn rusqlite::ToSql)])
            })
            .unwrap();
        t.hub
            .move_task(
                &e.id,
                None,
                &MoveTaskRequest {
                    actor: ActorRequest::User,
                    to: Backlog,
                    position: Some(0),
                    reason: None,
                },
            )
            .unwrap();
        assert_eq!(column(Backlog), expect(&["e", "c"]));
        t.user_move(&e, OnQueue);
        assert_eq!(column(Backlog), expect(&["c"]));
        let f = t.create(ActorRequest::User, "f", None).unwrap();
        assert_eq!(f.position, 0);
        assert_eq!(column(Backlog), expect(&["f", "c"]));
        assert_eq!(column(OnQueue), expect(&["b", "e"]));
    }

    #[test]
    fn agents_cannot_edit_the_description() {
        let t = team();
        let task = t.create(ActorRequest::User, "mine", None).unwrap();
        let mut req = PatchTaskRequest::new(t.coordinator());
        req.description = Some("rewritten".into());
        forbidden(t.hub.patch_task(&task.id, None, &req));
        let mut req = PatchTaskRequest::new(t.coordinator());
        req.title = Some("renamed".into());
        forbidden(t.hub.patch_task(&task.id, None, &req));

        let mut req = PatchTaskRequest::new(t.coordinator());
        req.details = Some("## Plan\n1. do it".into());
        req.run_id = Some("20261026-1200-mine".into());
        let task = t.hub.patch_task(&task.id, None, &req).unwrap();
        assert_eq!(task.description, "the user's words");
        assert_eq!(task.details.as_deref(), Some("## Plan\n1. do it"));
        assert_eq!(task.run_id.as_deref(), Some("20261026-1200-mine"));

        let mut req = PatchTaskRequest::new(ActorRequest::User);
        req.description = Some("my new words".into());
        assert_eq!(
            t.hub.patch_task(&task.id, None, &req).unwrap().description,
            "my new words"
        );
        let kinds: Vec<_> = t.events(&task).iter().map(|e| e.kind).collect();
        assert_eq!(
            kinds,
            [
                TaskEventKind::Created,
                TaskEventKind::Details,
                TaskEventKind::Link,
                TaskEventKind::Edited
            ]
        );
    }

    #[test]
    fn only_the_coordinator_can_set_or_clear_pr_display_metadata() {
        let t = team();
        let created = t
            .create(ActorRequest::User, "display metadata", None)
            .unwrap();
        assert_eq!(created.pipeline_status, jgt_core::PipelineStatus::Unknown);

        let mut user_req = PatchTaskRequest::new(ActorRequest::User);
        user_req.pr_url = Some(Some("https://example.test/pull/42".into()));
        user_req.pipeline_status = Some(jgt_core::PipelineStatus::Pending);
        forbidden(t.hub.patch_task(&created.id, None, &user_req));

        let mut worker_req = PatchTaskRequest::new(as_session(&t.coder));
        worker_req.pr_url = Some(None);
        forbidden(t.hub.patch_task(&created.id, None, &worker_req));

        let mut coordinator_req = PatchTaskRequest::new(t.coordinator());
        coordinator_req.pr_url = Some(Some("https://example.test/pull/42".into()));
        coordinator_req.pipeline_status = Some(jgt_core::PipelineStatus::Pending);
        let task = t
            .hub
            .patch_task(&created.id, None, &coordinator_req)
            .unwrap();
        assert_eq!(task.status, created.status);
        assert_eq!(task.pr_url.as_deref(), Some("https://example.test/pull/42"));
        assert_eq!(task.pipeline_status, jgt_core::PipelineStatus::Pending);

        let mut omitted_req = PatchTaskRequest::new(t.coordinator());
        omitted_req.details = Some("keep metadata".into());
        let task = t.hub.patch_task(&created.id, None, &omitted_req).unwrap();
        assert_eq!(task.pr_url.as_deref(), Some("https://example.test/pull/42"));
        assert_eq!(task.pipeline_status, jgt_core::PipelineStatus::Pending);

        let mut bad_url_req = PatchTaskRequest::new(t.coordinator());
        bad_url_req.pr_url = Some(Some("javascript:alert(1)".into()));
        bad_request(t.hub.patch_task(&created.id, None, &bad_url_req));

        let mut clear_req = PatchTaskRequest::new(t.coordinator());
        clear_req.pr_url = Some(None);
        clear_req.pipeline_status = Some(jgt_core::PipelineStatus::Unknown);
        let task = t.hub.patch_task(&created.id, None, &clear_req).unwrap();
        assert_eq!(task.status, created.status);
        assert_eq!(task.pr_url, None);
        assert_eq!(task.pipeline_status, jgt_core::PipelineStatus::Unknown);
        let events = t.events(&task);
        assert_eq!(
            events.iter().map(|event| event.kind).collect::<Vec<_>>(),
            [
                TaskEventKind::Created,
                TaskEventKind::Link,
                TaskEventKind::Details,
                TaskEventKind::Link
            ]
        );
        assert!(events.last().unwrap().meta["pr_url"].is_null());
        assert_eq!(events.last().unwrap().meta["pipeline_status"], "unknown");
    }

    #[test]
    fn pr_display_metadata_persists_after_hub_restart() {
        let dir = temp_project("pr-display-restart");
        let path = dir.join("hub.db");
        let hub = hub_with(Db::open(&path).unwrap(), Config::default());
        let coord = session(&hub, "pr-display-coord", jgt_core::COORDINATOR, WS, None);
        let task = hub
            .create_task(&CreateTaskRequest {
                actor: ActorRequest::User,
                workspace: WS.into(),
                title: "persist display data".into(),
                description: "original description".into(),
                priority: None,
                status: None,
                parent_id: None,
                depends_on: Vec::new(),
            })
            .unwrap();
        let mut req = PatchTaskRequest::new(as_session(&coord));
        req.pr_url = Some(Some("https://example.test/pull/314".into()));
        req.pipeline_status = Some(jgt_core::PipelineStatus::Failed);
        req.repository_prs = Some(
            [
                ("api".into(), jgt_core::RepositoryPrMetadata {
                    pr_url: Some("https://example.test/api/pull/1".into()),
                    pipeline_status: jgt_core::PipelineStatus::Passed,
                }),
                ("web".into(), jgt_core::RepositoryPrMetadata {
                    pr_url: None,
                    pipeline_status: jgt_core::PipelineStatus::Pending,
                }),
            ]
            .into_iter()
            .collect(),
        );
        req.details = Some("existing details".into());
        let task = hub.patch_task(&task.id, None, &req).unwrap();
        drop(hub);

        let hub = hub_with(Db::open(&path).unwrap(), Config::default());
        let reopened = hub.task(&task.id, None).unwrap();
        assert_eq!(
            reopened.pr_url.as_deref(),
            Some("https://example.test/pull/314")
        );
        assert_eq!(reopened.pipeline_status, jgt_core::PipelineStatus::Failed);
        assert_eq!(reopened.repository_prs, task.repository_prs);
        assert_eq!(reopened.description, "original description");
        assert_eq!(reopened.details.as_deref(), Some("existing details"));
        assert_eq!(reopened.status, task.status);
        drop(hub);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn repository_pr_metadata_validates_permissions_values_and_clearing() {
        let t = team();
        let task = t
            .create(ActorRequest::User, "repository metadata", None)
            .unwrap();
        let metadata = jgt_core::RepositoryPrMetadata {
            pr_url: Some("https://example.test/api/pull/1".into()),
            pipeline_status: jgt_core::PipelineStatus::Passed,
        };
        let mut req = PatchTaskRequest::new(ActorRequest::User);
        req.repository_prs = Some([("api".into(), metadata.clone())].into_iter().collect());
        forbidden(t.hub.patch_task(&task.id, None, &req));
        req.actor = t.coordinator();
        for key in ["", ".", "..", "../api", "api\\web", " api", "api\n"] {
            req.repository_prs = Some([(key.into(), metadata.clone())].into_iter().collect());
            bad_request(t.hub.patch_task(&task.id, None, &req));
        }
        let mut invalid = metadata.clone();
        invalid.pr_url = Some("javascript:alert(1)".into());
        req.repository_prs = Some([("api".into(), invalid)].into_iter().collect());
        bad_request(t.hub.patch_task(&task.id, None, &req));
        req.repository_prs = Some([("api".into(), metadata)].into_iter().collect());
        assert_eq!(t.hub.patch_task(&task.id, None, &req).unwrap().repository_prs.len(), 1);
        req.repository_prs = Some(Default::default());
        assert!(t.hub.patch_task(&task.id, None, &req).unwrap().repository_prs.is_empty());
        assert!(serde_json::from_value::<jgt_core::RepositoryPrMetadata>(
            serde_json::json!({"pipeline_status": "invalid"})
        )
        .is_err());
    }

    #[test]
    fn workers_are_read_only() {
        let t = team();
        let task = t.create(ActorRequest::User, "task", Some(OnQueue)).unwrap();
        let w = as_session(&t.coder);
        forbidden(t.create(w.clone(), "mine", None));
        let mut req = PatchTaskRequest::new(w.clone());
        req.details = Some("x".into());
        forbidden(t.hub.patch_task(&task.id, None, &req));
        forbidden(t.move_as(w.clone(), &task, Working));
        forbidden(t.hub.delete_task(&task.id, None, &w));
        forbidden(t.hub.add_task_event(
            &task.id,
            None,
            &TaskEventRequest {
            actor: w.clone(),
            kind: TaskEventKind::Comment,
            body: "hi".into(),
            meta: serde_json::Value::Null,
            },
        ));
        // Reading is fine, and so is reporting its own start.
        assert_eq!(t.hub.task(&task.key, Some(WS)).unwrap().id, task.id);
        t.hub
            .add_task_event(
                &task.id,
                None,
                &TaskEventRequest {
                actor: w,
                kind: TaskEventKind::WorkerStarted,
                body: String::new(),
                meta: serde_json::json!({ "worker": "coder" }),
                },
            )
            .unwrap();
        assert_eq!(t.get(&task).current_worker.as_deref(), Some("coder"));
        // Only the user deletes.
        forbidden(t.hub.delete_task(&task.id, None, &t.coordinator()));
    }

    #[test]
    fn a_git_coder_worker_starts_and_finishes_on_the_card() {
        let t = team();
        let task = t.working("push it");
        let git_coder = session(&t.hub, "git-coder", "git-coder", WS, Some(&t.coord.id));

        // The Coordinator starts it: the card shows the git-coder as its current worker.
        t.hub
            .add_task_event(&task.id, None, &TaskEventRequest {
                actor: t.coordinator(),
                kind: TaskEventKind::WorkerStarted,
                body: "git-coder started".into(),
                meta: serde_json::json!({ "worker": git_coder.id.clone(), "skill": "git-coder" }),
            })
            .unwrap();
        assert_eq!(
            t.get(&task).current_worker.as_deref(),
            Some(git_coder.id.as_str())
        );

        // It is a worker, not a second Coordinator: it reads the Board but cannot change it.
        assert!(git_coder.is_worker());
        let mut req = PatchTaskRequest::new(as_session(&git_coder));
        req.details = Some("x".into());
        forbidden(t.hub.patch_task(&task.id, None, &req));

        // Its own finish clears the card's current worker.
        t.hub
            .add_task_event(&task.id, None, &TaskEventRequest {
                actor: as_session(&git_coder),
                kind: TaskEventKind::WorkerFinished,
                body: "git-coder finished".into(),
                meta: serde_json::json!({ "worker": git_coder.id.clone(), "skill": "git-coder", "ok": true }),
            })
            .unwrap();
        assert_eq!(t.get(&task).current_worker, None);
    }

    #[test]
    fn active_task_git_worker_can_register_only_its_own_pr() {
        let t = team();
        let task = t.working("register PR");
        t.user_move(&task, ToMerge);
        let other_task = t.working("another task");
        t.user_move(&other_task, ToMerge);
        let git_worker = session(&t.hub, "pr-worker", "git-coder", WS, Some(&t.coord.id));
        let mut request = PatchTaskRequest::new(as_session(&git_worker));
        request.pr_url = Some(Some("https://github.com/example/repo/pull/1".into()));
        forbidden(t.hub.patch_task(&task.id, None, &request));
        t.hub.add_task_event(&task.id, None, &TaskEventRequest {
            actor: t.coordinator(), kind: TaskEventKind::WorkerStarted, body: String::new(),
            meta: serde_json::json!({ "worker": git_worker.external_id, "skill": "git-coder" }),
        }).unwrap();
        forbidden(t.hub.patch_task(&other_task.id, None, &request));
        let updated = t.hub.patch_task(&task.id, None, &request).unwrap();
        assert_eq!(updated.pr_url.as_deref(), Some("https://github.com/example/repo/pull/1"));
        request.details = Some("not allowed".into());
        forbidden(t.hub.patch_task(&task.id, None, &request));
        request.details = None;
        request.pr_url = Some(Some("https://github.com/example/repo/pull/2".into()));
        assert!(t.hub.patch_task(&task.id, None, &request).is_err());
        request.pr_url = Some(None);
        forbidden(t.hub.patch_task(&task.id, None, &request));
    }

    #[test]
    fn task_git_worker_replaces_only_the_bound_github_creation_shortcut() {
        let t = team();
        let task = t.user_move(&t.working("open task PR"), ToMerge);
        let worker = session(&t.hub, "shortcut-worker", "git-coder", WS, Some(&t.coord.id));
        t.hub.add_task_event(&task.id, None, &TaskEventRequest {
            actor: t.coordinator(), kind: TaskEventKind::WorkerStarted, body: String::new(),
            meta: serde_json::json!({ "worker": worker.external_id, "skill": "git-coder" }),
        }).unwrap();
        t.hub.db.board(|b| b.bind_task_merge_branch(&task, "jgt/jgt-154", &Default::default(), None)).unwrap();

        let mut patch = PatchTaskRequest::new(t.coordinator());
        let mut registration = PatchTaskRequest::new(as_session(&worker));
        let actual = "https://github.com/example/repo/pull/81";
        registration.pr_url = Some(Some(actual.into()));
        for stale in [
            "https://github.com/example/repo/pull/new/jgt/jgt-999",
            "https://github.com/example/other/pull/new/jgt/jgt-154",
            "https://example.org/example/repo/pull/new/jgt/jgt-154",
            "https://github.com/example/repo/pull/80",
        ] {
            patch.pr_url = Some(Some(stale.into()));
            t.hub.patch_task(&task.id, None, &patch).unwrap();
            assert!(matches!(t.hub.patch_task(&task.id, None, &registration), Err(HubError::Conflict(_))));
            assert_eq!(t.get(&task).pr_url.as_deref(), Some(stale));
        }

        let shortcut = "https://github.com/example/repo/pull/new/jgt/jgt-154";
        patch.pr_url = Some(Some(shortcut.into()));
        t.hub.patch_task(&task.id, None, &patch).unwrap();
        registration.pr_url = Some(Some("https://github.com/example/repo/pull/81/files".into()));
        assert!(matches!(t.hub.patch_task(&task.id, None, &registration), Err(HubError::Conflict(_))));
        assert_eq!(t.get(&task).pr_url.as_deref(), Some(shortcut));
        registration.pr_url = Some(Some(actual.into()));
        for _ in 0..2 {
            let updated = t.hub.patch_task(&task.id, None, &registration).unwrap();
            assert_eq!(updated.pr_url.as_deref(), Some(actual));
            assert_eq!(t.get(&task).pr_url.as_deref(), Some(actual));
        }
    }

    #[test]
    fn only_the_workspace_coordinator_acts_as_coordinator() {
        let t = team();
        let elsewhere = session(
            &t.hub,
            "coord2",
            jgt_core::COORDINATOR,
            "/tmp/jgt-board-test/other",
            None,
        );
        forbidden(t.create(as_session(&elsewhere), "x", None));

        let no_role = t
            .hub
            .register(&RegisterRequest {
                harness: Harness::ClaudeCode,
                external_id: "no-role-sess".into(),
                cwd: Some(WS.into()),
                title: Some("no-role-sess".into()),
                pid: None,
                transcript_path: None,
                source: Some("startup".into()),
                role: None,
                parent: None,
                token: None,
            })
            .unwrap();
        let err = t.create(as_session(&no_role), "x", None).unwrap_err();
        match err {
            HubError::Forbidden(msg) => {
                assert_eq!(
                    msg,
                    "this Claude Code session has no jg-team-dev role (JGT_ROLE was not set when it started). Run jg-team-dev claim-coordinator, or restart it with jg-team-dev start."
                );
            }
            other => panic!("expected Forbidden, got {other:?}"),
        }
        // A trailing slash in the Coordinator's folder still matches.
        let hub = hub();
        let coord = session(&hub, "c", jgt_core::COORDINATOR, &format!("{WS}/"), None);
        let req = CreateTaskRequest {
            actor: as_session(&coord),
            workspace: WS.into(),
            title: "ok".into(),
            description: String::new(),
            priority: None,
            status: None,
            parent_id: None,
            depends_on: Vec::new(),
        };
        hub.create_task(&req).unwrap();
        // Coordinator without trailing slash matching workspace with trailing slash.
        let coord2 = session(
            &hub,
            "c2",
            jgt_core::COORDINATOR,
            "/tmp/jgt-board-test/no-slash",
            None,
        );
        let req2 = CreateTaskRequest {
            actor: as_session(&coord2),
            workspace: "/tmp/jgt-board-test/no-slash/".into(),
            title: "ok2".into(),
            description: String::new(),
            priority: None,
            status: None,
            parent_id: None,
            depends_on: Vec::new(),
        };
        hub.create_task(&req2).unwrap();
        assert_eq!(
            hub.db
                .current_coordinator("/tmp/jgt-board-test/no-slash/")
                .unwrap()
                .unwrap()
                .id,
            coord2.id
        );
        assert_eq!(
            hub.db
                .current_coordinator("/tmp/jgt-board-test/no-slash")
                .unwrap()
                .unwrap()
                .id,
            coord2.id
        );
        // Retired (ended) Coordinators are refused.
        hub.end(
            &coord.id,
            &EndRequest {
                reason: format!("{}: reset", jgt_core::RETIRED),
                gone: true,
            },
        )
        .unwrap();
        forbidden(hub.create_task(&req));
    }

    #[test]
    fn coordinator_creates_only_in_backlog() {
        let t = team();
        forbidden(t.create(t.coordinator(), "queued", Some(OnQueue)));
        let task = t.create(t.coordinator(), "from the planner", None).unwrap();
        assert_eq!(task.status, Backlog);
        assert_eq!(
            t.events(&task)[0].actor,
            Actor::Coordinator {
                session: t.coord.id.clone()
            }
        );
        bad_request(t.create(ActorRequest::User, "straight to work", Some(Working)));
    }

    #[test]
    fn coordinator_queues_only_subtasks_of_user_queued_tasks() {
        let t = team();
        // A task the user wrote but did not queue.
        let own = t.create(ActorRequest::User, "the user's", None).unwrap();
        conflict(t.mv(&own, OnQueue));

        let subtask = |parent: &Task| {
            t.hub
                .create_task(&CreateTaskRequest {
                    actor: t.coordinator(),
                    workspace: WS.into(),
                    title: "part".into(),
                    description: String::new(),
                    priority: None,
                    status: None,
                    parent_id: Some(parent.key.clone()),
                    depends_on: Vec::new(),
                })
                .unwrap()
        };
        // Parent not queued by the user: refused.
        let sub = subtask(&own);
        assert_eq!(sub.parent_id.as_deref(), Some(own.id.as_str()));
        conflict(t.mv(&sub, OnQueue));
        // Parent queued by the user and in progress: allowed.
        let big = t.working("big");
        let sub = subtask(&big);
        assert_eq!(t.mv(&sub, OnQueue).unwrap().status, OnQueue);
        // A parent created straight into On Queue by the user counts too.
        let queued = t
            .create(ActorRequest::User, "queued at once", Some(OnQueue))
            .unwrap();
        let sub = subtask(&queued);
        t.mv(&sub, OnQueue).unwrap();
    }

    #[test]
    fn queued_task_cannot_start_until_its_prerequisite_is_done() {
        let t = team();
        let prerequisite = t.queued("Fix sword registration");
        let dependent = t.hub.create_task(&CreateTaskRequest {
            actor: ActorRequest::User,
            workspace: WS.into(),
            title: "Verify merchant hand-in".into(),
            description: String::new(),
            priority: None,
            status: Some(OnQueue),
            parent_id: None,
            depends_on: vec![prerequisite.key.clone()],
        }).unwrap();
        assert_eq!(dependent.blocked_by, [prerequisite.key.clone()]);
        assert!(matches!(t.mv(&dependent, Working), Err(HubError::Conflict(reason)) if reason.contains(&prerequisite.key)));

        let mut patch = PatchTaskRequest::new(t.coordinator());
        patch.depends_on = Some(vec![dependent.key.clone()]);
        assert!(matches!(t.hub.patch_task(&prerequisite.id, None, &patch), Err(HubError::Conflict(reason)) if reason.contains("cycle")));
        assert!(t.get(&prerequisite).depends_on.is_empty());
        assert!(matches!(t.hub.delete_task(&prerequisite.id, None, &ActorRequest::User), Err(HubError::Conflict(_))));

        t.mv(&prerequisite, Working).unwrap();
        t.user_move(&prerequisite, Done);
        assert!(t.get(&dependent).blocked_by.is_empty());
        assert_eq!(t.mv(&dependent, Working).unwrap().status, Working);
    }

    #[test]
    fn discovered_prerequisite_releases_and_reacquires_one_wip_slot() {
        let t = team();
        let dependent = t.working("Merchant house");
        let prerequisite = t.queued("Sword registration");
        assert!(matches!(t.mv(&prerequisite, Working), Err(HubError::Conflict(reason)) if reason.contains("WIP")));
        let mut patch = PatchTaskRequest::new(t.coordinator());
        patch.run_id = Some("house-run".into());
        patch.worktree = Some("house-worktree".into());
        t.hub.patch_task(&dependent.id, None, &patch).unwrap();

        let mut pause = PatchTaskRequest::new(t.coordinator());
        pause.depends_on = Some(vec![prerequisite.key.clone()]);
        assert!(t.hub.patch_task(&dependent.id, None, &pause).is_err());
        assert!(t.get(&dependent).depends_on.is_empty(), "the incomplete patch rolled back");
        pause.dependency_paused = Some(true);
        let paused = t.hub.patch_task(&dependent.id, None, &pause).unwrap();
        assert!(paused.dependency_paused);
        assert_eq!(paused.status, Working);
        assert_eq!(paused.run_id.as_deref(), Some("house-run"));
        assert_eq!(paused.worktree.as_deref(), Some("house-worktree"));
        assert_eq!(paused.snapshot_round(), dependent.snapshot_round());
        assert!(t.mv(&dependent, Testing).is_err());
        assert_eq!(t.mv(&prerequisite, Working).unwrap().status, Working);

        let mut resume = PatchTaskRequest::new(t.coordinator());
        resume.dependency_paused = Some(false);
        assert!(t.hub.patch_task(&dependent.id, None, &resume).is_err());
        t.user_move(&prerequisite, Done);
        assert!(t.get(&dependent).blocked_by.is_empty());
        assert!(t.get(&dependent).dependency_paused, "completion does not silently acquire WIP");
        let other = t.working("Unrelated active task");
        assert!(matches!(t.hub.patch_task(&dependent.id, None, &resume), Err(HubError::Conflict(reason)) if reason.contains("WIP")));
        t.user_move(&other, Done);
        let resumed = t.hub.patch_task(&dependent.id, None, &resume).unwrap();
        assert!(!resumed.dependency_paused);
        assert_eq!(resumed.status, Working);
        assert_eq!(resumed.run_id, paused.run_id);
        assert_eq!(resumed.worktree, paused.worktree);
    }

    #[test]
    fn wip_limit_blocks_a_second_task() {
        let t = team();
        let first = t.working("first");
        assert_eq!(first.status, Working);
        let second = t.queued("second");
        let why = conflict(t.mv(&second, Working));
        assert!(why.contains("WIP"), "{why}");
        // Once the first is done, the second may start.
        t.pass(&first, ReviewDecision::Approved, vec![]);
        t.mv(&first, Done).unwrap();
        t.mv(&second, Working).unwrap();
        // A higher limit lets two run at once.
        let mut config = Config::default();
        config.notifications.enabled = false;
        config.git.auto_commit = true;
        config.git.auto_push = true;
        config.git.auto_open_pr = true;
        config.git.auto_merge_pr = true;
        config.team.wip_limit = 2;
        *t.hub.config.write().unwrap() = config;
        let third = t.queued("third");
        t.mv(&third, Working).unwrap();
        conflict(t.mv(&t.queued("fourth"), Working));
    }

    #[test]
    fn testing_to_review_needs_a_green_test() {
        let t = team();
        let task = t.working("x");
        t.mv(&task, Testing).unwrap();
        conflict(t.mv(&task, Review));
        conflict(t.mv(&task, Working));
        t.test(&task, TestStatus::Pass).unwrap();
        conflict(t.mv(&task, Working));
        assert_eq!(t.mv(&task, Review).unwrap().status, Review);
        // Results only go to the matching column.
        conflict(t.test(&task, TestStatus::Pass));
    }

    #[test]
    fn a_red_test_has_no_automatic_fix_round() {
        let t = team();
        let task = t.working("x");
        t.mv(&task, Testing).unwrap();
        t.test(&task, TestStatus::Fail).unwrap();
        conflict(t.mv(&task, Review));
        conflict(t.mv(&task, Done));
        assert!(conflict(t.mv(&task, Working)).contains("no automatic fix round"));
        let back = t.user_move(&task, Working);
        assert_eq!(back.review_rounds, 0, "retesting does not create a review round");
        assert_eq!(
            back.test_result.map(|r| r.status),
            Some(TestStatus::Fail),
            "the coder sees the failures"
        );
        let task = t.mv(&task, Testing).unwrap();
        assert_eq!(task.test_result, None, "a new pass starts without a test");
        // Red again: still no automatic fix, the user decides.
        t.test(&task, TestStatus::Fail).unwrap();
        assert!(conflict(t.mv(&task, Working)).contains("no automatic fix round"));
        conflict(t.mv(&task, Review));
        conflict(t.mv(&task, Done));
    }

    #[test]
    fn done_needs_green_test_and_approved_review() {
        let t = team();
        let task = t.working("x");
        conflict(t.mv(&task, Done));
        t.mv(&task, Testing).unwrap();
        t.test(&task, TestStatus::Pass).unwrap();
        conflict(t.mv(&task, Done));
        t.mv(&task, Review).unwrap();
        // No review yet.
        assert!(conflict(t.mv(&task, Done)).contains("K6"));
        // Changes requested in round 1.
        t.review(&task, ReviewDecision::Changes, vec![high()])
            .unwrap();
        assert!(conflict(t.mv(&task, Done)).contains("the reviewer requested changes"));
        assert!(conflict(t.mv(&task, Working)).contains("no automatic fix round"));
        let task = t.user_move(&task, Working);
        assert_eq!(task.review_rounds, 1);
        assert_eq!(
            task.test_result, None,
            "the green test of the old pass is gone"
        );
        t.mv(&task, Testing).unwrap();
        t.mv(&task, Working).unwrap_err();
        t.test(&task, TestStatus::Pass).unwrap();
        let task = t.mv(&task, Review).unwrap();
        assert_eq!(task.review_result, None, "the old review is gone");
        let history = t.get(&task).review_history;
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].decision, ReviewDecision::Changes);
        assert_eq!(history[0].findings.len(), 1);
        let task = t
            .review(&task, ReviewDecision::Approved, vec![minor()])
            .unwrap();
        assert_eq!(task.review_result.as_ref().map(|r| r.round), Some(2));
        // Approved at round 2 is accepted directly.
        let done = t.mv(&task, Done).unwrap();
        assert_eq!(done.status, Done);
        assert!(done.done_at.is_some());
        // Done is final for the team.
        conflict(t.mv(&done, OnQueue));
        // The approved review's minor note goes to a follow-up.
        assert_eq!(t.hub.tasks(WS, false).unwrap().len(), 2);
    }

    #[test]
    fn an_approved_review_with_notes_leaves_a_follow_up() {
        let t = team();
        let task = t.working("feature");
        let task = t.pass(&task, ReviewDecision::Approved, vec![minor()]);
        t.mv(&task, Done).unwrap();
        let follow = t
            .hub
            .tasks(WS, false)
            .unwrap()
            .into_iter()
            .find(|x| x.id != task.id)
            .unwrap();
        assert_eq!(
            (follow.status, follow.parent_id.as_deref()),
            (Backlog, Some(task.id.as_str()))
        );
        assert!(
            follow.description.contains("review round 1"),
            "{}",
            follow.description
        );
        assert!(follow.description.contains("a problem — fix it"));
        // A clean approval leaves none.
        let clean = t.working("clean");
        let clean = t.pass(&clean, ReviewDecision::Approved, vec![]);
        t.mv(&clean, Done).unwrap();
        assert_eq!(t.hub.tasks(WS, false).unwrap().len(), 3);
    }

    #[test]
    fn a_patch_keeps_what_a_move_wrote() {
        let t = team();
        let task = t.working("feature");
        let task = t.pass(&task, ReviewDecision::Changes, vec![high()]);
        // A PATCH that read the task in Review writes after the Review → Working move: only the
        // columns it changes are written, so the move's rounds and cleared test survive.
        let mut stale = t.get(&task);
        stale.details = Some("plan".into());
        let moved = t.user_move(&task, Working);
        assert_eq!(
            (moved.review_rounds, moved.test_result.is_none()),
            (1, true)
        );
        t.hub
            .db
            .board::<_, rusqlite::Error>(|b| {
                b.set_columns(&stale.id, &[("details", &stale.details)])
            })
            .unwrap();
        let task = t.get(&task);
        assert_eq!(task.details.as_deref(), Some("plan"));
        assert_eq!(
            (task.review_rounds, task.test_result.is_none(), task.status),
            (1, true, Working)
        );
        assert_eq!(task.review_result, moved.review_result);

        let mut req = PatchTaskRequest::new(t.coordinator());
        req.details = Some("plan 2".into());
        req.run_id = Some("run".into());
        let task = t.hub.patch_task(&task.id, None, &req).unwrap();
        assert_eq!(
            (task.details.as_deref(), task.run_id.as_deref()),
            (Some("plan 2"), Some("run"))
        );
        assert_eq!(
            (
                task.review_rounds,
                task.round_limit,
                task.test_result.is_none()
            ),
            (1, 3, true)
        );
        assert_eq!(task.review_result, moved.review_result);
    }

    #[test]
    fn a_green_test_does_not_survive_a_return_to_working() {
        let t = team();
        let task = t.working("x");
        t.mv(&task, Testing).unwrap();
        t.test(&task, TestStatus::Pass).unwrap();
        // The user sends it back and on to Review, skipping the test.
        let back = t.user_move(&task, Working);
        assert_eq!(back.test_result, None);
        t.user_move(&task, Review);
        t.review(&task, ReviewDecision::Approved, vec![]).unwrap();
        assert!(conflict(t.mv(&task, Done)).contains("green test"));
        // An approved review does not survive either.
        let back = t.user_move(&task, Working);
        assert_eq!((back.test_result, back.review_result), (None, None));
    }

    #[test]
    fn a_green_test_does_not_survive_a_move_to_backlog() {
        let t = team();
        let task = t.working("feature");
        t.mv(&task, Testing).unwrap();
        t.test(&task, TestStatus::Pass).unwrap();
        let task = t.mv(&task, Review).unwrap();
        assert_eq!(
            task.test_result.as_ref().map(|r| r.status),
            Some(TestStatus::Pass)
        );
        let task = t.user_move(&task, Backlog);
        // The user sends it straight to Review: the old green test is not this pass's test.
        let review = t.user_move(&task, Review);
        assert_eq!(review.test_result, None);
        t.review(&task, ReviewDecision::Approved, vec![]).unwrap();
        assert!(conflict(t.mv(&task, Done)).contains("green test"));
    }

    #[test]
    fn a_patch_and_a_move_at_the_same_time_keep_both() {
        for _ in 0..10 {
            let t = team();
            let task = t.working("feature");
            let task = t.pass(&task, ReviewDecision::Changes, vec![high()]);
            let barrier = std::sync::Barrier::new(2);
            let (moved, patched) = std::thread::scope(|s| {
                let mv = s.spawn(|| {
                    barrier.wait();
                    t.user_mv_full(&task, Working)
                });
                let patch = s.spawn(|| {
                    barrier.wait();
                    let mut req = PatchTaskRequest::new(t.coordinator());
                    req.details = Some("plan".into());
                    req.run_id = Some("run".into());
                    t.hub.patch_task(&task.id, None, &req)
                });
                (mv.join().unwrap(), patch.join().unwrap())
            });
            let moved = moved.unwrap().task;
            patched.unwrap();
            let task = t.get(&task);
            assert_eq!(
                (task.status, task.review_rounds, task.round_limit),
                (Working, 1, 3)
            );
            assert_eq!(task.test_result, None);
            assert_eq!(task.review_result, moved.review_result);
            assert_eq!(
                task.review_result.as_ref().map(|r| r.decision),
                Some(ReviewDecision::Changes)
            );
            assert_eq!(
                (task.details.as_deref(), task.run_id.as_deref()),
                (Some("plan"), Some("run"))
            );
        }
    }

    #[test]
    fn review_scope_validation_and_persistence() {
        use jgt_core::{ReviewScope, ReviewScopeKind};
        let folder = temp_project("review-scope");
        let db_path = folder.join("board.db");
        let t = team_with_host_verifier_in(WS, &folder, &db_path);
        let task = t.working("scoped review");
        t.mv(&task, Testing).unwrap();
        t.test(&task, TestStatus::Pass).unwrap();
        t.mv(&task, Review).unwrap();
        let record = |scope| t.hub.record_results(&task.id, None, &ResultRequest {
            actor: t.coordinator(), test: None,
            review: Some(ReviewResultInput { decision: ReviewDecision::Approved,
                worker: t.reviewer.id.clone(), findings: vec![], scope: Some(scope) }),
        });
        for kind in [ReviewScopeKind::Limited, ReviewScopeKind::FixOnly] {
            bad_request(record(ReviewScope { kind: kind.clone(), reviewed: " ".into(), limitations: "not reviewed".into() }));
            bad_request(record(ReviewScope { kind, reviewed: "fixes".into(), limitations: " ".into() }));
        }
        assert!(t.get(&task).review_result.is_none());
        let scope = ReviewScope { kind: ReviewScopeKind::FixOnly, reviewed: "fixes since abc".into(), limitations: "other changes not reviewed".into() };
        assert_eq!(record(scope.clone()).unwrap().review_result.unwrap().scope, Some(scope.clone()));
        drop(t);
        let db = Db::open(&db_path).unwrap();
        let reopened = db.board(|b| b.task(&task.id)).unwrap().unwrap();
        assert_eq!(reopened.review_result.unwrap().scope, Some(scope.clone()));
        let history = db.board(|b| b.review_history(&task.id)).unwrap();
        assert_eq!(history[0].scope, Some(scope));
        drop(db);
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn review_findings_need_critical_flag_and_category() {
        let t = team();
        let task = t.working("x");
        t.mv(&task, Testing).unwrap();
        t.test(&task, TestStatus::Pass).unwrap();
        t.mv(&task, Review).unwrap();
        bad_request(t.review(&task, ReviewDecision::Changes, vec![finding(None, None)]));
        bad_request(t.review(
            &task,
            ReviewDecision::Changes,
            vec![finding(Some(true), None)],
        ));
        bad_request(t.review(&task, ReviewDecision::Approved, vec![critical()]));
        bad_request(t.review(&task, ReviewDecision::Approved, vec![high()]));
        bad_request(t.review(&task, ReviewDecision::Changes, vec![]));
        // Findings that are neither critical nor high never start a fix round (E4).
        bad_request(t.review(&task, ReviewDecision::Changes, vec![minor()]));
        let task = t
            .review(
                &task,
                ReviewDecision::Changes,
                vec![critical(), high(), minor()],
            )
            .unwrap();
        let review = task.review_result.unwrap();
        assert_eq!(review.round, 1);
        assert_eq!(review.findings[0].category, Some(FindingCategory::Security));
        assert!(review.has_critical());
        // Each finding is stored with one of the three severities.
        let levels: Vec<&str> = review
            .findings
            .iter()
            .map(|f| f.severity.as_deref().unwrap())
            .collect();
        assert_eq!(levels, ["critical", "high", "other"]);
    }

    #[test]
    fn review_result_worker_must_be_a_reviewer_of_this_coordinator() {
        let t = team();
        let task = t.working("x");
        t.mv(&task, Testing).unwrap();
        // The reviewer is not a coder.
        bad_request(t.hub.record_results(
            &task.id,
            None,
            &ResultRequest {
            actor: t.coordinator(),
            test: Some(TestResultInput {
                status: TestStatus::Pass,
                worker: t.reviewer.id.clone(),
                summary: String::new(),
                failures: vec![],
            }),
            review: None,
            },
        ));
        t.test(&task, TestStatus::Pass).unwrap();
        t.mv(&task, Review).unwrap();
        let other = session(
            &t.hub,
            "coord2",
            jgt_core::COORDINATOR,
            "/tmp/jgt-board-test/other",
            None,
        );
        let stranger = session(&t.hub, "r2", "reviewer", WS, Some(&other.id));
        for worker in [&t.coder, &stranger] {
            bad_request(t.hub.record_results(
                &task.id,
                None,
                &ResultRequest {
                actor: t.coordinator(),
                test: None,
                review: Some(ReviewResultInput {
                    scope: None,
                    decision: ReviewDecision::Approved,
                    worker: worker.id.clone(),
                    findings: vec![],
                }),
                },
            ));
        }
        t.review(&task, ReviewDecision::Approved, vec![]).unwrap();
    }

    #[test]
    fn worker_id_exact_and_prefix_lookups() {
        let hub = hub();
        jgt_core::registry::set_team_type(hub.data_dir(), std::path::Path::new(WS), TeamType::Default).unwrap();
        let coord = session_with_id(
            &hub,
            "01ARZ3NDEK0000000000000001",
            "coord",
            jgt_core::COORDINATOR,
            WS,
            None,
        );
        let coder = session_with_id(
            &hub,
            "01BRZ3NDEK0000000000000002",
            "coder",
            "coder",
            WS,
            Some(&coord.id),
        );
        let reviewer = session_with_id(
            &hub,
            "01CRZ3NDEK0000000000000003",
            "reviewer",
            "reviewer",
            WS,
            Some(&coord.id),
        );
        let t = Team {
            hub,
            coord,
            coder,
            reviewer,
            ws: WS.into(),
        };
        let task = t.working("task1");
        t.mv(&task, Testing).unwrap();

        // 1. Exact id works for test result (and stores full id)
        let res = t
            .hub
            .record_results(
                &task.id,
                None,
                &ResultRequest {
            actor: t.coordinator(),
            test: Some(TestResultInput {
                status: TestStatus::Pass,
                worker: t.coder.id.clone(),
                summary: "tests pass".into(),
                failures: vec![],
            }),
            review: None,
                },
            )
            .unwrap();
        assert_eq!(res.test_result.as_ref().unwrap().worker, t.coder.id);

        // Move to Review
        t.mv(&task, Review).unwrap();

        // 1. Exact id works for review result (and stores full id)
        let res = t
            .hub
            .record_results(
                &task.id,
                None,
                &ResultRequest {
            actor: t.coordinator(),
            test: None,
            review: Some(ReviewResultInput {
                scope: None,
                decision: ReviewDecision::Approved,
                worker: t.reviewer.id.clone(),
                findings: vec![],
            }),
                },
            )
            .unwrap();
        assert_eq!(res.review_result.as_ref().unwrap().worker, t.reviewer.id);
        t.mv(&task, Done).unwrap();

        // 2. 10-char prefix works for test result, and stores full id
        let task2 = t.working("task2");
        t.mv(&task2, Testing).unwrap();
        let coder_prefix = &t.coder.id[..10];
        let res = t
            .hub
            .record_results(
                &task2.id,
                None,
                &ResultRequest {
            actor: t.coordinator(),
            test: Some(TestResultInput {
                status: TestStatus::Pass,
                worker: coder_prefix.to_string(),
                summary: "tests pass prefix".into(),
                failures: vec![],
            }),
            review: None,
                },
            )
            .unwrap();
        assert_eq!(res.test_result.as_ref().unwrap().worker, t.coder.id);

        // Verify task events also store the resolved full id
        let events = t.events(&task2);
        let test_event = events
            .iter()
            .find(|e| e.kind == TaskEventKind::TestResult)
            .unwrap();
        assert_eq!(test_event.meta["worker"], t.coder.id);

        // 2. 10-char prefix works for review result, and stores full id
        t.mv(&task2, Review).unwrap();
        let reviewer_prefix = &t.reviewer.id[..10];
        let res = t
            .hub
            .record_results(
                &task2.id,
                None,
                &ResultRequest {
            actor: t.coordinator(),
            test: None,
            review: Some(ReviewResultInput {
                scope: None,
                decision: ReviewDecision::Approved,
                worker: reviewer_prefix.to_string(),
                findings: vec![],
            }),
                },
            )
            .unwrap();
        assert_eq!(res.review_result.as_ref().unwrap().worker, t.reviewer.id);

        let events = t.events(&task2);
        let review_event = events
            .iter()
            .find(|e| e.kind == TaskEventKind::ReviewResult)
            .unwrap();
        assert_eq!(review_event.meta["worker"], t.reviewer.id);
        t.mv(&task2, Done).unwrap();

        // 3. Ambiguous prefix rejected (two sessions sharing a prefix)
        let shared_prefix = &t.reviewer.id[..10];
        let fake_reviewer_id = format!("{shared_prefix}9999999999999999");
        session_with_id(
            &t.hub,
            &fake_reviewer_id,
            "rev2",
            "reviewer",
            WS,
            Some(&t.coord.id),
        );

        let task3 = t.working("task3");
        t.mv(&task3, Testing).unwrap();
        t.test(&task3, TestStatus::Pass).unwrap();
        t.mv(&task3, Review).unwrap();

        let err = t
            .hub
            .record_results(
                &task3.id,
                None,
                &ResultRequest {
            actor: t.coordinator(),
            test: None,
            review: Some(ReviewResultInput {
                scope: None,
                decision: ReviewDecision::Approved,
                worker: shared_prefix.to_string(),
                findings: vec![],
            }),
                },
            )
            .unwrap_err();
        match err {
            HubError::BadRequest(msg) => {
                assert!(
                    msg.contains("2 sessions match"),
                    "unexpected message: {msg}"
                );
                assert!(msg.contains(shared_prefix), "unexpected message: {msg}");
                assert!(msg.contains(&fake_reviewer_id), "unexpected message: {msg}");
                assert!(msg.contains(&t.reviewer.id), "unexpected message: {msg}");
            }
            other => panic!("expected BadRequest, got {other:?}"),
        }

        // 4. Unknown id gives the hint
        let err = t
            .hub
            .record_results(
                &task3.id,
                None,
                &ResultRequest {
            actor: t.coordinator(),
            test: None,
            review: Some(ReviewResultInput {
                scope: None,
                decision: ReviewDecision::Approved,
                worker: "01UNKNOWN000000000".to_string(),
                findings: vec![],
            }),
                },
            )
            .unwrap_err();
        match err {
            HubError::BadRequest(msg) => {
                assert!(
                    msg.contains("use the full session id (26 chars, `jg-team-dev sessions`)"),
                    "unexpected message: {msg}"
                );
            }
            other => panic!("expected BadRequest, got {other:?}"),
        }

        // Short unknown id (< 8 chars) also gives the hint
        let err_short = t
            .hub
            .record_results(
                &task3.id,
                None,
                &ResultRequest {
            actor: t.coordinator(),
            test: None,
            review: Some(ReviewResultInput {
                scope: None,
                decision: ReviewDecision::Approved,
                worker: "short".to_string(),
                findings: vec![],
            }),
                },
            )
            .unwrap_err();
        match err_short {
            HubError::BadRequest(msg) => {
                assert!(
                    msg.contains("use the full session id (26 chars, `jg-team-dev sessions`)"),
                    "unexpected message: {msg}"
                );
            }
            other => panic!("expected BadRequest, got {other:?}"),
        }

        // 5. A prefix of a session started by ANOTHER Coordinator is still rejected
        let other_coord = session_with_id(
            &t.hub,
            "01DRZ3NDEK0000000000000004",
            "coord_other",
            jgt_core::COORDINATOR,
            "/tmp/jgt-board-test/other_ws",
            None,
        );
        let stranger = session_with_id(
            &t.hub,
            "01ERZ3NDEK0000000000000005",
            "stranger_rev",
            "reviewer",
            WS,
            Some(&other_coord.id),
        );
        let stranger_prefix = &stranger.id[..10];

        let err_stranger = t
            .hub
            .record_results(
                &task3.id,
                None,
                &ResultRequest {
            actor: t.coordinator(),
            test: None,
            review: Some(ReviewResultInput {
                scope: None,
                decision: ReviewDecision::Approved,
                worker: stranger_prefix.to_string(),
                findings: vec![],
            }),
                },
            )
            .unwrap_err();
        match err_stranger {
            HubError::BadRequest(msg) => {
                assert!(
                    msg.contains("was not started by this Coordinator"),
                    "unexpected message: {msg}"
                );
            }
            other => panic!("expected BadRequest, got {other:?}"),
        }
    }

    #[test]
    fn a_clean_first_verification_goes_straight_to_done() {
        let t = team();
        let task = t.working("feature");
        let task = t.pass(&task, ReviewDecision::Approved, vec![minor(), minor()]);
        let done = t.mv(&task, Done).unwrap();
        assert_eq!(done.status, Done);
        let follow = t
            .hub
            .tasks(WS, false)
            .unwrap()
            .into_iter()
            .find(|x| x.id != task.id)
            .unwrap();
        assert_eq!(follow.status, Backlog);
        assert_eq!(follow.parent_id.as_deref(), Some(task.id.as_str()));
        assert_eq!(follow.title, "Follow-up: feature");
        assert!(follow.description.contains("a problem — fix it"));
        assert!(
            t.events(&task)
                .iter()
                .any(|e| e.kind == TaskEventKind::FollowUp && e.body.contains(&follow.key))
        );
        assert!(
            t.events(&follow)
                .iter()
                .any(|e| e.kind == TaskEventKind::FollowUp && e.actor == Actor::Hub)
        );
    }

    #[test]
    fn changes_review_refused_for_team_done_user_move_creates_high_follow_up() {
        let t = team();
        let task = t.working("feature");
        let first = t.pass(&task, ReviewDecision::Changes, vec![critical(), minor()]);
        assert!(!first.fix_round_left());
        // No further automatic fix round.
        assert!(conflict(t.mv(&task, Working)).contains("no automatic fix round"));
        // Team move to Done refused.
        assert!(conflict(t.mv(&task, Done)).contains("the reviewer requested changes"));
        // Accepted for Done by user move even with changes requested.
        let done = t.user_move(&task, Done);
        assert_eq!(done.status, Done);
        assert!(done.done_at.is_some());
        let follow = t
            .hub
            .tasks(WS, false)
            .unwrap()
            .into_iter()
            .find(|x| x.id != task.id)
            .unwrap();
        assert_eq!(follow.status, Backlog);
        assert_eq!(follow.priority, TaskPriority::High);
        assert_eq!(follow.parent_id.as_deref(), Some(task.id.as_str()));
        assert!(follow.description.contains("a problem"));
        assert!(
            t.events(&task)
                .iter()
                .any(|e| e.kind == TaskEventKind::FollowUp && e.body.contains(&follow.key))
        );
    }

    #[test]
    fn follow_up_priority_high_with_one_high_three_medium_one_low() {
        let t = team();
        let task = t.working("feature");
        let findings = vec![
            high(),
            medium_finding(),
            medium_finding(),
            medium_finding(),
            low_finding(),
        ];
        t.pass(&task, ReviewDecision::Changes, findings);
        let done = t.user_move(&task, Done);
        assert_eq!(done.status, Done);
        let follow = t
            .hub
            .tasks(WS, false)
            .unwrap()
            .into_iter()
            .find(|x| x.id != task.id)
            .unwrap();
        assert_eq!(follow.priority, TaskPriority::High);
        assert_eq!(follow.status, Backlog);
        assert_eq!(follow.parent_id.as_deref(), Some(task.id.as_str()));
    }

    #[test]
    fn follow_up_priority_normal_with_one_medium_ten_low() {
        let t = team();
        let task = t.working("feature");
        let mut findings = vec![medium_finding()];
        for _ in 0..10 {
            findings.push(low_finding());
        }
        t.pass(&task, ReviewDecision::Approved, findings);
        let done = t.mv(&task, Done).unwrap();
        assert_eq!(done.status, Done);
        let follow = t
            .hub
            .tasks(WS, false)
            .unwrap()
            .into_iter()
            .find(|x| x.id != task.id)
            .unwrap();
        assert_eq!(follow.priority, TaskPriority::Normal);
        assert_eq!(follow.status, Backlog);
        assert_eq!(follow.parent_id.as_deref(), Some(task.id.as_str()));
    }

    #[test]
    fn follow_up_priority_normal_with_medium_and_low_findings() {
        let t = team();
        let task = t.working("feature");
        let task = t.pass(
            &task,
            ReviewDecision::Approved,
            vec![medium_finding(), low_finding()],
        );
        let done = t.mv(&task, Done).unwrap();
        assert_eq!(done.status, Done);
        let follow = t
            .hub
            .tasks(WS, false)
            .unwrap()
            .into_iter()
            .find(|x| x.id != task.id)
            .unwrap();
        assert_eq!(follow.priority, TaskPriority::Normal);
        assert_eq!(follow.status, Backlog);
        assert_eq!(follow.parent_id.as_deref(), Some(task.id.as_str()));
    }

    #[test]
    fn follow_up_priority_low_with_only_low_findings() {
        let t = team();
        let task = t.working("feature");
        let task = t.pass(
            &task,
            ReviewDecision::Approved,
            vec![low_finding(), low_finding()],
        );
        let done = t.mv(&task, Done).unwrap();
        assert_eq!(done.status, Done);
        let follow = t
            .hub
            .tasks(WS, false)
            .unwrap()
            .into_iter()
            .find(|x| x.id != task.id)
            .unwrap();
        assert_eq!(follow.priority, TaskPriority::Low);
        assert_eq!(follow.status, Backlog);
        assert_eq!(follow.parent_id.as_deref(), Some(task.id.as_str()));
    }

    #[test]
    fn round_1_changes_with_critical_finding_refuses_done() {
        let t = team();
        let task = t.working("feature");
        let first = t.pass(&task, ReviewDecision::Changes, vec![critical()]);
        assert!(!first.fix_round_left());
        let err = conflict(t.mv(&task, Done));
        assert!(
            err.contains("the reviewer requested changes"),
            "expected requested changes refusal, got {err}"
        );
    }

    #[test]
    fn approved_at_round_2_moves_to_done() {
        let t = team();
        let task = t.working("feature");
        t.pass(&task, ReviewDecision::Changes, vec![high()]);
        assert!(conflict(t.mv(&task, Working)).contains("no automatic fix round"));
        let task = t.user_move(&task, Working);
        let second = t.pass(&task, ReviewDecision::Approved, vec![]);
        assert_eq!(second.review_result.as_ref().map(|r| r.round), Some(2));
        let done = t.mv(&task, Done).unwrap();
        assert_eq!(done.status, Done);
        assert!(done.done_at.is_some());
    }

    #[test]
    fn done_without_green_test_or_without_review_is_refused() {
        let t = team();
        // Case 1: In Review without a green test.
        let task = t.working("no-test");
        t.user_move(&task, Review);
        t.review(&task, ReviewDecision::Approved, vec![]).unwrap();
        let err = conflict(t.mv(&task, Done));
        assert!(
            err.contains("green test"),
            "expected green test error, got {err}"
        );
        t.user_move(&task, Backlog);

        // Case 2: In Review with a green test, but without a review.
        let task2 = t.working("no-review");
        t.mv(&task2, Testing).unwrap();
        t.test(&task2, TestStatus::Pass).unwrap();
        t.mv(&task2, Review).unwrap();
        let err2 = conflict(t.mv(&task2, Done));
        assert!(
            err2.contains("review of this pass"),
            "expected review error, got {err2}"
        );
    }

    #[test]
    fn done_notification_mentions_follow_up() {
        let t = team();
        let task = t.working("feature");
        let task = t.pass(&task, ReviewDecision::Approved, vec![minor()]);
        let task = t.mv(&task, Done).unwrap();

        let n = notices(&t.hub, &t.coord);
        let note = n
            .iter()
            .find(|m| m.meta_str("title") == Some("JGT-1 is Done"))
            .expect("done notice");
        assert_eq!(note.meta_str("level"), Some("success"));
        assert!(
            note.body
                .contains("A normal-priority follow-up JGT-2 is in Backlog."),
            "body was: {}",
            note.body
        );

        // Reopening the task and reaching Done again without findings must not mention the old follow-up
        let reopened = t.user_move(&task, OnQueue);
        let task = t.mv(&reopened, Working).unwrap();
        let task = t.pass(&task, ReviewDecision::Approved, vec![]);
        t.mv(&task, Done).unwrap();

        let n = notices(&t.hub, &t.coord);
        let note = n
            .iter()
            .rfind(|m| m.meta_str("title") == Some("JGT-1 is Done"))
            .expect("second done notice");
        assert!(
            !note.body.contains("follow-up"),
            "reopened done notice should not mention old follow-up: {}",
            note.body
        );
    }

    #[test]
    fn verifier_and_tester_are_refused() {
        let t = team();
        let task = t.working("feature");
        let tester = session(&t.hub, "tester", "tester", WS, Some(&t.coord.id));
        let verifier = session(&t.hub, "verifier", "verifier", WS, Some(&t.coord.id));
        t.mv(&task, Testing).unwrap();
        for worker in [&tester, &verifier] {
            bad_request(t.hub.record_results(
                &task.id,
                None,
                &ResultRequest {
                actor: t.coordinator(),
                test: Some(TestResultInput {
                    status: TestStatus::Pass,
                    worker: worker.id.clone(),
                    summary: "build and tests green".into(),
                    failures: vec![],
                }),
                review: None,
                },
            ));
        }
        t.test(&task, TestStatus::Pass).unwrap();
        t.mv(&task, Review).unwrap();
        for worker in [&tester, &verifier] {
            bad_request(t.hub.record_results(
                &task.id,
                None,
                &ResultRequest {
                actor: t.coordinator(),
                test: None,
                review: Some(ReviewResultInput {
                    scope: None,
                    decision: ReviewDecision::Approved,
                    worker: worker.id.clone(),
                    findings: vec![],
                }),
                },
            ));
        }
    }

    #[test]
    fn user_moves_skip_gates_and_are_logged() {
        let t = team();
        let task = t.create(ActorRequest::User, "x", None).unwrap();
        let done = t.user_move(&task, Done);
        assert_eq!(done.status, Done);
        let moved = t
            .events(&task)
            .into_iter()
            .rfind(|e| e.kind == TaskEventKind::Moved)
            .unwrap();
        assert_eq!(moved.actor, Actor::User);
        assert_eq!(moved.body, "moved by you");
        assert!(
            moved.meta["gate_skipped"]
                .as_str()
                .unwrap()
                .contains("Backlog")
        );
        assert_eq!(moved.meta["from"], "backlog");
        assert_eq!(moved.meta["to"], "done");
        // A move the team could make is logged without a skipped gate.
        let task = t.create(ActorRequest::User, "y", None).unwrap();
        t.user_move(&task, OnQueue);
        let moved = t
            .events(&task)
            .into_iter()
            .rfind(|e| e.kind == TaskEventKind::Moved)
            .unwrap();
        assert!(moved.meta.get("gate_skipped").is_none());
    }

    #[test]
    fn review_boundary_maps_every_repository_even_with_equal_commits() {
        for distinct in [false, true] {
            let dir = temp_project(if distinct { "boundary-multi-distinct" } else { "boundary-multi-equal" });
            let db = dir.join("hub.db");
            let t = team_for_hub(hub_with(Db::open(&db).unwrap(), Config::default()), dir.to_str().unwrap());
            let task = t.working("multi boundary");
            t.pass(&task, ReviewDecision::Approved, vec![]);
            let git = |path: &std::path::Path, args: &[&str]| {
                let out = std::process::Command::new("git").arg("-C").arg(path).args(args).output().unwrap();
                assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
                String::from_utf8_lossy(&out.stdout).trim().to_owned()
            };
            let first = dir.join("api");
            std::fs::create_dir_all(&first).unwrap();
            git(&first, &["init", "-q", "-b", "main"]);
            git(&first, &["-c", "user.name=Test", "-c", "user.email=test@example.test", "commit", "--allow-empty", "-qm", "base"]);
            git(&dir, &["clone", "-q", "api", "web"]);
            let base = dir.join(".team/worktrees").join(task.key.to_lowercase());
            std::fs::create_dir_all(&base).unwrap();
            let branch = format!("jgt/{}", task.key.to_lowercase());
            let mut commits = std::collections::BTreeMap::new();
            for name in ["api", "web"] {
                let source = dir.join(name);
                let repo = base.join(name);
                git(&source, &["worktree", "add", "-q", "-b", &branch, repo.to_str().unwrap()]);
                if distinct && name == "web" {
                    git(&repo, &["-c", "user.name=Test", "-c", "user.email=test@example.test", "commit", "--allow-empty", "-qm", "different"]);
                }
                let head = git(&repo, &["rev-parse", "HEAD"]);
                let tree = git(&repo, &["rev-parse", "HEAD^{tree}"]);
                let prefix = jgt_core::commit_plan::epoch_prefix(&task.key, 1);
                git(&repo, &["update-ref", &format!("{prefix}base"), &head]);
                for field in ["start", "end"] {
                    git(&repo, &["update-ref", &format!("{prefix}rounds/000001-000001/{field}"), &tree]);
                }
                commits.insert(name.to_string(), head);
            }
            assert_eq!(commits["api"] == commits["web"], !distinct);
            let boundary = jgt_core::ReviewBoundary { task_id: task.id.clone(), cycle: 1, round: 1, branch, commit_id: String::new(), repositories: commits };
            let mut invalid = boundary.clone();
            invalid.repositories.remove("web");
            assert!(t.hub.record_review_boundary(&task.id, None, &t.coordinator(), &invalid).is_err());
            invalid = boundary.clone();
            invalid.repositories.insert("web".into(), "a".repeat(40));
            assert!(t.hub.record_review_boundary(&task.id, None, &t.coordinator(), &invalid).is_err());
            invalid = boundary.clone();
            let web = invalid.repositories.remove("web").unwrap();
            invalid.repositories.insert("other".into(), web);
            assert!(t.hub.record_review_boundary(&task.id, None, &t.coordinator(), &invalid).is_err());
            t.hub.record_review_boundary(&task.id, None, &t.coordinator(), &boundary).unwrap();
            let restarted = hub_with(Db::open(&db).unwrap(), Config::default());
            assert_eq!(restarted.review_boundary(&task.id, None, 1).unwrap().1, Some(boundary.clone()));
            let prefix = jgt_core::commit_plan::epoch_prefix(&task.key, 1);
            git(&base.join("web"), &["update-ref", "-d", &format!("{prefix}rounds/000001-000001/end")]);
            assert!(t.hub.record_review_boundary(&task.id, None, &t.coordinator(), &boundary).is_err());
            drop(restarted);
            drop(t);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn review_boundary_api_checks_and_retries() {
        use jgt_core::{HubClient, ReviewBoundary};
        let dir = temp_project("boundary-api");
        let path = dir.join("hub.db");
        let t = team_for_hub(hub_with(Db::open(&path).unwrap(), Config::default()), dir.to_str().unwrap());
        let task = t.working("boundary api");
        t.pass(&task, ReviewDecision::Approved, vec![]);
        let head = boundary_fixture(&task, 1);
        let socket = dir.join("hub.sock");
        let server = serve_hub(crate::routes::router(t.hub.clone()), &socket).await;
        let client = HubClient::new(socket);
        let url = format!("/v1/tasks/{}/review-boundary", task.id);
        let get = format!("{url}?round=1");
        let initial: ReviewBoundaryResponse = client.get(&get).await.unwrap();
        assert_eq!(initial.cycle, 1);
        assert!(initial.boundary.is_none());
        let boundary = ReviewBoundary { task_id: task.id.clone(), cycle: 1, round: 1,
            branch: t.hub.config().git.branch_name(&task.key, &task.title), commit_id: head.clone(), repositories: Default::default() };
        let req = ReviewBoundaryRequest { actor: t.coordinator(), boundary: boundary.clone() };
        let denied = ReviewBoundaryRequest { actor: as_session(&t.coder), boundary: boundary.clone() };
        assert!(client.post::<_, ReviewBoundaryResponse>(&url, &denied).await.is_err());
        for invalid in [
            ReviewBoundary { task_id: "other".into(), ..boundary.clone() },
            ReviewBoundary { cycle: 2, ..boundary.clone() },
            ReviewBoundary { round: 2, ..boundary.clone() },
            ReviewBoundary { branch: "wrong".into(), ..boundary.clone() },
            ReviewBoundary { commit_id: "abc".into(), ..boundary.clone() },
        ] {
            assert!(client.post::<_, ReviewBoundaryResponse>(&url, &ReviewBoundaryRequest { actor: t.coordinator(), boundary: invalid }).await.is_err());
        }
        let mut changed_config = t.hub.config();
        changed_config.git.branch_pattern = "changed/{key}".into();
        *t.hub.config.write().unwrap() = changed_config;
        let current: ReviewBoundaryResponse = client.get(&get).await.unwrap();
        assert_eq!(current.branch, boundary.branch);
        let wrong_commit = ReviewBoundary { commit_id: "b".repeat(40), ..boundary.clone() };
        assert!(client.post::<_, ReviewBoundaryResponse>(&url, &ReviewBoundaryRequest { actor: t.coordinator(), boundary: wrong_commit }).await.is_err());
        for _ in 0..2 {
            let saved: ReviewBoundaryResponse = client.post(&url, &req).await.unwrap();
            assert_eq!(saved.boundary, Some(boundary.clone()));
        }
        let conflict = ReviewBoundaryRequest { actor: t.coordinator(), boundary: ReviewBoundary { commit_id: "b".repeat(40), ..boundary.clone() } };
        assert!(client.post::<_, ReviewBoundaryResponse>(&url, &conflict).await.is_err());
        server.abort();
        let restarted = hub_with(Db::open(&path).unwrap(), Config::default());
        let server = serve_hub(crate::routes::router(restarted), &dir.join("hub.sock")).await;
        let saved: ReviewBoundaryResponse = client.get(&get).await.unwrap();
        assert_eq!(saved.boundary, Some(boundary));
        t.user_move(&task, Done);
        t.user_move(&task, OnQueue);
        let reopened: ReviewBoundaryResponse = client.get(&get).await.unwrap();
        assert_eq!(reopened.cycle, 2);
        assert!(reopened.boundary.is_none());
        assert!(client.post::<_, ReviewBoundaryResponse>(&url, &req).await.is_err());
        server.abort();
        drop(t);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn custom_review_branch_survives_configuration_changes_and_rejects_switches() {
        let dir = temp_project("custom-boundary");
        let t = team_in(dir.to_str().unwrap());
        let task = t.working("custom branch");
        let worktree = bound_worktree(&task, "feature/jgt-1");
        let head = boundary_fixture(&task, 1);
        t.pass(&task, ReviewDecision::Approved, vec![]);
        let boundary = jgt_core::ReviewBoundary { task_id: task.id.clone(), cycle: 1, round: 1, branch: "feature/jgt-1".into(), commit_id: head, repositories: Default::default() };
        let mut config = t.hub.config();
        config.git.branch_pattern = "different/{key}".into();
        *t.hub.config.write().unwrap() = config;
        assert_eq!(t.hub.review_task_branch(&task).unwrap(), "feature/jgt-1");
        t.hub.record_review_boundary(&task.id, None, &t.coordinator(), &boundary).unwrap();
        let status = std::process::Command::new("git").arg("-C").arg(&worktree).args(["checkout", "-qb", "wrong"]).status().unwrap();
        assert!(status.success());
        assert!(t.hub.record_review_boundary(&task.id, None, &t.coordinator(), &boundary).is_err());
        assert!(t.hub.review_task_branch(&task).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn review_boundary_rejects_a_retry_after_a_later_review() {
        let dir = temp_project("boundary-retry");
        let t = team_in(dir.to_str().unwrap());
        let task = t.working("boundary retry");
        let head = boundary_fixture(&task, 1);
        t.pass(&task, ReviewDecision::Changes, vec![high()]);
        let boundary = jgt_core::ReviewBoundary {
            task_id: task.id.clone(), cycle: 1, round: 1,
            branch: t.hub.config().git.branch_name(&task.key, &task.title),
            commit_id: head, repositories: Default::default(),
        };
        t.hub.record_review_boundary(&task.id, None, &t.coordinator(), &boundary).unwrap();
        t.user_move(&task, Working);
        t.pass(&task, ReviewDecision::Approved, vec![]);
        assert!(t.hub.record_review_boundary(&task.id, None, &t.coordinator(), &boundary).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn review_boundary_recovers_only_a_receipted_repeat_before_an_unreviewed_fix() {
        use jgt_core::commit_plan::{commit_tree, epoch_prefix, tree};
        let dir = temp_project("repeat-review");
        let t = team_in(dir.to_str().unwrap());
        let task = t.working("repeat review");
        let head = boundary_fixture(&task, 1);
        t.pass(&task, ReviewDecision::Approved, vec![]);
        t.user_move(&task, Done);
        t.user_move(&task, OnQueue);
        t.user_move(&task, Working);
        t.pass(&task, ReviewDecision::Approved, vec![]);
        t.user_move(&task, Working);
        t.user_move(&task, Review);
        let path = dir.join(".team/worktrees").join(task.key.to_lowercase());
        let save = |name: &str, value: &str| {
            assert!(std::process::Command::new("git").current_dir(&path)
                .args(["update-ref", name, value]).status().unwrap().success());
        };
        let old = commit_tree(&path, &head).unwrap();
        let prefix = epoch_prefix(&task.key, 2);
        save(&format!("{prefix}base"), &head);
        for field in ["000002-000001/start", "000002-000001/end", "000003-000002/start"] {
            save(&format!("{prefix}rounds/{field}"), &old);
        }
        std::fs::write(path.join("fix"), "pending").unwrap();
        let changed = tree(&path).unwrap();
        assert_ne!(old, changed);
        save(&format!("{prefix}rounds/000003-000002/end"), &changed);
        let boundary = jgt_core::ReviewBoundary {
            task_id: task.id.clone(), cycle: 2, round: 1,
            branch: t.hub.config().git.branch_name(&task.key, &task.title),
            commit_id: head.clone(), repositories: Default::default(),
        };
        let record = || t.hub.record_review_boundary(&task.id, None, &t.coordinator(), &boundary);
        assert!(record().is_err());
        save(&format!("{}commits/000001", epoch_prefix(&task.key, 1)), &head);
        record().unwrap();
        assert!(t.mv(&task, Done).is_err());
        t.review(&task, ReviewDecision::Approved, vec![]).unwrap();
        assert!(record().is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn review_boundary_migrates_legacy_tasks() {
        let dir = temp_project("boundary-legacy");
        let path = dir.join("hub.db");
        let ws = dir.to_str().unwrap();
        let t = team_for_hub(hub_with(Db::open(&path).unwrap(), Config::default()), ws);
        let task = t.working("legacy");
        t.pass(&task, ReviewDecision::Approved, vec![]);
        t.hub.db.board(|b| b.c.execute_batch("DROP TABLE task_review_boundaries; PRAGMA user_version = 18;" )).unwrap();
        drop(t);
        let restarted = hub_with(Db::open(&path).unwrap(), Config::default());
        assert_eq!(restarted.review_boundary(&task.id, None, 1).unwrap(), (1, None));
        assert_eq!(restarted.task(&task.id, None).unwrap().review_history.len(), 1);
        drop(restarted);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn review_boundary_survives_restart_and_is_isolated_on_reopen() {
        for mode in [TeamType::Default, TeamType::Independent] {
            let dir = temp_project(&format!("boundary-{}", mode.as_str()));
            let path = dir.join("hub.db");
            let ws = dir.to_str().unwrap();
            let t = team_for_hub(hub_with(Db::open(&path).unwrap(), Config::default()), ws);
            set_team_type(&t, mode);
            let task = t.working("boundary");
            assert_eq!(t.hub.review_boundary(&task.id, None, 1).unwrap(), (1, None));
            let head = boundary_fixture(&task, 1);
            let boundary = jgt_core::ReviewBoundary { task_id: task.id.clone(), cycle: 1, round: 1,
                branch: t.hub.config().git.branch_name(&task.key, &task.title), commit_id: head, repositories: Default::default() };
            let record = |value: &jgt_core::ReviewBoundary| t.hub.record_review_boundary(&task.id, None, &t.coordinator(), value);
            assert!(record(&boundary).is_err());
            t.pass(&task, ReviewDecision::Approved, vec![]);
            for changed in [
                jgt_core::ReviewBoundary { task_id: "other".into(), ..boundary.clone() },
                jgt_core::ReviewBoundary { cycle: 2, ..boundary.clone() },
                jgt_core::ReviewBoundary { round: 2, ..boundary.clone() },
                jgt_core::ReviewBoundary { branch: "wrong".into(), ..boundary.clone() },
                jgt_core::ReviewBoundary { commit_id: "abc".into(), ..boundary.clone() },
                jgt_core::ReviewBoundary { commit_id: "g".repeat(40), ..boundary.clone() },
            ] { assert!(record(&changed).is_err()); }
            record(&boundary).unwrap();
            record(&boundary).unwrap();
            assert!(record(&jgt_core::ReviewBoundary { commit_id: "b".repeat(40), ..boundary.clone() }).is_err());
            let restarted = hub_with(Db::open(&path).unwrap(), Config::default());
            assert_eq!(restarted.review_boundary(&task.id, None, 1).unwrap(), (1, Some(boundary.clone())));
            drop(restarted);
            t.user_move(&task, Done);
            t.user_move(&task, OnQueue);
            assert_eq!(t.hub.review_boundary(&task.id, None, 1).unwrap(), (2, None));
            assert!(record(&boundary).is_err());
            drop(t);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn independent_review_fix_requires_boundary_and_stops_at_three_reviews() {
        let dir = temp_project("independent-auto-fix");
        let hub = hub_with(Db::open(&dir.join("hub.db")).unwrap(), Config::default());
        let t = team_for_hub(hub, dir.to_str().unwrap());
        set_team_type(&t, TeamType::Independent);
        let task = t.working("automatic review fixes");
        for round in 1..=3 {
            let reviewed = t.pass(&task, ReviewDecision::Changes, vec![high()]);
            assert_eq!(reviewed.completed_review_rounds, round);
            if round < 3 {
                assert!(conflict(t.mv(&task, Working)).contains("commit boundary"));
                let head = boundary_fixture(&task, round);
                let boundary = jgt_core::ReviewBoundary {
                    task_id: task.id.clone(), cycle: 1, round,
                    branch: t.hub.config().git.branch_name(&task.key, &task.title),
                    commit_id: head, repositories: Default::default(),
                };
                t.hub.record_review_boundary(&task.id, None, &t.coordinator(), &boundary).unwrap();
                let fixed = t.mv(&task, Working).unwrap();
                assert_eq!(fixed.review_rounds, round);
                assert!(fixed.test_result.is_none());
            } else {
                assert!(conflict(t.mv(&task, Working)).contains("no automatic fix round"));
                assert!(t.mv(&task, Done).is_err());
                let stopped = t.mv_with_reason(&task, Blocked, "review limit reached").unwrap();
                assert_eq!(stopped.task.status, Blocked);
                assert!(stopped.git_steps.is_empty());
            }
        }
        drop(t);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn independent_implementation_correction_reopens_an_approved_boundary_for_fresh_review() {
        let dir = temp_project("approved-correction");
        let t = team_in(dir.to_str().unwrap());
        set_team_type(&t, TeamType::Independent);
        let task = t.working("Finish the approved scope");
        let head = boundary_fixture(&task, 1);
        t.pass(&task, ReviewDecision::Approved, vec![]);
        let correction = "implementation correction: add the missing movement feedback";
        assert!(conflict(t.mv_with_reason(&task, Working, correction)).contains("commit boundary"));
        let boundary = jgt_core::ReviewBoundary {
            task_id: task.id.clone(), cycle: 1, round: 1,
            branch: t.hub.config().git.branch_name(&task.key, &task.title),
            commit_id: head, repositories: Default::default(),
        };
        t.hub.record_review_boundary(&task.id, None, &t.coordinator(), &boundary).unwrap();
        assert!(t.mv(&task, Working).is_err());
        assert!(t.mv_with_reason(&task, Working, "implementation correction: ").is_err());
        let moved = t.mv_with_reason(&task, Working, correction).unwrap();
        assert_eq!(moved.task.status, Working);
        assert_eq!(moved.task.round().0, 2);
        assert_eq!(moved.task.completed_review_rounds, 1);
        assert!(moved.task.review_result.is_none());
        assert!(moved.git_steps.is_empty());
        assert_eq!(t.hub.review_boundary(&task.id, None, 1).unwrap().1, Some(boundary));
        assert!(t.mv(&task, Done).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn three_rejections_never_authorize_delivery() {
        for mode in [TeamType::Default, TeamType::Independent] {
            let dir = temp_project(&format!("three-review-rule-{}", mode.as_str()));
            let path = dir.join("hub.db");
            let ws = dir.to_str().unwrap();
            let t = team_for_hub(hub_with(Db::open(&path).unwrap(), Config::default()), ws);
            set_team_type(&t, mode);
            let task = t.working("three reviews");
            for round in 1..=3 {
                let mut second = high();
                second.problem = "another problem".into();
                let reviewed = t.pass(&task, ReviewDecision::Changes, vec![critical(), second]);
                assert_eq!(reviewed.completed_review_rounds, round);
                if round < 3 {
                    assert!(conflict(t.mv(&task, Done)).contains("reviewer requested changes"));
                    assert_eq!(t.hub.tasks(ws, false).unwrap().len(), 1);
                    t.user_move(&task, Working);
                }
            }
            let reopened_db = hub_with(Db::open(&path).unwrap(), Config::default());
            assert_eq!(reopened_db.task(&task.id, None).unwrap().completed_review_rounds, 3);
            drop(reopened_db);
            assert!(conflict(t.mv(&task, Done)).contains("reviewer requested changes"));
            assert_eq!(t.get(&task).status, Review);
            assert_eq!(t.hub.tasks(ws, false).unwrap().len(), 1);
            drop(t);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn completed_review_rounds_count_distinct_results_in_both_modes() {
        for mode in [TeamType::Default, TeamType::Independent] {
            let dir = temp_project(&format!("completed-reviews-{}", mode.as_str()));
            let path = dir.join("hub.db");
            let ws = dir.to_str().unwrap();
            let t = team_for_hub(hub_with(Db::open(&path).unwrap(), Config::default()), ws);
            set_team_type(&t, mode);
            let task = t.working("reviews");
            if mode == TeamType::Default {
                t.mv(&task, Testing).unwrap();
                t.test(&task, TestStatus::Fail).unwrap();
                assert_eq!(t.user_move(&task, Working).completed_review_rounds, 0);
            }
            for expected in 1..=3 {
                let decision = if expected == 3 { ReviewDecision::Approved } else { ReviewDecision::Changes };
                let findings = || if expected == 3 { vec![] } else { vec![high()] };
                let reviewed = t.pass(&task, decision, findings());
                assert_eq!(reviewed.completed_review_rounds, expected);
                assert_eq!(reviewed.review_history.len(), expected as usize);
                let history = reviewed.review_history.clone();
                let result = reviewed.review_result.unwrap();
                let retry = t.hub.record_results(&task.id, None, &ResultRequest {
                    actor: t.coordinator(),
                    test: None,
                    review: Some(ReviewResultInput {
                scope: None,
                        decision,
                        worker: result.worker.clone(),
                        findings: findings(),
                    }),
                });
                assert_eq!(retry.unwrap().review_result, Some(result.clone()));
                assert_eq!(t.get(&task).completed_review_rounds, expected);
                assert_eq!(t.get(&task).review_history, history);
                if expected < 3 { t.user_move(&task, Working); }
            }
            let reopened_db = hub_with(Db::open(&path).unwrap(), Config::default());
            assert_eq!(reopened_db.task(&task.id, None).unwrap().completed_review_rounds, 3);
            assert_eq!(reopened_db.task(&task.id, None).unwrap().review_history.len(), 3);
            drop(reopened_db);
            let done = t.user_move(&task, Done);
            assert_eq!(done.completed_review_rounds, 3);
            let reopened = t.user_move(&done, OnQueue);
            assert_eq!(reopened.completed_review_rounds, 0);
            assert!(reopened.review_history.is_empty());
            t.mv(&reopened, Working).unwrap();
            assert_eq!(t.pass(&reopened, ReviewDecision::Approved, vec![]).completed_review_rounds, 1);
            drop(t);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn review_retries_preserve_history_and_reject_conflicts_in_both_modes() {
        use jgt_core::{ReviewScope, ReviewScopeKind};
        for mode in [TeamType::Default, TeamType::Independent] {
            let dir = temp_project(&format!("review-retries-{}", mode.as_str()));
            let path = dir.join("hub.db");
            let t = team_for_hub(hub_with(Db::open(&path).unwrap(), Config::default()), dir.to_str().unwrap());
            set_team_type(&t, mode);
            let task = t.working("review retries");
            let reviewed = t.pass(&task, ReviewDecision::Changes, vec![high()]);
            let original = reviewed.review_result.unwrap();
            let request = |worker: String, decision, findings, scope| ResultRequest {
                actor: t.coordinator(), test: None,
                review: Some(ReviewResultInput { worker, decision, findings, scope }),
            };
            let retry = || request(original.worker.clone(), ReviewDecision::Changes, vec![high()], None);
            assert_eq!(t.hub.record_results(&task.id, None, &retry()).unwrap().review_result, Some(original.clone()));
            let scope = ReviewScope { kind: ReviewScopeKind::Limited, reviewed: "fixes".into(), limitations: "rest".into() };
            let other = if mode == TeamType::Default {
                session(&t.hub, "other-reviewer", "reviewer", &t.ws, Some(&t.coord.id)).id
            } else {
                t.reviewer.id.clone()
            };
            for conflicting in [
                request(original.worker.clone(), ReviewDecision::Approved, vec![], None),
                request(original.worker.clone(), ReviewDecision::Changes, vec![high()], Some(scope)),
                request(other, ReviewDecision::Changes, vec![high()], None),
            ] {
                assert!(t.hub.record_results(&task.id, None, &conflicting).is_err());
            }
            let current = t.get(&task);
            assert_eq!(current.review_result, Some(original.clone()));
            assert_eq!(current.review_history, vec![original.clone()]);
            assert_eq!(current.completed_review_rounds, 1);
            let reopened = hub_with(Db::open(&path).unwrap(), Config::default());
            let persisted = reopened.task(&task.id, None).unwrap();
            assert_eq!(persisted.review_result, Some(original.clone()));
            assert_eq!(persisted.review_history, vec![original]);
            assert_eq!(persisted.completed_review_rounds, 1);
            drop(reopened);
            drop(t);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn reopening_resets_rounds() {
        let t = team();
        let task = t.working("feature");
        t.pass(&task, ReviewDecision::Changes, vec![high()]);
        let task = t.user_move(&task, Working);
        let task = t.pass(&task, ReviewDecision::Approved, vec![minor()]);
        let done = t.mv(&task, Done).unwrap();
        assert_eq!(done.review_rounds, 1);
        let reopened = t.user_move(&done, OnQueue);
        assert_eq!(reopened.status, OnQueue);
        assert_eq!((reopened.review_rounds, reopened.round_limit), (0, 3));
        assert_eq!(
            (
                reopened.test_result,
                reopened.review_result,
                reopened.done_at
            ),
            (None, None, None)
        );
    }

    #[test]
    fn task_writes_emit_task_events() {
        let t = team();
        let mut rx = t.hub.subscribe();
        let mut drain = || {
            let mut got = vec![];
            while let Ok(e) = rx.try_recv() {
                got.push(e);
            }
            got
        };
        let task = t.create(ActorRequest::User, "x", None).unwrap();
        let got = drain();
        assert!(
            got.iter()
                .any(|e| matches!(e, Event::Task { task: x } if x.id == task.id))
        );
        assert!(got.iter().any(
            |e| matches!(e, Event::TaskEvent { event } if event.kind == TaskEventKind::Created)
        ));

        t.user_move(&task, OnQueue);
        let got = drain();
        assert!(
            got.iter()
                .any(|e| matches!(e, Event::Task { task: x } if x.status == OnQueue))
        );
        assert!(got.iter().any(
            |e| matches!(e, Event::TaskEvent { event } if event.kind == TaskEventKind::Moved)
        ));

        let mut req = PatchTaskRequest::new(t.coordinator());
        req.waiting = Some(Some(WaitingInput {
            reason: "which database?".into(),
            question_id: None,
        }));
        let task = t.hub.patch_task(&task.id, None, &req).unwrap();
        assert_eq!(task.waiting.map(|w| w.kind), Some(WaitingKind::Question));
        let got = drain();
        assert!(got.iter().any(
            |e| matches!(e, Event::TaskEvent { event } if event.kind == TaskEventKind::Waiting)
        ));

        t.hub
            .add_task_event(
                &task.id,
                None,
                &TaskEventRequest {
                actor: ActorRequest::User,
                kind: TaskEventKind::Comment,
                body: "use sqlite".into(),
                meta: serde_json::Value::Null,
                },
            )
            .unwrap();
        assert!(
            drain()
                .iter()
                .any(|e| matches!(e, Event::TaskEvent { event } if event.body == "use sqlite"))
        );

        t.hub
            .delete_task(&task.id, None, &ActorRequest::User)
            .unwrap();
        assert!(drain().iter().any(|e| matches!(e, Event::TaskRemoved { id, workspace } if *id == task.id && workspace == WS)));
    }

    // ── K-3: the team on the board ──────────────────────────────────────────

    /// The messages queued for `s` (to the agent).
    fn inbox(hub: &Hub, s: &Session) -> Vec<jgt_core::Message> {
        hub.messages(&s.id, None, 100)
            .unwrap()
            .into_iter()
            .filter(|m| m.direction == Direction::ToAgent)
            .collect()
    }

    /// The notify messages in `s`'s chat.
    fn notices(hub: &Hub, s: &Session) -> Vec<jgt_core::Message> {
        hub.messages(&s.id, None, 100)
            .unwrap()
            .into_iter()
            .filter(|m| m.kind == MessageKind::Notify)
            .collect()
    }

    #[test]
    fn a_task_goes_from_queue_to_done_with_one_change_request() {
        let t = team();
        let coder = session(&t.hub, "coder", "coder", WS, Some(&t.coord.id));
        let task = t.create(ActorRequest::User, "fix navbar", None).unwrap();

        // The user queues it: the Coordinator gets the queue message, the caller learns whom to wake.
        let r = t
            .hub
            .move_task(
                &task.id,
                None,
                &MoveTaskRequest {
                    actor: ActorRequest::User,
                    to: OnQueue,
                    position: None,
                    reason: None,
                },
            )
            .unwrap();
        assert!(r.queued);
        assert_eq!(
            r.coordinator.as_ref().map(|c| c.id.as_str()),
            Some(t.coord.id.as_str())
        );
        let queued = inbox(&t.hub, &t.coord);
        assert_eq!(queued.len(), 1);
        assert_eq!(
            queued[0].body,
            "[jg-team-dev] Task JGT-1 \"fix navbar\" is on the queue. Read it with task_get."
        );
        assert_eq!(queued[0].meta["task_id"], task.id.as_str());
        assert_eq!(queued[0].delivery, Delivery::Queued);

        // The Coordinator takes it, writes the Details, starts a coder.
        t.mv(&task, Working).unwrap();
        let mut req = PatchTaskRequest::new(t.coordinator());
        req.details = Some("## Plan\nChange the CSS.".into());
        req.run_id = Some("20261027-1200-jgt-1-fix-navbar".into());
        t.hub.patch_task(&task.id, None, &req).unwrap();
        let worker_event = |kind, actor: ActorRequest| {
            t.hub
                .add_task_event(
                    &task.id,
                    None,
                    &TaskEventRequest {
                    actor,
                    kind,
                    body: String::new(),
                    meta: serde_json::json!({ "worker": "coder-uuid", "skill": "coder" }),
                    },
                )
                .unwrap();
        };
        worker_event(TaskEventKind::WorkerStarted, t.coordinator());
        assert_eq!(t.get(&task).current_worker.as_deref(), Some("coder-uuid"));
        worker_event(TaskEventKind::WorkerFinished, as_session(&coder));
        assert_eq!(t.get(&task).current_worker, None);

        // Round 1: a change request with one high finding.
        let after = t.pass(&task, ReviewDecision::Changes, vec![high()]);
        assert_eq!(after.review_result.as_ref().unwrap().round, 1);
        assert!(conflict(t.mv(&task, Working)).contains("no automatic fix round"));
        let back = t.user_move(&task, Working);
        assert_eq!(back.review_rounds, 1);
        // Round 2: approved; the coordinator moves it to Done.
        let approved = t.pass(&task, ReviewDecision::Approved, vec![]);
        assert_eq!(approved.review_result.as_ref().unwrap().round, 2);
        let done = t.mv(&task, Done).unwrap();
        assert!(done.done_at.is_some());
        assert_eq!(
            done.description, "the user's words",
            "the description is never touched"
        );

        // Every step is in the log, with the right actors; no follow-up task.
        let coordinator = Actor::Coordinator {
            session: t.coord.id.clone(),
        };
        let moves: Vec<(String, Actor)> = t
            .events(&task)
            .into_iter()
            .filter(|e| e.kind == TaskEventKind::Moved)
            .map(|e| {
                (
                    e.meta["to"].as_str().unwrap_or_default().to_string(),
                    e.actor,
                )
            })
            .collect();
        let expect = |to: &str, actor: &Actor| (to.to_string(), actor.clone());
        assert_eq!(
            moves,
            [
            expect("on_queue", &Actor::User),
            expect("working", &coordinator),
            expect("testing", &coordinator),
            expect("review", &coordinator),
            expect("working", &Actor::User),
            expect("testing", &coordinator),
            expect("review", &coordinator),
            expect("done", &coordinator),
            ]
        );
        let kinds: Vec<TaskEventKind> = t.events(&task).into_iter().map(|e| e.kind).collect();
        for kind in [
            TaskEventKind::Details,
            TaskEventKind::Link,
            TaskEventKind::TestResult,
            TaskEventKind::ReviewResult,
        ] {
            assert!(kinds.contains(&kind), "{kind} logged");
        }
        assert_eq!(t.hub.tasks(WS, true).unwrap().len(), 1, "no follow-up task");
        // Done by the team is announced in the Coordinator's chat.
        let titles: Vec<String> = notices(&t.hub, &t.coord)
            .iter()
            .filter_map(|m| m.meta_str("title").map(str::to_owned))
            .collect();
        assert_eq!(titles, ["JGT-1 is Done"]);
    }

    #[test]
    fn queue_without_a_coordinator_is_logged() {
        let hub = hub();
        let task = hub
            .create_task(&CreateTaskRequest {
                actor: ActorRequest::User,
                workspace: WS.into(),
                title: "alone".into(),
                description: String::new(),
                priority: Some(jgt_core::TaskPriority::High),
                status: None,
                parent_id: None,
                depends_on: Vec::new(),
            })
            .unwrap();
        let r = hub
            .move_task(
                &task.id,
                None,
                &MoveTaskRequest {
                    actor: ActorRequest::User,
                    to: OnQueue,
                    position: None,
                    reason: None,
                },
            )
            .unwrap();
        assert!(r.queued && r.coordinator.is_none());
        let log = hub.task_events(&task.id, None).unwrap();
        let note = log
            .iter()
            .find(|e| e.kind == TaskEventKind::Note)
            .expect("a note");
        assert_eq!(
            (note.body.as_str(), &note.actor),
            (crate::state::board::NO_COORDINATOR, &Actor::Hub)
        );
        // A reorder inside On Queue is not a new request.
        let r = hub
            .move_task(
                &task.id,
                None,
                &MoveTaskRequest {
                    actor: ActorRequest::User,
                    to: OnQueue,
                    position: Some(0),
                    reason: None,
                },
            )
            .unwrap();
        assert!(!r.queued);
    }

    #[test]
    fn retired_coordinator_is_not_notified() {
        let t = team();
        t.hub
            .end(
                &t.coord.id,
                &EndRequest {
                    reason: format!("{}: reset", jgt_core::RETIRED),
                    gone: true,
                },
            )
            .unwrap();
        let fresh = session(
            &t.hub,
            "coord-2",
            jgt_core::COORDINATOR,
            &format!("{WS}/"),
            None,
        );
        let task = t
            .create(ActorRequest::User, "after the reset", None)
            .unwrap();
        let r = t
            .hub
            .move_task(
                &task.id,
                None,
                &MoveTaskRequest {
                    actor: ActorRequest::User,
                    to: OnQueue,
                    position: None,
                    reason: None,
                },
            )
            .unwrap();
        assert_eq!(r.coordinator.map(|c| c.id), Some(fresh.id.clone()));
        assert_eq!(inbox(&t.hub, &fresh).len(), 1);
        assert!(inbox(&t.hub, &t.coord).is_empty());
        // The priority is in the message when it is not normal.
        let mut req = PatchTaskRequest::new(ActorRequest::User);
        req.priority = Some(jgt_core::TaskPriority::High);
        let other = t.create(ActorRequest::User, "urgent", None).unwrap();
        t.hub.patch_task(&other.id, None, &req).unwrap();
        t.user_move(&other, OnQueue);
        assert!(inbox(&t.hub, &fresh).iter().any(|m| {
            m.body
                .contains("\"urgent\" is on the queue (priority high)")
        }));
    }

    #[test]
    fn moving_to_backlog_keeps_positions_contiguous() {
        let t = team();
        let [a, b] = ["a", "b"].map(|x| t.create(ActorRequest::User, x, None).unwrap());
        let task = t.working("stopped");
        t.user_move(&task, Backlog);
        let backlog: Vec<(String, i64)> = t
            .hub
            .tasks(WS, false)
            .unwrap()
            .into_iter()
            .filter(|x| x.status == Backlog)
            .map(|x| (x.title, x.position))
            .collect();
        assert_eq!(
            backlog,
            [
                ("b".to_string(), 0),
                ("a".to_string(), 1),
                ("stopped".to_string(), 2)
            ]
        );
        let _ = (a, b);
    }

    // ── Queue reminder (JGT-24) ─────────────────────────────────────────────

    #[test]
    fn queued_task_and_idle_coordinator_with_zero_in_progress_triggers_reminder() {
        let t = team();
        let task = t
            .create(ActorRequest::User, "fix navbar", Some(OnQueue))
            .unwrap();

        t.hub
            .set_state(
                &t.coord.id,
                &StateRequest {
                    status: SessionStatus::Idle,
                    last_reply: None,
                },
            )
            .unwrap();

        let queued = inbox(&t.hub, &t.coord);
        assert_eq!(queued.len(), 1);
        assert_eq!(
            queued[0].body,
            "[jg-team-dev] 1 task(s) are on the queue: JGT-1. Take the next one (task_list status=on_queue)."
        );
        assert_eq!(queued[0].meta["task_id"], task.id.as_str());
        assert_eq!(queued[0].delivery, Delivery::Queued);
    }

    #[test]
    fn same_stop_again_within_window_gives_no_second_reminder() {
        let t = team();
        let _task = t
            .create(ActorRequest::User, "fix navbar", Some(OnQueue))
            .unwrap();

        t.hub
            .set_state(
                &t.coord.id,
                &StateRequest {
                    status: SessionStatus::Idle,
                    last_reply: None,
                },
            )
            .unwrap();
        let msgs = inbox(&t.hub, &t.coord);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].delivery, Delivery::Queued);

        // Take messages (simulating hook take)
        let taken = t.hub.take(&t.coord.id).unwrap();
        assert_eq!(taken.len(), 1);

        // Stop again within the window
        t.hub
            .set_state(
                &t.coord.id,
                &StateRequest {
                    status: SessionStatus::Idle,
                    last_reply: None,
                },
            )
            .unwrap();
        // Still only the 1 previous delivered message; no second reminder was queued.
        assert_eq!(inbox(&t.hub, &t.coord).len(), 1);
        assert!(t.hub.take(&t.coord.id).unwrap().is_empty());
    }

    #[test]
    fn task_in_working_with_wip_limit_1_gives_no_reminder() {
        let t = team();
        let task1 = t
            .create(ActorRequest::User, "in progress task", Some(OnQueue))
            .unwrap();
        t.mv(&task1, Working).unwrap();
        t.hub.take(&t.coord.id).unwrap();

        let _task2 = t
            .create(ActorRequest::User, "queued task", Some(OnQueue))
            .unwrap();

        t.hub
            .set_state(
                &t.coord.id,
                &StateRequest {
                    status: SessionStatus::Idle,
                    last_reply: None,
                },
            )
            .unwrap();
        assert!(inbox(&t.hub, &t.coord).is_empty());
    }

    #[test]
    fn active_plan_reminder_resumes_workerless_working_card_at_wip_limit() {
        let folder = temp_project("working-plan-reminder");
        let t = team_in(folder.to_str().unwrap());
        let working = t.create(t.coordinator(), "Start implementation", None).unwrap();
        let queued = t.create(t.coordinator(), "Next implementation", None).unwrap();
        jgt_core::registry::enable_independent_only(t.hub.data_dir()).unwrap();

        let plans = folder.join(".team/runs");
        let planning = plans.join("feature-stack");
        std::fs::create_dir_all(&planning).unwrap();
        std::fs::write(planning.join("events.jsonl"), concat!(
            "{\"event\":\"run_started\",\"planning\":true}\n",
            "{\"event\":\"run_finished\"}\n",
        )).unwrap();
        t.hub.execution_plan(ExecutionPlanRequest {
            actor: t.coordinator(),
            workspace: t.ws.clone(),
            action: ExecutionPlanAction::Activate {
                run: "feature-stack".into(),
                tasks: vec![working.key.clone(), queued.key.clone()],
            },
        }).unwrap();
        t.mv(&working, OnQueue).unwrap();
        t.mv(&queued, OnQueue).unwrap();
        t.mv(&working, Working).unwrap();

        let run = plans.join("implementation");
        std::fs::create_dir_all(&run).unwrap();
        std::fs::write(run.join("events.jsonl"), "{\"event\":\"run_started\"}\n").unwrap();
        let mut link = PatchTaskRequest::new(t.coordinator());
        link.run_id = Some("implementation".into());
        t.hub.patch_task(&working.id, None, &link).unwrap();

        let idle = || t.hub.set_state(&t.coord.id, &StateRequest {
            status: SessionStatus::Idle, last_reply: None,
        }).unwrap();
        let worker_event = |kind| t.hub.add_task_event(&working.id, None, &TaskEventRequest {
            actor: t.coordinator(), kind, body: String::new(),
            meta: serde_json::json!({ "worker": "active-coder", "skill": "coder" }),
        }).unwrap();
        worker_event(TaskEventKind::WorkerStarted);
        idle();
        assert!(t.hub.take(&t.coord.id).unwrap().is_empty());

        worker_event(TaskEventKind::WorkerFinished);
        idle();
        let reminder = t.hub.take(&t.coord.id).unwrap();
        assert_eq!(reminder.len(), 1);
        assert_eq!(reminder[0].meta["task_id"], working.id.as_str());
        assert!(reminder[0].body.contains("in Working have no attached worker: JGT-1"));
        assert!(!reminder[0].body.contains(&queued.key));
        idle();
        assert!(t.hub.take(&t.coord.id).unwrap().is_empty());
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn empty_queue_gives_no_reminder() {
        let t = team();
        t.hub
            .set_state(
                &t.coord.id,
                &StateRequest {
                    status: SessionStatus::Idle,
                    last_reply: None,
                },
            )
            .unwrap();
        assert!(inbox(&t.hub, &t.coord).is_empty());
    }

    #[test]
    fn non_coordinator_worker_idle_gives_no_reminder() {
        let t = team();
        let _task = t.create(ActorRequest::User, "task", Some(OnQueue)).unwrap();

        t.hub
            .set_state(
                &t.coder.id,
                &StateRequest {
                    status: SessionStatus::Idle,
                    last_reply: None,
                },
            )
            .unwrap();
        assert!(inbox(&t.hub, &t.coder).is_empty());
        assert!(inbox(&t.hub, &t.coord).is_empty());
    }

    #[test]
    fn queue_reminder_caps_at_five_keys() {
        let t = team();
        for i in 1..=6 {
            t.create(ActorRequest::User, &format!("task {i}"), Some(OnQueue))
                .unwrap();
        }

        t.hub
            .set_state(
                &t.coord.id,
                &StateRequest {
                    status: SessionStatus::Idle,
                    last_reply: None,
                },
            )
            .unwrap();

        let queued = inbox(&t.hub, &t.coord);
        assert_eq!(queued.len(), 1);
        assert_eq!(
            queued[0].body,
            "[jg-team-dev] 6 task(s) are on the queue: JGT-6, JGT-5, JGT-4, JGT-3, JGT-2, .... Take the next one (task_list status=on_queue)."
        );
    }

    // ── E7: the usage limit ─────────────────────────────────────────────────

    #[test]
    fn a_usage_limit_death_waits_and_the_hub_resumes_the_task() {
        let t = team();
        let coder = session(&t.hub, "coder", "coder", WS, Some(&t.coord.id));
        let task = t.working("feature");
        let finished = |until: i64| TaskEventRequest {
            actor: as_session(&coder),
            kind: TaskEventKind::WorkerFinished,
            body: "coder stopped by the usage limit; resets 17:00".into(),
            meta: serde_json::json!({
                "worker": "coder-uuid", "skill": "coder", "ok": false,
                "usage_limit": { "resets": "17:00", "until": until, "resume_brief": "/p/.team/runs/r/briefs/resume-coder-1.md" },
            }),
        };
        // Resets in an hour: the task waits, the user is told, nothing resumes yet.
        let later = jgt_core::now_ms() + 60 * 60 * 1000;
        t.hub
            .add_task_event(&task.id, None, &finished(later))
            .unwrap();
        let waiting = t.get(&task).waiting.unwrap();
        assert_eq!(
            (waiting.kind, waiting.until, waiting.reason.as_str()),
            (
                WaitingKind::UsageLimit,
                Some(later),
                "usage limit, resets 17:00"
            )
        );
        assert!(
            notices(&t.hub, &t.coord)
                .iter()
                .any(|m| m.body.contains("usage limit, resets 17:00"))
        );
        assert!(t.hub.resume_usage_limits().unwrap().is_empty());
        // The team cannot go on, nor clear the flag itself.
        conflict(t.mv(&task, Testing));
        let mut req = PatchTaskRequest::new(t.coordinator());
        req.waiting = Some(None);
        assert!(conflict(t.hub.patch_task(&task.id, None, &req)).contains("usage limit"));

        // Reset 3 minutes ago (more than the 2-minute grace): cleared, and the Coordinator is told.
        let past = jgt_core::now_ms() - 3 * 60 * 1000;
        t.hub
            .add_task_event(&task.id, None, &finished(past))
            .unwrap();
        let before = inbox(&t.hub, &t.coord).len();
        let wake = t.hub.resume_usage_limits().unwrap();
        assert_eq!(
            wake.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            [t.coord.id.as_str()]
        );
        assert_eq!(t.get(&task).waiting, None);
        let got = inbox(&t.hub, &t.coord);
        assert_eq!(got.len(), before + 1);
        let text = &got.last().unwrap().body;
        assert!(
            text.starts_with("[jg-team-dev] Usage limit reset: resume JGT-1 \"feature\""),
            "{text}"
        );
        assert!(
            text.contains("Resume brief: /p/.team/runs/r/briefs/resume-coder-1.md"),
            "{text}"
        );
        // Once only.
        assert!(t.hub.resume_usage_limits().unwrap().is_empty());
        t.mv(&task, Testing).unwrap();
    }

    #[test]
    fn stalled_card_gets_one_ping_and_repinged_only_when_changed_or_after_window() {
        use crate::state::board::STALLED_AFTER_MS;

        let t = team();
        let task = t.working("stalled feature");
        let initial_updated = t
            .events(&task)
            .iter()
            .map(|e| e.created_at)
            .max()
            .unwrap_or(0)
            .max(t.get(&task).updated_at);
        let before = inbox(&t.hub, &t.coord).len();

        // Fresh card is not pinged.
        assert!(
            t.hub
                .check_stalled_tasks_at(initial_updated + 5 * 60 * 1000, STALLED_AFTER_MS)
                .unwrap()
                .is_empty()
        );
        assert_eq!(inbox(&t.hub, &t.coord).len(), before);

        // Stalled card (10 min old) gets one ping.
        let now = initial_updated + 10 * 60 * 1000;
        let wake = t.hub.check_stalled_tasks_at(now, STALLED_AFTER_MS).unwrap();
        assert_eq!(wake.len(), 1);
        assert_eq!(wake[0].id, t.coord.id);

        let msgs = inbox(&t.hub, &t.coord);
        assert_eq!(msgs.len(), before + 1);
        let expected_msg = format!(
            "[jg-team-dev] Task {} \"stalled feature\" has sat in Working for 10 min with no worker running. \
             Take the next step for your team mode: independent teams go to review and run tests in the pipeline; default teams record local test results before review, \
             or tell the user what blocks it.",
            task.key
        );
        let ping1 = msgs.last().unwrap();
        assert_eq!(ping1.body, expected_msg);
        assert_eq!(ping1.meta.get("relay_from"), Some(&serde_json::Value::Null));
        assert_eq!(ping1.meta["task_id"], task.id.as_str());

        // Not re-pinged on the next tick.
        let next_tick = now + 3000;
        assert!(
            t.hub
                .check_stalled_tasks_at(next_tick, STALLED_AFTER_MS)
                .unwrap()
                .is_empty()
        );
        assert_eq!(inbox(&t.hub, &t.coord).len(), before + 1);

        // Re-pinged after 30 minutes without changing.
        let later = now + 30 * 60 * 1000;
        let wake_later = t
            .hub
            .check_stalled_tasks_at(later, STALLED_AFTER_MS)
            .unwrap();
        assert_eq!(wake_later.len(), 1);
        let msgs_later = inbox(&t.hub, &t.coord);
        assert_eq!(msgs_later.len(), before + 2);
        assert!(
            msgs_later
                .last()
                .unwrap()
                .body
                .contains("has sat in Working for 40 min with no worker running")
        );

        // Card with a running worker is not pinged.
        let coder = session(&t.hub, "coder", "coder", WS, Some(&t.coord.id));
        t.hub
            .add_task_event(
                &task.id,
                None,
                &TaskEventRequest {
                    actor: t.coordinator(),
                    kind: TaskEventKind::WorkerStarted,
                    body: String::new(),
                    meta: serde_json::json!({ "worker": coder.id.clone(), "skill": "coder" }),
                },
            )
            .unwrap();
        assert_eq!(
            t.get(&task).current_worker.as_deref(),
            Some(coder.id.as_str())
        );
        let worker_now = later + 35 * 60 * 1000;
        assert!(
            t.hub
                .check_stalled_tasks_at(worker_now, STALLED_AFTER_MS)
                .unwrap()
                .is_empty()
        );
        assert_eq!(inbox(&t.hub, &t.coord).len(), before + 2);

        // Card with waiting is not pinged.
        t.hub
            .add_task_event(
                &task.id,
                None,
                &TaskEventRequest {
                    actor: as_session(&coder),
                    kind: TaskEventKind::WorkerFinished,
                    body: String::new(),
                    meta: serde_json::json!({ "worker": coder.id.clone() }),
                },
            )
            .unwrap();
        assert_eq!(t.get(&task).current_worker, None);

        let mut req = PatchTaskRequest::new(t.coordinator());
        req.waiting = Some(Some(WaitingInput {
            reason: "waiting on input".into(),
            question_id: None,
        }));
        t.hub.patch_task(&task.id, None, &req).unwrap();
        assert!(t.get(&task).waiting.is_some());

        let waiting_now = worker_now + 35 * 60 * 1000;
        assert!(
            t.hub
                .check_stalled_tasks_at(waiting_now, STALLED_AFTER_MS)
                .unwrap()
                .is_empty()
        );
        assert_eq!(inbox(&t.hub, &t.coord).len(), before + 2);

        // Clearing waiting and letting it stall pings again.
        let mut clear_req = PatchTaskRequest::new(t.coordinator());
        clear_req.waiting = Some(None);
        t.hub.patch_task(&task.id, None, &clear_req).unwrap();
        assert!(t.get(&task).waiting.is_none());

        let cleared_updated = t
            .events(&task)
            .iter()
            .map(|e| e.created_at)
            .max()
            .unwrap_or(0)
            .max(t.get(&task).updated_at);
        let fresh_after_clear = cleared_updated + 5 * 60 * 1000;
        assert!(
            t.hub
                .check_stalled_tasks_at(fresh_after_clear, STALLED_AFTER_MS)
                .unwrap()
                .is_empty()
        );
        assert_eq!(inbox(&t.hub, &t.coord).len(), before + 2);

        let stalled_again = cleared_updated + 10 * 60 * 1000;
        let wake_again = t
            .hub
            .check_stalled_tasks_at(stalled_again, STALLED_AFTER_MS)
            .unwrap();
        assert_eq!(wake_again.len(), 1);
        let msgs_again = inbox(&t.hub, &t.coord);
        assert_eq!(msgs_again.len(), before + 3);
    }

    #[test]
    fn stalled_card_long_worker_measured_from_finish_not_card_update() {
        use crate::state::board::STALLED_AFTER_MS;

        let t = team();
        let task = t.working("long worker feature");
        let t0 = t.get(&task).updated_at;
        let before = inbox(&t.hub, &t.coord).len();

        let coder = session(&t.hub, "coder", "coder", WS, Some(&t.coord.id));
        let ev_start = t
            .hub
            .add_task_event(
                &task.id,
                None,
                &TaskEventRequest {
                    actor: t.coordinator(),
                    kind: TaskEventKind::WorkerStarted,
                    body: String::new(),
                    meta: serde_json::json!({ "worker": coder.id.clone(), "skill": "coder" }),
                },
            )
            .unwrap();
        t.hub
            .db
            .board::<_, rusqlite::Error>(|b| {
                b.c.execute(
                    "UPDATE task_events SET created_at = ?1 WHERE id = ?2",
                    rusqlite::params![t0, ev_start.id],
                )?;
                Ok(())
            })
            .unwrap();

        // Worker finishes after 15 minutes (> threshold of 10 min).
        let t_finish = t0 + 15 * 60 * 1000;
        let ev_finish = t
            .hub
            .add_task_event(
                &task.id,
                None,
                &TaskEventRequest {
                    actor: as_session(&coder),
                    kind: TaskEventKind::WorkerFinished,
                    body: String::new(),
                    meta: serde_json::json!({ "worker": coder.id.clone() }),
                },
            )
            .unwrap();
        t.hub
            .db
            .board::<_, rusqlite::Error>(|b| {
                b.c.execute(
                    "UPDATE task_events SET created_at = ?1 WHERE id = ?2",
                    rusqlite::params![t_finish, ev_finish.id],
                )?;
                Ok(())
            })
            .unwrap();

        // 30 seconds after worker finished, the card's updated_at is 15.5 min old,
        // but last activity (the finish event) was only 30s ago -> no ping!
        let tick_after_finish = t_finish + 30 * 1000;
        assert!(
            t.hub
                .check_stalled_tasks_at(tick_after_finish, STALLED_AFTER_MS)
                .unwrap()
                .is_empty()
        );
        assert_eq!(inbox(&t.hub, &t.coord).len(), before);

        // 5 minutes after finish -> still within threshold -> no ping.
        let five_min_after_finish = t_finish + 5 * 60 * 1000;
        assert!(
            t.hub
                .check_stalled_tasks_at(five_min_after_finish, STALLED_AFTER_MS)
                .unwrap()
                .is_empty()
        );
        assert_eq!(inbox(&t.hub, &t.coord).len(), before);

        // 10 minutes (threshold) after finish -> exactly one ping.
        let stalled_now = t_finish + STALLED_AFTER_MS;
        let wake = t
            .hub
            .check_stalled_tasks_at(stalled_now, STALLED_AFTER_MS)
            .unwrap();
        assert_eq!(wake.len(), 1);
        assert_eq!(wake[0].id, t.coord.id);
        let msgs = inbox(&t.hub, &t.coord);
        assert_eq!(msgs.len(), before + 1);
        assert!(
            msgs.last()
                .unwrap()
                .body
                .contains("has sat in Working for 10 min with no worker running")
        );

        // Next tick: not re-pinged.
        assert!(
            t.hub
                .check_stalled_tasks_at(stalled_now + 3000, STALLED_AFTER_MS)
                .unwrap()
                .is_empty()
        );
        assert_eq!(inbox(&t.hub, &t.coord).len(), before + 1);
    }

    #[test]
    fn stalled_card_excludes_done_archived_and_git_columns() {
        use crate::state::board::STALLED_AFTER_MS;

        let t = team();
        let done = t.create(ActorRequest::User, "done task", None).unwrap();
        t.user_move(&done, Done);

        let archived = t.working("archived task");
        t.hub
            .db
            .board::<_, rusqlite::Error>(|b| b.archive(&archived.id))
            .unwrap();

        let git = t.create(ActorRequest::User, "git task", None).unwrap();
        t.user_move(&git, ToCommit);

        let before = inbox(&t.hub, &t.coord).len();
        let future = jgt_core::now_ms() + 100 * 60 * 1000;
        assert!(
            t.hub
                .check_stalled_tasks_at(future, STALLED_AFTER_MS)
                .unwrap()
                .is_empty()
        );
        assert_eq!(inbox(&t.hub, &t.coord).len(), before);
    }

    #[test]
    fn stalled_cards_deduplicate_coordinator_in_wake_list() {
        use crate::state::board::STALLED_AFTER_MS;

        let t = team();
        let mut config = t.hub.config();
        config.team.wip_limit = 2;
        *t.hub.config.write().unwrap() = config;

        let task1 = t.working("task 1");
        let task2 = t.working("task 2");
        let t_max = t
            .events(&task1)
            .iter()
            .chain(t.events(&task2).iter())
            .map(|e| e.created_at)
            .max()
            .unwrap_or(0)
            .max(t.get(&task1).updated_at)
            .max(t.get(&task2).updated_at);
        let before = inbox(&t.hub, &t.coord).len();

        let now = t_max + 10 * 60 * 1000;
        let wake = t.hub.check_stalled_tasks_at(now, STALLED_AFTER_MS).unwrap();
        // Both tasks stalled, coordinator notified for both, but wake list deduplicates coordinator.
        assert_eq!(wake.len(), 1);
        assert_eq!(wake[0].id, t.coord.id);
        assert_eq!(inbox(&t.hub, &t.coord).len(), before + 2);
    }

    #[test]
    fn stalled_card_skips_when_no_coordinator() {
        use crate::state::board::STALLED_AFTER_MS;

        let t = team();
        let task = t.working("task without coordinator");
        let t0 = t.get(&task).updated_at;
        // Move task to a workspace with no coordinator.
        t.hub
            .db
            .board::<_, rusqlite::Error>(|b| {
                b.c.execute(
                    "UPDATE tasks SET workspace = 'no-coord-ws' WHERE id = ?1",
                    rusqlite::params![task.id],
                )?;
                Ok(())
            })
            .unwrap();

        let now = t0 + 10 * 60 * 1000;
        let wake = t.hub.check_stalled_tasks_at(now, STALLED_AFTER_MS).unwrap();
        assert!(wake.is_empty());
        // Verify no NO_COORDINATOR note was logged.
        let events = t.hub.db.board(|b| b.events(&task.id)).unwrap();
        assert!(!events.iter().any(|e| e.body.contains("Coordinator")));
    }

    #[test]
    fn stalled_card_ignores_review_waiting_for_user() {
        use crate::state::board::STALLED_AFTER_MS;

        let t = team();
        let mut config = t.hub.config();
        config.team.wip_limit = 5;
        *t.hub.config.write().unwrap() = config;

        // 1. A Review card with Changes review_result (waiting for user).
        let card_changes = t.working("card changes");
        let card_changes = t.pass(&card_changes, ReviewDecision::Changes, vec![high()]);
        assert_eq!(card_changes.status, Review);
        assert!(card_changes.current_worker.is_none());
        assert_eq!(
            card_changes.review_result.as_ref().map(|r| r.decision),
            Some(ReviewDecision::Changes)
        );

        let t_changes = t
            .events(&card_changes)
            .iter()
            .map(|e| e.created_at)
            .max()
            .unwrap_or(0)
            .max(t.get(&card_changes).updated_at);
        let before = inbox(&t.hub, &t.coord).len();

        // Past the threshold, card_changes is NOT pinged.
        let wake = t
            .hub
            .check_stalled_tasks_at(t_changes + STALLED_AFTER_MS, STALLED_AFTER_MS)
            .unwrap();
        assert!(wake.is_empty());
        assert_eq!(inbox(&t.hub, &t.coord).len(), before);

        // 2. A Review card with an Approved review_result (ready for Done/git).
        let card_approved = t.working("card approved");
        let card_approved = t.pass(&card_approved, ReviewDecision::Approved, vec![]);
        assert_eq!(card_approved.status, Review);
        assert!(card_approved.current_worker.is_none());
        assert_eq!(
            card_approved.review_result.as_ref().map(|r| r.decision),
            Some(ReviewDecision::Approved)
        );

        // 3. A Review card with no review yet (waiting for reviewer).
        let card_no_review = t.working("card no review");
        t.mv(&card_no_review, Testing).unwrap();
        t.test(&card_no_review, TestStatus::Pass).unwrap();
        let card_no_review = t.mv(&card_no_review, Review).unwrap();
        assert_eq!(card_no_review.status, Review);
        assert!(card_no_review.current_worker.is_none());
        assert!(card_no_review.review_result.is_none());

        let t_max = [&card_changes, &card_approved, &card_no_review]
        .into_iter()
        .map(|c| {
            t.events(c)
                .iter()
                .map(|e| e.created_at)
                .max()
                .unwrap_or(0)
                .max(t.get(c).updated_at)
        })
        .max()
        .unwrap_or(0);

        let now = t_max + STALLED_AFTER_MS;
        let before_stalled = inbox(&t.hub, &t.coord).len();
        let wake = t.hub.check_stalled_tasks_at(now, STALLED_AFTER_MS).unwrap();

        // The coordinator is woken for card_approved and card_no_review, but NOT for card_changes.
        assert_eq!(wake.len(), 1);
        assert_eq!(wake[0].id, t.coord.id);

        let msgs = inbox(&t.hub, &t.coord);
        assert_eq!(msgs.len(), before_stalled + 2);

        let pinged_task_ids: Vec<&str> = msgs[before_stalled..]
            .iter()
            .map(|m| m.meta["task_id"].as_str().unwrap())
            .collect();

        assert!(!pinged_task_ids.contains(&card_changes.id.as_str()));
        assert!(pinged_task_ids.contains(&card_approved.id.as_str()));
        assert!(pinged_task_ids.contains(&card_no_review.id.as_str()));
    }

    #[test]
    fn a_usage_limit_does_not_replace_an_open_question() {
        let t = team();
        let coder = session(&t.hub, "coder", "coder", WS, Some(&t.coord.id));
        let task = t.working("feature");
        let mut req = PatchTaskRequest::new(t.coordinator());
        req.waiting = Some(Some(WaitingInput {
            reason: "which color?".into(),
            question_id: None,
        }));
        t.hub.patch_task(&task.id, None, &req).unwrap();
        t.hub
            .add_task_event(
                &task.id,
                None,
                &TaskEventRequest {
                actor: as_session(&coder),
                kind: TaskEventKind::WorkerFinished,
                body: String::new(),
                meta: serde_json::json!({ "usage_limit": { "resets": "17:00", "until": 1 } }),
                },
            )
            .unwrap();
        assert_eq!(
            t.get(&task).waiting.map(|w| w.kind),
            Some(WaitingKind::Question)
        );
    }

    // ── K-4: comments, notifications, archive ───────────────────────────────

    #[test]
    fn a_comment_reaches_the_coordinator() {
        let t = team();
        let task = t.create(ActorRequest::User, "navbar", None).unwrap();
        let comment = |actor| TaskEventRequest {
            actor,
            kind: TaskEventKind::Comment,
            body: " make it blue ".into(),
            meta: serde_json::Value::Null,
        };
        t.hub
            .add_task_event(&task.id, None, &comment(ActorRequest::User))
            .unwrap();
        let got = inbox(&t.hub, &t.coord);
        assert_eq!(got.len(), 1);
        assert_eq!(
            got[0].body,
            "[jg-team-dev] Comment on JGT-1 \"navbar\": make it blue"
        );
        assert_eq!(got[0].meta["task_id"], task.id.as_str());
        // The Coordinator's own comments are not echoed back to it.
        t.hub
            .add_task_event(&task.id, None, &comment(t.coordinator()))
            .unwrap();
        assert_eq!(inbox(&t.hub, &t.coord).len(), 1);
    }

    #[test]
    fn done_and_waiting_post_a_notify_message() {
        let t = team();
        // Waiting set by the Coordinator (an open question).
        let task = t.working("question");
        let mut req = PatchTaskRequest::new(t.coordinator());
        req.waiting = Some(Some(WaitingInput {
            reason: "which color?".into(),
            question_id: None,
        }));
        t.hub.patch_task(&task.id, None, &req).unwrap();
        let n = notices(&t.hub, &t.coord);
        assert_eq!(n.len(), 1);
        assert_eq!(n[0].meta_str("title"), Some("JGT-1 is waiting for you"));
        assert_eq!(n[0].meta_str("level"), Some("warning"));
        assert_eq!(n[0].meta["task_id"], task.id.as_str());
        assert!(n[0].body.contains("which color?"));
        // Clearing it is not news.
        let mut req = PatchTaskRequest::new(t.coordinator());
        req.waiting = Some(None);
        t.hub.patch_task(&task.id, None, &req).unwrap();
        assert_eq!(notices(&t.hub, &t.coord).len(), 1);
        t.user_move(&task, Backlog);

        // Done by the team is announced; the user's own move to Done is not.
        let done = t.working("done");
        t.pass(&done, ReviewDecision::Approved, vec![]);
        t.mv(&done, Done).unwrap();
        assert!(
            notices(&t.hub, &t.coord)
                .iter()
                .any(|m| m.meta_str("title") == Some("JGT-2 is Done"))
        );
        let mine = t.create(ActorRequest::User, "mine", None).unwrap();
        t.user_move(&mine, Done);
        assert!(
            !notices(&t.hub, &t.coord)
                .iter()
                .any(|m| m.meta_str("title") == Some("JGT-3 is Done"))
        );
    }

    fn done_task(t: &Team, title: &str, days_ago: i64) -> Task {
        let task = t.create(ActorRequest::User, title, None).unwrap();
        t.user_move(&task, Done);
        let at = jgt_core::now_ms() - days_ago * 24 * 60 * 60 * 1000;
        t.hub
            .db
            .board::<_, rusqlite::Error>(|b| {
                b.set_columns(&task.id, &[("done_at", &at as &dyn rusqlite::ToSql)])
            })
            .unwrap();
        t.get(&task)
    }

    #[test]
    fn done_tasks_are_archived_after_seven_days() {
        let t = team();
        let old = done_task(&t, "old", 8);
        let recent = done_task(&t, "recent", 6);
        let mut rx = t.hub.subscribe();
        assert_eq!(t.hub.archive_done_tasks().unwrap(), 1);
        assert!(t.get(&old).archived);
        assert!(!t.get(&recent).archived);
        assert_eq!(
            t.get(&recent).position,
            0,
            "Done is numbered again without the archived task"
        );
        assert!(
            t.events(&old)
                .iter()
                .any(|e| e.kind == TaskEventKind::Archived && e.actor == Actor::Hub)
        );
        let mut events = vec![];
        while let Ok(e) = rx.try_recv() {
            events.push(e);
        }
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::Task { task } if task.id == old.id && task.archived))
        );
        let shown: Vec<String> = t
            .hub
            .tasks(WS, false)
            .unwrap()
            .into_iter()
            .map(|x| x.title)
            .collect();
        assert_eq!(shown, ["recent"]);
        assert_eq!(
            t.hub.tasks(WS, true).unwrap().len(),
            2,
            "archived tasks are kept"
        );
        assert_eq!(t.hub.archive_done_tasks().unwrap(), 0, "once");
    }

    #[test]
    fn moving_an_archived_task_unarchives_it() {
        let t = team();
        let old = done_task(&t, "old", 8);
        t.hub.archive_done_tasks().unwrap();
        let reopened = t.user_move(&old, OnQueue);
        assert!(!reopened.archived);
        assert_eq!(reopened.done_at, None);
        assert_eq!(t.hub.tasks(WS, false).unwrap().len(), 1);
    }

    #[test]
    fn delete_workspace_removes_sessions_and_tasks_but_keeps_counters() {
        let hub = hub();
        let folder_a = "/tmp/test/folder-a";
        let folder_b = "/tmp/test/folder-b";

        let coord_a = session(&hub, "coord_a", jgt_core::COORDINATOR, folder_a, None);
        let worker_a = session(&hub, "worker_a", "coder", folder_a, Some(&coord_a.id));
        let archived_a = session(&hub, "archived_a", "reviewer", folder_a, Some(&coord_a.id));
        hub.patch(
            &archived_a.id,
            &PatchSessionRequest {
                archived: Some(true),
                ..Default::default()
            },
            true,
        )
        .unwrap();

        let coord_b = session(&hub, "coord_b", jgt_core::COORDINATOR, folder_b, None);
        let worker_b = session(&hub, "worker_b", "coder", folder_b, Some(&coord_b.id));

        let task_a1 = hub
            .create_task(&CreateTaskRequest {
            actor: ActorRequest::User,
            workspace: folder_a.into(),
            title: "task a1".into(),
            description: String::new(),
            priority: None,
            status: None,
            parent_id: None,
            depends_on: Vec::new(),
            })
            .unwrap();
        let task_a2 = hub
            .create_task(&CreateTaskRequest {
            actor: ActorRequest::User,
            workspace: folder_a.into(),
            title: "task a2".into(),
            description: String::new(),
            priority: None,
            status: None,
            parent_id: None,
            depends_on: Vec::new(),
            })
            .unwrap();
        assert_eq!(
            (task_a1.key.as_str(), task_a2.key.as_str()),
            ("JGT-1", "JGT-2")
        );

        let task_b1 = hub
            .create_task(&CreateTaskRequest {
            actor: ActorRequest::User,
            workspace: folder_b.into(),
            title: "task b1".into(),
            description: String::new(),
            priority: None,
            status: None,
            parent_id: None,
            depends_on: Vec::new(),
            })
            .unwrap();
        assert_eq!(task_b1.key.as_str(), "JGT-1");

        let all_sessions = hub.db.sessions(true).unwrap();
        assert!(all_sessions.iter().any(|s| s.id == coord_a.id));
        assert!(all_sessions.iter().any(|s| s.id == worker_a.id));
        assert!(all_sessions.iter().any(|s| s.id == archived_a.id));
        assert!(all_sessions.iter().any(|s| s.id == coord_b.id));
        assert!(all_sessions.iter().any(|s| s.id == worker_b.id));

        assert_eq!(hub.tasks(folder_a, true).unwrap().len(), 2);
        assert_eq!(hub.tasks(folder_b, true).unwrap().len(), 1);

        hub.delete_workspace(&format!("{folder_a}/")).unwrap();

        let remaining_sessions = hub.db.sessions(true).unwrap();
        assert!(!remaining_sessions.iter().any(|s| s.id == coord_a.id));
        assert!(!remaining_sessions.iter().any(|s| s.id == worker_a.id));
        assert!(!remaining_sessions.iter().any(|s| s.id == archived_a.id));

        assert!(hub.tasks(folder_a, true).unwrap().is_empty());

        assert!(remaining_sessions.iter().any(|s| s.id == coord_b.id));
        assert!(remaining_sessions.iter().any(|s| s.id == worker_b.id));
        assert_eq!(hub.tasks(folder_b, true).unwrap().len(), 1);
        assert_eq!(
            hub.task(&task_b1.id, Some(folder_b)).unwrap().id,
            task_b1.id
        );

        let task_a3 = hub
            .create_task(&CreateTaskRequest {
                actor: ActorRequest::User,
                workspace: folder_a.into(),
                title: "task a3".into(),
                description: String::new(),
                priority: None,
                status: None,
                parent_id: None,
                depends_on: Vec::new(),
            })
            .unwrap();
        assert_eq!(task_a3.key, "JGT-3");
    }

    // ── M4: git column routing, refusals, user moves, wip, follow-up, notify ──

    #[test]
    fn independent_team_refuses_agent_moves_into_hidden_columns_but_keeps_user_moves() {
        let folder = temp_project("independent-moves");
        let t = team_in(folder.to_str().unwrap());
        set_team_type(&t, TeamType::Independent);

        for (index, to) in [ToCommit, ToPush, ToOpenPr].into_iter().enumerate() {
            let task = t
                .create(ActorRequest::User, &format!("card-{index}"), None)
                .unwrap();
            let why = conflict(t.mv(&task, to));
            assert!(why.contains("hidden for independent teams"), "{why}");
            assert_eq!(t.get(&task).status, Backlog);
            assert_eq!(t.user_move(&task, to).status, to);
        }

        let task = t.create(ActorRequest::User, "worker-card", None).unwrap();
        let worker_move = t.hub.move_task(
            &task.id,
            None,
            &MoveTaskRequest {
                actor: ActorRequest::Session {
                    session: t.coder.id.clone(),
                },
                to: ToCommit,
                position: None,
                reason: None,
            },
        );
        assert!(conflict(worker_move).contains("hidden for independent teams"));
        let ordinary_worker_move = t.hub.move_task(
            &task.id,
            None,
            &MoveTaskRequest {
                actor: ActorRequest::Session {
                    session: t.coder.id.clone(),
                },
                to: OnQueue,
                position: None,
                reason: None,
            },
        );
        forbidden(ordinary_worker_move);
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn independent_done_requests_route_to_merge_with_only_premerge_steps_for_every_git_policy() {
        let folder = repo_without_remote("independent-routing");
        let t = team_in(folder.to_str().unwrap());
        set_team_type(&t, TeamType::Independent);
        for bits in 0..16u8 {
            let switches = [bits & 1 != 0, bits & 2 != 0, bits & 4 != 0, bits & 8 != 0];
            t.set_git_switches(switches[0], switches[1], switches[2], switches[3]);
            let task = t.working(&format!("feature-{bits}"));
            let reviewed = t.pass(&task, ReviewDecision::Approved, vec![]);
            let resp = t.mv_full(&reviewed, Done).unwrap();
            assert_eq!(resp.task.status, ToMerge, "{switches:?}");
            assert_eq!(
                resp.git_steps,
                ["commit", "push", "open_pr"],
                "{switches:?}"
            );
            assert!(
                !resp.git_steps.iter().any(|step| step == "merge_pr"),
                "{switches:?}"
            );

            let events = t.events(&resp.task);
            let move_event = events
                .iter()
                .rfind(|event| event.kind == TaskEventKind::Moved)
                .unwrap();
            assert_eq!(
                move_event.body,
                "routed to To merge for independent Git work"
            );
        }
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn review_only_reopens_misrouted_card_and_requires_complete_evidence_to_finish() {
        use jgt_core::{ReviewScope, ReviewScopeKind};
        let folder = temp_project("review-only");
        let t = team_in(folder.to_str().unwrap());
        set_team_type(&t, TeamType::Independent);
        let task = t.working("Review merged candidate");
        let head = boundary_fixture(&task, 1);
        let git = |args: &[&str]| {
            assert!(std::process::Command::new("git").arg("-C").arg(&folder)
                .args(args).status().unwrap().success());
        };
        git(&["update-ref", "refs/remotes/origin/main", &head]);
        git(&["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"]);
        let prefix = jgt_core::commit_plan::epoch_prefix(&task.key, 1);
        git(&["update-ref", "-d", &format!("{prefix}rounds/000001-000001/end")]);
        t.mv(&task, Review).unwrap();
        let scope = |kind, limitations: &str| Some(ReviewScope {
            kind, reviewed: format!("candidate {head}"), limitations: limitations.into(),
        });
        t.review_with_scope(&task, ReviewDecision::Approved, vec![],
            scope(ReviewScopeKind::Limited, "live observations still required")).unwrap();
        let routed = t.mv_full(&task, Done).unwrap();
        assert_eq!(routed.task.status, ToMerge);
        let evidence = "review-only: candidate and gameplay observations recorded";
        assert!(conflict(t.mv_with_reason(&task, Done, evidence)).contains("full approved review"));
        forbidden(t.hub.move_task(&task.id, None, &MoveTaskRequest {
            actor: ActorRequest::Session { session: t.coder.id.clone() },
            to: Review, position: None, reason: Some(evidence.into()),
        }));
        let reopened = t.mv_with_reason(&task, Review, "review-only: finish observing gameplay").unwrap();
        assert_eq!(reopened.task.status, Review);
        assert!(reopened.task.review_result.is_none());
        assert!(reopened.git_steps.is_empty());
        t.review_with_scope(&task, ReviewDecision::Approved, vec![], scope(ReviewScopeKind::Full, "")).unwrap();
        let draft = folder.join(".team/worktrees").join(task.key.to_lowercase()).join("draft");
        std::fs::write(&draft, "unreviewed work").unwrap();
        assert!(conflict(t.mv_with_reason(&task, Done, evidence)).contains("clean task branch"));
        assert_eq!(t.get(&task).status, Review);
        std::fs::remove_file(draft).unwrap();
        let done = t.mv_with_reason(&task, Done, evidence).unwrap();
        assert_eq!(done.task.status, Done);
        assert!(done.git_steps.is_empty() && done.branch.is_none());
        let events = t.events(&task);
        assert!(events.iter().any(|e| e.meta["review_only"] == true && e.meta["to"] == "done"));
        assert_eq!(events.iter().filter(|e| e.kind == TaskEventKind::ReviewResult).count(), 2);
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn independent_done_requests_require_a_review_but_not_local_tests() {
        let folder = temp_project("independent-done-gates");
        let t = team_in(folder.to_str().unwrap());
        set_team_type(&t, TeamType::Independent);

        let no_test = t.working("no test");
        t.user_move(&no_test, Review);
        let why = conflict(t.user_mv_full(&no_test, Done));
        assert!(why.contains("needs a review of this pass"), "{why}");
        assert_eq!(t.get(&no_test).status, Review);
        t.user_move(&no_test, Backlog);

        let no_review = t.working("no review");
        assert!(t.mv(&no_review, Testing).is_err());
        t.mv(&no_review, Review).unwrap();
        assert!(t.get(&no_review).test_result.is_none());
        let why = conflict(t.user_mv_full(&no_review, Done));
        assert!(why.contains("needs a review of this pass"), "{why}");
        assert_eq!(t.get(&no_review).status, Review);
        t.user_move(&no_review, Backlog);

        let untested_manual_move = t.working("untested manual move");
        let resp = t.user_mv_full(&untested_manual_move, ToMerge).unwrap();
        assert_eq!(resp.task.status, ToMerge);
        assert!(resp.git_steps.is_empty());

        let reviewed = t.working("manual ready move");
        let reviewed = t.pass(&reviewed, ReviewDecision::Approved, vec![]);
        let resp = t.user_mv_full(&reviewed, Done).unwrap();
        assert_eq!(resp.task.status, ToMerge);
        assert_eq!(resp.git_steps, ["commit", "push", "open_pr"]);
        assert!(!resp.git_steps.iter().any(|step| step == "merge_pr"));
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn independent_done_gate_refuses_every_actor_and_ignores_display_metadata() {
        let folder = temp_project("independent-done-gate");
        let t = team_in(folder.to_str().unwrap());
        let task = t.create(ActorRequest::User, "pending merge", None).unwrap();
        let task = t.user_move(&task, ToMerge);
        assert!(
            t.hub
                .db
                .board(|b| b.task_merge_binding(&task.id))
                .unwrap()
                .is_none()
        );
        let mut display = PatchTaskRequest::new(t.coordinator());
        display.pr_url = Some(Some("https://example.test/pull/123".into()));
        display.pipeline_status = Some(jgt_core::PipelineStatus::Passed);
        let task = t.hub.patch_task(&task.id, None, &display).unwrap();
        set_team_type(&t, TeamType::Independent);

        let user_why = conflict(t.hub.move_task(
            &task.id,
            None,
            &MoveTaskRequest {
                actor: ActorRequest::User,
                to: Done,
                position: None,
                reason: Some("PR merged".into()),
            },
        ));
        assert!(
            user_why.contains("matching pull request is merged"),
            "{user_why}"
        );

        let coordinator_why = conflict(t.mv_with_reason(&task, Done, "the PR is merged"));
        assert!(
            coordinator_why.contains("matching pull request is merged"),
            "{coordinator_why}"
        );

        let worker_move = t.hub.move_task(
            &task.id,
            None,
            &MoveTaskRequest {
                actor: as_session(&t.coder),
                to: Done,
                position: None,
                reason: Some("merged".into()),
            },
        );
        forbidden(worker_move);
        let unchanged = t.get(&task);
        assert_eq!(unchanged.status, ToMerge);
        assert_eq!(
            unchanged.pr_url.as_deref(),
            Some("https://example.test/pull/123")
        );
        assert_eq!(unchanged.pipeline_status, jgt_core::PipelineStatus::Passed);
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn independent_multi_repository_rejects_single_pr_fallback() {
        let folder = temp_project("merge-multi-fallback");
        let t = team_in(folder.to_str().unwrap());
        set_team_type(&t, TeamType::Independent);
        // A legacy single-branch binding can predate the child repositories.
        let task = task_in_to_merge(&t, "partial merge", true);
        let expected = expected_merge_identity(&t, &task);
        let verifier = std::sync::Arc::new(FakeMergeVerifier::new(
            &t.ws,
            Ok(Some(expected.repository.clone())),
            Ok(Some(PullRequestVerification {
                verified_for: expected.clone(),
                pull_request: observed_merge(&expected),
            })),
        ));
        t.hub.set_merge_verifier_for_test(verifier.clone());
        for child in ["api", "web"] {
            std::fs::create_dir_all(folder.join(child).join(".git")).unwrap();
        }
        let why = conflict(t.mv_full(&task, Done));
        assert!(why.contains("trusted expected repository"), "{why}");
        assert_eq!(t.get(&task).status, ToMerge);
        assert!(verifier.requests.lock().unwrap().is_empty());

        let working = t.working("multi repository review");
        let reviewed = t.pass(&working, ReviewDecision::Approved, vec![]);
        assert!(t.mv_full(&reviewed, Done).is_err());
        assert_eq!(t.get(&reviewed).status, Review);
        let _ = std::fs::remove_dir_all(folder);
        let why = conflict(t.mv_full(&task, Done));
        assert!(why.contains("trusted expected repository"), "{why}");
        assert_eq!(t.get(&task).status, ToMerge);
    }

    #[test]
    fn independent_done_rejects_a_matching_merged_pr_without_reviewed_content_evidence() {
        let folder = temp_project("merge-verify-success");
        let t = team_in(folder.to_str().unwrap());
        set_team_type(&t, TeamType::Independent);
        let task = task_in_to_merge(&t, "verified pull request", true);
        let expected = expected_merge_identity(&t, &task);
        let verifier = std::sync::Arc::new(FakeMergeVerifier::new(
            &t.ws,
            Ok(Some(expected.repository.clone())),
            Ok(Some(PullRequestVerification {
                verified_for: expected.clone(),
                pull_request: observed_merge(&expected),
            })),
        ));
        t.hub.set_merge_verifier_for_test(verifier.clone());

        let why = conflict(t.mv_full(&task, Done));
        assert!(
            why.contains("reviewed-content-to-PR evidence is unavailable"),
            "{why}"
        );
        assert_eq!(t.get(&task).status, ToMerge);
        let requests = verifier.requests.lock().unwrap();
        assert_eq!(requests.as_slice(), [expected]);
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn reopened_task_cannot_complete_using_an_old_merged_pr_on_the_reused_branch() {
        let folder = temp_project("merge-reused-branch");
        let t = team_in(folder.to_str().unwrap());
        let working = t.working("reused branch");
        let reviewed = t.pass(&working, ReviewDecision::Approved, vec![]);
        let mut patch = PatchTaskRequest::new(t.coordinator());
        patch.pr_url = Some(Some("https://example.test/org/project/pull/42".into()));
        let reviewed = t.hub.patch_task(&reviewed.id, None, &patch).unwrap();
        let done = t.user_mv_full(&reviewed, Done).unwrap().task;
        assert_eq!(done.status, Done);
        let reopened = t.user_move(&done, OnQueue);
        set_team_type(&t, TeamType::Independent);
        let working = t.mv(&reopened, Working).unwrap();
        let reviewed = t.pass(&working, ReviewDecision::Approved, vec![]);
        let task = t.mv_full(&reviewed, Done).unwrap().task;
        assert_eq!(task.pr_url, done.pr_url);
        let expected = expected_merge_identity(&t, &task);
        let verifier = std::sync::Arc::new(FakeMergeVerifier::new(
            &t.ws,
            Ok(Some(expected.repository.clone())),
            Ok(Some(PullRequestVerification {
                verified_for: expected.clone(),
                pull_request: observed_merge(&expected),
            })),
        ));
        let tree = "b".repeat(40);
        t.hub.db.board(|b| b.c.execute("UPDATE task_merge_bindings SET reviewed_tree = ?1 WHERE task_id = ?2", rusqlite::params![tree, task.id]).map(|_| ())).unwrap();
        *verifier.tree.lock().unwrap() = Some(ReviewedTree::new(&tree).unwrap());
        t.hub.set_merge_verifier_for_test(verifier.clone());
        let why = conflict(t.mv_full(&task, Done));
        assert!(
            why.contains("earlier task cycle"),
            "{why}"
        );
        assert_eq!(t.get(&task).status, ToMerge);
        assert_eq!(verifier.requests.lock().unwrap().as_slice(), [expected]);
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn default_team_can_move_from_to_merge_to_done_without_reviewed_content_evidence() {
        let t = team();
        t.set_git_switches(true, true, true, false);
        let working = t.working("default completion");
        let reviewed = t.pass(&working, ReviewDecision::Approved, vec![]);
        let task = t.mv_full(&reviewed, Done).unwrap().task;
        assert_eq!(task.status, ToMerge);
        assert_eq!(t.user_mv_full(&task, Done).unwrap().task.status, Done);
    }

    #[test]
    fn hub_rejects_synthetic_merges_after_restart_without_reviewed_content_evidence() {
        for (provider, repository, program) in [
            (HostingProvider::GitHub, "org/project", "gh"),
            (HostingProvider::GitLab, "org/group/project", "glab"),
        ] {
            let folder = temp_project(&format!("merge-restart-{program}"));
            let workspace = folder.join("workspace");
            std::fs::create_dir_all(&workspace).unwrap();
            let data_dir = folder.join("data");
            std::fs::create_dir_all(&data_dir).unwrap();
            let db_path = folder.join("hub.db");
            let workspace = workspace.to_str().unwrap().to_string();
            let response = std::sync::Arc::new(std::sync::Mutex::new(None));
            let commands = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let verifier = recording_cli_verifier(
                &workspace,
                provider,
                repository,
                response.clone(),
                commands.clone(),
            );

            let t = team_with_verifier_in(&workspace, &data_dir, &db_path, verifier.clone());
            set_team_type_at(&t, &data_dir, TeamType::Independent);
            let task = task_in_to_merge(&t, "verified after restart", true);
            let binding = t
                .hub
                .db
                .board(|b| b.task_merge_binding(&task.id))
                .unwrap()
                .unwrap();
            assert_eq!(binding.task_title, task.title);
            assert_eq!(binding.branch, "feature/jgt-1-verified-after-restart");
            *response.lock().unwrap() = Some(synthetic_provider_response(
                provider,
                repository,
                repository,
                &binding.branch,
                &binding.branch,
                true,
            ));
            drop(t);

            let restarted = team_with_verifier_in(&workspace, &data_dir, &db_path, verifier);
            let reloaded = restarted.hub.task(&task.id, None).unwrap();
            let reopened_binding = restarted
                .hub
                .db
                .board(|b| b.task_merge_binding(&task.id))
                .unwrap()
                .unwrap();
            assert_eq!(reopened_binding, binding);
            let why = conflict(restarted.mv_full(&reloaded, Done));
            assert!(
                why.contains("reviewed-content-to-PR evidence is unavailable"),
                "{program}: {why}"
            );
            assert_eq!(restarted.get(&reloaded).status, ToMerge);
            let commands = commands.lock().unwrap();
            assert_eq!(commands.len(), 1, "{program}");
            assert_eq!(commands[0].program, program);
            assert!(
                commands[0]
                    .argv
                    .iter()
                    .any(|argument| argument.contains("42")),
                "{commands:?}"
            );
            drop(commands);
            drop(restarted);
            let _ = std::fs::remove_dir_all(&folder);
        }
    }

    #[test]
    fn production_hub_resolves_repository_identity_without_running_a_cli_when_unregistered() {
        let folder = temp_project("production-merge-verifier-no-identity");
        let workspace = folder.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let data_dir = folder.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let db_path = folder.join("hub.db");
        let workspace = workspace.to_str().unwrap().to_string();
        let t = team_with_host_verifier_in(&workspace, &data_dir, &db_path);
        set_team_type_at(&t, &data_dir, TeamType::Independent);
        let task = task_in_to_merge(&t, "unregistered repository", true);

        let why = conflict(t.mv_full(&task, Done));
        assert!(
            why.contains("trusted expected repository is missing"),
            "{why}"
        );
        assert_eq!(t.get(&task).status, ToMerge);
        drop(t);
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn cli_provider_failures_wrong_repository_branch_and_open_pr_stay_in_to_merge() {
        #[derive(Clone, Copy)]
        enum Fault {
            MissingCli,
            BadResponse,
            WrongRepository,
            WrongBranch,
            Open,
        }

        let cases = [
            (HostingProvider::GitHub, "org/project", Fault::MissingCli),
            (HostingProvider::GitHub, "org/project", Fault::BadResponse),
            (
                HostingProvider::GitHub,
                "org/project",
                Fault::WrongRepository,
            ),
            (HostingProvider::GitHub, "org/project", Fault::WrongBranch),
            (HostingProvider::GitHub, "org/project", Fault::Open),
            (
                HostingProvider::GitLab,
                "org/group/project",
                Fault::MissingCli,
            ),
            (
                HostingProvider::GitLab,
                "org/group/project",
                Fault::BadResponse,
            ),
            (
                HostingProvider::GitLab,
                "org/group/project",
                Fault::WrongRepository,
            ),
            (
                HostingProvider::GitLab,
                "org/group/project",
                Fault::WrongBranch,
            ),
            (HostingProvider::GitLab, "org/group/project", Fault::Open),
        ];

        for (index, (provider, repository, fault)) in cases.into_iter().enumerate() {
            let folder = temp_project(&format!("cli-merge-failure-{index}"));
            let t = team_in(folder.to_str().unwrap());
            set_team_type(&t, TeamType::Independent);
            let task = task_in_to_merge(&t, "failed provider check", true);
            let binding = t
                .hub
                .db
                .board(|b| b.task_merge_binding(&task.id))
                .unwrap()
                .unwrap();
            let response_repository = if matches!(fault, Fault::WrongRepository) {
                "other/repository"
            } else {
                repository
            };
            let response_branch = if matches!(fault, Fault::WrongBranch) {
                "other-branch"
            } else {
                &binding.branch
            };
            let response = match fault {
                Fault::MissingCli => None,
                Fault::BadResponse => Some("not-json".into()),
                Fault::WrongRepository | Fault::WrongBranch | Fault::Open => {
                    Some(synthetic_provider_response(
                        provider,
                        repository,
                        response_repository,
                        &binding.branch,
                        response_branch,
                        !matches!(fault, Fault::Open),
                    ))
                }
            };
            let response = std::sync::Arc::new(std::sync::Mutex::new(response));
            let commands = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let verifier = recording_cli_verifier(
                &task.workspace,
                provider,
                repository,
                response,
                commands.clone(),
            );
            t.hub.set_merge_verifier_for_test(verifier);

            let why = conflict(t.mv_full(&task, Done));
            assert!(
                why.contains("matching pull request is merged"),
                "case {index}: {why}"
            );
            assert_eq!(t.get(&task).status, ToMerge, "case {index}");
            assert_eq!(commands.lock().unwrap().len(), 1, "case {index}");
            let _ = std::fs::remove_dir_all(&folder);
        }
    }

    #[test]
    fn independent_done_rejects_a_changed_title_or_git_policy_without_reviewed_content_evidence() {
        for change_title in [true, false] {
            let folder = temp_project(if change_title {
                "merge-title-changed"
            } else {
                "merge-policy-changed"
            });
            let t = team_in(folder.to_str().unwrap());
            set_team_type(&t, TeamType::Independent);
            let task = task_in_to_merge(&t, "bound task title", true);
            let mut expected = expected_merge_identity(&t, &task);
            if change_title {
                let mut patch = PatchTaskRequest::new(ActorRequest::User);
                patch.title = Some("edited after branch binding".into());
                t.hub.patch_task(&task.id, None, &patch).unwrap();
            } else {
                let mut config = t.hub.config();
                config.git.branch_pattern = "changed/{key}".into();
                *t.hub.config.write().unwrap() = config;
            }

            expected.task_updated_at = t.get(&task).updated_at;
            let verifier = std::sync::Arc::new(FakeMergeVerifier::new(
                &t.ws,
                Ok(Some(expected.repository.clone())),
                Ok(Some(PullRequestVerification {
                    verified_for: expected.clone(),
                    pull_request: observed_merge(&expected),
                })),
            ));
            t.hub.set_merge_verifier_for_test(verifier.clone());
            let why = conflict(t.mv_full(&task, Done));
            assert!(
                why.contains("reviewed-content-to-PR evidence is unavailable"),
                "{why}"
            );
            assert_eq!(t.get(&task).status, ToMerge);
            assert_eq!(verifier.requests.lock().unwrap()[0].branch, expected.branch);
            let _ = std::fs::remove_dir_all(&folder);
        }
    }

    #[test]
    fn default_git_routing_uses_bound_multi_repository_branch() {
        let folder = temp_project("multi-branch-routing");
        let t = team_in(folder.to_str().unwrap());
        t.set_git_switches(true, true, true, true);
        let task = t.working("multi branch");
        for name in ["api", "web"] {
            let source = folder.join(name);
            std::fs::create_dir_all(&source).unwrap();
            let git = |args: &[&str]| {
                let out = std::process::Command::new("git").arg("-C").arg(&source).args(args).output().unwrap();
                assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            };
            git(&["init", "-q", "-b", "main"]);
            git(&["-c", "user.name=Test", "-c", "user.email=test@example.test", "commit", "--allow-empty", "-qm", "base"]);
            let worktree = folder.join(".team/worktrees/jgt-1").join(name);
            std::fs::create_dir_all(worktree.parent().unwrap()).unwrap();
            git(&["worktree", "add", "-q", "-b", "feature/jgt-1", worktree.to_str().unwrap()]);
            jgt_core::task_branch::resolve(&folder, &source, &worktree, "jgt-1", &task.id, Some("feature/jgt-1")).unwrap();
        }
        let reviewed = t.pass(&task, ReviewDecision::Approved, vec![]);
        let moved = t.mv_full(&reviewed, Done).unwrap();
        assert_eq!(moved.branch.as_deref(), Some("feature/jgt-1"));
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn merge_conflict_reopens_the_bound_pr_without_replacing_it_or_counting_a_ci_fix() {
        let folder = temp_project("merge-conflict-repair");
        let t = team_in(folder.to_str().unwrap());
        set_team_type(&t, TeamType::Independent);
        let task = t.working("repair conflicting pull request");
        let head = boundary_fixture(&task, 1);
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git").arg("-C").arg(&folder).args(args).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        git(&["commit", "--allow-empty", "-qm", "new default base"]);
        let base = git(&["rev-parse", "HEAD"]);
        git(&["update-ref", "refs/remotes/origin/main", &base]);
        git(&["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"]);
        t.pass(&task, ReviewDecision::Approved, vec![]);
        assert_eq!(t.mv(&task, Done).unwrap().status, ToMerge);
        let mut patch = PatchTaskRequest::new(t.coordinator());
        patch.pr_url = Some(Some("https://example.test/org/project/pull/109".into()));
        t.hub.patch_task(&task.id, None, &patch).unwrap();
        let mut verifier = FakeMergeVerifier::new(&t.ws, Ok(Some("org/project".into())), Ok(None));
        verifier.conflict_heads = Some((head.clone(), base.clone()));
        t.hub.set_merge_verifier_for_test(std::sync::Arc::new(verifier));
        assert!(t.mv_with_reason(&task, Working, &format!("merge conflict: {head}")).is_err());
        let draft = folder.join(".team/worktrees").join(task.key.to_lowercase()).join("draft");
        std::fs::write(&draft, "unfinished").unwrap();
        assert!(t.mv_with_reason(&task, Working, &format!("merge conflict: {base}")).is_err());
        std::fs::remove_file(draft).unwrap();
        let reopened = t.mv_with_reason(&task, Working, &format!("merge conflict: {base}")).unwrap();
        assert_eq!(reopened.task.status, Working);
        assert_eq!(reopened.task.pr_url.as_deref(), Some("https://example.test/org/project/pull/109"));
        assert!(reopened.task.review_result.is_none());
        assert!(!reopened.task.pipeline_fix_active);
        assert!(t.events(&task).iter().any(|e| e.meta["merge_parent"].as_str() == Some(&base)));
        assert!(t.events(&task).iter().any(|e| e.kind == TaskEventKind::ReviewResult));
        t.pass(&task, ReviewDecision::Approved, vec![]);
        assert!(conflict(t.mv(&task, Done)).contains("save the reviewed merge resolution"));

        git(&["commit", "--allow-empty", "-qm", "default advanced before repair preparation"]);
        let new_base = git(&["rev-parse", "HEAD"]);
        git(&["update-ref", "refs/remotes/origin/main", &new_base]);
        let refresh = format!("merge conflict: {new_base}");
        assert!(conflict(t.mv_with_reason(&task, Working, &refresh)).contains("same open conflicting PR"));
        let mut verifier = FakeMergeVerifier::new(&t.ws, Ok(Some("org/project".into())), Ok(None));
        verifier.conflict_heads = Some((head.clone(), new_base.clone()));
        t.hub.set_merge_verifier_for_test(std::sync::Arc::new(verifier));

        let worktree = folder.join(".team/worktrees").join(task.key.to_lowercase());
        let merge_head = git(&["-C", worktree.to_str().unwrap(), "rev-parse", "--path-format=absolute", "--git-path", "MERGE_HEAD"]);
        std::fs::write(&merge_head, format!("{base}\n")).unwrap();
        assert!(conflict(t.mv_with_reason(&task, Working, &refresh)).contains("clean task worktree"));
        std::fs::remove_file(merge_head).unwrap();

        let refreshed = t.mv_with_reason(&task, Working, &refresh).unwrap().task;
        assert_eq!(refreshed.pr_url, reopened.task.pr_url);
        assert_eq!(refreshed.review_rounds, reopened.task.review_rounds);
        assert!(refreshed.review_result.is_none());
        let event = t.events(&task).into_iter().find(|event| event.meta["refreshed"] == true).unwrap();
        assert_eq!(event.meta["merge_parent"].as_str(), Some(new_base.as_str()));
        assert_eq!(event.meta["head"].as_str(), Some(head.as_str()));

        t.pass(&task, ReviewDecision::Approved, vec![]);
        let prefix = jgt_core::commit_plan::epoch_prefix(&task.key, 2);
        let tree = git(&["rev-parse", &format!("{head}^{{tree}}")]);
        git(&["update-ref", &format!("{prefix}base"), &head]);
        for field in ["start", "end"] {
            git(&["update-ref", &format!("{prefix}rounds/000002-000001/{field}"), &tree]);
        }
        git(&["update-ref", &format!("{prefix}rounds/000002-000001/merge-parent"), &new_base]);
        let routed = t.mv_full(&task, Done).unwrap();
        assert_eq!(routed.task.status, ToMerge);
        assert_eq!(routed.task.pr_url, reopened.task.pr_url);
        assert_eq!(routed.git_steps, ["commit", "push"]);
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn independent_git_dispatch_binds_the_existing_worktree_branch() {
        let folder = temp_project("merge-worktree-branch");
        let t = team_in(folder.to_str().unwrap());
        set_team_type(&t, TeamType::Independent);
        let task = t.working("worktree branch");
        let reviewed = t.pass(&task, ReviewDecision::Approved, vec![]);
        bound_worktree(&task, "unexpected");
        let moved = t.mv_full(&reviewed, Done).unwrap();
        assert_eq!(moved.branch.as_deref(), Some("unexpected"));
        assert_eq!(
            t.hub
                .db
                .board(|b| b.task_merge_binding(&task.id))
                .unwrap()
                .unwrap()
                .branch,
            "unexpected"
        );
        let mut patch = PatchTaskRequest::new(t.coordinator());
        patch.pr_url = Some(Some("https://example.test/org/project/pull/42".into()));
        let task = t.hub.patch_task(&task.id, None, &patch).unwrap();
        let mut expected = expected_merge_identity(&t, &task);
        expected.branch = "unexpected".into();
        let verifier = std::sync::Arc::new(FakeMergeVerifier::new(
            &t.ws,
            Ok(Some(expected.repository.clone())),
            Ok(Some(PullRequestVerification {
                verified_for: expected.clone(),
                pull_request: observed_merge(&expected),
            })),
        ));
        t.hub.set_merge_verifier_for_test(verifier);
        let why = conflict(t.mv_full(&task, Done));
        assert!(
            why.contains("reviewed-content-to-PR evidence is unavailable"),
            "{why}"
        );
        assert_eq!(t.get(&task).status, ToMerge);
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn commit_blocker_reopens_the_same_review_round() {
        assert_same_round_after_commit_blocker("commit-blocker-review", TeamType::Default);
        assert_same_round_after_commit_blocker("commit-blocker-to-merge", TeamType::Independent);
    }

    fn assert_same_round_after_commit_blocker(name: &str, mode: TeamType) {
        let folder = temp_project(name);
        let t = team_in(folder.to_str().unwrap());
        set_team_type(&t, mode);
        let task = t.working("commit blocker");
        boundary_fixture(&task, 1);
        let reviewed = t.pass(&task, ReviewDecision::Approved, vec![]);
        if mode == TeamType::Independent {
            assert_eq!(t.mv(&task, Done).unwrap().status, ToMerge);
        }
        let git_worker = session(&t.hub, "commit-blocker-git", "git-coder", &t.ws, Some(&t.coord.id));
        let reason = format!("commit blocker: {}", git_worker.id);
        let log = |kind, actor, blocker| t.hub.add_task_event(&task.id, None, &TaskEventRequest {
            actor, kind, body: String::new(),
            meta: serde_json::json!({ "worker": git_worker.external_id, "skill": "git-coder", "commit_blocker": blocker }),
        }).unwrap();
        log(TaskEventKind::WorkerStarted, t.coordinator(), false);
        assert!(t.mv_with_reason(&task, Working, &reason).is_err());
        log(TaskEventKind::WorkerFinished, as_session(&git_worker), false);
        assert!(t.mv_with_reason(&task, Working, &reason).is_err());
        log(TaskEventKind::WorkerStarted, t.coordinator(), false);
        log(TaskEventKind::WorkerFinished, as_session(&git_worker), true);

        let moved = t.mv_with_reason(&task, Working, &reason).unwrap();
        assert_eq!(moved.task.status, Working);
        assert_eq!(moved.task.round(), reviewed.round());
        assert_eq!(moved.task.snapshot_round(), reviewed.snapshot_round());
        assert!(moved.task.review_result.is_none());
        assert!(moved.task.test_result.is_none());
        assert!(moved.git_steps.is_empty());
        assert!(t.mv_with_reason(&task, Working, &reason).is_err());
        assert!(t.events(&task).iter().any(|event| event.meta["superseded_review"]["round"] == 1));

        if mode == TeamType::Default {
            t.mv(&task, Testing).unwrap();
            t.test(&task, TestStatus::Pass).unwrap();
        }
        t.mv(&task, Review).unwrap();
        let record = |worker| t.hub.record_results(&task.id, None, &ResultRequest {
            actor: t.coordinator(), test: None, review: Some(ReviewResultInput {
                decision: ReviewDecision::Approved, worker, findings: vec![], scope: None,
            }),
        });
        assert!(record(reviewed.review_result.as_ref().unwrap().worker.clone()).is_err());
        let corrected = if mode == TeamType::Independent {
            t.review(&task, ReviewDecision::Approved, vec![]).unwrap()
        } else {
            let reviewer = session(&t.hub, "replacement-reviewer", "reviewer", &t.ws, Some(&t.coord.id));
            record(reviewer.id).unwrap()
        };
        assert_eq!(corrected.completed_review_rounds, reviewed.completed_review_rounds);
        assert_eq!(corrected.review_result.unwrap().round, 1);
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[tokio::test]
    async fn independent_ci_fixes_preserve_review_and_use_distinct_snapshots() {
        use jgt_core::pipeline::{CheckState, PipelineOutcome};
        use std::process::Command;

        let folder = temp_project("ci-direct-fixes");
        let team = team_in(folder.to_str().unwrap());
        set_team_type(&team, TeamType::Independent);
        team.set_git_switches(true, true, true, true);
        let working = team.working("CI fix");
        let worktree = bound_worktree(&working, "ci-task");
        let git = |args: &[&str]| -> String {
            let output = Command::new("git").arg("-C").arg(&worktree).args(args).output().unwrap();
            assert!(output.status.success(), "git {:?}: {}", args, String::from_utf8_lossy(&output.stderr));
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        git(&["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit", "-q", "--allow-empty", "-m", "initial"]);
        let key = working.key.to_lowercase();
        let prefix = format!("refs/jgt/{key}/commit-plan/epochs");
        let initial_head = git(&["rev-parse", "HEAD"]);
        let initial_tree = git(&["rev-parse", "HEAD^{tree}"]);
        git(&["update-ref", &format!("{prefix}/000001/base"), &initial_head]);
        git(&["update-ref", &format!("{prefix}/000001/rounds/000001-000001/start"), &initial_tree]);
        git(&["update-ref", &format!("{prefix}/000001/rounds/000001-000001/end"), &initial_tree]);
        let mut patch = PatchTaskRequest::new(team.coordinator());
        patch.run_id = Some("ci-test-run".into());
        team.hub.patch_task(&working.id, None, &patch).unwrap();
        let reviewed = team.pass(&working, ReviewDecision::Approved, vec![]);
        let mut task = team.mv_full(&reviewed, Done).unwrap().task;
        assert_eq!(task.status, ToMerge);
        let original_reviews = task.completed_review_rounds;
        let verifier = std::sync::Arc::new(FakeMergeVerifier::new(&team.ws, Ok(Some("org/project".into())), Ok(None)));
        team.hub.set_merge_verifier_for_test(verifier.clone());
        let missing_link = team.hub.task_pipeline_diagnostic(&task.id, None).unwrap_err();
        assert!(missing_link.contains("record a valid task PR link"), "{missing_link}");
        assert!(team.mv_full(&task, Done).is_err());
        assert_eq!(team.get(&task).status, ToMerge);
        let mut patch = PatchTaskRequest::new(team.coordinator());
        patch.pr_url = Some(Some("https://example.test/org/project/pull/42".into()));
        task = team.hub.patch_task(&task.id, None, &patch).unwrap();
        assert_eq!(team.get(&task).pr_url, task.pr_url);
        let first_head = git(&["rev-parse", "HEAD"]);
        let first_report = format!(".team/runs/ci-test-run/worker-results/ci-failure-{}-{first_head}-0.md", task.key);
        *verifier.pipeline_state.lock().unwrap() = Some(CheckState::Pending);
        assert!(team.mv_with_reason(&task, Working, &format!("ci failure: {first_report}")).is_err());
        assert_eq!(team.get(&task).pipeline_fix_rounds, 0);
        *verifier.pipeline_state.lock().unwrap() = Some(CheckState::Failed);
        assert!(team.mv_with_reason(&task, Working, "ci failure: ../outside").is_err());
        assert_eq!(team.get(&task).pipeline_fix_rounds, 0);

        for fix in 1..=2 {
            let failed_head = git(&["rev-parse", "HEAD"]);
            let report = format!(".team/runs/ci-test-run/worker-results/ci-failure-{}-{failed_head}-0.md", task.key);
            task = team.mv_with_reason(&task, Working, &format!("ci failure: {report}")).unwrap().task;
            assert!(task.pipeline_fix_active);
            assert_eq!(task.pipeline_fix_rounds, fix);
            assert_eq!(task.completed_review_rounds, original_reviews);
            assert_eq!(task.review_result.as_ref().unwrap().decision, ReviewDecision::Approved);
            std::fs::write(worktree.join("fix.txt"), format!("fix {fix}\n")).unwrap();
            git(&["add", "fix.txt"]);
            assert!(team.mv_full(&task, Done).is_err(), "a CI fix must have its own snapshot");
            let updated_tree = git(&["write-tree"]);
            let base_tree = git(&["rev-parse", "HEAD^{tree}"]);
            let epoch = fix + 1;
            let round = fix + 1;
            git(&["update-ref", &format!("{prefix}/{epoch:06}/base"), &failed_head]);
            git(&["update-ref", &format!("{prefix}/{epoch:06}/rounds/{round:06}-{round:06}/start"), &base_tree]);
            git(&["update-ref", &format!("{prefix}/{epoch:06}/rounds/{round:06}-{round:06}/end"), &updated_tree]);
            let moved = team.mv_full(&task, Done).unwrap();
            assert_eq!(moved.task.status, ToMerge);
            assert!(!moved.task.pipeline_fix_active);
            assert_eq!(moved.task.completed_review_rounds, original_reviews);
            assert_eq!(&moved.git_steps[..2], &["commit", "push"]);
            assert_eq!(team.hub.db.board(|b| b.task_merge_binding(&task.id)).unwrap().unwrap().reviewed_tree.as_deref(), Some(updated_tree.as_str()));
            git(&["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit", "-q", "-m", &format!("ci fix {fix}")]);
            assert!(jgt_core::commit_plan::commit_plan(&worktree, &task.key).is_err());
            let (_, verified) = jgt_core::commit_plan::verify_committed_plan(&worktree, &task.key).unwrap();
            assert_eq!(verified.len(), 1);
            assert_eq!(verified[0].tree, updated_tree);
            task = team.get(&task);
        }
        *verifier.pipeline_state.lock().unwrap() = Some(CheckState::Passed);
        assert!(matches!(team.hub.task_pipeline_observation(&task.id, None).0, PipelineOutcome::Passed));
        // Changing the host file alone must invalidate a previously sufficient suite.
        let mut policy = team.hub.config();
        let path = team.hub.data_dir().join("config.toml");
        policy.verification.insert(team.ws.clone(), jgt_core::pipeline::Verification {
            required: vec!["integration".into()], fallback: vec![],
        });
        std::fs::write(&path, toml::to_string(&policy).unwrap()).unwrap();
        assert_eq!(team.hub.task_pipeline_observation(&task.id, None).0, PipelineOutcome::Pending);
        policy.verification.get_mut(&team.ws).unwrap().fallback.push("build".into());
        std::fs::write(&path, toml::to_string(&policy).unwrap()).unwrap();
        assert_eq!(team.hub.task_pipeline_observation(&task.id, None).0, PipelineOutcome::Passed);
        let worker = session(&team.hub, "pipeline-git-worker", "git-coder", &team.ws, Some(&team.coord.id));
        let event = TaskEventRequest {
            actor: team.coordinator(), kind: TaskEventKind::WorkerStarted, body: "started".into(),
            meta: serde_json::json!({"worker": worker.external_id, "skill": "git-coder"}),
        };
        team.hub.add_task_event(&task.id, None, &event).unwrap();
        let socket = folder.join("pipeline-test.sock");
        let server = serve_hub(crate::routes::router(team.hub.clone()), &socket).await;
        let client = jgt_core::HubClient::new(socket);
        let path = format!("/v1/tasks/{}/pipeline?session={}", task.id, worker.id);
        let response: TaskPipelineResponse = client.get(&path).await.unwrap();
        assert_eq!(response, TaskPipelineResponse::Passed { head: Some(git(&["rev-parse", "HEAD"])) });
        team.hub.db.board::<_, rusqlite::Error>(|b| {
            b.c.execute("UPDATE task_merge_bindings SET reviewed_tree = ?2 WHERE task_id = ?1", rusqlite::params![task.id, initial_tree])?;
            Ok(())
        }).unwrap();
        assert!(matches!(team.hub.task_pipeline_observation(&task.id, None).0, PipelineOutcome::Unavailable));
        let response: TaskPipelineResponse = client.get(&path).await.unwrap();
        assert!(matches!(response, TaskPipelineResponse::Blocked { reason } if reason.contains("reviewed tree")));
        let reviewed_tree = git(&["rev-parse", "HEAD^{tree}"]);
        team.hub.db.board::<_, rusqlite::Error>(|b| {
            b.c.execute("UPDATE task_merge_bindings SET reviewed_tree = ?2 WHERE task_id = ?1", rusqlite::params![task.id, reviewed_tree])?;
            Ok(())
        }).unwrap();
        let response: TaskPipelineResponse = client.get(&path).await.unwrap();
        assert_eq!(response, TaskPipelineResponse::Passed { head: Some(git(&["rev-parse", "HEAD"])) });
        assert!(team.mv_full(&task, Done).is_err());
        assert_eq!(team.get(&task).status, ToMerge);
        let mut expected = expected_merge_identity(&team, &task);
        expected.branch = "ci-task".into();
        let merged = std::sync::Arc::new(FakeMergeVerifier::new(
            &team.ws, Ok(Some(expected.repository.clone())),
            Ok(Some(PullRequestVerification { verified_for: expected.clone(), pull_request: observed_merge(&expected) })),
        ));
        *merged.tree.lock().unwrap() = Some(ReviewedTree::new(&reviewed_tree).unwrap());
        team.hub.set_merge_verifier_for_test(merged);
        std::fs::write(worktree.join("unreviewed.txt"), "do not remove").unwrap();
        let dirty_remove = Command::new("git").arg("-C").arg(&folder)
            .args(["worktree", "remove"]).arg(&worktree).output().unwrap();
        assert!(!dirty_remove.status.success());
        assert!(worktree.join("unreviewed.txt").exists());
        std::fs::remove_file(worktree.join("unreviewed.txt")).unwrap();
        let branch_delete = Command::new("git").arg("-C").arg(&folder)
            .args(["branch", "-d", "ci-task"]).output().unwrap();
        assert!(!branch_delete.status.success());
        assert!(worktree.exists());
        assert_eq!(team.mv_full(&task, Done).unwrap().task.status, Done);
        assert!(worktree.exists());
        assert!(Command::new("git").arg("-C").arg(&folder)
            .args(["show-ref", "--verify", "--quiet", "refs/heads/ci-task"]).status().unwrap().success());
        server.abort();
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn a_matching_merged_pr_does_not_bypass_the_review_gate() {
        let folder = temp_project("merge-verify-test-gate");
        let t = team_in(folder.to_str().unwrap());
        set_team_type(&t, TeamType::Independent);
        let working = t.working("unverified task");
        let mut task = t.user_move(&working, ToMerge);
        let mut patch = PatchTaskRequest::new(t.coordinator());
        patch.pr_url = Some(Some("https://example.test/org/project/pull/42".into()));
        task = t.hub.patch_task(&task.id, None, &patch).unwrap();
        let expected = expected_merge_identity(&t, &task);
        let result = PullRequestVerification {
            verified_for: expected.clone(),
            pull_request: observed_merge(&expected),
        };
        t.hub
            .set_merge_verifier_for_test(std::sync::Arc::new(FakeMergeVerifier::new(
                &t.ws,
                Ok(Some(expected.repository.clone())),
                Ok(Some(result)),
            )));

        let why = conflict(t.mv_full(&task, Done));
        assert!(why.contains("needs a review of this pass"), "{why}");
        assert_eq!(t.get(&task).status, ToMerge);
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn independent_done_rejects_missing_unavailable_stale_and_mismatched_provider_data() {
        #[derive(Clone, Copy)]
        enum Fault {
            MissingUrl,
            MissingRepository,
            Unavailable,
            ProviderError,
            MissingResult,
            StaleResult,
            MissingPrNumber,
            MismatchedPrNumber,
            MissingObservedRepository,
            MismatchedRepository,
            MissingObservedBranch,
            MismatchedBranch,
            NotMerged,
        }

        let cases = [
            (Fault::MissingUrl, "the task has no PR number"),
            (
                Fault::MissingRepository,
                "trusted expected repository is missing",
            ),
            (
                Fault::Unavailable,
                "trusted merge verification is unavailable",
            ),
            (Fault::ProviderError, "provider could not verify the merge"),
            (Fault::MissingResult, "provider returned no PR"),
            (Fault::StaleResult, "provider result is stale"),
            (Fault::MissingPrNumber, "provider result has no PR number"),
            (Fault::MismatchedPrNumber, "different PR number"),
            (Fault::MissingObservedRepository, "no repository identity"),
            (Fault::MismatchedRepository, "different repository"),
            (Fault::MissingObservedBranch, "no head branch"),
            (Fault::MismatchedBranch, "different task branch"),
            (Fault::NotMerged, "not confirmed merged"),
        ];

        for (index, (fault, expected_reason)) in cases.into_iter().enumerate() {
            let folder = temp_project(&format!("merge-verify-failure-{index}"));
            let t = team_in(folder.to_str().unwrap());
            set_team_type(&t, TeamType::Independent);
            let task = task_in_to_merge(
                &t,
                "verified pull request",
                !matches!(fault, Fault::MissingUrl),
            );
            let expected = expected_merge_identity(&t, &task);
            let mut response = PullRequestVerification {
                verified_for: expected.clone(),
                pull_request: observed_merge(&expected),
            };
            let repository = match fault {
                Fault::MissingRepository => Ok(None),
                Fault::Unavailable => Err(MergeVerificationError::Unavailable),
                _ => Ok(Some(expected.repository.clone())),
            };
            let result = match fault {
                Fault::ProviderError => Err(MergeVerificationError::ProviderError),
                Fault::MissingResult => Ok(None),
                _ => {
                    match fault {
                        Fault::StaleResult => response.verified_for.task_updated_at += 1,
                        Fault::MissingPrNumber => response.pull_request.number = None,
                        Fault::MismatchedPrNumber => response.pull_request.number = Some(43),
                        Fault::MissingObservedRepository => response.pull_request.repository = None,
                        Fault::MismatchedRepository => {
                            response.pull_request.repository = Some("other/repo".into())
                        }
                        Fault::MissingObservedBranch => response.pull_request.head_branch = None,
                        Fault::MismatchedBranch => {
                            response.pull_request.head_branch = Some("other-branch".into())
                        }
                        Fault::NotMerged => response.pull_request.merged = Some(false),
                        _ => {}
                    }
                    Ok(Some(response))
    }
            };
            let verifier = std::sync::Arc::new(FakeMergeVerifier::new(&t.ws, repository, result));
            t.hub.set_merge_verifier_for_test(verifier);

            let why = conflict(t.mv_full(&task, Done));
            assert!(why.contains(expected_reason), "case {index}: {why}");
            assert_eq!(t.get(&task).status, ToMerge, "case {index}");
            let _ = std::fs::remove_dir_all(&folder);
        }
    }

    #[test]
    fn reviewed_boundary_commit_remains_bound_to_the_reviewed_tree() {
        let folder = temp_project("merge-committed-snapshot-binding");
        let t = team_in(folder.to_str().unwrap());
        set_team_type(&t, TeamType::Independent);
        let task = t.working("committed snapshot");
        let branch = "feature/jgt-1-reviewed";
        let worktree = bound_worktree(&task, branch);
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git").arg("-C").arg(&worktree).args(args).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        let base = git(&["rev-parse", "HEAD"]);
        let start = git(&["rev-parse", "HEAD^{tree}"]);
        std::fs::write(worktree.join("file"), "reviewed").unwrap();
        let end = jgt_core::commit_plan::tree(&worktree).unwrap();
        let root = "refs/jgt/jgt-1/commit-plan/epochs/000001";
        git(&["update-ref", &format!("{root}/base"), &base]);
        git(&["update-ref", &format!("{root}/rounds/000001-000001/start"), &start]);
        git(&["update-ref", &format!("{root}/rounds/000001-000001/end"), &end]);
        let reviewed = t.pass(&task, ReviewDecision::Approved, vec![]);
        git(&["add", "file"]);
        git(&["-c", "user.name=Test", "-c", "user.email=test@example.test", "commit", "-qm", "reviewed"]);
        let head = git(&["rev-parse", "HEAD"]);
        assert!(t.hub.db.board(|b| Ok::<_, rusqlite::Error>(super::super::state::board::reviewed_snapshot(b, &reviewed))).unwrap().is_none(), "an unrecorded commit must not be trusted");
        let boundary = jgt_core::ReviewBoundary { task_id:task.id.clone(), cycle:1, round:1, branch:branch.into(), commit_id:head.clone(), repositories:Default::default() };
        t.hub.record_review_boundary(&task.id, None, &t.coordinator(), &boundary).unwrap();
        assert_eq!(t.hub.db.board(|b| Ok::<_, rusqlite::Error>(super::super::state::board::reviewed_snapshot(b, &reviewed))).unwrap(), Some(end.clone()));
        std::fs::write(worktree.join("file"), "changed after review").unwrap();
        assert!(t.hub.db.board(|b| Ok::<_, rusqlite::Error>(super::super::state::board::reviewed_snapshot(b, &reviewed))).unwrap().is_none());
        std::fs::write(worktree.join("file"), "reviewed").unwrap();
        std::fs::write(worktree.join("new-file"), "unreviewed").unwrap();
        assert!(t.hub.db.board(|b| Ok::<_, rusqlite::Error>(super::super::state::board::reviewed_snapshot(b, &reviewed))).unwrap().is_none());
        std::fs::remove_file(worktree.join("new-file")).unwrap();
        let mut stale = reviewed.clone(); stale.review_rounds += 1;
        assert!(t.hub.db.board(|b| Ok::<_, rusqlite::Error>(super::super::state::board::reviewed_snapshot(b, &stale))).unwrap().is_none());
        git(&["-c", "user.name=Test", "-c", "user.email=test@example.test", "commit", "--allow-empty", "-qm", "later"]);
        assert!(t.hub.db.board(|b| Ok::<_, rusqlite::Error>(super::super::state::board::reviewed_snapshot(b, &reviewed))).unwrap().is_none(), "a newer unreviewed HEAD must not inherit approval");
        git(&["reset", "--hard", &head]);
        let task = t.mv_full(&reviewed, Done).unwrap().task;
        let binding = t.hub.db.board(|b| b.task_merge_binding(&task.id)).unwrap().unwrap();
        assert_eq!(binding.reviewed_tree.as_deref(), Some(end.as_str()));
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn review_transition_binds_only_current_verified_snapshot() {
        let folder = temp_project("merge-snapshot-binding");
        let t = team_in(folder.to_str().unwrap());
        set_team_type(&t, TeamType::Independent);
        let task = t.working("snapshot");
        let worktree = bound_worktree(&task, "feature/jgt-1-snapshot");
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git").arg("-C").arg(&worktree).args(args).output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        std::fs::write(worktree.join("file"), "base").unwrap();
        git(&["add", "file"]);
        git(&["-c", "user.name=Test", "-c", "user.email=test@example.test", "commit", "-qm", "base"]);
        let base = git(&["rev-parse", "HEAD"]);
        let start = git(&["rev-parse", "HEAD^{tree}"]);
        std::fs::write(worktree.join("file"), "reviewed").unwrap();
        let end = jgt_core::commit_plan::tree(&worktree).unwrap();
        let root = "refs/jgt/jgt-1/commit-plan/epochs/000001";
        git(&["update-ref", &format!("{root}/base"), &base]);
        git(&["update-ref", &format!("{root}/rounds/000001-000001/start"), &start]);
        git(&["update-ref", &format!("{root}/rounds/000001-000001/end"), &end]);
        let reviewed = t.pass(&task, ReviewDecision::Approved, vec![]);
        let task = t.mv_full(&reviewed, Done).unwrap().task;
        let binding = t.hub.db.board(|b| b.task_merge_binding(&task.id)).unwrap().unwrap();
        assert_eq!(binding.reviewed_tree.as_deref(), Some(end.as_str()));
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn independent_done_requires_current_tree_and_rejects_used_pr() {
        let folder = temp_project("merge-reviewed-tree");
        let t = team_in(folder.to_str().unwrap());
        set_team_type(&t, TeamType::Independent);
        let task = task_in_to_merge(&t, "reviewed tree", true);
        let expected = expected_merge_identity(&t, &task);
        let verifier = std::sync::Arc::new(FakeMergeVerifier::new(&t.ws, Ok(Some(expected.repository.clone())), Ok(Some(PullRequestVerification { verified_for: expected.clone(), pull_request: observed_merge(&expected) }))));
        t.hub.set_merge_verifier_for_test(verifier.clone());
        assert!(conflict(t.mv_full(&task, Done)).contains("reviewed-content"));
        let tree = "b".repeat(40);
        t.hub.db.board(|b| b.c.execute("UPDATE task_merge_bindings SET reviewed_tree = ?1 WHERE task_id = ?2", rusqlite::params![tree, task.id]).map(|_| ())).unwrap();
        *verifier.tree.lock().unwrap() = Some(ReviewedTree::new(&"c".repeat(40)).unwrap());
        assert!(conflict(t.mv_full(&task, Done)).contains("provider"));
        *verifier.tree.lock().unwrap() = Some(ReviewedTree::new(&tree).unwrap());
        t.hub.db.board(|b| b.remember_pr(&task.id, expected.number)).unwrap();
        assert!(conflict(t.mv_full(&task, Done)).contains("earlier task cycle"));
        t.hub.db.board(|b| b.c.execute("DELETE FROM task_used_prs WHERE task_id = ?1", [&task.id]).map(|_| ())).unwrap();
        let deferred_worktree = folder.join(".team/worktrees").join(task.key.to_lowercase());
        std::fs::create_dir_all(&deferred_worktree).unwrap();
        assert_eq!(t.mv_full(&task, Done).unwrap().task.status, Done);
        assert!(deferred_worktree.exists());
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn independent_done_stays_blocked_when_task_changes_during_provider_verification() {
        let folder = temp_project("merge-verify-stale-task");
        let t = team_in(folder.to_str().unwrap());
        set_team_type(&t, TeamType::Independent);
        let task = task_in_to_merge(&t, "original task title", true);
        let expected = expected_merge_identity(&t, &task);
        let response = PullRequestVerification {
            verified_for: expected.clone(),
            pull_request: observed_merge(&expected),
        };
        let verifier = std::sync::Arc::new(FakeMergeVerifier::new(
            &t.ws,
            Ok(Some(expected.repository.clone())),
            Ok(Some(response)),
        ));
        let tree = "b".repeat(40);
        t.hub.db.board(|b| b.c.execute("UPDATE task_merge_bindings SET reviewed_tree = ?1 WHERE task_id = ?2", rusqlite::params![tree, task.id]).map(|_| ())).unwrap();
        *verifier.tree.lock().unwrap() = Some(ReviewedTree::new(&tree).unwrap());
        let hub = t.hub.clone();
        let task_id = task.id.clone();
        *verifier.on_verify.lock().unwrap() = Some(Box::new(move || {
            let mut patch = PatchTaskRequest::new(ActorRequest::User);
            patch.title = Some("changed during verification".into());
            hub.patch_task(&task_id, None, &patch).unwrap();
        }));
        t.hub.set_merge_verifier_for_test(verifier);

        let why = conflict(t.mv_full(&task, Done));
        assert!(
            why.contains("task identity changed"),
            "{why}"
        );
        let changed = t.get(&task);
        assert_eq!(changed.status, ToMerge);
        assert_eq!(changed.title, "changed during verification");
        let _ = std::fs::remove_dir_all(&folder);
        }

    #[test]
    fn independent_done_stays_blocked_when_policy_changes_during_provider_verification() {
        let folder = temp_project("merge-verify-stale-policy");
        let t = team_in(folder.to_str().unwrap());
        set_team_type(&t, TeamType::Independent);
        let task = task_in_to_merge(&t, "original policy", true);
        let expected = expected_merge_identity(&t, &task);
        let response = PullRequestVerification {
            verified_for: expected.clone(),
            pull_request: observed_merge(&expected),
        };
        let verifier = std::sync::Arc::new(FakeMergeVerifier::new(
            &t.ws,
            Ok(Some(expected.repository.clone())),
            Ok(Some(response)),
        ));
        let hub = t.hub.clone();
        *verifier.on_verify.lock().unwrap() = Some(Box::new(move || {
            let mut config = hub.config();
            config.git.branch_pattern = "changed/{key}".into();
            *hub.config.write().unwrap() = config;
        }));
        t.hub.set_merge_verifier_for_test(verifier);

        let why = conflict(t.mv_full(&task, Done));
        assert!(
            why.contains("reviewed-content-to-PR evidence is unavailable"),
            "{why}"
        );
        assert_eq!(t.get(&task).status, ToMerge);
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn independent_agents_leave_existing_hidden_column_tasks_unchanged() {
        let folder = temp_project("independent-hidden-existing");
        let t = team_in(folder.to_str().unwrap());
        let mut hidden = Vec::new();
        for (index, status) in [ToCommit, ToPush, ToOpenPr].into_iter().enumerate() {
            let task = t
                .create(ActorRequest::User, &format!("legacy-{index}"), None)
                .unwrap();
            hidden.push(t.user_move(&task, status));
        }
        let before_events: Vec<_> = hidden.iter().map(|task| t.events(task)).collect();
        set_team_type(&t, TeamType::Independent);

        for (task, events) in hidden.iter().zip(before_events) {
            let why = conflict(t.mv(task, ToMerge));
            assert!(why.contains("hidden for independent teams"), "{why}");
            assert_eq!(t.get(task).status, task.status);
            assert_eq!(t.events(task), events);
        }
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn default_team_requires_approval_at_each_disabled_git_step() {
        let t = team();
        t.set_git_switches(false, false, false, false);
        let task = t.working("approval flow");
        let reviewed = t.pass(&task, ReviewDecision::Approved, vec![]);
        let routed = t.mv_full(&reviewed, Done).unwrap();
        assert_eq!(routed.task.status, ToCommit);
        assert!(routed.git_steps.is_empty());
        let mut task = routed.task;
        for (next, step) in [(ToPush, "commit"), (ToOpenPr, "push"), (ToMerge, "open_pr"), (Done, "merge_pr")] {
            assert!(t.mv(&task, next).is_err());
            assert_eq!(t.get(&task).status, task.status);
            let approved = t.mv_with_reason(&task, Done, &format!("user approved {step}")).unwrap();
            assert_eq!(approved.task.status, next);
            assert_eq!(approved.git_steps, [step]);
            task = approved.task;
        }
    }

    #[test]
    fn routing_all_switches_off_routes_to_to_commit() {
        let t = team();
        t.set_git_switches(false, false, false, false);
        let task = t.working("feature");
        let reviewed = t.pass(&task, ReviewDecision::Approved, vec![]);
        let resp = t.mv_full(&reviewed, Done).unwrap();
        assert_eq!(resp.task.status, ToCommit);
        assert_eq!(resp.git_steps, Vec::<String>::new());
        // The card waits in a git column: the branch the commit will go to is named.
        assert_eq!(resp.branch.as_deref(), Some("jgt/jgt-1"));
    }

    #[test]
    fn routing_auto_commit_on_routes_to_to_push() {
        let t = team();
        t.set_git_switches(true, false, false, false);
        let task = t.working("feature");
        let reviewed = t.pass(&task, ReviewDecision::Approved, vec![]);
        let resp = t.mv_full(&reviewed, Done).unwrap();
        assert_eq!(resp.task.status, ToPush);
        assert_eq!(resp.git_steps, vec!["commit".to_string()]);
        assert_eq!(resp.branch.as_deref(), Some("jgt/jgt-1"));
    }

    #[test]
    fn routing_commit_and_push_on_routes_to_to_open_pr() {
        let t = team();
        t.set_git_switches(true, true, false, false);
        let task = t.working("feature");
        let reviewed = t.pass(&task, ReviewDecision::Approved, vec![]);
        let resp = t.mv_full(&reviewed, Done).unwrap();
        assert_eq!(resp.task.status, ToOpenPr);
        assert_eq!(
            resp.git_steps,
            vec!["commit".to_string(), "push".to_string()]
        );
    }

    #[test]
    fn routing_three_switches_on_routes_to_to_merge() {
        let t = team();
        t.set_git_switches(true, true, true, false);
        let task = t.working("feature");
        let reviewed = t.pass(&task, ReviewDecision::Approved, vec![]);
        let resp = t.mv_full(&reviewed, Done).unwrap();
        assert_eq!(resp.task.status, ToMerge);
        assert_eq!(resp.git_steps, ["commit", "push", "open_pr"]);
        let events = t.events(&resp.task);
        let move_event = events
            .iter()
            .rfind(|e| e.kind == TaskEventKind::Moved)
            .unwrap();
        assert_eq!(move_event.body, "routed to To merge: auto-merge-PR OFF");
    }

    #[test]
    fn routing_goes_to_the_first_off_column_for_every_switch_combination() {
        let order = [ToCommit, ToPush, ToOpenPr, ToMerge];
        let tokens = ["commit", "push", "open_pr", "merge_pr"];
        for bits in 0..16u8 {
            let on = [bits & 1 != 0, bits & 2 != 0, bits & 4 != 0, bits & 8 != 0];
            let t = team();
            t.set_git_switches(on[0], on[1], on[2], on[3]);
            let task = t.working("feature");
            let reviewed = t.pass(&task, ReviewDecision::Approved, vec![]);
            let resp = t.mv_full(&reviewed, Done).unwrap();
            let first_off = on.iter().position(|s| !s);
            assert_eq!(
                resp.task.status,
                first_off.map_or(Done, |i| order[i]),
                "{on:?}"
            );
            assert_eq!(resp.git_steps, tokens[..first_off.unwrap_or(4)], "{on:?}");
            // No branch only when nothing is run and the card is not in a git column: never here.
            assert_eq!(resp.branch.as_deref(), Some("jgt/jgt-1"), "{on:?}");
        }
    }

    #[test]
    fn coordinator_cannot_advance_a_user_placed_git_card_without_approval_or_a_recorded_skip() {
        let t = team();

        let missing_test = t.working("missing test");
        let missing_test = t.user_move(&missing_test, Review);
        let missing_test = t.review(&missing_test, ReviewDecision::Approved, vec![]).unwrap();
        let missing_test = t.user_move(&missing_test, ToMerge);
        let why = conflict(t.mv_with_reason(&missing_test, Done, "OK merge"));
        assert!(why.contains("green test"), "{why}");

        let missing = t.working("missing review");
        t.mv(&missing, Testing).unwrap();
        t.test(&missing, TestStatus::Pass).unwrap();
        let missing = t.user_move(&missing, ToMerge);
        let why = conflict(t.mv_with_reason(&missing, Done, "OK merge"));
        assert!(why.contains("needs a review"), "{why}");

        let failed = t.working("failed test");
        t.mv(&failed, Testing).unwrap();
        t.test(&failed, TestStatus::Fail).unwrap();
        let failed = t.user_move(&failed, ToMerge);
        let why = conflict(t.mv_with_reason(&failed, Done, "OK merge"));
        assert!(why.contains("green test"), "{why}");

        let changes = t.working("requested changes");
        let changes = t.pass(&changes, ReviewDecision::Changes, vec![critical()]);
        let changes = t.user_move(&changes, ToMerge);
        let why = conflict(t.mv_with_reason(&changes, Done, "OK merge"));
        assert!(why.contains("the reviewer requested changes"), "{why}");
    }

    #[test]
    fn coordinator_can_advance_a_git_card_with_approved_review_or_recorded_skip() {
        let t = team();

        let approved = t.working("approved");
        let approved = t.pass(&approved, ReviewDecision::Approved, vec![]);
        let approved = t.user_move(&approved, ToMerge);
        let done = t.mv_with_reason(&approved, Done, "OK merge").unwrap();
        assert_eq!(done.task.status, Done);
        assert_eq!(done.git_steps, ["merge_pr"]);

        let skipped = t.working("docs only");
        t.mv(&skipped, Testing).unwrap();
        t.test(&skipped, TestStatus::Pass).unwrap();
        let skipped = t.mv_with_reason(&skipped, ToCommit, "review skipped: docs only").unwrap().task;
        let skipped = t.user_move(&skipped, ToMerge);
        let done = t.mv_with_reason(&skipped, Done, "OK merge").unwrap();
        assert_eq!(done.task.status, Done);
        assert_eq!(done.git_steps, ["merge_pr"]);
    }

    #[test]
    fn user_moves_without_a_green_test_and_approved_review_do_not_run_git_steps() {
        for scenario in ["missing test", "failed test", "missing review", "changes requested"] {
            for source in [Review, ToCommit, ToPush, ToOpenPr, ToMerge] {
                let t = team();
                t.set_git_switches(true, true, true, true);
                let task = t.working(scenario);
                let reviewed = match scenario {
                    "missing test" => {
                        let task = t.user_move(&task, Review);
                        t.review(&task, ReviewDecision::Approved, vec![]).unwrap()
                    }
                    "failed test" => {
                        t.mv(&task, Testing).unwrap();
                        t.test(&task, TestStatus::Fail).unwrap();
                        let task = t.user_move(&task, Review);
                        t.review(&task, ReviewDecision::Approved, vec![]).unwrap()
                    }
                    "missing review" => {
                        t.mv(&task, Testing).unwrap();
                        t.test(&task, TestStatus::Pass).unwrap();
                        t.mv(&task, Review).unwrap()
                    }
                    "changes requested" => t.pass(&task, ReviewDecision::Changes, vec![critical()]),
                    _ => unreachable!(),
                };

                let task = if source == Review {
                    reviewed
                } else {
                    let messages = inbox(&t.hub, &t.coord).len();
                    let notifications = notices(&t.hub, &t.coord).len();
                    let placed = t.user_mv_full(&reviewed, source).unwrap();
                    assert_eq!(placed.task.status, source, "{scenario}, {source:?}");
                    assert!(placed.git_steps.is_empty(), "{scenario}, {source:?}");
                    assert!(placed.coordinator.is_none(), "{scenario}, {source:?}");
                    assert_eq!(inbox(&t.hub, &t.coord).len(), messages, "{scenario}, {source:?}");
                    assert_eq!(notices(&t.hub, &t.coord).len(), notifications, "{scenario}, {source:?}");
                    placed.task
                };

                let task = if source.is_git_stage() && source != ToMerge {
                    let messages = inbox(&t.hub, &t.coord).len();
                    let notifications = notices(&t.hub, &t.coord).len();
                    let moved = t.user_mv_full(&task, ToMerge).unwrap();
                    assert_eq!(moved.task.status, ToMerge, "{scenario}, {source:?}");
                    assert!(moved.git_steps.is_empty(), "{scenario}, {source:?}");
                    assert!(moved.coordinator.is_none(), "{scenario}, {source:?}");
                    assert_eq!(inbox(&t.hub, &t.coord).len(), messages, "{scenario}, {source:?}");
                    assert_eq!(notices(&t.hub, &t.coord).len(), notifications, "{scenario}, {source:?}");
                    moved.task
                } else {
                    task
                };
                let messages = inbox(&t.hub, &t.coord).len();
                let done = t.user_mv_full(&task, Done).unwrap();
                assert_eq!(done.task.status, Done, "{scenario}, {source:?}");
                assert!(done.git_steps.is_empty(), "{scenario}, {source:?}");
                assert!(done.coordinator.is_none(), "{scenario}, {source:?}");
                assert_eq!(inbox(&t.hub, &t.coord).len(), messages, "{scenario}, {source:?}");
            }
        }
    }

    #[test]
    fn user_moves_in_an_unregistered_workspace_stay_manual_without_git_dispatch() {
        let folder = temp_project("unregistered-manual-moves");
        let t = unregistered_team_in(folder.to_str().unwrap());
        t.set_git_switches(true, true, true, true);
        let task = t.working("standalone workspace");
        let reviewed = t.pass(&task, ReviewDecision::Approved, vec![]);
        let messages = inbox(&t.hub, &t.coord).len();
        let notifications = notices(&t.hub, &t.coord).len();

        let placed = t.user_mv_full(&reviewed, ToCommit).unwrap();
        assert_eq!(placed.task.status, ToCommit);
        assert!(placed.git_steps.is_empty());
        assert_eq!(placed.branch, None);
        assert!(placed.coordinator.is_none());
        assert_eq!(inbox(&t.hub, &t.coord).len(), messages);
        assert_eq!(notices(&t.hub, &t.coord).len(), notifications);

        let done = t.user_mv_full(&placed.task, Done).unwrap();
        assert_eq!(done.task.status, Done);
        assert!(done.git_steps.is_empty());
        assert_eq!(done.branch, None);
        assert!(done.coordinator.is_none());
        assert_eq!(inbox(&t.hub, &t.coord).len(), messages);
        assert_eq!(notices(&t.hub, &t.coord).len(), notifications);
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn user_moves_without_host_policy_stay_manual_without_git_dispatch() {
        #[derive(Clone, Copy)]
        enum PolicyLoss {
            MissingRegistry,
            CorruptRegistry,
            MissingSettings,
            CorruptSettings,
        }

        let cases = [
            ("missing registry", PolicyLoss::MissingRegistry),
            ("corrupt registry", PolicyLoss::CorruptRegistry),
            ("missing settings", PolicyLoss::MissingSettings),
            ("corrupt settings", PolicyLoss::CorruptSettings),
        ];
        for (name, loss) in cases {
            let folder = temp_project(&format!("manual-move-{name}"));
            let t = team_in(folder.to_str().unwrap());
            let task = t.working(name);
            let reviewed = t.pass(&task, ReviewDecision::Approved, vec![]);
            let registry = jgt_core::registry::file(t.hub.data_dir());
            let settings = t.hub.data_dir().join("config.toml");

            match loss {
                PolicyLoss::MissingRegistry => std::fs::remove_file(&registry).unwrap(),
                PolicyLoss::CorruptRegistry => std::fs::write(&registry, "[teams\n").unwrap(),
                PolicyLoss::MissingSettings => std::fs::remove_file(&settings).unwrap(),
                PolicyLoss::CorruptSettings => {
                    std::fs::write(&settings, "[git]\nauto_commit = 'invalid'\n").unwrap()
                }
            }

            let messages = inbox(&t.hub, &t.coord).len();
            let notifications = notices(&t.hub, &t.coord).len();
            if matches!(loss, PolicyLoss::MissingRegistry | PolicyLoss::CorruptRegistry) {
                assert!(t.user_mv_full(&reviewed, ToCommit).is_err(), "{name}");
                assert_eq!(inbox(&t.hub, &t.coord).len(), messages, "{name}");
                assert_eq!(notices(&t.hub, &t.coord).len(), notifications, "{name}");
                let _ = std::fs::remove_dir_all(&folder);
                continue;
            }
            let placed = t
                .user_mv_full(&reviewed, ToCommit)
                .unwrap_or_else(|error| panic!("{name}: {error:?}"));
            assert_eq!(placed.task.status, ToCommit, "{name}");
            assert!(placed.git_steps.is_empty(), "{name}");
            assert_eq!(placed.branch, None, "{name}");
            assert!(placed.coordinator.is_none(), "{name}");
            assert_eq!(inbox(&t.hub, &t.coord).len(), messages, "{name}");
            assert_eq!(notices(&t.hub, &t.coord).len(), notifications, "{name}");

            let done = t
                .user_mv_full(&placed.task, Done)
                .unwrap_or_else(|error| panic!("{name}: {error:?}"));
            assert_eq!(done.task.status, Done, "{name}");
            assert!(done.git_steps.is_empty(), "{name}");
            assert_eq!(done.branch, None, "{name}");
            assert!(done.coordinator.is_none(), "{name}");
            assert_eq!(inbox(&t.hub, &t.coord).len(), messages, "{name}");
            assert_eq!(notices(&t.hub, &t.coord).len(), notifications, "{name}");
            let _ = std::fs::remove_dir_all(&folder);
        }
    }

    #[test]
    fn registered_default_and_independent_policies_still_authorize_user_moves() {
        for (name, team_type) in [("default", TeamType::Default), ("independent", TeamType::Independent)] {
            let folder = temp_project(&format!("registered-policy-{name}"));
            let t = team_in(folder.to_str().unwrap());
            set_team_type(&t, team_type);
            let task = t.working(name);
            let reviewed = t.pass(&task, ReviewDecision::Approved, vec![]);
            let messages = inbox(&t.hub, &t.coord).len();

            let moved = t.user_mv_full(&reviewed, ToMerge).unwrap();
            assert_eq!(moved.task.status, ToMerge, "{team_type:?}");
            assert_eq!(moved.git_steps, ["commit", "push", "open_pr"], "{team_type:?}");
            assert!(moved.branch.is_some(), "{team_type:?}");
            assert!(moved.coordinator.is_some(), "{team_type:?}");
            let sent = inbox(&t.hub, &t.coord);
            assert_eq!(sent.len(), messages + 1, "{team_type:?}");
            assert!(sent.last().unwrap().body.contains("Run them with the git-coder now."));
            let _ = std::fs::remove_dir_all(&folder);
        }
    }

    #[test]
    fn user_moves_before_review_do_not_return_git_steps_without_review() {
        let t = team();
        let backlog = t.create(ActorRequest::User, "backlog", None).unwrap();
        let done = t.user_mv_full(&backlog, Done).unwrap();
        assert_eq!(done.task.status, Done);
        assert!(done.git_steps.is_empty());
        assert!(done.coordinator.is_none());

        let testing = t.working("testing");
        t.mv(&testing, Testing).unwrap();
        t.test(&testing, TestStatus::Pass).unwrap();
        let messages = inbox(&t.hub, &t.coord).len();
        let done = t.user_mv_full(&testing, Done).unwrap();
        assert_eq!(done.task.status, Done);
        assert!(done.git_steps.is_empty());
        assert!(done.coordinator.is_none());
        assert_eq!(inbox(&t.hub, &t.coord).len(), messages);
    }

    #[test]
    fn user_written_skip_is_not_a_recorded_coordinator_review_skip() {
        let t = team();
        t.set_git_switches(false, false, false, false);
        let task = t.working("docs");
        t.mv(&task, Testing).unwrap();
        t.test(&task, TestStatus::Pass).unwrap();
        let messages = inbox(&t.hub, &t.coord).len();
        let notifications = notices(&t.hub, &t.coord).len();
        let placed = t.hub.move_task(&task.id, None, &MoveTaskRequest {
            actor: ActorRequest::User,
            to: ToCommit,
            position: None,
            reason: Some("review skipped: docs only".into()),
        }).unwrap();
        assert_eq!(placed.task.status, ToCommit);
        assert!(placed.git_steps.is_empty());
        assert!(placed.coordinator.is_none());
        assert_eq!(inbox(&t.hub, &t.coord).len(), messages);
        assert_eq!(notices(&t.hub, &t.coord).len(), notifications);
        let events = t.events(&placed.task);
        let moved = events.iter().rfind(|event| event.kind == TaskEventKind::Moved).unwrap();
        assert!(moved.meta.get("review_skipped").is_none());

        // Older user moves could have recorded this metadata; they still do not authorize git.
        t.hub.db.board(|b| b.insert_event(
            &task.id,
            TaskEventKind::Moved,
            &Actor::User,
            "review skipped: docs only",
            &serde_json::json!({ "from": Testing, "to": ToCommit, "review_skipped": "docs only" }),
        )).unwrap();

        let why = conflict(t.mv_with_reason(&placed.task, Done, "OK commit"));
        assert!(why.contains("needs a review"), "{why}");
        let done = t.user_mv_full(&placed.task, Done).unwrap();
        assert_eq!(done.task.status, Done);
        assert!(done.git_steps.is_empty());
        assert!(done.coordinator.is_none());
        assert_eq!(inbox(&t.hub, &t.coord).len(), messages);
    }

    #[test]
    fn user_moves_with_a_recorded_coordinator_skip_run_and_dispatch_git_steps() {
        let t = team();
        t.set_git_switches(false, false, false, false);
        let task = t.working("docs");
        t.mv(&task, Testing).unwrap();
        t.test(&task, TestStatus::Pass).unwrap();
        let skipped = t.mv_with_reason(&task, ToCommit, "review skipped: docs only").unwrap().task;

        let messages = inbox(&t.hub, &t.coord).len();
        let moved = t.user_mv_full(&skipped, ToMerge).unwrap();
        assert_eq!(moved.git_steps, ["commit", "push", "open_pr"]);
        assert!(moved.coordinator.is_some());
        let sent = inbox(&t.hub, &t.coord);
        assert_eq!(sent.len(), messages + 1);
        assert!(sent.last().unwrap().body.contains("their OK to commit, push, open_pr"));
        assert!(sent.last().unwrap().body.contains("Run them with the git-coder now."));

        let done = t.user_mv_full(&moved.task, Done).unwrap();
        assert_eq!(done.git_steps, ["merge_pr"]);
        assert!(done.coordinator.is_some());
        let messages = inbox(&t.hub, &t.coord);
        assert!(messages.last().unwrap().body.contains("their OK to merge_pr"));
    }

    #[test]
    fn a_new_test_pass_needs_a_fresh_approval_or_valid_skip_before_git_steps() {
        let t = team();
        t.set_git_switches(false, false, false, false);

        let stale = t.working("stale approval");
        let stale = t.pass(&stale, ReviewDecision::Approved, vec![]);
        let testing = t.user_move(&stale, Testing);
        assert!(testing.review_result.is_none(), "the old approval is invalidated");
        let mut task = t.test(&testing, TestStatus::Pass).unwrap();
        let messages = inbox(&t.hub, &t.coord).len();
        for to in [ToCommit, ToPush, ToOpenPr, ToMerge, Done] {
            let moved = t.user_mv_full(&task, to).unwrap();
            assert_eq!(moved.task.status, to);
            assert!(moved.git_steps.is_empty(), "{to:?} must not use the old approval");
            assert!(moved.coordinator.is_none(), "{to:?} must not dispatch git work");
            assert_eq!(inbox(&t.hub, &t.coord).len(), messages, "{to:?}");
            task = moved.task;
        }

        let changes = t.working("requested changes");
        let changes = t.pass(&changes, ReviewDecision::Changes, vec![critical()]);
        let testing = t.user_move(&changes, Testing);
        let working = t.user_move(&testing, Working);
        assert_eq!(working.review_result.as_ref().map(|r| r.decision), Some(ReviewDecision::Changes));
        assert_eq!(working.review_result.as_ref().map(|r| r.findings.len()), Some(1));
        t.user_move(&working, OnQueue);

        let fresh = t.working("fresh approval");
        let old_approval = t.pass(&fresh, ReviewDecision::Approved, vec![]);
        let testing = t.user_move(&old_approval, Testing);
        let testing = t.test(&testing, TestStatus::Pass).unwrap();
        let review = t.mv(&testing, Review).unwrap();
        let approved = t.review(&review, ReviewDecision::Approved, vec![]).unwrap();
        let before = inbox(&t.hub, &t.coord).len();
        let moved = t.user_mv_full(&approved, ToMerge).unwrap();
        assert_eq!(moved.git_steps, ["commit", "push", "open_pr"]);
        assert!(moved.coordinator.is_some());
        let sent = inbox(&t.hub, &t.coord);
        assert_eq!(sent.len(), before + 1);
        let branch = moved.branch.as_deref().unwrap();
        assert_eq!(sent.last().unwrap().body, format!(
            "[jg-team-dev] The user moved {} from Review to To merge: their OK to commit, push, open_pr. Branch: {branch}. Run them with the git-coder now.",
            moved.task.key
        ));

        let stale_skip = t.working("skip after new test");
        let stale_skip = t.pass(&stale_skip, ReviewDecision::Approved, vec![]);
        let testing = t.user_move(&stale_skip, Testing);
        let testing = t.test(&testing, TestStatus::Pass).unwrap();
        let skipped = t.mv_with_reason(&testing, ToCommit, "review skipped: docs only").unwrap();
        assert!(skipped.task.review_result.is_none(), "the skip does not restore the old approval");
        let before = inbox(&t.hub, &t.coord).len();
        let moved = t.user_mv_full(&skipped.task, ToMerge).unwrap();
        assert_eq!(moved.git_steps, ["commit", "push", "open_pr"]);
        assert!(moved.coordinator.is_some());
        let sent = inbox(&t.hub, &t.coord);
        assert_eq!(sent.len(), before + 1);
        assert!(sent.last().unwrap().body.contains("their OK to commit, push, open_pr"));
        assert!(sent.last().unwrap().body.contains("Run them with the git-coder now."));
    }

    #[test]
    fn requeued_approved_results_do_not_dispatch_manual_git_steps() {
        for destination in [Backlog, OnQueue] {
            let t = team();
            t.set_git_switches(false, false, false, false);
            let task = t.working("requeued approval");
            let approved = t.pass(&task, ReviewDecision::Approved, vec![]);

            let queued = t.user_move(&approved, destination);
            assert_eq!(queued.test_result, None, "{destination:?}: green test is stale");
            assert_eq!(queued.review_result, None, "{destination:?}: approval is stale");

            let messages = inbox(&t.hub, &t.coord).len();
            let notifications = notices(&t.hub, &t.coord).len();
            let placed = t.user_mv_full(&queued, ToCommit).unwrap();
            assert!(placed.git_steps.is_empty(), "{destination:?}");
            assert!(placed.coordinator.is_none(), "{destination:?}");
            assert_eq!(inbox(&t.hub, &t.coord).len(), messages, "{destination:?}");
            assert_eq!(notices(&t.hub, &t.coord).len(), notifications, "{destination:?}");

            let testing = t.user_move(&placed.task, Testing);
            let testing = t.test(&testing, TestStatus::Pass).unwrap();
            let review = t.mv(&testing, Review).unwrap();
            let approved = t.review(&review, ReviewDecision::Approved, vec![]).unwrap();
            let messages = inbox(&t.hub, &t.coord).len();
            let moved = t.user_mv_full(&approved, ToMerge).unwrap();
            assert_eq!(moved.git_steps, ["commit", "push", "open_pr"], "{destination:?}");
            assert!(moved.coordinator.is_some(), "{destination:?}");
            let sent = inbox(&t.hub, &t.coord);
            assert_eq!(sent.len(), messages + 1, "{destination:?}");
            assert!(sent.last().unwrap().body.contains("their OK to commit, push, open_pr"), "{destination:?}");
            assert!(sent.last().unwrap().body.contains("Run them with the git-coder now."), "{destination:?}");
        }

        let t = team();
        let task = t.working("requested changes survive requeue");
        let reviewed = t.pass(&task, ReviewDecision::Changes, vec![critical()]);
        let queued = t.user_move(&reviewed, Backlog);
        assert_eq!(queued.test_result, None);
        assert_eq!(queued.review_result.as_ref().map(|r| r.decision), Some(ReviewDecision::Changes));
        assert_eq!(queued.review_result.as_ref().map(|r| r.findings.len()), Some(1));
    }

    #[test]
    fn requeued_skip_does_not_authorize_manual_git_steps() {
        for destination in [Backlog, OnQueue] {
            let t = team();
            t.set_git_switches(false, false, false, false);
            let task = t.working("requeued skip");
            t.mv(&task, Testing).unwrap();
            t.test(&task, TestStatus::Pass).unwrap();
            let skipped = t.mv_with_reason(&task, ToCommit, "review skipped: docs only").unwrap();

            let queued = t.user_move(&skipped.task, destination);
            assert_eq!(queued.test_result, None, "{destination:?}: green test is stale");
            let messages = inbox(&t.hub, &t.coord).len();
            let notifications = notices(&t.hub, &t.coord).len();

            // A fresh green test without a fresh review still cannot inherit the old skip.
            let testing = t.user_move(&queued, Testing);
            let testing = t.test(&testing, TestStatus::Pass).unwrap();
            let placed = t.user_mv_full(&testing, ToCommit).unwrap();
            assert!(placed.git_steps.is_empty(), "{destination:?}");
            assert!(placed.coordinator.is_none(), "{destination:?}");
            let advanced = t.user_mv_full(&placed.task, ToMerge).unwrap();
            assert!(advanced.git_steps.is_empty(), "{destination:?}");
            assert!(advanced.coordinator.is_none(), "{destination:?}");
            assert_eq!(inbox(&t.hub, &t.coord).len(), messages, "{destination:?}");
            assert_eq!(notices(&t.hub, &t.coord).len(), notifications, "{destination:?}");

            let why = conflict(t.mv_with_reason(&advanced.task, Done, "OK merge"));
            assert!(why.contains("needs a review"), "{destination:?}: {why}");
        }
    }

    #[test]
    fn a_recorded_skip_does_not_apply_to_a_reopened_pass() {
        let t = team();
        t.set_git_switches(false, false, false, false);
        let task = t.working("docs");
        t.mv(&task, Testing).unwrap();
        t.test(&task, TestStatus::Pass).unwrap();
        let skipped = t.mv_with_reason(&task, ToCommit, "review skipped: docs only").unwrap().task;
        t.user_move(&skipped, Testing);
        t.test(&skipped, TestStatus::Pass).unwrap();

        let messages = inbox(&t.hub, &t.coord).len();
        let moved = t.user_mv_full(&skipped, ToMerge).unwrap();
        assert_eq!(moved.task.status, ToMerge);
        assert!(moved.git_steps.is_empty());
        assert!(moved.coordinator.is_none());
        assert_eq!(inbox(&t.hub, &t.coord).len(), messages);
        let why = conflict(t.mv_with_reason(&moved.task, Done, "OK merge"));
        assert!(why.contains("needs a review"), "{why}");
    }

    #[test]
    fn independent_user_moves_also_gate_git_steps() {
        let folder = temp_project("independent-user-gate");
        let t = team_in(folder.to_str().unwrap());
        set_team_type(&t, TeamType::Independent);
        let task = t.working("unchecked");
        let task = t.user_move(&task, Review);
        let messages = inbox(&t.hub, &t.coord).len();
        let moved = t.user_mv_full(&task, ToMerge).unwrap();
        assert_eq!(moved.task.status, ToMerge);
        assert!(moved.git_steps.is_empty());
        assert!(moved.coordinator.is_none());
        assert!(t.user_mv_full(&moved.task, Done).is_err());
        assert_eq!(inbox(&t.hub, &t.coord).len(), messages);

        let task = t.working("approved");
        let task = t.pass(&task, ReviewDecision::Approved, vec![]);
        let done = t.user_mv_full(&task, Done).unwrap();
        assert_eq!(done.task.status, ToMerge);
        assert_eq!(done.git_steps, ["commit", "push", "open_pr"]);
        assert!(done.coordinator.is_some());
        assert!(inbox(&t.hub, &t.coord).last().unwrap().body.contains("Run them with the git-coder now."));
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn response_branch_follows_the_pattern_and_is_empty_without_git_work() {
        let t = team();
        let mut config = t.hub.config();
        config.git.branch_pattern = "feat/{key}-{slug}".into();
        save_test_config(&t.hub, config);
        let task = t.working("Fix the NavBar!");
        // A move before the git columns names no branch.
        let resp = t.mv_full(&task, Testing).unwrap();
        assert_eq!((resp.git_steps.len(), resp.branch), (0, None));
        t.test(&task, TestStatus::Pass).unwrap();
        t.mv(&task, Review).unwrap();
        let reviewed = t.review(&task, ReviewDecision::Approved, vec![]).unwrap();
        let resp = t.mv_full(&reviewed, Done).unwrap();
        assert_eq!(resp.task.status, Done);
        assert_eq!(resp.branch.as_deref(), Some("feat/jgt-1-fix-the-navbar"));
    }

    #[tokio::test]
    async fn board_and_sandbox_use_the_same_live_host_git_policy() {
        use crate::routes;
        use jgt_core::HubClient;

        let folder = temp_project("live-policy");
        let t = team_in(folder.to_str().unwrap());
        let data_dir = t.hub.data_dir();
        let token = policy_test_token(&t.hub, data_dir, &folder);
        let socket = jgt_core::paths::sandbox_socket_path(data_dir);
        let server = serve_hub(routes::sandbox_router(t.hub.clone()), &socket).await;
        let client = HubClient::new(socket).with_token(Some(token));
        let task = t.working("host policy");
        let reviewed = t.pass(&task, ReviewDecision::Approved, vec![]);
        let settings = data_dir.join("config.toml");

        // These edits bypass the hub's cached config and are shared by both policy consumers.
        std::fs::write(&settings, "[git]\nauto_commit = false\nauto_push = false\nauto_open_pr = false\nauto_merge_pr = false\nbranch_pattern = 'first/{key}'\n").unwrap();
        let policy = client.get::<SandboxGitPolicyResponse>("/v1/sandbox/git-policy").await.unwrap();
        assert_eq!(policy.team_type, TeamType::Default);
        assert!(!policy.git.auto_commit);
        let stopped = t.mv_full(&reviewed, Done).unwrap();
        assert_eq!(stopped.task.status, ToCommit);
        assert!(stopped.git_steps.is_empty());
        assert_eq!(stopped.branch.as_deref(), Some("first/jgt-1"));

        std::fs::write(&settings, "[git]\nauto_commit = true\nauto_push = true\nauto_open_pr = true\nauto_merge_pr = true\nbranch_pattern = 'second/{key}'\n").unwrap();
        let policy = client.get::<SandboxGitPolicyResponse>("/v1/sandbox/git-policy").await.unwrap();
        assert!(policy.git.auto_commit && policy.git.auto_push && policy.git.auto_open_pr && policy.git.auto_merge_pr);
        let finished = t.mv_full(&stopped.task, Done).unwrap();
        assert_eq!(finished.task.status, Done);
        assert_eq!(finished.git_steps, ["commit", "push", "open_pr", "merge_pr"]);
        assert_eq!(finished.branch.as_deref(), Some("second/jgt-1"));

        set_team_type(&t, TeamType::Independent);
        std::fs::write(&settings, "[git]\nauto_commit = false\nauto_push = false\nauto_open_pr = false\nauto_merge_pr = false\nbranch_pattern = 'independent/{key}'\n").unwrap();
        let policy = client.get::<SandboxGitPolicyResponse>("/v1/sandbox/git-policy").await.unwrap();
        assert_eq!(policy.team_type, TeamType::Independent);
        assert!(policy.git.auto_commit && policy.git.auto_push && policy.git.auto_open_pr);
        assert!(!policy.git.auto_merge_pr);
        let task = t.working("independent policy");
        let reviewed = t.pass(&task, ReviewDecision::Approved, vec![]);
        let finished = t.mv_full(&reviewed, Done).unwrap();
        assert_eq!(finished.task.status, ToMerge);
        assert_eq!(finished.git_steps, ["commit", "push", "open_pr"]);
        assert_eq!(finished.branch.as_deref(), Some("independent/jgt-2"));

        server.abort();
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn board_git_moves_fail_closed_without_valid_host_policy() {
        let folder = temp_project("bad-policy");
        let t = team_in(folder.to_str().unwrap());
        let task = t.working("host policy error");
        let reviewed = t.pass(&task, ReviewDecision::Approved, vec![]);
        let settings = t.hub.data_dir().join("config.toml");
        let registry = jgt_core::registry::file(t.hub.data_dir());
        let messages = inbox(&t.hub, &t.coord).len();

        std::fs::write(&settings, "[git]\nauto_commit = 'invalid'\n").unwrap();
        assert!(matches!(t.mv_full(&reviewed, Done), Err(HubError::Internal(_))));
        std::fs::write(&settings, toml::to_string(&t.hub.config()).unwrap()).unwrap();

        std::fs::remove_file(&registry).unwrap();
        assert!(matches!(t.mv_full(&reviewed, Done), Err(HubError::Internal(_))));
        assert!(!registry.exists());

        let other = t.hub.data_dir().join("other");
        assert_eq!(
            jgt_core::registry::set_team_type(t.hub.data_dir(), &other, TeamType::Default).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        assert!(!registry.exists());
        std::fs::create_dir_all(folder.join(".team")).unwrap();
        std::fs::write(folder.join(".team/config.toml"), "[team]\ntype = 'independent'\n").unwrap();
        assert!(matches!(t.mv_full(&reviewed, Done), Err(HubError::Internal(_))));
        assert!(!registry.exists());
        assert_eq!(t.get(&reviewed).status, Review);
        assert_eq!(inbox(&t.hub, &t.coord).len(), messages);
        let _ = std::fs::remove_dir_all(&folder);
    }

    /// A git repository without a remote, in a new temp folder.
    fn repo_without_remote(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("jgt-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let init = std::process::Command::new("git")
            .arg("init")
            .arg("-q")
            .arg(&dir)
            .output()
            .unwrap();
        assert!(
            init.status.success(),
            "git init: {}",
            String::from_utf8_lossy(&init.stderr)
        );
        dir
    }

    #[test]
    fn routing_stops_in_to_push_when_the_repo_has_no_remote() {
        let dir = repo_without_remote("no-remote");
        let t = team_in(dir.to_str().unwrap());
        // Every switch is ON, but there is nowhere to push to.
        t.set_git_switches(true, true, true, true);
        let task = t.working("feature");
        let reviewed = t.pass(&task, ReviewDecision::Approved, vec![]);
        let initial_count = notices(&t.hub, &t.coord).len();
        let resp = t.mv_full(&reviewed, Done).unwrap();
        assert_eq!(resp.task.status, ToPush);
        assert_eq!(resp.git_steps, ["commit"]);
        assert_eq!(resp.branch.as_deref(), Some("jgt/jgt-1"));
        let events = t.events(&resp.task);
        let move_event = events
            .iter()
            .rfind(|e| e.kind == TaskEventKind::Moved)
            .unwrap();
        assert_eq!(move_event.body, "routed to To push: no git remote");
        let note = notices(&t.hub, &t.coord)
            .into_iter()
            .nth(initial_count)
            .expect("a notice");
        assert_eq!(
            note.body,
            "\"feature\" is tested and reviewed. Move the card (or answer in chat) to OK the push. Branch: jgt/jgt-1. The team cannot do it: no git remote."
        );

        // The push is not the team's to do here: leaving the column needs the user's OK, and
        // the team cannot jump over it.
        let err = conflict(t.mv(&resp.task, Done));
        assert!(
            err.contains("leaving To push needs the user's OK: quote it in reason"),
            "was: {err}"
        );
        let next = t
            .mv_with_reason(&resp.task, Done, "user: I added the remote")
            .unwrap();
        assert_eq!(next.task.status, ToOpenPr);
        assert_eq!(next.git_steps, ["push"]);
        let events = t.events(&next.task);
        let move_event = events
            .iter()
            .rfind(|e| e.kind == TaskEventKind::Moved)
            .unwrap();
        assert_eq!(
            move_event.body,
            "routed to To open PR: no git remote; user: I added the remote"
        );

        // The user may still move it on.
        let done = t.user_mv_full(&next.task, Done).unwrap();
        assert_eq!(done.task.status, Done);
        assert_eq!(done.git_steps, ["open_pr", "merge_pr"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_caps_checks_only_git_repositories() {
        use jgt_core::config::GitCaps;
        // Not a repository (or not a folder at all): not checked.
        assert_eq!(
            crate::state::board::git_caps("/tmp/jgt-board-test/no-such-folder"),
            GitCaps::default()
        );
        let dir = repo_without_remote("caps");
        let ws = dir.to_str().unwrap();
        assert!(!crate::state::board::git_caps(ws).remote);
        let add = std::process::Command::new("git")
            .args([
                "-C",
                ws,
                "remote",
                "add",
                "origin",
                "https://example.invalid/repo.git",
            ])
            .output()
            .unwrap();
        assert!(add.status.success());
        assert!(crate::state::board::git_caps(ws).remote);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn routing_all_switches_on_routes_to_done() {
        let t = team();
        t.set_git_switches(true, true, true, true);
        let task = t.working("feature");
        let reviewed = t.pass(&task, ReviewDecision::Approved, vec![]);
        let resp = t.mv_full(&reviewed, Done).unwrap();
        assert_eq!(resp.task.status, Done);
        assert_eq!(resp.git_steps, ["commit", "push", "open_pr", "merge_pr"]);
        assert_eq!(resp.branch.as_deref(), Some("jgt/jgt-1"));
    }

    #[test]
    fn routing_commit_off_push_on_routes_to_commit_then_with_reason_to_open_pr() {
        let t = team();
        t.set_git_switches(false, true, false, false);
        let task = t.working("feature");
        let reviewed = t.pass(&task, ReviewDecision::Approved, vec![]);
        let resp1 = t.mv_full(&reviewed, Done).unwrap();
        assert_eq!(resp1.task.status, ToCommit);
        assert_eq!(resp1.git_steps, Vec::<String>::new());

        let resp2 = t
            .mv_with_reason(&resp1.task, Done, "user says OK to commit")
            .unwrap();
        assert_eq!(resp2.task.status, ToOpenPr);
        assert_eq!(
            resp2.git_steps,
            vec!["commit".to_string(), "push".to_string()]
        );
    }

    #[test]
    fn team_refused_git_column_to_working_testing_review() {
        let t = team();
        t.set_git_switches(false, false, false, false);
        let task = t.working("feature");
        let reviewed = t.pass(&task, ReviewDecision::Approved, vec![]);
        let in_git = t.mv(&reviewed, Done).unwrap();
        assert_eq!(in_git.status, ToCommit);

        for dest in [Backlog, OnQueue, Working, Testing, Review] {
            let err = conflict(t.mv(&in_git, dest));
            assert!(
                err.contains(&format!(
                    "is past review; it does not go back to {}",
                    dest.label()
                )),
                "was: {err}"
            );
        }
    }

    #[test]
    fn team_refused_jumping_over_column_whose_switch_is_off() {
        let t = team();
        // commit is ON, push is OFF, open PR and merge PR are ON
        t.set_git_switches(true, false, true, true);
        let task = t.working("feature");
        let reviewed = t.pass(&task, ReviewDecision::Approved, vec![]);
        let in_git = t.mv(&reviewed, Done).unwrap();
        assert_eq!(in_git.status, ToPush);

        // Move task into ToCommit as user to test jumping over ToPush
        let in_commit = t.user_move(&in_git, ToCommit);
        assert_eq!(in_commit.status, ToCommit);

        // Try team move to ToOpenPr jumping over ToPush whose switch is OFF
        let err = conflict(t.mv_with_reason(&in_commit, ToOpenPr, "user ok"));
        assert!(
            err.contains("waits in To push for the user's OK to push"),
            "was: {err}"
        );
    }

    #[test]
    fn team_refused_leaving_column_whose_switch_is_off_without_reason() {
        let t = team();
        t.set_git_switches(false, false, false, false);
        let task = t.working("feature");
        let reviewed = t.pass(&task, ReviewDecision::Approved, vec![]);
        let in_commit = t.mv(&reviewed, Done).unwrap();
        assert_eq!(in_commit.status, ToCommit);

        let err = conflict(t.mv(&in_commit, ToPush));
        assert!(
            err.contains("leaving To commit needs the user's OK: quote it in reason"),
            "was: {err}"
        );

        let err = conflict(t.mv_with_reason(&in_commit, ToPush, "   "));
        assert!(
            err.contains("leaving To commit needs the user's OK: quote it in reason"),
            "was: {err}"
        );
    }

    #[test]
    fn team_refused_review_to_git_column_without_green_test_or_review() {
        let t = team();
        t.set_git_switches(false, false, false, false);
        let task = t.working("feature");
        // User moves directly to Review without test
        let in_review = t.user_move(&task, Review);
        let err = conflict(t.mv(&in_review, ToCommit));
        assert!(
            err.contains("To commit needs a green test of this pass (K6)"),
            "was: {err}"
        );

        // Now add a green test, but no review
        t.user_move(&in_review, Testing);
        t.test(&in_review, TestStatus::Pass).unwrap();
        t.mv(&in_review, Review).unwrap();
        let err = conflict(t.mv(&in_review, ToCommit));
        assert!(
            err.contains("To commit needs a review of this pass (K6)"),
            "was: {err}"
        );
    }

    #[test]
    fn team_move_review_to_git_column_refuses_when_switches_between_are_off() {
        let t = team();
        // 1. commit OFF: Review -> ToPush refused (409)
        t.set_git_switches(false, true, true, true);
        let task = t.working("feature1");
        let reviewed = t.pass(&task, ReviewDecision::Approved, vec![]);
        let err = conflict(t.mv(&reviewed, ToPush));
        assert!(
            err.contains("waits in To commit for the user's OK to commit"),
            "was: {err}"
        );

        // 2. commit ON: Review -> ToPush accepted with git_steps [commit]
        t.set_git_switches(true, false, false, false);
        let resp = t.mv_full(&reviewed, ToPush).unwrap();
        assert_eq!(resp.task.status, ToPush);
        assert_eq!(resp.git_steps, vec!["commit".to_string()]);

        // 3. push OFF: Review -> ToOpenPr refused
        // task is now in ToPush (not in progress), so we can create feature2
        t.set_git_switches(true, false, true, true);
        let task2 = t.working("feature2");
        let reviewed2 = t.pass(&task2, ReviewDecision::Approved, vec![]);
        let err2 = conflict(t.mv(&reviewed2, ToOpenPr));
        assert!(
            err2.contains("waits in To push for the user's OK to push"),
            "was: {err2}"
        );

        // 4. open PR OFF: Review -> Done names the pull request step
        t.set_git_switches(true, true, false, true);
        let err3 = conflict(t.mv(&reviewed2, ToMerge));
        assert!(
            err3.contains("waits in To open PR for the user's OK to open the pull request"),
            "was: {err3}"
        );
    }

    #[test]
    fn user_drag_review_to_git_column_or_done_notifies_coordinator() {
        let t = team();
        t.set_git_switches(false, false, false, false);
        let task = t.working("feature");
        let reviewed = t.pass(&task, ReviewDecision::Approved, vec![]);

        // Drag Review -> ToPush tells Coordinator with git_steps [commit]
        let resp = t.user_mv_full(&reviewed, ToPush).unwrap();
        assert_eq!(resp.task.status, ToPush);
        assert_eq!(resp.git_steps, vec!["commit".to_string()]);
        assert!(resp.coordinator.is_some());

        let msgs = inbox(&t.hub, &t.coord);
        let coord_msg = msgs
            .iter()
            .find(|m| m.body.contains("their OK to commit"))
            .expect("coordinator message");
        let expected = format!(
            "[jg-team-dev] The user moved {} from Review to To push: their OK to commit. Branch: jgt/jgt-1. Run them with the git-coder now.",
            resp.task.key
        );
        assert_eq!(coord_msg.body, expected);

        // Drag Review -> Done tells Coordinator with every git step
        let task2 = t.working("feature2");
        let reviewed2 = t.pass(&task2, ReviewDecision::Approved, vec![]);
        let resp2 = t.user_mv_full(&reviewed2, Done).unwrap();
        assert_eq!(resp2.task.status, Done);
        assert_eq!(resp2.git_steps, ["commit", "push", "open_pr", "merge_pr"]);
        assert_eq!(resp2.branch.as_deref(), Some("jgt/jgt-2"));
        assert!(resp2.coordinator.is_some());

        let msgs2 = inbox(&t.hub, &t.coord);
        let coord_msg2 = msgs2
            .iter()
            .find(|m| {
                m.body
                    .contains("their OK to commit, push, open_pr, merge_pr")
            })
            .expect("coordinator message");
        let expected2 = format!(
            "[jg-team-dev] The user moved {} from Review to Done: their OK to commit, push, open_pr, merge_pr. Branch: jgt/jgt-2. Run them with the git-coder now.",
            resp2.task.key
        );
        assert_eq!(coord_msg2.body, expected2);
    }

    #[test]
    fn routed_body_appends_user_reason_when_leaving_off_column() {
        let t = team();
        // commit OFF, push OFF, open PR and merge PR ON
        t.set_git_switches(false, false, true, true);
        let task = t.working("feature");
        let reviewed = t.pass(&task, ReviewDecision::Approved, vec![]);
        let in_commit = t.mv(&reviewed, Done).unwrap();
        assert_eq!(in_commit.status, ToCommit);

        // Card leaves ToCommit (auto_commit is OFF) with reason; routes to ToPush (auto_push is OFF)
        let resp = t
            .mv_with_reason(&in_commit, Done, "user agreed in chat")
            .unwrap();
        assert_eq!(resp.task.status, ToPush);

        let events = t.events(&resp.task);
        let move_event = events
            .iter()
            .rfind(|e| e.kind == TaskEventKind::Moved)
            .unwrap();
        assert_eq!(
            move_event.body,
            "routed to To push: auto-push OFF; user agreed in chat"
        );
    }

    #[test]
    fn user_drag_to_commit_to_done_no_gate_skipped_and_notifies_coordinator() {
        let t = team();
        t.set_git_switches(false, false, false, false);
        let task = t.working("feature");
        let reviewed = t.pass(&task, ReviewDecision::Approved, vec![]);
        let in_commit = t.mv(&reviewed, Done).unwrap();
        assert_eq!(in_commit.status, ToCommit);

        let resp = t.user_mv_full(&in_commit, Done).unwrap();
        assert_eq!(resp.task.status, Done);
        assert_eq!(resp.git_steps, ["commit", "push", "open_pr", "merge_pr"]);
        assert!(resp.coordinator.is_some());

        let events = t.events(&resp.task);
        let move_event = events
            .iter()
            .rfind(|e| e.kind == TaskEventKind::Moved)
            .unwrap();
        assert!(
            move_event.meta.get("gate_skipped").is_none()
                || move_event.meta["gate_skipped"].is_null()
        );

        let msgs = inbox(&t.hub, &t.coord);
        let coord_msg = msgs
            .iter()
            .find(|m| {
                m.body
                    .contains("their OK to commit, push, open_pr, merge_pr")
            })
            .expect("coordinator message");
        let expected = format!(
            "[jg-team-dev] The user moved {} from To commit to Done: their OK to commit, push, open_pr, merge_pr. Branch: jgt/jgt-1. Run them with the git-coder now.",
            resp.task.key
        );
        assert_eq!(coord_msg.body, expected);
    }

    #[test]
    fn user_drag_git_column_to_working_is_allowed_and_logged_with_gate_skipped() {
        let t = team();
        t.set_git_switches(false, false, false, false);
        let task = t.working("feature");
        let reviewed = t.pass(&task, ReviewDecision::Approved, vec![]);
        let in_commit = t.mv(&reviewed, Done).unwrap();
        assert_eq!(in_commit.status, ToCommit);

        let moved = t.user_move(&in_commit, Working);
        assert_eq!(moved.status, Working);

        let events = t.events(&moved);
        let move_event = events
            .iter()
            .rfind(|e| e.kind == TaskEventKind::Moved)
            .unwrap();
        let skipped = move_event.meta["gate_skipped"]
            .as_str()
            .expect("gate_skipped logged");
        assert!(skipped.contains("is past review; it does not go back to Working"));
    }

    #[test]
    fn user_drag_to_commit_to_on_queue_resets_rounds() {
        let t = team();
        t.set_git_switches(false, false, false, false);
        let task = t.working("feature");
        t.pass(&task, ReviewDecision::Changes, vec![high()]);
        let task = t.user_move(&task, Working);
        assert_eq!(task.review_rounds, 1);
        let reviewed = t.pass(&task, ReviewDecision::Approved, vec![]);
        let in_commit = t.mv(&reviewed, Done).unwrap();
        assert_eq!(in_commit.status, ToCommit);
        assert_eq!(in_commit.review_rounds, 1);

        let reopened = t.user_move(&in_commit, OnQueue);
        assert_eq!(reopened.status, OnQueue);
        assert_eq!(reopened.review_rounds, 0);
        assert_eq!(reopened.round_limit, ROUND_LIMIT);
        assert!(reopened.test_result.is_none());
        assert!(reopened.review_result.is_none());
    }

    #[test]
    fn card_in_to_commit_does_not_block_working_at_wip_limit_1() {
        let t = team();
        t.set_git_switches(false, false, false, false);
        let t1 = t.working("t1");
        let reviewed = t.pass(&t1, ReviewDecision::Approved, vec![]);
        let in_commit = t.mv(&reviewed, Done).unwrap();
        assert_eq!(in_commit.status, ToCommit);

        let t2 = t.queued("t2");
        let working = t.mv(&t2, Working).unwrap();
        assert_eq!(working.status, Working);
    }

    #[test]
    fn follow_up_filed_once_on_review_to_to_commit_not_again_on_reaching_done() {
        let t = team();
        t.set_git_switches(false, false, false, false);
        let task = t.working("feature");
        let task = t.pass(&task, ReviewDecision::Approved, vec![minor()]);
        let in_commit = t.user_move(&task, ToCommit);
        assert_eq!(in_commit.status, ToCommit);

        let tasks_before = t.hub.tasks(WS, false).unwrap();
        let follow_ups: Vec<_> = tasks_before
            .iter()
            .filter(|x| x.parent_id.as_deref() == Some(&in_commit.id))
            .collect();
        assert_eq!(
            follow_ups.len(),
            1,
            "one follow-up created on entering To commit"
        );

        t.set_git_switches(true, true, true, true);
        let in_done = t.mv(&in_commit, Done).unwrap();
        assert_eq!(in_done.status, Done);

        let tasks_after = t.hub.tasks(WS, false).unwrap();
        let follow_ups_after: Vec<_> = tasks_after
            .iter()
            .filter(|x| x.parent_id.as_deref() == Some(&in_commit.id))
            .collect();
        assert_eq!(
            follow_ups_after.len(),
            1,
            "no second follow-up created on reaching Done"
        );
    }

    #[test]
    fn warning_notify_for_card_entering_to_push() {
        let t = team();
        t.set_git_switches(true, false, false, false);
        let task = t.working("feature");
        let reviewed = t.pass(&task, ReviewDecision::Approved, vec![]);

        let initial_count = notices(&t.hub, &t.coord).len();
        let in_push = t.mv(&reviewed, Done).unwrap();
        assert_eq!(in_push.status, ToPush);

        let n = notices(&t.hub, &t.coord);
        let new_notices: Vec<_> = n.into_iter().skip(initial_count).collect();
        assert_eq!(new_notices.len(), 1);
        let note = &new_notices[0];
        assert_eq!(note.meta_str("level"), Some("warning"));
        let expected_title = format!("{} waits for your OK to push", in_push.key);
        assert_eq!(note.meta_str("title"), Some(expected_title.as_str()));
        assert_eq!(
            note.body,
            format!(
                "\"{}\" is tested and reviewed. Move the card (or answer in chat) to OK the push. Branch: jgt/jgt-1.",
                in_push.title
            )
        );
    }

    #[test]
    fn done_notification_lists_steps_per_git_policy() {
        let t = team();
        t.set_git_switches(true, true, true, true);
        let task = t.working("feature");
        let reviewed = t.pass(&task, ReviewDecision::Approved, vec![]);
        let initial_count = notices(&t.hub, &t.coord).len();
        let done = t.mv(&reviewed, Done).unwrap();
        assert_eq!(done.status, Done);

        let n = notices(&t.hub, &t.coord);
        let new_notices: Vec<_> = n.into_iter().skip(initial_count).collect();
        let done_title = format!("{} is Done", done.key);
        let done_notice = new_notices
            .iter()
            .find(|m| m.meta_str("title") == Some(done_title.as_str()))
            .expect("done notice");
        assert_eq!(done_notice.meta_str("level"), Some("success"));
        assert!(
            done_notice.body.contains(
                "Done: tested, reviewed; commit, push, open PR, merge PR per git policy."
            )
        );
    }

    #[test]
    fn the_coordinator_may_skip_the_review_with_a_logged_reason() {
        let t = team();
        t.set_git_switches(true, true, true, true);
        let task = t.working("docs");
        t.mv(&task, Testing).unwrap();
        t.test(&task, TestStatus::Pass).unwrap();
        let initial_count = notices(&t.hub, &t.coord).len();
        let done = t
            .mv_with_reason(&task, Done, "Review Skipped: docs only, tests green")
            .unwrap()
            .task;
        assert_eq!(done.status, Done);
        assert!(done.review_result.is_none());

        let events = t.events(&done);
        let moved = events
            .iter()
            .rev()
            .find(|e| e.kind == TaskEventKind::Moved)
            .unwrap();
        assert_eq!(moved.body, "Review Skipped: docs only, tests green");
        assert_eq!(moved.meta["review_skipped"], "docs only, tests green");
        assert!(
            !events.iter().any(|e| e.kind == TaskEventKind::FollowUp),
            "no follow-up without a review"
        );

        let n = notices(&t.hub, &t.coord);
        let done_title = format!("{} is Done", done.key);
        let done_notice = n
            .iter()
            .skip(initial_count)
            .find(|m| m.meta_str("title") == Some(done_title.as_str()))
            .expect("done notice");
        assert!(done_notice.body.contains(
            "Done: tested, review skipped; commit, push, open PR, merge PR per git policy."
        ));
    }

    #[test]
    fn skipping_the_review_routes_by_git_policy_and_says_so() {
        let t = team();
        t.set_git_switches(true, false, false, false);
        let task = t.working("docs");
        t.mv(&task, Testing).unwrap();
        t.test(&task, TestStatus::Pass).unwrap();
        let moved = t
            .mv_with_reason(&task, Done, "review skipped: skill text only")
            .unwrap();
        assert_eq!(moved.task.status, ToPush);
        assert_eq!(moved.git_steps, vec!["commit".to_string()]);
        let n = notices(&t.hub, &t.coord);
        let last = n.last().unwrap();
        assert!(
            last.body
                .starts_with("\"docs\" is tested, review skipped. Move the card"),
            "{}",
            last.body
        );
    }

    #[test]
    fn skipping_the_review_needs_the_reason_and_a_green_test() {
        let t = team();
        t.set_git_switches(true, true, true, true);
        let task = t.working("docs");
        t.mv(&task, Testing).unwrap();
        // No test result yet: refused even with the reason.
        let why = conflict(t.mv_with_reason(&task, Done, "review skipped: docs only"));
        assert!(why.contains("green test"), "{why}");
        t.test(&task, TestStatus::Pass).unwrap();
        // Without a reason, with another reason, or with an empty why: refused with the format.
        for r in [None, Some("docs only"), Some("review skipped:  ")] {
            let res = match r {
                Some(r) => t.mv_with_reason(&task, Done, r),
                None => t.mv_full(&task, Done),
            };
            let why = conflict(res);
            assert!(why.contains("review skipped: <why>"), "{why}");
        }
        let why = conflict(t.mv_with_reason(&task, ToCommit, "because"));
        assert!(why.contains("review skipped: <why>"), "{why}");
        assert_eq!(t.get(&task).status, Testing);

        // A red test: refused too.
        let t = team();
        let red = t.working("red");
        t.mv(&red, Testing).unwrap();
        t.test(&red, TestStatus::Fail).unwrap();
        let why = conflict(t.mv_with_reason(&red, Done, "review skipped: docs only"));
        assert!(why.contains("green test"), "{why}");
    }

    #[test]
    fn skipping_the_review_keeps_the_git_waits_in_between() {
        let t = team();
        t.set_git_switches(false, false, false, false);
        let task = t.working("docs");
        t.mv(&task, Testing).unwrap();
        t.test(&task, TestStatus::Pass).unwrap();
        let why = conflict(t.mv_with_reason(&task, ToPush, "review skipped: docs only"));
        assert!(why.contains("waits in To commit"), "{why}");
        let in_commit = t
            .mv_with_reason(&task, ToCommit, "review skipped: docs only")
            .unwrap()
            .task;
        assert_eq!(in_commit.status, ToCommit);
    }

    #[test]
    fn review_with_changes_still_waits_for_the_user() {
        let t = team();
        t.set_git_switches(true, true, true, true);
        let task = t.working("feature");
        let reviewed = t.pass(&task, ReviewDecision::Changes, vec![critical()]);
        let why = conflict(t.mv_with_reason(&reviewed, Done, "review skipped: trivial"));
        assert!(why.contains("requested changes"), "{why}");
    }

    #[test]
    fn skipping_the_review_after_a_changes_review_is_refused() {
        let t = team();
        t.set_git_switches(true, true, true, true);
        let task = t.working("feature");
        t.pass(&task, ReviewDecision::Changes, vec![critical()]);
        // The user decides on a fix round: the Changes review stays on the card for the coder.
        t.user_move(&task, Working);
        t.mv(&task, Testing).unwrap();
        t.test(&task, TestStatus::Pass).unwrap();
        assert_eq!(
            t.get(&task).review_result.map(|r| r.decision),
            Some(ReviewDecision::Changes)
        );
        let why = conflict(t.mv_with_reason(&task, Done, "review skipped: small fix"));
        assert!(
            why.contains("the reviewer asked for changes: send it to Review for a new review"),
            "{why}"
        );
        assert_eq!(t.get(&task).status, Testing);
        // A new review is the way on.
        t.mv(&task, Review).unwrap();
        t.review(&task, ReviewDecision::Approved, vec![]).unwrap();
        assert_eq!(t.mv(&task, Done).unwrap().status, Done);
    }

    #[test]
    fn a_skip_is_logged_and_labelled_by_the_skip_move() {
        let t = team();
        t.set_git_switches(false, false, false, false);
        let task = t.working("docs");
        t.mv(&task, Testing).unwrap();
        t.test(&task, TestStatus::Pass).unwrap();
        let in_commit = t
            .mv_with_reason(&task, ToCommit, "review skipped: docs only")
            .unwrap()
            .task;
        assert_eq!(in_commit.status, ToCommit);
        let events = t.events(&in_commit);
        let moved = events
            .iter()
            .rev()
            .find(|e| e.kind == TaskEventKind::Moved)
            .unwrap();
        assert_eq!(moved.meta["review_skipped"], "docs only");
        let n = notices(&t.hub, &t.coord);
        assert!(
            n.last()
                .unwrap()
                .body
                .contains("is tested, review skipped."),
            "{}",
            n.last().unwrap().body
        );
        // A later git step still says the review was skipped.
        t.user_move(&task, ToPush);
        let n = notices(&t.hub, &t.coord);
        assert!(
            n.last()
                .unwrap()
                .body
                .contains("is tested, review skipped."),
            "{}",
            n.last().unwrap().body
        );

        // A reviewed card is labelled reviewed.
        let reviewed = t.working("feature");
        t.pass(&reviewed, ReviewDecision::Approved, vec![]);
        t.mv(&reviewed, ToCommit).unwrap();
        let n = notices(&t.hub, &t.coord);
        assert!(
            n.last().unwrap().body.contains("is tested and reviewed."),
            "{}",
            n.last().unwrap().body
        );
    }

    #[test]
    fn coordinator_re_register_in_worktree_keeps_original_cwd() {
        let hub = hub();
        let coord = session(&hub, "coord-ext-1", jgt_core::COORDINATOR, "/w", None);
        assert_eq!(coord.cwd.as_deref(), Some("/w"));

        // Re-register the same external_id with a worktree cwd:
        let re_coord = session(
            &hub,
            "coord-ext-1",
            jgt_core::COORDINATOR,
            "/w/.team/worktrees/jgt-5",
            None,
        );
        assert_eq!(re_coord.id, coord.id);
        assert_eq!(
            re_coord.cwd.as_deref(),
            Some("/w"),
            "coordinator cwd must not change when cd'd into worktree"
        );

        let curr = hub.db.current_coordinator("/w").unwrap();
        assert_eq!(
            curr.as_ref().map(|s| s.id.as_str()),
            Some(coord.id.as_str())
        );

        let actor = hub.actor(&as_session(&re_coord), "/w").unwrap();
        assert_eq!(
            actor,
            Actor::Coordinator {
                session: coord.id.clone()
            }
        );

        // A worker's cwd still updates on re-register:
        let worker = session(&hub, "worker-ext-1", "coder", "/w", Some(&coord.id));
        assert_eq!(worker.cwd.as_deref(), Some("/w"));
        let re_worker = session(
            &hub,
            "worker-ext-1",
            "coder",
            "/w/.team/worktrees/jgt-5",
            Some(&coord.id),
        );
        assert_eq!(re_worker.id, worker.id);
        assert_eq!(
            re_worker.cwd.as_deref(),
            Some("/w/.team/worktrees/jgt-5"),
            "worker cwd updates on re-register"
        );
    }

    #[test]
    fn coordinator_with_null_cwd_gets_one_set() {
        let hub = hub();
        let coord = hub
            .register(&RegisterRequest {
                harness: Harness::ClaudeCode,
                external_id: "coord-null-ext".into(),
                cwd: None,
                title: None,
                pid: None,
                transcript_path: None,
                source: Some("startup".into()),
                role: Some(jgt_core::COORDINATOR.into()),
                parent: None,
                token: None,
            })
            .unwrap();
        assert_eq!(coord.cwd, None);

        // Re-register with a worktree cwd sets the healed project folder:
        let re_coord = hub
            .register(&RegisterRequest {
                harness: Harness::ClaudeCode,
                external_id: "coord-null-ext".into(),
                cwd: Some("/w/.team/worktrees/jgt-5".into()),
                title: None,
                pid: None,
                transcript_path: None,
                source: Some("startup".into()),
                role: Some(jgt_core::COORDINATOR.into()),
                parent: None,
                token: None,
            })
            .unwrap();
        assert_eq!(re_coord.id, coord.id);
        assert_eq!(
            re_coord.cwd.as_deref(),
            Some("/w"),
            "NULL-cwd coordinator gets project folder set"
        );

        let curr = hub.db.current_coordinator("/w").unwrap();
        assert_eq!(
            curr.as_ref().map(|s| s.id.as_str()),
            Some(coord.id.as_str())
        );
    }

    #[test]
    fn stuck_worktree_cwd_is_healed_to_project_folder() {
        let hub = hub();
        let coord = session_with_id(
            &hub,
            "coord-stuck-id",
            "coord-stuck-ext",
            jgt_core::COORDINATOR,
            "/w/.team/worktrees/jgt-5",
            None,
        );
        assert_eq!(coord.cwd.as_deref(), Some("/w/.team/worktrees/jgt-5"));

        // Re-register heals the stuck cwd to the project folder:
        let re_coord = session(
            &hub,
            "coord-stuck-ext",
            jgt_core::COORDINATOR,
            "/w/.team/worktrees/jgt-5",
            None,
        );
        assert_eq!(re_coord.id, coord.id);
        assert_eq!(
            re_coord.cwd.as_deref(),
            Some("/w"),
            "stuck worktree cwd must heal to project folder"
        );

        let curr = hub.db.current_coordinator("/w").unwrap();
        assert_eq!(
            curr.as_ref().map(|s| s.id.as_str()),
            Some(coord.id.as_str())
        );
    }

    #[test]
    fn task_lookup_by_key_with_worktree_workspace_returns_project_task() {
        let hub = hub();
        let folder = "/w";
        let task = hub
            .create_task(&CreateTaskRequest {
                actor: ActorRequest::User,
                workspace: folder.into(),
                title: "project task".into(),
                description: String::new(),
                priority: None,
                status: None,
                parent_id: None,
                depends_on: Vec::new(),
            })
            .unwrap();

        // Looking up the task by key with a worktree subfolder resolves to the project task:
        let found = hub
            .task(&task.key, Some("/w/.team/worktrees/jgt-5"))
            .unwrap();
        assert_eq!(found.id, task.id);
        assert_eq!(found.key, task.key);

        // tasks() list also resolves worktree to the project:
        let tasks = hub.tasks("/w/.team/worktrees/jgt-5", false).unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].id, task.id);
    }

    #[test]
    fn coordinator_with_worktree_cwd_in_db_matches_workspace() {
        let hub = hub();
        // Insert directly via db/session helper a coordinator row whose cwd is already /w/.team/worktrees/jgt-5
        let coord = session_with_id(
            &hub,
            "coord-wt-id",
            "coord-wt-ext",
            jgt_core::COORDINATOR,
            "/w/.team/worktrees/jgt-5",
            None,
        );

        let curr = hub.db.current_coordinator("/w").unwrap();
        assert_eq!(
            curr.as_ref().map(|s| s.id.as_str()),
            Some(coord.id.as_str())
        );

        let live = hub.db.live_coordinator("/w").unwrap();
        assert_eq!(
            live.as_ref().map(|s| s.id.as_str()),
            Some(coord.id.as_str())
        );

        let actor = hub.actor(&as_session(&coord), "/w").unwrap();
        assert_eq!(
            actor,
            Actor::Coordinator {
                session: coord.id.clone()
            }
        );

        // A different project /w2 does not match it:
        assert!(hub.db.current_coordinator("/w2").unwrap().is_none());
        assert!(hub.db.live_coordinator("/w2").unwrap().is_none());
        assert!(hub.actor(&as_session(&coord), "/w2").is_err());
    }
}
