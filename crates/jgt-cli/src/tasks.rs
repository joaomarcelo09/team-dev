//! `jg-team-dev task`: the workspace Board from scripts and the terminal.
//!
//! The CLI only forwards: every gate is checked by the hub. It acts as the calling agent session
//! when there is one (a Coordinator, or a worker, which may only read), else as the user, whose
//! moves may skip gates and are logged as "moved by you".

use crate::runs::read_text;
use anyhow::{Context, Result, bail};
use chrono::{Local, TimeZone};
use jgt_core::{
    HubClient, ReviewDecision, Session, Task, TaskEvent, TaskEventKind, TaskPriority, TaskStatus, TestStatus,
    api::*, client::encode_query,
};
use std::path::PathBuf;

#[derive(clap::Args)]
pub struct TaskArgs {
    /// The workspace (Coordinator folder). Default: the calling Coordinator's folder, else the
    /// current folder.
    #[arg(long, global = true)]
    workspace: Option<PathBuf>,
    #[command(subcommand)]
    command: TaskCommand,
}

#[derive(clap::Subcommand)]
pub enum TaskCommand {
    /// List the Board, column by column.
    List {
        /// Include archived tasks.
        #[arg(long)]
        all: bool,
    },
    /// Print project performance and active learning evidence as JSON.
    Insights {
        /// Include per-role, harness and model outcomes from the visible tasks' activity logs.
        #[arg(long)]
        by_agent: bool,
    },
    /// Show a task.
    Show { task: String },
    /// Register the current Git worker's pull request for the task.
    RegisterPr { task: String, url: String },
    /// Replace a task's prerequisite keys. Pass no keys to clear them.
    DependsOn {
        task: String,
        prerequisites: Vec<String>,
        /// Preserve a blocked Working task and release its WIP slot.
        #[arg(long)]
        pause: bool,
    },
    /// Reacquire the WIP slot of a Working task whose prerequisites are Done.
    Resume { task: String },
    #[command(about = "Inspect an existing integration without authorizing review or delivery")]
    ExistingHead {
        task: String,
        #[arg(long, requires = "sibling_pr")]
        sibling: Option<String>,
        #[arg(long, requires = "sibling")]
        sibling_pr: Option<u64>,
    },
    /// Observe the task pull request CI status.
    Pipeline {
        task: String,
        /// Poll pending checks, allow time for checks to appear, and retry temporary outages.
        #[arg(long)]
        wait: bool,
        /// Seconds between observations (requires --wait).
        #[arg(long, default_value_t = 15, requires = "wait", value_parser = clap::value_parser!(u64).range(1..))]
        interval_seconds: u64,
        /// Maximum wait in seconds (requires --wait).
        #[arg(long, default_value_t = 1800, requires = "wait", value_parser = clap::value_parser!(u64).range(1..))]
        timeout_seconds: u64,
    },
    /// Create a task (in Backlog, or On Queue with --queue).
    Create {
        #[arg(long)]
        title: String,
        /// low, normal or high.
        #[arg(long, value_parser = parse_priority)]
        priority: Option<TaskPriority>,
        /// Put it straight on the queue (the user only).
        #[arg(long)]
        queue: bool,
        /// The task this one is a subtask of (key or id).
        #[arg(long)]
        parent: Option<String>,
        /// An existing prerequisite task key. Repeat for multiple prerequisites.
        #[arg(long)]
        depends_on: Vec<String>,
        /// Read the description from this file.
        #[arg(long)]
        file: Option<PathBuf>,
        /// The description.
        description: Vec<String>,
    },
    /// Change a task's title, priority or description (the user only).
    Edit {
        task: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(long, value_parser = parse_priority)]
        priority: Option<TaskPriority>,
        #[arg(long)]
        description_file: Option<PathBuf>,
    },
    /// Write a task's Details: plan, files, acceptance criteria (markdown).
    Details {
        task: String,
        #[arg(long)]
        file: Option<PathBuf>,
        text: Vec<String>,
    },
    /// Move a task to a column: backlog, on_queue, working, testing, review, to_commit, to_push, to_open_pr, to_merge or done.
    Move {
        task: String,
        #[arg(value_parser = parse_column)]
        column: TaskStatus,
        /// Index in the column (default: the end).
        #[arg(long)]
        position: Option<i64>,
        #[arg(long)]
        reason: Option<String>,
    },
    /// Record the test (`--test pass|fail --worker ID`) or the review (`--review-file`) of a task.
    Result {
        task: String,
        #[arg(long, value_parser = parse_test, conflicts_with = "review_file", requires = "worker")]
        test: Option<TestStatus>,
        /// Hub id of the coder.
        #[arg(long)]
        worker: Option<String>,
        /// The test summary, from a file.
        #[arg(long, requires = "test")]
        file: Option<PathBuf>,
        /// The review as JSON: `{"decision": "approved"|"changes", "worker": "<reviewer id>",
        /// "findings": [{"severity": "blocking"|"high"|"medium"|"low", "critical": bool, "category": "security"|…,
        /// "problem": "…", …}]}`. Findings severity is blocking|high|medium|low (critical also accepted);
        /// an approved review carries only medium/low findings; "changes" needs a blocking/high (or critical) finding.
        #[arg(long)]
        review_file: Option<PathBuf>,
    },
    /// Get or record a completed review's commit boundary.
    ReviewBoundary {
        task: String,
        #[arg(long)]
        round: i64,
        /// JSON file containing task_id, cycle, round, branch and commit_id.
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Comment on a task.
    Comment { task: String, text: Vec<String> },
    /// Delete a task. A Coordinator can delete a card in its active plan.
    Delete { task: String },
    /// Show a task's activity log.
    Log { task: String },
    /// Write the Board as Markdown (default: docs/board.md in the workspace).
    Export {
        /// The file to write.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Include archived tasks.
        #[arg(long)]
        all: bool,
    },
}

/// Printed when the folder has no Coordinator to hear about a queued task or a comment.
const NO_COORDINATOR: &str = "No Coordinator is running for this folder";

fn parse_priority(s: &str) -> Result<TaskPriority, String> {
    s.to_lowercase().parse()
}

/// Column names as typed: `on_queue`, `on-queue`, `"On Queue"`, `queue`, `commit`, `push`, `pr`, `merge`.
pub(crate) fn parse_column(s: &str) -> Result<TaskStatus, String> {
    let s = s.trim().to_lowercase().replace(['-', ' '], "_");
    let s = match s.as_str() {
        "queue" | "onqueue" => "on_queue".to_string(),
        "commit" | "tocommit" => "to_commit".to_string(),
        "push" | "topush" => "to_push".to_string(),
        "pr" | "openpr" | "open_pr" | "toopenpr" => "to_open_pr".to_string(),
        "merge" | "tomerge" => "to_merge".to_string(),
        _ => s,
    };
    s.parse().map_err(|_| {
        format!("unknown column `{s}`; use one of: {}", TaskStatus::ALL.iter().map(|c| c.as_str()).collect::<Vec<_>>().join(", "))
    })
}

fn parse_test(s: &str) -> Result<TestStatus, String> {
    match s.to_lowercase().as_str() {
        "pass" | "passed" | "green" => Ok(TestStatus::Pass),
        "fail" | "failed" | "red" => Ok(TestStatus::Fail),
        other => Err(format!("unknown test status `{other}`; use pass or fail")),
    }
}

fn time(ms: i64) -> String {
    Local.timestamp_millis_opt(ms).single().map(|t| t.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default()
}

/// The agent session running this command, if it is one the hub knows.
async fn calling_session(client: &HubClient) -> Option<Session> {
    let path = jgt_core::team::caller_resolve_path()?;
    client.get(&path).await.ok()
}

/// Print "Run now: ..." only for team moves, not user moves.
pub(crate) fn render_move_cli(r: &MoveResponse, actor: &ActorRequest) -> String {
    if *actor == ActorRequest::User {
        crate::mcp::render_change(&r.task)
    } else {
        crate::mcp::render_move(r)
    }
}

/// Who the CLI acts as, and in which workspace.
pub(crate) struct Board {
    pub(crate) client: HubClient,
    pub(crate) actor: ActorRequest,
    pub(crate) workspace: String,
}

impl Board {
    pub(crate) async fn new(workspace: Option<PathBuf>) -> Result<Board> {
        let client = HubClient::default();
        let caller = calling_session(&client).await;
        let workspace = match (workspace, &caller) {
            (Some(dir), _) => dir.canonicalize().unwrap_or(dir),
            (None, Some(s)) if s.is_coordinator() => {
                let cwd = s.cwd.as_deref().context("the Coordinator has no folder")?;
                PathBuf::from(jgt_core::team::project_folder(cwd))
            }
            (None, Some(s)) => match &s.parent_id {
                Some(parent) => {
                    let coordinator: Session = client.get(&format!("/v1/sessions/{parent}")).await?;
                    let cwd = coordinator.cwd.as_deref().context("the Coordinator has no folder")?;
                    PathBuf::from(jgt_core::team::project_folder(cwd))
                }
                None => std::env::current_dir()?.canonicalize()?,
            },
            (None, None) => std::env::current_dir()?.canonicalize()?,
        };
        let actor = match caller {
            Some(s) => ActorRequest::Session { session: s.id },
            None => ActorRequest::User,
        };
        Ok(Board { client, actor, workspace: workspace.to_string_lossy().into_owned() })
    }

    /// `/v1/tasks/<task>[/<tail>]?workspace=…`, so `<task>` may be a key.
    pub(crate) fn path(&self, task: &str, tail: &str) -> String {
        format!("/v1/tasks/{}{tail}?workspace={}", encode_query(task), encode_query(&self.workspace))
    }

    fn list_path(&self, all: bool) -> String {
        let mut path = format!("/v1/tasks?workspace={}&archived={all}", encode_query(&self.workspace));
        if let ActorRequest::Session { session } = &self.actor {
            path.push_str(&format!("&session={}", encode_query(session)));
        }
        path
    }
}

async fn poll_pipeline<Observe, Observation, Now, Sleep, Sleeping>(
    mut observe: Observe,
    now: Now,
    mut sleep: Sleep,
    interval: std::time::Duration,
    timeout: std::time::Duration,
) -> Result<TaskPipelineResponse>
where
    Observe: FnMut() -> Observation,
    Observation: std::future::Future<Output = Result<TaskPipelineResponse>>,
    Now: Fn() -> std::time::Duration,
    Sleep: FnMut(std::time::Duration) -> Sleeping,
    Sleeping: std::future::Future<Output = ()>,
{
    // Providers can briefly return an empty list after a push or a PR is opened.
    const CHECK_REGISTRATION_GRACE: std::time::Duration = std::time::Duration::from_secs(10);
    let start = now();
    let mut last_head = None;
    let mut unavailable_count = 0;
    let mut empty_since = None;
    loop {
        let remaining = timeout.saturating_sub(now().saturating_sub(start));
        let result = match tokio::time::timeout(remaining, observe()).await {
            Ok(result) => result?,
            Err(_) => return Ok(TaskPipelineResponse::Timeout { head: last_head }),
        };
        if let TaskPipelineResponse::Pending { head } = &result {
            last_head = head.clone();
        }
        let elapsed = now().saturating_sub(start);
        let registration_wait = match &result {
            TaskPipelineResponse::NoChecks { head: Some(head) } => {
                last_head = Some(head.clone());
                let since = match &empty_since {
                    Some((previous, since)) if previous == head => *since,
                    _ => {
                        empty_since = Some((head.clone(), elapsed));
                        elapsed
                    }
                };
                let wait = CHECK_REGISTRATION_GRACE.saturating_sub(elapsed.saturating_sub(since));
                (!wait.is_zero()).then_some(wait)
            }
            TaskPipelineResponse::NoChecks { head: None } => {
                empty_since = None;
                Some(interval)
            }
            _ => {
                empty_since = None;
                None
            }
        };
        if matches!(result, TaskPipelineResponse::Unavailable) {
            unavailable_count += 1;
            if unavailable_count >= 3 {
                return Ok(result);
            }
        } else {
            unavailable_count = 0;
        }
        if now().saturating_sub(start) >= timeout {
            if matches!(result, TaskPipelineResponse::Unavailable) {
                return Ok(result);
            }
            return Ok(TaskPipelineResponse::Timeout { head: last_head });
        }
        if registration_wait.is_none()
            && !matches!(result, TaskPipelineResponse::Pending { .. } | TaskPipelineResponse::Unavailable)
        {
            return Ok(match result {
                TaskPipelineResponse::NoChecks { .. } => TaskPipelineResponse::Blocked {
                    reason: "No checks ran for the reviewed head. Delivery requires passing provider checks.".into(),
                },
                other => other,
            });
        }
        let remaining = timeout.saturating_sub(now().saturating_sub(start));
        let delay = registration_wait.map_or(interval, |wait| interval.min(wait));
        sleep(delay.min(remaining)).await;
        if now().saturating_sub(start) >= timeout {
            if matches!(result, TaskPipelineResponse::Unavailable) {
                return Ok(result);
            }
            return Ok(TaskPipelineResponse::Timeout { head: last_head });
        }
    }
}

fn pipeline_request_result(result: std::result::Result<TaskPipelineResponse, jgt_core::ClientError>) -> Result<TaskPipelineResponse> {
    match result {
        Ok(result) => Ok(result),
        Err(jgt_core::ClientError::Unavailable(_) | jgt_core::ClientError::Timeout) => Ok(TaskPipelineResponse::Unavailable),
        Err(jgt_core::ClientError::Status { status, .. }) if status.as_u16() == 401 || status.as_u16() == 403 => {
            bail!("pipeline request denied ({status}); check the active worker session and its launch authorization")
        }
        Err(_) => bail!("pipeline request failed; check the task, hub connection and worker session"),
    }
}

fn pipeline_output(workspace: &std::path::Path, task: &Task, result: TaskPipelineResponse) -> Result<serde_json::Value> {
    let TaskPipelineResponse::Failed { checks, head } = result else {
        return Ok(serde_json::to_value(result)?);
    };
    let checks: Vec<_> = checks.iter().map(|s| jgt_core::pipeline::safe_check_label(s).to_owned()).collect();
    let head = head.filter(|s| matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
        .context("failed pipeline has no valid head")?;
    let (prefix, number) = task.key.split_once('-').context("invalid task key")?;
    if prefix.is_empty() || !prefix.bytes().all(|b| b.is_ascii_uppercase()) || number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        bail!("invalid task key");
    }
    let run = task.run_id.as_deref().context("failed pipeline has no task run")?;
    if run.is_empty() || !run.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        bail!("invalid task run id");
    }
    let mut report = format!("# CI failure\n\nTask: {}\nHead: {}\n\nFailed checks:\n", task.key, head);
    for check in &checks {
        report.push_str(&format!("- {check}\n"));
    }
    report.push_str("\nLog excerpt unavailable.\n");
    let base = std::path::Path::new(".team").join("runs").join(run).join("worker-results");
    for n in 0..1000 {
        let rel = base.join(format!("ci-failure-{}-{}-{n}.md", task.key, head));
        match jgt_core::confined::write(workspace, &rel, report.as_bytes(), jgt_core::confined::WriteMode::CreateNew) {
            Ok(()) => {
                let mut output = serde_json::to_value(TaskPipelineResponse::Failed { checks, head: Some(head) })?;
                output["report_path"] = serde_json::json!(workspace.join(rel));
                return Ok(output);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    bail!("could not create CI failure report")
}

pub async fn command(args: TaskArgs) -> Result<()> {
    let cx = Board::new(args.workspace).await?;
    match args.command {
        TaskCommand::DependsOn { task, prerequisites, pause } => {
            let mut req = PatchTaskRequest::new(cx.actor.clone());
            req.depends_on = Some(prerequisites);
            req.dependency_paused = pause.then_some(true);
            let updated: Task = cx.client.patch(&cx.path(&task, ""), &req).await?;
            println!("{}", crate::mcp::render_change(&updated));
        }
        TaskCommand::Resume { task } => {
            let mut req = PatchTaskRequest::new(cx.actor.clone());
            req.dependency_paused = Some(false);
            let updated: Task = cx.client.patch(&cx.path(&task, ""), &req).await?;
            println!("{}", crate::mcp::render_change(&updated));
        }
        TaskCommand::RegisterPr { task, url } => {
            if !matches!(cx.actor, ActorRequest::Session { .. }) {
                bail!("an active task Git worker or Coordinator session is required");
            }
            let mut req = PatchTaskRequest::new(cx.actor.clone());
            req.pr_url = Some(Some(url.clone()));
            let updated: Task = cx.client.patch(&cx.path(&task, ""), &req).await?;
            if updated.pr_url.as_deref() != Some(url.as_str()) {
                bail!("the Board did not return the registered PR URL");
            }
            let readback: Task = cx.client.get(&cx.path(&task, "")).await?;
            if readback.id != updated.id || readback.pr_url.as_deref() != Some(url.as_str()) {
                bail!("the Board PR readback does not match");
            }
            println!("Registered and read back {} for {}.", url, readback.key);
        }
        TaskCommand::ExistingHead { task, sibling, sibling_pr } => {
            let ActorRequest::Session { session } = &cx.actor else {
                bail!("a Coordinator session is required");
            };
            let mut path = format!("{}&session={}", cx.path(&task, "/existing-head"), encode_query(session));
            if let (Some(key), Some(number)) = (sibling, sibling_pr) {
                path.push_str(&format!("&sibling={}&sibling_pr={number}", encode_query(&key)));
            }
            let response: ExistingHeadResponse = cx.client.get_long(&path, std::time::Duration::from_secs(65)).await?;
            println!("{}", serde_json::to_string(&response)?);
        }
        TaskCommand::Pipeline { task, wait, interval_seconds, timeout_seconds } => {
            let session = match &cx.actor {
                ActorRequest::Session { session } => session,
                ActorRequest::User => bail!("a Coordinator or git-coder session is required"),
            };
            let path = format!("{}&session={}", cx.path(&task, "/pipeline"), encode_query(session));
            let result: TaskPipelineResponse = if wait {
                let timeout = std::time::Duration::from_secs(timeout_seconds);
                let start = std::time::Instant::now();
                poll_pipeline(
                    || async { pipeline_request_result(cx.client.get(&path).await) },
                    || start.elapsed(),
                    tokio::time::sleep,
                    std::time::Duration::from_secs(interval_seconds),
                    timeout,
                ).await?
            } else {
                cx.client.get(&path).await?
            };
            if matches!(result, TaskPipelineResponse::Failed { .. }) {
                let task: Task = cx.client.get(&cx.path(&task, "")).await?;
                println!("{}", pipeline_output(std::path::Path::new(&cx.workspace), &task, result)?);
            } else {
                if matches!(result, TaskPipelineResponse::Unavailable) {
                    eprintln!("Pipeline observation temporarily unavailable after bounded retries; check provider access and retry later.");
                }
                println!("{}", serde_json::to_string(&result)?);
            }
        }
        TaskCommand::Insights { by_agent } => {
            let r: TasksResponse = cx.client.get(&cx.list_path(false)).await?;
            let insights = jgt_core::insights::Insights::from_tasks(&cx.workspace, &r.tasks);
            let mut report = serde_json::to_value(&insights)?;
            if by_agent {
                let mut agents = jgt_core::insights::AgentReport::default();
                for task in r.tasks.iter().filter(|task| task.execution.runs > 0) {
                    let log: TaskEventsResponse = cx.client.get(&cx.path(&task.id, "/events")).await?;
                    agents.record(&log.events);
                }
                report["agents"] = serde_json::to_value(agents.rows())?;
            }
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        TaskCommand::List { all } => {
            let r: TasksResponse = cx.client.get(&cx.list_path(all)).await?;
            if r.tasks.is_empty() {
                println!("The Board of {} is empty. Add a task with `jg-team-dev task create --title …`.", cx.workspace);
                return Ok(());
            }
            println!("{:<8} {:<9} {:<7} {:<6} {:<8}  TITLE", "KEY", "STATUS", "PRI", "ROUND", "FLAGS");
            for t in r.tasks {
                // The review cycle the task is in, as on the card ("round 2/3").
                let round = if t.shows_round() { round(&t) } else { String::new() };
                let mut flags = vec![];
                if t.waiting.is_some() {
                    flags.push("waiting");
                }
                if !t.blocked_by.is_empty() {
                    flags.push("blocked");
                }
                if t.dependency_paused {
                    flags.push("paused");
                }
                if t.archived {
                    flags.push("archived");
                }
                println!(
                    "{:<8} {:<9} {:<7} {:<6} {:<8}  {}",
                    t.card_label(),
                    t.status.as_str(),
                    t.priority.as_str(),
                    round,
                    flags.join(","),
                    t.title
                );
            }
        }
        TaskCommand::Show { task } => {
            let t: Task = cx.client.get(&cx.path(&task, "")).await?;
            print_task(&t);
        }
        TaskCommand::Create { title, priority, queue, parent, depends_on, file, description } => {
            let description =
                if file.is_some() || !description.is_empty() { read_text(file.as_deref(), &description, "description")? } else { String::new() };
            let t: Task = cx
                .client
                .post("/v1/tasks", &CreateTaskRequest {
                    actor: cx.actor.clone(),
                    workspace: cx.workspace.clone(),
                    title,
                    description,
                    priority,
                    status: queue.then_some(TaskStatus::OnQueue),
                    parent_id: parent,
                    depends_on,
                })
                .await?;
            println!("{} created in {}: {}", t.key, t.status.label(), t.title);
        }
        TaskCommand::Edit { task, title, priority, description_file } => {
            let mut req = PatchTaskRequest::new(cx.actor.clone());
            req.title = title;
            req.priority = priority;
            if let Some(file) = description_file {
                req.description = Some(std::fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?);
            }
            let t: Task = cx.client.patch(&cx.path(&task, ""), &req).await?;
            println!("{} updated", t.key);
        }
        TaskCommand::Details { task, file, text } => {
            let mut req = PatchTaskRequest::new(cx.actor.clone());
            req.details = Some(read_text(file.as_deref(), &text, "details")?);
            let t: Task = cx.client.patch(&cx.path(&task, ""), &req).await?;
            println!("{} details written", t.key);
        }
        TaskCommand::Move { task, column, position, reason } => {
            let r: MoveResponse = cx
                .client
                .post(&cx.path(&task, "/move"), &MoveTaskRequest { actor: cx.actor.clone(), to: column, position, reason })
                .await?;
            println!("{}", render_move_cli(&r, &cx.actor));
            match &r.coordinator {
                // The queue message waits for it; wake it if it sleeps.
                Some(coordinator) => jgt_core::team::wake(&cx.client, coordinator).await.map_err(anyhow::Error::msg)?,
                None if r.queued && cx.actor == ActorRequest::User => println!(
                    "{} (the queue waits). Start the team with `jg-team-dev start {}`.",
                    NO_COORDINATOR, cx.workspace
                ),
                None => {}
            }
        }
        TaskCommand::Result { task, test, worker, file, review_file } => {
            let req = match (test, review_file) {
                (Some(status), None) => {
                    let summary = match file {
                        Some(f) => std::fs::read_to_string(&f).with_context(|| format!("reading {}", f.display()))?,
                        None => String::new(),
                    };
                    let worker = worker.context("pass the coder with --worker")?;
                    ResultRequest {
                        actor: cx.actor.clone(),
                        test: Some(TestResultInput { status, worker, summary, failures: vec![] }),
                        review: None,
                    }
                }
                (None, Some(path)) => {
                    let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
                    let review: ReviewResultInput =
                        serde_json::from_str(&text).with_context(|| format!("{} is not a review", path.display()))?;
                    ResultRequest { actor: cx.actor.clone(), test: None, review: Some(review) }
                }
                _ => bail!("pass --test pass|fail --worker <id>, or --review-file <json>"),
            };
            let t: Task = cx.client.post(&cx.path(&task, "/results"), &req).await?;
            match (&t.test_result, &t.review_result) {
                (_, Some(r)) if req.review.is_some() => {
                    println!("{} review round {}: {}", t.key, r.round, r.decision);
                    if r.decision == ReviewDecision::Changes && t.waiting.is_some() {
                        println!("{} now waits for the user: {}", t.key, t.waiting.as_ref().map_or("", |w| w.reason.as_str()));
                    }
                }
                (Some(r), _) => println!("{} test: {}", t.key, r.status),
                _ => println!("{} updated", t.key),
            }
        }
        TaskCommand::ReviewBoundary { task, round, file } => {
            let path = format!("{}&round={round}", cx.path(&task, "/review-boundary"));
            let response: ReviewBoundaryResponse = if let Some(file) = file {
                let contents = std::fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
                let boundary: jgt_core::ReviewBoundary = serde_json::from_str(&contents)?;
                if boundary.round != round { bail!("--round must match the boundary round"); }
                cx.client.post(&path, &ReviewBoundaryRequest { actor: cx.actor.clone(), boundary }).await?
            } else {
                cx.client.get(&path).await?
            };
            println!("{}", serde_json::to_string_pretty(&response)?);
        }
        TaskCommand::Comment { task, text } => {
            let body = read_text(None, &text, "comment")?;
            let _: TaskEvent = cx
                .client
                .post(&cx.path(&task, "/events"), &TaskEventRequest {
                    actor: cx.actor.clone(),
                    kind: TaskEventKind::Comment,
                    body,
                    meta: serde_json::Value::Null,
                })
                .await?;
            println!("comment added");
            // The hub relays a comment of the user's to the Coordinator; wake it to read it.
            if cx.actor == ActorRequest::User {
                match jgt_core::team::current_coordinator(&cx.client, &cx.workspace).await.map_err(anyhow::Error::msg)? {
                    Some(coordinator) => jgt_core::team::wake(&cx.client, &coordinator).await.map_err(anyhow::Error::msg)?,
                    None => println!("{NO_COORDINATOR}: it reads the comment once it starts."),
                }
            }
        }
        TaskCommand::Export { out, all } => {
            let r: TasksResponse = cx.client.get(&cx.list_path(all)).await?;
            let path = out.unwrap_or_else(|| jgt_core::board::export_path(&cx.workspace));
            jgt_core::board::write_atomic(&path, &jgt_core::board::to_markdown(&r.tasks))
                .with_context(|| format!("writing {}", path.display()))?;
            println!("Board exported to {} ({} tasks)", path.display(), r.tasks.len());
        }
        TaskCommand::Delete { task } => {
            let who = match &cx.actor {
                ActorRequest::User => "actor=user".to_string(),
                ActorRequest::Session { session } => format!("session={}", encode_query(session)),
            };
            let () = cx.client.delete(&format!("{}&{who}", cx.path(&task, ""))).await?;
            println!("{task} deleted");
        }
        TaskCommand::Log { task } => {
            let t: Task = cx.client.get(&cx.path(&task, "")).await?;
            let r: TaskEventsResponse = cx.client.get(&cx.path(&t.id, "/events")).await?;
            println!("── {} · {}", t.key, t.title);
            for e in r.events {
                println!("{} {:<12} {}", time(e.created_at), e.actor.label(), describe(&e));
            }
        }
    }
    Ok(())
}

/// `2/3`: the current review cycle and the limit.
fn round(t: &Task) -> String {
    let (round, limit) = t.round();
    format!("{round}/{limit}")
}

/// One line for an activity log row.
pub(crate) fn describe(e: &TaskEvent) -> String {
    let field = |k: &str| e.meta.get(k).and_then(|v| v.as_str()).unwrap_or("");
    let text = match e.kind {
        TaskEventKind::Moved => {
            let mut line = format!("moved {} → {}", field("from"), field("to"));
            if !e.body.is_empty() {
                line.push_str(&format!(" ({})", e.body));
            }
            if let Some(gate) = e.meta.get("gate_skipped").and_then(|v| v.as_str()) {
                line.push_str(&format!(" [gate skipped: {gate}]"));
            }
            return line;
        }
        TaskEventKind::Created => return format!("created in {}", field("status")),
        _ => e.body.clone(),
    };
    if text.is_empty() { e.kind.to_string() } else { format!("{}: {}", e.kind, text.trim()) }
}

fn print_task(t: &Task) {
    print!("{}", show(t));
}

/// What `task show` prints for a task.
pub(crate) fn show(t: &Task) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(out, "{} · {}", t.card_label(), t.title);
    if let Some(group) = &t.group {
        let _ = writeln!(out, "outcome    {}", group.outcome);
        if !group.stage.is_empty() {
            let _ = writeln!(out, "stage      {}", group.stage);
        }
        let _ = writeln!(out, "delivery   {} ({})", group.delivery_key, group.implementation);
    }
    let _ = writeln!(out, "status     {}", t.status.label());
    let _ = writeln!(out, "priority   {}", t.priority);
    let _ = writeln!(out, "pr_url     {}", t.pr_url.as_deref().unwrap_or("(not recorded)"));
    let _ = writeln!(out, "pipeline   {} (display only)", t.pipeline_status);
    for (repository, metadata) in &t.repository_prs {
        let _ = writeln!(out, "repository {repository}: pr_url={}, pipeline={} (display only)",
            metadata.pr_url.as_deref().unwrap_or("(not recorded)"), metadata.pipeline_status);
    }
    if t.shows_round() {
        let _ = writeln!(out, "round      {}", round(t));
    }
    if !t.depends_on.is_empty() {
        let _ = writeln!(out, "depends on {}", t.depends_on.join(", "));
    }
    if !t.blocked_by.is_empty() {
        let _ = writeln!(out, "blocked by {}", t.blocked_by.join(", "));
    }
    if t.dependency_paused {
        let _ = writeln!(out, "paused     WIP slot released");
    }
    if let Some(w) = &t.waiting {
        let _ = writeln!(out, "waiting    {} ({})", w.reason, w.kind);
    }
    if let Some(worker) = &t.current_worker {
        let _ = writeln!(out, "worker     ↳ {worker}");
    }
    for (label, value) in [("run", &t.run_id), ("worktree", &t.worktree), ("parent", &t.parent_id)] {
        if let Some(v) = value {
            let _ = writeln!(out, "{label:<10} {v}");
        }
    }
    let _ = writeln!(out, "created    {}", time(t.created_at));
    if let Some(done) = t.done_at {
        let _ = writeln!(out, "done       {}", time(done));
    }
    if !t.description.trim().is_empty() {
        let _ = writeln!(out, "\n## Description\n{}", t.description.trim());
    }
    if let Some(details) = &t.details {
        let _ = writeln!(out, "\n## Details\n{}", details.trim());
    }
    if let Some(test) = &t.test_result {
        let _ = writeln!(out, "\n## Test: {}\n{}", test.status, test.summary.trim());
        for f in &test.failures {
            let _ = writeln!(out, "- {f}");
        }
    }
    if let Some(review) = &t.review_result {
        let _ = writeln!(out, "\n## Review round {}: {}", review.round, review.decision);
        for f in &review.findings {
            let tag = match (f.level(), f.category) {
                (level, Some(c)) if level != jgt_core::Severity::Other => format!("{level}/{c}"),
                (level, _) => level.to_string(),
            };
            let _ = writeln!(out, "- [{tag}] {} {}", f.location, f.problem.trim());
        }
    }
    if !t.review_history.is_empty() {
        let _ = writeln!(out, "\n## Recent reviews in this cycle");
        for review in &t.review_history {
            let _ = writeln!(out, "- Round {}: {} (reviewer {})", review.round, review.decision, review.worker);
            if let Some(scope) = &review.scope {
                let _ = writeln!(out, "  Scope: {:?}; reviewed: {}; limitations: {}", scope.kind, scope.reviewed, scope.limitations);
            }
            for finding in &review.findings {
                let _ = writeln!(out, "  - [{}] {} {}\n    Required action: {}", finding.level(), finding.location, finding.problem.trim(), finding.required_action.trim());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_show_includes_recorded_pr_and_repository_metadata() {
        let mut task = Task::new("/w", 1, "test", TaskStatus::ToMerge);
        assert!(show(&task).contains("pr_url     (not recorded)"));
        task.pr_url = Some("https://github.com/example/repo/pull/74".into());
        task.pipeline_status = jgt_core::PipelineStatus::Passed;
        task.repository_prs.insert("api".into(), jgt_core::RepositoryPrMetadata {
            pr_url: Some("https://github.com/example/api/pull/2".into()),
            pipeline_status: jgt_core::PipelineStatus::Pending,
        });
        let text = show(&task);
        assert!(text.contains("pr_url     https://github.com/example/repo/pull/74"));
        assert!(text.contains("pipeline   passed (display only)"));
        assert!(text.contains("repository api: pr_url=https://github.com/example/api/pull/2, pipeline=pending (display only)"));
    }

    #[test]
    fn failure_report_is_confined_and_omits_unclassified_labels() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!("jgt-pipeline-report-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut task = Task::new("/w", 1, "test", TaskStatus::Working);
        task.run_id = Some("run-1".into());
        let failed = TaskPipelineResponse::Failed { checks: vec!["build".into(), "secret-token-123".into(), "x".repeat(100)], head: Some("a".repeat(40)) };
        let output = pipeline_output(&root, &task, failed.clone()).unwrap();
        assert_eq!(output["checks"], serde_json::json!(["build", "[omitted label]", "[omitted label]"]));
        let path = PathBuf::from(output["report_path"].as_str().unwrap());
        let report = std::fs::read_to_string(&path).unwrap();
        assert!(report.contains("- build\n") && report.contains("Log excerpt unavailable."));
        assert!(!report.contains("secret-token-123"));
        let next = pipeline_output(&root, &task, failed.clone()).unwrap();
        assert_ne!(output["report_path"], next["report_path"]);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), report);
        assert_eq!(pipeline_output(&root, &task, TaskPipelineResponse::Passed { head: None }).unwrap(), serde_json::json!({"status": "passed"}));
        task.run_id = Some("../escape".into());
        assert!(pipeline_output(&root, &task, failed.clone()).is_err());
        task.run_id = Some("linked".into());
        symlink(&root, root.join(".team/runs/linked")).unwrap();
        assert!(pipeline_output(&root, &task, failed).is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn existing_head_requires_paired_sibling_identity() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli { #[command(flatten)] task: TaskArgs }
        let base = ["task", "existing-head", "JGT-1"];
        assert!(Cli::try_parse_from(base).is_ok());
        assert!(Cli::try_parse_from(base.into_iter().chain(["--sibling", "JGT-2"])).is_err());
        assert!(Cli::try_parse_from(base.into_iter().chain(["--sibling-pr", "1"])).is_err());
        let cli = Cli::try_parse_from(base.into_iter().chain(["--sibling", "JGT-2", "--sibling-pr", "1"])).unwrap();
        assert!(matches!(cli.task.command, TaskCommand::ExistingHead { sibling_pr: Some(1), .. }));
    }

    #[test]
    fn pipeline_cli_parses_and_decodes_results() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli { #[command(flatten)] task: TaskArgs }
        let cli = Cli::try_parse_from(["task", "pipeline", "JGT-1"]).unwrap();
        assert!(matches!(cli.task.command, TaskCommand::Pipeline { task, wait: false, .. } if task == "JGT-1"));
        let wait = Cli::try_parse_from(["task", "pipeline", "JGT-1", "--wait", "--interval-seconds", "2", "--timeout-seconds", "10"]).unwrap();
        assert!(matches!(wait.task.command, TaskCommand::Pipeline { wait: true, interval_seconds: 2, timeout_seconds: 10, .. }));
        assert!(Cli::try_parse_from(["task", "pipeline", "JGT-1", "--wait", "--interval-seconds", "0"]).is_err());
        assert!(Cli::try_parse_from(["task", "pipeline", "JGT-1", "--timeout-seconds", "10"]).is_err());
        let result: TaskPipelineResponse = serde_json::from_str(r#"{"status":"failed","checks":["build"]}"#).unwrap();
        assert_eq!(result, TaskPipelineResponse::Failed { checks: vec!["build".into()], head: None });
        let unavailable: TaskPipelineResponse = serde_json::from_str(r#"{"status":"unavailable"}"#).unwrap();
        assert_eq!(unavailable, TaskPipelineResponse::Unavailable);
        for status in ["passed", "pending", "no_checks", "timeout"] {
            let json = format!(r#"{{"status":"{status}"}}"#);
            let response: TaskPipelineResponse = serde_json::from_str(&json).unwrap();
            assert_eq!(serde_json::to_string(&response).unwrap(), json);
        }
    }

    #[tokio::test]
    async fn pipeline_wait_polls_until_terminal_or_timeout() {
        use std::{cell::{Cell, RefCell}, collections::VecDeque, time::Duration};

        async fn run(observations: Vec<TaskPipelineResponse>, timeout: u64) -> (TaskPipelineResponse, usize) {
            let clock = Cell::new(Duration::ZERO);
            let calls = Cell::new(0);
            let observations = RefCell::new(VecDeque::from(observations));
            let result = poll_pipeline(
                || {
                    calls.set(calls.get() + 1);
                    std::future::ready(Ok(observations.borrow_mut().pop_front().expect("unexpected poll")))
                },
                || clock.get(),
                |duration| {
                    clock.set(clock.get() + duration);
                    std::future::ready(())
                },
                Duration::from_secs(2),
                Duration::from_secs(timeout),
            ).await.unwrap();
            (result, calls.get())
        }

        use TaskPipelineResponse::*;
        let pending = |head: &str| Pending { head: Some(head.into()) };
        let passed = Passed { head: Some("b".into()) };
        assert_eq!(run(vec![pending("a"), passed.clone()], 10).await, (passed, 2));
        let failure = Failed { checks: vec!["build".into()], head: Some("a".into()) };
        assert_eq!(run(vec![pending("a"), failure.clone()], 10).await, (failure, 2));
        let no_checks = NoChecks { head: Some("a".into()) };
        assert!(matches!(run(vec![no_checks.clone(); 6], 20).await, (Blocked { .. }, 6)));
        let fresh_checks = Passed { head: Some("a".into()) };
        assert_eq!(run(vec![no_checks.clone(), pending("a"), fresh_checks.clone()], 20).await, (fresh_checks, 3));
        let changed_head = NoChecks { head: Some("b".into()) };
        let mut changed_observations = vec![no_checks.clone(); 5];
        changed_observations.extend(vec![changed_head.clone(); 6]);
        assert!(matches!(run(changed_observations, 25).await, (Blocked { .. }, 11)));
        assert_eq!(run(vec![no_checks.clone(); 2], 4).await, (Timeout { head: Some("a".into()) }, 2));
        assert_eq!(run(vec![pending("a"), pending("b")], 4).await, (Timeout { head: Some("b".into()) }, 2));
        assert_eq!(run(vec![Unavailable, Unavailable, Unavailable], 10).await, (Unavailable, 3));
        let mut recovered = vec![Unavailable];
        recovered.extend(vec![no_checks.clone(); 6]);
        assert!(matches!(run(recovered, 20).await, (Blocked { .. }, 7)));
        let failure = Failed { checks: vec!["build".into()], head: Some("a".into()) };
        assert_eq!(run(vec![Unavailable, failure.clone()], 10).await, (failure, 2));
        let passed = Passed { head: Some("b".into()) };
        assert_eq!(run(vec![Unavailable, Unavailable, pending("a"), Unavailable, passed.clone()], 10).await, (passed, 5));
        assert_eq!(run(vec![pending("a"), Unavailable, Unavailable, Unavailable], 10).await, (Unavailable, 4));
        assert_eq!(run(vec![Unavailable, Unavailable], 4).await, (Unavailable, 2));
        let blocked = Blocked { reason: "task HEAD tree does not match the reviewed tree".into() };
        assert_eq!(run(vec![Unavailable, blocked.clone()], 10).await, (blocked, 2));
        let blocked = Blocked { reason: "task worktree branch does not match its merge binding".into() };
        assert_eq!(run(vec![blocked.clone()], 10).await, (blocked, 1));
    }

    #[tokio::test]
    async fn pipeline_wait_preserves_head_when_observation_hangs() {
        use std::{cell::Cell, time::{Duration, Instant}};
        let calls = Cell::new(0);
        let start = Instant::now();
        let result = poll_pipeline(
            || async {
                calls.set(calls.get() + 1);
                if calls.get() == 1 {
                    Ok(TaskPipelineResponse::Pending { head: Some("a".repeat(40)) })
                } else {
                    std::future::pending().await
                }
            },
            || start.elapsed(),
            tokio::time::sleep,
            Duration::from_millis(1),
            Duration::from_millis(20),
        ).await.unwrap();
        assert_eq!(result, TaskPipelineResponse::Timeout { head: Some("a".repeat(40)) });
    }

    #[tokio::test]
    async fn pipeline_wait_reports_authorization_errors() {
        use std::time::Duration;
        let result = poll_pipeline(
            || async { pipeline_request_result(Err(jgt_core::ClientError::Status {
                status: 403.try_into().unwrap(), message: "sensitive response".into(),
            })) },
            || Duration::ZERO,
            |_| async {},
            Duration::from_secs(1), Duration::from_secs(10),
        ).await.unwrap_err().to_string();
        assert!(result.contains("403"));
        assert!(result.contains("launch authorization"));
        assert!(!result.contains("sensitive response"));
        assert_eq!(pipeline_request_result(Err(jgt_core::ClientError::Timeout)).unwrap(), TaskPipelineResponse::Unavailable);
    }

    #[test]
    fn review_boundary_cli_parses_get_and_set() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli { #[command(flatten)] task: TaskArgs }
        let get = Cli::try_parse_from(["task", "review-boundary", "JGT-1", "--round", "1"]).unwrap();
        assert!(matches!(get.task.command, TaskCommand::ReviewBoundary { round: 1, file: None, .. }));
        let set = Cli::try_parse_from(["task", "review-boundary", "JGT-1", "--round", "1", "--file", "boundary.json"]).unwrap();
        assert!(matches!(set.task.command, TaskCommand::ReviewBoundary { round: 1, file: Some(_), .. }));
    }

    #[test]
    fn show_includes_prior_review_scope_and_findings() {
        let mut task = Task::new("/w", 1, "review", jgt_core::TaskStatus::Review);
        task.review_history.push(serde_json::from_value(serde_json::json!({
            "decision": "changes", "round": 1, "worker": "reviewer-1", "at": 1,
            "scope": {"kind": "limited", "reviewed": "parser", "limitations": "UI omitted"},
            "findings": [{"critical": false, "severity": "high", "location": "x.rs",
                "problem": "broken", "required_action": "repair"}]
        })).unwrap());
        let output = show(&task);
        for part in ["reviewer-1", "parser", "UI omitted", "x.rs", "broken", "repair"] {
            assert!(output.contains(part), "missing {part}");
        }
    }

    #[test]
    fn task_list_url_carries_agent_session_but_not_user_identity() {
        let user = Board {
            client: HubClient::default(),
            actor: ActorRequest::User,
            workspace: "/w".into(),
        };
        assert_eq!(user.list_path(false), "/v1/tasks?workspace=%2Fw&archived=false");

        let agent = Board {
            client: HubClient::default(),
            actor: ActorRequest::Session { session: "sess-1".into() },
            workspace: "/w".into(),
        };
        assert_eq!(agent.list_path(true), "/v1/tasks?workspace=%2Fw&archived=true&session=sess-1");
    }

    #[test]
    fn columns_parse_the_way_people_type_them() {
        for s in ["on_queue", "on-queue", "On Queue", "queue"] {
            assert_eq!(parse_column(s), Ok(TaskStatus::OnQueue), "{s}");
        }
        for (s, expected) in [
            ("commit", TaskStatus::ToCommit),
            ("To commit", TaskStatus::ToCommit),
            ("to-commit", TaskStatus::ToCommit),
            ("to_commit", TaskStatus::ToCommit),
            ("tocommit", TaskStatus::ToCommit),
            ("merge", TaskStatus::ToMerge),
            ("To merge", TaskStatus::ToMerge),
            ("to-merge", TaskStatus::ToMerge),
            ("to_merge", TaskStatus::ToMerge),
            ("tomerge", TaskStatus::ToMerge),
            ("push", TaskStatus::ToPush),
            ("To push", TaskStatus::ToPush),
            ("to-push", TaskStatus::ToPush),
            ("to_push", TaskStatus::ToPush),
            ("topush", TaskStatus::ToPush),
            ("pr", TaskStatus::ToOpenPr),
            ("PR", TaskStatus::ToOpenPr),
            ("openpr", TaskStatus::ToOpenPr),
            ("open-pr", TaskStatus::ToOpenPr),
            ("open pr", TaskStatus::ToOpenPr),
            ("To open PR", TaskStatus::ToOpenPr),
            ("to-open-pr", TaskStatus::ToOpenPr),
            ("to_open_pr", TaskStatus::ToOpenPr),
            ("toopenpr", TaskStatus::ToOpenPr),
            ("Done", TaskStatus::Done),
            ("done", TaskStatus::Done),
            ("backlog", TaskStatus::Backlog),
            ("working", TaskStatus::Working),
            ("testing", TaskStatus::Testing),
            ("review", TaskStatus::Review),
        ] {
            assert_eq!(parse_column(s), Ok(expected), "{s}");
        }
        assert!(parse_column("doing").is_err());
        assert!(parse_column("doing").unwrap_err().contains("to_open_pr"));
        assert_eq!(parse_test("green"), Ok(TestStatus::Pass));
    }

    #[test]
    fn show_prints_the_round_only_while_it_matters() {
        let mut t = Task::new("/w", 1, "one", TaskStatus::Backlog);
        assert!(!show(&t).contains("round"));
        t.status = TaskStatus::Review;
        assert!(!show(&t).contains("round"));
        t.status = TaskStatus::Backlog;
        t.review_rounds = 1;
        assert!(show(&t).contains("round      2/3"));
    }

    #[test]
    fn render_move_cli_shows_run_now_only_for_team_moves() {
        let task = Task::new("/w", 1, "fix navbar", TaskStatus::ToPush);
        let resp = MoveResponse {
            task,
            coordinator: None,
            queued: false,
            git_steps: vec!["commit".into()],
            branch: Some("jgt/jgt-1".into()),
        };
        assert_eq!(render_move_cli(&resp, &ActorRequest::User), "JGT-1 is in To push.");
        let team_actor = ActorRequest::Session { session: "sess-1".into() };
        assert_eq!(render_move_cli(&resp, &team_actor), "JGT-1 is in To push. Run now: commit. Branch: jgt/jgt-1.");
    }
}
