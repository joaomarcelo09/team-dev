//! Host-issued launches and their one-time association with registered sessions.
use super::{Board, LEGACY_COORDINATOR_HANDOFF, Registration, SESSION_COLUMNS, session_from_row};
use crate::state::{HubError, HubResult};
use jgt_core::{Session, SessionStatus, now_ms, sandbox_token::Launch};
use rusqlite::{OptionalExtension, params};

pub(super) const EXECUTOR_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS conversation_executors (
    launch_id TEXT PRIMARY KEY,
    parent_launch_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    turn_id INTEGER NOT NULL,
    session_id TEXT NOT NULL,
    retired INTEGER NOT NULL DEFAULT 0
);
CREATE UNIQUE INDEX IF NOT EXISTS current_conversation_executor ON conversation_executors(turn_id) WHERE retired=0;
";

pub(super) const SUPERVISOR_SCHEMA: &str =
    "ALTER TABLE sandbox_launches ADD COLUMN supervisor INTEGER NOT NULL DEFAULT 0;";

pub(super) const WORKER_ORIGIN_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS worker_conversation_origins (
    launch_id TEXT PRIMARY KEY,
    worker_external_id TEXT NOT NULL,
    coordinator_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    turn_id INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS worker_conversation_external ON worker_conversation_origins(worker_external_id);
";

pub(crate) const LAUNCH_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS sandbox_launches (
    id TEXT PRIMARY KEY,
    external_id TEXT NOT NULL,
    session_id TEXT,
    task_id TEXT,
    review_round INTEGER,
    retired INTEGER NOT NULL DEFAULT 0,
    reported INTEGER NOT NULL DEFAULT 0
);
CREATE UNIQUE INDEX IF NOT EXISTS current_launch_external ON sandbox_launches(external_id) WHERE retired = 0;
CREATE UNIQUE INDEX IF NOT EXISTS current_launch_session ON sandbox_launches(session_id) WHERE retired = 0;
CREATE TABLE IF NOT EXISTS launch_requests (
    launch_id TEXT NOT NULL, request_id TEXT NOT NULL, issued_at INTEGER NOT NULL,
    PRIMARY KEY(launch_id, request_id)
);
CREATE INDEX IF NOT EXISTS launch_request_expiry ON launch_requests(issued_at);
CREATE TRIGGER IF NOT EXISTS prevent_closed_launch_revival BEFORE UPDATE OF status ON sessions
WHEN NEW.status IN ('idle','active','listening') AND
    (OLD.status='ended' OR (OLD.status='disconnected' AND OLD.role='reviewer'))
    AND EXISTS(SELECT 1 FROM sandbox_launches WHERE session_id=OLD.id AND retired=0)
BEGIN SELECT RAISE(ABORT,'session launch has closed'); END;
CREATE TRIGGER IF NOT EXISTS invalidate_prior_reviews AFTER UPDATE OF status ON tasks
WHEN NEW.status = 'review' AND OLD.status != 'review'
BEGIN UPDATE sandbox_launches SET retired = 1 WHERE task_id = NEW.id; END;
";

fn retired_process(pid: i64, start: i64) -> bool {
    jgt_core::procs::has_exited(pid, Some(start)).ok() == Some(true)
        && jgt_core::procs::start_time(pid).is_none()
}

fn execution_released(row: &rusqlite::Row<'_>) -> rusqlite::Result<bool> {
    if !row.get::<_, bool>(6)? { return Ok(false); }
    let runner: Option<i64> = row.get(2)?;
    let start: Option<i64> = row.get(3)?;
    let Some((pid, start)) = runner.zip(start) else { return Ok(false); };
    if !retired_process(pid, start) { return Ok(false); }
    if let Some(child) = row.get::<_, Option<i64>>(4)? {
        let child_start: Option<i64> = row.get(5)?;
        if !child_start.is_some_and(|time| retired_process(child, time)) { return Ok(false); }
    }
    Ok(jgt_core::procs::group_has_live_members(pid).ok() == Some(false))
}

impl Board<'_> {
    pub fn reserve_conversation_executor(&self, launch: &Launch, parent: &Launch, session: &Session, conversation: &str, turn: i64) -> HubResult<()> {
        let denied = || HubError::Forbidden("executor does not belong to the active coordinator turn".into());
        if !parent.supervisor || launch.supervisor || launch.id == parent.id || launch.executor_parent.as_deref() != Some(parent.id.as_str()) || parent.executor_parent.is_some() || launch.project != parent.project || launch.host != parent.host || launch.harness != parent.harness
            || launch.role.as_deref() != Some(jgt_core::COORDINATOR)
            || parent.role.as_deref() != Some(jgt_core::COORDINATOR)
            || launch.external_id.as_deref() != Some(session.external_id.as_str())
            || launch.parent.is_some() || parent.parent.is_some() || !session.is_coordinator()
        {
            return Err(denied());
        }
        let valid: bool = self.c.query_row("SELECT EXISTS(SELECT 1 FROM sandbox_launches p JOIN sessions s ON s.id=p.session_id JOIN conversations c ON c.id=?3 JOIN conversation_turns t ON t.conversation_id=c.id WHERE p.id=?1 AND p.retired=0 AND p.supervisor=1 AND s.id=?2 AND s.role='coordinator' AND s.status!='ended' AND c.workspace=?4 AND t.id=?5 AND t.claim_owner=p.id AND t.status='running' AND t.interrupted=0 AND NOT EXISTS(SELECT 1 FROM sessions newer WHERE newer.role='coordinator' AND newer.status!='ended' AND COALESCE(newer.sandbox_project,newer.cwd)=c.workspace AND (newer.created_at>s.created_at OR (newer.created_at=s.created_at AND newer.id>s.id))))", params![parent.id,session.id,conversation,launch.project.to_string_lossy(),turn], |row| row.get(0))?;
        if !valid { return Err(denied()); }
        self.c.execute("INSERT INTO conversation_executors (launch_id,parent_launch_id,conversation_id,turn_id,session_id) VALUES (?1,?2,?3,?4,?5)", params![launch.id,parent.id,conversation,turn,session.id])?;
        Ok(())
    }

    pub fn conversation_executor(&self, launch: &str) -> rusqlite::Result<Option<(String, i64, String)>> {
        self.c.query_row("SELECT e.conversation_id,e.turn_id,e.session_id FROM conversation_executors e JOIN sandbox_launches p ON p.id=e.parent_launch_id JOIN sessions s ON s.id=e.session_id JOIN conversations c ON c.id=e.conversation_id JOIN conversation_turns t ON t.id=e.turn_id AND t.conversation_id=c.id WHERE e.launch_id=?1 AND t.claim_owner=p.id AND e.retired=0 AND p.retired=0 AND p.session_id=e.session_id AND s.role='coordinator' AND s.status!='ended' AND t.status='running' AND t.interrupted=0 AND NOT EXISTS(SELECT 1 FROM sessions newer WHERE newer.role='coordinator' AND newer.status!='ended' AND COALESCE(newer.sandbox_project,newer.cwd)=c.workspace AND (newer.created_at>s.created_at OR (newer.created_at=s.created_at AND newer.id>s.id)))", [launch], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?))).optional()
    }

    pub fn is_conversation_executor(&self, launch: &str) -> rusqlite::Result<bool> {
        self.c.query_row("SELECT EXISTS(SELECT 1 FROM conversation_executors WHERE launch_id=?1)", [launch], |row| row.get(0))
    }

    pub(super) fn authorize_registration(
        &self,
        r: &Registration,
        launch: Option<&Launch>,
        previous: Option<&Session>,
    ) -> HubResult<()> {
        let denied = || HubError::Forbidden("registration does not match an active launch".into());
        let reserved: Option<(String, Option<String>)> = self
            .c
            .query_row(
                "SELECT id, session_id FROM sandbox_launches WHERE external_id=?1 AND retired=0",
                [r.external_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let supervisor = launch.is_some_and(|launch| launch.supervisor);
        if let Some(session) = previous.filter(|session| session.uses_workspace_scheduler()) {
            let same_process = session.pid == r.pid && session.pid_start == r.pid_start;
            if (supervisor || !same_process) && !session.process_has_exited().unwrap_or(false) {
                return Err(HubError::Conflict("the existing Coordinator still owns the workspace".into()));
            }
            if !supervisor && session.ended_reason.as_deref() == Some(LEGACY_COORDINATOR_HANDOFF) {
                return Err(denied());
            }
        }
        let Some(launch) = launch else {
            if reserved.is_some() || previous.is_some_and(|s| s.sandbox_project.is_some()) {
                return Err(denied());
            }
            return Ok(());
        };
        if launch.harness.is_some_and(|h| h != r.harness)
            || (r.role == Some("reviewer") && launch.harness.is_none())
            || launch.role.as_deref() != r.role
            || launch.parent.as_deref() != r.parent_id
            || launch
                .external_id
                .as_deref()
                .is_some_and(|id| id != r.external_id)
        {
            return Err(denied());
        }
        if launch.supervisor {
            let owner: Option<String> = self.c.query_row(
                "SELECT id FROM sessions WHERE cwd=?1 AND role='coordinator' AND status!='ended'
                 ORDER BY created_at DESC,id DESC LIMIT 1",
                [launch.project.to_string_lossy()], |row| row.get(0),
            ).optional()?;
            if owner.is_some() && owner.as_deref() != previous.map(|session| session.id.as_str()) {
                return Err(denied());
            }
        }
        if let Some((id, owner)) = &reserved
            && id == &launch.id
        {
            if r.role == Some("reviewer") {
                let valid: bool = self.c.query_row("SELECT EXISTS(SELECT 1 FROM sandbox_launches l
                    JOIN tasks t ON t.id=l.task_id WHERE l.id=?1 AND l.session_id IS NULL AND t.status='review' AND t.review_result IS NULL
                    AND t.workspace=?2 AND t.review_rounds+1=l.review_round AND t.archived=0)",
                    params![id, r.sandbox_project], |row| row.get(0))?;
                if !valid {
                    return Err(denied());
                }
            }
            if owner.as_deref() != previous.map(|s| s.id.as_str())
                || previous.is_some_and(|s| s.status == SessionStatus::Ended)
            {
                return Err(denied());
            }
        } else {
            if r.role == Some("reviewer") {
                return Err(denied());
            }
            let used: bool = self.c.query_row(
                "SELECT EXISTS(SELECT 1 FROM sandbox_launches WHERE id=?1)",
                [&launch.id],
                |row| row.get(0),
            )?;
            if used {
                return Err(denied());
            }
            if launch.resume {
                let session = previous.ok_or_else(denied)?;
                // A host coordinator can be moved into the sandbox for its own project when
                // the team is switched to independent mode. Its host-issued resume grant pins
                // the external ID and project; never move it to another project's sandbox.
                let entering_own_sandbox = session.sandbox_project.is_none()
                    && r.role == Some("coordinator") && !launch.host
                    && r.sandbox_project.is_some()
                    && session.cwd.as_deref().map(jgt_core::team::project_folder) == r.sandbox_project;
                if launch.external_id.as_deref() != Some(r.external_id)
                    || session.status == SessionStatus::Ended
                    || session.role.as_deref() != r.role
                    || session.parent_id.as_deref() != r.parent_id
                    || (session.sandbox_project.as_deref() != r.sandbox_project && !entering_own_sandbox)
                {
                    return Err(denied());
                }
                self.c.execute(
                    "UPDATE sandbox_launches SET retired=1 WHERE session_id=?1",
                    [&session.id],
                )?;
            } else if reserved.is_some() || previous.is_some() {
                return Err(denied());
            }
            self.c.execute(
                "INSERT INTO sandbox_launches(id, external_id, supervisor) VALUES(?1,?2,?3)",
                params![launch.id, r.external_id, launch.supervisor],
            )?;
        }
        if r.role == Some("reviewer") && !self.current_parent(r.parent_id, r.sandbox_project)? {
            return Err(denied());
        }
        Ok(())
    }

    pub fn supervised(&self, session: &str) -> rusqlite::Result<bool> {
        self.c.query_row(
            "SELECT EXISTS(SELECT 1 FROM sandbox_launches WHERE session_id=?1 AND retired=0 AND supervisor=1)",
            [session], |row| row.get(0),
        )
    }

    pub fn current_parent(
        &self,
        parent: Option<&str>,
        project: Option<&str>,
    ) -> rusqlite::Result<bool> {
        self.c.query_row(
            "SELECT COALESCE((SELECT id FROM sessions WHERE role='coordinator'
            AND cwd=?2 AND status!='ended' ORDER BY created_at DESC, id DESC LIMIT 1)=?1,0)",
            params![parent, project],
            |r| r.get(0),
        )
    }

    pub fn reserve_worker(
        &self,
        launch: &Launch,
        task_id: Option<&str>,
        round: Option<i64>,
    ) -> HubResult<()> {
        let project = launch.project.to_str();
        if !self.current_parent(launch.parent.as_deref(), project)? {
            return Err(HubError::Forbidden(
                "Coordinator is no longer current".into(),
            ));
        }
        if launch.role.as_deref() == Some("reviewer") {
            let valid: bool = self.c.query_row(
                "SELECT EXISTS(SELECT 1 FROM tasks WHERE id=?1 AND workspace=?2
                AND status='review' AND archived=0 AND review_result IS NULL AND review_rounds+1=?3)",
                params![task_id, project, round],
                |r| r.get(0),
            )?;
            if !valid {
                return Err(HubError::Conflict(
                    "review launch requires the current task and review round".into(),
                ));
            }
        }
        let count = self.c.execute(
            "INSERT INTO sandbox_launches(id,external_id,task_id,review_round)
            SELECT ?1,?2,?3,?4 WHERE NOT EXISTS(SELECT 1 FROM sessions WHERE external_id=?2)
            AND NOT EXISTS(SELECT 1 FROM sandbox_launches WHERE external_id=?2)",
            params![launch.id, launch.external_id, task_id, round],
        )?;
        if count != 1 {
            return Err(HubError::Conflict("worker launch already used".into()));
        }
        Ok(())
    }

    pub(crate) fn disconnected_worker(&self, id: &str, parent: &str, role: &str, external: &str) -> HubResult<Session> {
        let session = self.c.query_row(&format!("SELECT {SESSION_COLUMNS} FROM sessions s
            WHERE s.id=?1 AND s.parent_id=?2 AND s.role=?3 AND s.external_id=?4 AND s.status='disconnected'"),
            params![id,parent,role,external], session_from_row).optional()?
            .ok_or_else(|| HubError::Conflict("worker changed before reconnect".into()))?;
        Ok(session)
    }

    pub(crate) fn check_worker_capacity(
        &self, parent: &str, role: &str, worker: &str, exclude: Option<&str>,
    ) -> HubResult<()> {
        let mut active = std::collections::HashSet::new();
        let mut coder = false;
        let mut sessions = self.c.prepare(&format!("SELECT {SESSION_COLUMNS} FROM sessions s
            WHERE parent_id=?1 AND archived=0 AND status IN ('idle','active','listening')"))?;
        for row in sessions.query_map([parent], session_from_row)? {
            let session = row?;
            if session.is_worker() && session.pid.is_none_or(|pid| jgt_core::procs::is_alive(pid, session.pid_start)) {
                coder |= session.role.as_deref() == Some("coder");
                active.insert(session.external_id);
            }
        }
        let mut dispatches = self.c.prepare(
            "SELECT worker,role,runner_pid,runner_start,harness_pid,harness_start,
                exited IS NOT NULL AND runner_status IS NOT NULL AND failure IS NOT 'supervision_interrupted'
                AND ((phase='start_failed' AND harness_pid IS NULL AND registered IS NULL)
                    OR (phase='execution_refused' AND failure IS 'execution_refused' AND harness_pid IS NULL AND registered IS NULL)
                    OR (phase='finished' AND runner_status=0 AND failure IS NULL AND harness_status IS NOT NULL AND harness_pid IS NOT NULL AND harness_start IS NOT NULL))
             FROM worker_dispatches d WHERE failed IS NULL AND generation IS NOT ?3
             AND (worker=?1 OR coordinator=?2 OR project=(SELECT cwd FROM sessions WHERE id=?2))
             AND (worker=?1 OR NOT EXISTS(
                SELECT 1 FROM worker_dispatches newer WHERE newer.worker=d.worker AND newer.failed IS NULL
                AND newer.generation IS NOT ?3 AND newer.rowid>d.rowid))")?;
        let mut rows = dispatches.query(params![worker, parent, exclude])?;
        while let Some(row) = rows.next()? {
            if execution_released(row)? { continue; }
            let external: String = row.get(0)?;
            coder |= row.get::<_, String>(1)? == "coder";
            active.insert(external);
        }
        if active.contains(worker) || (role == "coder" && coder)
            || active.len() >= usize::from(jgt_core::config::WIP_LIMIT_RANGE.1)
        {
            return Err(HubError::Conflict("worker limit reached or previous ownership unresolved".into()));
        }
        Ok(())
    }

    pub(crate) fn validate_resume(
        &self, project: &std::path::Path, role: &str, external: &str, worker_id: &str,
        record: &jgt_core::coder_resume::CoderResume, generation: Option<&str>,
    ) -> HubResult<()> {
        let denied = || HubError::Conflict("coder continuation is no longer available".into());
        let lookup = |id: &str| self.c.query_row(&format!("SELECT {SESSION_COLUMNS} FROM sessions s WHERE s.id=?1"), [id], session_from_row).optional();
        let worker = lookup(worker_id)?.ok_or_else(denied)?;
        let parent = lookup(&record.coordinator)?.ok_or_else(denied)?;
        if worker.pid.is_some_and(|pid| jgt_core::procs::is_alive(pid, worker.pid_start)) {
            return Err(denied());
        }
        let mut task = match &record.task {
            Some(id) => Some(self.task(id)?.ok_or_else(denied)?),
            None => None,
        };
        let mut history = match task.as_ref() {
            Some(task) if record.needs_task_history() => self.events(&task.id)?,
            _ => Vec::new(),
        };
        if let (Some(id), Some(task)) = (generation, task.as_mut()) {
            history.retain(|e| e.meta["generation"].as_str() != Some(id));
            if task.current_worker.as_deref() == Some(external) {
                task.current_worker = self.c.query_row(
                    super::OTHER_WORKER,
                    params![task.id, id], |row| row.get(0))?;
            }
        }
        let direct = worker.sandbox_project.is_none();
        let wrong_owner = self.c.query_row(
            "SELECT EXISTS(SELECT 1 FROM sandbox_launches WHERE external_id=?1 AND retired=0 AND ?2)
             OR EXISTS(SELECT 1 FROM worker_dispatches d WHERE d.rowid=(
                SELECT MAX(rowid) FROM worker_dispatches WHERE worker=?1 AND failed IS NULL AND generation IS NOT ?3)
                AND (direct!=?2 OR project!=?4 OR coordinator!=?5 OR role!=?6 OR COALESCE(session,continuation) IS NOT ?7))",
            params![external,direct,generation,project.to_str(),record.coordinator,role,worker_id],
            |r| r.get::<_, bool>(0))?;
        if wrong_owner || worker.sandbox_project.as_deref().is_some_and(|p| Some(p) != project.to_str()) {
            return Err(denied());
        }
        if record.needs_task_history() {
            let previous = self.c.query_row("SELECT generation FROM worker_dispatches
                WHERE worker=?1 AND generation IS NOT ?2 AND failed IS NULL ORDER BY rowid DESC LIMIT 1",
                params![external, generation], |row| row.get::<_, String>(0)).optional()?;
            if let Some(previous) = previous {
                let latest = history.iter().rev().find(|e| e.kind == jgt_core::TaskEventKind::WorkerStarted
                    && e.meta["skill"].as_str() == Some(role));
                if latest.and_then(|e| e.meta["generation"].as_str()) != Some(previous.as_str()) {
                    return Err(denied());
                }
            }
        }
        if !parent.status.is_connected() || !self.current_parent(Some(&parent.id), project.to_str())?
            || !record.matches(&parent, &worker, task.as_ref(), project, &record.worktree, &record.run, &history)
            || external != worker.external_id
            || Some(role) != worker.role.as_deref() {
            return Err(denied());
        }
        Ok(())
    }

    /// Atomically reserve a replacement grant for an existing finished coder.
    pub fn reserve_coder_resume(&self, launch: &Launch, worker_id: &str, record: &jgt_core::coder_resume::CoderResume) -> HubResult<String> {
        let denied = || HubError::Conflict("coder continuation is no longer available".into());
        self.validate_resume(&launch.project, launch.role.as_deref().ok_or_else(denied)?,
            launch.external_id.as_deref().ok_or_else(denied)?, worker_id, record, None)?;
        self.replace_worker_grant(launch, worker_id)
    }

    pub(crate) fn replace_worker_grant(&self, launch: &Launch, worker_id: &str) -> HubResult<String> {
        let denied = || HubError::Conflict("worker grant unavailable".into());
        let old: String = self.c.query_row(
            "SELECT id FROM sandbox_launches WHERE session_id=?1 AND retired=0 AND reported=0 AND external_id=?2
             AND id=COALESCE((SELECT launch FROM worker_dispatches WHERE worker=?2 AND failed IS NULL
                ORDER BY rowid DESC LIMIT 1),id)",
            params![worker_id,launch.external_id], |row| row.get(0)).optional()?.ok_or_else(denied)?;
        self.c.execute("UPDATE sandbox_launches SET retired=1 WHERE id=?1", [&old])?;
        self.c.execute("INSERT INTO sandbox_launches(id,external_id,session_id,reported) VALUES(?1,?2,?3,1)",
            params![launch.id, launch.external_id, worker_id])?;
        Ok(old)
    }

    pub fn record_review_launch(&self, task: &jgt_core::Task, worker: &Session) -> HubResult<()> {
        if task.archived
            || task.review_result.is_some()
            || !self.current_parent(worker.parent_id.as_deref(), Some(&task.workspace))?
        {
            return Err(HubError::Conflict(
                "review round closed or Coordinator replaced".into(),
            ));
        }
        let recorded = self.c.execute(
            "UPDATE sandbox_launches SET reported=1
            WHERE session_id=?1 AND task_id=?2 AND review_round=?3 AND retired=0 AND reported=0",
            params![worker.id, task.id, task.review_rounds + 1],
        )?;
        if recorded != 1 {
            return Err(HubError::Forbidden(
                "review requires an unused launch for this task and round".into(),
            ));
        }
        Ok(())
    }

    pub fn accept_request(&self, launch: &str, request: &str) -> HubResult<()> {
        let denied = || HubError::Forbidden("expired or duplicate launch request".into());
        let (time, nonce) = request.split_once('.').ok_or_else(denied)?;
        let issued: i64 = time.parse().map_err(|_| denied())?;
        let now = now_ms();
        if now.abs_diff(issued) > 60_000
            || nonce.len() != 64
            || !nonce.bytes().all(|c| c.is_ascii_hexdigit())
        {
            return Err(denied());
        }
        self.c.execute(
            "DELETE FROM launch_requests WHERE issued_at < ?1",
            [now - 60_000],
        )?;
        let count = self.c.execute(
            "INSERT OR IGNORE INTO launch_requests VALUES(?1,?2,?3)",
            params![launch, nonce, issued],
        )?;
        if count != 1 {
            return Err(denied());
        }
        Ok(())
    }

    pub fn launch_session(&self, launch: &str) -> rusqlite::Result<Option<Session>> {
        self.c.query_row(&format!("SELECT {SESSION_COLUMNS} FROM sessions s JOIN sandbox_launches l
            ON l.session_id=s.id WHERE l.id=?1 AND l.retired=0 AND s.status!='ended'
            AND (l.reported=0 OR l.task_id IS NOT NULL)
            AND (l.task_id IS NULL OR EXISTS(SELECT 1 FROM tasks t WHERE t.id=l.task_id AND t.status='review'
                AND t.archived=0 AND t.review_rounds+1=l.review_round
                AND s.parent_id=(SELECT id FROM sessions WHERE cwd=t.workspace AND role='coordinator'
                    AND status!='ended' ORDER BY created_at DESC, id DESC LIMIT 1)))"), [launch], session_from_row).optional()
    }
}

pub(super) const DISPATCH_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS worker_dispatches (
    generation TEXT PRIMARY KEY, launch TEXT UNIQUE NOT NULL, project TEXT NOT NULL,
    worker TEXT NOT NULL, role TEXT NOT NULL, coordinator TEXT NOT NULL,
    authority TEXT NOT NULL, conversation TEXT, turn INTEGER, direct INTEGER NOT NULL,
    continuation TEXT, resume_thread TEXT, prior TEXT, task TEXT, task_version INTEGER, cycle INTEGER,
    review_round INTEGER, snapshot INTEGER, run TEXT NOT NULL, cwd TEXT NOT NULL,
    created INTEGER NOT NULL, owner TEXT NOT NULL, phase TEXT NOT NULL DEFAULT 'reserved',
    supervisor_pid INTEGER NOT NULL, supervisor_start INTEGER,
    runner_pid INTEGER, runner_start INTEGER, harness_pid INTEGER, harness_start INTEGER,
    registered INTEGER, session TEXT, harness_status INTEGER, runner_status INTEGER,
    failure TEXT, registration_refused INTEGER,
    exited INTEGER, failed INTEGER
);
CREATE INDEX IF NOT EXISTS worker_dispatch_lookup ON worker_dispatches(worker, project);
CREATE INDEX IF NOT EXISTS dispatch_external ON worker_dispatches(worker);
CREATE TABLE IF NOT EXISTS dispatch_phases (
    generation TEXT NOT NULL REFERENCES worker_dispatches(generation), phase TEXT NOT NULL, observed INTEGER NOT NULL,
    PRIMARY KEY(generation,phase)
);
";

impl Board<'_> {
    pub(super) fn registration_dispatch(
        &self, r: &Registration, launch: Option<&Launch>, owner: Option<&str>,
        peer: Option<i64>, previous: Option<&Session>,
    ) -> HubResult<Option<String>> {
        let denied = || HubError::Forbidden("registration does not own this dispatch".into());
        let dispatch = self.c.query_row(
            "SELECT generation, runner_pid, runner_start, COALESCE(session,continuation),
             role=?2 AND coordinator=?3 AND owner=?4 AND exited IS NULL AND failure IS NULL
             AND phase IN ('starting','harness_spawned','registration_refused','registration_unconfirmed')
             AND ((direct=1 AND ?5 IS NULL AND cwd=?6)
                 OR (direct=0 AND launch=?5 AND project=?7 AND EXISTS(
                     SELECT 1 FROM sandbox_launches l WHERE l.id=d.launch AND retired=0)))
             AND EXISTS(SELECT 1 FROM worker_conversation_origins o WHERE o.launch_id=d.launch
                 AND o.rowid=(SELECT MAX(rowid) FROM worker_conversation_origins WHERE worker_external_id=d.worker))
             FROM worker_dispatches d WHERE worker=?1 AND failed IS NULL ORDER BY rowid DESC LIMIT 1",
            params![r.external_id, r.role, r.parent_id, owner, launch.map(|l| &l.id), r.cwd, r.sandbox_project],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?, row.get::<_, Option<i64>>(2)?,
                row.get::<_, Option<String>>(3)?, row.get::<_, Option<bool>>(4)?))).optional()?;
        let Some((generation, pid, start, session, active)) = dispatch else {
            if let Some(launch) = launch {
                let worker_resume = launch.resume && r.role.is_some_and(|role| !role.is_empty() && role != jgt_core::COORDINATOR);
                if worker_resume || self.c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM worker_dispatches WHERE launch=?1)", [&launch.id], |r| r.get::<_, bool>(0))?
                {
                    return Err(denied());
                }
            }
            return Ok(None);
        };
        let (Some(pid), Some(start)) = (pid, start) else { return Err(denied()); };
        if launch.is_some_and(|l| l.harness != Some(r.harness))
            || active != Some(true) || session.as_deref() != previous.map(|s| s.id.as_str())
            || !jgt_core::procs::is_alive(pid, Some(start))
        {
            return Err(denied());
        }
        if launch.is_none() && !std::iter::successors(peer, |p| jgt_core::procs::parent_pid(*p)).take(128).any(|p| p == pid) {
            return Err(denied());
        }
        Ok(Some(generation))
    }
}

#[cfg(test)]
mod dispatch_migration {
    use crate::db::{Db, SCHEMA_VERSION};
    use rusqlite::Connection;

    #[test]
    fn upgrade_preserves_legacy_origins_without_inventing_dispatches() {
        let dir = std::env::temp_dir().join(format!("dispatch-{}", ulid::Ulid::generate()));
        let path = dir.join("hub.db");
        drop(Db::open(&path).unwrap());
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("DROP TABLE dispatch_phases;
            DROP TABLE worker_dispatches;
            INSERT INTO sandbox_launches(id,external_id) VALUES ('old','legacy');
            INSERT INTO worker_conversation_origins VALUES ('old','legacy','parent','conversation',1);
            CREATE TABLE dispatch_external(id INTEGER);
            PRAGMA user_version=37;").unwrap();
        drop(conn);
        assert!(Db::open(&path).is_err());
        let conn = Connection::open(&path).unwrap();
        assert_eq!(conn.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0)).unwrap(), 37);
        assert_eq!(conn.query_row("SELECT count(*) FROM sqlite_master WHERE name='worker_dispatches'", [],
            |r| r.get::<_, i64>(0)).unwrap(), 0);
        conn.execute_batch("DROP TABLE dispatch_external;").unwrap();
        drop(conn);
        for _ in 0..2 {
            let db = Db::open(&path).unwrap();
            db.board::<_, rusqlite::Error>(|b| {
                assert_eq!(b.c.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?, SCHEMA_VERSION);
                let count: i64 = b.c.query_row("SELECT COUNT(*) FROM worker_dispatches", [], |r| r.get(0))?;
                assert_eq!(count, 0);
                let count: i64 = b.c.query_row("SELECT COUNT(*) FROM worker_conversation_origins o
                    JOIN sandbox_launches l ON l.id=o.launch_id WHERE o.turn_id=1 AND l.session_id IS NULL
                    AND l.task_id IS NULL AND l.retired=0", [], |r| r.get(0))?;
                assert_eq!(count, 1);
                Ok(())
            }).unwrap();
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
