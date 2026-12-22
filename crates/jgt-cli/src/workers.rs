//! Workers: fresh `claude -p` sessions a Coordinator starts with one skill and a brief.
//!
//! `jg-team-dev worker` returns at once; a detached `jg-team-dev worker-run` runs the session and
//! relays its result to the Coordinator through the hub, like a message from the user. That way
//! the result reaches the Coordinator even while it waits for the user in listen mode, and wakes
//! it when it went to sleep.

use crate::{runs, snapshot, team::prepare_worker_files, worktree};
use anyhow::{Context, Result, bail};
use jgt_core::{
    Harness, HubClient, Session, SessionStatus, Task, TaskEventKind,
    api::{
        ActorRequest, PatchTaskRequest, SessionsResponse, TaskEventRequest, TaskEventsResponse, WorkerStartRequest,
        WorkerStartResponse,
    },
    client::encode_query,
    config::{Config, EFFORT_LEVELS, SessionSettings},
    harness::{self, WorkerLaunch},
    launch::{DISPATCH_ENV, RunnerObservation},
    paths, procs, sandbox,
    team::{self, PARENT_ENV, ROLE_ENV, TASK_ENV, WORKER_SKILLS},
};
use serde_json::Value;
use std::{
    io::{self, IsTerminal, Read},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    time::{Duration, Instant},
};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};

#[derive(clap::Args)]
pub struct WorkerArgs {
    /// coder, reviewer, git-coder or spec-builder.
    pub skill: String,
    /// Continue the same Codex worker conversation within its task round or planning run.
    #[arg(long)]
    pub resume: Option<String>,
    /// Short task title, shown as the worker's chat title (`<skill> · <task>`).
    #[arg(long)]
    pub task: String,
    /// Read the brief from this file (otherwise from the remaining arguments, or stdin).
    #[arg(long)]
    pub brief_file: Option<PathBuf>,
    /// Folder the worker works in (default: the current folder).
    #[arg(long)]
    pub cwd: Option<PathBuf>,
    /// Work in the git worktree `.team/worktrees/<name>` on its task branch, created from HEAD
    /// if it does not exist. Coders need this in a git repository; reviewers can point at a
    /// coder's worktree with the same name.
    #[arg(long, conflicts_with = "cwd")]
    pub worktree: Option<String>,
    /// Let a coder write the main worktree directly (only after warning the user).
    #[arg(long, conflicts_with = "worktree")]
    pub main_worktree: bool,
    /// Coordinator session id (default: the Coordinator running this command).
    #[arg(long)]
    pub parent: Option<String>,
    /// Record the worker in this run (default: the Coordinator's open run, or a new one).
    #[arg(long)]
    pub run: Option<String>,
    /// The Board task the worker works on (JGT-12): the worktree defaults to `jgt-12`, the run
    /// to the task's, the worker reads the task with `task_get`, and the card shows it (K11, K14).
    #[arg(long)]
    pub task_id: Option<String>,
    /// Model for this worker only, over the config's (E1b).
    #[arg(long)]
    pub model: Option<String>,
    /// Effort for this worker only (low, medium, high, xhigh, max), over the config's (E1b).
    #[arg(long)]
    pub effort: Option<String>,
    /// The brief.
    pub brief: Vec<String>,
}

#[derive(clap::Args)]
pub struct WorkerRunArgs {
    #[arg(long)]
    pub skill: String,
    #[arg(long)]
    pub task: String,
    #[arg(long)]
    pub brief_file: PathBuf,
    #[arg(long)]
    pub cwd: PathBuf,
    #[arg(long)]
    pub parent: String,
    #[arg(long)]
    pub session_id: String,
    #[arg(long)]
    pub run_dir: PathBuf,
    /// For a worker the hub starts for a sandbox: the brief's path inside the project, which the
    /// sandboxed worker can read (`--brief-file` is then a host-private copy it cannot see).
    #[arg(long)]
    pub project_brief: Option<PathBuf>,
    /// The Board task (hub id), handed to the worker as `JGT_TASK`.
    #[arg(long)]
    pub task_id: Option<String>,
    #[arg(long)]
    pub model: Option<String>,
    #[arg(long)]
    pub effort: Option<String>,
    /// Host-validated Codex conversation for continuing the same worker.
    #[arg(long, hide = true)]
    pub resume_thread: Option<String>,
}

/// The settings a worker runs with: the role's from the config, moved to the role's fallback
/// harness when its own cannot run here, then this worker's `--model` and `--effort` over them
/// (they apply to the harness it actually runs on, which `jg-team-dev worker` prints). The notes
/// say what was replaced, for the worker's chat and the Coordinator.
pub(crate) fn worker_settings(
    config: &Config,
    skill: &str,
    cwd: &Path,
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<(SessionSettings, Vec<String>)> {
    pick_settings(
        config.team.for_skill_checked(skill, cwd),
        skill,
        model,
        effort,
        |h| harness_ready(config, h),
    )
}

fn pick_settings(
    (mut settings, mut notes): (SessionSettings, Vec<String>),
    skill: &str,
    model: Option<&str>,
    effort: Option<&str>,
    ready: impl Fn(Harness) -> std::result::Result<(), String>,
) -> Result<(SessionSettings, Vec<String>)> {
    if let Err(why) = ready(settings.harness) {
        let Some(fallback) = settings.on_fallback() else {
            bail!("{skill}: {why}, and the role has no fallback harness");
        };
        notes.push(format!(
            "{skill}: {why}; using the fallback {}",
            fallback.describe(skill)
        ));
        settings = fallback;
        if let Err(why) = ready(settings.harness) {
            bail!("{skill}: the fallback cannot run either: {why}");
        }
    }
    if let Some(m) = model.map(str::trim).filter(|m| !m.is_empty()) {
        settings.model = m.to_string();
    }
    if let Some(e) = effort.map(str::trim).filter(|e| !e.is_empty()) {
        if !EFFORT_LEVELS.contains(&e) {
            bail!(
                "unknown effort `{e}`; use one of: {}",
                EFFORT_LEVELS.join(", ")
            );
        }
        settings.effort = jgt_core::harness::nearest_effort(settings.harness, e)
            .unwrap_or(e)
            .to_string();
    }
    Ok((settings, notes))
}

/// Whether a worker can run on `harness` here.
fn harness_ready(config: &Config, harness: Harness) -> std::result::Result<(), String> {
    let adapter = harness::adapter(harness)
        .ok_or_else(|| format!("{} cannot run workers", harness.label()))?;
    adapter
        .find(config)
        .map(|_| ())
        .map_err(|e| format!("{} is not installed ({e})", harness.label()))
}

/// The worktree of a worker on a task: the one asked for, else the task key in lowercase
/// (`JGT-12` → `.team/worktrees/jgt-12`), unless it works elsewhere.
fn task_worktree(args: &WorkerArgs, task: Option<&Task>) -> Option<String> {
    match (&args.worktree, task) {
        (Some(name), _) => Some(name.clone()),
        (None, Some(t)) if args.cwd.is_none() && !args.main_worktree => Some(t.worktree.clone().unwrap_or_else(|| t.key.to_lowercase())),
        _ => None,
    }
}

/// `/v1/tasks/<task>[<tail>]?workspace=<the Coordinator's folder>`.
fn task_path(parent: &Session, task: &str, tail: &str) -> Result<String> {
    let workspace = parent
        .cwd
        .as_deref()
        .context("the Coordinator has no folder")?;
    let workspace = jgt_core::team::project_folder(workspace);
    Ok(format!(
        "/v1/tasks/{}{tail}?workspace={}",
        encode_query(task),
        encode_query(workspace)
    ))
}

/// Logs a worker's start or finish on its task, so the card shows who is on it.
async fn log_worker(
    client: &HubClient,
    actor: &str,
    task: &str,
    kind: TaskEventKind,
    body: String,
    meta: Value,
) -> Result<()> {
    let req = TaskEventRequest {
        actor: ActorRequest::Session {
            session: actor.to_string(),
        },
        kind,
        body,
        meta,
    };
    let _: jgt_core::TaskEvent = client
        .post(&format!("/v1/tasks/{task}/events"), &req)
        .await?;
    Ok(())
}

/// A random version 4 UUID, used as the worker's Claude Code session id.
pub(crate) fn new_uuid() -> Result<String> {
    let mut b = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    ))
}

/// The Coordinator that runs this command: the hub session of the agent above us
/// (`team::caller_resolve_path`).
pub(crate) async fn coordinator(client: &HubClient, explicit: Option<String>) -> Result<Session> {
    let session: Session = match explicit {
        Some(id) => client.get(&format!("/v1/sessions/{id}")).await?,
        None => {
            let path = jgt_core::team::caller_resolve_path().context("not started from a Coordinator session; pass --parent")?;
            client.get(&path).await.context("this session is not a jg-team-dev Coordinator; pass --parent")?
        }
    };
    if !session.is_coordinator() {
        bail!("{}", session.not_coordinator_error());
    }
    Ok(session)
}

fn read_brief(args: &WorkerArgs) -> Result<String> {
    let brief = if let Some(file) = &args.brief_file {
        std::fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?
    } else if !args.brief.is_empty() {
        args.brief.join(" ")
    } else if !std::io::stdin().is_terminal() {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text)?;
        text
    } else {
        String::new()
    };
    if brief.trim().is_empty() {
        bail!("the brief is empty: pass it as arguments, with --brief-file, or on stdin");
    }
    Ok(brief)
}

/// The coder of `parent` still running, if any: only one coder codes at a time. A finished
/// session, or one whose process is gone (`alive` says no), does not count.
fn running_coder<'a>(
    sessions: &'a [Session],
    parent: &'a str,
    alive: impl Fn(&Session) -> bool + 'a,
) -> Option<&'a Session> {
    jgt_core::team::running_workers(sessions, parent, alive)
        .find(|s| s.role.as_deref() == Some("coder"))
}

/// Whether a worker start runs on this host or must be asked of the hub because this process is
/// inside a team sandbox.
#[derive(Debug, PartialEq, Eq)]
enum StartRoute {
    Host,
    Sandbox { token: String },
}

fn start_route(token: Option<String>) -> StartRoute {
    match token {
        Some(token) => StartRoute::Sandbox { token },
        None => StartRoute::Host,
    }
}

pub async fn start(args: WorkerArgs) -> Result<()> {
    if !WORKER_SKILLS.contains(&args.skill.as_str()) {
        bail!(
            "unknown skill `{}`; use one of: {}",
            args.skill,
            WORKER_SKILLS.join(", ")
        );
    }
    anyhow::ensure!(args.skill != "coder" || args.task_id.is_some(), "coder requires --task-id <JGT-key>");
    let planning = args.skill == team::SPEC_BUILDER;
    if planning {
        anyhow::ensure!(args.task_id.is_none() && args.cwd.is_none() && args.worktree.is_none() && !args.main_worktree,
            "spec-builder plans in the Coordinator's project before a task exists");
    }
    if args.resume.is_some() {
        anyhow::ensure!(team::supports_worker_resume(&args.skill)
            && if planning { args.run.is_some() } else { args.task_id.is_some() },
            "--resume requires the spec-builder's original --run or a coder/git-coder --task-id");
        anyhow::ensure!(args.cwd.is_none() && args.worktree.is_none() && !args.main_worktree
            && (planning || args.run.is_none()) && args.model.is_none() && args.effort.is_none(),
            "resumed workers keep their original folder, run, model and effort");
    }
    let mut brief = read_brief(&args)?;
    if let Some(e) = args
        .effort
        .as_deref()
        .filter(|e| !EFFORT_LEVELS.contains(e))
    {
        bail!(
            "unknown effort `{e}`; use one of: {}",
            EFFORT_LEVELS.join(", ")
        );
    }
    let client = HubClient::default();
    let parent = coordinator(&client, args.parent.clone()).await?;
    if matches!(args.skill.as_str(), "coder" | "reviewer") && args.resume.is_none()
        && let Some(folder) = parent.cwd.as_deref()
    {
        let workspace = jgt_core::team::project_folder(folder);
        let path = format!("/v1/tasks?workspace={}&session={}", encode_query(workspace), encode_query(&parent.id));
        let tasks = match client.get::<jgt_core::api::TasksResponse>(&path).await {
            Ok(board) => board.tasks,
            Err(_) => {
                eprintln!("jg-team-dev: project history unavailable, using task guidance only");
                Vec::new()
            }
        };
        let insights = jgt_core::insights::Insights::from_tasks(workspace, &tasks);
        let guidance = insights.guidance(&args.skill, &format!("{}\n{}", args.task, brief));
        brief.push_str(&guidance);
    }
    let token = jgt_core::sandbox_token::coordinator_credential()
        .context("start the worker from its registered Coordinator")?;
    let client = client.with_timeout(Duration::from_secs(120));
    match start_route(jgt_core::sandbox_token::from_env()) {
        StartRoute::Sandbox { .. } => request_worker_start(&client, &args, &brief, &parent, &token).await,
        StartRoute::Host if parent.sandbox_project.is_some() || sandbox::try_is_independent(&sandbox_project(&parent)?)? => {
            request_worker_start(&client, &args, &brief, &parent, &token).await
        }
        StartRoute::Host => submit_start(&client, &args, &brief, &parent, &token, true).await,
    }
}

/// A worker start prepared inside the sandbox: what both the host start and the request to the
/// hub need.
struct PreparedWorker {
    task: Option<Task>,
    worktree_name: Option<String>,
    cwd: PathBuf,
    run: runs::Run,
    id: String,
}

/// The work the Coordinator's `worker` command does before anything starts: resolve the task and
/// worktree, save a fix-round snapshot, open the run and pick the worker id. The host ends it by
/// launching `worker-run`; a sandboxed Coordinator sends it to the hub instead.
async fn prepare_worker_start(
    client: &HubClient,
    args: &WorkerArgs,
    brief: &str,
    parent: &Session,
) -> Result<PreparedWorker> {
    let task: Option<Task> = match &args.task_id {
        Some(key) => Some(
            client
                .get(&task_path(parent, key, "")?)
                .await
                .with_context(|| format!("reading task {key}"))?,
        ),
        None => None,
    };
    if args.skill == "coder" {
        anyhow::ensure!(task.as_ref().is_some_and(|task| task.status == jgt_core::TaskStatus::Working),
            "move the coder's Board card to Working first");
    }
    if let Some(task) = &task {
        anyhow::ensure!(task.blocked_by.is_empty(), "{} is blocked by {}", task.key, task.blocked_by.join(", "));
        anyhow::ensure!(!task.dependency_paused, "{} must reacquire a WIP slot before continuing", task.key);
        if args.skill == "reviewer" {
            anyhow::ensure!(
                task.status == jgt_core::TaskStatus::Review,
                "{} is in {}. Move the card to Review through the Board before starting its reviewer.",
                task.key,
                task.status.label()
            );
            anyhow::ensure!(
                task.review_result.is_none(),
                "{} already has a result for this review round. Follow that result on the Board.",
                task.key
            );
        }
    }
    if args.skill == "coder" {
        let all: SessionsResponse = client
            .get("/v1/sessions")
            .await
            .context("listing the workers")?;
        if let Some(s) = running_coder(&all.sessions, &parent.id, |s| {
            s.pid.is_none_or(|p| procs::is_alive(p, s.pid_start))
        }) {
            bail!(
                "a coder is already running ({} · {}): only one coder codes at a time; wait for it or stop it",
                s.display_name(),
                jgt_core::short_id(&s.external_id)
            );
        }
    }
    let planning = args.skill == team::SPEC_BUILDER;
    let worktree_name = task_worktree(args, task.as_ref());
    let cwd = if planning {
        sandbox_project(parent)?
    } else {
        match &args.cwd {
            Some(dir) => dir.clone(),
            None => std::env::current_dir()?,
        }
    };
    let cwd = cwd
        .canonicalize()
        .with_context(|| format!("{} does not exist", cwd.display()))?;
    let workspace = cwd.clone();
    let cwd = match &worktree_name {
        Some(name) => match &task {
            Some(task) => {
                if task.worktree.as_deref().is_some_and(|bound| bound != name) { bail!("worktree does not match the task"); }
                let config: Config = client.get("/v1/config").await.context("reading Git settings")?;
                worktree::ensure_task(&cwd, name, task, &config.git.branch_name(&task.key, &task.title))?
            }
            None => worktree::ensure(&cwd, name)?,
        },
        None if args.skill == "coder"
            && !args.main_worktree
            && (worktree::repo_root(&cwd).is_some() || !worktree::child_repos(&cwd).is_empty()) =>
        {
            bail!(
                "coders work in a git worktree: pass --worktree <name>. To write the main worktree \
                 directly, warn the user first, then pass --main-worktree."
            )
        }
        None => cwd,
    };

    if let (Some(task), Some(name)) = (&task, &worktree_name) {
        if task.worktree.is_none() {
            let mut req = PatchTaskRequest::new(ActorRequest::Session { session: parent.id.clone() });
            req.worktree = Some(name.clone());
            client.patch::<_, Task>(&format!("/v1/tasks/{}", task.id), &req).await
                .with_context(|| format!("linking the worktree to {}", task.key))?;
        }
    }

    // Begin one immutable commit boundary for this coding cycle. Repeated coders in the same
    // unfinished cycle reuse it; a missing or stale prior boundary stops the worker before code.
    if let Some(t) = task
        .as_ref()
        .filter(|_| args.skill == "coder" && worktree_name.is_some())
    {
        let repos = snapshot::repositories(&workspace, &cwd)?;
        let multi = repos.len() > 1 || repos.first() != Some(&cwd);
        let recovery = if t.status == jgt_core::TaskStatus::Working {
            let history: TaskEventsResponse = client.get(&task_path(parent, &t.id, "/events")?).await?;
            history.events.into_iter().rev().find(|event| event.kind == TaskEventKind::Moved)
                .filter(|event| event.meta["commit_blocker"].is_string() && event.meta["snapshot_round"] == t.snapshot_round())
        } else {
            None
        };
        for repo in repos {
            let number = if let Some(event) = &recovery {
                let name = repo.strip_prefix(&workspace)?.to_string_lossy();
                let tree = event.meta["boundaries"].get(name.as_ref()).and_then(Value::as_str)
                    .context("missing blocked snapshot for this task repository")?;
                snapshot::reopen_blocked_round(&repo, &t.key, t.snapshot_round(), event.id, tree)
            } else {
                snapshot::begin_round(&repo, &t.key, t.snapshot_round())
            }.with_context(|| {
                format!(
                    "starting the commit boundary for {} in {}",
                    t.key,
                    repo.display()
                )
            })?;
            if multi {
                println!(
                    "Repository: {}",
                    repo.file_name().unwrap_or_default().to_string_lossy()
                );
            }
            println!(
                "Commit round {number} is ready for {} task cycle {}.",
                t.key,
                t.round().0
            );
        }
    }
    let project = runs::project_dir(parent)?;
    let run = match args
        .run
        .as_ref()
        .or(task.as_ref().and_then(|t| t.run_id.as_ref()))
    {
        Some(id) => {
            let run = runs::open(&project, id)?;
            if !run.finished {
                run
            } else if args.run.is_none() && args.resume.is_none() && let Some(task) = &task {
                runs::create_for_task(&project, task, &parent.id)?
            } else {
                bail!(
                    "run {} is finished; open a new one with `jg-team-dev run start`",
                    run.id
                );
            }
        }
        None if planning => {
            if let Some(open) = runs::list(&project).into_iter().find(|run|
                run.planning && !run.finished && run.coordinator.as_deref() == Some(parent.id.as_str()))
            {
                bail!("finish the current planning run {} or resume its Spec-builder with --run {}", open.id, open.id);
            }
            runs::create_planning(&project, &args.task, brief, &parent.id)?
        }
        None if let Some(task) = &task => runs::create_for_task(&project, task, &parent.id)?,
        None => match runs::current(&project, &parent.id) {
            Some(run) => run,
            None => runs::create(
                &project,
                &args.task,
                &format!("(Opened by the first worker; no `jg-team-dev run start`.)\n\n{brief}"),
                &parent.id,
            )?,
        },
    };
    anyhow::ensure!(run.planning == planning, "planning and execution use separate runs");
    if planning {
        anyhow::ensure!(run.workers.is_empty() || args.resume.is_some(),
            "resume this planning run's Spec-builder instead of starting another");
    }
    if let Some(task) = &task
        && task.run_id.as_deref() != Some(run.id.as_str())
        && (task.run_id.is_none() || args.run.is_none())
    {
        let mut req = PatchTaskRequest::new(ActorRequest::Session { session: parent.id.clone() });
        req.run_id = Some(run.id.clone());
        client.patch::<_, Task>(&task_path(parent, &task.id, "")?, &req).await
            .with_context(|| format!("linking run to {}", task.key))?;
    }
    if planning {
        anyhow::ensure!(run.coordinator.as_deref() == Some(parent.id.as_str()),
            "use a planning run owned by this Coordinator");
    }
    let id = if let Some(worker_id) = &args.resume {
        let worker: Session = client.get(&format!("/v1/sessions/{worker_id}")).await?;
        anyhow::ensure!(worker.role.as_deref() == Some(args.skill.as_str()) && worker.parent_id.as_deref() == Some(&parent.id) && worker.harness == Harness::Codex && !worker.status.is_connected(), "the selected worker is not a finished Codex worker of this role and Coordinator");
        worker.external_id
    } else { new_uuid()? };
    Ok(PreparedWorker {
        task,
        worktree_name,
        cwd,
        run,
        id,
    })
}

/// Records the start in the run and on the task, for both the host and the sandboxed path.
async fn announce_worker_started(
    client: &HubClient,
    parent: &Session,
    prepared: &PreparedWorker,
    skill: &str,
    task_title: &str,
    generation: &str,
) -> Result<()> {
    runs::worker_started(
        &prepared.run.dir,
        &prepared.id,
        skill,
        task_title,
        &prepared.cwd,
        generation,
    )?;
    if let Some(t) = &prepared.task {
        let meta =
            serde_json::json!({ "worker": prepared.id, "skill": skill, "run": prepared.run.id, "generation": generation });
        if let Err(e) = log_worker(
            client,
            &parent.id,
            &t.id,
            TaskEventKind::WorkerStarted,
            format!("{skill} started"),
            meta,
        )
        .await
        {
            eprintln!("jg-team-dev: logging the worker on {}: {e:#}", t.key);
        }
    }
    Ok(())
}

/// The settings line after "Started ...", the same on both paths.
fn print_worker_settings(skill: &str, cwd: &Path, model: Option<&str>, effort: Option<&str>) {
    match worker_settings(&Config::load(), skill, cwd, model, effort) {
        Ok((settings, notes)) => {
            println!("It runs on {}.", settings.describe(skill));
            for note in notes {
                println!("Note: {note}");
            }
        }
        Err(e) => println!("Warning: {e:#}. It will fail; fix the config and start it again."),
    }
}

/// The Coordinator's project: the one its launch token tagged it with, else its own folder.
fn sandbox_project(parent: &Session) -> Result<PathBuf> {
    let project = parent
        .sandbox_project
        .as_deref()
        .map(PathBuf::from)
        .or_else(|| {
            parent
                .cwd
                .as_deref()
                .map(|cwd| PathBuf::from(team::project_folder(cwd)))
        })
        .context("the Coordinator has no folder")?;
    project
        .canonicalize()
        .with_context(|| format!("{} does not exist", project.display()))
}

/// A path below the project, or `.` for the project itself.
fn project_relative(project: &Path, path: &Path) -> String {
    let relative = path.strip_prefix(project).unwrap_or(path);
    if relative.as_os_str().is_empty() {
        ".".to_string()
    } else {
        relative.to_string_lossy().into_owned()
    }
}

/// Prepare the project files, then let the authenticated hub launch the worker on the host.
async fn request_worker_start(
    client: &HubClient,
    args: &WorkerArgs,
    brief: &str,
    parent: &Session,
    token: &str,
) -> Result<()> {
    submit_start(client, args, brief, parent, token, false).await
}

async fn submit_start(
    client: &HubClient, args: &WorkerArgs, brief: &str, parent: &Session, token: &str, direct: bool,
) -> Result<()> {
    let prepared = prepare_worker_start(client, args, brief, parent).await?;
    let project = sandbox_project(parent)?;
    let brief_file = if direct {
        String::new()
    } else {
        let id = if args.resume.is_some() { new_uuid()? } else { prepared.id.clone() };
        let file = prepared.run.dir.join("briefs").join(format!("{id}.md"));
        let path = file.strip_prefix(&project)?;
        jgt_core::confined::write(&project, path, brief.as_bytes(), jgt_core::confined::WriteMode::CreateNew)?;
        project_relative(&project, &file)
    };
    let request = WorkerStartRequest {
        token: token.to_string(),
        parent: parent.id.clone(),
        session_id: prepared.id.clone(),
        resume_worker: args.resume.clone(),
        skill: args.skill.clone(),
        task: args.task.clone(),
        brief_file,
        cwd: project_relative(&project, &prepared.cwd),
        run_dir: project_relative(&project, &prepared.run.dir),
        worktree: prepared.worktree_name.clone(),
        task_id: prepared.task.as_ref().map(|t| t.id.clone()),
        review_round: prepared.task.as_ref().filter(|_| args.skill == "reviewer").map(|t| t.review_rounds + 1),
        model: args.model.clone(),
        effort: args.effort.clone(),
    };
    let answer: WorkerStartResponse = if direct {
        client.post("/v1/workers/host-start", &jgt_core::api::HostWorkerStart { request, brief: brief.into() }).await
    } else {
        client.post("/v1/workers/start", &request).await
    }.context("could not ask the host to start the worker")?;
    anyhow::ensure!(!answer.generation.is_empty(), "host did not return a worker dispatch identity");
    print!("{}", answer.started);
    if !answer.started.is_empty() && !answer.started.ends_with('\n') {
        println!();
    }
    println!("Dispatch {} for worker {}", answer.generation, prepared.id);
    announce_worker_started(client, parent, &prepared, &args.skill, &args.task, &answer.generation).await?;
    print_worker_settings(
        &args.skill,
        &prepared.cwd,
        args.model.as_deref(),
        args.effort.as_deref(),
    );
    Ok(())
}

pub async fn dispatch(worker: String, generation: Option<String>) -> Result<()> {
    let mut path = format!("/v1/workers/dispatch?worker={}", encode_query(&worker));
    if let Some(id) = generation {
        path.push_str(&format!("&generation={}", encode_query(&id)));
    }
    let evidence: jgt_core::api::DispatchDiagnostic = HubClient::default().get(&path).await?;
    println!("{}", serde_json::to_string_pretty(&evidence)?);
    Ok(())
}

/// Lines a relayed result may take (E6); the full text stays in the run and the worker's chat.
const DIGEST_LINES: usize = 10;

/// Longest one-line summary in a digest.
const SUMMARY_MAX: usize = 200;

/// The last ```json block of a worker's reply: its result object.
pub(crate) fn final_json(result: &str) -> Option<Value> {
    let start = result.rfind("```json")?;
    let body = &result[start + "```json".len()..];
    let end = body.find("```").unwrap_or(body.len());
    serde_json::from_str(body[..end].trim()).ok()
}

fn coder_completed(result: &str, independent: bool) -> bool {
    let value = final_json(result);
    let tests = value.as_ref().and_then(|v| v.pointer("/tests/status")).and_then(Value::as_str);
    value.as_ref().and_then(|v| v.get("status")).and_then(Value::as_str) == Some("completed")
        && if independent {
            value.as_ref().is_some_and(|v| v.get("tests").is_none())
                || matches!(tests, Some("not_run" | "pass"))
        } else {
            tests == Some("pass")
        }
}

fn clip(text: &str, max: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= max {
        return line;
    }
    format!("{}…", line.chars().take(max - 1).collect::<String>())
}

/// Counts of a result's findings: (critical, high, other). `blocking` counts as high.
fn finding_counts(findings: &[Value]) -> (usize, usize, usize) {
    let mut counts = (0, 0, 0);
    for f in findings {
        let severity = f
            .get("severity")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        if f.get("critical").and_then(Value::as_bool) == Some(true) || severity == "critical" {
            counts.0 += 1;
        } else if matches!(severity.as_str(), "high" | "blocking") {
            counts.1 += 1;
        } else {
            counts.2 += 1;
        }
    }
    counts
}

/// What the Coordinator gets for a finished worker (E6): at most `DIGEST_LINES` lines with the
/// status or decision, a one-line summary, counts, and the path to the full result.
fn digest(head: &str, result: &str, notes: &[String], file: Option<&Path>) -> String {
    let mut lines = vec![head.to_string()];
    match final_json(result) {
        Some(v) => {
            let field = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
            let len = |k: &str| v.get(k).and_then(Value::as_array).map(Vec::len);
            let state = [field("status"), field("decision")]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · ");
            if !state.is_empty() {
                let blocker = if state == "blocked" && v["commitBlocker"] == true {
                    " · source changes required before commit"
                } else {
                    ""
                };
                lines.push(format!("Status: {state}{blocker}"));
            }
            let summary = field("summary").or_else(|| {
                v.get("notes")
                    .and_then(Value::as_array)
                    .and_then(|n| n.first())
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
            if let Some(summary) = summary.filter(|s| !s.trim().is_empty()) {
                lines.push(format!("Summary: {}", clip(&summary, SUMMARY_MAX)));
            }
            let mut counts = vec![];
            if let Some(n) = len("filesChanged") {
                counts.push(format!("{n} files changed"));
            }
            if let Some(status) = v
                .get("tests")
                .and_then(|t| t.get("status"))
                .and_then(Value::as_str)
            {
                counts.push(format!("tests: {status}"));
            }
            if let Some(findings) = v.get("findings").and_then(Value::as_array) {
                let (critical, high, other) = finding_counts(findings);
                counts.push(format!(
                    "findings: {critical} critical, {high} high, {other} other"
                ));
            }
            if let Some(n) = len("commands") {
                counts.push(format!(
                    "{n} checks run, {} failed",
                    len("failures").unwrap_or(0)
                ));
            }
            if !counts.is_empty() {
                lines.push(counts.join(" · "));
            }
        }
        None => {
            let body: Vec<&str> = result.lines().filter(|l| !l.trim().is_empty()).collect();
            // Room left beside the head, the "…", the notes and the path.
            let room = DIGEST_LINES - 3 - notes.len().min(2);
            lines.extend(body.iter().take(room).map(|l| clip(l, SUMMARY_MAX)));
            if body.len() > room {
                lines.push("…".into());
            }
        }
    }
    lines.extend(
        notes
            .iter()
            .take(2)
            .map(|n| format!("Note: {}", clip(n, SUMMARY_MAX))),
    );
    lines.truncate(DIGEST_LINES - 1);
    match file {
        Some(path) => lines.push(format!("Full result: {}", path.display())),
        None => lines.push("Full result: in the worker's chat.".into()),
    }
    lines.join("\n")
}

fn tail(text: &str, lines: usize) -> String {
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

// ── usage limit (E7) ────────────────────────────────────────────────────────

/// What a worker stopped by the harness's usage limit says (PRD E7, Q4): the text Claude Code
/// ends a session with, "You've hit your session limit · resets 5pm (America/Sao_Paulo)".
const USAGE_LIMIT_TEXT: &str = "hit your session limit";

/// A worker that stopped at the usage limit: when the limit resets.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct UsageLimit {
    /// The reset as the user reads it, in the zone the harness named: `17:00`.
    pub resets: String,
    /// The reset in ms since the epoch, when the time could be read.
    pub until: Option<i64>,
}

/// The UTC offset of the IANA zone `zone` now (`date +%z` with `TZ` set), or of the local zone.
fn zone_offset(zone: Option<&str>) -> Option<chrono::FixedOffset> {
    let Some(zone) = zone.filter(|z| {
        z.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/_+-".contains(c))
    }) else {
        return Some(*chrono::Local::now().offset());
    };
    let out = Command::new("date")
        .arg("+%z")
        .env("TZ", zone)
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let text = text.trim();
    let sign = if text.starts_with('-') { -1 } else { 1 };
    let digits: String = text.chars().filter(char::is_ascii_digit).collect();
    let (h, m): (i32, i32) = (
        digits.get(..2)?.parse().ok()?,
        digits.get(2..4)?.parse().ok()?,
    );
    chrono::FixedOffset::east_opt(sign * (h * 3600 + m * 60))
}

/// `5pm`, `5:30pm`, `17:00` → (hour, minute).
fn parse_clock(text: &str) -> Option<(u32, u32)> {
    let t = text.trim().to_ascii_lowercase();
    let (body, pm) = match (t.strip_suffix("pm"), t.strip_suffix("am")) {
        (Some(b), _) => (b.trim(), Some(true)),
        (_, Some(b)) => (b.trim(), Some(false)),
        _ => (t.as_str(), None),
    };
    let (h, m) = match body.split_once(':') {
        Some((h, m)) => (h.parse::<u32>().ok()?, m.parse::<u32>().ok()?),
        None => (body.parse::<u32>().ok()?, 0),
    };
    let h = match pm {
        Some(true) if h < 12 => h + 12,
        Some(false) if h == 12 => 0,
        _ => h,
    };
    (h < 24 && m < 60).then_some((h, m))
}

/// Reads a usage-limit death from a failed worker's result. Both must hold (Q4): the run is an
/// error and its text names the limit.
fn usage_limit(
    result: &str,
    is_error: bool,
    now: chrono::DateTime<chrono::Utc>,
    offset_of: impl Fn(Option<&str>) -> Option<chrono::FixedOffset>,
) -> Option<UsageLimit> {
    if !is_error || !result.to_ascii_lowercase().contains(USAGE_LIMIT_TEXT) {
        return None;
    }
    let lower = result.to_ascii_lowercase();
    let after = &result[lower.find("resets")? + "resets".len()..];
    let line = after.lines().next().unwrap_or("").trim();
    let (clock, zone) = match line.split_once('(') {
        Some((clock, rest)) => (clock.trim(), rest.split(')').next().map(str::trim)),
        None => (line, None),
    };
    let Some((h, m)) = parse_clock(clock) else {
        return Some(UsageLimit {
            resets: clock.to_string(),
            until: None,
        });
    };
    let resets = format!("{h:02}:{m:02}");
    let until = offset_of(zone).and_then(|offset| {
        let local = now.with_timezone(&offset);
        let mut at = local
            .date_naive()
            .and_hms_opt(h, m, 0)?
            .and_local_timezone(offset)
            .single()?;
        if at <= local {
            at += chrono::Duration::days(1);
        }
        Some(at.timestamp_millis())
    });
    Some(UsageLimit { resets, until })
}

/// The brief for the fresh worker that resumes after the limit (E7 step 3): the original brief,
/// what the stopped worker left in the worktree, and the resume line. `read_git` is false for a
/// worker the hub started for a sandbox: its git state is read inside the next sandbox, not by
/// running git on the host over a project the sandbox can write.
fn resume_brief(brief: &str, cwd: &Path, read_git: bool) -> String {
    if !read_git {
        return format!(
            "Resume: the previous worker stopped mid-task at the usage limit. Keep what is there; finish the rest; \
             do not restart.\n\n## What is in the worktree now\n\nThe previous worker ran inside the team sandbox; \
             check `git status --short` and `git diff --stat` there before continuing.\n\n\
             ## The original brief\n\n{}\n",
            brief.trim()
        );
    }
    let git = |args: &[&str]| {
        Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim_end().to_string())
            .unwrap_or_else(|| "(not a git worktree)".into())
    };
    format!(
        "Resume: the previous worker stopped mid-task at the usage limit. Keep what is there; finish the rest; \
         do not restart.\n\n## What is in the worktree now\n\n`git status --short`:\n\n```\n{}\n```\n\n\
         `git diff --stat`:\n\n```\n{}\n```\n\n## The original brief\n\n{}\n",
        git(&["status", "--short"]),
        git(&["diff", "--stat"]),
        brief.trim()
    )
}

/// Registers a worker whose harness has no session-start hook, so its chat exists and our MCP
/// server finds it through `JGT_SESSION` (its `external_id`).
async fn register(
    client: &HubClient,
    args: &WorkerRunArgs,
    settings: &SessionSettings,
    title: &str,
    pid: Option<u32>,
    token: Option<String>,
) -> Result<Option<Session>> {
    let req = jgt_core::api::RegisterRequest {
        harness: settings.harness.session_harness(),
        external_id: args.session_id.clone(),
        cwd: Some(args.cwd.to_string_lossy().into_owned()),
        title: Some(title.to_string()),
        pid: pid.map(i64::from),
        transcript_path: None,
        source: Some("startup".into()),
        role: Some(args.skill.clone()),
        parent: Some(args.parent.clone()),
        token,
    };
    match client
        .post::<_, Session>("/v1/sessions/register", &req)
        .await
    {
        Ok(s) => Ok(Some(s)),
        Err(e) => {
            eprintln!("jg-team-dev: registering the worker: {e}");
            let refused = matches!(e, jgt_core::ClientError::Status { status, .. } if status.is_client_error());
            observe(if refused { RunnerObservation::RegistrationRefused } else { RunnerObservation::RegistrationUnconfirmed })?;
            Ok(None)
        }
    }
}

/// Records the worker's model and effort on its session once it registered (Claude Code
/// registers itself from its hook a moment after it starts).
async fn record_settings(
    client: HubClient,
    harness: Harness,
    external_id: String,
    settings: SessionSettings,
) {
    let path = format!(
        "/v1/resolve?harness={}&external_id={}",
        harness.session_harness().as_str(),
        encode_query(&external_id)
    );
    for _ in 0..60 {
        if let Ok(s) = client.get::<Session>(&path).await {
            let req = jgt_core::api::PatchSessionRequest {
                model: Some(settings.model.clone()),
                effort: Some(settings.effort.clone()),
                ..Default::default()
            };
            let _: Result<Session, _> = client
                .patch(&format!("/v1/sessions/{}?source=agent", s.id), &req)
                .await;
            return;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
}

/// Where `worker-run` reports a worker that could not start: the Coordinator and the task.
trait StartReport {
    async fn relay(&self, text: &str) -> Result<()>;
    async fn log(&self, task: &str, body: String, meta: Value) -> Result<()>;
}

struct HubReport<'a> {
    client: &'a HubClient,
    parent: &'a str,
    worker: &'a str,
    token: Option<&'a str>,
}

async fn relay_report(client: &HubClient, parent: &str, worker: &str, token: Option<&str>, text: &str) -> Result<()> {
    let Some(token) = token else { return team::relay(client, parent, Some(worker), text).await.map_err(anyhow::Error::msg); };
    let first: Session = client.get(&format!("/v1/sessions/{parent}")).await?;
    let target = if first.is_retired() {
        match first.cwd.as_deref() {
            Some(cwd) => team::current_coordinator(client, cwd).await.map_err(anyhow::Error::msg)?.unwrap_or(first),
            None => first,
        }
    } else { first };
    let authenticated = client.clone().with_token(Some(token.to_string()));
    let _: jgt_core::Message = authenticated.post(&format!("/v1/sessions/{}/relay", target.id), &jgt_core::api::RelayRequest { from_session: Some(worker.into()), text: text.into() }).await?;
    team::wake(client, &target).await.map_err(anyhow::Error::msg)
}

impl StartReport for HubReport<'_> {
    async fn relay(&self, text: &str) -> Result<()> {
        relay_report(self.client, self.parent, self.worker, self.token, text).await
    }

    async fn log(&self, task: &str, body: String, meta: Value) -> Result<()> {
        log_worker(
            self.client,
            self.parent,
            task,
            TaskEventKind::WorkerFinished,
            body,
            meta,
        )
        .await
    }
}

/// Tells the Coordinator, and the task's log when there is one, that the worker could not start,
/// so it never waits for a result that will not come.
async fn could_not_start(
    report: &impl StartReport,
    args: &WorkerRunArgs,
    title: &str,
    err: &anyhow::Error,
) {
    if let Some(task) = &args.task_id {
        let meta = serde_json::json!({ "worker": args.session_id, "skill": args.skill, "generation": std::env::var(DISPATCH_ENV).ok(), "ok": false, "error": format!("{err:#}") });
        if let Err(e) = report
            .log(
                task,
                format!("{} could not start: {err:#}", args.skill),
                meta,
            )
            .await
        {
            eprintln!("jg-team-dev: logging the failed start on {task}: {e:#}");
        }
    }
    let text = format!("[jg-team-dev] Worker **{title}** could not start: {err:#}");
    if let Err(e) = report.relay(&text).await {
        eprintln!("jg-team-dev: telling the Coordinator the worker could not start: {e:#}");
    }
    let _ = std::fs::remove_file(&args.brief_file);
}

/// A worker that started: what it runs with and its process.
struct Started {
    settings: SessionSettings,
    notes: Vec<String>,
    adapter: &'static dyn harness::HarnessAdapter,
    brief: String,
    child: tokio::process::Child,
    /// The sandbox origin token when the worker runs inside bwrap; sent when the host registers
    /// it on a harness's behalf.
    token: Option<String>,
}

fn apply_continuation(
    plan: jgt_core::launch::LaunchPlan,
    skill: &str,
    harness: Harness,
    thread: Option<&str>,
) -> Result<jgt_core::launch::LaunchPlan> {
    let Some(thread) = thread else { return Ok(plan); };
    anyhow::ensure!(team::supports_worker_resume(skill) && harness == Harness::Codex,
        "only Codex coder, git-coder or spec-builder continuations are supported");
    jgt_core::harness::codex::resume_worker_plan(plan, thread).map_err(anyhow::Error::msg)
}

/// Resolves the worker's settings, writes what its harness loads, and starts it.
fn observe(event: RunnerObservation) -> Result<()> {
    use std::{io::Write, os::fd::AsFd};
    if std::env::var_os(DISPATCH_ENV).is_none() {
        return Ok(());
    }
    let mut pipe = std::fs::File::from(io::stdin().as_fd().try_clone_to_owned()?);
    writeln!(pipe, "{}", serde_json::to_string(&event)?)?;
    let mut ack = [0];
    pipe.read_exact(&mut ack)?;
    anyhow::ensure!(ack == [1], "host supervision lost");
    Ok(())
}

fn enter_runner() -> Result<()> {
    anyhow::ensure!(std::env::var_os(DISPATCH_ENV).is_some(), "worker requires the host supervisor");
    if unsafe { libc::fcntl(0, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error().into());
    }
    observe(RunnerObservation::Entry)?;
    if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } < 0 {
        let error = io::Error::last_os_error();
        observe(RunnerObservation::StartFailed)?;
        return Err(error.into());
    }
    Ok(())
}

fn finish_runner() -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        let pid = unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) };
        if pid < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD) {
            return observe(RunnerObservation::Finished);
        }
        if pid < 0 || Instant::now() >= deadline {
            observe(RunnerObservation::Descendants)?;
            bail!("worker descendant ownership unresolved");
        }
        if pid == 0 {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

pub fn worker_terminal(socket: &Path) -> Result<()> {
    use std::os::unix::net::UnixStream;
    anyhow::ensure!(io::stdin().is_terminal(), "terminal required");
    let mut stream = UnixStream::connect(socket)?;
    io::copy(&mut stream, &mut io::sink())?;
    Ok(())
}

fn attach_terminal(cmd: &mut Command, config: &Config, ticket: &Path) -> Result<std::os::unix::net::UnixStream> {
    use std::os::unix::net::UnixListener;
    let cwd = std::env::current_dir()?;
    let args = jgt_core::launch::terminal_command(config, cwd.to_str().context("invalid worker folder")?)
        .map_err(anyhow::Error::msg)?;
    let socket = ticket.with_extension("sock");
    let listener = UnixListener::bind(&socket)?;
    let connection = (|| -> Result<_> {
        listener.set_nonblocking(true)?;
        let mut terminal = Command::new(&args[0]);
        terminal.args(&args[1..]).arg(std::env::current_exe()?).arg("worker-terminal").arg(&socket)
            .env_remove(DISPATCH_ENV).env_remove("JGT_WORKER_REPORT").env_remove(jgt_core::sandbox_token::WORKER_ENV)
            .stdin(Stdio::null());
        let mut child = terminal.spawn()?;
        std::thread::spawn(move || { let _ = child.wait(); });
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match listener.accept() {
                Ok((stream, _)) => return Ok(stream),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                    std::thread::sleep(Duration::from_millis(25)),
                Err(e) => return Err(e.into()),
            }
        }
    })();
    let _ = std::fs::remove_file(socket);
    let stream = connection?;
    let peer = stream.try_clone()?;
    peer.set_nonblocking(true)?;
    let pid = tokio::net::UnixStream::from_std(peer)?.peer_cred()?.pid().context("unknown terminal")?;
    anyhow::ensure!(std::fs::read_link(format!("/proc/{pid}/exe"))? == std::env::current_exe()?, "unknown terminal program");
    let tty_path = std::fs::read_link(format!("/proc/{pid}/fd/0"))?;
    let line = tty_path.to_str().context("invalid terminal")?;
    let number = line.trim().strip_prefix("/dev/pts/").context("invalid terminal")?.parse::<u32>()?;
    let tty = std::fs::OpenOptions::new().read(true).write(true).open(format!("/dev/pts/{number}"))?;
    anyhow::ensure!(tty.is_terminal(), "invalid terminal");
    cmd.stdin(tty.try_clone()?).stdout(tty.try_clone()?).stderr(tty);
    Ok(stream)
}

fn reconnect_child(ticket: &Path) -> Result<(std::process::Child, Option<std::os::unix::net::UnixStream>)> {
    use jgt_core::{api::{ReconnectRequest, ReconnectTicket}, sandbox_token};
    let generation = std::env::var(DISPATCH_ENV)?;
    anyhow::ensure!(generation.bytes().all(|b| b.is_ascii_alphanumeric()), "invalid dispatch");
    anyhow::ensure!(ticket == paths::data_dir().join("briefs").join(format!("{generation}.json")), "invalid ticket");
    let bytes = std::fs::read(ticket)?;
    std::fs::remove_file(ticket)?;
    let (ticket_data, req): (ReconnectTicket, ReconnectRequest) = serde_json::from_slice(&bytes)?;
    let worker = ticket_data.session;
    let config = Config::load();
    observe(RunnerObservation::Binding)?;
    let cwd = std::env::current_dir()?;
    anyhow::ensure!(worker.cwd.as_deref() == cwd.to_str(), "worker folder changed");
    let mut plan = jgt_core::launch::worker_reconnect_plan(&worker, req.mode, ticket_data.prompt.as_deref(), &config)
        .map_err(anyhow::Error::msg)?;
    observe(RunnerObservation::Wrapping)?;
    let mut cmd = if let Some(project) = forced_project() {
        anyhow::ensure!(cwd.starts_with(&project), "worker project changed");
        let grant = std::env::var(sandbox_token::WORKER_ENV)?;
        let credential = sandbox_token::worker_credential(&paths::data_dir(), &grant, worker.harness)
            .map_err(anyhow::Error::msg)?;
        plan.env.push((sandbox_token::ENV.into(), credential));
        plan.env.push((team::SESSION_ENV.into(), worker.external_id));
        let wrapped = sandbox::wrap_plan_tagged(&plan, &config, &project).map_err(anyhow::Error::msg)?;
        let mut cmd = Command::new(wrapped.program);
        cmd.args(wrapped.args);
        cmd
    } else {
        anyhow::ensure!(worker.sandbox_project.is_none() && !sandbox::try_is_independent(&cwd)?, "worker project changed");
        let mut cmd = Command::new(plan.program);
        cmd.args(plan.args).envs(plan.env);
        for key in plan.env_remove { cmd.env_remove(key); }
        if let Some(extra) = plan.path_prepend {
            let path = std::env::var_os("PATH").unwrap_or_default();
            cmd.env("PATH", std::env::join_paths(std::iter::once(extra).chain(std::env::split_paths(&path)))?);
        }
        cmd
    };
    cmd.stdin(Stdio::null()).env_remove(DISPATCH_ENV).env_remove("JGT_WORKER_REPORT").env_remove(sandbox_token::WORKER_ENV);
    let terminal = if req.mode == jgt_core::ReconnectMode::Terminal {
        Some(attach_terminal(&mut cmd, &config, ticket)?)
    } else { None };
    observe(RunnerObservation::Starting)?;
    Ok((cmd.spawn()?, terminal))
}

pub fn reconnect(ticket: &Path) -> Result<()> {
    use std::os::unix::process::ExitStatusExt;
    enter_runner()?;
    let (mut child, terminal) = match reconnect_child(ticket) {
        Ok(child) => child,
        Err(error) => {
            observe(RunnerObservation::StartFailed)?;
            return Err(error);
        }
    };
    if let Err(error) = observe(RunnerObservation::Spawned(child.id())) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    match child.wait() {
        Ok(status) => observe(RunnerObservation::Waited(status.into_raw()))?,
        Err(error) => {
            observe(RunnerObservation::WaitFailed)?;
            return Err(error.into());
        }
    }
    drop(terminal);
    finish_runner()
}

fn start_worker(config: &Config, args: &WorkerRunArgs, title: &str, report_token: &mut Option<String>) -> Result<Started> {
    let (settings, notes) = worker_settings(
        config,
        &args.skill,
        &args.cwd,
        args.model.as_deref(),
        args.effort.as_deref(),
    )?;
    if args.skill == team::SPEC_BUILDER {
        anyhow::ensure!(settings.harness == Harness::Codex, "the Spec-builder needs Codex to resume its planning conversation");
    }
    let adapter = harness::adapter(settings.harness).context("no adapter for this harness")?;
    let files = prepare_worker_files(settings.harness)?;
    let program = adapter.find(config).map_err(anyhow::Error::msg)?;
    let brief = std::fs::read_to_string(&args.brief_file)
        .with_context(|| format!("reading the brief {}", args.brief_file.display()))?;
    let exe = std::env::current_exe()?;
    let mut env = vec![
        (ROLE_ENV.to_string(), args.skill.clone()),
        (PARENT_ENV.to_string(), args.parent.clone()),
    ];
    env.extend(
        args.task_id
            .iter()
            .map(|t| (TASK_ENV.to_string(), t.clone())),
    );
    let mut plan = adapter
        .worker(&WorkerLaunch {
            program,
            exe,
            files: &files,
            skill: &args.skill,
            title,
            brief: &brief,
            brief_file: args.project_brief.as_deref().unwrap_or(&args.brief_file),
            settings: &settings,
            cwd: &args.cwd,
            session_id: &args.session_id,
            env,
        })
        .map_err(anyhow::Error::msg)?;
    plan.env_remove.push("JGT_WORKER_REPORT".into());
    plan = apply_continuation(plan, &args.skill, settings.harness, args.resume_thread.as_deref())?;
    observe(RunnerObservation::Binding)?;
    let forced = forced_project();
    if std::env::var_os(DISPATCH_ENV).is_some() {
        anyhow::ensure!(std::env::current_dir()? == args.cwd && args.cwd.canonicalize()? == args.cwd,
            "worker folder changed before launch");
        let root = args.run_dir.ancestors().nth(3).context("missing run project")?;
        anyhow::ensure!(forced.is_some() == args.project_brief.is_some()
            && forced.as_deref().is_none_or(|project| project == root)
            && args.cwd.starts_with(root) && args.run_dir.canonicalize()? == args.run_dir
            && args.run_dir.parent() == Some(root.join(".team/runs").as_path()), "worker project binding changed");
    }
    if (forced.is_some() || sandbox::is_independent(&args.cwd)) && !plan.env.iter().any(|(k,_)| k == team::SESSION_ENV) {
        plan.env.push((team::SESSION_ENV.into(), args.session_id.clone()));
    }
    if let Ok(token) = std::env::var(jgt_core::sandbox_token::WORKER_ENV) {
        anyhow::ensure!(forced.is_some(), "worker launch requires a sandbox project");
        let credential = jgt_core::sandbox_token::worker_credential(&paths::data_dir(), &token, settings.harness)
            .map_err(anyhow::Error::msg)?;
        *report_token = Some(credential.clone());
        plan.env.push((jgt_core::sandbox_token::ENV.into(), credential));
    }
    observe(RunnerObservation::Wrapping)?;
    let sandboxed = match forced {
        // A worker asked for from inside a sandbox stays wrapped in the token's project, whatever
        // the host registry says now (the hub sets this when it starts the host CLI).
        Some(project) => {
            Some(sandbox::wrap_plan_tagged(&plan, config, &project).map_err(anyhow::Error::msg)?)
        }
        None => {
            anyhow::ensure!(!sandbox::try_is_independent(&args.cwd)?, "host worker project changed");
            None
        }
    };
    let mut cmd = match &sandboxed {
        Some(wrapped) => {
            let mut cmd = tokio::process::Command::new(&wrapped.program);
            cmd.args(&wrapped.args);
            cmd
        }
        None => {
            let mut cmd = tokio::process::Command::new(&plan.program);
            for key in &plan.env_remove {
                cmd.env_remove(key);
            }
            cmd.args(&plan.args)
                .envs(plan.env.iter().map(|(k, v)| (k, v)));
            if let Some(extra) = &plan.path_prepend {
                let path = std::env::var_os("PATH").unwrap_or_default();
                let joined = std::env::join_paths(
                    std::iter::once(extra.clone()).chain(std::env::split_paths(&path)),
                )?;
                cmd.env("PATH", joined);
            }
            cmd
        }
    };
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(dir) = &plan.cwd {
        cmd.current_dir(dir);
    }
    cmd.env_remove(DISPATCH_ENV).env_remove("JGT_WORKER_REPORT").env_remove(jgt_core::sandbox_token::WORKER_ENV);
    observe(RunnerObservation::Starting)?;
    let child = cmd
        .spawn()
        .with_context(|| format!("running {}", plan.program.display()))?;
    observe(RunnerObservation::Spawned(child.id().context("missing child identity")?))?;
    Ok(Started {
        settings,
        notes,
        adapter,
        brief,
        child,
        token: sandboxed.map(|wrapped| wrapped.token),
    })
}

/// The sandboxed project the hub started this `worker-run` for, if any.
fn forced_project() -> Option<PathBuf> {
    std::env::var_os(sandbox::FORCED_PROJECT_ENV)
        .map(PathBuf::from)
        .filter(|project| !project.as_os_str().is_empty())
}

fn worker_resume_record(
    args: &WorkerRunArgs,
    settings: &SessionSettings,
    task: Option<&Task>,
    thread: String,
    resumable: bool,
) -> Result<jgt_core::coder_resume::CoderResume> {
    let worktree = args.cwd.canonicalize()?;
    let project = match task {
        Some(task) => Path::new(&task.workspace).canonicalize()?,
        None => worktree.clone(),
    };
    Ok(jgt_core::coder_resume::CoderResume {
        worker: args.session_id.clone(),
        role: args.skill.clone(),
        coordinator: args.parent.clone(),
        task: task.map(|task| task.id.clone()),
        project,
        worktree,
        run: args.run_dir.canonicalize()?,
        round: task.map_or(0, Task::snapshot_round),
        thread,
        model: settings.model.clone(),
        effort: settings.effort.clone(),
        resumable,
    })
}

async fn spec_builder_stdout(
    stdout: impl AsyncRead + Unpin,
    data_dir: &Path,
    mut record: jgt_core::coder_resume::CoderResume,
) -> io::Result<Vec<u8>> {
    let mut reader = BufReader::new(stdout);
    let mut output = Vec::new();
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line).await? > 0 {
        output.extend_from_slice(&line);
        if let Some(thread) = jgt_core::harness::codex::started_worker_thread(&line) {
            record.thread = thread;
            match jgt_core::coder_resume::save(data_dir, &record) {
                Ok(()) => break,
                Err(error) => eprintln!("jg-team-dev: could not checkpoint Spec-builder continuation: {error:#}"),
            }
        }
        line.clear();
    }
    reader.read_to_end(&mut output).await?;
    Ok(output)
}

async fn wait_for_worker(
    mut child: tokio::process::Child,
    checkpoint: Option<jgt_core::coder_resume::CoderResume>,
) -> io::Result<Output> {
    let Some(record) = checkpoint else { return child.wait_with_output().await };
    let stdout = child.stdout.take().expect("worker stdout is piped");
    let mut stderr = child.stderr.take().expect("worker stderr is piped");
    let data_dir = paths::data_dir();
    let mut errors = Vec::new();
    let (status, stdout, _) = tokio::try_join!(
        child.wait(), spec_builder_stdout(stdout, &data_dir, record), stderr.read_to_end(&mut errors),
    )?;
    Ok(Output { status, stdout, stderr: errors })
}

/// `jg-team-dev worker-run` (detached): runs the worker and relays its result.
pub async fn run(args: WorkerRunArgs) -> Result<()> {
    use std::os::unix::process::ExitStatusExt;
    enter_runner()?;
    let config = Config::load();
    let client = HubClient::default();
    let mut report_token = std::env::var("JGT_WORKER_REPORT").ok().or_else(|| std::env::var(jgt_core::sandbox_token::WORKER_ENV).ok());
    let title = team::worker_title(&args.skill, &args.task);
    let started = Instant::now();
    let _continuation_lock = if args.resume_thread.is_some() {
        Some(jgt_core::coder_resume::lock(&paths::data_dir(), &args.session_id)
            .context("this worker is already being resumed")?)
    } else { None };
    // Never hang: any failure to start reaches the Coordinator at once.
    let Started {
        settings,
        notes,
        adapter,
        brief,
        child,
        token,
    } = match start_worker(&config, &args, &title, &mut report_token) {
        Ok(s) => s,
        Err(e) => {
            observe(RunnerObservation::StartFailed)?;
            could_not_start(
                &HubReport {
                    client: &client,
                    parent: &args.parent,
                    worker: &args.session_id,
                    token: report_token.as_deref(),
                },
                &args,
                &title,
                &e,
            )
            .await;
            return Err(e);
        }
    };
    let scoped_reviewer = args.skill == "reviewer" && token.is_some();
    let client = client.with_token(token.clone());
    // A harness without a session-start hook: register the worker ourselves (PRD Part B).
    let registered = if adapter.caps().registers_itself {
        None
    } else {
        register(&client, &args, &settings, &title, child.id(), token).await?
    };
    if (scoped_reviewer || args.resume_thread.is_some()) && !adapter.caps().registers_itself && registered.is_none() {
        anyhow::bail!("worker registration was not confirmed");
    }
    // Its chat header and Team row show what it runs on (H7).
    tokio::spawn(record_settings(
        client.clone(),
        settings.harness,
        args.session_id.clone(),
        settings.clone(),
    ));
    // Record the first thread before its turn ends so a restart can resume the same plan.
    let checkpoint = if registered.is_some() && args.skill == team::SPEC_BUILDER && args.resume_thread.is_none() {
        match worker_resume_record(&args, &settings, None, String::new(), true) {
            Ok(record) => Some(record),
            Err(error) => {
                eprintln!("jg-team-dev: could not prepare Spec-builder checkpoint: {error:#}");
                None
            }
        }
    } else {
        None
    };
    let waited = wait_for_worker(child, checkpoint);
    let out = match adapter.caps().run_timeout {
        Some(limit) => match tokio::time::timeout(limit, waited).await {
            Ok(out) => out,
            // Never hang: the child is killed when its handle drops.
            Err(_) => Err(std::io::Error::other(format!(
                "stopped after {}m without finishing",
                limit.as_secs() / 60
            ))),
        },
        None => waited.await,
    };
    observe(match &out {
        Ok(output) => RunnerObservation::Waited(output.status.into_raw()),
        Err(_) => RunnerObservation::WaitFailed,
    })?;
    let (out_ok, stdout, stderr, status) = match out {
        Ok(o) => (
            o.status.success(),
            String::from_utf8_lossy(&o.stdout).into_owned(),
            String::from_utf8_lossy(&o.stderr).into_owned(),
            o.status.to_string(),
        ),
        Err(e) => (false, String::new(), e.to_string(), e.to_string()),
    };
    let elapsed = started.elapsed().as_secs();
    let outcome = adapter.parse_result(&stdout, &stderr, out_ok);
    let (ok, result, cost) = (outcome.ok, outcome.text.clone(), outcome.cost_usd);
    let limit = usage_limit(&result, !ok, chrono::Utc::now(), zone_offset);
    if !ok && limit.is_none() && result.to_ascii_lowercase().contains("limit") {
        // Q4: a failure that mentions a limit but does not match is logged, to fix the match.
        eprintln!(
            "jg-team-dev: worker failed with an unmatched limit text: {}",
            clip(&result, 300)
        );
    }
    // The fresh worker that resumes gets this brief (E7): saved in the run before ours goes. A
    // worker the hub started for a sandbox never has the host read git state from the project,
    // nor follow a symlink there when it writes the run's records.
    let project = forced_project();
    let read_git = project.is_none();
    let root = args.run_dir.ancestors().nth(3).context("missing run project")?;
    let files = runs::Files::Beneath(project.as_deref().unwrap_or(root));
    let resume = match &limit {
        Some(_) => {
            let path = args.run_dir.join("briefs").join(format!(
                "resume-{}-{}.md",
                args.skill,
                jgt_core::short_id(&args.session_id)
            ));
            let text = resume_brief(&brief, &args.cwd, read_git);
            match files.write(
                &path,
                text.as_bytes(),
                jgt_core::confined::WriteMode::Replace,
            ) {
                Ok(()) => Some(path),
                Err(e) => {
                    eprintln!("jg-team-dev: writing the resume brief: {e:#}");
                    None
                }
            }
        }
        None => None,
    };

    let worker: Option<Session> = match registered {
        Some(w) => Some(w),
        None => client
            .get(&format!(
                "/v1/resolve?harness={}&external_id={}",
                settings.harness.session_harness().as_str(),
                encode_query(&args.session_id)
            ))
            .await
            .ok(),
    };
    let planning = args.skill == team::SPEC_BUILDER;
    let mut notes = notes;
    if worker.is_some() && team::supports_worker_resume(&args.skill) && settings.harness == Harness::Codex
        && let Some(thread) = outcome.conversation.as_deref().or(args.resume_thread.as_deref())
        && (planning || args.task_id.is_some())
    {
        let saved = async {
            let task: Option<Task> = match &args.task_id {
                Some(id) => Some(client.get(&format!("/v1/tasks/{id}")).await?),
                None => None,
            };
            let resumable = match args.skill.as_str() {
                team::SPEC_BUILDER => true,
                "coder" => !coder_completed(&result, forced_project().is_some() || sandbox::is_independent(&args.cwd)),
                _ => final_json(&result).and_then(|v| v["status"].as_str().map(str::to_owned)).as_deref() != Some("completed"),
            };
            let record = worker_resume_record(&args, &settings, task.as_ref(), thread.to_string(), resumable)?;
            jgt_core::coder_resume::save(&paths::data_dir(), &record)?;
            Ok::<(), anyhow::Error>(())
        }.await;
        if let Err(error) = saved { eprintln!("jg-team-dev: could not save worker continuation: {error:#}"); }
    }
    if scoped_reviewer && worker.is_none() {
        anyhow::bail!("reviewer did not register for the authorized task and round");
    }
    // What it ran on, and any setting replaced, opens its chat's record.
    if let Some(w) = &worker {
        let mut body = format!("Ran on {}.", settings.describe(&args.skill));
        for note in &notes {
            body.push_str(&format!("\n\nNote: {note}"));
        }
        let req = jgt_core::api::AgentMessageRequest {
            kind: jgt_core::MessageKind::Event,
            body,
            meta: Value::Null,
        };
        let _: Result<jgt_core::Message, _> = client
            .post(&format!("/v1/sessions/{}/messages", w.id), &req)
            .await;
    }
    // The full result goes to the worker's own chat, where the user follows it.
    if let (Some(w), true) = (&worker, ok) {
        let _: Result<jgt_core::Message, _> = client
            .post(
                &format!("/v1/sessions/{}/messages", w.id),
                &jgt_core::api::AgentMessageRequest {
                    kind: jgt_core::MessageKind::Reply,
                    body: result.clone(),
                    meta: Value::Null,
                },
            )
            .await;
    }
    let detail = if ok || !result.is_empty() {
        result.clone()
    } else {
        tail(&stderr, 20)
    };
    let finished = runs::Finished {
        worker: &args.session_id,
        skill: &args.skill,
        task: &args.task,
        ok,
        secs: elapsed,
        cost_usd: cost,
        result: &detail,
        harness: settings.harness,
        model: &settings.model,
        effort: &settings.effort,
        tokens: (outcome.tokens_in, outcome.tokens_out),
    };
    let result_file = match runs::worker_finished_in(files, &args.run_dir, &finished) {
            Ok(path) => Some(path),
            Err(e) => {
            eprintln!(
                "jg-team-dev: recording the result in {}: {e:#}",
                args.run_dir.display()
            );
                None
            }
        };
    if let Some(w) = &worker {
        let _: Result<Session, _> = client
            .patch(
                &format!("/v1/sessions/{}?source=agent", w.id),
                &jgt_core::api::PatchSessionRequest {
                    run_secs: Some(elapsed as i64),
                    cost_usd: cost,
                    model: Some(settings.model.clone()),
                    effort: Some(settings.effort.clone()),
                    tokens_in: outcome.tokens_in,
                    tokens_out: outcome.tokens_out,
                    ..Default::default()
                },
            )
            .await;
    }
    if let Some(task) = &args.task_id {
        // Reported by the worker itself: its Coordinator may have reset meanwhile.
        let actor = worker
            .as_ref()
            .map_or(args.parent.as_str(), |w| w.id.as_str());
        let mut meta = serde_json::json!({
            "worker": args.session_id, "skill": args.skill, "generation": std::env::var(DISPATCH_ENV).ok(), "ok": ok, "secs": elapsed, "cost_usd": cost,
            "harness": settings.harness, "model": settings.model,
        });
        if args.skill == "git-coder" && ok && worker.is_some()
            && final_json(&result).is_some_and(|value| value["status"] == "blocked" && value["commitBlocker"] == true)
        {
            meta["commit_blocker"] = Value::Bool(true);
        }
        if let Some(l) = &limit {
            // The hub sets *Waiting: usage limit* on the task and wakes the Coordinator at `until`.
            meta["usage_limit"] =
                serde_json::json!({ "resets": l.resets, "until": l.until, "resume_brief": resume });
        }
        let body = match (&limit, ok) {
            (Some(l), _) => format!(
                "{} stopped by the usage limit; resets {}",
                args.skill, l.resets
            ),
            (None, true) => format!("{} finished", args.skill),
            (None, false) => format!("{} failed", args.skill),
        };
        if let Err(e) = log_worker(
            &client,
            actor,
            task,
            TaskEventKind::WorkerFinished,
            body,
            meta,
        )
        .await
        {
            eprintln!("jg-team-dev: logging the worker's finish on {task}: {e:#}");
        }
        if args.skill == "git-coder" && ok && limit.is_none() && result_file.is_some()
            && let Some(result) = final_json(&result)
            && result["status"] == "completed" && result["awaitingManualMerge"] == true
            && let Some(pr) = result["pullRequest"].as_str()
        {
            let host = HubClient::new(client.socket().to_path_buf());
            match runs::finish_manual_merge_handoff(&host, files, &args.run_dir, task, pr).await {
                Ok(true) => notes.push("Run closed after opening the PR for manual merge.".into()),
                Ok(false) => {}
                Err(error) => eprintln!("jg-team-dev: could not close the manual-merge run: {error:#}"),
            }
        }
    }
    let cost = cost.map(|c| format!(", ${c:.2}")).unwrap_or_default();
    let took = format!("{}m{:02}s{cost}", elapsed / 60, elapsed % 60);
    let head = if let Some(l) = &limit {
        let resume = resume
            .as_ref()
            .map(|p| format!(" Resume brief: {}.", p.display()))
            .unwrap_or_default();
        let wake = if args.task_id.is_some() {
            "The hub wakes you when it resets; start no worker until then."
        } else {
            "Start no worker until then."
        };
        format!(
            "[jg-team-dev] Worker **{title}** stopped by the usage limit after {took}; resets {}. {wake}{resume}",
            l.resets
        )
    } else if ok {
        format!("[jg-team-dev] Worker **{title}** finished ({took}).")
    } else {
        format!("[jg-team-dev] Worker **{title}** failed after {took} ({status}).")
    };
    let head = match &worker {
        Some(worker) => format!("{head}\nWorker session ID: {}", worker.id),
        None => head,
    };
    let text = digest(&head, &detail, &notes, result_file.as_deref());
    relay_report(
        &HubClient::new(client.socket().to_path_buf()),
        &args.parent,
        worker.as_ref().map(|w| w.id.as_str()).unwrap_or(&args.session_id),
        report_token.as_deref(),
        &text,
    )
        .await?;
    let _ = std::fs::remove_file(&args.brief_file);
    // The Coordinator closed the run while this worker ran: hide its chat like the others.
    if let (Some(w), Some(run)) = (&worker, runs::load_in(files, &args.run_dir))
        && run.finished
    {
        let _ = runs::archive(&client, w).await;
    }
    finish_runner()
}

/// `jg-team-dev workers`: the workers of the Coordinator running this command.
pub async fn list(parent: Option<String>) -> Result<()> {
    let client = HubClient::default();
    let parent = if parent.is_none() && jgt_core::team::caller_resolve_path().is_none() {
        let workspace = jgt_core::registry::project_root(&jgt_core::paths::data_dir(), &std::env::current_dir()?)?;
        crate::terminal_chat::coordinator(&client, &workspace).await?
    } else {
        coordinator(&client, parent).await?
    };
    let all: SessionsResponse = client.get("/v1/sessions?archived=true").await?;
    let mine: Vec<&Session> = all
        .sessions
        .iter()
        .filter(|s| s.parent_id.as_deref() == Some(&parent.id))
        .collect();
    let running = mine.iter().filter(|s| s.status.is_connected()).count();
    println!("{running} running, {} finished", mine.len() - running);
    for s in mine {
        let state = match s.status {
            SessionStatus::Active => "working",
            SessionStatus::Idle | SessionStatus::Listening => "idle",
            SessionStatus::Disconnected => "finished",
            SessionStatus::Ended => "ended",
        };
        println!(
            "{:<26} {:<9} {}",
            s.id,
            state,
            s.display_name()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_path_maps_worktree_folder_to_project() {
        let parent: Session = serde_json::from_value(serde_json::json!({
            "id": "c1",
            "harness": "claude-code",
            "external_id": "ext-c1",
            "status": "idle",
            "listen": false,
            "mirror": false,
            "archived": false,
            "awaiting_reply": false,
            "created_at": 0,
            "updated_at": 0,
            "last_seen_at": 0,
            "role": "coordinator",
            "cwd": "/w/.team/worktrees/jgt-5",
        }))
        .unwrap();
        let path = task_path(&parent, "JGT-12", "").unwrap();
        assert_eq!(path, "/v1/tasks/JGT-12?workspace=%2Fw");
    }

    #[test]
    fn only_a_running_coder_of_this_coordinator_blocks_another() {
        let session = |id: &str, parent: &str, role: &str, status: &str| -> Session {
            serde_json::from_value(serde_json::json!({
                "id": id, "harness": "claude-code", "external_id": format!("ext-{id}"), "status": status,
                "listen": false, "mirror": false, "archived": false, "awaiting_reply": false,
                "created_at": 0, "updated_at": 0, "last_seen_at": 0, "role": role, "parent_id": parent,
            }))
            .unwrap()
        };
        let mut all = vec![
            session("r1", "c1", "reviewer", "active"),
            session("g1", "c1", "git-coder", "active"),
            session("d1", "c1", "coder", "disconnected"),
            session("e1", "c1", "coder", "ended"),
            session("o1", "c2", "coder", "active"),
        ];
        assert!(
            running_coder(&all, "c1", |_| true).is_none(),
            "reviewers, git-coders, finished coders and other teams do not count"
        );
        all.push(session("k1", "c1", "coder", "idle"));
        assert_eq!(
            running_coder(&all, "c1", |_| true).map(|s| s.id.as_str()),
            Some("k1")
        );
        assert!(
            running_coder(&all, "c1", |_| false).is_none(),
            "a dead process does not count"
        );
    }

    #[test]
    fn uuids_are_version_4() {
        let id = new_uuid().unwrap();
        assert_eq!(id.len(), 36);
        assert_eq!(&id[14..15], "4");
        assert!(matches!(&id[19..20], "8" | "9" | "a" | "b"));
        assert_ne!(id, new_uuid().unwrap());
    }

    #[test]
    fn digests_stay_short_and_point_at_the_full_result() {
        let file = Path::new("/p/.team/runs/r1/worker-results/coder-abcd1234.md");
        let long_summary = "x".repeat(400);
        let coder = format!(
            "Lots of narration\n{}\n```json\n{{\"status\": \"completed\", \"summary\": \"{long_summary}\", \
             \"filesChanged\": [\"a.rs\", \"b.rs\", \"c.rs\"]}}\n```",
            "line\n".repeat(200)
        );
        let text = digest(
            "[jg-team-dev] Worker **coder · x** finished (1m00s).",
            &coder,
            &[],
            Some(file),
        );
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines.len() <= DIGEST_LINES, "{text}");
        assert_eq!(lines[1], "Status: completed");
        assert!(
            lines[2].starts_with("Summary: xxx") && lines[2].chars().count() <= SUMMARY_MAX + 9,
            "{}",
            lines[2]
        );
        assert_eq!(lines[3], "3 files changed");
        assert_eq!(
            lines.last().copied(),
            Some("Full result: /p/.team/runs/r1/worker-results/coder-abcd1234.md")
        );

        let reviewer = r#"done
```json
{"status": "passed", "decision": "changes_requested", "commands": ["cargo test", "cargo build"], "failures": [],
 "findings": [{"severity": "critical", "critical": true}, {"severity": "high", "critical": false},
              {"severity": "other", "critical": false}, {"severity": "other", "critical": false}]}
```"#;
        let text = digest("head", reviewer, &[], Some(file));
        assert!(
            text.contains("Status: passed · changes_requested"),
            "{text}"
        );
        assert!(
            text.contains("findings: 1 critical, 1 high, 2 other · 2 checks run, 0 failed"),
            "{text}"
        );

        // No final JSON: the first lines, then the path.
        let text = digest(
            "head",
            &"some line\n".repeat(50),
            &["coder: a note".into()],
            None,
        );
        assert!(text.lines().count() <= DIGEST_LINES, "{text}");
        assert!(
            text.contains("Note: coder: a note")
                && text.ends_with("Full result: in the worker's chat."),
            "{text}"
        );
    }

    #[test]
    fn independent_completion_does_not_require_a_local_test_pass() {
        let omitted = "```json\n{\"status\":\"completed\"}\n```";
        assert!(coder_completed(omitted, true));
        assert!(!coder_completed(omitted, false));
        let not_run = "```json\n{\"status\":\"completed\",\"tests\":{\"status\":\"not_run\"}}\n```";
        assert!(coder_completed(not_run, true));
        assert!(!coder_completed(not_run, false));
        let passed = "```json\n{\"status\":\"completed\",\"tests\":{\"status\":\"pass\"}}\n```";
        assert!(coder_completed(passed, false));
        assert!(coder_completed(passed, true));
        let test_failed = "```json\n{\"status\":\"completed\",\"tests\":{\"status\":\"fail\"}}\n```";
        assert!(!coder_completed(test_failed, true));
        assert!(!coder_completed(test_failed, false));
        let malformed = "```json\n{\"status\":\"completed\",\"tests\":{}}\n```";
        assert!(!coder_completed(malformed, true));
        let failed = "```json\n{\"status\":\"failed\",\"tests\":{\"status\":\"not_run\"}}\n```";
        assert!(!coder_completed(failed, true));
    }

    #[test]
    fn coder_digest_shows_tests_status() {
        let file = Path::new("/p/.team/runs/r1/worker-results/coder-abcd1234.md");
        let coder = r#"Narration
```json
{"status": "completed", "summary": "Done with changes", "filesChanged": ["a.rs", "b.rs"],
 "tests": {"status": "pass", "commands": ["cargo test"], "summary": "all pass", "failures": []}}
```"#;
        let text = digest(
            "[jg-team-dev] Worker **coder · x** finished.",
            coder,
            &[],
            Some(file),
        );
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[1], "Status: completed");
        assert_eq!(lines[2], "Summary: Done with changes");
        assert_eq!(lines[3], "2 files changed · tests: pass");
        let without_tests = "```json\n{\"status\":\"completed\",\"summary\":\"Done\",\"filesChanged\":[\"a.rs\"]}\n```";
        let text = digest("head", without_tests, &[], Some(file));
        assert!(text.contains("Status: completed"));
        assert!(text.contains("1 files changed"));
        assert!(!text.contains("tests:"));
    }

    #[test]
    fn workers_fall_back_when_their_harness_cannot_run() {
        let config = Config::default();
        let cwd = Path::new("/nonexistent");
        let only_claude = |h: Harness| {
            if h == Harness::ClaudeCode {
                Ok(())
            } else {
                Err(format!("{} is missing", h.label()))
            }
        };
        let coder = config.team.for_skill_checked("coder", cwd);
        let (s, notes) = pick_settings(coder.clone(), "coder", None, None, only_claude).unwrap();
        assert_eq!(s.describe("coder"), "coder · Claude Code · sonnet · medium");
        assert_eq!(
            notes,
            [
                "coder: Antigravity is missing; using the fallback coder · Claude Code · sonnet · medium"
            ]
        );
        // `--model`/`--effort` apply to the harness the worker runs on.
        let (s, _) = pick_settings(
            coder.clone(),
            "coder",
            Some("opus"),
            Some("high"),
            only_claude,
        )
        .unwrap();
        assert_eq!(s.describe("coder"), "coder · Claude Code · opus · high");
        assert!(pick_settings(coder.clone(), "coder", None, Some("hihg"), only_claude).is_err());
        // Antigravity available: the role's own settings.
        let (s, notes) = pick_settings(coder, "coder", None, None, |_| Ok(())).unwrap();
        assert_eq!((s.harness, notes.len()), (Harness::Antigravity, 0));
        // No fallback and no harness: a clear error, never a hang.
        let tester = config.team.for_skill_checked("tester", cwd);
        let err = pick_settings(tester, "tester", None, None, |_| {
            Err("claude not found".into())
        })
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "tester: claude not found, and the role has no fallback harness"
        );
    }

    #[test]
    fn the_coder_keeps_its_harness_under_a_team_model() {
        let mut config = Config::default();
        config.team.model = "opus".into();
        let coder = config
            .team
            .for_skill_checked("coder", Path::new("/nonexistent"));
        let (s, _) = pick_settings(coder.clone(), "coder", None, None, |_| Ok(())).unwrap();
        assert_eq!(
            s.describe("coder"),
            "coder · Antigravity · gemini-3.8-flash-medium · medium"
        );
        let no_agy = |h: Harness| {
            if h == Harness::Antigravity {
                Err("agy is missing".to_string())
            } else {
                Ok(())
            }
        };
        let (s, _) = pick_settings(coder, "coder", None, None, no_agy).unwrap();
        assert_eq!(s.describe("coder"), "coder · Claude Code · sonnet · medium");
    }

    #[test]
    fn host_runner_continues_codex_git_coder_with_the_original_identity_and_settings() {
        for skill in ["coder", "git-coder", team::SPEC_BUILDER] {
            let plan = jgt_core::launch::LaunchPlan {
                program: "/usr/bin/codex".into(),
                args: vec!["exec", "--json", "-C", "/project/.team/worktrees/jgt-1", "-m", "saved-model",
                    "-s", "danger-full-access", "--", "continue reviewed task"].into_iter().map(str::to_owned).collect(),
                cwd: Some("/project/.team/worktrees/jgt-1".into()), path_prepend: None, wait: true, log: None,
                env: vec![(ROLE_ENV.into(), skill.into()), (PARENT_ENV.into(), "parent".into()),
                    (TASK_ENV.into(), "task".into()), (team::SESSION_ENV.into(), "original-worker".into())],
                env_remove: vec![],
            };
            let resumed = apply_continuation(plan.clone(), skill, Harness::Codex, Some("saved-thread")).unwrap();
            assert_eq!(&resumed.args[..2], ["exec", "resume"]);
            assert_eq!(resumed.cwd, plan.cwd);
            assert_eq!(resumed.env, plan.env);
            assert!(resumed.args.windows(2).any(|args| args == ["-m", "saved-model"]));
            assert_eq!(&resumed.args[resumed.args.len()-3..], ["--", "saved-thread", "continue reviewed task"]);
            assert!(!resumed.args.iter().any(|arg| arg == "-C" || arg == "-s"));
            assert!(apply_continuation(plan.clone(), "reviewer", Harness::Codex, Some("saved-thread")).is_err());
            assert!(apply_continuation(plan.clone(), skill, Harness::ClaudeCode, Some("saved-thread")).is_err());
            assert!(apply_continuation(plan, skill, Harness::Codex, Some("bad/thread")).is_err());
        }
    }

    #[tokio::test]
    async fn spec_builder_checkpoints_before_its_first_turn_finishes() {
        use tokio::io::AsyncWriteExt;

        let data_dir = std::env::temp_dir().join(format!("jgt-spec-checkpoint-{}", std::process::id()));
        std::fs::create_dir(&data_dir).unwrap();
        let project = data_dir.join("project");
        let record = jgt_core::coder_resume::CoderResume {
            worker: "worker".into(),
            role: team::SPEC_BUILDER.into(),
            coordinator: "coordinator".into(),
            task: None,
            worktree: project.clone(),
            run: project.join(".team/runs/plan"),
            project,
            round: 0,
            thread: String::new(),
            model: "saved-model".into(),
            effort: "medium".into(),
            resumable: true,
        };
        let (stdout, mut writer) = tokio::io::duplex(1024);
        let worker_data = data_dir.clone();
        let initial = record.clone();
        let reader = tokio::spawn(async move { spec_builder_stdout(stdout, &worker_data, initial).await });
        let start = b"{\"type\":\"thread.started\",\"thread_id\":\"original-thread\"}\n";
        writer.write_all(start).await.unwrap();
        let saved = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match jgt_core::coder_resume::load(&data_dir, "worker") {
                    Ok(saved) => break saved,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Err(error) => panic!("loading checkpoint: {error}"),
                }
            }
        }).await.unwrap();
        assert_eq!(saved, jgt_core::coder_resume::CoderResume { thread: "original-thread".into(), ..record });
        assert!(!reader.is_finished());
        let end = b"{\"type\":\"turn.completed\"}\n";
        writer.write_all(end).await.unwrap();
        writer.shutdown().await.unwrap();
        assert_eq!(reader.await.unwrap().unwrap(), [start.as_slice(), end.as_slice()].concat());
        std::fs::remove_dir_all(data_dir).unwrap();
    }

    #[derive(Default)]
    struct Recorder(std::sync::Mutex<Vec<String>>);

    impl StartReport for Recorder {
        async fn relay(&self, text: &str) -> Result<()> {
            self.0.lock().unwrap().push(format!("relay: {text}"));
            Ok(())
        }

        async fn log(&self, task: &str, body: String, meta: Value) -> Result<()> {
            self.0
                .lock()
                .unwrap()
                .push(format!("log {task}: {body} ({})", meta["ok"]));
            // A hub that cannot log does not stop the Coordinator hearing of it.
            bail!("hub down")
        }
    }

    #[tokio::test]
    async fn a_worker_that_cannot_start_tells_the_coordinator_and_the_task() {
        let dir = std::env::temp_dir().join(format!("jgt-start-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let brief_file = dir.join("brief.md");
        std::fs::write(&brief_file, "Do it.").unwrap();
        let mut args = WorkerRunArgs {
            skill: "tester".into(),
            task: "check".into(),
            brief_file: brief_file.clone(),
            cwd: dir.clone(),
            parent: "coord".into(),
            session_id: "uuid".into(),
            run_dir: dir.clone(),
            project_brief: None,
            task_id: Some("t1".into()),
            model: None,
            effort: Some("hihg".into()),
            resume_thread: None,
        };
        // Fails before it writes any file: a bad `--effort`, or no `claude` here.
        let err = match start_worker(&Config::default(), &args, "tester · check", &mut None) {
            Err(e) => e,
            Ok(_) => panic!("started with a bad effort"),
        };
        let report = Recorder::default();
        could_not_start(&report, &args, "tester · check", &err).await;
        let seen = report.0.into_inner().unwrap();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert!(
            seen[0].starts_with(&format!("log t1: tester could not start: {err:#} (false)")),
            "{seen:?}"
        );
        assert_eq!(
            seen[1],
            format!("relay: [jg-team-dev] Worker **tester · check** could not start: {err:#}")
        );
        assert!(!brief_file.exists());
        // No task: the Coordinator alone hears of it.
        args.task_id = None;
        let report = Recorder::default();
        could_not_start(
            &report,
            &args,
            "tester · check",
            &anyhow::anyhow!("reading the brief"),
        )
        .await;
        assert_eq!(
            report.0.into_inner().unwrap(),
            ["relay: [jg-team-dev] Worker **tester · check** could not start: reading the brief"]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn usage_limit_deaths_are_detected_with_their_reset() {
        use chrono::TimeZone;
        // 14:10 in São Paulo (UTC-3).
        let now = chrono::Utc
            .with_ymd_and_hms(2026, 10, 26, 17, 10, 0)
            .unwrap();
        let sao_paulo = |zone: Option<&str>| {
            assert_eq!(zone, Some("America/Sao_Paulo"));
            chrono::FixedOffset::west_opt(3 * 3600)
        };
        let text = "You've hit your session limit · resets 5pm (America/Sao_Paulo)";
        let limit = usage_limit(text, true, now, sao_paulo).unwrap();
        assert_eq!(limit.resets, "17:00");
        assert_eq!(
            limit.until,
            Some(
                chrono::Utc
                    .with_ymd_and_hms(2026, 10, 26, 20, 0, 0)
                    .unwrap()
                    .timestamp_millis()
            )
        );
        // A reset earlier in the day than now is tomorrow's.
        let text = "You've hit your session limit · resets 10:30am (America/Sao_Paulo)";
        let limit = usage_limit(text, true, now, sao_paulo).unwrap();
        assert_eq!(limit.resets, "10:30");
        assert_eq!(
            limit.until,
            Some(
                chrono::Utc
                    .with_ymd_and_hms(2026, 10, 27, 13, 30, 0)
                    .unwrap()
                    .timestamp_millis()
            )
        );
        // Both must hold: an error, and the text (Q4).
        assert_eq!(usage_limit(text, false, now, sao_paulo), None);
        assert_eq!(
            usage_limit("Error: the build failed", true, now, sao_paulo),
            None
        );
        // An unreadable time still stops the worker as a usage limit, without a timer.
        let odd = usage_limit(
            "You've hit your session limit · resets soon",
            true,
            now,
            |_| None,
        )
        .unwrap();
        assert_eq!((odd.resets.as_str(), odd.until), ("soon", None));
        assert_eq!(parse_clock("12am"), Some((0, 0)));
        assert_eq!(parse_clock("12pm"), Some((12, 0)));
        assert_eq!(parse_clock("17:00"), Some((17, 0)));
        assert_eq!(parse_clock("25:00"), None);
    }

    #[test]
    fn the_resume_brief_keeps_the_original_and_says_not_to_restart() {
        let dir = std::env::temp_dir().join(format!("jgt-resume-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let text = resume_brief("Implement X.\n", &dir, true);
        assert!(text.starts_with("Resume: the previous worker stopped mid-task"));
        assert!(
            text.contains("do not restart")
                && text.contains("`git status --short`")
                && text.contains("`git diff --stat`")
        );
        assert!(text.trim_end().ends_with("Implement X."));
        // A host-started worker for a sandbox does not run git over the project on the host.
        let text = resume_brief("Implement X.\n", &dir, false);
        assert!(text.contains("ran inside the team sandbox") && text.contains("Implement X."));
        assert!(!text.contains("`git diff --stat`:"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_worker_start_inside_a_sandbox_is_routed_to_the_hub() {
        assert_eq!(
            start_route(None),
            StartRoute::Host,
            "host and default teams keep the old flow"
        );
        assert_eq!(
            start_route(Some("token".into())),
            StartRoute::Sandbox {
                token: "token".into()
            },
            "a launch token means the host must start the worker"
        );
    }

    #[tokio::test]
    async fn a_sandboxed_start_sends_the_worker_arguments_to_the_hub() {
        let dir =
            std::env::temp_dir().join(format!("jgt-sandbox-worker-start-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let project = dir.join("project");
        std::fs::create_dir_all(project.join(".team")).unwrap();
        let project = project.canonicalize().unwrap();

        let socket = dir.join("hub.sock");
        let answer = serde_json::to_string(&WorkerStartResponse {
            generation: "test-generation".into(),
            project: project.display().to_string(),
            started: "Started reviewer worker abc for \"review it\" in run r1.\n".into(),
        })
        .unwrap();
        let hub = fake_hub(&socket, vec![answer]).await;
        let client = HubClient::new(socket);
        let parent: Session = serde_json::from_value(serde_json::json!({
            "id": "c1", "harness": "claude-code", "external_id": "ext-c1", "status": "idle",
            "listen": false, "mirror": false, "archived": false, "awaiting_reply": false,
            "created_at": 0, "updated_at": 0, "last_seen_at": 0, "role": "coordinator",
            "cwd": project.display().to_string(), "sandbox_project": project.display().to_string(),
        }))
        .unwrap();
        let args = WorkerArgs {
            skill: "reviewer".into(),
            resume: None,
            task: "review it".into(),
            brief_file: None,
            cwd: Some(project.clone()),
            worktree: None,
            main_worktree: false,
            parent: Some("c1".into()),
            run: None,
            task_id: None,
            model: Some("opus".into()),
            effort: Some("high".into()),
            brief: vec![],
        };

        request_worker_start(&client, &args, "Review it.", &parent, "the-token")
            .await
            .unwrap();

        let requests = hub.await.unwrap();
        assert_eq!(
            requests.len(),
            1,
            "one request, and nothing started in this process"
        );
        let request = &requests[0];
        assert!(request.starts_with("POST /v1/workers/start "), "{request}");
        assert!(request.contains("\"token\":\"the-token\""), "{request}");
        assert!(request.contains("\"parent\":\"c1\""), "{request}");
        assert!(request.contains("\"session_id\":\""), "{request}");
        assert!(request.contains("\"skill\":\"reviewer\""), "{request}");
        assert!(request.contains("\"task\":\"review it\""), "{request}");
        assert!(request.contains("\"cwd\":\".\""), "{request}");
        assert!(request.contains("\"run_dir\":\".team/runs/"), "{request}");
        assert!(
            request.contains("\"brief_file\":\".team/runs/"),
            "{request}"
        );
        assert!(request.contains("\"model\":\"opus\""), "{request}");
        assert!(request.contains("\"effort\":\"high\""), "{request}");
        assert!(
            !request.contains(dir.to_string_lossy().as_ref()),
            "paths are project-relative"
        );

        // The run and its brief were prepared in the project; the host worker reads them there.
        let runs: Vec<_> = std::fs::read_dir(project.join(".team/runs"))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(runs.len(), 1, "one run was opened");
        let briefs = runs[0].path().join("briefs");
        assert_eq!(
            std::fs::read_dir(briefs).unwrap().count(),
            1,
            "the brief is in the run"
        );

        let task = Task::new(
            project.to_str().unwrap(),
            177,
            "Gameplay review",
            jgt_core::TaskStatus::Working,
        );
        let socket = dir.join("working.sock");
        let hub = fake_hub(&socket, vec![serde_json::to_string(&task).unwrap()]).await;
        let mut args = args;
        args.task_id = Some(task.key);
        let err = request_worker_start(&HubClient::new(socket), &args, "Review it.", &parent, "the-token")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Move the card to Review through the Board"));
        let requests = hub.await.unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].starts_with("GET /v1/tasks/JGT-177?"));
        assert_eq!(std::fs::read_dir(project.join(".team/runs")).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A fake hub on `socket`: answers each request with `responses` in order, and returns the
    /// request texts it saw.
    async fn fake_hub(
        socket: &Path,
        responses: Vec<String>,
    ) -> tokio::task::JoinHandle<Vec<String>> {
        let listener = tokio::net::UnixListener::bind(socket).unwrap();
        tokio::spawn(async move {
            let mut requests = Vec::new();
            for body in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                requests.push(read_http_request(&mut stream).await);
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                use tokio::io::AsyncWriteExt;
                stream.write_all(response.as_bytes()).await.unwrap();
                stream.flush().await.unwrap();
            }
            requests
        })
    }

    async fn read_http_request(stream: &mut tokio::net::UnixStream) -> String {
        use tokio::io::AsyncReadExt;
        let mut buffer = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            if let Some(head_end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                let head_end = head_end + 4;
                let head = String::from_utf8_lossy(&buffer[..head_end]).to_ascii_lowercase();
                let length = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if buffer.len() >= head_end + length {
                    break;
                }
            }
            let read = stream.read(&mut chunk).await.unwrap();
            if read == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..read]);
        }
        String::from_utf8_lossy(&buffer).into_owned()
    }

    #[test]
    fn brief_must_not_be_empty() {
        let args = WorkerArgs {
            skill: "coder".into(),
            resume: None,
            task: "t".into(),
            brief_file: None,
            cwd: None,
            worktree: None,
            main_worktree: false,
            parent: None,
            run: None,
            task_id: None,
            model: None,
            effort: None,
            brief: vec!["fix".into(), "it".into()],
        };
        assert_eq!(read_brief(&args).unwrap(), "fix it");
    }

    #[test]
    fn worker_worktree_defaults_to_the_task_key() {
        let mut args = WorkerArgs {
            skill: "coder".into(),
            resume: None,
            task: "t".into(),
            brief_file: None,
            cwd: None,
            worktree: None,
            main_worktree: false,
            parent: None,
            run: None,
            task_id: Some("JGT-12".into()),
            model: None,
            effort: None,
            brief: vec![],
        };
        let task = Task::new("/w", 12, "fix navbar", jgt_core::TaskStatus::Working);
        assert_eq!(task_worktree(&args, Some(&task)).as_deref(), Some("jgt-12"));
        let mut existing = task.clone();
        existing.worktree = Some("custom-branch".into());
        assert_eq!(task_worktree(&args, Some(&existing)).as_deref(), Some("custom-branch"));
        assert!(worktree::check_name("jgt-12").is_ok());
        assert_eq!(task_worktree(&args, None), None, "no task, no default");
        args.worktree = Some("shared".into());
        assert_eq!(task_worktree(&args, Some(&task)).as_deref(), Some("shared"));
        args.worktree = None;
        args.main_worktree = true;
        assert_eq!(task_worktree(&args, Some(&task)), None);
        args.main_worktree = false;
        args.cwd = Some("/elsewhere".into());
        assert_eq!(task_worktree(&args, Some(&task)), None);
    }

    #[test]
    fn a_git_coder_starts_in_its_tasks_worktree_on_its_own_settings() {
        let args = WorkerArgs {
            skill: "git-coder".into(),
            resume: None,
            task: "push it".into(),
            brief_file: None,
            cwd: None,
            worktree: None,
            main_worktree: false,
            parent: None,
            run: None,
            task_id: Some("JGT-12".into()),
            model: None,
            effort: None,
            brief: vec![],
        };
        let task = Task::new("/w", 12, "push it", jgt_core::TaskStatus::ToMerge);
        // The CLI can start it, and it works in the task's worktree like a coder.
        assert!(WORKER_SKILLS.contains(&args.skill.as_str()));
        assert_eq!(task_worktree(&args, Some(&task)).as_deref(), Some("jgt-12"));
        // It runs on the git-coder role's settings, not the coder's.
        let config = Config::default();
        let (settings, notes) = pick_settings(
            config
                .team
                .for_skill_checked("git-coder", Path::new("/nonexistent")),
            "git-coder",
            None,
            None,
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(
            settings.describe("git-coder"),
            "git-coder · Claude Code · sonnet · low"
        );
        assert!(notes.is_empty(), "{notes:?}");
    }

    #[test]
    fn coordinator_rejects_non_coordinator_sessions() {
        let mut s: Session = serde_json::from_value(serde_json::json!({
            "id": "1",
            "harness": "claude-code",
            "external_id": "ext1",
            "title": "my-worker",
            "status": "active",
            "role": null,
            "listen": false,
            "mirror": false,
            "archived": false,
            "awaiting_reply": false,
            "created_at": 0,
            "updated_at": 0,
            "last_seen_at": 0,
        }))
        .unwrap();

        let check = |sess: &Session| -> Result<Session> {
            if !sess.is_coordinator() {
                bail!("{}", sess.not_coordinator_error());
            }
            Ok(sess.clone())
        };

        let err = check(&s).unwrap_err().to_string();
        assert_eq!(
            err,
            "this Claude Code session has no jg-team-dev role (JGT_ROLE was not set when it started). Run jg-team-dev claim-coordinator, or restart it with jg-team-dev start."
        );

        s.role = Some("coder".into());
        let err = check(&s).unwrap_err().to_string();
        assert_eq!(
            err,
            "session my-worker is a coder worker, not a Coordinator."
        );

        s.role = Some(jgt_core::COORDINATOR.into());
        assert!(check(&s).is_ok());
    }
}
