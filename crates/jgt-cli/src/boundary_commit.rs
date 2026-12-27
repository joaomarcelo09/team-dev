//! Execute immutable review snapshots without letting hooks move the task branch.
use anyhow::{Context, Result, bail, ensure};
use jgt_core::{
    Session, Task, TaskEventKind, TaskStatus, TestStatus,
    api::*,
    commit_plan::*,
    config::{GitAuthor, TeamType},
};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    os::{fd::AsRawFd, unix::fs::DirBuilderExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const TRAILER: &str = "Co-authored-by: JG Factory <jgfactory@factory.com>";

#[derive(clap::Args)]
pub struct Args {
    #[arg(long)]
    task: String,
    /// One repository in the task worktree; invoke once per repository for multi-repo tasks.
    #[arg(long)]
    worktree: PathBuf,
    #[arg(long)]
    workspace: Option<PathBuf>,
    /// JSON object mapping each changed plan round number to its scoped semantic subject.
    #[arg(long)]
    subjects_file: PathBuf,
    /// Attest explicit commit authorization in the Coordinator brief when auto_commit is OFF.
    #[arg(long)]
    authorized: bool,
}

fn command(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir).args(args);
    // A caller's alternate repository/index must never redirect the operation or its hooks.
    for key in [
        "GIT_INDEX_FILE",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
    ] {
        cmd.env_remove(key);
    }
    cmd
}

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = command(dir, args)
        .output()
        .context("running boundary Git command")?;
    // Hooks and diffs can contain secrets: never forward their output on failure.
    ensure!(
        out.status.success(),
        "git {} failed; check repository configuration and hooks",
        args.first().unwrap_or(&"command")
    );
    Ok(String::from_utf8(out.stdout)?.trim_end().into())
}

fn subjects_valid(plan: &CommitPlan, subjects: &BTreeMap<i64, String>) -> Result<()> {
    ensure!(
        subjects.len() == plan.rounds.len(),
        "supply exactly one subject per changed plan round"
    );
    for round in &plan.rounds {
        let subject = subjects
            .get(&round.number)
            .context("missing round subject")?;
        let (prefix, description) = subject
            .split_once(": ")
            .context("subject must use type(scope): description")?;
        let (kind, scope) = prefix.split_once('(').context("subject requires a scope")?;
        ensure!(
            !kind.is_empty()
                && kind.bytes().all(|c| c.is_ascii_lowercase())
                && scope.ends_with(')')
                && scope.len() > 2
                && !description.trim().is_empty()
                && !subject.chars().any(char::is_control),
            "invalid scoped semantic subject"
        );
        if round.number > 1 {
            ensure!(
                description.starts_with(&format!("round {} - ", round.number)),
                "fix subject must identify round {}",
                round.number
            );
        }
    }
    Ok(())
}

pub(crate) fn forbidden(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    ((name == ".env" || name.starts_with(".env."))
        && ![".env.example", ".env.sample", ".env.template"].contains(&name.as_str()))
        || name.ends_with(".pem")
        || name.ends_with(".key")
        || name.ends_with(".p12")
        || name.starts_with("id_rsa")
        || name.starts_with("credentials")
        || path
            .split('/')
            .any(|part| matches!(part, ".aws" | ".azure" | ".gcloud"))
}

fn is_rust_usage_counter(path: &str, key: &str, value: &str) -> bool {
    let field = key.trim();
    if !path.ends_with(".rs") || !matches!(field, "tokens_in" | "tokens_out") {
        return false;
    }
    let Some((receiver, member)) = value.trim().trim_end_matches(',').split_once('.') else {
        return false;
    };
    member == field
        && receiver.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && receiver.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

fn is_source_member_reference(path: &str, value: &str) -> bool {
    let allows_dollar = match path.rsplit_once('.').map(|(_, extension)| extension) {
        Some("js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts") => true,
        Some("cs") => false,
        _ => return false,
    };
    let extra_identifier_byte = |byte| byte == b'_' || (allows_dollar && byte == b'$');
    let identifier = |name: &str| {
        let mut bytes = name.bytes();
        bytes.next().is_some_and(|first| first.is_ascii_alphabetic() || extra_identifier_byte(first))
            && bytes.all(|byte| byte.is_ascii_alphanumeric() || extra_identifier_byte(byte))
    };
    value.split_once('.').is_some_and(|(receiver, member)| identifier(receiver) && identifier(member))
}

fn secret_line(path: &str, line: &str) -> bool {
    let upper = line.to_ascii_uppercase();
    if upper.contains("-----BEGIN ") && upper.contains("PRIVATE KEY-----") {
        return true;
    }
    let assignment = line.split_once('=');
    let Some((key, value)) = assignment.or_else(|| line.split_once(':')) else {
        return false;
    };
    if assignment.is_none() && is_rust_usage_counter(path, key, value) {
        return false;
    }
    let key = key.to_ascii_uppercase();
    if !["API_KEY", "SECRET", "TOKEN", "PASSWORD"]
        .iter()
        .any(|word| key.contains(word))
    {
        return false;
    }
    let value = value.trim().trim_end_matches([',', ';']).trim_end();
    if is_source_member_reference(path, value) {
        return false;
    }
    let value = value.trim_matches(['\'', '"']);
    let lower = value.to_ascii_lowercase();
    if value.len() < 8
        || value.contains(char::is_whitespace)
        || value.starts_with(['$', '<', '{'])
        || [
            "example",
            "placeholder",
            "changeme",
            "your_",
            "your-",
            "dummy",
            "redacted",
            "process.env",
            "std::env",
            "os.environ",
            "getenv",
            "env(",
            "env!",
            "config.",
        ]
        .iter()
        .any(|part| lower.starts_with(part))
    {
        return false;
    }
    // Literal credential assignments, rather than variable references or documentation names.
    value
        .bytes()
        .all(|c| c.is_ascii_alphanumeric() || b"_-/+.=".contains(&c))
}

fn safety(dir: &Path, plan: &CommitPlan) -> Result<()> {
    git(
        dir,
        &[
            "check-ignore",
            "-q",
            "--no-index",
            "--",
            ".team/.jgt-ignore-probe",
        ],
    )
    .context(".team runtime files must be ignored")?;
    git(dir, &["check-ignore", "-q", "--", ".env"]).context(".env must be ignored")?;
    ensure!(
        git(
            dir,
            &["ls-files", "--others", "--exclude-standard", "--", ".team"]
        )?
        .is_empty(),
        "untracked .team runtime files"
    );
    git(
        dir,
        &[
            "diff",
            "--cached",
            "--quiet",
            &plan.base_commit,
            "--",
            ".team",
        ],
    )
    .context("staged .team files differ from the base")?;
    for round in &plan.rounds {
        git(
            dir,
            &[
                "diff",
                "--quiet",
                &plan.base_commit,
                &round.tree,
                "--",
                ".team",
            ],
        )
        .context("planned .team files differ from the base")?;
        let paths = git(
            dir,
            &[
                "diff",
                "--name-only",
                "-z",
                "--diff-filter=AM",
                &round.start_tree,
                &round.tree,
            ],
        )?;
        for path in paths.split('\0').filter(|s| !s.is_empty()) {
            ensure!(!forbidden(path), "forbidden sensitive file: {path}");
            let diff = git(
                dir,
                &[
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--unified=0",
                    &round.start_tree,
                    &round.tree,
                    "--",
                    path,
                ],
            )?;
            ensure!(
                !diff
                    .lines()
                    .filter_map(|l| l.strip_prefix('+'))
                    .filter(|l| !l.starts_with("++"))
                    .any(|line| secret_line(path, line)),
                "possible literal secret in file: {path}"
            );
        }
    }
    Ok(())
}

fn verify(
    dir: &Path,
    id: &str,
    parent: &str,
    round: &RoundBoundary,
    subject: &str,
    author: Option<&GitAuthor>,
) -> Result<()> {
    ensure!(
        git(dir, &["rev-list", "--parents", "-n", "1", id])?.split_whitespace()
            .eq([id, parent].into_iter().chain(round.merge_parent.as_deref()))
            && commit_tree(dir, id)? == round.tree,
        "round {} commit differs from saved tree or parent",
        round.number
    );
    ensure!(
        git(dir, &["show", "-s", "--format=%s", id])? == subject,
        "hook changed the planned subject"
    );
    let trailers = git(dir, &["show", "-s", "--format=%(trailers:only,unfold)", id])?;
    if let Some(author) = author {
        ensure!(
            git(dir, &["show", "-s", "--format=%an%n%ae", id])?
                == format!("{}\n{}", author.name, author.email),
            "commit author differs from configured identity"
        );
        ensure!(
            trailers
                .lines()
                .filter(|l| l.to_ascii_lowercase().starts_with("co-authored-by:"))
                .collect::<Vec<_>>()
                == [TRAILER],
            "required Factory trailer is missing, changed or duplicated"
        );
    } else {
        let identity = git(dir, &["var", "GIT_AUTHOR_IDENT"])?;
        let configured = identity
            .rsplit_once('>')
            .context("configured Git author")?
            .0;
        ensure!(
            git(dir, &["show", "-s", "--format=%an <%ae>", id])? == format!("{configured}>"),
            "commit author differs from configured Git identity"
        );
        ensure!(
            !trailers.to_ascii_lowercase().contains("co-authored-by:"),
            "default-team commit must have no attribution trailer"
        );
    }
    Ok(())
}

/// Persistent advisory lock serializes this executor; Git's own CAS detects external writers.
pub(crate) struct RepoLock(fs::File);
impl RepoLock {
    pub(crate) fn take(dir: &Path) -> Result<Self> {
        let common = PathBuf::from(git(
            dir,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?);
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(common.join("jgt-boundary.lock"))?;
        ensure!(
            unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0,
            "another snapshot or boundary commit command is running"
        );
        Ok(Self(file))
    }
}
impl Drop for RepoLock {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

struct Scratch {
    repo: PathBuf,
    path: PathBuf,
}
impl Scratch {
    fn new(dir: &Path, parent: &str) -> Result<Self> {
        let path = std::env::temp_dir().join(format!(
            "jgt-boundary-{}-{}",
            std::process::id(),
            chrono::Utc::now()
                .timestamp_nanos_opt()
                .context("temporary worktree ID")?
        ));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .context("creating private round worktree directory")?;
        let scratch = Self {
            repo: dir.into(),
            path,
        };
        git(
            dir,
            &[
                "worktree",
                "add",
                "--detach",
                "--quiet",
                scratch.path.to_str().context("temporary worktree path")?,
                parent,
            ],
        )?;
        // Linked worktrees do not inherit worktree-local hook, identity or signing settings.
        // Expand includes at their original location, and preserve those effective overrides.
        if git(
            dir,
            &["config", "--bool", "--get", "extensions.worktreeConfig"],
        )
        .ok()
        .as_deref()
            == Some("true")
        {
            let settings = git(
                dir,
                &["config", "--worktree", "--includes", "--null", "--list"],
            )?;
            let config_path = git(
                &scratch.path,
                &[
                    "rev-parse",
                    "--path-format=absolute",
                    "--git-path",
                    "config.worktree",
                ],
            )?;
            for setting in settings.split('\0').filter(|s| !s.is_empty()) {
                let (key, value) = setting.split_once('\n').unwrap_or((setting, "true"));
                if matches!(key, "core.bare" | "core.worktree")
                    || key.starts_with("include.")
                    || key.starts_with("includeif.")
                {
                    continue;
                }
                git(
                    &scratch.path,
                    &["config", "--file", &config_path, "--add", key, value],
                )?;
            }
        }
        Ok(scratch)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = git(
            &self.repo,
            &[
                "worktree",
                "remove",
                "--force",
                self.path.to_str().unwrap_or(""),
            ],
        );
        // The path was exclusively created by this guard, even when worktree add failed.
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[derive(Serialize)]
struct Output {
    task: String,
    branch: String,
    epoch: i64,
    head: String,
    tree: String,
    commits: Vec<String>,
}

fn stable(dir: &Path, key: &str, branch: &str, parent: &str, plan: &CommitPlan) -> Result<()> {
    ensure!(
        git(dir, &["symbolic-ref", "HEAD"])? == branch && head_commit(dir)? == parent,
        "task branch changed concurrently"
    );
    ensure!(
        resumable_plan(dir, key)? == *plan,
        "saved snapshot plan changed concurrently"
    );
    Ok(())
}

fn execute(
    dir: &Path,
    key: &str,
    branch: &str,
    subjects: &BTreeMap<i64, String>,
    author: Option<&GitAuthor>,
    source_round: i64,
) -> Result<Output> {
    for name in [
        "GIT_INDEX_FILE",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
    ] {
        ensure!(
            std::env::var_os(name).is_none(),
            "unset {name} before creating boundary commits"
        );
    }
    let _lock = RepoLock::take(dir)?;
    let plan = resumable_plan(dir, key)?;
    let saved_merge_parent = plan.rounds.iter().find_map(|round| round.merge_parent.as_deref());
    let merge_path = git(dir, &["rev-parse", "--path-format=absolute", "--git-path", "MERGE_HEAD"])?;
    let live_merge = match fs::read_to_string(&merge_path) {
        Ok(parent) => Some(parent.trim().to_owned()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    ensure!(live_merge.as_deref().is_none_or(|parent| Some(parent) == saved_merge_parent),
        "in-progress merge differs from the saved merge boundary");
    let saved_refs = refs(dir, &epoch_prefix(key, plan.epoch))?
        .into_iter()
        .filter(|name| !name.contains("/commits/"))
        .map(|name| {
            Ok((
                name.clone(),
                target(dir, &name)?.context("missing saved ref")?,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    let rounds = epoch_rounds(dir, key, plan.epoch)?;
    ensure!(
        rounds
            .values()
            .last()
            .is_some_and(|r| r.source_round == source_round),
        "saved snapshot does not match the current task cycle"
    );
    subjects_valid(&plan, subjects)?;
    safety(dir, &plan)?;
    if let Some(author) = author {
        ensure!(
            author.is_valid(),
            "configure independent_git_author name and email before committing"
        );
    }
    ensure!(
        git(dir, &["symbolic-ref", "HEAD"])? == branch,
        "worktree is not on the bound task branch"
    );
    let original_head = head_commit(dir)?;
    git(
        dir,
        &[
            "merge-base",
            "--is-ancestor",
            &plan.base_commit,
            &original_head,
        ],
    )
    .context("branch is unrelated to saved plan")?;
    let history = git(
        dir,
        &[
            "rev-list",
            "--reverse",
            "--first-parent",
            &format!("{}..{original_head}", plan.base_commit),
        ],
    )?;
    let mut commits: Vec<String> = history.lines().map(str::to_owned).collect();
    ensure!(
        commits.len() <= plan.rounds.len(),
        "branch contains extra commits outside the plan"
    );
    let mut parent = plan.base_commit.clone();
    for (id, round) in commits.iter().zip(&plan.rounds) {
        verify(dir, id, &parent, round, &subjects[&round.number], author)?;
        parent = id.clone();
    }
    // Hold the ordinary index lock so concurrent staging cannot be silently discarded at finish.
    let index = PathBuf::from(git(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
    )?);
    let index_lock = index.with_extension("lock");
    let mut locked_index = IndexLock::new(index_lock)?;
    for round in plan.rounds.iter().skip(commits.len()) {
        stable(dir, key, branch, &parent, &plan)?;
        let receipt = format!(
            "{}commits/{:06}",
            epoch_prefix(key, plan.epoch),
            round.number
        );
        let id = if let Some(id) = target(dir, &receipt)? {
            verify(dir, &id, &parent, round, &subjects[&round.number], author)?;
            id
        } else {
            let scratch = Scratch::new(dir, &parent)?;
            git(&scratch.path, &["read-tree", "--reset", "-u", &round.tree])?;
            if let Some(merge_parent) = &round.merge_parent {
                let git_dir = git(&scratch.path, &["rev-parse", "--absolute-git-dir"])?;
                fs::write(Path::new(&git_dir).join("MERGE_HEAD"), format!("{merge_parent}\n"))?;
                fs::write(Path::new(&git_dir).join("MERGE_MODE"), "no-ff")?;
            }
            let mut args = Vec::new();
            if let Some(author) = author {
                args.extend([
                    "-c".into(),
                    format!("user.name={}", author.name),
                    "-c".into(),
                    format!("user.email={}", author.email),
                ]);
            }
            args.extend([
                "commit".into(),
                "-m".into(),
                subjects[&round.number].clone(),
            ]);
            if let Some(author) = author {
                args.extend([
                    format!("--author={} <{}>", author.name, author.email),
                    "-m".into(),
                    TRAILER.into(),
                ]);
            }
            git(
                &scratch.path,
                &args.iter().map(String::as_str).collect::<Vec<_>>(),
            )?;
            let id = head_commit(&scratch.path)?;
            verify(dir, &id, &parent, round, &subjects[&round.number], author)?;
            // Hooks must not smuggle changed files into this or the next round.
            ensure!(
                tree(&scratch.path)? == round.tree,
                "hook changed the round worktree"
            );
            stable(dir, key, branch, &parent, &plan)?;
            let zero = "0".repeat(id.len());
            git(dir, &["update-ref", &receipt, &id, &zero])?;
            id
        };
        stable(dir, key, branch, &parent, &plan)?;
        // Verify immutable boundary refs in the same transaction as the branch compare-and-swap.
        let mut transaction = format!("start\nupdate {branch} {id} {parent}\n");
        for (name, oid) in &saved_refs {
            transaction.push_str(&format!("verify {name} {oid}\n"));
        }
        transaction.push_str("prepare\ncommit\n");
        let mut child = command(dir, &["update-ref", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        child
            .stdin
            .take()
            .context("Git transaction stdin")?
            .write_all(transaction.as_bytes())?;
        ensure!(
            child.wait()?.success(),
            "branch or snapshot changed concurrently; no branch advance performed"
        );
        parent = id.clone();
        commits.push(id);
    }
    stable(dir, key, branch, &parent, &plan)?;
    // Build an index in isolation, then atomically install it under Git's existing lock.
    let scratch = Scratch::new(dir, &parent)?;
    git(&scratch.path, &["read-tree", &parent])?;
    let final_index = git(
        &scratch.path,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
    )?;
    locked_index.file.write_all(&fs::read(final_index)?)?;
    locked_index.file.sync_all()?;
    stable(dir, key, branch, &parent, &plan)?;
    fs::rename(&locked_index.path, &index)?;
    locked_index.installed = true;
    let (_, verified) = verify_committed_plan(dir, key)?;
    ensure!(
        verified.iter().map(|v| &v.commit).eq(commits.iter()),
        "final committed chain changed"
    );
    if let Some(parent) = &live_merge {
        ensure!(fs::read_to_string(merge_path)?.trim() == parent,
            "merge state changed while committing");
        git(dir, &["merge", "--quit"])?;
    }
    Ok(Output {
        task: key.into(),
        branch: branch.into(),
        epoch: plan.epoch,
        tree: commit_tree(dir, &parent)?,
        head: parent,
        commits,
    })
}

struct IndexLock {
    path: PathBuf,
    file: fs::File,
    installed: bool,
}
impl IndexLock {
    fn new(path: PathBuf) -> Result<Self> {
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .context("task index is locked; another Git operation may be running")?;
        Ok(Self {
            path,
            file,
            installed: false,
        })
    }
}
impl Drop for IndexLock {
    fn drop(&mut self) {
        if !self.installed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn authorized(
    task: &Task,
    worker: &Session,
    parent: &Session,
    events: &TaskEventsResponse,
    policy: &SandboxGitPolicyResponse,
    explicit: bool,
) -> Result<()> {
    ensure!(
        !task.archived
            && matches!(
                task.status,
                TaskStatus::Review
                    | TaskStatus::ToCommit
                    | TaskStatus::ToPush
                    | TaskStatus::ToOpenPr
                    | TaskStatus::ToMerge
            ),
        "task is not in a committable state"
    );
    ensure!(
        worker.role.as_deref() == Some("git-coder")
            && worker.status.is_connected()
            && worker.parent_id.as_deref() == Some(parent.id.as_str())
            && parent.is_coordinator()
            && parent.status.is_connected()
            && task.current_worker.as_deref() == Some(worker.external_id.as_str()),
        "requires the task's active Git-coder and Coordinator"
    );
    let event = events.events.iter().rev().find(|e| {
        e.task_id == task.id
            && matches!(
                e.kind,
                TaskEventKind::WorkerStarted | TaskEventKind::WorkerFinished
            )
            && e.meta["worker"].as_str() == Some(worker.external_id.as_str())
    });
    ensure!(event.is_some_and(|e| e.kind == TaskEventKind::WorkerStarted && matches!(&e.actor, jgt_core::Actor::Coordinator { session } if session == &parent.id)), "Git-coder launch does not match this task");
    ensure!(
        task.review_result.is_some(),
        "a completed review is required"
    );
    if policy.team_type != TeamType::Independent {
        ensure!(
            task.test_result
                .as_ref()
                .is_some_and(|r| r.status == TestStatus::Pass),
            "passing local tests are required"
        );
    }
    ensure!(
        policy.team_type == TeamType::Independent || policy.git.auto_commit || explicit,
        "commit policy is OFF; require explicit commit authorization in the brief (--authorized)"
    );
    Ok(())
}

fn read_subjects(path: &Path) -> Result<BTreeMap<i64, String>> {
    let bytes = fs::read(path).with_context(|| format!(
        "reading commit subjects file {}; create this JSON file inside the worker's filesystem before running commit-boundary",
        path.display()
    ))?;
    serde_json::from_slice(&bytes).with_context(|| format!(
        "parsing commit subjects file {}; expected a JSON object mapping round numbers to subjects",
        path.display()
    ))
}

pub async fn run(args: Args) -> Result<()> {
    let subjects = read_subjects(&args.subjects_file)?;
    let board = crate::tasks::Board::new(args.workspace).await?;
    let ActorRequest::Session { session } = &board.actor else {
        bail!("an active Git-coder session is required");
    };
    let task: Task = board.client.get(&board.path(&args.task, "")).await?;
    ensure!(
        jgt_core::parse_task_key(&task.key).is_some() && task.workspace == board.workspace,
        "task workspace does not match"
    );
    let worker: Session = board.client.get(&format!("/v1/sessions/{session}")).await?;
    let parent: Session = board
        .client
        .get(&format!(
            "/v1/sessions/{}",
            worker
                .parent_id
                .as_deref()
                .context("Git-coder has no Coordinator")?
        ))
        .await?;
    let events: TaskEventsResponse = board.client.get(&board.path(&task.id, "/events")).await?;
    let workspace = Path::new(&board.workspace);
    let policy = crate::commands::current_git_policy(Some(workspace)).await?;
    authorized(&task, &worker, &parent, &events, &policy, args.authorized)?;
    let name = task
        .worktree
        .clone()
        .unwrap_or_else(|| task.key.to_lowercase());
    jgt_core::team::check_worktree_name(&name).map_err(anyhow::Error::msg)?;
    let container = workspace.join(".team/worktrees").join(&name);
    let repos = crate::snapshot::repositories(workspace, &container)?;
    let dir = args.worktree.canonicalize()?;
    ensure!(
        worker
            .cwd
            .as_deref()
            .and_then(|cwd| Path::new(cwd).canonicalize().ok())
            .is_some_and(|cwd| cwd == dir || cwd == container),
        "Git-coder worktree does not match the task"
    );
    ensure!(
        parent
            .cwd
            .as_deref()
            .is_some_and(|cwd| jgt_core::team::project_folder(cwd) == board.workspace),
        "Coordinator belongs to another workspace"
    );
    ensure!(
        repos.contains(&dir),
        "worktree does not belong to this task"
    );
    let source = if crate::worktree::repo_root(workspace).is_some() {
        workspace.to_path_buf()
    } else {
        workspace.join(dir.file_name().context("repository name")?)
    };
    let legacy = format!("jgt/{name}");
    let branch =
        jgt_core::task_branch::resolve(workspace, &source, &dir, &name, task.branch_owner(), Some(&legacy))
            .map_err(anyhow::Error::msg)?;
    ensure!(
        !matches!(branch.as_str(), "main" | "master"),
        "cannot commit on a default branch"
    );
    if let Ok(default) = git(
        &source,
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
    ) {
        ensure!(
            default.strip_prefix("origin/") != Some(branch.as_str()),
            "cannot commit on the remote default branch"
        );
    }
    if let Ok(source_branch) = git(&source, &["symbolic-ref", "--short", "HEAD"]) {
        ensure!(
            source_branch != branch,
            "task branch must differ from the source checkout branch"
        );
    }
    let output = execute(
        &dir,
        &task.key,
        &format!("refs/heads/{branch}"),
        &subjects,
        (policy.team_type == TeamType::Independent).then_some(&policy.author),
        task.snapshot_round(),
    )?;
    println!("{}", serde_json::to_string(&output)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::PermissionsExt,
        sync::atomic::{AtomicUsize, Ordering},
    };
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    struct Repo {
        path: PathBuf,
        base: String,
        subjects: BTreeMap<i64, String>,
    }
    impl Repo {
        fn new(rounds: i64) -> Self {
            let path = std::env::temp_dir().join(format!(
                "jgt-boundary-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(path.join(".team")).unwrap();
            git(&path, &["init", "-q", "-b", "task"]).unwrap();
            git(&path, &["config", "user.name", "Ambient Author"]).unwrap();
            git(&path, &["config", "user.email", "ambient@example.com"]).unwrap();
            git(&path, &["config", "commit.gpgsign", "false"]).unwrap();
            fs::write(
                path.join(".team/tracked.md"),
                "existing tracked team file\n",
            )
            .unwrap();
            git(&path, &["add", ".team/tracked.md"]).unwrap();
            fs::write(path.join(".gitignore"), ".team/\n.env\n").unwrap();
            fs::write(path.join("file"), "base\n").unwrap();
            git(&path, &["add", "-A"]).unwrap();
            git(&path, &["commit", "-qm", "base"]).unwrap();
            let base = head_commit(&path).unwrap();
            let mut subjects = BTreeMap::new();
            for n in 1..=rounds {
                crate::snapshot::begin_round(&path, "JGT-1", n).unwrap();
                fs::write(path.join("file"), format!("round {n}\n")).unwrap();
                crate::snapshot::save(&path, "JGT-1", n).unwrap();
                subjects.insert(
                    n,
                    if n == 1 {
                        "feat(app): add reviewed work".into()
                    } else {
                        format!("fix(app): round {n} - address review")
                    },
                );
            }
            Self {
                path,
                base,
                subjects,
            }
        }
        fn run(&self, round: i64) -> Result<Output> {
            execute(
                &self.path,
                "JGT-1",
                "refs/heads/task",
                &self.subjects,
                None,
                round,
            )
        }
        fn hook(&self, name: &str, script: &str) {
            let path = self.path.join(".git/hooks").join(name);
            fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn subjects_input_errors_identify_the_file_and_required_format() {
        let repo = Repo::new(1);
        let path = repo.path.join(".git/subjects.json");
        let missing = format!("{:#}", read_subjects(&path).unwrap_err());
        assert!(missing.contains(&path.display().to_string()));
        assert!(missing.contains("create this JSON file inside the worker's filesystem"));
        fs::write(&path, "not JSON").unwrap();
        let invalid = format!("{:#}", read_subjects(&path).unwrap_err());
        assert!(invalid.contains("parsing commit subjects file"));
        assert!(invalid.contains("JSON object mapping round numbers to subjects"));
        fs::write(&path, serde_json::to_vec(&repo.subjects).unwrap()).unwrap();
        assert_eq!(read_subjects(&path).unwrap(), repo.subjects);
        assert_eq!(head_commit(&repo.path).unwrap(), repo.base);
    }

    #[test]
    fn authorization_requires_live_task_bound_git_worker_review_tests_and_permission() {
        let session = |id: &str, role: &str, parent: Option<&str>| -> Session {
            serde_json::from_value(serde_json::json!({"id":id,"harness":"codex","external_id":format!("external-{id}"),
                "cwd":"/project","status":"active","listen":false,"mirror":false,"archived":false,
                "awaiting_reply":false,"created_at":0,"updated_at":0,"last_seen_at":0,"role":role,"parent_id":parent})).unwrap()
        };
        let worker = session("worker", "git-coder", Some("parent"));
        let parent = session("parent", "coordinator", None);
        let mut task = Task::new("/project", 1, "reviewed work", TaskStatus::Review);
        task.current_worker = Some(worker.external_id.clone());
        task.review_result = Some(jgt_core::ReviewResult {
            decision: jgt_core::ReviewDecision::Changes,
            round: 1,
            worker: "reviewer".into(),
            findings: vec![],
            scope: None,
            at: 0,
        });
        task.test_result = Some(jgt_core::TestResult {
            status: TestStatus::Pass,
            worker: "coder".into(),
            summary: String::new(),
            failures: vec![],
            at: 0,
        });
        let mut events = TaskEventsResponse {
            events: vec![jgt_core::TaskEvent {
                id: 1,
                task_id: task.id.clone(),
                kind: TaskEventKind::WorkerStarted,
                actor: jgt_core::Actor::Coordinator {
                    session: parent.id.clone(),
                },
                body: String::new(),
                meta: serde_json::json!({"worker":worker.external_id,"skill":"git-coder"}),
                created_at: 0,
            }],
        };
        let policy = SandboxGitPolicyResponse {
            team_type: TeamType::Default,
            git: Default::default(),
            author: Default::default(),
        };
        let check =
            |task: &Task,
             worker: &Session,
             parent: &Session,
             events: &TaskEventsResponse,
             policy: &SandboxGitPolicyResponse,
             explicit| authorized(task, worker, parent, events, policy, explicit);
        assert!(check(&task, &worker, &parent, &events, &policy, true).is_ok());
        assert!(check(&task, &worker, &parent, &events, &policy, false).is_err());
        let mut automatic = policy.clone();
        automatic.git.auto_commit = true;
        assert!(check(&task, &worker, &parent, &events, &automatic, false).is_ok());
        for status in [TaskStatus::Working, TaskStatus::Testing, TaskStatus::Done] {
            let mut changed = task.clone();
            changed.status = status;
            assert!(check(&changed, &worker, &parent, &events, &policy, true).is_err());
        }
        let mut changed = task.clone();
        changed.current_worker = Some(worker.id.clone());
        assert!(
            check(&changed, &worker, &parent, &events, &policy, true).is_err(),
            "hub and external IDs must not be confused"
        );
        changed = task.clone();
        changed.archived = true;
        assert!(check(&changed, &worker, &parent, &events, &policy, true).is_err());
        changed = task.clone();
        changed.review_result = None;
        assert!(check(&changed, &worker, &parent, &events, &policy, true).is_err());
        changed = task.clone();
        changed.test_result = None;
        assert!(check(&changed, &worker, &parent, &events, &policy, true).is_err());
        let independent = SandboxGitPolicyResponse {
            team_type: TeamType::Independent,
            ..automatic
        };
        assert!(check(&changed, &worker, &parent, &events, &independent, false).is_ok());
        let mut wrong = worker.clone();
        wrong.role = Some("coder".into());
        assert!(check(&task, &wrong, &parent, &events, &policy, true).is_err());
        wrong = worker.clone();
        wrong.status = jgt_core::SessionStatus::Ended;
        assert!(check(&task, &wrong, &parent, &events, &policy, true).is_err());
        let mut stale = parent.clone();
        stale.status = jgt_core::SessionStatus::Disconnected;
        assert!(check(&task, &worker, &stale, &events, &policy, true).is_err());
        events.events[0].actor = jgt_core::Actor::User;
        assert!(check(&task, &worker, &parent, &events, &policy, true).is_err());
        events.events[0].actor = jgt_core::Actor::Coordinator {
            session: parent.id.clone(),
        };
        events.events[0].kind = TaskEventKind::WorkerFinished;
        assert!(check(&task, &worker, &parent, &events, &policy, true).is_err());
    }

    #[test]
    fn preserves_worktree_local_hooks_author_and_signing_configuration() {
        let repo = Repo::new(1);
        git(&repo.path, &["config", "extensions.worktreeConfig", "true"]).unwrap();
        git(
            &repo.path,
            &["config", "--worktree", "user.name", "Worktree Author"],
        )
        .unwrap();
        git(
            &repo.path,
            &["config", "--worktree", "user.email", "worktree@example.com"],
        )
        .unwrap();
        let hooks = repo.path.join(".git/custom-hooks");
        fs::create_dir(&hooks).unwrap();
        git(
            &repo.path,
            &[
                "config",
                "--worktree",
                "core.hooksPath",
                hooks.to_str().unwrap(),
            ],
        )
        .unwrap();
        let hook = hooks.join("pre-commit");
        fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(repo.run(1).is_err());
        assert_eq!(head_commit(&repo.path).unwrap(), repo.base);
        fs::write(&hook, "#!/bin/sh\nexit 0\n").unwrap();
        let out = repo.run(1).unwrap();
        assert_eq!(
            git(&repo.path, &["show", "-s", "--format=%an <%ae>", &out.head]).unwrap(),
            "Worktree Author <worktree@example.com>"
        );
    }

    #[test]
    fn wrong_cycle_subjects_and_concurrent_executor_are_refused() {
        let repo = Repo::new(1);
        assert!(repo.run(2).is_err());
        let lock = RepoLock::take(&repo.path).unwrap();
        assert!(repo.run(1).is_err());
        drop(lock);
        let mut subjects = repo.subjects.clone();
        subjects.insert(1, "unscoped subject".into());
        assert!(execute(&repo.path, "JGT-1", "refs/heads/task", &subjects, None, 1).is_err());
        assert_eq!(head_commit(&repo.path).unwrap(), repo.base);
    }

    #[test]
    fn unchanged_plan_returns_existing_head_and_tree() {
        let mut repo = Repo::new(1);
        fs::write(repo.path.join("file"), "base\n").unwrap();
        let base_tree = commit_tree(&repo.path, &repo.base).unwrap();
        git(
            &repo.path,
            &[
                "update-ref",
                "refs/jgt/jgt-1/commit-plan/epochs/000001/rounds/000001-000001/end",
                &base_tree,
            ],
        )
        .unwrap();
        repo.subjects.clear();
        let out = repo.run(1).unwrap();
        assert!(out.commits.is_empty());
        assert_eq!(out.head, repo.base);
        assert_eq!(out.tree, base_tree);
    }

    #[test]
    fn merge_repair_commits_the_exact_saved_tree_with_both_parents_and_retries() {
        let mut repo = Repo::new(1);
        let task_head = repo.run(1).unwrap().head;
        git(&repo.path, &["checkout", "-qb", "main", &repo.base]).unwrap();
        fs::write(repo.path.join("file"), "upstream\n").unwrap();
        git(&repo.path, &["commit", "-qam", "upstream"]).unwrap();
        let upstream = head_commit(&repo.path).unwrap();
        git(&repo.path, &["checkout", "-q", "task"]).unwrap();
        assert_eq!(crate::snapshot::begin_round(&repo.path, "JGT-1", 1).unwrap(), 2);
        assert!(git(&repo.path, &["merge", "--no-ff", "--no-commit", &upstream]).is_err());
        assert!(crate::snapshot::save_verified_round(&repo.path, "JGT-1", 1, false,
            Some((&task_head, &upstream))).is_err());
        fs::write(repo.path.join("file"), "reviewed resolution\n").unwrap();
        git(&repo.path, &["add", "file"]).unwrap();
        crate::snapshot::save_verified_round(&repo.path, "JGT-1", 1, false,
            Some((&task_head, &upstream))).unwrap();
        repo.subjects = BTreeMap::from([(2, "fix(app): round 2 - resolve conflict".into())]);
        let result = repo.run(1).unwrap();
        assert_eq!(git(&repo.path, &["show", "-s", "--format=%P", &result.head]).unwrap(),
            format!("{task_head} {upstream}"));
        assert_eq!(git(&repo.path, &["status", "--porcelain"]).unwrap(), "");
        assert!(target(&repo.path, "MERGE_HEAD").unwrap().is_none());
        assert_eq!(repo.run(1).unwrap().head, result.head);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn inspection_accepts_boundary_receipts_across_snapshot_epochs() {
        let mut repo = Repo::new(2);
        let first = repo.run(2).unwrap();
        crate::snapshot::begin_round(&repo.path, "JGT-1", 3).unwrap();
        fs::write(repo.path.join("file"), "review fix\n").unwrap();
        crate::snapshot::save(&repo.path, "JGT-1", 3).unwrap();
        repo.subjects = BTreeMap::from([(3, "fix(app): round 3 - address review".into())]);
        let last = repo.run(3).unwrap();
        let boundaries = first.commits.iter().chain(&last.commits).enumerate()
            .map(|(i, id)| serde_json::json!({"round": i + 1, "commit_id": id}))
            .collect::<Vec<_>>();
        let task = serde_json::json!({"key": "JGT-1", "boundaries": boundaries, "tree": last.tree});
        let inspection = include_str!("../../jgt-hub/src/state/existing_head.py")
            .split_once("if __name__").unwrap().0;
        let check = r#"
ws = Workspace(sys.argv[1])
with subprocess.Popen([GIT, "--git-dir=" + ws.path + "/.git", "cat-file", "--batch"],
                      env=ENV, stdin=subprocess.PIPE, stdout=subprocess.PIPE) as process:
    try:
        plans = history(Objects(process), references(ws), json.loads(sys.argv[2]))
        assert [len(item["commits"]) for item in plans] == [2, 1]
    finally:
        process.stdin.close()
"#;
        let status = Command::new("/usr/bin/python3")
            .args(["-I", "-S", "-B", "-c"]).arg(format!("{inspection}\n{check}"))
            .arg(&repo.path).arg(task.to_string()).status().unwrap();
        assert!(status.success());
    }

    #[test]
    fn commits_exact_rounds_runs_hooks_and_retries_without_duplicates() {
        let repo = Repo::new(2);
        repo.hook("pre-commit", "git diff --cached --quiet && exit 1\ngit rev-parse HEAD^{tree} >> \"$(git rev-parse --git-common-dir)/observed-parents\"");
        let plan = commit_plan(&repo.path, "JGT-1").unwrap();
        let out = repo.run(2).unwrap();
        assert_eq!(out.commits.len(), 2);
        let (_, verified) = verify_committed_plan(&repo.path, "JGT-1").unwrap();
        for (commit, round) in verified.iter().zip(plan.rounds) {
            assert_eq!(commit.tree, round.tree);
        }
        assert_eq!(git(&repo.path, &["status", "--porcelain"]).unwrap(), "");
        assert_eq!(
            fs::read_to_string(repo.path.join(".git/observed-parents"))
                .unwrap()
                .lines()
                .count(),
            2
        );
        assert_eq!(repo.run(2).unwrap().commits, out.commits);
        assert_eq!(
            fs::read_to_string(repo.path.join(".git/observed-parents"))
                .unwrap()
                .lines()
                .count(),
            2
        );
        assert_eq!(
            fs::read_to_string(repo.path.join(".team/tracked.md")).unwrap(),
            "existing tracked team file\n"
        );
    }

    #[test]
    fn failed_second_hook_keeps_prefix_and_retry_only_creates_missing_round() {
        let repo = Repo::new(2);
        repo.hook("pre-commit", "test \"$(cat file)\" != 'round 2'");
        assert!(repo.run(2).is_err());
        let first = head_commit(&repo.path).unwrap();
        assert_ne!(first, repo.base);
        assert_eq!(
            git(
                &repo.path,
                &["rev-list", "--count", &format!("{}..HEAD", repo.base)]
            )
            .unwrap(),
            "1"
        );
        repo.hook("pre-commit", "exit 0");
        let out = repo.run(2).unwrap();
        assert_eq!(out.commits[0], first);
        assert_eq!(out.commits.len(), 2);
    }

    #[test]
    fn failed_hooks_or_hook_mutations_never_advance_branch() {
        for (name, script) in [
            ("pre-commit", "exit 1"),
            ("commit-msg", "exit 1"),
            ("pre-commit", "echo altered > file\ngit add file"),
            ("post-commit", "echo altered > file"),
            ("commit-msg", "echo 'fix(app): replaced subject' > \"$1\""),
        ] {
            let repo = Repo::new(1);
            let index = fs::read(repo.path.join(".git/index")).unwrap();
            repo.hook(name, script);
            assert!(repo.run(1).is_err(), "{name}: {script}");
            assert_eq!(head_commit(&repo.path).unwrap(), repo.base);
            assert_eq!(fs::read(repo.path.join(".git/index")).unwrap(), index);
            assert!(!repo.path.join(".git/index.lock").exists());
            assert_eq!(
                git(&repo.path, &["worktree", "list", "--porcelain"])
                    .unwrap()
                    .matches("worktree ")
                    .count(),
                1
            );
        }
    }

    #[test]
    fn worktree_or_snapshot_changes_block_before_advancing() {
        let repo = Repo::new(1);
        fs::write(repo.path.join("new-file"), "after review").unwrap();
        assert!(repo.run(1).is_err());
        assert_eq!(head_commit(&repo.path).unwrap(), repo.base);
        fs::remove_file(repo.path.join("new-file")).unwrap();
        repo.hook(
            "pre-commit",
            &format!("echo changed > '{}'", repo.path.join("file").display()),
        );
        assert!(repo.run(1).is_err());
        assert_eq!(head_commit(&repo.path).unwrap(), repo.base);
    }

    #[test]
    fn branch_race_refuses_to_overwrite_external_commit() {
        let repo = Repo::new(1);
        let external = git(
            &repo.path,
            &[
                "commit-tree",
                &commit_tree(&repo.path, &repo.base).unwrap(),
                "-p",
                &repo.base,
                "-m",
                "external writer",
            ],
        )
        .unwrap();
        repo.hook(
            "post-commit",
            &format!("git update-ref refs/heads/task {external} {}", repo.base),
        );
        assert!(repo.run(1).is_err());
        assert_eq!(head_commit(&repo.path).unwrap(), external);
        assert!(repo.run(1).is_err(), "unrelated history cannot be resumed");
    }

    #[test]
    fn concurrent_ref_change_during_compare_and_swap_blocks() {
        let repo = Repo::new(1);
        // A reference-transaction hook changes the branch after the executor's final read.
        // Use another ref's transaction (receipt) to avoid recursive hook execution.
        let external = git(
            &repo.path,
            &[
                "commit-tree",
                &commit_tree(&repo.path, &repo.base).unwrap(),
                "-p",
                &repo.base,
                "-m",
                "race",
            ],
        )
        .unwrap();
        repo.hook("reference-transaction", &format!("if test \"$1\" = committed && cat | grep -q '/commits/'; then\n git update-ref refs/heads/task {external} {}\nfi", repo.base));
        assert!(repo.run(1).is_err());
        assert_eq!(head_commit(&repo.path).unwrap(), external);
    }

    #[test]
    fn prepared_receipt_is_reused_after_interruption() {
        let repo = Repo::new(1);
        // Ref transaction rejects the branch update after the verified receipt is durable.
        repo.hook("reference-transaction", "if test \"$1\" = prepared; then\n if cat | grep -q 'refs/heads/task'; then exit 1; fi\nfi");
        assert!(repo.run(1).is_err());
        assert_eq!(head_commit(&repo.path).unwrap(), repo.base);
        let receipt = target(
            &repo.path,
            &format!("{}commits/000001", epoch_prefix("JGT-1", 1)),
        )
        .unwrap()
        .unwrap();
        repo.hook("pre-commit", "exit 1"); // Reuse must not invoke a new commit/hook.
        repo.hook("reference-transaction", "exit 0");
        assert_eq!(repo.run(1).unwrap().commits, [receipt]);
    }

    #[test]
    fn snapshot_race_and_runtime_changes_are_blocked() {
        let repo = Repo::new(1);
        // A genuine mutation uses a valid different tree object.
        repo.hook("post-commit", &format!("git update-ref refs/jgt/jgt-1/commit-plan/epochs/000001/rounds/000001-000001/end {}", commit_tree(&repo.path, &repo.base).unwrap()));
        assert!(repo.run(1).is_err());
        assert_eq!(head_commit(&repo.path).unwrap(), repo.base);
        for name in [".team/tracked.md", ".team/new-runtime"] {
            let repo = Repo::new(1);
            fs::write(repo.path.join(name), "runtime change").unwrap();
            git(&repo.path, &["add", "-f", name]).unwrap();
            let changed = tree(&repo.path).unwrap();
            git(
                &repo.path,
                &[
                    "update-ref",
                    "refs/jgt/jgt-1/commit-plan/epochs/000001/rounds/000001-000001/end",
                    &changed,
                ],
            )
            .unwrap();
            assert!(repo.run(1).is_err(), "{name}");
            assert_eq!(head_commit(&repo.path).unwrap(), repo.base);
        }
    }

    #[test]
    fn independent_identity_and_factory_trailer_survive_and_are_verified() {
        let repo = Repo::new(2);
        let author = GitAuthor {
            name: "Ada Example".into(),
            email: "ada@example.com".into(),
        };
        let out = execute(
            &repo.path,
            "JGT-1",
            "refs/heads/task",
            &repo.subjects,
            Some(&author),
            2,
        )
        .unwrap();
        for id in out.commits {
            assert_eq!(
                git(&repo.path, &["show", "-s", "--format=%an <%ae>", &id]).unwrap(),
                "Ada Example <ada@example.com>"
            );
            assert_eq!(
                git(
                    &repo.path,
                    &["show", "-s", "--format=%(trailers:key=Co-authored-by)", &id]
                )
                .unwrap(),
                TRAILER
            );
        }
        let repo = Repo::new(1);
        repo.hook("commit-msg", "sed -i '/Co-authored-by:/d' \"$1\"");
        assert!(
            execute(
                &repo.path,
                "JGT-1",
                "refs/heads/task",
                &repo.subjects,
                Some(&author),
                1
            )
            .is_err()
        );
        assert_eq!(head_commit(&repo.path).unwrap(), repo.base);
    }

    #[test]
    fn commit_retry_uses_the_corrected_tree_in_the_original_round() {
        let mut repo = Repo::new(0);
        repo.subjects.insert(1, "fix(app): update fixture".into());
        let key = "JGT-1";
        crate::snapshot::begin_round(&repo.path, key, 1).unwrap();
        fs::write(repo.path.join("file"), "reviewed change\n").unwrap();
        let blocked_file = repo.path.join("private.key");
        fs::write(&blocked_file, "placeholder").unwrap();
        crate::snapshot::save(&repo.path, key, 1).unwrap();
        let blocked_tree = tree(&repo.path).unwrap();
        let error = repo.run(1).err().expect("sensitive path must block the commit");
        assert!(error.to_string().contains("private.key"));
        assert_eq!(head_commit(&repo.path).unwrap(), repo.base);

        crate::snapshot::reopen_blocked_round(&repo.path, key, 1, 42, &blocked_tree).unwrap();
        fs::remove_file(blocked_file).unwrap();
        assert!(repo.run(1).is_err());
        crate::snapshot::save(&repo.path, key, 1).unwrap();
        let result = repo.run(1).unwrap();
        assert_eq!(result.commits.len(), 1);
        assert_eq!(git(&repo.path, &["rev-parse", "HEAD^"]).unwrap(), repo.base);
        assert_eq!(git(&repo.path, &["ls-tree", "--name-only", "HEAD", "private.key"]).unwrap(), "");
    }

    #[test]
    fn secret_checks_reject_sensitive_files_and_literal_values() {
        assert!(!secret_line("settings.txt", "API_KEY=example-placeholder"));
        assert!(secret_line("settings.txt", "TOKEN=aaaaaaaaaaaaaaaa"));
        for line in [
            "TOKEN=process.env.API_TOKEN",
            "PASSWORD=your_password",
            "API_KEY=<placeholder>",
            "the TOKEN variable is required",
            "TOKEN=${TOKEN}",
        ] {
            assert!(!secret_line("settings.txt", line), "{line}");
        }
        for line in ["tokens_in: outcome.tokens_in,", "tokens_out: outcome.tokens_out,"] {
            assert!(!secret_line("scheduler.rs", line));
            assert!(secret_line("settings.yaml", line));
        }
        for line in [
            "tokens_in: \"aaaaaaaaaaaaaaaa\"",
            "tokens_out: \"outcome.tokens_out\",",
            "tokens_in = outcome.tokens_in;",
            "api_token: outcome.tokens_out,",
        ] {
            assert!(secret_line("scheduler.rs", line));
        }
        for name in [
            ".env.production",
            "private.key",
            "credentials.json",
            ".aws/config",
        ] {
            assert!(forbidden(name));
        }
        assert!(!forbidden(".env.example"));
        for (name, content) in [
            ("private.key", "placeholder"),
            ("settings.txt", "TOKEN='a9B7c5D3e1F0g2H4'"),
        ] {
            let repo = Repo::new(1);
            fs::write(repo.path.join(name), content).unwrap();
            let changed = tree(&repo.path).unwrap();
            git(
                &repo.path,
                &[
                    "update-ref",
                    "refs/jgt/jgt-1/commit-plan/epochs/000001/rounds/000001-000001/end",
                    &changed,
                ],
            )
            .unwrap();
            assert!(repo.run(1).is_err());
            assert_eq!(head_commit(&repo.path).unwrap(), repo.base);
        }
    }

    #[test]
    fn secret_checks_distinguish_typescript_callbacks_from_literals() {
        assert!(!secret_line("src/api/http.ts", "updateToken = handlers.updateToken"));
        assert!(!secret_line("src/auth.tsx", "updateToken = handlers.updateToken;"));
        assert!(secret_line("src/api/http.ts", "updateToken = 'handlers.updateToken'"));
        assert!(secret_line("src/api/http.ts", "const TOKEN = \"aaaaaaaaaaaaaaaa\";"));
        assert!(secret_line("settings.env", "TOKEN=handlers.updateToken"));
    }

    #[test]
    fn secret_checks_distinguish_csharp_cancellation_from_literals() {
        assert!(!secret_line("SessionsController.cs", "var token = lifetime.Token;"));
        assert!(secret_line("SessionsController.cs", "var token = \"lifetime.Token\";"));
        assert!(secret_line("SessionsController.cs", "string token = \"aaaaaaaaaaaaaaaa\";"));
        assert!(secret_line("settings.env", "TOKEN=lifetime.Token"));
    }
}
