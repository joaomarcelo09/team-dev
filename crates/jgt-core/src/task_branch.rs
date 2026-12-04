//! Durable identities for task worktrees, stored outside the checkout.
use serde::{Deserialize, Serialize};
use std::{fs, io::Write, path::{Path, PathBuf}, process::Command};

#[derive(Serialize, Deserialize)]
struct Identity {
    task_id: String,
    branch: String,
    repository: PathBuf,
    worktree: PathBuf,
}

fn git(path: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git").arg("-C").arg(path).args(args).output().map_err(|e| e.to_string())?;
    if !output.status.success() { return Err("git could not validate task worktree".into()); }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn common(path: &Path) -> Result<PathBuf, String> {
    PathBuf::from(git(path, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?).canonicalize().map_err(|e| e.to_string())
}

fn identity_path(workspace: &Path, name: &str, source: &Path) -> Result<PathBuf, String> {
    crate::team::check_worktree_name(name)?;
    let multi = workspace.canonicalize().map_err(|e| e.to_string())? != source.canonicalize().map_err(|e| e.to_string())?;
    let file = if multi { source.file_name().ok_or("missing repository name")?.to_string_lossy().to_string() } else { "_single".into() };
    Ok(workspace.join(".team/task-branches").join(name).join(file))
}

/// Validate a repository and its checkout, optionally recording a new or trusted legacy identity.
pub fn resolve(workspace: &Path, source: &Path, worktree: &Path, name: &str, task_id: &str, adopt_branch: Option<&str>) -> Result<String, String> {
    let workspace = workspace.canonicalize().map_err(|e| e.to_string())?;
    let source = source.canonicalize().map_err(|e| e.to_string())?;
    let worktree = worktree.canonicalize().map_err(|e| e.to_string())?;
    let expected = workspace.join(".team/worktrees").join(name);
    let expected = if source == workspace { expected } else { expected.join(source.file_name().ok_or("missing repository name")?) };
    if expected != worktree || !worktree.join(".git").is_file() {
        return Err("task worktree path does not match".into());
    }
    let repository = common(&source)?;
    if common(&worktree)? != repository || PathBuf::from(git(&worktree, &["rev-parse", "--show-toplevel"])?).canonicalize().map_err(|e| e.to_string())? != worktree {
        return Err("task worktree belongs to a different repository".into());
    }
    let branch = git(&worktree, &["branch", "--show-current"])?;
    if branch.is_empty() { return Err("task worktree has no branch".into()); }
    let file = identity_path(&workspace, name, &source)?;
    if !file.exists() {
        if adopt_branch != Some(branch.as_str()) { return Err("task worktree has no trusted branch identity".into()); }
        fs::create_dir_all(file.parent().ok_or("missing identity directory")?).map_err(|e| e.to_string())?;
        let identity = Identity { task_id: task_id.into(), branch: branch.clone(), repository: repository.clone(), worktree: worktree.clone() };
        let bytes = serde_json::to_vec(&identity).map_err(|e| e.to_string())?;
        let mut out = fs::OpenOptions::new().write(true).create_new(true).open(&file).map_err(|e| e.to_string())?;
        out.write_all(&bytes).map_err(|e| e.to_string())?;
    }
    let identity: Identity = serde_json::from_slice(&fs::read(file).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    if identity.task_id != task_id || identity.branch != branch || identity.repository != repository || identity.worktree != worktree {
        return Err("task worktree identity does not match task, branch or repository".into());
    }
    Ok(branch)
}

/// Read the bound branch for a worktree that is temporarily absent.
pub fn stored(workspace: &Path, source: &Path, name: &str, task_id: &str) -> Result<Option<String>, String> {
    let file = identity_path(workspace, name, source)?;
    let bytes = match fs::read(file) { Ok(bytes) => bytes, Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None), Err(e) => return Err(e.to_string()) };
    let identity: Identity = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if identity.task_id != task_id || identity.repository != common(source)? { return Err("task branch belongs to another task or repository".into()); }
    Ok(Some(identity.branch))
}
