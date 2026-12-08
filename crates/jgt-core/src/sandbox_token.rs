//! Host-issued session launch credentials. Only the host can create the private records.
//! The hub stores a separate launch identifier for registration and replay checks.
//! Bubblewrap mounts a single bearer read-only inside each sandbox.

use std::{
    fs,
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

/// Environment variable carrying the token to the process inside the sandbox.
pub const ENV: &str = "JGT_SANDBOX_TOKEN";

/// Coordinator credential on the host listener. It never selects the sandbox socket.
pub const HOST_ENV: &str = "JGT_HOST_COORDINATOR";
pub const RESUME_ENV: &str = "JGT_RESUME_EXTERNAL";
pub const EXECUTOR_ENV: &str = "JGT_EXECUTOR_CREDENTIAL";

pub fn executor_from_env() -> Option<String> {
    executor_credential(std::env::var(EXECUTOR_ENV)).ok().flatten()
}

pub fn coordinator_credential() -> Option<String> {
    match executor_credential(std::env::var(EXECUTOR_ENV)) {
        Ok(Some(token)) => Some(token),
        Ok(None) => from_env().or_else(|| std::env::var(HOST_ENV).ok()),
        Err(()) => None,
    }
}

fn executor_credential(value: Result<String, std::env::VarError>) -> Result<Option<String>, ()> {
    match value {
        Ok(token) if valid_token(&token) => Ok(Some(token)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        _ => Err(()),
    }
}

/// Private handoff from the hub to the host worker runner. Never passed into the sandbox.
pub const WORKER_ENV: &str = "JGT_WORKER_LAUNCH";

/// A single private file is mounted at this fixed location in a new sandbox.
pub const MOUNT: &str = "/run/jgt-session";
pub const MOUNT_ENV: &str = "JGT_SESSION_MOUNTED";

/// HTTP header every request on the sandbox hub socket must carry.
pub const HEADER: &str = "x-jgt-sandbox-token";
pub const REQUEST_HEADER: &str = "x-jgt-launch-request";

pub fn request_id() -> Result<String, String> {
    Ok(format!("{}.{}", crate::now_ms(), random_token()?))
}

/// How long a token stays valid. A sandbox uses its token for every request it makes, so the age
/// only bounds abandoned entries: old files are pruned instead of growing the folder forever.
const MAX_AGE_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// The folder holding the tokens under `data_dir`.
pub fn dir(data_dir: &Path) -> PathBuf {
    data_dir.join("sandbox-tokens")
}

/// The file holding one token under `data_dir`.
pub fn file(data_dir: &Path, token: &str) -> PathBuf {
    use sha2::{Digest, Sha256};

    dir(data_dir).join(format!("sha256-{:x}", Sha256::digest(token.as_bytes())))
}

/// The token in this process's environment, if this process runs inside a sandbox.
pub fn from_env() -> Option<String> {
    if std::env::var_os(MOUNT_ENV).is_some() {
        return fs::read_to_string(MOUNT)
            .ok()
            .filter(|value| valid_token(value));
    }
    std::env::var(ENV)
        .ok()
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty())
}

/// Whether the current process carries a sandbox capability, without exposing the token value.
pub fn is_present() -> bool {
    std::env::var_os(ENV).is_some() || std::env::var_os(MOUNT_ENV).is_some()
}

/// Host-only launch metadata. The identifier can be persisted without storing the bearer.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Launch {
    pub id: String,
    pub project: PathBuf,
    pub role: Option<String>,
    pub parent: Option<String>,
    pub external_id: Option<String>,
    pub resume: bool,
    pub host: bool,
    pub harness: Option<crate::Harness>,
    #[serde(default)]
    pub executor_parent: Option<String>,
    #[serde(default)]
    pub supervisor: bool,
}

pub fn issue_launch(
    data_dir: &Path,
    project: &Path,
    role: Option<&str>,
    parent: Option<&str>,
    external_id: Option<&str>,
    resume: bool,
) -> Result<(String, Launch), String> {
    issue_launch_for_harness(data_dir, project, role, parent, external_id, resume, crate::Harness::ClaudeCode)
}

pub fn issue_launch_for_harness(
    data_dir: &Path, project: &Path, role: Option<&str>, parent: Option<&str>,
    external_id: Option<&str>, resume: bool, harness: crate::Harness,
) -> Result<(String, Launch), String> {
    let launch = Launch {
        id: random_token()?,
        project: project
            .canonicalize()
            .map_err(|_| "unknown launch project")?,
        role: role.map(str::to_owned),
        parent: parent.map(str::to_owned),
        external_id: external_id.map(str::to_owned),
        resume,
        host: false,
        harness: (role == Some(crate::COORDINATOR)).then_some(harness),
        executor_parent: None,
        supervisor: false,
    };
    store_launch(data_dir, launch)
}

pub fn issue_host_coordinator(
    data_dir: &Path,
    project: &Path,
    resume: Option<&str>,
    harness: crate::Harness,
) -> Result<String, String> {
    let launch = Launch {
        id: random_token()?,
        project: project
            .canonicalize()
            .map_err(|_| "unknown coordinator project")?,
        role: Some(crate::COORDINATOR.into()),
        parent: None,
        external_id: resume.map(str::to_owned),
        resume: resume.is_some(),
        host: true,
        harness: Some(harness),
        executor_parent: None,
        supervisor: false,
    };
    Ok(store_launch(data_dir, launch)?.0)
}

pub fn issue_workspace_supervisor(
    data_dir: &Path,
    project: &Path,
    external_id: &str,
    resume: bool,
    harness: crate::Harness,
    sandboxed: bool,
) -> Result<(String, Launch), String> {
    store_launch(data_dir, Launch {
        id: random_token()?,
        project: project.canonicalize().map_err(|_| "unknown coordinator project")?,
        role: Some(crate::COORDINATOR.into()),
        parent: None,
        external_id: Some(external_id.into()),
        resume,
        host: !sandboxed,
        harness: Some(harness),
        executor_parent: None,
        supervisor: true,
    })
}

pub fn issue_conversation_executor(data_dir: &Path, parent: &Launch, external_id: &str) -> Result<(String, Launch), String> {
    if parent.role.as_deref() != Some(crate::COORDINATOR) || parent.executor_parent.is_some() || external_id.is_empty() {
        return Err("executor requires a coordinator launch".into());
    }
    let mut launch = parent.clone();
    launch.id = random_token()?;
    launch.external_id = Some(external_id.to_owned());
    launch.executor_parent = Some(parent.id.clone());
    launch.supervisor = false;
    store_launch(data_dir, launch)
}

/// The trusted runner has selected the actual harness. Consume its private handoff before
/// issuing the credential that the harness and its hooks use.
pub fn worker_credential(
    data_dir: &Path,
    grant: &str,
    harness: crate::Harness,
) -> Result<String, String> {
    let mut launch = launch(data_dir, grant).ok_or("invalid worker handoff")?;
    if launch.host
        || launch.parent.is_none()
        || launch.external_id.is_none()
        || launch.harness.is_some()
    {
        return Err("invalid worker handoff".into());
    }
    fs::remove_file(file(data_dir, grant)).map_err(|_| "worker handoff already consumed")?;
    launch.harness = Some(harness.session_harness());
    Ok(store_launch(data_dir, launch)?.0)
}

fn store_launch(data_dir: &Path, launch: Launch) -> Result<(String, Launch), String> {
    let token = random_token()?;
    let directory = dir(data_dir);
    create_private_dir(&directory)?;
    prune(&directory);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(file(data_dir, &token))
        .map_err(|_| "could not create sandbox launch record")?;
    let bytes = serde_json::to_vec(&launch).map_err(|_| "could not encode sandbox launch")?;
    file.write_all(&bytes)
        .map_err(|_| "could not write sandbox launch record")?;
    Ok((token, launch))
}

pub fn launch(data_dir: &Path, token: &str) -> Option<Launch> {
    if !valid_token(token) {
        return None;
    }
    let path = file(data_dir, token);
    let (path, metadata) = match fs::symlink_metadata(&path) {
        Ok(metadata) => (path, metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let legacy = dir(data_dir).join(token);
            let metadata = fs::symlink_metadata(&legacy).ok()?;
            (legacy, metadata)
        }
        Err(_) => return None,
    };
    if !metadata.is_file() {
        return None;
    }
    let age = metadata.modified().ok()?.elapsed().ok()?;
    if age.as_millis() > MAX_AGE_MS as u128 {
        return None;
    }
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

pub fn project(data_dir: &Path, token: &str) -> Option<PathBuf> {
    let launch = launch(data_dir, token)?;
    (!launch.host).then_some(launch.project)
}

/// Only this launch's credential is visible in its mount namespace. Neither the host
/// filename nor bubblewrap's command line contains the bearer.
pub fn mount_source(data_dir: &Path, token: &str) -> Result<PathBuf, String> {
    let launch = launch(data_dir, token).ok_or("invalid sandbox launch")?;
    if launch.supervisor || launch.host {
        return Err("host credential cannot be mounted".into());
    }
    let directory = data_dir.join("sandbox-bearers");
    create_private_dir(&directory)?;
    prune(&directory);
    let path = directory.join(launch.id);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .map_err(|_| "could not prepare sandbox credential mount")?;
    file.write_all(token.as_bytes())
        .map_err(|_| "could not write sandbox credential mount")?;
    Ok(path)
}

fn create_private_dir(directory: &Path) -> Result<(), String> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)
        .map_err(|error| {
            format!(
                "could not create the sandbox token folder {}: {error}",
                directory.display()
            )
        })?;
    fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).map_err(|error| {
        format!(
            "could not restrict the sandbox token folder {}: {error}",
            directory.display()
        )
    })
}

fn prune(directory: &Path) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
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
    token.len() == 64
        && token
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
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
    fn malformed_executor_credential_never_falls_back() {
        assert!(executor_credential(Ok("invalid".into())).is_err());
        assert_eq!(executor_credential(Err(std::env::VarError::NotPresent)).unwrap(), None);
        let placeholder = "a".repeat(64);
        assert_eq!(executor_credential(Ok(placeholder.clone())).unwrap(), Some(placeholder));
    }

    #[test]
    fn host_grants_are_not_mountable_and_bearers_are_not_in_record_names() {
        let temp = TempDir::new();
        let (token, parent) = issue_workspace_supervisor(
            &temp.0, &temp.0, "coordinator", false, crate::Harness::Codex, false,
        ).unwrap();
        let (executor, _) = issue_conversation_executor(&temp.0, &parent, "coordinator").unwrap();
        for bearer in [&token, &executor] {
            assert!(!dir(&temp.0).join(bearer).exists());
            assert!(file(&temp.0, bearer).is_file());
            assert!(launch(&temp.0, bearer).is_some());
            assert!(mount_source(&temp.0, bearer).is_err());
        }
        fs::rename(file(&temp.0, &token), dir(&temp.0).join(&token)).unwrap();
        assert_eq!(launch(&temp.0, &token).unwrap().id, parent.id);
    }

    #[test]
    fn executor_launch_is_bound_to_its_parent() {
        let temp = TempDir::new();
        let (_, parent) = issue_launch_for_harness(&temp.0, &temp.0, Some(crate::COORDINATOR), None, Some("coordinator"), true, crate::Harness::Codex).unwrap();
        let (_, executor) = issue_conversation_executor(&temp.0, &parent, "coordinator").unwrap();
        assert_eq!(executor.executor_parent.as_deref(), Some(parent.id.as_str()));
        assert_eq!(executor.project, parent.project);
        assert_eq!(executor.harness, parent.harness);
        assert!(issue_conversation_executor(&temp.0, &executor, "coordinator").is_err());
    }

    #[test]
    fn issues_a_random_token_bound_to_the_canonical_project() {
        let temp = TempDir::new();
        let data_dir = temp.0.join("data");
        let project = temp.0.join("project");
        fs::create_dir_all(&project).unwrap();

        let a = issue_launch(&data_dir, &project, None, None, None, false)
            .unwrap()
            .0;
        let b = issue_launch(&data_dir, &project, None, None, None, false)
            .unwrap()
            .0;
        assert_ne!(a, b, "every launch gets its own token");
        assert_eq!(
            project_for(&data_dir, &a),
            Some(project.canonicalize().unwrap())
        );
        assert_eq!(
            project_for(&data_dir, &b),
            Some(project.canonicalize().unwrap())
        );
        assert_eq!(project_for(&data_dir, "not-a-token"), None);
        assert_eq!(project_for(&data_dir, ""), None);
        assert_eq!(project_for(&data_dir, "../../teams.toml"), None);

        let mode = fs::metadata(file(&data_dir, &a))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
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
        let token = issue_launch(&data_dir, &project, None, None, None, false)
            .unwrap()
            .0;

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
