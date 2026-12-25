//! Workspace identity and harness state on the VM.
use crate::{config::{Config, TeamType}, paths};
use std::{fs, path::{Path, PathBuf}};

pub const FORCED_PROJECT_ENV: &str = "JGT_SANDBOX_PROJECT";
pub fn is_independent(folder: &Path) -> bool {
    is_independent_in(&paths::data_dir(), folder)
}

/// [`is_independent`] with the data directory passed in, so tests never read or write the host's
/// team registry.
pub fn is_independent_in(data_dir: &Path, folder: &Path) -> bool {
    try_is_independent_in(data_dir, folder).unwrap_or(true)
}

/// Resolves the independent mode for a host launch without hiding registry errors.
pub fn try_is_independent(folder: &Path) -> std::io::Result<bool> {
    try_is_independent_in(&paths::data_dir(), folder)
}

/// [`try_is_independent`] with a private data directory for tests.
pub fn try_is_independent_in(data_dir: &Path, folder: &Path) -> std::io::Result<bool> {
    Ok(Config::default().team.try_team_type_in(data_dir, folder)? == TeamType::Independent)
}

pub fn team_key(project: &Path) -> String {
    let name = project
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "team".into());
    let name: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    format!("{name}-{:016x}", path_hash(project))
}

/// FNV-1a over the path bytes; stable across releases, unlike `DefaultHasher`.
fn path_hash(path: &Path) -> u64 {
    use std::os::unix::ffi::OsStrExt;

    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in path.as_os_str().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}


pub fn claude_executor_transcript(thread: &str) -> Option<PathBuf> {
    if thread.is_empty() || !thread.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-') {
        return None;
    }
    let projects = std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from)
        .unwrap_or_else(|| paths::home_dir().join(".claude"))
        .join("projects");
    let session = format!("{thread}.jsonl");
    fs::read_dir(projects).into_iter().flatten().flatten()
        .map(|entry| entry.path().join(&session))
        .find(|path| path.is_file())
}
