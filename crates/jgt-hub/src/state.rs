//! Hub state and the operations shared by the HTTP routes and the background monitor.

use crate::{
    db::{Db, LEGACY_COORDINATOR_HANDOFF, Registration},
    notifier,
};
use anyhow::Result;
use jgt_core::{
    Delivery, Direction, Event, Message, MessageKind, Question, QuestionStatus, RETIRED, Session,
    SessionStatus, api::*, config::Config, now_ms, procs,
    repository_identity::RepositoryIdentityStore,
};
use std::io;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{broadcast, watch};

pub(crate) mod board;
pub(crate) mod merge_verification;
mod plans;

use merge_verification::{CliMergeVerifier, HostRepositoryResolver, MergeVerifier};

#[derive(Debug, Default, Clone)]
pub struct Presence {
    pub focused: bool,
    pub session_id: Option<String>,
}

struct TerminalAttachment {
    start: i64,
    session: String,
    conversation: String,
    workspace: String,
    mode: Option<jgt_core::config::TeamType>,
}

pub struct Hub {
    pub db: Db,
    pub config: RwLock<Config>,
    /// Where the host-side team registry and sandbox tokens live. Production is jg-team-dev's
    /// data dir; tests point it at a temp folder so they never touch the user's state.
    data_dir: std::path::PathBuf,
    config_path: PathBuf,
    config_seen: AtomicBool,
    first_run_settings: bool,
    /// The `jg-team-dev` CLI that starts workers asked for from a sandbox. `None` finds it next to
    /// the hub (else on PATH); tests pass a fake so no real worker starts.
    worker_cli: Option<std::path::PathBuf>,
    /// Host-side verification of a matching PR/MR using trusted repository identity and host CLI auth.
    merge_verifier: RwLock<Arc<dyn MergeVerifier>>,
    events: broadcast::Sender<Event>,
    /// Bumped on every change a long-poll may be waiting for.
    changes: watch::Sender<u64>,
    pub presence: Mutex<Presence>,
    pub ui_clients: AtomicUsize,
    /// Sessions being restarted from the app, and when that started.
    reconnecting: Mutex<HashMap<String, Instant>>,
    terminal_attachments: Mutex<HashMap<i64, TerminalAttachment>>,
    /// Queue reminder loop guard: last reminded queue key-set and when it was sent per session.
    queue_reminders: Mutex<HashMap<String, (String, Instant)>>,
    /// Stalled card ping guard: (task_id:updated_at) -> last ping timestamp (ms).
    stalled_reminders: Mutex<HashMap<String, i64>>,
    /// Messages a `chat_wait` handed out that the agent has not confirmed yet, per session: the
    /// harness may have moved the call to the background or dropped it, so the next `take` hands
    /// them out again until an ack (the PostToolUse hook of that `chat_wait`) clears them.
    unacked: Mutex<HashMap<String, Vec<i64>>>,
}

fn settings_marker_path(data_dir: &Path) -> PathBuf {
    data_dir.join("config.toml.initialized")
}

fn settings_marker_exists(data_dir: &Path) -> io::Result<bool> {
    match std::fs::symlink_metadata(settings_marker_path(data_dir)) {
        Ok(metadata) if metadata.file_type().is_file() => Ok(true),
        Ok(_) => Err(io::Error::new(io::ErrorKind::InvalidData, "settings initialization marker is not a regular file")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn settings_first_run_is_trusted(config_path: &Path, data_dir: &Path) -> bool {
    let missing = |path: &Path| matches!(std::fs::symlink_metadata(path), Err(error) if error.kind() == io::ErrorKind::NotFound);
    if !missing(config_path) || !matches!(settings_marker_exists(data_dir), Ok(false)) {
        return false;
    }
    missing(&data_dir.join("jg-team-dev.db"))
}

fn mark_settings_initialized(data_dir: &Path) -> io::Result<()> {
    let marker = settings_marker_path(data_dir);
    let parent = marker.parent().unwrap_or_else(|| Path::new("."));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(&marker) {
        Ok(file) => {
            file.sync_all()?;
            std::fs::File::open(parent)?.sync_all()
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let metadata = std::fs::symlink_metadata(&marker)?;
            if metadata.file_type().is_file() {
                Ok(())
            } else {
                Err(io::Error::new(io::ErrorKind::InvalidData, "settings initialization marker is not a regular file"))
            }
        }
        Err(error) => Err(error),
    }
}

fn host_settings_policy_error() -> HubError {
    HubError::Internal(anyhow::anyhow!(
        "host settings are missing, unreadable, or invalid; restore a valid host config.toml or save host settings before retrying"
    ))
}

pub type SharedHub = Arc<Hub>;

/// The folder to keep for a session: a tagged (sandboxed) session keeps its reported folder only
/// when it really resolves inside its origin project; otherwise the project replaces it. The
/// reported `cwd` never decides where a tagged session reconnects.
fn sandbox_cwd(reported: Option<&str>, project: Option<&std::path::Path>) -> Option<String> {
    let Some(project) = project else {
        return reported.map(str::to_owned);
    };
    let inside = reported
        .map(std::path::Path::new)
        .and_then(|folder| folder.canonicalize().ok())
        .is_some_and(|folder| folder.starts_with(project));
    match (reported, inside) {
        (Some(cwd), true) => Some(cwd.to_string()),
        _ => Some(project.to_string_lossy().into_owned()),
    }
}

/// A validated sandbox reset and the replacement Coordinator plan to start on the host.
#[derive(Debug)]
pub struct ResetPlan {
    pub old: Session,
    pub project: PathBuf,
    pub plan: jgt_core::launch::LaunchPlan,
}

/// A validated worker start asked from inside a sandbox: the host command that starts the same
/// `worker-run` as a host `jg-team-dev worker`, in the project the launch token names.
#[derive(Debug)]
pub struct WorkerStartPlan {
    pub project: PathBuf,
    pub plan: jgt_core::launch::LaunchPlan,
    /// The run id, for the "Started …" line.
    pub run: String,
    /// The brief, read by the hub itself, and the host-private copy `worker-run` reads it from.
    pub brief: String,
    pub brief_copy: PathBuf,
}

/// The largest brief the hub reads from a sandboxed project.
const MAX_BRIEF_BYTES: u64 = 1024 * 1024;

/// Reads a sandbox's brief (already resolved inside `project`) without following any symlink, so
/// a brief swapped for a link to a host file after the check is refused, never read.
pub(crate) fn read_sandbox_brief(project: &Path, brief: &Path) -> HubResult<String> {
    let rel = brief
        .strip_prefix(project)
        .map_err(|_| HubError::BadRequest("the brief must be inside the project".into()))?;
    jgt_core::confined::read(project, rel, MAX_BRIEF_BYTES).map_err(|e| {
        HubError::BadRequest(format!(
            "the brief {} cannot be read safely: {e}",
            brief.display()
        ))
    })
}

/// A path from a sandbox request, resolved against the token's project and refused unless it lies
/// inside it. `what` names it in the error ("brief", "folder").
fn project_path(project: &Path, given: &str, what: &str) -> HubResult<PathBuf> {
    let given = Path::new(given);
    let absolute = if given.is_absolute() {
        given.to_path_buf()
    } else {
        project.join(given)
    };
    let canonical = absolute.canonicalize().map_err(|_| {
        HubError::BadRequest(format!("the {what} {} does not exist", absolute.display()))
    })?;
    if !canonical.starts_with(project) {
        return Err(HubError::BadRequest(format!(
            "the {what} must be inside the project"
        )));
    }
    Ok(canonical)
}

/// Our worker id is a UUID: keep it to characters that are safe in the worker log's file name.
fn safe_worker_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// The summary file as a path relative to the project, checked here so a sandbox cannot point the
/// host at an arbitrary file.
fn reset_summary(project: &Path, summary: Option<&str>) -> HubResult<Option<PathBuf>> {
    let Some(summary) = summary else {
        return Ok(None);
    };
    let given = Path::new(summary);
    let absolute = if given.is_absolute() {
        given.to_path_buf()
    } else {
        project.join(given)
    };
    let canonical = absolute.canonicalize().map_err(|_| {
        HubError::BadRequest(format!("summary {} does not exist", absolute.display()))
    })?;
    if !canonical.is_file() {
        return Err(HubError::BadRequest(format!(
            "summary {} is not a file",
            absolute.display()
        )));
    }
    let relative = canonical
        .strip_prefix(project)
        .map_err(|_| HubError::BadRequest("the summary must be inside the project".into()))?;
    Ok(Some(relative.to_path_buf()))
}

/// The `jg-team-dev` CLI installed next to the hub binary (else the one on PATH). A reset started
/// by the hub mounts this executable and its settings in the new sandbox.
fn cli_exe() -> HubResult<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("jg-team-dev")))
        .filter(|path| path.is_file())
        .or_else(|| jgt_core::launch::which("jg-team-dev"))
        .ok_or_else(|| HubError::Internal(anyhow::anyhow!("the jg-team-dev command was not found")))
}

#[derive(Debug)]
pub enum HubError {
    NotFound(&'static str),
    Gone(String),
    Conflict(String),
    BadRequest(String),
    /// The actor may not do this (a worker writing the Board, an agent editing the user's text).
    Forbidden(String),
    Internal(anyhow::Error),
}

impl From<anyhow::Error> for HubError {
    fn from(e: anyhow::Error) -> Self {
        HubError::Internal(e)
    }
}

impl From<rusqlite::Error> for HubError {
    fn from(e: rusqlite::Error) -> Self {
        HubError::Internal(e.into())
    }
}

pub type HubResult<T> = Result<T, HubError>;

impl Hub {
    pub fn new(db: Db, config: Config) -> SharedHub {
        Self::with_paths(db, config, jgt_core::paths::data_dir(), jgt_core::paths::config_path(), None)
    }

    fn with_paths(db: Db, config: Config, data_dir: PathBuf, config_path: PathBuf, worker_cli: Option<PathBuf>) -> SharedHub {
        let resolver = Arc::new(HostRepositoryResolver::new(data_dir.clone()));
        let verifier = Arc::new(CliMergeVerifier::with_host_runner(resolver));
        Self::with_config_path_and_verifier(db, config, data_dir, config_path, worker_cli, verifier)
    }

    /// A hub whose registry and settings live in a test folder.
    #[cfg(test)]
    pub fn with_data_dir(db: Db, config: Config, data_dir: std::path::PathBuf) -> SharedHub {
        Self::with_data_dir_and_cli(db, config, data_dir, None)
    }

    /// [`Hub::with_data_dir`] with the CLI used for sandbox-requested worker starts (tests pass a
    /// fake).
    #[cfg(test)]
    pub fn with_data_dir_and_cli(
        db: Db,
        config: Config,
        data_dir: std::path::PathBuf,
        worker_cli: Option<std::path::PathBuf>,
    ) -> SharedHub {
        let resolver = Arc::new(HostRepositoryResolver::new(data_dir.clone()));
        let verifier = Arc::new(CliMergeVerifier::with_host_runner(resolver));
        Self::with_data_dir_and_cli_and_verifier(db, config, data_dir, worker_cli, verifier)
    }

    fn with_data_dir_and_cli_and_verifier(
        db: Db,
        config: Config,
        data_dir: std::path::PathBuf,
        worker_cli: Option<std::path::PathBuf>,
        merge_verifier: Arc<dyn MergeVerifier>,
    ) -> SharedHub {
        let config_path = data_dir.join("config.toml");
        Self::with_config_path_and_verifier(db, config, data_dir, config_path, worker_cli, merge_verifier)
    }

    fn with_config_path_and_verifier(
        db: Db, config: Config, data_dir: PathBuf, config_path: PathBuf,
        worker_cli: Option<PathBuf>, merge_verifier: Arc<dyn MergeVerifier>,
    ) -> SharedHub {
        let (events, _) = broadcast::channel(1024);
        let (changes, _) = watch::channel(0);
        let settings_seen = !matches!(
            std::fs::symlink_metadata(&config_path),
            Err(error) if error.kind() == io::ErrorKind::NotFound
        );
        if settings_seen {
            let _ = mark_settings_initialized(&data_dir);
        }
        let first_run_settings = settings_first_run_is_trusted(&config_path, &data_dir);
        Arc::new(Hub {
            db,
            config: RwLock::new(config),
            data_dir,
            config_path,
            config_seen: AtomicBool::new(!first_run_settings),
            first_run_settings,
            worker_cli,
            merge_verifier: RwLock::new(merge_verifier),
            events,
            changes,
            presence: Mutex::new(Presence::default()),
            ui_clients: AtomicUsize::new(0),
            reconnecting: Mutex::new(HashMap::new()),
            terminal_attachments: Mutex::new(HashMap::new()),
            queue_reminders: Mutex::new(HashMap::new()),
            stalled_reminders: Mutex::new(HashMap::new()),
            unacked: Mutex::new(HashMap::new()),
        })
    }

    #[cfg(test)]
    pub(crate) fn with_data_dir_and_verifier_for_test(
        db: Db,
        config: Config,
        data_dir: std::path::PathBuf,
        verifier: Arc<dyn MergeVerifier>,
    ) -> SharedHub {
        Self::with_data_dir_and_cli_and_verifier(db, config, data_dir, None, verifier)
    }

    pub fn config(&self) -> Config {
        self.config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn reload_config_checked(&self) -> HubResult<Config> {
        let config = Config::try_load_from(&self.config_path).map_err(|_| host_settings_policy_error())?;
        mark_settings_initialized(&self.data_dir).map_err(|_| host_settings_policy_error())?;
        self.config_seen.store(true, Ordering::Relaxed);
        *self.config.write().unwrap_or_else(|e| e.into_inner()) = config.clone();
        Ok(config)
    }

    /// The git settings and team type both come from host-owned files, never project config.
    pub(crate) fn git_policy(&self, project: &Path) -> HubResult<SandboxGitPolicyResponse> {
        self.git_policy_if_registered(project)?
            .ok_or_else(|| HubError::Internal(anyhow::anyhow!("team is not registered on the host")))
    }

    /// Returns no policy only when a valid registry has no entry for this project.
    pub(crate) fn git_policy_if_registered(&self, project: &Path) -> HubResult<Option<SandboxGitPolicyResponse>> {
        let Some(team_type) = jgt_core::registry::registered_team_type(&self.data_dir, project)
            .map_err(|_| HubError::Internal(anyhow::anyhow!("host team registry is unavailable or invalid")))?
        else {
            return Ok(None);
        };
        let config = match Config::try_load_from(&self.config_path) {
            Ok(config) => {
                if mark_settings_initialized(&self.data_dir).is_err() {
                    self.config_seen.store(true, Ordering::Relaxed);
                    return Err(host_settings_policy_error());
                }
                self.config_seen.store(true, Ordering::Relaxed);
                config
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound
                && !self.config_seen.load(Ordering::Relaxed)
                && self.first_run_settings
                && matches!(settings_marker_exists(&self.data_dir), Ok(false)) => {
                match Config::try_create_default_if_missing(&self.config_path) {
                    Ok(config) if mark_settings_initialized(&self.data_dir).is_ok() => {
                        self.config_seen.store(true, Ordering::Relaxed);
                        config
                    }
                    _ => {
                        self.config_seen.store(true, Ordering::Relaxed);
                        let _ = mark_settings_initialized(&self.data_dir);
                        return Err(host_settings_policy_error());
                    }
                }
            }
            Err(_) => {
                self.config_seen.store(true, Ordering::Relaxed);
                let _ = mark_settings_initialized(&self.data_dir);
                return Err(host_settings_policy_error());
            }
        };
        Ok(Some(SandboxGitPolicyResponse { team_type, git: config.git.for_team(team_type), author: if team_type == jgt_core::config::TeamType::Independent { config.independent_git_author } else { Default::default() } }))
    }

    /// The host-side data folder: team registry and sandbox tokens.
    pub(crate) fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    pub fn ui_connected(&self) -> bool {
        self.ui_clients.load(Ordering::Relaxed) > 0
    }

    fn emit(&self, event: Event) {
        let _ = self.events.send(event);
    }

    pub(crate) fn bump(&self) {
        self.changes.send_modify(|v| *v = v.wrapping_add(1));
    }

    pub fn emit_session(&self, id: &str) {
        if let Ok(Some(session)) = self.db.session(id) {
            self.emit(Event::Session { session });
        }
    }

    pub(crate) fn emit_message(&self, message: &Message) {
        self.emit(Event::Message {
            message: message.clone(),
        });
    }

    pub(crate) fn attach_terminal(
        &self,
        pid: i64,
        session: String,
        conversation: &Conversation,
        mode: Option<jgt_core::config::TeamType>,
    ) -> HubResult<()> {
        let start = procs::start_time(pid)
            .ok_or_else(|| HubError::Forbidden("terminal operator process is unavailable".into()))?;
        let mut attachments = self.terminal_attachments.lock().unwrap_or_else(|error| error.into_inner());
        attachments.retain(|&pid, grant| procs::is_alive(pid, Some(grant.start)));
        attachments.insert(pid, TerminalAttachment {
            start, session, conversation: conversation.id.clone(), workspace: conversation.workspace.clone(), mode,
        });
        Ok(())
    }

    pub(crate) fn has_attached_terminal(&self, session: &str) -> bool {
        let mut attachments = self.terminal_attachments.lock().unwrap_or_else(|error| error.into_inner());
        attachments.retain(|&pid, grant| procs::is_alive(pid, Some(grant.start)));
        attachments.values().any(|grant| grant.session == session)
    }

    pub(crate) fn has_terminal_attachment(&self, pid: i64, session: &str, conversation: &str) -> bool {
        let attachments = self.terminal_attachments.lock().unwrap_or_else(|error| error.into_inner());
        attachments.get(&pid).is_some_and(|grant| {
            grant.session == session && grant.conversation == conversation
                && procs::is_alive(pid, Some(grant.start))
                && jgt_core::registry::registered_team_type(self.data_dir(), Path::new(&grant.workspace))
                    .is_ok_and(|mode| mode == grant.mode)
        })
    }

    pub(crate) fn emit_turn(&self, conversation: &jgt_core::api::Conversation, turn: &jgt_core::api::ConversationTurn) {
        self.emit(Event::Turn {
            workspace: conversation.workspace.clone(),
            conversation_id: conversation.id.clone(),
            turn_id: turn.id,
            status: turn.status.clone(),
        });
    }

    fn emit_desktop_turn(&self, session: &str, message: i64) {
        let id = format!("desktop:{session}");
        if let (Ok(Some(conversation)), Ok(Some(turn))) = (self.db.conversation(&id), self.db.turn_for_legacy_message(&id, message)) {
            self.emit_turn(&conversation, &turn);
        }
    }

    fn emit_desktop_question_turn(&self, question: &Question) {
        let id = format!("desktop:{}", question.session_id);
        if let (Ok(Some(conversation)), Ok(Some(mut turn))) = (self.db.conversation(&id), self.db.turn_for_agent_message(&id, question.message_id)) {
            if self.db.turn_waiting(&id, turn.id).unwrap_or(false) {
                turn.status = "waiting_for_approval".into();
            }
            self.emit_turn(&conversation, &turn);
        }
    }

    pub(crate) fn emit_question(&self, question: &Question) {
        if self.db.message(question.message_id).ok().flatten().is_some_and(|message| message.meta["worker_question"] == true) { return; }
        self.emit(Event::Question {
            question: question.clone(),
        });
        if let Ok(Some(message)) = self.db.message(question.message_id) {
            self.emit_message(&message);
        }
    }

    pub fn session(&self, id: &str) -> HubResult<Session> {
        self.db.session(id)?.ok_or(HubError::NotFound("session"))
    }

    fn system_event(&self, session_id: &str, text: &str) {
        if let Ok(m) = self.db.insert_message(
            session_id,
            Direction::System,
            MessageKind::Event,
            text,
            &serde_json::Value::Null,
            Delivery::Delivered,
        ) {
            self.emit_message(&m);
        }
    }

    /// Waits until `check` yields something or the timeout passes.
    async fn wait_for<T>(
        &self,
        timeout: Duration,
        mut check: impl FnMut() -> HubResult<Option<T>>,
    ) -> HubResult<Option<T>> {
        let deadline = Instant::now() + timeout;
        let mut rx = self.changes.subscribe();
        loop {
            rx.borrow_and_update();
            if let Some(found) = check()? {
                return Ok(Some(found));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            // Wake on changes, and at least every few seconds to notice expiries.
            let _ = tokio::time::timeout(left.min(Duration::from_secs(5)), rx.changed()).await;
        }
    }

    // ── lifecycle ───────────────────────────────────────────────────────────

    /// Registers a session that reached the hub over the sandbox socket. The launch token is
    /// mandatory there and must belong to the socket's project, so no register from inside a
    /// sandbox can fall back to an untagged default-team session.
    pub fn register_sandbox(&self, req: &RegisterRequest, origin: &Path) -> HubResult<Session> {
        let token = req.token.as_deref().ok_or_else(|| {
            HubError::Forbidden("a sandbox token is required on the sandbox socket".into())
        })?;
        let project = jgt_core::sandbox_token::project(&self.data_dir, token)
            .ok_or_else(|| HubError::Forbidden("invalid sandbox token".into()))?;
        if project != origin {
            return Err(HubError::Forbidden(
                "the sandbox token does not belong to this socket's project".into(),
            ));
        }
        let mut req = req.clone();
        req.transcript_path = None;
        self.register(&req)
    }

    pub fn register(&self, req: &RegisterRequest) -> HubResult<Session> {
        if req.external_id.trim().is_empty() {
            return Err(HubError::BadRequest("external_id is required".into()));
        }
        // A launch token binds the session to the project the sandbox was started in. A bad token
        // is an error, never an untagged registration; only a request without one stays untagged
        // (a default team, which needs no token).
        let launch = req
            .token
            .as_deref()
            .map(|token| {
                jgt_core::sandbox_token::launch(&self.data_dir, token)
                    .ok_or_else(|| HubError::Forbidden("invalid sandbox launch".into()))
            })
            .transpose()?;
        if launch.as_ref().is_none_or(|launch| launch.host)
            && req.role.as_deref().is_some_and(|role| !role.is_empty())
            && jgt_core::registry::independent_only(&self.data_dir)
                .map_err(|_| HubError::Forbidden("host team policy is unavailable".into()))?
        {
            return Err(HubError::Forbidden("team agents require an authorized sandbox launch".into()));
        }
        let sandbox_project = launch
            .as_ref()
            .filter(|l| !l.host)
            .map(|l| l.project.as_path());
        // Host-side registration for hookless harnesses and registration from inside bwrap
        // both participate in the repository identity preflight.
        let _registration_lock = sandbox_project
            .map(|_| {
                RepositoryIdentityStore::new(&self.data_dir)
                    .registration_lock()
                    .map_err(|e| {
                        HubError::Internal(anyhow::anyhow!("locking sandbox registration: {e}"))
                    })
            })
            .transpose()?;
        if launch.is_none() && req.role.as_deref() == Some("reviewer") {
            let independent = |cwd: &str| {
                jgt_core::sandbox::is_independent_in(
                    &self.data_dir,
                    Path::new(jgt_core::team::project_folder(cwd)),
                )
            };
            let parent = req
                .parent
                .as_deref()
                .map(|id| self.db.session(id))
                .transpose()?
                .flatten();
            if req.cwd.as_deref().is_some_and(independent)
                || parent.is_some_and(|s| {
                    s.sandbox_project.is_some() || s.cwd.as_deref().is_some_and(independent)
                })
            {
                return Err(HubError::Forbidden(
                    "independent reviewer requires an authorized launch".into(),
                ));
            }
        }
        let sandbox_project_text = sandbox_project.and_then(Path::to_str);
        let cwd = match launch
            .as_ref()
            .filter(|l| l.role.as_deref() == Some(jgt_core::COORDINATOR))
        {
            Some(l) => Some(l.project.to_string_lossy().into_owned()),
            None => sandbox_cwd(req.cwd.as_deref(), sandbox_project),
        };
        let pid_start = req.pid.and_then(procs::start_time);
        let (session, previous) = self.db.upsert_session(
            &Registration {
                harness: req.harness,
                external_id: &req.external_id,
                cwd: cwd.as_deref(),
                title: req.title.as_deref(),
                pid: req.pid,
                pid_start,
                transcript_path: req.transcript_path.as_deref(),
                status: SessionStatus::Idle,
                role: req.role.as_deref(),
                parent_id: req.parent.as_deref(),
                sandbox_project: sandbox_project_text,
            },
            launch.as_ref(),
        )?;
        // The Coordinator runs in the background and only hears the user through the app.
        if session.is_coordinator() && !session.listen {
            self.db
                .patch_session(&session.id, None, false, None, Some(true), None, None, None)?;
        }
        self.reconnecting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&session.id);
        match previous {
            None => self.system_event(
                &session.id,
                &format!("{} session connected", req.harness.label()),
            ),
            Some(prev) if !prev.is_connected() => self.system_event(&session.id, "Reconnected"),
            _ => {}
        }
        self.bump();
        self.emit_session(&session.id);
        self.session(&session.id)
    }

    /// Sets the role of `id` to `coordinator`, provided no other live Coordinator is running for the same folder (PRD R3).
    pub fn claim_coordinator(&self, id: &str) -> HubResult<Session> {
        let session = self.db.session(id)?.ok_or(HubError::NotFound("session"))?;
        if session.status == SessionStatus::Ended {
            return Err(HubError::Forbidden("session has ended".into()));
        }
        if session.is_worker() {
            return Err(HubError::Forbidden(session.not_coordinator_error()));
        }
        let cwd = session
            .cwd
            .as_deref()
            .ok_or_else(|| HubError::BadRequest("session has no folder".into()))?;
        let folder = jgt_core::team::project_folder(cwd);

        if session.sandbox_project.is_none() {
            let mode = self.config().team.register_in(&self.data_dir, Path::new(folder))
                .map_err(|e| HubError::Internal(anyhow::anyhow!("could not register host team: {e}")))?;
            if mode != jgt_core::config::TeamType::Default {
                return Err(HubError::Forbidden("an independent coordinator must start inside its sandbox".into()));
            }
        }

        // Refuse if another live (connected) Coordinator already exists on the same folder.
        if let Some(live) = self.db.live_coordinator(folder)?
            && live.id != session.id
        {
            return Err(HubError::Forbidden(format!(
                "another Coordinator is already running for {folder} ({})",
                live.display_name()
            )));
        }

        self.db.set_role(id, jgt_core::model::COORDINATOR)?;
        if !session.listen {
            self.db
                .patch_session(id, None, false, None, Some(true), None, None, None)?;
        }
        self.bump();
        self.emit_session(id);
        self.session(id)
    }

    pub fn set_state(&self, id: &str, req: &StateRequest) -> HubResult<Session> {
        let session = self.session(id)?;
        if !req.status.is_connected() {
            return Err(HubError::BadRequest(
                "use /end to disconnect a session".into(),
            ));
        }
        if session.status == SessionStatus::Ended {
            return Err(HubError::Gone("session has ended".into()));
        }
        if session.ended_reason.as_deref() == Some(LEGACY_COORDINATOR_HANDOFF) {
            return Err(HubError::Conflict("workspace is reconnecting through the host scheduler".into()));
        }
        if !session.status.is_connected() {
            self.system_event(id, "Reconnected");
        }
        self.db.set_status(id, req.status, None)?;
        if let Some(reply) = req
            .last_reply
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty())
        {
            self.mirror_reply(&session, reply)?;
        }
        if session.is_coordinator() && req.status == SessionStatus::Idle {
            self.db.complete_desktop_turns(id)?;
            self.remind_queue_if_idle(&session)?;
        }
        self.bump();
        self.emit_session(id);
        self.session(id)
    }

    /// Shows the agent's final answer in the chat when the turn was started from the app
    /// (or mirroring is on), unless the same answer was already sent to the chat.
    fn mirror_reply(&self, session: &Session, reply: &str) -> HubResult<()> {
        if !(session.awaiting_reply || session.mirror) {
            return Ok(());
        }
        self.db.set_awaiting_reply(&session.id, false)?;
        if session.awaiting_reply && self.db.agent_sent_reply_since_last_delivery(&session.id, reply)? {
            return Ok(());
        }
        self.agent_message(
            &session.id,
            &AgentMessageRequest {
                kind: MessageKind::Reply,
                body: reply.to_string(),
                meta: serde_json::Value::Null,
            },
        )?;
        Ok(())
    }

    pub fn end(&self, id: &str, req: &EndRequest) -> HubResult<Session> {
        let session = self.session(id)?;
        if req.gone {
            self.mark_ended(&session, &req.reason)?;
        } else {
            self.mark_disconnected(&session, &req.reason)?;
        }
        self.session(id)
    }

    pub fn mark_disconnected(&self, session: &Session, reason: &str) -> HubResult<()> {
        if !session.status.is_connected() {
            return Ok(());
        }
        if session.is_coordinator() && reason == "process exited" {
            if !self.db.disconnect_exited_coordinator(session)? {
                return Ok(());
            }
            let id = format!("desktop:{}", session.id);
            if let Some(conversation) = self.db.conversation(&id)? {
                for turn in self.db.conversation_turns(&id)? {
                    if turn.status == "interrupted" {
                        self.emit_turn(&conversation, &turn);
                    }
                }
            }
            if let Some(conversation) = self.db.terminal_conversation_for_session(&session.id)? {
                for turn in self.db.conversation_turns(&conversation.id)? {
                    if turn.status == "interrupted" {
                        self.emit_turn(&conversation, &turn);
                    }
                }
            }
        } else {
            self.db.set_status(&session.id, SessionStatus::Disconnected, Some(reason))?;
        }
        for q in self.db.expire_questions(Some(&session.id))? {
            self.emit_question(&q);
        }
        self.system_event(&session.id, &format!("Disconnected ({reason})"));
        self.bump();
        self.emit_session(&session.id);
        Ok(())
    }

    pub fn mark_ended(&self, session: &Session, reason: &str) -> HubResult<()> {
        if session.status == SessionStatus::Ended {
            return Ok(());
        }
        self.db
            .set_status(&session.id, SessionStatus::Ended, Some(reason))?;
        self.queue_reminders
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&session.id);
        if session.is_coordinator() && reason.starts_with(RETIRED) {
            self.db.reset_turns(&session.id)?;
        } else {
            for m in self.db.fail_queued(&session.id)? {
                self.emit_message(&m);
            }
        }
        for q in self.db.expire_questions(Some(&session.id))? {
            self.emit_question(&q);
        }
        self.system_event(
            &session.id,
            &format!("Session ended ({reason}). The conversation is read-only."),
        );
        self.bump();
        self.emit_session(&session.id);
        Ok(())
    }

    pub fn patch(
        &self,
        id: &str,
        req: &PatchSessionRequest,
        from_user: bool,
    ) -> HubResult<Session> {
        self.session(id)?;
        self.db.patch_session(
            id,
            req.title.as_deref(),
            from_user,
            req.status_text.as_deref(),
            req.listen,
            req.mirror,
            req.archived,
            req.run_secs.map(|secs| (req.cost_usd, secs)),
        )?;
        if req.model.is_some()
            || req.effort.is_some()
            || req.tokens_in.is_some()
            || req.tokens_out.is_some()
        {
            self.db.set_run_info(
                id,
                req.model.as_deref(),
                req.effort.as_deref(),
                (req.tokens_in, req.tokens_out),
            )?;
        }
        self.bump();
        self.emit_session(id);
        self.session(id)
    }

    pub fn delete(&self, id: &str) -> HubResult<()> {
        if !self.db.delete_session(id)? {
            return Err(HubError::NotFound("session"));
        }
        self.bump();
        self.emit(Event::SessionRemoved { id: id.to_string() });
        Ok(())
    }

    pub fn delete_workspace(&self, folder: &str) -> HubResult<()> {
        let ws_norm = jgt_core::team::project_folder(folder);
        if ws_norm.is_empty() {
            return Ok(());
        }

        let all = self.db.sessions(true)?;
        let matching: Vec<_> = all
            .iter()
            .filter(|s| jgt_core::team::session_workspace(s, &all).as_deref() == Some(ws_norm))
            .cloned()
            .collect();

        for session in &matching {
            if session.status.is_connected() {
                if let Some(pid) = session.pid
                    && procs::is_alive(pid, session.pid_start)
                {
                    procs::kill(pid);
                }
                let _ = self.mark_ended(session, "team deleted");
            }
            self.db.delete_session(&session.id)?;
            self.emit(Event::SessionRemoved {
                id: session.id.clone(),
            });
        }

        let tasks = self.db.board(|b| {
            let tasks = b.tasks(ws_norm, true)?;
            for task in &tasks {
                b.delete_task(&task.id)?;
            }
            Ok::<_, HubError>(tasks)
        })?;

        for task in tasks {
            self.emit(Event::TaskRemoved {
                id: task.id,
                workspace: task.workspace,
            });
        }

        self.bump();
        Ok(())
    }

    // ── messages ────────────────────────────────────────────────────────────

    pub fn agent_message(&self, id: &str, req: &AgentMessageRequest) -> HubResult<Message> {
        let session = self.session(id)?;
        if req.body.trim().is_empty() {
            return Err(HubError::BadRequest("message body is empty".into()));
        }
        let message = self.db.insert_message(
            id,
            Direction::FromAgent,
            req.kind,
            &req.body,
            &req.meta,
            Delivery::Delivered,
        )?;
        self.db.touch(id)?;
        self.emit_message(&message);
        if session.is_coordinator() {
            let conversation_id = format!("desktop:{id}");
            if let (Some(conversation), Some(turn)) = (self.db.conversation(&conversation_id)?, self.db.turn_for_agent_message(&conversation_id, message.id)?) {
                self.emit_turn(&conversation, &turn);
            }
        }
        self.emit_session(id);
        notifier::message(self, &session, &message);
        Ok(message)
    }

    pub fn send_from_user(&self, id: &str, text: &str) -> HubResult<Message> {
        let session = self.session(id)?;
        if !session.status.accepts_messages() {
            return Err(HubError::Gone(
                "this session has ended; its context is gone".into(),
            ));
        }
        if text.trim().is_empty() {
            return Err(HubError::BadRequest("message is empty".into()));
        }
        let message = self.db.insert_message(
            id,
            Direction::ToAgent,
            MessageKind::Text,
            text,
            &serde_json::Value::Null,
            Delivery::Queued,
        )?;
        self.db.mark_read(id)?;
        self.bump();
        self.emit_message(&message);
        if session.is_coordinator() {
            self.emit_desktop_turn(id, message.id);
        }
        self.emit_session(id);
        Ok(message)
    }

    pub(crate) fn worker_can_relay(&self, worker: &Session, target: &str) -> HubResult<bool> {
        let Some(parent_id) = worker.parent_id.as_deref() else { return Ok(false); };
        if parent_id == target { return Ok(true); }
        let parent = self.session(parent_id)?;
        let replacement = self.session(target)?;
        let Some(workspace) = parent.sandbox_project.as_deref().or(parent.cwd.as_deref()) else { return Ok(false); };
        Ok(parent.is_retired() && replacement.is_coordinator()
            && replacement.sandbox_project.as_deref().or(replacement.cwd.as_deref()) == Some(workspace)
            && self.db.current_coordinator(workspace)?.is_some_and(|s| s.id == target))
    }

    /// Queues a message from one agent to another (a worker's result for its Coordinator).
    /// It reaches the agent like the user's own messages, but does not mark the chat read.
    pub fn relay(&self, id: &str, req: &RelayRequest) -> HubResult<Message> {
        let session = self.session(id)?;
        if !session.status.accepts_messages() {
            return Err(HubError::Gone(
                "this session has ended; its context is gone".into(),
            ));
        }
        if req.text.trim().is_empty() {
            return Err(HubError::BadRequest("message is empty".into()));
        }
        let meta = serde_json::json!({ "relay_from": req.from_session });
        if let Some(sender) = req.from_session.as_deref()
            && self.db.session(sender)?.is_none()
        {
            let routed = self.db.board::<_, rusqlite::Error>(|b| {
                crate::db::insert_worker_conversation_message(b.c, sender, id, &req.text, &meta)
            })?;
            if let Some((message, conversation, turn)) = routed {
                self.emit_turn(&conversation, &turn);
                self.bump();
                return Ok(message);
            }
        }
        if let Some(worker) = req.from_session.as_deref().and_then(|id| self.db.session(id).ok().flatten())
            && self.worker_can_relay(&worker, id)?
            && let Some((message, conversation, turn)) = self.db.board::<_, rusqlite::Error>(|b| {
                crate::db::insert_worker_conversation_message(b.c, &worker.external_id, id, &req.text, &meta)
            })?
        {
            self.emit_turn(&conversation, &turn);
            self.bump();
            return Ok(message);
        }
        let message = self.db.insert_message(
            id,
            Direction::ToAgent,
            MessageKind::Text,
            &req.text,
            &meta,
            Delivery::Queued,
        )?;
        self.bump();
        self.emit_message(&message);
        self.emit_session(id);
        Ok(message)
    }

    /// Hands queued messages to the agent, after any a `chat_wait` handed out unconfirmed.
    pub fn take(&self, id: &str) -> HubResult<Vec<Message>> {
        self.take_with_ack(id, false)
    }

    fn take_with_ack(&self, id: &str, unacked_delivery: bool) -> HubResult<Vec<Message>> {
        let session = self.session(id)?;
        if (session.is_coordinator() && !session.status.is_connected()) || session.status == SessionStatus::Ended {
            return Ok(vec![]);
        }
        let unacked = self
            .unacked
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id)
            .unwrap_or_default();
        let mut unacked = unacked;
        if session.is_coordinator() {
            for message in self.db.take_desktop_unacked(id, unacked_delivery)? {
                if !unacked.contains(&message) { unacked.push(message); }
            }
        }
        let mut messages = unacked
            .into_iter()
            .filter_map(|m| self.db.message(m).transpose())
            .collect::<Result<Vec<_>>>()?;
        let queued = if unacked_delivery && session.is_coordinator() {
            self.db.take_queued_with_ack(id, true)?
        } else {
            self.db.take_queued(id)?
        };
        if !queued.is_empty() {
            self.db.set_awaiting_reply(id, true)?;
            for m in &queued {
                self.emit_message(m);
                if session.is_coordinator() {
                    self.emit_desktop_turn(id, m.id);
                }
            }
            self.emit_session(id);
        }
        messages.extend(queued);
        Ok(messages)
    }

    /// The agent received what its last `chat_wait` returned: stop handing those messages out.
    pub fn ack(&self, id: &str) -> HubResult<()> {
        let session = self.session(id)?;
        if session.is_coordinator() { self.db.ack_desktop_unacked(id)?; }
        self.unacked
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
        Ok(())
    }

    /// Parks the agent until the user writes (listen mode), then hands the messages over.
    pub async fn wait_messages(
        self: &Arc<Self>,
        id: &str,
        timeout: Duration,
    ) -> HubResult<Vec<Message>> {
        self.wait_messages_with(id, timeout, false, None).await
    }

    /// Like `wait_messages`, but the messages stay unconfirmed until `ack`: a later `take` (hook or
    /// `chat_inbox`) hands them out again, so none is lost when the caller can no longer show it.
    pub async fn wait_messages_unacked(
        self: &Arc<Self>,
        id: &str,
        timeout: Duration,
    ) -> HubResult<Vec<Message>> {
        self.wait_messages_with(id, timeout, true, None).await
    }

    pub(crate) async fn wait_messages_with(
        self: &Arc<Self>,
        id: &str,
        timeout: Duration,
        unacked: bool,
        launch: Option<&jgt_core::sandbox_token::Launch>,
    ) -> HubResult<Vec<Message>> {
        if let Some(launch) = launch
            && launch.executor_parent.is_some()
        {
            let (conversation, turn, owner) = self.db.board::<_, rusqlite::Error>(|b| b.conversation_executor(&launch.id))?.ok_or_else(|| HubError::Forbidden("executor turn is no longer active".into()))?;
            if owner != id { return Err(HubError::Forbidden("executor belongs to another coordinator".into())); }
            if conversation != format!("desktop:{id}") {
                let messages = self.wait_for(timeout, || {
                    if self.db.board::<_, rusqlite::Error>(|b| b.conversation_executor(&launch.id))?.is_none() {
                        return Err(HubError::Forbidden("executor turn is no longer active".into()));
                    }
                    let messages = self.db.take_terminal_worker_messages(&conversation, turn)?;
                    Ok((!messages.is_empty()).then_some(messages))
                }).await?;
                return Ok(messages.unwrap_or_default());
            }
        }
        let session = self.session(id)?;
        if session.status == SessionStatus::Ended {
            return Err(HubError::Gone("session has ended".into()));
        }
        if session.status.is_connected() {
            self.db.set_status(id, SessionStatus::Listening, None)?;
            self.emit_session(id);
        }
        // If the agent stops waiting early (cancelled hook, closed connection), drop back to idle.
        let guard = ListenGuard {
            hub: self.clone(),
            id: id.to_string(),
            armed: true,
        };
        let found = self
            .wait_for(timeout, || {
                if let Some(launch) = launch {
                    let session = self.sandbox_session(launch)?;
                    if session.id != id || !session.status.is_connected() {
                        return Err(HubError::Forbidden("session launch is no longer active".into()));
                    }
                }
                let messages = self.take_with_ack(id, unacked)?;
                if unacked && !messages.is_empty() {
                    let ids: Vec<i64> = messages.iter().map(|m| m.id).collect();
                    if !session.is_coordinator() {
                        self.unacked
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(id.to_string(), ids);
                    }
                }
                Ok((!messages.is_empty()).then_some(messages))
            })
            .await;
        let messages = found?.unwrap_or_default();
        let mut guard = guard;
        guard.armed = false;
        let next = if messages.is_empty() {
            SessionStatus::Idle
        } else {
            SessionStatus::Active
        };
        if self.db.set_status_if(id, SessionStatus::Listening, next)? {
            self.emit_session(id);
        }
        Ok(messages)
    }

    pub fn messages(&self, id: &str, before: Option<i64>, limit: i64) -> HubResult<Vec<Message>> {
        self.session(id)?;
        Ok(self.db.messages(id, before, limit.clamp(1, 1000))?)
    }

    pub fn mark_read(&self, id: &str) -> HubResult<()> {
        if self.db.mark_read(id)? > 0 {
            self.emit_session(id);
        }
        Ok(())
    }

    /// Idle sessions of a harness process that have messages waiting (opencode plugin).
    pub async fn pending_for_pid(
        &self,
        pid: i64,
        timeout: Duration,
    ) -> HubResult<Vec<PendingSession>> {
        let found = self
            .wait_for(timeout, || {
                let sessions = self.db.pending_for_pid(pid)?;
                Ok((!sessions.is_empty()).then_some(sessions))
            })
            .await?;
        Ok(found
            .unwrap_or_default()
            .into_iter()
            .map(|s| PendingSession {
                id: s.id,
                external_id: s.external_id,
            })
            .collect())
    }

    // ── questions ───────────────────────────────────────────────────────────

    /// A worker's question is routed to its own coordinator and logged on its task.
    pub fn ask_coordinator(&self, worker: &Session, req: &WorkerQuestionRequest) -> HubResult<Question> {
        if !worker.is_worker() || !worker.status.is_connected() || req.question.trim().is_empty() || req.question.len() > 8192 {
            return Err(HubError::BadRequest("a live worker and a nonempty question are required".into()));
        }
        let parent_id = worker.parent_id.as_deref().ok_or_else(|| HubError::Forbidden("worker has no coordinator".into()))?;
        let original = self.session(parent_id)?;
        let workspace = original.cwd.as_deref().map(jgt_core::team::project_folder).ok_or_else(|| HubError::Forbidden("coordinator has no workspace".into()))?;
        let parent = self.db.current_coordinator(workspace)?.ok_or_else(|| HubError::Forbidden("coordinator is unavailable".into()))?;
        if !parent.is_coordinator() || !parent.status.accepts_messages()
            || !self.worker_can_relay(worker, &parent.id)?
            || self.config().team.team_type_in(&self.data_dir, Path::new(workspace)) != jgt_core::config::TeamType::Independent
        { return Err(HubError::Forbidden("worker needs its current independent-team coordinator".into())); }
        let task = self.task(&req.task, Some(workspace))?;
        let now = now_ms();
        let timeout = req.timeout_secs.unwrap_or(900).clamp(10, 3600);
        let question_id = ulid::Ulid::generate().to_string();
        let body = format!("[jg-team-dev] Worker {} asks about {} (question {}):\n{}\nAnswer using worker_answer with this question ID.", jgt_core::short_id(&worker.external_id), task.key, question_id, req.question.trim());
        let (coordinator_message, routed, event) = self.db.board(|b| {
            let current = b.task(&task.id)?.ok_or(HubError::NotFound("task"))?;
            if current.archived || current.status == jgt_core::TaskStatus::Done || current.workspace != task.workspace {
                return Err(HubError::Forbidden("task is no longer active".into()));
            }
            let started = b.events(&task.id)?.iter().rev().find(|e|
                matches!(e.kind, jgt_core::TaskEventKind::WorkerStarted | jgt_core::TaskEventKind::WorkerFinished)
                    && e.meta["worker"].as_str() == Some(&worker.external_id)
            ).is_some_and(|e| e.kind == jgt_core::TaskEventKind::WorkerStarted);
            if !started { return Err(HubError::Forbidden("worker is not recorded on this task".into())); }
            let origin = crate::db::conversations::worker_conversation_origin(b.c, &worker.external_id, &parent.id)?;
            let metadata = serde_json::json!({"worker_question": true, "task_id": task.id, "coordinator_id": parent.id, "conversation_id": origin.as_ref().map(|c| &c.id)});
            b.c.execute("INSERT INTO messages (session_id,direction,kind,body,meta,delivery,created_at,delivered_at) VALUES (?1,'from_agent','text',?2,?3,'delivered',?4,?4)", rusqlite::params![worker.id, req.question.trim(), metadata.to_string(), now])?;
            let message_id = b.c.last_insert_rowid();
            b.c.execute("INSERT INTO questions (id,session_id,message_id,kind,prompt,options,answer,status,created_at,answered_at,expires_at) VALUES (?1,?2,?3,'question',?4,'[]',NULL,'pending',?5,NULL,?6)", rusqlite::params![question_id, worker.id, message_id, req.question.trim(), now, now + (timeout as i64)*1000])?;
            let relay_meta = serde_json::json!({"relay_from":worker.id,"worker_question":question_id});
            let routed = crate::db::insert_worker_conversation_message(b.c, &worker.external_id, &parent.id, &body, &relay_meta)?;
            let relay_id = if routed.is_none() {
                b.c.execute("INSERT INTO messages (session_id,direction,kind,body,meta,delivery,created_at) VALUES (?1,'to_agent','text',?2,?3,'queued',?4)", rusqlite::params![parent.id, body, relay_meta.to_string(), now])?;
                Some(b.c.last_insert_rowid())
            } else { None };
            let event = b.insert_event(&task.id, jgt_core::TaskEventKind::Question, &jgt_core::Actor::Worker { session: worker.id.clone() }, "Worker asked a question", &serde_json::json!({"question_id":question_id}))?;
            Ok::<_, HubError>((relay_id, routed, event))
        })?;
        self.bump();
        if let Some(id) = coordinator_message { if let Some(message) = self.db.message(id)? { self.emit_message(&message); } }
        if let Some((_, conversation, turn)) = routed { self.emit_turn(&conversation, &turn); }
        self.emit(Event::TaskEvent { event });
        self.emit_session(&parent.id);
        crate::monitor::wake(parent);
        self.db.question(&question_id)?.ok_or(HubError::NotFound("question"))
    }

    fn worker_question_context(&self, id: &str) -> HubResult<(Question, serde_json::Value)> {
        let question = self.db.question(id)?.ok_or(HubError::NotFound("question"))?;
        let message = self.db.message(question.message_id)?.ok_or(HubError::NotFound("message"))?;
        if message.meta["worker_question"] != true { return Err(HubError::Forbidden("not a worker question".into())); }
        let task_id = message.meta["task_id"].as_str().ok_or_else(|| HubError::Forbidden("question has no task".into()))?;
        let recorded = self.db.board(|b| Ok::<_, HubError>(b.events(task_id)?.iter().any(|event|
            event.kind == jgt_core::TaskEventKind::Question
                && event.meta["question_id"].as_str() == Some(id)
                && event.actor == jgt_core::Actor::Worker { session: question.session_id.clone() }
        )))?;
        if !recorded { return Err(HubError::Forbidden("question has no authenticated task record".into())); }
        Ok((question, message.meta))
    }

    pub fn is_worker_question(&self, id: &str) -> HubResult<bool> {
        let question = self.db.question(id)?.ok_or(HubError::NotFound("question"))?;
        Ok(self.db.message(question.message_id)?.is_some_and(|m| m.meta["worker_question"] == true))
    }

    pub fn worker_question_for(&self, worker: &Session, id: &str) -> HubResult<Question> {
        let (question, _) = self.worker_question_context(id)?;
        if question.session_id != worker.id || !worker.is_worker() { return Err(HubError::Forbidden("question belongs to another worker".into())); }
        Ok(question)
    }

    pub fn answer_worker_question(&self, coordinator: &Session, conversation: Option<&str>, id: &str, answer: &str) -> HubResult<Question> {
        if answer.trim().is_empty() || answer.len() > 8192 { return Err(HubError::BadRequest("a nonempty answer is required".into())); }
        let (question, meta) = self.worker_question_context(id)?;
        let worker = self.session(&question.session_id)?;
        if !coordinator.is_coordinator() || !coordinator.status.is_connected()
            || !self.worker_can_relay(&worker, &coordinator.id)?
            || (meta["coordinator_id"].as_str() != Some(coordinator.id.as_str())
                && meta["coordinator_id"].as_str() != worker.parent_id.as_deref())
        { return Err(HubError::Forbidden("question belongs to another coordinator".into())); }
        if let Some(origin) = meta["conversation_id"].as_str() {
            let source = self.db.conversation(origin)?.ok_or_else(|| HubError::Forbidden("question origin is unavailable".into()))?;
            let authorized = conversation.and_then(|id| self.db.conversation(id).ok().flatten())
                .is_some_and(|target| target.id == source.id || (source.kind == "desktop" && target.kind == "desktop" && source.workspace == target.workspace));
            if !authorized { return Err(HubError::Forbidden("question belongs to another conversation".into())); }
        }
        let task_id = meta["task_id"].as_str().ok_or_else(|| HubError::Forbidden("question has no task".into()))?;
        let task = self.task(task_id, None)?;
        if self.db.current_coordinator(&task.workspace)?.is_none_or(|s| s.id != coordinator.id) {
            return Err(HubError::Forbidden("coordinator is no longer current for this task".into()));
        }
        let now = now_ms();
        let event = self.db.board(|b| {
            let changed = b.c.execute("UPDATE questions SET answer=?2,status='answered',answered_at=?3 WHERE id=?1 AND status='pending' AND (expires_at IS NULL OR expires_at>?3)", rusqlite::params![id, answer.trim(), now])?;
            if changed != 1 { return Err(HubError::Conflict("question is no longer pending".into())); }
            Ok::<_, HubError>(b.insert_event(task_id, jgt_core::TaskEventKind::Answer, &jgt_core::Actor::Coordinator { session: coordinator.id.clone() }, "Worker question answered", &serde_json::json!({"question_id":id}))?)
        })?;
        self.bump();
        self.emit(Event::TaskEvent { event });
        let question = self.db.question(id)?.ok_or(HubError::NotFound("question"))?;
        Ok(question)
    }

    pub fn ask(&self, id: &str, req: &QuestionRequest) -> HubResult<Question> {
        let session = self.session(id)?;
        self.require_planning_for_question(&session)?;
        if !matches!(req.kind, MessageKind::Question | MessageKind::Permission) {
            return Err(HubError::BadRequest(
                "kind must be question or permission".into(),
            ));
        }
        let config = self.config();
        let timeout = req.timeout_secs.unwrap_or(match req.kind {
            MessageKind::Permission => config.timeouts.permission_secs,
            _ => config.timeouts.question_secs,
        });
        let mut meta = req.meta.clone();
        if !meta.is_object() {
            meta = serde_json::json!({});
        }
        meta["options"] = serde_json::json!(req.options);
        let message = self.db.insert_message(
            id,
            Direction::FromAgent,
            req.kind,
            &req.prompt,
            &meta,
            Delivery::Delivered,
        )?;
        let now = now_ms();
        let question = Question {
            id: ulid::Ulid::generate().to_string(),
            session_id: id.to_string(),
            message_id: message.id,
            kind: req.kind,
            prompt: req.prompt.clone(),
            options: req.options.clone(),
            answer: None,
            status: QuestionStatus::Pending,
            created_at: now,
            answered_at: None,
            expires_at: Some(now + (timeout as i64) * 1000),
        };
        self.db.insert_question(&question)?;
        if session.is_coordinator() {
            self.emit_desktop_question_turn(&question);
        }
        self.db.touch(id)?;
        let message = self.db.message(message.id)?.unwrap_or(message);
        self.emit_message(&message);
        self.emit_session(id);
        notifier::message(self, &session, &message);
        Ok(question)
    }

    pub async fn wait_answer(&self, question_id: &str, timeout: Duration) -> HubResult<Question> {
        self.db
            .question(question_id)?
            .ok_or(HubError::NotFound("question"))?;
        let found = self
            .wait_for(timeout, || {
                let q = self
                    .db
                    .question(question_id)?
                    .ok_or(HubError::NotFound("question"))?;
                if q.status == QuestionStatus::Pending && q.expires_at.is_some_and(|t| t < now_ms())
                {
                    for q in self.db.expire_questions(None)? {
                        self.emit_question(&q);
                    }
                    return Ok(self.db.question(question_id)?);
                }
                Ok((q.status != QuestionStatus::Pending).then_some(q))
            })
            .await?;
        match found {
            Some(q) => Ok(q),
            None => self
                .db
                .question(question_id)?
                .ok_or(HubError::NotFound("question")),
        }
    }

    pub fn answer(&self, question_id: &str, answer: &str) -> HubResult<Question> {
        let question = self
            .db
            .question(question_id)?
            .ok_or(HubError::NotFound("question"))?;
        if !self.db.answer_question(question_id, answer)? {
            return Err(HubError::Conflict(format!(
                "question is already {}",
                question.status
            )));
        }
        let question = self
            .db
            .question(question_id)?
            .ok_or(HubError::NotFound("question"))?;
        self.bump();
        self.emit_question(&question);
        self.emit_desktop_question_turn(&question);
        self.emit_session(&question.session_id);
        Ok(question)
    }

    pub fn expire_questions(&self) -> Result<()> {
        let expired = self.db.expire_questions(None)?;
        if !expired.is_empty() {
            self.bump();
        }
        for q in expired {
            self.emit_question(&q);
            self.emit_desktop_question_turn(&q);
        }
        Ok(())
    }

    // ── sandbox reset ───────────────────────────────────────────────────────

    /// A reset asked from inside a team sandbox: the origin token decides the project (never the
    /// reported `cwd`), and the summary must be inside that project.
    pub fn reset_plan(&self, id: &str, req: &ResetRequest) -> HubResult<ResetPlan> {
        let launch = jgt_core::sandbox_token::launch(&self.data_dir, &req.token)
            .filter(|launch| !launch.host || launch.executor_parent.is_some())
            .ok_or_else(|| HubError::Forbidden("invalid sandbox token".into()))?;
        let project = launch.project;
        let project = project.canonicalize().map_err(|_| {
            HubError::BadRequest("the project of this sandbox no longer exists".into())
        })?;
        let old = self.token_session(&req.token, id)?;
        if old.status == SessionStatus::Ended {
            return Err(HubError::Gone(
                "this session has ended; its context is gone".into(),
            ));
        }
        if !old.is_coordinator() {
            return Err(HubError::Forbidden("only a Coordinator can reset".into()));
        }
        let origin = old.sandbox_project.as_deref().or_else(|| launch.host.then_some(old.cwd.as_deref()).flatten());
        if origin.map(Path::new) != Some(project.as_path()) {
            return Err(HubError::Forbidden(
                "the sandbox token does not belong to this session".into(),
            ));
        }
        let summary = reset_summary(&project, req.summary.as_deref())?;
        let config = self.config();
        let files = jgt_core::team::files_dir_in(&self.data_dir);
        let note = jgt_core::launch::handover_note(summary.as_deref());
        let plan = jgt_core::launch::start_coordinator_plan(&project, &files, &config, Some(&note), !launch.host)
            .map_err(|e| HubError::Internal(anyhow::anyhow!(e)))?;
        Ok(ResetPlan { old, project, plan })
    }

    /// Starts a sandboxed reset's replacement on the host (the hub is outside every sandbox) and
    /// retires the old session. The child is in its own process group, so it survives the old
    /// sandbox's exit.
    pub async fn reset_sandboxed(&self, id: &str, req: &ResetRequest) -> HubResult<ResetResponse> {
        let ResetPlan { old, project, plan } = self.reset_plan(id, req)?;
        let config = self.config();
        let data_dir = self.data_dir.clone();
        let exe = cli_exe()?;
        let project_for_spawn = project.clone();
        let tagged = old.sandbox_project.is_some();
        tokio::task::spawn_blocking(move || {
            if !tagged {
                return jgt_core::launch::spawn_in_team(&plan, &config, &project_for_spawn);
            }
            jgt_core::launch::spawn_in_team_tagged_from(
                &plan,
                &config,
                &project_for_spawn,
                &data_dir,
                &exe,
            )
        })
        .await
        .map_err(|e| HubError::Internal(anyhow::anyhow!("starting the fresh Coordinator: {e}")))?
        .map_err(|e| HubError::Internal(anyhow::anyhow!("starting the fresh Coordinator: {e}")))?;
        self.end(
            &old.id,
            &EndRequest {
                reason: format!("{RETIRED}: a fresh Coordinator took over"),
                gone: true,
            },
        )?;
        self.patch(
            &old.id,
            &PatchSessionRequest {
                archived: Some(true),
                ..Default::default()
            },
            false,
        )?;
        Ok(ResetResponse {
            project: project.to_string_lossy().into_owned(),
            started: String::new(),
        })
    }

    // ── sandbox worker start ────────────────────────────────────────────────

    /// The `jg-team-dev` CLI a sandbox-requested worker start runs on the host.
    fn worker_cli(&self) -> HubResult<PathBuf> {
        match &self.worker_cli {
            Some(path) => Ok(path.clone()),
            None => cli_exe(),
        }
    }

    /// A worker start asked from inside a team sandbox: the origin token decides the project (never
    /// the request), the parent must be a Coordinator tagged with it, and every path must stay
    /// inside it. The host then starts the same `worker-run` a host Coordinator would.
    pub fn sandbox_session(&self, launch: &jgt_core::sandbox_token::Launch) -> HubResult<Session> {
        let session = if launch.executor_parent.is_some() {
            let (_, _, id) = self.db.board::<_, rusqlite::Error>(|b| b.conversation_executor(&launch.id))?
                .ok_or_else(|| HubError::Forbidden("an active executor grant is required".into()))?;
            self.session(&id)?
        } else {
            self.db.board::<_, rusqlite::Error>(|b| b.launch_session(&launch.id))?
                .ok_or_else(|| HubError::Forbidden("an active registered launch is required".into()))?
        };
        let project = if launch.host {
            session.cwd.as_deref()
        } else {
            session.sandbox_project.as_deref()
        };
        if session.role != launch.role
            || session.parent_id != launch.parent
            || project.map(Path::new) != Some(launch.project.as_path())
            || launch
                .external_id
                .as_ref()
                .is_some_and(|ext| ext != &session.external_id)
        {
            return Err(HubError::Forbidden(
                "the registered launch identity changed".into(),
            ));
        }
        Ok(session)
    }

    fn token_session(&self, token: &str, id: &str) -> HubResult<Session> {
        let launch = jgt_core::sandbox_token::launch(&self.data_dir, token)
            .ok_or_else(|| HubError::Forbidden("invalid sandbox launch".into()))?;
        let session = self.sandbox_session(&launch)?;
        if session.id != id {
            return Err(HubError::Forbidden(
                "session does not own this launch".into(),
            ));
        }
        Ok(session)
    }

    pub fn worker_start_plan(&self, req: &WorkerStartRequest) -> HubResult<WorkerStartPlan> {
        let parent = self.token_session(&req.token, &req.parent)?;
        let project = if let Some(project) = &parent.sandbox_project {
            PathBuf::from(project)
        } else {
            let launch = jgt_core::sandbox_token::launch(&self.data_dir, &req.token)
                .ok_or_else(|| HubError::Forbidden("invalid launch".into()))?;
            if !launch.host || (req.skill != "reviewer" && launch.executor_parent.is_none()) {
                return Err(HubError::Forbidden(
                    "host launch requires its Coordinator".into(),
                ));
            }
            launch.project
        };
        self.prepare_worker(req, &parent, project)
    }

    fn prepare_worker(&self, req: &WorkerStartRequest, parent: &Session, project: PathBuf) -> HubResult<WorkerStartPlan> {
        if !parent.is_coordinator() || !parent.status.is_connected() {
            return Err(HubError::Forbidden("only an active Coordinator can start a worker".into()));
        }
        if !jgt_core::team::WORKER_SKILLS.contains(&req.skill.as_str()) {
            return Err(HubError::BadRequest(format!(
                "unknown skill `{}`; use one of: {}",
                req.skill,
                jgt_core::team::WORKER_SKILLS.join(", ")
            )));
        }
        let scoped_plan = self.plans_required()?;
        let planning = req.skill == jgt_core::team::SPEC_BUILDER;
        if !planning && req.task_id.is_none() && scoped_plan {
            return Err(HubError::BadRequest(format!("{} requires a Board task ID", req.skill)));
        }
        if let Some(effort) = req
            .effort
            .as_deref()
            .filter(|e| !jgt_core::config::EFFORT_LEVELS.contains(e))
        {
            return Err(HubError::BadRequest(format!(
                "unknown effort `{effort}`; use one of: {}",
                jgt_core::config::EFFORT_LEVELS.join(", ")
            )));
        }
        if !safe_worker_id(&req.session_id) {
            return Err(HubError::BadRequest("the worker id is not valid".into()));
        }
        let brief = project_path(&project, &req.brief_file, "brief")?;
        let brief_text = read_sandbox_brief(&project, &brief)?;
        let cwd = project_path(&project, &req.cwd, "folder")?;
        if !cwd.is_dir() {
            return Err(HubError::BadRequest(format!(
                "the folder {} is not a folder",
                cwd.display()
            )));
        }
        let run_dir = project_path(&project, &req.run_dir, "run folder")?;
        if !run_dir.is_dir() {
            return Err(HubError::BadRequest(format!(
                "the run folder {} is not a folder",
                run_dir.display()
            )));
        }
        if !run_dir.starts_with(project.join(".team").join("runs")) {
            return Err(HubError::BadRequest(
                "the run folder must be under .team/runs".into(),
            ));
        }
        let run = run_dir
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .ok_or_else(|| HubError::BadRequest("the run folder has no id".into()))?
            .to_string();
        if let Some(id) = &req.task_id {
            let task = self.task(id, project.to_str())?;
            if task.workspace != project.to_string_lossy() {
                return Err(HubError::Forbidden("task belongs to another workspace".into()));
            }
            let actor = jgt_core::Actor::Coordinator { session: parent.id.clone() };
            self.db.board(|b| self.require_plan_task(b, &task, &actor))?;
            if scoped_plan && task.run_id.as_deref() != Some(run.as_str()) {
                return Err(HubError::Conflict("worker must participate in the run linked to its card".into()));
            }
            if req.skill == "coder" && scoped_plan && task.status != jgt_core::TaskStatus::Working {
                return Err(HubError::Conflict("move the coding task to Working first".into()));
            }
            board::ensure_task_can_run(&task)?;
        }
        if planning && (req.task_id.is_some() || req.worktree.is_some() || req.review_round.is_some() || cwd != project) {
            return Err(HubError::BadRequest("spec-builder must plan in the project without a Board task".into()));
        }
        let continuation = if let Some(worker_id) = &req.resume_worker {
            if !jgt_core::team::supports_worker_resume(&req.skill) || req.model.is_some() || req.effort.is_some() {
                return Err(HubError::BadRequest("a continuation must keep the worker's original settings".into()));
            }
            let worker = self.session(worker_id)?;
            if worker.external_id != req.session_id || worker.role.as_deref() != Some(req.skill.as_str()) || worker.sandbox_project.as_deref() != project.to_str() {
                return Err(HubError::Forbidden("worker identity does not match this project".into()));
            }
            let task = if planning {
                None
            } else {
                let id = req.task_id.as_deref().ok_or_else(|| HubError::BadRequest("a continuation requires its task".into()))?;
                Some(self.db.board(|b| b.task(id))?.ok_or_else(|| HubError::BadRequest("task not found".into()))?)
            };
            let record = jgt_core::coder_resume::load(&self.data_dir, &worker.external_id)
                .map_err(|_| HubError::Forbidden("no host-owned continuation record for this coder".into()))?;
            let history = match task.as_ref() {
                Some(task) if record.needs_task_history() =>
                    self.db.board(|b| b.events(&task.id))?,
                _ => Vec::new(),
            };
            if !record.matches(parent, &worker, task.as_ref(), &project, &cwd, &run_dir, &history) {
                return Err(HubError::Forbidden("worker continuation is unavailable or does not match the current task or run".into()));
            }
            Some(record)
        } else { None };
        if let Some(name) = &req.worktree {
            jgt_core::team::check_worktree_name(name).map_err(HubError::BadRequest)?;
        }

        // The worker limits are the host's: the sandbox cannot start more than a host Coordinator
        // could. A finished or dead session does not count.
        let sessions = self.db.sessions(false)?;
        let alive = |s: &Session| s.pid.is_none_or(|p| procs::is_alive(p, s.pid_start));
        let running: Vec<&Session> =
            jgt_core::team::running_workers(&sessions, &parent.id, alive).collect();
        if req.skill == "coder"
            && let Some(coder) = running.iter().find(|s| s.role.as_deref() == Some("coder"))
        {
            return Err(HubError::Conflict(format!(
                "a coder is already running ({} · {}): only one coder codes at a time; wait for it or stop it",
                coder.display_name(),
                jgt_core::short_id(&coder.external_id)
            )));
        }
        let limit = jgt_core::config::WIP_LIMIT_RANGE.1;
        if running.len() >= usize::from(limit) {
            return Err(HubError::Conflict(format!(
                "at most {limit} workers run at a time; wait for one to finish"
            )));
        }

        // `worker-run` runs on the host: it reads the hub's private copy, never the project's file.
        // The sandboxed worker is pointed at the project's one, which it can read.
        let brief_copy = self
            .data_dir
            .join("briefs")
            .join(format!("{}.md", req.session_id));
        let spec = jgt_core::launch::WorkerRunSpec {
            skill: &req.skill,
            task: &req.task,
            parent: &parent.id,
            session_id: &req.session_id,
            brief_file: &brief_copy,
            cwd: &cwd,
            run_dir: &run_dir,
            task_id: req.task_id.as_deref(),
            model: continuation.as_ref().map(|r| r.model.as_str()).or(req.model.as_deref()),
            effort: continuation.as_ref().map(|r| r.effort.as_str()).or(req.effort.as_deref()),
        };
        let mut plan = jgt_core::launch::worker_run_plan(self.worker_cli()?, &spec, &self.data_dir);
        if let Some(record) = &continuation { plan.args.extend(["--resume-thread".into(), record.thread.clone()]); }
        plan.args.extend([
            "--project-brief".to_string(),
            brief.to_string_lossy().into_owned(),
        ]);
        plan.env.push((
            jgt_core::sandbox::FORCED_PROJECT_ENV.into(),
            project.to_string_lossy().into_owned(),
        ));
        // `worker-run` runs on the host, so it must read and write the host's data directory even
        // though the request came from a sandbox with its own fake one.
        plan.env.push((
            "JGT_DATA_DIR".into(),
            self.data_dir.to_string_lossy().into_owned(),
        ));
        plan.env_remove.push(jgt_core::sandbox_token::ENV.into());
        Ok(WorkerStartPlan {
            project,
            plan,
            run,
            brief: brief_text,
            brief_copy,
        })
    }

    /// Starts a sandbox-requested worker on the host. The `worker-run` process wraps the worker
    /// itself with a host-issued launch token, so it registers through the sandbox socket; nothing
    /// is nested inside the requesting sandbox and the hub does not wait for the worker.
    pub fn start_worker(&self, req: &WorkerStartRequest) -> HubResult<WorkerStartResponse> {
        let prepared = self.worker_start_plan(req)?;
        self.spawn_worker(req, prepared)
    }

    fn spawn_worker(
        &self,
        req: &WorkerStartRequest,
        prepared: WorkerStartPlan,
    ) -> HubResult<WorkerStartResponse> {
        let WorkerStartPlan {
            project,
            mut plan,
            run,
            brief,
            brief_copy,
        } = prepared;
        plan.program = plan
            .program
            .canonicalize()
            .map_err(|_| HubError::Forbidden("host worker runner is unavailable".into()))?;
        if plan.program.starts_with(&project) {
            return Err(HubError::Forbidden(
                "host worker runner is inside the writable project".into(),
            ));
        }
        let coordinator = jgt_core::sandbox_token::launch(&self.data_dir, &req.token)
            .ok_or_else(|| HubError::Forbidden("Coordinator launch expired".into()))?;
        let (token, launch) = jgt_core::sandbox_token::issue_launch(
            &self.data_dir,
            &project,
            Some(&req.skill),
            Some(&req.parent),
            Some(&req.session_id),
            req.resume_worker.is_some(),
        )
        .map_err(|_| HubError::Internal(anyhow::anyhow!("could not issue worker launch")))?;
        let review_task = (req.skill == "reviewer")
            .then_some(req.task_id.as_deref())
            .flatten();
        let grant_file = jgt_core::sandbox_token::file(&self.data_dir, &token);
        let prior_launch = match self.db.board(|b| {
            let owner = match &coordinator.executor_parent {
                Some(parent) if b.conversation_executor(&coordinator.id)?.is_some_and(|(_, _, id)| id == req.parent) => parent,
                Some(_) => return Err(HubError::Forbidden("executor turn is no longer active".into())),
                None => &coordinator.id,
            };
            if !b.launch_session(owner)?.is_some_and(|s| s.id == req.parent && s.status.is_connected()) {
                return Err(HubError::Forbidden(
                    "Coordinator launch is no longer active".into(),
                ));
            }
            if let Some(id) = &req.task_id {
                let task = b.task(id)?.ok_or(HubError::NotFound("task"))?;
                if task.workspace != project.to_string_lossy() {
                    return Err(HubError::Forbidden("worker task belongs to another workspace".into()));
                }
                self.require_plan_task(b, &task, &jgt_core::Actor::Coordinator { session: req.parent.clone() })?;
                if self.plans_required()? && task.run_id.as_deref() != Some(run.as_str()) {
                    return Err(HubError::Conflict("the task's run changed before launch".into()));
                }
                board::ensure_task_can_run(&task)?;
            }
            let prior = if let Some(worker) = &req.resume_worker {
                let record = jgt_core::coder_resume::load(&self.data_dir, &req.session_id)
                    .map_err(|_| HubError::Forbidden("coder continuation record unavailable".into()))?;
                b.reserve_coder_resume(&launch, worker, &record).map(Some)
            } else {
                b.reserve_worker(&launch, review_task, req.review_round).map(|()| None)
            }?;
            if let Some((conversation, turn, _)) = b.conversation_executor(&coordinator.id)? {
                b.c.execute("INSERT INTO worker_conversation_origins (launch_id,worker_external_id,coordinator_id,conversation_id,turn_id) VALUES (?1,?2,?3,?4,?5)", rusqlite::params![launch.id,req.session_id,req.parent,conversation,turn])?;
            } else {
                b.c.execute("INSERT INTO worker_conversation_origins (launch_id,worker_external_id,coordinator_id,conversation_id,turn_id) VALUES (?1,?2,?3,'',0)", rusqlite::params![launch.id,req.session_id,req.parent])?;
            }
            Ok::<_, HubError>(prior)
        }) {
            Ok(prior) => prior,
            Err(error) => { let _ = std::fs::remove_file(grant_file); return Err(error); }
        };
        plan.env
            .push((jgt_core::sandbox_token::WORKER_ENV.into(), token));
        let started = jgt_core::confined::write_private(&brief_copy, brief.as_bytes())
            .map_err(|e| anyhow::anyhow!("writing the host worker brief: {e}"))
            .and_then(|()| jgt_core::launch::spawn(&plan).map_err(anyhow::Error::msg));
        if let Err(error) = started {
            let _ = std::fs::remove_file(&brief_copy);
            let _ = std::fs::remove_file(grant_file);
            self.db.board::<_, rusqlite::Error>(|b| {
                b.c.execute("DELETE FROM worker_conversation_origins WHERE launch_id=?1", [&launch.id])?;
                if let Some(prior) = &prior_launch {
                    b.c.execute("DELETE FROM sandbox_launches WHERE id=?1 AND reported=1", [&launch.id])?;
                    b.c.execute("UPDATE sandbox_launches SET retired=0 WHERE id=?1", [prior])
                } else {
                    b.c.execute("DELETE FROM sandbox_launches WHERE id=?1 AND session_id IS NULL", [&launch.id])
                }
            })?;
            return Err(HubError::Internal(error));
        }
        Ok(WorkerStartResponse {
            project: project.to_string_lossy().into_owned(),
            started: jgt_core::team::worker_started_line(
                &req.skill,
                &req.session_id,
                &req.task,
                &run,
            ),
        })
    }

    // ── reconnect ───────────────────────────────────────────────────────────

    /// Prepares a reconnect: the client starts the agent with the returned prompt, and the
    /// agent's hooks/plugin take the queued messages once it is really running.
    pub fn prepare_reconnect(
        &self,
        id: &str,
        req: &ReconnectRequest,
    ) -> HubResult<ReconnectTicket> {
        let session = self.session(id)?;
        if session.role.as_deref() == Some("reviewer") && session.sandbox_project.is_some() {
            return Err(HubError::Forbidden("start a fresh reviewer for the current task and round".into()));
        }
        if session.status == SessionStatus::Ended {
            return Err(HubError::Gone(
                "this session has ended; its context is gone".into(),
            ));
        }
        if session.status.is_connected() {
            return Err(HubError::Conflict(
                "the session is already connected".into(),
            ));
        }
        if session.uses_workspace_scheduler() && !session.process_has_exited().unwrap_or(false) {
            return Err(HubError::Conflict("the existing Coordinator still owns the workspace".into()));
        }
        if !session.harness.can_reconnect() {
            return Err(HubError::BadRequest(format!(
                "{} sessions cannot be restarted by jg-team-dev",
                session.harness
            )));
        }
        let background = req.mode == jgt_core::ReconnectMode::Background || session.uses_workspace_scheduler();
        if background && !session.is_worker() {
            // Without a terminal the user can only reach it through jg-team-dev, so keep it listening.
            self.db
                .patch_session(id, None, false, None, Some(true), None, None, None)?;
        }
        {
            let mut pending = self.reconnecting.lock().unwrap_or_else(|e| e.into_inner());
            if pending.contains_key(id) {
                return Err(HubError::Conflict("the session is already reconnecting".into()));
            }
            pending.insert(id.to_string(), Instant::now());
        }
        let queued = self.db.queued(id)?.len();
        let prompt = (queued > 0).then(|| {
            format!(
                "[jg-team-dev] You were reconnected from the jg-team-dev app because the user wrote to you while you were \
                 offline ({queued} message{}). Their messages are attached; read them and respond.",
                if queued == 1 { "" } else { "s" }
            )
        });
        let what = if background { "in the background" } else { "in a terminal" };
        self.system_event(id, &format!("Reconnecting {what}…"));
        self.emit_session(id);
        Ok(ReconnectTicket {
            session: self.session(id)?,
            prompt,
        })
    }

    /// Reports reconnects that never came back (the agent crashed or refused to start).
    pub fn check_reconnects(&self) -> Result<()> {
        let stale: Vec<String> = {
            let mut pending = self.reconnecting.lock().unwrap_or_else(|e| e.into_inner());
            let stale: Vec<String> = pending
                .iter()
                .filter(|(_, since)| since.elapsed() > Duration::from_secs(45))
                .map(|(id, _)| id.clone())
                .collect();
            for id in &stale {
                pending.remove(id);
            }
            stale
        };
        for id in stale {
            if let Some(session) = self.db.session(&id)?
                && !session.status.is_connected()
            {
                    let hint = match session.harness {
                    jgt_core::Harness::ClaudeCode => {
                        " Check `claude agents` / `~/.claude/daemon.log`."
                    }
                        _ => "",
                    };
                self.system_event(
                    &id,
                    &format!("The agent did not come back. Your messages are still queued.{hint}"),
                );
                    self.emit_session(&id);
                }
        }
        Ok(())
    }

    pub fn focus_ui(&self, session_id: Option<String>) {
        self.emit(Event::Focus { session_id });
    }

    pub fn health(&self) -> Result<HealthResponse> {
        let (sessions, connected) = self.db.count_sessions()?;
        Ok(HealthResponse {
            ok: true,
            version: env!("CARGO_PKG_VERSION").to_string(),
            db_path: jgt_core::paths::db_path().display().to_string(),
            sessions,
            connected,
            ui_connected: self.ui_connected(),
        })
    }
}

struct ListenGuard {
    hub: SharedHub,
    id: String,
    armed: bool,
}

impl Drop for ListenGuard {
    fn drop(&mut self) {
        if self.armed
            && matches!(
                self.hub
                    .db
                    .set_status_if(&self.id, SessionStatus::Listening, SessionStatus::Idle),
                Ok(true)
            )
        {
            self.hub.emit_session(&self.id);
        }
    }
}
