//! SQLite storage. All access goes through one connection behind a mutex; every query is
//! small, and a single-user desktop hub never needs more.

mod launches;
pub(crate) mod conversations;
pub(crate) use launches::LAUNCH_SCHEMA;
pub(crate) use conversations::insert_worker_conversation_message;

use anyhow::Result;
use jgt_core::{
    Actor, Delivery, Direction, Harness, Message, MessageKind, Question, Session, SessionStatus,
    Task, TaskEvent, TaskEventKind, TaskPriority, TaskStatus, config::Git, now_ms, task_key,
};
use rusqlite::{Connection, OptionalExtension, Row, params};
use std::{path::Path, sync::Mutex};

pub(crate) const SCHEMA_VERSION: i64 = 38;
pub(crate) const LEGACY_COORDINATOR_HANDOFF: &str = "handed off to workspace scheduler";

const PIPELINE_ROUNDS_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS task_pipeline_rounds (
    task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    cycle INTEGER NOT NULL CHECK (cycle > 0),
    ordinal INTEGER NOT NULL CHECK (ordinal > 0),
    head TEXT NOT NULL CHECK (length(head) IN (40, 64) AND head NOT GLOB '*[^0-9a-f]*'),
    report_ref INTEGER CHECK (report_ref IS NULL OR report_ref > 0),
    created_at INTEGER NOT NULL,
    report_path TEXT,
    active INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (task_id, cycle, ordinal),
    UNIQUE (task_id, cycle, head)
);
"#;

const REVIEW_BOUNDARY_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS task_review_boundaries (
    task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    cycle INTEGER NOT NULL,
    round INTEGER NOT NULL,
    branch TEXT NOT NULL,
    commit_id TEXT NOT NULL,
    PRIMARY KEY (task_id, cycle, round)
);
"#;

const REVIEW_HISTORY_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS task_review_cycles (
    task_id TEXT PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE,
    cycle INTEGER NOT NULL DEFAULT 1
);
CREATE TABLE IF NOT EXISTS task_review_history (
    task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    cycle INTEGER NOT NULL,
    round INTEGER NOT NULL,
    result TEXT NOT NULL,
    PRIMARY KEY (task_id, cycle, round)
);
"#;

const REVIEW_ROUNDS_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS task_completed_reviews (
    task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    round INTEGER NOT NULL,
    PRIMARY KEY (task_id, round)
);
"#;

const EXECUTION_PLANS_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS execution_plans (
    workspace TEXT NOT NULL,
    run TEXT NOT NULL,
    summary TEXT,
    PRIMARY KEY (workspace, run)
);
CREATE UNIQUE INDEX IF NOT EXISTS active_execution_plan
    ON execution_plans(workspace) WHERE summary IS NULL;
CREATE TABLE IF NOT EXISTS execution_plan_tasks (
    workspace TEXT NOT NULL,
    run TEXT NOT NULL,
    task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    PRIMARY KEY (workspace, run, task_id),
    FOREIGN KEY (workspace, run) REFERENCES execution_plans(workspace, run) ON DELETE CASCADE
);
"#;

pub(crate) const SCHEMA: &str = r#"
CREATE TABLE sessions (
    id              TEXT PRIMARY KEY,
    harness         TEXT NOT NULL,
    external_id     TEXT NOT NULL,
    title           TEXT,
    title_locked    INTEGER NOT NULL DEFAULT 0,
    cwd             TEXT,
    transcript_path TEXT,
    pid             INTEGER,
    pid_start       INTEGER,
    status          TEXT NOT NULL,
    status_text     TEXT,
    listen          INTEGER NOT NULL DEFAULT 0,
    mirror          INTEGER NOT NULL DEFAULT 0,
    archived        INTEGER NOT NULL DEFAULT 0,
    awaiting_reply  INTEGER NOT NULL DEFAULT 0,
    ended_reason    TEXT,
    created_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL,
    last_seen_at    INTEGER NOT NULL,
    role            TEXT,
    parent_id       TEXT,
    sandbox_project TEXT,
    cost_usd        REAL,
    run_secs        INTEGER,
    model           TEXT,
    effort          TEXT,
    tokens_in       INTEGER,
    tokens_out      INTEGER,
    UNIQUE (harness, external_id)
);
CREATE INDEX sessions_pid ON sessions (pid);

CREATE TABLE messages (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id   TEXT NOT NULL REFERENCES sessions (id) ON DELETE CASCADE,
    direction    TEXT NOT NULL,
    kind         TEXT NOT NULL,
    body         TEXT NOT NULL,
    meta         TEXT NOT NULL DEFAULT '{}',
    delivery     TEXT NOT NULL,
    created_at   INTEGER NOT NULL,
    delivered_at INTEGER,
    read_at      INTEGER
);
CREATE INDEX messages_session ON messages (session_id, id);
CREATE INDEX messages_delivery ON messages (session_id, direction, delivery);

CREATE TABLE questions (
    id          TEXT PRIMARY KEY,
    session_id  TEXT NOT NULL REFERENCES sessions (id) ON DELETE CASCADE,
    message_id  INTEGER NOT NULL REFERENCES messages (id) ON DELETE CASCADE,
    kind        TEXT NOT NULL,
    prompt      TEXT NOT NULL,
    options     TEXT NOT NULL DEFAULT '[]',
    answer      TEXT,
    status      TEXT NOT NULL,
    created_at  INTEGER NOT NULL,
    answered_at INTEGER,
    expires_at  INTEGER
);
CREATE INDEX questions_message ON questions (message_id);
"#;

/// The Board (schema 5): tasks, their activity log and the per-workspace key counters. Kept out
/// of `SCHEMA` so older schemas can still be derived from it; `IF NOT EXISTS` makes it safe to
/// run again after a crash, since migrations are not transactional.
pub(crate) const TASKS_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS tasks (
    id            TEXT PRIMARY KEY,
    workspace     TEXT NOT NULL,
    number        INTEGER NOT NULL,
    title         TEXT NOT NULL,
    description   TEXT NOT NULL DEFAULT '',
    details       TEXT,
    status        TEXT NOT NULL,
    position      INTEGER NOT NULL,
    priority      TEXT NOT NULL DEFAULT 'normal',
    waiting       TEXT,
    review_rounds INTEGER NOT NULL DEFAULT 0,
    round_limit   INTEGER NOT NULL DEFAULT 3,
    test_result   TEXT,
    review_result TEXT,
    run_id        TEXT,
    worktree      TEXT,
    parent_id     TEXT REFERENCES tasks (id) ON DELETE SET NULL,
    created_at    INTEGER NOT NULL,
    updated_at    INTEGER NOT NULL,
    done_at       INTEGER,
    archived      INTEGER NOT NULL DEFAULT 0,
    UNIQUE (workspace, number)
);
CREATE INDEX IF NOT EXISTS tasks_board ON tasks (workspace, status, position);

CREATE TABLE IF NOT EXISTS task_merge_bindings (
    task_id         TEXT PRIMARY KEY REFERENCES tasks (id) ON DELETE CASCADE,
    binding_id      TEXT NOT NULL UNIQUE,
    workspace       TEXT NOT NULL,
    task_key        TEXT NOT NULL,
    task_title      TEXT NOT NULL,
    branch          TEXT NOT NULL,
    branch_pattern  TEXT NOT NULL,
    auto_commit     INTEGER NOT NULL,
    auto_push       INTEGER NOT NULL,
    auto_open_pr    INTEGER NOT NULL,
    auto_merge_pr   INTEGER NOT NULL,
    reviewed_tree   TEXT
);
CREATE TABLE IF NOT EXISTS task_used_prs (task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE, number TEXT NOT NULL, PRIMARY KEY (task_id, number));

CREATE TABLE IF NOT EXISTS task_events (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id    TEXT NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
    kind       TEXT NOT NULL,
    actor      TEXT NOT NULL,
    body       TEXT NOT NULL DEFAULT '',
    meta       TEXT NOT NULL DEFAULT '{}',
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS task_events_task ON task_events (task_id, id);

-- Keys are never reused, even after a delete: branches, worktrees and runs are named after them.
CREATE TABLE IF NOT EXISTS task_counters (
    workspace TEXT PRIMARY KEY,
    next      INTEGER NOT NULL
);
"#;

/// Adds display-only task metadata one column at a time so a restart can resume a partial upgrade.
fn ensure_task_display_metadata(conn: &Connection) -> rusqlite::Result<()> {
    let mut stmt = conn.prepare("PRAGMA table_info(tasks)")?;
    let columns = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if !columns.iter().any(|column| column == "pr_url") {
        conn.execute_batch("ALTER TABLE tasks ADD COLUMN pr_url TEXT")?;
    }
    if !columns.iter().any(|column| column == "pipeline_status") {
        conn.execute_batch(
            "ALTER TABLE tasks ADD COLUMN pipeline_status TEXT NOT NULL DEFAULT 'unknown'",
        )?;
    }
    if !columns.iter().any(|column| column == "repository_prs") {
        conn.execute_batch(
            "ALTER TABLE tasks ADD COLUMN repository_prs TEXT NOT NULL DEFAULT '{}'",
        )?;
    }
    Ok(())
}

/// Upgrades from each older schema version, applied in order.
const TASK_DEPENDENCIES_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS task_dependencies (
    task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    prerequisite_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    PRIMARY KEY (task_id, prerequisite_id),
    CHECK (task_id != prerequisite_id)
);
CREATE INDEX IF NOT EXISTS task_dependency_prerequisite ON task_dependencies(prerequisite_id);
CREATE TABLE IF NOT EXISTS task_dependency_pauses (
    task_id TEXT PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE
);
";

const MIGRATIONS: &[(i64, &str)] = &[
    (2, "ALTER TABLE sessions ADD COLUMN role TEXT;"),
    (3, "ALTER TABLE sessions ADD COLUMN parent_id TEXT;"),
    (4, "ALTER TABLE sessions ADD COLUMN cost_usd REAL; ALTER TABLE sessions ADD COLUMN run_secs INTEGER;"),
    (5, TASKS_SCHEMA),
    // The Orchestrator review column replaces the round-limit flag (PRD D4).
    (6, "UPDATE tasks SET status = 'orchestrator_review', waiting = NULL
            WHERE json_extract(waiting, '$.kind') = 'round_limit';"),
    // What a worker runs on, and the tokens it used (PRD H7, H8).
    (7, "ALTER TABLE sessions ADD COLUMN model TEXT; ALTER TABLE sessions ADD COLUMN effort TEXT;
         ALTER TABLE sessions ADD COLUMN tokens_in INTEGER; ALTER TABLE sessions ADD COLUMN tokens_out INTEGER;"),
    (8, "UPDATE tasks SET status = 'review' WHERE status = 'orchestrator_review';"),
    // Status values to_commit, to_merge, to_push (JGT-23): no data changes, bump keeps older hubs away.
    (9, "SELECT 1;"),
    // JGT-31: the columns are To commit, To push, To open PR, To merge. A card in the old To merge
    // was committed but not merged, so in the new flow its next step is the push.
    (10, "UPDATE tasks SET status = 'to_push' WHERE status = 'to_merge';"),
    // The canonical project a session's sandbox launch token bound it to (JGT-118).
    (11, "ALTER TABLE sessions ADD COLUMN sandbox_project TEXT;"),
    // Untrusted card display metadata; it does not authorize Board transitions.
    (12, "SELECT 1;"),
    // The authorized Review -> To merge branch, retained across restarts and kept out of task JSON.
    (13, "CREATE TABLE IF NOT EXISTS task_merge_bindings (
            task_id TEXT PRIMARY KEY REFERENCES tasks (id) ON DELETE CASCADE,
            binding_id TEXT NOT NULL UNIQUE,
            workspace TEXT NOT NULL,
            task_key TEXT NOT NULL,
            task_title TEXT NOT NULL,
            branch TEXT NOT NULL,
            branch_pattern TEXT NOT NULL,
            auto_commit INTEGER NOT NULL,
            auto_push INTEGER NOT NULL,
            auto_open_pr INTEGER NOT NULL,
            auto_merge_pr INTEGER NOT NULL
        );"),
    (14, "SELECT 1;"),
    (15, LAUNCH_SCHEMA),
    (16, "SELECT 1;"),
    (17, REVIEW_ROUNDS_SCHEMA),
    (18, REVIEW_HISTORY_SCHEMA),
    (19, REVIEW_BOUNDARY_SCHEMA),
    (20, PIPELINE_ROUNDS_SCHEMA),
    (21, "SELECT 1;"),
    (22, "SELECT 1;"),
    (23, "ALTER TABLE task_pipeline_rounds ADD COLUMN active INTEGER NOT NULL DEFAULT 0;"),
    (24, "UPDATE tasks SET round_limit = 3 WHERE round_limit = 1;"),
    (25, TASK_DEPENDENCIES_SCHEMA),
    (26, conversations::SCHEMA),
    (27, conversations::LEGACY_ASSOCIATIONS),
    (28, conversations::INITIAL_TURN_ASSOCIATIONS),
    (29, "ALTER TABLE conversation_turns ADD COLUMN interrupted INTEGER NOT NULL DEFAULT 0;"),
    (30, conversations::INTERRUPTION_TRIGGER),
    (31, launches::EXECUTOR_SCHEMA),
    (32, launches::SUPERVISOR_SCHEMA),
    (33, conversations::CLAIM_OWNER_SCHEMA),
    (34, conversations::ACTIVE_INITIAL_TURNS),
    (35, conversations::PENDING_QUESTION_TRIGGER),
    (36, launches::WORKER_ORIGIN_SCHEMA),
    (37, EXECUTION_PLANS_SCHEMA),
    (38, launches::DISPATCH_SCHEMA),
];

/// Columns selected for a `Session`, including the computed counters.
const SESSION_COLUMNS: &str = r#"
    s.id, s.harness, s.external_id, s.title, s.cwd, s.transcript_path, s.pid, s.pid_start,
    s.status, s.status_text, s.listen, s.mirror, s.archived, s.awaiting_reply, s.ended_reason,
    s.created_at, s.updated_at, s.last_seen_at,
    (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id AND m.direction = 'from_agent'
        AND m.kind != 'event' AND m.read_at IS NULL) AS unread,
    (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id AND m.direction = 'to_agent'
        AND m.delivery = 'queued') AS queued,
    (SELECT m.body FROM messages m WHERE m.session_id = s.id AND m.kind != 'event'
        AND CASE WHEN json_valid(m.meta) THEN json_type(m.meta, '$.worker_question') IS NULL ELSE 0 END
        ORDER BY m.id DESC LIMIT 1) AS last_message,
    (SELECT m.created_at FROM messages m WHERE m.session_id = s.id ORDER BY m.id DESC LIMIT 1) AS last_message_at,
    s.role, s.parent_id, s.cost_usd, s.run_secs, s.model, s.effort, s.tokens_in, s.tokens_out,
    s.sandbox_project
"#;

const MESSAGE_COLUMNS: &str =
    "id, session_id, direction, kind, body, meta, delivery, created_at, delivered_at, read_at";

const QUESTION_COLUMNS: &str = "id, session_id, message_id, kind, prompt, options, answer, status, created_at, answered_at, expires_at";

macro_rules! current_worker_sql {
    ($condition:literal) => {
        concat!(r#"(SELECT json_extract(e.meta, '$.worker') FROM task_events e WHERE e.task_id = t.id
        AND e.kind = 'worker_started' AND "#, $condition, r#" AND NOT EXISTS (SELECT 1 FROM task_events f
            WHERE f.task_id = t.id AND f.kind = 'worker_finished'
            AND json_extract(f.meta, '$.generation') IS json_extract(e.meta, '$.generation')
            AND ((json_extract(e.meta, '$.generation') IS NULL AND f.id > e.id)
                OR (json_type(e.meta, '$.generation') = 'text' AND length(json_extract(e.meta, '$.generation')) > 0
                    AND json_extract(f.meta, '$.skill') = json_extract(e.meta, '$.skill')))
            AND json_extract(f.meta, '$.worker') = json_extract(e.meta, '$.worker'))
        ORDER BY e.id DESC LIMIT 1)"#)
    };
}

const OTHER_WORKER: &str = concat!("SELECT ", current_worker_sql!("json_extract(e.meta,'$.generation') IS NOT ?2"), " FROM tasks t WHERE t.id=?1");

/// Columns selected for a `Task`; `current_worker` is computed in the same query (K14).
const TASK_COLUMNS: &str = concat!(r#"
    t.id, t.workspace, t.number, t.title, t.description, t.details, t.status, t.position, t.priority,
    t.waiting, t.review_rounds, t.round_limit, t.test_result, t.review_result, t.run_id, t.worktree,
    t.parent_id, t.created_at, t.updated_at, t.done_at, t.archived,
    "#, current_worker_sql!("1"), r#" AS current_worker,
    t.pr_url, t.pipeline_status, t.repository_prs,
    (SELECT count(*) FROM task_completed_reviews r WHERE r.task_id = t.id),
    (SELECT count(*) FROM task_pipeline_rounds p WHERE p.task_id = t.id AND p.cycle = COALESCE((SELECT cycle FROM task_review_cycles WHERE task_id = t.id), 1)),
    EXISTS(SELECT 1 FROM task_pipeline_rounds p WHERE p.task_id = t.id AND p.cycle = COALESCE((SELECT cycle FROM task_review_cycles WHERE task_id = t.id), 1) AND p.active = 1),
    (SELECT json_group_array('JGT-' || p.number ORDER BY p.number)
        FROM task_dependencies d JOIN tasks p ON p.id = d.prerequisite_id WHERE d.task_id = t.id),
    (SELECT json_group_array('JGT-' || p.number ORDER BY p.number)
        FROM task_dependencies d JOIN tasks p ON p.id = d.prerequisite_id WHERE d.task_id = t.id AND p.status != 'done'),
    EXISTS(SELECT 1 FROM task_dependency_pauses WHERE task_id = t.id),
    (SELECT json_group_array(DISTINCT f.value ->> 'category' ORDER BY f.value ->> 'category')
     FROM task_review_history h, json_each(CASE WHEN json_valid(h.result) THEN h.result END, '$.findings') f
     WHERE h.task_id = t.id AND h.cycle = COALESCE((SELECT cycle FROM task_review_cycles WHERE task_id=t.id),1)
       AND f.type='object' AND f.value ->> 'category' IN ('security','secret','behavior','patterns','performance','docs')),
    (SELECT json_object('runs',count(*),'successes',count(*) FILTER (WHERE meta ->> 'ok' = 1),
        'reported',count(*) FILTER (WHERE json_type(meta,'$.cost_usd') IN ('integer','real')),
        'usd',total(CASE WHEN json_type(meta,'$.cost_usd') IN ('integer','real') THEN meta ->> 'cost_usd' END))
     FROM task_events WHERE task_id=t.id AND kind='worker_finished' AND json_valid(meta))
"#);

const TASK_EVENT_COLUMNS: &str = "id, task_id, kind, actor, body, meta, created_at";

pub struct Db {
    conn: Mutex<Connection>,
}

/// Fields of a session the harness reports when it (re)connects.
pub struct Registration<'a> {
    pub harness: Harness,
    pub external_id: &'a str,
    pub cwd: Option<&'a str>,
    pub title: Option<&'a str>,
    pub pid: Option<i64>,
    pub pid_start: Option<i64>,
    pub transcript_path: Option<&'a str>,
    pub status: SessionStatus,
    pub role: Option<&'a str>,
    pub parent_id: Option<&'a str>,
    /// The canonical project this session's launch token was issued for, if it runs sandboxed.
    pub sandbox_project: Option<&'a str>,
}

fn parse<T: std::str::FromStr<Err = String>>(idx: usize, value: String) -> rusqlite::Result<T> {
    value.parse().map_err(|e: String| {
        rusqlite::Error::FromSqlConversionFailure(idx, rusqlite::types::Type::Text, e.into())
    })
}

fn session_from_row(row: &Row) -> rusqlite::Result<Session> {
    let last_message: Option<String> = row.get(20)?;
    Ok(Session {
        id: row.get(0)?,
        harness: parse(1, row.get(1)?)?,
        external_id: row.get(2)?,
        title: row.get(3)?,
        cwd: row.get(4)?,
        transcript_path: row.get(5)?,
        pid: row.get(6)?,
        pid_start: row.get(7)?,
        status: parse(8, row.get(8)?)?,
        status_text: row.get(9)?,
        listen: row.get(10)?,
        mirror: row.get(11)?,
        archived: row.get(12)?,
        awaiting_reply: row.get(13)?,
        ended_reason: row.get(14)?,
        created_at: row.get(15)?,
        updated_at: row.get(16)?,
        last_seen_at: row.get(17)?,
        unread: row.get(18)?,
        queued: row.get(19)?,
        last_message: last_message.map(|m| preview(&m)),
        last_message_at: row.get(21)?,
        role: row.get(22)?,
        parent_id: row.get(23)?,
        cost_usd: row.get(24)?,
        run_secs: row.get(25)?,
        model: row.get(26)?,
        effort: row.get(27)?,
        tokens_in: row.get(28)?,
        tokens_out: row.get(29)?,
        sandbox_project: row.get(30)?,
    })
}

/// Reads a JSON column; a value that does not parse is a conversion error, not silently dropped.
fn json<T: serde::de::DeserializeOwned>(
    idx: usize,
    value: Option<String>,
) -> rusqlite::Result<Option<T>> {
    value
        .map(|v| {
            serde_json::from_str(&v).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    idx,
                    rusqlite::types::Type::Text,
                    e.into(),
                )
            })
        })
        .transpose()
}

pub(crate) fn to_json<T: serde::Serialize>(value: &Option<T>) -> Option<String> {
    value
        .as_ref()
        .map(|v| serde_json::to_string(v).unwrap_or_default())
}

fn task_from_row(row: &Row) -> rusqlite::Result<Task> {
    let number: i64 = row.get(2)?;
    Ok(Task {
        id: row.get(0)?,
        workspace: row.get(1)?,
        number,
        key: task_key(number),
        title: row.get(3)?,
        description: row.get(4)?,
        details: row.get(5)?,
        status: parse(6, row.get(6)?)?,
        position: row.get(7)?,
        priority: parse(8, row.get(8)?)?,
        waiting: json(9, row.get(9)?)?,
        review_rounds: row.get(10)?,
        round_limit: row.get(11)?,
        test_result: json(12, row.get(12)?)?,
        review_result: json(13, row.get(13)?)?,
        review_history: Vec::new(),
        run_id: row.get(14)?,
        worktree: row.get(15)?,
        parent_id: row.get(16)?,
        created_at: row.get(17)?,
        updated_at: row.get(18)?,
        done_at: row.get(19)?,
        archived: row.get(20)?,
        current_worker: row.get(21)?,
        pr_url: row.get(22)?,
        pipeline_status: parse(23, row.get(23)?)?,
        repository_prs: json(24, row.get(24)?)?.unwrap_or_default(),
        completed_review_rounds: row.get(25)?,
        pipeline_fix_rounds: row.get(26)?,
        pipeline_fix_active: row.get(27)?,
        depends_on: json(28, row.get(28)?)?.unwrap_or_default(),
        blocked_by: json(29, row.get(29)?)?.unwrap_or_default(),
        dependency_paused: row.get(30)?,
        review_categories: json(31, row.get(31)?)?.unwrap_or_default(),
        execution: json(32, row.get(32)?)?.unwrap_or_default(),
    })
}

fn task_event_from_row(row: &Row) -> rusqlite::Result<TaskEvent> {
    let meta: String = row.get(5)?;
    Ok(TaskEvent {
        id: row.get(0)?,
        task_id: row.get(1)?,
        kind: parse(2, row.get(2)?)?,
        actor: json(3, Some(row.get(3)?))?.unwrap_or(Actor::Hub),
        body: row.get(4)?,
        meta: serde_json::from_str(&meta).unwrap_or(serde_json::Value::Null),
        created_at: row.get(6)?,
    })
}

/// `ORDER BY` expression putting tasks in Board column order.
fn column_order() -> String {
    let cases: String = TaskStatus::ALL
        .iter()
        .enumerate()
        .map(|(i, s)| format!(" WHEN '{}' THEN {i}", s.as_str()))
        .collect();
    format!("CASE t.status{cases} END")
}

fn message_from_row(row: &Row) -> rusqlite::Result<Message> {
    let meta: String = row.get(5)?;
    Ok(Message {
        id: row.get(0)?,
        session_id: row.get(1)?,
        direction: parse(2, row.get(2)?)?,
        kind: parse(3, row.get(3)?)?,
        body: row.get(4)?,
        meta: serde_json::from_str(&meta).unwrap_or(serde_json::Value::Null),
        delivery: parse(6, row.get(6)?)?,
        created_at: row.get(7)?,
        delivered_at: row.get(8)?,
        read_at: row.get(9)?,
        question: None,
    })
}

fn question_from_row(row: &Row) -> rusqlite::Result<Question> {
    let options: String = row.get(5)?;
    Ok(Question {
        id: row.get(0)?,
        session_id: row.get(1)?,
        message_id: row.get(2)?,
        kind: parse(3, row.get(3)?)?,
        prompt: row.get(4)?,
        options: serde_json::from_str(&options).unwrap_or_default(),
        answer: row.get(6)?,
        status: parse(7, row.get(7)?)?,
        created_at: row.get(8)?,
        answered_at: row.get(9)?,
        expires_at: row.get(10)?,
    })
}

/// A one-line preview of a message body.
fn preview(body: &str) -> String {
    let line = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() > 140 {
        format!("{}…", line.chars().take(140).collect::<String>())
    } else {
        line
    }
}

impl Db {
    pub fn open(path: &Path) -> Result<Db> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version == 0 {
            conn.execute_batch(SCHEMA)?;
            conn.execute_batch(TASKS_SCHEMA)?;
            conn.execute_batch(LAUNCH_SCHEMA)?;
            conn.execute_batch(REVIEW_ROUNDS_SCHEMA)?;
            conn.execute_batch(REVIEW_HISTORY_SCHEMA)?;
            conn.execute_batch(REVIEW_BOUNDARY_SCHEMA)?;
            conn.execute_batch(PIPELINE_ROUNDS_SCHEMA)?;
            conn.execute_batch(TASK_DEPENDENCIES_SCHEMA)?;
            conn.execute_batch(conversations::SCHEMA)?;
            conn.execute_batch(conversations::LEGACY_ASSOCIATIONS)?;
            conn.execute_batch(conversations::INITIAL_TURN_ASSOCIATIONS)?;
            conn.execute_batch("ALTER TABLE conversation_turns ADD COLUMN interrupted INTEGER NOT NULL DEFAULT 0;")?;
            conn.execute_batch(conversations::INTERRUPTION_TRIGGER)?;
            conn.execute_batch(launches::EXECUTOR_SCHEMA)?;
            conn.execute_batch(launches::SUPERVISOR_SCHEMA)?;
            conn.execute_batch(conversations::CLAIM_OWNER_SCHEMA)?;
            conn.execute_batch(conversations::ACTIVE_INITIAL_TURNS)?;
            conn.execute_batch(launches::WORKER_ORIGIN_SCHEMA)?;
            conn.execute_batch(conversations::PENDING_QUESTION_TRIGGER)?;
            conn.execute_batch(EXECUTION_PLANS_SCHEMA)?;
            conn.execute_batch(launches::DISPATCH_SCHEMA)?;
            ensure_task_display_metadata(&conn)?;
            conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        } else if version < SCHEMA_VERSION {
            for (to, sql) in MIGRATIONS.iter().filter(|(to, _)| *to > version) {
                if *to == 38 {
                    let tx = conn.unchecked_transaction()?;
                    tx.execute_batch(sql)?;
                    tx.pragma_update(None, "user_version", to)?;
                    tx.commit()?;
                    continue;
                } else if *to == 35 {
                    let tx = conn.unchecked_transaction()?;
                    tx.execute_batch(conversations::ACTIVE_INITIAL_TURNS)?;
                    tx.execute_batch(sql)?;
                    tx.pragma_update(None, "user_version", to)?;
                    tx.commit()?;
                    continue;
                } else if *to == 36 {
                    let tx = conn.unchecked_transaction()?;
                    tx.execute_batch(conversations::ACTIVE_INITIAL_TURNS)?;
                    tx.execute_batch(conversations::PENDING_QUESTION_TRIGGER)?;
                    tx.execute_batch(sql)?;
                    tx.pragma_update(None, "user_version", to)?;
                    tx.commit()?;
                    continue;
                } else if matches!(*to, 32 | 33) {
                    let tx = conn.unchecked_transaction()?;
                    let (table, column) = if *to == 32 { ("sandbox_launches", "supervisor") } else { ("conversation_turns", "claim_owner") };
                    let exists: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name=?2)", params![table, column], |row| row.get(0))?;
                    if !exists {
                        tx.execute_batch(sql)?;
                    } else if *to == 33 {
                        tx.execute_batch(sql.strip_prefix("\nALTER TABLE conversation_turns ADD COLUMN claim_owner TEXT;\n").unwrap())?;
                    }
                    tx.pragma_update(None, "user_version", to)?;
                    tx.commit()?;
                    continue;
                } else if *to == 21 {
                    let tx = conn.unchecked_transaction()?;
                    tx.execute_batch("ALTER TABLE task_pipeline_rounds RENAME TO task_pipeline_rounds_old;")?;
                    tx.execute_batch(PIPELINE_ROUNDS_SCHEMA)?;
                    tx.execute_batch("INSERT INTO task_pipeline_rounds (task_id, cycle, ordinal, head, report_ref, created_at) SELECT task_id, cycle, ordinal, head, report_ref, created_at FROM task_pipeline_rounds_old;
                        DROP TABLE task_pipeline_rounds_old;")?;
                    tx.pragma_update(None, "user_version", to)?;
                    tx.commit()?;
                    continue;
                } else if *to == 29 || *to == 30 {
                    let exists: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('conversation_turns') WHERE name = 'interrupted')", [], |row| row.get(0))?;
                    if !exists {
                        conn.execute_batch("ALTER TABLE conversation_turns ADD COLUMN interrupted INTEGER NOT NULL DEFAULT 0;")?;
                    }
                    if *to == 30 {
                        conn.execute_batch(sql)?;
                    }
                } else if *to == 23 {
                    let exists: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('task_pipeline_rounds') WHERE name = 'active')", [], |row| row.get(0))?;
                    if !exists {
                        conn.execute_batch("ALTER TABLE task_pipeline_rounds ADD COLUMN active INTEGER NOT NULL DEFAULT 0;")?;
                    }
                } else if *to == 22 {
                    let exists: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('task_pipeline_rounds') WHERE name = 'report_path')", [], |row| row.get(0))?;
                    if !exists {
                        conn.execute_batch("ALTER TABLE task_pipeline_rounds ADD COLUMN report_path TEXT;")?;
                    }
                } else if *to == 18 {
                    let tx = conn.unchecked_transaction()?;
                    tx.execute_batch(REVIEW_HISTORY_SCHEMA)?;
                    tx.execute_batch("INSERT OR IGNORE INTO task_review_history (task_id, cycle, round, result)
                        SELECT id, 1, json_extract(review_result, '$.round'), review_result FROM tasks
                        WHERE CASE WHEN json_valid(review_result) THEN
                            json_type(review_result, '$.round') = 'integer'
                            AND json_extract(review_result, '$.round') BETWEEN 1 AND review_rounds + 1
                        ELSE 0 END;")?;
                    tx.pragma_update(None, "user_version", to)?;
                    tx.commit()?;
                    continue;
                } else if *to == 17 {
                    let tx = conn.unchecked_transaction()?;
                    tx.execute_batch(REVIEW_ROUNDS_SCHEMA)?;
                    // A retained result proves one review occurred; fix-round counts do not.
                    tx.execute_batch("INSERT OR IGNORE INTO task_completed_reviews (task_id, round)
                        SELECT id, json_extract(review_result, '$.round') FROM tasks
                        WHERE CASE WHEN json_valid(review_result) THEN
                            json_type(review_result, '$.round') = 'integer'
                            AND json_extract(review_result, '$.round') BETWEEN 1 AND review_rounds + 1
                        ELSE 0 END;")?;
                    tx.pragma_update(None, "user_version", to)?;
                    tx.commit()?;
                    continue;
                } else if *to == 12 || *to == 14 {
                    ensure_task_display_metadata(&conn)?;
                } else if *to == 16 {
                    let exists: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('task_merge_bindings') WHERE name = 'reviewed_tree')", [], |row| row.get(0))?;
                    if !exists {
                        conn.execute_batch("ALTER TABLE task_merge_bindings ADD COLUMN reviewed_tree TEXT;")?;
                    }
                    conn.execute_batch("CREATE TABLE IF NOT EXISTS task_used_prs (task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE, number TEXT NOT NULL, PRIMARY KEY (task_id, number));")?;
                } else {
                conn.execute_batch(sql)?;
                }
                conn.pragma_update(None, "user_version", to)?;
            }
        } else if version > SCHEMA_VERSION {
            anyhow::bail!(
                "database {} was created by a newer jg-team-dev (schema {version})",
                path.display()
            );
        }
        Ok(Db {
            conn: Mutex::new(conn),
        })
    }

    fn with<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Result<T> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        Ok(f(&conn)?)
    }

    /// Runs Board queries in one transaction, committed only when `f` succeeds. `f` must not
    /// call other `Db` methods: the connection is locked while it runs.
    pub fn board<T, E: From<rusqlite::Error>>(
        &self,
        f: impl FnOnce(&Board) -> Result<T, E>,
    ) -> Result<T, E> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn.unchecked_transaction()?;
        let out = f(&Board { c: &tx })?;
        tx.commit()?;
        Ok(out)
    }

    // ── sessions ────────────────────────────────────────────────────────────

    /// The Coordinator of a workspace: the newest coordinator session with that folder that has
    /// not ended (a reset retires, i.e. ends, the previous one).
    pub fn current_coordinator(&self, workspace: &str) -> Result<Option<Session>> {
        let ws_norm = jgt_core::team::project_folder(workspace);
        self.with(|c| {
            c.query_row(
                &format!(
                    "SELECT {SESSION_COLUMNS} FROM sessions s WHERE s.role = 'coordinator' AND s.status != 'ended'
                     AND (
                         s.cwd = ?1 OR s.cwd = ?1 || '/' OR (s.cwd IS NOT NULL AND rtrim(s.cwd, '/') = ?1)
                         OR (s.cwd IS NOT NULL AND rtrim(s.cwd, '/') = CASE WHEN ?1 = '/' THEN '' ELSE ?1 END || '/.team/worktrees')
                         OR substr(s.cwd, 1, length(CASE WHEN ?1 = '/' THEN '' ELSE ?1 END || '/.team/worktrees/')) = (CASE WHEN ?1 = '/' THEN '' ELSE ?1 END || '/.team/worktrees/')
                     )
                     ORDER BY s.created_at DESC LIMIT 1"
                ),
                [ws_norm],
                session_from_row,
            )
            .optional()
        })
    }

    /// A connected Coordinator session in `workspace` (active, idle, or listening).
    pub fn live_coordinator(&self, workspace: &str) -> Result<Option<Session>> {
        let ws_norm = jgt_core::team::project_folder(workspace);
        self.with(|c| {
            c.query_row(
                &format!(
                    "SELECT {SESSION_COLUMNS} FROM sessions s WHERE s.role = 'coordinator'
                     AND s.status IN ('active', 'idle', 'listening')
                     AND (
                         s.cwd = ?1 OR s.cwd = ?1 || '/' OR (s.cwd IS NOT NULL AND rtrim(s.cwd, '/') = ?1)
                         OR (s.cwd IS NOT NULL AND rtrim(s.cwd, '/') = CASE WHEN ?1 = '/' THEN '' ELSE ?1 END || '/.team/worktrees')
                         OR substr(s.cwd, 1, length(CASE WHEN ?1 = '/' THEN '' ELSE ?1 END || '/.team/worktrees/')) = (CASE WHEN ?1 = '/' THEN '' ELSE ?1 END || '/.team/worktrees/')
                     )
                     ORDER BY s.created_at DESC LIMIT 1"
                ),
                [ws_norm],
                session_from_row,
            )
            .optional()
        })
    }

    pub fn set_role(&self, id: &str, role: &str) -> Result<()> {
        let now = now_ms();
        self.with(|c| {
            c.execute(
                "UPDATE sessions SET role = ?2, updated_at = ?3 WHERE id = ?1",
                params![id, role, now],
            )
        })?;
        Ok(())
    }

    pub fn session(&self, id: &str) -> Result<Option<Session>> {
        self.with(|c| {
            c.query_row(
                &format!("SELECT {SESSION_COLUMNS} FROM sessions s WHERE s.id = ?1"),
                [id],
                session_from_row,
            )
                .optional()
        })
    }

    pub fn sessions_by_prefix(&self, prefix: &str) -> Result<Vec<Session>> {
        if prefix.is_empty() || !prefix.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Ok(Vec::new());
        }
        self.with(|c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {SESSION_COLUMNS} FROM sessions s WHERE s.id LIKE ?1 || '%' ORDER BY s.id ASC LIMIT 5"
            ))?;
            stmt.query_map([prefix], session_from_row)?.collect()
        })
    }

    pub fn session_by_external(
        &self,
        harness: Harness,
        external_id: &str,
    ) -> Result<Option<Session>> {
        self.with(|c| {
            c.query_row(
                &format!("SELECT {SESSION_COLUMNS} FROM sessions s WHERE s.harness = ?1 AND s.external_id = ?2"),
                params![harness.as_str(), external_id],
                session_from_row,
            )
            .optional()
        })
    }

    /// The connected session most recently active in the given harness process.
    pub fn session_by_pid(&self, pid: i64) -> Result<Option<Session>> {
        self.with(|c| {
            c.query_row(
                &format!(
                    "SELECT {SESSION_COLUMNS} FROM sessions s WHERE s.pid = ?1
                     AND s.status IN ('active', 'idle', 'listening')
                     ORDER BY s.last_seen_at DESC LIMIT 1"
                ),
                [pid],
                session_from_row,
            )
            .optional()
        })
    }

    pub fn sessions(&self, include_archived: bool) -> Result<Vec<Session>> {
        self.with(|c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {SESSION_COLUMNS} FROM sessions s WHERE (?1 OR s.archived = 0)
                 ORDER BY COALESCE(last_message_at, s.updated_at) DESC"
            ))?;
            stmt.query_map([include_archived], session_from_row)?
                .collect()
        })
    }

    /// Connected sessions; checked by the liveness monitor.
    pub fn connected_sessions(&self) -> Result<Vec<Session>> {
        self.with(|c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {SESSION_COLUMNS} FROM sessions s WHERE s.status IN ('active', 'idle', 'listening')"
            ))?;
            stmt.query_map([], session_from_row)?.collect()
        })
    }

    pub fn sessions_with_status(&self, status: SessionStatus) -> Result<Vec<Session>> {
        self.with(|c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {SESSION_COLUMNS} FROM sessions s WHERE s.status = ?1"
            ))?;
            stmt.query_map([status.as_str()], session_from_row)?
                .collect()
        })
    }

    /// Creates the session, or updates it when the harness already registered it before.
    /// Returns the session and its status before the call (None when new).
    pub fn upsert_session(
        &self,
        r: &Registration,
        launch: Option<&jgt_core::sandbox_token::Launch>,
    ) -> crate::state::HubResult<(Session, Option<SessionStatus>)> {
        self.upsert_from_peer(None, None, r, launch)
    }

    pub(crate) fn upsert_from_peer(
        &self, owner: Option<&str>, peer: Option<i64>, r: &Registration,
        launch: Option<&jgt_core::sandbox_token::Launch>,
    ) -> crate::state::HubResult<(Session, Option<SessionStatus>)> {
        self.board(|b| {
            let c = b.c;
            let now = now_ms();
            let previous = c.query_row(
                &format!("SELECT {SESSION_COLUMNS} FROM sessions s WHERE s.harness=?1 AND s.external_id=?2"),
                params![r.harness.as_str(), r.external_id], session_from_row,
            ).optional()?;
            b.authorize_registration(r, launch, previous.as_ref())?;
            let dispatch = b.registration_dispatch(r, launch, owner, peer, previous.as_ref())?;
            let id = match &previous {
                Some(s) => {
                    let is_coord = r.role == Some(jgt_core::COORDINATOR)
                        || (r.role.is_none() && s.is_coordinator());
                    let coord_cwd = if is_coord {
                        r.cwd
                            .map(jgt_core::team::project_folder)
                            .or_else(|| s.cwd.as_deref().map(jgt_core::team::project_folder))
                    } else {
                        None
                    };
                    c.execute(
                            "UPDATE sessions SET
                                cwd = CASE
                                    WHEN ?12 IS NOT NULL OR ?13 THEN ?2
                                    WHEN COALESCE(?9, role) = 'coordinator' THEN
                                        CASE
                                            WHEN cwd IS NULL
                                                 OR cwd LIKE '%/.team/worktrees/%'
                                                 OR cwd LIKE '%/.team/worktrees'
                                                 OR rtrim(cwd, '/') LIKE '%/.team/worktrees'
                                                THEN COALESCE(?11, ?2, cwd)
                                            ELSE cwd
                                        END
                                    ELSE COALESCE(?2, cwd)
                                END,
                                title = CASE WHEN title_locked = 0 AND ?3 IS NOT NULL THEN ?3 ELSE title END,
                                pid = COALESCE(?4, pid),
                                pid_start = CASE WHEN ?4 IS NOT NULL THEN ?5 ELSE pid_start END,
                                transcript_path = COALESCE(?6, transcript_path),
                                status = ?7, ended_reason = NULL, updated_at = ?8, last_seen_at = ?8,
                                role = COALESCE(?9, role), parent_id = COALESCE(?10, parent_id),
                                sandbox_project = COALESCE(?12, sandbox_project)
                             WHERE id = ?1",
                            params![
                                s.id,
                                r.cwd,
                                r.title,
                                r.pid,
                                r.pid_start,
                                r.transcript_path,
                                r.status.as_str(),
                                now,
                                r.role,
                                r.parent_id,
                                coord_cwd,
                                r.sandbox_project,
                                launch.is_some_and(|launch| launch.supervisor),
                            ],
                        )?;
                    s.id.clone()
                }
                None => {
                    let id = ulid::Ulid::generate().to_string();
                    let is_coord = r.role == Some(jgt_core::COORDINATOR);
                    let cwd = if is_coord {
                        r.cwd.map(jgt_core::team::project_folder)
                    } else {
                        r.cwd
                    };
                    c.execute(
                            "INSERT INTO sessions (id, harness, external_id, title, cwd, transcript_path, pid,
                                pid_start, status, created_at, updated_at, last_seen_at, role, parent_id,
                                sandbox_project)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10, ?10, ?11, ?12, ?13)",
                            params![
                                id,
                                r.harness.as_str(),
                                r.external_id,
                                r.title,
                                cwd,
                                r.transcript_path,
                                r.pid,
                                r.pid_start,
                                r.status.as_str(),
                                now,
                                r.role,
                                r.parent_id,
                                r.sandbox_project
                            ],
                        )?;
                    id
                }
            };
            if let Some(launch) = launch {
                c.execute("UPDATE sandbox_launches SET session_id=?2, reported=CASE WHEN ?3='reviewer' THEN reported ELSE 0 END WHERE id=?1", params![launch.id, id, r.role])?;
            }
            if let Some(generation) = dispatch {
                c.execute("UPDATE worker_dispatches SET registered=COALESCE(registered,?2), session=?3
                    WHERE generation=?1", params![generation, now, id])?;
            }
            let session = c.query_row(&format!("SELECT {SESSION_COLUMNS} FROM sessions s WHERE s.id=?1"),
                [&id], session_from_row)?;
            Ok((session, previous.map(|s| s.status)))
        })
    }

    #[cfg(test)]
    pub fn insert_session_with_id(
        &self,
        id: &str,
        harness: Harness,
        external_id: &str,
        role: Option<&str>,
        cwd: Option<&str>,
        parent_id: Option<&str>,
    ) -> Result<Session> {
        let now = now_ms();
        self.with(|c| {
            c.execute(
                "INSERT INTO sessions (id, harness, external_id, title, cwd, transcript_path, pid,
                    pid_start, status, created_at, updated_at, last_seen_at, role, parent_id)
                 VALUES (?1, ?2, ?3, NULL, ?4, NULL, NULL, NULL, 'idle', ?5, ?5, ?5, ?6, ?7)",
                params![id, harness.as_str(), external_id, cwd, now, role, parent_id],
            )
        })?;
        self.session(id)?
            .ok_or_else(|| anyhow::anyhow!("session vanished"))
    }

    pub fn set_status(
        &self,
        id: &str,
        status: SessionStatus,
        ended_reason: Option<&str>,
    ) -> Result<()> {
        let now = now_ms();
        self.with(|c| {
            c.execute(
                "UPDATE sessions SET status = ?2, ended_reason = ?3, updated_at = ?4, last_seen_at = ?4 WHERE id = ?1",
                params![id, status.as_str(), ended_reason, now],
            )
        })?;
        Ok(())
    }

    /// Like `set_status`, but only when the session is currently in `from`.
    /// Listening → idle for every session (used at start-up, when no waiter can exist).
    pub fn reset_listening(&self) -> Result<usize> {
        let now = now_ms();
        self.with(|c| {
            c.execute(
                "UPDATE sessions SET status = 'idle', updated_at = ?1 WHERE status = 'listening'",
                params![now],
            )
        })
    }

    pub(crate) fn migrate_independent_workflow(&self) -> Result<()> {
        self.board(|board| {
            let now = now_ms();
            let workers = {
                let mut stmt = board.c.prepare("SELECT id, external_id FROM sessions
                    WHERE sandbox_project IS NULL AND role IS NOT NULL AND role != ''
                    AND role != 'coordinator' AND status != 'ended'")?;
                stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            for (session, external_id) in workers {
                let tasks = {
                    let mut stmt = board.c.prepare("SELECT DISTINCT started.task_id FROM task_events started
                        WHERE started.kind = 'worker_started' AND json_extract(started.meta, '$.worker') = ?1
                        AND NOT EXISTS (SELECT 1 FROM task_events finished WHERE finished.task_id = started.task_id
                            AND finished.kind = 'worker_finished' AND finished.id > started.id
                            AND json_extract(finished.meta, '$.worker') = ?1)")?;
                    stmt.query_map([&external_id], |row| row.get::<_, String>(0))?
                        .collect::<rusqlite::Result<Vec<_>>>()?
                };
                for task in tasks {
                    board.insert_event(&task, jgt_core::TaskEventKind::WorkerFinished,
                        &jgt_core::Actor::Hub, "Unsandboxed Git or agent session retired during upgrade",
                        &serde_json::json!({"worker": external_id, "session": session}))?;
                }
            }
            board.c.execute("UPDATE sessions SET status = 'ended', ended_reason = 'Independent-only upgrade', updated_at = ?1
                WHERE sandbox_project IS NULL AND role IS NOT NULL AND role != '' AND status != 'ended'", [now])?;
            let tasks = {
                let mut stmt = board.c.prepare("SELECT id, workspace, status FROM tasks WHERE archived = 0
                    AND status IN ('testing', 'to_commit', 'to_push', 'to_open_pr')
                    ORDER BY workspace, position, number")?;
                    stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, parse::<TaskStatus>(2, row.get(2)?)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            for (id, workspace, from) in tasks {
                let to = if from == TaskStatus::Testing { TaskStatus::Working } else { TaskStatus::Review };
                board.place(&id, &workspace, to, None)?;
                board.insert_event(&id, jgt_core::TaskEventKind::Moved, &jgt_core::Actor::Hub,
                    "Migrated to the Independent workflow", &serde_json::json!({"from": from, "to": to}))?;
            }
            Ok::<_, anyhow::Error>(())
        })
    }

    pub fn set_status_if(&self, id: &str, from: SessionStatus, to: SessionStatus) -> Result<bool> {
        let now = now_ms();
        let n = self.with(|c| {
            c.execute(
                "UPDATE sessions SET status = ?3, updated_at = ?4 WHERE id = ?1 AND status = ?2",
                params![id, from.as_str(), to.as_str(), now],
            )
        })?;
        Ok(n > 0)
    }

    pub fn touch(&self, id: &str) -> Result<()> {
        self.with(|c| {
            c.execute(
                "UPDATE sessions SET last_seen_at = ?2 WHERE id = ?1",
                params![id, now_ms()],
            )
        })?;
        Ok(())
    }

    pub fn set_awaiting_reply(&self, id: &str, value: bool) -> Result<()> {
        self.with(|c| {
            c.execute(
                "UPDATE sessions SET awaiting_reply = ?2 WHERE id = ?1",
                params![id, value],
            )
        })?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn patch_session(
        &self,
        id: &str,
        title: Option<&str>,
        title_from_user: bool,
        status_text: Option<&str>,
        listen: Option<bool>,
        mirror: Option<bool>,
        archived: Option<bool>,
        run: Option<(Option<f64>, i64)>,
    ) -> Result<()> {
        let now = now_ms();
        self.with(|c| {
            if let Some(title) = title {
                let title = Some(title.trim()).filter(|t| !t.is_empty());
                if title_from_user {
                    c.execute(
                        "UPDATE sessions SET title = ?2, title_locked = ?3 WHERE id = ?1",
                        params![id, title, title.is_some()],
                    )?;
                } else {
                    c.execute(
                        "UPDATE sessions SET title = ?2 WHERE id = ?1 AND title_locked = 0",
                        params![id, title],
                    )?;
                }
            }
            if let Some(text) = status_text {
                let text = Some(text.trim()).filter(|t| !t.is_empty());
                c.execute(
                    "UPDATE sessions SET status_text = ?2 WHERE id = ?1",
                    params![id, text],
                )?;
            }
            if let Some(v) = listen {
                c.execute(
                    "UPDATE sessions SET listen = ?2 WHERE id = ?1",
                    params![id, v],
                )?;
            }
            if let Some(v) = mirror {
                c.execute(
                    "UPDATE sessions SET mirror = ?2 WHERE id = ?1",
                    params![id, v],
                )?;
            }
            if let Some(v) = archived {
                c.execute(
                    "UPDATE sessions SET archived = ?2 WHERE id = ?1",
                    params![id, v],
                )?;
            }
            if let Some((cost, secs)) = run {
                c.execute(
                    "UPDATE sessions SET cost_usd = ?2, run_secs = ?3 WHERE id = ?1",
                    params![id, cost, secs],
                )?;
            }
            c.execute(
                "UPDATE sessions SET updated_at = ?2 WHERE id = ?1",
                params![id, now],
            )
        })?;
        Ok(())
    }

    /// A worker's model and effort, and the tokens of its run; `None` leaves a field as it is.
    pub fn set_run_info(
        &self,
        id: &str,
        model: Option<&str>,
        effort: Option<&str>,
        tokens: (Option<i64>, Option<i64>),
    ) -> Result<()> {
        self.with(|c| {
            c.execute(
                "UPDATE sessions SET model = COALESCE(?2, model), effort = COALESCE(?3, effort),
                    tokens_in = COALESCE(?4, tokens_in), tokens_out = COALESCE(?5, tokens_out) WHERE id = ?1",
                params![id, model, effort, tokens.0, tokens.1],
            )
        })?;
        Ok(())
    }

    pub fn delete_session(&self, id: &str) -> Result<bool> {
        Ok(self.with(|c| c.execute("DELETE FROM sessions WHERE id = ?1", [id]))? > 0)
    }

    /// Sessions of a harness process that are idle and have messages waiting.
    pub fn pending_for_pid(&self, pid: i64) -> Result<Vec<Session>> {
        self.with(|c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {SESSION_COLUMNS} FROM sessions s WHERE s.pid = ?1 AND s.status IN ('idle', 'listening')
                 AND EXISTS (SELECT 1 FROM messages m WHERE m.session_id = s.id
                     AND m.direction = 'to_agent' AND m.delivery = 'queued')"
            ))?;
            stmt.query_map([pid], session_from_row)?.collect()
        })
    }

    pub fn count_sessions(&self) -> Result<(i64, i64)> {
        self.with(|c| {
            c.query_row(
                "SELECT COUNT(*), COALESCE(SUM(status IN ('active', 'idle', 'listening')), 0) FROM sessions",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
        })
    }

    // ── messages ────────────────────────────────────────────────────────────

    pub fn insert_message(
        &self,
        session_id: &str,
        direction: Direction,
        kind: MessageKind,
        body: &str,
        meta: &serde_json::Value,
        delivery: Delivery,
    ) -> Result<Message> {
        let now = now_ms();
        let meta = if meta.is_null() {
            "{}".to_string()
        } else {
            meta.to_string()
        };
        let delivered_at = (delivery != Delivery::Queued).then_some(now);
        let id = self.with(|c| {
            c.execute(
                "INSERT INTO messages (session_id, direction, kind, body, meta, delivery, created_at, delivered_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![session_id, direction.as_str(), kind.as_str(), body, meta, delivery.as_str(), now, delivered_at],
            )?;
            c.execute("UPDATE sessions SET updated_at = ?2 WHERE id = ?1", params![session_id, now])?;
            Ok(c.last_insert_rowid())
        })?;
        self.message(id)?
            .ok_or_else(|| anyhow::anyhow!("message vanished"))
    }

    pub fn message(&self, id: i64) -> Result<Option<Message>> {
        let msg = self.with(|c| {
            c.query_row(
                &format!("SELECT {MESSAGE_COLUMNS} FROM messages WHERE id = ?1"),
                [id],
                message_from_row,
            )
                .optional()
        })?;
        match msg {
            Some(mut m) => {
                m.question = self.question_for_message(m.id)?;
                Ok(Some(m))
            }
            None => Ok(None),
        }
    }

    /// A page of messages, oldest first. `before` pages backwards from a message id.
    pub fn messages(
        &self,
        session_id: &str,
        before: Option<i64>,
        limit: i64,
    ) -> Result<Vec<Message>> {
        let mut messages = self.with(|c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {MESSAGE_COLUMNS} FROM messages WHERE session_id = ?1 AND (?2 IS NULL OR id < ?2)
                 ORDER BY id DESC LIMIT ?3"
            ))?;
            stmt.query_map(params![session_id, before, limit], message_from_row)?.collect::<rusqlite::Result<Vec<_>>>()
        })?;
        messages.reverse();
        let questions = self.with(|c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {QUESTION_COLUMNS} FROM questions WHERE session_id = ?1"
            ))?;
            stmt.query_map([session_id], question_from_row)?
                .collect::<rusqlite::Result<Vec<_>>>()
        })?;
        for q in questions {
            if let Some(m) = messages.iter_mut().find(|m| m.id == q.message_id) {
                m.question = Some(q);
            }
        }
        Ok(messages)
    }

    /// Marks every queued message for the session delivered and returns them.
    pub fn take_queued(&self, session_id: &str) -> Result<Vec<Message>> {
        self.take_queued_with_ack(session_id, false)
    }

    pub fn take_queued_with_ack(&self, session_id: &str, unacked: bool) -> Result<Vec<Message>> {
        let now = now_ms();
        let ids: Vec<i64> = self.with(|c| {
            let tx = c.unchecked_transaction()?;
            let ids = {
                let mut stmt = tx.prepare(
                    "SELECT m.id FROM messages m WHERE m.session_id = ?1 AND m.direction = 'to_agent'
                     AND m.delivery = 'queued' AND (
                       NOT EXISTS (SELECT 1 FROM conversations d WHERE d.session_id=?1 AND d.kind='desktop')
                       OR (CASE WHEN json_valid(m.meta) THEN json_type(m.meta, '$.relay_from') IS NOT NULL ELSE 0 END AND EXISTS
                         (SELECT 1 FROM conversation_turns active WHERE active.conversation_id='desktop:' || ?1 AND active.status='running' AND active.interrupted=0))
                       OR EXISTS (SELECT 1 FROM conversation_turns t JOIN conversations d ON d.id=t.conversation_id
                         WHERE t.legacy_message_id=m.id AND t.status='queued'
                         AND NOT EXISTS (SELECT 1 FROM sandbox_launches l WHERE l.session_id=?1 AND l.retired=0)
                         AND NOT EXISTS (SELECT 1 FROM conversation_turns other JOIN conversations c ON c.id=other.conversation_id
                           WHERE c.workspace=d.workspace AND (c.kind='terminal' OR EXISTS(SELECT 1 FROM sessions active_session WHERE active_session.id=c.session_id AND active_session.status!='ended')) AND ((other.status='running' AND other.interrupted=0) OR (other.status='queued' AND other.id<t.id))))) ORDER BY m.id",
                )?;
                stmt.query_map([session_id], |r| r.get(0))?
                    .collect::<rusqlite::Result<Vec<i64>>>()?
            };
            for id in &ids {
                tx.execute(
                    "INSERT OR IGNORE INTO conversation_legacy_messages (message_id,turn_id)
                     SELECT m.id, active.id FROM messages m JOIN conversation_turns active ON active.conversation_id='desktop:' || m.session_id AND active.status='running' AND active.interrupted=0
                     WHERE m.id=?1 AND CASE WHEN json_valid(m.meta) THEN json_type(m.meta, '$.relay_from') IS NOT NULL ELSE 0 END ORDER BY active.id LIMIT 1",
                    [id],
                )?;
                tx.execute(
                    "DELETE FROM conversation_turns WHERE legacy_message_id=?1 AND status='queued'
                     AND EXISTS (SELECT 1 FROM conversation_legacy_messages WHERE message_id=?1)",
                    [id],
                )?;
                tx.execute(
                    "UPDATE messages SET delivery = 'delivered', delivered_at = ?2 WHERE id = ?1",
                    params![id, now],
                )?;
                if unacked {
                    tx.execute("UPDATE conversation_turns SET acknowledged=0 WHERE legacy_message_id=?1", [id])?;
                }
            }
            tx.commit()?;
            Ok(ids)
        })?;
        ids.into_iter()
            .filter_map(|id| self.message(id).transpose())
            .collect()
    }

    pub fn queued(&self, session_id: &str) -> Result<Vec<Message>> {
        self.with(|c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {MESSAGE_COLUMNS} FROM messages WHERE session_id = ?1 AND direction = 'to_agent'
                 AND delivery = 'queued' ORDER BY id"
            ))?;
            stmt.query_map([session_id], message_from_row)?.collect()
        })
    }

    pub fn has_queued(&self, session_id: &str) -> Result<bool> {
        self.with(|c| {
            c.query_row(
                "SELECT EXISTS (SELECT 1 FROM messages WHERE session_id = ?1 AND direction = 'to_agent'
                 AND delivery = 'queued')",
                [session_id],
                |r| r.get(0),
            )
        })
    }

    /// Marks queued messages undeliverable (the session's context is gone).
    pub fn fail_queued(&self, session_id: &str) -> Result<Vec<Message>> {
        let queued = self.queued(session_id)?;
        self.with(|c| {
            c.execute(
                "UPDATE messages SET delivery = 'undeliverable' WHERE session_id = ?1 AND direction = 'to_agent'
                 AND delivery = 'queued'",
                [session_id],
            )
        })?;
        queued
            .iter()
            .filter_map(|m| self.message(m.id).transpose())
            .collect()
    }

    /// Marks the agent's messages read; returns how many changed.
    pub fn mark_read(&self, session_id: &str) -> Result<usize> {
        let now = now_ms();
        self.with(|c| {
            c.execute(
                "UPDATE messages SET read_at = ?2, delivery = 'read' WHERE session_id = ?1
                 AND direction = 'from_agent' AND read_at IS NULL",
                params![session_id, now],
            )
        })
    }

    /// Whether this exact reply was already sent since the last delivered message.
    pub fn agent_sent_reply_since_last_delivery(&self, session_id: &str, reply: &str) -> Result<bool> {
        self.with(|c| {
            c.query_row(
                "SELECT EXISTS (SELECT 1 FROM messages WHERE session_id = ?1 AND direction = 'from_agent'
                    AND kind IN ('text', 'reply', 'notify', 'question') AND TRIM(body) = ?2
                    AND id > COALESCE((SELECT MAX(id) FROM messages WHERE session_id = ?1
                        AND direction = 'to_agent' AND delivery != 'queued'), 0))",
                params![session_id, reply.trim()],
                |r| r.get(0),
            )
        })
    }

    // ── questions ───────────────────────────────────────────────────────────

    pub fn insert_question(&self, q: &Question) -> Result<()> {
        self.with(|c| {
            c.execute(
                &format!("INSERT INTO questions ({QUESTION_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)"),
                params![
                    q.id,
                    q.session_id,
                    q.message_id,
                    q.kind.as_str(),
                    q.prompt,
                    serde_json::to_string(&q.options).unwrap_or_else(|_| "[]".into()),
                    q.answer,
                    q.status.as_str(),
                    q.created_at,
                    q.answered_at,
                    q.expires_at
                ],
            )
        })?;
        Ok(())
    }

    pub fn question(&self, id: &str) -> Result<Option<Question>> {
        self.with(|c| {
            c.query_row(
                &format!("SELECT {QUESTION_COLUMNS} FROM questions WHERE id = ?1"),
                [id],
                question_from_row,
            )
                .optional()
        })
    }

    fn question_for_message(&self, message_id: i64) -> Result<Option<Question>> {
        self.with(|c| {
            c.query_row(
                &format!("SELECT {QUESTION_COLUMNS} FROM questions WHERE message_id = ?1"),
                [message_id],
                question_from_row,
            )
            .optional()
        })
    }

    /// Records an answer; returns false when the question is no longer pending.
    pub fn answer_question(&self, id: &str, answer: &str) -> Result<bool> {
        let now = now_ms();
        let n = self.with(|c| {
            c.execute(
                "UPDATE questions SET answer = ?2, status = 'answered', answered_at = ?3
                 WHERE id = ?1 AND status = 'pending' AND (expires_at IS NULL OR expires_at > ?3)
                 AND NOT EXISTS (SELECT 1 FROM conversation_legacy_messages m JOIN conversation_turns t ON t.id=m.turn_id WHERE m.message_id=questions.message_id AND (t.status!='running' OR t.interrupted=1))",
                params![id, answer, now],
            )
        })?;
        if n > 0 {
            self.with(|c| {
                c.execute(
                    "UPDATE messages SET read_at = COALESCE(read_at, ?2), delivery = 'read'
                     WHERE id = (SELECT message_id FROM questions WHERE id = ?1)",
                    params![id, now],
                )
            })?;
        }
        Ok(n > 0)
    }

    /// Expires pending questions past their deadline, or all of a session's when given.
    pub fn expire_questions(&self, session_id: Option<&str>) -> Result<Vec<Question>> {
        let now = now_ms();
        let ids: Vec<String> = self.with(|c| {
            let mut stmt = c.prepare(
                "SELECT id FROM questions WHERE status = 'pending'
                 AND ((?1 IS NOT NULL AND session_id = ?1) OR (?1 IS NULL AND expires_at IS NOT NULL AND expires_at < ?2))",
            )?;
            stmt.query_map(params![session_id, now], |r| r.get(0))?.collect()
        })?;
        for id in &ids {
            self.with(|c| {
                c.execute(
                    "UPDATE questions SET status = 'expired' WHERE id = ?1",
                    [id],
                )
            })?;
        }
        ids.iter()
            .filter_map(|id| self.question(id).transpose())
            .collect()
    }
}

/// A new task; the number and position are allocated by `Board::insert_task`.
pub struct NewTask<'a> {
    pub workspace: &'a str,
    pub title: &'a str,
    pub description: &'a str,
    pub priority: TaskPriority,
    pub status: TaskStatus,
    pub parent_id: Option<&'a str>,
}

/// Board queries inside one transaction (see `Db::board`).
pub struct Board<'a> {
    pub(crate) c: &'a Connection,
}

#[cfg(test)]
mod pipeline_round_tests {
    use super::*;

    #[test]
    fn report_paths_are_confined_idempotent_and_persisted() {
        let dir = std::env::temp_dir().join(format!("jgt-pipeline-path-{}", ulid::Ulid::generate()));
        let path = dir.join("hub.db");
        let head = "a".repeat(40);
        let db = Db::open(&path).unwrap();
        let mut task = db.board::<_, rusqlite::Error>(|b| b.insert_task(&NewTask {
            workspace: "/synthetic", title: "task", description: "", priority: TaskPriority::Normal,
            status: TaskStatus::Backlog, parent_id: None,
        })).unwrap();
        task.run_id = Some("run-1".into());
        let report = format!(".team/runs/run-1/worker-results/ci-failure-{}-{head}-0.md", task.key);
        db.board::<_, rusqlite::Error>(|b| {
            b.save(&task)?;
            b.insert_pipeline_round(&task.id, &head, None, 100)?;
            for bad in [format!("/{report}"), format!("../{report}"), report.replace("run-1", "run-2"), report.replace(&task.key, "JGT-999"), report.replace(&head, &"b".repeat(40))] {
                assert!(b.attach_pipeline_report_path(&task.id, 1, &head, &bad).is_err());
            }
            let attached = b.attach_pipeline_report_path(&task.id, 1, &head, &report)?;
            assert_eq!(b.attach_pipeline_report_path(&task.id, 1, &head, &report)?, attached);
            assert!(b.attach_pipeline_report_path(&task.id, 1, &head, &report.replace("-0.md", "-1.md")).is_err());
            Ok(())
        }).unwrap();
        drop(db);
        let db = Db::open(&path).unwrap();
        db.board::<_, rusqlite::Error>(|b| {
            assert_eq!(b.pipeline_round(&task.id, 1, &head)?.unwrap().report_path.as_deref(), Some(report.as_str()));
            Ok(())
        }).unwrap();
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pipeline_report_attachment_is_idempotent_and_cycle_scoped() {
        let dir = std::env::temp_dir().join(format!("jgt-pipeline-attach-{}", ulid::Ulid::generate()));
        let path = dir.join("hub.db");
        let head = "c".repeat(40);
        let db = Db::open(&path).unwrap();
        let task = db.board::<_, rusqlite::Error>(|b| b.insert_task(&NewTask {
            workspace: "/synthetic", title: "task", description: "", priority: TaskPriority::Normal,
            status: TaskStatus::Backlog, parent_id: None,
        })).unwrap();
        db.board::<_, rusqlite::Error>(|b| {
            let round = b.insert_pipeline_round(&task.id, &head, None, 100)?;
            assert_eq!(round.report_ref, None);
            assert_eq!(b.insert_pipeline_round(&task.id, &head, None, 101)?, round);
            assert!(b.attach_pipeline_report(&task.id, 1, &head, 0).is_err());
            assert!(b.attach_pipeline_report(&task.id, 1, &"d".repeat(40), 7).is_err());
            Ok(())
        }).unwrap();
        drop(db);
        let db = Db::open(&path).unwrap();
        db.board::<_, rusqlite::Error>(|b| {
            assert_eq!(b.pipeline_round(&task.id, 1, &head)?.unwrap().report_ref, None);
            let attached = b.attach_pipeline_report(&task.id, 1, &head, 7)?;
            assert_eq!((attached.ordinal, attached.created_at, attached.report_ref), (1, 100, Some(7)));
            assert_eq!(b.attach_pipeline_report(&task.id, 1, &head, 7)?, attached);
            assert!(b.attach_pipeline_report(&task.id, 1, &head, 8).is_err());
            b.c.execute("INSERT INTO task_review_cycles (task_id, cycle) VALUES (?1, 2)", [&task.id])?;
            assert!(b.attach_pipeline_report(&task.id, 1, &head, 7).is_err());
            assert_eq!(b.insert_pipeline_round(&task.id, &head, None, 200)?.ordinal, 1);
            assert_eq!(b.attach_pipeline_report(&task.id, 2, &head, 9)?.report_ref, Some(9));
            Ok(())
        }).unwrap();
        drop(db);
        let db = Db::open(&path).unwrap();
        db.board::<_, rusqlite::Error>(|b| {
            assert_eq!(b.pipeline_round(&task.id, 1, &head)?.unwrap().report_ref, Some(7));
            assert_eq!(b.pipeline_round(&task.id, 2, &head)?.unwrap().report_ref, Some(9));
            Ok(())
        }).unwrap();
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pipeline_rounds_survive_restart_and_legacy_migration() {
        let dir = std::env::temp_dir().join(format!("jgt-pipeline-test-{}", ulid::Ulid::generate()));
        let path = dir.join("hub.db");
        let head = "a".repeat(40);
        let next_head = "b".repeat(64);
        let db = Db::open(&path).unwrap();
        let task = db.board::<_, rusqlite::Error>(|b| b.insert_task(&NewTask {
            workspace: "/synthetic", title: "task", description: "", priority: TaskPriority::Normal,
            status: TaskStatus::Backlog, parent_id: None,
        })).unwrap();
        db.board::<_, rusqlite::Error>(|b| {
            let first = b.insert_pipeline_round(&task.id, &head, Some(10), 100)?;
            assert_eq!((first.cycle, first.ordinal), (1, 1));
            assert_eq!(b.insert_pipeline_round(&task.id, &head, Some(11), 101)?, first);
            assert_eq!(b.insert_pipeline_round(&task.id, &next_head, Some(12), 102)?.ordinal, 2);
            assert!(b.insert_pipeline_round(&task.id, "short", Some(1), 1).is_err());
            b.c.execute("INSERT INTO task_review_cycles (task_id, cycle) VALUES (?1, 2)", [&task.id])?;
            let reopened = b.insert_pipeline_round(&task.id, &head, Some(13), 103)?;
            assert_eq!((reopened.cycle, reopened.ordinal), (2, 1));
            Ok(())
        }).unwrap();
        drop(db);
        let db = Db::open(&path).unwrap();
        db.board::<_, rusqlite::Error>(|b| {
            assert_eq!(b.pipeline_round(&task.id, 1, &head)?.unwrap().report_ref, Some(10));
            assert_eq!(b.pipeline_round(&task.id, 1, &head)?.unwrap().report_path, None);
            assert_eq!(b.pipeline_round(&task.id, 2, &head)?.unwrap().report_ref, Some(13));
            Ok(())
        }).unwrap();
        drop(db);
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("ALTER TABLE task_pipeline_rounds RENAME TO current_rounds;
            CREATE TABLE task_pipeline_rounds (
                task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
                cycle INTEGER NOT NULL CHECK (cycle > 0), ordinal INTEGER NOT NULL CHECK (ordinal > 0),
                head TEXT NOT NULL CHECK (length(head) IN (40, 64) AND head NOT GLOB '*[^0-9a-f]*'),
                report_ref INTEGER NOT NULL CHECK (report_ref > 0), created_at INTEGER NOT NULL,
                PRIMARY KEY (task_id, cycle, ordinal), UNIQUE (task_id, cycle, head));
            INSERT INTO task_pipeline_rounds SELECT task_id, cycle, ordinal, head, report_ref, created_at FROM current_rounds;
            DROP TABLE current_rounds; PRAGMA user_version = 20;").unwrap();
        drop(conn);
        let db = Db::open(&path).unwrap();
        db.board::<_, rusqlite::Error>(|b| {
            assert_eq!(b.pipeline_round(&task.id, 1, &head)?.unwrap().report_ref, Some(10));
            assert_eq!(b.pipeline_round(&task.id, 2, &head)?.unwrap().report_ref, Some(13));
            assert_eq!(b.pipeline_round(&task.id, 1, &head)?.unwrap().report_path, None);
            assert_eq!(b.insert_pipeline_round(&task.id, &"e".repeat(40), None, 105)?.ordinal, 2);
            Ok(())
        }).unwrap();
        drop(db);
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("DROP TABLE task_pipeline_rounds; PRAGMA user_version = 19;").unwrap();
        drop(conn);
        let db = Db::open(&path).unwrap();
        db.board::<_, rusqlite::Error>(|b| {
            assert!(b.task(&task.id)?.is_some());
            assert_eq!(b.insert_pipeline_round(&task.id, &head, Some(14), 104)?.cycle, 2);
            Ok(())
        }).unwrap();
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TaskMergeBinding {
    pub binding_id: String,
    pub task_id: String,
    pub workspace: String,
    pub task_key: String,
    pub task_title: String,
    pub branch: String,
    pub reviewed_tree: Option<String>,
    pub policy: Git,
}

impl Board<'_> {
    /// Record one failure per head in the current cycle; a retry returns the original record.
    pub fn insert_pipeline_round(&self, task_id: &str, head: &str, report_ref: Option<i64>, created_at: i64) -> rusqlite::Result<jgt_core::PipelineFailureRound> {
        let cycle = self.review_cycle(task_id)?;
        self.c.execute("INSERT INTO task_pipeline_rounds (task_id, cycle, ordinal, head, report_ref, created_at)
            VALUES (?1, ?2, (SELECT COALESCE(MAX(ordinal), 0) + 1 FROM task_pipeline_rounds WHERE task_id = ?1 AND cycle = ?2), ?3, ?4, ?5)
            ON CONFLICT (task_id, cycle, head) DO NOTHING", params![task_id, cycle, head, report_ref, created_at])?;
        self.pipeline_round(task_id, cycle, head)?.ok_or(rusqlite::Error::QueryReturnedNoRows)
    }

    /// Attach a report once, scoped to the current cycle; retries with the same ID succeed.
    pub fn attach_pipeline_report(&self, task_id: &str, cycle: i64, head: &str, report_ref: i64) -> rusqlite::Result<jgt_core::PipelineFailureRound> {
        if report_ref <= 0 || self.review_cycle(task_id)? != cycle {
            return Err(rusqlite::Error::InvalidParameterName("invalid report reference or cycle".into()));
        }
        self.c.execute("UPDATE task_pipeline_rounds SET report_ref = ?4
            WHERE task_id = ?1 AND cycle = ?2 AND head = ?3 AND report_ref IS NULL",
            params![task_id, cycle, head, report_ref])?;
        let round = self.pipeline_round(task_id, cycle, head)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        if round.report_ref != Some(report_ref) {
            return Err(rusqlite::Error::InvalidParameterName("conflicting report reference".into()));
        }
        Ok(round)
    }

    /// Attach the task's confined CI report path once.
    pub fn attach_pipeline_report_path(&self, task_id: &str, cycle: i64, head: &str, report_path: &str) -> rusqlite::Result<jgt_core::PipelineFailureRound> {
        let task = self.task(task_id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        let invalid = || rusqlite::Error::InvalidParameterName("invalid report path or cycle".into());
        let run = task.run_id.as_deref().ok_or_else(invalid)?;
        if run.is_empty() || !run.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') || self.review_cycle(task_id)? != cycle {
            return Err(invalid());
        }
        let path = Path::new(report_path);
        jgt_core::confined::validate_file_path(path).map_err(|_| invalid())?;
        let prefix = format!(".team/runs/{run}/worker-results/ci-failure-{}-{head}-", task.key);
        let suffix = report_path.strip_prefix(&prefix).and_then(|s| s.strip_suffix(".md")).ok_or_else(invalid)?;
        if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid());
        }
        self.c.execute("UPDATE task_pipeline_rounds SET report_path = ?4
            WHERE task_id = ?1 AND cycle = ?2 AND head = ?3 AND report_path IS NULL",
            params![task_id, cycle, head, report_path])?;
        let round = self.pipeline_round(task_id, cycle, head)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        if round.report_path.as_deref() != Some(report_path) {
            return Err(rusqlite::Error::InvalidParameterName("conflicting report path".into()));
        }
        Ok(round)
    }

    pub fn pipeline_round(&self, task_id: &str, cycle: i64, head: &str) -> rusqlite::Result<Option<jgt_core::PipelineFailureRound>> {
        self.c.query_row("SELECT ordinal, report_ref, created_at, report_path FROM task_pipeline_rounds WHERE task_id = ?1 AND cycle = ?2 AND head = ?3",
            params![task_id, cycle, head], |row| Ok(jgt_core::PipelineFailureRound {
                task_id: task_id.into(), cycle, ordinal: row.get(0)?, head: head.into(), report_ref: row.get(1)?, created_at: row.get(2)?, report_path: row.get(3)?,
            })).optional()
    }

    pub(crate) fn review_cycle(&self, task_id: &str) -> rusqlite::Result<i64> {
        self.c.query_row("SELECT COALESCE((SELECT cycle FROM task_review_cycles WHERE task_id = ?1), 1)", [task_id], |row| row.get(0))
    }

    pub(crate) fn review_boundary(&self, task_id: &str, cycle: i64, round: i64) -> rusqlite::Result<Option<jgt_core::ReviewBoundary>> {
        self.c.query_row("SELECT branch, commit_id FROM task_review_boundaries WHERE task_id = ?1 AND cycle = ?2 AND round = ?3",
            params![task_id, cycle, round], |row| {
                let branch = row.get(0)?;
                let stored: String = row.get(1)?;
                let (commit_id, repositories) = if stored.starts_with('{') {
                    let repositories = serde_json::from_str(&stored).map_err(|err| rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, Box::new(err)))?;
                    (String::new(), repositories)
                } else { (stored, Default::default()) };
                Ok(jgt_core::ReviewBoundary { task_id: task_id.into(), cycle, round, branch, commit_id, repositories })
            }).optional()
    }

    pub(crate) fn review_at_round(&self, task_id: &str, round: i64) -> rusqlite::Result<Option<jgt_core::ReviewResult>> {
        self.c.query_row("SELECT result FROM task_review_history WHERE task_id = ?1 AND round = ?2
            AND cycle = COALESCE((SELECT cycle FROM task_review_cycles WHERE task_id = ?1), 1)", params![task_id, round], |row| {
            let result: String = row.get(0)?;
            serde_json::from_str(&result).map_err(|err| rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(err)))
        }).optional()
    }

    pub(crate) fn review_history(&self, task_id: &str) -> rusqlite::Result<Vec<jgt_core::ReviewResult>> {
        let mut stmt = self.c.prepare("SELECT result FROM task_review_history WHERE task_id = ?1
            AND cycle = COALESCE((SELECT cycle FROM task_review_cycles WHERE task_id = ?1), 1)
            ORDER BY round DESC LIMIT 3")?;
        let rows = stmt.query_map([task_id], |row| row.get::<_, String>(0))?;
        let mut history = Vec::new();
        for row in rows {
            if let Ok(result) = serde_json::from_str(&row?) { history.push(result); }
        }
        history.reverse();
        Ok(history)
    }
    pub(crate) fn used_pr(&self, task_id: &str, number: u64) -> rusqlite::Result<bool> {
        self.c.query_row("SELECT EXISTS(SELECT 1 FROM task_used_prs WHERE task_id = ?1 AND number = ?2)", params![task_id, number.to_string()], |row| row.get(0))
    }

    pub(crate) fn remember_pr(&self, task_id: &str, number: u64) -> rusqlite::Result<()> {
        self.c.execute("INSERT OR IGNORE INTO task_used_prs (task_id, number) VALUES (?1, ?2)", params![task_id, number.to_string()])?;
        Ok(())
    }
    pub fn task(&self, id: &str) -> rusqlite::Result<Option<Task>> {
        let mut task = self.c
            .query_row(
                &format!("SELECT {TASK_COLUMNS} FROM tasks t WHERE t.id = ?1"),
                [id],
                task_from_row,
            )
            .optional()?;
        if let Some(task) = &mut task { task.review_history = self.review_history(&task.id)?; }
        Ok(task)
    }

    pub fn task_by_key(&self, workspace: &str, number: i64) -> rusqlite::Result<Option<Task>> {
        let mut task = self.c
            .query_row(
                &format!(
                    "SELECT {TASK_COLUMNS} FROM tasks t WHERE t.workspace = ?1 AND t.number = ?2"
                ),
                params![workspace, number],
                task_from_row,
            )
            .optional()?;
        if let Some(task) = &mut task { task.review_history = self.review_history(&task.id)?; }
        Ok(task)
    }

    pub(crate) fn task_merge_binding(
        &self,
        task_id: &str,
    ) -> rusqlite::Result<Option<TaskMergeBinding>> {
        self.c
            .query_row(
                "SELECT binding_id, task_id, workspace, task_key, task_title, branch, branch_pattern,
                        auto_commit, auto_push, auto_open_pr, auto_merge_pr, reviewed_tree
                 FROM task_merge_bindings WHERE task_id = ?1",
                [task_id],
                |row| {
                    Ok(TaskMergeBinding {
                        binding_id: row.get(0)?,
                        task_id: row.get(1)?,
                        workspace: row.get(2)?,
                        task_key: row.get(3)?,
                        task_title: row.get(4)?,
                        branch: row.get(5)?,
                        reviewed_tree: row.get(11)?,
                        policy: Git {
                            branch_pattern: row.get(6)?,
                            auto_commit: row.get(7)?,
                            auto_push: row.get(8)?,
                            auto_open_pr: row.get(9)?,
                            auto_merge_pr: row.get(10)?,
                        },
                    })
                },
            )
            .optional()
    }

    pub(crate) fn bind_task_merge_branch(
        &self,
        task: &Task,
        branch: &str,
        policy: &Git,
        reviewed_tree: Option<&str>,
    ) -> rusqlite::Result<()> {
        self.c.execute(
            "INSERT INTO task_merge_bindings (
                task_id, binding_id, workspace, task_key, task_title, branch, branch_pattern,
                auto_commit, auto_push, auto_open_pr, auto_merge_pr, reviewed_tree
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT (task_id) DO UPDATE SET
                binding_id = excluded.binding_id,
                workspace = excluded.workspace,
                task_key = excluded.task_key,
                task_title = excluded.task_title,
                branch = excluded.branch,
                branch_pattern = excluded.branch_pattern,
                auto_commit = excluded.auto_commit,
                auto_push = excluded.auto_push,
                auto_open_pr = excluded.auto_open_pr,
                auto_merge_pr = excluded.auto_merge_pr,
                reviewed_tree = excluded.reviewed_tree",
            params![
                task.id,
                ulid::Ulid::generate().to_string(),
                task.workspace,
                task.key,
                task.title,
                branch,
                policy.branch_pattern,
                policy.auto_commit,
                policy.auto_push,
                policy.auto_open_pr,
                policy.auto_merge_pr,
                reviewed_tree,
            ],
        )?;
        Ok(())
    }

    pub(crate) fn clear_task_merge_binding(&self, task_id: &str) -> rusqlite::Result<()> {
        self.c.execute(
            "DELETE FROM task_merge_bindings WHERE task_id = ?1",
            [task_id],
        )?;
        Ok(())
    }

    /// A workspace's tasks in Board order: column, then position.
    pub fn tasks(&self, workspace: &str, include_archived: bool) -> rusqlite::Result<Vec<Task>> {
        let mut stmt = self.c.prepare(&format!(
            "SELECT {TASK_COLUMNS} FROM tasks t WHERE t.workspace = ?1 AND (?2 OR t.archived = 0)
             ORDER BY {}, t.position, t.number",
            column_order()
        ))?;
        stmt.query_map(params![workspace, include_archived], task_from_row)?
            .collect()
    }

    /// Creates a task with the workspace's next key, at the top of its column.
    pub fn insert_task(&self, new: &NewTask) -> rusqlite::Result<Task> {
        let now = now_ms();
        self.c.execute(
            "INSERT INTO task_counters (workspace, next) VALUES (?1, 1) ON CONFLICT (workspace) DO NOTHING",
            [new.workspace],
        )?;
        let number: i64 = self.c.query_row(
            "SELECT next FROM task_counters WHERE workspace = ?1",
            [new.workspace],
            |r| r.get(0),
        )?;
        self.c.execute(
            "UPDATE task_counters SET next = next + 1 WHERE workspace = ?1",
            [new.workspace],
        )?;
        let id = ulid::Ulid::generate().to_string();
        let mut ids = self.column_ids(new.workspace, new.status.as_str(), "")?;
        ids.insert(0, id.clone());
        self.c.execute(
            "INSERT INTO tasks (id, workspace, number, title, description, status, position, priority, parent_id,
                created_at, updated_at, round_limit)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7, ?8, ?9, ?9, ?10)",
            params![
                id,
                new.workspace,
                number,
                new.title,
                new.description,
                new.status.as_str(),
                new.priority.as_str(),
                new.parent_id,
                now,
                jgt_core::ROUND_LIMIT
            ],
        )?;
        self.renumber(&ids)?;
        self.task(&id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)
    }

    /// Writes every field of `task` except its column and position (see `place`).
    pub fn save(&self, task: &Task) -> rusqlite::Result<()> {
        self.c.execute(
            "UPDATE tasks SET title = ?2, description = ?3, details = ?4, priority = ?5, waiting = ?6,
                review_rounds = ?7, round_limit = ?8, test_result = ?9, review_result = ?10, run_id = ?11,
                worktree = ?12, parent_id = ?13, done_at = ?14, archived = ?15, pr_url = ?16,
                pipeline_status = ?17, updated_at = ?18, repository_prs = ?19
             WHERE id = ?1",
            params![
                task.id,
                task.title,
                task.description,
                task.details,
                task.priority.as_str(),
                to_json(&task.waiting),
                task.review_rounds,
                task.round_limit,
                to_json(&task.test_result),
                to_json(&task.review_result),
                task.run_id,
                task.worktree,
                task.parent_id,
                task.done_at,
                task.archived,
                task.pr_url,
                task.pipeline_status.as_str(),
                now_ms(),
                serde_json::to_string(&task.repository_prs).unwrap_or_default()
            ],
        )?;
        Ok(())
    }

    /// Writes only the named columns of a task (plus `updated_at`), so an edit cannot overwrite
    /// what other writes changed. Column names come from the hub, never from a request.
    pub fn set_columns(
        &self,
        id: &str,
        columns: &[(&str, &dyn rusqlite::ToSql)],
    ) -> rusqlite::Result<()> {
        let sets: String = columns
            .iter()
            .enumerate()
            .map(|(i, (name, _))| format!("{name} = ?{}, ", i + 3))
            .collect();
        let sql = format!("UPDATE tasks SET {sets}updated_at = ?2 WHERE id = ?1");
        let now = now_ms();
        let mut values: Vec<&dyn rusqlite::ToSql> = vec![&id, &now];
        values.extend(columns.iter().map(|(_, v)| *v));
        self.c.execute(&sql, values.as_slice())?;
        Ok(())
    }

    /// Puts a task in column `to` at index `position` (the end when absent) and renumbers that
    /// column from 0. A task leaving its column closes the gap it leaves there (see `compact`).
    pub fn place(
        &self,
        id: &str,
        workspace: &str,
        to: TaskStatus,
        position: Option<i64>,
    ) -> rusqlite::Result<()> {
        let from: String =
            self.c
                .query_row("SELECT status FROM tasks WHERE id = ?1", [id], |r| r.get(0))?;
        let mut ids = self.column_ids(workspace, to.as_str(), id)?;
        let at = position.map_or(ids.len(), |p| p.clamp(0, ids.len() as i64) as usize);
        ids.insert(at, id.to_string());
        self.c.execute(
            "UPDATE tasks SET status = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, to.as_str(), now_ms()],
        )?;
        self.renumber(&ids)?;
        if from != to.as_str() {
            self.compact(workspace, &from)?;
        }
        Ok(())
    }

    /// The ids of a column's tasks in order, without archived tasks and `except`.
    fn column_ids(
        &self,
        workspace: &str,
        status: &str,
        except: &str,
    ) -> rusqlite::Result<Vec<String>> {
        let mut stmt = self.c.prepare(
            "SELECT id FROM tasks WHERE workspace = ?1 AND status = ?2 AND id != ?3 AND archived = 0
             ORDER BY position, number",
        )?;
        stmt.query_map(params![workspace, status, except], |r| r.get(0))?
            .collect()
    }

    fn renumber(&self, ids: &[String]) -> rusqlite::Result<()> {
        let mut stmt = self
            .c
            .prepare("UPDATE tasks SET position = ?2 WHERE id = ?1")?;
        for (i, id) in ids.iter().enumerate() {
            stmt.execute(params![id, i as i64])?;
        }
        Ok(())
    }

    /// Numbers a column's tasks from 0 again, so positions stay the index the app places cards by.
    fn compact(&self, workspace: &str, status: &str) -> rusqlite::Result<()> {
        self.renumber(&self.column_ids(workspace, status, "")?)
    }

    /// Deletes a task and closes the gap it leaves in its column.
    pub fn delete_task(&self, id: &str) -> rusqlite::Result<bool> {
        let column: Option<(String, String)> = self
            .c
            .query_row(
                "SELECT workspace, status FROM tasks WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((workspace, status)) = column else {
            return Ok(false);
        };
        self.c.execute("DELETE FROM tasks WHERE id = ?1", [id])?;
        self.compact(&workspace, &status)?;
        Ok(true)
    }

    /// Done tasks finished before `cutoff` (ms) and not archived yet, in every workspace.
    pub fn done_before(&self, cutoff: i64) -> rusqlite::Result<Vec<String>> {
        let mut stmt = self.c.prepare(
            "SELECT id FROM tasks WHERE status = 'done' AND archived = 0 AND done_at IS NOT NULL AND done_at < ?1",
        )?;
        stmt.query_map([cutoff], |r| r.get(0))?.collect()
    }

    /// Hides a task from the Board (K15) and closes the gap it leaves in its column.
    pub fn archive(&self, id: &str) -> rusqlite::Result<()> {
        let (workspace, status): (String, String) = self.c.query_row(
            "SELECT workspace, status FROM tasks WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        self.set_columns(id, &[("archived", &true as &dyn rusqlite::ToSql)])?;
        self.compact(&workspace, &status)
    }

    pub fn dependency_would_cycle(&self, task: &str, prerequisite: &str) -> rusqlite::Result<bool> {
        self.c.query_row(
            "WITH RECURSIVE reachable(id) AS (
                SELECT ?2 UNION SELECT d.prerequisite_id
                FROM reachable r JOIN task_dependencies d ON d.task_id = r.id
             ) SELECT EXISTS(SELECT 1 FROM reachable WHERE id = ?1)",
            params![task, prerequisite],
            |row| row.get(0),
        )
    }

    pub fn dependent_ids(&self, task: &str) -> rusqlite::Result<Vec<String>> {
        let mut query = self.c.prepare("SELECT task_id FROM task_dependencies WHERE prerequisite_id = ?1")?;
        query.query_map([task], |row| row.get(0))?.collect()
    }

    /// Tasks of the workspace the team is working on (Working, Testing, Review), except `except`.
    pub fn count_in_progress(&self, workspace: &str, except: &str) -> rusqlite::Result<i64> {
        self.c.query_row(
            "SELECT COUNT(*) FROM tasks t WHERE t.workspace = ?1 AND t.id != ?2
             AND t.status IN ('working', 'testing', 'review') AND t.archived = 0
             AND NOT EXISTS (SELECT 1 FROM task_dependency_pauses WHERE task_id = t.id)",
            params![workspace, except],
            |r| r.get(0),
        )
    }

    pub fn insert_event(
        &self,
        task_id: &str,
        kind: TaskEventKind,
        actor: &Actor,
        body: &str,
        meta: &serde_json::Value,
    ) -> rusqlite::Result<TaskEvent> {
        let meta = if meta.is_null() {
            "{}".to_string()
        } else {
            meta.to_string()
        };
        self.c.execute(
            "INSERT INTO task_events (task_id, kind, actor, body, meta, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![task_id, kind.as_str(), serde_json::to_string(actor).unwrap_or_default(), body, meta, now_ms()],
        )?;
        let id = self.c.last_insert_rowid();
        self.c.query_row(
            &format!("SELECT {TASK_EVENT_COLUMNS} FROM task_events WHERE id = ?1"),
            [id],
            task_event_from_row,
        )
    }

    /// A task's activity log, oldest first.
    pub fn events(&self, task_id: &str) -> rusqlite::Result<Vec<TaskEvent>> {
        let mut stmt = self.c.prepare(&format!(
            "SELECT {TASK_EVENT_COLUMNS} FROM task_events WHERE task_id = ?1 ORDER BY id"
        ))?;
        stmt.query_map([task_id], task_event_from_row)?.collect()
    }

    /// Whether the user put the task on the queue (created it there, or moved it there).
    pub fn queued_by_user(&self, task_id: &str) -> rusqlite::Result<bool> {
        self.c.query_row(
            "SELECT EXISTS (SELECT 1 FROM task_events WHERE task_id = ?1
                AND json_extract(actor, '$.kind') = 'user'
                AND ((kind = 'moved' AND json_extract(meta, '$.to') = 'on_queue')
                    OR (kind = 'created' AND json_extract(meta, '$.status') = 'on_queue')))",
            [task_id],
            |r| r.get(0),
        )
    }

    /// Every task with a *Waiting* flag, in any workspace.
    pub fn waiting_tasks(&self) -> rusqlite::Result<Vec<Task>> {
        let ids: Vec<String> = self
            .c
            .prepare("SELECT id FROM tasks WHERE waiting IS NOT NULL")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        ids.iter()
            .filter_map(|id| self.task(id).transpose())
            .collect()
    }

    /// Tasks in Working, Testing or Review across all workspaces with each task's last activity timestamp.
    pub fn in_progress_tasks(&self) -> rusqlite::Result<Vec<(Task, i64)>> {
        let mut stmt = self.c.prepare(&format!(
            "SELECT {TASK_COLUMNS}, MAX(t.updated_at, COALESCE((SELECT MAX(e.created_at) FROM task_events e WHERE e.task_id = t.id), 0)) AS last_activity
             FROM tasks t WHERE t.status IN ('working', 'testing', 'review') AND t.archived = 0"
        ))?;
        stmt.query_map([], |row| Ok((task_from_row(row)?, row.get("last_activity")?)))?
            .collect()
    }

    /// Whether a K8 decision taking the task away from the team (take over, stop) was made.
    pub fn taken_from_team(&self, task_id: &str) -> rusqlite::Result<bool> {
        self.c.query_row(
            "SELECT EXISTS (SELECT 1 FROM task_events WHERE task_id = ?1 AND kind = 'decision'
                AND json_extract(meta, '$.choice') IN ('take_over', 'stop'))",
            [task_id],
            |r| r.get(0),
        )
    }
}
