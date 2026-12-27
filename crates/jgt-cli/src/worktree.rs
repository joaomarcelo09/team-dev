//! Git worktrees for coders: each coder works in `.team/worktrees/<name>` on a task branch,
//! so nothing reaches the main worktree until the user agrees and the git-coder merges it.

use anyhow::{Context, Result, bail};
use std::{
    path::{Path, PathBuf},
    process::Command,
};

/// Branch prefix for worktree branches.
pub const BRANCH_PREFIX: &str = "jgt/";

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output().context("running git")?;
    if !out.status.success() {
        bail!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The top folder of the git repository holding `dir`, if any.
pub fn repo_root(dir: &Path) -> Option<PathBuf> {
    git(dir, &["rev-parse", "--show-toplevel"]).ok().map(PathBuf::from)
}

pub(crate) fn origin_default_branch(dir: &Path) -> Result<String> {
    let upstream = git(dir, &["symbolic-ref", "refs/remotes/origin/HEAD"])?;
    upstream.strip_prefix("refs/remotes/origin/")
        .filter(|branch| !branch.is_empty())
        .map(str::to_owned)
        .context("origin HEAD does not point to an origin branch")
}

/// Start a fresh task on the fetched default commit if it can fast-forward the local default.
fn fetched_task_base(root: &Path) -> Option<String> {
    let default = origin_default_branch(root).ok()?;
    let checkout = git(root, &["symbolic-ref", "--quiet", "HEAD"]).ok()?;
    if checkout != format!("refs/heads/{default}") {
        return None;
    }
    let upstream = git(root, &[
        "rev-parse", "--verify", &format!("refs/remotes/origin/{default}^{{commit}}"),
    ]).ok()?;
    git(root, &["merge-base", "--is-ancestor", &checkout, &upstream]).ok()?;
    Some(upstream)
}

/// Protects runtime files and local credentials through the repository's untracked exclude file.
pub fn exclude_team_files(root: &Path) -> Result<()> {
    let common = PathBuf::from(git(root, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?);
    let file = common.join("info").join("exclude");
    let current = std::fs::read_to_string(&file).unwrap_or_default();
    let team_ignored = current.lines().any(|line| line.trim() == ".team/");
    let env_ignored = git(root, &["check-ignore", "-q", "--no-index", "--", ".env"]).is_ok();
    if team_ignored && env_ignored {
        return Ok(());
    }
    std::fs::create_dir_all(file.parent().unwrap_or(&common))?;
    let sep = if current.is_empty() || current.ends_with('\n') { "" } else { "\n" };
    let mut updated = format!("{current}{sep}# jg-team-dev: runtime files and local credentials\n");
    if !team_ignored {
        updated.push_str(".team/\n");
    }
    if !env_ignored {
        updated.push_str("/.env\n");
    }
    std::fs::write(&file, updated)?;
    Ok(())
}

/// Worktree names become folder and branch names: keep them simple.
pub fn check_name(name: &str) -> Result<()> {
    jgt_core::team::check_worktree_name(name).map_err(anyhow::Error::msg)
}

/// The direct child folders of `dir` that are git repositories, sorted by name (hidden folders
/// and symlinks skipped).
pub fn child_repos(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut repos: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()) && !e.file_name().to_string_lossy().starts_with('.'))
        .map(|e| e.path())
        .filter(|p| p.join(".git").exists())
        .collect();
    repos.sort();
    repos
}

/// `.team/worktrees/<name>` in the repository holding `dir`, created from HEAD on branch
/// `jgt/<name>` when it does not exist yet. Returns its path.
///
/// When `dir` is not in a repository but holds repositories (a multi-repo team folder), each
/// child repository `<repo>` gets its worktree at `dir/.team/worktrees/<name>/<repo>` and the
/// folder holding them is returned.
pub fn ensure(dir: &Path, name: &str) -> Result<PathBuf> {
    check_name(name)?;
    let Some(root) = repo_root(dir) else {
        let repos = child_repos(dir);
        if repos.is_empty() {
            bail!("--worktree needs a git repository (or a folder whose subfolders are git repositories)");
        }
        let base = dir.join(".team").join("worktrees").join(name);
        for repo in &repos {
            let repo_name = repo.file_name().context("repository folder name")?;
            ensure_at(repo, name, &base.join(repo_name))?;
        }
        return Ok(base);
    };
    ensure_at(&root, name, &root.join(".team").join("worktrees").join(name))
}

/// Create or reuse a Board task worktree with its durable branch identity.
pub fn ensure_task(dir: &Path, name: &str, task: &jgt_core::Task, configured: &str) -> Result<PathBuf> {
    check_name(name)?;
    let root = repo_root(dir);
    let workspace = root.clone().unwrap_or_else(|| dir.to_path_buf());
    let repos = root.map(|r| vec![r]).unwrap_or_else(|| child_repos(dir));
    if repos.is_empty() { bail!("--worktree needs a git repository"); }
    let base = workspace.join(".team/worktrees").join(name);
    for repo in repos {
        let path = if repo == workspace { base.clone() } else { base.join(repo.file_name().context("repository folder name")?) };
        let existed = path.join(".git").exists();
        let stored = jgt_core::task_branch::stored(&workspace, &repo, name, task.branch_owner()).map_err(anyhow::Error::msg)?;
        let branch = stored.as_deref().unwrap_or(configured);
        if !existed {
            let base_commit = fetched_task_base(&repo);
            ensure_at_branch(&repo, &path, branch, base_commit.as_deref().unwrap_or("HEAD"), stored.is_some())?;
        } else {
            exclude_team_files(&repo)?;
        }
        if existed && stored.is_none() && task.worktree.is_none() && name != task.key.to_lowercase() {
            bail!("cannot adopt an unbound worktree for this task");
        }
        let legacy = format!("{BRANCH_PREFIX}{name}");
        let adopt = if existed { Some(legacy.as_str()) } else { Some(branch) };
        jgt_core::task_branch::resolve(&workspace, &repo, &path, name, task.branch_owner(), adopt).map_err(anyhow::Error::msg)?;
    }
    Ok(base)
}

/// The worktree of the repository `root` at `path`, on branch `jgt/<name>`.
fn ensure_at(root: &Path, name: &str, path: &Path) -> Result<PathBuf> {
    let branch = format!("{BRANCH_PREFIX}{name}");
    ensure_at_branch(root, path, &branch, "HEAD", true)
}

fn ensure_at_branch(root: &Path, path: &Path, branch: &str, start: &str, reuse_branch: bool) -> Result<PathBuf> {
    exclude_team_files(root)?;
    let path = path.to_path_buf();
    if path.join(".git").exists() {
        return Ok(path);
    }
    let path_str = path.to_string_lossy().into_owned();
    let reference = format!("refs/heads/{branch}");
    let branch_exists = git(root, &["rev-parse", "--verify", "--quiet", &reference]).is_ok();
    let created_at = if branch_exists {
        if !reuse_branch {
            bail!("task branch already exists without a trusted identity");
        }
        None
    } else {
        let commit = git(root, &["rev-parse", "--verify", &format!("{start}^{{commit}}")])?;
        // Create the ref separately so only the caller that reserved it may undo it.
        git(root, &["branch", "--", branch, &commit])?;
        Some(commit)
    };
    if let Err(error) = git(root, &["worktree", "add", "--", &path_str, branch]) {
        if let Some(commit) = created_at
            && !path.join(".git").exists()
            && git(root, &["worktree", "list", "--porcelain", "-z"]).is_ok_and(|list| {
                !list.split('\0').any(|entry| entry.strip_prefix("branch ") == Some(reference.as_str()))
            })
        {
            // A checkout error can leave the new ref behind. Compare the tip before removing it.
            if let Err(cleanup) = git(root, &["update-ref", "-d", &reference, &commit]) {
                return Err(error.context(format!("could not release the unused task branch: {cleanup}")));
            }
        }
        return Err(error);
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(name: &str) -> PathBuf {
        init_repo(std::env::temp_dir().join(format!("jgt-wt-{name}-{}", std::process::id())))
    }

    fn init_repo(dir: PathBuf) -> PathBuf {
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for args in [
            vec!["init", "-q", "-b", "main"],
            vec!["config", "user.email", "test@example.com"],
            vec!["config", "user.name", "Test"],
        ] {
            git(&dir, &args).unwrap();
        }
        std::fs::write(dir.join("a.txt"), "hello\n").unwrap();
        git(&dir, &["add", "a.txt"]).unwrap();
        git(&dir, &["commit", "-q", "-m", "init"]).unwrap();
        dir
    }

    #[test]
    fn task_branches_survive_settings_changes_and_reject_switches() {
        let dir = repo("task-identity");
        let task = jgt_core::Task::new(dir.to_str().unwrap(), 7, "title", jgt_core::TaskStatus::Working);
        let wt = ensure_task(&dir, "jgt-7", &task, "feature/jgt-7").unwrap();
        assert_eq!(git(&wt, &["branch", "--show-current"]).unwrap(), "feature/jgt-7");
        assert_eq!(ensure_task(&dir, "jgt-7", &task, "changed/jgt-7").unwrap(), wt);
        let other = jgt_core::Task::new(dir.to_str().unwrap(), 8, "other", jgt_core::TaskStatus::Working);
        assert!(ensure_task(&dir, "jgt-7", &other, "changed/jgt-7").is_err());
        git(&wt, &["checkout", "-qb", "wrong"]).unwrap();
        assert!(ensure_task(&dir, "jgt-7", &task, "changed/jgt-7").is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn failed_task_checkout_can_retry_without_an_unbound_branch() {
        let dir = repo("retry-checkout");
        std::fs::write(dir.join(".gitattributes"), "asset.bin filter=fixture\n").unwrap();
        std::fs::write(dir.join("asset.bin"), "fixture").unwrap();
        git(&dir, &["add", ".gitattributes", "asset.bin"]).unwrap();
        git(&dir, &["commit", "-qm", "asset"]).unwrap();
        git(&dir, &["config", "filter.fixture.clean", "cat"]).unwrap();
        git(&dir, &["config", "filter.fixture.smudge", "false"]).unwrap();
        git(&dir, &["config", "filter.fixture.required", "true"]).unwrap();

        let task = jgt_core::Task::new(dir.to_str().unwrap(), 7, "retry checkout", jgt_core::TaskStatus::Working);
        let branch = "feature/jgt-7";
        let error = ensure_task(&dir, "jgt-7", &task, branch).unwrap_err();
        assert!(error.to_string().contains("smudge filter fixture failed"), "{error}");
        assert!(!dir.join(".team/worktrees/jgt-7").exists());
        assert!(git(&dir, &["rev-parse", "--verify", "refs/heads/feature/jgt-7"]).is_err());

        git(&dir, &["config", "filter.fixture.smudge", "cat"]).unwrap();
        let worktree = ensure_task(&dir, "jgt-7", &task, branch).unwrap();
        assert_eq!(git(&worktree, &["branch", "--show-current"]).unwrap(), branch);
        assert_eq!(std::fs::read_to_string(worktree.join("asset.bin")).unwrap(), "fixture");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn new_default_branch_tasks_use_the_fetched_base_without_updating_local_branches() {
        let dir = repo("fetched-task-base");
        let local = git(&dir, &["rev-parse", "HEAD"]).unwrap();
        let task = |number| jgt_core::Task::new(dir.to_str().unwrap(), number, "title", jgt_core::TaskStatus::Working);
        let existing_task = task(7);
        let existing = ensure_task(&dir, "jgt-7", &existing_task, "jgt/jgt-7").unwrap();

        git(&dir, &["checkout", "--detach", &local]).unwrap();
        git(&dir, &["commit", "--allow-empty", "-qm", "merged upstream"]).unwrap();
        let fetched = git(&dir, &["rev-parse", "HEAD"]).unwrap();
        git(&dir, &["update-ref", "refs/remotes/origin/main", &fetched]).unwrap();
        git(&dir, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"]).unwrap();
        git(&dir, &["checkout", "main"]).unwrap();

        let fresh = ensure_task(&dir, "jgt-8", &task(8), "jgt/jgt-8").unwrap();
        assert_eq!(git(&fresh, &["rev-parse", "HEAD"]).unwrap(), fetched);
        assert_eq!(git(&dir, &["rev-parse", "HEAD"]).unwrap(), local);
        assert_eq!(ensure_task(&dir, "jgt-7", &existing_task, "jgt/jgt-7").unwrap(), existing);
        assert_eq!(git(&existing, &["rev-parse", "HEAD"]).unwrap(), local);
        assert_eq!(git(&ensure(&dir, "manual").unwrap(), &["rev-parse", "HEAD"]).unwrap(), local);

        git(&dir, &["checkout", "-qb", "feature"]).unwrap();
        let feature = ensure_task(&dir, "jgt-9", &task(9), "jgt/jgt-9").unwrap();
        assert_eq!(git(&feature, &["rev-parse", "HEAD"]).unwrap(), local);

        git(&dir, &["checkout", "main"]).unwrap();
        git(&dir, &["commit", "--allow-empty", "-qm", "local divergent work"]).unwrap();
        let divergent = git(&dir, &["rev-parse", "HEAD"]).unwrap();
        let task = ensure_task(&dir, "jgt-10", &task(10), "jgt/jgt-10").unwrap();
        assert_eq!(git(&task, &["rev-parse", "HEAD"]).unwrap(), divergent);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_legacy_existing_worktrees_are_adopted() {
        let dir = repo("task-legacy");
        let task = jgt_core::Task::new(dir.to_str().unwrap(), 7, "title", jgt_core::TaskStatus::Working);
        let wt = ensure(&dir, "jgt-7").unwrap();
        assert_eq!(ensure_task(&dir, "jgt-7", &task, "feature/jgt-7").unwrap(), wt);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn multi_repo_task_branches_are_bound_independently() {
        let dir = std::env::temp_dir().join(format!("jgt-wt-task-multi-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        init_repo(dir.join("api"));
        init_repo(dir.join("web"));
        let task = jgt_core::Task::new(dir.to_str().unwrap(), 7, "title", jgt_core::TaskStatus::Working);
        let wt = ensure_task(&dir, "jgt-7", &task, "feature/jgt-7").unwrap();
        assert_eq!(ensure_task(&dir, "jgt-7", &task, "changed/jgt-7").unwrap(), wt);
        git(&wt.join("api"), &["checkout", "-qb", "wrong"]).unwrap();
        assert!(ensure_task(&dir, "jgt-7", &task, "changed/jgt-7").is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn names_are_checked() {
        assert!(check_name("fix-navbar_2").is_ok());
        for bad in ["", "Fix", "a/b", "../x", "-x", "a b"] {
            assert!(check_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn worktrees_are_created_once_and_excluded() {
        let dir = repo("create");
        let wt = ensure(&dir, "fix-a").unwrap();
        assert_eq!(wt, dir.canonicalize().unwrap().join(".team/worktrees/fix-a"));
        assert_eq!(std::fs::read_to_string(wt.join("a.txt")).unwrap(), "hello\n");
        assert_eq!(git(&wt, &["branch", "--show-current"]).unwrap(), "jgt/fix-a");
        // A second call (say, for the reviewer) reuses it.
        assert_eq!(ensure(&dir, "fix-a").unwrap(), wt);
        // `.team/` never shows up in the main worktree's status.
        assert_eq!(git(&dir, &["status", "--porcelain"]).unwrap(), "");
        let exclude = std::fs::read_to_string(dir.join(".git/info/exclude")).unwrap();
        assert_eq!(exclude.matches(".team/").count(), 1);
        assert!(git(&wt, &["check-ignore", "-q", "--", ".env"]).is_ok());
        exclude_team_files(&dir).unwrap();
        let exclude = std::fs::read_to_string(dir.join(".git/info/exclude")).unwrap();
        assert_eq!(exclude.matches("\n.team/").count(), 1, "added only once");
        assert_eq!(exclude.matches("\n/.env\n").count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_existing_branch_is_checked_out_again() {
        let dir = repo("branch");
        let wt = ensure(&dir, "again").unwrap();
        git(&dir, &["worktree", "remove", &wt.to_string_lossy()]).unwrap();
        assert_eq!(ensure(&dir, "again").unwrap(), wt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn worktrees_need_a_repository() {
        let dir = std::env::temp_dir().join(format!("jgt-wt-norepo-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let err = ensure(&dir, "x").unwrap_err().to_string();
        assert!(err.contains("needs a git repository"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_folder_of_repositories_gets_one_worktree_per_repository() {
        let dir = std::env::temp_dir().join(format!("jgt-wt-multi-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("notes")).unwrap();
        let dir = dir.canonicalize().unwrap();
        let api = init_repo(dir.join("api"));
        let web = init_repo(dir.join("web"));
        let wt = ensure(&dir, "multi").unwrap();
        assert_eq!(wt, dir.join(".team/worktrees/multi"));
        for (repo, name) in [(&api, "api"), (&web, "web")] {
            let sub = wt.join(name);
            assert_eq!(std::fs::read_to_string(sub.join("a.txt")).unwrap(), "hello\n");
            assert_eq!(git(&sub, &["branch", "--show-current"]).unwrap(), "jgt/multi");
            assert_eq!(git(repo, &["branch", "--show-current"]).unwrap(), "main");
            assert_eq!(git(repo, &["status", "--porcelain"]).unwrap(), "", "{name}: the live checkout stays clean");
        }
        assert!(!wt.join("notes").exists(), "only repositories get worktrees");
        // A second call (say, for the reviewer) reuses them.
        assert_eq!(ensure(&dir, "multi").unwrap(), wt);
        assert_eq!(git(&api, &["worktree", "list", "--porcelain"]).unwrap().matches("worktree ").count(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
