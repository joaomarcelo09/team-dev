//! Host-only repository identities used by trusted merge verification.
//!
//! The store lives outside project folders, in a private subdirectory of the host data directory.
//! It contains repository identity only; no credential fields are accepted by its format or API.

use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

#[cfg(unix)]
use std::os::unix::{
    fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    io::AsRawFd,
};

const STORE_DIR: &str = "repository-identities";
const STORE_FILE: &str = "identities.toml";
const LEGACY_STORE_VERSION: u32 = 1;
const STORE_VERSION: u32 = 2;

/// The provider associated with a trusted repository.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RepositoryProvider {
    GitHub,
    GitLab,
}

/// One immutable binding from a canonical workspace to a provider repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepositoryIdentity {
    workspace: PathBuf,
    provider: RepositoryProvider,
    hostname: String,
    repository: String,
}

impl RepositoryIdentity {
    pub fn new(
        workspace: &Path,
        provider: RepositoryProvider,
        hostname: impl Into<String>,
        repository: impl Into<String>,
    ) -> io::Result<Self> {
        let identity = Self {
            workspace: canonical_workspace(workspace)?,
            provider,
            hostname: hostname.into(),
            repository: repository.into(),
        };
        identity.validate_fields()?;
        Ok(identity)
    }

    /// Builds a trusted identity from a normal GitHub.com or GitLab.com origin URL.
    ///
    /// The provider is selected only by the fixed public-host mapping below. Self-hosted
    /// GitHub/GitLab instances and URL forms with credentials or ambiguous authority are rejected.
    pub fn from_origin(workspace: &Path, origin: &str) -> io::Result<Self> {
        let (provider, hostname, repository) = parse_repository_origin(origin)?;
        Self::new(workspace, provider, hostname, repository)
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub fn provider(&self) -> RepositoryProvider {
        self.provider
    }

    pub fn hostname(&self) -> &str {
        &self.hostname
    }

    pub fn repository(&self) -> &str {
        &self.repository
    }

    fn validate_fields(&self) -> io::Result<()> {
        validate_hostname(&self.hostname)?;
        validate_repository(&self.repository, self.provider)
    }
}

/// A separate persistent host-data-dir store for trusted repository identities.
#[derive(Clone, Debug)]
pub struct RepositoryIdentityStore {
    data_dir: PathBuf,
}

impl RepositoryIdentityStore {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
        }
    }

    /// The state file path, primarily useful for host diagnostics and tests.
    pub fn file(&self) -> PathBuf {
        self.data_dir.join(STORE_DIR).join(STORE_FILE)
    }

    /// Serializes first-time identity registration with sandbox session registration in the hub.
    pub fn registration_lock(&self) -> io::Result<RepositoryIdentityRegistrationLock> {
        let metadata = fs::symlink_metadata(&self.data_dir)?;
        validate_directory(&metadata, false)?;
        let path = self.data_dir.join("repository-identity-registration.lock");
        acquire_lock_file(&path).map(|lock| RepositoryIdentityRegistrationLock { _lock: lock })
    }

    /// Records an identity once. Repeating the identical registration is harmless; any attempted
    /// change to an existing workspace binding is refused.
    pub fn register(&self, identity: RepositoryIdentity) -> io::Result<()> {
        identity.validate_fields()?;
        if canonical_workspace(&identity.workspace)? != identity.workspace {
            return Err(invalid_data("workspace is not canonical"));
        }

        self.ensure_store_dir(true)?;
        let _lock = self.acquire_lock()?;
        let mut state = self.load_locked()?;
        if state.blocked_workspaces.contains(&identity.workspace) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "workspace repository identity is blocked",
            ));
        }
        if let Some(existing) = state.identities.get(&identity.workspace) {
            if existing == &identity {
                return Ok(());
            }
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "workspace already has a different repository identity",
            ));
        }

        state
            .identities
            .insert(identity.workspace.clone(), identity);
        self.save_locked(&state)
    }

    /// Blocks lookup and future registration after the host sees an unsafe or changed origin.
    /// The original identity remains stored for review and is never replaced implicitly.
    pub fn block(&self, workspace: &Path) -> io::Result<()> {
        let workspace = canonical_workspace(workspace)?;
        self.ensure_store_dir(true)?;
        let _lock = self.acquire_lock()?;
        let mut state = self.load_locked()?;
        if state.blocked_workspaces.insert(workspace) {
            self.save_locked(&state)?;
        }
        Ok(())
    }

    /// Reads the identity for an exact canonical workspace. Invalid, unsafe, or corrupt state is
    /// returned as an error so callers can fail closed.
    pub fn lookup(&self, workspace: &Path) -> io::Result<Option<RepositoryIdentity>> {
        let workspace = canonical_workspace(workspace)?;
        if !self.ensure_store_dir(false)? {
            return Ok(None);
        }
        let _lock = self.acquire_lock()?;
        let mut state = self.load_locked()?;
        if state.blocked_workspaces.contains(&workspace) {
            return Ok(None);
        }
        Ok(state.identities.remove(&workspace))
    }

    fn ensure_store_dir(&self, create: bool) -> io::Result<bool> {
        match fs::symlink_metadata(&self.data_dir) {
            Ok(metadata) => validate_directory(&metadata, false)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound && !create => return Ok(false),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::create_dir_all(&self.data_dir)?;
                let metadata = fs::symlink_metadata(&self.data_dir)?;
                validate_directory(&metadata, false)?;
            }
            Err(error) => return Err(error),
        }

        let dir = self.data_dir.join(STORE_DIR);
        match fs::symlink_metadata(&dir) {
            Ok(metadata) => {
                validate_directory(&metadata, true)?;
                Ok(true)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound && !create => Ok(false),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match create_private_directory(&dir) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error),
                }
                validate_directory(&fs::symlink_metadata(&dir)?, true)?;
                Ok(true)
            }
            Err(error) => Err(error),
        }
    }

    fn acquire_lock(&self) -> io::Result<StoreLock> {
        let path = self.data_dir.join(STORE_DIR).join(".lock");
        acquire_lock_file(&path)
    }

    fn load_locked(&self) -> io::Result<IdentityState> {
        let path = self.file();
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(IdentityState::default());
            }
            Err(error) => return Err(error),
        };
        validate_metadata(&metadata, 0o600)?;

        let mut file = open_readonly_nofollow(&path)?;
        validate_regular_file(&file, 0o600)?;
        let mut contents = String::new();
        file.read_to_string(&mut contents)?;
        let state: IdentityFile =
            toml::from_str(&contents).map_err(|_| invalid_data("corrupt identity state"))?;
        if state.version != LEGACY_STORE_VERSION && state.version != STORE_VERSION {
            return Err(invalid_data("unsupported identity state version"));
        }

        let mut identities = BTreeMap::new();
        for record in state.identities {
            let workspace = canonical_workspace_string(&record.workspace)?;
            let identity = RepositoryIdentity {
                workspace: workspace.clone(),
                provider: record.provider,
                hostname: record.hostname,
                repository: record.repository,
            };
            identity.validate_fields()?;
            if identities.insert(workspace, identity).is_some() {
                return Err(invalid_data("duplicate workspace identity"));
            }
        }
        let mut blocked_workspaces = BTreeSet::new();
        for value in state.blocked_workspaces {
            let workspace = canonical_workspace_string(&value)?;
            if !blocked_workspaces.insert(workspace) {
                return Err(invalid_data("duplicate blocked workspace identity"));
            }
        }
        Ok(IdentityState {
            identities,
            blocked_workspaces,
        })
    }

    fn save_locked(&self, state: &IdentityState) -> io::Result<()> {
        static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

        let state = IdentityFile {
            version: STORE_VERSION,
            identities: state
                .identities
                .values()
                .map(IdentityRecord::from)
                .collect(),
            blocked_workspaces: state
                .blocked_workspaces
                .iter()
                .map(|workspace| workspace.to_string_lossy().into_owned())
                .collect(),
        };
        let contents = toml::to_string_pretty(&state).map_err(io::Error::other)?;
        let path = self.file();
        let counter = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let temp = path.with_extension(format!("tmp-{}-{counter}", std::process::id()));
        let result = (|| {
            let mut file = open_new_private_file(&temp)?;
            file.write_all(contents.as_bytes())?;
            file.sync_all()?;
            fs::rename(&temp, &path)?;
            sync_directory(path.parent().expect("identity state has a parent"))
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
    }
}

/// Holds the host-side registration lock until dropped.
pub struct RepositoryIdentityRegistrationLock {
    _lock: StoreLock,
}

fn acquire_lock_file(path: &Path) -> io::Result<StoreLock> {
    #[cfg(unix)]
    {
        let file = open_lock_file(path)?;
        validate_regular_file(&file, 0o600)?;

        loop {
            // SAFETY: the descriptor stays open for the lifetime of the lock guard.
            let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if result == 0 {
                break;
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
        Ok(StoreLock { file })
    }

    #[cfg(not(unix))]
    {
        let file = acquire_exclusive_lock_file(path)?;
        Ok(StoreLock {
            file: Some(file),
            path: path.to_path_buf(),
        })
    }
}

#[derive(Default)]
struct IdentityState {
    identities: BTreeMap<PathBuf, RepositoryIdentity>,
    blocked_workspaces: BTreeSet<PathBuf>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct IdentityFile {
    version: u32,
    identities: Vec<IdentityRecord>,
    #[serde(default)]
    blocked_workspaces: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct IdentityRecord {
    workspace: String,
    provider: RepositoryProvider,
    hostname: String,
    repository: String,
}

impl From<&RepositoryIdentity> for IdentityRecord {
    fn from(identity: &RepositoryIdentity) -> Self {
        Self {
            workspace: identity.workspace.to_string_lossy().into_owned(),
            provider: identity.provider,
            hostname: identity.hostname.clone(),
            repository: identity.repository.clone(),
        }
    }
}

fn canonical_workspace(path: &Path) -> io::Result<PathBuf> {
    if !path.is_absolute() || !has_only_normal_components(path) {
        return Err(invalid_input(
            "workspace path must be canonical and absolute",
        ));
    }
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(invalid_input("workspace must be a regular directory"));
    }
    let canonical = path.canonicalize()?;
    if canonical.as_os_str() != path.as_os_str() {
        return Err(invalid_input("workspace path is not canonical"));
    }
    if canonical.to_str().is_none() {
        return Err(invalid_input("workspace path is not valid UTF-8"));
    }
    Ok(canonical)
}

fn canonical_workspace_string(value: &str) -> io::Result<PathBuf> {
    let path = PathBuf::from(value);
    if path.to_string_lossy() != value || !path.is_absolute() || !has_only_normal_components(&path)
    {
        return Err(invalid_data("stored workspace path is not canonical"));
    }
    Ok(path)
}

fn has_only_normal_components(path: &Path) -> bool {
    let components: Vec<_> = path.components().collect();
    if components.len() < 2 {
        return false;
    }
    let mut normalized = PathBuf::new();
    for component in &components {
        if !matches!(
            component,
            Component::Prefix(_) | Component::RootDir | Component::Normal(_)
        ) {
            return false;
        }
        normalized.push(component.as_os_str());
    }
    normalized.as_os_str() == path.as_os_str()
}

fn validate_hostname(hostname: &str) -> io::Result<()> {
    if hostname.is_empty()
        || hostname.trim() != hostname
        || hostname.len() > 260
        || hostname.contains('@')
        || hostname.contains('/')
        || hostname.contains('\\')
        || hostname.contains("://")
        || hostname.contains('?')
        || hostname.contains('#')
        || looks_like_credential(hostname)
    {
        return Err(invalid_input("invalid repository hostname"));
    }
    let (host, port) = match hostname.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') && !port.is_empty() => (host, Some(port)),
        Some(_) => return Err(invalid_input("invalid repository hostname")),
        None => (hostname, None),
    };
    if let Some(port) = port {
        if !port.bytes().all(|byte| byte.is_ascii_digit())
            || port.parse::<u16>().ok().filter(|port| *port > 0).is_none()
        {
            return Err(invalid_input("invalid repository hostname"));
        }
    }
    if host.is_empty() || host.len() > 253 || host.starts_with('.') || host.ends_with('.') {
        return Err(invalid_input("invalid repository hostname"));
    }
    let valid_labels = host.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    });
    if !valid_labels {
        return Err(invalid_input("invalid repository hostname"));
    }
    Ok(())
}

fn parse_repository_origin(origin: &str) -> io::Result<(RepositoryProvider, String, String)> {
    if origin.is_empty()
        || origin.trim() != origin
        || origin
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
    {
        return Err(invalid_input("unsupported or unsafe repository origin"));
    }

    let (protocol, authority, path) = if let Some(url) = origin.strip_prefix("https://") {
        let (authority, path) = url
            .split_once('/')
            .ok_or_else(|| invalid_input("unsupported or unsafe repository origin"))?;
        (OriginProtocol::Https, authority, path)
    } else if let Some(url) = origin.strip_prefix("ssh://") {
        let (authority, path) = url
            .split_once('/')
            .ok_or_else(|| invalid_input("unsupported or unsafe repository origin"))?;
        (OriginProtocol::SshUrl, authority, path)
    } else {
        let (authority, path) = origin
            .split_once(':')
            .ok_or_else(|| invalid_input("unsupported or unsafe repository origin"))?;
        (OriginProtocol::Scp, authority, path)
    };

    if authority.is_empty()
        || path.is_empty()
        || authority.contains(['/', '?', '#', '\\'])
        || path.contains(['?', '#', '\\', '%', '@'])
    {
        return Err(invalid_input("unsupported or unsafe repository origin"));
    }

    let (hostname, port) = match protocol {
        OriginProtocol::Https => {
            if authority.contains('@') {
                return Err(invalid_input("unsupported or unsafe repository origin"));
            }
            parse_host_port(authority)?
        }
        OriginProtocol::SshUrl => {
            let (username, host) = authority
                .split_once('@')
                .ok_or_else(|| invalid_input("unsupported or unsafe repository origin"))?;
            if username != "git" || host.contains('@') {
                return Err(invalid_input("unsupported or unsafe repository origin"));
            }
            parse_host_port(host)?
        }
        OriginProtocol::Scp => {
            let host = authority
                .strip_prefix("git@")
                .ok_or_else(|| invalid_input("unsupported or unsafe repository origin"))?;
            if host.contains('@') || host.contains(':') {
                return Err(invalid_input("unsupported or unsafe repository origin"));
            }
            (host, None)
        }
    };

    let (provider, hostname) = match hostname.to_ascii_lowercase().as_str() {
        "github.com" => (RepositoryProvider::GitHub, "github.com"),
        "gitlab.com" => (RepositoryProvider::GitLab, "gitlab.com"),
        _ => return Err(invalid_input("unsupported or unsafe repository origin")),
    };
    let expected_port = match protocol {
        OriginProtocol::Https => 443,
        OriginProtocol::SshUrl => 22,
        OriginProtocol::Scp => 0,
    };
    if port.is_some_and(|port| port != expected_port) {
        return Err(invalid_input("unsupported or unsafe repository origin"));
    }
    let repository = path.strip_suffix(".git").unwrap_or(path);
    validate_repository(repository, provider)?;
    Ok((provider, hostname.to_string(), repository.to_string()))
}

#[derive(Clone, Copy)]
enum OriginProtocol {
    Https,
    SshUrl,
    Scp,
}

fn parse_host_port(authority: &str) -> io::Result<(&str, Option<u16>)> {
    match authority.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') && !port.is_empty() => {
            let port = port
                .parse::<u16>()
                .ok()
                .filter(|port| *port > 0)
                .ok_or_else(|| invalid_input("unsupported or unsafe repository origin"))?;
            Ok((host, Some(port)))
        }
        Some(_) => Err(invalid_input("unsupported or unsafe repository origin")),
        None => Ok((authority, None)),
    }
}

fn validate_repository(repository: &str, provider: RepositoryProvider) -> io::Result<()> {
    let segments: Vec<_> = repository.split('/').collect();
    let correct_depth = match provider {
        RepositoryProvider::GitHub => segments.len() == 2,
        RepositoryProvider::GitLab => segments.len() >= 2,
    };
    let safe_segments = segments.iter().all(|segment| {
        !segment.is_empty()
            && *segment != "."
            && *segment != ".."
            && !looks_like_credential(segment)
            && segment
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    });
    if !correct_depth || !safe_segments {
        return Err(invalid_input("invalid repository path"));
    }
    Ok(())
}

fn looks_like_credential(value: &str) -> bool {
    let value = value.to_ascii_lowercase();
    [
        "token",
        "secret",
        "password",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "github_pat_",
        "glpat-",
        "gldt-",
        "glrt-",
        "glcbt-",
        "glsoat-",
        "gloas-",
    ]
    .iter()
    .any(|marker| value.contains(marker))
}

fn invalid_input(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn invalid_data(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn validate_directory(metadata: &fs::Metadata, private: bool) -> io::Result<()> {
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(invalid_data(
            "identity store directory is not a regular directory",
        ));
    }
    #[cfg(unix)]
    if metadata.uid() != unsafe { libc::geteuid() }
        || (private && metadata.mode() & 0o7777 != 0o700)
    {
        return Err(invalid_data(
            "identity store directory is not private to this user",
        ));
    }
    #[cfg(not(unix))]
    let _ = private;
    Ok(())
}

#[cfg(unix)]
fn create_private_directory(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.mode(0o700);
    builder.create(path)
}

#[cfg(not(unix))]
fn create_private_directory(path: &Path) -> io::Result<()> {
    fs::create_dir(path)
}

fn validate_metadata(metadata: &fs::Metadata, mode: u32) -> io::Result<()> {
    if !metadata.is_file() {
        return Err(invalid_data("identity state is not a regular file"));
    }
    #[cfg(unix)]
    if metadata.mode() & 0o7777 != mode
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.nlink() != 1
    {
        return Err(invalid_data(
            "identity state permissions or owner are unsafe",
        ));
    }
    #[cfg(not(unix))]
    let _ = mode;
    Ok(())
}

fn validate_regular_file(file: &File, mode: u32) -> io::Result<()> {
    let metadata = file.metadata()?;
    validate_metadata(&metadata, mode)
}

#[cfg(unix)]
fn open_lock_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    options
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    options.open(path)
}

#[cfg(not(unix))]
fn acquire_exclusive_lock_file(path: &Path) -> io::Result<File> {
    for _ in 0..500 {
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)
        {
            Ok(file) => return Ok(file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::WouldBlock,
        "repository identity store is locked",
    ))
}

fn open_readonly_nofollow(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    options.open(path)
}

fn open_new_private_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    options.open(path)
}

fn sync_directory(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

#[cfg(unix)]
struct StoreLock {
    file: File,
}

#[cfg(not(unix))]
struct StoreLock {
    file: Option<File>,
    path: PathBuf,
}

#[cfg(unix)]
impl Drop for StoreLock {
    fn drop(&mut self) {
        // SAFETY: the descriptor is owned by this guard and released immediately after unlock.
        let _ = unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
    }
}

#[cfg(not(unix))]
impl Drop for StoreLock {
    fn drop(&mut self) {
        drop(self.file.take());
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::Barrier,
        sync::atomic::{AtomicU64, Ordering},
        thread,
    };

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "jgt-repository-identity-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn project(temp: &TempDir, name: &str) -> PathBuf {
        let path = temp.0.join(name);
        fs::create_dir_all(&path).unwrap();
        path.canonicalize().unwrap()
    }

    fn identity(workspace: &Path, hostname: &str) -> RepositoryIdentity {
        RepositoryIdentity::new(
            workspace,
            RepositoryProvider::GitHub,
            hostname,
            "acme/project",
        )
        .unwrap()
    }

    #[test]
    fn identity_survives_store_restart_and_identical_registration() {
        let temp = TempDir::new();
        let workspace = project(&temp, "project");
        let store = RepositoryIdentityStore::new(temp.0.join("data"));
        let expected = identity(&workspace, "github.example.test");

        store.register(expected.clone()).unwrap();
        store.register(expected.clone()).unwrap();
        let reopened = RepositoryIdentityStore::new(temp.0.join("data"));

        assert_eq!(reopened.lookup(&workspace).unwrap(), Some(expected));
    }

    #[test]
    fn loads_legacy_identity_state_without_blocked_workspaces() {
        let temp = TempDir::new();
        let workspace = project(&temp, "project");
        let store = RepositoryIdentityStore::new(temp.0.join("data"));
        let expected = identity(&workspace, "github.example.test");
        store.register(expected.clone()).unwrap();

        let current = fs::read_to_string(store.file()).unwrap();
        let legacy = current
            .lines()
            .filter(|line| !line.starts_with("blocked_workspaces = "))
            .map(|line| {
                if line == "version = 2" {
                    "version = 1"
                } else {
                    line
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(store.file(), legacy).unwrap();

        assert_eq!(store.lookup(&workspace).unwrap(), Some(expected));
    }

    #[test]
    fn concurrent_identical_registrations_keep_one_binding() {
        let temp = TempDir::new();
        let workspace = project(&temp, "project");
        let data_dir = temp.0.join("data");
        let expected = identity(&workspace, "github.example.test");
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let store = RepositoryIdentityStore::new(data_dir.clone());
                let expected = expected.clone();
                thread::spawn(move || store.register(expected))
            })
            .collect();

        for thread in threads {
            thread.join().unwrap().unwrap();
        }
        assert_eq!(
            RepositoryIdentityStore::new(data_dir)
                .lookup(&workspace)
                .unwrap(),
            Some(expected)
        );
    }

    #[test]
    fn concurrent_different_registrations_cannot_replace_the_winner() {
        let temp = TempDir::new();
        let workspace = project(&temp, "project");
        let data_dir = temp.0.join("data");
        let barrier = std::sync::Arc::new(Barrier::new(2));
        let candidates = [
            identity(&workspace, "github.example.test"),
            identity(&workspace, "github.other.test"),
        ];
        let threads: Vec<_> = candidates
            .into_iter()
            .map(|candidate| {
                let store = RepositoryIdentityStore::new(data_dir.clone());
                let barrier = barrier.clone();
                thread::spawn(move || {
                    barrier.wait();
                    (candidate.clone(), store.register(candidate))
                })
            })
            .collect();

        let results: Vec<_> = threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect();
        assert_eq!(
            results.iter().filter(|(_, result)| result.is_ok()).count(),
            1
        );
        assert_eq!(
            results
                .iter()
                .filter(|(_, result)| {
                    result
                        .as_ref()
                        .is_err_and(|error| error.kind() == io::ErrorKind::AlreadyExists)
                })
                .count(),
            1
        );
        let stored = RepositoryIdentityStore::new(data_dir)
            .lookup(&workspace)
            .unwrap()
            .unwrap();
        assert!(results.iter().any(|(identity, _)| identity == &stored));
    }

    #[test]
    fn refusing_replacement_leaves_original_binding_unchanged() {
        let temp = TempDir::new();
        let workspace = project(&temp, "project");
        let store = RepositoryIdentityStore::new(temp.0.join("data"));
        let original = identity(&workspace, "github.example.test");
        store.register(original.clone()).unwrap();

        let replacement = identity(&workspace, "github.other.test");
        assert_eq!(
            store.register(replacement).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(store.lookup(&workspace).unwrap(), Some(original));
    }

    #[test]
    fn blocking_a_binding_closes_lookup_without_replacing_the_saved_identity() {
        let temp = TempDir::new();
        let workspace = project(&temp, "project");
        let store = RepositoryIdentityStore::new(temp.0.join("data"));
        let original = identity(&workspace, "github.example.test");
        store.register(original.clone()).unwrap();

        store.block(&workspace).unwrap();
        assert_eq!(store.lookup(&workspace).unwrap(), None);
        assert_eq!(
            store
                .register(identity(&workspace, "gitlab.example.test"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        let saved_state = fs::read_to_string(store.file()).unwrap();
        assert!(saved_state.contains("github.example.test"));
        assert!(!saved_state.contains("gitlab.example.test"));
        assert!(saved_state.contains(workspace.to_str().unwrap()));
        assert!(saved_state.contains("blocked_workspaces"));
    }

    #[test]
    fn parses_supported_github_and_gitlab_origin_forms() {
        let temp = TempDir::new();
        let workspace = project(&temp, "project");
        let cases = [
            (
                "https://github.com/acme/project.git",
                RepositoryProvider::GitHub,
                "github.com",
                "acme/project",
            ),
            (
                "git@github.com:acme/project",
                RepositoryProvider::GitHub,
                "github.com",
                "acme/project",
            ),
            (
                "ssh://git@github.com:22/acme/project.git",
                RepositoryProvider::GitHub,
                "github.com",
                "acme/project",
            ),
            (
                "https://GitLab.com:443/engineering/platform/app.git",
                RepositoryProvider::GitLab,
                "gitlab.com",
                "engineering/platform/app",
            ),
            (
                "git@gitlab.com:engineering/platform/app.git",
                RepositoryProvider::GitLab,
                "gitlab.com",
                "engineering/platform/app",
            ),
            (
                "ssh://git@gitlab.com/engineering/platform/app",
                RepositoryProvider::GitLab,
                "gitlab.com",
                "engineering/platform/app",
            ),
        ];

        for (origin, provider, hostname, repository) in cases {
            let identity = RepositoryIdentity::from_origin(&workspace, origin).unwrap();
            assert_eq!(identity.provider(), provider, "{origin}");
            assert_eq!(identity.hostname(), hostname, "{origin}");
            assert_eq!(identity.repository(), repository, "{origin}");
        }
    }

    #[test]
    fn rejects_unsupported_ambiguous_credential_bearing_and_unsafe_origins() {
        let temp = TempDir::new();
        let workspace = project(&temp, "project");
        for origin in [
            "https://user:placeholder@github.com/acme/project.git",
            "ssh://git:placeholder@github.com/acme/project.git",
            "http://github.com/acme/project.git",
            "https://github.com.example.test/acme/project.git",
            "https://github.example.test/acme/project.git",
            "https://gitlab.internal.test/acme/project.git",
            "https://github.com:444/acme/project.git",
            "git@github.com:acme/project?view=1",
            "git@github.com:acme/../project.git",
            "git@github.com:acme//project.git",
            "git@github.com:acme/project/repository.git",
            "https://github.com/acme/ghp_placeholder",
            "https://github.com/acme/project.git\nhttps://github.com/other/repo.git",
        ] {
            assert!(
                RepositoryIdentity::from_origin(&workspace, origin).is_err(),
                "{origin}"
            );
        }
    }

    #[test]
    fn rejects_invalid_identity_and_noncanonical_workspaces() {
        let temp = TempDir::new();
        let workspace = project(&temp, "project");

        for (hostname, repository) in [
            ("https://user:token@github.example.test", "acme/project"),
            ("github.example.test", "../acme/project"),
            (
                "github.example.test",
                "https://user:token@github.example.test/acme/project",
            ),
            ("github.example.test", "acme/ghp_exampletoken"),
            ("token.example.test", "acme/project"),
        ] {
            assert!(
                RepositoryIdentity::new(
                    &workspace,
                    RepositoryProvider::GitHub,
                    hostname,
                    repository,
                )
                .is_err()
            );
        }

        let traversing = temp.0.join("unused/../project");
        assert!(
            RepositoryIdentity::new(
                &traversing,
                RepositoryProvider::GitHub,
                "github.example.test",
                "acme/project",
            )
            .is_err()
        );
    }

    #[test]
    fn corrupt_or_unknown_state_fails_closed() {
        let temp = TempDir::new();
        let workspace = project(&temp, "project");
        let store = RepositoryIdentityStore::new(temp.0.join("data"));
        store
            .register(identity(&workspace, "github.example.test"))
            .unwrap();
        fs::write(
            store.file(),
            "version = 1\ncredential = 'must be rejected'\n",
        )
        .unwrap();

        assert_eq!(
            store.lookup(&workspace).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            store
                .register(identity(&project(&temp, "other"), "github.example.test"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_state_and_workspace_paths() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new();
        let workspace = project(&temp, "project");
        let alias = temp.0.join("project-alias");
        symlink(&workspace, &alias).unwrap();
        let store = RepositoryIdentityStore::new(temp.0.join("data"));
        assert!(store.lookup(&alias).is_err());
        store
            .register(identity(&workspace, "github.example.test"))
            .unwrap();

        let outside = temp.0.join("outside.toml");
        fs::write(&outside, "version = 1\nidentities = []\n").unwrap();
        fs::remove_file(store.file()).unwrap();
        symlink(outside, store.file()).unwrap();
        assert!(store.lookup(&workspace).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_nonregular_store_state() {
        let temp = TempDir::new();
        let workspace = project(&temp, "project");
        let store = RepositoryIdentityStore::new(temp.0.join("data"));
        store
            .register(identity(&workspace, "github.example.test"))
            .unwrap();
        fs::remove_file(store.file()).unwrap();
        fs::create_dir(store.file()).unwrap();

        assert!(store.lookup(&workspace).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_state_without_host_only_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let temp = TempDir::new();
        let workspace = project(&temp, "project");
        let store = RepositoryIdentityStore::new(temp.0.join("data"));
        store
            .register(identity(&workspace, "github.example.test"))
            .unwrap();
        assert_eq!(fs::metadata(store.file()).unwrap().mode() & 0o777, 0o600);
        assert_eq!(
            fs::metadata(store.file().parent().unwrap()).unwrap().mode() & 0o777,
            0o700
        );
        fs::set_permissions(store.file(), fs::Permissions::from_mode(0o644)).unwrap();

        assert_eq!(
            store.lookup(&workspace).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
