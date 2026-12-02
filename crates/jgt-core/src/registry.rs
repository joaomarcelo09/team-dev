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
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

/// The registry file under `data_dir`.
pub fn file(data_dir: &Path) -> PathBuf {
    data_dir.join("teams.toml")
}

#[derive(Debug, Default, Deserialize, Serialize)]
struct Registry {
    #[serde(default)]
    teams: BTreeMap<String, TeamType>,
}

/// The canonical project path, used as the registry key.
fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn load(data_dir: &Path) -> BTreeMap<PathBuf, TeamType> {
    let path = file(data_dir);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return BTreeMap::new(),
        Err(error) => {
            eprintln!("jg-team-dev: could not read the team registry {}: {error}", path.display());
            return BTreeMap::new();
        }
    };
    match toml::from_str::<Registry>(&text) {
        Ok(registry) => registry.teams.into_iter().map(|(project, team_type)| (PathBuf::from(project), team_type)).collect(),
        Err(error) => {
            eprintln!("jg-team-dev: ignoring the invalid team registry {}: {error}", path.display());
            BTreeMap::new()
        }
    }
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
    result
}

/// The registered type of the canonical project `project`, or `None` when it has no entry.
pub fn team_type(data_dir: &Path, project: &Path) -> Option<TeamType> {
    load(data_dir).get(&canonical(project)).copied()
}

/// Records `project`'s type in the registry. The key is the canonical project path.
pub fn set_team_type(data_dir: &Path, project: &Path, team_type: TeamType) -> io::Result<()> {
    let project = canonical(project);
    let mut teams = load(data_dir);
    teams.insert(project, team_type);
    save(data_dir, &teams)
}

/// The registered project that contains `path`: the longest canonical registry key that is an
/// ancestor of `path`. `None` when `path` lies outside every known project.
pub fn owning_project(data_dir: &Path, path: &Path) -> Option<PathBuf> {
    let path = canonical(path);
    load(data_dir)
        .into_keys()
        .filter(|project| path.starts_with(project))
        .max_by_key(|project| project.components().count())
}

/// The project a launch in `folder` belongs to: the registered project that contains it, else
/// `folder` with a worktree suffix mapped back to its project. The result is canonical.
pub fn project_root(data_dir: &Path, folder: &Path) -> PathBuf {
    if let Some(project) = owning_project(data_dir, folder) {
        return project;
    }
    let folder = folder.to_string_lossy();
    canonical(Path::new(crate::team::project_folder(&folder)))
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn registry_round_trips_by_canonical_project() {
        let temp = TempDir::new();
        let data_dir = temp.0.join("data");
        let project = temp.0.join("project");
        let worktree = project.join(".team/worktrees/jgt-1");
        fs::create_dir_all(&worktree).unwrap();

        assert_eq!(team_type(&data_dir, &project), None);
        set_team_type(&data_dir, &project, TeamType::Independent).unwrap();
        assert_eq!(team_type(&data_dir, &project), Some(TeamType::Independent));

        // A folder inside the project maps to it; a sibling does not.
        assert_eq!(owning_project(&data_dir, &worktree), Some(project.canonicalize().unwrap()));
        assert_eq!(project_root(&data_dir, &worktree), project.canonicalize().unwrap());
        assert_eq!(owning_project(&data_dir, &temp.0.join("other")), None);

        set_team_type(&data_dir, &project, TeamType::Default).unwrap();
        assert_eq!(team_type(&data_dir, &project), Some(TeamType::Default));
    }
}
