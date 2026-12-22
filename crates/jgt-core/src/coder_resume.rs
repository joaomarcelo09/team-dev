//! Host-owned identity for continuing a worker in its original task or planning run.
use serde::{Deserialize, Serialize};
use std::{fs, io::{self, Write}, os::fd::AsRawFd, os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt}, path::{Component, Path, PathBuf}, sync::atomic::{AtomicU64, Ordering}};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CoderResume {
    pub worker: String,
    #[serde(default = "default_role")]
    pub role: String,
    pub coordinator: String,
    /// Planning workers run before a Board task exists.
    pub task: Option<String>,
    pub project: PathBuf,
    pub worktree: PathBuf,
    pub run: PathBuf,
    /// Snapshot round, or zero for a planning run.
    pub round: i64,
    pub thread: String,
    pub model: String,
    pub effort: String,
    /// The worker still had unfinished steps when its turn ended.
    pub resumable: bool,
}

fn default_role() -> String { "coder".into() }

impl CoderResume {
    pub fn needs_task_history(&self) -> bool {
        !self.resumable && matches!(self.role.as_str(), "coder" | crate::team::GIT_CODER)
    }

    /// Check the host-owned record against the live worker and its original launch scope.
    pub fn matches(&self, parent: &crate::Session, worker: &crate::Session, task: Option<&crate::Task>, project: &Path, worktree: &Path, run: &Path, events: &[crate::TaskEvent]) -> bool {
        let scope_matches = match (self.role.as_str(), task) {
            (crate::team::SPEC_BUILDER, None) => self.task.is_none() && worktree == project,
            ("coder" | "git-coder", Some(task)) => {
                self.task.as_deref() == Some(task.id.as_str())
                    && self.round == task.snapshot_round()
                    && task.workspace == project.to_string_lossy()
                    && !task.archived
                    && task.run_id.as_deref() == run.file_name().and_then(|s| s.to_str())
                    && if self.role == "coder" {
                        task.status == crate::TaskStatus::Working
                    } else {
                        matches!(task.status, crate::TaskStatus::Review | crate::TaskStatus::ToCommit | crate::TaskStatus::ToPush | crate::TaskStatus::ToOpenPr | crate::TaskStatus::ToMerge)
                    }
            }
            _ => false,
        };
        let eligible = self.resumable || task.is_some_and(|task| match self.role.as_str() {
            "coder" => task.current_worker.is_none()
                && latest_completed_turn(task, parent, worker, "coder", task.run_id.as_deref(), events),
            crate::team::GIT_CODER => completed_git_handoff(task, parent, worker, events),
            _ => false,
        });
        eligible && scope_matches && self.worker == worker.external_id
            && worker.role.as_deref() == Some(self.role.as_str()) && self.coordinator == parent.id
            && self.project == project && self.worktree == worktree && self.run == run
            && worker.parent_id.as_deref() == Some(&parent.id)
            && worker.harness == crate::Harness::Codex
            && worker.status == crate::SessionStatus::Disconnected
            && !worker.archived && worker.cwd.as_deref() == worktree.to_str()
    }
}

/// A completed push/PR turn can leave more authorized work for the same conversation.
/// Board history identifies that handoff. It supplies no evidence or permission to merge.
fn completed_git_handoff(task: &crate::Task, parent: &crate::Session, worker: &crate::Session, events: &[crate::TaskEvent]) -> bool {
    use crate::TaskStatus;
    let numbered_pr = task.pr_url.as_deref().and_then(|url| url.parse::<http::Uri>().ok())
        .is_some_and(|uri| uri.scheme_str() == Some("https") && uri.host().is_some()
            && ["/pull/", "/-/merge_requests/"].iter().any(|segment| {
                uri.path().rsplit_once(segment)
                    .is_some_and(|(_, number)| number.parse::<u64>().is_ok_and(|n| n > 0))
            }));
    task.status == TaskStatus::ToMerge && task.current_worker.is_none() && numbered_pr
        && latest_completed_turn(task, parent, worker, crate::team::GIT_CODER, None, events)
}

fn latest_completed_turn(
    task: &crate::Task,
    parent: &crate::Session,
    worker: &crate::Session,
    role: &str,
    run: Option<&str>,
    events: &[crate::TaskEvent],
) -> bool {
    use crate::{Actor, TaskEventKind};

    let relevant = |event: &&crate::TaskEvent| {
        event.task_id == task.id && event.meta["skill"].as_str() == Some(role)
    };
    let started = events.iter().filter(relevant)
        .filter(|event| event.kind == TaskEventKind::WorkerStarted)
        .max_by_key(|event| event.id);
    let Some(started) = started.filter(|event| {
        event.meta["worker"].as_str() == Some(worker.external_id.as_str())
            && matches!(&event.actor, Actor::Coordinator { session } if session == &parent.id)
            && run.is_none_or(|run| event.meta["run"].as_str() == Some(run))
    }) else {
        return false;
    };
    let generation = &started.meta["generation"];
    let mut finishes = events.iter().filter(relevant).filter(|event| {
        event.kind == TaskEventKind::WorkerFinished && &event.meta["generation"] == generation
            && event.meta["worker"].as_str() == Some(worker.external_id.as_str())
    });
    let finish = if generation.is_null() {
        finishes.filter(|event| event.id > started.id).max_by_key(|event| event.id)
    } else {
        let unique = generation.as_str().is_some_and(|id| !id.is_empty())
            && !events.iter().filter(relevant).any(|event| event.kind == TaskEventKind::WorkerStarted
                && event.id != started.id && &event.meta["generation"] == generation);
        let finish = finishes.next();
        if !unique || finishes.next().is_some() { return false; }
        finish
    };
    finish.is_some_and(|event| event.id > started.id && event.meta["ok"].as_bool() == Some(true)
        && matches!(&event.actor, Actor::Worker { session } if session == &worker.id))
}

fn invalid() -> io::Error { io::Error::new(io::ErrorKind::InvalidData, "invalid coder continuation") }

fn key(id: &str) -> io::Result<&str> {
    if id.is_empty() || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') { return Err(invalid()); }
    Ok(id)
}

fn directory(data: &Path) -> io::Result<PathBuf> {
    let dir = data.join("coder-continuations");
    if !dir.exists() { fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)?; }
    let meta = fs::symlink_metadata(&dir)?;
    if !meta.file_type().is_dir() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o7777 != 0o700 { return Err(invalid()); }
    Ok(dir)
}

pub fn save(data: &Path, value: &CoderResume) -> io::Result<()> {
    validate(value)?;
    let dir = directory(data)?;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let temp = dir.join(format!(".{}-{}-{}", value.worker, std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let bytes = serde_json::to_vec(value).map_err(|_| invalid())?;
    let result = (|| {
        let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::rename(&temp, dir.join(&value.worker))?;
        fs::File::open(&dir)?.sync_all()?;
        fs::File::open(data)?.sync_all()
    })();
    if result.is_err() { let _ = fs::remove_file(temp); }
    result
}

fn validate(value: &CoderResume) -> io::Result<()> {
    key(&value.worker)?; key(&value.thread)?; key(&value.coordinator)?;
    match (&value.task, value.role.as_str()) {
        (None, crate::team::SPEC_BUILDER) if value.round == 0 && value.worktree == value.project => {}
        (Some(task), "coder" | "git-coder") if value.round >= 1 => { key(task)?; }
        _ => return Err(invalid()),
    }
    let clean = |path: &Path| path.is_absolute() && !path.components().any(|c| matches!(c, Component::ParentDir | Component::CurDir));
    if !clean(&value.project) || !clean(&value.worktree) || !clean(&value.run)
        || !value.worktree.starts_with(&value.project) || !value.run.starts_with(value.project.join(".team/runs")) { return Err(invalid()); }
    Ok(())
}

pub fn load(data: &Path, worker: &str) -> io::Result<CoderResume> {
    let file = directory(data)?.join(key(worker)?);
    let meta = fs::symlink_metadata(&file)?;
    if !meta.file_type().is_file() || meta.uid() != unsafe { libc::geteuid() } || meta.permissions().mode() & 0o7777 != 0o600 { return Err(invalid()); }
    let value: CoderResume = serde_json::from_slice(&fs::read(file)?).map_err(|_| invalid())?;
    if value.worker != worker { return Err(invalid()); }
    validate(&value)?;
    Ok(value)
}

/// Hold this descriptor for the entire resumed turn to reject simultaneous host launches.
pub fn lock(data: &Path, worker: &str) -> io::Result<fs::File> {
    let path = directory(data)?.join(format!(".{}.lock", key(worker)?));
    let file = fs::OpenOptions::new().read(true).write(true).create(true).mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o7777 != 0o600 || meta.nlink() != 1 { return Err(invalid()); }
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 { return Err(io::Error::last_os_error()); }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Session, Task, TaskStatus};

    #[test]
    fn only_one_turn_can_hold_a_worker_lock() {
        let dir = std::env::temp_dir().join(format!("jgt-resume-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let first = lock(&dir, "worker").unwrap();
        assert!(lock(&dir, "worker").is_err());
        drop(first);
        assert!(lock(&dir, "worker").is_ok());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn continuation_is_bound_to_the_worker_task_round_and_paths() {
        let session = |id: &str, role: &str, parent: Option<&str>| -> Session {
            serde_json::from_value(serde_json::json!({"id":id,"harness":"codex","external_id":id,
                "cwd":"/project/.team/worktrees/jgt-1","status":"disconnected","listen":false,
                "mirror":false,"archived":false,"awaiting_reply":false,"created_at":0,"updated_at":0,
                "last_seen_at":0,"role":role,"parent_id":parent})).unwrap()
        };
        let parent = session("parent", "coordinator", None);
        let worker = session("worker", "coder", Some("parent"));
        let mut task = Task::new("/project", 1, "test", TaskStatus::Working);
        task.run_id = Some("run".into());
        let record = CoderResume { worker:"worker".into(), role:"coder".into(), coordinator:"parent".into(), task:Some(task.id.clone()),
            project:"/project".into(), worktree:"/project/.team/worktrees/jgt-1".into(),
            run:"/project/.team/runs/run".into(), round:1, thread:"thread".into(), model:"m".into(),
            effort:"low".into(), resumable:true };
        let matches = |r: &CoderResume, t: &Task| r.matches(&parent, &worker, Some(t), &r.project, &r.worktree, &r.run, &[]);
        assert!(matches(&record, &task));
        task.review_rounds = 1;
        assert!(!matches(&record, &task));
        task.review_rounds = 0;
        task.run_id = Some("other".into());
        assert!(!matches(&record, &task));
        task.run_id = Some("run".into());
        let mut completed = record.clone(); completed.resumable = false;
        assert!(!matches(&completed, &task));
        assert!(!record.matches(&parent, &worker, Some(&task), &record.project, Path::new("/project/other"), &record.run, &[]));

        let git_worker = session("worker", "git-coder", Some("parent"));
        let mut git_record = record.clone(); git_record.role = "git-coder".into();
        task.status = TaskStatus::ToMerge;
        assert!(!record.matches(&parent, &git_worker, Some(&task), &record.project, &record.worktree, &record.run, &[]));
        assert!(git_record.matches(&parent, &git_worker, Some(&task), &record.project, &record.worktree, &record.run, &[]));
        assert!(!record.matches(&parent, &worker, Some(&task), &record.project, &record.worktree, &record.run, &[]));
        task.status = TaskStatus::Done;
        assert!(!git_record.matches(&parent, &git_worker, Some(&task), &record.project, &record.worktree, &record.run, &[]));
    }
}
