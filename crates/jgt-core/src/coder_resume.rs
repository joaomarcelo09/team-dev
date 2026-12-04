//! Host-owned identity for continuing a coder in the same task and worktree.
use serde::{Deserialize, Serialize};
use std::{fs, io::{self, Write}, os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt}, path::{Component, Path, PathBuf}, sync::atomic::{AtomicU64, Ordering}};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CoderResume {
    pub worker: String,
    pub coordinator: String,
    pub task: String,
    pub project: PathBuf,
    pub worktree: PathBuf,
    pub run: PathBuf,
    pub round: i64,
    pub thread: String,
    pub model: String,
    pub effort: String,
    pub resumable: bool,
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
        fs::rename(&temp, dir.join(&value.worker))
    })();
    if result.is_err() { let _ = fs::remove_file(temp); }
    result
}

fn validate(value: &CoderResume) -> io::Result<()> {
    key(&value.worker)?; key(&value.thread)?; key(&value.coordinator)?; key(&value.task)?;
    let clean = |path: &Path| path.is_absolute() && !path.components().any(|c| matches!(c, Component::ParentDir | Component::CurDir));
    if !clean(&value.project) || !clean(&value.worktree) || !clean(&value.run)
        || !value.worktree.starts_with(&value.project) || !value.run.starts_with(value.project.join(".team/runs")) || value.round < 1 { return Err(invalid()); }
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
