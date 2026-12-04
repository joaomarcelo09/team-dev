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

/// Inputs for building a bubblewrap command.
#[derive(Clone, Debug, Default)]
pub struct SandboxSpec {
    /// The team's project folder, mounted read-write.
    pub project: PathBuf,
    /// The empty tmpfs path exposed as `HOME`.
    pub home: PathBuf,
    /// Command and arguments to run after `--`.
    pub command: Vec<OsString>,
    /// Additional read-only paths, bound at the same path. Missing paths are skipped
    /// (`--ro-bind-try`). Empty by default.
    pub extra_read_only_mounts: Vec<PathBuf>,
    /// Optional sandbox hub socket to expose read-write at its real path. Only the hub's second
    /// listener belongs here: the host/default socket is never mounted into a sandbox. A missing
    /// socket is skipped (`--bind-try`).
    pub hub_socket: Option<PathBuf>,
    /// The private source for this launch's read-only session credential.
    pub session_credential: Option<PathBuf>,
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
    Config::default().team.team_type_in(data_dir, folder) == TeamType::Independent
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
    if !is_independent(folder) {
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
    if !forced && !is_independent_in(data_dir, folder) {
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
    if !forced && !is_independent_in(data_dir, folder) {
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
        paths::sandbox_socket_path(data_dir).into_os_string(),
    ));
    Ok(env)
}

fn sandbox_path(program: &Path, exe: &Path) -> Result<OsString, String> {
    let mut dirs = vec![PathBuf::from("/usr/bin"), PathBuf::from("/bin")];
    for path in [program, exe] {
        if let Some(dir) = path.parent() {
            let dir = dir.to_path_buf();
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
    }
    std::env::join_paths(dirs).map_err(|error| format!("building the sandbox PATH: {error}"))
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
/// Pure: nothing is read or written, and missing optional mounts are left to `--*-try` so
/// bubblewrap skips them. Extra mount sources that would expose the real home or `/` are refused.
pub fn wrap(launch: &SandboxLaunch, spec: &SandboxSpec) -> Result<SandboxCommand, String> {
    validate_mount_sources(spec)?;

    let mut sandbox = spec.clone();
    // `build_args` ends in `--`; the launch is appended after it.
    sandbox.command.clear();
    sandbox.allowed_env = launch_env(launch, spec);

    let mut args = build_args(&sandbox);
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

fn validate_mount_sources(spec: &SandboxSpec) -> Result<(), String> {
    for source in spec
        .extra_read_only_mounts
        .iter()
        .chain(spec.hub_socket.iter())
    {
        validate_mount_source(source, spec.real_home.as_deref())?;
    }
    for (source, target) in spec.session_state.iter().chain(&spec.credential_files) {
        validate_mount_source(source, spec.real_home.as_deref())?;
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

/// Builds the `bwrap` arguments without reading the filesystem or process environment.
pub fn build_args(spec: &SandboxSpec) -> Vec<OsString> {
    let mut args = Vec::new();
    args.extend(
        ["--unshare-all", "--share-net", "--die-with-parent"]
            .into_iter()
            .map(OsString::from),
    );

    push_mount(&mut args, "--ro-bind", "/usr", "/usr");
    args.extend(
        [
            "--symlink",
            "usr/bin",
            "/bin",
            "--symlink",
            "usr/lib",
            "/lib",
            "--symlink",
            "usr/lib",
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

    args.extend([
        "--proc".into(),
        "/proc".into(),
        "--dev".into(),
        "/dev".into(),
    ]);
    args.extend(["--tmpfs".into(), "/tmp".into()]);
    args.extend(["--tmpfs".into(), spec.home.as_os_str().to_os_string()]);

    let project = spec.project.as_os_str();
    push_mount(&mut args, "--bind", project, project);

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
        push_mount(
            &mut args,
            "--bind-try",
            socket.as_os_str(),
            socket.as_os_str(),
        );
    }
    if let Some(source) = &spec.session_credential {
        push_mount(&mut args, "--ro-bind", source.as_os_str(), OsStr::new(crate::sandbox_token::MOUNT));
    }
    for (source, target) in &spec.credential_files {
        push_mount(
            &mut args,
            "--ro-bind-try",
            source.as_os_str(),
            target.as_os_str(),
        );
    }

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

/// Checks that bubblewrap is installed and unprivileged user namespaces work.
pub fn check() -> Result<(), String> {
    const INSTALL_HINT: &str =
        "Install bubblewrap with `pacman -S bubblewrap` or `apt install bubblewrap`.";

    let output = Command::new("bwrap")
        .args(["--unshare-all", "--ro-bind", "/", "/", "true"])
        .output()
        .map_err(|error| {
            let reason = if error.kind() == std::io::ErrorKind::NotFound {
                "bwrap was not found on PATH".to_string()
            } else {
                format!("could not run bwrap: {error}")
            };
            format!("{reason}. {INSTALL_HINT}")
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
    Err(format!(
        "bubblewrap cannot create an unprivileged user namespace: {reason}. {INSTALL_HINT}"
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

    fn spec(root: &Path) -> SandboxSpec {
        SandboxSpec {
            project: root.join("project"),
            home: root.join("home"),
            command: vec!["sh".into(), "arg with spaces".into()],
            extra_read_only_mounts: vec![root.join("toolchain")],
            hub_socket: Some(root.join("hub.sock")),
            session_credential: None,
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

    fn launch(root: &Path) -> SandboxLaunch {
        SandboxLaunch {
            program: root.join("bin/claude"),
            args: vec!["--resume".into(), "session".into()],
            env: vec![],
            cwd: Some(root.join("project")),
        }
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
            "--symlink".into(),
            "usr/lib".into(),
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
            "--bind-try".into(),
            socket.clone(),
            socket,
            "--ro-bind-try".into(),
            credential,
            credential_target,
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

        // None of these paths exists, so the `-try` flags are what keep bwrap from failing.
        assert!(has_mount(&wrapped.args, "--bind", state, state_target));
        assert!(has_mount(&wrapped.args, "--ro-bind-try", extra, extra));
        assert!(has_mount(&wrapped.args, "--bind-try", socket, socket));
        assert!(has_mount(
            &wrapped.args,
            "--ro-bind-try",
            credential,
            credential_target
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
        assert!(path.starts_with("/usr/bin:/bin"), "{path}");
        assert!(path.contains(&tools.to_string_lossy().into_owned()), "{path}");
        for name in [ROLE_ENV, PARENT_ENV, TASK_ENV, SESSION_ENV, "JGT_SOCKET"] {
            assert!(value(name).is_some(), "{name} is not allowed");
        }
        assert_eq!(
            value("JGT_SOCKET"),
            Some(sandbox_socket.to_string_lossy().into_owned())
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
        assert!(has_mount(&wrapped.args, "--bind-try", &sandbox_socket, &sandbox_socket));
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
