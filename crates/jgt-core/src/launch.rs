//! Starting a disconnected agent session again (see PLAN.md §5 "Reconnect").

use crate::{
    config::Config,
    model::{COORDINATOR, Harness, ReconnectMode, Session},
};
use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

#[derive(Clone)]
pub struct LaunchPlan {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    /// Directory added to PATH (the agent's own bin dir, e.g. for `#!/usr/bin/env node`).
    pub path_prepend: Option<PathBuf>,
    /// Wait for the command and report its output (`claude --bg` returns immediately).
    pub wait: bool,
    /// Where the output of a detached command goes.
    pub log: Option<PathBuf>,
    /// Extra environment variables for the agent (and so for its hooks).
    pub env: Vec<(String, String)>,
    /// Environment variables removed for the agent (e.g. `ANTHROPIC_API_KEY` for `claude-ds`).
    pub env_remove: Vec<String>,
}

impl std::fmt::Debug for LaunchPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LaunchPlan").field("program", &self.program)
            .field("cwd", &self.cwd).field("wait", &self.wait).finish_non_exhaustive()
    }
}

impl LaunchPlan {
    /// The command line, shell-quoted, for display. A sandbox token passed to `bwrap` is hidden:
    /// it is a per-launch secret and must not reach logs, briefs, the chat or the app.
    pub fn display(&self) -> String {
        let mut redact_next = false;
        std::iter::once(self.program.to_string_lossy().into_owned())
            .chain(self.args.iter().cloned())
            .map(|arg| {
                let shown = if redact_next {
                    "<redacted>".to_string()
                } else {
                    shell_quote(&arg)
                };
                redact_next = arg == crate::sandbox_token::ENV;
                shown
            })
            .collect::<Vec<_>>()
            .join(" ")
    }
}

const DEFAULT_PROMPT: &str = "You were reconnected from the jg-team-dev app. Say briefly that you are back online and \
     ready; the user will write to you through jg-team-dev.";

/// The command that starts a Coordinator in `folder`. A default team hands it to `claude --bg`;
/// an independent team runs the same session in the foreground (`-p`) under bwrap, so the sandbox
/// stays alive for the whole session. `handover` follows the skill in the first prompt when a
/// fresh Coordinator replaces one that reset.
pub fn coordinator_plan(
    claude: PathBuf,
    folder: &Path,
    files: &Path,
    config: &Config,
    handover: Option<&str>,
    sandboxed: bool,
) -> LaunchPlan {
    let prompt = match handover {
        Some(text) => format!("/{}:{COORDINATOR} {text}", crate::team::PLUGIN_NAME),
        None => format!("/{}:{COORDINATOR}", crate::team::PLUGIN_NAME),
    };
    let start = if sandboxed { "-p" } else { "--bg" };
    let mut args = vec![start.to_string(), prompt];
    args.extend(crate::team::coordinator_args(files, folder, config));
    LaunchPlan {
        path_prepend: claude.parent().map(Path::to_path_buf),
        program: claude,
        args,
        cwd: Some(folder.to_path_buf()),
        // A foreground sandboxed session outlives this command; the hub sees it register.
        wait: !sandboxed,
        log: sandboxed.then(|| {
            crate::paths::data_dir()
                .join("logs")
                .join(format!("coordinator-{}.log", crate::sandbox::team_key(folder)))
        }),
        env: vec![(crate::team::ROLE_ENV.into(), COORDINATOR.into())],
        env_remove: vec![],
    }
}

/// The `jg-team-dev` CLI: this program when it is the CLI, else the one next to it (the app, the
/// hub), else the one on PATH.
pub fn cli_exe() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("locating the jg-team-dev executable: {e}"))?;
    let exe = exe.canonicalize().unwrap_or(exe);
    if exe.file_name().is_some_and(|n| n == "jg-team-dev") {
        return Ok(exe);
    }
    exe.parent()
        .map(|dir| dir.join("jg-team-dev"))
        .filter(|p| p.is_file())
        .or_else(|| which("jg-team-dev"))
        .ok_or_else(|| "the jg-team-dev command was not found".to_string())
}

/// The supervisor of a Codex Coordinator (`jg-team-dev codex-coordinator`), detached with its
/// log. `external_id` resumes a Coordinator that is asleep; `prompt` is the handover note of a
/// fresh one, or the reconnect prompt of a woken one.
pub fn codex_coordinator_plan(exe: PathBuf, folder: &Path, external_id: Option<&str>, prompt: Option<&str>) -> LaunchPlan {
    let mut args = vec!["codex-coordinator".to_string(), "--folder".into(), folder.to_string_lossy().into_owned()];
    if let Some(id) = external_id {
        args.extend(["--external-id".into(), id.to_string()]);
    }
    if let Some(prompt) = prompt {
        args.extend(["--prompt".into(), prompt.to_string()]);
    }
    LaunchPlan {
        program: exe,
        args,
        cwd: Some(folder.to_path_buf()),
        path_prepend: None,
        // It runs for as long as the Coordinator listens; the hub sees it register.
        wait: false,
        log: Some(crate::paths::data_dir().join("logs").join(format!("coordinator-{}.log", crate::sandbox::team_key(folder)))),
        env: vec![(crate::team::ROLE_ENV.into(), COORDINATOR.into()), (crate::team::HARNESS_ENV.into(), Harness::Codex.as_str().into())],
        env_remove: vec![],
    }
}

pub fn workspace_scheduler_plan(
    folder: &Path,
    harness: Harness,
    external_id: Option<&str>,
    prompt: Option<&str>,
    sandboxed: bool,
) -> Result<LaunchPlan, String> {
    if !matches!(harness, Harness::ClaudeCode | Harness::Codex) {
        return Err("workspace scheduling requires Claude Code or Codex".into());
    }
    let exe = cli_exe().unwrap_or_else(|_| PathBuf::from("jg-team-dev"));
    let mut plan = codex_coordinator_plan(exe, folder, external_id, prompt);
    plan.args[0] = "workspace-scheduler".into();
    plan.args.extend(["--harness".into(), harness.as_str().into()]);
    if sandboxed {
        plan.args.push("--sandboxed".into());
    }
    plan.env.clear();
    Ok(plan)
}

pub fn start_coordinator_plan(
    folder: &Path,
    _files: &Path,
    config: &Config,
    handover: Option<&str>,
    sandboxed: bool,
) -> Result<LaunchPlan, String> {
    workspace_scheduler_plan(folder, config.team.for_skill(COORDINATOR, folder).harness, None, handover, sandboxed)
}

/// The first prompt's tail for a Coordinator that takes over after a reset: the summary file and a
/// pointer to the Board, which the new Coordinator reads itself with `task_list`.
pub fn handover_note(summary: Option<&Path>) -> String {
    let summary = summary.map(|p| format!(" Its summary of the last topic is `{}`.", p.display())).unwrap_or_default();
    format!(
        "You take over from the previous Coordinator of this folder, which reset (after a topic change, or because \
         its context passed its reset limit) to start with a fresh context.{summary} \
         Earlier task summaries are in `.team/tasks/`; read the Board with `task_list` (open Backlog and On Queue \
         cards, and cards waiting for a decision). Greet the user as the fresh \
         Coordinator and say in one line which summary you can pick up from."
    )
}

/// What `worker-run` needs to start one worker. Both the host CLI and the hub (for a start asked
/// from inside a sandbox) build the same command from it.
#[derive(Debug, Clone, Copy)]
pub struct WorkerRunSpec<'a> {
    pub skill: &'a str,
    pub task: &'a str,
    pub parent: &'a str,
    pub session_id: &'a str,
    pub brief_file: &'a Path,
    pub cwd: &'a Path,
    pub run_dir: &'a Path,
    pub task_id: Option<&'a str>,
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
}

/// The detached `worker-run` command for `spec`; its output goes to `data_dir/logs/worker-<id>.log`.
/// A host start and a sandbox-requested start differ only in that log's directory and the extra
/// environment the caller adds.
pub fn worker_run_plan(exe: PathBuf, spec: &WorkerRunSpec<'_>, data_dir: &Path) -> LaunchPlan {
    let mut args = vec![
        "worker-run".to_string(),
        "--skill".to_string(),
        spec.skill.to_string(),
        "--task".to_string(),
        spec.task.to_string(),
        "--parent".to_string(),
        spec.parent.to_string(),
        "--session-id".to_string(),
        spec.session_id.to_string(),
        "--brief-file".to_string(),
        spec.brief_file.to_string_lossy().into_owned(),
        "--cwd".to_string(),
        spec.cwd.to_string_lossy().into_owned(),
        "--run-dir".to_string(),
        spec.run_dir.to_string_lossy().into_owned(),
    ];
    for (flag, value) in [
        ("--task-id", spec.task_id),
        ("--model", spec.model),
        ("--effort", spec.effort),
    ] {
        if let Some(value) = value {
            args.push(flag.to_string());
            args.push(value.to_string());
        }
    }
    LaunchPlan {
        program: exe,
        args,
        cwd: Some(spec.cwd.to_path_buf()),
        path_prepend: None,
        wait: false,
        log: Some(data_dir.join("logs").join(format!("worker-{}.log", spec.session_id))),
        env: vec![],
        // A Codex Coordinator's own session id must not become the worker's.
        env_remove: worker_env_remove(),
    }
}

pub fn worker_env_remove() -> Vec<String> {
    [
        crate::team::HARNESS_ENV, crate::team::SESSION_ENV,
        crate::sandbox_token::ENV, crate::sandbox_token::HOST_ENV,
        crate::sandbox_token::MOUNT_ENV, crate::sandbox_token::EXECUTOR_ENV,
        crate::sandbox_token::RESUME_ENV,
        "JGT_EXECUTOR_SESSION", "JGT_EXECUTOR_CONVERSATION", "JGT_EXECUTOR_TURN",
    ].into_iter().map(str::to_owned).collect()
}

pub fn worker_reconnect_plan(session: &Session, mode: ReconnectMode, prompt: Option<&str>, config: &Config) -> Result<LaunchPlan, String> {
    if !session.is_worker() {
        return Err("expected a worker".into());
    }
    if mode == ReconnectMode::Background {
        let adapter = crate::harness::adapter(session.harness).ok_or("unsupported worker harness")?;
        return adapter.resume(session, prompt.unwrap_or(DEFAULT_PROMPT), config);
    }
    let cwd = session.cwd.as_deref().ok_or("worker has no project")?;
    let (program, mut args) = match session.harness {
        Harness::ClaudeCode => (find_program("claude", config.commands.claude.as_deref())?,
            vec!["--resume".into(), session.external_id.clone()]),
        Harness::Opencode => (find_program("opencode", config.commands.opencode.as_deref())?,
            vec![cwd.to_owned(), "--session".into(), session.external_id.clone()]),
        _ => return Err("worker cannot reconnect in a terminal".into()),
    };
    if let Some(prompt) = prompt {
        if session.harness == Harness::Opencode { args.push("--prompt".into()); }
        args.push(prompt.to_owned());
    }
    Ok(LaunchPlan {
        path_prepend: program.parent().map(Path::to_path_buf), program, args, cwd: Some(cwd.into()),
        wait: true, log: None, env_remove: vec![],
        env: vec![(crate::team::ROLE_ENV.into(), session.role.clone().unwrap_or_default()),
            (crate::team::PARENT_ENV.into(), session.parent_id.clone().unwrap_or_default())],
    })
}

/// Builds the command that resumes `session`.
pub fn plan(session: &Session, mode: ReconnectMode, prompt: Option<&str>, config: &Config) -> Result<LaunchPlan, String> {
    plan_in(session, mode, prompt, config, &crate::paths::data_dir())
}

fn plan_in(
    session: &Session,
    mode: ReconnectMode,
    prompt: Option<&str>,
    config: &Config,
    data_dir: &Path,
) -> Result<LaunchPlan, String> {
    let tagged = session.sandbox_project.as_deref().map(PathBuf::from);
    let session = match tagged.as_deref() {
        Some(project) => with_sandbox_cwd(session.clone(), project),
        None => session.clone(),
    };
    let sandboxed = match tagged.as_deref() {
        Some(_) => true,
        None => {
            crate::registry::validate(data_dir).map_err(|error| format!("reading the host team registry: {error}"))?;
            match session.cwd.as_deref() {
                Some(cwd) => crate::sandbox::try_is_independent_in(data_dir, Path::new(cwd))
                    .map_err(|error| format!("resolving the team type: {error}"))?,
                None => false,
            }
        }
    };
    plan_for_team(&session, mode, prompt, config, sandboxed, tagged.as_deref())
}

/// [`plan`] with the team type passed in, so the reconnect flow can reuse the project it already
/// resolved and validated. `tagged_project` is set for a session whose launch token bound it to a
/// sandbox: its plan always runs there, even if the registry changed since.
fn plan_for_team(
    session: &Session,
    mode: ReconnectMode,
    prompt: Option<&str>,
    config: &Config,
    sandboxed: bool,
    tagged_project: Option<&Path>,
) -> Result<LaunchPlan, String> {
    if session.is_worker() {
        return Err("worker reconnect requires the host supervisor".into());
    }
    let cwd = session.cwd.as_deref().map(PathBuf::from).filter(|p| p.is_dir());
    let ext = session.external_id.clone();
    if session.uses_workspace_scheduler() {
        if session.harness == Harness::Codex && mode == ReconnectMode::Terminal {
            return Err("a Codex Coordinator runs in the background only; write to it in its chat".into());
        }
        let folder = tagged_project.or(cwd.as_deref()).filter(|folder| folder.is_dir())
            .ok_or("the Coordinator's folder no longer exists")?;
        return workspace_scheduler_plan(folder, session.harness, Some(&ext), None, sandboxed);
    }
    if session.harness == Harness::Codex {
        if session.is_worker() {
            return Err("Codex workers are not resumed; start a fresh worker".into());
        }
        if mode == ReconnectMode::Terminal {
            return Err("a Codex Coordinator runs in the background only; write to it in its chat".into());
        }
        let folder = cwd.ok_or_else(|| "the Coordinator's folder no longer exists".to_string())?;
        let mut plan = codex_coordinator_plan(cli_exe()?, &folder, Some(&ext), prompt);
        plan.env.push((crate::sandbox_token::RESUME_ENV.into(), ext));
        return Ok(plan);
    }
    let (program, mut agent_args) = match session.harness {
        Harness::ClaudeCode => (find_program("claude", config.commands.claude.as_deref())?, vec![]),
        Harness::Opencode => (find_program("opencode", config.commands.opencode.as_deref())?, vec![]),
        Harness::Antigravity => return Err("Antigravity workers cannot be restarted by jg-team-dev yet".into()),
        Harness::Codex => unreachable!(),
        // Its sessions are stored as `claude-code` (`Harness::session_harness`), so none gets here.
        Harness::ClaudeDs => return Err("Claude DS workers are resumed headless only".into()),
        Harness::Custom => return Err("custom sessions cannot be restarted by jg-team-dev".into()),
    };
    let path_prepend = program.parent().map(Path::to_path_buf);
    let prompt = prompt.map(str::to_owned);

    let mut plan = match (session.harness, mode) {
        (Harness::ClaudeCode, ReconnectMode::Background) => {
            agent_args.extend(["--bg".into(), "--resume".into(), ext]);
            agent_args.push(prompt.unwrap_or_else(|| DEFAULT_PROMPT.into()));
            Ok(LaunchPlan { program, args: agent_args, cwd, path_prepend, wait: true, log: None, env: vec![], env_remove: vec![] })
        }
        (Harness::ClaudeCode, ReconnectMode::Terminal) => {
            let mut env = vec![];
            agent_args.extend(["--resume".into(), ext]);
            agent_args.extend(prompt);
            if sandboxed {
                env.push((crate::sandbox_token::RESUME_ENV.into(), session.external_id.clone()));
                if let Some(parent) = &session.parent_id {
                    env.push((crate::team::PARENT_ENV.into(), parent.clone()));
                }
                if session.is_worker() {
                    env.push((crate::team::ROLE_ENV.into(), session.role.clone().unwrap_or_default()));
                }
            }
            in_terminal(program, agent_args, cwd, path_prepend, env, config, tagged_project)
        }
        (Harness::Opencode, ReconnectMode::Background) => {
            agent_args.extend(["run".into(), "--session".into(), ext]);
            if let Some(dir) = &cwd {
                agent_args.extend(["--dir".into(), dir.to_string_lossy().into_owned()]);
            }
            agent_args.push(prompt.unwrap_or_else(|| DEFAULT_PROMPT.into()));
            let log = crate::paths::data_dir().join("logs").join(format!("{}.log", session.id));
            Ok(LaunchPlan { program, args: agent_args, cwd, path_prepend, wait: false, log: Some(log), env: vec![], env_remove: vec![] })
        }
        (Harness::Opencode, ReconnectMode::Terminal) => {
            if let Some(dir) = &cwd {
                agent_args.push(dir.to_string_lossy().into_owned());
            }
            agent_args.extend(["--session".into(), ext]);
            if let Some(p) = prompt {
                agent_args.extend(["--prompt".into(), p]);
            }
            in_terminal(program, agent_args, cwd, path_prepend, vec![], config, tagged_project)
        }
        (Harness::Antigravity | Harness::ClaudeDs | Harness::Codex | Harness::Custom, _) => unreachable!(),
    }?;
    if (sandboxed || session.is_coordinator()) && mode == ReconnectMode::Background {
        plan.env.push((crate::sandbox_token::RESUME_ENV.into(), session.external_id.clone()));
    }
    Ok(plan)
}

/// Starts the plan. For `wait` plans, returns the combined output.
pub fn spawn(plan: &LaunchPlan) -> Result<String, String> {
    use std::os::unix::process::CommandExt;

    let mut cmd = Command::new(&plan.program);
    cmd.env_remove(crate::sandbox_token::HOST_ENV);
    if plan.env.iter().any(|(k,v)| k == crate::team::ROLE_ENV && v == COORDINATOR) {
        let folder = plan.cwd.as_deref().ok_or("Coordinator has no project")?;
        let resume = plan.env.iter().find(|(k,_)| k == crate::sandbox_token::RESUME_ENV).map(|(_,v)| v.as_str());
        let harness = plan.env.iter().find(|(k,_)| k == crate::team::HARNESS_ENV).and_then(|(_,v)| v.parse().ok()).unwrap_or(Harness::ClaudeCode);
        let token = crate::sandbox_token::issue_host_coordinator(&crate::paths::data_dir(), folder, resume, harness)?;
        cmd.env(crate::sandbox_token::HOST_ENV, token);
    }
    cmd.args(&plan.args).envs(plan.env.iter().map(|(k, v)| (k, v))).stdin(Stdio::null());
    for key in &plan.env_remove {
        cmd.env_remove(key);
    }
    if let Some(dir) = &plan.cwd {
        cmd.current_dir(dir);
    }
    if let Some(extra) = &plan.path_prepend {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![extra.clone()];
        paths.extend(std::env::split_paths(&path));
        if let Ok(joined) = std::env::join_paths(paths) {
            cmd.env("PATH", joined);
        }
    }
    // Detach from our process group so closing the app does not take the agent with it.
    cmd.process_group(0);

    finish(cmd, plan)
}

/// Starts `plan` inside the team sandbox when `folder` belongs to an independent team, and
/// exactly like [`spawn`] otherwise.
pub fn spawn_in_team(plan: &LaunchPlan, config: &Config, folder: &Path) -> Result<String, String> {
    spawn_in_team_in(plan, config, folder, &crate::paths::data_dir())
}

pub(crate) fn spawn_in_team_in(plan: &LaunchPlan, config: &Config, folder: &Path, data_dir: &Path) -> Result<String, String> {
    if is_workspace_scheduler(plan) {
        return spawn_workspace_scheduler(plan, data_dir, false);
    }
    let Some(wrapped) = crate::sandbox::wrap_plan_in(plan, config, folder, data_dir)? else {
        return spawn(plan);
    };
    spawn_wrapped(plan, wrapped)
}

/// Starts `plan` inside the sandbox of the project that tagged the session. Never falls back to an
/// unwrapped launch: the origin token is what makes this session sandboxed.
pub fn spawn_in_team_tagged(plan: &LaunchPlan, config: &Config, project: &Path) -> Result<String, String> {
    if is_workspace_scheduler(plan) {
        return spawn_workspace_scheduler(plan, &crate::paths::data_dir(), true);
    }
    let wrapped = crate::sandbox::wrap_plan_tagged(plan, config, project)?;
    spawn_wrapped(plan, wrapped)
}

/// [`spawn_in_team_tagged`] with the data directory and the `jg-team-dev` executable passed in.
/// The hub is a different binary from the CLI, so a reset it starts must use the hub's data
/// directory and mount the CLI, not itself.
pub fn spawn_in_team_tagged_from(
    plan: &LaunchPlan,
    config: &Config,
    project: &Path,
    data_dir: &Path,
    exe: &Path,
) -> Result<String, String> {
    if is_workspace_scheduler(plan) {
        return spawn_workspace_scheduler(plan, data_dir, true);
    }
    let wrapped = crate::sandbox::wrap_plan_tagged_from(plan, config, project, data_dir, exe)?;
    spawn_wrapped(plan, wrapped)
}

fn is_workspace_scheduler(plan: &LaunchPlan) -> bool {
    plan.args.first().is_some_and(|arg| arg == "workspace-scheduler")
}

fn workspace_scheduler_sandboxed(plan: &LaunchPlan, data_dir: &Path, tagged: bool) -> Result<bool, String> {
    let folder = plan.cwd.as_deref().ok_or("Coordinator has no workspace")?;
    let project = crate::registry::project_root(data_dir, folder)
        .map_err(|error| format!("resolving workspace ownership: {error}"))?;
    Ok(tagged || plan.args.iter().any(|arg| arg == "--sandboxed")
        || crate::sandbox::try_is_independent_in(data_dir, &project)
            .map_err(|error| format!("resolving the team type: {error}"))?)
}

fn spawn_workspace_scheduler(plan: &LaunchPlan, data_dir: &Path, tagged: bool) -> Result<String, String> {
    let sandboxed = workspace_scheduler_sandboxed(plan, data_dir, tagged)?;
    let mut plan = plan.clone();
    if sandboxed {
        crate::sandbox::check()?;
        if !plan.args.iter().any(|arg| arg == "--sandboxed") {
            plan.args.push("--sandboxed".into());
        }
    }
    plan.env.push(("JGT_DATA_DIR".into(), data_dir.to_string_lossy().into_owned()));
    plan.env_remove.extend([
        crate::sandbox_token::ENV.into(),
        crate::sandbox_token::HOST_ENV.into(),
        crate::sandbox_token::MOUNT_ENV.into(),
        crate::sandbox_token::EXECUTOR_ENV.into(),
        crate::sandbox_token::RESUME_ENV.into(),
        crate::sandbox_token::WORKER_ENV.into(),
    ]);
    spawn(&plan)
}

fn spawn_wrapped(plan: &LaunchPlan, wrapped: crate::sandbox::SandboxCommand) -> Result<String, String> {
    use std::os::unix::process::CommandExt;

    let mut cmd = Command::new(&wrapped.program);
    // Background sessions must outlive the short-lived CLI that launches them.
    // Bubblewrap's parent-death signal otherwise kills the coordinator immediately.
    cmd.args(wrapped.args.iter().filter(|arg| plan.wait || *arg != "--die-with-parent")).stdin(Stdio::null());
    if let Some(dir) = &plan.cwd {
        cmd.current_dir(dir);
    }
    cmd.process_group(0);

    finish(cmd, plan)
}

fn finish(mut cmd: Command, plan: &LaunchPlan) -> Result<String, String> {
    if plan.wait {
        let out = cmd.output().map_err(|e| format!("could not start {}: {e}", plan.program.display()))?;
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        if out.status.success() {
            Ok(text.trim().to_string())
        } else if text.contains("unknown option") {
            Err(format!(
                "{} is too old for jg-team-dev ({}). Update Claude Code, or point [commands] claude in \
                 ~/.config/jg-team-dev/config.toml at a newer install.",
                plan.program.display(),
                text.trim()
            ))
        } else {
            Err(format!("{} exited with {}: {}", plan.program.display(), out.status, text.trim()))
        }
    } else {
        match &plan.log {
            Some(log) => {
                if let Some(dir) = log.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                let file = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(log)
                    .map_err(|e| format!("could not open {}: {e}", log.display()))?;
                let err = file.try_clone().map_err(|e| e.to_string())?;
                cmd.stdout(file).stderr(err);
            }
            None => {
                cmd.stdout(Stdio::null()).stderr(Stdio::null());
            }
        }
        let mut child = cmd.spawn().map_err(|e| format!("could not start {}: {e}", plan.program.display()))?;
        // Reap the child when it exits so it never lingers as a zombie.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(String::new())
    }
}

fn in_terminal(
    program: PathBuf,
    agent_args: Vec<String>,
    cwd: Option<PathBuf>,
    path_prepend: Option<PathBuf>,
    env: Vec<(String, String)>,
    config: &Config,
    tagged_project: Option<&Path>,
) -> Result<LaunchPlan, String> {
    let dir = cwd
        .clone()
        .unwrap_or_else(crate::paths::home_dir)
        .to_string_lossy()
        .into_owned();
    let mut command = terminal_command(config, &dir)?;
    let agent = sandbox_agent(
        LaunchPlan { program, args: agent_args, cwd: cwd.clone(), path_prepend, wait: false, log: None, env, env_remove: vec![] },
        config,
        tagged_project,
    )?;
    command.push(agent.program.to_string_lossy().into_owned());
    command.extend(agent.args);
    let terminal = command.remove(0);
    let terminal = which(&terminal).unwrap_or_else(|| PathBuf::from(&terminal));
    Ok(LaunchPlan {
        program: terminal,
        args: command,
        cwd,
        path_prepend: agent.path_prepend,
        wait: false,
        log: None,
        env: agent.env,
        env_remove: vec![],
    })
}

pub fn terminal_command(config: &Config, dir: &str) -> Result<Vec<String>, String> {
    Ok(match &config.commands.terminal {
        Some(template) if !template.is_empty() => template.iter().map(|a| a.replace("{cwd}", dir)).collect(),
        _ => detect_terminal(dir).ok_or("no terminal emulator found; set [commands] terminal in config.toml")?,
    })
}

/// The agent command of a terminal plan, inside the sandbox when its folder is an independent
/// team. The terminal itself stays on the host so it can reach the display. A tagged session is
/// wrapped in its origin project even if the registry no longer says independent.
fn sandbox_agent(
    plan: LaunchPlan,
    config: &Config,
    tagged_project: Option<&Path>,
) -> Result<LaunchPlan, String> {
    let wrapped = match tagged_project {
        Some(project) => Some(crate::sandbox::wrap_plan_tagged(&plan, config, project)?),
        None => {
            let Some(folder) = plan.cwd.clone() else { return Ok(plan) };
            crate::sandbox::wrap_plan(&plan, config, &folder)?
        }
    };
    let Some(wrapped) = wrapped else { return Ok(plan) };
    Ok(LaunchPlan {
        program: wrapped.program,
        args: wrapped.args.iter().map(|arg| arg.to_string_lossy().into_owned()).collect(),
        cwd: None,
        path_prepend: None,
        wait: false,
        log: None,
        env: vec![],
        env_remove: vec![],
    })
}

fn detect_terminal(cwd: &str) -> Option<Vec<String>> {
    let preferred = std::env::var("TERMINAL").ok().filter(|t| !t.is_empty());
    let candidates = ["kitty", "alacritty", "foot", "wezterm", "ghostty", "konsole", "gnome-terminal", "xterm"];
    let name = preferred
        .into_iter()
        .chain(candidates.iter().map(|s| s.to_string()))
        .find(|t| which(t).is_some())?;
    let base = Path::new(&name).file_name()?.to_string_lossy().into_owned();
    let args: Vec<String> = match base.as_str() {
        "kitty" => vec!["--directory".into(), cwd.into(), "--".into()],
        "alacritty" => vec!["--working-directory".into(), cwd.into(), "-e".into()],
        "foot" => vec![format!("--working-directory={cwd}")],
        "wezterm" => vec!["start".into(), "--cwd".into(), cwd.into(), "--".into()],
        "ghostty" => vec![format!("--working-directory={cwd}"), "-e".into()],
        "konsole" => vec!["--workdir".into(), cwd.into(), "-e".into()],
        "gnome-terminal" => vec![format!("--working-directory={cwd}"), "--".into()],
        _ => vec!["-e".into()],
    };
    Some(std::iter::once(name).chain(args).collect())
}

/// Finds an agent program: the configured path, then PATH, then common install folders.
/// Finds an agent program: the configured path, then the user's own installs, then PATH.
///
/// User installs come before PATH because apps started from a desktop launcher get a short
/// PATH, where an older system package (e.g. `/usr/bin/claude` from a distribution package)
/// can shadow the up-to-date native install in `~/.local/bin`.
pub fn find_program(name: &str, configured: Option<&str>) -> Result<PathBuf, String> {
    find_program_in(&crate::paths::home_dir(), name, configured)
}

fn find_program_in(home: &Path, name: &str, configured: Option<&str>) -> Result<PathBuf, String> {
    if let Some(path) = configured.map(PathBuf::from).filter(|p| p.is_file()) {
        return Ok(path);
    }
    for dir in [".local/bin", ".claude/local", ".bun/bin", ".opencode/bin", ".npm-global/bin", ".cargo/bin"] {
        let path = home.join(dir).join(name);
        if path.is_file() {
            return Ok(path);
        }
    }
    // npm installs under nvm (`npm i -g @openai/codex`): only a shell that loaded nvm has them on
    // PATH, never the desktop session the app starts from.
    if let Some(path) = nvm_bin_dirs(home).into_iter().map(|dir| dir.join(name)).find(|p| p.is_file()) {
        return Ok(path);
    }
    if let Some(path) = which(name) {
        return Ok(path);
    }
    Err(format!("`{name}` not found; set its path under [commands] in ~/.config/jg-team-dev/config.toml"))
}

/// `~/.nvm/versions/node/<version>/bin`, the newest Node version first.
fn nvm_bin_dirs(home: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(home.join(".nvm/versions/node")) else {
        return vec![];
    };
    let version = |name: &str| -> Vec<u64> {
        name.trim_start_matches('v').split('.').map(|part| part.parse().unwrap_or(0)).collect()
    };
    let mut dirs: Vec<(Vec<u64>, PathBuf)> = entries
        .flatten()
        .map(|e| (version(&e.file_name().to_string_lossy()), e.path().join("bin")))
        .filter(|(_, bin)| bin.is_dir())
        .collect();
    dirs.sort_by(|a, b| b.0.cmp(&a.0));
    dirs.into_iter().map(|(_, bin)| bin).collect()
}

pub fn which(name: &str) -> Option<PathBuf> {
    let candidate = Path::new(name);
    if candidate.is_absolute() {
        return candidate.is_file().then(|| candidate.to_path_buf());
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|dir| dir.join(name)).find(|p| p.is_file())
}

fn shell_quote(arg: &str) -> String {
    if !arg.is_empty() && arg.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:@%+,".contains(c)) {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', r"'\''"))
    }
}

/// The whole reconnect flow: ask the hub how to start the agent, then start it.
/// Returns a description of what was started.
pub async fn reconnect(client: &crate::HubClient, session: &Session, mode: ReconnectMode) -> Result<String, String> {
    use crate::api::{ReconnectRequest, ReconnectTicket};

    let ticket: ReconnectTicket = client
        .post(&format!("/v1/sessions/{}/reconnect", session.id), &ReconnectRequest { mode })
        .await
        .map_err(|e| e.to_string())?;
    if ticket.session.is_worker() {
        return Ok(format!("Reconnecting {}", ticket.session.display_name()));
    }
    let config = Config::load();
    let mut session = ticket.session;
    let tagged_project = session.sandbox_project.as_deref().map(PathBuf::from);
    let project = reconnect_project_in(&crate::paths::data_dir(), &session)?;
    if tagged_project.is_some()
        && let Some(project) = project.as_deref()
    {
        // A tagged session always runs in its origin project, whatever cwd it reported.
        session = with_sandbox_cwd(session, project);
    }
    let sandboxed = project.is_some();
    let plan = plan_for_team(&session, mode, ticket.prompt.as_deref(), &config, sandboxed, tagged_project.as_deref())?;
    let shown = plan.display();
    let tagged = tagged_project.is_some();
    let output = tokio::task::spawn_blocking(move || {
        if is_workspace_scheduler(&plan) {
            return spawn_workspace_scheduler(&plan, &crate::paths::data_dir(), tagged);
        }
        match (mode, project) {
            // The terminal itself stays on the host; `plan` runs the agent through the sandbox when
            // its team is independent or its origin token tagged it (`sandbox_agent`).
            (ReconnectMode::Terminal, _) => spawn(&plan),
            // A session launched in a sandbox always reconnects through bwrap in its origin project.
            (ReconnectMode::Background, Some(project)) if tagged => spawn_in_team_tagged(&plan, &config, &project),
            // A session inside a registered independent project always reconnects through bwrap.
            (ReconnectMode::Background, Some(project)) => spawn_in_team(&plan, &config, &project),
            // Every other session reconnects unwrapped, exactly as before the sandbox existed.
            (ReconnectMode::Background, None) => spawn(&plan),
        }
    })
    .await
    .map_err(|e| e.to_string())??;
    Ok(if output.is_empty() { shown } else { format!("{shown}\n{output}") })
}

/// Keeps the reported folder when it really is inside the tagged project (a worker's worktree);
/// otherwise launches from the project itself. Never trusts a path outside it.
pub fn with_sandbox_cwd(mut session: Session, project: &Path) -> Session {
    let inside = session
        .cwd
        .as_deref()
        .map(Path::new)
        .and_then(|folder| folder.canonicalize().ok())
        .is_some_and(|folder| folder.starts_with(project));
    if !inside {
        session.cwd = Some(project.to_string_lossy().into_owned());
    }
    session
}

/// The sandbox project a reconnect must run inside, if any. A session tagged by its launch token
/// is pinned to that project; otherwise the reported cwd decides, so a folder outside every
/// registered independent project keeps the old unwrapped reconnect and needs no registry entry.
pub fn reconnect_project_in(data_dir: &Path, session: &Session) -> Result<Option<PathBuf>, String> {
    if let Some(project) = session.sandbox_project.as_deref() {
        return Ok(Some(PathBuf::from(project)));
    }
    crate::registry::validate(data_dir).map_err(|error| format!("reading the host team registry: {error}"))?;
    let Some(cwd) = session.cwd.as_deref() else { return Ok(None) };
    let Ok(folder) = Path::new(cwd).canonicalize() else { return Ok(None) };
    let team_type = Config::default()
        .team
        .try_team_type_in(data_dir, &folder)
        .map_err(|error| format!("resolving the team type: {error}"))?;
    if team_type == crate::config::TeamType::Independent {
        Ok(Some(
            crate::registry::project_root(data_dir, &folder)
                .map_err(|error| format!("resolving the owning project: {error}"))?,
        ))
    } else {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "jgt-launch-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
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
    fn scheduler_preflight_preserves_default_mode_and_sandbox_origin() {
        let root = std::env::temp_dir().join(format!("jgt-launch-mode-{}", std::process::id()));
        let project = root.join("project");
        let data = root.join("data");
        std::fs::create_dir_all(&project).unwrap();
        crate::registry::set_team_type(&data, &project, crate::config::TeamType::Default).unwrap();
        for harness in [Harness::ClaudeCode, Harness::Codex] {
            let host = workspace_scheduler_plan(&project, harness, None, None, false).unwrap();
            let independent = workspace_scheduler_plan(&project, harness, None, None, true).unwrap();
            assert!(!workspace_scheduler_sandboxed(&host, &data, false).unwrap());
            assert!(workspace_scheduler_sandboxed(&host, &data, true).unwrap());
            assert!(workspace_scheduler_sandboxed(&independent, &data, false).unwrap());
        }
        crate::registry::set_team_type(&data, &project, crate::config::TeamType::Independent).unwrap();
        let plan = workspace_scheduler_plan(&project, Harness::ClaudeCode, None, None, false).unwrap();
        assert!(workspace_scheduler_sandboxed(&plan, &data, false).unwrap());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn worker_run_plan_carries_the_worker_arguments_and_its_log() {
        let data_dir = Path::new("/data");
        let spec = WorkerRunSpec {
            skill: "coder",
            task: "fix it",
            parent: "c1",
            session_id: "worker-1",
            brief_file: Path::new("/p/.team/runs/r1/briefs/worker-1.md"),
            cwd: Path::new("/p/.team/worktrees/jgt-12"),
            run_dir: Path::new("/p/.team/runs/r1"),
            task_id: Some("t1"),
            model: Some("opus"),
            effort: Some("high"),
        };
        let plan = worker_run_plan(PathBuf::from("/bin/jg-team-dev"), &spec, data_dir);
        assert_eq!(plan.program, PathBuf::from("/bin/jg-team-dev"));
        assert_eq!(plan.args.first().map(String::as_str), Some("worker-run"));
        let args = plan.args.join(" ");
        assert!(args.contains("--skill coder"), "{args}");
        assert!(args.contains("--brief-file /p/.team/runs/r1/briefs/worker-1.md"), "{args}");
        assert!(args.contains("--cwd /p/.team/worktrees/jgt-12"), "{args}");
        assert!(args.contains("--run-dir /p/.team/runs/r1"), "{args}");
        assert!(args.contains("--task-id t1 --model opus --effort high"), "{args}");
        assert!(!plan.wait);
        assert_eq!(plan.log, Some(data_dir.join("logs").join("worker-worker-1.log")));
    }

    #[test]
    fn user_installs_win_over_path() {
        let home = std::env::temp_dir().join(format!("jgt-find-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".local/bin")).unwrap();
        // `sh` is on PATH everywhere; a user install of the same name must be preferred.
        let mine = home.join(".local/bin/sh");
        std::fs::write(&mine, "").unwrap();
        assert_eq!(find_program_in(&home, "sh", None).unwrap(), mine);
        // An explicit path in the config wins over everything.
        assert_eq!(find_program_in(&home, "sh", Some("/bin/sh")).unwrap(), PathBuf::from("/bin/sh"));
        // Without a user install, PATH is used.
        std::fs::remove_file(&mine).unwrap();
        assert_ne!(find_program_in(&home, "sh", None).unwrap(), mine);
        assert!(find_program_in(&home, "no-such-program-jgt", None).is_err());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn nvm_installs_are_found_newest_node_first() {
        let home = std::env::temp_dir().join(format!("jgt-find-nvm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        for version in ["v9.11.0", "v23.8.0", "v18.20.1"] {
            let bin = home.join(".nvm/versions/node").join(version).join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            std::fs::write(bin.join("codex-jgt-test"), "").unwrap();
        }
        assert_eq!(
            find_program_in(&home, "codex-jgt-test", None).unwrap(),
            home.join(".nvm/versions/node/v23.8.0/bin/codex-jgt-test")
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn claude_coordinator_reconnect_uses_the_scheduler_in_both_modes() {
        let mut session = reconnecting_session(Some("/tmp"));
        session.role = Some(crate::model::COORDINATOR.into());
        let config = Config::default();
        for sandboxed in [false, true] {
            let origin = sandboxed.then_some(Path::new("/"));
            let background = plan_for_team(&session, ReconnectMode::Background, None, &config, sandboxed, origin).unwrap();
            let terminal = plan_for_team(&session, ReconnectMode::Terminal, Some("queued elsewhere"), &config, sandboxed, origin).unwrap();
            assert!(is_workspace_scheduler(&terminal));
            assert_eq!(terminal.cwd.as_deref(), Some(origin.unwrap_or(Path::new("/tmp"))));
            assert_eq!(terminal.program, background.program);
            assert_eq!(terminal.args, background.args);
            assert!(terminal.args.windows(2).any(|pair| pair == ["--harness", "claude-code"]));
            assert!(terminal.args.windows(2).any(|pair| pair[0] == "--external-id" && pair[1] == session.external_id));
            assert_eq!(terminal.args.iter().any(|arg| arg == "--sandboxed"), sandboxed);
            assert!(terminal.env.is_empty());
            assert!(!terminal.wait);
        }
    }

    #[test]
    fn codex_coordinator_reconnect_binds_token_to_existing_session() {
        let mut session = reconnecting_session(Some("/tmp"));
        session.harness = Harness::Codex;
        session.role = Some(crate::model::COORDINATOR.into());
        let plan = plan_for_team(&session, ReconnectMode::Background, None, &Config::default(), true, None).unwrap();
        assert!(plan.args.windows(2).any(|pair| pair == ["--harness", "codex"]));
        assert!(plan.args.windows(2).any(|pair| pair[0] == "--external-id" && pair[1] == session.external_id));
        assert!(plan.args.iter().any(|arg| arg == "--sandboxed"));
    }

    #[test]
    fn sandboxed_coordinator_reconnect_uses_host_supervision() {
        let session: Session = serde_json::from_value(serde_json::json!({
            "id": "1",
            "harness": "claude-code",
            "external_id": "ext1",
            "cwd": "/tmp",
            "status": "disconnected",
            "role": crate::model::COORDINATOR,
            "listen": false,
            "mirror": false,
            "archived": false,
            "awaiting_reply": false,
            "created_at": 0,
            "updated_at": 0,
            "last_seen_at": 0,
        }))
        .unwrap();
        let mut config = Config::default();
        config.commands.claude = Some("/bin/sh".into());

        let plan = plan_for_team(&session, ReconnectMode::Background, None, &config, true, None).unwrap();

        assert_eq!(plan.args.first().map(String::as_str), Some("workspace-scheduler"));
        assert!(plan.args.windows(2).any(|pair| pair == ["--external-id", "ext1"]));
        assert!(plan.args.iter().any(|arg| arg == "--sandboxed"));
        assert!(plan.env.is_empty());
        assert!(!plan.wait);
        assert!(plan.log.is_some());
    }

    fn reconnecting_session(cwd: Option<&str>) -> Session {
        serde_json::from_value(serde_json::json!({
            "id": "1",
            "harness": "claude-code",
            "external_id": "ext1",
            "status": "disconnected",
            "cwd": cwd,
            "role": crate::model::COORDINATOR,
            "listen": false,
            "mirror": false,
            "archived": false,
            "awaiting_reply": false,
            "created_at": 0,
            "updated_at": 0,
            "last_seen_at": 0,
        }))
        .unwrap()
    }

    #[test]
    fn worker_reconnect_plans_require_supervision_and_keep_the_session() {
        let mut worker = reconnecting_session(Some("/tmp"));
        worker.role = Some("coder".into());
        worker.parent_id = Some("parent".into());
        let mut config = Config::default();
        config.commands.claude = Some("/bin/sh".into());
        for mode in [ReconnectMode::Background, ReconnectMode::Terminal] {
            assert!(plan_for_team(&worker, mode, None, &config, false, None).is_err());
            let plan = worker_reconnect_plan(&worker, mode, Some("queued"), &config).unwrap();
            assert!(plan.args.windows(2).any(|args| args == ["--resume", "ext1"]));
            assert_eq!(plan.cwd.as_deref(), Some(Path::new("/tmp")));
            assert!(plan.env.iter().any(|(key,value)| key == crate::team::PARENT_ENV && value == "parent"));
        }
        worker.harness = Harness::Codex;
        assert!(worker_reconnect_plan(&worker, ReconnectMode::Background, None, &config).is_err());
    }

    #[test]
    fn reconnect_wraps_a_session_in_a_registered_independent_project() {
        let root = std::env::temp_dir().join(format!("jgt-reconnect-project-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let project = root.join("project");
        let worktree = project.join(".team/worktrees/jgt-1");
        let data_dir = root.join("data");
        std::fs::create_dir_all(&worktree).unwrap();
        crate::registry::set_team_type(&data_dir, &project, crate::config::TeamType::Independent).unwrap();

        // The project itself and a worktree inside it always reconnect through its sandbox.
        for folder in [&project, &worktree] {
            let session = reconnecting_session(Some(folder.to_str().unwrap()));
            assert_eq!(reconnect_project_in(&data_dir, &session).unwrap(), Some(project.canonicalize().unwrap()));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tagged_session_ignores_a_foreign_cwd_and_stays_wrapped() {
        let root = std::env::temp_dir().join(format!("jgt-reconnect-tagged-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let project = root.join("project");
        let foreign = root.join("default");
        let data_dir = root.join("data");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&foreign).unwrap();
        let project = project.canonicalize().unwrap();
        // The host registry says default now: the session's origin tag still wins.
        crate::registry::set_team_type(&data_dir, &project, crate::config::TeamType::Default).unwrap();

        let mut session = reconnecting_session(Some(foreign.to_str().unwrap()));
        session.sandbox_project = Some(project.to_string_lossy().into_owned());

        assert_eq!(reconnect_project_in(&data_dir, &session).unwrap(), Some(project.clone()));
        let pinned = with_sandbox_cwd(session, &project);
        assert_eq!(pinned.cwd.as_deref(), Some(project.to_string_lossy().as_ref()));

        let mut config = Config::default();
        config.commands.claude = Some("/bin/sh".into());
        let plan = plan_for_team(
            &pinned,
            ReconnectMode::Background,
            None,
            &config,
            true,
            Some(&project),
        )
        .unwrap();
        // A tagged Coordinator never goes back to `--bg`; it stays in the foreground sandbox.
        assert!(!plan.args.iter().any(|arg| arg == "--bg"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reconnect_keeps_the_old_unwrapped_flow_outside_independent_projects() {
        let root = std::env::temp_dir().join(format!("jgt-reconnect-outside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let default_project = root.join("default");
        let unregistered = root.join("unregistered");
        let missing = root.join("missing");
        let data_dir = root.join("data");
        std::fs::create_dir_all(&default_project).unwrap();
        std::fs::create_dir_all(&unregistered).unwrap();
        crate::registry::set_team_type(&data_dir, &default_project, crate::config::TeamType::Default).unwrap();

        // A default project, an unregistered folder, a folder that does not resolve and a session
        // without a folder all keep the pre-sandbox reconnect, with no registry entry required.
        for folder in [Some(&default_project), Some(&unregistered), Some(&missing), None] {
            let session = reconnecting_session(folder.map(|f| f.to_str().unwrap()));
            assert_eq!(reconnect_project_in(&data_dir, &session).unwrap(), None);
        }

        // A host Coordinator resumes via the scheduler without sandbox flags.
        let mut config = Config::default();
        config.commands.claude = Some("/bin/sh".into());
        let session = reconnecting_session(Some(unregistered.to_str().unwrap()));
        let plan = plan_for_team(&session, ReconnectMode::Background, None, &config, false, None).unwrap();
        assert_eq!(plan.args[0], "workspace-scheduler");
        assert!(plan.args.windows(2).any(|args| args == ["--external-id", "ext1"]));
        assert!(!plan.args.iter().any(|arg| arg == "--sandboxed"));
        assert!(crate::sandbox::wrap_plan_in(&plan, &config, &unregistered, &data_dir).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reconnect_resolution_fails_on_corrupt_or_lost_registry_state() {
        for corrupt in [false, true] {
            let temp = TempDir::new();
            let project = temp.0.join("project");
            let data_dir = temp.0.join("data");
            std::fs::create_dir_all(&project).unwrap();
            crate::registry::set_team_type(&data_dir, &project, crate::config::TeamType::Independent).unwrap();
            if corrupt {
                std::fs::write(crate::registry::file(&data_dir), "[teams\n").unwrap();
            } else {
                std::fs::remove_file(crate::registry::file(&data_dir)).unwrap();
            }

            let session = reconnecting_session(Some(project.to_str().unwrap()));
            assert!(reconnect_project_in(&data_dir, &session).is_err());
        }
    }

    #[test]
    fn reconnect_plan_rejects_a_lost_registry_without_a_session_folder() {
        let temp = TempDir::new();
        let project = temp.0.join("project");
        let data_dir = temp.0.join("data");
        std::fs::create_dir_all(&project).unwrap();
        crate::registry::set_team_type(&data_dir, &project, crate::config::TeamType::Default).unwrap();
        std::fs::remove_file(crate::registry::file(&data_dir)).unwrap();
        let session = reconnecting_session(None);
        let config = Config::default();

        assert!(plan_in(&session, ReconnectMode::Background, None, &config, &data_dir).is_err());
    }

    #[test]
    fn host_spawn_never_executes_an_unwrapped_plan_when_registry_state_fails() {
        for corrupt in [false, true] {
            let temp = TempDir::new();
            let project = temp.0.join("project");
            let data_dir = temp.0.join("data");
            let marker = temp.0.join("launched");
            std::fs::create_dir_all(&project).unwrap();
            crate::registry::set_team_type(&data_dir, &project, crate::config::TeamType::Independent).unwrap();
            if corrupt {
                std::fs::write(crate::registry::file(&data_dir), "[teams\n").unwrap();
            } else {
                std::fs::remove_file(crate::registry::file(&data_dir)).unwrap();
            }
            let plan = LaunchPlan {
                program: PathBuf::from("/bin/sh"),
                args: vec!["-c".into(), format!("touch {}", marker.display())],
                cwd: Some(project.clone()),
                path_prepend: None,
                wait: true,
                log: None,
                env: vec![],
                env_remove: vec![],
            };

            assert!(spawn_in_team_in(&plan, &Config::default(), &project, &data_dir).is_err());
            assert!(!marker.exists());
        }
    }

    #[test]
    fn a_sandbox_token_is_never_shown_in_a_plan() {
        let plan = LaunchPlan {
            program: PathBuf::from("bwrap"),
            args: vec![
                "--setenv".into(),
                crate::sandbox_token::ENV.into(),
                "0123456789abcdef".into(),
                "--".into(),
                "claude".into(),
            ],
            cwd: None,
            path_prepend: None,
            wait: false,
            log: None,
            env: vec![],
            env_remove: vec![],
        };
        let shown = plan.display();
        assert!(!shown.contains("0123456789abcdef"), "{shown}");
        assert!(shown.contains("<redacted>"), "{shown}");
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunnerObservation {
    Entry,
    Binding,
    Wrapping,
    Starting,
    Spawned(u32),
    StartFailed,
    RegistrationRefused,
    RegistrationUnconfirmed,
    WaitFailed,
    Waited(i32),
    Descendants,
    Finished,
}

pub const DISPATCH_ENV: &str = "JGT_WORKER_DISPATCH";

pub fn spawn_runner(
    plan: &LaunchPlan,
    generation: &str,
) -> std::io::Result<(std::process::Child, std::os::unix::net::UnixStream)> {
    use std::os::{fd::OwnedFd, unix::{fs::OpenOptionsExt, process::CommandExt}};
    let (host, runner) = std::os::unix::net::UnixStream::pair()?;
    let log = plan.log.as_ref().ok_or_else(|| std::io::Error::other("missing worker log"))?;
    if let Some(dir) = log.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = std::fs::OpenOptions::new().create(true).append(true).mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(log)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("invalid worker log"));
    }
    let mut command = Command::new(&plan.program);
    for key in &plan.env_remove {
        command.env_remove(key);
    }
    for key in [crate::sandbox_token::WORKER_ENV, crate::sandbox::FORCED_PROJECT_ENV, "JGT_WORKER_REPORT"] {
        command.env_remove(key);
    }
    if let Some(cwd) = &plan.cwd {
        command.current_dir(cwd);
    }
    let child = command.args(&plan.args)
        .envs(plan.env.iter().map(|(k, v)| (k, v)))
        .env(DISPATCH_ENV, generation)
        .process_group(0)
        .stdin(Stdio::from(OwnedFd::from(runner)))
        .stdout(file.try_clone()?).stderr(file).spawn()?;
    Ok((child, host))
}
