use crate::{
    config::{Config, TeamType},
    launch::LaunchPlan,
    paths,
    team::{PARENT_ENV, ROLE_ENV, SESSION_ENV, TASK_ENV},
};
use std::{
    ffi::{OsStr, OsString},
    fs,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
};

/// The env var the hub sets on a host worker start requested from a sandbox: `worker-run` must
/// wrap the worker in this project even if the host registry changed since the request. Not part
/// of the sandbox's own environment.
pub const FORCED_PROJECT_ENV: &str = "JGT_SANDBOX_PROJECT";

/// Read-only sandbox identity, mounted at the root outside project and home mounts.
pub const SANDBOX_MARKER: &str = "/.jgt-team-dev-sandbox";

/// Host-owned sandbox hub endpoint for authenticated policy requests. It is mounted read-only
/// at the root so the sandbox cannot replace it through a writable project or home mount.
pub const SANDBOX_HUB_DIR: &str = "/.jgt-team-dev-sandbox-hub";
pub const SANDBOX_HUB_SOCKET: &str = "/.jgt-team-dev-sandbox-hub/hub.sock";
const SANDBOX_HUB_PROBE: &str = "/.jgt-team-dev-sandbox-socket-present";
const SANDBOX_HUB_PLACEHOLDER: &str = "/usr/bin/true";

const BWRAP_NAMESPACE_ARGS: [&str; 4] = [
    "--unshare-all",
    "--unshare-user",
    "--disable-userns",
    "--assert-userns-disabled",
];
const BWRAP_INSTALL_HINT: &str = "Install bubblewrap with `pacman -S bubblewrap` or `apt install bubblewrap`; this sandbox requires `--unshare-user`, `--disable-userns`, and `--assert-userns-disabled`.";

/// Inputs for building a bubblewrap command.
#[derive(Clone, Debug, Default)]
pub struct SandboxSpec {
    /// The team's project folder.
    pub project: PathBuf,
    /// Spec-builders read the project and return their draft to the host runner.
    pub project_read_only: bool,
    /// The empty tmpfs path exposed as `HOME`.
    pub home: PathBuf,
    /// Command and arguments to run after `--`.
    pub command: Vec<OsString>,
    /// Additional read-only paths, bound at the same path. Missing paths are skipped
    /// (`--ro-bind-try`). Empty by default.
    pub extra_read_only_mounts: Vec<PathBuf>,
    /// The host sandbox socket. Its dedicated parent directory is mounted read-only at
    /// [`SANDBOX_HUB_DIR`], so replacing the socket on hub restart remains visible.
    pub hub_socket: Option<PathBuf>,
    /// The private source for this launch's read-only session credential.
    pub session_credential: Option<PathBuf>,
    /// Read-only repository credential, present only for an independent Git worker.
    pub git_credential: Option<PathBuf>,
    /// Credential files `(source, target)`, bound read-only into the fake home. `team_spec` fills
    /// `source` with the team's private copy and `target` with the harness's path under the fake
    /// home; the real home is never a source. Missing sources are skipped (`--ro-bind-try`).
    pub credential_files: Vec<(PathBuf, PathBuf)>,
    /// Harness session state `(source, target)`, bound read-write into the fake home. `team_spec`
    /// fills `source` with a per-team folder under the data directory and `target` with the
    /// harness's session path under the fake home. Empty by default.
    pub session_state: Vec<(PathBuf, PathBuf)>,
    /// The host's real home directory. Extra mount sources that are, or contain, it are refused.
    /// `None` skips that check, but `/` is always refused.
    pub real_home: Option<PathBuf>,
    /// Explicit environment pairs besides `HOME`, which is set from `home`.
    /// Callers should include `PATH`, optional `LANG` and `TERM`, and only approved extras.
    /// The names double as the allowlist for [`SandboxLaunch::env`]: a launch value replaces the
    /// pair with the same name, and every other launch pair is dropped.
    pub allowed_env: Vec<(OsString, OsString)>,
}

/// A launch as the sandbox needs it: what to run, where, and its extra environment.
#[derive(Clone, Debug, Default)]
pub struct SandboxLaunch {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: Option<PathBuf>,
}

/// A launch already wrapped in `bwrap`, ready to execute.
#[derive(Clone, PartialEq, Eq)]
pub struct SandboxCommand {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    /// The origin token in the wrapped command's environment. Host-side code that registers the
    /// session on the harness's behalf sends it too; it is never displayed or stored on a session.
    pub token: String,
}

impl std::fmt::Debug for SandboxCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SandboxCommand").field("program", &self.program).finish_non_exhaustive()
    }
}

impl From<&LaunchPlan> for SandboxLaunch {
    fn from(plan: &LaunchPlan) -> Self {
        Self {
            program: plan.program.clone(),
            args: plan.args.clone(),
            env: plan.env.clone(),
            cwd: plan.cwd.clone(),
        }
    }
}

/// Whether `folder` belongs to a team that runs its sessions inside the sandbox. The type comes
/// from the host-side registry, with the one-time migration in `Team::team_type_in`; the project
/// config is never consulted once the project has an entry.
pub fn is_independent(folder: &Path) -> bool {
    is_independent_in(&paths::data_dir(), folder)
}

/// [`is_independent`] with the data directory passed in, so tests never read or write the host's
/// team registry.
pub fn is_independent_in(data_dir: &Path, folder: &Path) -> bool {
    try_is_independent_in(data_dir, folder).unwrap_or(true)
}

/// Resolves the independent mode for a host launch without hiding registry errors.
pub fn try_is_independent(folder: &Path) -> std::io::Result<bool> {
    try_is_independent_in(&paths::data_dir(), folder)
}

/// [`try_is_independent`] with a private data directory for tests.
pub fn try_is_independent_in(data_dir: &Path, folder: &Path) -> std::io::Result<bool> {
    Ok(Config::default().team.try_team_type_in(data_dir, folder)? == TeamType::Independent)
}

/// The sandbox spec for `folder`'s team when it is independent, or `None` for a default team.
///
/// `program` is the harness executable; `exe` is the jg-team-dev executable. The real home is
/// read from `$HOME` and becomes the fake home mounted inside the sandbox (with the team's
/// persistent harness session state mounted into it).
pub fn team_spec(
    config: &Config,
    folder: &Path,
    program: &Path,
    exe: &Path,
) -> Result<Option<SandboxSpec>, String> {
    if !try_is_independent(folder).map_err(|error| format!("resolving the team type: {error}"))? {
        return Ok(None);
    }
    let home = home_from_env()?;
    team_spec_with_home(config, folder, &home, program, exe)
}

/// [`team_spec`] with the real home passed in, so tests never depend on the host's `$HOME`.
pub fn team_spec_with_home(
    config: &Config,
    folder: &Path,
    real_home: &Path,
    program: &Path,
    exe: &Path,
) -> Result<Option<SandboxSpec>, String> {
    team_spec_with_paths(config, folder, real_home, &paths::data_dir(), program, exe, false)
}

/// [`team_spec_with_home`] with the data directory passed in, so tests never write to the host's
/// data directory either. `forced` builds the spec for a session whose origin token bound it to
/// this sandbox, even if the team registry no longer says independent.
fn team_spec_with_paths(
    _config: &Config,
    folder: &Path,
    real_home: &Path,
    data_dir: &Path,
    program: &Path,
    exe: &Path,
    forced: bool,
) -> Result<Option<SandboxSpec>, String> {
    if !forced
        && !try_is_independent_in(data_dir, folder)
            .map_err(|error| format!("resolving the team type: {error}"))?
    {
        return Ok(None);
    }

    // A worker's folder is its worktree; the mount is the team's project folder above it.
    let folder_text = folder.to_string_lossy();
    let project_folder = crate::team::project_folder(&folder_text);
    let project = validate_project(Path::new(project_folder), real_home)?;
    let real_home = real_home.canonicalize().map_err(|error| {
        format!(
            "could not resolve the real home directory {}: {error}",
            real_home.display()
        )
    })?;
    let data = data_dir.canonicalize().unwrap_or_else(|_| data_dir.to_path_buf());
    let socket = paths::socket_path();
    let socket = socket.canonicalize().unwrap_or(socket);
    let exposes_hub = |mount: &Path| {
        let source = mount.canonicalize().unwrap_or_else(|_| mount.to_path_buf());
        data.starts_with(&source) || socket.starts_with(&source)
            || source.starts_with(data.join("sandbox-tokens")) || source.starts_with(data.join("sandbox-bearers"))
    };
    if exposes_hub(&project) {
        return Err("the project mount would expose the hub data directory".into());
    }
    let credential_files = copy_credentials(&real_home, data_dir, &project)?;
    let session_state = session_state_mounts(data_dir, &project, &real_home)?;

    let mut extra_read_only_mounts = Vec::new();
    for program in [program, exe] {
        if let Some(dir) = program.parent() {
            push_read_only_dir(&mut extra_read_only_mounts, dir, &project);
        }
        // `claude` is often a symlink into another folder under the home directory.
        if let Some(dir) = program.canonicalize().ok().and_then(|path| path.parent().map(Path::to_path_buf)) {
            push_read_only_dir(&mut extra_read_only_mounts, &dir, &project);
        }
        if let Ok(real) = program.canonicalize() {
            if real.extension().is_some_and(|ext| ext == "js") {
                if let Some(package) = real.parent().and_then(Path::parent) {
                    push_read_only_dir(&mut extra_read_only_mounts, package, &project);
                }
            }
        }
    }
    if extra_read_only_mounts.iter().any(|mount| exposes_hub(mount)) {
        return Err("a tool mount would expose the hub data directory".into());
    }
    // The settings, MCP config and plugin that the session loads live outside the project.
    push_read_only_dir(&mut extra_read_only_mounts, &crate::team::files_dir_in(data_dir), &project);

    Ok(Some(SandboxSpec {
        project,
        home: real_home.clone(),
        // The host/default socket is not mounted: sandboxes get the hub's second listener, which
        // rejects every request that does not carry a launch token.
        hub_socket: Some(paths::sandbox_socket_path(data_dir)),
        extra_read_only_mounts,
        credential_files,
        session_state,
        real_home: Some(real_home),
        allowed_env: sandbox_env(program, exe, data_dir)?,
        ..SandboxSpec::default()
    }))
}

/// Harness credential files under the real home, copied into the team's private folder and mounted
/// at the same path under the fake home. Only single files belong here.
const CREDENTIAL_FILES: &[&str] = &[
    // Claude Code.
    ".claude/.credentials.json",
    // OpenCode.
    ".local/share/opencode/auth.json",
    // Antigravity (`agy`) keeps its OAuth login in this single file.
    ".gemini/antigravity-cli/antigravity-oauth-token",
    // Codex keeps its login in this single file (`--ignore-user-config` still reads it).
    ".codex/auth.json",
];

/// Copies the harness credentials that exist under `real_home` into a private per-team folder in
/// `data_dir`, and returns `(copy, fake-home target)` pairs for the sandbox.
///
/// The folder is created with mode 0700 and each copy with mode 0600, every time a session starts,
/// so a refreshed login is picked up. Missing files are skipped. Error messages name the
/// credential file but never include its contents.
fn copy_credentials(
    real_home: &Path,
    data_dir: &Path,
    project: &Path,
) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    let directory = credential_dir(data_dir, project);
    create_private_dir(&directory, "credentials")?;

    let mut files = Vec::new();
    for relative in CREDENTIAL_FILES {
        let relative = Path::new(relative);
        let source = real_home.join(relative);
        match fs::metadata(&source) {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(format!(
                    "could not inspect the credential file {}: {error}",
                    relative.display()
                ));
            }
        }
        let copy = directory.join(relative);
        copy_private_file(&source, &copy, relative)?;
        files.push((copy, real_home.join(relative)));
    }
    Ok(files)
}

/// The per-team credential folder: a stable name derived from the canonical project path.
fn credential_dir(data_dir: &Path, project: &Path) -> PathBuf {
    data_dir.join("credentials").join(team_key(project))
}

/// Harness session folders kept across sessions, relative to the state root and to the fake
/// home. Only what `--resume` needs: Claude Code's transcripts, OpenCode's session database,
/// Antigravity's conversation store, and Codex's session rollouts.
const SESSION_STATE_PATHS: &[(&str, &str)] = &[
    ("claude/projects", ".claude/projects"),
    ("opencode", ".local/share/opencode"),
    ("antigravity-cli", ".gemini/antigravity-cli"),
    ("codex/sessions", ".codex/sessions"),
];

/// The per-team session-state root: a stable name derived from the canonical project path, under
/// the data directory and outside the project.
fn session_state_dir(data_dir: &Path, project: &Path) -> PathBuf {
    data_dir.join("state").join(team_key(project))
}

/// Creates the per-team session-state folders (mode 0700) and returns `(source, fake-home target)`
/// pairs for the sandbox.
fn session_state_mounts(
    data_dir: &Path,
    project: &Path,
    real_home: &Path,
) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    let root = session_state_dir(data_dir, project);
    create_private_dir(&root, "session state")?;
    let mut mounts = Vec::new();
    for (relative, home_relative) in SESSION_STATE_PATHS {
        let dir = root.join(relative);
        create_private_dir(&dir, "session state")?;
        mounts.push((dir, real_home.join(home_relative)));
    }
    Ok(mounts)
}

/// A stable, file-name-safe name for the team's folders under the data directory.
pub fn team_key(project: &Path) -> String {
    let name = project
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "team".into());
    let name: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    format!("{name}-{:016x}", path_hash(project))
}

/// FNV-1a over the path bytes; stable across releases, unlike `DefaultHasher`.
fn path_hash(path: &Path) -> u64 {
    use std::os::unix::ffi::OsStrExt;

    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in path.as_os_str().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn create_private_dir(dir: &Path, what: &str) -> Result<(), String> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|error| {
            format!(
                "could not create the sandbox {what} folder {}: {error}",
                dir.display()
            )
        })?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|error| {
        format!(
            "could not restrict the sandbox {what} folder {}: {error}",
            dir.display()
        )
    })
}

fn copy_private_file(source: &Path, destination: &Path, relative: &Path) -> Result<(), String> {
    if let Some(parent) = destination.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .map_err(|error| {
                format!(
                    "could not create the folder for the credential copy {}: {error}",
                    relative.display()
                )
            })?;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).map_err(|error| {
            format!(
                "could not restrict the folder for the credential copy {}: {error}",
                relative.display()
            )
        })?;
    }

    let mut input = fs::File::open(source).map_err(|error| {
        format!(
            "could not read the credential file {}: {error}",
            relative.display()
        )
    })?;
    let mut output = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(destination)
        .map_err(|error| {
            format!(
                "could not write the credential copy of {}: {error}",
                relative.display()
            )
        })?;
    std::io::copy(&mut input, &mut output).map_err(|error| {
        format!(
            "could not copy the credential file {}: {error}",
            relative.display()
        )
    })?;
    fs::set_permissions(destination, fs::Permissions::from_mode(0o600)).map_err(|error| {
        format!(
            "could not restrict the credential copy of {}: {error}",
            relative.display()
        )
    })
}

/// Wraps `plan` in `bwrap` when `folder` belongs to an independent team, or returns `None` for a
/// default team. Checks bubblewrap first, so an unusable sandbox is reported instead of starting
/// the session outside it.
pub fn wrap_plan(plan: &LaunchPlan, config: &Config, folder: &Path) -> Result<Option<SandboxCommand>, String> {
    wrap_plan_in(plan, config, folder, &paths::data_dir())
}

/// [`wrap_plan`] with the data directory passed in, so tests never read or write the host's team
/// registry.
pub fn wrap_plan_in(
    plan: &LaunchPlan,
    config: &Config,
    folder: &Path,
    data_dir: &Path,
) -> Result<Option<SandboxCommand>, String> {
    wrap_plan_in_mode(plan, config, folder, data_dir, false, &current_exe()?)
}

/// Wraps a reconnect of a session whose origin token bound it to `project`. It is forced: the
/// session was launched inside that sandbox and must never come back unwrapped, even if the host
/// registry was changed since. Always returns a command.
pub fn wrap_plan_tagged(plan: &LaunchPlan, config: &Config, project: &Path) -> Result<SandboxCommand, String> {
    wrap_plan_tagged_in(plan, config, project, &paths::data_dir())
}

/// [`wrap_plan_tagged`] with the data directory passed in, so tests never write to the host's.
pub fn wrap_plan_tagged_in(
    plan: &LaunchPlan,
    config: &Config,
    project: &Path,
    data_dir: &Path,
) -> Result<SandboxCommand, String> {
    wrap_plan_tagged_from(plan, config, project, data_dir, &current_exe()?)
}

/// [`wrap_plan_tagged_in`] with the `jg-team-dev` executable passed in: the hub is a different
/// binary, so a reset it starts must mount the CLI (the one its settings and hooks call), not the
/// hub executable.
pub fn wrap_plan_tagged_from(
    plan: &LaunchPlan,
    config: &Config,
    project: &Path,
    data_dir: &Path,
    exe: &Path,
) -> Result<SandboxCommand, String> {
    let exe = exe.canonicalize().unwrap_or_else(|_| exe.to_path_buf());
    wrap_plan_in_mode(plan, config, project, data_dir, true, &exe)?
        .ok_or_else(|| "the sandboxed session could not be wrapped".to_string())
}

pub fn claude_executor_transcript(
    data_dir: &Path,
    project: &Path,
    thread: &str,
    terminal: bool,
    sandboxed: bool,
) -> Option<PathBuf> {
    if thread.is_empty() || !thread.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-') {
        return None;
    }
    let state = session_state_dir(data_dir, project);
    let projects = if !sandboxed {
        std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from)
            .unwrap_or_else(|| paths::home_dir().join(".claude"))
            .join("projects")
    } else if terminal {
        state.join("terminal/claude/projects")
    } else {
        state.join("claude/projects")
    };
    let session = format!("{thread}.jsonl");
    fs::read_dir(projects).into_iter().flatten().flatten()
        .map(|entry| entry.path().join(&session))
        .find(|path| path.is_file())
}

pub fn wrap_workspace_executor(
    plan: &LaunchPlan,
    config: &Config,
    project: &Path,
    data_dir: &Path,
    exe: &Path,
    token: &str,
    terminal: bool,
) -> Result<SandboxCommand, String> {
    let home = home_from_env()?;
    wrap_workspace_executor_with_home(plan, config, project, data_dir, exe, token, terminal, &home)
}

fn wrap_workspace_executor_with_home(
    plan: &LaunchPlan,
    config: &Config,
    project: &Path,
    data_dir: &Path,
    exe: &Path,
    token: &str,
    terminal: bool,
    home: &Path,
) -> Result<SandboxCommand, String> {
    let grant = crate::sandbox_token::launch(data_dir, token).ok_or("invalid executor grant")?;
    if grant.host || grant.executor_parent.is_none() || grant.project != project {
        return Err("executor grant does not belong to this workspace".into());
    }
    let mut spec = team_spec_with_paths(config, project, home, data_dir, &plan.program, exe, true)?
        .ok_or("could not isolate the workspace executor")?;
    let root = session_state_dir(data_dir, project);
    spec.session_state.retain(|(_, target)| {
        target.ends_with(".claude/projects") || target.ends_with(".codex/sessions")
    });
    if terminal {
        for (source, _) in &mut spec.session_state {
            let relative = source.strip_prefix(&root).map_err(|_| "invalid session state path")?;
            *source = root.join("terminal").join(relative);
            create_private_dir(source, "terminal session state")?;
        }
    }
    spec.allowed_env.retain(|(name, _)| ![ROLE_ENV, PARENT_ENV, TASK_ENV, SESSION_ENV].iter().any(|key| name == *key));
    spec.allowed_env.push(("JGT_TEAM_FILES_DIR".into(), crate::team::files_dir_in(data_dir).into_os_string()));
    spec.allowed_env.push((crate::sandbox_token::MOUNT_ENV.into(), "1".into()));
    let executor_env = [
        ROLE_ENV, crate::team::HARNESS_ENV, SESSION_ENV,
        "JGT_EXECUTOR_SESSION", "JGT_EXECUTOR_CONVERSATION", "JGT_EXECUTOR_TURN",
    ];
    for name in executor_env {
        spec.allowed_env.push((name.into(), OsString::new()));
    }
    spec.session_credential = Some(crate::sandbox_token::mount_source(data_dir, token)?);
    wrap(&SandboxLaunch::from(plan), &spec)
}

fn current_exe() -> Result<PathBuf, String> {
    let exe = std::env::current_exe()
        .map_err(|error| format!("locating the jg-team-dev executable: {error}"))?;
    Ok(exe.canonicalize().unwrap_or(exe))
}

fn wrap_plan_in_mode(
    plan: &LaunchPlan,
    config: &Config,
    folder: &Path,
    data_dir: &Path,
    forced: bool,
    exe: &Path,
) -> Result<Option<SandboxCommand>, String> {
    if !forced
        && !try_is_independent_in(data_dir, folder)
            .map_err(|error| format!("resolving the team type: {error}"))?
    {
        return Ok(None);
    }
    let home = home_from_env()?;
    let Some(mut spec) =
        team_spec_with_paths(config, folder, &home, data_dir, &plan.program, exe, forced)?
    else {
        // The registry said independent a moment ago; never fall back to an unwrapped launch.
        return Err(format!(
            "refusing to start {}: the team type changed while preparing its sandbox",
            plan.program.display()
        ));
    };

    // Every sandboxed launch gets its own origin token. The harness's register call sends it and
    // the hub tags the session with this project; the sandbox cannot read another team's token.
    let setting = |key: &str| {
        plan.env
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, v)| v.as_str())
    };
    // The Codex coordinator is a JG Team supervisor which locates Codex after entering
    // the sandbox. Mount the host-resolved executable and its npm package, if any.
    if plan.args.first().is_some_and(|arg| arg == "codex-coordinator") {
        let codex = crate::launch::find_program("codex", config.commands.codex.as_deref())?;
        spec.allowed_env.push(("JGT_CODEX_PROGRAM".into(), codex.as_os_str().to_os_string()));
        if let Some(dir) = codex.parent() {
            push_read_only_dir(&mut spec.extra_read_only_mounts, dir, &spec.project);
            let path = spec.allowed_env.iter_mut().find(|(key, _)| key == "PATH").ok_or("sandbox PATH missing")?;
            let mut dirs: Vec<_> = std::env::split_paths(&path.1).collect();
            dirs.push(dir.to_path_buf());
            path.1 = std::env::join_paths(dirs).map_err(|e| e.to_string())?;
        }
        if let Ok(real) = codex.canonicalize() {
            if let Some(dir) = real.parent() {
                let package = if real.extension().is_some_and(|ext| ext == "js") {
                    dir.parent().unwrap_or(dir)
                } else { dir };
                push_read_only_dir(&mut spec.extra_read_only_mounts, package, &spec.project);
            }
        }
        let data = data_dir.canonicalize().unwrap_or_else(|_| data_dir.to_path_buf());
        let socket = paths::socket_path();
        if spec.extra_read_only_mounts.iter().any(|mount| {
            let source = mount.canonicalize().unwrap_or_else(|_| mount.clone());
            data.starts_with(&source) || socket.starts_with(&source)
                || source.starts_with(data.join("sandbox-tokens"))
                || source.starts_with(data.join("sandbox-bearers"))
        }) {
            return Err("a tool mount would expose the hub data directory".into());
        }
    }
    spec.allowed_env.push(("JGT_TEAM_FILES_DIR".into(), crate::team::files_dir_in(data_dir).into_os_string()));
    let token = if let Some(token) = setting(crate::sandbox_token::ENV) {
        let launch =
            crate::sandbox_token::launch(data_dir, token).ok_or("invalid worker launch")?;
        if launch.project != spec.project {
            return Err("worker launch project changed".into());
        }
        token.to_owned()
    } else {
        let role = setting(crate::team::ROLE_ENV);
        if role == Some("reviewer") {
            return Err("reviewer requires a fresh authorized launch".into());
        }
        let resume = setting(crate::sandbox_token::RESUME_ENV);
        crate::sandbox_token::issue_launch_for_harness(
            data_dir,
            &spec.project,
            role,
            setting(crate::team::PARENT_ENV),
            resume.or(setting(crate::team::SESSION_ENV)),
            resume.is_some(),
            setting(crate::team::HARNESS_ENV).and_then(|v| v.parse().ok()).unwrap_or(crate::Harness::ClaudeCode),
        )?
        .0
    };
    spec.session_credential = Some(crate::sandbox_token::mount_source(data_dir, &token)?);
    spec.allowed_env
        .push((crate::sandbox_token::MOUNT_ENV.into(), "1".into()));

    let mut launch = SandboxLaunch::from(plan);
    if setting(crate::team::ROLE_ENV) == Some(crate::team::SPEC_BUILDER) {
        spec.project_read_only = true;
        if setting(crate::team::HARNESS_ENV) == Some("codex") {
            crate::harness::codex::use_outer_spec_builder_sandbox(&mut launch.args)?;
        }
    }
    if setting(crate::team::ROLE_ENV) == Some("git-coder") {
        let target = Path::new(crate::git_credentials::MOUNT);
        if target.starts_with(&spec.project) || target.starts_with(&spec.home)
            || spec.extra_read_only_mounts.iter().any(|p| target.starts_with(p))
        { return Err("sandbox mounts overlap the reserved Git credential path".into()); }
        let (source, identity) = crate::git_credentials::source(data_dir, &spec.project)
            .map_err(|e| format!("independent Git worker requires host gh or glab authentication: {e}"))?;
        spec.git_credential = Some(source);
        let provider = match identity.provider() {
            crate::repository_identity::RepositoryProvider::GitHub => "github",
            crate::repository_identity::RepositoryProvider::GitLab => "gitlab",
        };
        let mut args = vec!["scoped-git-run".into(), "--host".into(), identity.hostname().into(), "--repository".into(), identity.repository().into(), "--provider".into(), provider.into(), "--".into(), launch.program.to_string_lossy().into_owned()];
        args.extend(launch.args);
        launch.program = exe.to_path_buf();
        launch.args = args;
    }
    launch
        .env
        .retain(|(name, _)| name != crate::sandbox_token::ENV);
    for (name, _) in &launch.env {
        let name = OsString::from(name);
        if name != OsStr::new("HOME")
            && !spec.allowed_env.iter().any(|(allowed, _)| allowed == &name)
        {
            spec.allowed_env.push((name, OsString::new()));
        }
    }

    let mut wrapped = wrap(&launch, &spec)?;
    wrapped.token = token;
    check()?;
    Ok(Some(wrapped))
}

fn home_from_env() -> Result<PathBuf, String> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_absolute() && home != Path::new("/"))
        .ok_or_else(|| "the independent team sandbox needs an absolute `$HOME`".to_string())
}

/// The fixed `PATH`, `LANG`/`TERM` when set, and the hub/role variables a session receives.
fn sandbox_env(program: &Path, exe: &Path, data_dir: &Path) -> Result<Vec<(OsString, OsString)>, String> {
    let mut env = vec![(OsString::from("PATH"), sandbox_path(program, exe)?)];
    for name in ["LANG", "TERM"] {
        if let Some(value) = std::env::var_os(name) {
            env.push((OsString::from(name), value));
        }
    }
    // `wrap` replaces these allowlisted names with the values the session plan carries.
    for name in [ROLE_ENV, PARENT_ENV, TASK_ENV, SESSION_ENV] {
        env.push((OsString::from(name), std::env::var_os(name).unwrap_or_default()));
    }
    env.push((
        OsString::from("JGT_SOCKET"),
        OsString::from(SANDBOX_HUB_SOCKET),
    ));
    Ok(env)
}

fn sandbox_path(program: &Path, exe: &Path) -> Result<OsString, String> {
    let mut dirs = Vec::new();
    // Keep the CLI paired with the hub that launched this sandbox, including package previews.
    for dir in exe.parent().into_iter().chain([Path::new("/usr/bin"), Path::new("/bin")]).chain(program.parent()) {
        if !dirs.iter().any(|existing| existing == dir) {
            dirs.push(dir.to_path_buf());
        }
    }
    std::env::join_paths(dirs).map_err(|error| format!("building the sandbox PATH: {error}"))
}

#[cfg(test)]
#[test]
fn preview_cli_precedes_system_install_in_sandbox_path() {
    let preview = Path::new("/preview/usr/bin/jg-team-dev");
    let path = sandbox_path(Path::new("/harness/bin/codex"), preview).unwrap();
    assert_eq!(std::env::split_paths(&path).collect::<Vec<_>>(), [
        PathBuf::from("/preview/usr/bin"), PathBuf::from("/usr/bin"),
        PathBuf::from("/bin"), PathBuf::from("/harness/bin"),
    ]);
}

/// Adds `dir` and, when it is a symlink, its target unless already covered by the sandbox.
fn push_read_only_dir(mounts: &mut Vec<PathBuf>, dir: &Path, project: &Path) {
    if !dir
        .components()
        .any(|component| component == std::path::Component::ParentDir)
    {
        add_read_only_dir(mounts, dir, project);
    }
    if let Ok(target) = dir.canonicalize() {
        add_read_only_dir(mounts, &target, project);
    }
}

fn add_read_only_dir(mounts: &mut Vec<PathBuf>, dir: &Path, project: &Path) {
    let system_dir = ["/usr", "/bin", "/lib", "/lib64", "/sbin"]
        .iter()
        .any(|root| dir.starts_with(root));
    if dir == Path::new("/")
        || dir.starts_with(project)
        || system_dir
        || mounts.iter().any(|mount| mount == dir)
    {
        return;
    }
    mounts.push(dir.to_path_buf());
}

/// Wraps `launch` in a `bwrap` command built from `spec`.
///
/// Pure: nothing is read or written. Missing optional mounts are left to `--*-try` so bubblewrap
/// skips them; the trusted policy socket is required when provided. Extra mount sources that
/// would expose the real home or `/` are refused.
pub fn wrap(launch: &SandboxLaunch, spec: &SandboxSpec) -> Result<SandboxCommand, String> {
    validate_mounts(spec)?;

    let mut sandbox = spec.clone();
    // `build_args` ends in `--`; the launch is appended after it.
    sandbox.command.clear();
    sandbox.allowed_env = launch_env(launch, spec);

    let mut args = launch_args(&sandbox)?;
    if let Some(cwd) = &launch.cwd {
        replace_chdir(&mut args, cwd)?;
    }
    args.push(launch.program.as_os_str().to_os_string());
    args.extend(launch.args.iter().map(OsString::from));

    Ok(SandboxCommand {
        program: PathBuf::from("bwrap"),
        args,
        token: String::new(),
    })
}

/// Ensures a read-write project mount cannot expose the real home directory.
/// Returns the canonical project path after validating its `.team` directory.
pub fn validate_project(project: &Path, real_home: &Path) -> Result<PathBuf, String> {
    let project = std::fs::canonicalize(project).map_err(|error| {
        format!(
            "could not resolve project folder {}: {error}",
            project.display()
        )
    })?;
    let real_home = std::fs::canonicalize(real_home).map_err(|error| {
        format!(
            "could not resolve the real home directory {}: {error}",
            real_home.display()
        )
    })?;

    if project == Path::new("/") {
        return Err("project folder resolves to `/` and cannot be sandboxed".into());
    }
    if project == real_home {
        return Err(format!(
            "project folder {} must not be the real home directory",
            project.display()
        ));
    }
    if real_home.starts_with(&project) {
        return Err(format!(
            "project folder {} must not contain the real home directory {}",
            project.display(),
            real_home.display()
        ));
    }

    validate_team_dir(&project)?;
    Ok(project)
}

fn validate_team_dir(project: &Path) -> Result<(), String> {
    let team_dir = project.join(".team");
    let metadata = match std::fs::symlink_metadata(&team_dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "could not inspect project .team path {}: {error}",
                team_dir.display()
            ));
        }
    };

    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        return Err(format!(
            "project .team path {} must be a real directory directly inside canonical project {}, not a symlink",
            team_dir.display(),
            project.display()
        ));
    }
    if !file_type.is_dir() {
        return Err(format!(
            "project .team path {} must be a real directory directly inside canonical project {}",
            team_dir.display(),
            project.display()
        ));
    }

    Ok(())
}

/// Validates mount sources and keeps writable mounts away from the sandbox identity.
pub fn validate_mounts(spec: &SandboxSpec) -> Result<(), String> {
    if spec.project_read_only && spec.session_state.iter().any(|(_, target)|
        target.starts_with(&spec.project) || spec.project.starts_with(target)) {
        return Err("session state overlaps the read-only planning project".into());
    }
    for target in [&spec.project, &spec.home] {
        validate_marker_target(target)?;
        validate_hub_socket_target(target)?;
    }
    for source in spec
        .extra_read_only_mounts
        .iter()
        .chain(spec.hub_socket.iter())
    {
        validate_mount_source(source, spec.real_home.as_deref())?;
    }
    for target in &spec.extra_read_only_mounts {
        validate_hub_socket_target(target)?;
    }
    if let Some(socket) = &spec.hub_socket {
        let parent = socket.parent().ok_or("sandbox hub socket has no parent")?;
        validate_mount_source(parent, spec.real_home.as_deref())?;
        if let Ok(metadata) = fs::symlink_metadata(parent) {
            if !metadata.file_type().is_dir() {
                return Err("sandbox hub directory must be a real directory".into());
            }
            let resolved = parent.canonicalize().map_err(|e| format!("resolving sandbox hub directory: {e}"))?;
            validate_mount_source(&resolved, spec.real_home.as_deref())?;
        }
        validate_marker_target(socket)?;
        validate_hub_socket_target(socket)?;
    }
    for (source, target) in spec.session_state.iter().chain(&spec.credential_files) {
        validate_mount_source(source, spec.real_home.as_deref())?;
        validate_marker_target(target)?;
        validate_hub_socket_target(target)?;
        if !target.starts_with(&spec.home) {
            return Err(format!(
                "sandbox mount target {} must be inside the fake home {}",
                target.display(),
                spec.home.display()
            ));
        }
    }
    Ok(())
}

fn validate_hub_socket_target(target: &Path) -> Result<(), String> {
    let socket = Path::new(SANDBOX_HUB_DIR);
    if socket.starts_with(target) || target.starts_with(socket) {
        return Err(format!(
            "sandbox mount target {} overlaps the reserved sandbox hub socket",
            target.display()
        ));
    }
    Ok(())
}

fn validate_marker_target(target: &Path) -> Result<(), String> {
    if !target.is_absolute()
        || target
            .components()
            .any(|component| component == std::path::Component::ParentDir)
    {
        return Err(format!(
            "sandbox mount target {} must be absolute and contain no `..`",
            target.display()
        ));
    }
    let marker = Path::new(SANDBOX_MARKER);
    if marker.starts_with(target) || target.starts_with(marker) {
        return Err(format!(
            "sandbox mount target {} overlaps the reserved sandbox marker",
            target.display()
        ));
    }
    Ok(())
}

/// Refuses a mount source that would expose the real home directory or the whole filesystem.
fn validate_mount_source(source: &Path, real_home: Option<&Path>) -> Result<(), String> {
    if source == Path::new("/") {
        return Err("refusing to mount `/` into the sandbox".to_string());
    }
    // Do not let `..` spell a path around the checks below.
    if source
        .components()
        .any(|component| component == std::path::Component::ParentDir)
    {
        return Err(format!(
            "refusing to mount {}: `..` components are not allowed",
            source.display()
        ));
    }
    if let Some(home) = real_home
        && (source == home || home.starts_with(source))
    {
        return Err(format!(
            "refusing to mount {}, which is or contains the real home directory {}",
            source.display(),
            home.display()
        ));
    }
    Ok(())
}

/// The environment to pass inside: the spec's pairs, with allowlisted launch values on top.
fn launch_env(launch: &SandboxLaunch, spec: &SandboxSpec) -> Vec<(OsString, OsString)> {
    let mut env = spec.allowed_env.clone();
    for (name, value) in &launch.env {
        let name = OsString::from(name);
        if name == OsStr::new("HOME") {
            continue;
        }
        let Some((_, allowed_value)) = env.iter_mut().find(|(allowed, _)| allowed == &name) else {
            continue;
        };
        *allowed_value = OsString::from(value);
    }
    env
}

fn replace_chdir(args: &mut [OsString], cwd: &Path) -> Result<(), String> {
    let chdir = args
        .iter()
        .position(|arg| arg == "--chdir")
        .ok_or("the sandbox arguments have no --chdir")?;
    let value = args
        .get_mut(chdir + 1)
        .ok_or("the sandbox --chdir has no value")?;
    *value = cwd.as_os_str().to_os_string();
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Isolation {
    Independent,
    Docker,
}

impl Isolation {
    fn current() -> Result<Self, String> {
        let mode = std::env::var_os("JGT_CONTAINER_MODE");
        Self::select(mode.as_deref(), Path::new("/.dockerenv").is_file())
    }

    fn select(mode: Option<&OsStr>, docker: bool) -> Result<Self, String> {
        match mode {
            None => Ok(Self::Independent),
            Some(value) if value == "1" && docker => Ok(Self::Docker),
            Some(value) if value == "1" => Err("JGT_CONTAINER_MODE=1 requires Docker (/.dockerenv)".into()),
            _ => Err("unset JGT_CONTAINER_MODE for Independent mode or set it to 1 inside Docker".into()),
        }
    }

    fn namespaces(self) -> &'static [&'static str] {
        match self {
            Self::Independent => &BWRAP_NAMESPACE_ARGS,
            // Docker protects /proc/sys. Bubblewrap cannot change the nested
            // user namespace limit here. Trust the outer container boundary.
            Self::Docker => &["--unshare-all", "--unshare-user"],
        }
    }
}

/// Resolve the runtime policy for both direct commands and agent launches.
pub fn launch_args(spec: &SandboxSpec) -> Result<Vec<OsString>, String> {
    Ok(build_args_for(spec, Isolation::current()?))
}

/// Build the default Independent sandbox without consulting process state.
pub fn build_args(spec: &SandboxSpec) -> Vec<OsString> {
    build_args_for(spec, Isolation::Independent)
}

fn build_args_for(spec: &SandboxSpec, isolation: Isolation) -> Vec<OsString> {
    let mut args: Vec<_> = isolation.namespaces().iter().map(OsString::from).collect();
    args.extend(["--share-net", "--die-with-parent"].into_iter().map(OsString::from));

    push_mount(&mut args, "--ro-bind", "/usr", "/usr");
    args.extend(
        [
            "--symlink",
            "usr/bin",
            "/bin",
            "--symlink",
            "usr/lib",
            "/lib",
            // Preserve the host ELF loader path. On Ubuntu it lives outside /usr/lib.
            "--ro-bind-try",
            "/lib64",
            "/lib64",
            "--symlink",
            "usr/sbin",
            "/sbin",
        ]
        .into_iter()
        .map(OsString::from),
    );
    push_mount(
        &mut args,
        "--ro-bind",
        "/etc/resolv.conf",
        "/etc/resolv.conf",
    );
    push_mount(&mut args, "--ro-bind", "/etc/ssl", "/etc/ssl");
    push_mount(
        &mut args,
        "--ro-bind-try",
        "/etc/ca-certificates",
        "/etc/ca-certificates",
    );
    push_mount(&mut args, "--ro-bind", "/etc/passwd", "/etc/passwd");
    push_mount(&mut args, "--ro-bind", "/etc/group", "/etc/group");

    match isolation {
        Isolation::Independent => args.extend(["--proc".into(), "/proc".into()]),
        Isolation::Docker => push_mount(&mut args, "--ro-bind", "/proc", "/proc"),
    }
    args.extend(["--dev".into(), "/dev".into()]);
    args.extend(["--tmpfs".into(), "/tmp".into()]);
    args.extend(["--tmpfs".into(), spec.home.as_os_str().to_os_string()]);

    let project = spec.project.as_os_str();
    let project_mount = if spec.project_read_only { "--ro-bind" } else { "--bind" };
    push_mount(&mut args, project_mount, project, project);

    for (source, target) in &spec.session_state {
        push_mount(
            &mut args,
            "--bind",
            source.as_os_str(),
            target.as_os_str(),
        );
    }

    for path in &spec.extra_read_only_mounts {
        push_mount(
            &mut args,
            "--ro-bind-try",
            path.as_os_str(),
            path.as_os_str(),
        );
    }
    if let Some(socket) = &spec.hub_socket {
        let parent = socket.parent().unwrap_or_else(|| Path::new("/"));
        push_mount(&mut args, "--ro-bind", parent.as_os_str(), SANDBOX_HUB_DIR);
        // Require the socket to exist at launch without using this inode for communication.
        push_mount(&mut args, "--ro-bind", socket.as_os_str(), SANDBOX_HUB_PROBE);
    } else {
        // A read-only directory prevents a sandbox-local server from forging this endpoint.
        push_mount(&mut args, "--ro-bind", "/usr/bin", SANDBOX_HUB_DIR);
    }
    if let Some(source) = &spec.session_credential {
        push_mount(&mut args, "--ro-bind", source.as_os_str(), OsStr::new(crate::sandbox_token::MOUNT));
    }
    if let Some(source) = &spec.git_credential {
        push_mount(&mut args, "--ro-bind", source.as_os_str(), OsStr::new(crate::git_credentials::MOUNT));
    }
    for (source, target) in &spec.credential_files {
        push_mount(
            &mut args,
            "--ro-bind-try",
            source.as_os_str(),
            target.as_os_str(),
        );
    }

    // The public `true` executable is already visible read-only. Mount it at the filesystem root
    // so no writable project or home ancestor can be renamed to hide or replace the marker.
    push_mount(
        &mut args,
        "--ro-bind",
        SANDBOX_HUB_PLACEHOLDER,
        SANDBOX_MARKER,
    );

    args.extend(["--chdir".into(), project.to_os_string()]);
    args.push("--clearenv".into());
    push_setenv(&mut args, OsStr::new("HOME"), spec.home.as_os_str());
    for (name, value) in &spec.allowed_env {
        push_setenv(&mut args, name, value);
    }
    args.push("--".into());
    args.extend(spec.command.iter().cloned());
    args
}

/// Probe the selected policy. A failed Independent launch never retries in Docker mode.
pub fn check() -> Result<(), String> {
    check_with_bwrap(OsStr::new("bwrap"), Isolation::current()?)
}

fn check_with_bwrap(bwrap: &OsStr, isolation: Isolation) -> Result<(), String> {
    let mut command = Command::new(bwrap);
    command.args(isolation.namespaces()).args(["--ro-bind", "/", "/"]);
    if isolation == Isolation::Docker {
        command.args(["--ro-bind", "/proc", "/proc"]);
    }
    let output = command.arg("true")
        .output()
        .map_err(|error| {
            let reason = if error.kind() == std::io::ErrorKind::NotFound {
                "bwrap was not found on PATH".to_string()
            } else {
                format!("could not run bwrap: {error}")
            };
            format!("{reason}. {BWRAP_INSTALL_HINT}")
        })?;

    if output.status.success() {
        return Ok(());
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = stderr.trim();
    let reason = if detail.is_empty() {
        format!("the namespace check exited with {}", output.status)
    } else {
        detail.to_string()
    };
    if isolation == Isolation::Docker {
        return Err(format!("bubblewrap Docker namespace check failed: {reason}"));
    }
    Err(format!(
        "bubblewrap cannot enforce the required sandbox namespace restriction: {reason}. {BWRAP_INSTALL_HINT}"
    ))
}

fn push_mount(
    args: &mut Vec<OsString>,
    mode: &str,
    source: impl AsRef<OsStr>,
    destination: impl AsRef<OsStr>,
) {
    args.push(mode.into());
    args.push(source.as_ref().to_os_string());
    args.push(destination.as_ref().to_os_string());
}

fn push_setenv(args: &mut Vec<OsString>, name: &OsStr, value: &OsStr) {
    args.push("--setenv".into());
    args.push(name.to_os_string());
    args.push(value.to_os_string());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::PermissionsExt,
        sync::atomic::{AtomicU64, Ordering},
    };

    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "jgt-sandbox-{}-{}",
                std::process::id(),
                NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn workspace_executor_mounts_only_its_own_grant_and_conversation_state() {
        use crate::sandbox_token;

        let temp = TempDir::new();
        let project = temp.0.join("project");
        let data = temp.0.join("data");
        let home = temp.0.join("home");
        let tools = temp.0.join("tools");
        for directory in [&project, &home, &tools] {
            fs::create_dir_all(directory).unwrap();
        }
        for harness in [crate::Harness::ClaudeCode, crate::Harness::Codex] {
            let (parent_token, parent) = sandbox_token::issue_workspace_supervisor(
                &data, &project, "workspace-session", false, harness, true,
            ).unwrap();
            assert!(sandbox_token::mount_source(&data, &parent_token).is_err());
            let (token, grant) = sandbox_token::issue_conversation_executor(&data, &parent, "workspace-session").unwrap();
            let plan = LaunchPlan {
                program: tools.join(harness.as_str()),
                args: vec![],
                cwd: Some(project.clone()),
                path_prepend: None,
                wait: true,
                log: None,
                env: vec![
                    (sandbox_token::ENV.into(), parent_token.clone()),
                    (sandbox_token::HOST_ENV.into(), parent_token.clone()),
                    (sandbox_token::EXECUTOR_ENV.into(), parent_token.clone()),
                ],
                env_remove: vec![],
            };
            let wrapped = wrap_workspace_executor_with_home(
                &plan, &Config::default(), &project, &data, &tools.join("jg-team-dev"), &token, true, &home,
            ).unwrap();
            let source = data.join("sandbox-bearers").join(grant.id);
            assert!(has_mount(&wrapped.args, "--ro-bind", &source, Path::new(sandbox_token::MOUNT)));
            assert!(wrapped.args.iter().all(|arg| arg.to_string_lossy() != parent_token));
            let state = session_state_dir(&data, &project).join("terminal");
            assert!(has_mount(&wrapped.args, "--bind", &state.join("claude/projects"), &home.join(".claude/projects")));
            assert!(has_mount(&wrapped.args, "--bind", &state.join("codex/sessions"), &home.join(".codex/sessions")));
        }
    }

    fn spec(root: &Path) -> SandboxSpec {
        SandboxSpec {
            project: root.join("project"),
            project_read_only: false,
            home: root.join("home"),
            command: vec!["sh".into(), "arg with spaces".into()],
            extra_read_only_mounts: vec![root.join("toolchain")],
            hub_socket: Some(root.join("sandbox-hub/hub.sock")),
            session_credential: None,
            git_credential: None,
            credential_files: vec![(
                root.join("credential.json"),
                root.join("home/.claude/.credentials.json"),
            )],
            session_state: vec![(root.join("state/claude/projects"), root.join("home/.claude/projects"))],
            real_home: Some(root.join("real-home")),
            allowed_env: vec![
                ("PATH".into(), "/usr/bin:/bin".into()),
                ("LANG".into(), "C.UTF-8".into()),
                ("TERM".into(), "xterm-256color".into()),
                ("JG_EXTRA".into(), "explicit-value".into()),
            ],
        }
    }

    #[test]
    fn scoped_git_mount_is_absent_unless_explicitly_requested() {
        let root = Path::new("/tmp/jgt-git-mount-test");
        let mut sandbox = spec(root);
        assert!(!build_args(&sandbox).iter().any(|a| a == crate::git_credentials::MOUNT));
        sandbox.git_credential = Some(root.join("git-token"));
        let args = build_args(&sandbox);
        assert!(args.windows(3).any(|w| w[0] == "--ro-bind" && w[1] == root.join("git-token").as_os_str() && w[2] == crate::git_credentials::MOUNT));
    }

    fn launch(root: &Path) -> SandboxLaunch {
        SandboxLaunch {
            program: root.join("bin/claude"),
            args: vec!["--resume".into(), "session".into()],
            env: vec![],
            cwd: Some(root.join("project")),
        }
    }

    fn write_script(path: &Path, contents: &str) {
        std::fs::write(path, contents).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn rejects_project_equal_to_real_home() {
        let temp = TempDir::new();

        let error = validate_project(&temp.0, &temp.0).unwrap_err();

        assert!(error.contains("real home directory"), "{error}");
    }

    #[test]
    fn rejects_project_that_contains_real_home() {
        let temp = TempDir::new();
        let home = temp.0.join("home");
        std::fs::create_dir_all(&home).unwrap();

        let error = validate_project(&temp.0, &home).unwrap_err();

        assert!(error.contains("contain the real home directory"), "{error}");
    }

    #[test]
    fn rejects_project_that_resolves_to_root() {
        let temp = TempDir::new();

        let error = validate_project(Path::new("/"), &temp.0).unwrap_err();

        assert!(error.contains("resolves to `/`"), "{error}");
    }

    #[test]
    fn allows_projects_inside_or_outside_real_home() {
        let temp = TempDir::new();
        let home = temp.0.join("home");
        let inside_home = home.join("project");
        let outside_home = temp.0.join("outside");
        std::fs::create_dir_all(&inside_home).unwrap();
        std::fs::create_dir_all(&outside_home).unwrap();

        validate_project(&inside_home, &home).unwrap();
        validate_project(&outside_home, &home).unwrap();
    }

    #[test]
    fn rejects_team_symlink_to_outside_project() {
        let temp = TempDir::new();
        let project = temp.0.join("project");
        let home = temp.0.join("home");
        let outside = temp.0.join("outside");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, project.join(".team")).unwrap();

        let error = validate_project(&project, &home).unwrap_err();

        assert!(error.contains(".team"), "{error}");
        assert!(error.contains("symlink"), "{error}");
    }

    #[test]
    fn builds_mounts_and_environment_in_design_order() {
        let temp = TempDir::new();
        let spec = spec(&temp.0);
        let project = spec.project.as_os_str().to_os_string();
        let home = spec.home.as_os_str().to_os_string();
        let extra = spec.extra_read_only_mounts[0].as_os_str().to_os_string();
        let socket = spec.hub_socket.as_ref().unwrap().as_os_str().to_os_string();
        let (state, state_target) = &spec.session_state[0];
        let state = state.as_os_str().to_os_string();
        let state_target = state_target.as_os_str().to_os_string();
        let (credential, credential_target) = &spec.credential_files[0];
        let credential = credential.as_os_str().to_os_string();
        let credential_target = credential_target.as_os_str().to_os_string();

        let expected = vec![
            "--unshare-all".into(),
            "--unshare-user".into(),
            "--disable-userns".into(),
            "--assert-userns-disabled".into(),
            "--share-net".into(),
            "--die-with-parent".into(),
            "--ro-bind".into(),
            "/usr".into(),
            "/usr".into(),
            "--symlink".into(),
            "usr/bin".into(),
            "/bin".into(),
            "--symlink".into(),
            "usr/lib".into(),
            "/lib".into(),
            "--ro-bind-try".into(),
            "/lib64".into(),
            "/lib64".into(),
            "--symlink".into(),
            "usr/sbin".into(),
            "/sbin".into(),
            "--ro-bind".into(),
            "/etc/resolv.conf".into(),
            "/etc/resolv.conf".into(),
            "--ro-bind".into(),
            "/etc/ssl".into(),
            "/etc/ssl".into(),
            "--ro-bind-try".into(),
            "/etc/ca-certificates".into(),
            "/etc/ca-certificates".into(),
            "--ro-bind".into(),
            "/etc/passwd".into(),
            "/etc/passwd".into(),
            "--ro-bind".into(),
            "/etc/group".into(),
            "/etc/group".into(),
            "--proc".into(),
            "/proc".into(),
            "--dev".into(),
            "/dev".into(),
            "--tmpfs".into(),
            "/tmp".into(),
            "--tmpfs".into(),
            home.clone(),
            "--bind".into(),
            project.clone(),
            project.clone(),
            "--bind".into(),
            state,
            state_target,
            "--ro-bind-try".into(),
            extra.clone(),
            extra,
            "--ro-bind".into(),
            Path::new(&socket).parent().unwrap().as_os_str().to_os_string(),
            SANDBOX_HUB_DIR.into(),
            "--ro-bind".into(),
            socket.clone(),
            SANDBOX_HUB_PROBE.into(),
            "--ro-bind-try".into(),
            credential,
            credential_target,
            "--ro-bind".into(),
            SANDBOX_HUB_PLACEHOLDER.into(),
            SANDBOX_MARKER.into(),
            "--chdir".into(),
            project,
            "--clearenv".into(),
            "--setenv".into(),
            "HOME".into(),
            home,
            "--setenv".into(),
            "PATH".into(),
            "/usr/bin:/bin".into(),
            "--setenv".into(),
            "LANG".into(),
            "C.UTF-8".into(),
            "--setenv".into(),
            "TERM".into(),
            "xterm-256color".into(),
            "--setenv".into(),
            "JG_EXTRA".into(),
            "explicit-value".into(),
            "--".into(),
            "sh".into(),
            "arg with spaces".into(),
        ];
        assert_eq!(build_args(&spec), expected);
    }

    #[test]
    fn docker_requires_explicit_opt_in_and_container_marker() {
        let enabled = Some(OsStr::new("1"));
        assert_eq!(Isolation::select(None, true).unwrap(), Isolation::Independent);
        assert_eq!(Isolation::select(None, false).unwrap(), Isolation::Independent);
        assert_eq!(Isolation::select(enabled, true).unwrap(), Isolation::Docker);
        assert!(Isolation::select(enabled, false).is_err());
        assert!(Isolation::select(Some(OsStr::new("yes")), true).is_err());
    }

    #[test]
    fn docker_keeps_project_and_credential_mounts_and_uses_read_only_proc() {
        let spec = SandboxSpec {
            project: "/workspace/font/demo".into(),
            project_read_only: true,
            session_credential: Some("/tmp/credential".into()),
            ..SandboxSpec::default()
        };
        let args = build_args_for(&spec, Isolation::Docker);
        assert!(args.windows(3).any(|w| w == ["--ro-bind", "/proc", "/proc"]));
        assert!(args.windows(3).any(|w| w == ["--ro-bind", "/workspace/font/demo", "/workspace/font/demo"]));
        assert!(args.windows(3).any(|w| w == ["--ro-bind", "/tmp/credential", crate::sandbox_token::MOUNT]));
        for omitted in ["--disable-userns", "--assert-userns-disabled", "--proc"] {
            assert!(!args.iter().any(|arg| arg == omitted));
            assert!(build_args(&spec).iter().any(|arg| arg == omitted));
        }
    }

    #[test]
    fn check_fails_closed_when_bubblewrap_cannot_disable_nested_user_namespaces() {
        let temp = TempDir::new();
        let unsupported = temp.0.join("unsupported-bwrap");
        write_script(
            &unsupported,
            r#"#!/bin/sh
state=0
for arg in "$@"; do
  case "$arg" in
    --unshare-user)
      [ "$state" -eq 0 ] || exit 3
      state=1
      ;;
    --disable-userns)
      [ "$state" -eq 1 ] || exit 3
      state=2
      ;;
    --assert-userns-disabled)
      [ "$state" -eq 2 ] || exit 3
      echo 'unrecognized option --assert-userns-disabled' >&2
      exit 2
      ;;
  esac
done
exit 4
"#,
        );

        let error = check_with_bwrap(unsupported.as_os_str(), Isolation::Independent).unwrap_err();

        assert!(error.contains("unrecognized option --assert-userns-disabled"), "{error}");
        assert!(error.contains("--disable-userns"), "{error}");

        let unavailable = temp.0.join("unavailable-bwrap");
        write_script(
            &unavailable,
            "#!/bin/sh\necho 'nested user namespace restriction failed' >&2\nexit 1\n",
        );

        let error = check_with_bwrap(unavailable.as_os_str(), Isolation::Independent).unwrap_err();

        assert!(error.contains("nested user namespace restriction failed"), "{error}");
    }

    #[test]
    fn clears_inherited_environment_and_defaults_optional_mounts_to_empty() {
        let temp = TempDir::new();
        let spec = SandboxSpec {
            project: temp.0.join("project"),
            home: temp.0.join("home"),
            command: vec!["true".into()],
            allowed_env: vec![("PATH".into(), "/usr/bin:/bin".into())],
            ..SandboxSpec::default()
        };
        let unlisted_path = temp.0.join("not-mounted");

        let args = build_args(&spec);
        let clearenv = args.iter().position(|arg| arg == "--clearenv").unwrap();
        let command = args.iter().position(|arg| arg == "--").unwrap();
        let expected_env = vec![
            "--clearenv".into(),
            "--setenv".into(),
            "HOME".into(),
            spec.home.as_os_str().to_os_string(),
            "--setenv".into(),
            "PATH".into(),
            "/usr/bin:/bin".into(),
        ];

        assert_eq!(&args[clearenv..command], expected_env);
        assert!(!args.contains(&unlisted_path.into_os_string()));
        assert!(
            !args
                .iter()
                .any(|arg| arg == OsStr::new("LANG") || arg == OsStr::new("TERM"))
        );
    }

    #[test]
    fn wrap_builds_bwrap_from_build_args_then_the_launch() {
        let temp = TempDir::new();
        let spec = spec(&temp.0);
        let launch = launch(&temp.0);

        let wrapped = wrap(&launch, &spec).unwrap();

        let mut expected_spec = spec.clone();
        expected_spec.command.clear();
        let mut expected = build_args(&expected_spec);
        expected.push(launch.program.as_os_str().to_os_string());
        expected.extend(launch.args.iter().map(OsString::from));

        assert_eq!(wrapped.program, PathBuf::from("bwrap"));
        assert_eq!(wrapped.args, expected);

        let separator = wrapped.args.iter().position(|arg| arg == "--").unwrap();
        assert_eq!(wrapped.args[separator + 1], launch.program.as_os_str());
        assert_eq!(
            wrapped.args[separator + 2..]
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            launch.args
        );
    }

    #[test]
    fn wrap_uses_the_launch_cwd() {
        let temp = TempDir::new();
        let spec = spec(&temp.0);
        let mut launch = launch(&temp.0);
        launch.cwd = Some(spec.project.join("sub"));

        let wrapped = wrap(&launch, &spec).unwrap();

        let chdirs: Vec<&[OsString]> = wrapped
            .args
            .windows(2)
            .filter(|pair| pair[0] == "--chdir")
            .collect();
        assert_eq!(chdirs.len(), 1);
        assert_eq!(chdirs[0][1], launch.cwd.unwrap().as_os_str());
    }

    #[test]
    fn wrap_mounts_extra_paths_credentials_and_the_hub_socket() {
        let temp = TempDir::new();
        let spec = spec(&temp.0);
        let launch = launch(&temp.0);
        let extra = &spec.extra_read_only_mounts[0];
        let socket = spec.hub_socket.as_ref().unwrap();
        let (state, state_target) = &spec.session_state[0];
        let (credential, credential_target) = &spec.credential_files[0];

        let wrapped = wrap(&launch, &spec).unwrap();

        // Optional paths are absent, but the trusted policy mount stays required.
        assert!(has_mount(&wrapped.args, "--bind", state, state_target));
        assert!(has_mount(&wrapped.args, "--ro-bind-try", extra, extra));
        assert!(has_mount(
            &wrapped.args,
            "--ro-bind",
            socket.parent().unwrap(),
            Path::new(SANDBOX_HUB_DIR)
        ));
        assert!(has_mount(&wrapped.args, "--ro-bind", socket, Path::new(SANDBOX_HUB_PROBE)));
        assert!(has_mount(
            &wrapped.args,
            "--ro-bind-try",
            credential,
            credential_target
        ));
    }

    #[test]
    fn refuses_a_symlinked_hub_directory() {
        let temp = TempDir::new();
        let spec = spec(&temp.0);
        let home = spec.real_home.as_ref().unwrap();
        std::fs::create_dir_all(home).unwrap();
        std::os::unix::fs::symlink(home, spec.hub_socket.as_ref().unwrap().parent().unwrap()).unwrap();
        assert!(wrap(&launch(&temp.0), &spec).unwrap_err().contains("real directory"));
    }

    #[test]
    fn reserves_a_non_socket_policy_endpoint_when_no_hub_is_supplied() {
        let temp = TempDir::new();
        let mut spec = spec(&temp.0);
        spec.hub_socket = None;

        let args = build_args(&spec);

        assert!(has_mount(
            &args,
            "--ro-bind",
            Path::new("/usr/bin"),
            Path::new(SANDBOX_HUB_DIR)
        ));
        assert!(!has_mount(
            &args,
            "--ro-bind-try",
            Path::new("/usr/bin"),
            Path::new(SANDBOX_HUB_DIR)
        ));
    }

    #[test]
    fn wrap_filters_launch_env_through_the_allowlist() {
        let temp = TempDir::new();
        let mut spec = spec(&temp.0);
        spec.extra_read_only_mounts.clear();
        spec.hub_socket = None;
        spec.credential_files.clear();
        spec.allowed_env = vec![
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("LANG".into(), "C.UTF-8".into()),
        ];
        let launch = SandboxLaunch {
            program: "claude".into(),
            args: vec![],
            env: vec![
                ("PATH".into(), "/plan/bin".into()),
                ("JGT_ROLE".into(), "coder".into()),
                ("SECRET_TOKEN".into(), "not-passed".into()),
                ("HOME".into(), "/real/home".into()),
            ],
            cwd: None,
        };

        let wrapped = wrap(&launch, &spec).unwrap();
        let clearenv = wrapped
            .args
            .iter()
            .position(|arg| arg == "--clearenv")
            .unwrap();
        let separator = wrapped.args.iter().position(|arg| arg == "--").unwrap();
        let expected_env = vec![
            "--clearenv".into(),
            "--setenv".into(),
            "HOME".into(),
            spec.home.as_os_str().to_os_string(),
            "--setenv".into(),
            "PATH".into(),
            "/plan/bin".into(),
            "--setenv".into(),
            "LANG".into(),
            "C.UTF-8".into(),
        ];

        assert_eq!(&wrapped.args[clearenv..separator], expected_env);
        assert!(
            !wrapped
                .args
                .iter()
                .any(|arg| arg == "JGT_ROLE" || arg == "SECRET_TOKEN" || arg == "/real/home")
        );
    }

    #[test]
    fn wrap_refuses_mount_sources_that_expose_the_real_home() {
        let temp = TempDir::new();
        let real_home = temp.0.join("real-home");
        let mut spec = SandboxSpec {
            project: temp.0.join("project"),
            home: temp.0.join("sandbox-home"),
            real_home: Some(real_home.clone()),
            ..SandboxSpec::default()
        };
        let launch = SandboxLaunch {
            program: "true".into(),
            ..SandboxLaunch::default()
        };

        spec.extra_read_only_mounts = vec![real_home.clone()];
        let error = wrap(&launch, &spec).unwrap_err();
        assert!(error.contains("real home directory"), "{error}");

        spec.extra_read_only_mounts = vec![temp.0.clone()];
        let error = wrap(&launch, &spec).unwrap_err();
        assert!(error.contains("real home directory"), "{error}");

        spec.extra_read_only_mounts = vec![real_home.join("..")];
        let error = wrap(&launch, &spec).unwrap_err();
        assert!(error.contains("`..`"), "{error}");

        // A tool installed under the real home is allowed; only the home itself or its parents are not.
        spec.extra_read_only_mounts = vec![real_home.join(".local/bin")];
        wrap(&launch, &spec).unwrap();

        spec.extra_read_only_mounts.clear();
        spec.hub_socket = Some(real_home.clone());
        let error = wrap(&launch, &spec).unwrap_err();
        assert!(error.contains("real home directory"), "{error}");

        spec.hub_socket = None;
        spec.credential_files = vec![(real_home, spec.home.join(".claude/.credentials.json"))];
        let error = wrap(&launch, &spec).unwrap_err();
        assert!(error.contains("real home directory"), "{error}");
    }

    #[test]
    fn wrap_refuses_root_and_credentials_outside_the_fake_home() {
        let temp = TempDir::new();
        let mut spec = SandboxSpec {
            project: temp.0.join("project"),
            home: temp.0.join("sandbox-home"),
            ..SandboxSpec::default()
        };
        let launch = SandboxLaunch {
            program: "true".into(),
            ..SandboxLaunch::default()
        };

        spec.extra_read_only_mounts = vec![PathBuf::from("/")];
        let error = wrap(&launch, &spec).unwrap_err();
        assert!(error.contains("`/`"), "{error}");

        spec.extra_read_only_mounts.clear();
        spec.credential_files = vec![(
            temp.0.join("credential"),
            temp.0.join("outside/.credentials.json"),
        )];
        let error = wrap(&launch, &spec).unwrap_err();
        assert!(error.contains("fake home"), "{error}");
    }

    #[test]
    fn refuses_writable_mounts_that_overlap_the_sandbox_marker() {
        let temp = TempDir::new();
        let launch = launch(&temp.0);
        for target in [
            "/",
            SANDBOX_MARKER,
            "/.jgt-team-dev-sandbox/child",
            "/tmp/../.jgt-team-dev-sandbox",
        ] {
            let mut project_spec = spec(&temp.0);
            project_spec.project = target.into();
            assert!(wrap(&launch, &project_spec).is_err(), "project: {target}");

            let mut home_spec = spec(&temp.0);
            home_spec.home = target.into();
            assert!(wrap(&launch, &home_spec).is_err(), "home: {target}");
        }

        let mut spec = spec(&temp.0);
        spec.session_state[0].1 = spec.home.join("../../.jgt-team-dev-sandbox");
        assert!(wrap(&launch, &spec).is_err());

        spec.session_state.clear();
        spec.hub_socket = Some(PathBuf::from(SANDBOX_MARKER));
        assert!(wrap(&launch, &spec).is_err());
    }

    #[test]
    fn reserves_the_trusted_sandbox_hub_socket_from_other_mounts() {
        let temp = TempDir::new();
        let launch = launch(&temp.0);
        for target in [SANDBOX_HUB_DIR, SANDBOX_HUB_SOCKET, "/.jgt-team-dev-sandbox-hub/child"] {
            let mut project_spec = spec(&temp.0);
            project_spec.project = target.into();
            assert!(wrap(&launch, &project_spec).is_err(), "project: {target}");

            let mut home_spec = spec(&temp.0);
            home_spec.home = target.into();
            assert!(wrap(&launch, &home_spec).is_err(), "home: {target}");

            let mut extra_spec = spec(&temp.0);
            extra_spec.extra_read_only_mounts = vec![target.into()];
            assert!(wrap(&launch, &extra_spec).is_err(), "extra mount: {target}");
        }

        let mut state_spec = spec(&temp.0);
        state_spec.session_state[0].1 = PathBuf::from(SANDBOX_HUB_SOCKET);
        assert!(wrap(&launch, &state_spec).is_err());
    }

    #[test]
    fn npm_harness_mounts_its_package_with_platform_dependencies() {
        use std::os::unix::fs::symlink;
        let temp = TempDir::new();
        let project = temp.0.join("project");
        let home = temp.0.join("home");
        let bin = temp.0.join("node/bin");
        let package = temp.0.join("node/lib/codex");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(package.join("bin")).unwrap();
        std::fs::write(package.join("bin/codex.js"), "").unwrap();
        symlink(package.join("bin/codex.js"), bin.join("codex")).unwrap();
        let spec = team_spec_with_paths(&Config::default(), &project, &home, &temp.0.join("data"), &bin.join("codex"), &bin.join("jgt"), true).unwrap().unwrap();
        assert!(spec.extra_read_only_mounts.contains(&package));
    }

    #[test]
    fn independent_team_spec_mounts_the_tools_and_keeps_the_env_allowlisted() {
        let temp = TempDir::new();
        let project = temp.0.join("project");
        let home = temp.0.join("home");
        let tools = temp.0.join("tools");
        std::fs::create_dir_all(project.join(".team")).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&tools).unwrap();
        std::fs::write(project.join(".team/config.toml"), "[team]\ntype = \"independent\"\n").unwrap();
        let worktree = project.join(".team/worktrees/jgt-118");
        std::fs::create_dir_all(&worktree).unwrap();
        let program = tools.join("claude");
        let exe = tools.join("jg-team-dev");
        std::fs::write(&program, "").unwrap();
        std::fs::write(&exe, "").unwrap();

        let data_dir = temp.0.join("data");
        let sandbox_socket = paths::sandbox_socket_path(&data_dir);
        let spec = team_spec_with_paths(&Config::default(), &project, &home, &data_dir, &program, &exe, false)
            .unwrap()
            .unwrap();
        let project = project.canonicalize().unwrap();
        // A worker passes its worktree; the sandbox still mounts the whole project above it.
        let from_worktree =
            team_spec_with_paths(&Config::default(), &worktree, &home, &data_dir, &program, &exe, false)
                .unwrap()
                .unwrap();
        assert_eq!(from_worktree.project, project);
        let home = home.canonicalize().unwrap();
        let tools = tools.canonicalize().unwrap();

        assert_eq!(spec.project, project);
        assert_eq!(spec.home, home);
        assert_eq!(spec.real_home.as_deref(), Some(home.as_path()));
        assert_eq!(spec.hub_socket, Some(sandbox_socket.clone()));
        assert!(spec.extra_read_only_mounts.contains(&tools), "{:?}", spec.extra_read_only_mounts);

        let value = |name: &str| {
            spec.allowed_env
                .iter()
                .find(|(allowed, _)| allowed.as_os_str() == OsStr::new(name))
                .map(|(_, value)| value.to_string_lossy().into_owned())
        };
        let path = value("PATH").unwrap();
        assert_eq!(path, format!("{}:/usr/bin:/bin", tools.display()));
        assert!(path.contains(&tools.to_string_lossy().into_owned()), "{path}");
        for name in [ROLE_ENV, PARENT_ENV, TASK_ENV, SESSION_ENV, "JGT_SOCKET"] {
            assert!(value(name).is_some(), "{name} is not allowed");
        }
        assert_eq!(
            value("JGT_SOCKET"),
            Some(SANDBOX_HUB_SOCKET.to_string())
        );

        // The launch's role values replace the placeholders; anything else stays dropped.
        let launch = SandboxLaunch {
            program,
            args: vec!["--resume".into()],
            env: vec![
                (ROLE_ENV.into(), "coder".into()),
                (PARENT_ENV.into(), "coordinator".into()),
                ("SECRET_TOKEN".into(), "not-passed".into()),
            ],
            cwd: Some(project.join("worktree")),
        };
        let wrapped = wrap(&launch, &spec).unwrap();
        assert!(wrapped.args.iter().any(|arg| arg == OsStr::new("JGT_ROLE")));
        assert!(wrapped.args.iter().any(|arg| arg == OsStr::new("coder")));
        assert!(wrapped.args.iter().any(|arg| arg == OsStr::new("coordinator")));
        assert!(!wrapped.args.iter().any(|arg| arg == OsStr::new("SECRET_TOKEN")));

        // Only the hub's sandbox socket is mounted, never the host/default one.
        assert!(has_mount(&wrapped.args, "--ro-bind", sandbox_socket.parent().unwrap(), Path::new(SANDBOX_HUB_DIR)));
        let host_socket = paths::socket_path();
        assert_ne!(sandbox_socket, host_socket);
        assert!(
            !wrapped.args.iter().any(|arg| arg == host_socket.as_os_str()),
            "the host hub socket must not be mounted into a sandbox"
        );
    }

    #[test]
    fn independent_team_persists_harness_session_state_in_a_private_team_folder() {
        let temp = TempDir::new();
        let project = temp.0.join("project");
        let home = temp.0.join("home");
        let tools = temp.0.join("tools");
        let data_dir = temp.0.join("data");
        std::fs::create_dir_all(project.join(".team")).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&tools).unwrap();
        std::fs::write(project.join(".team/config.toml"), "[team]\ntype = \"independent\"\n").unwrap();
        let program = tools.join("claude");
        let exe = tools.join("jgt-team-dev");
        std::fs::write(&program, "").unwrap();
        std::fs::write(&exe, "").unwrap();

        let spec = team_spec_with_paths(&Config::default(), &project, &home, &data_dir, &program, &exe, false)
            .unwrap()
            .unwrap();
        let project = project.canonicalize().unwrap();
        let home = home.canonicalize().unwrap();
        let root = session_state_dir(&data_dir, &project);
        assert_eq!(mode(&root), 0o700);
        let expected = [
            ("claude/projects", ".claude/projects"),
            ("opencode", ".local/share/opencode"),
            ("antigravity-cli", ".gemini/antigravity-cli"),
            ("codex/sessions", ".codex/sessions"),
        ];

        assert_eq!(spec.session_state.len(), expected.len());
        for (relative, home_relative) in expected {
            let (source, target) = spec
                .session_state
                .iter()
                .find(|(_, target)| target == &home.join(home_relative))
                .unwrap_or_else(|| panic!("no session state mount for {home_relative}"));
            assert_eq!(source, &root.join(relative));
            assert!(source.starts_with(&root));
            assert!(!source.starts_with(&project));
            assert!(source.is_dir(), "{} is not a folder", source.display());
            assert_eq!(mode(source), 0o700);
            assert_eq!(target, &home.join(home_relative));

            // The same folder comes back on the next start, so `--resume` can find the session.
            std::fs::write(source.join("probe"), relative).unwrap();
        }
        let again = team_spec_with_paths(&Config::default(), &project, &home, &data_dir, &program, &exe, false)
            .unwrap()
            .unwrap();
        for (source, _) in &again.session_state {
            let relative = source.strip_prefix(&root).unwrap();
            assert_eq!(std::fs::read_to_string(source.join("probe")).unwrap(), relative.to_string_lossy());
        }

        // State is read-write; credentials stay read-only mounts.
        let wrapped = wrap(
            &SandboxLaunch {
                program,
                ..SandboxLaunch::default()
            },
            &spec,
        )
        .unwrap();
        for (source, target) in &spec.session_state {
            assert!(has_mount(&wrapped.args, "--bind", source, target));
        }
    }

    #[test]
    #[ignore = "needs a working bubblewrap"]
    fn real_bwrap_keeps_the_session_state_across_two_runs() {
        check().expect("bubblewrap works");
        let temp = TempDir::new();
        let project = temp.0.join("project");
        let home = temp.0.join("home");
        let state = temp.0.join("state/claude/projects");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        let spec = SandboxSpec {
            project: project.clone(),
            home: home.clone(),
            session_state: vec![(state.clone(), home.join(".claude/projects"))],
            real_home: Some(home.clone()),
            allowed_env: vec![("PATH".into(), "/usr/bin:/bin".into())],
            ..SandboxSpec::default()
        };

        let run = |script: &str| {
            let launch = SandboxLaunch {
                program: "sh".into(),
                args: vec!["-c".into(), script.into()],
                cwd: Some(project.clone()),
                ..SandboxLaunch::default()
            };
            let wrapped = wrap(&launch, &spec).unwrap();
            let output = std::process::Command::new(&wrapped.program)
                .args(&wrapped.args)
                .output()
                .unwrap_or_else(|e| panic!("running bwrap: {e}"));
            assert!(
                output.status.success(),
                "bwrap failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).into_owned()
        };

        run(r#"echo first > "$HOME/.claude/projects/probe""#);
        assert_eq!(run(r#"cat "$HOME/.claude/projects/probe""#).trim(), "first");
    }

    #[test]
    fn real_bwrap_planning_project_is_read_only_without_nested_namespaces() {
        if check().is_err() {
            return;
        }
        let temp = TempDir::new();
        let project = temp.0.join("project");
        let home = temp.0.join("home");
        let state = temp.0.join("state");
        for dir in [&project, &home, &state] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(project.join("plan"), "draft").unwrap();
        let spec = SandboxSpec {
            project: project.clone(),
            project_read_only: true,
            home: home.clone(),
            session_state: vec![(state.clone(), home.join("session"))],
            ..SandboxSpec::default()
        };
        let launch = SandboxLaunch {
            program: "/usr/bin/sh".into(),
            args: vec!["-c".into(), r#"
                set -e
                test "$(/usr/bin/cat plan)" = draft
                if /usr/bin/touch unwanted || /usr/bin/unshare --user /usr/bin/true; then
                    exit 1
                fi
                printf resumed > "$HOME/session/probe"
            "#.into()],
            cwd: Some(project.clone()),
            ..SandboxLaunch::default()
        };
        let wrapped = wrap(&launch, &spec).unwrap();
        assert!(has_mount(&wrapped.args, "--ro-bind", &project, &project));
        let output = Command::new(wrapped.program).args(wrapped.args).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        assert!(!project.join("unwanted").exists());
        assert_eq!(std::fs::read_to_string(state.join("probe")).unwrap(), "resumed");
    }

    #[test]
    fn copies_harness_credentials_into_a_private_team_folder() {
        let temp = TempDir::new();
        let project = temp.0.join("project");
        let home = temp.0.join("home");
        let tools = temp.0.join("tools");
        let data_dir = temp.0.join("data");
        std::fs::create_dir_all(project.join(".team")).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&tools).unwrap();
        std::fs::write(project.join(".team/config.toml"), "[team]\ntype = \"independent\"\n").unwrap();
        let program = tools.join("claude");
        let exe = tools.join("jgt-team-dev");
        std::fs::write(&program, "").unwrap();
        std::fs::write(&exe, "").unwrap();
        let credentials = [
            (".claude/.credentials.json", r#"{"claude":"fake-login"}"#),
            (".local/share/opencode/auth.json", r#"{"opencode":"fake-login"}"#),
            (".gemini/antigravity-cli/antigravity-oauth-token", "fake-agy-login"),
            (".codex/auth.json", r#"{"codex":"fake-login"}"#),
        ];
        for (relative, contents) in credentials {
            write_fake_credential(&home, relative, contents);
        }

        let spec = team_spec_with_paths(&Config::default(), &project, &home, &data_dir, &program, &exe, false)
            .unwrap()
            .unwrap();
        let project = project.canonicalize().unwrap();
        let home = home.canonicalize().unwrap();
        let directory = credential_dir(&data_dir, &project);

        assert_eq!(spec.credential_files.len(), credentials.len());
        assert_eq!(mode(&directory), 0o700);
        for (relative, contents) in credentials {
            let relative = Path::new(relative);
            let (source, target) = spec
                .credential_files
                .iter()
                .find(|(_, target)| target == &home.join(relative))
                .unwrap_or_else(|| panic!("no credential copy for {}", relative.display()));

            assert!(source.starts_with(&directory), "{} is outside {:?}", source.display(), directory);
            assert_eq!(source, &directory.join(relative));
            assert_eq!(std::fs::read_to_string(source).unwrap(), contents);
            assert_eq!(mode(source), 0o600);
            assert_eq!(mode(source.parent().unwrap()), 0o700);

            // The target is the harness's path under the fake home, never a real-home path.
            assert_eq!(target, &home.join(relative));
            assert!(target.starts_with(&home));
        }
    }

    #[test]
    fn skips_missing_credentials_and_refreshes_existing_copies() {
        let temp = TempDir::new();
        let project = temp.0.join("project");
        let home = temp.0.join("home");
        let tools = temp.0.join("tools");
        let data_dir = temp.0.join("data");
        std::fs::create_dir_all(project.join(".team")).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&tools).unwrap();
        std::fs::write(project.join(".team/config.toml"), "[team]\ntype = \"independent\"\n").unwrap();
        let program = tools.join("claude");
        let exe = tools.join("jgt-team-dev");
        std::fs::write(&program, "").unwrap();
        std::fs::write(&exe, "").unwrap();
        let claude = write_fake_credential(&home, ".claude/.credentials.json", "first-login");

        let spec = team_spec_with_paths(&Config::default(), &project, &home, &data_dir, &program, &exe, false)
            .unwrap()
            .unwrap();
        assert_eq!(spec.credential_files.len(), 1);
        let copy = &spec.credential_files[0].0;
        assert_eq!(std::fs::read_to_string(copy).unwrap(), "first-login");

        // A refreshed host login replaces the copy on the next session start.
        std::fs::write(&claude, "second-login").unwrap();
        team_spec_with_paths(&Config::default(), &project, &home, &data_dir, &program, &exe, false).unwrap();
        assert_eq!(std::fs::read_to_string(copy).unwrap(), "second-login");

        // A missing source is skipped instead of failing the launch.
        std::fs::remove_file(&claude).unwrap();
        let spec = team_spec_with_paths(&Config::default(), &project, &home, &data_dir, &program, &exe, false)
            .unwrap()
            .unwrap();
        assert!(spec.credential_files.is_empty());
    }

    #[test]
    fn credential_targets_are_mounted_under_the_fake_home() {
        let temp = TempDir::new();
        let project = temp.0.join("project");
        let home = temp.0.join("home");
        let tools = temp.0.join("tools");
        let data_dir = temp.0.join("data");
        std::fs::create_dir_all(project.join(".team")).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&tools).unwrap();
        std::fs::write(project.join(".team/config.toml"), "[team]\ntype = \"independent\"\n").unwrap();
        let program = tools.join("claude");
        let exe = tools.join("jgt-team-dev");
        std::fs::write(&program, "").unwrap();
        std::fs::write(&exe, "").unwrap();
        write_fake_credential(&home, ".claude/.credentials.json", "fake-login");

        let spec = team_spec_with_paths(&Config::default(), &project, &home, &data_dir, &program, &exe, false)
            .unwrap()
            .unwrap();
        let (source, target) = &spec.credential_files[0];
        assert!(target.starts_with(&spec.home), "{} is outside {:?}", target.display(), spec.home);
        assert!(!source.starts_with(&spec.project));

        let wrapped = wrap(
            &SandboxLaunch {
                program: program.clone(),
                ..SandboxLaunch::default()
            },
            &spec,
        )
        .unwrap();
        assert!(has_mount(&wrapped.args, "--ro-bind-try", source, target));
    }

    fn write_fake_credential(home: &Path, relative: &str, contents: &str) -> PathBuf {
        let path = home.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, contents).unwrap();
        // The copy is what must be private, not the fake source.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        path
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn default_teams_are_not_wrapped() {
        let temp = TempDir::new();
        let config = Config::default();
        let plan = LaunchPlan {
            program: PathBuf::from("true"),
            args: vec![],
            cwd: None,
            path_prepend: None,
            wait: true,
            log: None,
            env: vec![],
            env_remove: vec![],
        };

        assert!(!is_independent_in(&temp.0.join("data"), &temp.0));
        assert!(wrap_plan_in(&plan, &config, &temp.0, &temp.0.join("data")).unwrap().is_none());
    }

    #[test]
    fn a_tagged_session_is_sandboxed_even_when_the_registry_says_default() {
        let temp = TempDir::new();
        let project = temp.0.join("project");
        let home = temp.0.join("home");
        let tools = temp.0.join("tools");
        let data_dir = temp.0.join("data");
        std::fs::create_dir_all(project.join(".team")).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&tools).unwrap();
        let program = tools.join("claude");
        let exe = tools.join("jgt-team-dev");
        std::fs::write(&program, "").unwrap();
        std::fs::write(&exe, "").unwrap();
        crate::registry::set_team_type(&data_dir, &project, TeamType::Default).unwrap();

        // The registry says default, but a session tagged by its launch token keeps its sandbox.
        assert!(
            team_spec_with_paths(&Config::default(), &project, &home, &data_dir, &program, &exe, false)
                .unwrap()
                .is_none()
        );
        let forced = team_spec_with_paths(&Config::default(), &project, &home, &data_dir, &program, &exe, true)
            .unwrap()
            .unwrap();
        assert_eq!(forced.project, project.canonicalize().unwrap());
    }

    fn has_mount(args: &[OsString], flag: &str, source: &Path, target: &Path) -> bool {
        args.windows(3).any(|window| {
            window[0] == flag
                && window[1].as_os_str() == source.as_os_str()
                && window[2].as_os_str() == target.as_os_str()
        })
    }
}
