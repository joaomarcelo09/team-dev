//! OpenAI Codex CLI (`codex`) workers.
//!
//! Checked on this machine with `codex exec --help` (codex-cli 0.129.0) and a smoke run:
//! `codex exec [PROMPT]` runs one headless turn and exits; `--json` prints one JSON event per
//! line: `{"type": "thread.started", "thread_id"}`, `{"type": "turn.started"}`,
//! `{"type": "item.completed", "item": {"type": "agent_message", "text"}}` per message,
//! `{"type": "turn.completed", "usage": {"input_tokens", "cached_input_tokens", "output_tokens"}}`
//! at the end, or `{"type": "error", "message"}` and `{"type": "turn.failed", "error":
//! {"message"}}` on a failure. A failed turn still exits 0, so `parse_result` reads the events,
//! not the exit status. No cost is reported.
//!
//! `-m <model>`, `-s read-only|workspace-write|danger-full-access`,
//! `--dangerously-bypass-approvals-and-sandbox`, `-C <dir>`, `--add-dir`, `--skip-git-repo-check`,
//! `-c key=value` (TOML value) and `--ignore-user-config` exist; `exec` never asks for approval.
//! `--ignore-user-config` skips `~/.codex/config.toml` while the login (`~/.codex/auth.json`) is
//! still used, so the user's own Codex setup (MCP servers, profiles, model) never reaches a
//! worker, and nothing of it is changed: our MCP server goes in with `-c mcp_servers.…`.
//!
//! `codex debug models` prints the model catalog as JSON: `{"models": [{"slug", "visibility":
//! "list"|"hide", "supported_reasoning_levels": [{"effort"}]}]}`. Logged in, it is the account's
//! live list (cached in `~/.codex/models_cache.json`). In 0.173 the levels are low to max, plus
//! ultra on most gpt-6 models; the reasoning level is set with `-c model_reasoning_effort=…`.
//!
//! Git: Codex has no per-run command deny list (its execpolicy `.rules` live in the user's
//! `~/.codex`). Its own sandbox enforces the rule instead: in `workspace-write` a worker writes
//! only its folder (a worktree's git dir is outside it, and `.git` folders stay read-only) and
//! has no network, so it cannot commit, push or run `gh`. The git-coder runs with
//! `danger-full-access`. With `bypassPermissions` on the VM nothing is enforced by Codex, and the prompt carries the rule.

use super::{Caps, HarnessAdapter, Outcome, WorkerLaunch, brief_prompt, effort_levels, nearest_effort, skill_text};
use crate::{
    config::Config,
    launch::{LaunchPlan, find_program},
    model::{Harness, Session},
    team::{HARNESS_ENV, PLUGIN_NAME, SESSION_ENV},
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};

pub struct Codex;

/// The reasoning levels Codex takes, lowest first (`codex debug models`, 0.173). Not every model
/// has every level (gpt-6-luna has no `ultra`): [`model_effort`] maps to the model's own.
pub const CODEX_EFFORT_LEVELS: &[&str] = &["low", "medium", "high", "xhigh", "max", "ultra"];

/// The level `model` runs for `level`: the same one, else the nearest lower one the model lists
/// in `codex debug models`. When the catalog cannot be read or does not know the model, the level
/// stays as it is.
pub fn model_effort(program: &Path, model: &str, level: &str) -> String {
    let levels = super::run_with_timeout(program, &["debug", "models"], super::MODELS_TIMEOUT)
        .ok()
        .and_then(|out| parse_efforts(&out).remove(model.trim()))
        .filter(|levels| !levels.is_empty());
    match levels {
        Some(levels) => super::nearest_effort_of(&levels, level).unwrap_or_else(|| level.to_string()),
        None => level.to_string(),
    }
}

/// How long a worker may run before `worker-run` stops it.
const RUN_TIMEOUT: Duration = Duration::from_secs(2 * 3600);

/// Environment variables our MCP server needs to find the hub, forwarded from the worker
/// (Codex starts MCP servers with a small default environment).
const MCP_FORWARDED_ENV: &[&str] = &[
    "XDG_RUNTIME_DIR",
    "JGT_RUNTIME_DIR",
    "JGT_SOCKET",
    "JGT_DATA_DIR",
    "JGT_CONFIG_DIR",
    crate::sandbox_token::ENV,
    crate::sandbox_token::HOST_ENV,
    crate::sandbox_token::EXECUTOR_ENV,
    crate::team::ROLE_ENV,
    crate::team::PARENT_ENV,
    crate::team::TASK_ENV,
];

/// The models `codex debug models` lists for picking (visibility `list`), in its order.
pub fn parse_models(output: &str) -> Vec<String> {
    catalog(output)
        .into_iter()
        .filter(|(_, visible, _)| *visible)
        .map(|(slug, _, _)| slug)
        .collect()
}

/// The reasoning levels of every model in the catalog (listed or hidden), by slug, lowest first.
pub fn parse_efforts(output: &str) -> BTreeMap<String, Vec<String>> {
    catalog(output)
        .into_iter()
        .map(|(slug, _, mut levels)| {
            super::sort_efforts(&mut levels);
            levels.dedup();
            (slug, levels)
        })
        .collect()
}

/// `(slug, listed, reasoning levels)` for each model in the catalog.
fn catalog(output: &str) -> Vec<(String, bool, Vec<String>)> {
    let Ok(value) = serde_json::from_str::<Value>(output) else {
        return vec![];
    };
    let Some(models) = value.get("models").and_then(Value::as_array).or_else(|| value.as_array()) else {
        return vec![];
    };
    models
        .iter()
        .filter_map(|m| {
            let slug = m.get("slug").and_then(Value::as_str).filter(|s| !s.is_empty())?.to_string();
            let visible = m.get("visibility").and_then(Value::as_str).is_none_or(|v| v == "list");
            let levels = m
                .get("supported_reasoning_levels")
                .and_then(Value::as_array)
                .map(|levels| {
                    levels
                        .iter()
                        .filter_map(|l| l.get("effort").and_then(Value::as_str).or_else(|| l.as_str()).map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            Some((slug, visible, levels))
        })
        .collect()
}

/// Whether `model` is a Claude alias or id (a role's old setting): then Codex uses its default.
fn is_claude_model(model: &str) -> bool {
    let model = model.trim();
    matches!(model, "opus" | "sonnet" | "haiku" | "fable") || model.starts_with("claude")
}

/// A TOML basic string for a `-c key=value` override.
fn toml_string(value: &str) -> String {
    toml::Value::String(value.to_string()).to_string()
}

/// A TOML array of strings for a `-c key=value` override.
fn toml_strings<S: AsRef<str>>(values: &[S]) -> String {
    toml::Value::Array(values.iter().map(|v| toml::Value::String(v.as_ref().to_string())).collect()).to_string()
}

/// The `-c` overrides that attach our MCP server, told the session's id. `JGT_HARNESS` makes it
/// resolve the session by that id: the `codex` process above it is not the one the hub knows.
fn mcp_overrides(exe: &Path, session_id: &str) -> Vec<String> {
    mcp_overrides_with_env(exe, session_id, MCP_FORWARDED_ENV)
}

fn mcp_overrides_with_env(exe: &Path, session_id: &str, forwarded: &[&str]) -> Vec<String> {
    let key = format!("mcp_servers.{PLUGIN_NAME}");
    let exe = exe.to_string_lossy();
    vec![
        "-c".into(),
        format!("{key}.command={}", toml_string(&exe)),
        "-c".into(),
        format!("{key}.args={}", toml_strings(&["mcp", "--harness", "codex"])),
        "-c".into(),
        format!(
            "{key}.env={{ {SESSION_ENV} = {}, {HARNESS_ENV} = {} }}",
            toml_string(session_id),
            toml_string(Harness::Codex.as_str())
        ),
        "-c".into(),
        format!("{key}.env_vars={}", toml_strings(forwarded)),
    ]
}

/// What a worker's prompt says about git state (see the module docs).
fn git_permission_note(skill: &str) -> &'static str {
    if crate::team::may_run_git(skill) {
        "Git state: you are the only worker allowed to run the git write commands (commit, push, \
         merge, rebase, reset --hard) and gh; follow the git-coder skill."
    } else {
        "Git state: do not run git write commands (commit, push, merge, rebase, reset --hard) or \
         gh, not even with git -C <path>; only the git-coder does."
    }
}

/// The sandbox flags for a worker's permission mode (see the module docs).
fn sandbox_args(permission_mode: &str, skill: &str) -> Vec<String> {
    let args: &[&str] = match permission_mode {
        "bypassPermissions" => &["--dangerously-bypass-approvals-and-sandbox"],
        "plan" => &["-s", "read-only"],
        // The git-coder must write the repository's git dir and reach the remote.
        _ if crate::team::may_run_git(skill) => &["-s", "danger-full-access"],
        _ => &["-s", "workspace-write"],
    };
    args.iter().map(|a| a.to_string()).collect()
}

/// One Coordinator turn: `codex exec` for the first, `codex exec resume <thread>` after. The
/// supervisor (`jg-team-dev codex-coordinator`) runs it with the folder as its working directory
/// (`exec resume` takes no `-C`) and `HARNESS_ENV`/`SESSION_ENV` set, so `jg-team-dev worker`,
/// `task` and `reset` run by the Coordinator find its session.
///
/// The Coordinator starts workers (processes that must not inherit a Codex sandbox) and talks to
/// the hub's socket, so it runs with `danger-full-access`, or with the sandbox off in an
/// independent team. Its git rule is carried by the skill and the prompt.
pub fn coordinator_turn_args(
    exe: &Path,
    settings: &crate::config::SessionSettings,
    session_id: &str,
    thread: Option<&str>,
    prompt: &str,
) -> Vec<String> {
    coordinator_turn_args_for(exe, settings, session_id, thread, prompt, false)
}

pub fn coordinator_executor_turn_args(
    exe: &Path,
    settings: &crate::config::SessionSettings,
    session_id: &str,
    thread: Option<&str>,
    prompt: &str,
) -> Vec<String> {
    coordinator_turn_args_for(exe, settings, session_id, thread, prompt, true)
}

fn coordinator_turn_args_for(
    exe: &Path,
    settings: &crate::config::SessionSettings,
    session_id: &str,
    thread: Option<&str>,
    prompt: &str,
    executor: bool,
) -> Vec<String> {
    let mut args: Vec<String> = vec!["exec".into()];
    if thread.is_some() {
        args.push("resume".into());
    }
    args.extend(["--json".into(), "--ignore-user-config".into(), "--skip-git-repo-check".into()]);
    let model = settings.model.trim();
    if !model.is_empty() && !is_claude_model(model) {
        args.extend(["-m".into(), model.to_string()]);
    }
    args.extend(Codex.effort_args(&settings.effort, model).unwrap_or_default());
    if settings.permission_mode == "bypassPermissions" {
        args.push("--dangerously-bypass-approvals-and-sandbox".into());
    } else {
        args.extend(["-c".into(), format!("sandbox_mode={}", toml_string("danger-full-access"))]);
    }
    if executor {
        let forwarded: Vec<_> = MCP_FORWARDED_ENV.iter().copied().filter(|name| ![
            crate::sandbox_token::ENV,
            crate::sandbox_token::HOST_ENV,
        ].contains(name)).chain([
            "JGT_EXECUTOR_SESSION",
            "JGT_EXECUTOR_CONVERSATION",
            "JGT_EXECUTOR_TURN",
        ]).collect();
        args.extend(mcp_overrides_with_env(exe, session_id, &forwarded));
    } else {
        args.extend(mcp_overrides(exe, session_id));
    }
    args.push("--".into());
    if let Some(thread) = thread {
        args.push(thread.to_string());
        args.push(format!(
            "JG Team keeps this Codex Coordinator on the current thread through compaction. Ignore any earlier automatic reset notice. Reset only if the user asks or approves.\n\n{prompt}"
        ));
    } else {
        args.push(prompt.to_string());
    }
    args
}

/// Convert a prepared Codex worker turn into a continuation of its existing conversation.
/// The worker's current directory, role, settings, MCP identity and sandbox flags are retained.
pub fn resume_worker_plan(mut plan: crate::launch::LaunchPlan, thread: &str) -> Result<crate::launch::LaunchPlan, String> {
    if thread.is_empty() || thread.len() > 64 || !thread.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return Err("invalid Codex worker conversation ID".into());
    }
    if plan.args.first().map(String::as_str) != Some("exec") {
        return Err("invalid Codex worker launch".into());
    }
    let cwd = plan.args.iter().position(|arg| arg == "-C").ok_or("Codex worker launch has no working directory")?;
    if cwd + 1 >= plan.args.len() { return Err("invalid Codex worker working directory".into()); }
    plan.args.drain(cwd..=cwd + 1);
    // `exec resume` accepts configuration overrides but not `-s` or `--add-dir`.
    // Preserve the original sandbox mode and any explicitly granted writable directory.
    if let Some(pos) = plan.args.iter().position(|arg| arg == "-s") {
        if pos + 1 >= plan.args.len() { return Err("invalid Codex sandbox mode".into()); }
        let mode = plan.args[pos + 1].clone();
        plan.args.splice(pos..=pos + 1, ["-c".into(), format!("sandbox_mode={}", toml_string(&mode))]);
    }
    if let Some(pos) = plan.args.iter().position(|arg| arg == "--add-dir") {
        if pos + 1 >= plan.args.len() { return Err("invalid Codex writable directory".into()); }
        let dir = plan.args[pos + 1].clone();
        plan.args.splice(pos..=pos + 1, ["-c".into(), format!("sandbox_workspace_write.writable_roots=[{}]", toml_string(&dir))]);
    }
    plan.args.insert(1, "resume".into());
    let prompt = plan.args.iter().rposition(|arg| arg == "--").ok_or("Codex worker launch has no prompt")?;
    plan.args.insert(prompt + 1, thread.into());
    Ok(plan)
}

/// Read the thread ID from the Codex worker's start event.
pub fn started_worker_thread(line: &[u8]) -> Option<String> {
    let event: Value = serde_json::from_slice(line).ok()?;
    thread_started_id(&event).map(str::to_owned)
}

fn thread_started_id(event: &Value) -> Option<&str> {
    if event.get("type")?.as_str()? != "thread.started" {
        return None;
    }
    event.get("thread_id")?.as_str()
}

fn completed_reply(event: &Value) -> Option<&str> {
    if event.get("type")?.as_str()? != "item.completed" {
        return None;
    }
    let item = event.get("item")?;
    if !matches!(item.get("type")?.as_str()?, "agent_message" | "assistant_message") {
        return None;
    }
    item.get("text")?.as_str().filter(|text| !text.trim().is_empty())
}

// Codex emits reconnect notices as errors. Only a fresh reply followed by
// completion in this same turn confirms that the stream recovered.
fn replied_before_turn_end(events: &[Value]) -> bool {
    let mut replied = false;
    for event in events {
        match event.get("type").and_then(Value::as_str) {
            Some("turn.completed") => return replied,
            Some("turn.failed" | "turn.started" | "thread.started") => return false,
            _ => replied |= completed_reply(event).is_some(),
        }
    }
    false
}

impl HarnessAdapter for Codex {
    fn harness(&self) -> Harness {
        Harness::Codex
    }

    fn caps(&self) -> Caps {
        Caps {
            // Through the supervisor loop (`jg-team-dev codex-coordinator`), not hooks.
            coordinator: true,
            registers_itself: false,
            permission_routing: false,
            mcp: true,
            effort_levels: effort_levels(Harness::Codex),
            reports_cost: false,
            run_timeout: Some(RUN_TIMEOUT),
        }
    }

    fn find(&self, config: &Config) -> Result<PathBuf, String> {
        find_program("codex", config.commands.codex.as_deref())
    }

    /// Nothing to write: the skill goes inline in the prompt and the MCP server in `-c` overrides.
    fn install(&self, _files: &Path) -> std::io::Result<()> {
        Ok(())
    }

    fn worker(&self, w: &WorkerLaunch) -> Result<LaunchPlan, String> {
        let skill = skill_text(w.files, w.skill).map_err(|e| format!("reading the {} skill: {e}", w.skill))?;
        let prompt = format!(
            "{skill}\n\n---\n\nYour final reply goes to the Coordinator. \
             Stay strictly inside the role and scope of the brief (a coder does not go beyond its brief; \
             a reviewer does not implement features). \
             {} \
             The final reply starts with a short recap of the steps (3-8 bullets: what was done, \
             what was checked), then the JSON block the skill requires, still last.\n\n\
             # Your brief\n\n{}",
            git_permission_note(w.skill),
            brief_prompt(w.brief, w.brief_file)
        );
        let mut args: Vec<String> = vec![
            "exec".into(),
            "--json".into(),
            "--ignore-user-config".into(),
            "--skip-git-repo-check".into(),
            "-C".into(),
            w.cwd.to_string_lossy().into_owned(),
        ];
        let model = w.settings.model.trim();
        if !model.is_empty() && !is_claude_model(model) {
            args.extend(["-m".into(), model.to_string()]);
        }
        let effort = model_effort(&w.program, model, &w.settings.effort);
        args.extend(self.effort_args(&effort, model).unwrap_or_default());
        args.extend(sandbox_args(&w.settings.permission_mode, w.skill));
        if w.brief.len() > super::INLINE_BRIEF_MAX
            && let Some(dir) = w.brief_file.parent()
        {
            args.extend(["--add-dir".into(), dir.to_string_lossy().into_owned()]);
        }
        args.extend(mcp_overrides(&w.exe, w.session_id));
        // The prompt last, after `--` so a brief starting with `-` is not read as a flag.
        args.extend(["--".into(), prompt]);
        let mut env = w.env.clone();
        env.push((SESSION_ENV.into(), w.session_id.to_string()));
        env.push((HARNESS_ENV.into(), Harness::Codex.as_str().into()));
        Ok(LaunchPlan {
            program: w.program.clone(),
            args,
            cwd: Some(w.cwd.to_path_buf()),
            // `codex` may be a `#!/usr/bin/env node` script next to its `node` (npm installs).
            path_prepend: w.program.parent().map(Path::to_path_buf),
            wait: true,
            log: None,
            env,
            env_remove: vec![],
        })
    }

    /// Our id is not Codex's thread id, so a finished worker is not resumed; the Coordinator
    /// starts a fresh one (`codex exec resume <thread_id>` exists for when it is stored).
    fn resume(&self, _s: &Session, _prompt: &str, _config: &Config) -> Result<LaunchPlan, String> {
        Err("Codex workers are not resumed; start a fresh worker".into())
    }

    /// The last agent message, the tokens of the turn, and any unrecovered error.
    fn parse_result(&self, stdout: &str, stderr: &str, ok: bool) -> Outcome {
        let events: Vec<Value> = stdout.lines().filter_map(|l| serde_json::from_str(l.trim()).ok()).collect();
        if events.is_empty() {
            let text = if stdout.trim().is_empty() { stderr.trim() } else { stdout.trim() };
            return Outcome { ok: false, text: text.to_string(), ..Outcome::default() };
        }
        fn kind(event: &Value) -> &str {
            event.get("type").and_then(Value::as_str).unwrap_or("")
        }
        let text = events.iter().rev().find_map(completed_reply).map(str::to_owned);
        // `turn.failed` carries the reason; a bare `error` event may come before it.
        let failed = events.iter().find(|e| kind(e) == "turn.failed");
        let error = failed.and_then(|e| e.pointer("/error/message").and_then(Value::as_str))
            .or_else(|| events.iter().enumerate().find_map(|(i, event)| {
                if kind(event) != "error" {
                    return None;
                }
                let message = event.get("message").and_then(Value::as_str).unwrap_or("Codex reported an error");
                let recovered = ok && failed.is_none() && message.starts_with("Reconnecting... ")
                    && replied_before_turn_end(&events[i + 1..]);
                (!recovered).then_some(message)
            }))
            .or_else(|| failed.map(|_| "Codex turn failed"))
            .map(str::to_owned);
        let usage: Vec<&Value> = events.iter().filter(|e| kind(e) == "turn.completed").filter_map(|e| e.get("usage")).collect();
        let sum = |k: &str| {
            let values: Vec<i64> = usage.iter().filter_map(|u| u.get(k).and_then(Value::as_i64)).collect();
            (!values.is_empty()).then(|| values.iter().sum())
        };
        let completed = events.iter().any(|e| kind(e) == "turn.completed");
        Outcome {
            ok: ok && completed && error.is_none() && text.is_some(),
            text: match (&error, text) {
                (Some(err), _) => err.clone(),
                (None, Some(text)) => text,
                (None, None) if completed => "(no reply)".into(),
                (None, None) => {
                    let err = stderr.trim();
                    if err.is_empty() { "(the run ended before its turn completed)".into() } else { err.to_string() }
                }
            },
            cost_usd: None,
            tokens_in: sum("input_tokens"),
            tokens_out: sum("output_tokens"),
            conversation: events.iter().find_map(thread_started_id).map(str::to_owned),
        }
    }

    /// `-c model_reasoning_effort="<level>"`. An empty or unknown level leaves Codex at the
    /// model's default.
    fn effort_args(&self, level: &str, _model: &str) -> Option<Vec<String>> {
        let level = nearest_effort(Harness::Codex, level.trim())?;
        Some(vec!["-c".into(), format!("model_reasoning_effort={}", toml_string(level))])
    }

    fn models(&self, config: &Config) -> Result<Vec<String>, String> {
        let program = self.find(config)?;
        let stdout = super::run_with_timeout(&program, &["debug", "models"], super::MODELS_TIMEOUT)?;
        Ok(parse_models(&stdout))
    }

    fn model_efforts(&self, config: &Config) -> Result<BTreeMap<String, Vec<String>>, String> {
        let program = self.find(config)?;
        let stdout = super::run_with_timeout(&program, &["debug", "models"], super::MODELS_TIMEOUT)?;
        Ok(parse_efforts(&stdout))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resumed_worker_keeps_its_context_and_uses_the_existing_thread() {
        let plan = crate::launch::LaunchPlan {
            program: "/usr/bin/codex".into(),
            args: vec!["exec".into(), "--json".into(), "-C".into(), "/task".into(), "-m".into(), "model".into(), "--".into(), "continue".into()],
            cwd: Some("/task".into()), path_prepend: None, wait: true, log: None,
            env: vec![("JGT_SESSION".into(), "worker-id".into())], env_remove: vec![],
        };
        let resumed = resume_worker_plan(plan.clone(), "abc-123").unwrap();
        assert_eq!(resumed.args, ["exec", "resume", "--json", "-m", "model", "--", "abc-123", "continue"]);
        assert_eq!(resumed.cwd, plan.cwd);
        assert_eq!(resumed.env, plan.env);
        assert!(resume_worker_plan(plan, "../other").is_err());
    }

    const CATALOG: &str = r#"{"models":[
{"slug":"gpt-5.5","visibility":"list","supported_reasoning_levels":[{"effort":"xhigh"},{"effort":"low"},{"effort":"medium"},{"effort":"high"}]},
{"slug":"gpt-5.4-mini","visibility":"list","supported_reasoning_levels":[{"effort":"low"},{"effort":"medium"}]},
{"slug":"codex-auto-review","visibility":"hide","supported_reasoning_levels":[{"effort":"low"}]},
{"display_name":"no slug"}
]}"#;

    fn files_with_skills(name: &str) -> PathBuf {
        let files = std::env::temp_dir().join(format!("jgt-codex-{name}-{}", std::process::id()));
        for skill in crate::team::WORKER_SKILLS {
            let dir = files.join("plugin/skills").join(skill);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("SKILL.md"), format!("---\nname: {skill}\n---\n\n# You are the {skill}\n\nA fresh Claude Code session.\n")).unwrap();
        }
        files
    }

    fn plan(files: &Path, skill: &str, model: &str, effort: &str, mode: &str) -> LaunchPlan {
        let mut settings = Config::default().team.for_skill(skill, Path::new("/nonexistent"));
        settings.harness = Harness::Codex;
        settings.model = model.into();
        settings.effort = effort.into();
        settings.permission_mode = mode.into();
        let title = format!("{skill} · x");
        Codex
            .worker(&WorkerLaunch {
                program: "/usr/lib/node_modules/bin/codex".into(),
                exe: "/bin/jg-team-dev".into(),
                files,
                skill,
                title: &title,
                brief: "-Fix it.",
                brief_file: Path::new("/b.md"),
                settings: &settings,
                cwd: Path::new("/w"),
                session_id: "uuid",
                env: vec![],
            })
            .unwrap()
    }

    fn value_after<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        args.iter().position(|a| a == flag).map(|i| args[i + 1].as_str())
    }

    #[test]
    fn the_catalog_lists_visible_models_and_their_levels() {
        assert_eq!(parse_models(CATALOG), ["gpt-5.5", "gpt-5.4-mini"]);
        let efforts = parse_efforts(CATALOG);
        assert_eq!(efforts["gpt-5.5"], ["low", "medium", "high", "xhigh"]);
        assert_eq!(efforts["gpt-5.4-mini"], ["low", "medium"]);
        // Hidden models keep their levels: one may still be set by name.
        assert_eq!(efforts["codex-auto-review"], ["low"]);
        assert!(parse_models("not json").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn the_effort_steps_down_to_the_models_own_levels() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("jgt-codex-efforts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let program = dir.join("codex");
        // `codex debug models` (0.173), trimmed: gpt-6-luna has no ultra.
        std::fs::write(
            &program,
            "#!/bin/sh\ncat <<'JSON'\n{\"models\":[\
{\"slug\":\"gpt-6-sol\",\"visibility\":\"list\",\"supported_reasoning_levels\":[{\"effort\":\"low\"},{\"effort\":\"max\"},{\"effort\":\"ultra\"}]},\
{\"slug\":\"gpt-6-luna\",\"visibility\":\"list\",\"supported_reasoning_levels\":[{\"effort\":\"low\"},{\"effort\":\"xhigh\"},{\"effort\":\"max\"}]}]}\nJSON\n",
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(model_effort(&program, "gpt-6-sol", "ultra"), "ultra");
        assert_eq!(model_effort(&program, "gpt-6-luna", "ultra"), "max");
        assert_eq!(model_effort(&program, "gpt-6-luna", "high"), "low");
        // A model the catalog does not know (or a Claude alias) keeps the level.
        assert_eq!(model_effort(&program, "sonnet", "ultra"), "ultra");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn effort_is_a_config_override() {
        let args = |level: &str| Codex.effort_args(level, "gpt-6-sol");
        assert_eq!(args("high"), Some(vec!["-c".into(), "model_reasoning_effort=\"high\"".into()]));
        assert_eq!(args("max"), Some(vec!["-c".into(), "model_reasoning_effort=\"max\"".into()]));
        assert_eq!(args("ultra"), Some(vec!["-c".into(), "model_reasoning_effort=\"ultra\"".into()]));
        assert_eq!(args(""), None);
        assert_eq!(args("turbo"), None);
    }

    #[test]
    fn workers_get_the_skill_inline_our_mcp_server_and_no_user_config() {
        let files = files_with_skills("worker");
        let plan = plan(&files, "coder", "gpt-5.5", "max", "default");
        let args = &plan.args;
        assert_eq!(&args[..6], ["exec", "--json", "--ignore-user-config", "--skip-git-repo-check", "-C", "/w"]);
        assert_eq!(value_after(args, "-m"), Some("gpt-5.5"));
        // No catalog at this fake path: the level is passed as set.
        assert!(args.contains(&"model_reasoning_effort=\"max\"".to_string()), "{args:?}");
        assert_eq!(value_after(args, "-s"), Some("workspace-write"));
        let overrides: Vec<&str> = args.windows(2).filter(|w| w[0] == "-c").map(|w| w[1].as_str()).collect();
        assert!(overrides.contains(&"mcp_servers.jg-team-dev.command=\"/bin/jg-team-dev\""), "{overrides:?}");
        assert!(overrides.contains(&"mcp_servers.jg-team-dev.args=[\"mcp\", \"--harness\", \"codex\"]"), "{overrides:?}");
        assert!(overrides.contains(&"mcp_servers.jg-team-dev.env={ JGT_SESSION = \"uuid\", JGT_HARNESS = \"codex\" }"), "{overrides:?}");
        assert!(overrides.iter().any(|o| o.starts_with("mcp_servers.jg-team-dev.env_vars=[\"XDG_RUNTIME_DIR\"")), "{overrides:?}");
        // Every override must parse as TOML the way Codex reads it.
        for o in &overrides {
            let (_, value) = o.split_once('=').unwrap();
            toml::from_str::<toml::Table>(&format!("v = {value}")).unwrap_or_else(|e| panic!("{o}: {e}"));
        }
        // The prompt is last, behind `--`, skill first and brief at the end.
        assert_eq!(args[args.len() - 2], "--");
        let prompt = args.last().unwrap();
        assert!(prompt.starts_with("# You are the coder\n\nA fresh session.") && prompt.ends_with("# Your brief\n\n-Fix it."), "{prompt}");
        assert!(prompt.contains("not even with git -C <path>"), "{prompt}");
        assert!(plan.env.contains(&(SESSION_ENV.into(), "uuid".into())));
        assert_eq!(plan.path_prepend.as_deref(), Some(Path::new("/usr/lib/node_modules/bin")));
        let _ = std::fs::remove_dir_all(&files);
    }

    #[test]
    fn the_sandbox_follows_the_permission_mode_and_the_role() {
        let files = files_with_skills("sandbox");
        let sandbox = |skill: &str, mode: &str| {
            let args = plan(&files, skill, "gpt-5.5", "medium", mode).args;
            if args.iter().any(|a| a == "--dangerously-bypass-approvals-and-sandbox") {
                "bypass".to_string()
            } else {
                value_after(&args, "-s").unwrap().to_string()
            }
        };
        assert_eq!(sandbox("coder", "default"), "workspace-write");
        assert_eq!(sandbox("reviewer", "acceptEdits"), "workspace-write");
        assert_eq!(sandbox("reviewer", "plan"), "read-only");
        assert_eq!(sandbox("git-coder", "default"), "danger-full-access");
        assert_eq!(sandbox("coder", "bypassPermissions"), "bypass");
        let git_coder = plan(&files, "git-coder", "gpt-5.5", "low", "default");
        assert!(git_coder.args.last().unwrap().contains("you are the only worker allowed"));
        let _ = std::fs::remove_dir_all(&files);
    }

    #[test]
    fn spec_builder_runs_directly_for_fresh_and_resumed_turns() {
        let files = files_with_skills("spec-builder-sandbox");
        let fresh = plan(&files, crate::team::SPEC_BUILDER, "gpt-5.5", "medium", "bypassPermissions");
        let resumed = resume_worker_plan(fresh.clone(), "original-thread").unwrap();
        for launch in [fresh, resumed] {
            assert!(launch.args.iter().any(|arg| arg == "--dangerously-bypass-approvals-and-sandbox"));
        }
        let _ = std::fs::remove_dir_all(&files);
    }

    #[test]
    fn a_claude_model_left_from_another_harness_is_not_passed() {
        let files = files_with_skills("claude-model");
        for model in ["sonnet", "claude-opus-4-6", ""] {
            assert_eq!(value_after(&plan(&files, "reviewer", model, "medium", "default").args, "-m"), None, "{model}");
        }
        let _ = std::fs::remove_dir_all(&files);
    }

    #[test]
    fn a_coordinator_turn_starts_then_resumes_its_thread() {
        let mut settings = Config::default().team.for_skill(crate::model::COORDINATOR, Path::new("/nonexistent"));
        settings.harness = Harness::Codex;
        settings.model = "gpt-5.5".into();
        settings.effort = "high".into();
        settings.permission_mode = "default".into();
        let exe = Path::new("/bin/jg-team-dev");
        let first = coordinator_turn_args(exe, &settings, "ext-1", None, "-hello");
        assert_eq!(&first[..4], ["exec", "--json", "--ignore-user-config", "--skip-git-repo-check"]);
        assert!(first.contains(&"sandbox_mode=\"danger-full-access\"".to_string()), "{first:?}");
        assert_eq!(&first[first.len() - 2..], ["--", "-hello"]);
        let next = coordinator_turn_args(exe, &settings, "ext-1", Some("thread-9"), "msg");
        assert_eq!(&next[..2], ["exec", "resume"]);
        assert_eq!(&next[next.len() - 3..next.len() - 1], ["--", "thread-9"]);
        assert!(next.last().unwrap().contains("Ignore any earlier automatic reset notice."));
        assert!(next.last().unwrap().ends_with("\n\nmsg"));
        assert!(!next.iter().any(|a| a == "-s" || a == "-C"), "exec resume takes neither: {next:?}");
        settings.permission_mode = "bypassPermissions".into();
        let bypass = coordinator_turn_args(exe, &settings, "ext-1", None, "x");
        assert!(bypass.contains(&"--dangerously-bypass-approvals-and-sandbox".to_string()));
        assert!(!bypass.iter().any(|a| a.starts_with("sandbox_mode")));
    }

    #[test]
    fn executor_mcp_configuration_does_not_forward_parent_credentials() {
        let settings = Config::default().team.for_skill(crate::model::COORDINATOR, Path::new("/nonexistent"));
        let args = coordinator_executor_turn_args(Path::new("/bin/jg-team-dev"), &settings, "ext-1", Some("thread"), "prompt");
        let forwarded = args.iter().find(|arg| arg.contains(".env_vars=")).unwrap();
        assert!(forwarded.contains(crate::sandbox_token::EXECUTOR_ENV));
        assert!(!forwarded.contains(crate::sandbox_token::ENV));
        assert!(!forwarded.contains(crate::sandbox_token::HOST_ENV));
        assert_eq!(&args[args.len() - 3..args.len() - 1], ["--", "thread"]);
        assert!(args.last().unwrap().ends_with("\n\nprompt"));
        assert_eq!(&args[..2], ["exec", "resume"]);
        let desktop = coordinator_executor_turn_args(Path::new("/bin/jg-team-dev"), &settings, "ext-1", Some("desktop"), "hi");
        assert_eq!(&desktop[desktop.len() - 3..desktop.len() - 1], ["--", "desktop"]);
        assert!(desktop.last().unwrap().ends_with("\n\nhi"));
    }

    #[test]
    fn a_completed_turn_gives_the_last_message_and_tokens() {
        let out = r#"{"type":"thread.started","thread_id":"01a2387a-fdc6"}
{"type":"turn.started"}
{"type":"item.completed","item":{"id":"item_0","type":"reasoning","text":"thinking"}}
{"type":"item.completed","item":{"id":"item_1","type":"command_execution","command":"git status","aggregated_output":"","exit_code":0,"status":"completed"}}
{"type":"item.completed","item":{"id":"item_2","type":"agent_message","text":"first"}}
{"type":"item.completed","item":{"id":"item_3","type":"agent_message","text":"done\n```json\n{}\n```"}}
{"type":"turn.completed","usage":{"input_tokens":12000,"cached_input_tokens":3000,"output_tokens":42}}"#;
        let o = Codex.parse_result(out, "", true);
        assert_eq!((o.ok, o.text.as_str(), o.cost_usd, o.tokens_in, o.tokens_out), (true, "done\n```json\n{}\n```", None, Some(12000), Some(42)));
        assert_eq!(o.conversation.as_deref(), Some("01a2387a-fdc6"));
    }

    #[test]
    fn the_0_173_smoke_run_output_parses() {
        // `codex exec --json` (codex-cli 0.173.0, gpt-6-luna, low), command output trimmed.
        let out = r#"{"type":"thread.started","thread_id":"01a238b7-a58d-7942-ab6a-a24ad471d9e2"}
{"type":"turn.started"}
{"type":"item.started","item":{"id":"item_0","type":"command_execution","command":"/bin/zsh -lc 'git status --short'","aggregated_output":"","exit_code":null,"status":"in_progress"}}
{"type":"item.completed","item":{"id":"item_0","type":"command_execution","command":"/bin/zsh -lc 'git status --short'","aggregated_output":"","exit_code":0,"status":"completed"}}
{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"ok"}}
{"type":"turn.completed","usage":{"input_tokens":29979,"cached_input_tokens":26240,"cache_write_input_tokens":0,"output_tokens":57,"reasoning_output_tokens":0}}"#;
        let o = Codex.parse_result(out, "", true);
        assert_eq!((o.ok, o.text.as_str(), o.tokens_in, o.tokens_out), (true, "ok", Some(29979), Some(57)));
        assert_eq!(o.conversation.as_deref(), Some("01a238b7-a58d-7942-ab6a-a24ad471d9e2"));
    }

    #[test]
    fn reconnect_before_a_completed_reply_preserves_the_result() {
        let out = r#"{"type":"thread.started","thread_id":"thread-retry"}
{"type":"turn.started"}
{"type":"item.completed","item":{"type":"agent_message","text":"Checking the model"}}
{"type":"error","message":"Reconnecting... 1/5 (Selected model is at capacity. Please try a different model.)"}
{"type":"error","message":"Reconnecting... 2/5"}
{"type":"item.completed","item":{"type":"assistant_message","text":"Model verified"}}
{"type":"turn.completed","usage":{"input_tokens":126,"output_tokens":35}}"#;
        let result = Codex.parse_result(out, "", true);
        assert_eq!((result.ok, result.text.as_str()), (true, "Model verified"));
        assert_eq!(result.conversation.as_deref(), Some("thread-retry"));
        assert_eq!((result.tokens_in, result.tokens_out), (Some(126), Some(35)));
        assert!(!Codex.parse_result(out, "", false).ok);
    }

    #[test]
    fn reconnect_requires_a_new_reply_and_completion_in_the_same_turn() {
        let retry = r#"{"type":"error","message":"Reconnecting... 1/5"}"#;
        let reply = r#"{"type":"item.completed","item":{"type":"agent_message","text":"Done"}}"#;
        let completed = r#"{"type":"turn.completed"}"#;
        let started = r#"{"type":"turn.started"}"#;
        let blank = r#"{"type":"item.completed","item":{"type":"agent_message","text":" "}}"#;
        let other = r#"{"type":"error","message":"Service unavailable"}"#;
        let failed = r#"{"type":"turn.failed","error":{"message":"Retries exhausted"}}"#;
        for stream in [
            vec![retry, reply],
            vec![reply, retry, completed],
            vec![retry, blank, completed],
            vec![reply, completed, retry],
            vec![retry, started, reply, completed],
            vec![retry, completed, reply, completed],
            vec![retry, reply, completed, r#"{"type":"turn.failed"}"#],
            vec![retry, reply, completed, r#"{"type":"error"}"#],
            vec![other, reply, completed],
            vec![retry, reply, other, completed],
            vec![retry, reply, completed, failed],
        ] {
            assert!(!Codex.parse_result(&stream.join("\n"), "", true).ok, "{stream:?}");
        }
        let result = Codex.parse_result(&[retry, failed].join("\n"), "", true);
        assert_eq!((result.ok, result.text.as_str()), (false, "Retries exhausted"));
    }

    #[test]
    fn a_failed_turn_fails_even_with_exit_status_zero() {
        // The smoke run with an expired login (codex-cli 0.129.0) exited 0.
        let out = r#"{"type":"thread.started","thread_id":"01a2387a-fdc6-7ee3-9f61-fdaa78e32180"}
{"type":"turn.started"}
{"type":"error","message":"Your access token could not be refreshed. Please log out and sign in again."}
{"type":"turn.failed","error":{"message":"Your access token could not be refreshed. Please log out and sign in again."}}"#;
        let o = Codex.parse_result(out, "", true);
        assert_eq!((o.ok, o.text.as_str()), (false, "Your access token could not be refreshed. Please log out and sign in again."));
        let cut = Codex.parse_result("{\"type\":\"turn.started\"}", "killed", true);
        assert_eq!((cut.ok, cut.text.as_str()), (false, "killed"));
        let nothing = Codex.parse_result("", "Error: not logged in", false);
        assert_eq!((nothing.ok, nothing.text.as_str()), (false, "Error: not logged in"));
    }
}
