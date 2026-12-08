//! `jg-team-dev start [folder]`: starts the folder's Coordinator, a Claude Code session that loads
//! jg-team-dev's hooks, MCP server and skills for this session only. A default team starts it in
//! the background (`--bg`); an independent team runs it in the foreground under bwrap.

use crate::settings;
use anyhow::{Context, Result, bail};
use jgt_core::{
    Harness, HubClient, RETIRED, ReconnectMode, Session, SessionStatus, TeamAgents,
    api::{
        EndRequest, HealthResponse, PatchSessionRequest, ResetRequest, ResetResponse,
        SessionsResponse,
    },
    config::{Config, TeamType},
    launch, paths, procs,
    repository_identity::{RepositoryIdentity, RepositoryIdentityStore},
    short_id,
    team::{self, PLUGIN_NAME},
};
use serde_json::{Value, json};
use std::{
    os::unix::io::AsRawFd,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

pub const COORDINATOR_POLL_INTERVAL: Duration = Duration::from_millis(500);
pub const COORDINATOR_POLL_TIMEOUT: Duration = Duration::from_secs(20);

fn register_host_team(config: &Config, data_dir: &Path, folder: &Path) -> Result<TeamType> {
    config
        .team
        .register_in(data_dir, folder)
        .with_context(|| format!("reading the host team registry for {}", folder.display()))
}

fn reset_team_type(config: &Config, data_dir: &Path, folder: &Path, tagged_project: Option<&Path>) -> Result<TeamType> {
    if tagged_project.is_some() {
        return Ok(TeamType::Independent);
    }
    config
        .team
        .try_team_type_in(data_dir, folder)
        .with_context(|| format!("reading the host team registry for {}", folder.display()))
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, PartialEq, Eq)]
enum RepositoryIdentityRegistration {
    Registered,
    Unchanged,
    SkippedSandbox,
    UntrustedHost,
    HubUnavailable,
    ActiveSandboxSession,
    AmbiguousHubState,
    MissingOrigin,
    UnsupportedOrigin,
    ConflictingBinding,
    StoreUnavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProjectSessionState {
    Clear,
    ActiveSandbox,
    Ambiguous,
}

fn session_can_still_write(session: &Session) -> bool {
    session.status != SessionStatus::Ended
        || session
            .pid
            .is_none_or(|pid| jgt_core::procs::is_alive(pid, session.pid_start))
}

fn project_session_state(sessions: &[Session], project: &Path) -> ProjectSessionState {
    let project_text = project.to_string_lossy();
    let project_root = team::project_folder(&project_text);

    for session in sessions
        .iter()
        .filter(|session| session_can_still_write(session))
    {
        let cwd_matches = session.cwd.as_deref().map(|cwd| {
            if team::project_folder(cwd) == project_root {
                return Some(true);
            }
            match Path::new(cwd).canonicalize() {
                Ok(cwd) => Some(cwd.starts_with(project)),
                Err(_) if Path::new(cwd).starts_with(project) => Some(true),
                Err(_) => None,
            }
        });

        match session.sandbox_project.as_deref() {
            Some(path) => match Path::new(path).canonicalize() {
                Ok(path) if path == project => return ProjectSessionState::ActiveSandbox,
                Ok(_) if cwd_matches == Some(Some(true)) => return ProjectSessionState::Ambiguous,
                Ok(_) => {}
                Err(_) => return ProjectSessionState::Ambiguous,
            },
            None => match cwd_matches.flatten() {
                Some(false) => {}
                Some(true) | None => return ProjectSessionState::Ambiguous,
            },
        }
    }

    ProjectSessionState::Clear
}

fn host_data_dir_matches(data_dir: &Path, health: &HealthResponse) -> bool {
    let Ok(data_dir) = data_dir.canonicalize() else {
        return false;
    };
    let Ok(db_path) = Path::new(&health.db_path).canonicalize() else {
        return false;
    };
    db_path.parent() == Some(data_dir.as_path())
}

fn register_repository_identity_after_session_check(
    data_dir: &Path,
    project: &Path,
    sessions: &[Session],
    coordinator_found: bool,
    origin: impl FnOnce() -> Option<String>,
) -> RepositoryIdentityRegistration {
    let store = RepositoryIdentityStore::new(data_dir);
    let existing = match store.lookup(project) {
        Ok(existing) => existing,
        Err(_) => return RepositoryIdentityRegistration::StoreUnavailable,
    };
    let session_state = project_session_state(sessions, project);

    // A pinned identity is immutable. In particular, do not consult a mutable origin while a
    // sandbox session is running or when a Coordinator was found for this project.
    if existing.is_some() {
        return RepositoryIdentityRegistration::Unchanged;
    }
    if coordinator_found {
        return match session_state {
            ProjectSessionState::Ambiguous => RepositoryIdentityRegistration::AmbiguousHubState,
            ProjectSessionState::Clear | ProjectSessionState::ActiveSandbox => {
                RepositoryIdentityRegistration::ActiveSandboxSession
            }
        };
    }
    match session_state {
        ProjectSessionState::Clear => {}
        ProjectSessionState::ActiveSandbox => {
            return RepositoryIdentityRegistration::ActiveSandboxSession;
        }
        ProjectSessionState::Ambiguous => return RepositoryIdentityRegistration::AmbiguousHubState,
    }

    let Some(origin) = origin() else {
        return if block_existing_identity(&store, project, false) {
            RepositoryIdentityRegistration::MissingOrigin
        } else {
            RepositoryIdentityRegistration::StoreUnavailable
        };
    };

    let candidate = match RepositoryIdentity::from_origin(project, &origin) {
        Ok(candidate) => candidate,
        Err(_) => {
            return if block_existing_identity(&store, project, false) {
                RepositoryIdentityRegistration::UnsupportedOrigin
            } else {
                RepositoryIdentityRegistration::StoreUnavailable
            };
        }
    };

    match store.register(candidate.clone()) {
        Ok(()) => RepositoryIdentityRegistration::Registered,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            match store.lookup(project) {
                Ok(Some(current)) if current == candidate => {
                    RepositoryIdentityRegistration::Unchanged
                }
                Ok(Some(_)) => {
                    if block_existing_identity(&store, project, true) {
                        RepositoryIdentityRegistration::ConflictingBinding
                    } else {
                        RepositoryIdentityRegistration::StoreUnavailable
                    }
                }
                Ok(None) => RepositoryIdentityRegistration::ConflictingBinding,
                Err(_) => RepositoryIdentityRegistration::StoreUnavailable,
            }
        }
        Err(_) => RepositoryIdentityRegistration::StoreUnavailable,
    }
}

fn block_existing_identity(store: &RepositoryIdentityStore, project: &Path, exists: bool) -> bool {
    !exists || store.block(project).is_ok()
}

fn register_project_repository_identities(
    data_dir: &Path,
    project: &Path,
    sessions: &[Session],
    coordinator_found: bool,
) -> RepositoryIdentityRegistration {
    if crate::worktree::repo_root(project).is_some() {
        return register_repository_identity_after_session_check(
            data_dir,
            project,
            sessions,
            coordinator_found,
            || selected_origin(project),
        );
    }

    match project_session_state(sessions, project) {
        ProjectSessionState::Ambiguous => return RepositoryIdentityRegistration::AmbiguousHubState,
        ProjectSessionState::ActiveSandbox => {
            return RepositoryIdentityRegistration::ActiveSandboxSession;
        }
        ProjectSessionState::Clear if coordinator_found => {
            return RepositoryIdentityRegistration::ActiveSandboxSession;
        }
        ProjectSessionState::Clear => {}
    }

    let children = crate::worktree::child_repos(project);
    if children.is_empty() {
        return RepositoryIdentityRegistration::MissingOrigin;
    }
    let store = RepositoryIdentityStore::new(data_dir);
    let mut result = RepositoryIdentityRegistration::Unchanged;
    for child in children {
        let existing = match store.lookup(&child) {
            Ok(existing) => existing,
            Err(_) => return RepositoryIdentityRegistration::StoreUnavailable,
        };
        let origin = selected_origin(&child);
        let candidate = origin
            .as_deref()
            .and_then(|origin| RepositoryIdentity::from_origin(&child, origin).ok());
        let child_result = if let Some(existing) = existing {
            if candidate.as_ref() == Some(&existing) {
                RepositoryIdentityRegistration::Unchanged
            } else if store.block(&child).is_err() {
                RepositoryIdentityRegistration::StoreUnavailable
            } else if origin.is_none() {
                RepositoryIdentityRegistration::MissingOrigin
            } else if candidate.is_none() {
                RepositoryIdentityRegistration::UnsupportedOrigin
            } else {
                RepositoryIdentityRegistration::ConflictingBinding
            }
        } else {
            register_repository_identity_after_session_check(data_dir, &child, &[], false, || {
                origin
            })
        };
        match child_result {
            RepositoryIdentityRegistration::Registered
            | RepositoryIdentityRegistration::Unchanged => {}
            error => {
                result = error;
            }
        }
    }
    result
}

fn selected_origin(project: &Path) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(project)
        .args(["remote", "get-url", "origin"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }

    let output = String::from_utf8(output.stdout).ok()?;
    let origin = output.strip_suffix('\n').unwrap_or(&output);
    let origin = origin.strip_suffix('\r').unwrap_or(origin);
    (!origin.is_empty()).then(|| origin.to_string())
}

fn report_repository_identity_registration(result: RepositoryIdentityRegistration) {
    let message = match result {
        RepositoryIdentityRegistration::Registered | RepositoryIdentityRegistration::Unchanged => {
            return;
        }
        RepositoryIdentityRegistration::SkippedSandbox => {
            "trusted repository identity cannot be registered from a sandbox; run `jg-team-dev start` on the host"
        }
        RepositoryIdentityRegistration::UntrustedHost => {
            "the host data directory could not be verified; repository identity registration was skipped"
        }
        RepositoryIdentityRegistration::HubUnavailable => {
            "trusted Hub session state is unavailable; repository identity registration was skipped"
        }
        RepositoryIdentityRegistration::ActiveSandboxSession => {
            "a sandboxed session can still write this project; repository identity was not read or registered"
        }
        RepositoryIdentityRegistration::AmbiguousHubState => {
            "the Hub could not establish session provenance for this project; repository identity registration was skipped"
        }
        RepositoryIdentityRegistration::MissingOrigin => {
            "no single origin was found for the owning project; configure an HTTPS or SSH origin on github.com or gitlab.com and run `jg-team-dev start` on the host"
        }
        RepositoryIdentityRegistration::UnsupportedOrigin => {
            "the origin is unsupported, ambiguous or unsafe; use a plain HTTPS or SSH origin on public github.com or gitlab.com (self-hosted providers are not supported)"
        }
        RepositoryIdentityRegistration::ConflictingBinding => {
            "the origin differs from the existing host identity; the binding was left unchanged, so ask the host operator to review the repository identity"
        }
        RepositoryIdentityRegistration::StoreUnavailable => {
            "the host repository identity store is unavailable; check its host-side permissions before retrying"
        }
    };
    eprintln!("jg-team-dev: merge verification remains closed: {message}.");
}

fn existing_coordinator_in(sessions: &[Session], folder: &Path) -> Option<Session> {
    let folder_text = folder.to_string_lossy();
    let folder = team::project_folder(&folder_text);
    sessions
        .iter()
        .filter(|session| {
            session.is_coordinator()
                && session.status != SessionStatus::Ended
                && session
                    .cwd
                    .as_deref()
                    .is_some_and(|cwd| team::project_folder(cwd) == folder)
        })
        .max_by_key(|session| session.last_seen_at)
        .cloned()
}

async fn repository_identity_preflight(
    client: &HubClient,
    data_dir: &Path,
    project: &Path,
    folder: &Path,
    health: &HealthResponse,
    sandbox_token_present: bool,
) -> (Option<Session>, bool, RepositoryIdentityRegistration) {
    if sandbox_token_present {
        return (None, false, RepositoryIdentityRegistration::SkippedSandbox);
    }
    if !host_data_dir_matches(data_dir, health) {
        return (None, false, RepositoryIdentityRegistration::UntrustedHost);
    }

    let store = RepositoryIdentityStore::new(data_dir);
    let _registration_lock = match store.registration_lock() {
        Ok(lock) => lock,
        Err(_) => {
            return (
                None,
                false,
                RepositoryIdentityRegistration::StoreUnavailable,
            );
        }
    };
    let all: SessionsResponse = match client.get("/v1/sessions?archived=true").await {
        Ok(all) => all,
        Err(_) => return (None, false, RepositoryIdentityRegistration::HubUnavailable),
    };
    let coordinator = existing_coordinator_in(&all.sessions, folder);
    let result = register_project_repository_identities(
        data_dir,
        project,
        &all.sessions,
        coordinator.is_some(),
    );
    (coordinator, true, result)
}

struct FileLock {
    file: std::fs::File,
}

impl FileLock {
    fn acquire(path: &Path) -> Result<Self> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .with_context(|| format!("opening lockfile {}", path.display()))?;
        let ret = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if ret != 0 {
            bail!("failed to lock {}", path.display());
        }
        Ok(Self { file })
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

fn write_atomic(path: &Path, content: &str) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let count = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp-{}-{count}", std::process::id()));
    let res = std::fs::write(&tmp, content).and_then(|()| std::fs::rename(&tmp, path));
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res.with_context(|| format!("writing {}", path.display()))
}

/// Skills bundled into the binary and written to the plugin folder at start.
const SKILLS: &[(&str, &str)] = &[
    (
        "coordinator",
        include_str!("../../../skills/coordinator/SKILL.md"),
    ),
    ("coder", include_str!("../../../skills/coder/SKILL.md")),
    ("spec-builder", include_str!("../../../skills/spec-builder/SKILL.md")),
    (
        "reviewer",
        include_str!("../../../skills/reviewer/SKILL.md"),
    ),
    (
        "git-coder",
        include_str!("../../../skills/git-coder/SKILL.md"),
    ),
];

/// Files a skill reads on demand, written next to its `SKILL.md` at start.
const SKILL_EXTRAS: &[(&str, &str, &str)] = &[
    (
        "coordinator",
        "git.md",
        include_str!("../../../skills/coordinator/git.md"),
    ),
    (
        "coordinator",
        "reset.md",
        include_str!("../../../skills/coordinator/reset.md"),
    ),
    (
        "coordinator",
        "briefs.md",
        include_str!("../../../skills/coordinator/briefs.md"),
    ),
    (
        "coordinator",
        "usage-limit.md",
        include_str!("../../../skills/coordinator/usage-limit.md"),
    ),
];

/// Writes the plugin (manifest + skills) into `dir`, replacing what an older version wrote.
pub fn write_plugin(dir: &Path) -> Result<()> {
    let manifest = dir.join(".claude-plugin");
    std::fs::create_dir_all(&manifest)?;
    let meta = json!({
        "name": PLUGIN_NAME,
        "version": env!("CARGO_PKG_VERSION"),
        "description": "jg-team-dev team roles: the Coordinator and its workers",
    });
    write_atomic(
        &manifest.join("plugin.json"),
        &serde_json::to_string_pretty(&meta)?,
    )?;
    for (name, text) in SKILLS {
        let skill = dir.join("skills").join(name);
        std::fs::create_dir_all(&skill)?;
        write_atomic(&skill.join("SKILL.md"), text)?;
    }
    for (skill, file, text) in SKILL_EXTRAS {
        let path = dir.join("skills").join(*skill).join(*file);
        write_atomic(&path, text)?;
    }
    // A skill an older version wrote but this one no longer has (an old role) goes.
    for entry in std::fs::read_dir(dir.join("skills"))?.flatten() {
        let name = entry.file_name();
        if entry.path().is_dir() && !SKILLS.iter().any(|(n, _)| name.to_str() == Some(*n)) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
    // A file inside a skill folder that this version does not bundle goes too.
    for (name, _) in SKILLS {
        let skill = dir.join("skills").join(name);
        for entry in std::fs::read_dir(&skill)?.flatten() {
            let file_name = entry.file_name();
            let Some(file) = file_name.to_str() else {
                continue;
            };
            // Leave a concurrent writer's `write_atomic` temp file alone.
            if file.contains(".tmp-") {
                continue;
            }
            let bundled =
                file == "SKILL.md" || SKILL_EXTRAS.iter().any(|(s, f, _)| s == name && *f == file);
            if entry.path().is_file() && !bundled {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    Ok(())
}

/// Writes the settings, MCP config and plugin that team sessions load; returns their folder.
/// Rewritten on every launch, so an upgraded binary's hooks and skills take effect.
pub fn prepare_files() -> Result<PathBuf> {
    let files = team::files_dir();
    prepare_files_in(&files)?;
    Ok(files)
}

fn prepare_files_in(files: &Path) -> Result<()> {
    let exe = std::env::current_exe().context("locating the jg-team-dev executable")?;
    let exe = exe.canonicalize().unwrap_or(exe);
    std::fs::create_dir_all(files)?;
    write_atomic(
        &files.join("settings.json"),
        &serde_json::to_string_pretty(&settings::claude_settings(&exe))?,
    )?;
    write_atomic(
        &files.join("settings-coordinator.json"),
        &serde_json::to_string_pretty(&settings::claude_settings_for_role(
            &exe,
            Some(jgt_core::model::COORDINATOR),
        ))?,
    )?;
    write_atomic(
        &files.join("mcp.json"),
        &serde_json::to_string_pretty(&settings::mcp_config(&exe))?,
    )?;
    write_plugin(&files.join("plugin"))?;
    Ok(())
}

/// `prepare_files`, then what a worker on `harness` loads besides (OpenCode's agent files, in
/// our own config folder under `files`); returns the folder.
pub fn prepare_worker_files(harness: Harness) -> Result<PathBuf> {
    let files = team::files_dir();
    prepare_worker_files_in(&files, harness)?;
    Ok(files)
}

fn prepare_worker_files_in(files: &Path, harness: Harness) -> Result<()> {
    prepare_files_in(files)?;
    let adapter = jgt_core::harness::adapter(harness)
        .with_context(|| format!("{} cannot run workers", harness.label()))?;
    adapter.install(files).with_context(|| {
        format!(
            "writing the {} worker files in {}",
            harness.label(),
            files.display()
        )
    })
}

/// Marks `folder` trusted in Claude Code's `~/.claude.json`, which `claude --bg` requires.
/// Returns whether the file changed.
pub fn trust(claude_json: &Path, folder: &Path) -> Result<bool> {
    let lock_path = claude_json.with_extension("json.lock");
    if let Some(dir) = lock_path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _lock = FileLock::acquire(&lock_path)?;

    let mut root: Value = match std::fs::read_to_string(claude_json) {
        Ok(text) => serde_json::from_str(&text)
            .with_context(|| format!("{} is not valid JSON", claude_json.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(e) => return Err(e).with_context(|| format!("reading {}", claude_json.display())),
    };
    let key = folder.to_string_lossy().into_owned();
    let root_obj = root
        .as_object_mut()
        .context("~/.claude.json is not a JSON object")?;
    let projects = root_obj.entry("projects").or_insert_with(|| json!({}));
    let project = projects
        .as_object_mut()
        .context("`projects` in ~/.claude.json is not an object")?
        .entry(key)
        .or_insert_with(|| json!({}));
    if project
        .get("hasTrustDialogAccepted")
        .and_then(Value::as_bool)
        == Some(true)
    {
        return Ok(false);
    }
    project
        .as_object_mut()
        .context("a project entry in ~/.claude.json is not an object")?
        .insert("hasTrustDialogAccepted".into(), json!(true));

    // Write next to the file and rename, so Claude Code never reads a half-written file.
    let count = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = claude_json.with_extension(format!("json.jgt-{}-{count}", std::process::id()));
    let res = (|| -> Result<()> {
        std::fs::write(&tmp, serde_json::to_string_pretty(&root)?)?;
        if let Ok(meta) = std::fs::metadata(claude_json) {
            std::fs::set_permissions(&tmp, meta.permissions())?;
        }
        std::fs::rename(&tmp, claude_json)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res?;
    Ok(true)
}

pub use jgt_core::launch::handover_note;
#[cfg(test)]
use jgt_core::launch::coordinator_plan;

/// Repeatedly calls `check` every `interval` until it returns a `Session` or `timeout` expires.
pub async fn poll_coordinator<F, Fut>(
    interval: Duration,
    timeout: Duration,
    mut check: F,
) -> Result<Option<Session>>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Option<Session>>>,
{
    let start = tokio::time::Instant::now();
    while start.elapsed() < timeout {
        tokio::time::sleep(interval.min(timeout.saturating_sub(start.elapsed()))).await;
        if let Some(session) = check().await? {
            return Ok(Some(session));
        }
    }
    Ok(None)
}

/// All non-ended Coordinators of `folder`.
pub async fn existing_coordinators(client: &HubClient, folder: &Path) -> Result<Vec<Session>> {
    let all: SessionsResponse = client
        .get("/v1/sessions?archived=true")
        .await
        .context("hub unreachable")?;
    let folder_str = folder.to_string_lossy();
    let folder_norm = team::project_folder(&folder_str);
    Ok(all
        .sessions
        .into_iter()
        .filter(|s| {
            s.is_coordinator()
                && s.status != SessionStatus::Ended
                && s.cwd
                    .as_deref()
                    .is_some_and(|c| team::project_folder(c) == folder_norm)
        })
        .collect())
}

/// The folder's Coordinator, if one was started before and its context still exists.
async fn existing(client: &HubClient, folder: &Path) -> Result<Option<Session>> {
    Ok(existing_coordinators(client, folder)
        .await?
        .into_iter()
        .max_by_key(|s| s.last_seen_at))
}

async fn end_coordinator(client: &HubClient, id: &str) -> Result<()> {
    let _: Session = client
        .post(
            &format!("/v1/sessions/{id}/end"),
            &EndRequest {
                reason: format!("{RETIRED}: duplicate Coordinator ended"),
                gone: true,
            },
        )
        .await
        .context("hub unreachable")?;
    Ok(())
}

/// Resolves multiple coordinators by keeping the newest-registered (by created_at)
/// and ending any others via `end`. Prints a short note for each ended duplicate.
pub async fn deduplicate_coordinators<FEnd, FutEnd>(
    mut coords: Vec<Session>,
    end: &mut FEnd,
) -> Result<Session>
where
    FEnd: FnMut(&str) -> FutEnd,
    FutEnd: std::future::Future<Output = Result<()>>,
{
    if coords.is_empty() {
        bail!("no Coordinator registered");
    }
    coords.sort_by_key(|s| (s.created_at, s.last_seen_at));
    let newest = coords.pop().unwrap();
    for dup in coords {
        println!("Ended duplicate Coordinator ({}).", dup.id);
        end(&dup.id).await?;
    }
    Ok(newest)
}

/// Polls for a coordinator to register; if not registered within timeout,
/// checks once more immediately before relaunching, then relaunches and polls again.
/// Resolves any duplicate coordinators by keeping only the newest-registered.
pub async fn poll_then_relaunch<FSpawn, FutSpawn, FCheck, FutCheck, FEnd, FutEnd>(
    interval: Duration,
    timeout: Duration,
    mut spawn: FSpawn,
    mut check: FCheck,
    mut end: FEnd,
) -> Result<Session>
where
    FSpawn: FnMut() -> FutSpawn,
    FutSpawn: std::future::Future<Output = Result<()>>,
    FCheck: FnMut() -> FutCheck,
    FutCheck: std::future::Future<Output = Result<Vec<Session>>>,
    FEnd: FnMut(&str) -> FutEnd,
    FutEnd: std::future::Future<Output = Result<()>>,
{
    let first_poll = poll_coordinator(interval, timeout, || {
        let fut = check();
        async move {
            let list = fut.await?;
            Ok(list
                .into_iter()
                .max_by_key(|s| (s.created_at, s.last_seen_at)))
        }
    })
    .await?;

    if first_poll.is_some() {
        let coords = check().await?;
        return deduplicate_coordinators(coords, &mut end).await;
    }

    // Right before the relaunch, do one last non-waiting check of existing:
    // if a Coordinator appeared in the meantime, skip the relaunch and use it.
    let immediate = check().await?;
    if !immediate.is_empty() {
        return deduplicate_coordinators(immediate, &mut end).await;
    }

    // Relaunch the Coordinator.
    spawn().await?;

    // Second poll.
    let _ = poll_coordinator(interval, timeout, || {
        let fut = check();
        async move {
            let list = fut.await?;
            Ok(list
                .into_iter()
                .max_by_key(|s| (s.created_at, s.last_seen_at)))
        }
    })
    .await?;

    // After the retry's second poll succeeds (and also right before bailing),
    // list the folder's non-ended Coordinators. If there is more than one,
    // keep the newest-registered one and end the others.
    let coords = check().await?;
    deduplicate_coordinators(coords, &mut end).await
}

pub async fn start(folder: Option<PathBuf>) -> Result<()> {
    start_inner(folder, false).await
}

pub(crate) async fn start_for_terminal(folder: PathBuf) -> Result<()> {
    start_inner(Some(folder), true).await
}

async fn start_inner(folder: Option<PathBuf>, quiet: bool) -> Result<()> {
    let folder = folder.map(Ok).unwrap_or_else(std::env::current_dir)?;
    let folder = folder
        .canonicalize()
        .with_context(|| format!("{} does not exist", folder.display()))?;
    if !folder.is_dir() {
        bail!("{} is not a folder", folder.display());
    }
    let client = HubClient::default();
    let health: HealthResponse = client
        .get::<HealthResponse>("/v1/health")
        .await
        .context("the hub must be running: systemctl --user enable --now jg-team-dev-hub")?;

    // The host records the project before any launch, so a later reconnect knows it even when the
    // team is a default (unwrapped) team.
    let config = Config::load();
    let sandboxed = register_host_team(&config, &paths::data_dir(), &folder)? == TeamType::Independent;
    let preflight = if sandboxed {
        let data_dir = paths::data_dir();
        let project = jgt_core::registry::project_root(&data_dir, &folder)?;
        let (coordinator, sessions_checked, result) = repository_identity_preflight(
            &client,
            &data_dir,
            &project,
            &folder,
            &health,
            jgt_core::sandbox_token::is_present(),
        )
        .await;
        report_repository_identity_registration(result);
        Some((coordinator, sessions_checked))
    } else {
        None
    };

    let existing_session = match preflight {
        Some((session, true)) => session,
        _ => existing(&client, &folder).await?,
    };
    if let Some(session) = existing_session {
        if session.status.is_connected() {
            if !quiet {
                println!(
                    "The Coordinator for {} is already running ({}).",
                    folder.display(),
                    session.id
                );
            }
        } else {
            let output = launch::reconnect(&client, &session, ReconnectMode::Background)
                .await
                .map_err(anyhow::Error::msg)?;
            if !quiet { println!("Waking the Coordinator for {}: {output}", folder.display()); }
        }
        return Ok(());
    }

    let claude_json = paths::home_dir().join(".claude.json");
    if trust(&claude_json, &folder)? && !quiet {
        println!("Marked {} as trusted in ~/.claude.json", folder.display());
    }
    let files = prepare_files()?;

    let agents = TeamAgents::resolve(&config.team, &folder);
    agents
        .write(&folder)
        .with_context(|| format!("writing .team/agents.json for {}", folder.display()))?;
    if !quiet { println!("{}", agents.describe()); }

    let plan = launch::start_coordinator_plan(&folder, &files, &config, None, sandboxed)
        .map_err(anyhow::Error::msg)?;
    let config_for_spawn = config.clone();
    let folder_for_spawn = folder.clone();
    let mut output = tokio::task::spawn_blocking(move || {
        launch::spawn_in_team(&plan, &config_for_spawn, &folder_for_spawn)
    })
    .await?
    .map_err(anyhow::Error::msg)?;

    let folder_for_spawn = folder.clone();
    let files_for_spawn = files.clone();
    let config_for_spawn = config.clone();
    let claude_json_for_spawn = claude_json.clone();
    let relaunch_output = std::sync::Arc::new(std::sync::Mutex::new(None));
    let relaunch_output_for_spawn = relaunch_output.clone();

    let spawn = move || {
        let folder = folder_for_spawn.clone();
        let files = files_for_spawn.clone();
        let config = config_for_spawn.clone();
        let claude_json = claude_json_for_spawn.clone();
        let relaunch_output = relaunch_output_for_spawn.clone();
        async move {
            trust(&claude_json, &folder)?;
            let plan = launch::start_coordinator_plan(&folder, &files, &config, None, sandboxed)
                .map_err(anyhow::Error::msg)?;
            let out = tokio::task::spawn_blocking(move || launch::spawn_in_team(&plan, &config, &folder))
                .await?
                .map_err(anyhow::Error::msg)?;
            *relaunch_output.lock().unwrap() = Some(out);
            Ok(())
        }
    };

    let check = || {
        let client = client.clone();
        let folder = folder.clone();
        async move { existing_coordinators(&client, &folder).await }
    };

    let end = |id: &str| {
        let client = client.clone();
        let id = id.to_string();
        async move { end_coordinator(&client, &id).await }
    };

    let _session = poll_then_relaunch(COORDINATOR_POLL_INTERVAL, COORDINATOR_POLL_TIMEOUT, spawn, check, end)
        .await
        .map_err(|e| {
            if e.to_string().contains("hub unreachable") {
                e
            } else if e.to_string().contains("no Coordinator registered") {
                anyhow::anyhow!(
                    "no Coordinator registered for {}; check ~/.claude.json trust or run `jg-team-dev start` again",
                    folder.display()
                )
            } else {
                e
            }
        })?;

    if let Some(out) = relaunch_output.lock().unwrap().take() {
        output = out;
    }

    if !quiet { println!("Started the Coordinator for {}: {output}", folder.display()); }
    Ok(())
}

/// `jg-team-dev claim-coordinator`: claims the Coordinator role for this Claude Code session.
pub async fn claim_coordinator() -> Result<()> {
    let client = HubClient::default();
    let pid = procs::harness_pid().context("not started from a Claude Code session")?;
    let s: Session = client
        .get(&format!("/v1/resolve?pid={pid}"))
        .await
        .context("could not resolve Claude Code session for this process")?;
    if s.is_worker() {
        bail!("{}", s.not_coordinator_error());
    }
    let updated: Session = client
        .post(&format!("/v1/sessions/{}/claim-coordinator", s.id), &())
        .await
        .context("failed to claim Coordinator role")?;
    println!("Claimed coordinator role for {}.", updated.display_name());
    Ok(())
}

/// Whether a reset runs on this host or must be asked of the hub because this process is inside a
/// team sandbox.
#[derive(Debug, PartialEq, Eq)]
enum ResetRoute {
    Host,
    Sandbox { token: String },
}

fn reset_route(token: Option<String>) -> ResetRoute {
    match token {
        Some(token) => ResetRoute::Sandbox { token },
        None => ResetRoute::Host,
    }
}

/// `jg-team-dev reset` (run by a Coordinator): a fresh Coordinator takes over the folder; this one
/// is retired (its chat archived and read-only) and its process stops shortly after. Inside a
/// sandbox the hub starts the replacement on the host; outside, this process starts it itself.
pub async fn reset(summary: Option<PathBuf>) -> Result<()> {
    let client = HubClient::default();
    let path = team::caller_resolve_path().context("run `jg-team-dev reset` from the Coordinator's session")?;
    let old: Session = client.get(&path).await.context("this session is not a jg-team-dev Coordinator")?;
    if !old.is_coordinator() {
        bail!("only a Coordinator can reset");
    }
    match reset_route(jgt_core::sandbox_token::executor_from_env().or_else(jgt_core::sandbox_token::from_env)) {
        ResetRoute::Sandbox { token } => reset_in_sandbox(&client, &old, &token, summary).await,
        ResetRoute::Host => reset_on_host(&client, &old, summary).await,
    }
}

/// The summary path to hand to the host, relative to `folder` when it is inside it, and checked
/// here so the old Coordinator stays in charge when the file is missing.
fn summary_path(folder: &Path, summary: Option<PathBuf>) -> Result<Option<PathBuf>> {
    let Some(p) = summary else { return Ok(None) };
    let p = if p.is_absolute() { p } else { folder.join(p) };
    if !p.is_file() {
        bail!("summary {} does not exist; write it first", p.display());
    }
    Ok(Some(
        p.strip_prefix(folder).map(Path::to_path_buf).unwrap_or(p),
    ))
}

/// A reset asked from inside bwrap: the hub (on the host) validates the launch token, takes the
/// project from it and starts the replacement in a new sandbox. Starting it here would die with
/// the old sandbox, or need a nested bwrap.
async fn reset_in_sandbox(
    client: &HubClient,
    old: &Session,
    token: &str,
    summary: Option<PathBuf>,
) -> Result<()> {
    let folder = reset_folder(old)?;
    let summary = summary_path(&folder, summary)?;
    // Find the old harness before asking for the replacement, so a missing binary does not leave
    // two Coordinators running.
    let claude = if std::env::var_os("JGT_EXECUTOR_SESSION").is_some() {
        None
    } else {
        retired_stopper(old)?
    };
    let response = request_sandbox_reset(client, old, token, &folder, summary).await?;
    if let Some(claude) = &claude {
        stop_retired(claude, &old.external_id)?;
    }
    println!(
        "A fresh Coordinator is starting for {} ({}). This session is retired and stops in about 15 seconds: \
         end your turn now without further messages; the new Coordinator greets the user.",
        response.project,
        response.started.lines().next().unwrap_or_default()
    );
    Ok(())
}

/// Sends the reset to the hub; nothing is started in this process.
async fn request_sandbox_reset(
    client: &HubClient,
    old: &Session,
    token: &str,
    folder: &Path,
    summary: Option<PathBuf>,
) -> Result<ResetResponse> {
    let summary = summary
        .map(|p| p.strip_prefix(folder).map(Path::to_path_buf).unwrap_or(p))
        .map(|p| p.to_string_lossy().into_owned());
    client
        .post(
            &format!("/v1/sessions/{}/reset", old.id),
            &ResetRequest {
                token: token.to_string(),
                summary,
            },
        )
        .await
        .context("could not ask the host to reset the Coordinator")
}

/// The old reset flow, unchanged: start the replacement first (this process is on the host), then
/// retire this session.
async fn reset_on_host(client: &HubClient, old: &Session, summary: Option<PathBuf>) -> Result<()> {
    // Validate before rewriting the team files, exactly as before the sandbox.
    let folder = reset_folder(old)?;
    summary_path(&folder, summary.clone())?;
    let files = prepare_files()?;
    let config = Config::load();
    reset_on_host_with(client, old, summary, &files, &config).await
}

/// The project a reset runs in. A session tagged by its launch token keeps its origin project,
/// even when the registry changed since.
fn reset_folder(old: &Session) -> Result<PathBuf> {
    let cwd = old.cwd.clone().context("the Coordinator has no folder")?;
    Ok(old
        .sandbox_project
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(team::project_folder(&cwd))))
}

/// The `claude` program that stops a retired Claude Code Coordinator. A Codex Coordinator needs
/// none: its supervisor stops once its session has ended.
fn retired_stopper(old: &Session) -> Result<Option<PathBuf>> {
    if old.harness != Harness::ClaudeCode {
        return Ok(None);
    }
    Ok(Some(launch::find_program("claude", None).map_err(anyhow::Error::msg)?))
}

/// Starts the replacement when `reset` runs on the host. Returns the project and the spawn output.
async fn start_host_replacement(
    old: &Session,
    summary: Option<PathBuf>,
    files: &Path,
    config: &Config,
) -> Result<(PathBuf, String)> {
    let tagged_project = old.sandbox_project.as_deref().map(PathBuf::from);
    let folder = reset_folder(old)?;
    let summary = summary_path(&folder, summary)?;

    // Start the fresh Coordinator first: if that fails, the current one stays in charge.
    let sandboxed = reset_team_type(config, &paths::data_dir(), &folder, tagged_project.as_deref())? == TeamType::Independent;
    let note = handover_note(summary.as_deref());
    let plan = launch::start_coordinator_plan(&folder, files, config, Some(&note), sandboxed).map_err(anyhow::Error::msg)?;
    let config_for_spawn = config.clone();
    let folder_for_spawn = folder.clone();
    let output = tokio::task::spawn_blocking(move || match tagged_project {
        Some(project) => launch::spawn_in_team_tagged(&plan, &config_for_spawn, &project),
        None => launch::spawn_in_team(&plan, &config_for_spawn, &folder_for_spawn),
    })
    .await?
    .map_err(anyhow::Error::msg)?;
    Ok((folder, output))
}

async fn reset_on_host_with(
    client: &HubClient,
    old: &Session,
    summary: Option<PathBuf>,
    files: &Path,
    config: &Config,
) -> Result<()> {
    let claude = retired_stopper(old)?;
    let (folder, output) = start_host_replacement(old, summary, files, config).await?;

    let _: Session = client
        .post(
            &format!("/v1/sessions/{}/end", old.id),
            &EndRequest {
                reason: format!("{RETIRED}: a fresh Coordinator took over"),
                gone: true,
            },
        )
        .await?;
    let _: Session = client
        .patch(
            &format!("/v1/sessions/{}", old.id),
            &PatchSessionRequest {
                archived: Some(true),
                ..Default::default()
            },
        )
        .await?;
    if let Some(claude) = &claude {
        stop_retired(claude, &old.external_id)?;
    }

    println!(
        "A fresh Coordinator is starting for {} ({}). This session is retired and stops in about 15 seconds: \
         end your turn now without further messages; the new Coordinator greets the user.",
        folder.display(),
        output.lines().next().unwrap_or_default()
    );
    Ok(())
}

/// Stop this session once it has finished its turn, and drop Claude Code's record of it:
/// a retired Coordinator is never woken again.
fn stop_retired(claude: &Path, external_id: &str) -> Result<()> {
    let mut stop = Command::new("sh");
    stop.args([
        "-c",
        "sleep 15; \"$0\" stop \"$1\"; sleep 3; exec \"$0\" rm \"$1\"",
    ])
        .arg(claude)
        .arg(short_id(external_id))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    std::os::unix::process::CommandExt::process_group(&mut stop, 0);
    stop.spawn()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_opencode_worker_gets_its_agent_files_in_our_folder() {
        let files = temp("oc-install");
        prepare_worker_files_in(&files, Harness::Opencode).unwrap();
        for skill in jgt_core::team::WORKER_SKILLS {
            let agent = files
                .join("opencode/agents")
                .join(format!("jgt-{skill}.md"));
            let text = std::fs::read_to_string(&agent)
                .unwrap_or_else(|e| panic!("{}: {e}", agent.display()));
            assert!(
                text.starts_with(&format!("---\ndescription: jg-team-dev {skill} worker\n")),
                "{text}"
            );
        }
        // Workers load them through `OPENCODE_CONFIG_DIR`, our folder; `~/.config/opencode` is untouched.
        assert!(
            std::fs::read_dir(files.join("opencode"))
                .unwrap()
                .all(|e| e.unwrap().file_name() == "agents")
        );
        let _ = std::fs::remove_dir_all(&files);
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("jgt-team-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn identity_project(root: &Path) -> PathBuf {
        let project = root.join("project");
        std::fs::create_dir_all(&project).unwrap();
        project.canonicalize().unwrap()
    }

    fn identity_child(project: &Path, name: &str, origin: Option<&str>) -> PathBuf {
        let child = project.join(name);
        std::fs::create_dir_all(&child).unwrap();
        assert!(
            Command::new("git")
                .arg("init")
                .arg("-q")
                .arg(&child)
                .status()
                .unwrap()
                .success()
        );
        if let Some(origin) = origin {
            assert!(
                Command::new("git")
                    .arg("-C")
                    .arg(&child)
                    .args(["remote", "add", "origin", origin])
                    .status()
                    .unwrap()
                    .success()
            );
        }
        child.canonicalize().unwrap()
    }

    #[test]
    fn multi_repo_registers_each_child_and_blocks_changed_origins() {
        let root = temp("identity-multi-children");
        let project = identity_project(&root);
        let data_dir = root.join("host-data");
        let first = identity_child(&project, "first", Some("https://github.com/acme/first.git"));
        let second = identity_child(&project, "second", Some("git@gitlab.com:acme/second.git"));
        let store = RepositoryIdentityStore::new(&data_dir);
        assert_eq!(
            register_project_repository_identities(&data_dir, &project, &[], false),
            RepositoryIdentityRegistration::Unchanged
        );
        assert_eq!(
            store.lookup(&first).unwrap().unwrap().repository(),
            "acme/first"
        );
        assert_eq!(
            store.lookup(&second).unwrap().unwrap().repository(),
            "acme/second"
        );
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&first)
                .args([
                    "remote",
                    "set-url",
                    "origin",
                    "https://github.com/acme/other.git"
                ])
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(
            register_project_repository_identities(&data_dir, &project, &[], false),
            RepositoryIdentityRegistration::ConflictingBinding
        );
        assert!(store.lookup(&first).unwrap().is_none());
        assert!(store.lookup(&second).unwrap().is_some());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn multi_repo_missing_and_unsupported_origins_fail_closed() {
        let root = temp("identity-multi-invalid");
        let project = identity_project(&root);
        let data_dir = root.join("host-data");
        let missing = identity_child(&project, "missing", None);
        let unsupported = identity_child(
            &project,
            "unsupported",
            Some("https://example.test/acme/repo.git"),
        );
        let store = RepositoryIdentityStore::new(&data_dir);
        assert_eq!(
            register_project_repository_identities(&data_dir, &project, &[], false),
            RepositoryIdentityRegistration::UnsupportedOrigin
        );
        assert!(store.lookup(&missing).unwrap().is_none());
        assert!(store.lookup(&unsupported).unwrap().is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn multi_repo_checks_owning_project_sessions_before_children() {
        let root = temp("identity-multi-session");
        let project = identity_project(&root);
        let data_dir = root.join("host-data");
        let child = identity_child(&project, "child", Some("https://github.com/acme/child.git"));
        let session = identity_session(&project, Some("coder"), true);
        assert_eq!(
            register_project_repository_identities(&data_dir, &project, &[session], false),
            RepositoryIdentityRegistration::ActiveSandboxSession
        );
        assert!(
            RepositoryIdentityStore::new(&data_dir)
                .lookup(&child)
                .unwrap()
                .is_none()
        );
        let ambiguous = identity_session(&project, Some("coder"), false);
        assert_eq!(
            register_project_repository_identities(&data_dir, &project, &[ambiguous], false),
            RepositoryIdentityRegistration::AmbiguousHubState
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn single_repo_project_registration_remains_pinned() {
        let root = temp("identity-single-git");
        let project = identity_child(
            &root,
            "project",
            Some("https://github.com/acme/project.git"),
        );
        let data_dir = root.join("host-data");
        assert_eq!(
            register_project_repository_identities(&data_dir, &project, &[], false),
            RepositoryIdentityRegistration::Registered
        );
        assert_eq!(
            register_project_repository_identities(&data_dir, &project, &[], false),
            RepositoryIdentityRegistration::Unchanged
        );
        assert!(
            RepositoryIdentityStore::new(&data_dir)
                .lookup(&project)
                .unwrap()
                .is_some()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    fn identity_session(project: &Path, role: Option<&str>, sandboxed: bool) -> Session {
        Session {
            id: "session".into(),
            harness: Harness::ClaudeCode,
            external_id: "external".into(),
            title: None,
            cwd: Some(project.to_string_lossy().into_owned()),
            transcript_path: None,
            pid: None,
            pid_start: None,
            status: SessionStatus::Idle,
            status_text: None,
            listen: false,
            mirror: false,
            archived: false,
            awaiting_reply: false,
            ended_reason: None,
            created_at: 1,
            updated_at: 1,
            last_seen_at: 1,
            unread: 0,
            queued: 0,
            last_message: None,
            last_message_at: None,
            role: role.map(str::to_owned),
            parent_id: None,
            sandbox_project: sandboxed.then(|| project.to_string_lossy().into_owned()),
            cost_usd: None,
            run_secs: None,
            model: None,
            effort: None,
            tokens_in: None,
            tokens_out: None,
        }
    }

    #[test]
    fn a_new_host_launch_registers_a_fake_origin_when_hub_state_is_clear() {
        let root = temp("repository-identity-first-launch");
        let project = identity_project(&root);
        let data_dir = root.join("host-data");
        let origin = "https://github.com/acme/project.git";
        let store = RepositoryIdentityStore::new(&data_dir);

        assert_eq!(
            register_repository_identity_after_session_check(
                &data_dir,
                &project,
                &[],
                false,
                || Some(origin.into()),
            ),
            RepositoryIdentityRegistration::Registered
        );
        assert_eq!(
            register_repository_identity_after_session_check(
                &data_dir,
                &project,
                &[],
                false,
                || panic!("an existing binding must not reread the mutable origin"),
            ),
            RepositoryIdentityRegistration::Unchanged
        );
        assert_eq!(
            store.lookup(&project).unwrap(),
            Some(RepositoryIdentity::from_origin(&project, origin).unwrap())
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_running_coordinator_or_worker_prevents_first_registration() {
        for (name, role, coordinator) in [
            ("coordinator", Some(jgt_core::COORDINATOR), true),
            ("worker", Some("coder"), false),
        ] {
            let root = temp(&format!("repository-identity-running-{name}"));
            let project = identity_project(&root);
            let data_dir = root.join("host-data");
            let session = identity_session(&project, role, true);

            assert_eq!(
                register_repository_identity_after_session_check(
                    &data_dir,
                    &project,
                    &[session],
                    coordinator,
                    || panic!("a running sandbox must be checked before reading the origin"),
                ),
                RepositoryIdentityRegistration::ActiveSandboxSession
            );
            assert_eq!(
                RepositoryIdentityStore::new(&data_dir)
                    .lookup(&project)
                    .unwrap(),
                None
            );
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn an_ended_session_with_a_live_process_still_blocks_first_registration() {
        let root = temp("repository-identity-ended-live-session");
        let project = identity_project(&root);
        let data_dir = root.join("host-data");
        let mut session = identity_session(&project, Some(jgt_core::COORDINATOR), true);
        session.status = SessionStatus::Ended;
        session.pid = Some(i64::from(std::process::id()));
        session.pid_start = jgt_core::procs::start_time(session.pid.unwrap());

        assert_eq!(
            register_repository_identity_after_session_check(
                &data_dir,
                &project,
                &[session],
                false,
                || panic!("an ended but live sandbox must not read the origin"),
            ),
            RepositoryIdentityRegistration::ActiveSandboxSession
        );
        assert_eq!(
            RepositoryIdentityStore::new(&data_dir)
                .lookup(&project)
                .unwrap(),
            None
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_existing_binding_is_retained_without_rereading_origin_during_a_worker() {
        let root = temp("repository-identity-existing-binding");
        let project = identity_project(&root);
        let data_dir = root.join("host-data");
        let store = RepositoryIdentityStore::new(&data_dir);
        let original =
            RepositoryIdentity::from_origin(&project, "https://github.com/acme/project.git")
                .unwrap();
        store.register(original.clone()).unwrap();
        let worker = identity_session(&project, Some("coder"), true);

        assert_eq!(
            register_repository_identity_after_session_check(
                &data_dir,
                &project,
                &[worker],
                false,
                || panic!("a pinned identity must not reread a mutable origin"),
            ),
            RepositoryIdentityRegistration::Unchanged
        );
        assert_eq!(store.lookup(&project).unwrap(), Some(original));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ambiguous_session_provenance_fails_closed_before_origin_read() {
        let root = temp("repository-identity-ambiguous-session");
        let project = identity_project(&root);
        let data_dir = root.join("host-data");
        let untagged = identity_session(&project, Some(jgt_core::COORDINATOR), false);

        assert_eq!(
            register_repository_identity_after_session_check(
                &data_dir,
                &project,
                &[untagged],
                true,
                || panic!("ambiguous session provenance must not read the origin"),
            ),
            RepositoryIdentityRegistration::AmbiguousHubState
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn missing_and_unsafe_origins_still_close_identity_lookup() {
        let root = temp("repository-identity-fail-closed");
        let project = identity_project(&root);
        let data_dir = root.join("host-data");
        let store = RepositoryIdentityStore::new(&data_dir);

        assert_eq!(
            register_repository_identity_after_session_check(
                &data_dir,
                &project,
                &[],
                false,
                || None,
            ),
            RepositoryIdentityRegistration::MissingOrigin
        );
        for origin in [
            "https://github.example.test/acme/project.git",
            "https://user:placeholder@github.com/acme/project.git",
        ] {
            assert_eq!(
                register_repository_identity_after_session_check(
                    &data_dir,
                    &project,
                    &[],
                    false,
                    || Some(origin.into()),
                ),
                RepositoryIdentityRegistration::UnsupportedOrigin
            );
        }
        assert_eq!(store.lookup(&project).unwrap(), None);

        let stale_project_path = root.join("stale-project");
        std::fs::create_dir_all(&stale_project_path).unwrap();
        let stale_project = stale_project_path.canonicalize().unwrap();
        let stale_identity =
            RepositoryIdentity::from_origin(&stale_project, "https://github.com/acme/stale.git")
                .unwrap();
        store.register(stale_identity).unwrap();
        assert_eq!(
            register_repository_identity_after_session_check(
                &data_dir,
                &stale_project,
                &[],
                false,
                || panic!("an existing identity is retained without rereading origin"),
            ),
            RepositoryIdentityRegistration::Unchanged
        );
        assert!(store.lookup(&stale_project).unwrap().is_some());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn an_unreachable_hub_skips_identity_registration() {
        let root = temp("repository-identity-hub-unavailable");
        let project = identity_project(&root);
        let data_dir = root.join("host-data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let db_path = data_dir.join("jg-team-dev.db");
        std::fs::write(&db_path, b"test-only").unwrap();
        let health = HealthResponse {
            ok: true,
            version: "test".into(),
            db_path: db_path.to_string_lossy().into_owned(),
            sessions: 0,
            connected: 0,
            ui_connected: false,
        };
        let client = HubClient::new(root.join("unreachable.sock"));

        let (_, checked, result) =
            repository_identity_preflight(&client, &data_dir, &project, &project, &health, false)
                .await;
        assert!(!checked);
        assert_eq!(result, RepositoryIdentityRegistration::HubUnavailable);
        assert_eq!(
            RepositoryIdentityStore::new(&data_dir)
                .lookup(&project)
                .unwrap(),
            None
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_cleared_sandbox_token_does_not_prove_host_provenance() {
        let root = temp("repository-identity-cleared-sandbox-env");
        let project = identity_project(&root);
        let sandbox_data = root.join("sandbox-data");
        let host_data = root.join("host-data");
        std::fs::create_dir_all(&sandbox_data).unwrap();
        std::fs::create_dir_all(&host_data).unwrap();
        let db_path = host_data.join("jg-team-dev.db");
        std::fs::write(&db_path, b"test-only").unwrap();
        let health = HealthResponse {
            ok: true,
            version: "test".into(),
            db_path: db_path.to_string_lossy().into_owned(),
            sessions: 0,
            connected: 0,
            ui_connected: false,
        };
        let client = HubClient::new(root.join("unused.sock"));

        let (_, checked, result) = repository_identity_preflight(
            &client,
            &sandbox_data,
            &project,
            &project,
            &health,
            false,
        )
        .await;
        assert!(!checked);
        assert_eq!(result, RepositoryIdentityRegistration::UntrustedHost);
        assert_eq!(
            RepositoryIdentityStore::new(&sandbox_data)
                .lookup(&project)
                .unwrap(),
            None
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn start_registry_gate_rejects_loss_after_initialization() {
        let dir = temp("start-registry-loss");
        let data_dir = dir.join("data");
        let project = dir.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let config = Config::default();
        assert_eq!(register_host_team(&config, &data_dir, &project).unwrap(), TeamType::Default);
        std::fs::remove_file(jgt_core::registry::file(&data_dir)).unwrap();

        assert!(register_host_team(&config, &data_dir, &project).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn untagged_host_reset_registry_gate_rejects_corruption() {
        let dir = temp("reset-registry-corrupt");
        let data_dir = dir.join("data");
        let project = dir.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let config = Config::default();
        assert_eq!(
            config.team.register_in(&data_dir, &project).unwrap(),
            TeamType::Default
        );
        std::fs::write(jgt_core::registry::file(&data_dir), "[teams\n").unwrap();

        assert!(reset_team_type(&config, &data_dir, &project, None).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tagged_host_reset_remains_sandboxed_if_registry_is_lost() {
        let dir = temp("tagged-reset-registry-loss");
        let data_dir = dir.join("data");
        let project = dir.join("project");
        std::fs::create_dir_all(&project).unwrap();
        Config::default().team.set_team_type_in(&data_dir, &project, TeamType::Independent).unwrap();
        std::fs::remove_file(jgt_core::registry::file(&data_dir)).unwrap();

        assert_eq!(reset_team_type(&Config::default(), &data_dir, &project, Some(&project)).unwrap(), TeamType::Independent);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn trust_concurrent_calls_preserve_both_folders() {
        let dir = temp("trust-race");
        let file = dir.join(".claude.json");
        std::fs::write(&file, r#"{"projects": {}}"#).unwrap();

        let mut handles = Vec::new();
        for i in 0..20 {
            let file = file.clone();
            let proj = dir.join(format!("proj{i}"));
            handles.push(std::thread::spawn(move || trust(&file, &proj).unwrap()));
        }

        for h in handles {
            h.join().unwrap();
        }

        let v: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        let p = v.get("projects").unwrap().as_object().unwrap();
        for i in 0..20 {
            let proj = dir.join(format!("proj{i}"));
            assert!(
                p.contains_key(&proj.to_string_lossy().into_owned()),
                "proj{i} missing from ~/.claude.json"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_files_concurrent_calls_produce_valid_files() {
        let dir = temp("prepare-race");
        let mut handles = Vec::new();
        for _ in 0..20 {
            let dir = dir.clone();
            handles.push(std::thread::spawn(move || {
                prepare_files_in(&dir).unwrap();
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        let settings = std::fs::read_to_string(dir.join("settings.json")).unwrap();
        assert!(serde_json::from_str::<Value>(&settings).is_ok());
        let mcp = std::fs::read_to_string(dir.join("mcp.json")).unwrap();
        assert!(serde_json::from_str::<Value>(&mcp).is_ok());
        let plugin =
            std::fs::read_to_string(dir.join("plugin/.claude-plugin/plugin.json")).unwrap();
        assert!(serde_json::from_str::<Value>(&plugin).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn trust_adds_the_folder_and_keeps_everything_else() {
        let dir = temp("trust");
        let file = dir.join(".claude.json");
        std::fs::write(&file, r#"{"numStartups": 7, "projects": {"/other": {"hasTrustDialogAccepted": true, "x": 1}}}"#).unwrap();
        assert!(trust(&file, Path::new("/work/app")).unwrap());
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(v["projects"]["/work/app"]["hasTrustDialogAccepted"], true);
        assert_eq!(v["projects"]["/other"]["x"], 1);
        assert_eq!(v["numStartups"], 7);
        assert!(
            !trust(&file, Path::new("/work/app")).unwrap(),
            "second call changes nothing"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn trust_creates_a_missing_file() {
        let dir = temp("trust-new");
        let file = dir.join(".claude.json");
        assert!(trust(&file, Path::new("/work/app")).unwrap());
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(v["projects"]["/work/app"]["hasTrustDialogAccepted"], true);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plugin_holds_the_manifest_and_skills() {
        let dir = temp("plugin");
        write_plugin(&dir).unwrap();
        let meta: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join(".claude-plugin/plugin.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(meta["name"], PLUGIN_NAME);
        let skill = std::fs::read_to_string(dir.join("skills/coordinator/SKILL.md")).unwrap();
        assert!(skill.starts_with("---\nname: coordinator\n"));
        assert_eq!(skill, include_str!("../../../skills/coordinator/SKILL.md"));
        assert!(skill.contains("a completed result need not include a `tests` field"));
        // Every worker skill is bundled, the git-coder included: the plugin is what its harness
        // reads, and OpenCode's agent files come from these.
        for skill in jgt_core::team::WORKER_SKILLS {
            let path = dir.join("skills").join(*skill).join("SKILL.md");
            let text = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            assert!(text.starts_with(&format!("---\nname: {skill}\n")), "{text}");
        }
        let git_coder = std::fs::read_to_string(dir.join("skills/git-coder/SKILL.md")).unwrap();
        assert!(git_coder.contains("[independent_git_author]"));
        assert!(git_coder.contains("Co-authored-by: JG Factory <jgfactory@factory.com>"));
        let coder = std::fs::read_to_string(dir.join("skills/coder/SKILL.md")).unwrap();
        assert_eq!(coder, include_str!("../../../skills/coder/SKILL.md"));
        assert!(coder.contains("Do not add comments to code."));
        assert!(coder.contains("required in team mode and optional in independent mode"));
        assert!(!coder.contains("ensure the configured pipeline runs it"));
        // Every file a skill reads on demand is written next to its SKILL.md.
        for (skill, file, _) in SKILL_EXTRAS {
            let path = dir.join("skills").join(*skill).join(*file);
            assert!(path.is_file(), "{} was not written", path.display());
        }
        // A skill or extra file an older version wrote is removed on the next write.
        std::fs::create_dir_all(dir.join("skills/old-role")).unwrap();
        std::fs::write(dir.join("skills/coordinator/workflow.md"), "old").unwrap();
        write_plugin(&dir).unwrap();
        assert!(!dir.join("skills/old-role").exists());
        assert!(!dir.join("skills/coordinator/workflow.md").exists());
        assert!(dir.join("skills/reviewer/SKILL.md").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn handover_points_at_the_summary() {
        let note = handover_note(Some(Path::new(".team/tasks/task-1-css.md")));
        assert!(note.contains("`.team/tasks/task-1-css.md`"));
        assert!(note.contains("Earlier task summaries are in `.team/tasks/`"));
        let config = Config::default();
        let plan = coordinator_plan(
            PathBuf::from("claude"),
            Path::new("/w"),
            Path::new("/d"),
            &config,
            Some("Hi."),
            false,
        );
        assert_eq!(plan.args[1], "/jg-team-dev:coordinator Hi.");
    }

    #[test]
    fn handover_leaves_the_board_to_task_list() {
        let note = handover_note(None);
        assert!(note.contains("read the Board with `task_list`"), "{note}");
        assert!(
            !note.contains("Backlog:") && !note.contains("On Queue:"),
            "{note}"
        );
    }

    #[test]
    fn coordinator_plan_isolates_the_session() {
        let config = Config::default();
        let plan = coordinator_plan(
            PathBuf::from("/usr/bin/claude"),
            Path::new("/work/app"),
            Path::new("/data/claude"),
            &config,
            None,
            false,
        );
        let args = plan.args.join(" ");
        assert!(args.starts_with("--bg /jg-team-dev:coordinator "));
        assert!(args.contains("--model opus --effort medium --permission-mode auto"));
        assert!(args.contains("--settings /data/claude/settings-coordinator.json --mcp-config /data/claude/mcp.json --strict-mcp-config"));
        assert!(args.contains("--setting-sources project,local --plugin-dir /data/claude/plugin"));
        assert!(args.contains("-n coordinator · app"));
        assert!(args.contains("--disallowedTools Bash(git commit*)"));
        assert!(args.contains("--disallowedTools Bash(git -C * commit*)"));
        assert!(args.contains("--disallowedTools Bash(gh*)"));
        assert!(args.ends_with("--disallowedTools Skill"));
        assert!(!args.contains("EnterWorktree"));
        assert_eq!(plan.cwd.as_deref(), Some(Path::new("/work/app")));
        assert_eq!(
            plan.env,
            vec![("JGT_ROLE".to_string(), "coordinator".to_string())]
        );
    }

    #[test]
    fn sandboxed_coordinator_plan_has_no_background_handoff() {
        let config = Config::default();
        let plan = coordinator_plan(
            PathBuf::from("/usr/bin/claude"),
            Path::new("/work/app"),
            Path::new("/data/claude"),
            &config,
            None,
            true,
        );
        let args = plan.args.join(" ");

        // `--bg` would leave a daemon in bwrap's PID namespace; the foreground `-p` session keeps
        // bwrap as its parent until the Stop hook parks or ends it.
        assert!(!plan.args.iter().any(|arg| arg == "--bg"));
        assert_eq!(plan.args.first().map(String::as_str), Some("-p"));
        assert!(args.starts_with("-p /jg-team-dev:coordinator "));
        assert!(args.contains("--settings /data/claude/settings-coordinator.json"));
        assert!(!plan.wait);
        assert!(
            plan.log
                .as_deref()
                .is_some_and(|log| log.to_string_lossy().ends_with(".log")),
            "{:?}",
            plan.log
        );
        assert_eq!(
            plan.env,
            vec![("JGT_ROLE".to_string(), "coordinator".to_string())]
        );
    }

    fn dummy_session(id: &str, created_at: i64) -> Session {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "harness": "claude-code",
            "external_id": format!("ext-{id}"),
            "status": "idle",
            "listen": false,
            "mirror": false,
            "archived": false,
            "awaiting_reply": false,
            "created_at": created_at,
            "updated_at": created_at,
            "last_seen_at": created_at,
            "role": "coordinator",
            "cwd": "/work/app",
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn poll_coordinator_appears_on_third_poll() {
        let mut count = 0;
        let result = poll_coordinator(Duration::from_millis(2), Duration::from_millis(100), || {
                count += 1;
                let c = count;
                async move {
                    if c >= 3 {
                        Ok(Some(dummy_session("c1", 0)))
                    } else {
                        Ok(None)
                    }
                }
        })
        .await;
        assert!(result.unwrap().is_some());
        assert_eq!(count, 3);
    }

    #[tokio::test]
    async fn poll_coordinator_never_appears_timeout() {
        let mut count = 0;
        let result = poll_coordinator(Duration::from_millis(2), Duration::from_millis(10), || {
                count += 1;
                async { Ok(None) }
        })
        .await;
        assert!(result.unwrap().is_none());
        assert!(count > 0);
    }

    #[tokio::test]
    async fn poll_coordinator_stops_on_hub_error() {
        let mut count = 0;
        let result = poll_coordinator(Duration::from_millis(2), Duration::from_millis(100), || {
                count += 1;
                async move { Err(anyhow::anyhow!("hub unreachable: connection refused")) }
        })
        .await;
        assert!(result.is_err());
        assert_eq!(count, 1);
        assert!(result.unwrap_err().to_string().contains("hub unreachable"));
    }

    #[tokio::test]
    async fn late_registration_before_relaunch_no_second_spawn() {
        let mut spawn_count = 0;
        let mut check_count = 0;
        let c1 = dummy_session("c1", 100);

        let result = poll_then_relaunch(
            Duration::from_millis(5),
            Duration::from_millis(10),
            || {
                spawn_count += 1;
                async { Ok(()) }
            },
            || {
                check_count += 1;
                let c = check_count;
                let s = c1.clone();
                async move {
                    // Calls 1 & 2 are during first poll (timeout = 10ms, interval = 5ms).
                    // Call 3 is the non-waiting check right before relaunch.
                    if c >= 3 { Ok(vec![s]) } else { Ok(vec![]) }
                }
            },
            |_| async { Ok(()) },
        )
        .await;

        let session = result.expect("should find coordinator");
        assert_eq!(session.id, "c1");
        assert_eq!(spawn_count, 0, "relaunch spawn should not have been called");
    }

    #[tokio::test]
    async fn late_registration_after_relaunch_duplicate_ended() {
        let spawn_called = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let spawn_called_clone = spawn_called.clone();
        let mut spawn_count = 0;
        let ended = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let ended_clone = ended.clone();

        let c1 = dummy_session("c1", 100);
        let c2 = dummy_session("c2", 200);

        let result = poll_then_relaunch(
            Duration::from_millis(2),
            Duration::from_millis(10),
            || {
                spawn_count += 1;
                spawn_called_clone.store(true, std::sync::atomic::Ordering::SeqCst);
                async { Ok(()) }
            },
            || {
                let s1 = c1.clone();
                let s2 = c2.clone();
                let spawned = spawn_called.load(std::sync::atomic::Ordering::SeqCst);
                async move {
                    if spawned {
                        // After relaunch, both coordinators appear!
                        Ok(vec![s1, s2])
                    } else {
                        Ok(vec![])
                    }
                }
            },
            move |id| {
                let ended = ended_clone.clone();
                let id = id.to_string();
                async move {
                    ended.lock().unwrap().push(id);
                    Ok(())
                }
            },
        )
        .await;

        let session = result.expect("should find coordinator");
        assert_eq!(session.id, "c2", "newest coordinator should be kept");
        assert_eq!(
            spawn_count, 1,
            "spawn should have been called once on retry"
        );
        assert_eq!(
            *ended.lock().unwrap(),
            vec!["c1"],
            "older duplicate coordinator should be ended"
        );
    }

    #[tokio::test]
    async fn two_coordinators_only_newest_kept() {
        let ended = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let ended_clone = ended.clone();

        let c1 = dummy_session("c1", 100);
        let c2 = dummy_session("c2", 300);

        let result = poll_then_relaunch(
            Duration::from_millis(2),
            Duration::from_millis(10),
            || async { Ok(()) },
            || {
                let s1 = c1.clone();
                let s2 = c2.clone();
                async move { Ok(vec![s1, s2]) }
            },
            move |id| {
                let ended = ended_clone.clone();
                let id = id.to_string();
                async move {
                    ended.lock().unwrap().push(id);
                    Ok(())
                }
            },
        )
        .await;

        let session = result.expect("should return coordinator");
        assert_eq!(session.id, "c2");
        assert_eq!(*ended.lock().unwrap(), vec!["c1"]);
    }

    #[tokio::test]
    async fn hub_error_no_relaunch() {
        let mut spawn_count = 0;

        let result = poll_then_relaunch(
            Duration::from_millis(2),
            Duration::from_millis(10),
            || {
                spawn_count += 1;
                async { Ok(()) }
            },
            || async { Err(anyhow::anyhow!("hub unreachable: connection refused")) },
            |_| async { Ok(()) },
        )
        .await;

        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("hub unreachable"));
        assert_eq!(spawn_count, 0, "must never relaunch when hub returns error");
    }

    #[tokio::test]
    async fn deduplicate_three_coordinators_keeps_newest() {
        let mut ended = Vec::new();
        let c1 = dummy_session("c1", 100);
        let c2 = dummy_session("c2", 200);
        let c3 = dummy_session("c3", 300);

        let mut end = |id: &str| {
            ended.push(id.to_string());
            async { Ok(()) }
        };

        let kept = deduplicate_coordinators(vec![c2, c1, c3], &mut end)
            .await
            .unwrap();
        assert_eq!(kept.id, "c3");
        assert_eq!(ended, vec!["c1", "c2"]);
    }

    #[test]
    fn write_atomic_cleans_up_tmp_file_on_failure() {
        let dir = temp("atomic-cleanup");
        let dest = dir.join("target_dir");
        std::fs::create_dir(&dest).unwrap();
        let res = write_atomic(&dest, "test data");
        assert!(res.is_err());
        let entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("target_dir")]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_reset_inside_a_sandbox_is_routed_to_the_hub() {
        assert_eq!(
            reset_route(None),
            ResetRoute::Host,
            "host and default teams keep the old flow"
        );
        assert_eq!(
            reset_route(Some("token".into())),
            ResetRoute::Sandbox {
                token: "token".into()
            },
            "a launch token means the replacement must be started by the host"
        );
    }

    #[tokio::test]
    async fn a_sandboxed_reset_sends_the_token_and_summary_to_the_hub() {
        let dir = temp("sandbox-reset");
        let project = dir.join("project");
        std::fs::create_dir_all(project.join(".team/tasks")).unwrap();
        let summary = project.join(".team/tasks/task-1.md");
        std::fs::write(&summary, "summary").unwrap();

        let socket = dir.join("hub.sock");
        let answer = serde_json::to_string(&ResetResponse {
            project: project.display().to_string(),
            started: String::new(),
        })
        .unwrap();
        let hub = fake_hub(&socket, vec![answer]).await;
        let client = HubClient::new(socket);

        let mut old = dummy_session("c1", 0);
        old.cwd = Some(project.to_string_lossy().into_owned());
        old.sandbox_project = Some(project.to_string_lossy().into_owned());
        let answer = request_sandbox_reset(&client, &old, "the-token", &project, Some(summary))
            .await
            .unwrap();
        assert_eq!(answer.project, project.display().to_string());

        let requests = hub.await.unwrap();
        assert_eq!(
            requests.len(),
            1,
            "one request, and no agent started in this process"
        );
        let request = &requests[0];
        assert!(
            request.starts_with("POST /v1/sessions/c1/reset "),
            "{request}"
        );
        assert!(request.contains("\"token\":\"the-token\""), "{request}");
        assert!(request.contains(".team/tasks/task-1.md"), "{request}");
        assert!(
            !request.contains(&dir.to_string_lossy().into_owned()),
            "the summary is project-relative"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_host_reset_still_starts_the_replacement_itself() {
        let dir = temp("host-reset");
        let project = dir.join("project");
        let files = dir.join("files");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&files).unwrap();
        let marker = dir.join("claude-ran");
        let claude = dir.join("claude");
        std::fs::write(
            &claude,
            format!("#!/bin/sh\necho \"$@\" > '{}'\n", marker.display()),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut config = Config::default();
        config.commands.claude = Some(claude.to_string_lossy().into_owned());

        let mut old = dummy_session("c1", 0);
        old.cwd = Some(project.to_string_lossy().into_owned());
        old.sandbox_project = None;
        let (folder, output) = start_host_replacement(&old, None, &files, &config).await.unwrap();
        assert_eq!(folder, project);
        assert_eq!(output.trim(), "");
        let args =
            std::fs::read_to_string(&marker).expect("the host path starts the replacement itself");
        assert!(
            args.contains("-jg-team-dev:coordinator") || args.contains("/jg-team-dev:coordinator"),
            "{args}"
        );
        assert!(
            !args.contains("bwrap"),
            "a default team is still not wrapped: {args}"
        );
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
    fn team_agents_resolve_writes_file_and_locks_settings() {
        let dir = temp("agents-lock");
        let config = Config::default();

        let agents = TeamAgents::resolve(&config.team, &dir);
        agents.write(&dir).unwrap();

        let agents_file = dir.join(".team/agents.json");
        assert!(agents_file.is_file(), "agents.json must be written");

        let desc = agents.describe();
        assert!(desc.starts_with("Agents: coordinator · Claude Code · opus · medium"));
        assert!(desc.contains("coder · Antigravity · gemini-3.8-flash-medium · medium"));

        // Modifying config afterwards does not affect worker settings in this folder:
        let mut modified = config.clone();
        modified.team.skills.insert(
            "coder".into(),
            jgt_core::config::SkillSettings {
                model: Some("sonnet".into()),
                effort: Some("low".into()),
                ..Default::default()
            },
        );

        let (settings, _) = modified.team.for_skill_checked("coder", &dir);
        // Still the saved gemini-3.8-flash-medium / medium on Antigravity:
        assert_eq!(
            settings.describe("coder"),
            "coder · Antigravity · gemini-3.8-flash-medium · medium"
        );

        // CLI flags --model and --effort still override (when Antigravity is installed):
        if let Ok((settings, _)) = crate::workers::worker_settings(
            &modified,
            "coder",
            &dir,
            Some("custom-model"),
            Some("low"),
        ) && settings.harness == Harness::Antigravity
        {
            assert_eq!(
                settings.describe("coder"),
                "coder · Antigravity · custom-model · low"
            );
        }

        // Starting a new team (rewriting the file with modified config) updates it:
        let new_agents = TeamAgents::resolve(&modified.team, &dir);
        new_agents.write(&dir).unwrap();
        let (settings, _) = modified.team.for_skill_checked("coder", &dir);
        assert_eq!(
            settings.describe("coder"),
            "coder · Claude Code · sonnet · low"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
