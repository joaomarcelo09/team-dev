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
                // A legacy Coordinator may reconnect directly only in its original project.
                let legacy_resume = launch.supervisor && launch.host && r.role == Some("coordinator")
                    && session.sandbox_project.as_deref() == launch.project.to_str();
                if launch.external_id.as_deref() != Some(r.external_id)
                    || session.status == SessionStatus::Ended
                    || session.role.as_deref() != r.role
                    || session.parent_id.as_deref() != r.parent_id
                    || (session.sandbox_project.as_deref() != r.sandbox_project && !entering_own_sandbox && !legacy_resume)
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

    /// Atomically reserve a replacement grant for an existing finished coder.
    pub fn reserve_coder_resume(&self, launch: &Launch, worker_id: &str, record: &jgt_core::coder_resume::CoderResume) -> HubResult<String> {
        let denied = || HubError::Conflict("coder continuation is no longer available".into());
        let lookup = |id: &str| self.c.query_row(&format!("SELECT {SESSION_COLUMNS} FROM sessions s WHERE s.id=?1"), [id], session_from_row).optional();
        let worker = lookup(worker_id)?.ok_or_else(denied)?;
        let parent = lookup(&record.coordinator)?.ok_or_else(denied)?;
        let task = match &record.task {
            Some(id) => Some(self.task(id)?.ok_or_else(denied)?),
            None => None,
        };
        let history = match task.as_ref() {
            Some(task) if record.needs_task_history() => self.events(&task.id)?,
            _ => Vec::new(),
        };
        if !parent.status.is_connected() || !self.current_parent(Some(&parent.id), launch.project.to_str())?
            || !record.matches(&parent, &worker, task.as_ref(), &launch.project, &record.worktree, &record.run, &history)
            || launch.external_id.as_deref() != Some(worker.external_id.as_str())
            || launch.role.as_deref() != worker.role.as_deref() {
            return Err(denied());
        }
        let old: String = self.c.query_row(
            "SELECT id FROM sandbox_launches WHERE session_id=?1 AND retired=0 AND reported=0",
            [worker_id], |row| row.get(0)).optional()?.ok_or_else(denied)?;
        self.c.execute("UPDATE sandbox_launches SET retired=1 WHERE id=?1", [&old])?;
        self.c.execute("INSERT INTO sandbox_launches(id,external_id,session_id,reported) VALUES(?1,?2,?3,1)",
            params![launch.id, worker.external_id, worker_id])?;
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
            AND (l.task_id IS NULL OR EXISTS(SELECT 1 FROM tasks t WHERE t.id=l.task_id AND t.status='review'
                AND t.archived=0 AND t.review_rounds+1=l.review_round
                AND s.parent_id=(SELECT id FROM sessions WHERE cwd=t.workspace AND role='coordinator'
                    AND status!='ended' ORDER BY created_at DESC, id DESC LIMIT 1)))"), [launch], session_from_row).optional()
    }
}
