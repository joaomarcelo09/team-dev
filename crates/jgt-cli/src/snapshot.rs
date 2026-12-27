//! `jg-team-dev snapshot`: immutable verification boundaries used to build one ordered commit
//! plan per task-work epoch. Legacy `checked-<round>` refs are adopted without overwriting them.
//!
//! The tree is written through a temporary index (`GIT_INDEX_FILE`): snapshotting leaves the
//! branch, real index and worktree untouched. Only the git-coder later commits the plan.

use crate::tasks::Board;
use crate::worktree::origin_default_branch;
use anyhow::{Context, Result, bail, ensure};
use jgt_core::{Session, Task, TaskStatus};
use jgt_core::api::{ActorRequest, ReviewBoundaryResponse, SessionsResponse, TaskEventsResponse};
use jgt_core::commit_plan::{
    commit_plan, commit_tree, epoch_base, epoch_prefix, epoch_rounds, epochs, head_commit,
    plan_prefix, refs, target, tree,
};
use std::{
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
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
    /// Fast-forward a first round to a full commit ID on the fetched default branch.
    #[arg(long, conflicts_with_all = ["round", "diff", "begin", "plan", "verify_commits", "base_commit"])]
    pub refresh_base: Option<String>,
    /// As the local user, bind a reviewed staged merge to the full fetched default commit ID.
    #[arg(long, conflicts_with_all = ["round", "diff", "begin", "plan", "verify_commits", "refresh_base", "fetch_base", "worktree"])]
    pub recover_merge_parent: Option<String>,
    /// Fetch the task repository's origin default branch as its Git-coder and print the commit ID.
    #[arg(long, conflicts_with_all = ["round", "diff", "begin", "plan", "verify_commits", "refresh_base"])]
    pub fetch_base: bool,
    /// With --refresh-base: keep unstaged and untracked draft changes that do not overlap upstream.
    #[arg(long, requires = "refresh_base")]
    pub keep_draft: bool,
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
    let _lock = crate::boundary_commit::RepoLock::take(dir)?;
    begin_round_locked(dir, key, source_round)
}

pub(crate) fn reopen_blocked_round(dir: &Path, key: &str, source_round: i64, event_id: i64, expected_tree: &str) -> Result<i64> {
    let _lock = crate::boundary_commit::RepoLock::take(dir)?;
    let epoch = *epochs(dir, key)?.last().context("missing blocked commit plan")?;
    let base = epoch_base(dir, key, epoch)?;
    let rounds = epoch_rounds(dir, key, epoch)?;
    let (_, round) = rounds.last_key_value().context("missing blocked commit round")?;
    ensure!(round.source_round == source_round && head_commit(dir)? == base,
        "blocked snapshot no longer belongs to this uncommitted round");
    let prefix = round_prefix(key, epoch, round.number, source_round);
    let archive = format!("{prefix}superseded/{event_id}");
    let end = format!("{prefix}end");
    if target(dir, &archive)?.as_deref() == Some(expected_tree) {
        ensure!(round.end.is_none(), "the replacement snapshot has already been saved");
        return Ok(round.number);
    }
    ensure!(round.end.as_deref() == Some(expected_tree) && tree(dir)? == expected_tree,
        "blocked snapshot or worktree changed before the coder could resume");
    let mut update = Command::new("git")
        .arg("-C").arg(dir).args(["update-ref", "--stdin"])
        .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
    writeln!(update.stdin.take().context("snapshot ref transaction stdin")?,
        "verify HEAD {base}\ncreate {archive} {expected_tree}\ndelete {end} {expected_tree}")?;
    ensure!(update.wait()?.success(), "could not reopen the blocked snapshot");
    Ok(round.number)
}

fn begin_round_locked(dir: &Path, key: &str, source_round: i64) -> Result<i64> {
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
    save_verified_round(dir, key, source_round, allow_empty, None)
}

pub(crate) fn save_verified_round(dir: &Path, key: &str, source_round: i64, allow_empty: bool, merge: Option<(&str, &str)>) -> Result<String> {
    let _lock = crate::boundary_commit::RepoLock::take(dir)?;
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
        begin_round_locked(dir, key, source_round)?;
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
    if let Some((head, parent)) = merge {
        ensure!(source_round == 1 && base == head
            && git(dir, None, &["ls-files", "-u"])?.is_empty(),
            "merge repair needs the original task head and a resolved index");
        let path = git(dir, None, &["rev-parse", "--path-format=absolute", "--git-path", "MERGE_HEAD"])?;
        ensure!(std::fs::read_to_string(path)?.trim() == parent,
            "in-progress merge does not match the Board's verified default parent");
        git(dir, None, &["diff", "--cached", "--check", &base, "--"])
            .context("check staged merge resolution for conflict markers and whitespace errors")?;
        ensure!(git(dir, None, &["write-tree"])? == tree(dir)?,
            "stage the resolved merge before saving its boundary");
        let parent_ref = format!("{}merge-parent", round_prefix(key, epoch, round.number, source_round));
        create_ref(dir, &parent_ref, parent)?;
    }
    let snapshot = tree(dir)?;
    if !allow_empty
        && merge.is_none()
        && round.start.as_deref() == Some(snapshot.as_str())
        && !jgt_core::commit_plan::repeats_recorded_commit(dir, key, epoch, round, &base, &snapshot)?
    {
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

fn integration_diff(dir: &Path, first_key: &str, stat: bool) -> Result<String> {
    let epoch = *jgt_core::commit_plan::epochs(dir, first_key)?
        .first().context("missing group base")?;
    let base = jgt_core::commit_plan::epoch_base(dir, first_key, epoch)?;
    commit_diff(dir, &base, stat)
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

/// Git treats file/directory collisions as overlaps as well as exact path matches.
fn draft_paths_overlap(left: &str, right: &str) -> bool {
    left == right
        || left.strip_prefix(right).is_some_and(|suffix| suffix.starts_with('/'))
        || right.strip_prefix(left).is_some_and(|suffix| suffix.starts_with('/'))
}

fn fetch_base(dir: &Path) -> Result<String> {
    let default = origin_default_branch(dir)?;
    let upstream = format!("refs/remotes/origin/{default}");
    let refspec = format!("refs/heads/{default}:{upstream}");
    git(dir, None, &[
        "-c", "fetch.pruneTags=false",
        "fetch", "--no-tags", "--no-prune", "--no-recurse-submodules", "--no-auto-maintenance",
        "--no-write-fetch-head",
        "--refmap=", "origin", &refspec,
    ]).context("fetching the origin default branch with the Git-coder's credentials")?;
    let head = git(dir, None, &["rev-parse", "--verify", &format!("{upstream}^{{commit}}")])?;
    if git(dir, None, &["config", "--get-regexp", r"^filter\.lfs\.(process|smudge)$"]).is_ok() {
        git(dir, None, &["-c", "lfs.fetchrecentalways=false", "lfs", "fetch", "origin", &head])
            .with_context(|| format!("fetching Git LFS objects for origin/{default} at {head}"))?;
    }
    Ok(head)
}

async fn fetch_task_base(board: &Board, task: &Task, task_dir: &Path, repo: &Path) -> Result<()> {
    let ActorRequest::Session { session } = &board.actor else {
        bail!("start a Git-coder for this task to fetch its base");
    };
    let worker: Session = board.client.get(&format!("/v1/sessions/{session}")).await?;
    let task_dir = task_dir.canonicalize()?;
    ensure!(
        worker.role.as_deref() == Some(jgt_core::team::GIT_CODER)
            && worker.status.is_connected()
            && worker.cwd.as_deref().map(Path::new) == Some(&task_dir)
            && std::env::var(jgt_core::team::TASK_ENV).as_deref() == Ok(task.id.as_str())
            && task.workspace == board.workspace && !task.archived
            && ((task.status == TaskStatus::Working && task.snapshot_round() == 1)
                || (task.status == TaskStatus::ToMerge && task.pr_url.is_some())),
        "base fetch requires the task's Git-coder during its first Working round or while its PR awaits merge"
    );
    let repo = review_repository(Path::new(&board.workspace), &task_dir, repo)?;
    println!("{}", fetch_base(&repo)?);
    Ok(())
}

/// Keep the original epoch so a failed ref transaction can be retried with the same commit.
fn refresh_base(dir: &Path, key: &str, branch: &str, requested: &str, keep_draft: bool) -> Result<(i64, String)> {
    for name in ["GIT_INDEX_FILE", "GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR"] {
        ensure!(std::env::var_os(name).is_none(), "unset {name} before refreshing the snapshot");
    }
    let _lock = crate::boundary_commit::RepoLock::take(dir)?;
    let branch_ref = format!("refs/heads/{branch}");
    let checked_out = || git(dir, None, &["symbolic-ref", "HEAD"]);
    ensure!(checked_out()? == branch_ref, "the bound task branch is not checked out");
    let head = head_commit(dir)?;
    ensure!(
        requested.len() == head.len()
            && requested.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "supply a full lowercase commit ID"
    );
    ensure!(git(dir, None, &["cat-file", "-t", requested])? == "commit", "the requested base must be a commit");
    let default = origin_default_branch(dir)?;
    let upstream = format!("refs/remotes/origin/{default}");
    ensure!(branch != default && !matches!(branch, "main" | "master"), "cannot refresh the default branch");
    git(dir, None, &["merge-base", "--is-ancestor", requested, &upstream])
        .context("the requested base is not on the fetched origin default branch")?;

    let epoch = epochs(dir, key)?.last().copied().context("the task has no snapshot epoch")?;
    let base = epoch_base(dir, key, epoch)?;
    let rounds = epoch_rounds(dir, key, epoch)?;
    let round = rounds.values().next().context("the snapshot has no open round")?;
    let base_tree = commit_tree(dir, &base)?;
    ensure!(
        rounds.len() == 1 && round.source_round == 1 && round.end.is_none()
            && round.start.as_deref() == Some(base_tree.as_str()),
        "only a first round without a saved end snapshot can be refreshed"
    );
    ensure!(head == base || head == requested, "task branch moved beyond its original base");
    git(dir, None, &["merge-base", "--is-ancestor", &base, requested])
        .context("the task history cannot fast-forward to that base")?;
    for marker in ["MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD", "rebase-merge", "rebase-apply", "sequencer"] {
        let path = git(dir, None, &["rev-parse", "--path-format=absolute", "--git-path", marker])?;
        ensure!(!Path::new(&path).exists(), "finish the Git operation ({marker}) first");
    }
    let clean = || -> Result<bool> {
        Ok(git(dir, None, &["status", "--porcelain", "--untracked-files=all", "--ignore-submodules=none"])?.is_empty())
    };
    let untracked = || git(dir, None, &["ls-files", "--others", "--exclude-standard", "-z"]);
    let tracked_diff = || git(dir, None, &["diff", "--binary", "--no-renames", "--no-ext-diff",
        "--no-textconv", "--ignore-submodules=none", "HEAD", "--"]);
    let index_clean = || git(dir, None, &["diff", "--cached", "--quiet", "--ignore-submodules=none", "HEAD", "--"]);
    let draft = if keep_draft {
        index_clean().context("unstage or save staged work before refreshing a draft")?;
        let untracked_paths = untracked()?;
        if head == base && base != requested {
            let tracked_paths = git(dir, None, &["diff", "--name-only", "--no-renames", "-z",
                "--ignore-submodules=none", "HEAD", "--"])?;
            let incoming = git(dir, None, &["diff", "--name-only", "--no-renames", "-z",
                "--ignore-submodules=none", &base, requested, "--"])?;
            let draft_paths: Vec<_> = tracked_paths.split('\0').chain(untracked_paths.split('\0'))
                .filter(|path| !path.is_empty()).collect();
            for path in incoming.split('\0').filter(|path| !path.is_empty()) {
                ensure!(!draft_paths.iter().any(|draft| draft_paths_overlap(draft, path)),
                    "upstream and the draft overlap at {path:?}; integrate this change separately before refreshing");
            }
        }
        Some((tracked_diff()?, untracked_paths))
    } else {
        ensure!(clean()? && tree(dir)? == commit_tree(dir, &head)?, "task worktree or index is dirty");
        None
    };
    if base == requested {
        return Ok((epoch, base));
    }
    if head == base {
        ensure!(checked_out()? == branch_ref && head_commit(dir)? == base, "task branch changed before the fast-forward");
        git(dir, None, &["-c", "submodule.recurse=false", "merge", "--ff-only", "--no-autostash",
            "--no-overwrite-ignore", requested]).context("fast-forwarding the task branch")?;
    }
    let new_tree = commit_tree(dir, requested)?;
    ensure!(checked_out()? == branch_ref && head_commit(dir)? == requested,
        "task branch changed during refresh");
    if let Some((tracked, paths)) = draft {
        index_clean().context("task index changed during refresh")?;
        ensure!(tracked_diff()? == tracked && untracked()? == paths,
            "task draft changed during refresh; inspect the worktree before publishing a new epoch");
    } else {
        ensure!(clean()? && tree(dir)? == new_tree, "task worktree changed during refresh");
    }

    let next = epoch + 1;
    let old_prefix = round_prefix(key, epoch, round.number, 1);
    let new_prefix = round_prefix(key, next, round.number, 1);
    let old_epoch = epoch_prefix(key, epoch);
    let new_epoch = epoch_prefix(key, next);
    let absent = "0".repeat(requested.len());
    let mut update = Command::new("git")
        .arg("-C").arg(dir).args(["update-ref", "--stdin"])
        .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn()?;
    write!(update.stdin.take().context("snapshot ref transaction stdin")?,
        "start\nverify {branch_ref} {requested}\nverify {old_epoch}base {base}\nverify {old_prefix}start {base_tree}\nverify {old_prefix}end {absent}\ncreate {new_epoch}base {requested}\ncreate {new_prefix}start {new_tree}\nprepare\ncommit\n")?;
    let output = update.wait_with_output()?;
    ensure!(output.status.success(), "could not publish the new snapshot epoch: {}", String::from_utf8_lossy(&output.stderr).trim());
    Ok((next, requested.to_owned()))
}

async fn refresh_task_base(board: &Board, task: &Task, task_dir: &Path, repo: &Path, requested: &str, keep_draft: bool) -> Result<()> {
    if matches!(board.actor, ActorRequest::User) {
        ensure!(!jgt_core::sandbox_token::is_present(),
            "a sandboxed base refresh requires its registered Coordinator");
    }
    if let ActorRequest::Session { session } = &board.actor {
        let caller: Session = board.client.get(&format!("/v1/sessions/{session}")).await?;
        ensure!(caller.is_coordinator() && caller.status.is_connected()
            && caller.cwd.as_deref().map(jgt_core::team::project_folder) == Some(board.workspace.as_str()),
            "only the user or the active workspace Coordinator can refresh a task base");
    }
    ensure!(task.workspace == board.workspace && !task.archived
        && task.status == TaskStatus::Working && task.snapshot_round() == 1
        && task.test_result.is_none() && task.review_result.is_none() && task.review_history.is_empty(),
        "the task must be in its first coding round before testing or review");
    let workspace = Path::new(&board.workspace);
    let name = task_dir.file_name().and_then(|name| name.to_str()).context("task worktree name")?;
    jgt_core::team::check_worktree_name(name).map_err(anyhow::Error::msg)?;
    let repo = review_repository(workspace, task_dir, repo)?;
    let source = if crate::worktree::repo_root(workspace).is_some() {
        workspace.to_path_buf()
    } else {
        workspace.join(repo.file_name().context("repository folder name")?)
    };
    let branch = jgt_core::task_branch::resolve(workspace, &source, &repo, name, task.branch_owner(), None)
        .map_err(anyhow::Error::msg)?;
    let task_dir = task_dir.canonicalize()?;
    let sessions: SessionsResponse = board.client.get("/v1/sessions").await?;
    ensure!(!sessions.sessions.iter().any(|worker| {
        worker.is_worker() && worker.status.is_connected()
            && (task.current_worker.as_deref() == Some(worker.external_id.as_str())
                || worker.cwd.as_deref().is_some_and(|cwd| Path::new(cwd).starts_with(&task_dir)))
    }), "wait for the active task worker to finish before refreshing");

    let (epoch, base) = refresh_base(&repo, &task.key, &branch, requested, keep_draft)?;
    println!("{} is ready on {branch} at {base} (snapshot epoch {epoch}, task cycle 1).", task.key);
    Ok(())
}

// When the local user reopens a conflict manually the move carries no parent.
// Only add metadata to a single sealed round. Never change its reviewed tree.
fn recover_merge_parent(dir: &Path, key: &str, branch: &str, parent: &str) -> Result<()> {
    let _lock = crate::boundary_commit::RepoLock::take(dir)?;
    let epoch = *epochs(dir, key)?.last().context("no saved epoch")?;
    let head = epoch_base(dir, key, epoch)?;
    let rounds = epoch_rounds(dir, key, epoch)?;
    let round = rounds.values().next().context("no saved round")?;
    ensure!(rounds.len() == 1 && round.source_round == 1
        && head_commit(dir)? == head && git(dir, None, &["branch", "--show-current"])? == branch
        && round.start.as_deref() == Some(commit_tree(dir, &head)?.as_str()),
        "unexpected branch, head or review round");
    let default = origin_default_branch(dir)?;
    ensure!(branch != default && parent == git(dir, None, &["rev-parse", "refs/remotes/origin/HEAD^{commit}"])?
        && parent == git(dir, None, &["rev-parse", "MERGE_HEAD^{commit}"])?,
        "requested parent must be the fetched default tip and live merge parent");
    let path = git(dir, None, &["rev-parse", "--path-format=absolute", "--git-path", "MERGE_HEAD"])?;
    let base = git(dir, None, &["merge-base", &head, parent])?;
    ensure!(std::fs::read_to_string(path)?.trim() == parent && base != parent && base != head,
        "expected a single non-fast-forward merge");
    let end = round.end.as_deref().context("review snapshot is missing")?;
    ensure!(tree(dir)? == end && git(dir, None, &["write-tree"])? == end,
        "worktree and staged resolution must match the saved review");
    git(dir, None, &["diff", "--cached", "--check", &head, "--"])?;
    create_ref(dir, &format!("{}merge-parent", round_prefix(key, epoch, round.number, 1)), parent)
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
    if let Some(parent) = &args.recover_merge_parent {
        ensure!(matches!(board.actor, ActorRequest::User) && !jgt_core::sandbox_token::is_present(),
            "merge recovery requires the local user");
        let task = task.as_ref().context("merge recovery requires a Board task")?;
        // A changes-requested review also needs a local two-parent boundary
        // for the correction diff. This does not route or publish the task.
        ensure!(task.workspace == board.workspace && !task.archived && task.status == TaskStatus::Review
            && task.current_worker.is_none() && task.waiting.is_none() && task.pr_url.is_some()
            && task.snapshot_round() == 1 && task.review_result.as_ref().is_some_and(|review| review.round == 1),
            "expected an idle completed first review of a task with a PR");
        let workspace = Path::new(&board.workspace);
        let repo = review_repository(workspace, &dir, &dir)?;
        let name = dir.file_name().and_then(|n| n.to_str()).context("missing worktree name")?;
        let branch = jgt_core::task_branch::resolve(workspace, workspace, &repo, name, task.branch_owner(), None)
            .map_err(anyhow::Error::msg)?;
        recover_merge_parent(&repo, &key, &branch, parent)?;
        println!("Verified the saved resolution for {key} with merge parent {parent}.");
        return Ok(());
    }
    if args.fetch_base || args.refresh_base.is_some() {
        let task = task.as_ref().context("a Board task is required to fetch or refresh its base")?;
        let workspace = Path::new(&board.workspace);
        let task_dir = task_worktree(workspace, Some(task), &key);
        let repos = repositories(workspace, &task_dir)?;
        let repo = if args.worktree.is_none() && repos.len() == 1 { &repos[0] } else { &dir };
        if let Some(requested) = &args.refresh_base {
            return refresh_task_base(&board, task, &task_dir, repo, requested, args.keep_draft).await;
        }
        return fetch_task_base(&board, task, &task_dir, repo).await;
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
        let branch = jgt_core::task_branch::resolve(workspace, &source, &repo, &name, task.branch_owner(), Some(&legacy)).map_err(anyhow::Error::msg)?;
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
    let working_move = if let Some(task) = &task
        && task.status == TaskStatus::Review
        && !args.begin && !args.diff && !args.plan && !args.verify_commits
    {
        let history: TaskEventsResponse = board.client.get(&board.path(&task.id, "/events")).await?;
        history.events.into_iter().rev().find(|event| {
            event.kind == jgt_core::TaskEventKind::Moved && event.meta["to"] == "working"
        })
    } else { None };
    let merge = working_move.as_ref().and_then(|event| {
        Some((event.meta["head"].as_str()?, event.meta["merge_parent"].as_str()?))
    }).filter(|_| args.round.is_none_or(|round| round == 1) && task.as_ref().is_some_and(|task| task.snapshot_round() == 1));
    if let Some((head, parent)) = merge {
        ensure!(!multi || repos.len() == 1, "merge repair needs a single repository");
        let repo = repos.first().context("missing task repository")?;
        let task_dir = task_worktree(Path::new(&board.workspace), task.as_ref(), &key);
        let repo = review_repository(Path::new(&board.workspace), &task_dir, repo)?;
        let name = save_verified_round(&repo, &key, 1, false, Some((head, parent)))?;
        println!("Saved {name} with merge parent {parent}.");
        return Ok(());
    }
    let allow_empty = multi || task.as_ref().is_some_and(|t| t.integration() && t.snapshot_round() == 1) || working_move.as_ref().is_some_and(|event| {
        event.meta["commit_blocker"].is_string()
            && task.as_ref().is_some_and(|task| {
                event.meta["snapshot_round"] == task.snapshot_round()
                    && args.round.is_none_or(|round| round == task.snapshot_round())
            })
    });
    for repo in &repos {
        if multi {
            println!(
                "Repository: {}",
                repo.file_name()
                    .context("repository folder name")?
                    .to_string_lossy()
            );
        }
        run_repo(repo, &key, task.as_ref(), &args, allow_empty)
            .with_context(|| format!("snapshot for {}", repo.display()))?;
    }
    Ok(())
}

fn run_repo(
    dir: &Path,
    key: &str,
    task: Option<&Task>,
    args: &SnapshotArgs,
    allow_empty: bool,
) -> Result<()> {
    if args.diff {
        let text = if let Some(group) = task.and_then(|t| t.group.as_ref()).filter(|g| g.integration()) {
            integration_diff(dir, &group.first_key, args.stat)?
        } else {
            diff(dir, key, args.stat)?
        };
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
            if let Some(parent) = round.merge_parent {
                println!("round={} merge_parent={parent}", round.number);
            }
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
    let name = if allow_empty {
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
    fn reviewed_merge_recovery_checks_both_parents_and_the_saved_tree() {
        let dir = repo("recover-merge");
        std::fs::write(dir.join("base"), "common").unwrap();
        let key = "JGT-12";
        commit(&dir, "base");
        sh(&dir, &["checkout", "-qb", "main"]);
        std::fs::write(dir.join("upstream"), "default").unwrap();
        commit(&dir, "default");
        let parent = head_commit(&dir).unwrap();
        sh(&dir, &["update-ref", "refs/remotes/origin/main", &parent]);
        sh(&dir, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"]);
        sh(&dir, &["checkout", "-q", "task"]);
        std::fs::write(dir.join("local"), "task").unwrap();
        commit(&dir, "task");
        let head = head_commit(&dir).unwrap();
        begin_round(&dir, key, 1).unwrap();
        sh(&dir, &["merge", "--no-commit", "main"]);
        save(&dir, key, 1).unwrap();
        let recover = || recover_merge_parent(&dir, key, "task", &parent);
        assert!(recover_merge_parent(&dir, key, "task", &head).is_err());
        assert!(recover_merge_parent(&dir, key, "wrong", &parent).is_err());
        std::fs::write(dir.join("local"), "unexpected").unwrap();
        assert!(recover().is_err());
        sh(&dir, &["add", "local"]);
        assert!(recover().is_err());
        sh(&dir, &["restore", "--staged", "--worktree", "local"]);
        assert!(commit_plan(&dir, key).unwrap().rounds[0].merge_parent.is_none());
        recover().unwrap();
        recover().unwrap();
        assert_eq!(commit_plan(&dir, key).unwrap().rounds[0].merge_parent, Some(parent));
        assert_eq!(head_commit(&dir).unwrap(), head);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reopened_review_preserves_the_recorded_commit_without_an_empty_commit() {
        let dir = repo("reopened-review");
        let key = "JGT-30";
        std::fs::write(dir.join("tracked"), "base").unwrap();
        commit(&dir, "base");
        begin_round(&dir, key, 1).unwrap();
        assert!(save(&dir, key, 1).is_err());
        std::fs::write(dir.join("tracked"), "reviewed").unwrap();
        save(&dir, key, 1).unwrap();
        commit(&dir, "reviewed");
        let head = head_commit(&dir).unwrap();
        let receipt = format!("{}commits/000001", epoch_prefix(key, 1));
        assert_eq!(begin_round(&dir, key, 1).unwrap(), 2);
        // Neither a missing receipt nor another commit with identical files suffices.
        assert!(save(&dir, key, 1).is_err());
        sh(&dir, &["commit", "-q", "--allow-empty", "-m", "other"]);
        let other = head_commit(&dir).unwrap();
        sh(&dir, &["checkout", "-q", "--detach", &head]);
        sh(&dir, &["update-ref", &receipt, &other]);
        assert!(save(&dir, key, 1).is_err());
        sh(&dir, &["update-ref", &receipt, &head, &other]);
        save(&dir, key, 1).unwrap();
        assert!(commit_plan(&dir, key).unwrap().rounds.is_empty());
        assert_eq!(head_commit(&dir).unwrap(), head);
        assert_eq!(begin_round(&dir, key, 2).unwrap(), 3);
        assert!(save(&dir, key, 2).is_err());
        std::fs::write(dir.join("tracked"), "correction").unwrap();
        save(&dir, key, 2).unwrap();
        let plan = commit_plan(&dir, key).unwrap();
        assert_eq!(plan.base_commit, head);
        assert_eq!(plan.rounds.len(), 1);
        assert_eq!(plan.rounds[0].source_round, 2);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn refresh_fixture(name: &str) -> (PathBuf, String, String) {
        let dir = repo(name);
        std::fs::write(dir.join("tracked"), "base").unwrap();
        commit(&dir, "base");
        let old = head_commit(&dir).unwrap();
        begin_round(&dir, "JGT-7", 1).unwrap();
        sh(&dir, &["checkout", "-qb", "main"]);
        std::fs::write(dir.join("prerequisite"), "merged").unwrap();
        commit(&dir, "merge prerequisite");
        let new = head_commit(&dir).unwrap();
        sh(&dir, &["update-ref", "refs/remotes/origin/main", &new]);
        sh(&dir, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"]);
        sh(&dir, &["checkout", "-q", "task"]);
        (dir, old, new)
    }

    #[test]
    fn base_fetch_updates_only_the_origin_default_tracking_ref() {
        let remote = repo("fetch-remote");
        std::fs::write(remote.join("file"), "base").unwrap();
        commit(&remote, "base");
        sh(&remote, &["branch", "release"]);
        let dir = repo("fetch-local");
        sh(&dir, &["remote", "add", "origin", remote.to_str().unwrap()]);
        sh(&dir, &["fetch", "-q", "origin"]);
        sh(&dir, &["checkout", "-q", "origin/release"]);
        sh(&dir, &["checkout", "-qb", "local-task"]);
        sh(&dir, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/release"]);
        begin_round(&dir, "JGT-7", 1).unwrap();
        let old = head_commit(&dir).unwrap();
        std::fs::write(remote.join("file"), "unrelated branch").unwrap();
        commit(&remote, "other branch");
        sh(&remote, &["checkout", "-q", "release"]);
        std::fs::write(remote.join("prerequisite"), "merged").unwrap();
        commit(&remote, "prerequisite");
        sh(&remote, &["tag", "new-tag"]);
        let new = head_commit(&remote).unwrap();
        std::fs::write(dir.join("draft"), "unfinished").unwrap();
        assert_eq!(fetch_base(&dir).unwrap(), new);
        assert_eq!(head_commit(&dir).unwrap(), old);
        assert_eq!(target(&dir, "refs/remotes/origin/task").unwrap(), Some(old.clone()));
        assert_eq!(epoch_base(&dir, "JGT-7", 1).unwrap(), old);
        assert!(target(&dir, "refs/tags/new-tag").unwrap().is_none());
        assert_eq!(std::fs::read_to_string(dir.join("draft")).unwrap(), "unfinished");
        assert!(!dir.join("prerequisite").exists());
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(remote).unwrap();
    }

    #[test]
    fn base_fetch_hydrates_lfs_for_a_new_task_worktree() {
        if !Command::new("git").args(["lfs", "version"]).output().is_ok_and(|out| out.status.success()) {
            return;
        }
        let remote = repo("lfs-remote");
        sh(&remote, &["lfs", "install", "--local"]);
        sh(&remote, &["branch", "-m", "main"]);
        std::fs::write(remote.join("file"), "base").unwrap();
        commit(&remote, "base");

        let dir = repo("lfs-local");
        sh(&dir, &["lfs", "install", "--local"]);
        sh(&dir, &["remote", "add", "origin", remote.to_str().unwrap()]);
        sh(&dir, &["fetch", "-q", "origin"]);
        sh(&dir, &["checkout", "-qb", "main", "origin/main"]);
        sh(&dir, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"]);
        let old = head_commit(&dir).unwrap();

        sh(&remote, &["lfs", "track", "*.bin"]);
        let data = b"first-floor asset fixture";
        std::fs::write(remote.join("icon.bin"), data).unwrap();
        commit(&remote, "asset from another clone");
        let tip = head_commit(&remote).unwrap();
        assert!(git(&remote, None, &["show", "HEAD:icon.bin"]).unwrap().contains("oid sha256:"));
        assert_eq!(fetch_base(&dir).unwrap(), tip);
        assert_eq!(head_commit(&dir).unwrap(), old);
        std::fs::remove_dir_all(&remote).unwrap();

        let task = Task::new(dir.to_str().unwrap(), 7, "map feature", jgt_core::TaskStatus::Working);
        let worktree = crate::worktree::ensure_task(&dir, "jgt-7", &task, "jgt/jgt-7").unwrap();
        assert_eq!(head_commit(&worktree).unwrap(), tip);
        assert_eq!(std::fs::read(worktree.join("icon.bin")).unwrap(), data);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn base_refresh_fast_forwards_and_keeps_the_old_open_epoch() {
        let (dir, old, new) = refresh_fixture("refresh");
        let old_rounds = epoch_rounds(&dir, "JGT-7", 1).unwrap();
        assert_eq!(refresh_base(&dir, "JGT-7", "task", &new, false).unwrap(), (2, new.clone()));
        assert_eq!(head_commit(&dir).unwrap(), new);
        assert_eq!(git(&dir, None, &["rev-parse", "refs/heads/main"]).unwrap(), new);
        assert_eq!(git(&dir, None, &["status", "--porcelain"]).unwrap(), "");
        assert_eq!(epoch_base(&dir, "JGT-7", 1).unwrap(), old);
        assert_eq!(epoch_rounds(&dir, "JGT-7", 1).unwrap(), old_rounds);
        assert_eq!(refresh_base(&dir, "JGT-7", "task", &new, false).unwrap(), (2, new.clone()));
        assert_eq!(begin_round(&dir, "JGT-7", 1).unwrap(), 1);
        std::fs::write(dir.join("tracked"), "task change").unwrap();
        save(&dir, "JGT-7", 1).unwrap();
        let plan = commit_plan(&dir, "JGT-7").unwrap();
        assert_eq!(plan.base_commit, new);
        assert_eq!(plan.rounds[0].start_tree, commit_tree(&dir, &new).unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn base_refresh_keeps_disjoint_unstaged_and_untracked_draft_files() {
        let (dir, old, new) = refresh_fixture("refresh-draft");
        std::fs::write(dir.join("tracked"), "draft tracked").unwrap();
        std::fs::write(dir.join("new file"), "draft untracked").unwrap();
        assert_eq!(refresh_base(&dir, "JGT-7", "task", &new, true).unwrap(), (2, new.clone()));
        assert_eq!(refresh_base(&dir, "JGT-7", "task", &new, true).unwrap(), (2, new.clone()));
        assert_eq!(epoch_base(&dir, "JGT-7", 1).unwrap(), old);
        assert_eq!(std::fs::read_to_string(dir.join("tracked")).unwrap(), "draft tracked");
        assert_eq!(std::fs::read_to_string(dir.join("new file")).unwrap(), "draft untracked");
        assert_eq!(std::fs::read_to_string(dir.join("prerequisite")).unwrap(), "merged");
        assert_eq!(git(&dir, None, &["status", "--porcelain"]).unwrap(), " M tracked\n?? \"new file\"");
        assert_eq!(begin_round(&dir, "JGT-7", 1).unwrap(), 1);
        save(&dir, "JGT-7", 1).unwrap();
        let plan = commit_plan(&dir, "JGT-7").unwrap();
        assert_eq!(plan.base_commit, new);
        assert_eq!(plan.rounds[0].start_tree, commit_tree(&dir, &new).unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn base_refresh_draft_refuses_staged_work_and_incoming_path_collisions() {
        let (dir, old, new) = refresh_fixture("refresh-draft-collision");
        std::fs::create_dir(dir.join("prerequisite")).unwrap();
        let child = dir.join("prerequisite/draft");
        std::fs::write(&child, "keep me").unwrap();
        assert!(refresh_base(&dir, "JGT-7", "task", &new, true).unwrap_err().to_string().contains("overlap"));
        assert_eq!(std::fs::read_to_string(child).unwrap(), "keep me");
        std::fs::write(dir.join("tracked"), "my staged change").unwrap();
        sh(&dir, &["add", "tracked"]);
        let before = git(&dir, None, &["write-tree"]).unwrap();
        assert!(refresh_base(&dir, "JGT-7", "task", &new, true).unwrap_err().to_string().contains("staged"));
        assert_eq!(git(&dir, None, &["write-tree"]).unwrap(), before);
        assert_eq!(head_commit(&dir).unwrap(), old);
        assert_eq!(epochs(&dir, "JGT-7").unwrap(), [1]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn base_refresh_rejects_dirty_saved_and_diverged_task_work() {
        let (dir, old, new) = refresh_fixture("refresh-refuse");
        std::fs::write(dir.join("tracked"), "changed").unwrap();
        assert!(refresh_base(&dir, "JGT-7", "task", &new, false).is_err());
        sh(&dir, &["add", "tracked"]);
        std::fs::write(dir.join("tracked"), "base").unwrap();
        assert!(refresh_base(&dir, "JGT-7", "task", &new, false).is_err());
        assert_eq!(head_commit(&dir).unwrap(), old);
        sh(&dir, &["restore", "--staged", "tracked"]);
        std::fs::write(dir.join("untracked"), "keep me").unwrap();
        assert!(refresh_base(&dir, "JGT-7", "task", &new, false).is_err());
        save(&dir, "JGT-7", 1).unwrap();
        commit(&dir, "task change");
        assert!(refresh_base(&dir, "JGT-7", "task", &new, false).is_err());
        assert_eq!(epochs(&dir, "JGT-7").unwrap(), [1]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn base_refresh_can_finish_after_the_branch_was_fast_forwarded() {
        let (dir, old, new) = refresh_fixture("refresh-retry");
        assert!(refresh_base(&dir, "JGT-7", "other", &new, false).is_err());
        sh(&dir, &["update-ref", "refs/remotes/origin/main", &old]);
        assert!(refresh_base(&dir, "JGT-7", "task", &new, false).is_err());
        sh(&dir, &["update-ref", "refs/remotes/origin/main", &new]);
        sh(&dir, &["merge", "--ff-only", &new]);
        assert_eq!(epoch_base(&dir, "JGT-7", 1).unwrap(), old);
        assert_eq!(refresh_base(&dir, "JGT-7", "task", &new, false).unwrap(), (2, new));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn integration_review_includes_all_members_and_reuses_the_last_commit() {
        let dir = repo("integration");
        std::fs::write(dir.join("base"), "unrelated").unwrap();
        commit(&dir, "base");
        for (key, file) in [("JGT-1", "api"), ("JGT-2", "ui")] {
            begin_round(&dir, key, 1).unwrap();
            std::fs::write(dir.join(file), file).unwrap();
            save(&dir, key, 1).unwrap();
            commit(&dir, file);
            jgt_core::commit_plan::verify_committed_plan(&dir, key).unwrap();
        }
        begin_round(&dir, "JGT-3", 1).unwrap();
        let diff = integration_diff(&dir, "JGT-1", false).unwrap();
        assert!(diff.contains("+api") && diff.contains("+ui") && !diff.contains("unrelated"));
        save_round(&dir, "JGT-3", 1, true).unwrap();
        jgt_core::commit_plan::verify_committed_plan(&dir, "JGT-3").unwrap();
        std::fs::remove_dir_all(dir).unwrap();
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
    fn blocked_snapshot_is_replaced_within_the_same_commit_round() {
        let dir = repo("blocked-boundary");
        let file = dir.join("fixture");
        std::fs::write(&file, "base").unwrap();
        commit(&dir, "base");
        let base = head_commit(&dir).unwrap();
        let key = "JGT-7";
        assert_eq!(begin_round(&dir, key, 1).unwrap(), 1);
        std::fs::write(&file, "blocked content").unwrap();
        let end = save(&dir, key, 1).unwrap();
        let blocked = target(&dir, &end).unwrap().unwrap();
        std::fs::write(&file, "unexpected edit").unwrap();
        assert!(reopen_blocked_round(&dir, key, 1, 42, &blocked).is_err());
        assert_eq!(target(&dir, &end).unwrap().as_deref(), Some(blocked.as_str()));
        std::fs::write(&file, "blocked content").unwrap();
        assert_eq!(reopen_blocked_round(&dir, key, 1, 42, &blocked).unwrap(), 1);
        assert!(commit_plan(&dir, key).is_err());
        std::fs::write(&file, "corrected content").unwrap();
        assert_eq!(reopen_blocked_round(&dir, key, 1, 42, &blocked).unwrap(), 1);
        assert_eq!(save(&dir, key, 1).unwrap(), end);
        let plan = commit_plan(&dir, key).unwrap();
        assert_eq!(plan.base_commit, base);
        assert_eq!(plan.rounds.len(), 1);
        assert_eq!(plan.rounds[0].number, 1);
        assert_eq!(plan.rounds[0].tree, tree(&dir).unwrap());
        let archive = format!("{}superseded/42", round_prefix(key, 1, 1, 1));
        assert_eq!(target(&dir, &archive).unwrap().as_deref(), Some(blocked.as_str()));
        assert!(reopen_blocked_round(&dir, key, 1, 42, &blocked).is_err());
        std::fs::remove_dir_all(dir).unwrap();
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
    fn independent_author_and_trailer_survive_separate_round_commits() {
        let dir = repo("author-rounds");
        for (number, subject) in [(1, "feat(app): initial"), (2, "fix(app): round 2 - review"), (3, "fix(app): round 3 - ci")] {
            std::fs::write(dir.join("file"), number.to_string()).unwrap();
            sh(&dir, &["add", "file"]);
            sh(&dir, &["commit", "-q", "--author=Ada Example <ada@example.com>", "-m", subject, "-m", "Co-authored-by: JG Factory <jgfactory@factory.com>"]);
        }
        for revision in ["HEAD", "HEAD~1", "HEAD~2"] {
            assert_eq!(git(&dir, None, &["show", "-s", "--format=%an <%ae>", revision]).unwrap().trim(), "Ada Example <ada@example.com>");
            assert_eq!(git(&dir, None, &["show", "-s", "--format=%(trailers:key=Co-authored-by)", revision]).unwrap().trim(), "Co-authored-by: JG Factory <jgfactory@factory.com>");
        }
        assert_eq!(git(&dir, None, &["rev-list", "--count", "HEAD"]).unwrap().trim(), "3");
        let _ = std::fs::remove_dir_all(dir);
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
        assert!(normalized.contains("Independent Git author (JSON)"));
        assert!(normalized.contains(r#"git -c "user.name=$git_author_name" -c "user.email=$git_author_email""#));
        assert!(normalized.contains("merge --no-ff --no-commit --no-autostash"));
        assert!(
            normalized.contains(
                "Use `--squash` only when the user's merge setting explicitly permits it"
            )
        );
        assert!(primary.contains("GIT_INDEX_FILE"));
        assert!(normalized.contains("check-ignore -q --no-index -- .team/.jgt-ignore-probe"));
        assert!(normalized.contains("Do not use `git write-tree` on the ordinary index"));
    }

    fn assert_delivery_section(start: &str, end: Option<&str>, requirements: &[&str]) {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for (path, heading, next) in [
            ("skills/git-coder/SKILL.md", "## The steps", "1. **Commit.**"),
            ("skills/git-coder/git-coder/SKILL.md", "## The steps", "1. **Commit.**"),
            ("skills/coordinator/git.md", "## Git routing and completion", "When open-PR is authorized"),
        ] {
            let guide = std::fs::read_to_string(root.join(path)).unwrap();
            let (_, routing) = guide.split_once(heading).unwrap();
            let (policy, _) = routing.split_once(next).unwrap();
            let (_, section) = policy.split_once(start).unwrap();
            let section = end.map_or(section, |marker| section.split_once(marker).unwrap().0);
            let normalized = section.split_whitespace().collect::<Vec<_>>().join(" ");
            for &requirement in requirements {
                assert!(normalized.contains(requirement), "{path}: missing {requirement}");
            }
        }
    }

    #[test]
    fn delivery_requires_pinned_identity_and_complete_provider_evidence() {
        assert_delivery_section("**PR discovery before publication.**", Some("**Selection after all pages.**"), &[
            "Require local HEAD to equal the verified reviewed commit H. Compare full commit IDs only",
            "Block on missing context or changed local HEAD.",
            "Only an absent Board URL or exactly `https://github.com/<owner>/<repo>/pull/new/<branch>` for the trusted repository and bound branch permits unpinned discovery.",
            "A numbered URL pins that PR. Verify it directly by number and never drop, replace or switch the pin.",
            "Block on any other shortcut, malformed URL, failed lookup or conflicting recorded evidence.",
            "Require the pin to match both the numbered response and complete listing.",
            "Even with a pin, use authenticated read-only queries to the trusted repository for every page of open, merged and closed-unmerged PRs on the exact head branch.",
            "Never filter by base, use an implicit branch or open-only list, cap results or select the first or newest match.",
            "Only a successful complete query can establish absence.",
            "Check each provider host, number, canonical URL, base repository and ref, source repository and ref, full head SHA and state against merge evidence.",
            "GitHub closed alone does not prove merged. Complete missing fields with numbered reads.",
            "Deduplicate identical observations by PR number. Block on contradictions, incomplete pagination or unresolved identity, SHA or state.",
            "Verify source independently of the filter. Exclude proven unrelated forks even with identical branch text.",
            "Never push to them or use them for reuse or Done. A pinned fork or ambiguous source blocks.",
            r#"Query origin directly for the exact `refs/heads/<branch>` with `git ls-remote --refs origin "refs/heads/<branch>"`."#,
            "Only successful empty output proves absence. Local tracking refs cannot establish remote state.",
            "A lookup failure always blocks. A remote SHA other than H blocks even a fast-forward except for the verified pinned update below.",
        ]);
    }

    #[test]
    fn delivery_distinguishes_reused_branch_history_from_current_prs() {
        assert_delivery_section("**Selection after all pages.**", Some("**Publication races.**"), &[
            "Exact means both repositories match origin, the base is the configured target, the head is the bound branch and the head SHA is H.",
            "Block before mutation on multiple active PRs, conflicting exact candidates or any active origin branch PR against another target, even on a later page after an exact match.",
            "An unpinned open PR at another SHA blocks even if its head is an ancestor of H.",
            "Block if any active or exact candidate differs from the pin.",
            "Block on a pin with wrong identity, a merged pin at another SHA or an unavailable pin.",
            "A pinned or exact-H closed-unmerged PR blocks pending explicit disposition. Never reopen or replace it automatically.",
            "Unpinned confirmed merged or closed-unmerged records at other SHAs are inactive history. Ignore them for selection regardless of count. They never authorize reuse, registration, merge, cleanup or Done.",
            "Unpinned with no relevant PR or only inactive history (including multiple merged PRs at other SHAs), follow these rules.",
            "If the remote is absent, make the authorized plain task-branch push, then refresh discovery for authorized fresh creation.",
            "If the remote already equals H, skip the push and refresh discovery for authorized fresh creation.",
            "In both cases, create only if the live remote equals H and no candidate or uncertain create remains.",
            "For one exact open PR on any page, pinned or unpinned, require the live remote at H or block. Reuse its verified numbered URL without editing the body or creating a duplicate.",
            "For one exact merged PR, verify the numbered record and reviewed boundary and report the already-merged identity. Never push, recreate a missing branch, open, reopen or merge again.",
            "Block for reconciliation unless task association and authorized registration with readback are verified. Only trusted hub acceptance permits Done.",
            "Only for a pinned open PR awaiting an authorized reviewed CI fix, review fix or approved conflict repair, allow a plain fast-forward if the numbered PR and live remote both equal P, this task's independently verified published commit from its saved chain and prior delivery evidence, and H is its verified authorized descendant.",
            "Ancestry alone, unknown history, missing remote, divergence or provider disagreement blocks.",
            "Recheck immediately before push and require the same numbered PR and live remote at H afterward. Obtain fresh applicable CI for H.",
        ]);
    }

    #[test]
    fn delivery_reconciles_races_before_registration_or_retry() {
        assert_delivery_section("**Publication races.**", None, &[
            "Immediately before push, create, registration or merge and after publication, refresh the Board pin, trusted context, local HEAD, exact remote ref and complete discovery.",
            "Reuse a newly appeared unique exact open PR under the same checks.",
            "Stop on unexpected changes, conflicts or push rejection.",
            "After a timeout, ambiguous create or duplicate response, repeat full discovery and numbered verification. Never blindly retry creation.",
            "If success remains possible without a unique verified result, report the uncertainty and block until resolved, including on later retries.",
            "After creation or reuse, recheck the numbered identity before authorized registration and readback.",
        ]);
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
                "Reuse a matching PR's URL after the checks below without editing its body or recreating it",
                "Verify the provider PR URL, task branch and reviewed head, then register and read it back",
                "--title \"<title>\" --body-file \"<body-file>\"",
                "do not use `--fill`",
            ] {
                assert!(normalized.contains(requirement), "{path}: missing {requirement}");
            }
            assert!(!guide.contains("--head \"<branch>\" --fill"));
        }
    }

    #[test]
    fn git_coder_requires_evidence_in_new_pr_sections() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for path in ["skills/git-coder/SKILL.md", "skills/git-coder/git-coder/SKILL.md"] {
            let guide = std::fs::read_to_string(root.join(path)).unwrap();
            let (_, open) = guide.split_once("3. **Open PR.**").unwrap();
            let (open, _) = open.split_once("4. **Merge PR.**").unwrap();
            let normalized = open.split_whitespace().collect::<Vec<_>>().join(" ");
            let headings: Vec<_> = normalized.split('`').filter(|s| s.starts_with("## ")).collect();
            assert_eq!(headings, ["## Task", "## Why this approach", "## Changes", "## Validation"]);
            for requirement in [
                "Board task, the Coordinator's delivery brief",
                "complete reviewed diff from the task base to the reviewed head and reported evidence",
                "Use exactly these four Markdown headings in order",
                "`## Task` — Give the actual Board key and title, the problem and the intended outcome",
                "`## Why this approach` — Explain how the approach solves the problem using supported rationale and relevant constraints or tradeoffs",
                "`## Changes` — Describe concrete final behavior across all reviewed rounds, including review and CI fixes",
                "Omit superseded changes, file-only summaries and commit-by-commit narration",
                "`## Validation` — Name the checks actually run and their results",
                "Distinguish direct observations from reported results",
                "State relevant gaps and limitations, including failed, skipped or unavailable checks",
                "Never claim planned or unverified checks passed",
                "State missing context as a limitation without blocking delivery solely for missing prose",
                "Never invent motivations, alternatives or results, or use placeholders",
                "Exclude secrets, sensitive logs, private paths, prompts, worker metadata and other private internal details",
            ] {
                assert!(normalized.contains(requirement), "{path}: missing {requirement}");
            }
        }
    }

    #[test]
    fn git_coder_delivery_brief_supplies_sanitized_pr_evidence() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let guide = std::fs::read_to_string(root.join("skills/coordinator/git.md")).unwrap();
        let (_, routing) = guide.split_once("## Git routing and completion").unwrap();
        let normalized = routing.split_whitespace().collect::<Vec<_>>().join(" ");
        for requirement in [
            "When open-PR is authorized, include concise, sanitized evidence in the Git-coder delivery brief",
            "actual Board key and title, problem, intended outcome",
            "supported rationale and relevant constraints or tradeoffs",
            "final behavior across all reviewed rounds from the task base, including review and CI fixes",
            "actual checks and results, separating direct observations from reported results",
            "Identify missing rationale, validation gaps and limitations",
            "Exclude secrets, sensitive logs, private paths, prompts and worker metadata",
            "without referring the Git-coder to private plans or worker-result files",
        ] {
            assert!(normalized.contains(requirement), "missing {requirement}");
        }
    }

    #[test]
    fn git_coder_independent_pipeline_gate_covers_outcomes() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let guide = std::fs::read_to_string(root.join("skills/git-coder/SKILL.md")).unwrap();
        let normalized = guide.split_whitespace().collect::<Vec<_>>().join(" ");
        for requirement in [
            "jg-team-dev task pipeline JGT-n --wait",
            "Immediately before an authorized merge, repeat the gate",
            "accept only `passed` for merge",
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
    fn the_checked_round_tracks_the_task_cycle() {
        let mut t = Task::new("/w", 1, "x", TaskStatus::Review);
        assert_eq!(checked_round(&t), 1);
        t.status = TaskStatus::Working;
        t.review_rounds = 1;
        assert_eq!(checked_round(&t), 2);
    }
}
