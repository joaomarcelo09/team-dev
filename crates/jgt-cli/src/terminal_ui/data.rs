use anyhow::{Context, Result, ensure};
use jgt_core::{
    HubClient, Message, Session, TaskStatus, api::*, client::encode_query, confined, paths,
};
use serde_json::Value;
use std::{
    fs::OpenOptions,
    io::{Read, Seek, SeekFrom},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Clone, Debug)]
pub(super) struct ChangedFile {
    pub status: String,
    pub path: String,
}

#[derive(Default)]
pub(super) struct WorkerDetail {
    pub result: Option<String>,
    pub result_path: Option<PathBuf>,
    pub messages: Vec<Message>,
    pub log: Option<String>,
    pub files: Vec<ChangedFile>,
}

impl WorkerDetail {
    pub fn report(&self) -> Option<Value> {
        self.result
            .as_deref()
            .and_then(crate::workers::final_json)
            .or_else(|| {
                self.messages
                    .iter()
                    .rev()
                    .find_map(|message| crate::workers::final_json(&message.body))
            })
    }

    pub fn full_result(&self) -> Option<&str> {
        self.result.as_deref().or_else(|| {
            self.messages
                .iter()
                .rev()
                .find(|message| message.kind == jgt_core::MessageKind::Reply)
                .map(|message| message.body.as_str())
        })
    }
}

pub(super) fn worker_worktree(workspace: &Path, worker: &Session) -> Option<PathBuf> {
    let cwd = Path::new(worker.cwd.as_deref()?).canonicalize().ok()?;
    let managed = workspace.join(".team/worktrees");
    (cwd == workspace || cwd.starts_with(&managed)).then_some(cwd)
}

fn worker_result(workspace: &Path, worker: &Session) -> Option<(PathBuf, String)> {
    let root = Path::new(".team/runs");
    let mut runs: Vec<_> = std::fs::read_dir(workspace.join(root))
        .ok()?
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.file_name())
        .collect();
    runs.sort_unstable();
    for run in runs.into_iter().rev() {
        let run = root.join(run);
        let Ok(events) = confined::read(workspace, &run.join("events.jsonl"), 2 * 1024 * 1024)
        else {
            continue;
        };
        for line in events.lines().rev() {
            let Ok(event) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if event["worker"].as_str() != Some(&worker.external_id)
                || event["event"].as_str() != Some("worker_finished")
            {
                continue;
            }
            let relative = Path::new(event["result"].as_str()?);
            if relative.parent() != Some(Path::new("worker-results"))
                || relative.extension().is_none_or(|e| e != "md")
            {
                continue;
            }
            let relative = run.join(relative);
            if let Ok(result) = confined::read(workspace, &relative, 1024 * 1024) {
                return Some((relative, result));
            }
        }
    }
    None
}

pub(crate) fn read_log(worker: &Session, cursor: Option<u64>) -> Result<(u64, String)> {
    let id = &worker.external_id;
    ensure!(
        !id.is_empty() && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'),
        "invalid worker ID"
    );
    let path = paths::data_dir()
        .join("logs")
        .join(format!("worker-{id}.log"));
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .context("worker log is unavailable")?;
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "worker log is not a regular file");
    let end = meta.len();
    let start = cursor
        .filter(|offset| *offset <= end)
        .unwrap_or_else(|| end.saturating_sub(64 * 1024));
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(64 * 1024).read_to_end(&mut bytes)?;
    Ok((
        start + bytes.len() as u64,
        String::from_utf8_lossy(&bytes).into_owned(),
    ))
}

fn safe_file(path: &str) -> bool {
    !crate::boundary_commit::forbidden(path)
        && !Path::new(path).starts_with(".team")
        && confined::validate_file_path(Path::new(path)).is_ok()
}

pub(super) fn changed_files(root: &Path) -> Vec<ChangedFile> {
    let Ok(output) = Command::new("git")
        .current_dir(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["status", "--porcelain=v1", "-z", "--untracked-files=all"])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut entries = text.split('\0').filter(|entry| !entry.is_empty());
    let mut files = Vec::new();
    while let Some(entry) = entries.next() {
        let Some((status, path)) = entry.split_at_checked(3) else {
            continue;
        };
        if status.contains(['R', 'C']) {
            entries.next();
        }
        if safe_file(path) {
            files.push(ChangedFile {
                status: status.trim().into(),
                path: path.into(),
            });
        }
    }
    files
}

pub(super) fn file_diff(root: &Path, path: &str) -> Result<String> {
    ensure!(
        safe_file(path),
        "this path is unavailable in the file inspector"
    );
    let out = Command::new("git")
        .current_dir(root)
        .args([
            "--literal-pathspecs",
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "HEAD",
            "--",
            path,
        ])
        .output()?;
    ensure!(out.status.success(), "could not read the Git diff");
    if !out.stdout.is_empty() {
        let limit = out.stdout.len().min(128 * 1024);
        let mut text = String::from_utf8_lossy(&out.stdout[..limit]).into_owned();
        if limit < out.stdout.len() {
            text.push_str("\n[Diff truncated at 128 KiB]");
        }
        return Ok(text);
    }
    let untracked = changed_files(root)
        .iter()
        .any(|file| file.path == path && file.status == "??");
    if untracked {
        return confined::read(root, Path::new(path), 128 * 1024)
            .context("new file contents are unavailable");
    }
    Ok("No current worktree diff is available for this file.".into())
}

pub(super) async fn worker_detail(
    client: &HubClient,
    workspace: PathBuf,
    worker: Session,
) -> WorkerDetail {
    let messages_path = format!(
        "/v1/sessions/{}/messages?limit=200",
        encode_query(&worker.id)
    );
    let local = tokio::task::spawn_blocking(move || {
        let (result_path, result) = worker_result(&workspace, &worker).unzip();
        let log = read_log(&worker, None).ok().map(|(_, text)| text);
        let mut files = worker_worktree(&workspace, &worker)
            .map(|root| changed_files(&root))
            .unwrap_or_default();
        let report = result.as_deref().and_then(crate::workers::final_json);
        if let Some(reported) = report
            .as_ref()
            .and_then(|report| report["filesChanged"].as_array())
        {
            for path in reported
                .iter()
                .filter_map(Value::as_str)
                .filter(|p| safe_file(p))
            {
                if !files.iter().any(|f| f.path == path) {
                    files.push(ChangedFile {
                        status: "reported".into(),
                        path: path.into(),
                    });
                }
            }
        }
        WorkerDetail {
            result,
            result_path,
            log,
            files,
            ..Default::default()
        }
    });
    let (local, messages) = tokio::join!(local, client.get::<MessagesResponse>(&messages_path));
    let mut detail = local.unwrap_or_default();
    detail.messages = messages.map(|r| r.messages).unwrap_or_default();
    detail
}

pub(super) async fn create_task(
    client: &HubClient,
    workspace: &Path,
    title: String,
    description: String,
) -> Result<String> {
    let task: jgt_core::Task = client
        .post(
            "/v1/tasks",
            &CreateTaskRequest {
                actor: ActorRequest::User,
                workspace: workspace.to_string_lossy().into_owned(),
                title,
                description,
                priority: None,
                status: None,
                parent_id: None,
                depends_on: Vec::new(),
            },
        )
        .await?;
    Ok(format!("Created {} in {}.", task.key, task.status.label()))
}

pub(super) async fn move_task(
    client: &HubClient,
    workspace: &Path,
    key: &str,
    to: TaskStatus,
) -> Result<String> {
    let actor = ActorRequest::User;
    let result: MoveResponse = client
        .post(
            &format!(
                "/v1/tasks/{}/move?workspace={}",
                encode_query(key),
                encode_query(&workspace.to_string_lossy())
            ),
            &MoveTaskRequest {
                actor: actor.clone(),
                to,
                position: None,
                reason: None,
            },
        )
        .await?;
    if let Some(coordinator) = &result.coordinator {
        jgt_core::team::wake(client, coordinator)
            .await
            .map_err(anyhow::Error::msg)?;
    }
    Ok(crate::tasks::render_move_cli(&result, &actor))
}
