//! `jg-team-dev snapshot`: immutable verification boundaries used to build one ordered commit
//! plan per task-work epoch. Legacy `checked-<round>` refs are adopted without overwriting them.
//!
//! The tree is written through a temporary index (`GIT_INDEX_FILE`): snapshotting leaves the
//! branch, real index and worktree untouched. Only the git-coder later commits the plan.

use crate::tasks::Board;
use anyhow::{Context, Result, bail};
use jgt_core::Task;
use jgt_core::api::ReviewBoundaryResponse;
#[cfg(test)]
use jgt_core::TaskStatus;
use jgt_core::commit_plan::{
    commit_plan, commit_tree, epoch_base, epoch_prefix, epoch_rounds, epochs, head_commit,
    plan_prefix, refs, target, tree,
};
use std::{
    path::{Path, PathBuf},
    process::Command,
};

#[derive(clap::Args)]
pub struct SnapshotArgs {
    /// The task (JGT-12).
    #[arg(long)]
    pub task: String,
    /// The task cycle to begin or save (default: the current Board cycle).
    #[arg(long)]
    pub round: Option<i64>,
    /// Print the diff of the worktree since the newest snapshot instead of saving one.
    #[arg(long)]
    pub diff: bool,
    /// With --diff: compare against this full task-branch commit ID.
    #[arg(long, requires = "diff")]
    pub base_commit: Option<String>,
    /// Start or resume the current coding round's immutable boundary.
    #[arg(long, conflicts_with_all = ["diff", "plan", "verify_commits"])]
    pub begin: bool,
    /// Print the complete ordered plan for separate commits.
    #[arg(long, conflicts_with_all = ["diff", "begin", "verify_commits"])]
    pub plan: bool,
    /// Verify that the planned rounds have already been committed, without creating commits.
    #[arg(long, conflicts_with_all = ["diff", "begin", "plan"])]
    pub verify_commits: bool,
    /// With --diff: only the changed files and line counts.
    #[arg(long, requires = "diff")]
    pub stat: bool,
    /// The task's worktree (default: the one on the task, else `.team/worktrees/<key>`).
    #[arg(long)]
    pub worktree: Option<PathBuf>,
    /// The workspace (default: the Coordinator's folder, or the current one).
    #[arg(long)]
    pub workspace: Option<PathBuf>,
}

fn git(dir: &Path, index: Option<&Path>, args: &[&str]) -> Result<String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir).args(args);
    if let Some(index) = index {
        cmd.env("GIT_INDEX_FILE", index);
    }
    let out = cmd.output().context("running git")?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

/// `refs/jgt/jgt-12/checked-` for `JGT-12`.
fn prefix(key: &str) -> String {
    format!("refs/jgt/{}/checked-", key.trim().to_lowercase())
}

fn round_prefix(key: &str, epoch: i64, number: i64, source_round: i64) -> String {
    format!(
        "{}rounds/{number:06}-{source_round:06}/",
        epoch_prefix(key, epoch)
    )
}

fn create_ref(dir: &Path, name: &str, oid: &str) -> Result<()> {
    if let Some(existing) = target(dir, name)? {
        if existing == oid {
            return Ok(());
        }
        bail!(
            "snapshot boundary {name} already exists with different contents; refusing to overwrite it"
        );
    }
    let format = git(dir, None, &["rev-parse", "--show-object-format"])?;
    let zero = "0".repeat(if format == "sha256" { 64 } else { 40 });
    git(dir, None, &["update-ref", name, oid, &zero])?;
    Ok(())
}

fn legacy_snapshots(dir: &Path, key: &str) -> Result<Vec<(i64, String)>> {
    let root = prefix(key);
    let mut values = refs(dir, root.trim_end_matches("checked-"))?
        .iter()
        .filter_map(|name| {
            let number = name.strip_prefix(&root)?.parse::<i64>().ok()?;
            Some((number, name.clone()))
        })
        .collect::<Vec<_>>();
    values.sort_by_key(|(number, _)| *number);
    Ok(values)
}

fn global_latest(dir: &Path, key: &str) -> Result<i64> {
    let mut latest = legacy_snapshots(dir, key)?.last().map_or(0, |(n, _)| *n);
    for epoch in epochs(dir, key)? {
        if let Some(n) = epoch_rounds(dir, key, epoch)?.keys().next_back() {
            latest = latest.max(*n);
        }
    }
    Ok(latest)
}

fn begin_in_epoch(
    dir: &Path,
    key: &str,
    epoch: i64,
    source_round: i64,
    first_number: i64,
) -> Result<i64> {
    let base = epoch_base(dir, key, epoch)?;
    let current_head = head_commit(dir)?;
    let current_head_tree = commit_tree(dir, &current_head)?;
    let base_tree = commit_tree(dir, &base)?;
    let rounds = epoch_rounds(dir, key, epoch)?;
    let Some((last_number, last)) = rounds.iter().next_back() else {
        if current_head != base || source_round != 1 {
            bail!(
                "commit plan epoch {epoch} is missing its first round boundary; refusing to combine work"
            );
        }
        let name = format!(
            "{}start",
            round_prefix(key, epoch, first_number, source_round)
        );
        create_ref(dir, &name, &base_tree)?;
        return Ok(first_number);
    };

    if last.end.is_none() {
        if last.source_round == source_round && current_head == base {
            return Ok(*last_number);
        }
        if source_round > last.source_round {
            bail!(
                "commit plan is missing the completed boundary for task cycle {}; refusing to combine rounds",
                last.source_round
            );
        }
        bail!(
            "task cycle {source_round} conflicts with the incomplete boundary for task cycle {}; refusing to reuse it",
            last.source_round
        );
    }

    let latest_end = last.end.as_deref().expect("checked above");
    if current_head == base {
        if source_round != last.source_round + 1 {
            if source_round <= last.source_round {
                bail!(
                    "task round reset to {source_round} while earlier rounds remain uncommitted; start is ambiguous, so no boundary was changed"
                );
            }
            bail!("commit plan is missing a boundary before task cycle {source_round}");
        }
        let number = last_number + 1;
        let name = format!("{}start", round_prefix(key, epoch, number, source_round));
        create_ref(dir, &name, latest_end)?;
        return Ok(number);
    }

    if current_head_tree != latest_end {
        bail!(
            "task branch HEAD no longer matches the saved commit plan; refusing to reuse stale boundaries"
        );
    }
    if source_round > last.source_round + 1 {
        bail!("commit plan is missing a boundary before task cycle {source_round}");
    }
    let next_number = global_latest(dir, key)? + 1;
    let next_epoch = epochs(dir, key)?.last().copied().unwrap_or(epoch) + 1;
    create_ref(
        dir,
        &format!("{}epochs/{next_epoch:06}/base", plan_prefix(key)),
        &current_head,
    )?;
    let name = format!(
        "{}start",
        round_prefix(key, next_epoch, next_number, source_round)
    );
    create_ref(dir, &name, &current_head_tree)?;
    Ok(next_number)
}

/// Begin or resume a source round. A second coder in the same unfinished round gets the same
/// boundary; a reset after a committed plan starts a new epoch and a new commit number.
pub(crate) fn begin_round(dir: &Path, key: &str, source_round: i64) -> Result<i64> {
    if source_round < 1 {
        bail!("rounds start at 1");
    }
    let current_head = head_commit(dir)?;
    let current_head_tree = commit_tree(dir, &current_head)?;
    let known_epochs = epochs(dir, key)?;

    if known_epochs.is_empty() {
        let legacy = legacy_snapshots(dir, key)?;
        if legacy.is_empty() {
            if source_round != 1 {
                bail!(
                    "commit plan is missing the initial work boundary before task cycle {source_round}"
                );
            }
            let epoch = 1;
            let base = current_head;
            let base_tree = commit_tree(dir, &base)?;
            create_ref(
                dir,
                &format!("{}epochs/{epoch:06}/base", plan_prefix(key)),
                &base,
            )?;
            let name = format!("{}start", round_prefix(key, epoch, 1, source_round));
            create_ref(dir, &name, &base_tree)?;
            return Ok(1);
        }

        for (expected, (number, _)) in legacy.iter().enumerate() {
            if *number != expected as i64 + 1 {
                bail!(
                    "legacy snapshot history is missing boundary {}; refusing to combine rounds",
                    expected + 1
                );
            }
        }
        let last_source = legacy.last().map_or(0, |(number, _)| *number);
        if source_round > last_source + 1 {
            bail!("legacy snapshots are missing the boundary before task cycle {source_round}");
        }
        let epoch = 1;
        let base = current_head.clone();
        let mut previous_tree = commit_tree(dir, &base)?;
        create_ref(
            dir,
            &format!("{}epochs/{epoch:06}/base", plan_prefix(key)),
            &base,
        )?;
        for (number, old_ref) in &legacy {
            let old_tree = target(dir, old_ref)?
                .ok_or_else(|| anyhow::anyhow!("legacy snapshot {old_ref} disappeared"))?;
            let start = format!("{}start", round_prefix(key, epoch, *number, *number));
            let end = format!("{}end", round_prefix(key, epoch, *number, *number));
            create_ref(dir, &start, &previous_tree)?;
            create_ref(dir, &end, &old_tree)?;
            previous_tree = old_tree;
        }
        if source_round == last_source + 1 {
            if current_head_tree == previous_tree {
                let number = last_source + 1;
                let next_epoch = 2;
                create_ref(
                    dir,
                    &format!("{}epochs/{next_epoch:06}/base", plan_prefix(key)),
                    &current_head,
                )?;
                let start = format!(
                    "{}start",
                    round_prefix(key, next_epoch, number, source_round)
                );
                create_ref(dir, &start, &current_head_tree)?;
                return Ok(number);
            }
            let number = last_source + 1;
            let start = format!("{}start", round_prefix(key, epoch, number, source_round));
            create_ref(dir, &start, &previous_tree)?;
            return Ok(number);
        }
        if current_head_tree == previous_tree {
            let number = last_source + 1;
            let next_epoch = 2;
            create_ref(
                dir,
                &format!("{}epochs/{next_epoch:06}/base", plan_prefix(key)),
                &current_head,
            )?;
            let start = format!(
                "{}start",
                round_prefix(key, next_epoch, number, source_round)
            );
            create_ref(dir, &start, &current_head_tree)?;
            return Ok(number);
        }
        bail!(
            "legacy snapshot round reset is ambiguous because the branch does not match its last saved boundary"
        );
    }

    let epoch = *known_epochs.last().expect("checked nonempty");
    let rounds = epoch_rounds(dir, key, epoch)?;
    if rounds.is_empty() {
        let first_number = global_latest(dir, key)? + 1;
        return begin_in_epoch(dir, key, epoch, source_round, first_number);
    }
    begin_in_epoch(
        dir,
        key,
        epoch,
        source_round,
        rounds.keys().next_back().copied().unwrap_or(0) + 1,
    )
}

/// Save an immutable end boundary for a previously begun round.
pub(crate) fn save(dir: &Path, key: &str, source_round: i64) -> Result<String> {
    save_round(dir, key, source_round, false)
}

fn save_round(dir: &Path, key: &str, source_round: i64, allow_empty: bool) -> Result<String> {
    let current = epochs(dir, key)?.last().copied();
    let current_round = current
        .map(|epoch| epoch_rounds(dir, key, epoch))
        .transpose()?
        .and_then(|rounds| rounds.into_values().next_back());
    let current_at_base = match current {
        Some(epoch) => head_commit(dir)? == epoch_base(dir, key, epoch)?,
        None => false,
    };
    let needs_begin = match current_round.as_ref() {
        Some(round) if round.source_round == source_round && round.end.is_none() => false,
        Some(round) if round.source_round == source_round && current_at_base => false,
        _ => true,
    };
    if needs_begin {
        begin_round(dir, key, source_round)?;
    }
    let epoch = epochs(dir, key)?.last().copied().ok_or_else(|| {
        anyhow::anyhow!("{key} has no commit plan start boundary; start the coding round before saving verification")
    })?;
    let rounds = epoch_rounds(dir, key, epoch)?;
    let Some(round) = rounds
        .values()
        .find(|round| round.source_round == source_round)
    else {
        bail!(
            "{key} has no start boundary for task cycle {source_round}; refusing to combine rounds"
        );
    };
    if round.start.is_none() {
        bail!("{key} task cycle {source_round} is missing its start boundary");
    }
    let base = epoch_base(dir, key, epoch)?;
    if head_commit(dir)? != base {
        bail!(
            "task branch HEAD changed after the commit plan began; refusing to save a stale boundary"
        );
    }
    let name = format!(
        "{}end",
        round_prefix(key, epoch, round.number, source_round)
    );
    let snapshot = tree(dir)?;
    if !allow_empty && round.start.as_deref() == Some(snapshot.as_str()) {
        bail!(
            "task cycle {source_round} has no changes from its start boundary; no separate commit can be planned"
        );
    }
    if let Some(existing) = target(dir, &name)? {
        if existing == snapshot {
            return Ok(name);
        }
        bail!(
            "snapshot boundary {name} already exists with different contents; refusing to overwrite it"
        );
    }
    create_ref(dir, &name, &snapshot)?;
    Ok(name)
}

/// The newest verified snapshot across current and legacy plans: (global round, ref).
pub(crate) fn latest(dir: &Path, key: &str) -> Result<Option<(i64, String)>> {
    let mut latest = legacy_snapshots(dir, key)?;
    for epoch in epochs(dir, key)? {
        for round in epoch_rounds(dir, key, epoch)?.values() {
            if round.end.is_some() {
                latest.push((
                    round.number,
                    format!(
                        "{}end",
                        round_prefix(key, epoch, round.number, round.source_round)
                    ),
                ));
            }
        }
    }
    Ok(latest.into_iter().max_by_key(|(number, _)| *number))
}

/// The diff of the worktree now against the newest snapshot, new files included.
pub(crate) fn diff(dir: &Path, key: &str, stat: bool) -> Result<String> {
    let Some((_, base)) = latest(dir, key)? else {
        bail!(
            "{key} has no snapshot yet: run `jg-team-dev snapshot --task {key}` after a verification"
        );
    };
    let now = tree(dir)?;
    let mut args = vec!["diff"];
    if stat {
        args.push("--stat");
    }
    args.extend([base.as_str(), now.as_str()]);
    git(dir, None, &args)
}

fn commit_diff(dir: &Path, base: &str, stat: bool) -> Result<String> {
    let format = git(dir, None, &["rev-parse", "--show-object-format"])?;
    let length = match format.as_str() {
        "sha1" => 40,
        "sha256" => 64,
        _ => bail!("unsupported Git object format {format}"),
    };
    if base.len() != length || !base.bytes().all(|c| c.is_ascii_hexdigit()) {
        bail!("review boundary must be a full {length}-character commit ID");
    }
    let kind = git(dir, None, &["cat-file", "-t", base])
        .context("review boundary does not exist in this repository")?;
    if kind != "commit" {
        bail!("review boundary is not a commit");
    }
    git(dir, None, &["merge-base", "--is-ancestor", base, "HEAD"])
        .context("review boundary is not reachable from the current task branch")?;
    let now = tree(dir)?;
    let mut args = vec!["diff"];
    if stat {
        args.push("--stat");
    }
    args.extend([base, now.as_str()]);
    git(dir, None, &args)
}

fn review_repository(workspace: &Path, task_dir: &Path, dir: &Path) -> Result<PathBuf> {
    let expected = repositories(workspace, task_dir)?;
    let dir = dir
        .canonicalize()
        .context("review worktree does not exist")?;
    if !expected.contains(&dir) {
        bail!(
            "review worktree does not match the task and repository; select one task repository explicitly"
        );
    }
    if let Some(source) = crate::worktree::repo_root(workspace) {
        let common = |path: &Path| -> Result<PathBuf> {
            Ok(PathBuf::from(git(
                path,
                None,
                &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            )?)
            .canonicalize()?)
        };
        if common(&source)? != common(&dir)? {
            bail!("review worktree belongs to a different repository");
        }
    }
    Ok(dir)
}

fn repository_boundary<'a>(boundary: &'a jgt_core::ReviewBoundary, repos: &[PathBuf], repo: &Path, single: bool) -> Result<&'a str> {
    if boundary.repositories.is_empty() {
        if repos.len() != 1 { bail!("legacy review boundary cannot identify a multi-repository commit"); }
        return Ok(&boundary.commit_id);
    }
    let name = |path: &Path| -> Result<String> {
        if single { Ok(".".into()) } else { Ok(path.file_name().context("repository name")?.to_string_lossy().into_owned()) }
    };
    if !boundary.commit_id.is_empty() || boundary.repositories.len() != repos.len() {
        bail!("review boundary repository mapping is incomplete or ambiguous");
    }
    for path in repos {
        if !boundary.repositories.contains_key(&name(path)?) { bail!("review boundary repository mapping is incomplete"); }
    }
    Ok(boundary.repositories.get(&name(repo)?).context("review boundary has no commit for this repository")?)
}

/// The task cycle used to correlate an immutable boundary with the Board.
pub(crate) fn checked_round(task: &Task) -> i64 {
    task.snapshot_round()
}

/// The worktree of a task in `workspace`: the one on the card, else `.team/worktrees/<key>`.
fn task_worktree(workspace: &Path, task: Option<&Task>, key: &str) -> PathBuf {
    let name = task
        .and_then(|t| t.worktree.clone())
        .unwrap_or_else(|| key.trim().to_lowercase());
    workspace.join(".team").join("worktrees").join(name)
}

/// Resolve every expected repository before changing any boundary.
pub(crate) fn repositories(workspace: &Path, dir: &Path) -> Result<Vec<PathBuf>> {
    let dir = dir
        .canonicalize()
        .with_context(|| format!("{} does not exist", dir.display()))?;
    if crate::worktree::repo_root(&dir)
        .and_then(|root| root.canonicalize().ok())
        .as_ref()
        == Some(&dir)
    {
        return Ok(vec![dir]);
    }
    let sources = crate::worktree::child_repos(workspace);
    if sources.is_empty() {
        bail!(
            "{} is not a repository worktree or a multi-repository task worktree",
            dir.display()
        );
    }
    let mut repos = Vec::new();
    for source in sources {
        let path = dir.join(source.file_name().context("repository folder name")?);
        let actual = path
            .canonicalize()
            .with_context(|| format!("missing repository worktree {}", path.display()))?;
        if !path.join(".git").exists()
            || crate::worktree::repo_root(&actual)
                .and_then(|root| root.canonicalize().ok())
                .as_ref()
                != Some(&actual)
        {
            bail!("invalid repository worktree {}", path.display());
        }
        let common = |repo: &Path| -> Result<PathBuf> {
            Ok(PathBuf::from(git(
                repo,
                None,
                &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            )?)
            .canonicalize()?)
        };
        if common(&source)? != common(&actual)? {
            bail!(
                "repository worktree {} belongs to a different repository",
                path.display()
            );
        }
        repos.push(actual);
    }
    Ok(repos)
}

pub async fn run(args: SnapshotArgs) -> Result<()> {
    let board = Board::new(args.workspace.clone()).await?;
    let task: Option<Task> = board.client.get(&board.path(&args.task, "")).await.ok();
    let key = task
        .as_ref()
        .map(|t| t.key.clone())
        .unwrap_or_else(|| args.task.trim().to_uppercase());
    if jgt_core::parse_task_key(&key).is_none() {
        bail!("`{}` is not a task key (JGT-12)", args.task);
    }
    let dir = args
        .worktree
        .clone()
        .unwrap_or_else(|| task_worktree(Path::new(&board.workspace), task.as_ref(), &key));
    if !dir.is_dir() {
        bail!("{} does not exist; pass --worktree", dir.display());
    }
    if let Some(base) = &args.base_commit {
        let task = task.as_ref().context("a Board task is required for a review boundary")?;
        let round = task.review_history.last().context("the task has no completed review")?.round;
        let path = format!("{}&round={round}", board.path(&task.id, "/review-boundary"));
        let response: ReviewBoundaryResponse = board.client.get(&path).await.context("reading the review boundary")?;
        let boundary = response.boundary.context("the latest review has no recorded commit boundary")?;
        if response.task_id != task.id || boundary.task_id != task.id || boundary.cycle != response.cycle
            || boundary.round != round
        {
            bail!("review boundary does not match the latest task review and commit");
        }
        let task_dir = task_worktree(Path::new(&board.workspace), Some(task), &key);
        let repo = review_repository(Path::new(&board.workspace), &task_dir, &dir)?;
        let workspace = Path::new(&board.workspace);
        let repos = repositories(workspace, &task_dir)?;
        let single = crate::worktree::repo_root(workspace).is_some();
        let expected = repository_boundary(&boundary, &repos, &repo, single)?;
        if expected != base { bail!("review boundary commit does not match this repository"); }
        let source = if crate::worktree::repo_root(workspace).is_some() { workspace.to_path_buf() } else { workspace.join(repo.file_name().context("repository name")?) };
        let name = task_dir.file_name().context("task worktree name")?.to_string_lossy();
        let legacy = format!("jgt/{name}");
        let branch = jgt_core::task_branch::resolve(workspace, &source, &repo, &name, &task.id, Some(&legacy)).map_err(anyhow::Error::msg)?;
        if branch != boundary.branch {
            bail!("review boundary does not match the task worktree branch");
        }
        let text = commit_diff(&repo, base, args.stat)?;
        println!(
            "{}",
            if text.is_empty() {
                "No changes since the review boundary."
            } else {
                &text
            }
        );
        return Ok(());
    }
    let repos = repositories(Path::new(&board.workspace), &dir)?;
    let multi = repos.len() > 1 || repos.first() != Some(&dir.canonicalize()?);
    for repo in &repos {
        if multi {
            println!(
                "Repository: {}",
                repo.file_name()
                    .context("repository folder name")?
                    .to_string_lossy()
            );
        }
        run_repo(repo, &key, task.as_ref(), &args, multi)
            .with_context(|| format!("snapshot for {}", repo.display()))?;
    }
    Ok(())
}

fn run_repo(
    dir: &Path,
    key: &str,
    task: Option<&Task>,
    args: &SnapshotArgs,
    multi: bool,
) -> Result<()> {
    if args.diff {
        let text = diff(&dir, &key, args.stat)?;
        println!(
            "{}",
            if text.is_empty() {
                "No changes since the last snapshot."
            } else {
                &text
            }
        );
        return Ok(());
    }
    if args.begin {
        let round = args.round.or_else(|| task.map(checked_round)).unwrap_or(1);
        let number = begin_round(&dir, &key, round)?;
        println!(
            "Started commit round {number} for task cycle {round}. Multiple coders in this unfinished cycle reuse the same boundary."
        );
        return Ok(());
    }
    if args.plan {
        let plan = commit_plan(dir, key)?;
        println!("Commit plan for {key} (epoch {}):", plan.epoch);
        println!("base_commit={}", plan.base_commit);
        for round in plan.rounds {
            println!(
                "round={} task_cycle={} from_tree={} tree={}",
                round.number, round.source_round, round.start_tree, round.tree
            );
        }
        return Ok(());
    }
    if args.verify_commits {
        let (plan, verified) = jgt_core::commit_plan::verify_committed_plan(&dir, &key)?;
        println!("Verified committed plan for {key} (epoch {}):", plan.epoch);
        println!("base_commit={}", plan.base_commit);
        for round in verified {
            println!("round={} task_cycle={} commit={} tree={}", round.number, round.source_round, round.commit, round.tree);
        }
        return Ok(());
    }
    let round = match (args.round, task, latest(&dir, &key)?) {
        (Some(r), _, _) => r,
        (None, Some(t), _) => checked_round(t),
        (None, None, last) => last.map_or(1, |(n, _)| n + 1),
    };
    let name = if multi {
        save_round(dir, key, round, true)?
    } else {
        save(dir, key, round)?
    };
    println!(
        "Saved {name}. Record the reviewed commit boundary before the next fix-only review."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.email=t@t", "-c", "user.name=t"])
            .args(args)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }

    fn repo(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("jgt-snapshot-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        sh(&dir, &["init", "-q", "-b", "task"]);
        dir
    }

    fn commit(dir: &Path, message: &str) {
        sh(dir, &["add", "-A"]);
        sh(dir, &["commit", "-qm", message]);
    }

    #[test]
    fn review_commit_diff_includes_untracked_and_rejects_bad_boundaries() {
        let dir = repo("review-diff");
        std::fs::write(dir.join("tracked"), "base\n").unwrap();
        commit(&dir, "base");
        let base = git(&dir, None, &["rev-parse", "HEAD"]).unwrap();
        assert!(commit_diff(&dir, &base, false).unwrap().is_empty());
        sh(&dir, &["checkout", "-qb", "other"]);
        std::fs::write(dir.join("tracked"), "other\n").unwrap();
        commit(&dir, "other");
        let other = git(&dir, None, &["rev-parse", "HEAD"]).unwrap();
        sh(&dir, &["checkout", "-q", "task"]);
        std::fs::write(dir.join("tracked"), "fix\n").unwrap();
        std::fs::write(dir.join("new"), "new fix\n").unwrap();
        let status = git(&dir, None, &["status", "--short"]).unwrap();
        let diff = commit_diff(&dir, &base, false).unwrap();
        assert!(diff.contains("+fix") && diff.contains("+new fix"));
        let stat = commit_diff(&dir, &base, true).unwrap();
        assert!(stat.contains("tracked") && stat.contains("new"));
        assert_eq!(status, git(&dir, None, &["status", "--short"]).unwrap());
        assert!(commit_diff(&dir, &base[..12], false).is_err());
        assert!(commit_diff(&dir, &"0".repeat(base.len()), false).is_err());
        assert!(commit_diff(&dir, &other, false).is_err());
        let tree_id = git(&dir, None, &["rev-parse", "HEAD^{tree}"]).unwrap();
        assert!(commit_diff(&dir, &tree_id, false).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn reviewed_commit_boundary_starts_fix_only_epoch() {
        let dir = repo("review-workflow");
        std::fs::write(dir.join("file"), "base\n").unwrap();
        commit(&dir, "base");
        begin_round(&dir, "JGT-7", 1).unwrap();
        std::fs::write(dir.join("file"), "base\ninitial task\n").unwrap();
        save(&dir, "JGT-7", 1).unwrap();
        // The first review has completed, but no commit boundary has been recorded yet.
        let mut boundary: Option<jgt_core::ReviewBoundary> = None;
        assert!(boundary.as_ref().is_none());
        commit(&dir, "initial task");
        let commit_id = git(&dir, None, &["rev-parse", "HEAD"]).unwrap();
        boundary = Some(jgt_core::ReviewBoundary {
            task_id: "task-id".into(), cycle: 1, round: 1,
            branch: "task".into(), commit_id, repositories: Default::default(),
        });
        let recorded = serde_json::to_string(&boundary).unwrap();
        let restored: Option<jgt_core::ReviewBoundary> = serde_json::from_str(&recorded).unwrap();
        let recorded = restored.as_ref().unwrap();
        assert_eq!(begin_round(&dir, "JGT-7", 2).unwrap(), 2);
        std::fs::write(dir.join("file"), "base\ninitial task\nreview fix\n").unwrap();
        let diff = commit_diff(&dir, &recorded.commit_id, false).unwrap();
        assert!(diff.contains("+review fix"));
        assert!(!diff.contains("+initial task"));
        assert!(commit_diff(&dir, &"0".repeat(recorded.commit_id.len()), false).is_err());
        save(&dir, "JGT-7", 2).unwrap();
        let plan = commit_plan(&dir, "JGT-7").unwrap();
        assert_eq!(plan.base_commit, recorded.commit_id);
        assert_eq!(plan.rounds.len(), 1);
        assert_eq!(plan.rounds[0].number, 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn consecutive_ci_fixes_use_new_epochs_without_review_rounds() {
        let dir = repo("ci-fix-epochs");
        std::fs::write(dir.join("file"), "base\n").unwrap();
        commit(&dir, "base");
        let mut task = Task::new("/w", 7, "x", TaskStatus::Working);
        begin_round(&dir, &task.key, task.snapshot_round()).unwrap();
        std::fs::write(dir.join("file"), "feature\n").unwrap();
        save(&dir, &task.key, task.snapshot_round()).unwrap();
        commit(&dir, "feature");
        for fix in 1..=2 {
            task.pipeline_fix_rounds = fix;
            task.pipeline_fix_active = true;
            assert_eq!(task.round().0, 1, "CI fixes do not consume reviewer rounds");
            assert_eq!(begin_round(&dir, &task.key, task.snapshot_round()).unwrap(), fix + 1);
            std::fs::write(dir.join("file"), format!("feature\nCI fix {fix}\n")).unwrap();
            save(&dir, &task.key, task.snapshot_round()).unwrap();
            let plan = commit_plan(&dir, &task.key).unwrap();
            assert_eq!(plan.rounds.len(), 1);
            assert_eq!(plan.rounds[0].source_round, fix + 1);
            commit(&dir, &format!("CI fix {fix}"));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn repository_boundaries_select_matching_commits() {
        let repos = vec![PathBuf::from("/task/api"), PathBuf::from("/task/web")];
        let mut boundary = jgt_core::ReviewBoundary { task_id: "task".into(), cycle: 1, round: 1, branch: "branch".into(), commit_id: String::new(), repositories: [("api".into(), "a".repeat(40)), ("web".into(), "b".repeat(40))].into_iter().collect() };
        assert_eq!(repository_boundary(&boundary, &repos, &repos[0], false).unwrap(), "a".repeat(40));
        assert_eq!(repository_boundary(&boundary, &repos, &repos[1], false).unwrap(), "b".repeat(40));
        boundary.repositories.insert("web".into(), "a".repeat(40));
        assert_eq!(repository_boundary(&boundary, &repos, &repos[1], false).unwrap(), "a".repeat(40));
        boundary.repositories.remove("web");
        assert!(repository_boundary(&boundary, &repos, &repos[0], false).is_err());
        boundary.repositories.clear();
        boundary.commit_id = "a".repeat(40);
        assert!(repository_boundary(&boundary, &repos, &repos[0], false).is_err());
        assert_eq!(repository_boundary(&boundary, &repos[..1], &repos[0], false).unwrap(), boundary.commit_id);
    }

    #[test]
    fn review_repository_requires_matching_task_and_repository() {
        let workspace = repo("review-workspace");
        std::fs::write(workspace.join("file"), "base").unwrap();
        commit(&workspace, "base");
        let task = crate::worktree::ensure(&workspace, "jgt-7").unwrap();
        let other = crate::worktree::ensure(&workspace, "jgt-8").unwrap();
        assert!(review_repository(&workspace, &task, &task).is_ok());
        assert!(review_repository(&workspace, &task, &other).is_err());
        sh(&task, &["checkout", "-qb", "wrong"]);
        assert!(jgt_core::task_branch::resolve(&workspace, &workspace, &task, "jgt-7", "t7", Some("jgt/jgt-7")).is_err());
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn multi_repo_rounds_are_separate_and_missing_worktrees_fail_closed() {
        let workspace =
            std::env::temp_dir().join(format!("jgt-snapshot-multi-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&workspace);
        std::fs::create_dir_all(&workspace).unwrap();
        for name in ["api", "web"] {
            let source = workspace.join(name);
            std::fs::create_dir_all(&source).unwrap();
            sh(&source, &["init", "-q", "-b", "main"]);
            std::fs::write(source.join("file"), name).unwrap();
            commit(&source, "base");
        }
        let container = crate::worktree::ensure(&workspace, "jgt-7").unwrap();
        let repos = repositories(&workspace, &container).unwrap();
        assert_eq!(repos.len(), 2);
        assert!(review_repository(&workspace, &container, &container).is_err());
        assert!(review_repository(&workspace, &container, &repos[0]).is_ok());
        assert!(review_repository(&workspace, &container, &workspace.join("api")).is_err());
        for repo in &repos {
            begin_round(repo, "JGT-7", 1).unwrap();
        }
        std::fs::write(repos[0].join("file"), "changed").unwrap();
        for repo in &repos {
            save_round(repo, "JGT-7", 1, true).unwrap();
        }
        assert_eq!(commit_plan(&repos[0], "JGT-7").unwrap().rounds.len(), 1);
        assert!(commit_plan(&repos[1], "JGT-7").unwrap().rounds.is_empty());
        std::fs::write(repos[1].join("file"), "later").unwrap();
        assert!(diff(&repos[1], "JGT-7", false).unwrap().contains("later"));
        assert!(diff(&repos[0], "JGT-7", false).unwrap().is_empty());
        assert_eq!(
            repositories(&workspace, &repos[0]).unwrap(),
            vec![repos[0].clone()]
        );
        std::fs::remove_dir_all(&repos[1]).unwrap();
        assert!(repositories(&workspace, &container).is_err());
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn multiple_coders_share_one_round_and_plan_keeps_rounds_ordered() {
        let dir = repo("ordered");
        std::fs::write(dir.join("a.rs"), "one\n").unwrap();
        commit(&dir, "base");
        let head = git(&dir, None, &["rev-parse", "HEAD"]).unwrap();
        assert_eq!(begin_round(&dir, "JGT-7", 1).unwrap(), 1);
        assert_eq!(
            begin_round(&dir, "JGT-7", 1).unwrap(),
            1,
            "another coder reuses this round"
        );
        std::fs::write(dir.join("a.rs"), "one\ntwo\n").unwrap();
        std::fs::write(dir.join("new.rs"), "fn x() {}\n").unwrap();
        let round_one_status = git(&dir, None, &["status", "--short"]).unwrap();
        save(&dir, "JGT-7", 1).unwrap();
        assert_eq!(git(&dir, None, &["rev-parse", "HEAD"]).unwrap(), head);
        assert_eq!(
            git(&dir, None, &["status", "--short"]).unwrap(),
            round_one_status
        );

        assert_eq!(begin_round(&dir, "JGT-7", 2).unwrap(), 2);
        std::fs::write(dir.join("new.rs"), "fn x() -> u8 { 1 }\n").unwrap();
        std::fs::write(dir.join("fix.rs"), "// fix\n").unwrap();
        let stat = diff(&dir, "jgt-7", true).unwrap();
        assert!(
            stat.contains("new.rs") && stat.contains("fix.rs") && !stat.contains("a.rs"),
            "{stat}"
        );
        save(&dir, "JGT-7", 2).unwrap();

        let plan = commit_plan(&dir, "JGT-7").unwrap();
        assert_eq!(plan.base_commit, head);
        assert_eq!(
            plan.rounds
                .iter()
                .map(|round| round.number)
                .collect::<Vec<_>>(),
            [1, 2]
        );
        assert_eq!(plan.rounds[0].start_tree, commit_tree(&dir, &head).unwrap());
        assert_eq!(plan.rounds[1].start_tree, plan.rounds[0].tree);
        assert_ne!(plan.rounds[0].tree, plan.rounds[1].tree);
        assert_eq!(latest(&dir, "JGT-7").unwrap().map(|(n, _)| n), Some(2));
        assert_eq!(diff(&dir, "JGT-7", true).unwrap(), "");
        assert!(diff(&dir, "JGT-8", false).is_err(), "no snapshot yet");

        let index = std::env::temp_dir().join(format!("jgt-plan-index-{}", std::process::id()));
        let mut commits = Vec::new();
        for round in &plan.rounds {
            git(&dir, Some(&index), &["read-tree", &round.tree]).unwrap();
            let message = format!("fix: round {} - planned test change", round.number);
            git(
                &dir,
                Some(&index),
                &[
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "user.name=t",
                    "commit",
                    "-qm",
                    &message,
                ],
            )
            .unwrap();
            let head = git(&dir, None, &["rev-parse", "HEAD"]).unwrap();
            assert_eq!(commit_tree(&dir, &head).unwrap(), round.tree);
            commits.push(head);
        }
        assert_eq!(
            git(&dir, None, &["rev-parse", "HEAD^"]).unwrap(),
            commits[0]
        );
        assert_eq!(
            git(&dir, None, &["log", "-2", "--format=%s"]).unwrap(),
            "fix: round 2 - planned test change\nfix: round 1 - planned test change"
        );
        assert_eq!(
            git(&dir, None, &["branch", "--show-current"]).unwrap(),
            "task"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("a.rs")).unwrap(),
            "one\ntwo\n"
        );
        git(&dir, None, &["read-tree", "HEAD"]).unwrap();
        assert_eq!(git(&dir, None, &["status", "--short"]).unwrap(), "");
        let _ = std::fs::remove_file(index);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_round_reset_after_commit_starts_a_new_epoch_and_never_reuses_old_refs() {
        let dir = repo("reset");
        std::fs::write(dir.join("a.rs"), "one\n").unwrap();
        commit(&dir, "base");
        begin_round(&dir, "JGT-7", 1).unwrap();
        std::fs::write(dir.join("a.rs"), "one\ntwo\n").unwrap();
        let first = save(&dir, "JGT-7", 1).unwrap();
        let first_tree = target(&dir, &first).unwrap().unwrap();
        assert!(
            begin_round(&dir, "JGT-7", 1).is_err(),
            "an uncommitted reset is ambiguous"
        );

        commit(&dir, "fix: round 1 - initial work");
        assert_eq!(begin_round(&dir, "JGT-7", 1).unwrap(), 2);
        std::fs::write(dir.join("a.rs"), "one\ntwo\nthree\n").unwrap();
        save(&dir, "JGT-7", 1).unwrap();
        let plan = commit_plan(&dir, "JGT-7").unwrap();
        assert_eq!(plan.epoch, 2);
        assert_eq!(
            plan.rounds
                .iter()
                .map(|round| round.number)
                .collect::<Vec<_>>(),
            [2]
        );
        assert_eq!(
            target(&dir, &first).unwrap().as_deref(),
            Some(first_tree.as_str())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn existing_branch_commits_are_the_plan_parent() {
        let dir = repo("history");
        std::fs::write(dir.join("a.rs"), "one\n").unwrap();
        commit(&dir, "existing base");
        std::fs::write(dir.join("a.rs"), "one\ntwo\n").unwrap();
        commit(&dir, "existing task history");
        let existing_head = git(&dir, None, &["rev-parse", "HEAD"]).unwrap();

        begin_round(&dir, "JGT-7", 1).unwrap();
        std::fs::write(dir.join("a.rs"), "one\ntwo\nthree\n").unwrap();
        save(&dir, "JGT-7", 1).unwrap();
        let plan = commit_plan(&dir, "JGT-7").unwrap();
        assert_eq!(plan.base_commit, existing_head);
        assert_eq!(plan.rounds.len(), 1);
        assert_eq!(
            git(&dir, None, &["rev-parse", "HEAD"]).unwrap(),
            existing_head
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_or_incomplete_boundaries_are_blockers() {
        let dir = repo("missing");
        std::fs::write(dir.join("a.rs"), "one\n").unwrap();
        commit(&dir, "base");
        assert!(
            begin_round(&dir, "JGT-7", 2).is_err(),
            "round 2 needs round 1"
        );
        assert!(
            save(&dir, "JGT-7", 2).is_err(),
            "round 2 cannot bypass the missing round 1 boundary"
        );
        begin_round(&dir, "JGT-7", 1).unwrap();
        assert!(
            commit_plan(&dir, "JGT-7").is_err(),
            "an unverified round is not committable"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_verified_boundary_is_adopted_without_replacing_it() {
        let dir = repo("legacy");
        std::fs::write(dir.join("a.rs"), "one\n").unwrap();
        commit(&dir, "base");
        let base = git(&dir, None, &["rev-parse", "HEAD"]).unwrap();
        std::fs::write(dir.join("a.rs"), "one\ntwo\n").unwrap();
        let old_tree = tree(&dir).unwrap();
        let old_ref = format!("{}1", prefix("JGT-7"));
        create_ref(&dir, &old_ref, &old_tree).unwrap();

        assert_eq!(begin_round(&dir, "JGT-7", 2).unwrap(), 2);
        std::fs::write(dir.join("a.rs"), "one\ntwo\nthree\n").unwrap();
        save(&dir, "JGT-7", 2).unwrap();
        let plan = commit_plan(&dir, "JGT-7").unwrap();
        assert_eq!(plan.base_commit, base);
        assert_eq!(
            plan.rounds
                .iter()
                .map(|round| round.number)
                .collect::<Vec<_>>(),
            [1, 2]
        );
        assert_eq!(plan.rounds[0].tree, old_tree);
        assert_eq!(
            target(&dir, &old_ref).unwrap().as_deref(),
            Some(old_tree.as_str())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_coder_copies_match_and_forbid_silent_squash() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let primary = std::fs::read_to_string(root.join("skills/git-coder/SKILL.md")).unwrap();
        let copy =
            std::fs::read_to_string(root.join("skills/git-coder/git-coder/SKILL.md")).unwrap();
        assert_eq!(primary, copy);
        let normalized = primary.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(normalized.contains("snapshot --task JGT-n --worktree \"<worktree>\" --plan"));
        assert!(
            normalized.contains(
                "Use `--squash` only when the user's merge setting explicitly permits it"
            )
        );
        assert!(primary.contains("GIT_INDEX_FILE"));
        assert!(normalized.contains("check-ignore -q --no-index -- .team/.jgt-ignore-probe"));
        assert!(normalized.contains("Do not use `git write-tree` on the ordinary index"));
    }

    #[test]
    fn git_coder_requires_scoped_subjects_and_explicit_pr_content() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for path in ["skills/git-coder/SKILL.md", "skills/git-coder/git-coder/SKILL.md"] {
            let guide = std::fs::read_to_string(root.join(path)).unwrap();
            let normalized = guide.split_whitespace().collect::<Vec<_>>().join(" ");
            for requirement in [
                "review-boundary, review-fix and CI-fix commit, use the subject `type(scope): description`",
                "Choose a meaningful type and scope from the actual change",
                "one distinct commit on the same task branch",
                "fix(pipeline): round 2 - handle failed checks",
                "<type>(<scope>): round <number> - <description>",
                "Write a title in the format `type(scope): description`",
                "represent the complete task",
                "the problem and resulting behavior, meaningful changes, validation and material limitations",
                "--title \"<title>\" --body-file \"<body-file>\"",
                "do not use `--fill`",
            ] {
                assert!(normalized.contains(requirement), "{path}: missing {requirement}");
            }
            assert!(!guide.contains("--head \"<branch>\" --fill"));
        }
    }

    #[test]
    fn git_coder_independent_pipeline_gate_covers_outcomes() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let guide = std::fs::read_to_string(root.join("skills/git-coder/SKILL.md")).unwrap();
        let normalized = guide.split_whitespace().collect::<Vec<_>>().join(" ");
        for requirement in [
            "jg-team-dev task pipeline JGT-n --wait",
            "after opening or updating the PR",
            "again immediately before merge",
            "accept only `passed` or `no_checks` for merge",
            "return the `checks`, `head` and the generated `report_path`",
            "For `pending` or `timeout`, stop and report waiting",
            "For `blocked`, stop immediately",
            "Do not retry this result",
            "For `unavailable`, report the transient observation failure",
            "After every push or provider rerun, obtain a new observation",
            "never bypass them",
            "raw log excerpt",
        ] {
            assert!(normalized.contains(requirement), "missing guide requirement: {requirement}");
        }
    }

    #[test]
    fn independent_handoff_and_default_approval_have_distinct_paths() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let worker = std::fs::read_to_string(root.join("skills/git-coder/SKILL.md")).unwrap();
        let coordinator = std::fs::read_to_string(root.join("skills/coordinator/git.md")).unwrap();
        let worker = worker.split_whitespace().collect::<Vec<_>>().join(" ");
        let coordinator = coordinator.split_whitespace().collect::<Vec<_>>().join(" ");
        for requirement in [
            "For a fresh uncommitted plan, run `--plan` instead",
            "do not run `--plan` again after the commits",
            "do not query the pipeline yet",
            "put `PR_LINK_REQUIRED` in the summary",
            "report completed merge and deferred cleanup",
            "Dirty, ambiguous or non-task worktrees and branches are unsafe cleanup blockers",
        ] {
            assert!(worker.contains(requirement), "missing worker requirement: {requirement}");
        }
        for requirement in [
            "record it with `task_update` `pr_url`, and read the card back before starting a Git-coder",
            "Treat this structured handoff before generic blocked handling",
            "Move to Done only through the hub trusted merge check",
            "For default teams, ask with `chat_ask` before a step whose switch is OFF",
        ] {
            assert!(coordinator.contains(requirement), "missing coordinator requirement: {requirement}");
        }
    }

    #[test]
    fn the_checked_round_tracks_the_task_cycle() {
        let mut t = Task::new("/w", 1, "x", TaskStatus::Review);
        assert_eq!(checked_round(&t), 1);
        t.status = TaskStatus::Working;
        t.review_rounds = 1;
        assert_eq!(checked_round(&t), 2);
    }
}
