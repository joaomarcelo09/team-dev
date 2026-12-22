use super::*;
use crate::db::Board;
use jgt_core::{launch::RunnerObservation, sandbox_token::{self, Launch}};
use rusqlite::{OptionalExtension, params};
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::{net::UnixStream, process::ExitStatusExt},
    process::Child,
};

enum PhaseAction {
    Acknowledge,
    Refuse,
}

fn denied() -> HubError {
    HubError::Forbidden("dispatch authority is unavailable".into())
}

fn authority(board: &Board<'_>, launch: &Launch, parent: &str) -> HubResult<Option<(String, i64)>> {
    let executor = board.conversation_executor(&launch.id)?;
    let owner = match (&launch.executor_parent, &executor) {
        (Some(owner), Some((_, _, session))) if session == parent => owner,
        (None, None) => &launch.id,
        _ => return Err(denied()),
    };
    if !board.current_parent(Some(parent), launch.project.to_str())?
        || !board.launch_session(owner)?.is_some_and(|s| s.id == parent && s.is_coordinator() && s.status.is_connected())
    {
        return Err(denied());
    }
    Ok(executor.map(|(id, turn, _)| (id, turn)))
}

impl Hub {
    pub(crate) fn valid_reporter(&self, launch: &Launch, peer: Option<i64>) -> bool {
        self.db.board::<_, rusqlite::Error>(|b| {
            let record = b.c.query_row(
                "SELECT runner_pid,runner_start,owner=?2 AND direct=1 AND failed IS NULL AND exited IS NULL
                 FROM worker_dispatches WHERE launch=?1 AND worker=?3 AND coordinator=?4 AND project=?5
                 AND failure IS NOT 'supervision_interrupted' AND phase!='execution_refused'", params![launch.id, self.supervision,
                    launch.external_id, launch.parent, launch.project.to_str()],
                |r| Ok((r.get::<_, Option<i64>>(0)?,r.get::<_, Option<i64>>(1)?,r.get::<_, bool>(2)?))).optional()?;
            Ok(match record {
                Some((Some(pid), Some(start), true)) => peer == Some(pid) && procs::is_alive(pid, Some(start)),
                _ => false,
            })
        }).unwrap_or(false)
    }

    pub(crate) fn start_host_worker(
        self: &Arc<Self>, start: &HostWorkerStart, parent: &Session, origin: &Launch,
    ) -> HubResult<WorkerStartResponse> {
        let req = &start.request;
        if !origin.host || req.parent != parent.id || parent.sandbox_project.is_some()
            || (req.skill == "coder" && req.task_id.is_none())
            || jgt_core::registry::independent_only(&self.data_dir).map_err(|_| denied())?
            || jgt_core::sandbox::try_is_independent_in(&self.data_dir, &origin.project).map_err(|_| denied())?
        {
            return Err(denied());
        }
        let prepared = self.prepare_worker(req, parent, origin.project.clone(), Some(&start.brief))?;
        self.spawn_worker(req, prepared)
    }

    pub(crate) fn reconnect_worker(self: &Arc<Self>, ticket: &ReconnectTicket, req: &ReconnectRequest) -> HubResult<()> {
        let result = self.start_reconnect(ticket, req);
        if result.is_err() {
            self.reconnecting.lock().unwrap_or_else(|e| e.into_inner()).remove(&ticket.session.id);
        }
        result
    }

    fn start_reconnect(self: &Arc<Self>, ticket: &ReconnectTicket, req: &ReconnectRequest) -> HubResult<()> {
        use jgt_core::{Harness, ReconnectMode, launch};
        let mut ticket = ticket.clone();
        let worker = &mut ticket.session;
        let parent = worker.parent_id.clone().ok_or_else(denied)?;
        let role = worker.role.clone().ok_or_else(denied)?;
        if !matches!((worker.harness, req.mode), (Harness::ClaudeCode, _) | (Harness::Opencode, ReconnectMode::Terminal)) {
            return Err(HubError::BadRequest("start a fresh worker or use its supported continuation".into()));
        }
        let coordinator = self.session(&parent)?;
        let root = coordinator.cwd.as_deref().ok_or_else(denied)?;
        let project = PathBuf::from(root).canonicalize().map_err(|_| denied())?;
        let sandbox = launch::reconnect_project_in(&self.data_dir, worker).map_err(|_| denied())?;
        if sandbox.as_ref().is_some_and(|p| p != &project) || !coordinator.is_coordinator() {
            return Err(denied());
        }
        let direct = sandbox.is_none();
        if direct && (coordinator.sandbox_project.is_some()
            || jgt_core::registry::independent_only(&self.data_dir).map_err(|_| denied())?)
        {
            return Err(denied());
        }
        if worker.sandbox_project.is_some() {
            *worker = launch::with_sandbox_cwd(worker.clone(), &project);
        }
        let cwd = PathBuf::from(worker.cwd.as_deref().ok_or_else(denied)?);
        if !cwd.starts_with(&project) || cwd.canonicalize().ok().as_ref() != Some(&cwd) {
            return Err(denied());
        }
        let generation = ulid::Ulid::generate().to_string();
        let brief_copy = self.data_dir.join("briefs").join(format!("{generation}.json"));
        let mut plan = launch::LaunchPlan {
            program: self.worker_cli()?, args: vec!["worker-reconnect".into(), brief_copy.to_string_lossy().into_owned()],
            cwd: Some(cwd), path_prepend: None, wait: false,
            log: Some(self.data_dir.join("logs").join(format!("{}.log", worker.id))),
            env: vec![("JGT_DATA_DIR".into(), self.data_dir.to_string_lossy().into_owned())],
            env_remove: launch::worker_env_remove(),
        };
        if !direct {
            plan.env.push((jgt_core::sandbox::FORCED_PROJECT_ENV.into(), root.to_owned()));
        }
        let brief = serde_json::to_string(&(&ticket, req)).map_err(|_| denied())?;
        let mut prepared = WorkerStartPlan {
            project, plan, run: String::new(), brief, brief_copy, continuation: None, direct,
        };
        let worker = &ticket.session;
        let (token, launch) = sandbox_token::issue_launch(&self.data_dir, &prepared.project,
            Some(if direct { "reporter" } else { &role }), Some(&parent), Some(&worker.external_id), !direct)
            .map_err(|_| denied())?;
        if let Err(error) = self.reserve_reconnect(worker, &prepared, &launch, &generation) {
            let _ = std::fs::remove_file(sandbox_token::file(&self.data_dir, &token));
            return Err(error);
        }
        self.start_reserved(&mut prepared, token, &launch, &generation)
    }

    fn reserve_reconnect(&self, worker: &Session, plan: &WorkerStartPlan, launch: &Launch, id: &str) -> HubResult<()> {
        let parent = worker.parent_id.as_deref().ok_or_else(denied)?;
        let role = worker.role.as_deref().ok_or_else(denied)?;
        let project = plan.project.to_str().ok_or_else(denied)?;
        self.db.board(|b| {
            let current = b.disconnected_worker(&worker.id, parent, role, &worker.external_id)?;
            if current.pid.is_some_and(|pid| procs::is_alive(pid, current.pid_start)) {
                return Err(HubError::Conflict("the worker process is still active".into()));
            }
            if current.harness != worker.harness || current.sandbox_project != worker.sandbox_project
                || current.sandbox_project.is_none() != plan.direct
                || !b.current_parent(Some(parent), Some(project))?
            {
                return Err(denied());
            }
            b.check_worker_capacity(parent, role, &worker.external_id, None)?;
            let previous = b.c.query_row(
                "SELECT session=?2 AND project=?3 AND coordinator=?4 AND role=?5 AND direct=?6 AND cwd=?7
                    AND registered IS NOT NULL FROM worker_dispatches
                 WHERE worker=?1 AND failed IS NULL ORDER BY rowid DESC LIMIT 1",
                params![worker.external_id,worker.id,project,parent,role,plan.direct,worker.cwd],
                |row| row.get::<_, Option<bool>>(0)).optional()?;
            if previous.is_some_and(|same| same != Some(true)) { return Err(denied()); }
            let prior = if plan.direct {
                if b.c.query_row("SELECT EXISTS(SELECT 1 FROM sandbox_launches WHERE external_id=?1 AND retired=0)",
                    [&worker.external_id], |r| r.get::<_, bool>(0))? { return Err(denied()); }
                None
            } else {
                Some(b.replace_worker_grant(launch, &worker.id)?)
            };
            b.c.execute("INSERT INTO worker_conversation_origins
                (launch_id,worker_external_id,coordinator_id,conversation_id,turn_id) VALUES (?1,?2,?3,'',0)",
                params![launch.id,worker.external_id,parent])?;
            b.c.execute("INSERT INTO worker_dispatches
                (generation,launch,project,worker,role,coordinator,authority,direct,continuation,prior,
                 task,task_version,cycle,review_round,snapshot,run,cwd,created,owner,supervisor_pid,supervisor_start)
                SELECT ?1,?2,?3,?4,?5,?6,'reconnect',?7,?8,?9,d.task,(SELECT updated_at FROM tasks WHERE id=d.task),d.cycle,d.review_round,
                    d.snapshot,COALESCE(d.run,''),?10,?11,?12,?13,?14
                FROM sessions s LEFT JOIN worker_dispatches d ON d.rowid=(
                    SELECT MAX(rowid) FROM worker_dispatches WHERE worker=?4 AND failed IS NULL)
                WHERE s.id=?8",
                params![id,launch.id,project,worker.external_id,role,parent,plan.direct,worker.id,prior,
                    worker.cwd,now_ms(),self.supervision,std::process::id(),procs::start_time(i64::from(std::process::id()))])?;
            Ok(())
        })
    }

    fn reserve_dispatch(
        &self, req: &WorkerStartRequest, plan: &WorkerStartPlan, coordinator: &Launch,
        launch: &Launch, generation: &str,
    ) -> HubResult<()> {
        let project = plan.project.to_str().ok_or_else(denied)?;
        let cwd = plan.plan.cwd.as_deref().and_then(Path::to_str).ok_or_else(denied)?;
        if coordinator.project != plan.project || launch.project != plan.project || (plan.direct && !coordinator.host) {
            return Err(denied());
        }
        self.db.board(|b| {
            let origin = authority(b, coordinator, &req.parent)?;
            let task = if let Some(id) = &req.task_id {
                let task = b.task(id)?.ok_or(HubError::NotFound("task"))?;
                if task.workspace != project {
                    return Err(denied());
                }
                self.require_plan_task(b, &task, &jgt_core::Actor::Coordinator { session: req.parent.clone() })?;
                if self.plans_required()? && (task.run_id.as_ref() != Some(&plan.run)
                    || (req.skill == "coder" && task.status != jgt_core::TaskStatus::Working))
                {
                    return Err(HubError::Conflict("task or run changed before dispatch".into()));
                }
                if task.archived || (plan.direct && req.skill == "coder" && task.status != jgt_core::TaskStatus::Working) {
                    return Err(denied());
                }
                if plan.direct && req.skill == "reviewer" && (task.status != jgt_core::TaskStatus::Review
                    || task.review_result.is_some() || req.review_round != Some(task.review_rounds + 1))
                {
                    return Err(denied());
                }
                board::ensure_task_can_run(&task)?;
                Some(task)
            } else { None };
            b.check_worker_capacity(&req.parent, &req.skill, &req.session_id, None)?;
            let prior = if let Some(worker) = &req.resume_worker {
                let record = jgt_core::coder_resume::load(&self.data_dir, &req.session_id).map_err(|_| denied())?;
                if plan.continuation.as_ref() != Some(&record) {
                    return Err(denied());
                }
                if plan.direct {
                    b.validate_resume(&launch.project, &req.skill, &req.session_id, worker, &record, None)?;
                    None
                } else {
                    Some(b.reserve_coder_resume(launch, worker, &record)?)
                }
            } else if plan.direct {
                if b.c.query_row("SELECT EXISTS(SELECT 1 FROM sessions WHERE external_id=?1)
                    OR EXISTS(SELECT 1 FROM sandbox_launches WHERE external_id=?1)
                    OR EXISTS(SELECT 1 FROM worker_dispatches WHERE worker=?1 AND failed IS NULL)",
                    [&req.session_id], |r| r.get::<_, bool>(0))?
                {
                    return Err(denied());
                }
                None
            } else {
                let review_task = req.task_id.as_deref().filter(|_| req.skill == "reviewer");
                b.reserve_worker(launch, review_task, req.review_round)?;
                None
            };
            let (conversation, turn) = origin.unzip();
            b.c.execute("INSERT INTO worker_conversation_origins
                (launch_id,worker_external_id,coordinator_id,conversation_id,turn_id)
                VALUES (?1,?2,?3,COALESCE(?4,''),COALESCE(?5,0))",
                params![launch.id,req.session_id,req.parent,conversation,turn])?;
            b.c.execute("INSERT INTO worker_dispatches
                (generation,launch,project,worker,role,coordinator,authority,conversation,turn,direct,
                 continuation,prior,task,task_version,cycle,review_round,snapshot,run,cwd,created,owner,
                 resume_thread,supervisor_pid,supervisor_start)
                VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,
                CASE WHEN ?13 IS NOT NULL THEN COALESCE((SELECT cycle FROM task_review_cycles WHERE task_id=?13),1) END,
                ?15,?16,?17,?18,?19,?20,?21,?22,?23)",
                params![generation, launch.id, project, req.session_id, req.skill, req.parent,
                    coordinator.id, conversation, turn, plan.direct, req.resume_worker, prior,
                    task.as_ref().map(|t| &t.id), task.as_ref().map(|t| t.updated_at),
                    task.as_ref().map(|t| t.review_rounds + 1), task.as_ref().map(|t| t.snapshot_round()),
                    plan.run, cwd, now_ms(), self.supervision, plan.continuation.as_ref().map(|r| &r.thread),
                    std::process::id(), procs::start_time(i64::from(std::process::id()))])?;
            Ok(())
        })
    }

    fn rollback_dispatch(&self, launch: &str, phase: &str) -> HubResult<()> {
        self.db.board(|b| {
            let changed = b.c.execute("UPDATE worker_dispatches SET failed=?2, phase=?3
                WHERE launch=?1 AND runner_pid IS NULL AND registered IS NULL AND failed IS NULL",
                params![launch, now_ms(), phase])?;
            if changed != 1 { return Err(denied()); }
            b.c.execute("DELETE FROM worker_conversation_origins WHERE launch_id=?1", [launch])?;
            let removed = b.c.execute("DELETE FROM sandbox_launches WHERE id=?1 AND retired=0
                AND (session_id IS NULL OR reported=1)", [launch])?;
            if removed == 1 {
                b.c.execute("UPDATE sandbox_launches SET retired=0
                    WHERE id=(SELECT prior FROM worker_dispatches WHERE launch=?1)
                    AND NOT EXISTS(SELECT 1 FROM sandbox_launches newer
                        WHERE newer.external_id=sandbox_launches.external_id AND newer.rowid>sandbox_launches.rowid)
                    AND NOT EXISTS(SELECT 1 FROM worker_dispatches newer JOIN worker_dispatches old
                        ON old.launch=?1 WHERE newer.worker=old.worker AND newer.rowid>old.rowid)
                    AND EXISTS(SELECT 1 FROM sessions WHERE id=sandbox_launches.session_id AND status='disconnected')",
                    [launch])?;
            }
            Ok(())
        })
    }

    pub(super) fn spawn_worker(
        self: &Arc<Self>, req: &WorkerStartRequest, mut prepared: WorkerStartPlan,
    ) -> HubResult<WorkerStartResponse> {
        let coordinator = sandbox_token::launch(&self.data_dir, &req.token).ok_or_else(denied)?;
        let role = if prepared.direct { "reporter" } else { &req.skill };
        let (token, launch) = sandbox_token::issue_launch(&self.data_dir, &prepared.project,
            Some(role), Some(&req.parent), Some(&req.session_id), !prepared.direct && req.resume_worker.is_some())
            .map_err(|_| denied())?;
        let generation = ulid::Ulid::generate().to_string();
        let grant = sandbox_token::file(&self.data_dir, &token);
        if let Err(e) = self.reserve_dispatch(req, &prepared, &coordinator, &launch, &generation) {
            let _ = std::fs::remove_file(grant);
            return Err(e);
        }
        self.start_reserved(&mut prepared, token, &launch, &generation)?;
        Ok(WorkerStartResponse {
            generation,
            project: prepared.project.to_string_lossy().into_owned(),
            started: jgt_core::team::worker_started_line(&req.skill, &req.session_id, &req.task, &prepared.run),
        })
    }

    fn start_reserved(self: &Arc<Self>, prepared: &mut WorkerStartPlan, token: String, launch: &Launch, generation: &str) -> HubResult<()> {
        let grant = sandbox_token::file(&self.data_dir, &token);
        let key = if prepared.direct { "JGT_WORKER_REPORT" } else { sandbox_token::WORKER_ENV };
        prepared.plan.env.push((key.into(), token));
        if let Err(phase) = self.launch_runner(prepared, generation) {
            let _ = std::fs::remove_file(grant);
            if phase == "supervision_interrupted" {
                return Err(HubError::Internal(anyhow::anyhow!("runner supervision interrupted")));
            }
            let _ = std::fs::remove_file(&prepared.brief_copy);
            self.rollback_dispatch(&launch.id, phase)?;
            return Err(HubError::Internal(anyhow::anyhow!("worker launch failed: {phase}")));
        }
        Ok(())
    }

    fn launch_runner(self: &Arc<Self>, prepared: &mut WorkerStartPlan, generation: &str) -> Result<(), &'static str> {
        let plan = &mut prepared.plan;
        let runner = plan.program.canonicalize().map_err(|_| "runner_unavailable")?;
        if runner.starts_with(&prepared.project) || !runner.is_file()
            || (self.worker_cli.is_none() && runner != plan.program)
            || jgt_core::registry::owning_project(&self.data_dir, &runner).map_err(|_| "runner_untrusted")?.is_some()
        {
            return Err("runner_untrusted");
        }
        plan.program = runner;
        let cwd = plan.cwd.as_ref().ok_or("binding_failed")?;
        if cwd.canonicalize().ok().as_ref() != Some(cwd) || !cwd.starts_with(&prepared.project) {
            return Err("binding_failed");
        }
        if prepared.direct && jgt_core::sandbox::try_is_independent_in(&self.data_dir, cwd).unwrap_or(true) {
            return Err("binding_failed");
        }
        jgt_core::confined::write_private(&prepared.brief_copy, prepared.brief.as_bytes())
            .map_err(|_| "brief_failed")?;
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        let hub = self.clone();
        let id = generation.to_owned();
        let expected = prepared.continuation.clone();
        std::thread::Builder::new().spawn(move || {
            if let Ok((child, pipe)) = receive.recv() {
                hub.observe_runner(&id, child, pipe, expected.as_ref());
            }
        }).map_err(|_| "supervisor_failed")?;
        let (child, pipe) = jgt_core::launch::spawn_runner(plan, generation).map_err(|_| "spawn_failed")?;
        let pid = i64::from(child.id());
        let start = procs::start_time(pid);
        let saved = self.db.board::<_, rusqlite::Error>(|b| b.c.execute(
            "UPDATE worker_dispatches SET runner_pid=?2,runner_start=?3,phase='spawned' WHERE generation=?1",
            params![generation, pid, start]));
        let owned = matches!(saved, Ok(1)) && start.is_some();
        if !owned {
            let _ = pipe.shutdown(std::net::Shutdown::Both);
        }
        if let Err(error) = send.send((child, pipe)) {
            let (mut child, pipe) = error.0;
            drop(pipe);
            let _ = child.wait();
            return Err("supervision_interrupted");
        }
        if !owned {
            return Err("supervision_interrupted");
        }
        Ok(())
    }

    fn observe_runner(&self, id: &str, mut child: Child, pipe: UnixStream, expected: Option<&jgt_core::coder_resume::CoderResume>) {
        let mut reader = BufReader::new(pipe);
        let mut line = String::new();
        let mut interrupted = false;
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {}
                Err(_) => { interrupted = true; break; }
            }
            let Ok(event) = serde_json::from_str(&line) else { interrupted = true; break; };
            match self.observe_phase(id, event, expected) {
                Ok(PhaseAction::Refuse) => break,
                Ok(PhaseAction::Acknowledge) => {}
                Err(_) => { interrupted = true; break; }
            }
            if reader.get_mut().write_all(&[1]).is_err() {
                interrupted = true;
                break;
            }
        }
        drop(reader);
        let _ = self.db.board::<_, rusqlite::Error>(|b| b.c.execute(
            "UPDATE worker_dispatches SET failure='supervision_interrupted'
             WHERE generation=?1 AND (?2 OR phase IN ('starting','harness_spawned','registration_refused','registration_unconfirmed'))",
            params![id, interrupted]));
        let status = child.wait().ok().map(|s| s.into_raw());
        let _ = self.db.board::<_, rusqlite::Error>(|b| b.c.execute(
            "UPDATE worker_dispatches SET runner_status=?2,exited=?3,
             failure=CASE WHEN ?4 THEN 'supervision_interrupted' ELSE failure END
             WHERE generation=?1 AND owner=?5 AND runner_pid=?6 AND exited IS NULL",
            params![id, status, status.map(|_| now_ms()), interrupted || status.is_none(), self.supervision, child.id()]));
    }

    fn check_execution(&self, b: &Board<'_>, id: &str, expected: Option<&jgt_core::coder_resume::CoderResume>) -> HubResult<()> {
        let (parent, project, task, turn, origin, direct, role, worker, continuation) = b.c.query_row(
            "SELECT coordinator, project, task, turn, authority, direct, role, worker, continuation FROM worker_dispatches d
             WHERE generation=?1 AND phase='wrapping' AND (direct=1 OR EXISTS(
                 SELECT 1 FROM sandbox_launches l WHERE l.id=d.launch AND l.external_id=d.worker AND l.retired=0
                    AND l.session_id IS d.continuation AND (d.continuation IS NULL OR l.reported=1)))
             AND EXISTS(SELECT 1 FROM worker_conversation_origins o WHERE o.launch_id=d.launch
                 AND o.rowid=(SELECT MAX(rowid) FROM worker_conversation_origins WHERE worker_external_id=d.worker))",
            [id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<i64>>(3)?, r.get::<_, String>(4)?, r.get::<_, bool>(5)?, r.get::<_, String>(6)?,
                r.get::<_, String>(7)?, r.get::<_, Option<String>>(8)?))).optional()?.ok_or_else(denied)?;
        b.check_worker_capacity(&parent, &role, &worker, Some(id))?;
        if expected.is_none() && continuation.is_some() && origin != "reconnect" {
            return Err(denied());
        }
        if let Some(expected) = expected {
            let session = continuation.as_deref().ok_or_else(denied)?;
            let record = jgt_core::coder_resume::load(&self.data_dir, &worker).map_err(|_| denied())?;
            if &record != expected || record.task != task || record.coordinator != parent {
                return Err(denied());
            }
            b.validate_resume(Path::new(&project), &role, &worker, session, &record, Some(id))?;
        }
        if !b.current_parent(Some(&parent), Some(&project))? { return Err(denied()); }
        if origin == "reconnect" {
            let session = continuation.as_deref().ok_or_else(denied)?;
            let current = b.disconnected_worker(session, &parent, &role, &worker)?;
            if current.pid.is_some_and(|pid| procs::is_alive(pid, current.pid_start))
                || direct != current.sandbox_project.is_none()
                || current.sandbox_project.as_ref().is_some_and(|p| p != &project)
            {
                return Err(denied());
            }
        } else if let Some(turn) = turn {
            if !b.conversation_executor(&origin)?.is_some_and(|(_, active, owner)| active == turn && owner == parent) {
                return Err(denied());
            }
        } else if !b.launch_session(&origin)?.is_some_and(|s| s.id == parent && s.status.is_connected()) {
            return Err(denied());
        }
        if direct && (jgt_core::sandbox::try_is_independent_in(&self.data_dir, Path::new(&project)).unwrap_or(true)
            || jgt_core::registry::independent_only(&self.data_dir).unwrap_or(true)
            || b.c.query_row("SELECT EXISTS(SELECT 1 FROM sandbox_launches WHERE external_id=?1 AND retired=0)",
                [&worker], |r| r.get::<_, bool>(0))?)
        {
            return Err(denied());
        }
        if let Some(task) = task {
            let task = b.task(&task)?.ok_or_else(denied)?;
            self.require_plan_task(b, &task, &jgt_core::Actor::Coordinator { session: parent })?;
            board::ensure_task_can_run(&task)?;
            if task.archived || task.workspace != project
                || (role == "reviewer" && (task.review_result.is_some() || task.status != jgt_core::TaskStatus::Review))
                || (role == "coder" && (direct || continuation.is_some() || self.plans_required()?)
                    && task.status != jgt_core::TaskStatus::Working)
                || (role == "git-coder" && continuation.is_some()
                    && task.status != jgt_core::TaskStatus::Review && !task.status.is_git_stage())
            {
                return Err(denied());
            }
            let current: bool = b.c.query_row("SELECT snapshot=?2 AND review_round=?3
                AND cycle=COALESCE((SELECT cycle FROM task_review_cycles WHERE task_id=d.task),1)
                AND (?4=0 OR run IS ?5) FROM worker_dispatches d WHERE generation=?1",
                params![id, task.snapshot_round(), task.review_rounds+1, self.plans_required()? || continuation.is_some(), task.run_id],
                |r| r.get(0))?;
            if !current { return Err(denied()); }
        }
        Ok(())
    }

    fn refuse_execution(&self, b: &Board<'_>, id: &str) -> HubResult<PhaseAction> {
        let updated = b.c.execute("UPDATE worker_dispatches SET phase='execution_refused',failure='execution_refused'
            WHERE generation=?1 AND owner=?2 AND phase='wrapping' AND runner_start IS NOT NULL
            AND exited IS NULL AND failure IS NULL AND harness_pid IS NULL AND registered IS NULL",
            params![id, self.supervision])?;
        if updated != 1 { return Err(denied()); }
        b.c.execute("INSERT INTO dispatch_phases VALUES (?1,'execution_refused',?2)", params![id, now_ms()])?;
        Ok(PhaseAction::Refuse)
    }

    fn observe_phase(&self, id: &str, event: RunnerObservation, expected: Option<&jgt_core::coder_resume::CoderResume>) -> HubResult<PhaseAction> {
        use RunnerObservation::*;
        let mut pid = None;
        let mut status = None;
        let phase = match event {
            Entry => "entered",
            Binding => "binding",
            Wrapping => "wrapping",
            Starting => "starting",
            Spawned(child) => { pid = Some(i64::from(child)); "harness_spawned" }
            StartFailed => "start_failed",
            RegistrationRefused => "registration_refused",
            RegistrationUnconfirmed => "registration_unconfirmed",
            WaitFailed => "wait_failed",
            Waited(raw) => { status = Some(raw); "waited" }
            Descendants => "descendants",
            Finished => "finished",
        };
        self.db.board(|b| {
            if phase == "starting" {
                match self.check_execution(b, id, expected) {
                    Ok(()) => {}
                    Err(error @ HubError::Internal(_)) => return Err(error),
                    Err(_) => return self.refuse_execution(b, id),
                }
            }
            let updated = b.c.execute("UPDATE worker_dispatches SET phase=?2,
                failure=CASE WHEN ?2='start_failed' THEN phase WHEN ?2 IN ('wait_failed','descendants') THEN ?2 ELSE failure END,
                registration_refused=CASE WHEN ?2='registration_refused' THEN ?7 ELSE registration_refused END,
                harness_pid=COALESCE(?3,harness_pid),harness_start=COALESCE(?4,harness_start),
                harness_status=COALESCE(?5,harness_status)
                WHERE generation=?1 AND owner=?6 AND runner_start IS NOT NULL AND exited IS NULL",
                params![id, phase, pid, pid.and_then(procs::start_time), status, self.supervision, now_ms()])?;
            if updated != 1 { return Err(denied()); }
            b.c.execute("INSERT INTO dispatch_phases VALUES (?1,?2,?3)", params![id, phase, now_ms()])?;
            Ok(PhaseAction::Acknowledge)
        })
    }
}

impl Hub {
    pub(crate) fn dispatch_diagnostic(
        &self, origin: &Launch, parent: &str, query: &DispatchQuery,
    ) -> HubResult<DispatchDiagnostic> {
        if !origin.host && !origin.supervisor {
            return Err(denied());
        }
        let diagnostic = self.inspect_dispatch(&origin.project, parent, query, Some(origin))?;
        self.db.board(|b| authority(b, origin, parent))?;
        Ok(diagnostic)
    }

    pub(crate) fn terminal_dispatch(&self, peer: i64, query: &DispatchQuery) -> HubResult<DispatchDiagnostic> {
        let (parent, conversation, project) = {
            let attachments = self.terminal_attachments.lock().unwrap_or_else(|e| e.into_inner());
            let grant = attachments.get(&peer).ok_or_else(denied)?;
            (grant.session.clone(), grant.conversation.clone(), grant.workspace.clone())
        };
        if !self.has_terminal_attachment(peer, &parent, &conversation) {
            return Err(denied());
        }
        let diagnostic = self.inspect_dispatch(Path::new(&project), &parent, query, None)?;
        if !self.has_terminal_attachment(peer, &parent, &conversation) {
            return Err(denied());
        }
        Ok(diagnostic)
    }

    fn inspect_dispatch(
        &self, root: &Path, parent: &str, query: &DispatchQuery, origin: Option<&Launch>,
    ) -> HubResult<DispatchDiagnostic> {
        if !safe_worker_id(&query.worker) || query.generation.as_deref().is_some_and(|id| !safe_worker_id(id)) {
            return Err(denied());
        }
        let project = root.to_str().ok_or_else(denied)?;
        let (mut result, owner) = self.db.board(|b| {
            if let Some(origin) = origin {
                authority(b, origin, parent)?;
            } else if !b.current_parent(Some(parent), Some(project))? {
                return Err(denied());
            }
            let selected = b.c.query_row(
                "SELECT d.*,s.status AS session_status,
                 CASE WHEN l.retired=1 THEN 'retired' WHEN l.reported=1 THEN 'resume_pending'
                 WHEN l.session_id IS NOT NULL THEN 'bound' WHEN l.id IS NOT NULL THEN 'reserved'
                 WHEN d.direct=1 AND d.exited IS NOT NULL THEN 'retired'
                 WHEN o.launch_id IS NOT NULL AND d.direct=1 THEN 'reporter' ELSE 'absent' END AS reservation
                 FROM worker_dispatches d LEFT JOIN sessions s ON s.id=d.session
                 LEFT JOIN sandbox_launches l ON l.id=d.launch
                 LEFT JOIN worker_conversation_origins o ON o.launch_id=d.launch
                    AND o.rowid=(SELECT MAX(rowid) FROM worker_conversation_origins WHERE worker_external_id=d.worker)
                 WHERE d.worker=?1 AND d.project=?2 AND (?3 IS NULL OR d.generation=?3)
                 ORDER BY d.rowid DESC LIMIT 1",
                params![query.worker, project, query.generation], |r| Ok((DispatchDiagnostic {
                    generation: r.get("generation")?, worker: r.get("worker")?, role: r.get("role")?,
                    coordinator: r.get("coordinator")?, conversation: r.get("conversation")?, turn: r.get("turn")?,
                    direct: r.get("direct")?, continuation: r.get("continuation")?,
                    task: r.get("task")?, task_version: r.get("task_version")?, cycle: r.get("cycle")?,
                    review_round: r.get("review_round")?, snapshot: r.get("snapshot")?,
                    run: r.get::<_, Option<String>>("run")?.filter(|run| !run.is_empty()),
                    created: r.get("created")?, phase: r.get("phase")?, failure: r.get("failure")?,
                    supervisor_pid: r.get("supervisor_pid")?, supervisor_start: r.get("supervisor_start")?,
                    runner_pid: r.get("runner_pid")?, runner_start: r.get("runner_start")?,
                    harness_pid: r.get("harness_pid")?, harness_start: r.get("harness_start")?,
                    harness_status: r.get("harness_status")?, runner_status: r.get("runner_status")?,
                    failed: r.get("failed")?, exited: r.get("exited")?, registered: r.get("registered")?,
                    registration_refused: r.get("registration_refused")?, reservation: r.get("reservation")?,
                    session: r.get("session")?, session_status: r.get("session_status")?,
                    ..Default::default()
                }, r.get::<_, String>("owner")?))).optional()?;
            let Some((mut result, owner)) = selected else {
                if query.generation.is_some() { return Err(HubError::NotFound("dispatch")); }
                return Ok((legacy(b, project, &query.worker)?, String::new()));
            };
            let mut phases = b.c.prepare("SELECT phase,observed FROM dispatch_phases WHERE generation=?1 ORDER BY rowid")?;
            result.phases = phases.query_map([&result.generation], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            if let Some(task) = &result.task {
                result.board = board_accounting(b, task, &result)?;
                let current = b.c.query_row("SELECT EXISTS(SELECT 1 FROM tasks t WHERE t.id=?1 AND t.workspace=?2
                    AND t.archived=0 AND t.review_rounds+1=?3 AND t.run_id=?4
                    AND COALESCE((SELECT cycle FROM task_review_cycles WHERE task_id=t.id),1)=?5)",
                    params![task, project, result.review_round, result.run, result.cycle], |r| r.get::<_, bool>(0))?;
                if !current || b.task(task)?.is_none_or(|t| Some(t.snapshot_round()) != result.snapshot) {
                    result.blockers.push("task, run or review generation changed".into());
                }
            }
            if result.coordinator.as_deref() != Some(parent) {
                result.blockers.push("Coordinator ownership changed".into());
            }
            Ok((result, owner))
        })?;
        if result.generation.is_some() {
            result.run_events = run_accounting(root, &result);
            classify(&mut result, owner == self.supervision);
        }
        Ok(result)
    }
}

fn legacy(b: &Board<'_>, project: &str, worker: &str) -> HubResult<DispatchDiagnostic> {
    let mut result = DispatchDiagnostic {
        worker: worker.into(), phase: "unknown".into(), reservation: "unknown".into(),
        blockers: vec!["legacy evidence cannot establish start, process ownership, termination or external effects".into()],
        ..Default::default()
    };
    let found = b.c.query_row(
        "SELECT p.id,s.id,s.status,s.role,l.retired FROM sessions s
         JOIN sessions p ON p.id=s.parent_id AND p.role='coordinator'
         LEFT JOIN sandbox_launches l ON l.session_id=s.id AND l.external_id=s.external_id
         WHERE s.external_id=?1 AND COALESCE(p.sandbox_project,p.cwd)=?2
         AND (s.sandbox_project IS NULL OR s.sandbox_project=?2) ORDER BY l.rowid DESC LIMIT 1",
        params![worker,project], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get::<_, Option<String>>(3)?,r.get::<_, Option<bool>>(4)?))).optional()?;
    if let Some((parent,id,status,role,retired)) = found {
        result.coordinator = parent;
        result.session = id;
        result.session_status = status;
        result.role = role.filter(|role: &String| jgt_core::team::WORKER_SKILLS.contains(&role.as_str()));
        if let Some(retired) = retired {
            result.reservation = if retired { "retired" } else { "bound" }.into();
        }
        return Ok(result);
    }
    let origin = b.c.query_row(
        "SELECT p.id,l.retired FROM worker_conversation_origins o JOIN sessions p ON p.id=o.coordinator_id
         LEFT JOIN sandbox_launches l ON l.id=o.launch_id AND l.external_id=?1
         WHERE o.worker_external_id=?1 AND COALESCE(p.sandbox_project,p.cwd)=?2 ORDER BY o.rowid DESC LIMIT 1",
        params![worker,project], |r| Ok((r.get(0)?,r.get::<_, Option<bool>>(1)?))).optional()?;
    if let Some((parent, retired)) = origin {
        result.coordinator = parent;
        if let Some(retired) = retired {
            result.reservation = if retired { "retired" } else { "reserved" }.into();
        }
        return Ok(result);
    }
    let task = b.c.query_row(
        "SELECT e.task_id FROM (SELECT task_id,kind,meta FROM task_events ORDER BY id DESC LIMIT 256) e
         JOIN tasks t ON t.id=e.task_id WHERE t.workspace=?2 AND e.kind='worker_started'
         AND json_valid(e.meta) AND json_extract(e.meta,'$.worker')=?1 LIMIT 1",
        params![worker,project], |r| r.get::<_, String>(0)).optional()?.ok_or(HubError::NotFound("dispatch"))?;
    result.task = Some(task);
    result.board.incomplete = true;
    Ok(result)
}

fn board_accounting(b: &Board<'_>, task: &str, result: &DispatchDiagnostic) -> rusqlite::Result<WorkerAccounting> {
    let mut events = b.c.prepare("SELECT id,kind FROM task_events WHERE task_id=?1
        AND kind IN ('worker_started','worker_finished') AND json_valid(meta)
        AND json_extract(meta,'$.generation')=?2 AND json_extract(meta,'$.worker')=?3
        AND json_extract(meta,'$.skill')=?4 ORDER BY id LIMIT 17")?;
    let mut accounting = WorkerAccounting::default();
    let mut rows = events.query(params![task, result.generation, result.worker, result.role])?;
    while let Some(row) = rows.next()? {
        if row.get::<_, String>(1)? == "worker_started" {
            accounting.starts.push(row.get(0)?);
        } else {
            accounting.finishes.push(row.get(0)?);
        }
    }
    accounting.incomplete = accounting.starts.len() + accounting.finishes.len() > 16;
    Ok(accounting)
}

fn run_accounting(project: &Path, result: &DispatchDiagnostic) -> WorkerAccounting {
    let mut accounting = WorkerAccounting::default();
    let Some(run) = &result.run else {
        accounting.incomplete = true;
        return accounting;
    };
    let path = Path::new(".team/runs").join(run).join("events.jsonl");
    let Ok(events) = jgt_core::confined::read(project, &path, 16 * 1024 * 1024) else {
        accounting.incomplete = true;
        return accounting;
    };
    for (line, text) in events.lines().enumerate() {
        let Ok(event) = serde_json::from_str::<serde_json::Value>(text) else {
            accounting.incomplete = true;
            continue;
        };
        if event["generation"].as_str() != result.generation.as_deref()
            || event["worker"].as_str() != Some(&result.worker) || event["skill"].as_str() != result.role.as_deref()
        {
            continue;
        }
        if accounting.starts.len() + accounting.finishes.len() >= 16 {
            accounting.incomplete = true;
            break;
        }
        match event["event"].as_str() {
            Some("worker_started") => accounting.starts.push(line as i64 + 1),
            Some("worker_finished") => accounting.finishes.push(line as i64 + 1),
            _ => {}
        }
    }
    accounting
}

fn reused(pid: Option<i64>, start: Option<i64>) -> bool {
    matches!((pid.and_then(procs::start_time), start), (Some(actual), Some(expected)) if actual != expected)
}

fn matched(events: &WorkerAccounting) -> bool {
    !events.incomplete && events.starts.len() == 1 && events.finishes.len() == 1 && events.starts[0] < events.finishes[0]
}

fn classify(d: &mut DispatchDiagnostic, same_owner: bool) {
    use DispatchDisposition::*;
    if d.failed.is_some() && d.runner_pid.is_none() && d.registered.is_none() {
        d.disposition = PreStartFailure;
        d.blockers.push("synchronous host failure before runner spawn".into());
        return;
    }
    d.group_live = d.runner_pid.and_then(|pid| procs::group_has_live_members(pid).ok());
    if reused(d.runner_pid, d.runner_start) || reused(d.harness_pid, d.harness_start) {
        d.disposition = ProcessIdentityChanged;
        d.blockers.push("PID reused".into());
    } else if d.failure.as_deref() == Some("supervision_interrupted") {
        d.disposition = Interrupted;
        d.blockers.push("host observation channel or wait failed".into());
    } else if d.exited.is_none() && !same_owner {
        d.disposition = Interrupted;
        d.blockers.push("supervisor restarted without a recorded exit".into());
    } else if d.exited.is_none() && d.runner_pid.zip(d.runner_start).is_some_and(|(pid,start)| procs::is_alive(pid, Some(start))) {
        d.disposition = Running;
        d.blockers.push("runner still active".into());
    } else if d.phase == "finished" && d.runner_status == Some(0) && d.harness_status == Some(0)
        && d.runner_start.is_some() && d.harness_start.is_some()
        && d.registered.is_some() && d.registration_refused.is_none() && d.group_live == Some(false)
    {
        d.disposition = Completed;
        d.blockers.push("runner completed, detached descendants cannot be excluded".into());
    } else if d.phase == "execution_refused" && d.failure.as_deref() == Some("execution_refused")
        && d.exited.is_some() && d.runner_status.is_some() && d.runner_start.is_some()
        && d.harness_pid.is_none() && d.registered.is_none() && d.group_live == Some(false)
    {
        d.disposition = PreStartFailure;
        d.blockers.push("host withheld permission to start the harness".into());
    } else if d.phase == "start_failed" && d.runner_status.is_some() && d.harness_pid.is_none()
        && d.registered.is_none() && d.group_live == Some(false)
    {
        d.disposition = PreStartFailure;
        d.blockers.push("trusted runner failed before child spawn".into());
    } else {
        d.disposition = Indeterminate;
        d.blockers.push("incomplete process, registration or exit evidence".into());
    }
    if d.phase == "descendants" || d.group_live != Some(false) || d.harness_status.is_none() && d.harness_pid.is_some() {
        d.blockers.push("descendant ownership unresolved".into());
    }
    if d.reservation != "retired" {
        d.blockers.push("grant retirement unproven".into());
    }
    if d.session_status.is_none() || d.registered.is_none() {
        d.blockers.push("session evidence incomplete".into());
    }
    if (d.task.is_some() && !matched(&d.board)) || !matched(&d.run_events) {
        d.blockers.push("missing, duplicate or out-of-order projections".into());
    }
    if !matches!(d.disposition, PreStartFailure) || d.role.as_deref() == Some("git-coder") {
        d.blockers.push("Git or provider effects cannot be excluded".into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_or_reused_process_identity_is_never_completion() {
        let pid = i64::from(std::process::id());
        let start = procs::start_time(pid).unwrap();
        let mut result = DispatchDiagnostic {
            role: Some("git-coder".into()), phase: "entered".into(), runner_pid: Some(pid),
            runner_start: Some(start + 1), ..Default::default()
        };
        classify(&mut result, true);
        assert!(matches!(result.disposition, DispatchDisposition::ProcessIdentityChanged));
        assert!(result.blockers.iter().any(|reason| reason.contains("provider")));
        result.runner_start = None;
        classify(&mut result, true);
        assert!(matches!(result.disposition, DispatchDisposition::Indeterminate));
        result.runner_pid = None;
        result.created = Some(1);
        result.board.starts.push(1);
        classify(&mut result, false);
        assert!(matches!(result.disposition, DispatchDisposition::Interrupted));
        assert!(result.blockers.iter().any(|reason| reason.contains("projections")));
    }

    #[test]
    fn accounting_preserves_late_and_duplicate_starts_per_generation() {
        let root = std::env::temp_dir().join(format!("dispatch-run-{}", ulid::Ulid::generate()));
        let dir = root.join(".team/runs/check");
        std::fs::create_dir_all(&dir).unwrap();
        let d = DispatchDiagnostic {
            generation: Some("second".into()), role: Some("coder".into()), worker: "w".into(),
            run: Some("check".into()), ..Default::default()
        };
        assert!(run_accounting(&root, &d).incomplete);
        std::fs::write(dir.join("events.jsonl"), r#"{"event":"worker_started","worker":"w","skill":"coder","generation":"first"}
{"event":"worker_finished","worker":"w","skill":"coder","generation":"second"}
{"event":"worker_started","worker":"w","skill":"coder","generation":"second"}
{"event":"worker_started","worker":"w","skill":"coder","generation":"second"}
"#).unwrap();
        let events = run_accounting(&root, &d);
        assert_eq!(events.starts, [3,4]);
        assert_eq!(events.finishes, [2]);
        assert!(!matched(&events));
        std::fs::remove_dir_all(root).unwrap();
    }
}
