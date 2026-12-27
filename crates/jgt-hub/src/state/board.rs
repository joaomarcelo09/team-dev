//! The Board: tasks, their activity log, and the gates the team cannot skip (K6, K8, K10, K12,
//! K17, and the team-efficiency flow D3/D4: one automatic fix round). Every rule lives here, in the hub, so the app, the CLI, the MCP tools and a raw HTTP
//! client all get the same answers. The user may move any task anywhere (K7); a move that skips a
//! gate is allowed and logged with the gate it skipped.

use super::merge_verification::{
    MergeVerificationFailure, VerifiedTaskMerge, pr_number_from_url,
    single_repository_workspace, task_worktree_head, task_worktree_head_tree,
    verify_conflict_head, verify_task_conflict, verify_task_merge,
};
use super::{Hub, HubError, HubResult};
use crate::db::{Board, NewTask};
use jgt_core::{
    Actor, Finding, REVIEW_SKIPPED, ROUND_LIMIT, ReviewBoundary, ReviewDecision, ReviewResult, Session, Severity,
    Task, TaskEvent, TaskEventKind, TaskPriority, TaskStatus, TestResult, TestStatus, WaitingKind,
    api::*, config::TeamType, follow_up_priority, now_ms, parse_task_key, review_skip_reason,
};
use serde_json::json;
use std::{
    path::Path,
    time::{Duration, Instant},
};

/// The workspace key the hub stores: the folder without a trailing slash (`/` stays `/`),
/// with worktree paths mapped back to their root project folder.
pub fn normalize_workspace(workspace: &str) -> String {
    jgt_core::team::project_folder(workspace).to_string()
}

/// Logged on a task when a queue message or a comment has no Coordinator to go to.
pub const NO_COORDINATOR: &str = "No Coordinator is running for this folder";

/// Done tasks are archived (kept, hidden) this long after they got there (K15).
pub const ARCHIVE_AFTER_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// How long after a usage limit resets the hub wakes the Coordinator to resume (PRD E7).
pub const RESUME_AFTER_MS: i64 = 2 * 60 * 1000;

/// How long a task sits in Working, Testing or Review with no worker running before the hub pings the Coordinator.
pub const STALLED_AFTER_MS: i64 = 10 * 60 * 1000;

/// How long before re-pinging a stalled card that has not changed.
pub const STALLED_REPING_AFTER_MS: i64 = 30 * 60 * 1000;

fn valid_pr_url(value: &str) -> bool {
    value.parse::<axum::http::Uri>().ok().is_some_and(|uri| {
        uri.scheme_str() == Some("https")
            && uri
                .authority()
                .is_some_and(|authority| !authority.host().is_empty())
    })
}

/// A GitHub PR creation shortcut can give way to a numbered PR for the same repository.
fn replaces_github_pr_shortcut(old: &str, new: &str, branch: &str) -> bool {
    let Some((repository, number)) = new
        .strip_prefix("https://github.com/")
        .and_then(|path| path.split_once("/pull/"))
    else {
        return false;
    };
    let Some((owner, repo)) = repository.split_once('/') else {
        return false;
    };
    let valid_component = |name: &str| {
        !matches!(name, "" | "." | "..")
            && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    };
    valid_component(owner)
        && valid_component(repo)
        && number.bytes().all(|byte| byte.is_ascii_digit())
        && number.parse::<u64>().is_ok_and(|n| n > 0)
        && !branch.is_empty()
        && old == format!("https://github.com/{repository}/pull/new/{branch}")
}

fn set_prerequisites(b: &Board, task: &Task, keys: &[String]) -> HubResult<()> {
    let mut ids = std::collections::BTreeSet::new();
    for key in keys {
        let number = parse_task_key(key).ok_or_else(|| HubError::BadRequest(format!("invalid prerequisite key {key}")))?;
        let prerequisite = b.task_by_key(&task.workspace, number)?
            .ok_or_else(|| HubError::BadRequest(format!("prerequisite {key} is not on this Board")))?;
        if prerequisite.archived && prerequisite.status != TaskStatus::Done {
            return Err(HubError::BadRequest(format!("prerequisite {key} is archived before completion")));
        }
        if b.dependency_would_cycle(&task.id, &prerequisite.id)? {
            return Err(HubError::Conflict(format!("prerequisite {key} would create a dependency cycle")));
        }
        ids.insert(prerequisite.id);
    }
    b.c.execute("DELETE FROM task_dependencies WHERE task_id = ?1", [&task.id])?;
    for id in ids {
        b.c.execute("INSERT INTO task_dependencies(task_id, prerequisite_id) VALUES (?1, ?2)", rusqlite::params![task.id, id])?;
    }
    Ok(())
}

fn ensure_prerequisites_done(task: &Task) -> HubResult<()> {
    if task.blocked_by.is_empty() {
        Ok(())
    } else {
        Err(HubError::Conflict(format!("{} is blocked by unfinished prerequisites: {}", task.key, task.blocked_by.join(", "))))
    }
}

pub(super) fn ensure_task_can_run(task: &Task) -> HubResult<()> {
    if task.status == TaskStatus::Approved || (task.group.is_some() && task.status == TaskStatus::Done) {
        return Err(HubError::Conflict("this group card has finished implementation".into()));
    }
    if task.status == TaskStatus::Blocked {
        return Err(HubError::Conflict(format!("{} is Blocked; resolve its blocker before starting work", task.key)));
    }
    ensure_prerequisites_done(task)?;
    if task.dependency_paused {
        return Err(HubError::Conflict(format!("{} must reacquire a WIP slot before continuing", task.key)));
    }
    Ok(())
}

fn valid_repository_key(key: &str) -> bool {
    !key.is_empty()
        && key != "."
        && key != ".."
        && key.trim() == key
        && !key.chars().any(|c| c.is_control() || c == '/' || c == '\\')
}

fn independent_hidden_column(status: TaskStatus) -> bool {
    matches!(
        status,
        TaskStatus::ToCommit | TaskStatus::ToPush | TaskStatus::ToOpenPr
    )
}

fn independent_merge_conflict(reason: &str) -> HubError {
    HubError::Conflict(format!(
        "independent tasks cannot move to Done until the hub can verify that the matching pull request is merged: {reason}"
    ))
}

fn task_worktrees(task: &Task) -> HubResult<Vec<(std::path::PathBuf, String)>> {
    let name = task.worktree.clone().unwrap_or_else(|| task.key.to_lowercase());
    jgt_core::team::check_worktree_name(&name).map_err(HubError::Conflict)?;
    let workspace = Path::new(&task.workspace);
    let base = workspace.join(".team/worktrees").join(&name);
    let mut sources = Vec::new();
    if workspace.join(".git").exists() {
        sources.push(workspace.to_path_buf());
    } else {
        let entries = std::fs::read_dir(workspace).map_err(|_| HubError::Conflict("cannot read task workspace".into()))?;
        for entry in entries.flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_dir()) && !entry.file_name().to_string_lossy().starts_with('.') && path.join(".git").exists() {
                sources.push(path);
            }
        }
        sources.sort();
    }
    if sources.is_empty() { return Err(HubError::Conflict("task workspace has no repository".into())); }
    let mut result = Vec::new();
    for source in sources {
        let path = if source == workspace { base.clone() } else { base.join(source.file_name().ok_or_else(|| HubError::Conflict("invalid repository".into()))?) };
        let legacy = format!("jgt/{name}");
        let branch = jgt_core::task_branch::resolve(workspace, &source, &path, &name, task.branch_owner(), Some(&legacy)).map_err(HubError::Conflict)?;
        result.push((path, branch));
    }
    Ok(result)
}

fn task_worktree_branch(task: &Task, expected: &str) -> HubResult<String> {
    let path = Path::new(&task.workspace).join(".team/worktrees").join(task.worktree.clone().unwrap_or_else(|| task.key.to_lowercase()));
    if !path.exists() && task.worktree.is_none() { return Ok(expected.into()); }
    let repos = task_worktrees(task)?;
    let branch = &repos[0].1;
    if repos.iter().any(|(_, b)| b != branch) { return Err(HubError::Conflict("task repositories have different branches".into())); }
    Ok(branch.clone())
}

fn conflict_base(task: &Task, requested: &str) -> HubResult<String> {
    single_repository_workspace(task).map_err(|_| HubError::Conflict("merge repair needs a single task repository".into()))?;
    let [(path, _)] = task_worktrees(task)?.try_into().map_err(|_| HubError::Conflict("merge repair needs one task worktree".into()))?;
    let git = |args: &[&str]| -> HubResult<String> {
        let out = std::process::Command::new("git").arg("-C").arg(&path).args(args).output()
            .map_err(|_| HubError::Conflict("could not verify task worktree".into()))?;
        if !out.status.success() { return Err(HubError::Conflict("could not verify the fetched default branch or task worktree".into())); }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    };
    let reference = git(&["symbolic-ref", "refs/remotes/origin/HEAD"])?;
    let branch = reference.strip_prefix("refs/remotes/origin/")
        .ok_or_else(|| HubError::Conflict("origin HEAD does not name a default branch".into()))?;
    let merge_head = git(&["rev-parse", "--path-format=absolute", "--git-path", "MERGE_HEAD"])?;
    if git(&["rev-parse", "--verify", &format!("{reference}^{{commit}}")])? != requested
        || Path::new(&merge_head).exists()
        || !git(&["status", "--porcelain", "--untracked-files=all", "--ignore-submodules=none"])?.is_empty()
    {
        return Err(HubError::Conflict("merge repair needs the exact fetched default head and a clean task worktree".into()));
    }
    Ok(branch.to_owned())
}

fn current_conflict_repair(b: &Board, task: &Task) -> HubResult<Option<TaskEvent>> {
    Ok(b.events(&task.id)?.into_iter().rev()
        .find(|event| event.kind == TaskEventKind::Moved && event.meta["to"] == "working")
        .filter(|event| event.body == "verified merge conflict"))
}

fn require_unrecorded_conflict_snapshot(task: &Task, head: &str) -> HubResult<()> {
    use jgt_core::commit_plan::{epoch_base, epoch_rounds, epochs};
    let [(path, _)] = task_worktrees(task)?.try_into()
        .map_err(|_| HubError::Conflict("conflict refresh needs one task worktree".into()))?;
    let invalid = |_| HubError::Conflict("could not verify the conflict snapshot state".into());
    if let Some(epoch) = epochs(&path, &task.key).map_err(invalid)?.last().copied()
        && epoch_base(&path, &task.key, epoch).map_err(invalid)? == head
        && epoch_rounds(&path, &task.key, epoch).map_err(invalid)?.values()
            .any(|round| round.source_round == 1 && round.merge_parent.is_some())
    {
        return Err(HubError::Conflict("finish the existing saved merge resolution before refreshing the base".into()));
    }
    Ok(())
}

fn verify_review_only_worktrees(task: &Task) -> HubResult<()> {
    use jgt_core::commit_plan::{commit_tree, epoch_base, epoch_rounds, epochs, head_commit};
    let rejected = || HubError::Conflict("review-only work requires a clean task branch at its original snapshot base".into());
    for (path, _) in task_worktrees(task)? {
        let epoch = *epochs(&path, &task.key).map_err(|_| rejected())?.last().ok_or_else(rejected)?;
        let base = epoch_base(&path, &task.key, epoch).map_err(|_| rejected())?;
        let rounds = epoch_rounds(&path, &task.key, epoch).map_err(|_| rejected())?;
        let tree = commit_tree(&path, &base).map_err(|_| rejected())?;
        if head_commit(&path).map_err(|_| rejected())? != base
            || rounds.len() != 1
            || !rounds.values().all(|round| round.source_round == 1
                && round.start.as_deref() == Some(tree.as_str())
                && round.end.as_deref().is_none_or(|end| end == tree))
        {
            return Err(rejected());
        }
        let git = |args: &[&str]| {
            std::process::Command::new("git").arg("-C").arg(&path).args(args).output()
                .map_err(|_| rejected())
        };
        let merged = git(&["merge-base", "--is-ancestor", &base, "refs/remotes/origin/HEAD"])?;
        let status = git(&["status", "--porcelain", "--untracked-files=all", "--ignore-submodules=none"])?;
        if !merged.status.success() || !status.status.success() || !status.stdout.is_empty() {
            return Err(rejected());
        }
    }
    Ok(())
}

fn boundary_matches_worktree(task: &Task, boundary: &ReviewBoundary) -> HubResult<()> {
    let repos = task_worktrees(task)?;
    if boundary.repositories.is_empty() && repos.len() != 1 {
        return Err(HubError::Conflict("multi-repository boundaries require a commit for every repository".into()));
    }
    if !boundary.repositories.is_empty() && (boundary.repositories.len() != repos.len() || !boundary.commit_id.is_empty()) {
        return Err(HubError::Conflict("boundary repository mapping is incomplete or ambiguous".into()));
    }
    for (path, branch) in repos {
        if branch != boundary.branch { return Err(HubError::Conflict("boundary branch does not match task repository".into())); }
        let name = if Path::new(&task.workspace).join(".git").exists() { ".".to_string() } else {
            path.file_name().ok_or_else(|| HubError::Conflict("invalid repository name".into()))?.to_string_lossy().into_owned()
        };
        let commit = if boundary.repositories.is_empty() { &boundary.commit_id } else {
            boundary.repositories.get(&name).ok_or_else(|| HubError::Conflict("boundary repository mapping is missing".into()))?
        };
        let output = std::process::Command::new("git").arg("-C").arg(&path).args(["rev-parse", "HEAD"]).output()
            .map_err(|_| HubError::Conflict("cannot check review commit".into()))?;
        if output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == *commit {
            let epoch = jgt_core::commit_plan::epochs(&path, &task.key)
                .ok().and_then(|epochs| epochs.last().copied())
                .ok_or_else(|| HubError::Conflict("reviewed snapshot is missing".into()))?;
            let base = jgt_core::commit_plan::epoch_base(&path, &task.key, epoch)
                .map_err(|_| HubError::Conflict("reviewed snapshot base is missing".into()))?;
            let ancestor = std::process::Command::new("git").arg("-C").arg(&path).args(["merge-base", "--is-ancestor", &base, "HEAD"]).status()
                .map_err(|_| HubError::Conflict("cannot check review history".into()))?;
            if !ancestor.success() { return Err(HubError::Conflict("review commit is unrelated to the snapshot".into())); }
            let rounds = jgt_core::commit_plan::epoch_rounds(&path, &task.key, epoch)
                .map_err(|_| HubError::Conflict("reviewed snapshot is invalid".into()))?;
            let last = rounds.values().last().ok_or_else(|| HubError::Conflict("reviewed snapshot is missing".into()))?;
            let tree = std::process::Command::new("git").arg("-C").arg(&path).args(["rev-parse", "HEAD^{tree}"]).output()
                .map_err(|_| HubError::Conflict("cannot check review tree".into()))?;
            let tree_id = String::from_utf8_lossy(&tree.stdout);
            let current = last.source_round == task.snapshot_round()
                && last.end.as_deref() == Some(tree_id.trim());
            // A user can request a fix immediately after re-reviewing an unchanged
            // commit. Recover only that latest completed review for the next reviewer.
            // A completed correction review still requires its own matching HEAD.
            let repeated = || {
                if boundary.cycle <= 1 || boundary.round != 1 || task.snapshot_round() != 2
                    || task.review_result.is_some() || task.pipeline_fix_rounds != 0
                    || last.source_round != 2 || rounds.len() != 2 || base != *commit {
                    return false;
                }
                let Some((_, first)) = rounds.first_key_value() else { return false; };
                let id = Some(tree_id.trim());
                first.start.as_deref() == id && first.end.as_deref() == id
                    && last.start.as_deref() == id && last.merge_parent.is_none()
                    && first.number.checked_add(1) == Some(last.number)
                    && jgt_core::commit_plan::repeats_recorded_commit(
                        &path, &task.key, epoch, first, &base, tree_id.trim(),
                    ).unwrap_or(false)
            };
            if !tree.status.success() || (!current && !repeated()) {
                return Err(HubError::Conflict("review commit does not match the reviewed snapshot".into()));
            }
        } else { return Err(HubError::Conflict("review commit must be the current HEAD of its task repository".into())); }
    }
    Ok(())
}

/// Recheck the approved commit against the live worktree before handing it to
/// the next member. Each member has its own epoch namespace on the shared branch.
fn verify_group_review(b: &Board, task: &Task) -> HubResult<()> {
    let group = task.group.as_ref().ok_or(HubError::NotFound("implementation"))?;
    let review = task.review_result.as_ref().filter(|r| {
        r.decision == ReviewDecision::Approved && r.round == task.round().0
    }).ok_or_else(|| HubError::Conflict("current review approval required".into()))?;
    if task.status != TaskStatus::Review || task.archived || task.current_worker.is_some() || task.waiting.is_some() {
        return Err(HubError::Conflict("finish the review and stop its workers before approval".into()));
    }
    let boundary = b.review_boundary(&task.id, b.review_cycle(&task.id)?, review.round)?
        .ok_or_else(|| HubError::Conflict("save the approved commit boundary first".into()))?;
    boundary_matches_worktree(task, &boundary)?;
    let previous = if group.ordinal > 1 {
        let id: String = b.c.query_row("SELECT task_id FROM implementation_members WHERE delivery_id=?1 AND ordinal=?2",
            rusqlite::params![group.delivery_id, group.ordinal as i64 - 1], |r| r.get(0))?;
        let prior = b.task(&id)?.ok_or(HubError::NotFound("previous member"))?;
        if prior.status != TaskStatus::Approved { return Err(HubError::Conflict("previous member is not approved".into())); }
        Some(b.review_boundary(&id, b.review_cycle(&id)?, prior.round().0)?
            .ok_or_else(|| HubError::Conflict("missing previous member boundary".into()))?)
    } else { None };
    for (path, _) in task_worktrees(task)? {
        use jgt_core::commit_plan::{epochs, epoch_base, verify_committed_plan};
        verify_committed_plan(&path, &task.key).map_err(|e| HubError::Conflict(e.to_string()))?;
        if let Some(prior) = &previous {
            let epoch = epochs(&path, &task.key).map_err(|e| HubError::Conflict(e.to_string()))?
                .into_iter().next().ok_or_else(|| HubError::Conflict("missing group snapshot".into()))?;
            let base = epoch_base(&path, &task.key, epoch).map_err(|e| HubError::Conflict(e.to_string()))?;
            let repo = if Path::new(&task.workspace).join(".git").exists() { "." }
                else { path.file_name().and_then(|s| s.to_str()).unwrap_or_default() };
            if prior.repositories.get(repo).unwrap_or(&prior.commit_id) != &base {
                return Err(HubError::Conflict("member must start at the preceding approved commit".into()));
            }
        }
    }
    Ok(())
}

pub(crate) fn reviewed_snapshot(b: &Board, task: &Task) -> Option<String> {
    let name = task
        .worktree
        .as_deref()
        .map(str::to_owned)
        .unwrap_or_else(|| task.key.to_lowercase());
    let mut components = Path::new(&name).components();
    if !matches!(components.next(), Some(std::path::Component::Normal(_)))
        || components.next().is_some()
    {
        return None;
    }
    let path = Path::new(&task.workspace)
        .join(".team/worktrees")
        .join(name);
    let epochs = jgt_core::commit_plan::epochs(&path, &task.key).ok()?;
    let epoch = *epochs.last()?;
    let rounds = jgt_core::commit_plan::epoch_rounds(&path, &task.key, epoch).ok()?;
    let last = rounds.values().last()?;
    if last.source_round != task.snapshot_round() {
        return None;
    }
    let end = last.end.as_ref()?;
    if jgt_core::commit_plan::commit_plan(&path, &task.key).is_ok() {
        return Some(end.clone());
    }
    // A review-boundary commit can already have advanced HEAD beyond the plan's base. The
    // recorded boundary must still name this exact task, round, branch, commit and snapshot;
    // changes after that commit must not become authorized by the earlier review.
    let review = task.review_result.as_ref()?;
    let cycle = b.review_cycle(&task.id).ok()?;
    let boundary = b.review_boundary(&task.id, cycle, review.round).ok()??;
    boundary_matches_worktree(task, &boundary).ok()?;
    if jgt_core::commit_plan::tree(&path).ok()?.as_str() != end {
        return None;
    }
    Some(end.clone())
}

/// `meta.usage_limit` of a `worker_finished` event: (resets, until, resume brief path).
fn usage_limit(meta: &serde_json::Value) -> Option<(String, Option<i64>, Option<String>)> {
    let limit = meta.get("usage_limit").filter(|l| l.is_object())?;
    let resets = limit
        .get("resets")
        .and_then(|r| r.as_str())
        .unwrap_or("later")
        .to_string();
    let until = limit.get("until").and_then(|u| u.as_i64());
    let resume = limit
        .get("resume_brief")
        .and_then(|p| p.as_str())
        .map(str::to_owned);
    Some((resets, until, resume))
}

/// Moves that are the user's to make (Backlog and On Queue are theirs, and reopening a Done task):
/// never logged as skipping a gate.
fn users_own_move(from: TaskStatus, to: TaskStatus) -> bool {
    use TaskStatus::*;
    if matches!(
        (from, to),
        (Backlog, OnQueue) | (OnQueue, Backlog) | (Done, OnQueue)
    ) {
        return true;
    }
    if from.is_git_stage() {
        if to == OnQueue {
            return true;
        }
        if to.is_past_review() && to.index() > from.index() {
            return true;
        }
    }
    false
}

/// The step of a git column in words, for messages to the user: "open the pull request".
fn git_step_words(status: TaskStatus) -> &'static str {
    match status {
        TaskStatus::ToCommit => "commit",
        TaskStatus::ToPush => "push",
        TaskStatus::ToOpenPr => "open the pull request",
        TaskStatus::ToMerge => "merge the pull request",
        _ => "",
    }
}

/// The step of a git column as a thing to OK: "opening the pull request".
fn git_step_noun(status: TaskStatus) -> &'static str {
    match status {
        TaskStatus::ToCommit => "the commit",
        TaskStatus::ToPush => "the push",
        TaskStatus::ToOpenPr => "opening the pull request",
        TaskStatus::ToMerge => "merging the pull request",
        _ => "it",
    }
}

/// `git_steps` tokens in words, for the Done notification: "commit, push, open PR, merge PR".
fn git_step_list(steps: &[String]) -> String {
    steps
        .iter()
        .map(|s| s.replace("_pr", " PR").replace('_', " "))
        .collect::<Vec<_>>()
        .join(", ")
}

/// What the workspace's repository can do for the git steps: whether it has a remote, and whether
/// `gh` is on PATH. A folder that is not a git repository is not checked (both stay true).
/// Spawns `git`, so it is called outside the Board transaction.
pub(crate) fn git_caps(workspace: &str) -> jgt_core::config::GitCaps {
    use jgt_core::config::GitCaps;
    let remotes = std::process::Command::new("git")
        .arg("-C")
        .arg(workspace)
        .arg("remote")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();
    match remotes {
        Ok(out) if out.status.success() => GitCaps {
            remote: !String::from_utf8_lossy(&out.stdout).trim().is_empty(),
            gh: jgt_core::launch::which("gh").is_some(),
        },
        _ => GitCaps::default(),
    }
}

/// Roles whose results the hub records: coder records tests, reviewer records reviews.
const TEST_ROLES: &[&str] = &["coder"];
const REVIEW_ROLES: &[&str] = &["reviewer"];

/// What a Board write changed, published once its transaction committed.
#[derive(Default)]
struct Changes {
    tasks: Vec<String>,
    events: Vec<TaskEvent>,
}

impl Changes {
    fn task(&mut self, id: &str) {
        if !self.tasks.iter().any(|t| t == id) {
            self.tasks.push(id.to_string());
        }
    }

    /// Writes a row of the task's activity log.
    fn log(
        &mut self,
        b: &Board,
        task_id: &str,
        kind: TaskEventKind,
        actor: &Actor,
        body: &str,
        meta: serde_json::Value,
    ) -> rusqlite::Result<()> {
        self.task(task_id);
        self.events
            .push(b.insert_event(task_id, kind, actor, body, &meta)?);
        Ok(())
    }
}

/// Renders review findings as markdown, for a follow-up task's description.
fn render_findings(findings: &[Finding]) -> String {
    findings
        .iter()
        .map(|f| {
            let mut line = String::from("- ");
            if !f.location.is_empty() {
                line.push_str(&format!("`{}`: ", f.location));
            }
            line.push_str(f.problem.trim());
            if !f.required_action.trim().is_empty() {
                line.push_str(&format!(" — {}", f.required_action.trim()));
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn validate_findings(input: &[FindingInput]) -> HubResult<Vec<Finding>> {
    input
        .iter()
        .enumerate()
        .map(|(i, f)| {
            let n = i + 1;
            let label = f.severity.as_deref().map(Severity::from_label);
            // `severity: critical` is enough; otherwise mark `critical` directly.
            let critical = f
                .critical
                .or(label.map(|l| l == Severity::Critical))
                .ok_or_else(|| {
                    HubError::BadRequest(format!(
                        "finding {n}: mark it critical or non-critical (K17)"
                    ))
            })?;
            let severity = if critical {
                "critical".to_string()
            } else {
                match f.severity.as_deref().map(|s| s.trim().to_ascii_lowercase()) {
                    Some(s) if s == "critical" => "high".to_string(),
                    Some(s) if !s.is_empty() => s,
                    _ => "other".to_string(),
                }
            };
            if critical && f.category.is_none() {
                return Err(HubError::BadRequest(format!(
                    "finding {n} is critical: give its category ({})",
                    jgt_core::FindingCategory::ALL
                        .iter()
                        .map(|c| c.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )));
            }
            if f.problem.trim().is_empty() {
                return Err(HubError::BadRequest(format!(
                    "finding {n}: describe the problem"
                )));
            }
            Ok(Finding {
                critical,
                category: f.category,
                severity: Some(severity),
                location: f.location.clone(),
                problem: f.problem.clone(),
                required_action: f.required_action.clone(),
            })
        })
        .collect()
}

impl Hub {
    fn publish(&self, changes: Changes) {
        self.bump();
        for id in &changes.tasks {
            if let Ok(Some(task)) = self.db.board::<_, rusqlite::Error>(|b| b.task(id)) {
                self.emit(jgt_core::Event::Task { task });
            }
        }
        for event in changes.events {
            self.emit(jgt_core::Event::TaskEvent { event });
        }
    }

    /// Who sends a Board request. A session is the workspace's Coordinator, or a worker; any other
    /// Coordinator (another folder, retired) is refused.
    pub fn actor(&self, req: &ActorRequest, workspace: &str) -> HubResult<Actor> {
        let id = match req {
            ActorRequest::User => return Ok(Actor::User),
            ActorRequest::Session { session } => session,
        };
        let session = self
            .db
            .session(id)?
            .ok_or_else(|| HubError::Forbidden(format!("unknown session {id}")))?;
        if session.status == jgt_core::SessionStatus::Ended {
            return Err(HubError::Forbidden(format!(
                "session {} has ended",
                session.display_name()
            )));
        }
        if session.is_worker() {
            return Ok(Actor::Worker {
                session: session.id,
            });
        }
        if !session.is_coordinator() {
            return Err(HubError::Forbidden(session.not_coordinator_error()));
        }
        match self.db.current_coordinator(workspace)? {
            Some(current) if current.id == session.id => Ok(Actor::Coordinator {
                session: session.id,
            }),
            _ => Err(HubError::Forbidden(format!(
                "session {} is not the Coordinator of {workspace}",
                session.display_name()
            ))),
        }
    }

    /// Like `actor`, for requests that change the Board: workers only read it.
    fn writer(&self, req: &ActorRequest, workspace: &str) -> HubResult<Actor> {
        Self::writer_actor(self.actor(req, workspace)?)
    }

    fn writer_actor(actor: Actor) -> HubResult<Actor> {
        match actor {
            Actor::Worker { .. } => Err(HubError::Forbidden(
                "workers can read the Board but not change it; report to your Coordinator".into(),
            )),
            actor => Ok(actor),
        }
    }

    /// A task by id, or by key (`JGT-12`) within `workspace`.
    pub fn task(&self, id: &str, workspace: Option<&str>) -> HubResult<Task> {
        let key = parse_task_key(id);
        let workspace = if key.is_some() {
            Some(workspace.map(normalize_workspace).ok_or_else(|| {
                HubError::BadRequest(format!("pass the workspace to find {id}"))
            })?)
        } else {
            None
        };
        self.db.board(|b| {
            let found = match key {
                Some(number) => b.task_by_key(workspace.as_deref().unwrap(), number)?,
                None => b.task(id)?,
            };
            found.ok_or(HubError::NotFound("task"))
        })
    }

    /// Returns the current task cycle and a boundary recorded in that cycle, if any.
    pub fn review_task_branch(&self, task: &Task) -> HubResult<String> {
        task_worktree_branch(task, &task.configured_branch(&self.config().git))
    }

    pub fn review_boundary(&self, id: &str, workspace: Option<&str>, round: i64) -> HubResult<(i64, Option<ReviewBoundary>)> {
        let task = self.task(id, workspace)?;
        self.db.board(|b| {
            let cycle = b.review_cycle(&task.id)?;
            Ok((cycle, b.review_boundary(&task.id, cycle, round)?))
        })
    }

    /// Records a commit reported by the Coordinator for the latest completed review.
    pub fn record_review_boundary(&self, id: &str, workspace: Option<&str>, actor: &ActorRequest, boundary: &ReviewBoundary) -> HubResult<()> {
        let task = self.task(id, workspace)?;
        if !matches!(self.writer(actor, &task.workspace)?, Actor::Coordinator { .. }) {
            return Err(HubError::Forbidden("only the Coordinator can record a review boundary".into()));
        }
        let commits: Vec<&String> = if boundary.repositories.is_empty() { vec![&boundary.commit_id] } else { boundary.repositories.values().collect() };
        if commits.iter().any(|commit| !matches!(commit.len(), 40 | 64) || !commit.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())) {
            return Err(HubError::BadRequest("commit ID must be a full lowercase hexadecimal object ID".into()));
        }
        self.db.board(|b| {
            let task = b.task(&task.id)?.ok_or(HubError::NotFound("task"))?;
            let cycle = b.review_cycle(&task.id)?;
            if boundary.task_id != task.id || boundary.cycle != cycle || boundary.round < 1 {
                return Err(HubError::Conflict("boundary does not match the task, cycle, branch or review round".into()));
            }
            if task.review_history.last().map(|review| review.round) != Some(boundary.round) {
                return Err(HubError::Conflict("boundary requires the latest completed review round".into()));
            }
            boundary_matches_worktree(&task, boundary)?;
            if let Some(existing) = b.review_boundary(&task.id, cycle, boundary.round)? {
                return if existing == *boundary { Ok(()) } else { Err(HubError::Conflict("a different boundary is already recorded for this round".into())) };
            }
            let stored = if boundary.repositories.is_empty() { boundary.commit_id.clone() } else { serde_json::to_string(&boundary.repositories).map_err(|e| HubError::BadRequest(e.to_string()))? };
            b.c.execute("INSERT INTO task_review_boundaries (task_id, cycle, round, branch, commit_id) VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![boundary.task_id, cycle, boundary.round, boundary.branch, stored])?;
            Ok(())
        })
    }

    pub fn tasks(&self, workspace: &str, include_archived: bool) -> HubResult<Vec<Task>> {
        let workspace = normalize_workspace(workspace);
        if workspace.is_empty() {
            return Err(HubError::BadRequest("workspace is required".into()));
        }
        Ok(self
            .db
            .board::<_, rusqlite::Error>(|b| b.tasks(&workspace, include_archived))?)
    }

    /// Tasks visible to an actor. Users retain the whole Board; independent teams omit their
    /// three hidden git columns from agent listings.
    pub fn tasks_for_actor(
        &self,
        workspace: &str,
        include_archived: bool,
        actor: &Actor,
    ) -> HubResult<Vec<Task>> {
        let tasks = self.tasks(workspace, include_archived)?;
        if matches!(actor, Actor::User) {
            return Ok(tasks);
        }
        let team_type = self
            .config()
            .team
            .team_type_in(&self.data_dir, Path::new(&normalize_workspace(workspace)));
        if team_type != TeamType::Independent {
            return Ok(tasks);
        }
        Ok(tasks
            .into_iter()
            .filter(|task| !independent_hidden_column(task.status))
            .collect())
    }

    pub fn task_events(&self, id: &str, workspace: Option<&str>) -> HubResult<Vec<TaskEvent>> {
        let task = self.task(id, workspace)?;
        Ok(self
            .db
            .board::<_, rusqlite::Error>(|b| b.events(&task.id))?)
    }

    pub fn create_task(&self, req: &CreateTaskRequest) -> HubResult<Task> {
        let workspace = normalize_workspace(&req.workspace);
        if workspace.is_empty() {
            return Err(HubError::BadRequest("workspace is required".into()));
        }
        let title = req.title.trim();
        if title.is_empty() {
            return Err(HubError::BadRequest("a task needs a title".into()));
        }
        let actor = self.writer(&req.actor, &workspace)?;
        let status = req.status.unwrap_or(TaskStatus::Backlog);
        if !matches!(status, TaskStatus::Backlog | TaskStatus::OnQueue) {
            return Err(HubError::BadRequest(
                "new tasks go to Backlog or On Queue".into(),
            ));
        }
        if matches!(actor, Actor::Coordinator { .. }) && status != TaskStatus::Backlog {
            return Err(HubError::Forbidden(
                "the Coordinator creates tasks in Backlog; queue them with a move after planning"
                    .into(),
            ));
        }
        let parent = match req.parent_id.as_deref() {
            Some(p) => {
                let parent = self.task(p, Some(&workspace))?;
                if parent.workspace != workspace {
                    return Err(HubError::BadRequest(format!(
                        "{} belongs to another workspace",
                        parent.key
                    )));
                }
                Some(parent)
            }
            None => None,
        };
        let mut changes = Changes::default();
        let task = self.db.board(|b| {
            let task = b.insert_task(&NewTask {
                workspace: &workspace,
                title,
                description: &req.description,
                priority: req.priority.unwrap_or(TaskPriority::Normal),
                status,
                parent_id: parent.as_ref().map(|p| p.id.as_str()),
            })?;
            if !req.depends_on.is_empty() {
                set_prerequisites(b, &task, &req.depends_on)?;
            }
            let meta = json!({ "status": status, "parent_id": task.parent_id, "depends_on": req.depends_on });
            changes.log(b, &task.id, TaskEventKind::Created, &actor, "", meta)?;
            Ok::<_, HubError>(task)
        })?;
        self.publish(changes);
        self.task(&task.id, None)
    }

    pub fn patch_task(
        &self,
        id: &str,
        workspace: Option<&str>,
        req: &PatchTaskRequest,
    ) -> HubResult<Task> {
        let task = self.task(id, workspace)?;
        let actor = self.actor(&req.actor, &task.workspace)?;
        let coordinator_can_edit = matches!(actor, Actor::Coordinator { .. }) && self.plans_required()?;
        let worker_pr_registration = if let Actor::Worker { session } = &actor {
            let caller = self.session(session)?;
            let parent = caller.parent_id.as_deref().ok_or_else(|| HubError::Forbidden("Git worker has no Coordinator".into()))?;
            let allowed = caller.role.as_deref() == Some("git-coder")
                && caller.status.is_connected()
                && task.current_worker.as_deref() == Some(caller.external_id.as_str())
                && matches!(task.status, TaskStatus::ToOpenPr | TaskStatus::ToMerge)
                && !task.archived
                && matches!(self.actor(&ActorRequest::Session { session: parent.into() }, &task.workspace), Ok(Actor::Coordinator { .. }))
                && self.session(parent)?.status.is_connected()
                && req.pr_url.as_ref().is_some_and(|url| url.as_ref().is_some_and(|url| !url.trim().is_empty()))
                && req.title.is_none() && req.description.is_none() && req.priority.is_none()
                && req.details.is_none() && req.waiting.is_none() && req.run_id.is_none()
                && req.worktree.is_none() && req.pipeline_status.is_none() && req.repository_prs.is_none()
                && req.depends_on.is_none() && req.dependency_paused.is_none();
            if !allowed { return Err(HubError::Forbidden("only the active task Git worker may register its PR link".into())); }
            let started = self.task_events(&task.id, None)?.into_iter().rev().find(|event|
                matches!(event.kind, TaskEventKind::WorkerStarted | TaskEventKind::WorkerFinished)
                    && event.meta["worker"].as_str() == Some(caller.external_id.as_str()));
            if !started.is_some_and(|event| event.kind == TaskEventKind::WorkerStarted
                && matches!(event.actor, Actor::Coordinator { session } if session == parent)) {
                return Err(HubError::Forbidden("Git worker launch does not match this task".into()));
            }
            true
        } else { false };
        let user_fields =
            req.title.is_some() || req.description.is_some() || req.priority.is_some();
        let display_fields =
            req.pr_url.is_some() || req.pipeline_status.is_some() || req.repository_prs.is_some();
        if user_fields && actor != Actor::User && !coordinator_can_edit {
            return Err(HubError::Forbidden(
                "the title, description and priority belong to the user; write the plan in details"
                    .into(),
            ));
        }
        if coordinator_can_edit && matches!(req.waiting, Some(Some(_))) {
            return Err(HubError::Conflict("move the card to Blocked instead of waiting for a decision during execution".into()));
        }
        if display_fields && !worker_pr_registration && !matches!(&actor, Actor::Coordinator { .. }) {
            return Err(HubError::Forbidden(
                "PR and pipeline display metadata belong to the Coordinator".into(),
            ));
        }
        if !user_fields
            && !display_fields
            && req.details.is_none()
            && req.waiting.is_none()
            && req.run_id.is_none()
            && req.worktree.is_none()
            && req.depends_on.is_none()
            && req.dependency_paused.is_none()
        {
            return Err(HubError::BadRequest("nothing to change".into()));
        }
        if req
            .waiting
            .as_ref()
            .is_some_and(|w| w.as_ref().is_some_and(|w| w.reason.trim().is_empty()))
        {
            return Err(HubError::BadRequest(
                "say why the task waits for the user".into(),
            ));
        }
        let title = req.title.as_deref().map(str::trim);
        if title == Some("") {
            return Err(HubError::BadRequest("a task needs a title".into()));
        }
        let pr_url = req
            .pr_url
            .as_ref()
            .map(|url| url.as_deref().map(str::trim).filter(|url| !url.is_empty()));
        if pr_url.flatten().is_some_and(|url| !valid_pr_url(url)) {
            return Err(HubError::BadRequest(
                "a PR link must be an absolute HTTPS URL".into(),
            ));
        }
        if let Some(repositories) = &req.repository_prs {
            for (key, metadata) in repositories {
                if !valid_repository_key(key) {
                    return Err(HubError::BadRequest(
                        "a repository key must be a child repository name".into(),
                    ));
                }
                if metadata
                    .pr_url
                    .as_deref()
                    .is_some_and(|url| !valid_pr_url(url))
                {
                    return Err(HubError::BadRequest(
                        "a PR link must be an absolute HTTPS URL".into(),
                    ));
                }
            }
        }

        let wip_limit = self.config().team.wip_limit(Path::new(&task.workspace));
        let mut changes = Changes::default();
        self.db.board(|b| {
            // Re-read inside the transaction, and write only the requested columns: a move,
            // result or decision committed meanwhile keeps its rounds, results and flags.
            let expected_worker = task.current_worker.as_deref();
            let previous_pr_url = task.pr_url.as_deref();
            let mut task = b.task(&task.id)?.ok_or(HubError::NotFound("task"))?;
            self.require_plan_task(b, &task, &actor)?;
            if task.group.is_some() && (req.depends_on.is_some()
                || req.worktree.as_ref().is_some_and(|name| Some(name) != task.worktree.as_ref())
                    && (task.group_member() || task.integration())) {
                return Err(HubError::Conflict("the plan owns group dependencies and shared worktrees".into()));
            }
            if task.group_member() && (req.pr_url.is_some() || req.repository_prs.is_some() || req.pipeline_status.is_some()) {
                return Err(HubError::Conflict("record PR and CI metadata on the integration card".into()));
            }
            if worker_pr_registration {
                let conflict = || HubError::Conflict("task PR registration changed; ask the Coordinator to review it".into());
                if task.archived || task.current_worker.as_deref() != expected_worker
                    || !matches!(task.status, TaskStatus::ToOpenPr | TaskStatus::ToMerge) {
                    return Err(conflict());
                }
                let new_url = pr_url.flatten().ok_or_else(conflict)?;
                let current_url = task.pr_url.as_deref();
                if current_url != Some(new_url) {
                    if current_url != previous_pr_url {
                        return Err(conflict());
                    }
                    if let Some(old) = current_url {
                        let binding = b.task_merge_binding(&task.id)?.ok_or_else(conflict)?;
                        if binding.workspace != task.workspace || binding.task_key != task.key
                            || !replaces_github_pr_shortcut(old, new_url, &binding.branch) {
                            return Err(conflict());
                        }
                    }
                }
            }
            if req.depends_on.is_some() || req.dependency_paused.is_some() {
                if task.archived {
                    return Err(HubError::Conflict("archived tasks cannot change dependencies".into()));
                }
                if let Some(keys) = &req.depends_on {
                    set_prerequisites(b, &task, keys)?;
                    task = b.task(&task.id)?.ok_or(HubError::NotFound("task"))?;
                }
                if req.dependency_paused == Some(true) && !task.dependency_paused {
                    if task.status != TaskStatus::Working || task.blocked_by.is_empty() || task.current_worker.is_some() {
                        return Err(HubError::Conflict("only a Working task blocked by a prerequisite and without an active worker can release its WIP slot".into()));
                    }
                    b.c.execute("INSERT INTO task_dependency_pauses(task_id) VALUES (?1)", [&task.id])?;
                    task.dependency_paused = true;
                } else if req.dependency_paused == Some(false) && task.dependency_paused {
                    ensure_prerequisites_done(&task)?;
                    let busy = b.count_in_progress(&task.workspace, &task.id)?;
                    if busy >= i64::from(wip_limit) {
                        return Err(HubError::Conflict(format!("WIP limit reached: {busy} task(s) in progress, the limit is {wip_limit}")));
                    }
                    b.c.execute("DELETE FROM task_dependency_pauses WHERE task_id = ?1", [&task.id])?;
                    task.dependency_paused = false;
                }
                if req.depends_on.is_some() && !matches!(task.status, TaskStatus::Backlog | TaskStatus::OnQueue)
                    && !task.dependency_paused {
                    ensure_prerequisites_done(&task)?;
                }
                changes.log(b, &task.id, TaskEventKind::Edited, &actor, "Task dependencies updated",
                    json!({ "depends_on": task.depends_on, "dependency_paused": task.dependency_paused }))?;
            }
            if req.waiting.is_some()
                && actor != Actor::User
                && task
                    .waiting
                    .as_ref()
                    .is_some_and(|w| w.kind == WaitingKind::UsageLimit)
            {
                return Err(HubError::Conflict(format!(
                    "{} waits for the usage limit to reset; the hub clears it and wakes you then",
                    task.key
                )));
            }
            let mut edited = vec![];
            if let Some(title) = title {
                task.title = title.to_string();
                edited.push("title");
            }
            if let Some(description) = &req.description {
                task.description = description.clone();
                edited.push("description");
            }
            if let Some(priority) = req.priority {
                task.priority = priority;
                edited.push("priority");
            }
            if let Some(details) = &req.details {
                task.details = Some(details.clone()).filter(|d| !d.trim().is_empty());
            }
            if let Some(waiting) = &req.waiting {
                task.waiting = waiting.as_ref().map(|w| jgt_core::Waiting {
                    kind: WaitingKind::Question,
                    reason: w.reason.trim().to_string(),
                    question_id: w.question_id.clone(),
                    since: now_ms(),
                    until: None,
                });
            }
            if let Some(run_id) = &req.run_id {
                if self.plans_required()? && task.run_id.as_ref() != Some(run_id) {
                    super::plans::link_task_run(b, &task, run_id)?;
                }
                task.run_id = Some(run_id.clone()).filter(|r| !r.trim().is_empty());
            }
            if let Some(worktree) = &req.worktree {
                task.worktree = Some(worktree.clone()).filter(|w| !w.trim().is_empty());
            }
            if let Some(pr_url) = pr_url {
                task.pr_url = pr_url.map(str::to_string);
            }
            if let Some(pipeline_status) = req.pipeline_status {
                task.pipeline_status = pipeline_status;
            }
            if let Some(repository_prs) = &req.repository_prs {
                task.repository_prs = repository_prs.clone();
            }
            let priority = task.priority.as_str();
            let waiting = crate::db::to_json(&task.waiting);
            let pipeline_status = task.pipeline_status.as_str();
            let repository_prs = serde_json::to_string(&task.repository_prs).unwrap_or_default();
            let mut columns: Vec<(&str, &dyn rusqlite::ToSql)> = vec![];
            if req.title.is_some() {
                columns.push(("title", &task.title));
            }
            if req.description.is_some() {
                columns.push(("description", &task.description));
            }
            if req.priority.is_some() {
                columns.push(("priority", &priority));
            }
            if req.details.is_some() {
                columns.push(("details", &task.details));
            }
            if req.waiting.is_some() {
                columns.push(("waiting", &waiting));
            }
            if req.run_id.is_some() {
                columns.push(("run_id", &task.run_id));
            }
            if req.worktree.is_some() {
                columns.push(("worktree", &task.worktree));
            }
            if req.pr_url.is_some() {
                columns.push(("pr_url", &task.pr_url));
            }
            if req.pipeline_status.is_some() {
                columns.push(("pipeline_status", &pipeline_status));
            }
            if req.repository_prs.is_some() {
                columns.push(("repository_prs", &repository_prs));
            }
            b.set_columns(&task.id, &columns)?;
            if !edited.is_empty() {
                changes.log(
                    b,
                    &task.id,
                    TaskEventKind::Edited,
                    &actor,
                    "",
                    json!({ "fields": edited }),
                )?;
            }
            if req.details.is_some() {
                changes.log(b, &task.id, TaskEventKind::Details, &actor, "", json!({}))?;
            }
            if req.waiting.is_some() {
                let body = task
                    .waiting
                    .as_ref()
                    .map_or("cleared", |w| w.reason.as_str());
                changes.log(
                    b,
                    &task.id,
                    TaskEventKind::Waiting,
                    &actor,
                    body,
                    json!({ "waiting": task.waiting }),
                )?;
            }
            if req.run_id.is_some() || req.worktree.is_some() || display_fields {
                let meta = if display_fields {
                    json!({
                        "run_id": task.run_id,
                        "worktree": task.worktree,
                        "pr_url": task.pr_url,
                        "pipeline_status": task.pipeline_status,
                        "repository_prs": task.repository_prs,
                    })
                } else {
                    json!({ "run_id": task.run_id, "worktree": task.worktree })
                };
                changes.log(b, &task.id, TaskEventKind::Link, &actor, "", meta)?;
            }
            Ok::<_, HubError>(())
        })?;
        self.publish(changes);
        let task = self.task(&task.id, None)?;
        if req.waiting.as_ref().is_some_and(Option::is_some) {
            self.notify_waiting(&task)?;
        }
        Ok(task)
    }

    pub fn delete_task(
        &self,
        id: &str,
        workspace: Option<&str>,
        actor: &ActorRequest,
    ) -> HubResult<()> {
        let task = self.task(id, workspace)?;
        let actor = self.writer(actor, &task.workspace)?;
        if actor != Actor::User && !self.plans_required()? {
            return Err(HubError::Forbidden("only the user deletes tasks".into()));
        }
        let mut changes = Changes::default();
        self.db.board(|b| {
            let task = b.task(&task.id)?.ok_or(HubError::NotFound("task"))?;
            self.require_plan_task(b, &task, &actor)?;
            if task.current_worker.is_some() {
                return Err(HubError::Conflict("stop or wait for the card's worker before deleting it".into()));
            }
            if task.group.is_some() {
                return Err(HubError::Conflict("cannot delete a card in a recorded implementation".into()));
            }
            if !b.dependent_ids(&task.id)?.is_empty() {
                return Err(HubError::Conflict("remove this prerequisite from its dependent tasks before deleting it".into()));
            }
            // Subtasks and follow-ups lose their link (ON DELETE SET NULL): publish them too.
            for t in b.tasks(&task.workspace, true)? {
                if t.parent_id.as_deref() == Some(task.id.as_str()) {
                    changes.task(&t.id);
                }
            }
            if self.plans_required()? {
                super::plans::close_task_run(&task, "Deleted", "The card was removed from the Board.")?;
            }
            b.delete_task(&task.id)?;
            Ok::<_, HubError>(())
        })?;
        self.publish(changes);
        self.emit(jgt_core::Event::TaskRemoved {
            id: task.id,
            workspace: task.workspace,
        });
        Ok(())
    }

    fn review_passed(task: &Task, to: TaskStatus, team_type: TeamType) -> Result<(), String> {
        if team_type != TeamType::Independent && task.test_result.as_ref().map(|t| t.status) != Some(TestStatus::Pass) {
            return Err(format!(
                "{} needs a green test of this pass (K6)",
                to.label()
            ));
        }
        let Some(review) = &task.review_result else {
            return Err(format!("{} needs a review of this pass (K6)", to.label()));
        };
        if review.decision == ReviewDecision::Changes {
            return Err(
                "the reviewer requested changes: repair and review again or block this card"
                    .into(),
            );
        }
        Ok(())
    }

    /// The Coordinator's explicit skip of the reviewer for a simple task: a move from Testing past
    /// Review with a green test and a `reason` of the form `review skipped: <why>`.
    fn review_skip_allowed(
        task: &Task,
        to: TaskStatus,
        reason: Option<&str>,
    ) -> Result<(), String> {
        if task.test_result.as_ref().map(|t| t.status) != Some(TestStatus::Pass) {
            return Err(format!(
                "{} needs a green test of this pass (K6)",
                to.label()
            ));
        }
        if task
            .review_result
            .as_ref()
            .is_some_and(|r| r.decision == ReviewDecision::Changes)
        {
            return Err(
                "the reviewer asked for changes: send it to Review for a new review".into(),
            );
        }
        if review_skip_reason(reason).is_none() {
            return Err(format!(
                "{} without a review needs reason \"{REVIEW_SKIPPED} <why>\" (e.g. \"{REVIEW_SKIPPED} docs only, tests green\"); otherwise move it to Review",
                to.label()
            ));
        }
        Ok(())
    }

    /// The column the card left on its last move past Review (from a column before Review).
    fn entered_past_review_from(events: &[TaskEvent]) -> Option<TaskStatus> {
        let column = |e: &TaskEvent, k: &str| {
            e.meta
                .get(k)
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse::<TaskStatus>().ok())
        };
        events
            .iter()
            .rev()
            .filter(|e| e.kind == TaskEventKind::Moved)
            .find(|e| {
                column(e, "to").is_some_and(|s| s.is_past_review())
                    && !column(e, "from").is_some_and(|s| s.is_past_review())
            })
            .and_then(|e| column(e, "from"))
    }

    fn review_skip_recorded(events: &[TaskEvent]) -> bool {
        let column = |e: &TaskEvent, k: &str| e.meta.get(k).and_then(|v| v.as_str()).and_then(|s| s.parse::<TaskStatus>().ok());
        events.iter().rev().find(|e| e.kind == TaskEventKind::Moved
            && column(e, "to").is_some_and(|s| s.is_past_review())
            && !column(e, "from").is_some_and(|s| s.is_past_review()))
            .is_some_and(|e| matches!(e.actor, Actor::Coordinator { .. })
                && column(e, "from") == Some(TaskStatus::Testing)
                && e.meta["review_skipped"].as_str().is_some_and(|why| !why.trim().is_empty()))
    }

    /// Whether the team does the step of the git column `status` on its own. `git` holds the
    /// switches the workspace allows (`Git::effective`).
    fn is_git_switch_on(status: TaskStatus, git: &jgt_core::config::Git) -> bool {
        git.switch(status)
    }

    /// The team's transition table (plan §1.4). `Err` names the gate that refuses the move.
    ///
    /// The flow: coder → one verification → Done when approved; if changes are requested or
    /// tests fail, the card stays and the user decides (no automatic fix round).
    fn check_team_move(
        &self,
        b: &Board,
        task: &Task,
        to: TaskStatus,
        wip_limit: u8,
        reason: Option<&str>,
        git: &jgt_core::config::Git,
        team_type: TeamType,
    ) -> HubResult<Result<(), String>> {
        use TaskStatus::*;
        let from = task.status;
        let refused = |why: String| Ok(Err(why));
        match (from, to) {
            (Backlog, OnQueue) if self.plans_required()? => {}
            (Backlog, OnQueue) => {
                if b.taken_from_team(&task.id)? {
                    return refused(format!("the user took {} away from the team", task.key));
                }
                let parent = match task.parent_id.as_deref() {
                    Some(p) => b.task(p)?,
                    None => None,
                };
                let Some(parent) = parent else {
                    return refused(
                        "the Coordinator queues only subtasks of a task the user queued (K10); the user queues the others"
                            .into(),
                    );
                };
                if !(parent.status == OnQueue || parent.status.in_progress()) {
                    return refused(format!(
                        "its parent {} is not on the queue or in progress (K10)",
                        parent.key
                    ));
                }
                if !b.queued_by_user(&parent.id)? {
                    return refused(format!(
                        "its parent {} was not queued by the user (K10)",
                        parent.key
                    ));
                }
            }
            (OnQueue, Working) => {
                let busy = b.count_in_progress(&task.workspace, &task.id)?;
                if busy >= i64::from(wip_limit) {
                    return refused(format!(
                        "WIP limit reached: {busy} task(s) in progress, the limit is {wip_limit} (K12)"
                    ));
                }
            }
            (Working, Testing) => {
                if team_type == TeamType::Independent {
                    return refused("independent tasks go directly from Working to Review".into());
                }
                if let Some(w) = &task.waiting {
                    return refused(format!("{} waits for the user: {}", task.key, w.reason));
                }
            }
            (Testing, Working) => {
                if task.test_result.as_ref().map(|t| t.status) != Some(TestStatus::Fail) {
                    return refused("back to Working needs a red test of this pass".into());
                }
                if !task.fix_round_left() {
                    return refused(
                        "no automatic fix round: the card stays where it is and the user decides"
                            .into(),
                    );
                }
            }
            (Testing, Review) => {
                if team_type != TeamType::Independent && task.test_result.as_ref().map(|t| t.status) != Some(TestStatus::Pass) {
                    return refused("Review needs a green test of this pass".into());
                }
            }
            (Working, Review) if team_type == TeamType::Independent && !task.pipeline_fix_active => {
                if let Some(w) = &task.waiting {
                    return refused(format!("{} waits for the user: {}", task.key, w.reason));
                }
            }
            (Review, Working) => {
                if let Some(waiting) = &task.waiting {
                    return refused(format!("{} waits for the user: {}", task.key, waiting.reason));
                }
                let implementation_correction = team_type == TeamType::Independent
                    && reason.and_then(|text| text.strip_prefix("implementation correction:"))
                        .is_some_and(|detail| !detail.trim().is_empty());
                let Some(review) = task
                    .review_result
                    .as_ref()
                    .filter(|r| r.round == task.round().0
                        && (r.decision == ReviewDecision::Changes
                            || (implementation_correction && r.decision == ReviewDecision::Approved)))
                else {
                    return refused(
                        "back to Working needs a review of this pass that requests changes".into(),
                    );
                };
                if team_type != TeamType::Independent || task.completed_review_rounds >= 3 {
                    return refused(
                        "no automatic fix round: the card stays where it is and the user decides"
                            .into(),
                    );
                }
                let cycle = b.review_cycle(&task.id)?;
                if b.review_boundary(&task.id, cycle, review.round)?.is_none() {
                    return refused("record the completed review's commit boundary before the fix round".into());
                }
            }
            (Review | Testing, to) if to.is_git_stage() || to == Done => {
                let passed = if from == Testing {
                    Self::review_skip_allowed(task, to, reason)
                } else {
                    Self::review_passed(task, to, team_type)
                };
                if let Err(why) = passed {
                    return refused(why);
                }
                for col in TaskStatus::GIT_STAGES {
                    if col.index() > from.index()
                        && col.index() < to.index()
                        && !Self::is_git_switch_on(col, git)
                    {
                        return refused(format!(
                            "{} waits in {} for the user's OK to {}",
                            task.key,
                            col.label(),
                            git_step_words(col)
                        ));
                    }
                }
            }
            (a, b) if a == b => {
                return refused(format!("{} is already in {}", task.key, a.label()));
            }
            (from, to)
                if from.is_git_stage() && to.is_past_review() && to.index() > from.index() =>
            {
                if !Self::is_git_switch_on(from, git)
                    && (reason.is_none() || reason.unwrap().trim().is_empty())
                {
                    return refused(format!(
                        "leaving {} needs the user's OK: quote it in reason",
                        from.label()
                    ));
                }
                for col in TaskStatus::GIT_STAGES {
                    if col.index() > from.index()
                        && col.index() < to.index()
                        && !Self::is_git_switch_on(col, git)
                    {
                        return refused(format!(
                            "{} waits in {} for the user's OK to {}",
                            task.key,
                            col.label(),
                            git_step_words(col)
                        ));
                    }
                }
            }
            (from, to) if from.is_git_stage() => {
                return refused(format!(
                    "{} is past review; it does not go back to {}",
                    task.key,
                    to.label()
                ));
            }
            _ => {
                return refused(format!(
                    "the team cannot move a task from {} to {}",
                    from.label(),
                    to.label()
                ));
            }
        }
        Ok(Ok(()))
    }

    fn move_blocked_or_cancelled(
        &self, task: &Task, actor: &Actor, req: &MoveTaskRequest, cancel: bool,
    ) -> HubResult<MoveResponse> {
        let default_reason = (actor == &Actor::User && !cancel).then_some(match req.to {
            TaskStatus::Blocked => "Paused by user",
            _ => "Resumed by user",
        });
        let reason = req.reason.as_deref().map(str::trim).filter(|reason| !reason.is_empty() && *reason != "cancel:").or(default_reason)
            .ok_or_else(|| HubError::BadRequest("give the reason for blocking, resuming or cancelling the card".into()))?;
        let wip_limit = self.config().team.wip_limit(Path::new(&task.workspace));
        let mut changes = Changes::default();
        self.db.board(|b| {
            let mut task = b.task(&task.id)?.ok_or(HubError::NotFound("task"))?;
            self.require_plan_task(b, &task, actor)?;
            let from = task.status;
            if task.archived || task.current_worker.is_some() || from == TaskStatus::Done {
                return Err(HubError::Conflict("only an open card without a running worker can be blocked, resumed or cancelled".into()));
            }
            let to = req.to;
            if !cancel && from != TaskStatus::Blocked && to != TaskStatus::Blocked {
                return Err(HubError::Conflict("the card changed before the blocked move could be applied".into()));
            }
            if from == to && !cancel {
                b.place(&task.id, &task.workspace, to, req.position)?;
                changes.task(&task.id);
                return Ok(());
            }
            if from == TaskStatus::Blocked && !cancel {
                let previous = b.events(&task.id)?.into_iter().rev().find(|event|
                    event.kind == TaskEventKind::Moved && event.meta["to"] == "blocked")
                    .and_then(|event| event.meta["from"].as_str()?.parse::<TaskStatus>().ok());
                if previous != Some(to) {
                    return Err(HubError::Conflict(format!(
                        "resume the card in its previous column ({})",
                        previous.map_or("unknown", TaskStatus::label)
                    )));
                }
                if to.in_progress() {
                    ensure_prerequisites_done(&task)?;
                    if b.count_in_progress(&task.workspace, &task.id)? >= i64::from(wip_limit) {
                        return Err(HubError::Conflict("free a WIP slot before resuming this card".into()));
                    }
                }
            }
            if cancel {
                if task.pr_url.is_some() {
                    return Err(HubError::Conflict("record the disposition of the open PR before cancelling the card".into()));
                }
                self.apply_move(b, &mut task, to, actor, &mut changes)?;
            }
            task.waiting = None;
            b.c.execute("DELETE FROM task_dependency_pauses WHERE task_id = ?1", [&task.id])?;
            if cancel {
                b.clear_task_merge_binding(&task.id)?;
            }
            b.save(&task)?;
            b.place(&task.id, &task.workspace, to, req.position)?;
            changes.log(b, &task.id, TaskEventKind::Moved, actor, reason, json!({
                "from": from, "to": to, "cancelled": cancel
            }))?;
            if to == TaskStatus::Blocked || cancel {
                let outcome = if cancel { "Cancelled" } else { "Blocked" };
                super::plans::close_task_run(&task, outcome, reason)?;
            }
            Ok::<_, HubError>(())
        })?;
        self.publish(changes);
        Ok(MoveResponse {
            task: self.task(&task.id, None)?, coordinator: None, queued: false,
            git_steps: Vec::new(), branch: None,
        })
    }

    pub fn move_task(
        &self,
        id: &str,
        workspace: Option<&str>,
        req: &MoveTaskRequest,
    ) -> HubResult<MoveResponse> {
        let task = self.task(id, workspace)?;
        let resolved_actor = self.actor(&req.actor, &task.workspace)?;
        let config = self.config();
        let team_type = config.team.try_team_type_in(&self.data_dir, Path::new(&task.workspace))
            .map_err(|_| HubError::Internal(anyhow::anyhow!("host team registry is unavailable or invalid")))?;
        if team_type == TeamType::Independent
            && resolved_actor != Actor::User
            && independent_hidden_column(req.to)
        {
            return Err(HubError::Conflict(format!(
                "{} is hidden for independent teams",
                req.to.label()
            )));
        }
        let actor = Self::writer_actor(resolved_actor)?;
        self.db.board(|b| self.require_plan_task(b, &task, &actor))?;
        if task.status == TaskStatus::Approved || (task.group.is_some() && task.status == TaskStatus::Done) {
            return Err(HubError::Conflict("delivery history is sealed; create a follow-up for additional work".into()));
        }
        if req.to == TaskStatus::Approved && !task.group_member() {
            return Err(HubError::Conflict("Approved is reserved for group members".into()));
        }
        if (task.group_member() || task.integration()) && req.reason.as_deref().is_some_and(|r| r.trim().starts_with("review-only:")) {
            return Err(HubError::Conflict("group delivery requires verified commit boundaries".into()));
        }
        if task.group_member() && (req.to.is_git_stage() || matches!(req.to, TaskStatus::Approved | TaskStatus::Done)) {
            if req.to.is_git_stage() { return Err(HubError::Conflict("only the integration card publishes a PR".into())); }
            return self.approve_member(&task, &actor);
        }
        let cancel = req.to == TaskStatus::Backlog && req.reason.as_deref().is_some_and(|r| r.starts_with("cancel: "));
        if req.to == TaskStatus::Blocked || task.status == TaskStatus::Blocked || cancel {
            return self.move_blocked_or_cancelled(&task, &actor, req, cancel);
        }
        if let Some(worker) = req.reason.as_deref().and_then(|reason| reason.strip_prefix("commit blocker: ")) {
            let wip_limit = config.team.wip_limit(Path::new(&task.workspace));
            return self.reopen_blocked_commit(&task, &actor, req, worker, wip_limit);
        }
        if let Some(evidence) = req.reason.as_deref().and_then(|reason| reason.trim().strip_prefix("review-only:")) {
            return self.move_review_only(&task, &actor, req, evidence.trim(), config.team.wip_limit(Path::new(&task.workspace)));
        }
        if team_type == TeamType::Independent && matches!(actor, Actor::Coordinator { .. })
            && req.to == TaskStatus::Working
            && let Some(base) = req.reason.as_deref().and_then(|reason| reason.strip_prefix("merge conflict: "))
        {
            match task.status {
                TaskStatus::ToMerge => {
                    let wip_limit = config.team.wip_limit(Path::new(&task.workspace));
                    return self.start_merge_conflict_repair(&task, &actor, req, base, wip_limit);
                }
                TaskStatus::Working | TaskStatus::Review => {
                    return self.refresh_merge_conflict_repair(&task, &actor, req, base);
                }
                _ => {}
            }
        }
        // CI evidence is observed outside the database lock and rechecked in the transaction.
        let ci_fix_start = team_type == TeamType::Independent
            && matches!(actor, Actor::Coordinator { .. })
            && task.status == TaskStatus::ToMerge
            && req.to == TaskStatus::Working
            && req.reason.as_deref().is_some_and(|r| r.starts_with("ci failure: "));
        let ci_failure = if ci_fix_start {
            let binding = self.db.board(|b| b.task_merge_binding(&task.id))?
                .ok_or_else(|| HubError::Conflict("CI fix needs the existing task merge binding".into()))?;
            let (outcome, head) = self.task_pipeline_observation(&task.id, None);
            let head = match (outcome, head) {
                (jgt_core::pipeline::PipelineOutcome::Failed(_), Some(head)) => head,
                _ => return Err(HubError::Conflict("CI fix needs a verified failing pipeline for the current task head".into())),
            };
            Some((task.clone(), binding, head))
        } else {
            None
        };
        // `policy` is what the user set; `git` is what this workspace can do of it: without a
        // remote or without `gh`, the steps that need them count as OFF (the card waits there).
        let policy_result = if req.to.is_past_review() { self.git_policy_if_registered(Path::new(&task.workspace)) } else { Ok(None) };
        let policy_available = matches!(&policy_result, Ok(Some(_)));
        let policy = match policy_result {
            Ok(Some(policy)) => policy.git,
            Ok(None) if req.to.is_past_review() && actor != Actor::User => return Err(HubError::Conflict("team is not registered on the host".into())),
            Err(error) if actor != Actor::User => return Err(error),
            _ => config.git.for_team(team_type),
        };
        let saved_merge_binding =
            if req.to == TaskStatus::Done && task.status == TaskStatus::ToMerge {
                self.db.board(|b| b.task_merge_binding(&task.id))?
            } else {
                None
            };
        if team_type != TeamType::Independent && saved_merge_binding.is_some() {
            return Err(independent_merge_conflict(
                MergeVerificationFailure::TaskChanged.reason(),
            ));
        }
        let merge_verification: Option<VerifiedTaskMerge> = if team_type == TeamType::Independent
            && req.to == TaskStatus::Done
            && task.status == TaskStatus::ToMerge
        {
            let review_gate = Self::review_passed(&task, TaskStatus::Done, team_type);
            let Some(binding) = saved_merge_binding.as_ref() else {
                let reason = review_gate.as_ref().err().cloned().unwrap_or_else(|| {
                    MergeVerificationFailure::MissingBranch.reason().to_string()
                });
                return Err(independent_merge_conflict(&reason));
            };
            review_gate.map_err(HubError::Conflict)?;
            let verifier = self
                .merge_verifier
                .read()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            let verified = verify_task_merge(verifier.as_ref(), &task, binding, &policy)
                .map_err(|failure| independent_merge_conflict(failure.reason()))?;
            Some(verified)
        } else {
            None
        };
        let caps = if req.to.is_past_review() {
            git_caps(&task.workspace)
        } else {
            Default::default()
        };
        let git = if team_type == TeamType::Independent { policy.clone() } else { policy.effective(caps) };
        let wip_limit = config.team.wip_limit(Path::new(&task.workspace));
        let reason = req
            .reason
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty());
        let mut changes = Changes::default();
        let mut queued = false;
        let mut follow_up_tasks = Vec::new();
        let mut git_steps = Vec::new();
        let mut git_ready = false;
        let mut bound_branch = None;
        let mut from_status = task.status;
        let mut review_skipped = false;
        let current_config = self
            .config
            .read()
            .unwrap_or_else(|error| error.into_inner());
        let current_policy = if req.to.is_past_review() {
            self.git_policy_if_registered(Path::new(&task.workspace)).ok().flatten().map(|p| p.git)
        } else { None };
        if merge_verification.is_some() && current_policy.as_ref() != Some(&policy) {
            return Err(independent_merge_conflict(
                MergeVerificationFailure::TaskChanged.reason(),
            ));
        }
        let board_result = self.db.board(|b| {
            // Re-read inside the transaction, so the gates see what is committed now.
            let observed = &task;
            let mut task = b.task(&observed.id)?.ok_or(HubError::NotFound("task"))?;
            if task.group != observed.group {
                return Err(HubError::Conflict("group changed during move. Reload the card".into()));
            }
            self.require_plan_task(b, &task, &actor)?;
            let from = task.status;
            from_status = from;
            if task.integration() && (req.to.is_past_review() || req.to == TaskStatus::Review || req.to == TaskStatus::Working) {
                super::groups::members(b, &task)?;
                if req.to.is_past_review() {
                    if team_type != TeamType::Independent || !matches!((from, req.to),
                        (TaskStatus::Review, TaskStatus::Done | TaskStatus::ToMerge) |
                        (TaskStatus::ToMerge, TaskStatus::Done)) && !(task.pipeline_fix_active && from == TaskStatus::Working && req.to == TaskStatus::Done) {
                        return Err(HubError::Conflict("group publication requires integration review and verified merge".into()));
                    }
                    if from == TaskStatus::Review {
                        verify_group_review(b, &task)?;
                    }
                }
            }
            if req.to != from && !matches!(req.to, TaskStatus::Backlog | TaskStatus::OnQueue) {
                ensure_task_can_run(&task)?;
            }
            if task.dependency_paused && req.to != from {
                return Err(HubError::Conflict("resume the paused task before moving it".into()));
            }
            if let Some((observed_task, binding, head)) = &ci_failure {
                if task != *observed_task || from != TaskStatus::ToMerge || b.task_merge_binding(&task.id)?.as_ref() != Some(binding)
                    || task_worktree_head(&task) != Some((binding.branch.clone(), head.clone()))
                {
                    return Err(HubError::Conflict("task or CI head changed before the fix started".into()));
                }
                let busy = b.count_in_progress(&task.workspace, &task.id)?;
                if busy >= i64::from(wip_limit) {
                    return Err(HubError::Conflict(format!("WIP limit reached: {busy} task(s) in progress, the limit is {wip_limit}")));
                }
                let report = reason.and_then(|r| r.strip_prefix("ci failure: "))
                    .ok_or_else(|| HubError::BadRequest("CI failure needs its report path".into()))?;
                let report = Path::new(report);
                let relative = if report.is_absolute() {
                    report.strip_prefix(Path::new(&task.workspace))
                        .map_err(|_| HubError::BadRequest("CI report must belong to the task workspace".into()))?
                } else { report };
                let relative = relative.to_str().ok_or_else(|| HubError::BadRequest("invalid CI report path".into()))?;
                let round = b.insert_pipeline_round(&task.id, head, None, now_ms())?;
                b.attach_pipeline_report_path(&task.id, round.cycle, head, relative)?;
                b.c.execute("UPDATE task_pipeline_rounds SET active = CASE WHEN head = ?3 THEN 1 ELSE 0 END WHERE task_id = ?1 AND cycle = ?2", rusqlite::params![task.id, round.cycle, head])?;
                // Keep the review and cycle; only the test for the new fix is cleared.
                task.test_result = None;
                task.pipeline_status = jgt_core::PipelineStatus::Failed;
                b.save(&task)?;
                b.place(&task.id, &task.workspace, TaskStatus::Working, req.position)?;
                changes.log(b, &task.id, TaskEventKind::Moved, &actor, "CI failure: direct fix", json!({ "from": from, "to": TaskStatus::Working, "pipeline_round": round.ordinal, "head": head, "report_path": relative }))?;
                return Ok(());
            }
            if team_type == TeamType::Independent
                && actor != Actor::User
                && independent_hidden_column(from)
            {
                return Err(HubError::Conflict(format!(
                    "{} is hidden for independent teams",
                    from.label()
                )));
            }
            if let Some(verified) = &merge_verification {
                let current_binding = b.task_merge_binding(&task.id)?.ok_or_else(|| {
                    independent_merge_conflict(MergeVerificationFailure::TaskChanged.reason())
                })?;
                if !verified.still_matches(&task, &current_binding, &current_config.git.for_team(team_type)) {
                    return Err(independent_merge_conflict(
                        MergeVerificationFailure::TaskChanged.reason(),
                    ));
                }
                if b.used_pr(&task.id, verified.expected.number)? {
                    return Err(independent_merge_conflict(
                        "this pull request was used in an earlier task cycle",
                    ));
                }
                Self::review_passed(&task, TaskStatus::Done, team_type).map_err(HubError::Conflict)?;
            }
            let independent_ci_fix_return = team_type == TeamType::Independent
                && matches!(actor, Actor::Coordinator { .. })
                && req.to == TaskStatus::Done
                && matches!(from, TaskStatus::Working | TaskStatus::Testing)
                && task.pipeline_fix_active;
            let independent_done_route = team_type == TeamType::Independent
                && req.to == TaskStatus::Done
                && (from == TaskStatus::Review || independent_ci_fix_return);
            let independent_verified_done_route = team_type == TeamType::Independent
                && req.to == TaskStatus::Done
                && from == TaskStatus::ToMerge
                && merge_verification.is_some();
            if team_type == TeamType::Independent
                && req.to == TaskStatus::Done
                && from != TaskStatus::Done
                && !independent_done_route
                && !independent_verified_done_route
            {
                return Err(independent_merge_conflict(
                    MergeVerificationFailure::Unavailable.reason(),
                ));
            }
            let routed = independent_done_route
                || (!independent_verified_done_route
                    && actor != Actor::User
                    && req.to == TaskStatus::Done
                    && (matches!(from, TaskStatus::Review | TaskStatus::Testing)
                        || from.is_git_stage()));
            let stop = (routed && !independent_done_route).then(|| policy.stop_after(from, caps));
            let to = if independent_done_route {
                TaskStatus::ToMerge
            } else {
                stop.unwrap_or(req.to)
            };
            if actor != Actor::User
                && team_type == TeamType::Independent
                && independent_hidden_column(to)
            {
                return Err(HubError::Conflict(format!(
                    "{} is hidden for independent teams",
                    to.label()
                )));
            }
            if team_type == TeamType::Independent
                && from == TaskStatus::Review
                && to == TaskStatus::ToMerge
                && current_policy.as_ref() != Some(&policy)
            {
                return Err(independent_merge_conflict(
                    MergeVerificationFailure::TaskChanged.reason(),
                ));
            }
            let entered_from_review = from.is_git_stage() && Self::entered_past_review_from(&b.events(&task.id)?) == Some(TaskStatus::Review);
            // Returning from a CI repair enters To merge from Working. A verified
            // merge must still have an approved review and a matching bound tree.
            let review_route = from == TaskStatus::Review || independent_ci_fix_return
                || independent_verified_done_route || entered_from_review;
            let git_authorized = policy_available && ((review_route && Self::review_passed(&task, to, team_type).is_ok())
                || (actor != Actor::User && from == TaskStatus::Testing && Self::review_skip_allowed(&task, to, reason).is_ok())
                || (from.is_git_stage() && task.test_result.as_ref().is_some_and(|r| r.status == TestStatus::Pass)
                    && Self::review_skip_recorded(&b.events(&task.id)?)));
            git_ready = git_authorized;
            if actor != Actor::User && from.is_git_stage() && to.is_past_review() && !git_authorized {
                return Err(HubError::Conflict(Self::review_passed(&task, to, team_type).err().unwrap_or_else(|| "Git work needs an approved review and the required checks".into())));
            }
            let moved_git_steps: Vec<String> = git
                .steps_between(from, to)
                .into_iter()
                .map(String::from)
                .filter(|_| git_authorized)
                .collect();
            queued = to == TaskStatus::OnQueue && from != to;
            if from == to {
                if actor != Actor::User {
                    return Err(HubError::Conflict(format!(
                        "{} is already in {}",
                        task.key,
                        to.label()
                    )));
                }
                // The user reorders a column: no log row, the card just moves.
                b.place(&task.id, &task.workspace, to, req.position)?;
                changes.task(&task.id);
                return Ok(());
            }
            let mut gate_git = git.clone();
            if team_type == TeamType::Independent
                && from == TaskStatus::Review
                && to == TaskStatus::ToMerge
            {
                gate_git.auto_commit = true;
                gate_git.auto_push = true;
                gate_git.auto_open_pr = true;
            }
            if independent_verified_done_route {
                gate_git.auto_merge_pr = true;
            }
            let gate = if independent_ci_fix_return {
                Ok(Self::review_passed(&task, to, team_type))
            } else {
                self.check_team_move(b, &task, to, wip_limit, reason, &gate_git, team_type)
            }?;
            if independent_done_route && let Err(why) = &gate {
                return Err(HubError::Conflict(why.clone()));
            }
            let gate_skipped = match (gate, &actor) {
                (Ok(()), _) => None,
                (Err(_), Actor::User) if users_own_move(from, to) => None,
                (Err(why), Actor::User) => Some(why),
                (Err(why), _) => return Err(HubError::Conflict(why)),
            };
            if team_type == TeamType::Independent {
                if (from == TaskStatus::Review || independent_ci_fix_return) && to == TaskStatus::ToMerge && gate_skipped.is_none()
                {
                    if Path::new(&task.workspace).exists() {
                        single_repository_workspace(&task)
                            .map_err(|failure| independent_merge_conflict(failure.reason()))?;
                    }
                    let branch = task.configured_branch(&policy);
                    bound_branch = Some(task_worktree_branch(&task, &branch)?);
                    if independent_ci_fix_return {
                        let failed_head: String = b.c.query_row(
                            "SELECT head FROM task_pipeline_rounds WHERE task_id = ?1 AND active = 1",
                            [&task.id], |row| row.get(0),
                        )?;
                        if task_worktree_head(&task) != Some((bound_branch.clone().expect("task branch resolved"), failed_head)) {
                            return Err(HubError::Conflict("task branch changed during the CI fix".into()));
                        }
                        git_steps = vec!["commit".into(), "push".into()];
                        if git.auto_merge_pr { git_steps.push("merge_pr".into()); }
                    } else {
                        git_steps = moved_git_steps;
                        if task.integration() {
                            // The integration boundary is already committed and verified.
                            git_steps.retain(|step| step != "commit");
                        }
                    }
                }
            } else {
                git_steps = moved_git_steps;
            }
            if git_authorized && bound_branch.is_none() && (!git_steps.is_empty() || to.is_git_stage()) {
                let expected = task.configured_branch(&policy);
                bound_branch = Some(task_worktree_branch(&task, &expected)?);
            }
            self.apply_move(b, &mut task, to, &actor, &mut changes)?;
            if task.integration() && independent_verified_done_route {
                for mut member in super::groups::members(b, &task)? {
                    member.pr_url.clone_from(&task.pr_url);
                    member.pipeline_status = task.pipeline_status;
                    member.repository_prs.clone_from(&task.repository_prs);
                    member.done_at = task.done_at;
                    b.save(&member)?;
                    b.place(&member.id, &member.workspace, TaskStatus::Done, None)?;
                    changes.log(b, &member.id, TaskEventKind::Moved, &Actor::Hub, "Implementation merged",
                        json!({"from":"approved","to":"done","delivery":task.key}))?;
                    for id in b.dependent_ids(&member.id)? { changes.task(&id); }
                }
            }
            if (from == TaskStatus::Done || independent_verified_done_route)
                && let Some(number) = task.pr_url.as_deref().and_then(pr_number_from_url)
            {
                b.remember_pr(&task.id, number)?;
            }
            b.save(&task)?;
            b.place(&task.id, &task.workspace, to, req.position)?;
            if (from == TaskStatus::Done) != (to == TaskStatus::Done) {
                for id in b.dependent_ids(&task.id)? {
                    changes.task(&id);
                }
            }
            if team_type == TeamType::Independent {
                if to == TaskStatus::ToMerge {
                    b.clear_task_merge_binding(&task.id)?;
                    if (from == TaskStatus::Review || independent_ci_fix_return) && gate_skipped.is_none() {
                        let branch = bound_branch.as_ref().expect("Git work has a bound branch");
                        let tree = reviewed_snapshot(b, &task);
                        if task.snapshot_round() == 1
                            && let Some(event) = b.events(&task.id)?.into_iter().rev().find(|event|
                                event.kind == TaskEventKind::Moved && event.meta["to"] == "working")
                            && let Some(parent) = event.meta["merge_parent"].as_str()
                        {
                            use jgt_core::commit_plan::{epoch_base, epoch_rounds, epochs};
                            let [(path, _)] = task_worktrees(&task)?.try_into()
                                .map_err(|_| HubError::Conflict("merge repair needs one task worktree".into()))?;
                            let valid = (|| -> Option<bool> {
                                let epoch = *epochs(&path, &task.key).ok()?.last()?;
                                let base = epoch_base(&path, &task.key, epoch).ok()?;
                                let rounds = epoch_rounds(&path, &task.key, epoch).ok()?;
                                let round = rounds.values().find(|round| round.source_round == 1)?;
                                Some(event.meta["head"].as_str() == Some(&base)
                                    && round.merge_parent.as_deref() == Some(parent)
                                    && round.end.as_ref() == tree.as_ref() && tree.is_some())
                            })();
                            if valid != Some(true) {
                                return Err(HubError::Conflict("save the reviewed merge resolution with its verified default parent before returning to Git".into()));
                            }
                            git_steps.retain(|step| step != "open_pr");
                        }
                        if independent_ci_fix_return && tree.is_none() {
                            return Err(HubError::Conflict("CI fix needs a matching fix snapshot before returning to Git".into()));
                        }
                        b.bind_task_merge_branch(&task, &branch, &policy, tree.as_deref())?;
                        if independent_ci_fix_return {
                            b.c.execute("UPDATE task_pipeline_rounds SET active = 0 WHERE task_id = ?1 AND active = 1", [&task.id])?;
                        }
                    }
                } else if from == TaskStatus::ToMerge {
                    b.clear_task_merge_binding(&task.id)?;
                }
            }
            let body = if independent_done_route {
                match reason {
                    Some(r) => format!("routed to To merge for independent Git work; {r}"),
                    None => "routed to To merge for independent Git work".to_string(),
                }
            } else if routed && to != TaskStatus::Done {
                let stop_status = stop.unwrap_or(to);
                let why = policy.stop_reason(stop_status, caps).unwrap_or_default();
                let base = format!("routed to {}: {why}", to.label());
                match reason {
                    Some(r) => format!("{base}; {r}"),
                    None => base,
                }
            } else {
                match (&actor, &gate_skipped, reason) {
                    (Actor::User, Some(_), Some(r)) => format!("moved by you: {r}"),
                    (Actor::User, Some(_), None) => "moved by you".to_string(),
                    (_, _, r) => r.unwrap_or_default().to_string(),
                }
            };
            let mut meta = json!({ "from": from, "to": to });
            if routed && to != TaskStatus::Done {
                meta["routed_from"] = json!("done");
            }
            if let Some(r) = reason {
                meta["reason"] = json!(r);
            }
            if let Some(why) = &gate_skipped {
                meta["gate_skipped"] = json!(why);
            }
            // The review is skipped by the move itself (Testing past Review), whatever an earlier
            // review left on the card; a later move past Review inherits it from the entering move.
            review_skipped = if from == TaskStatus::Testing && to.is_past_review() {
                actor != Actor::User
            } else if from.is_git_stage() {
                Self::review_skip_recorded(&b.events(&task.id)?)
            } else {
                false
            };
            if actor != Actor::User
                && from == TaskStatus::Testing
                && to.is_past_review()
                && let Some(why) = review_skip_reason(reason)
            {
                meta["review_skipped"] = json!(why);
            }
            changes.log(b, &task.id, TaskEventKind::Moved, &actor, &body, meta)?;
            if !independent_ci_fix_return && !from.is_past_review() && to.is_past_review() {
                follow_up_tasks = self.follow_up(b, &task, &mut changes)?;
            }
            Ok(())
        });
        drop(current_config);
        board_result?;
        self.publish(changes);
        let before = from_status;
        let task = self.task(&task.id, None)?;
        let branch = git_ready.then(|| bound_branch.or_else(|| {
            (!git_steps.is_empty() || task.status.is_git_stage())
                .then(|| task.configured_branch(&policy))
        })).flatten();
        let on_branch = branch
            .as_deref()
            .map(|b| format!(" Branch: {b}."))
            .unwrap_or_default();
        if task.status == TaskStatus::Done && before != TaskStatus::Done && actor != Actor::User {
            let extra = match follow_up_tasks.as_slice() {
                [f] => format!(
                    " A {}-priority follow-up {} is in Backlog.",
                    f.priority, f.key
                ),
                [] => String::new(),
                tasks => format!(" {} follow-ups are in Backlog.", tasks.len()),
            };
            let steps = if git_steps.is_empty() {
                "no git steps".to_string()
            } else {
                git_step_list(&git_steps)
            };
            let checked = if review_skipped {
                "tested, review skipped"
            } else {
                "tested, reviewed"
            };
            let body = format!(
                "{} \"{}\" is Done: {checked}; {steps} per git policy.{extra}",
                task.key, task.title
            );
            self.notify_task(&task, "success", &format!("{} is Done", task.key), &body)?;
        }
        if task.status.is_git_stage() && before != task.status && git_ready {
            let (title, body) = if team_type == TeamType::Independent
                && task.status == TaskStatus::ToMerge
            {
                let work = if git_steps.is_empty() {
                    "no Git steps were dispatched".to_string()
                } else {
                    format!("the git-coder should {}", git_step_list(&git_steps))
                };
                (
                    format!("{} is in To merge", task.key),
                    format!("\"{}\" is in To merge; {work}.{on_branch}", task.title),
                )
            } else {
            let step = git_step_words(task.status);
            let title = format!("{} waits for your OK to {step}", task.key);
            let cannot = match policy.stop_reason(task.status, caps) {
                    Some(why) if policy.switch(task.status) => {
                        format!(" The team cannot do it: {why}.")
                    }
                _ => String::new(),
            };
                let checked = if review_skipped {
                    "tested, review skipped"
                } else {
                    "tested and reviewed"
                };
            let body = format!(
                "\"{}\" is {checked}. Move the card (or answer in chat) to OK {}.{on_branch}{cannot}",
                task.title,
                git_step_noun(task.status)
            );
                (title, body)
            };
            self.notify_task(&task, "warning", &title, &body)?;
        }
        // An active plan's Coordinator already knows which cards it queued. A user move
        // still delivers a queue request so the Coordinator can wake and pick it up.
        let notify_queue = queued && (actor == Actor::User || !self.plans_required()?);
        let coordinator = if notify_queue {
            let priority = match task.priority {
                TaskPriority::Normal => String::new(),
                p => format!(" (priority {p})"),
            };
            let text = format!(
                "[jg-team-dev] Task {} \"{}\" is on the queue{priority}. Read it with task_get.",
                task.key, task.title
            );
            self.tell_coordinator(&task, &text)?
        } else if actor == Actor::User
            && (before.is_git_stage() || before == TaskStatus::Review)
            && task.status.is_past_review()
            && task.status.index() > before.index()
        {
            if !git_steps.is_empty() {
                let text = format!(
                    "[jg-team-dev] The user moved {} from {} to {}: their OK to {}.{on_branch} Run them with the git-coder now.",
                    task.key,
                    before.label(),
                    task.status.label(),
                    git_steps.join(", ")
                );
                self.tell_coordinator(&task, &text)?
            } else {
                None
            }
        } else {
            None
        };
        Ok(MoveResponse {
            task,
            coordinator,
            queued,
            git_steps,
            branch,
        })
    }

    fn approve_member(&self, observed: &Task, actor: &Actor) -> HubResult<MoveResponse> {
        let mut changes = Changes::default();
        self.db.board(|b| {
            let task = b.task(&observed.id)?.ok_or(HubError::NotFound("member"))?;
            self.require_plan_task(b, &task, actor)?;
            ensure_task_can_run(&task)?;
            verify_group_review(b, &task)?;
            b.place(&task.id, &task.workspace, TaskStatus::Approved, None)?;
            changes.log(b, &task.id, TaskEventKind::Moved, actor, "Approved for integration",
                json!({"from":"review","to":"approved","delivery":task.group.as_ref().map(|g| &g.delivery_key)}))?;
            for id in b.dependent_ids(&task.id)? { changes.task(&id); }
            Ok::<_, HubError>(())
        })?;
        self.publish(changes);
        Ok(MoveResponse { task: self.task(&observed.id, None)?, coordinator: None, queued: false,
            branch: None, git_steps: vec![] })
    }

    fn reopen_blocked_commit(&self, task: &Task, actor: &Actor, req: &MoveTaskRequest, worker: &str, wip_limit: u8) -> HubResult<MoveResponse> {
        let Actor::Coordinator { session } = actor else {
            return Err(HubError::Forbidden("only the Coordinator can return a commit blocker to Working".into()));
        };
        let worker = self.session(worker)?;
        if worker.role.as_deref() != Some("git-coder") || worker.parent_id.as_ref() != Some(session) {
            return Err(HubError::Forbidden("commit blocker requires the task's Git-coder".into()));
        }
        let mut changes = Changes::default();
        self.db.board(|b| {
            let mut task = b.task(&task.id)?.ok_or(HubError::NotFound("task"))?;
            let blocked = || HubError::Conflict("commit blocker requires a completed review and a finished Git-coder on its uncommitted boundary".into());
            let review = task.review_result.clone().ok_or_else(blocked)?;
            let from = task.status;
            if req.to != TaskStatus::Working || !(from == TaskStatus::Review || from.is_git_stage()) || task.archived
                || task.current_worker.is_some() || task.waiting.is_some() || task.pipeline_fix_active
                || review.round != task.round().0 || !b.current_parent(Some(session), Some(&task.workspace))?
            {
                return Err(blocked());
            }
            ensure_task_can_run(&task)?;
            if from.is_git_stage() && b.count_in_progress(&task.workspace, &task.id)? >= i64::from(wip_limit) {
                return Err(HubError::Conflict("free a WIP slot before correcting the commit blocker".into()));
            }
            let events = b.events(&task.id)?;
            let finish = events.iter().rev().find(|event| {
                matches!(event.kind, TaskEventKind::WorkerStarted | TaskEventKind::WorkerFinished)
                    && event.meta["skill"] == "git-coder"
            }).ok_or_else(blocked)?;
            let latest_review = events.iter().rev().find(|event| event.kind == TaskEventKind::ReviewResult);
            let start = events.iter().rev().find(|event| {
                event.kind == TaskEventKind::WorkerStarted && event.meta["worker"] == worker.external_id
            });
            if finish.kind != TaskEventKind::WorkerFinished || finish.meta["worker"] != worker.external_id
                || finish.meta["commit_blocker"] != true
                || finish.actor != (Actor::Worker { session: worker.id.clone() })
                || !latest_review.zip(start).is_some_and(|(event, start)| {
                    event.id < start.id && start.id < finish.id && start.actor == *actor
                        && event.meta["worker"] == review.worker && event.meta["round"] == review.round
                })
            {
                return Err(blocked());
            }
            let cycle = b.review_cycle(&task.id)?;
            if b.review_boundary(&task.id, cycle, review.round)?.is_some() {
                return Err(blocked());
            }
            let mut boundaries = std::collections::BTreeMap::new();
            let mut merge = None;
            for (path, _) in task_worktrees(&task)? {
                use jgt_core::commit_plan::{commit_plan, epoch_rounds};
                let plan = commit_plan(&path, &task.key).map_err(|_| blocked())?;
                let rounds = epoch_rounds(&path, &task.key, plan.epoch).map_err(|_| blocked())?;
                let round = rounds.last_key_value().map(|(_, round)| round).ok_or_else(blocked)?;
                if round.source_round != task.snapshot_round() {
                    return Err(blocked());
                }
                let end = round.end.as_ref().ok_or_else(blocked)?;
                let name = path.strip_prefix(&task.workspace).map_err(|_| blocked())?;
                boundaries.insert(name.to_string_lossy().into_owned(), end.clone());
                if let Some(parent) = &round.merge_parent {
                    merge = Some((plan.base_commit, parent.clone()));
                }
            }
            b.c.execute("DELETE FROM task_review_history WHERE task_id=?1 AND cycle=?2 AND round=?3", rusqlite::params![task.id, cycle, review.round])?;
            b.c.execute("DELETE FROM task_completed_reviews WHERE task_id=?1 AND round=?2", rusqlite::params![task.id, review.round])?;
            b.c.execute("UPDATE sandbox_launches SET retired=1 WHERE task_id=?1 AND review_round=?2", rusqlite::params![task.id, review.round])?;
            task.review_result = None;
            task.test_result = None;
            b.save(&task)?;
            b.place(&task.id, &task.workspace, TaskStatus::Working, req.position)?;
            if from == TaskStatus::ToMerge {
                b.clear_task_merge_binding(&task.id)?;
            }
            let mut meta = json!({
                "from": from, "to": TaskStatus::Working, "commit_blocker": worker.id,
                "review_cycle": cycle, "snapshot_round": task.snapshot_round(), "boundaries": boundaries,
                "superseded_review": review,
            });
            if let Some((head, parent)) = merge {
                meta["head"] = json!(head);
                meta["merge_parent"] = json!(parent);
            }
            changes.log(b, &task.id, TaskEventKind::Moved, actor, "commit blocker: continue the same review round", meta)?;
            Ok::<_, HubError>(())
        })?;
        self.publish(changes);
        Ok(MoveResponse { task: self.task(&task.id, None)?, coordinator: None, queued: false, git_steps: Vec::new(), branch: None })
    }

    fn start_merge_conflict_repair(&self, task: &Task, actor: &Actor, req: &MoveTaskRequest, base: &str, wip_limit: u8) -> HubResult<MoveResponse> {
        let binding = self.db.board(|b| b.task_merge_binding(&task.id))?
            .ok_or_else(|| HubError::Conflict("merge repair needs a bound task PR".into()))?;
        let (branch, head) = task_worktree_head(task)
            .ok_or_else(|| HubError::Conflict("merge repair needs the task branch and reviewed head".into()))?;
        if branch != binding.branch || binding.reviewed_tree.is_none()
            || task_worktree_head_tree(task) != binding.reviewed_tree
        {
            return Err(HubError::Conflict("merge repair needs the existing reviewed PR head".into()));
        }
        let base_branch = conflict_base(task, base)?;
        let verifier = self.merge_verifier.read().unwrap_or_else(|e| e.into_inner()).clone();
        let number = task.pr_url.as_deref().and_then(pr_number_from_url)
            .ok_or_else(|| HubError::Conflict("merge repair needs a numbered PR".into()))?;
        if !verify_task_conflict(verifier.as_ref(), task, &binding, &head, base, &base_branch).unwrap_or(false) {
            return Err(HubError::Conflict("could not verify an open conflicting PR at the matching task head and fetched default base".into()));
        }
        let mut changes = Changes::default();
        self.db.board(|b| {
            let mut current = b.task(&task.id)?.ok_or(HubError::NotFound("task"))?;
            let session = match actor { Actor::Coordinator { session } => session, _ => unreachable!() };
            if current != *task || current.current_worker.is_some()
                || !b.current_parent(Some(session.as_str()), Some(&task.workspace))?
                || b.task_merge_binding(&task.id)?.as_ref() != Some(&binding)
                || task_worktree_head(task) != Some((branch.clone(), head.clone()))
                || task_worktree_head_tree(task) != binding.reviewed_tree
                || conflict_base(task, base)? != base_branch
            {
                return Err(HubError::Conflict("task, Coordinator, or Git head changed before merge repair".into()));
            }
            ensure_task_can_run(&current)?;
            if b.count_in_progress(&task.workspace, &task.id)? >= i64::from(wip_limit) {
                return Err(HubError::Conflict("free a WIP slot before starting merge repair".into()));
            }
            self.apply_move(b, &mut current, TaskStatus::Working, actor, &mut changes)?;
            current.pipeline_status = jgt_core::PipelineStatus::Unknown;
            b.save(&current)?;
            b.place(&task.id, &task.workspace, TaskStatus::Working, req.position)?;
            b.clear_task_merge_binding(&task.id)?;
            changes.log(b, &task.id, TaskEventKind::Moved, actor, "verified merge conflict", json!({
                "from": TaskStatus::ToMerge, "to": TaskStatus::Working,
                "head": head, "merge_parent": base, "pr": number,
            }))?;
            Ok::<_, HubError>(())
        })?;
        self.publish(changes);
        Ok(MoveResponse { task: self.task(&task.id, None)?, coordinator: None, queued: false,
            git_steps: Vec::new(), branch: Some(branch) })
    }

    fn refresh_merge_conflict_repair(&self, task: &Task, actor: &Actor, req: &MoveTaskRequest, base: &str) -> HubResult<MoveResponse> {
        let event = self.db.board(|b| current_conflict_repair(b, task))?
            .ok_or_else(|| HubError::Conflict("conflict refresh requires an active verified merge repair".into()))?;
        let (branch, head) = task_worktree_head(task)
            .ok_or_else(|| HubError::Conflict("conflict refresh needs the original task branch and reviewed head".into()))?;
        let number = task.pr_url.as_deref().and_then(pr_number_from_url)
            .ok_or_else(|| HubError::Conflict("conflict refresh needs the same numbered PR".into()))?;
        if task.snapshot_round() != 1 || task.current_worker.is_some() || task.waiting.is_some()
            || event.meta["head"].as_str() != Some(&head) || event.meta["pr"] != json!(number)
            || event.meta["merge_parent"].as_str() == Some(base)
        {
            return Err(HubError::Conflict("conflict refresh requires an idle first repair round at the original head and a different default base".into()));
        }
        require_unrecorded_conflict_snapshot(task, &head)?;
        let base_branch = conflict_base(task, base)?;
        let verifier = self.merge_verifier.read().unwrap_or_else(|e| e.into_inner()).clone();
        if !verify_conflict_head(verifier.as_ref(), task, &branch, &head, base, &base_branch).unwrap_or(false) {
            return Err(HubError::Conflict("could not verify the same open conflicting PR at the new fetched default base".into()));
        }

        let mut changes = Changes::default();
        self.db.board(|b| {
            let mut current = b.task(&task.id)?.ok_or(HubError::NotFound("task"))?;
            let session = match actor { Actor::Coordinator { session } => session, _ => unreachable!() };
            if current != *task || current_conflict_repair(b, &current)?.map(|e| e.id) != Some(event.id)
                || !b.current_parent(Some(session.as_str()), Some(&task.workspace))?
                || task_worktree_head(task) != Some((branch.clone(), head.clone()))
                || conflict_base(task, base)? != base_branch
            {
                return Err(HubError::Conflict("task, Coordinator, or Git head changed before conflict refresh".into()));
            }
            self.require_plan_task(b, &current, actor)?;
            ensure_task_can_run(&current)?;
            require_unrecorded_conflict_snapshot(&current, &head)?;
            let from = current.status;
            // The previous review covered another parent. Refresh its cycle without counting a fix round.
            self.apply_move(b, &mut current, from, actor, &mut changes)?;
            b.save(&current)?;
            b.place(&task.id, &task.workspace, TaskStatus::Working, req.position)?;
            changes.log(b, &task.id, TaskEventKind::Moved, actor, "verified merge conflict", json!({
                "from": from, "to": TaskStatus::Working,
                "head": head, "merge_parent": base, "pr": number, "refreshed": true,
            }))?;
            Ok::<_, HubError>(())
        })?;
        self.publish(changes);
        Ok(MoveResponse { task: self.task(&task.id, None)?, coordinator: None, queued: false, git_steps: Vec::new(), branch: Some(branch) })
    }

    fn move_review_only(&self, task: &Task, actor: &Actor, req: &MoveTaskRequest, evidence: &str, wip_limit: u8) -> HubResult<MoveResponse> {
        use jgt_core::ReviewScopeKind;
        use TaskStatus::{Done, Review, ToMerge};
        if evidence.is_empty() || !matches!(req.to, Done | Review) {
            return Err(HubError::BadRequest("review-only moves need an evidence summary or a reason to reopen, and a target of Review or Done".into()));
        }
        let mut changes = Changes::default();
        self.db.board(|b| {
            let mut task = b.task(&task.id)?.ok_or(HubError::NotFound("task"))?;
            ensure_task_can_run(&task)?;
            let from = task.status;
            if !matches!(from, Review | ToMerge) || task.archived || task.current_worker.is_some()
                || task.snapshot_round() != 1 || task.pr_url.is_some() || !task.repository_prs.is_empty()
            {
                return Err(HubError::Conflict("review-only moves require an idle first round in Review or To merge without a pull request".into()));
            }
            let cycle = b.review_cycle(&task.id)?;
            if b.review_boundary(&task.id, cycle, 1)?.is_some()
                || b.task_merge_binding(&task.id)?.is_some_and(|binding| binding.reviewed_tree.is_some())
            {
                return Err(HubError::Conflict("this task has a reviewed Git boundary".into()));
            }
            let review = task.review_result.as_ref()
                .ok_or_else(|| HubError::Conflict("review-only moves need a recorded review".into()))?;
            if req.to == Done && (task.waiting.is_some()
                || review.decision != ReviewDecision::Approved || !review.findings.is_empty()
                || review.scope.as_ref().is_none_or(|scope| scope.kind != ReviewScopeKind::Full || scope.reviewed.trim().is_empty()))
            {
                return Err(HubError::Conflict("review-only completion needs a full approved review covering the task's acceptance evidence".into()));
            }
            if req.to == Review && from == ToMerge && b.count_in_progress(&task.workspace, &task.id)? >= i64::from(wip_limit) {
                return Err(HubError::Conflict("free a WIP slot before returning the task to Review".into()));
            }
            verify_review_only_worktrees(&task)?;
            self.apply_move(b, &mut task, req.to, actor, &mut changes)?;
            b.save(&task)?;
            b.place(&task.id, &task.workspace, req.to, req.position)?;
            b.clear_task_merge_binding(&task.id)?;
            changes.log(b, &task.id, TaskEventKind::Moved, actor, evidence, json!({
                "from": from, "to": req.to, "reason": req.reason, "review_only": true, "review_cycle": cycle,
            }))?;
            if req.to == Done {
                for id in b.dependent_ids(&task.id)? {
                    changes.task(&id);
                }
            }
            Ok::<_, HubError>(())
        })?;
        self.publish(changes);
        Ok(MoveResponse {
            task: self.task(&task.id, None)?,
            coordinator: None,
            queued: false,
            git_steps: Vec::new(),
            branch: None,
        })
    }

    /// Posts a `notify` message in the Coordinator's chat for a task reaching Done or getting
    /// *Waiting for you*: it shows in the chat, and the notifier turns it into a desktop
    /// notification like any other (no second notification path).
    fn notify_task(&self, task: &Task, level: &str, title: &str, body: &str) -> HubResult<()> {
        if let Some(coordinator) = self.db.current_coordinator(&task.workspace)? {
            let meta = json!({ "title": title, "level": level, "task_id": task.id });
            let req = AgentMessageRequest {
                kind: jgt_core::MessageKind::Notify,
                body: body.to_string(),
                meta,
            };
            self.agent_message(&coordinator.id, &req)?;
        }
        Ok(())
    }

    fn notify_waiting(&self, task: &Task) -> HubResult<()> {
        let Some(waiting) = &task.waiting else {
            return Ok(());
        };
        let body = format!(
            "{} \"{}\" is waiting for you: {}",
            task.key, task.title, waiting.reason
        );
        self.notify_task(
            task,
            "warning",
            &format!("{} is waiting for you", task.key),
            &body,
        )
    }

    /// Queues `text` for the workspace's current Coordinator, as a relayed message tagged with the
    /// task, and returns that Coordinator so the caller can wake it (the hub never starts agents).
    /// With no Coordinator running, the task's log says so.
    pub(crate) fn tell_coordinator(&self, task: &Task, text: &str) -> HubResult<Option<Session>> {
        let Some(coordinator) = self.db.current_coordinator(&task.workspace)? else {
            let mut changes = Changes::default();
            self.db.board(|b| {
                changes.log(
                    b,
                    &task.id,
                    TaskEventKind::Note,
                    &Actor::Hub,
                    NO_COORDINATOR,
                    json!({}),
                )
            })?;
            self.publish(changes);
            return Ok(None);
        };
        let meta = json!({ "relay_from": null, "task_id": task.id });
        let message = self.db.insert_message(
            &coordinator.id,
            jgt_core::Direction::ToAgent,
            jgt_core::MessageKind::Text,
            text,
            &meta,
            jgt_core::Delivery::Queued,
        )?;
        self.bump();
        self.emit_message(&message);
        self.emit_session(&coordinator.id);
        Ok(Some(self.session(&coordinator.id)?))
    }

    /// Reminds the Coordinator when it becomes Idle with tasks on the queue and capacity to work them.
    pub(crate) fn remind_queue_if_idle(&self, session: &Session) -> HubResult<()> {
        if !session.is_coordinator() {
            return Ok(());
        }
        let Some(workspace) = session.cwd.as_deref().map(jgt_core::team::project_folder) else {
            return Ok(());
        };
        if workspace.is_empty() {
            return Ok(());
        }
        if self.db.has_queued(&session.id)? {
            return Ok(());
        }
        let tasks = self.tasks(workspace, false)?;
        let actor = Actor::Coordinator { session: session.id.clone() };
        let in_scope = |task: &&Task| self.db.board(|b| self.require_plan_task(b, task, &actor)).is_ok();
        let mut ready = Vec::new();
        if self.plans_required()? && tasks.iter().all(|task| task.current_worker.is_none()) {
            ready.extend(tasks.iter().filter(|task| {
                task.status == TaskStatus::Working
                    && task.run_id.is_some()
                    && task.waiting.is_none()
                    && task.blocked_by.is_empty()
                    && !task.dependency_paused
            }).filter(in_scope));
        }
        let resume_working = !ready.is_empty();
        if !resume_working {
            let in_progress = tasks.iter().filter(|t| t.status.in_progress() && !t.dependency_paused).count();
            let wip_limit = self.config().team.wip_limit(Path::new(workspace));
            if in_progress < usize::from(wip_limit) {
                ready.extend(tasks.iter()
                    .filter(|t| (t.status == TaskStatus::OnQueue || t.dependency_paused) && t.blocked_by.is_empty())
                    .filter(in_scope));
            }
        }
        let Some(first_task) = ready.first() else {
            return Ok(());
        };
        let key_set = ready
            .iter()
            .map(|t| if resume_working {
                format!("working:{}:{}", t.key, t.run_id.as_deref().unwrap_or_default())
            } else {
                t.key.clone()
            })
            .collect::<Vec<_>>()
            .join(",");
        {
            let reminders = self
                .queue_reminders
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some((last_keys, last_time)) = reminders.get(&session.id)
                && last_keys == &key_set
                && last_time.elapsed() < Duration::from_secs(10 * 60)
            {
                return Ok(());
            }
        }
        let mut keys_str = ready.iter().take(5).map(|t| t.key.as_str()).collect::<Vec<_>>().join(", ");
        if ready.len() > 5 {
            keys_str.push_str(", ...");
        }
        let text = if resume_working {
            format!("[jg-team-dev] Active plan cards in Working have no attached worker: {keys_str}. Check the linked runs and continue the next eligible step on the first card.")
        } else if ready.iter().any(|task| task.dependency_paused) {
            format!("[jg-team-dev] Tasks ready to start or resume: {keys_str}. A paused Working task must reacquire a WIP slot before dispatch.")
        } else {
            format!(
                "[jg-team-dev] {} task(s) are on the queue: {keys_str}. Take the next one (task_list status=on_queue).",
                ready.len()
            )
        };
        let meta = json!({ "relay_from": null, "task_id": first_task.id });
        let message = self.db.insert_message(
            &session.id,
            jgt_core::Direction::ToAgent,
            jgt_core::MessageKind::Text,
            &text,
            &meta,
            jgt_core::Delivery::Queued,
        )?;
        self.queue_reminders
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session.id.clone(), (key_set, Instant::now()));
        self.bump();
        self.emit_message(&message);
        self.emit_session(&session.id);
        Ok(())
    }

    /// What entering `to` does to a task's results and flags. The task is saved by the caller.
    fn apply_move(
        &self,
        b: &Board,
        task: &mut Task,
        to: TaskStatus,
        actor: &Actor,
        changes: &mut Changes,
    ) -> HubResult<()> {
        use TaskStatus::*;
        let from = task.status;
        if task.archived {
            // Moving an archived task brings it back on the Board.
            task.archived = false;
        }
        if from == Done || (from.is_git_stage() && !to.is_past_review()) || (from == Review && to == Review) {
            // Reopened: a fresh start (decision 3).
            task.review_rounds = 0;
            b.c.execute("DELETE FROM task_completed_reviews WHERE task_id = ?1", [&task.id])?;
            b.c.execute("INSERT INTO task_review_cycles (task_id, cycle) VALUES (?1, 2)
                ON CONFLICT(task_id) DO UPDATE SET cycle = cycle + 1", [&task.id])?;
            task.round_limit = ROUND_LIMIT;
            task.test_result = None;
            task.review_result = None;
            task.waiting = None;
            task.done_at = None;
            if from == Review && to == Review {
                b.c.execute("UPDATE sandbox_launches SET retired = 1 WHERE task_id = ?1", [&task.id])?;
            }
        }
        if from == Review && to == Working {
            // Only a completed review starts another review-fix round. Retesting an
            // unfinished implementation remains in its existing snapshot round.
            task.review_rounds += 1;
            task.test_result = None;
        }
        match to {
            // A new pass starts: no green test or approved review may outlive it (a user move
            // Testing → Working → Review would otherwise carry the old green test). Only what
            // sent the task back stays, for the coder: the red test's failures, the review's
            // requested changes.
            Working => {
                task.test_result = task
                    .test_result
                    .take()
                    .filter(|t| t.status == TestStatus::Fail);
                task.review_result = task
                    .review_result
                    .take()
                    .filter(|r| r.decision == ReviewDecision::Changes);
            }
            // Returning to a user-owned queue starts a new pass too. Keep requested-change
            // findings so the coder still has them, but do not reuse a green test or approval.
            Backlog | OnQueue => {
                task.test_result = task.test_result.take().filter(|t| t.status == TestStatus::Fail);
                task.review_result = task.review_result.take().filter(|r| r.decision == ReviewDecision::Changes);
            }
            Testing => {
                task.test_result = None;
                if !task.pipeline_fix_active {
                    task.review_result = task.review_result.take().filter(|r| r.decision == ReviewDecision::Changes);
                }
            }
            // Only a test of the pass that just left Testing counts for this review: an earlier
            // green test must not reach Done by a user move straight to Review.
            Review => {
                task.review_result = None;
                if from != Testing {
                    task.test_result = None;
                }
            }
            Done => task.done_at = Some(now_ms()),
            _ => {}
        }
        let legacy_limit = task
            .waiting
            .as_ref()
            .is_some_and(|w| w.kind == WaitingKind::RoundLimit);
        if task.waiting.is_some()
            && (matches!(to, Backlog | Done) || to.is_git_stage() || legacy_limit)
        {
            task.waiting = None;
            changes.log(
                b,
                &task.id,
                TaskEventKind::Waiting,
                actor,
                "cleared",
                json!({ "waiting": null }),
            )?;
        }
        Ok(())
    }

    /// On Done with review findings left (an approved review with findings that are neither
    /// critical nor high, or a user move): a follow-up task in Backlog that carries them (K8, E4).
    fn follow_up(&self, b: &Board, task: &Task, changes: &mut Changes) -> HubResult<Vec<Task>> {
        let Some(review) = &task.review_result else {
            return Ok(Vec::new());
        };
        if review.findings.is_empty() {
            return Ok(Vec::new());
        }
        let findings = review.findings.as_slice();
        let description = format!(
            "Findings left by review round {} of {} \"{}\":\n\n{}\n",
            review.round,
            task.key,
            task.title,
            render_findings(findings)
        );
        let priority = follow_up_priority(findings);
        let follow = b.insert_task(&NewTask {
            workspace: &task.workspace,
            title: &format!("Follow-up: {}", task.title),
            description: &description,
            priority,
            status: TaskStatus::Backlog,
            parent_id: Some(&task.id),
        })?;
        let meta = json!({ "status": TaskStatus::Backlog, "parent_id": task.id });
        changes.log(b, &follow.id, TaskEventKind::Created, &Actor::Hub, "", meta)?;
        let body = format!("follow-up of {}", task.key);
        changes.log(
            b,
            &follow.id,
            TaskEventKind::FollowUp,
            &Actor::Hub,
            &body,
            json!({ "task": task.id }),
        )?;
        let body = format!(
            "{} findings moved to {} (priority {})",
            findings.len(),
            follow.key,
            priority
        );
        changes.log(
            b,
            &task.id,
            TaskEventKind::FollowUp,
            &Actor::Hub,
            &body,
            json!({ "follow_up": follow.id }),
        )?;
        Ok(vec![follow])
    }

    /// Checks that `worker` is a session with one of `roles`, started by the acting Coordinator.
    fn check_worker(&self, worker: &str, roles: &[&str], actor: &Actor) -> HubResult<Session> {
        let session = match self.db.session(worker)? {
            Some(s) => s,
            None => {
                let matches = if worker.len() >= 8 {
                    self.db.sessions_by_prefix(worker)?
                } else {
                    Vec::new()
                };
                match matches.len() {
                    1 => matches.into_iter().next().unwrap(),
                    0 => {
                        return Err(HubError::BadRequest(format!(
                            "worker {worker} is not a known session; use the full session id (26 chars, `jg-team-dev sessions`)"
                        )));
                    }
                    n => {
                        let list = matches
                            .iter()
                            .map(|s| format!("{} ({})", s.display_name(), s.id))
                            .collect::<Vec<_>>()
                            .join(", ");
                        return Err(HubError::BadRequest(format!(
                            "{n} sessions match `{worker}`: {list}"
                        )));
                    }
                }
            }
        };
        let role = session.role.clone().unwrap_or_default();
        if !roles.contains(&role.as_str()) {
            return Err(HubError::BadRequest(format!(
                "worker {} is not a {}",
                session.display_name(),
                roles.join(" or a ")
            )));
        }
        if let Actor::Coordinator {
            session: coordinator,
        } = actor
            && session.parent_id.as_deref() != Some(coordinator.as_str())
        {
            return Err(HubError::BadRequest(format!(
                "{role} {} was not started by this Coordinator",
                session.display_name()
            )));
        }
        Ok(session)
    }

    /// Records the test (task in Testing) or the review (task in Review) of the current pass.
    pub fn record_results(
        &self,
        id: &str,
        workspace: Option<&str>,
        req: &ResultRequest,
    ) -> HubResult<Task> {
        let task = self.task(id, workspace)?;
        let actor = self.writer(&req.actor, &task.workspace)?;
        self.db.board(|b| self.require_plan_task(b, &task, &actor))?;
        let mut changes = Changes::default();
        match (&req.test, &req.review) {
            (Some(test), None) => {
                let worker = self.check_worker(&test.worker, TEST_ROLES, &actor)?;
                self.db.board(|b| {
                    let mut task = b.task(&task.id)?.ok_or(HubError::NotFound("task"))?;
                    ensure_task_can_run(&task)?;
                    if task.status != TaskStatus::Testing {
                        return Err(HubError::Conflict(format!(
                            "{} is in {}: test results go to a task in Testing",
                            task.key,
                            task.status.label()
                        )));
                    }
                    task.test_result = Some(TestResult {
                        status: test.status,
                        worker: worker.id.clone(),
                        summary: test.summary.clone(),
                        failures: test.failures.clone(),
                        at: now_ms(),
                    });
                    b.save(&task)?;
                    let meta = json!({
                        "status": test.status, "worker": worker.id, "failures": test.failures, "role": worker.role,
                    });
                    let body = test.summary.clone();
                    changes.log(b, &task.id, TaskEventKind::TestResult, &actor, &body, meta)?;
                    Ok(())
                })?;
            }
            (None, Some(review)) => {
                if review.decision == ReviewDecision::Approved
                    && review.scope.as_ref().is_some_and(|scope| {
                        scope.kind != jgt_core::ReviewScopeKind::Full
                            && (scope.reviewed.trim().is_empty()
                                || scope.limitations.trim().is_empty())
                    })
                {
                    return Err(HubError::BadRequest(
                        "a limited approval needs a reviewed scope and limitations".into(),
                    ));
                }
                if task.integration() && task.review_rounds == 0
                    && review.scope.as_ref().is_none_or(|s| s.kind != jgt_core::ReviewScopeKind::Full || s.reviewed.trim().is_empty()) {
                    return Err(HubError::BadRequest("integration requires a full group diff review".into()));
                }
                let findings = validate_findings(&review.findings)?;
                let count = |l: Severity| findings.iter().filter(|f| f.level() == l).count();
                let (critical, high) = (count(Severity::Critical), count(Severity::High));
                match review.decision {
                    ReviewDecision::Approved if critical + high > 0 => {
                        return Err(HubError::BadRequest(
                            "an approved review cannot carry a critical or high finding".into(),
                        ));
                    }
                    ReviewDecision::Changes if critical + high == 0 => {
                        return Err(HubError::BadRequest(
                            "a review that requests changes needs a critical or high finding; findings that are \
                             neither never start a fix round: approve, and they go to the follow-up task (E4)"
                                .into(),
                        ));
                    }
                    _ => {}
                }
                let worker = self.check_worker(&review.worker, REVIEW_ROLES, &actor)?;
                let independent = worker.sandbox_project.is_some()
                    || self.config().team.team_type_in(&self.data_dir, Path::new(&task.workspace)) == TeamType::Independent;
                self.db.board(|b| {
                    let mut task = b.task(&task.id)?.ok_or(HubError::NotFound("task"))?;
                    ensure_task_can_run(&task)?;
                    if task.status != TaskStatus::Review {
                        return Err(HubError::Conflict(format!(
                            "{} is in {}: reviews go to a task in Review",
                            task.key,
                            task.status.label()
                        )));
                    }
                    let round = task.review_rounds + 1;
                    let cycle = b.review_cycle(&task.id)?;
                    if b.events(&task.id)?.iter().rev().any(|event| {
                        event.kind == TaskEventKind::Moved && event.meta["commit_blocker"].is_string()
                            && event.meta["review_cycle"] == cycle && event.meta["superseded_review"]["round"] == round
                            && event.meta["superseded_review"]["worker"] == worker.id
                    }) {
                        return Err(HubError::Conflict("the blocked snapshot needs a fresh reviewer".into()));
                    }
                    if independent {
                        if !matches!(&actor, Actor::Coordinator { session } if Some(session) == worker.parent_id.as_ref()) {
                            return Err(HubError::Forbidden("only its Coordinator can report the review".into()));
                        }
                        if task.archived || !b.current_parent(worker.parent_id.as_deref(), Some(&task.workspace))? {
                            return Err(HubError::Conflict("review round closed or Coordinator replaced".into()));
                        }
                    }
                    if let Some(existing) = b.review_at_round(&task.id, round)? {
                        if existing.decision != review.decision || existing.worker != worker.id
                            || existing.findings != findings || existing.scope != review.scope {
                            return Err(HubError::Conflict("a different review result is already recorded for this round".into()));
                        }
                        if task.review_result.as_ref() != Some(&existing) {
                            task.review_result = Some(existing);
                            b.save(&task)?;
                        }
                        return Ok(());
                    }
                    if independent {
                        b.record_review_launch(&task, &worker)?;
                    }
                    b.c.execute(
                        "INSERT OR IGNORE INTO task_completed_reviews (task_id, round) VALUES (?1, ?2)",
                        rusqlite::params![task.id, round],
                    )?;
                    let result = ReviewResult {
                        decision: review.decision,
                        round,
                        worker: worker.id.clone(),
                        findings,
                        scope: review.scope.clone(),
                        at: now_ms(),
                    };
                    b.c.execute("INSERT INTO task_review_history (task_id, cycle, round, result)
                        VALUES (?1, COALESCE((SELECT cycle FROM task_review_cycles WHERE task_id = ?1), 1), ?2, ?3)",
                        rusqlite::params![task.id, round, serde_json::to_string(&result).expect("review result serializes")])?;
                    let meta = json!({
                        "decision": review.decision, "round": round, "worker": worker.id,
                        "findings": result.findings.len(), "critical": critical, "high": high, "role": worker.role,
                        "scope": result.scope,
                    });
                    task.review_result = Some(result);
                    b.save(&task)?;
                    let body = format!("round {round}: {}", review.decision);
                    changes.log(b, &task.id, TaskEventKind::ReviewResult, &actor, &body, meta)?;
                    Ok(())
                })?;
            }
            _ => {
                return Err(HubError::BadRequest(
                    "send either a test or a review result".into(),
                ));
            }
        }
        self.publish(changes);
        self.task(&task.id, None)
    }

    /// Clears *Waiting: usage limit* on every task whose limit reset `RESUME_AFTER_MS` ago, and
    /// queues "[jg-team-dev] Usage limit reset: resume JGT-n" for its Coordinator (E7 step 3).
    /// The monitor calls it and wakes the Coordinators it returns: the hub owns this timer,
    /// because the Coordinator may be asleep or stopped by the limit itself.
    pub fn resume_usage_limits(&self) -> HubResult<Vec<Session>> {
        let now = now_ms();
        let due: Vec<(Task, Option<String>)> = self.db.board(|b| {
            let mut due = vec![];
            for task in b.waiting_tasks()? {
                let Some(w) = task
                    .waiting
                    .as_ref()
                    .filter(|w| w.kind == WaitingKind::UsageLimit)
                else {
                    continue;
                };
                if w.until.is_some_and(|until| until + RESUME_AFTER_MS <= now) {
                    let resume = b.events(&task.id)?.into_iter().rev().find_map(|e| {
                        (e.kind == TaskEventKind::Waiting)
                            .then(|| {
                                e.meta
                                    .get("resume_brief")
                                    .and_then(|p| p.as_str())
                                    .map(str::to_owned)
                            })
                            .flatten()
                    });
                    due.push((task, resume));
                }
            }
            Ok::<_, rusqlite::Error>(due)
        })?;
        let mut wake: Vec<Session> = vec![];
        for (task, resume) in due {
            let mut changes = Changes::default();
            self.db.board(|b| {
                let null: Option<String> = None;
                b.set_columns(&task.id, &[("waiting", &null)])?;
                changes.log(
                    b,
                    &task.id,
                    TaskEventKind::Waiting,
                    &Actor::Hub,
                    "cleared: the usage limit reset",
                    json!({ "waiting": null }),
                )
            })?;
            self.publish(changes);
            let resume = resume
                .map(|p| format!(" Resume brief: {p}."))
                .unwrap_or_default();
            let text = format!(
                "[jg-team-dev] Usage limit reset: resume {} \"{}\". Start a fresh worker in the same worktree with the \
                 resume brief; it must not restart the work.{resume}",
                task.key, task.title
            );
            if let Some(c) = self.tell_coordinator(&task, &text)?
                && !wake.iter().any(|w| w.id == c.id)
            {
                wake.push(c);
            }
        }
        Ok(wake)
    }

    /// Finds tasks in Working, Testing or Review with no worker running and pings their Coordinator.
    pub fn check_stalled_tasks(&self) -> HubResult<Vec<Session>> {
        self.check_stalled_tasks_at(now_ms(), STALLED_AFTER_MS)
    }

    /// Finds tasks in Working, Testing or Review with no worker running whose last activity is older
    /// than `stalled_after_ms`, and pings their Coordinator. Threshold and time are parameterized
    /// for tests.
    pub fn check_stalled_tasks_at(
        &self,
        now: i64,
        stalled_after_ms: i64,
    ) -> HubResult<Vec<Session>> {
        let tasks = self.db.board(|b| b.in_progress_tasks())?;
        let stalled: Vec<(Task, i64)> = tasks
            .into_iter()
            .filter(|(t, last_activity)| {
                let waiting_for_user = t.status == TaskStatus::Review
                    && t.review_result
                        .as_ref()
                        .is_some_and(|r| r.decision == ReviewDecision::Changes);
                t.current_worker.is_none()
                    && t.blocked_by.is_empty()
                    && !t.dependency_paused
                    && t.waiting.is_none()
                    && !t.archived
                    && !waiting_for_user
                    && *last_activity + stalled_after_ms <= now
            })
            .collect();

        let mut to_ping = vec![];
        {
            let mut reminders = self
                .stalled_reminders
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let stalled_ids: std::collections::HashSet<&str> =
                stalled.iter().map(|(t, _)| t.id.as_str()).collect();
            reminders.retain(|k, _| {
                k.rsplit_once(':')
                    .map(|(id, _)| stalled_ids.contains(id))
                    .unwrap_or(false)
            });
            for (task, last_activity) in stalled {
                let key = format!("{}:{last_activity}", task.id);
                if let Some(&last_ping) = reminders.get(&key)
                    && now < last_ping + STALLED_REPING_AFTER_MS
                {
                    continue;
                }
                to_ping.push((task, last_activity));
            }
        }

        let mut wake: Vec<Session> = vec![];
        for (task, last_activity) in to_ping {
            if self.db.current_coordinator(&task.workspace)?.is_none() {
                continue;
            }
            let minutes = ((now - last_activity).max(0) / (60 * 1000)).max(1);
            let text = format!(
                "[jg-team-dev] Task {} \"{}\" has sat in {} for {minutes} min with no worker running. \
                 Take the next step for your team mode: independent teams go to review and run tests in the pipeline; default teams record local test results before review, \
                 or tell the user what blocks it.",
                task.key,
                task.title,
                task.status.label()
            );
            if let Some(c) = self.tell_coordinator(&task, &text)?
                && !wake.iter().any(|w| w.id == c.id)
            {
                wake.push(c);
            }
            {
                let mut reminders = self
                    .stalled_reminders
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let prefix = format!("{}:", task.id);
                reminders.retain(|k, _| !k.starts_with(&prefix));
                reminders.insert(format!("{}:{last_activity}", task.id), now);
            }
        }
        Ok(wake)
    }

    /// Archives the Done tasks that got there more than seven days ago (K15); the monitor calls
    /// it on its slow tick. Returns how many it archived.
    pub fn archive_done_tasks(&self) -> HubResult<usize> {
        let mut changes = Changes::default();
        let count = self.db.board(|b| {
            let ids = b.done_before(now_ms() - ARCHIVE_AFTER_MS)?;
            for id in &ids {
                b.archive(id)?;
                changes.log(
                    b,
                    id,
                    TaskEventKind::Archived,
                    &Actor::Hub,
                    "7 days in Done",
                    json!({}),
                )?;
            }
            Ok::<_, rusqlite::Error>(ids.len())
        })?;
        if count > 0 {
            self.publish(changes);
        }
        Ok(count)
    }

    /// Adds a comment, question, answer, link or worker start/finish to a task's log. Workers may
    /// only report their own start and finish.
    pub fn add_task_event(
        &self,
        id: &str,
        workspace: Option<&str>,
        req: &TaskEventRequest,
    ) -> HubResult<TaskEvent> {
        use TaskEventKind::*;
        let task = self.task(id, workspace)?;
        let actor = self.actor(&req.actor, &task.workspace)?;
        if !matches!(
            req.kind,
            Comment | Question | Answer | Link | WorkerStarted | WorkerFinished
        ) {
            return Err(HubError::BadRequest(format!(
                "{} events are written by the hub",
                req.kind
            )));
        }
        if matches!(actor, Actor::Worker { .. })
            && !matches!(req.kind, WorkerStarted | WorkerFinished)
        {
            return Err(HubError::Forbidden(
                "workers can read the Board but not change it; report to your Coordinator".into(),
            ));
        }
        if req.kind == Comment && req.body.trim().is_empty() {
            return Err(HubError::BadRequest("the comment is empty".into()));
        }
        let mut changes = Changes::default();
        let limit = (req.kind == WorkerFinished)
            .then(|| usage_limit(&req.meta))
            .flatten();
        let mut flagged = false;
        let event = self.db.board(|b| {
            self.require_plan_task(b, &task, &actor)?;
            changes.log(
                b,
                &task.id,
                req.kind,
                &actor,
                req.body.trim(),
                req.meta.clone(),
            )?;
            let event = changes
                .events
                .last()
                .cloned()
                .ok_or(HubError::NotFound("task event"))?;
            // A worker stopped by the usage limit (E7): the task waits until the reset, unless it
            // already waits for the user's answer.
            if let Some((resets, until, resume)) = &limit {
                let mut task = b.task(&task.id)?.ok_or(HubError::NotFound("task"))?;
                if task
                    .waiting
                    .as_ref()
                    .is_none_or(|w| w.kind == WaitingKind::UsageLimit)
                {
                    task.waiting = Some(jgt_core::Waiting {
                        kind: WaitingKind::UsageLimit,
                        reason: format!("usage limit, resets {resets}"),
                        question_id: None,
                        since: now_ms(),
                        until: *until,
                    });
                    let waiting = crate::db::to_json(&task.waiting);
                    b.set_columns(&task.id, &[("waiting", &waiting)])?;
                    let meta = json!({ "waiting": task.waiting, "resume_brief": resume });
                    changes.log(
                        b,
                        &task.id,
                        TaskEventKind::Waiting,
                        &Actor::Hub,
                        &format!("usage limit, resets {resets}"),
                        meta,
                    )?;
                    flagged = true;
                }
            }
            Ok::<_, HubError>(event)
        })?;
        self.publish(changes);
        if flagged {
            self.notify_waiting(&self.task(&task.id, None)?)?;
        }
        // A comment of the user's reaches the Coordinator like a chat message (K13); the client
        // wakes it, as after a queue move.
        if req.kind == Comment && actor == Actor::User {
            let text = format!(
                "[jg-team-dev] Comment on {} \"{}\": {}",
                task.key,
                task.title,
                req.body.trim()
            );
            self.tell_coordinator(&task, &text)?;
        }
        Ok(event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspaces_lose_the_trailing_slash() {
        assert_eq!(normalize_workspace("/work/app/"), "/work/app");
        assert_eq!(normalize_workspace("/work/app"), "/work/app");
        assert_eq!(
            normalize_workspace("/work/app/.team/worktrees/jgt-5"),
            "/work/app"
        );
        assert_eq!(normalize_workspace("/"), "/");
        assert_eq!(normalize_workspace("  "), "");
    }
}
