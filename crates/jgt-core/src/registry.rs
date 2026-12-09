//! Host-side team registry: which projects are independent teams.
//!
//! The registry lives in jg-team-dev's data directory (`<data dir>/teams.toml`), outside the
//! project folder and never mounted into the sandbox. The project folder, including its
//! `.team/config.toml`, is writable by the sandbox, so that file is never the authority for the
//! sandbox decision. It is read once, on the host, to adopt an existing independent team (see
//! [`crate::config::Team::team_type`]).

use crate::config::TeamType;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

/// The registry file under `data_dir`.
pub fn file(data_dir: &Path) -> PathBuf {
    data_dir.join("teams.toml")
}

fn initialized_file(data_dir: &Path) -> PathBuf {
    data_dir.join("teams.toml.initialized")
}

fn independent_only_file(data_dir: &Path) -> PathBuf {
    data_dir.join("teams.independent-only")
}

pub fn independent_only(data_dir: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(independent_only_file(data_dir)) {
        Ok(metadata) if metadata.file_type().is_file() => Ok(true),
        Ok(_) => Err(io::Error::new(io::ErrorKind::InvalidData, "invalid Independent-only registry marker")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Upgrade the host registry while preserving the owners of existing workspaces.
pub fn enable_independent_only(data_dir: &Path) -> io::Result<()> {
    let _lock = RegistryLock::acquire(data_dir)?;
    let mut teams = load_for_update(data_dir)?;
    let old_len = teams.len();
    let home = canonical(&crate::paths::home_dir());
    teams.retain(|project, _| !home.starts_with(project));
    let legacy_modes = teams.values().any(|mode| *mode == TeamType::Default);
    if legacy_modes {
        let shadowed: Vec<_> = teams.iter().filter_map(|(path, mode)| {
            (*mode == TeamType::Default
                && owner_for_path(&teams, path).is_some_and(|(owner, _)| owner != path))
                .then(|| path.clone())
        }).collect();
        for path in shadowed {
            teams.remove(&path);
        }
        teams.values_mut().for_each(|mode| *mode = TeamType::Independent);
    }
    if legacy_modes || teams.len() != old_len {
        save(data_dir, &teams)?;
    }
    if !independent_only(data_dir)? {
        fs::OpenOptions::new().write(true).create_new(true)
            .open(independent_only_file(data_dir))?.sync_all()?;
    }
    Ok(())
}

#[derive(Debug, Default, Deserialize, Serialize)]
struct Registry {
    teams: BTreeMap<String, TeamType>,
}

/// The canonical project path, used as the registry key.
fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn validate_project_path(path: &Path) -> io::Result<()> {
    if path.as_os_str().is_empty() || !path.is_absolute()
        || path.components().any(|part| matches!(part, std::path::Component::ParentDir | std::path::Component::CurDir))
    {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "team registry project path must be an absolute, nonempty path"));
    }
    Ok(())
}

fn try_load(data_dir: &Path) -> io::Result<BTreeMap<PathBuf, TeamType>> {
    let path = file(data_dir);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if is_initialized(data_dir)? || data_dir.join("jg-team-dev.db").exists() {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "team registry is missing after initialization"));
            }
            return Ok(BTreeMap::new());
        }
        Err(error) => return Err(error),
    };
    mark_initialized(data_dir)?;
    if !metadata.file_type().is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "team registry is not a regular file"));
    }
    let text = fs::read_to_string(&path)?;
    let registry: Registry = toml::from_str(&text).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    for project in registry.teams.keys() { validate_project_path(Path::new(project))?; }
    Ok(registry.teams.into_iter().map(|(project, team_type)| (PathBuf::from(project), team_type)).collect())
}

/// Initialize an empty registry only before the host creates a brand-new database. If a database
/// already exists, a missing registry is ambiguous and must never be treated as a fresh install.
pub fn prepare_new_install(data_dir: &Path, db_path: &Path) -> io::Result<()> {
    let _lock = RegistryLock::acquire(data_dir)?;
    if !db_path.exists() && !file(data_dir).exists() && !is_initialized(data_dir)? {
        save(data_dir, &BTreeMap::new())?;
    }
    Ok(())
}

/// Verifies that host registry state is readable. A missing file is accepted only before the
/// registry has ever been initialized, so host launch paths can distinguish first run from loss.
pub fn validate(data_dir: &Path) -> io::Result<()> {
    try_load(data_dir).map(|_| ())
}

fn is_initialized(data_dir: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(initialized_file(data_dir)) {
        Ok(metadata) if metadata.file_type().is_file() => Ok(true),
        Ok(_) => Err(io::Error::new(io::ErrorKind::InvalidData, "team registry initialization marker is not a regular file")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn mark_initialized(data_dir: &Path) -> io::Result<()> {
    let path = initialized_file(data_dir);
    match fs::OpenOptions::new().write(true).create_new(true).open(&path) {
        Ok(file) => file.sync_all(),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if is_initialized(data_dir)? {
                Ok(())
            } else {
                Err(io::Error::new(io::ErrorKind::InvalidData, "team registry initialization marker is invalid"))
            }
        }
        Err(error) => Err(error),
    }
}

struct RegistryLock {
    _file: fs::File,
}

impl RegistryLock {
    fn acquire(data_dir: &Path) -> io::Result<Self> {
        fs::create_dir_all(data_dir)?;
        let lock_path = data_dir.join("teams.toml.lock");
        let file = fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(lock_path)?;
        loop {
            let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if result == 0 {
                return Ok(Self { _file: file });
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
}

fn load_for_update(data_dir: &Path) -> io::Result<BTreeMap<PathBuf, TeamType>> {
    try_load(data_dir)
}

fn owner_for_path<'a>(
    teams: &'a BTreeMap<PathBuf, TeamType>,
    path: &Path,
) -> Option<(&'a PathBuf, TeamType)> {
    let home = canonical(&crate::paths::home_dir());
    let matches = teams
        .iter()
        .filter(|(project, _)| path.starts_with(project) && !home.starts_with(project));
    let independent = matches.clone()
        .filter(|(_, team_type)| **team_type == TeamType::Independent)
        .max_by_key(|(project, _)| project.components().count());
    independent
        .or_else(|| matches.max_by_key(|(project, _)| project.components().count()))
        .map(|(project, team_type)| (project, *team_type))
}

fn fallback_project(path: &Path) -> PathBuf {
    let path = path.to_string_lossy();
    canonical(Path::new(crate::team::project_folder(&path)))
}

fn workspace_ancestors<'a>(path: &'a Path, home: &'a Path) -> impl Iterator<Item = &'a Path> {
    path.ancestors().take_while(move |ancestor| !home.starts_with(ancestor))
}

fn require_workspace_root(project: &Path) -> io::Result<()> {
    if canonical(&crate::paths::home_dir()).starts_with(project) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "a workspace cannot be the home directory or contain it"));
    }
    Ok(())
}

fn unregistered_project<F>(path: &Path, home: &Path, team_type_for_project: &F) -> (PathBuf, TeamType)
where
    F: Fn(&Path) -> TeamType,
{
    let project = fallback_project(path);
    for ancestor in workspace_ancestors(&project, home) {
        let ancestor = canonical(ancestor);
        if ancestor.join(".team/config.toml").is_file()
            && team_type_for_project(&ancestor) == TeamType::Independent
        {
            return (ancestor, TeamType::Independent);
        }
    }
    let team_type = team_type_for_project(&project);
    (project, team_type)
}

fn save(data_dir: &Path, teams: &BTreeMap<PathBuf, TeamType>) -> io::Result<()> {
    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

    fs::create_dir_all(data_dir)?;
    let registry = Registry {
        teams: teams.iter().map(|(project, team_type)| (project.to_string_lossy().into_owned(), *team_type)).collect(),
    };
    let text = toml::to_string_pretty(&registry).map_err(io::Error::other)?;
    let path = file(data_dir);
    let count = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp-{}-{count}", std::process::id()));
    let result = fs::write(&tmp, text).and_then(|()| fs::rename(&tmp, &path));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result?;
    mark_initialized(data_dir)
}

/// The registered type of the canonical project `project`, or `None` when it has no entry.
pub fn team_type(data_dir: &Path, project: &Path) -> io::Result<Option<TeamType>> {
    Ok(try_load(data_dir)?.get(&canonical(project)).copied())
}

/// Reads the effective registered type for `path`, without migration or writes. An independent
/// ancestor owns the path even when a more-specific default entry exists.
pub fn registered_team_type(data_dir: &Path, path: &Path) -> io::Result<Option<TeamType>> {
    let path = canonical(path);
    Ok(owner_for_path(&try_load(data_dir)?, &path).map(|(_, team_type)| team_type))
}

/// Records `project`'s type in the registry. The key is the canonical project path.
pub fn set_team_type(data_dir: &Path, project: &Path, team_type: TeamType) -> io::Result<()> {
    validate_project_path(project)?;
    let _lock = RegistryLock::acquire(data_dir)?;
    require_supported_type(data_dir, team_type)?;
    let project = canonical(project);
    require_workspace_root(&project)?;
    let mut teams = load_for_update(data_dir)?;
    pause_update_after_load();
    teams.insert(project, team_type);
    save(data_dir, &teams)
}

fn require_supported_type(data_dir: &Path, team_type: TeamType) -> io::Result<()> {
    if team_type == TeamType::Default && independent_only(data_dir)? {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "only Independent teams are supported"));
    }
    Ok(())
}

/// Records a project's initial type if it has no registry entry and returns the stored type.
/// The lock makes the missing-entry check and insertion one transaction with other updates.
pub fn register_team_type(data_dir: &Path, project: &Path, team_type: TeamType) -> io::Result<TeamType> {
    validate_project_path(project)?;
    let _lock = RegistryLock::acquire(data_dir)?;
    require_supported_type(data_dir, team_type)?;
    let project = canonical(project);
    require_workspace_root(&project)?;
    let mut teams = load_for_update(data_dir)?;
    if let Some((_, existing)) = owner_for_path(&teams, &project) {
        return Ok(existing);
    }
    if let Some(existing) = teams.get(&project) {
        return Ok(*existing);
    }
    pause_update_after_load();
    teams.insert(project, team_type);
    save(data_dir, &teams)?;
    Ok(team_type)
}

pub fn register_terminal_workspace(data_dir: &Path, folder: &Path) -> io::Result<(PathBuf, TeamType)> {
    let folder = folder.canonicalize().map_err(|error| {
        io::Error::new(error.kind(), format!("cannot resolve folder {}: {error}", folder.display()))
    })?;
    if !folder.is_dir() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{} is not a folder", folder.display())));
    }
    if folder.to_str().is_none() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "workspace path must be valid UTF-8"));
    }
    let folder = fallback_project(&folder);
    require_workspace_root(&folder)?;
    let _lock = RegistryLock::acquire(data_dir)?;
    let mut teams = load_for_update(data_dir)?;
    if let Some((owner, team_type)) = owner_for_path(&teams, &folder) {
        return Ok((owner.clone(), team_type));
    }
    let home = canonical(&crate::paths::home_dir());
    let (independent_project, independent_type) = unregistered_project(&folder, &home, &crate::config::project_type);
    let existing = workspace_ancestors(&folder, &home).find(|path| path.join(".team").is_dir());
    let (project, mut team_type) = if independent_type == TeamType::Independent {
        (independent_project, independent_type)
    } else if let Some(project) = existing {
        (project.to_path_buf(), crate::config::project_type(project))
    } else {
        (folder, TeamType::Independent)
    };
    if independent_only(data_dir)? {
        team_type = TeamType::Independent;
    }
    if let Some((owner, team_type)) = owner_for_path(&teams, &project) {
        return Ok((owner.clone(), team_type));
    }
    teams.insert(project.clone(), team_type);
    save(data_dir, &teams)?;
    Ok((project, team_type))
}

/// Resolves the owner and records the project's initial type under one cross-process lock.
pub fn register_team_type_for_path<F>(
    data_dir: &Path,
    path: &Path,
    team_type_for_project: F,
) -> io::Result<TeamType>
where
    F: Fn(&Path) -> TeamType,
{
    validate_project_path(path)?;
    let _lock = RegistryLock::acquire(data_dir)?;
    let path = canonical(path);
    let mut teams = load_for_update(data_dir)?;
    if let Some((_, team_type)) = owner_for_path(&teams, &path) {
        return Ok(team_type);
    }
    let home = canonical(&crate::paths::home_dir());
    let (project, mut team_type) = unregistered_project(&path, &home, &team_type_for_project);
    require_workspace_root(&project)?;
    if independent_only(data_dir)? {
        team_type = TeamType::Independent;
    }
    pause_update_after_load();
    teams.insert(project, team_type);
    save(data_dir, &teams)?;
    Ok(team_type)
}

/// Resolves a path under the registry lock and migrates an unregistered independent project.
/// Default projects remain read-only until the host starts and registers them.
pub fn resolve_team_type_for_path<F>(
    data_dir: &Path,
    path: &Path,
    team_type_for_project: F,
) -> io::Result<TeamType>
where
    F: Fn(&Path) -> TeamType,
{
    validate_project_path(path)?;
    let _lock = RegistryLock::acquire(data_dir)?;
    let path = canonical(path);
    let mut teams = load_for_update(data_dir)?;
    if let Some((_, team_type)) = owner_for_path(&teams, &path) {
        return Ok(team_type);
    }
    let home = canonical(&crate::paths::home_dir());
    let (project, team_type) = unregistered_project(&path, &home, &team_type_for_project);
    if independent_only(data_dir)? && team_type == TeamType::Default {
        // Stay fail-closed without registering arbitrary folders just because they were queried.
        return Ok(TeamType::Independent);
    }
    if team_type == TeamType::Independent && !home.starts_with(&project) {
        pause_update_after_load();
        teams.insert(project, team_type);
        save(data_dir, &teams)?;
    }
    Ok(team_type)
}

/// Explicitly changes the registered owner of `path`, resolving ownership and writing atomically.
pub fn set_team_type_for_path<F>(
    data_dir: &Path,
    path: &Path,
    team_type: TeamType,
    team_type_for_project: F,
) -> io::Result<PathBuf>
where
    F: Fn(&Path) -> TeamType,
{
    validate_project_path(path)?;
    let _lock = RegistryLock::acquire(data_dir)?;
    require_supported_type(data_dir, team_type)?;
    let path = canonical(path);
    let mut teams = load_for_update(data_dir)?;
    if let Some((owner, TeamType::Independent)) = owner_for_path(&teams, &path)
        && *owner != path && teams.contains_key(&path)
    {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "cannot change a nested team while its independent ancestor owns it; select the ancestor explicitly"));
    }
    let project = match owner_for_path(&teams, &path) {
        Some((project, _)) => project.clone(),
        None => unregistered_project(&path, &canonical(&crate::paths::home_dir()), &team_type_for_project).0,
    };
    require_workspace_root(&project)?;
    pause_update_after_load();
    teams.insert(project.clone(), team_type);
    save(data_dir, &teams)?;
    Ok(project)
}

#[cfg(test)]
fn pause_update_after_load() {
    let (Some(coordination), Some(worker)) = (
        std::env::var_os("JGT_REGISTRY_TEST_COORDINATION"),
        std::env::var_os("JGT_REGISTRY_TEST_WORKER"),
    ) else {
        return;
    };
    let coordination = PathBuf::from(coordination);
    let worker = worker.to_string_lossy();
    fs::write(coordination.join(format!("{worker}.loaded")), []).unwrap();
    while !coordination.join(format!("{worker}.release")).exists() {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[cfg(not(test))]
fn pause_update_after_load() {}

/// The registered project that owns `path`: the most-specific independent ancestor, or otherwise
/// the most-specific registered ancestor. `None` when `path` lies outside every known project.
pub fn owning_project(data_dir: &Path, path: &Path) -> io::Result<Option<PathBuf>> {
    let path = canonical(path);
    Ok(owner_for_path(&try_load(data_dir)?, &path).map(|(project, _)| project.clone()))
}

/// The project a launch in `folder` belongs to: the registered project that contains it, else
/// `folder` with a worktree suffix mapped back to its project. The result is canonical.
pub fn project_root(data_dir: &Path, folder: &Path) -> io::Result<PathBuf> {
    if let Some(project) = owning_project(data_dir, folder)? {
        return Ok(project);
    }
    let folder = folder.to_string_lossy();
    Ok(canonical(Path::new(crate::team::project_folder(&folder))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        process::{Child, Command, Stdio},
        time::{Duration, Instant},
    };

    #[test]
    fn empty_project_cannot_claim_every_workspace() {
        let data = std::env::temp_dir().join(format!("jgt-invalid-registry-{}", std::process::id()));
        let _ = fs::remove_dir_all(&data);
        fs::create_dir_all(&data).unwrap();
        assert!(set_team_type(&data, Path::new(""), TeamType::Independent).is_err());
        assert!(set_team_type_for_path(&data, Path::new(""), TeamType::Independent, |_| TeamType::Default).is_err());
        fs::write(file(&data), "[teams]\n\"\" = 'independent'\n").unwrap();
        assert!(registered_team_type(&data, Path::new("/some/project")).is_err());
        assert!(set_team_type(&data, Path::new("/some/project"), TeamType::Default).is_err());
        let _ = fs::remove_dir_all(data);
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "jgt-registry-{}-{}",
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

    struct ProcessWorker(Child);

    impl Drop for ProcessWorker {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn spawn_process_worker(coordination: &Path, worker: &str, action: &str, data_dir: &Path, project: &Path) -> ProcessWorker {
        let child = Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("registry::tests::registry_update_process_helper")
            .arg("--test-threads=1")
            .env("JGT_REGISTRY_TEST_COORDINATION", coordination)
            .env("JGT_REGISTRY_TEST_WORKER", worker)
            .env("JGT_REGISTRY_TEST_ACTION", action)
            .env("JGT_REGISTRY_TEST_DATA_DIR", data_dir)
            .env("JGT_REGISTRY_TEST_PROJECT", project)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        ProcessWorker(child)
    }

    fn wait_for_marker(worker: &mut ProcessWorker, marker: &Path) {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if marker.exists() {
                return;
            }
            if let Some(status) = worker.0.try_wait().unwrap() {
                panic!("registry worker exited before marker {} with {status}", marker.display());
            }
            assert!(Instant::now() < deadline, "timed out waiting for {}", marker.display());
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn second_loaded_before_release(worker: &mut ProcessWorker, marker: &Path) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if marker.exists() {
                return true;
            }
            if let Some(status) = worker.0.try_wait().unwrap() {
                panic!("registry worker exited before marker {} with {status}", marker.display());
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn finish_worker(worker: &mut ProcessWorker) {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(status) = worker.0.try_wait().unwrap() {
                assert!(status.success(), "registry worker failed with {status}");
                return;
            }
            assert!(Instant::now() < deadline, "timed out waiting for registry worker");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn wait_for_marker_or_finish(worker: &mut ProcessWorker, marker: &Path) -> bool {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if marker.exists() {
                return true;
            }
            if let Some(status) = worker.0.try_wait().unwrap() {
                assert!(status.success(), "registry worker failed with {status}");
                return false;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {}", marker.display());
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn force_overlapping_updates(temp: &TempDir, first_action: &str, first_project: &Path, second_action: &str, second_project: &Path) {
        let coordination = temp.0.join("coordination");
        let data_dir = temp.0.join("data");
        fs::create_dir_all(&coordination).unwrap();

        let first_name = "first";
        let second_name = "second";
        let mut first = spawn_process_worker(&coordination, first_name, first_action, &data_dir, first_project);
        let first_loaded = coordination.join("first.loaded");
        wait_for_marker(&mut first, &first_loaded);

        let mut second = spawn_process_worker(&coordination, second_name, second_action, &data_dir, second_project);
        let second_started = coordination.join("second.started");
        let second_loaded = coordination.join("second.loaded");
        wait_for_marker(&mut second, &second_started);

        let second_read_old_registry = second_loaded_before_release(&mut second, &second_loaded);
        let first_release = coordination.join("first.release");
        let second_release = coordination.join("second.release");
        if second_read_old_registry {
            // Without the cross-process lock, make the second operation save first while both
            // processes still hold the same old snapshot.
            fs::write(&second_release, []).unwrap();
            finish_worker(&mut second);
            fs::write(&first_release, []).unwrap();
            finish_worker(&mut first);
        } else {
            // With the lock, the second process cannot read until the first has saved and released it.
            fs::write(&first_release, []).unwrap();
            finish_worker(&mut first);
            if wait_for_marker_or_finish(&mut second, &second_loaded) {
                fs::write(&second_release, []).unwrap();
                finish_worker(&mut second);
            }
        }
    }

    fn write_project_type(project: &Path, team_type: TeamType) {
        fs::create_dir_all(project.join(".team")).unwrap();
        let value = match team_type {
            TeamType::Default => "default",
            TeamType::Independent => "independent",
        };
        fs::write(
            project.join(".team/config.toml"),
            format!("[team]\ntype = \"{value}\"\n"),
        )
        .unwrap();
    }

    fn nested_registration_fixtures(
        temp: &TempDir,
        parent_type: TeamType,
    ) -> (PathBuf, PathBuf, PathBuf) {
        let parent = temp.0.join("parent");
        let nested = parent.join("nested");
        let unrelated = temp.0.join("unrelated");
        write_project_type(&parent, parent_type);
        write_project_type(&nested, TeamType::Default);
        write_project_type(&unrelated, TeamType::Default);
        assert_eq!(
            crate::config::Team::default()
                .register_in(&temp.0.join("data"), &unrelated)
                .unwrap(),
            TeamType::Default
        );
        (parent, nested, unrelated)
    }

    #[test]
    fn terminal_registration_adopts_unregistered_independent_ancestor() {
        let temp = TempDir::new();
        let (parent, nested, _) = nested_registration_fixtures(&temp, TeamType::Independent);
        let data = temp.0.join("data");
        let child = nested.join("src");
        fs::create_dir_all(&child).unwrap();
        let alias = temp.0.join("alias");
        std::os::unix::fs::symlink(&child, &alias).unwrap();
        for path in [&alias, &child, &nested, &parent] {
            assert_eq!(register_terminal_workspace(&data, path).unwrap(), (parent.canonicalize().unwrap(), TeamType::Independent));
        }
        assert_eq!(team_type(&data, &nested).unwrap(), None);
    }

    #[test]
    fn terminal_registration_preserves_registered_owner_and_closest_default() {
        let temp = TempDir::new();
        let (parent, nested, _) = nested_registration_fixtures(&temp, TeamType::Default);
        let data = temp.0.join("data");
        assert_eq!(register_terminal_workspace(&data, &nested).unwrap(), (nested.canonicalize().unwrap(), TeamType::Default));
        write_project_type(&parent, TeamType::Independent);
        assert_eq!(register_terminal_workspace(&data, &nested).unwrap(), (nested.canonicalize().unwrap(), TeamType::Default));
    }

    #[test]
    fn independent_only_upgrade_preserves_workspace_owners() {
        let temp = TempDir::new();
        let data = temp.0.join("data");
        let independent = temp.0.join("independent");
        let shadowed = independent.join("shadowed");
        let legacy = temp.0.join("legacy");
        let nested = legacy.join("nested");
        let fresh = temp.0.join("fresh");
        set_team_type(&data, &independent, TeamType::Independent).unwrap();
        for path in [&shadowed, &legacy, &nested] {
            set_team_type(&data, path, TeamType::Default).unwrap();
        }
        enable_independent_only(&data).unwrap();
        enable_independent_only(&data).unwrap();
        assert_eq!(owning_project(&data, &shadowed).unwrap(), Some(independent));
        assert_eq!(owning_project(&data, &nested).unwrap(), Some(nested.clone()));
        assert_eq!(team_type(&data, &legacy).unwrap(), Some(TeamType::Independent));
        assert_eq!(registered_team_type(&data, &nested).unwrap(), Some(TeamType::Independent));
        assert!(set_team_type(&data, &legacy, TeamType::Default).is_err());
        assert_eq!(
            register_team_type_for_path(&data, &fresh, |_| TeamType::Default).unwrap(),
            TeamType::Independent,
        );
    }

    #[test]
    fn home_config_cannot_claim_projects_under_home() {
        let temp = TempDir::new();
        let home = temp.0.join("home");
        let project = home.join("code/game");
        fs::create_dir_all(&project).unwrap();
        write_project_type(&home, TeamType::Independent);
        assert_eq!(
            unregistered_project(&project, &home, &crate::config::project_type),
            (project.clone(), TeamType::Default)
        );
        write_project_type(&project, TeamType::Independent);
        assert_eq!(
            unregistered_project(&project.join("src"), &home, &crate::config::project_type),
            (project, TeamType::Independent)
        );
    }

    #[test]
    fn independent_upgrade_drops_invalid_existing_home_owner() {
        let temp = TempDir::new();
        let home = canonical(&crate::paths::home_dir());
        let project = home.join("test-game-registry");
        save(&temp.0, &BTreeMap::from([
            (home.clone(), TeamType::Independent),
            (project.clone(), TeamType::Default),
        ])).unwrap();
        assert_eq!(owning_project(&temp.0, &project).unwrap(), Some(project.clone()));
        enable_independent_only(&temp.0).unwrap();
        assert_eq!(team_type(&temp.0, &home).unwrap(), None);
        assert_eq!(team_type(&temp.0, &project).unwrap(), Some(TeamType::Independent));
    }

    fn assert_nested_launch_is_independent(
        data_dir: &Path,
        parent: &Path,
        nested: &Path,
        unrelated: &Path,
    ) {
        let team = crate::config::Team::default();
        assert_eq!(team.try_team_type_in(data_dir, nested).unwrap(), TeamType::Independent);
        assert_eq!(
            owning_project(data_dir, nested).unwrap(),
            Some(parent.canonicalize().unwrap())
        );
        // This is the host launch's sandbox decision; errors fail closed and cannot produce an
        // unwrapped default launch for the nested path.
        assert!(crate::sandbox::try_is_independent_in(data_dir, nested).unwrap());
        assert_eq!(registered_team_type(data_dir, nested).unwrap(), Some(TeamType::Independent));
        assert_eq!(
            team.try_team_type_in(data_dir, unrelated).unwrap(),
            TeamType::Default
        );
        assert_eq!(
            registered_team_type(data_dir, unrelated).unwrap(),
            Some(TeamType::Default)
        );
    }

    #[test]
    fn registry_round_trips_by_canonical_project() {
        let temp = TempDir::new();
        let data_dir = temp.0.join("data");
        let project = temp.0.join("project");
        let worktree = project.join(".team/worktrees/jgt-1");
        fs::create_dir_all(&worktree).unwrap();

        assert_eq!(team_type(&data_dir, &project).unwrap(), None);
        set_team_type(&data_dir, &project, TeamType::Independent).unwrap();
        assert_eq!(team_type(&data_dir, &project).unwrap(), Some(TeamType::Independent));

        // A folder inside the project maps to it; a sibling does not.
        assert_eq!(owning_project(&data_dir, &worktree).unwrap(), Some(project.canonicalize().unwrap()));
        assert_eq!(project_root(&data_dir, &worktree).unwrap(), project.canonicalize().unwrap());
        assert_eq!(owning_project(&data_dir, &temp.0.join("other")).unwrap(), None);

        set_team_type(&data_dir, &project, TeamType::Default).unwrap();
        assert_eq!(team_type(&data_dir, &project).unwrap(), Some(TeamType::Default));
    }

    #[test]
    fn strict_reads_and_writes_preserve_invalid_registries() {
        let temp = TempDir::new();
        let data_dir = temp.0.join("data");
        let project = temp.0.join("project");
        fs::create_dir_all(&data_dir).unwrap();
        let path = file(&data_dir);
        assert_eq!(registered_team_type(&data_dir, &project).unwrap(), None);

        for invalid in ["[teams\n", "[other]\nvalue = 1\n", "[teams]\n'/other' = 'unknown'\n"] {
            fs::write(&path, invalid).unwrap();
            assert_eq!(registered_team_type(&data_dir, &project).unwrap_err().kind(), io::ErrorKind::InvalidData);
            assert_eq!(set_team_type(&data_dir, &project, TeamType::Independent).unwrap_err().kind(), io::ErrorKind::InvalidData);
            assert_eq!(register_team_type(&data_dir, &project, TeamType::Default).unwrap_err().kind(), io::ErrorKind::InvalidData);
            assert_eq!(fs::read_to_string(&path).unwrap(), invalid);
        }

        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(registered_team_type(&data_dir, &project).is_err());
        assert!(set_team_type(&data_dir, &project, TeamType::Independent).is_err());
        assert!(register_team_type(&data_dir, &project, TeamType::Default).is_err());
        assert!(path.is_dir());
        fs::remove_dir(&path).unwrap();
        assert_eq!(
            register_team_type(&data_dir, &project, TeamType::Default).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let healthy_data_dir = temp.0.join("healthy-data");
        set_team_type(&healthy_data_dir, &project, TeamType::Default).unwrap();
        let healthy_path = file(&healthy_data_dir);
        let before = fs::read(&healthy_path).unwrap();
        assert_eq!(registered_team_type(&healthy_data_dir, &project.join(".team/worktrees/jgt-1")).unwrap(), Some(TeamType::Default));
        assert_eq!(registered_team_type(&healthy_data_dir, &temp.0.join("other")).unwrap(), None);
        assert_eq!(fs::read(&healthy_path).unwrap(), before);
    }

    #[test]
    fn concurrent_process_first_registrations_keep_all_entries() {
        let temp = TempDir::new();
        let first_project = temp.0.join("first-project");
        let second_project = temp.0.join("second-project");
        fs::create_dir_all(&first_project).unwrap();
        fs::create_dir_all(&second_project).unwrap();

        force_overlapping_updates(&temp, "register", &first_project, "register", &second_project);

        let teams = try_load(&temp.0.join("data")).unwrap();
        assert_eq!(teams.get(&first_project.canonicalize().unwrap()), Some(&TeamType::Default));
        assert_eq!(teams.get(&second_project.canonicalize().unwrap()), Some(&TeamType::Default));
    }

    #[test]
    fn concurrent_first_registration_preserves_type_change() {
        let temp = TempDir::new();
        let project = temp.0.join("project");
        fs::create_dir_all(&project).unwrap();

        force_overlapping_updates(&temp, "register", &project, "set-independent", &project);

        assert_eq!(team_type(&temp.0.join("data"), &project).unwrap(), Some(TeamType::Independent));
    }

    #[test]
    fn concurrent_migration_preserves_type_change() {
        let temp = TempDir::new();
        let project = temp.0.join("project");
        fs::create_dir_all(project.join(".team")).unwrap();
        fs::write(project.join(".team/config.toml"), "[team]\ntype = \"independent\"\n").unwrap();

        force_overlapping_updates(&temp, "migrate", &project, "set-default", &project);

        assert_eq!(team_type(&temp.0.join("data"), &project).unwrap(), Some(TeamType::Default));
    }

    #[test]
    fn parent_registration_winning_race_keeps_nested_default_sandboxed() {
        let temp = TempDir::new();
        let (parent, nested, unrelated) = nested_registration_fixtures(&temp, TeamType::Independent);
        force_overlapping_updates(
            &temp,
            "register-independent",
            &parent,
            "register-independent",
            &nested,
        );

        assert_nested_launch_is_independent(&temp.0.join("data"), &parent, &nested, &unrelated);
    }

    #[test]
    fn nested_registration_winning_race_registers_the_independent_parent() {
        let temp = TempDir::new();
        let (parent, nested, unrelated) = nested_registration_fixtures(&temp, TeamType::Independent);
        force_overlapping_updates(
            &temp,
            "register-independent",
            &nested,
            "register-independent",
            &parent,
        );

        assert_nested_launch_is_independent(&temp.0.join("data"), &parent, &nested, &unrelated);
        assert_eq!(
            team_type(&temp.0.join("data"), &parent).unwrap(),
            Some(TeamType::Independent)
        );
        assert_eq!(team_type(&temp.0.join("data"), &nested).unwrap(), None);
    }

    #[test]
    fn nested_registration_and_parent_migration_are_safe_in_both_interleavings() {
        for nested_wins in [false, true] {
            let temp = TempDir::new();
            let (parent, nested, unrelated) =
                nested_registration_fixtures(&temp, TeamType::Independent);
            if nested_wins {
                force_overlapping_updates(
                    &temp,
                    "register-independent",
                    &nested,
                    "migrate",
                    &parent,
                );
            } else {
                force_overlapping_updates(
                    &temp,
                    "migrate",
                    &parent,
                    "register-independent",
                    &nested,
                );
            }
            assert_nested_launch_is_independent(&temp.0.join("data"), &parent, &nested, &unrelated);
        }
    }

    #[test]
    fn nested_registration_and_parent_type_change_are_safe_in_both_interleavings() {
        for nested_wins in [false, true] {
            let temp = TempDir::new();
            let (parent, nested, unrelated) =
                nested_registration_fixtures(&temp, TeamType::Default);
            if nested_wins {
                force_overlapping_updates(
                    &temp,
                    "register",
                    &nested,
                    "set-independent",
                    &parent,
                );
            } else {
                force_overlapping_updates(
                    &temp,
                    "set-independent",
                    &parent,
                    "register-independent",
                    &nested,
                );
            }
            assert_nested_launch_is_independent(&temp.0.join("data"), &parent, &nested, &unrelated);
        }
    }

    #[test]
    fn registry_update_process_helper() {
        let Some(action) = std::env::var_os("JGT_REGISTRY_TEST_ACTION") else {
            return;
        };
        let coordination = PathBuf::from(std::env::var_os("JGT_REGISTRY_TEST_COORDINATION").unwrap());
        let worker = std::env::var_os("JGT_REGISTRY_TEST_WORKER").unwrap().to_string_lossy().into_owned();
        let data_dir = PathBuf::from(std::env::var_os("JGT_REGISTRY_TEST_DATA_DIR").unwrap());
        let project = PathBuf::from(std::env::var_os("JGT_REGISTRY_TEST_PROJECT").unwrap());
        fs::write(coordination.join(format!("{worker}.started")), []).unwrap();

        match action.to_string_lossy().as_ref() {
            "register" => {
                assert_eq!(crate::config::Team::default().register_in(&data_dir, &project).unwrap(), TeamType::Default);
            }
            "migrate" => {
                assert_eq!(
                    crate::config::Team::default()
                        .try_team_type_in(&data_dir, &project)
                        .unwrap(),
                    TeamType::Independent
                );
            }
            "register-independent" => {
                assert_eq!(
                    crate::config::Team::default()
                        .register_in(&data_dir, &project)
                        .unwrap(),
                    TeamType::Independent
                );
            }
            "set-independent" => crate::config::Team::default().set_team_type_in(&data_dir, &project, TeamType::Independent).unwrap(),
            "set-default" => crate::config::Team::default().set_team_type_in(&data_dir, &project, TeamType::Default).unwrap(),
            action => panic!("unknown registry worker action {action}"),
        }
    }
}
