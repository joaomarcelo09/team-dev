use super::{Hub, HubError, HubResult, board::normalize_workspace};
use crate::db::Board;
use jgt_core::{
    Actor, Session, Task, TaskEventKind, TaskStatus,
    api::{ExecutionPlan, ExecutionPlanAction, ExecutionPlanRequest},
    confined::{self, WriteMode},
    now_ms, parse_task_key,
};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::path::{Component, Path, PathBuf};

const MAX_RUN_EVENTS: u64 = 16 * 1024 * 1024;

fn active_run(board: &Board<'_>, workspace: &str) -> rusqlite::Result<Option<String>> {
    board
        .c
        .query_row(
            "SELECT run FROM execution_plans WHERE workspace = ?1 AND summary IS NULL",
            [workspace],
            |row| row.get(0),
        )
        .optional()
}

fn plan_tasks(board: &Board<'_>, workspace: &str, run: &str) -> rusqlite::Result<Vec<Task>> {
    let mut stmt = board.c.prepare(
        "SELECT task_id FROM execution_plan_tasks WHERE workspace = ?1 AND run = ?2 ORDER BY task_id",
    )?;
    let ids = stmt
        .query_map(params![workspace, run], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ids.into_iter()
        .filter_map(|id| board.task(&id).transpose())
        .collect()
}

fn run_path(run: &str) -> HubResult<PathBuf> {
    let mut parts = Path::new(run).components();
    if !matches!(parts.next(), Some(Component::Normal(name)) if name == run)
        || parts.next().is_some()
    {
        return Err(HubError::BadRequest("invalid run ID".into()));
    }
    Ok(Path::new(".team/runs").join(run))
}

fn run_events(workspace: &str, dir: &Path) -> HubResult<Vec<Value>> {
    let text = confined::read(
        Path::new(workspace),
        &dir.join("events.jsonl"),
        MAX_RUN_EVENTS,
    )
    .map_err(|error| HubError::Conflict(format!("cannot read run {}: {error}", dir.display())))?;
    Ok(text
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect())
}

fn finished(events: &[Value]) -> bool {
    events.iter().any(|event| event["event"] == "run_finished")
}

pub(super) fn link_task_run(board: &Board<'_>, task: &Task, run: &str) -> HubResult<()> {
    let events = run_events(&task.workspace, &run_path(run)?)?;
    if finished(&events)
        || !events
            .iter()
            .any(|event| event["event"] == "run_started" && event["planning"] != true)
    {
        return Err(HubError::Conflict(
            "link an open execution run to this card".into(),
        ));
    }
    if let Some(previous) = &task.run_id
        && previous != run
        && !finished(&run_events(&task.workspace, &run_path(previous)?)?)
    {
        return Err(HubError::Conflict(
            "finish the card's current run before linking a new one".into(),
        ));
    }
    let used = board.c.query_row(
        "SELECT EXISTS(SELECT 1 FROM tasks WHERE workspace = ?1 AND run_id = ?2 AND id != ?3)",
        params![task.workspace, run, task.id],
        |row| row.get::<_, bool>(0),
    )?;
    if used {
        return Err(HubError::Conflict(
            "the execution run already belongs to another card".into(),
        ));
    }
    Ok(())
}

pub(super) fn close_task_run(task: &Task, outcome: &str, reason: &str) -> HubResult<()> {
    let Some(run) = &task.run_id else {
        return Ok(());
    };
    let dir = run_path(run)?;
    let events = run_events(&task.workspace, &dir)?;
    if finished(&events) {
        return Ok(());
    }
    if !events
        .iter()
        .any(|event| event["event"] == "run_started" && event["planning"] != true)
    {
        return Err(HubError::Conflict(
            "the card must link to an execution run".into(),
        ));
    }
    let workspace = Path::new(&task.workspace);
    let report = format!("# {} · {}\n\n{outcome}\n\n{reason}\n", task.key, task.title);
    confined::write(
        workspace,
        &dir.join("final-report.md"),
        report.as_bytes(),
        WriteMode::Replace,
    )
    .map_err(|error| HubError::Internal(error.into()))?;
    let event = json!({"event": "run_finished", "at": now_ms(), "outcome": outcome});
    confined::write(
        workspace,
        &dir.join("events.jsonl"),
        format!("{event}\n").as_bytes(),
        WriteMode::Append,
    )
    .map_err(|error| HubError::Internal(error.into()))?;
    Ok(())
}

impl Hub {
    /// Legacy hubs and fixtures keep their explicit manual scheduling flow.
    pub(super) fn plans_required(&self) -> HubResult<bool> {
        jgt_core::registry::independent_only(&self.data_dir)
            .map_err(|error| HubError::Internal(error.into()))
    }

    pub(super) fn require_plan_task(
        &self,
        board: &Board<'_>,
        task: &Task,
        actor: &Actor,
    ) -> HubResult<()> {
        if !matches!(actor, Actor::Coordinator { .. }) || !self.plans_required()? {
            return Ok(());
        }
        let scoped = board.c.query_row(
            "SELECT EXISTS(SELECT 1 FROM execution_plan_tasks t JOIN execution_plans p
               USING (workspace, run) WHERE t.workspace = ?1 AND t.task_id = ?2 AND p.summary IS NULL)",
            params![task.workspace, task.id], |row| row.get::<_, bool>(0),
        )?;
        if scoped {
            Ok(())
        } else {
            Err(HubError::Forbidden(format!(
                "{} is outside the active execution plan",
                task.key
            )))
        }
    }

    pub(crate) fn require_planning_for_question(&self, session: &Session) -> HubResult<()> {
        if !session.is_coordinator() && !session.is_worker() {
            return Ok(());
        }
        let Some(workspace) = session
            .sandbox_project
            .as_deref()
            .or(session.cwd.as_deref())
        else {
            return Ok(());
        };
        let workspace = normalize_workspace(workspace);
        if self
            .db
            .board::<_, rusqlite::Error>(|b| active_run(b, &workspace))?
            .is_some()
        {
            return Err(HubError::Conflict(
                "an execution plan is active; record the blocker on the card and continue independent work".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn execution_plan(&self, req: ExecutionPlanRequest) -> HubResult<ExecutionPlan> {
        let workspace = normalize_workspace(&req.workspace);
        let actor = self.actor(&req.actor, &workspace)?;
        if !matches!(actor, Actor::Coordinator { .. })
            && !(actor == Actor::User && matches!(req.action, ExecutionPlanAction::Show { .. }))
        {
            return Err(HubError::Forbidden(
                "the Coordinator manages execution plans".into(),
            ));
        }
        self.db.board(|board| {
            let current = active_run(board, &workspace)?;
            let (run, summary) = match req.action {
                ExecutionPlanAction::Show { run } => {
                    let run = run.or(current).ok_or(HubError::NotFound("active plan"))?;
                    let summary = board.c.query_row(
                        "SELECT summary FROM execution_plans WHERE workspace = ?1 AND run = ?2",
                        params![workspace, run], |row| row.get(0),
                    ).optional()?.ok_or(HubError::NotFound("execution plan"))?;
                    (run, summary)
                }
                ExecutionPlanAction::Activate { run, tasks } => {
                    if current.as_ref().is_some_and(|active| active != &run) {
                        return Err(HubError::Conflict("finish the current execution plan before starting another".into()));
                    }
                    let events = run_events(&workspace, &run_path(&run)?)?;
                    let worker_count = |kind| events.iter().filter(|event| event["event"] == kind).count();
                    if !events.iter().any(|event| event["event"] == "run_started" && event["planning"] == true)
                        || !finished(&events)
                        || worker_count("worker_finished") < worker_count("worker_started")
                    {
                        return Err(HubError::Conflict("finish the Spec-builder's planning run first".into()));
                    }
                    let previous = plan_tasks(board, &workspace, &run)?;
                    let registered = board.c.query_row(
                        "SELECT EXISTS(SELECT 1 FROM execution_plans WHERE workspace = ?1 AND run = ?2)",
                        params![workspace, run], |row| row.get::<_, bool>(0),
                    )?;
                    let ids = tasks.iter().map(|key| {
                        let number = parse_task_key(key)
                            .ok_or_else(|| HubError::BadRequest(format!("invalid task key {key}")))?;
                        let task = board.task_by_key(&workspace, number)?.ok_or(HubError::NotFound("plan task"))?;
                        if !registered && (task.archived || task.current_worker.is_some()) {
                            return Err(HubError::Conflict(format!("{} is archived or already has a worker", task.key)));
                        }
                        Ok(task.id)
                    }).collect::<HubResult<std::collections::BTreeSet<_>>>()?;
                    if ids.is_empty() {
                        return Err(HubError::BadRequest("an execution plan needs at least one implementation card".into()));
                    }
                    if registered && !previous.iter().map(|task| &task.id).eq(ids.iter())
                    {
                        return Err(HubError::Conflict("the plan's approved card list is already recorded".into()));
                    }
                    board.c.execute(
                        "INSERT INTO execution_plans(workspace, run) VALUES (?1, ?2)
                         ON CONFLICT(workspace, run) DO UPDATE SET summary = NULL",
                        params![workspace, run],
                    )?;
                    for id in ids {
                        board.c.execute(
                            "INSERT OR IGNORE INTO execution_plan_tasks(workspace, run, task_id) VALUES (?1, ?2, ?3)",
                            params![workspace, run, id],
                        )?;
                    }
                    (run, None)
                }
                ExecutionPlanAction::AddFollowUp { run, task } => {
                    if current.as_ref() != Some(&run) {
                        return Err(HubError::Conflict("this is not the active execution plan".into()));
                    }
                    let number = parse_task_key(&task)
                        .ok_or_else(|| HubError::BadRequest(format!("invalid task key {task}")))?;
                    let follow_up = board.task_by_key(&workspace, number)?
                        .ok_or(HubError::NotFound("follow-up task"))?;
                    let members = plan_tasks(board, &workspace, &run)?;
                    if members.iter().any(|member| member.id == follow_up.id) {
                        return Ok(ExecutionPlan { run, tasks: members, summary: None });
                    }
                    let parent = members.iter()
                        .find(|member| Some(member.id.as_str()) == follow_up.parent_id.as_deref())
                        .ok_or_else(|| HubError::Conflict(format!(
                            "{} must be linked to a parent in the active plan", follow_up.key,
                        )))?;
                    let previously_planned = board.c.query_row(
                        "SELECT EXISTS(SELECT 1 FROM execution_plan_tasks WHERE workspace = ?1 AND task_id = ?2)",
                        params![workspace, follow_up.id], |row| row.get::<_, bool>(0),
                    )?;
                    if follow_up.status != TaskStatus::Backlog
                        || follow_up.archived
                        || follow_up.current_worker.is_some()
                        || follow_up.run_id.is_some()
                        || previously_planned
                    {
                        return Err(HubError::Conflict(format!(
                            "{} must be a new Backlog card with no prior plan or run", follow_up.key,
                        )));
                    }
                    board.c.execute(
                        "INSERT INTO execution_plan_tasks(workspace, run, task_id) VALUES (?1, ?2, ?3)",
                        params![workspace, run, follow_up.id],
                    )?;
                    board.insert_event(
                        &follow_up.id, TaskEventKind::Comment, &actor,
                        &format!("Added to the active plan as a follow-up to {}", parent.key),
                        &json!({"plan": run, "parent": parent.key}),
                    )?;
                    (run, None)
                }
                ExecutionPlanAction::Finish { run, summary } => {
                    if current.as_ref() != Some(&run) {
                        let stored: Option<String> = board.c.query_row(
                            "SELECT summary FROM execution_plans WHERE workspace = ?1 AND run = ?2",
                            params![workspace, run], |row| row.get(0),
                        ).optional()?.flatten();
                        if stored.as_ref() != Some(&summary) {
                            return Err(HubError::Conflict("this is not the active execution plan".into()));
                        }
                        return Ok(ExecutionPlan { tasks: plan_tasks(board, &workspace, &run)?, run, summary: stored });
                    }
                    if summary.trim().is_empty() {
                        return Err(HubError::BadRequest("the plan needs a summary".into()));
                    }
                    for task in plan_tasks(board, &workspace, &run)? {
                        let awaiting = task.status == TaskStatus::ToMerge && task.pr_url.is_some()
                            || task.status == TaskStatus::OnQueue && !task.blocked_by.is_empty();
                        let cancelled = task.status == TaskStatus::Backlog && board.events(&task.id)?
                            .iter().rev().find(|event| event.kind == jgt_core::TaskEventKind::Moved)
                            .is_some_and(|event| event.meta["cancelled"] == true);
                        if task.current_worker.is_some()
                            || !(awaiting || cancelled || matches!(task.status, TaskStatus::Done | TaskStatus::Blocked))
                        {
                            return Err(HubError::Conflict(format!("{} still needs a disposition before the plan can finish", task.key)));
                        }
                        if let Some(task_run) = &task.run_id
                            && !finished(&run_events(&workspace, &run_path(task_run)?)?)
                        {
                            return Err(HubError::Conflict(format!("{} still has an open run", task.key)));
                        }
                    }
                    board.c.execute(
                        "UPDATE execution_plans SET summary = ?3 WHERE workspace = ?1 AND run = ?2",
                        params![workspace, run, summary],
                    )?;
                    (run, Some(summary))
                }
            };
            Ok(ExecutionPlan { tasks: plan_tasks(board, &workspace, &run)?, run, summary })
        })
    }
}
