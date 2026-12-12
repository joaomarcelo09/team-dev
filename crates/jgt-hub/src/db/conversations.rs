use super::{Db, LEGACY_COORDINATOR_HANDOFF, now_ms};
use jgt_core::{Question, api::{Conversation, ConversationMessage, ConversationTurn as Turn}};
use rusqlite::{OptionalExtension, params};

pub(super) const PENDING_QUESTION_TRIGGER: &str = r#"
DROP TRIGGER IF EXISTS desktop_conversation_reply;
CREATE TRIGGER desktop_conversation_reply AFTER INSERT ON messages
WHEN NEW.direction = 'from_agent'
BEGIN
    INSERT OR IGNORE INTO conversation_legacy_messages (message_id, turn_id)
        SELECT NEW.id, id FROM conversation_turns
        WHERE conversation_id='desktop:' || NEW.session_id AND status='running' AND interrupted=0
        ORDER BY id DESC LIMIT 1;
    UPDATE conversation_turns SET status='completed'
        WHERE NEW.kind='reply' AND conversation_id='desktop:' || NEW.session_id AND status='running'
            AND interrupted=0 AND claim_owner IS NULL
            AND NOT EXISTS (SELECT 1 FROM questions q WHERE q.session_id=NEW.session_id AND q.status='pending'
                AND (q.expires_at IS NULL OR q.expires_at>(julianday('now')-2440587.5)*86400000)
                AND COALESCE((SELECT turn_id FROM conversation_legacy_messages WHERE message_id=q.message_id),
                    (SELECT id FROM conversation_turns WHERE conversation_id='desktop:' || NEW.session_id AND legacy_message_id<=q.message_id ORDER BY legacy_message_id DESC LIMIT 1))=conversation_turns.id);
END;
"#;

pub(super) const CLAIM_OWNER_SCHEMA: &str = r#"
ALTER TABLE conversation_turns ADD COLUMN claim_owner TEXT;
DROP TRIGGER IF EXISTS desktop_conversation_reply;
CREATE TRIGGER desktop_conversation_reply AFTER INSERT ON messages
WHEN NEW.direction = 'from_agent'
BEGIN
    INSERT OR IGNORE INTO conversation_legacy_messages (message_id, turn_id)
        SELECT NEW.id, id FROM conversation_turns
        WHERE conversation_id='desktop:' || NEW.session_id AND status='running' AND interrupted=0
        ORDER BY id DESC LIMIT 1;
    UPDATE conversation_turns SET status='completed'
        WHERE NEW.kind='reply' AND conversation_id='desktop:' || NEW.session_id AND status='running'
            AND interrupted=0 AND claim_owner IS NULL;
END;
"#;

pub(super) const INTERRUPTION_TRIGGER: &str = r#"
DROP TRIGGER IF EXISTS desktop_conversation_reply;
CREATE TRIGGER desktop_conversation_reply AFTER INSERT ON messages
WHEN NEW.direction = 'from_agent'
BEGIN
    INSERT OR IGNORE INTO conversation_legacy_messages (message_id, turn_id)
        SELECT NEW.id, id FROM conversation_turns
        WHERE conversation_id='desktop:' || NEW.session_id AND status='running' AND interrupted=0
        ORDER BY id DESC LIMIT 1;
    UPDATE conversation_turns SET status='completed'
        WHERE NEW.kind='reply' AND conversation_id='desktop:' || NEW.session_id AND status='running' AND interrupted=0;
END;
"#;

pub(super) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS conversations (
    id TEXT PRIMARY KEY,
    workspace TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('desktop', 'terminal')),
    session_id TEXT UNIQUE,
    created_at INTEGER NOT NULL,
    harness_thread TEXT
);
CREATE UNIQUE INDEX IF NOT EXISTS terminal_conversation ON conversations(workspace) WHERE kind = 'terminal';
CREATE TABLE IF NOT EXISTS conversation_turns (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    legacy_message_id INTEGER UNIQUE REFERENCES messages(id) ON DELETE CASCADE,
    status TEXT NOT NULL CHECK (status IN ('queued', 'running', 'completed', 'failed')),
    acknowledged INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS conversation_turn_order ON conversation_turns(conversation_id, id);
CREATE TABLE IF NOT EXISTS conversation_legacy_messages (
    message_id INTEGER PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
    turn_id INTEGER NOT NULL REFERENCES conversation_turns(id) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS conversation_messages (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    turn_id INTEGER NOT NULL REFERENCES conversation_turns(id) ON DELETE CASCADE,
    session_id TEXT NOT NULL,
    direction TEXT NOT NULL,
    kind TEXT NOT NULL,
    body TEXT NOT NULL,
    meta TEXT NOT NULL DEFAULT '{}',
    delivery TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    delivered_at INTEGER,
    read_at INTEGER
);
CREATE INDEX IF NOT EXISTS conversation_message_order ON conversation_messages(conversation_id, id);
CREATE TABLE IF NOT EXISTS conversation_questions (
    id TEXT PRIMARY KEY,
    conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    turn_id INTEGER NOT NULL REFERENCES conversation_turns(id) ON DELETE CASCADE,
    message_id INTEGER NOT NULL REFERENCES conversation_messages(id) ON DELETE CASCADE,
    kind TEXT NOT NULL,
    prompt TEXT NOT NULL,
    options TEXT NOT NULL,
    answer TEXT,
    status TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    answered_at INTEGER,
    expires_at INTEGER
);
INSERT OR IGNORE INTO conversations (id, workspace, kind, session_id, created_at)
    SELECT 'desktop:' || id, COALESCE(sandbox_project,cwd,''), 'desktop', id, created_at FROM sessions WHERE role = 'coordinator';
INSERT OR IGNORE INTO conversation_turns (conversation_id, legacy_message_id, status, acknowledged, created_at)
    SELECT 'desktop:' || s.id, m.id,
        CASE WHEN EXISTS(SELECT 1 FROM questions q WHERE q.session_id=s.id AND q.status='pending' AND q.message_id<COALESCE((SELECT MIN(id) FROM messages WHERE session_id=s.id AND direction='to_agent'),9223372036854775807)) THEN 'running' ELSE 'completed' END,
        1, m.created_at FROM sessions s JOIN messages m ON m.id=(SELECT MIN(id) FROM messages WHERE session_id=s.id)
    WHERE s.role='coordinator' AND m.direction != 'to_agent';
INSERT OR IGNORE INTO conversation_turns (conversation_id, legacy_message_id, status, acknowledged, created_at)
    SELECT 'desktop:' || m.session_id, m.id, CASE WHEN m.delivery = 'queued' THEN 'queued'
        WHEN EXISTS(SELECT 1 FROM questions q WHERE q.session_id=m.session_id AND q.status='pending' AND q.message_id>=m.id
            AND q.message_id<COALESCE((SELECT MIN(nxt.id) FROM messages nxt WHERE nxt.session_id=m.session_id AND nxt.direction='to_agent' AND nxt.id>m.id),9223372036854775807)) THEN 'running'
        WHEN m.id=(SELECT MAX(latest.id) FROM messages latest WHERE latest.session_id=m.session_id AND latest.direction='to_agent' AND latest.delivery!='queued')
            AND NOT EXISTS(SELECT 1 FROM messages reply WHERE reply.session_id=m.session_id AND reply.id>m.id AND reply.direction='from_agent' AND reply.kind='reply') THEN 'running'
        ELSE 'completed' END,
        CASE WHEN m.delivery = 'queued' THEN 0 ELSE 1 END, m.created_at
    FROM messages m JOIN sessions s ON s.id = m.session_id
    WHERE s.role = 'coordinator' AND m.direction = 'to_agent' ORDER BY m.id;
CREATE TRIGGER IF NOT EXISTS desktop_conversation_role AFTER UPDATE OF role ON sessions
WHEN NEW.role = 'coordinator'
BEGIN
    INSERT OR IGNORE INTO conversations (id, workspace, kind, session_id, created_at)
        VALUES ('desktop:' || NEW.id, COALESCE(NEW.sandbox_project,NEW.cwd,''), 'desktop', NEW.id, NEW.created_at);
    INSERT OR IGNORE INTO conversation_turns (conversation_id, legacy_message_id, status, acknowledged, created_at)
        SELECT 'desktop:' || NEW.id, m.id, CASE WHEN EXISTS(SELECT 1 FROM questions q WHERE q.session_id=NEW.id AND q.status='pending' AND q.message_id<COALESCE((SELECT MIN(id) FROM messages WHERE session_id=NEW.id AND direction='to_agent'),9223372036854775807)) THEN 'running' ELSE 'completed' END, 1, m.created_at
        FROM messages m WHERE m.id=(SELECT MIN(id) FROM messages WHERE session_id=NEW.id) AND m.direction!='to_agent';
    INSERT OR IGNORE INTO conversation_turns (conversation_id, legacy_message_id, status, acknowledged, created_at)
        SELECT 'desktop:' || NEW.id, id, CASE WHEN delivery = 'queued' THEN 'queued' ELSE 'completed' END,
            CASE WHEN delivery = 'queued' THEN 0 ELSE 1 END, created_at
        FROM messages WHERE session_id = NEW.id AND direction = 'to_agent' ORDER BY id;
END;
CREATE TRIGGER IF NOT EXISTS desktop_conversation_message AFTER INSERT ON messages
WHEN NEW.direction = 'to_agent' AND EXISTS (SELECT 1 FROM sessions WHERE id = NEW.session_id AND role = 'coordinator')
BEGIN
    INSERT OR IGNORE INTO conversations (id, workspace, kind, session_id, created_at)
        SELECT 'desktop:' || id, COALESCE(sandbox_project,cwd,''), 'desktop', id, created_at FROM sessions WHERE id = NEW.session_id;
    INSERT INTO conversation_turns (conversation_id, legacy_message_id, status, acknowledged, created_at)
        VALUES ('desktop:' || NEW.session_id, NEW.id, CASE WHEN NEW.delivery = 'queued' THEN 'queued' ELSE 'running' END, 0, NEW.created_at);
END;
CREATE TRIGGER IF NOT EXISTS desktop_conversation_reply AFTER INSERT ON messages
WHEN NEW.direction = 'from_agent' AND NEW.kind = 'reply'
BEGIN
    UPDATE conversation_turns SET status='completed' WHERE conversation_id='desktop:' || NEW.session_id AND status='running';
END;
CREATE TRIGGER IF NOT EXISTS desktop_conversation_delivery AFTER UPDATE OF delivery ON messages
WHEN NEW.direction = 'to_agent' AND OLD.delivery != NEW.delivery
BEGIN
    UPDATE conversation_turns SET acknowledged=1, status = CASE NEW.delivery WHEN 'queued' THEN 'queued' WHEN 'undeliverable' THEN 'failed' ELSE 'running' END
        WHERE legacy_message_id = NEW.id;
END;
"#;

pub(super) const LEGACY_ASSOCIATIONS: &str = r#"
INSERT OR IGNORE INTO conversation_legacy_messages (message_id, turn_id)
    SELECT m.id, COALESCE(
        (SELECT t.id FROM conversation_turns t JOIN messages input ON input.id=t.legacy_message_id
         WHERE t.conversation_id='desktop:' || m.session_id AND input.direction='to_agent'
           AND input.id<m.id AND input.delivery!='queued' AND input.delivery!='undeliverable'
           AND COALESCE(input.delivered_at, input.created_at)<=m.created_at
         ORDER BY COALESCE(input.delivered_at, input.created_at) DESC, input.id DESC LIMIT 1),
        (SELECT t.id FROM conversation_turns t WHERE t.conversation_id='desktop:' || m.session_id
         AND t.legacy_message_id<=m.id ORDER BY t.legacy_message_id DESC LIMIT 1))
    FROM messages m WHERE m.direction='from_agent'
      AND EXISTS (SELECT 1 FROM conversation_turns t WHERE t.conversation_id='desktop:' || m.session_id AND t.legacy_message_id<=m.id);
UPDATE conversation_turns SET status='running' WHERE status='completed'
    AND id IN (SELECT x.turn_id FROM conversation_legacy_messages x JOIN questions q ON q.message_id=x.message_id
        JOIN messages input ON input.id=conversation_turns.legacy_message_id
        WHERE q.status='pending' AND input.direction='to_agent' AND input.delivery NOT IN ('queued','undeliverable'));
DROP TRIGGER IF EXISTS desktop_conversation_reply;
CREATE TRIGGER desktop_conversation_reply AFTER INSERT ON messages
WHEN NEW.direction = 'from_agent'
BEGIN
    INSERT OR IGNORE INTO conversation_legacy_messages (message_id, turn_id)
        SELECT NEW.id, id FROM conversation_turns
        WHERE conversation_id='desktop:' || NEW.session_id AND status='running'
        ORDER BY id DESC LIMIT 1;
    UPDATE conversation_turns SET status='completed'
        WHERE NEW.kind='reply' AND conversation_id='desktop:' || NEW.session_id AND status='running';
END;
"#;

pub(super) const INITIAL_TURN_ASSOCIATIONS: &str = r#"
UPDATE conversation_legacy_messages SET turn_id=(
    SELECT initial.id FROM conversation_turns initial JOIN messages first ON first.id=initial.legacy_message_id
    JOIN messages agent ON agent.id=conversation_legacy_messages.message_id
    WHERE initial.conversation_id='desktop:' || agent.session_id AND first.direction='from_agent'
      AND first.id=(SELECT MIN(id) FROM messages WHERE session_id=agent.session_id)
)
WHERE EXISTS (
    SELECT 1 FROM messages agent
    JOIN conversation_turns mapped ON mapped.id=conversation_legacy_messages.turn_id
    JOIN messages input ON input.id=mapped.legacy_message_id
    JOIN conversation_turns initial ON initial.conversation_id=mapped.conversation_id
    JOIN messages first ON first.id=initial.legacy_message_id
    WHERE agent.id=conversation_legacy_messages.message_id AND input.direction='to_agent'
      AND input.delivery IN ('queued','undeliverable') AND first.direction='from_agent'
      AND first.id=(SELECT MIN(id) FROM messages WHERE session_id=agent.session_id)
      AND NOT EXISTS (SELECT 1 FROM messages delivered WHERE delivered.session_id=agent.session_id
          AND delivered.direction='to_agent' AND delivered.id<agent.id
          AND delivered.delivery NOT IN ('queued','undeliverable')
          AND COALESCE(delivered.delivered_at,delivered.created_at)<=agent.created_at)
);
UPDATE conversation_turns SET status='running' WHERE status='completed'
    AND id IN (SELECT x.turn_id FROM conversation_legacy_messages x JOIN questions q ON q.message_id=x.message_id
        JOIN messages first ON first.id=conversation_turns.legacy_message_id
        WHERE q.status='pending' AND first.direction='from_agent');
"#;

pub(super) const ACTIVE_INITIAL_TURNS: &str = r#"
DROP TRIGGER IF EXISTS desktop_conversation_role;
CREATE TRIGGER desktop_conversation_role AFTER UPDATE OF role ON sessions
WHEN NEW.role = 'coordinator'
BEGIN
    INSERT OR IGNORE INTO conversations (id, workspace, kind, session_id, created_at)
        VALUES ('desktop:' || NEW.id, COALESCE(NEW.sandbox_project,NEW.cwd,''), 'desktop', NEW.id, NEW.created_at);
    INSERT OR IGNORE INTO conversation_turns (conversation_id, legacy_message_id, status, acknowledged, created_at)
        SELECT 'desktop:' || NEW.id, m.id, CASE WHEN EXISTS(SELECT 1 FROM questions q WHERE q.session_id=NEW.id AND q.status='pending' AND q.message_id<COALESCE((SELECT MIN(id) FROM messages WHERE session_id=NEW.id AND direction='to_agent'),9223372036854775807)) THEN 'running' ELSE 'completed' END, 1, m.created_at
        FROM messages m WHERE m.id=(SELECT MIN(id) FROM messages WHERE session_id=NEW.id AND direction!='system') AND m.direction='from_agent';
    INSERT OR IGNORE INTO conversation_turns (conversation_id, legacy_message_id, status, acknowledged, created_at)
        SELECT 'desktop:' || NEW.id, id, CASE WHEN delivery = 'queued' THEN 'queued' ELSE 'completed' END,
            CASE WHEN delivery = 'queued' THEN 0 ELSE 1 END, created_at
        FROM messages WHERE session_id = NEW.id AND direction = 'to_agent' ORDER BY id;
    INSERT INTO conversation_turns (conversation_id,status,acknowledged,created_at)
        SELECT 'desktop:' || NEW.id, 'running', 1, NEW.updated_at
        WHERE NEW.status='active' AND OLD.role IS NOT 'coordinator'
          AND NOT EXISTS (SELECT 1 FROM conversation_turns WHERE conversation_id='desktop:' || NEW.id);
END;
CREATE TRIGGER IF NOT EXISTS desktop_initial_turn_active AFTER UPDATE OF status ON sessions
WHEN NEW.role='coordinator' AND NEW.status='active' AND OLD.status!='active'
BEGIN
    INSERT OR IGNORE INTO conversations (id, workspace, kind, session_id, created_at)
        VALUES ('desktop:' || NEW.id, COALESCE(NEW.sandbox_project,NEW.cwd,''), 'desktop', NEW.id, NEW.created_at);
    INSERT INTO conversation_turns (conversation_id,status,acknowledged,created_at)
        SELECT 'desktop:' || NEW.id, 'running', 1, NEW.updated_at
        WHERE NOT EXISTS (SELECT 1 FROM conversation_turns WHERE conversation_id='desktop:' || NEW.id);
END;
"#;

fn conversation(row: &rusqlite::Row<'_>) -> rusqlite::Result<Conversation> {
    Ok(Conversation { id: row.get(0)?, workspace: row.get(1)?, kind: row.get(2)?, session_id: row.get(3)?, created_at: row.get(4)?, harness_thread: row.get(5)? })
}

fn turn(row: &rusqlite::Row<'_>) -> rusqlite::Result<Turn> {
    Ok(Turn { id: row.get(0)?, conversation_id: row.get(1)?, status: row.get(2)?, acknowledged: row.get(3)?, created_at: row.get(4)? })
}

pub(crate) fn worker_conversation_origin(c: &rusqlite::Connection, worker: &str, coordinator: &str) -> rusqlite::Result<Option<Conversation>> {
    c.query_row(
        "SELECT c.id,c.workspace,c.kind,c.session_id,c.created_at,c.harness_thread FROM worker_conversation_origins o JOIN sessions s ON s.id=?2 JOIN sessions owner ON owner.id=o.coordinator_id JOIN conversations c ON c.id=o.conversation_id AND c.workspace=COALESCE(s.sandbox_project,s.cwd) WHERE o.rowid=(SELECT MAX(latest.rowid) FROM worker_conversation_origins latest JOIN sessions prior ON prior.id=latest.coordinator_id WHERE latest.worker_external_id=?1 AND (latest.coordinator_id=?2 OR (prior.status='ended' AND prior.ended_reason LIKE 'retired:%'))) AND (o.coordinator_id=?2 OR (owner.status='ended' AND owner.ended_reason LIKE 'retired:%'))",
        params![worker,coordinator], conversation,
    ).optional()
}

pub(crate) fn insert_worker_conversation_message(
    c: &rusqlite::Connection, worker: &str, coordinator: &str, body: &str, meta: &serde_json::Value,
) -> rusqlite::Result<Option<(jgt_core::Message, Conversation, Turn)>> {
    let Some(target) = worker_conversation_origin(c, worker, coordinator)? else { return Ok(None); };
    if target.kind != "terminal" { return Ok(None); }
    let now = now_ms();
    c.execute("INSERT INTO conversation_turns (conversation_id,status,created_at) VALUES (?1,'queued',?2)", params![target.id,now])?;
    let turn_id = c.last_insert_rowid();
    c.execute("INSERT INTO conversation_messages (conversation_id,turn_id,session_id,direction,kind,body,meta,delivery,created_at) VALUES (?1,?2,?3,'to_agent','text',?4,?5,'queued',?6)", params![target.id,turn_id,coordinator,body,meta.to_string(),now])?;
    let message = c.query_row("SELECT id,session_id,direction,kind,body,meta,delivery,created_at,delivered_at,read_at FROM conversation_messages WHERE id=?1", [c.last_insert_rowid()], super::message_from_row)?;
    let turn = c.query_row("SELECT id,conversation_id,status,acknowledged,created_at FROM conversation_turns WHERE id=?1", [turn_id], turn)?;
    Ok(Some((message, target, turn)))
}

impl Db {
    pub fn open_conversation(&self, workspace: &str, session: &str, kind: &str) -> anyhow::Result<Conversation> {
        self.with(|c| {
            let tx = c.unchecked_transaction()?;
            tx.execute("UPDATE conversations SET workspace=?2 WHERE session_id=?1 AND kind='desktop'", params![session, workspace])?;
            if kind == "desktop" {
                tx.execute("INSERT OR IGNORE INTO conversations (id,workspace,kind,session_id,created_at) VALUES (?1,?2,'desktop',?3,?4)", params![format!("desktop:{session}"), workspace, session, now_ms()])?;
                tx.execute("UPDATE messages SET session_id=?2 WHERE id IN (SELECT t.legacy_message_id FROM conversation_turns t JOIN conversations c ON c.id=t.conversation_id JOIN sessions s ON s.id=c.session_id WHERE c.workspace=?1 AND c.kind='desktop' AND s.status='ended' AND s.ended_reason LIKE 'retired:%' AND t.status='queued')", params![workspace,session])?;
                tx.execute("UPDATE conversation_turns SET conversation_id=?2 WHERE status='queued' AND conversation_id IN (SELECT c.id FROM conversations c JOIN sessions s ON s.id=c.session_id WHERE c.workspace=?1 AND c.kind='desktop' AND s.status='ended' AND s.ended_reason LIKE 'retired:%')", params![workspace,format!("desktop:{session}")])?;
            } else {
                tx.execute("INSERT OR IGNORE INTO conversations (id,workspace,kind,created_at) VALUES (?1,?2,'terminal',?3)", params![ulid::Ulid::generate().to_string(), workspace, now_ms()])?;
            }
            let result = if kind == "desktop" {
                tx.query_row("SELECT id,workspace,kind,session_id,created_at,harness_thread FROM conversations WHERE session_id=?1 AND kind='desktop'", [session], conversation)?
            } else {
                tx.query_row("SELECT id,workspace,kind,session_id,created_at,harness_thread FROM conversations WHERE workspace=?1 AND kind='terminal'", [workspace], conversation)?
            };
            tx.commit()?;
            Ok(result)
        })
    }

    pub fn conversation(&self, id: &str) -> anyhow::Result<Option<Conversation>> {
        self.with(|c| c.query_row("SELECT id,workspace,kind,session_id,created_at,harness_thread FROM conversations WHERE id=?1", [id], conversation).optional())
    }

    pub fn terminal_conversation_for_session(&self, session: &str) -> anyhow::Result<Option<Conversation>> {
        self.with(|c| c.query_row("SELECT t.id,t.workspace,t.kind,t.session_id,t.created_at,t.harness_thread FROM conversations d JOIN conversations t ON t.workspace=d.workspace AND t.kind='terminal' WHERE d.session_id=?1 AND d.kind='desktop'", [session], conversation).optional())
    }

    pub fn conversation_turn(&self, id: &str, turn_id: i64) -> anyhow::Result<Option<Turn>> {
        self.with(|c| c.query_row("SELECT id,conversation_id,CASE WHEN interrupted=1 AND status='running' THEN 'interrupted' ELSE status END,acknowledged,created_at FROM conversation_turns WHERE conversation_id=?1 AND id=?2", params![id,turn_id], turn).optional())
    }

    pub fn conversation_turns(&self, id: &str) -> anyhow::Result<Vec<Turn>> {
        self.with(|c| {
            let mut stmt = c.prepare("SELECT id,conversation_id,CASE WHEN interrupted=1 AND status='running' THEN 'interrupted' ELSE status END,acknowledged,created_at FROM conversation_turns WHERE conversation_id=?1 ORDER BY id")?;
            stmt.query_map([id], turn)?.collect()
        })
    }

    pub fn workspace_activity(&self, workspace: &str) -> anyhow::Result<Vec<Turn>> {
        self.with(|c| {
            let mut stmt = c.prepare("SELECT t.id,t.conversation_id,CASE WHEN t.interrupted=1 AND t.status='running' THEN 'interrupted' WHEN t.status='running' AND (EXISTS(SELECT 1 FROM conversation_questions q WHERE q.turn_id=t.id AND q.status='pending' AND (q.expires_at IS NULL OR q.expires_at>?2)) OR EXISTS(SELECT 1 FROM questions q JOIN conversation_legacy_messages x ON x.message_id=q.message_id WHERE x.turn_id=t.id AND q.status='pending' AND (q.expires_at IS NULL OR q.expires_at>?2))) THEN 'waiting_for_approval' ELSE t.status END,t.acknowledged,t.created_at FROM conversation_turns t JOIN conversations c ON c.id=t.conversation_id WHERE c.workspace=?1 AND (t.status IN ('queued','running') OR t.id IN (SELECT recent.id FROM conversation_turns recent JOIN conversations rc ON rc.id=recent.conversation_id WHERE rc.workspace=?1 ORDER BY recent.id DESC LIMIT 200)) ORDER BY t.id")?;
            stmt.query_map(params![workspace,now_ms()], turn)?.collect()
        })
    }

    pub fn next_workspace_turn(&self, workspace: &str) -> anyhow::Result<Option<Turn>> {
        self.with(|c| c.query_row("SELECT t.id,t.conversation_id,t.status,t.acknowledged,t.created_at FROM conversation_turns t JOIN conversations c ON c.id=t.conversation_id WHERE c.workspace=?1 AND t.status='queued' AND (c.kind='terminal' OR EXISTS(SELECT 1 FROM sessions s WHERE s.id=c.session_id AND s.status!='ended')) AND NOT EXISTS(SELECT 1 FROM conversation_turns running JOIN conversations active ON active.id=running.conversation_id WHERE active.workspace=?1 AND running.status='running' AND running.interrupted=0 AND (active.kind='terminal' OR EXISTS(SELECT 1 FROM sessions s WHERE s.id=active.session_id AND s.status!='ended'))) ORDER BY t.id LIMIT 1", [workspace], turn).optional())
    }

    pub fn turn_waiting(&self, id: &str, turn_id: i64) -> anyhow::Result<bool> {
        self.with(|c| c.query_row("SELECT EXISTS(SELECT 1 FROM conversation_questions WHERE conversation_id=?1 AND turn_id=?2 AND status='pending' AND (expires_at IS NULL OR expires_at>?3)) OR EXISTS(SELECT 1 FROM questions q JOIN conversation_legacy_messages x ON x.message_id=q.message_id JOIN conversation_turns t ON t.id=x.turn_id WHERE t.conversation_id=?1 AND t.id=?2 AND q.status='pending' AND (q.expires_at IS NULL OR q.expires_at>?3))", params![id,turn_id,now_ms()], |row| row.get(0)))
    }

    pub fn terminal_send(&self, id: &str, session: &str, body: &str) -> anyhow::Result<Turn> {
        self.with(|c| {
            let tx = c.unchecked_transaction()?;
            let now = now_ms();
            tx.execute("INSERT INTO conversation_turns (conversation_id,status,created_at) VALUES (?1,'queued',?2)", params![id,now])?;
            let turn_id = tx.last_insert_rowid();
            tx.execute("INSERT INTO conversation_messages (conversation_id,turn_id,session_id,direction,kind,body,delivery,created_at) VALUES (?1,?2,?3,'to_agent','text',?4,'queued',?5)", params![id,turn_id,session,body,now])?;
            let result = tx.query_row("SELECT id,conversation_id,status,acknowledged,created_at FROM conversation_turns WHERE id=?1", [turn_id], turn)?;
            tx.commit()?;
            Ok(result)
        })
    }

    pub fn terminal_input(&self, id: &str, turn_id: i64) -> anyhow::Result<Option<String>> {
        self.with(|c| c.query_row("SELECT m.body FROM conversation_messages m JOIN conversation_turns t ON t.id=m.turn_id AND t.conversation_id=m.conversation_id WHERE m.conversation_id=?1 AND m.turn_id=?2 AND m.direction='to_agent' AND t.status='running' AND t.interrupted=0 ORDER BY m.id LIMIT 1", params![id,turn_id], |row| row.get(0)).optional())
    }

    pub fn take_terminal_worker_messages(&self, id: &str, active: i64) -> anyhow::Result<Vec<jgt_core::Message>> {
        self.with(|c| {
            let tx = c.unchecked_transaction()?;
            let mut stmt = tx.prepare("SELECT m.id,m.session_id,m.direction,m.kind,m.body,m.meta,m.delivery,m.created_at,m.delivered_at,m.read_at FROM conversation_messages m JOIN conversation_turns t ON t.id=m.turn_id WHERE m.conversation_id=?1 AND m.delivery='queued' AND t.status='queued' AND json_extract(m.meta,'$.relay_from') IS NOT NULL AND EXISTS(SELECT 1 FROM conversation_turns a WHERE a.id=?2 AND a.conversation_id=?1 AND a.status='running' AND a.interrupted=0) ORDER BY t.id")?;
            let messages: Vec<jgt_core::Message> = stmt.query_map(params![id,active], super::message_from_row)?.collect::<rusqlite::Result<_>>()?;
            drop(stmt);
            for message in &messages {
                tx.execute("UPDATE conversation_turns SET status='completed',acknowledged=1 WHERE id=(SELECT turn_id FROM conversation_messages WHERE id=?1) AND status='queued'", [message.id])?;
                tx.execute("UPDATE conversation_messages SET delivery='delivered',delivered_at=?2 WHERE id=?1 AND delivery='queued'", params![message.id,now_ms()])?;
            }
            tx.commit()?;
            Ok(messages)
        })
    }

    pub fn desktop_claim_message(&self, id: &str, turn_id: i64) -> anyhow::Result<Option<jgt_core::Message>> {
        self.with(|c| c.query_row(
            "SELECT id,session_id,direction,kind,body,meta,delivery,created_at,delivered_at,read_at FROM messages
             WHERE id=(SELECT legacy_message_id FROM conversation_turns WHERE conversation_id=?1 AND id=?2)",
            params![id,turn_id], super::message_from_row,
        ).optional())
    }

    pub fn desktop_input(&self, id: &str, turn_id: i64) -> anyhow::Result<Option<String>> {
        self.with(|c| c.query_row("SELECT m.body FROM conversation_turns t JOIN conversations d ON d.id=t.conversation_id JOIN messages m ON m.id=t.legacy_message_id WHERE t.conversation_id=?1 AND t.id=?2 AND d.kind='desktop' AND m.direction='to_agent' AND t.status='running' AND t.interrupted=0", params![id,turn_id], |row| row.get(0)).optional())
    }

    #[cfg(test)]
    pub fn claim_turn(&self, id: &str, turn_id: i64) -> anyhow::Result<bool> {
        self.claim_workspace_turn(id, turn_id, None)
    }

    pub fn claim_workspace_turn(&self, id: &str, turn_id: i64, owner: Option<&str>) -> anyhow::Result<bool> {
        self.with(|c| {
            let tx = c.unchecked_transaction()?;
            let changed = tx.execute("UPDATE conversation_turns SET status='running',claim_owner=?3 WHERE id=?2 AND conversation_id=?1 AND status='queued' AND NOT EXISTS (SELECT 1 FROM conversation_turns other JOIN conversations oc ON oc.id=other.conversation_id JOIN conversations target ON target.id=?1 WHERE oc.workspace=target.workspace AND (oc.kind='terminal' OR EXISTS(SELECT 1 FROM sessions active_session WHERE active_session.id=oc.session_id AND active_session.status!='ended')) AND ((other.status='running' AND other.interrupted=0) OR (other.status='queued' AND other.id<?2))) AND NOT EXISTS (SELECT 1 FROM conversations target JOIN conversations desktop ON desktop.workspace=target.workspace AND desktop.kind='desktop' JOIN sessions s ON s.id=desktop.session_id WHERE target.id=?1 AND s.status='active' AND NOT EXISTS (SELECT 1 FROM sandbox_launches l WHERE l.session_id=s.id AND l.retired=0 AND l.supervisor=1)) AND (?3 IS NULL OR EXISTS (SELECT 1 FROM sandbox_launches l JOIN sessions s ON s.id=l.session_id JOIN conversations c ON c.id=?1 WHERE l.id=?3 AND l.retired=0 AND l.supervisor=1 AND s.status IN ('idle','listening','active') AND s.cwd=c.workspace AND (c.kind='terminal' OR c.session_id=s.id)))", params![id,turn_id,owner])?;
            if changed == 1 {
                tx.execute("UPDATE conversation_messages SET delivery='delivered',delivered_at=?3 WHERE conversation_id=?1 AND turn_id=?2 AND direction='to_agent' AND delivery='queued'", params![id,turn_id,now_ms()])?;
                tx.execute("UPDATE messages SET delivery='delivered',delivered_at=?3 WHERE id=(SELECT legacy_message_id FROM conversation_turns WHERE conversation_id=?1 AND id=?2) AND delivery='queued'", params![id,turn_id,now_ms()])?;
                tx.execute("UPDATE conversation_turns SET acknowledged=0 WHERE conversation_id=?1 AND id=?2", params![id,turn_id])?;
            }
            tx.commit()?;
            Ok(changed == 1)
        })
    }

    pub fn ack_turn(&self, id: &str, turn_id: i64) -> anyhow::Result<bool> {
        self.with(|c| Ok(c.execute("UPDATE conversation_turns SET acknowledged=1 WHERE conversation_id=?1 AND id=?2 AND status='running' AND interrupted=0", params![id,turn_id])? == 1))
    }

    pub fn interrupt_turn(&self, id: &str, turn_id: i64) -> anyhow::Result<bool> {
        self.with(|c| {
            let tx = c.unchecked_transaction()?;
            let changed = tx.execute("UPDATE conversation_turns SET interrupted=1, acknowledged=1 WHERE conversation_id=?1 AND id=?2 AND status='running' AND interrupted=0", params![id,turn_id])?;
            if changed == 1 {
                retire_interrupted(&tx)?;
            }
            tx.commit()?;
            Ok(changed == 1)
        })
    }

    pub fn terminal_reply(&self, id: &str, turn_id: i64, session: &str, body: &str) -> anyhow::Result<bool> {
        self.with(|c| {
            let tx = c.unchecked_transaction()?;
            let changed = tx.execute("UPDATE conversation_turns SET status='completed' WHERE conversation_id=?1 AND id=?2 AND status='running' AND interrupted=0 AND NOT EXISTS (SELECT 1 FROM conversation_questions WHERE conversation_id=?1 AND turn_id=?2 AND status='pending' AND (expires_at IS NULL OR expires_at>?3))", params![id,turn_id,now_ms()])?;
            if changed == 1 {
                let now = now_ms();
                tx.execute("INSERT INTO conversation_messages (conversation_id,turn_id,session_id,direction,kind,body,delivery,created_at,delivered_at) VALUES (?1,?2,?3,'from_agent','reply',?4,'delivered',?5,?5)", params![id,turn_id,session,body,now])?;
            }
            tx.commit()?;
            Ok(changed == 1)
        })
    }

    pub fn terminal_failure(&self, id: &str, turn_id: i64, session: &str, body: &str) -> anyhow::Result<bool> {
        self.with(|c| {
            let tx = c.unchecked_transaction()?;
            let changed = tx.execute("UPDATE conversation_turns SET status='failed' WHERE conversation_id=?1 AND id=?2 AND status='running' AND interrupted=0", params![id,turn_id])?;
            if changed == 1 {
                let now = now_ms();
                tx.execute("INSERT INTO conversation_messages (conversation_id,turn_id,session_id,direction,kind,body,delivery,created_at,delivered_at) VALUES (?1,?2,?3,'from_agent','reply',?4,'delivered',?5,?5)", params![id,turn_id,session,body,now])?;
                tx.execute("UPDATE conversation_questions SET status='expired' WHERE conversation_id=?1 AND turn_id=?2 AND status='pending'", params![id,turn_id])?;
            }
            tx.commit()?;
            Ok(changed == 1)
        })
    }

    pub fn terminal_agent_message(&self, id: &str, turn_id: i64, session: &str, req: &jgt_core::api::AgentMessageRequest) -> anyhow::Result<Option<jgt_core::Message>> {
        self.with(|c| {
            let tx = c.unchecked_transaction()?;
            let now = now_ms();
            let inserted = tx.execute("INSERT INTO conversation_messages (conversation_id,turn_id,session_id,direction,kind,body,meta,delivery,created_at,delivered_at) SELECT ?1,?2,?3,'from_agent',?4,?5,?6,'delivered',?7,?7 WHERE EXISTS(SELECT 1 FROM conversation_turns WHERE conversation_id=?1 AND id=?2 AND status='running' AND interrupted=0)", params![id,turn_id,session,req.kind.as_str(),req.body,req.meta.to_string(),now])?;
            let message = if inserted == 1 {
                Some(tx.query_row("SELECT id,session_id,direction,kind,body,meta,delivery,created_at,delivered_at,read_at FROM conversation_messages WHERE id=?1", [tx.last_insert_rowid()], super::message_from_row)?)
            } else { None };
            tx.commit()?;
            Ok(message)
        })
    }

    pub fn terminal_read(&self, id: &str, turn_id: i64) -> anyhow::Result<()> {
        self.with(|c| { c.execute("UPDATE conversation_messages SET read_at=?3,delivery='read' WHERE conversation_id=?1 AND turn_id=?2 AND direction='from_agent' AND read_at IS NULL", params![id,turn_id,now_ms()])?; Ok(()) })
    }

    pub fn terminal_messages(&self, id: &str, before: Option<i64>, limit: i64) -> anyhow::Result<Vec<ConversationMessage>> {
        self.with(|c| {
            c.execute("UPDATE conversation_questions SET status='expired' WHERE conversation_id=?1 AND status='pending' AND expires_at IS NOT NULL AND expires_at<=?2", params![id,now_ms()])?;
            let mut stmt = c.prepare("SELECT m.id,m.session_id,m.direction,m.kind,m.body,m.meta,m.delivery,m.created_at,m.delivered_at,m.read_at,m.turn_id FROM conversation_messages m WHERE m.conversation_id=?1 AND (?2 IS NULL OR m.id<?2) ORDER BY m.id DESC LIMIT ?3")?;
            let mut messages: Vec<ConversationMessage> = stmt.query_map(params![id,before,limit], |row| {
                let message = super::message_from_row(row)?;
                Ok(ConversationMessage { turn_id: Some(row.get(10)?), message })
            })?.collect::<rusqlite::Result<_>>()?;
            messages.reverse();
            for item in &mut messages {
                item.message.question = c.query_row("SELECT id,session_id,message_id,kind,prompt,options,answer,status,created_at,answered_at,expires_at FROM (SELECT q.id,m.session_id,q.message_id,q.kind,q.prompt,q.options,q.answer,q.status,q.created_at,q.answered_at,q.expires_at FROM conversation_questions q JOIN conversation_messages m ON m.id=q.message_id) WHERE message_id=?1", [item.message.id], super::question_from_row).optional()?;
            }
            Ok(messages)
        })
    }
    pub fn desktop_messages(&self, session: &str, id: &str, before: Option<i64>, limit: i64) -> anyhow::Result<Vec<ConversationMessage>> {
        let messages = self.messages(session, before, limit)?;
        self.with(|c| {
            messages.into_iter().map(|message| {
                let turn_id: Option<i64> = c.query_row("SELECT COALESCE((SELECT x.turn_id FROM conversation_legacy_messages x JOIN conversation_turns t ON t.id=x.turn_id WHERE x.message_id=?2 AND t.conversation_id=?1), (SELECT id FROM conversation_turns WHERE conversation_id=?1 AND legacy_message_id<=?2 ORDER BY legacy_message_id DESC LIMIT 1))", params![id,message.id], |row| row.get(0))?;
                Ok(ConversationMessage { turn_id, message })
            }).collect()
        })
    }

    pub fn desktop_reply(&self, id: &str, turn_id: i64, session: &str, body: &str) -> anyhow::Result<bool> {
        self.desktop_outcome(id, turn_id, session, body, true)
    }

    pub fn desktop_outcome(&self, id: &str, turn_id: i64, session: &str, body: &str, ok: bool) -> anyhow::Result<bool> {
        self.with(|c| {
            let tx = c.unchecked_transaction()?;
            let changed = tx.execute("UPDATE conversation_turns SET status=?5 WHERE conversation_id=?1 AND id=?2 AND status='running' AND interrupted=0 AND NOT EXISTS (SELECT 1 FROM questions q WHERE q.session_id=?3 AND q.status='pending' AND (q.expires_at IS NULL OR q.expires_at>?4) AND COALESCE((SELECT turn_id FROM conversation_legacy_messages WHERE message_id=q.message_id), (SELECT id FROM conversation_turns WHERE conversation_id=?1 AND legacy_message_id<=q.message_id ORDER BY legacy_message_id DESC LIMIT 1))=?2)", params![id,turn_id,session,now_ms(),if ok { "completed" } else { "failed" }])?;
            if changed == 1 {
                let now = now_ms();
                tx.execute("INSERT INTO messages (session_id,direction,kind,body,delivery,created_at,delivered_at) VALUES (?1,'from_agent','text',?2,'delivered',?3,?3)", params![session,body,now])?;
                let message_id = tx.last_insert_rowid();
                tx.execute("INSERT OR REPLACE INTO conversation_legacy_messages (message_id,turn_id) VALUES (?1,?2)", params![message_id,turn_id])?;
                tx.execute("UPDATE messages SET kind=?2 WHERE id=?1", params![message_id, if ok { "reply" } else { "notify" }])?;
            }
            tx.commit()?;
            Ok(changed == 1)
        })
    }

    pub fn desktop_agent_message(&self, id: &str, turn_id: i64, session: &str, req: &jgt_core::api::AgentMessageRequest) -> anyhow::Result<Option<jgt_core::Message>> {
        self.with(|c| {
            let tx = c.unchecked_transaction()?;
            let now = now_ms();
            let inserted = tx.execute("INSERT INTO messages (session_id,direction,kind,body,meta,delivery,created_at,delivered_at) SELECT ?3,'from_agent',?4,?5,?6,'delivered',?7,?7 WHERE EXISTS(SELECT 1 FROM conversation_turns t JOIN conversations c ON c.id=t.conversation_id WHERE t.conversation_id=?1 AND t.id=?2 AND c.kind='desktop' AND c.session_id=?3 AND t.status='running' AND t.interrupted=0)", params![id,turn_id,session,req.kind.as_str(),req.body,req.meta.to_string(),now])?;
            let message = if inserted == 1 {
                Some(tx.query_row("SELECT id,session_id,direction,kind,body,meta,delivery,created_at,delivered_at,read_at FROM messages WHERE id=?1", [tx.last_insert_rowid()], super::message_from_row)?)
            } else { None };
            tx.commit()?;
            Ok(message)
        })
    }

    pub fn desktop_read(&self, id: &str, turn_id: i64, session: &str) -> anyhow::Result<()> {
        self.with(|c| {
            c.execute("UPDATE messages SET read_at=?4,delivery='read' WHERE session_id=?3 AND direction='from_agent' AND read_at IS NULL AND COALESCE((SELECT turn_id FROM conversation_legacy_messages WHERE message_id=messages.id), (SELECT id FROM conversation_turns WHERE conversation_id=?1 AND legacy_message_id<=messages.id ORDER BY legacy_message_id DESC LIMIT 1))=?2", params![id,turn_id,session,now_ms()])?;
            Ok(())
        })
    }

    pub fn terminal_question(&self, id: &str, turn_id: i64, session: &str, req: &jgt_core::api::QuestionRequest, timeout: u64) -> anyhow::Result<Option<Question>> {
        self.with(|c| {
            let tx = c.unchecked_transaction()?;
            let valid: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM conversation_turns WHERE conversation_id=?1 AND id=?2 AND status='running' AND interrupted=0)", params![id,turn_id], |row| row.get(0))?;
            if !valid { return Ok(None); }
            let now = now_ms();
            let question_id = ulid::Ulid::generate().to_string();
            let options = serde_json::to_string(&req.options).unwrap_or_else(|_| "[]".into());
            let meta = req.meta.to_string();
            tx.execute("INSERT INTO conversation_messages (conversation_id,turn_id,session_id,direction,kind,body,meta,delivery,created_at,delivered_at) VALUES (?1,?2,?3,'from_agent',?4,?5,?6,'delivered',?7,?7)", params![id,turn_id,session,req.kind.as_str(),req.prompt,meta,now])?;
            let message_id = tx.last_insert_rowid();
            tx.execute("INSERT INTO conversation_questions (id,conversation_id,turn_id,message_id,kind,prompt,options,status,created_at,expires_at) VALUES (?1,?2,?3,?4,?5,?6,?7,'pending',?8,?9)", params![question_id,id,turn_id,message_id,req.kind.as_str(),req.prompt,options,now,now.saturating_add((timeout.min(i64::MAX as u64 / 1000) as i64)*1000)])?;
            let question = tx.query_row("SELECT q.id,m.session_id,q.message_id,q.kind,q.prompt,q.options,q.answer,q.status,q.created_at,q.answered_at,q.expires_at FROM conversation_questions q JOIN conversation_messages m ON m.id=q.message_id WHERE q.id=?1", [&question_id], super::question_from_row)?;
            tx.commit()?;
            Ok(Some(question))
        })
    }

    pub fn terminal_answer(&self, id: &str, turn_id: i64, question_id: &str, answer: &str) -> anyhow::Result<bool> {
        self.with(|c| {
            let tx = c.unchecked_transaction()?;
            let now = now_ms();
            let changed = tx.execute("UPDATE conversation_questions SET status='answered',answer=?4,answered_at=?5 WHERE conversation_id=?1 AND turn_id=?2 AND id=?3 AND status='pending' AND (expires_at IS NULL OR expires_at>?5) AND EXISTS (SELECT 1 FROM conversation_turns WHERE conversation_id=?1 AND id=?2 AND status='running' AND interrupted=0)", params![id,turn_id,question_id,answer,now])?;
            if changed == 1 {
                tx.execute("UPDATE conversation_messages SET read_at=COALESCE(read_at,?2),delivery='read' WHERE id=(SELECT message_id FROM conversation_questions WHERE id=?1)", params![question_id,now])?;
            }
            tx.commit()?;
            Ok(changed == 1)
        })
    }

    pub fn terminal_question_status(&self, id: &str, turn_id: i64, question_id: &str) -> anyhow::Result<Option<Question>> {
        self.with(|c| {
            c.execute("UPDATE conversation_questions SET status='expired' WHERE conversation_id=?1 AND turn_id=?2 AND id=?3 AND status='pending' AND expires_at IS NOT NULL AND expires_at<=?4", params![id,turn_id,question_id,now_ms()])?;
            c.query_row("SELECT q.id,m.session_id,q.message_id,q.kind,q.prompt,q.options,q.answer,q.status,q.created_at,q.answered_at,q.expires_at FROM conversation_questions q JOIN conversation_messages m ON m.id=q.message_id WHERE q.conversation_id=?1 AND q.turn_id=?2 AND q.id=?3", params![id,turn_id,question_id], super::question_from_row).optional()
        })
    }
    pub fn turn_for_legacy_message(&self, id: &str, message_id: i64) -> anyhow::Result<Option<Turn>> {
        self.with(|c| c.query_row("SELECT id,conversation_id,CASE WHEN interrupted=1 AND status='running' THEN 'interrupted' ELSE status END,acknowledged,created_at FROM conversation_turns WHERE conversation_id=?1 AND legacy_message_id=?2", params![id,message_id], turn).optional())
    }

    pub fn turn_for_agent_message(&self, id: &str, message_id: i64) -> anyhow::Result<Option<Turn>> {
        self.with(|c| c.query_row("SELECT t.id,t.conversation_id,CASE WHEN t.interrupted=1 AND t.status='running' THEN 'interrupted' ELSE t.status END,t.acknowledged,t.created_at FROM conversation_turns t JOIN conversation_legacy_messages m ON m.turn_id=t.id WHERE t.conversation_id=?1 AND m.message_id=?2", params![id,message_id], turn).optional())
    }

    pub fn desktop_question(&self, id: &str, turn_id: i64, session: &str, req: &jgt_core::api::QuestionRequest, timeout: u64) -> anyhow::Result<Option<Question>> {
        self.with(|c| {
            let tx = c.unchecked_transaction()?;
            let valid: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM conversation_turns WHERE conversation_id=?1 AND id=?2 AND status='running' AND interrupted=0)", params![id,turn_id], |row| row.get(0))?;
            if !valid { return Ok(None); }
            let now = now_ms();
            let question_id = ulid::Ulid::generate().to_string();
            let options = serde_json::to_string(&req.options).unwrap_or_else(|_| "[]".into());
            let meta = req.meta.to_string();
            tx.execute("INSERT INTO messages (session_id,direction,kind,body,meta,delivery,created_at,delivered_at) VALUES (?1,'from_agent',?2,?3,?4,'delivered',?5,?5)", params![session,req.kind.as_str(),req.prompt,meta,now])?;
            let message_id = tx.last_insert_rowid();
            tx.execute("INSERT OR REPLACE INTO conversation_legacy_messages (message_id,turn_id) VALUES (?1,?2)", params![message_id,turn_id])?;
            tx.execute("INSERT INTO questions (id,session_id,message_id,kind,prompt,options,status,created_at,expires_at) VALUES (?1,?2,?3,?4,?5,?6,'pending',?7,?8)", params![question_id,session,message_id,req.kind.as_str(),req.prompt,options,now,now.saturating_add((timeout.min(i64::MAX as u64 / 1000) as i64)*1000)])?;
            let question = tx.query_row("SELECT id,session_id,message_id,kind,prompt,options,answer,status,created_at,answered_at,expires_at FROM questions WHERE id=?1", [&question_id], super::question_from_row)?;
            tx.commit()?;
            Ok(Some(question))
        })
    }

    pub fn desktop_answer(&self, id: &str, turn_id: i64, question_id: &str, answer: &str) -> anyhow::Result<bool> {
        self.with(|c| {
            let tx = c.unchecked_transaction()?;
            let now = now_ms();
            let changed = tx.execute("UPDATE questions SET status='answered',answer=?4,answered_at=?5 WHERE id=?3 AND status='pending' AND session_id=(SELECT session_id FROM conversations WHERE id=?1 AND kind='desktop') AND (expires_at IS NULL OR expires_at>?5) AND EXISTS (SELECT 1 FROM conversation_turns WHERE conversation_id=?1 AND id=?2 AND status='running' AND interrupted=0) AND COALESCE((SELECT turn_id FROM conversation_legacy_messages WHERE message_id=questions.message_id), (SELECT id FROM conversation_turns WHERE conversation_id=?1 AND legacy_message_id<=questions.message_id ORDER BY legacy_message_id DESC LIMIT 1))=?2", params![id,turn_id,question_id,answer,now])?;
            if changed == 1 {
                tx.execute("UPDATE messages SET read_at=COALESCE(read_at,?2),delivery='read' WHERE id=(SELECT message_id FROM questions WHERE id=?1)", params![question_id,now])?;
            }
            tx.commit()?;
            Ok(changed == 1)
        })
    }

    pub fn desktop_question_status(&self, id: &str, turn_id: i64, question_id: &str) -> anyhow::Result<Option<Question>> {
        self.with(|c| c.query_row("SELECT q.id,q.session_id,q.message_id,q.kind,q.prompt,q.options,q.answer,CASE WHEN q.status='pending' AND q.expires_at IS NOT NULL AND q.expires_at<=?4 THEN 'expired' ELSE q.status END,q.created_at,q.answered_at,q.expires_at FROM questions q JOIN conversation_legacy_messages m ON m.message_id=q.message_id JOIN conversation_turns t ON t.id=m.turn_id WHERE t.conversation_id=?1 AND t.id=?2 AND q.id=?3", params![id,turn_id,question_id,now_ms()], super::question_from_row).optional())
    }
    pub fn take_desktop_unacked(&self, session: &str, retain: bool) -> anyhow::Result<Vec<i64>> {
        self.with(|c| {
            let tx = c.unchecked_transaction()?;
            let ids = {
                let mut stmt = tx.prepare("SELECT legacy_message_id FROM conversation_turns WHERE conversation_id=?1 AND acknowledged=0 AND status='running' AND interrupted=0 AND claim_owner IS NULL AND legacy_message_id IS NOT NULL AND NOT EXISTS(SELECT 1 FROM sandbox_launches l WHERE 'desktop:' || l.session_id=?1 AND l.retired=0 AND l.supervisor=1) ORDER BY id")?;
                stmt.query_map([format!("desktop:{session}")], |row| row.get(0))?.collect::<rusqlite::Result<Vec<i64>>>()?
            };
            if !retain {
                tx.execute("UPDATE conversation_turns SET acknowledged=1 WHERE conversation_id=?1 AND acknowledged=0 AND status='running'", [format!("desktop:{session}")])?;
            }
            tx.commit()?;
            Ok(ids)
        })
    }

    pub fn ack_desktop_unacked(&self, session: &str) -> anyhow::Result<()> {
        self.with(|c| {
            c.execute("UPDATE conversation_turns SET acknowledged=1 WHERE conversation_id=?1 AND status='running'", [format!("desktop:{session}")])?;
            Ok(())
        })
    }
}


fn interrupt_coordinator(c: &rusqlite::Connection, session: &str) -> rusqlite::Result<()> {
    c.execute("UPDATE conversation_turns SET interrupted=1, acknowledged=1 WHERE conversation_id=?1 AND status='running'", [format!("desktop:{session}")])?;
    c.execute("UPDATE conversation_turns SET interrupted=1, acknowledged=1 WHERE status='running' AND id IN (SELECT turn_id FROM conversation_executors WHERE session_id=?1 AND retired=0)", [session])?;
    c.execute("UPDATE conversation_turns SET interrupted=1, acknowledged=1 WHERE status='running' AND conversation_id IN (SELECT terminal.id FROM conversations terminal JOIN conversations desktop ON desktop.workspace=terminal.workspace AND desktop.kind='desktop' JOIN sessions owner ON owner.id=desktop.session_id WHERE terminal.kind='terminal' AND desktop.session_id=?1 AND NOT EXISTS(SELECT 1 FROM sessions newer WHERE newer.role='coordinator' AND newer.status!='ended' AND COALESCE(newer.sandbox_project,newer.cwd)=desktop.workspace AND (newer.created_at>owner.created_at OR (newer.created_at=owner.created_at AND newer.id>owner.id))))", [session])?;
    retire_interrupted(c)
}

fn retire_interrupted(c: &rusqlite::Connection) -> rusqlite::Result<()> {
    c.execute("UPDATE conversation_executors SET retired=1 WHERE retired=0 AND turn_id IN (SELECT id FROM conversation_turns WHERE interrupted=1)", [])?;
    c.execute("UPDATE conversation_questions SET status='expired' WHERE status='pending' AND turn_id IN (SELECT id FROM conversation_turns WHERE interrupted=1)", [])?;
    c.execute("UPDATE questions SET status='expired' WHERE status='pending' AND message_id IN (
        SELECT m.message_id FROM conversation_legacy_messages m JOIN conversation_turns t ON t.id=m.turn_id WHERE t.interrupted=1)", [])?;
    Ok(())
}

impl Db {
    pub fn interrupt_claimed_turns(&self) -> anyhow::Result<usize> {
        self.reconcile_workspace(None)
    }

    pub fn reconcile_workspace(&self, workspace: Option<&str>) -> anyhow::Result<usize> {
        self.with(|c| {
            let tx = c.unchecked_transaction()?;
            let interrupted = tx.execute(
                "UPDATE conversation_turns SET interrupted=1, acknowledged=1 WHERE status='running' AND interrupted=0
                 AND conversation_id IN (SELECT id FROM conversations WHERE ?1 IS NULL OR workspace=?1)",
                [workspace],
            )?;
            retire_interrupted(&tx)?;
            tx.commit()?;
            Ok(interrupted)
        })
    }

    pub fn stop_idle_native_coordinator(&self, session: &jgt_core::Session, workspace: &str) -> anyhow::Result<()> {
        let (Some(pid), Some(start)) = (session.pid, session.pid_start) else { return Ok(()) };
        self.board(|board| {
            let idle: bool = board.c.query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions s WHERE s.id=?1 AND s.pid=?2 AND s.pid_start=?3
                    AND s.role='coordinator' AND (s.status IN ('idle','listening') OR (s.status='disconnected' AND s.ended_reason=?4))
                    AND NOT EXISTS(SELECT 1 FROM sessions newer WHERE newer.cwd=s.cwd AND newer.role='coordinator'
                        AND newer.status!='ended' AND (newer.created_at>s.created_at OR (newer.created_at=s.created_at AND newer.id>s.id)))
                    AND NOT EXISTS(SELECT 1 FROM conversations c JOIN conversation_turns t ON t.conversation_id=c.id
                        WHERE c.workspace=?5 AND t.status='running' AND t.interrupted=0))",
                params![session.id, pid, start, LEGACY_COORDINATOR_HANDOFF, workspace], |row| row.get(0),
            )?;
            if idle && !board.supervised(&session.id)? {
                jgt_core::procs::stop_matching_process(pid, start)?;
            }
            Ok(())
        })
    }

    pub fn disconnect_exited_coordinator(&self, session: &jgt_core::Session) -> anyhow::Result<bool> {
        self.with(|c| {
            let tx = c.unchecked_transaction()?;
            let changed = tx.execute(
                "UPDATE sessions SET status='disconnected',ended_reason='process exited',updated_at=?4,last_seen_at=?4
                 WHERE id=?1 AND pid IS ?2 AND pid_start IS ?3 AND status IN ('active','idle','listening')",
                params![session.id,session.pid,session.pid_start,now_ms()],
            )?;
            if changed == 1 {
                interrupt_coordinator(&tx, &session.id)?;
            }
            tx.commit()?;
            Ok(changed == 1)
        })
    }

    #[cfg(test)]
    pub fn interrupt_desktop_turn(&self, session: &str) -> anyhow::Result<()> {
        self.interrupt_coordinator_turns(session)
    }

    pub fn interrupt_coordinator_turns(&self, session: &str) -> anyhow::Result<()> {
        self.with(|c| interrupt_coordinator(c, session))
    }

    pub fn reset_turns(&self, session: &str) -> anyhow::Result<()> {
        self.with(|c| {
            let tx = c.unchecked_transaction()?;
            let now = now_ms();
            let text = "The Coordinator was reset before this turn finished. Send the request again to continue.";
            tx.execute("INSERT INTO conversation_messages (conversation_id,turn_id,session_id,direction,kind,body,delivery,created_at,delivered_at) SELECT t.conversation_id,t.id,?1,'from_agent','notify',?2,'delivered',?3,?3 FROM conversation_turns t JOIN conversations c ON c.id=t.conversation_id JOIN conversations d ON d.workspace=c.workspace AND d.session_id=?1 AND d.kind='desktop' WHERE c.kind='terminal' AND t.status='running' AND t.interrupted=0", params![session,text,now])?;
            tx.execute("INSERT INTO messages (session_id,direction,kind,body,delivery,created_at,delivered_at) SELECT ?1,'from_agent','notify',?2,'delivered',?3,?3 WHERE EXISTS(SELECT 1 FROM conversation_turns WHERE conversation_id='desktop:' || ?1 AND status='running' AND interrupted=0)", params![session,text,now])?;
            interrupt_coordinator(&tx, session)?;
            tx.execute("UPDATE conversations SET harness_thread=NULL WHERE kind='terminal' AND workspace=(SELECT workspace FROM conversations WHERE session_id=?1 AND kind='desktop')", [session])?;
            tx.commit()?;
            Ok(())
        })
    }

    pub fn set_turn_memory(&self, id: &str, turn: i64, owner: &str, thread: Option<&str>) -> anyhow::Result<bool> {
        self.with(|c| Ok(c.execute(
            "UPDATE conversations SET harness_thread=?4 WHERE id=?1 AND EXISTS (
                SELECT 1 FROM conversation_turns WHERE id=?2 AND conversation_id=?1
                    AND claim_owner=?3 AND status='running' AND interrupted=0)",
            params![id,turn,owner,thread],
        )? == 1))
    }

    pub fn set_conversation_memory(&self, id: &str, thread: Option<&str>) -> anyhow::Result<()> {
        self.with(|c| {
            c.execute("UPDATE conversations SET harness_thread=?2 WHERE id=?1", params![id,thread])?;
            Ok(())
        })
    }
    pub fn complete_desktop_turns(&self, session: &str) -> anyhow::Result<()> {
        self.with(|c| {
            c.execute("UPDATE conversation_turns SET status='completed' WHERE conversation_id=?1 AND status='running' AND interrupted=0 AND claim_owner IS NULL AND NOT EXISTS (SELECT 1 FROM questions q WHERE q.session_id=?2 AND q.status='pending' AND (q.expires_at IS NULL OR q.expires_at>?3) AND COALESCE((SELECT turn_id FROM conversation_legacy_messages WHERE message_id=q.message_id), (SELECT id FROM conversation_turns WHERE conversation_id=?1 AND legacy_message_id<=q.message_id ORDER BY legacy_message_id DESC LIMIT 1))=conversation_turns.id)", params![format!("desktop:{session}"),session,now_ms()])?;
            Ok(())
        })
    }
    pub fn fail_conversation_turn(&self, id: &str, turn_id: i64) -> anyhow::Result<bool> {
        self.with(|c| {
            let tx = c.unchecked_transaction()?;
            let changed = tx.execute("UPDATE conversation_turns SET status='failed' WHERE conversation_id=?1 AND id=?2 AND status IN ('queued','running')", params![id,turn_id])?;
            if changed == 1 {
                tx.execute("UPDATE conversation_messages SET delivery='undeliverable' WHERE conversation_id=?1 AND turn_id=?2 AND direction='to_agent' AND delivery='queued'", params![id,turn_id])?;
                tx.execute("UPDATE messages SET delivery='undeliverable' WHERE id=(SELECT legacy_message_id FROM conversation_turns WHERE conversation_id=?1 AND id=?2) AND delivery='queued'", params![id,turn_id])?;
                tx.execute("UPDATE conversation_questions SET status='expired' WHERE conversation_id=?1 AND turn_id=?2 AND status='pending'", params![id,turn_id])?;
                tx.execute("UPDATE questions SET status='expired' WHERE session_id=(SELECT session_id FROM conversations WHERE id=?1 AND kind='desktop') AND status='pending' AND COALESCE((SELECT turn_id FROM conversation_legacy_messages WHERE message_id=questions.message_id), (SELECT id FROM conversation_turns WHERE conversation_id=?1 AND legacy_message_id<=questions.message_id ORDER BY legacy_message_id DESC LIMIT 1))=?2", params![id,turn_id])?;
            }
            tx.commit()?;
            Ok(changed == 1)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jgt_core::{MessageKind, api::QuestionRequest};
    use rusqlite::Connection;

    fn create_session(db: &Db, id: &str) {
        db.with(|c| {
            c.execute("INSERT INTO sessions (id,harness,external_id,cwd,status,role,created_at,updated_at,last_seen_at) VALUES (?1,'claude-code',?1,'/workspace','idle','coordinator',1,1,1)", [id])?;
            Ok(())
        }).unwrap();
    }

    #[test]
    fn migration_preserves_desktop_messages_queue_and_approval() {
        let dir = std::env::temp_dir().join(format!("jgt-conversation-migration-{}", ulid::Ulid::generate()));
        let path = dir.join("hub.db");
        let db = Db::open(&path).unwrap();
        drop(db);
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("DROP TRIGGER desktop_conversation_role; DROP TRIGGER desktop_conversation_message; DROP TRIGGER desktop_conversation_delivery; DROP TRIGGER desktop_conversation_reply;
            DROP TABLE conversation_questions; DROP TABLE conversation_messages; DROP TABLE conversation_legacy_messages; DROP TABLE conversation_turns; DROP TABLE conversations;
            INSERT INTO sessions (id,harness,external_id,cwd,status,role,created_at,updated_at,last_seen_at) VALUES ('s','claude-code','s','/workspace','active','coordinator',1,1,1);
            INSERT INTO messages (id,session_id,direction,kind,body,delivery,created_at) VALUES (1,'s','to_agent','text','pending','queued',2);
            INSERT INTO messages (id,session_id,direction,kind,body,delivery,created_at) VALUES (2,'s','from_agent','permission','approve','delivered',3);
            INSERT INTO questions (id,session_id,message_id,kind,prompt,options,status,created_at) VALUES ('q','s',2,'permission','approve','[]','pending',3);
            PRAGMA user_version=25;").unwrap();
        drop(conn);
        let db = Db::open(&path).unwrap();
        let desktop = db.open_conversation("/workspace", "s", "desktop").unwrap();
        let history = db.desktop_messages("s", &desktop.id, None, 1000).unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].message.body, "pending");
        assert_eq!(history[1].message.question.as_ref().unwrap().id, "q");
        assert_eq!(db.conversation_turns(&desktop.id).unwrap()[0].status, "queued");
        assert_eq!(db.queued("s").unwrap().len(), 1);
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn migration_upgrades_both_version_35_schemas() {
        for (has_worker_origins, has_active_trigger) in [(false, true), (true, true), (true, false)] {
            let dir = std::env::temp_dir().join(format!("jgt-version-35-{}", ulid::Ulid::generate()));
            let path = dir.join("hub.db");
            drop(Db::open(&path).unwrap());
            let conn = Connection::open(&path).unwrap();
            if has_worker_origins {
                conn.execute_batch(CLAIM_OWNER_SCHEMA.strip_prefix("\nALTER TABLE conversation_turns ADD COLUMN claim_owner TEXT;\n").unwrap()).unwrap();
                conn.execute("INSERT INTO worker_conversation_origins VALUES ('launch','worker','coordinator','conversation',1)", []).unwrap();
            } else {
                conn.execute_batch("DROP TABLE worker_conversation_origins;").unwrap();
            }
            if !has_active_trigger {
                conn.execute_batch("DROP TRIGGER desktop_initial_turn_active;").unwrap();
            }
            conn.pragma_update(None, "user_version", 35).unwrap();
            drop(conn);

            let db = Db::open(&path).unwrap();
            db.with(|c| {
                let count: i64 = c.query_row("SELECT count(*) FROM worker_conversation_origins", [], |row| row.get(0))?;
                assert_eq!(count, i64::from(has_worker_origins));
                Ok(())
            }).unwrap();
            create_session(&db, "s");
            db.set_status("s", jgt_core::SessionStatus::Active, None).unwrap();
            let initial = db.conversation_turns("desktop:s").unwrap()[0].clone();
            assert_eq!(initial.status, "running");
            let question = db.insert_message("s", jgt_core::Direction::FromAgent, MessageKind::Question, "Continue?", &serde_json::Value::Null, jgt_core::Delivery::Delivered).unwrap();
            db.with(|c| {
                c.execute("INSERT INTO questions (id,session_id,message_id,kind,prompt,options,status,created_at) VALUES ('q','s',?1,'question','Continue?','[]','pending',1)", [question.id])?;
                Ok(())
            }).unwrap();
            db.insert_message("s", jgt_core::Direction::FromAgent, MessageKind::Reply, "intermediate", &serde_json::Value::Null, jgt_core::Delivery::Delivered).unwrap();
            assert_eq!(db.conversation_turn("desktop:s", initial.id).unwrap().unwrap().status, "running");
            assert!(db.answer_question("q", "yes").unwrap());
            db.insert_message("s", jgt_core::Direction::FromAgent, MessageKind::Reply, "done", &serde_json::Value::Null, jgt_core::Delivery::Delivered).unwrap();
            assert_eq!(db.conversation_turn("desktop:s", initial.id).unwrap().unwrap().status, "completed");
            drop(db);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn migration_upgrades_both_version_34_schemas() {
        for has_active_trigger in [false, true] {
            let dir = std::env::temp_dir().join(format!("jgt-version-34-{}", ulid::Ulid::generate()));
            let path = dir.join("hub.db");
            drop(Db::open(&path).unwrap());
            let conn = Connection::open(&path).unwrap();
            if has_active_trigger {
                conn.execute_batch(CLAIM_OWNER_SCHEMA.strip_prefix("\nALTER TABLE conversation_turns ADD COLUMN claim_owner TEXT;\n").unwrap()).unwrap();
            } else {
                conn.execute_batch("DROP TRIGGER desktop_initial_turn_active;").unwrap();
            }
            conn.pragma_update(None, "user_version", 34).unwrap();
            drop(conn);

            let db = Db::open(&path).unwrap();
            create_session(&db, "s");
            db.set_status("s", jgt_core::SessionStatus::Active, None).unwrap();
            let initial = db.conversation_turns("desktop:s").unwrap()[0].clone();
            let question = db.insert_message("s", jgt_core::Direction::FromAgent, MessageKind::Question, "Continue?", &serde_json::Value::Null, jgt_core::Delivery::Delivered).unwrap();
            db.with(|c| {
                c.execute("INSERT INTO questions (id,session_id,message_id,kind,prompt,options,status,created_at) VALUES ('q','s',?1,'question','Continue?','[]','pending',1)", [question.id])?;
                Ok(())
            }).unwrap();
            db.insert_message("s", jgt_core::Direction::FromAgent, MessageKind::Reply, "intermediate", &serde_json::Value::Null, jgt_core::Delivery::Delivered).unwrap();
            assert_eq!(db.conversation_turn("desktop:s", initial.id).unwrap().unwrap().status, "running");
            assert!(db.answer_question("q", "yes").unwrap());
            db.insert_message("s", jgt_core::Direction::FromAgent, MessageKind::Reply, "done", &serde_json::Value::Null, jgt_core::Delivery::Delivered).unwrap();
            assert_eq!(db.conversation_turn("desktop:s", initial.id).unwrap().unwrap().status, "completed");
            drop(db);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn migration_upgrades_both_version_29_schemas() {
        for has_interrupted in [false, true] {
            let dir = std::env::temp_dir().join(format!("jgt-version-29-{}", ulid::Ulid::generate()));
            let path = dir.join("hub.db");
            let db = Db::open(&path).unwrap();
            create_session(&db, "s");
            drop(db);
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("DROP TRIGGER desktop_conversation_reply;
                ALTER TABLE conversation_turns DROP COLUMN claim_owner;
                ALTER TABLE sandbox_launches DROP COLUMN supervisor;
                DROP TABLE conversation_executors;
                PRAGMA user_version=29;").unwrap();
            if !has_interrupted {
                conn.execute_batch("ALTER TABLE conversation_turns DROP COLUMN interrupted;").unwrap();
            }
            drop(conn);
            let db = Db::open(&path).unwrap();
            db.with(|c| {
                for (table, column) in [("conversation_turns", "interrupted"), ("conversation_turns", "claim_owner"), ("sandbox_launches", "supervisor")] {
                    let exists: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name=?2)", params![table, column], |row| row.get(0))?;
                    assert!(exists);
                }
                let version: i64 = c.pragma_query_value(None, "user_version", |row| row.get(0))?;
                assert_eq!(version, super::super::SCHEMA_VERSION);
                Ok(())
            }).unwrap();
            db.set_status("s", jgt_core::SessionStatus::Active, None).unwrap();
            assert_eq!(db.conversation_turns("desktop:s").unwrap()[0].status, "running");
            drop(db);
            drop(Db::open(&path).unwrap());
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn migration_restores_initial_agent_turn_with_queued_input() {
        let dir = std::env::temp_dir().join(format!("jgt-initial-turn-migration-{}", ulid::Ulid::generate()));
        let path = dir.join("hub.db");
        drop(Db::open(&path).unwrap());
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("DROP TRIGGER desktop_conversation_role; DROP TRIGGER desktop_conversation_message; DROP TRIGGER desktop_conversation_delivery; DROP TRIGGER desktop_conversation_reply;
            DROP TABLE conversation_questions; DROP TABLE conversation_messages; DROP TABLE conversation_legacy_messages; DROP TABLE conversation_turns; DROP TABLE conversations;
            INSERT INTO sessions (id,harness,external_id,cwd,status,role,created_at,updated_at,last_seen_at) VALUES ('s','claude-code','s','/workspace','active','coordinator',1,1,1);
            INSERT INTO messages (id,session_id,direction,kind,body,delivery,created_at) VALUES (1,'s','from_agent','text','starting','delivered',2);
            INSERT INTO messages (id,session_id,direction,kind,body,delivery,created_at) VALUES (2,'s','to_agent','text','queued','queued',3);
            INSERT INTO messages (id,session_id,direction,kind,body,delivery,created_at) VALUES (3,'s','from_agent','permission','approve','delivered',4);
            INSERT INTO questions (id,session_id,message_id,kind,prompt,options,status,created_at) VALUES ('q','s',3,'permission','approve','[]','pending',4);
            PRAGMA user_version=25;").unwrap();
        drop(conn);
        for version in [25, 27] {
            if version == 27 {
                let conn = Connection::open(&path).unwrap();
                conn.execute_batch("UPDATE conversation_legacy_messages SET turn_id=(SELECT id FROM conversation_turns WHERE legacy_message_id=2) WHERE message_id=3;
                    UPDATE conversation_turns SET status='completed' WHERE legacy_message_id=1;
                    PRAGMA user_version=27;").unwrap();
            }
            let db = Db::open(&path).unwrap();
            let desktop = db.open_conversation("/workspace", "s", "desktop").unwrap();
            let initial = db.turn_for_legacy_message(&desktop.id, 1).unwrap().unwrap();
            let queued = db.turn_for_legacy_message(&desktop.id, 2).unwrap().unwrap();
            assert_eq!(initial.status, "running");
            assert_eq!(queued.status, "queued");
            let history = db.desktop_messages("s", &desktop.id, None, 100).unwrap();
            assert_eq!(history.iter().find(|m| m.message.id == 3).unwrap().turn_id, Some(initial.id));
            assert!(!db.desktop_answer(&desktop.id, queued.id, "q", "yes").unwrap());
            assert!(!db.claim_turn(&desktop.id, queued.id).unwrap());
        }
        let db = Db::open(&path).unwrap();
        let desktop = db.open_conversation("/workspace", "s", "desktop").unwrap();
        let initial = db.turn_for_legacy_message(&desktop.id, 1).unwrap().unwrap();
        assert!(db.desktop_answer(&desktop.id, initial.id, "q", "yes").unwrap());
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn migration_preserves_initial_turn_state_without_question() {
        for version in [25, 28] {
            let dir = std::env::temp_dir().join(format!("jgt-unfinished-initial-turn-{}", ulid::Ulid::generate()));
            let path = dir.join("hub.db");
            drop(Db::open(&path).unwrap());
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("DROP TRIGGER desktop_conversation_role; DROP TRIGGER desktop_conversation_message; DROP TRIGGER desktop_conversation_delivery; DROP TRIGGER desktop_conversation_reply;
                DROP TABLE conversation_questions; DROP TABLE conversation_messages; DROP TABLE conversation_legacy_messages; DROP TABLE conversation_turns; DROP TABLE conversations;
                INSERT INTO sessions (id,harness,external_id,cwd,status,role,created_at,updated_at,last_seen_at) VALUES
                    ('active','claude-code','active','/active','active','coordinator',1,1,1),
                    ('unmirrored','claude-code','unmirrored','/unmirrored','active','coordinator',1,1,1),
                    ('complete','claude-code','complete','/complete','active','coordinator',1,1,1),
                    ('delivered','claude-code','delivered','/delivered','active','coordinator',1,1,1),
                    ('ended','claude-code','ended','/ended','ended','coordinator',1,1,1);
                INSERT INTO messages (id,session_id,direction,kind,body,delivery,created_at) VALUES
                    (1,'active','from_agent','text','starting','delivered',2),
                    (2,'active','to_agent','text','queued','queued',3),
                    (3,'active','from_agent','text','working','delivered',4),
                    (4,'complete','from_agent','reply','done','delivered',2),
                    (5,'complete','to_agent','text','queued','queued',3),
                    (6,'delivered','from_agent','text','starting','delivered',2),
                    (7,'delivered','to_agent','text','delivered','delivered',3),
                    (8,'ended','from_agent','text','starting','delivered',2),
                    (9,'unmirrored','from_agent','text','starting','delivered',2),
                    (10,'unmirrored','to_agent','text','queued','queued',3);
                PRAGMA user_version=25;").unwrap();
            drop(conn);
            if version == 28 {
                drop(Db::open(&path).unwrap());
                let conn = Connection::open(&path).unwrap();
                conn.execute_batch("UPDATE conversation_turns SET status='running' WHERE legacy_message_id IN (1,9); PRAGMA user_version=28;").unwrap();
                drop(conn);
                let db = Db::open(&path).unwrap();
                db.complete_desktop_turns("unmirrored").unwrap();
                drop(db);
                let conn = Connection::open(&path).unwrap();
                conn.execute_batch("PRAGMA user_version=28;").unwrap();
            }
            let db = Db::open(&path).unwrap();
            let desktop = db.open_conversation("/active", "active", "desktop").unwrap();
            let initial = db.turn_for_legacy_message(&desktop.id, 1).unwrap().unwrap();
            let queued = db.turn_for_legacy_message(&desktop.id, 2).unwrap().unwrap();
            assert_eq!(initial.status, if version == 28 { "running" } else { "completed" });
            assert_eq!(queued.status, "queued");
            let history = db.desktop_messages("active", &desktop.id, None, 100).unwrap();
            assert_eq!(history.iter().find(|m| m.message.id == 3).unwrap().turn_id, Some(initial.id));
            if version == 28 {
                assert!(!db.claim_turn(&desktop.id, queued.id).unwrap());
            }
            for (session, message) in [("complete", 4), ("delivered", 6), ("ended", 8)] {
                let id = format!("desktop:{session}");
                assert_eq!(db.turn_for_legacy_message(&id, message).unwrap().unwrap().status, "completed");
            }
            let unmirrored = db.open_conversation("/unmirrored", "unmirrored", "desktop").unwrap();
            let completed = db.turn_for_legacy_message(&unmirrored.id, 9).unwrap().unwrap();
            let next = db.turn_for_legacy_message(&unmirrored.id, 10).unwrap().unwrap();
            assert_eq!(completed.status, "completed");
            assert!(!db.claim_turn(&unmirrored.id, next.id).unwrap(), "active native session owns the workspace");
            db.set_status("unmirrored", jgt_core::SessionStatus::Idle, None).unwrap();
            assert!(db.claim_turn(&unmirrored.id, next.id).unwrap());
            if version == 28 {
                let reply = db.insert_message("active", jgt_core::Direction::FromAgent, MessageKind::Reply, "done", &serde_json::Value::Null, jgt_core::Delivery::Delivered).unwrap();
                let history = db.desktop_messages("active", &desktop.id, None, 100).unwrap();
                assert_eq!(history.iter().find(|m| m.message.id == reply.id).unwrap().turn_id, Some(initial.id));
                assert!(!db.claim_turn(&desktop.id, queued.id).unwrap(), "active native session owns the workspace");
                db.set_status("active", jgt_core::SessionStatus::Idle, None).unwrap();
                assert!(db.claim_turn(&desktop.id, queued.id).unwrap());
            }
            drop(db);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn initial_turn_lifecycle_survives_restart_and_unmirrored_completion() {
        let dir = std::env::temp_dir().join(format!("jgt-initial-turn-lifecycle-{}", ulid::Ulid::generate()));
        let path = dir.join("hub.db");
        let db = Db::open(&path).unwrap();
        create_session(&db, "s");
        db.set_status("s", jgt_core::SessionStatus::Idle, None).unwrap();
        db.set_status("s", jgt_core::SessionStatus::Active, None).unwrap();
        let desktop = db.open_conversation("/workspace", "s", "desktop").unwrap();
        let initial = db.conversation_turns(&desktop.id).unwrap()[0].clone();
        assert_eq!(initial.status, "running");
        let queued = db.insert_message("s", jgt_core::Direction::ToAgent, MessageKind::Text, "queued", &serde_json::Value::Null, jgt_core::Delivery::Queued).unwrap();
        let queued_turn = db.turn_for_legacy_message(&desktop.id, queued.id).unwrap().unwrap();
        let message = db.insert_message("s", jgt_core::Direction::FromAgent, MessageKind::Text, "working", &serde_json::Value::Null, jgt_core::Delivery::Delivered).unwrap();
        drop(db);
        let db = Db::open(&path).unwrap();
        assert_eq!(db.conversation_turn(&desktop.id, initial.id).unwrap().unwrap().status, "running");
        assert!(!db.claim_turn(&desktop.id, queued_turn.id).unwrap());
        let history = db.desktop_messages("s", &desktop.id, None, 100).unwrap();
        assert_eq!(history.iter().find(|m| m.message.id == message.id).unwrap().turn_id, Some(initial.id));
        db.set_status("s", jgt_core::SessionStatus::Idle, None).unwrap();
        db.complete_desktop_turns("s").unwrap();
        db.set_status("s", jgt_core::SessionStatus::Active, None).unwrap();
        drop(db);
        let db = Db::open(&path).unwrap();
        assert_eq!(db.conversation_turn(&desktop.id, initial.id).unwrap().unwrap().status, "completed");
        assert!(!db.claim_turn(&desktop.id, queued_turn.id).unwrap(), "active native session owns the workspace");
        db.set_status("s", jgt_core::SessionStatus::Idle, None).unwrap();
        assert!(db.claim_turn(&desktop.id, queued_turn.id).unwrap());
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn legacy_active_turn_associations_survive_migration_and_restart() {
        let dir = std::env::temp_dir().join(format!("jgt-legacy-association-{}", ulid::Ulid::generate()));
        let path = dir.join("hub.db");
        let db = Db::open(&path).unwrap();
        create_session(&db, "s");
        let desktop = db.open_conversation("/workspace", "s", "desktop").unwrap();
        let first = db.insert_message("s", jgt_core::Direction::ToAgent, MessageKind::Text, "first", &serde_json::Value::Null, jgt_core::Delivery::Queued).unwrap();
        let first_turn = db.turn_for_legacy_message(&desktop.id, first.id).unwrap().unwrap();
        assert!(db.claim_turn(&desktop.id, first_turn.id).unwrap());
        let second = db.insert_message("s", jgt_core::Direction::ToAgent, MessageKind::Text, "second", &serde_json::Value::Null, jgt_core::Delivery::Queued).unwrap();
        let second_turn = db.turn_for_legacy_message(&desktop.id, second.id).unwrap().unwrap();
        let prompt = db.insert_message("s", jgt_core::Direction::FromAgent, MessageKind::Permission, "allow?", &serde_json::Value::Null, jgt_core::Delivery::Delivered).unwrap();
        db.with(|c| { c.execute("INSERT INTO questions (id,session_id,message_id,kind,prompt,options,status,created_at) VALUES ('q','s',?1,'permission','allow?','[]','pending',?2)", params![prompt.id, prompt.created_at])?; Ok(()) }).unwrap();
        let history = db.desktop_messages("s", &desktop.id, None, 100).unwrap();
        assert_eq!(history.iter().find(|m| m.message.id == prompt.id).unwrap().turn_id, Some(first_turn.id));
        assert!(!db.desktop_answer(&desktop.id, second_turn.id, "q", "yes").unwrap());
        drop(db);
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("DELETE FROM conversation_legacy_messages; PRAGMA user_version=26;").unwrap();
        drop(conn);
        let db = Db::open(&path).unwrap();
        let history = db.desktop_messages("s", &desktop.id, None, 100).unwrap();
        assert_eq!(history.iter().find(|m| m.message.id == prompt.id).unwrap().turn_id, Some(first_turn.id));
        assert!(!db.desktop_answer(&desktop.id, second_turn.id, "q", "yes").unwrap());
        assert!(db.desktop_answer(&desktop.id, first_turn.id, "q", "yes").unwrap());
        let reply = db.insert_message("s", jgt_core::Direction::FromAgent, MessageKind::Reply, "done", &serde_json::Value::Null, jgt_core::Delivery::Delivered).unwrap();
        db.desktop_read(&desktop.id, second_turn.id, "s").unwrap();
        assert!(db.message(reply.id).unwrap().unwrap().read_at.is_none());
        db.desktop_read(&desktop.id, first_turn.id, "s").unwrap();
        assert!(db.message(reply.id).unwrap().unwrap().read_at.is_some());
        drop(db);
        let db = Db::open(&path).unwrap();
        let history = db.desktop_messages("s", &desktop.id, None, 100).unwrap();
        assert_eq!(history.iter().find(|m| m.message.id == reply.id).unwrap().turn_id, Some(first_turn.id));
        assert_eq!(db.conversation_turn(&desktop.id, second_turn.id).unwrap().unwrap().status, "queued");
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unacknowledged_desktop_delivery_survives_restart() {
        let dir = std::env::temp_dir().join(format!("jgt-conversation-unacked-{}", ulid::Ulid::generate()));
        let path = dir.join("hub.db");
        let db = Db::open(&path).unwrap();
        create_session(&db, "s");
        let message = db.insert_message("s", jgt_core::Direction::ToAgent, MessageKind::Text, "pending", &serde_json::Value::Null, jgt_core::Delivery::Queued).unwrap();
        assert_eq!(db.take_queued_with_ack("s", true).unwrap()[0].id, message.id);
        drop(db);
        let db = Db::open(&path).unwrap();
        assert_eq!(db.take_desktop_unacked("s", true).unwrap(), vec![message.id]);
        assert_eq!(db.take_desktop_unacked("s", false).unwrap(), vec![message.id]);
        assert!(db.take_desktop_unacked("s", false).unwrap().is_empty());
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn desktop_turns_are_delivered_one_at_a_time_without_terminal_conversation() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        create_session(&db, "s");
        let desktop = db.open_conversation("/workspace", "s", "desktop").unwrap();
        let first = db.insert_message("s", jgt_core::Direction::ToAgent, MessageKind::Text, "first", &serde_json::Value::Null, jgt_core::Delivery::Queued).unwrap();
        let second = db.insert_message("s", jgt_core::Direction::ToAgent, MessageKind::Text, "second", &serde_json::Value::Null, jgt_core::Delivery::Queued).unwrap();
        assert_eq!(db.take_queued("s").unwrap()[0].id, first.id);
        assert!(db.take_queued("s").unwrap().is_empty());
        let turn = db.turn_for_legacy_message(&desktop.id, first.id).unwrap().unwrap();
        assert!(db.desktop_reply(&desktop.id, turn.id, "s", "done").unwrap());
        assert_eq!(db.take_queued("s").unwrap()[0].id, second.id);
    }

    #[test]
    fn executor_grant_requires_active_parent_and_turn() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        create_session(&db, "s");
        let session = db.session("s").unwrap().unwrap();
        let terminal = db.open_conversation("/workspace", "s", "terminal").unwrap();
        let turn = db.terminal_send(&terminal.id, "s", "hello").unwrap();
        let parent = jgt_core::sandbox_token::Launch { id: "parent".into(), project: "/workspace".into(), role: Some("coordinator".into()), parent: None, external_id: Some("s".into()), resume: true, host: true, harness: Some(jgt_core::Harness::ClaudeCode), executor_parent: None, supervisor: true };
        let mut child = parent.clone();
        child.id = "executor".into();
        child.executor_parent = Some(parent.id.clone());
        child.supervisor = false;
        db.with(|c| { c.execute("INSERT INTO sandbox_launches(id,external_id,session_id,supervisor) VALUES ('parent','s','s',1)", [])?; Ok(()) }).unwrap();
        assert!(db.board(|b| b.reserve_conversation_executor(&child, &parent, &session, &terminal.id, turn.id)).is_err());
        assert!(db.claim_workspace_turn(&terminal.id, turn.id, Some(&parent.id)).unwrap());
        let mut foreign = child.clone();
        foreign.project = "/other".into();
        assert!(db.board(|b| b.reserve_conversation_executor(&foreign, &parent, &session, &terminal.id, turn.id)).is_err());
        db.board(|b| b.reserve_conversation_executor(&child, &parent, &session, &terminal.id, turn.id)).unwrap();
        assert_eq!(db.board::<_, rusqlite::Error>(|b| b.conversation_executor("executor")).unwrap(), Some((terminal.id.clone(), turn.id, "s".into())));
        assert!(db.interrupt_turn(&terminal.id, turn.id).unwrap());
        assert!(db.board::<_, rusqlite::Error>(|b| b.conversation_executor("executor")).unwrap().is_none());
        assert!(db.board::<_, rusqlite::Error>(|b| b.launch_session("parent")).unwrap().is_some());
    }

    #[test]
    fn desktop_executor_messages_require_the_addressed_active_turn() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        create_session(&db, "s");
        let desktop = db.open_conversation("/workspace", "s", "desktop").unwrap();
        let input = db.insert_message("s", jgt_core::Direction::ToAgent, MessageKind::Text, "prompt", &serde_json::Value::Null, jgt_core::Delivery::Queued).unwrap();
        let turn = db.turn_for_legacy_message(&desktop.id, input.id).unwrap().unwrap();
        let req = jgt_core::api::AgentMessageRequest { kind: MessageKind::Text, body: "scoped".into(), meta: serde_json::Value::Null };
        assert!(db.desktop_agent_message(&desktop.id, turn.id, "s", &req).unwrap().is_none());
        assert!(db.claim_turn(&desktop.id, turn.id).unwrap());
        assert_eq!(db.desktop_input(&desktop.id, turn.id).unwrap().as_deref(), Some("prompt"));
        assert!(db.desktop_agent_message(&desktop.id, turn.id, "other", &req).unwrap().is_none());
        assert_eq!(db.desktop_agent_message(&desktop.id, turn.id, "s", &req).unwrap().unwrap().body, "scoped");
        assert!(db.interrupt_turn(&desktop.id, turn.id).unwrap());
        assert!(db.desktop_agent_message(&desktop.id, turn.id, "s", &req).unwrap().is_none());
    }

    #[test]
    fn executor_messages_are_confined_to_terminal_history() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        create_session(&db, "s");
        let desktop = db.open_conversation("/workspace", "s", "desktop").unwrap();
        let terminal = db.open_conversation("/workspace", "s", "terminal").unwrap();
        let turn = db.terminal_send(&terminal.id, "s", "hello").unwrap();
        let req = jgt_core::api::AgentMessageRequest { kind: MessageKind::Text, body: "private".into(), meta: serde_json::Value::Null };
        assert!(db.terminal_agent_message(&terminal.id, turn.id, "s", &req).unwrap().is_none());
        assert!(db.claim_turn(&terminal.id, turn.id).unwrap());
        assert_eq!(db.terminal_agent_message(&terminal.id, turn.id, "s", &req).unwrap().unwrap().body, "private");
        assert!(db.desktop_messages("s", &desktop.id, None, 20).unwrap().is_empty());
        assert_eq!(db.terminal_messages(&terminal.id, None, 20).unwrap().last().unwrap().message.body, "private");
        assert!(db.interrupt_turn(&terminal.id, turn.id).unwrap());
        assert!(db.terminal_agent_message(&terminal.id, turn.id, "s", &req).unwrap().is_none());
    }

    #[test]
    fn terminal_input_is_selected_by_turn_independent_of_history_size() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        create_session(&db, "s");
        let terminal = db.open_conversation("/workspace", "s", "terminal").unwrap();
        let first = db.terminal_send(&terminal.id, "s", "original").unwrap();
        for _ in 0..1001 {
            db.terminal_send(&terminal.id, "s", "later").unwrap();
        }
        assert!(db.claim_turn(&terminal.id, first.id).unwrap());
        assert_eq!(db.terminal_input(&terminal.id, first.id).unwrap().as_deref(), Some("original"));
        assert!(db.terminal_input("other", first.id).unwrap().is_none());
        assert!(db.interrupt_turn(&terminal.id, first.id).unwrap());
        assert!(db.terminal_input(&terminal.id, first.id).unwrap().is_none());
    }

    #[test]
    fn next_workspace_turn_returns_oldest_eligible_input() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        create_session(&db, "s");
        let desktop = db.open_conversation("/workspace", "s", "desktop").unwrap();
        let terminal = db.open_conversation("/workspace", "s", "terminal").unwrap();
        let first = db.terminal_send(&terminal.id, "s", "first").unwrap();
        let next = db.insert_message("s", jgt_core::Direction::ToAgent, MessageKind::Text, "second", &serde_json::Value::Null, jgt_core::Delivery::Queued).unwrap();
        assert_eq!(db.next_workspace_turn("/workspace").unwrap().unwrap().id, first.id);
        assert!(db.claim_turn(&terminal.id, first.id).unwrap());
        assert!(db.next_workspace_turn("/workspace").unwrap().is_none());
        assert!(db.terminal_reply(&terminal.id, first.id, "s", "done").unwrap());
        assert_eq!(db.next_workspace_turn("/workspace").unwrap().unwrap().id, db.turn_for_legacy_message(&desktop.id, next.id).unwrap().unwrap().id);
        assert!(db.next_workspace_turn("/other").unwrap().is_none());
    }

    #[test]
    fn queued_conversations_survive_database_reopen_in_acceptance_order() {
        let dir = std::env::temp_dir().join(format!("jgt-queue-reopen-{}", ulid::Ulid::generate()));
        let path = dir.join("hub.db");
        let db = Db::open(&path).unwrap();
        create_session(&db, "s");
        let desktop = db.open_conversation("/workspace", "s", "desktop").unwrap();
        let terminal = db.open_conversation("/workspace", "s", "terminal").unwrap();
        let active = db.terminal_send(&terminal.id, "s", "active").unwrap();
        assert!(db.claim_turn(&terminal.id, active.id).unwrap());
        let message = db.insert_message("s", jgt_core::Direction::ToAgent, MessageKind::Text, "desktop", &serde_json::Value::Null, jgt_core::Delivery::Queued).unwrap();
        let desktop_turn = db.turn_for_legacy_message(&desktop.id, message.id).unwrap().unwrap();
        let later = db.terminal_send(&terminal.id, "s", "terminal").unwrap();
        drop(db);
        let db = Db::open(&path).unwrap();
        db.reconcile_workspace(Some("/workspace")).unwrap();
        assert_eq!(db.conversation_turn(&terminal.id, active.id).unwrap().unwrap().status, "interrupted");
        assert_eq!(db.next_workspace_turn("/workspace").unwrap().unwrap().id, desktop_turn.id);
        assert!(db.claim_turn(&desktop.id, desktop_turn.id).unwrap());
        assert!(db.next_workspace_turn("/workspace").unwrap().is_none());
        assert!(db.desktop_reply(&desktop.id, desktop_turn.id, "s", "done").unwrap());
        assert_eq!(db.next_workspace_turn("/workspace").unwrap().unwrap().id, later.id);
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn answering_terminal_approval_releases_desktop_after_reply() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        create_session(&db, "s");
        let desktop = db.open_conversation("/workspace", "s", "desktop").unwrap();
        let terminal = db.open_conversation("/workspace", "s", "terminal").unwrap();
        let active = db.terminal_send(&terminal.id, "s", "first").unwrap();
        assert!(db.claim_turn(&terminal.id, active.id).unwrap());
        let request = QuestionRequest { kind: MessageKind::Permission, prompt: "allow?".into(), options: vec![], meta: serde_json::Value::Null, timeout_secs: Some(60) };
        let question = db.terminal_question(&terminal.id, active.id, "s", &request, 60).unwrap().unwrap();
        let message = db.insert_message("s", jgt_core::Direction::ToAgent, MessageKind::Text, "next", &serde_json::Value::Null, jgt_core::Delivery::Queued).unwrap();
        let queued = db.turn_for_legacy_message(&desktop.id, message.id).unwrap().unwrap();
        assert!(!db.terminal_reply(&terminal.id, active.id, "s", "too soon").unwrap());
        assert!(!db.claim_turn(&desktop.id, queued.id).unwrap());
        assert!(db.terminal_answer(&terminal.id, active.id, &question.id, "allow").unwrap());
        assert!(!db.claim_turn(&desktop.id, queued.id).unwrap());
        assert!(db.terminal_reply(&terminal.id, active.id, "s", "done").unwrap());
        assert!(db.claim_turn(&desktop.id, queued.id).unwrap());
    }

    #[test]
    fn terminal_failure_is_scoped_and_unblocks_the_workspace() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        create_session(&db, "s");
        let desktop = db.open_conversation("/workspace", "s", "desktop").unwrap();
        let terminal = db.open_conversation("/workspace", "s", "terminal").unwrap();
        let first = db.terminal_send(&terminal.id, "s", "first").unwrap();
        let second = db.terminal_send(&terminal.id, "s", "second").unwrap();
        assert!(db.claim_turn(&terminal.id, first.id).unwrap());
        assert!(db.terminal_failure(&terminal.id, first.id, "s", "failed").unwrap());
        assert!(!db.terminal_failure(&terminal.id, first.id, "s", "duplicate").unwrap());
        assert_eq!(db.conversation_turn(&terminal.id, first.id).unwrap().unwrap().status, "failed");
        assert_eq!(db.terminal_messages(&terminal.id, None, 20).unwrap().last().unwrap().message.body, "failed");
        assert!(db.desktop_messages("s", &desktop.id, None, 20).unwrap().is_empty());
        assert!(db.claim_turn(&terminal.id, second.id).unwrap());
    }

    #[test]
    fn coordinator_loss_interrupts_a_claim_before_executor_grant() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        create_session(&db, "s");
        db.open_conversation("/workspace", "s", "desktop").unwrap();
        let terminal = db.open_conversation("/workspace", "s", "terminal").unwrap();
        let first = db.terminal_send(&terminal.id, "s", "first").unwrap();
        let second = db.terminal_send(&terminal.id, "s", "second").unwrap();
        assert!(db.claim_turn(&terminal.id, first.id).unwrap());
        db.interrupt_desktop_turn("s").unwrap();
        assert_eq!(db.conversation_turn(&terminal.id, first.id).unwrap().unwrap().status, "interrupted");
        assert!(db.claim_turn(&terminal.id, second.id).unwrap());
        assert!(!db.claim_turn(&terminal.id, first.id).unwrap());
    }

    #[test]
    fn startup_interrupts_claimed_turn_without_replaying_or_losing_queue() {
        let dir = std::env::temp_dir().join(format!("jgt-reconcile-{}", ulid::Ulid::generate()));
        let path = dir.join("hub.db");
        let db = Db::open(&path).unwrap();
        create_session(&db, "s");
        let terminal = db.open_conversation("/workspace", "s", "terminal").unwrap();
        let first = db.terminal_send(&terminal.id, "s", "first").unwrap();
        let second = db.terminal_send(&terminal.id, "s", "second").unwrap();
        assert!(db.claim_turn(&terminal.id, first.id).unwrap());
        drop(db);

        let db = Db::open(&path).unwrap();
        assert_eq!(db.interrupt_claimed_turns().unwrap(), 1);
        assert_eq!(db.interrupt_claimed_turns().unwrap(), 0);
        assert_eq!(db.conversation_turn(&terminal.id, first.id).unwrap().unwrap().status, "interrupted");
        assert_eq!(db.conversation_turn(&terminal.id, second.id).unwrap().unwrap().status, "queued");
        assert!(!db.claim_turn(&terminal.id, first.id).unwrap());
        assert!(!db.terminal_reply(&terminal.id, first.id, "s", "late").unwrap());
        assert!(db.claim_turn(&terminal.id, second.id).unwrap());
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn startup_interrupts_desktop_claim_and_keeps_terminal_input() {
        let dir = std::env::temp_dir().join(format!("jgt-desktop-reconcile-{}", ulid::Ulid::generate()));
        let path = dir.join("hub.db");
        let db = Db::open(&path).unwrap();
        create_session(&db, "s");
        let desktop = db.open_conversation("/workspace", "s", "desktop").unwrap();
        let terminal = db.open_conversation("/workspace", "s", "terminal").unwrap();
        let message = db.insert_message("s", jgt_core::Direction::ToAgent, MessageKind::Text, "desktop", &serde_json::Value::Null, jgt_core::Delivery::Queued).unwrap();
        let first = db.turn_for_legacy_message(&desktop.id, message.id).unwrap().unwrap();
        let second = db.terminal_send(&terminal.id, "s", "terminal").unwrap();
        assert!(db.claim_turn(&desktop.id, first.id).unwrap());
        drop(db);

        let db = Db::open(&path).unwrap();
        assert_eq!(db.interrupt_claimed_turns().unwrap(), 1);
        assert_eq!(db.conversation_turn(&desktop.id, first.id).unwrap().unwrap().status, "interrupted");
        assert_eq!(db.conversation_turn(&terminal.id, second.id).unwrap().unwrap().status, "queued");
        assert!(db.desktop_input(&desktop.id, first.id).unwrap().is_none());
        assert!(!db.desktop_reply(&desktop.id, first.id, "s", "late").unwrap());
        assert!(db.claim_turn(&terminal.id, second.id).unwrap());
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn interrupted_terminal_turn_rejects_late_output_after_restart() {
        let dir = std::env::temp_dir().join(format!("jgt-terminal-interrupted-{}", ulid::Ulid::generate()));
        let path = dir.join("hub.db");
        let db = Db::open(&path).unwrap();
        create_session(&db, "s");
        let terminal = db.open_conversation("/workspace", "s", "terminal").unwrap();
        let first = db.terminal_send(&terminal.id, "s", "first").unwrap();
        let second = db.terminal_send(&terminal.id, "s", "second").unwrap();
        assert!(db.claim_turn(&terminal.id, first.id).unwrap());
        assert!(db.interrupt_turn(&terminal.id, first.id).unwrap());
        drop(db);
        let db = Db::open(&path).unwrap();
        assert_eq!(db.conversation_turn(&terminal.id, first.id).unwrap().unwrap().status, "interrupted");
        assert!(!db.ack_turn(&terminal.id, first.id).unwrap());
        let req = QuestionRequest { kind: MessageKind::Question, prompt: "late".into(), options: vec![], meta: serde_json::Value::Null, timeout_secs: Some(60) };
        assert!(db.terminal_question(&terminal.id, first.id, "s", &req, 60).unwrap().is_none());
        assert!(!db.claim_turn(&terminal.id, first.id).unwrap());
        assert!(db.claim_turn(&terminal.id, second.id).unwrap());
        assert!(!db.terminal_reply(&terminal.id, first.id, "s", "late").unwrap());
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn interrupted_desktop_turn_is_not_redelivered_and_keeps_later_input() {
        let dir = std::env::temp_dir().join(format!("jgt-interrupted-{}", ulid::Ulid::generate()));
        let path = dir.join("hub.db");
        let db = Db::open(&path).unwrap();
        create_session(&db, "s");
        let desktop = db.open_conversation("/workspace", "s", "desktop").unwrap();
        let first = db.insert_message("s", jgt_core::Direction::ToAgent, MessageKind::Text, "first", &serde_json::Value::Null, jgt_core::Delivery::Queued).unwrap();
        let turn = db.turn_for_legacy_message(&desktop.id, first.id).unwrap().unwrap();
        assert_eq!(db.take_queued_with_ack("s", true).unwrap()[0].id, first.id);
        let next = db.insert_message("s", jgt_core::Direction::ToAgent, MessageKind::Text, "next", &serde_json::Value::Null, jgt_core::Delivery::Queued).unwrap();
        db.interrupt_desktop_turn("s").unwrap();
        drop(db);
        let db = Db::open(&path).unwrap();
        assert_eq!(db.conversation_turn(&desktop.id, turn.id).unwrap().unwrap().status, "interrupted");
        assert!(db.take_desktop_unacked("s", true).unwrap().is_empty());
        assert_eq!(db.take_queued("s").unwrap()[0].id, next.id);
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn relay_reaches_active_desktop_turn_while_user_input_remains_queued() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        create_session(&db, "s");
        let desktop = db.open_conversation("/workspace", "s", "desktop").unwrap();
        let first = db.insert_message("s", jgt_core::Direction::ToAgent, MessageKind::Text, "first", &serde_json::Value::Null, jgt_core::Delivery::Queued).unwrap();
        assert_eq!(db.take_queued("s").unwrap()[0].id, first.id);
        let next = db.insert_message("s", jgt_core::Direction::ToAgent, MessageKind::Text, "next", &serde_json::Value::Null, jgt_core::Delivery::Queued).unwrap();
        let relay = db.insert_message("s", jgt_core::Direction::ToAgent, MessageKind::Text, "worker", &serde_json::json!({"relay_from": "worker"}), jgt_core::Delivery::Queued).unwrap();
        assert_eq!(db.take_queued("s").unwrap()[0].id, relay.id);
        let first_turn = db.turn_for_legacy_message(&desktop.id, first.id).unwrap().unwrap();
        assert!(db.desktop_reply(&desktop.id, first_turn.id, "s", "done").unwrap());
        assert_eq!(db.take_queued("s").unwrap()[0].id, next.id);
    }

    #[test]
    fn concurrent_claims_start_only_the_oldest_workspace_turn() {
        let db = std::sync::Arc::new(Db::open(std::path::Path::new(":memory:")).unwrap());
        create_session(&db, "s");
        let desktop = db.open_conversation("/workspace", "s", "desktop").unwrap();
        let terminal = db.open_conversation("/workspace", "s", "terminal").unwrap();
        let input = db.insert_message("s", jgt_core::Direction::ToAgent, MessageKind::Text, "first", &serde_json::Value::Null, jgt_core::Delivery::Queued).unwrap();
        let first = db.turn_for_legacy_message(&desktop.id, input.id).unwrap().unwrap();
        let second = db.terminal_send(&terminal.id, "s", "second").unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
        let first_claim = {
            let db = db.clone();
            let barrier = barrier.clone();
            let id = desktop.id.clone();
            std::thread::spawn(move || { barrier.wait(); db.claim_turn(&id, first.id).unwrap() })
        };
        let second_claim = {
            let db = db.clone();
            let barrier = barrier.clone();
            let id = terminal.id.clone();
            std::thread::spawn(move || { barrier.wait(); db.claim_turn(&id, second.id).unwrap() })
        };
        barrier.wait();
        assert!(first_claim.join().unwrap());
        assert!(!second_claim.join().unwrap());
    }

    #[test]
    fn desktop_and_terminal_claims_follow_workspace_acceptance_order() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        create_session(&db, "s");
        let desktop = db.open_conversation("/workspace", "s", "desktop").unwrap();
        let terminal = db.open_conversation("/workspace", "s", "terminal").unwrap();
        let message = db.insert_message("s", jgt_core::Direction::ToAgent, MessageKind::Text, "desktop", &serde_json::Value::Null, jgt_core::Delivery::Queued).unwrap();
        let desktop_turn = db.turn_for_legacy_message(&desktop.id, message.id).unwrap().unwrap();
        let terminal_turn = db.terminal_send(&terminal.id, "s", "terminal").unwrap();
        assert!(!db.claim_turn(&terminal.id, terminal_turn.id).unwrap());
        assert_eq!(db.take_queued("s").unwrap().len(), 1);
        assert!(!db.claim_turn(&terminal.id, terminal_turn.id).unwrap());
        assert!(db.desktop_reply(&desktop.id, desktop_turn.id, "s", "done").unwrap());
        assert!(db.claim_turn(&terminal.id, terminal_turn.id).unwrap());
        let next = db.insert_message("s", jgt_core::Direction::ToAgent, MessageKind::Text, "later", &serde_json::Value::Null, jgt_core::Delivery::Queued).unwrap();
        assert!(db.take_queued("s").unwrap().is_empty());
        assert!(db.fail_conversation_turn(&terminal.id, terminal_turn.id).unwrap());
        assert_eq!(db.take_queued("s").unwrap()[0].id, next.id);
    }

    #[test]
    fn worker_origin_survives_reopening_the_database() {
        let dir = std::env::temp_dir().join(format!("jgt-worker-origin-{}", ulid::Ulid::generate()));
        let path = dir.join("hub.db");
        let db = Db::open(&path).unwrap();
        create_session(&db, "s");
        let terminal = db.open_conversation("/workspace", "s", "terminal").unwrap();
        let turn = db.terminal_send(&terminal.id, "s", "start worker").unwrap();
        db.with(|c| { c.execute("INSERT INTO worker_conversation_origins (launch_id,worker_external_id,coordinator_id,conversation_id,turn_id) VALUES ('l','w','s',?1,?2)", params![terminal.id,turn.id])?; Ok(()) }).unwrap();
        drop(db);
        let db = Db::open(&path).unwrap();
        let (_, origin, relay) = db.board::<_, rusqlite::Error>(|b| super::insert_worker_conversation_message(b.c, "w", "s", "delayed", &serde_json::json!({"relay_from":"w"}))).unwrap().unwrap();
        assert_eq!(origin.id, terminal.id);
        assert!(db.terminal_messages(&terminal.id, None, 100).unwrap().iter().any(|m| m.message.body == "delayed" && m.message.meta.get("relay_from").is_some()));
        let other = db.open_conversation("/other", "s", "terminal").unwrap();
        assert!(!db.terminal_messages(&other.id, None, 100).unwrap().iter().any(|m| m.message.body == "delayed"));
        assert_eq!(relay.status, "queued");
        assert_eq!(db.terminal_messages(&terminal.id, None, 100).unwrap().last().unwrap().message.body, "delayed");
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn latest_worker_origin_selects_desktop_before_routing() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        create_session(&db, "s");
        let terminal = db.open_conversation("/workspace", "s", "terminal").unwrap();
        let desktop = db.open_conversation("/workspace", "s", "desktop").unwrap();
        let turn = db.terminal_send(&terminal.id, "s", "start").unwrap();
        db.with(|c| {
            c.execute("INSERT INTO worker_conversation_origins VALUES ('first','worker','s',?1,?2)", params![terminal.id,turn.id])?;
            c.execute("INSERT INTO worker_conversation_origins VALUES ('second','worker','s',?1,?2)", params![desktop.id,turn.id])?;
            Ok(())
        }).unwrap();
        let origin = db.board::<_, rusqlite::Error>(|b| super::worker_conversation_origin(b.c, "worker", "s")).unwrap().unwrap();
        assert_eq!(origin.id, desktop.id);
        assert!(db.board::<_, rusqlite::Error>(|b| super::insert_worker_conversation_message(b.c, "worker", "s", "result", &serde_json::Value::Null)).unwrap().is_none());
        db.with(|c| { c.execute("INSERT INTO worker_conversation_origins VALUES ('board','worker','s','',0)", [])?; Ok(()) }).unwrap();
        assert!(db.board::<_, rusqlite::Error>(|b| super::worker_conversation_origin(b.c, "worker", "s")).unwrap().is_none());
        assert!(db.board::<_, rusqlite::Error>(|b| super::worker_conversation_origin(b.c, "board-worker", "s")).unwrap().is_none());
    }

    #[test]
    fn active_turn_only_takes_worker_events_from_its_own_conversation() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        create_session(&db, "s");
        let terminal = db.open_conversation("/workspace", "s", "terminal").unwrap();
        let desktop = db.open_conversation("/workspace", "s", "desktop").unwrap();
        let active = db.terminal_send(&terminal.id, "s", "active").unwrap();
        assert!(db.claim_turn(&terminal.id, active.id).unwrap());
        db.with(|c| { c.execute("INSERT INTO worker_conversation_origins (launch_id,worker_external_id,coordinator_id,conversation_id,turn_id) VALUES ('l','w','s',?1,?2)", params![terminal.id,active.id])?; Ok(()) }).unwrap();
        let (_, _, event) = db.board::<_, rusqlite::Error>(|b| super::insert_worker_conversation_message(b.c, "w", "s", "result", &serde_json::json!({"relay_from":"worker"}))).unwrap().unwrap();
        assert!(db.take_terminal_worker_messages(&desktop.id, active.id).unwrap().is_empty());
        assert_eq!(db.take_terminal_worker_messages(&terminal.id, active.id).unwrap()[0].body, "result");
        assert!(db.take_terminal_worker_messages(&terminal.id, active.id).unwrap().is_empty());
        assert_eq!(db.conversation_turn(&terminal.id, event.id).unwrap().unwrap().status, "completed");
        assert_eq!(db.conversation_turn(&terminal.id, active.id).unwrap().unwrap().status, "running");
    }

    #[test]
    fn reset_handoff_preserves_queued_turn_order_and_old_history() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        create_session(&db, "s");
        let desktop = db.open_conversation("/workspace", "s", "desktop").unwrap();
        let terminal = db.open_conversation("/workspace", "s", "terminal").unwrap();
        let active = db.terminal_send(&terminal.id, "s", "active").unwrap();
        assert!(db.claim_turn(&terminal.id, active.id).unwrap());
        db.set_conversation_memory(&terminal.id, Some("old-thread")).unwrap();
        let req = QuestionRequest { kind: MessageKind::Permission, prompt: "allow?".into(), options: vec![], meta: serde_json::Value::Null, timeout_secs: Some(60) };
        let question = db.terminal_question(&terminal.id, active.id, "s", &req, 60).unwrap().unwrap();
        let queued = db.insert_message("s", jgt_core::Direction::ToAgent, MessageKind::Text, "queued desktop", &serde_json::Value::Null, jgt_core::Delivery::Queued).unwrap();
        let queued_turn = db.turn_for_legacy_message(&desktop.id, queued.id).unwrap().unwrap();
        let later = db.terminal_send(&terminal.id, "s", "queued terminal").unwrap();
        db.reset_turns("s").unwrap();
        db.with(|c| { c.execute("UPDATE sessions SET status='ended',ended_reason='retired: replacement' WHERE id='s'", [])?; Ok(()) }).unwrap();
        create_session(&db, "replacement");
        let replacement = db.open_conversation("/workspace", "replacement", "desktop").unwrap();
        assert_eq!(db.conversation_turn(&terminal.id, active.id).unwrap().unwrap().status, "interrupted");
        assert!(db.conversation(&terminal.id).unwrap().unwrap().harness_thread.is_none());
        assert!(!db.terminal_answer(&terminal.id, active.id, &question.id, "Allow").unwrap());
        assert!(db.terminal_messages(&terminal.id, None, 100).unwrap().iter().any(|m| m.message.body.contains("Send the request again")));
        assert_eq!(db.next_workspace_turn("/workspace").unwrap().unwrap().id, queued_turn.id);
        assert!(db.claim_turn(&replacement.id, queued_turn.id).unwrap());
        assert_eq!(db.desktop_input(&replacement.id, queued_turn.id).unwrap().as_deref(), Some("queued desktop"));
        assert!(db.desktop_reply(&replacement.id, queued_turn.id, "replacement", "done").unwrap());
        assert!(db.claim_turn(&terminal.id, later.id).unwrap());
        assert_eq!(db.terminal_messages(&terminal.id, None, 100).unwrap()[0].message.body, "active");
    }

    #[test]
    fn worker_relay_uses_origin_and_workspace_queue_order() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        create_session(&db, "s");
        let desktop = db.open_conversation("/workspace", "s", "desktop").unwrap();
        let terminal = db.open_conversation("/workspace", "s", "terminal").unwrap();
        let first = db.terminal_send(&terminal.id, "s", "first").unwrap();
        db.with(|c| { c.execute("INSERT INTO worker_conversation_origins (launch_id,worker_external_id,coordinator_id,conversation_id,turn_id) VALUES ('launch','worker','s',?1,?2)", params![terminal.id,first.id])?; Ok(()) }).unwrap();
        let desktop_message = db.insert_message("s", jgt_core::Direction::ToAgent, MessageKind::Text, "desktop", &serde_json::Value::Null, jgt_core::Delivery::Queued).unwrap();
        let desktop_turn = db.turn_for_legacy_message(&desktop.id, desktop_message.id).unwrap().unwrap();
        let (_, origin, relay) = db.board::<_, rusqlite::Error>(|b| super::insert_worker_conversation_message(b.c, "worker", "s", "worker result", &serde_json::json!({"relay_from":"worker"}))).unwrap().unwrap();
        assert_eq!(origin.id, terminal.id);
        let activity = serde_json::to_string(&jgt_core::Event::Turn { workspace: origin.workspace.clone(), conversation_id: origin.id.clone(), turn_id: relay.id, status: relay.status.clone() }).unwrap();
        assert!(!activity.contains("worker result"));
        assert!(first.id < desktop_turn.id && desktop_turn.id < relay.id);
        assert!(db.claim_turn(&terminal.id, first.id).unwrap());
        assert!(!db.claim_turn(&terminal.id, relay.id).unwrap());
        assert!(db.terminal_reply(&terminal.id, first.id, "s", "done").unwrap());
        assert!(db.claim_turn(&desktop.id, desktop_turn.id).unwrap());
        assert!(db.desktop_reply(&desktop.id, desktop_turn.id, "s", "done").unwrap());
        assert!(db.claim_turn(&terminal.id, relay.id).unwrap());
        assert_eq!(db.terminal_input(&terminal.id, relay.id).unwrap().as_deref(), Some("worker result"));
        assert!(!db.desktop_messages("s", &desktop.id, None, 100).unwrap().iter().any(|m| m.message.body == "worker result"));
        assert!(db.board::<_, rusqlite::Error>(|b| super::insert_worker_conversation_message(b.c, "other", "s", "no", &serde_json::Value::Null)).unwrap().is_none());
    }

    #[test]
    fn workspace_activity_shares_only_turn_state_and_tracks_approvals() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        create_session(&db, "s");
        let terminal = db.open_conversation("/workspace", "s", "terminal").unwrap();
        let attached = db.open_conversation("/workspace", "s", "terminal").unwrap();
        assert_eq!(terminal.id, attached.id);
        let turn = db.terminal_send(&terminal.id, "s", "private prompt").unwrap();
        assert!(db.claim_turn(&terminal.id, turn.id).unwrap());
        let req = QuestionRequest { kind: MessageKind::Permission, prompt: "private approval".into(), options: vec![], meta: serde_json::Value::Null, timeout_secs: Some(60) };
        let question = db.terminal_question(&terminal.id, turn.id, "s", &req, 60).unwrap().unwrap();
        let activity = db.workspace_activity("/workspace").unwrap();
        assert_eq!(activity[0].status, "waiting_for_approval");
        let serialized = serde_json::to_string(&activity).unwrap();
        assert!(!serialized.contains("private"));
        assert!(db.workspace_activity("/other").unwrap().is_empty());
        assert!(db.terminal_answer(&terminal.id, turn.id, &question.id, "yes").unwrap());
        assert_eq!(db.workspace_activity("/workspace").unwrap()[0].status, "running");
    }

    #[test]
    fn answers_are_scoped_pending_and_bound_to_a_running_turn() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        create_session(&db, "s");
        let desktop = db.open_conversation("/workspace", "s", "desktop").unwrap();
        let terminal = db.open_conversation("/workspace", "s", "terminal").unwrap();
        let first = db.terminal_send(&terminal.id, "s", "first").unwrap();
        let next = db.terminal_send(&terminal.id, "s", "next").unwrap();
        assert!(db.claim_turn(&terminal.id, first.id).unwrap());
        let req = QuestionRequest { kind: MessageKind::Question, prompt: "continue?".into(), options: vec![], meta: serde_json::Value::Null, timeout_secs: Some(60) };
        let question = db.terminal_question(&terminal.id, first.id, "s", &req, 60).unwrap().unwrap();
        assert!(!db.terminal_answer(&desktop.id, first.id, &question.id, "wrong conversation").unwrap());
        assert!(!db.terminal_answer(&terminal.id, next.id, &question.id, "wrong turn").unwrap());
        assert!(!db.claim_turn(&terminal.id, next.id).unwrap());
        assert!(db.terminal_answer(&terminal.id, first.id, &question.id, "yes").unwrap());
        assert!(!db.terminal_answer(&terminal.id, first.id, &question.id, "again").unwrap());
        let expired = db.terminal_question(&terminal.id, first.id, "s", &req, 0).unwrap().unwrap();
        assert!(!db.terminal_answer(&terminal.id, first.id, &expired.id, "late").unwrap());
        let stale = db.terminal_question(&terminal.id, first.id, "s", &req, 60).unwrap().unwrap();
        db.with(|c| { c.execute("UPDATE conversation_turns SET interrupted=1 WHERE id=?1", [first.id])?; Ok(()) }).unwrap();
        assert!(!db.terminal_answer(&terminal.id, first.id, &stale.id, "interrupted").unwrap());
    }

    #[test]
    fn desktop_answers_cannot_resume_an_interrupted_turn() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        create_session(&db, "s");
        let desktop = db.open_conversation("/workspace", "s", "desktop").unwrap();
        let message = db.insert_message("s", jgt_core::Direction::ToAgent, MessageKind::Text, "start", &serde_json::Value::Null, jgt_core::Delivery::Queued).unwrap();
        let turn = db.turn_for_legacy_message(&desktop.id, message.id).unwrap().unwrap();
        assert!(db.claim_turn(&desktop.id, turn.id).unwrap());
        let req = QuestionRequest { kind: MessageKind::Permission, prompt: "allow?".into(), options: vec![], meta: serde_json::Value::Null, timeout_secs: Some(60) };
        let question = db.desktop_question(&desktop.id, turn.id, "s", &req, 60).unwrap().unwrap();
        db.with(|c| { c.execute("UPDATE conversation_turns SET interrupted=1 WHERE id=?1", [turn.id])?; Ok(()) }).unwrap();
        assert!(!db.desktop_answer(&desktop.id, turn.id, &question.id, "yes").unwrap());
    }

    #[test]
    fn conversation_turns_and_approvals_remain_scoped_after_restart() {
        let dir = std::env::temp_dir().join(format!("jgt-conversation-restart-{}", ulid::Ulid::generate()));
        let path = dir.join("hub.db");
        let db = Db::open(&path).unwrap();
        create_session(&db, "s");
        let desktop = db.open_conversation("/workspace", "s", "desktop").unwrap();
        let terminal = db.open_conversation("/workspace", "s", "terminal").unwrap();
        assert_eq!(terminal.id, db.open_conversation("/workspace", "s", "terminal").unwrap().id);
        db.set_conversation_memory(&terminal.id, Some("terminal-thread")).unwrap();
        let first = db.terminal_send(&terminal.id, "s", "first").unwrap();
        let second = db.terminal_send(&terminal.id, "s", "second").unwrap();
        assert!(!db.claim_turn(&desktop.id, first.id).unwrap());
        assert!(!db.claim_turn(&terminal.id, second.id).unwrap());
        assert!(db.claim_turn(&terminal.id, first.id).unwrap());
        assert!(!db.ack_turn(&terminal.id, second.id).unwrap());
        assert!(db.ack_turn(&terminal.id, first.id).unwrap());
        let req = QuestionRequest { kind: MessageKind::Permission, prompt: "allow?".into(), options: vec!["yes".into()], meta: serde_json::Value::Null, timeout_secs: Some(3600) };
        let question = db.terminal_question(&terminal.id, first.id, "s", &req, 3600).unwrap().unwrap();
        assert_eq!(db.terminal_question_status(&terminal.id, first.id, &question.id).unwrap().unwrap().status, jgt_core::QuestionStatus::Pending);
        assert!(db.terminal_question_status(&terminal.id, second.id, &question.id).unwrap().is_none());
        assert!(!db.terminal_answer(&terminal.id, second.id, &question.id, "yes").unwrap());
        drop(db);
        let db = Db::open(&path).unwrap();
        assert_eq!(db.conversation(&terminal.id).unwrap().unwrap().harness_thread.as_deref(), Some("terminal-thread"));
        assert_eq!(db.conversation_turn(&terminal.id, first.id).unwrap().unwrap().status, "running");
        assert!(db.conversation_turn(&terminal.id, first.id).unwrap().unwrap().acknowledged);
        let history = db.terminal_messages(&terminal.id, None, 1000).unwrap();
        assert_eq!(history.len(), 3);
        assert_eq!(history[2].message.question.as_ref().unwrap().id, question.id);
        assert!(db.terminal_answer(&terminal.id, first.id, &question.id, "yes").unwrap());
        assert_eq!(db.terminal_question_status(&terminal.id, first.id, &question.id).unwrap().unwrap().status, jgt_core::QuestionStatus::Answered);
        assert!(db.terminal_reply(&terminal.id, first.id, "s", "done").unwrap());
        assert!(db.claim_turn(&terminal.id, second.id).unwrap());
        db.terminal_read(&terminal.id, first.id).unwrap();
        let history = db.terminal_messages(&terminal.id, None, 1000).unwrap();
        assert!(history.iter().filter(|m| m.turn_id == Some(first.id) && m.message.direction == jgt_core::Direction::FromAgent).all(|m| m.message.read_at.is_some()));
        assert!(db.desktop_messages("s", &desktop.id, None, 1000).unwrap().is_empty());
        create_session(&db, "replacement");
        db.with(|c| { c.execute("DELETE FROM sessions WHERE id='s'", [])?; Ok(()) }).unwrap();
        assert_eq!(db.open_conversation("/workspace", "replacement", "terminal").unwrap().id, terminal.id);
        assert_eq!(db.terminal_messages(&terminal.id, None, 1000).unwrap().len(), 4);
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

