//! Reading and validating immutable task commit plans.

use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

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

/// The worktree as a tree object: tracked and untracked files, `.gitignore` respected.
pub fn tree(dir: &Path) -> Result<String> {
    let git_dir = PathBuf::from(git(dir, None, &["rev-parse", "--absolute-git-dir"])?);
    let index = git_dir.join(format!("jgt-snapshot-index-{}", std::process::id()));
    let result = (|| {
        // An empty repository has no HEAD: start from an empty index then.
        if git(dir, None, &["rev-parse", "--verify", "--quiet", "HEAD"]).is_ok() {
            git(dir, Some(&index), &["read-tree", "HEAD"])?;
        }
        git(dir, Some(&index), &["add", "-A"])?;
        git(dir, Some(&index), &["write-tree"])
    })();
    let _ = std::fs::remove_file(&index);
    result
}

pub fn plan_prefix(key: &str) -> String {
    format!("refs/jgt/{}/commit-plan/", key.trim().to_lowercase())
}

pub fn epoch_prefix(key: &str, epoch: i64) -> String {
    format!("{}epochs/{epoch:06}/", plan_prefix(key))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoundRefs {
    pub number: i64,
    pub source_round: i64,
    pub start: Option<String>,
    pub end: Option<String>,
    pub merge_parent: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RoundBoundary {
    pub number: i64,
    pub source_round: i64,
    pub start_tree: String,
    pub tree: String,
    pub merge_parent: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CommitPlan {
    pub epoch: i64,
    pub base_commit: String,
    pub rounds: Vec<RoundBoundary>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedCommit {
    pub number: i64,
    pub source_round: i64,
    pub commit: String,
    pub tree: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ObservedPlanCommit {
    pub commit: String,
    pub tree: String,
    pub parents: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ObservedIntegration {
    pub reviewed_commit: String,
    pub reviewed_tree: String,
    pub default_commit: String,
    pub default_tree: String,
    pub sibling: Option<(String, String)>,
    pub local_head: String,
    pub source_head: String,
    pub integrated_tree: String,
    pub parents: Vec<String>,
}

pub fn verify_observed_integration(observed: &ObservedIntegration) -> Result<()> {
    let len = observed.reviewed_commit.len();
    let ids = [
        &observed.reviewed_commit,
        &observed.reviewed_tree,
        &observed.default_commit,
        &observed.default_tree,
        &observed.local_head,
        &observed.source_head,
        &observed.integrated_tree,
    ];
    if !matches!(len, 40 | 64) || ids.iter().any(|id| !full_object_id(id, len)) {
        bail!("invalid observed integration object ID");
    }
    let mut second = observed.default_commit.as_str();
    if let Some((head, tree)) = &observed.sibling {
        if !full_object_id(head, len) || !full_object_id(tree, len)
            || head == &observed.default_commit || head == &observed.reviewed_commit
            || head == &observed.local_head || tree == &observed.default_tree
            || tree == &observed.integrated_tree || tree == &observed.reviewed_tree
        {
            bail!("invalid sibling integration");
        }
        second = head;
    }
    if observed.local_head != observed.source_head
        || observed.local_head == observed.reviewed_commit
        || observed.local_head == observed.default_commit
        || observed.reviewed_commit == observed.default_commit
        || observed.reviewed_tree == observed.default_tree
        || observed.integrated_tree == observed.reviewed_tree
        || observed.integrated_tree == observed.default_tree
        || !observed.parents.iter().map(String::as_str).eq([
            observed.reviewed_commit.as_str(),
            second,
        ])
    {
        bail!("observed integration does not match the required topology and trees");
    }
    Ok(())
}

fn full_object_id(value: &str, len: usize) -> bool {
    value.len() == len && !value.bytes().all(|byte| byte == b'0') && value.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub fn verify_observed_plan(
    plan: &CommitPlan,
    base_tree: &str,
    commits: &[ObservedPlanCommit],
    reviewed_commit: &str,
    reviewed_tree: &str,
) -> Result<()> {
    let len = plan.base_commit.len();
    if !matches!(len, 40 | 64)
        || !full_object_id(&plan.base_commit, len)
        || !full_object_id(base_tree, len)
        || !full_object_id(reviewed_commit, len)
        || !full_object_id(reviewed_tree, len)
        || plan.epoch <= 0
        || commits.is_empty()
        || commits.len() != plan.rounds.len()
    {
        bail!("invalid observed commit plan");
    }
    let mut parent = plan.base_commit.as_str();
    let mut tree = base_tree;
    let mut previous_round: Option<(i64, i64)> = None;
    for (round, commit) in plan.rounds.iter().zip(commits) {
        if round.number <= 0 || round.source_round <= 0
            || previous_round.is_some_and(|(number, source)| {
                round.number <= number || round.source_round <= source
                    || round.number.checked_sub(number) != round.source_round.checked_sub(source)
            })
            || round.start_tree != tree
            || !full_object_id(&round.tree, len)
            || !full_object_id(&commit.commit, len)
            || !full_object_id(&commit.tree, len)
            || commit.tree != round.tree
            || (round.start_tree == round.tree && round.merge_parent.is_none())
        {
            bail!("observed commit does not match its planned round");
        }
        let mut expected_parents = vec![parent];
        if let Some(merge_parent) = round.merge_parent.as_deref() {
            if round.source_round != 1 || !full_object_id(merge_parent, len)
                || merge_parent == plan.base_commit || merge_parent == parent {
                bail!("invalid planned merge parent");
            }
            expected_parents.push(merge_parent);
        }
        if !commit.parents.iter().map(String::as_str).eq(expected_parents) {
            bail!("observed commit parents do not match the plan");
        }
        parent = &commit.commit;
        tree = &commit.tree;
        previous_round = Some((round.number, round.source_round));
    }
    if parent != reviewed_commit || tree != reviewed_tree {
        bail!("observed plan does not end at the reviewed boundary");
    }
    Ok(())
}

#[cfg(test)]
mod observed_plan_tests {
    use super::*;

    #[test]
    fn verifies_exact_reviewed_history_without_accessing_a_worktree() {
        let base = "a".repeat(40);
        let start = "b".repeat(40);
        let end = "c".repeat(40);
        let head = "d".repeat(40);
        let plan = CommitPlan {
            epoch: 1,
            base_commit: base.clone(),
            rounds: vec![RoundBoundary {
                number: 1,
                source_round: 1,
                start_tree: start.clone(),
                tree: end.clone(),
                merge_parent: None,
            }],
        };
        let mut commits = vec![ObservedPlanCommit {
            commit: head.clone(),
            tree: end.clone(),
            parents: vec![base.clone()],
        }];
        assert!(verify_observed_plan(&plan, &start, &commits, &head, &end).is_ok());
        assert!(verify_observed_plan(&plan, &start, &commits, &base, &end).is_err());
        assert!(verify_observed_plan(&plan, &start, &commits, &head, &start).is_err());
        commits[0].parents.push(base);
        assert!(verify_observed_plan(&plan, &start, &commits, &head, &end).is_err());
        commits[0].parents.clear();
        assert!(verify_observed_plan(&plan, &start, &commits, &head, &end).is_err());
    }

    #[test]
    fn integration_requires_matching_heads_ordered_parents_and_distinct_trees() {
        let mut observed = ObservedIntegration {
            reviewed_commit: "a".repeat(40),
            reviewed_tree: "b".repeat(40),
            default_commit: "c".repeat(40),
            default_tree: "d".repeat(40),
            sibling: None,
            local_head: "e".repeat(40),
            source_head: "e".repeat(40),
            integrated_tree: "f".repeat(40),
            parents: vec!["a".repeat(40), "c".repeat(40)],
        };
        assert!(verify_observed_integration(&observed).is_ok());
        let mut sibling = observed.clone();
        sibling.parents[1] = "1".repeat(40);
        assert!(verify_observed_integration(&sibling).is_err());
        sibling.sibling = Some(("1".repeat(40), "2".repeat(40)));
        assert!(verify_observed_integration(&sibling).is_ok());
        sibling.parents.reverse();
        assert!(verify_observed_integration(&sibling).is_err());
        observed.parents.reverse();
        assert!(verify_observed_integration(&observed).is_err());
        observed.parents.reverse();
        observed.parents.push("a".repeat(40));
        assert!(verify_observed_integration(&observed).is_err());
        observed.parents.pop();
        observed.source_head = "a".repeat(40);
        assert!(verify_observed_integration(&observed).is_err());
        observed.source_head = observed.local_head.clone();
        observed.integrated_tree = observed.default_tree.clone();
        assert!(verify_observed_integration(&observed).is_err());
        observed.integrated_tree = observed.reviewed_tree.clone();
        assert!(verify_observed_integration(&observed).is_err());
        observed.integrated_tree = "f".repeat(39);
        assert!(verify_observed_integration(&observed).is_err());
    }
}

pub fn refs(dir: &Path, root: &str) -> Result<Vec<String>> {
    let names = git(dir, None, &["for-each-ref", "--format=%(refname)", root])?;
    Ok(names.lines().map(str::to_owned).collect())
}

pub fn target(dir: &Path, name: &str) -> Result<Option<String>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--verify", "--quiet", name])
        .output()
        .context("running git")?;
    if output.status.success() {
        return Ok(Some(
            String::from_utf8_lossy(&output.stdout).trim().to_owned(),
        ));
    }
    if output.status.code() == Some(1) {
        return Ok(None);
    }
    bail!(
        "git rev-parse --verify {name} failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
}

pub fn head_commit(dir: &Path) -> Result<String> {
    git(dir, None, &["rev-parse", "--verify", "HEAD"])
        .context("the task branch has no commit to use as a plan base")
}

pub fn commit_tree(dir: &Path, commit: &str) -> Result<String> {
    git(
        dir,
        None,
        &["rev-parse", "--verify", &format!("{commit}^{{tree}}")],
    )
}

pub fn epochs(dir: &Path, key: &str) -> Result<Vec<i64>> {
    let root = format!("{}epochs/", plan_prefix(key));
    let mut values = refs(dir, &root)?
        .iter()
        .filter_map(|name| {
            name.strip_prefix(&root)?
                .split('/')
                .next()?
                .parse::<i64>()
                .ok()
        })
        .collect::<Vec<_>>();
    values.sort_unstable();
    values.dedup();
    Ok(values)
}

/// A fresh review can reopen the exact last committed tree before requesting
/// a correction. Record that unchanged starting round without planning another
/// commit. A matching tree alone does not establish the previous commit.
pub fn repeats_recorded_commit(
    dir: &Path,
    key: &str,
    epoch: i64,
    round: &RoundRefs,
    base: &str,
    snapshot: &str,
) -> Result<bool> {
    if epoch <= 1 || round.source_round != 1 || round.merge_parent.is_some() {
        return Ok(false);
    }
    let prior = epoch_rounds(dir, key, epoch - 1)?;
    let Some((number, last)) = prior.last_key_value() else {
        return Ok(false);
    };
    if number.checked_add(1) != Some(round.number)
        || last.end.as_deref() != Some(snapshot)
        || commit_tree(dir, base)? != snapshot
    {
        return Ok(false);
    }
    let receipt = format!("{}commits/{number:06}", epoch_prefix(key, epoch - 1));
    Ok(target(dir, &receipt)?.as_deref() == Some(base))
}

pub fn epoch_rounds(dir: &Path, key: &str, epoch: i64) -> Result<BTreeMap<i64, RoundRefs>> {
    let root = format!("{}rounds/", epoch_prefix(key, epoch));
    let mut rounds = BTreeMap::new();
    for name in refs(dir, &root)? {
        let Some(rest) = name.strip_prefix(&root) else {
            continue;
        };
        let mut parts = rest.split('/');
        let Some(label) = parts.next() else { continue };
        let Some(field) = parts.next() else { continue };
        let Some((number, source_round)) = label.split_once('-') else {
            continue;
        };
        let (Ok(number), Ok(source_round)) = (number.parse::<i64>(), source_round.parse::<i64>())
        else {
            continue;
        };
        let entry = rounds.entry(number).or_insert(RoundRefs {
            number,
            source_round,
            start: None,
            end: None,
            merge_parent: None,
        });
        if entry.source_round != source_round {
            bail!("commit plan epoch {epoch} has ambiguous round {number} metadata");
        }
        match field {
            "start" => entry.start = target(dir, &name)?,
            "end" => entry.end = target(dir, &name)?,
            "merge-parent" => entry.merge_parent = target(dir, &name)?,
            _ => {}
        }
    }
    Ok(rounds)
}

pub fn epoch_base(dir: &Path, key: &str, epoch: i64) -> Result<String> {
    target(dir, &format!("{}base", epoch_prefix(key, epoch)))?
        .ok_or_else(|| anyhow::anyhow!("commit plan epoch {epoch} has no base commit"))
}

/// The complete ordered plan in the newest epoch. Published history before `base_commit` remains
/// its parent; each returned tree is the exact tree for one separate commit.
pub fn commit_plan(dir: &Path, key: &str) -> Result<CommitPlan> {
    read_commit_plan(dir, key, true)
}

/// Read a complete saved plan for an executor resuming a possibly committed prefix.
/// Callers must validate that prefix's trees and sole parents before appending any commit.
pub fn resumable_plan(dir: &Path, key: &str) -> Result<CommitPlan> {
    read_commit_plan(dir, key, false)
}

fn read_commit_plan(dir: &Path, key: &str, require_base_head: bool) -> Result<CommitPlan> {
    let epoch = epochs(dir, key)?.last().copied().ok_or_else(|| {
        anyhow::anyhow!(
            "{key} has no commit plan; start a coding round and save each verified boundary"
        )
    })?;
    let base = epoch_base(dir, key, epoch)?;
    let base_tree = commit_tree(dir, &base)?;
    if require_base_head && head_commit(dir)? != base {
        bail!(
            "task branch HEAD differs from the commit plan base; refusing to rewrite or reuse history"
        );
    }
    let rounds = epoch_rounds(dir, key, epoch)?;
    if rounds.is_empty() {
        bail!("commit plan has no round boundaries");
    }
    let mut output = Vec::new();
    let mut expected_start = base_tree;
    let mut expected_number = *rounds.keys().next().expect("nonempty");
    let mut expected_source = rounds.values().next().expect("nonempty").source_round;
    for round in rounds.values() {
        if round.number != expected_number || round.source_round != expected_source {
            bail!(
                "commit plan has a missing or ambiguous boundary before round {}",
                round.number
            );
        }
        let start = round.start.as_deref().ok_or_else(|| {
            anyhow::anyhow!("commit plan round {} has no start boundary", round.number)
        })?;
        if start != expected_start {
            bail!(
                "commit plan round {} does not start at the previous boundary",
                round.number
            );
        }
        let end = round.end.as_deref().ok_or_else(|| {
            anyhow::anyhow!(
                "commit plan round {} has no verified end boundary",
                round.number
            )
        })?;
        if end != start || round.merge_parent.is_some() {
            if let Some(parent) = &round.merge_parent {
                if round.source_round != 1 || parent == &base
                    || git(dir, None, &["cat-file", "-t", parent])? != "commit"
                {
                    bail!("invalid saved merge parent for round {}", round.number);
                }
            }
            output.push(RoundBoundary {
                number: round.number,
                source_round: round.source_round,
                start_tree: start.to_owned(),
                tree: end.to_owned(),
                merge_parent: round.merge_parent.clone(),
            });
        }
        expected_start = end.to_owned();
        expected_number += 1;
        expected_source += 1;
    }
    let current_tree = tree(dir)?;
    if current_tree != expected_start {
        bail!(
            "worktree contents differ from the last verified boundary; save a new verified round before committing"
        );
    }
    Ok(CommitPlan {
        epoch,
        base_commit: base,
        rounds: output,
    })
}

/// Verify that every changed round in the newest epoch has exactly one matching commit.
/// The ordinary planning path stays strict about HEAD being at the pre-commit base.
pub fn verify_committed_plan(dir: &Path, key: &str) -> Result<(CommitPlan, Vec<VerifiedCommit>)> {
    let plan = read_commit_plan(dir, key, false)?;
    let head = head_commit(dir)?;
    if plan.rounds.is_empty() {
        if head != plan.base_commit { bail!("unchanged plan has an unexpected branch HEAD"); }
        return Ok((plan, Vec::new()));
    }
    let output = git(dir, None, &["rev-list", "--reverse", "--first-parent", &format!("{}..{}", plan.base_commit, head)])?;
    let commits: Vec<&str> = output.lines().filter(|line| !line.is_empty()).collect();
    if commits.len() != plan.rounds.len() {
        bail!("branch does not contain exactly one commit for each planned round");
    }
    let mut parent = plan.base_commit.as_str();
    let mut verified = Vec::new();
    for (id, round) in commits.into_iter().zip(&plan.rounds) {
        let parents = git(dir, None, &["rev-list", "--parents", "-n", "1", id])?;
        let parts: Vec<&str> = parents.split_whitespace().collect();
        if !parts.iter().copied().eq([id, parent].into_iter().chain(round.merge_parent.as_deref()))
            || commit_tree(dir, id)? != round.tree {
            bail!("commit for round {} does not match its planned tree and parent", round.number);
        }
        verified.push(VerifiedCommit { number: round.number, source_round: round.source_round,
            commit: id.to_string(), tree: round.tree.clone() });
        parent = id;
    }
    if parent != head { bail!("branch HEAD does not match the verified commits"); }
    Ok((plan, verified))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    struct Repo(PathBuf);

    impl Repo {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "jgt-core-plan-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).unwrap();
            let repo = Self(path);
            repo.run(&["init", "-q"]);
            std::fs::write(repo.0.join("file"), "base").unwrap();
            repo.run(&["add", "file"]);
            repo.run(&[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-qm",
                "base",
            ]);
            let head = repo.run(&["rev-parse", "HEAD"]);
            repo.run(&[
                "update-ref",
                "refs/jgt/jgt-7/commit-plan/epochs/000001/base",
                &head,
            ]);
            repo
        }

        fn run(&self, args: &[&str]) -> String {
            git(&self.0, None, args).unwrap()
        }

        fn boundary(&self, round: i64, field: &str, value: &str) {
            let name = format!(
                "refs/jgt/jgt-7/commit-plan/epochs/000001/rounds/{round:06}-{round:06}/{field}"
            );
            self.run(&["update-ref", &name, value]);
        }
    }

    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn verifies_two_distinct_commits_in_round_order() {
        let repo = Repo::new();
        let start = tree(&repo.0).unwrap();
        repo.boundary(1, "start", &start);
        std::fs::write(repo.0.join("file"), "first").unwrap();
        let first = tree(&repo.0).unwrap();
        repo.boundary(1, "end", &first);
        repo.run(&["add", "file"]);
        repo.run(&["-c", "user.name=test", "-c", "user.email=test@example.com", "commit", "-qm", "round 1"]);
        repo.boundary(2, "start", &first);
        std::fs::write(repo.0.join("file"), "second").unwrap();
        let second = tree(&repo.0).unwrap();
        repo.boundary(2, "end", &second);
        repo.run(&["add", "file"]);
        repo.run(&["-c", "user.name=test", "-c", "user.email=test@example.com", "commit", "-qm", "round 2"]);
        let (_, commits) = verify_committed_plan(&repo.0, "JGT-7").unwrap();
        assert_eq!(commits.iter().map(|c| (c.number, c.tree.as_str())).collect::<Vec<_>>(), vec![(1, first.as_str()), (2, second.as_str())]);
    }

    #[test]
    fn verifies_already_committed_round_and_rejects_unreviewed_changes() {
        let repo = Repo::new();
        let base = head_commit(&repo.0).unwrap();
        let start = tree(&repo.0).unwrap();
        repo.boundary(1, "start", &start);
        std::fs::write(repo.0.join("file"), "reviewed").unwrap();
        let reviewed = tree(&repo.0).unwrap();
        repo.boundary(1, "end", &reviewed);
        assert!(verify_committed_plan(&repo.0, "JGT-7").is_err());
        repo.run(&["add", "file"]);
        repo.run(&["-c", "user.name=test", "-c", "user.email=test@example.com", "commit", "-qm", "reviewed"]);
        let head = head_commit(&repo.0).unwrap();
        assert!(commit_plan(&repo.0, "JGT-7").is_err(), "pre-commit plan must remain strict");
        let (plan, commits) = verify_committed_plan(&repo.0, "JGT-7").unwrap();
        assert_eq!(plan.base_commit, base);
        assert_eq!(commits[0].commit, head);
        assert_eq!(commits[0].tree, reviewed);
        std::fs::write(repo.0.join("unreviewed"), "new file").unwrap();
        assert!(verify_committed_plan(&repo.0, "JGT-7").is_err());
        std::fs::remove_file(repo.0.join("unreviewed")).unwrap();
        repo.run(&["-c", "user.name=test", "-c", "user.email=test@example.com", "commit", "--allow-empty", "-qm", "unreviewed"]);
        assert!(verify_committed_plan(&repo.0, "JGT-7").is_err());
    }

    #[test]
    fn plan_checks_unstaged_and_untracked_files_without_requiring_team_directory() {
        let repo = Repo::new();
        std::fs::write(repo.0.join(".git/info/exclude"), ".team/\n").unwrap();
        assert!(!repo.0.join(".team").exists());
        assert!(Command::new("git").arg("-C").arg(&repo.0).args([
            "check-ignore", "-q", "--no-index", "--", ".team/.jgt-ignore-probe"
        ]).status().unwrap().success());
        let base = tree(&repo.0).unwrap();
        repo.boundary(1, "start", &base);
        std::fs::write(repo.0.join("file"), "changed but unstaged").unwrap();
        std::fs::write(repo.0.join("new-file"), "untracked").unwrap();
        let reviewed = tree(&repo.0).unwrap();
        repo.boundary(1, "end", &reviewed);
        assert_eq!(repo.run(&["write-tree"]), base, "ordinary index still points at HEAD");
        assert_eq!(commit_plan(&repo.0, "JGT-7").unwrap().rounds[0].tree, reviewed);
        assert_eq!(repo.run(&["diff", "--cached", "--name-only"]), "");
        std::fs::write(repo.0.join("new-file"), "changed after review").unwrap();
        assert!(commit_plan(&repo.0, "JGT-7").is_err());
    }

    #[test]
    fn validates_changed_and_empty_rounds() {
        let repo = Repo::new();
        let base = tree(&repo.0).unwrap();
        repo.boundary(1, "start", &base);
        repo.boundary(1, "end", &base);
        assert!(commit_plan(&repo.0, "JGT-7").unwrap().rounds.is_empty());
        assert!(verify_committed_plan(&repo.0, "JGT-7").unwrap().1.is_empty());
        repo.boundary(2, "start", &base);
        std::fs::write(repo.0.join("file"), "changed").unwrap();
        let changed = tree(&repo.0).unwrap();
        repo.boundary(2, "end", &changed);
        let plan = commit_plan(&repo.0, "JGT-7").unwrap();
        assert_eq!(plan.rounds.len(), 1);
        assert_eq!(plan.rounds[0].number, 2);
        assert_eq!(plan.rounds[0].start_tree, base);
        assert_eq!(plan.rounds[0].tree, changed);
    }

    #[test]
    fn rejects_missing_boundaries() {
        let repo = Repo::new();
        let base = tree(&repo.0).unwrap();
        repo.boundary(1, "start", &base);
        assert!(
            commit_plan(&repo.0, "JGT-7")
                .unwrap_err()
                .to_string()
                .contains("no verified end boundary")
        );
        repo.boundary(1, "end", &base);
        repo.boundary(2, "end", &base);
        assert!(
            commit_plan(&repo.0, "JGT-7")
                .unwrap_err()
                .to_string()
                .contains("no start boundary")
        );
    }

    #[test]
    fn rejects_stale_head() {
        let repo = Repo::new();
        let base = tree(&repo.0).unwrap();
        repo.boundary(1, "start", &base);
        repo.boundary(1, "end", &base);
        repo.run(&[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--allow-empty",
            "-qm",
            "later",
        ]);
        assert!(
            commit_plan(&repo.0, "JGT-7")
                .unwrap_err()
                .to_string()
                .contains("HEAD differs")
        );
    }
}
