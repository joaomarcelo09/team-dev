//! Per-launch sandbox origin tokens.
//!
//! Every launch inside the sandbox gets a random token, passed to the process in its environment
//! and bound here to the canonical project of the launch. Every request from the sandbox carries
//! it to the hub's sandbox socket (see [`HEADER`]); the hub rejects requests without a valid token
//! and tags the sessions registered through that socket with the token's project, never deciding
//! where to reconnect them from the `cwd` the sandbox reports.
//!
//! Tokens live in `<data dir>/sandbox-tokens/`, one file per token (mode 0600, folder 0700),
//! outside the sandbox's mounts. They are never stored on a session, so no hub list API returns
//! them.

use std::{
    fs,
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

/// Environment variable carrying the token to the process inside the sandbox.
pub const ENV: &str = "JGT_SANDBOX_TOKEN";

/// HTTP header every request on the sandbox hub socket must carry.
pub const HEADER: &str = "x-jgt-sandbox-token";

/// How long a token stays valid. A sandbox uses its token for every request it makes, so the age
/// only bounds abandoned entries: old files are pruned instead of growing the folder forever.
const MAX_AGE_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// The folder holding the tokens under `data_dir`.
pub fn dir(data_dir: &Path) -> PathBuf {
    data_dir.join("sandbox-tokens")
}

/// The file holding one token under `data_dir`.
pub fn file(data_dir: &Path, token: &str) -> PathBuf {
    dir(data_dir).join(token)
}

/// The token in this process's environment, if this process runs inside a sandbox.
pub fn from_env() -> Option<String> {
    std::env::var(ENV)
        .ok()
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty())
}

/// Issues a random token for a launch in `project` and records it host-side. Returns the token.
pub fn issue(data_dir: &Path, project: &Path) -> Result<String, String> {
    let token = random_token()?;
    let project = project.canonicalize().unwrap_or_else(|_| project.to_path_buf());
    let directory = dir(data_dir);
    create_private_dir(&directory)?;
    prune(&directory);
    let path = directory.join(&token);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .map_err(|error| format!("could not write the sandbox token file {}: {error}", path.display()))?;
    file.write_all(project.to_string_lossy().as_bytes())
        .map_err(|error| format!("could not write the sandbox token file {}: {error}", path.display()))?;
    Ok(token)
}

/// The canonical project a token was issued for, or `None` when the token is unknown, malformed
/// or expired.
pub fn project(data_dir: &Path, token: &str) -> Option<PathBuf> {
    if !valid_token(token) {
        return None;
    }
    let path = file(data_dir, token);
    let metadata = fs::metadata(&path).ok()?;
    let age = metadata
        .modified()
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0);
    if age > MAX_AGE_MS {
        return None;
    }
    let project = fs::read_to_string(&path).ok()?;
    let project = project.trim();
    (!project.is_empty()).then(|| PathBuf::from(project))
}

fn create_private_dir(directory: &Path) -> Result<(), String> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)
        .map_err(|error| format!("could not create the sandbox token folder {}: {error}", directory.display()))?;
    fs::set_permissions(directory, fs::Permissions::from_mode(0o700))
        .map_err(|error| format!("could not restrict the sandbox token folder {}: {error}", directory.display()))
}

fn prune(directory: &Path) {
    let Ok(entries) = fs::read_dir(directory) else { return };
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .ok()
            .and_then(|metadata| metadata.modified().ok())
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|elapsed| elapsed.as_millis() as i64 > MAX_AGE_MS);
        if old {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// A token is 32 random bytes as lowercase hex; anything else is not a token we issued.
fn valid_token(token: &str) -> bool {
    token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn random_token() -> Result<String, String> {
    use std::io::Read;

    let mut bytes = [0_u8; 32];
    fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .map_err(|error| format!("could not generate a sandbox token: {error}"))?;
    let mut token = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(token, "{byte:02x}");
    }
    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::atomic::{AtomicU64, Ordering},
        time::{Duration, SystemTime},
    };

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "jgt-sandbox-token-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn issues_a_random_token_bound_to_the_canonical_project() {
        let temp = TempDir::new();
        let data_dir = temp.0.join("data");
        let project = temp.0.join("project");
        fs::create_dir_all(&project).unwrap();

        let a = issue(&data_dir, &project).unwrap();
        let b = issue(&data_dir, &project).unwrap();
        assert_ne!(a, b, "every launch gets its own token");
        assert_eq!(project_for(&data_dir, &a), Some(project.canonicalize().unwrap()));
        assert_eq!(project_for(&data_dir, &b), Some(project.canonicalize().unwrap()));
        assert_eq!(project_for(&data_dir, "not-a-token"), None);
        assert_eq!(project_for(&data_dir, ""), None);
        assert_eq!(project_for(&data_dir, "../../teams.toml"), None);

        let mode = fs::metadata(file(&data_dir, &a)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the token file is private to the host user");
        let mode = fs::metadata(dir(&data_dir)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "the token folder is private to the host user");
    }

    #[test]
    fn expires_tokens_that_are_never_used() {
        let temp = TempDir::new();
        let data_dir = temp.0.join("data");
        let project = temp.0.join("project");
        fs::create_dir_all(&project).unwrap();
        let token = issue(&data_dir, &project).unwrap();

        let old = SystemTime::now() - Duration::from_millis(MAX_AGE_MS as u64 + 1);
        fs::File::options()
            .write(true)
            .open(file(&data_dir, &token))
            .unwrap()
            .set_modified(old)
            .unwrap();

        assert_eq!(project_for(&data_dir, &token), None);
    }

    /// Name the function under test without shadowing the `project` module helper.
    fn project_for(data_dir: &Path, token: &str) -> Option<PathBuf> {
        project(data_dir, token)
    }
}
