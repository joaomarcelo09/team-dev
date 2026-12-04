//! Host-owned Git credentials for one registered repository.
//! Never log or display the token; only the independent git-coder receives its mount.

use crate::repository_identity::{RepositoryIdentity, RepositoryIdentityStore};
use std::{fs, io::{self, Write}, os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt}, path::{Path, PathBuf}, process::Command};

pub const MOUNT: &str = "/run/jgt-git-token";

fn invalid(message: &'static str) -> io::Error { io::Error::new(io::ErrorKind::InvalidData, message) }

fn private_dir(path: &Path) -> io::Result<()> {
    if !path.exists() { fs::DirBuilder::new().recursive(true).mode(0o700).create(path)?; }
    let m = fs::symlink_metadata(path)?;
    if !m.file_type().is_dir() || m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o7777 != 0o700 {
        return Err(invalid("Git credential directory must be owned by the user and have mode 0700"));
    }
    Ok(())
}

fn identity(data: &Path, project: &Path) -> io::Result<RepositoryIdentity> {
    let saved = RepositoryIdentityStore::new(data).lookup(project)?
        .ok_or_else(|| invalid("register the team's repository identity before configuring a Git token"))?;
    let out = Command::new("git").args(["-C"]).arg(project).args(["config", "--get", "remote.origin.url"]).output()?;
    if !out.status.success() { return Err(invalid("the registered project needs an origin remote")); }
    let origin = std::str::from_utf8(&out.stdout).map_err(|_| invalid("invalid origin"))?.trim();
    let observed = RepositoryIdentity::from_origin(project, origin)?;
    if observed != saved { return Err(invalid("the project origin differs from its registered repository")); }
    Ok(saved)
}

fn directory(data: &Path, project: &Path, identity: &RepositoryIdentity) -> io::Result<PathBuf> {
    let project = project.canonicalize()?;
    let root = data.join("git-credentials");
    private_dir(&root)?;
    let dir = root.join(crate::sandbox::team_key(&project));
    private_dir(&dir)?;
    let binding = dir.join("project");
    let project = project.to_str().ok_or_else(|| invalid("project path is not UTF-8"))?;
    let expected = format!("{}\n{:?}\n{}\n{}\n", project, identity.provider(), identity.hostname(), identity.repository());
    match fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&binding) {
        Ok(mut f) => { f.write_all(expected.as_bytes())?; f.sync_all()?; }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let m = fs::symlink_metadata(&binding)?;
            if !m.file_type().is_file() || m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o7777 != 0o600 || fs::read_to_string(&binding)? != expected {
                return Err(invalid("Git credential project binding is invalid"));
            }
        }
        Err(e) => return Err(e),
    }
    Ok(dir)
}

/// Install a token supplied by the user over stdin. The user must restrict it to this repository.
pub fn install(data: &Path, project: &Path, token: &str) -> io::Result<()> {
    let identity = identity(data, project)?;
    let token = token.trim();
    if token.len() < 8 || token.len() > 512 || !token.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)) {
        return Err(invalid("invalid token format"));
    }
    let dir = directory(data, project, &identity)?;
    static NEXT_TEMP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let temp = dir.join(format!(".token-{}-{}", std::process::id(), NEXT_TEMP.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    let result = (|| {
        let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temp)?;
        f.write_all(token.as_bytes())?; f.sync_all()?;
        fs::rename(&temp, dir.join("token"))?;
        fs::set_permissions(dir.join("token"), fs::Permissions::from_mode(0o600))?;
        fs::File::open(&dir)?.sync_all()
    })();
    if result.is_err() { let _ = fs::remove_file(temp); }
    result
}

/// Validate repository binding and private permissions before passing a read-only token mount.
pub fn source(data: &Path, project: &Path) -> io::Result<(PathBuf, RepositoryIdentity)> {
    let identity = identity(data, project)?;
    let program = match identity.provider() {
        crate::repository_identity::RepositoryProvider::GitHub => "gh",
        crate::repository_identity::RepositoryProvider::GitLab => "glab",
    };
    source_with_program(data, project, &identity, Path::new(program))
}

fn source_with_program(data: &Path, project: &Path, identity: &RepositoryIdentity, program: &Path) -> io::Result<(PathBuf, RepositoryIdentity)> {
    use crate::repository_identity::RepositoryProvider;
    let mut command = Command::new(program);
    match identity.provider() {
        RepositoryProvider::GitHub => { command.args(["auth", "token", "--hostname", identity.hostname()]); }
        RepositoryProvider::GitLab => { command.args(["config", "get", "token", "--host", identity.hostname()]); }
    }
    let output = command.current_dir(project).output().map_err(|_| invalid("could not start the provider CLI; install and log in with gh or glab"))?;
    if !output.status.success() { return Err(invalid("provider authentication is unavailable; log in with gh or glab on the host")); }
    let token = std::str::from_utf8(&output.stdout).map_err(|_| invalid("provider returned invalid credentials"))?;
    install(data, project, token)?;
    stored_source(data, project)
}

fn stored_source(data: &Path, project: &Path) -> io::Result<(PathBuf, RepositoryIdentity)> {
    let identity = identity(data, project)?;
    let token = directory(data, project, &identity)?.join("token");
    let m = fs::symlink_metadata(&token)?;
    if !m.file_type().is_file() || m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o7777 != 0o600 {
        return Err(invalid("Git token must be a user-owned regular file with mode 0600"));
    }
    Ok((token, identity))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository_identity::RepositoryProvider;

    #[test]
    fn provider_login_is_refreshed_and_failure_never_reuses_an_old_token() {
        let dir = std::env::temp_dir().join(format!("jgt-host-cli-token-{}", std::process::id()));
        let project = dir.join("project"); let data = dir.join("data");
        fs::create_dir_all(&project).unwrap(); fs::create_dir_all(&data).unwrap();
        assert!(Command::new("git").args(["init", "-q"]).arg(&project).status().unwrap().success());
        assert!(Command::new("git").arg("-C").arg(&project).args(["remote", "add", "origin", "https://github.com/acme/repo.git"]).status().unwrap().success());
        let identity = RepositoryIdentity::new(&project, RepositoryProvider::GitHub, "github.com", "acme/repo").unwrap();
        RepositoryIdentityStore::new(&data).register(identity.clone()).unwrap();
        let cli = dir.join("gh");
        fs::write(&cli, "#!/bin/sh\n[ \"$1 $2 $3 $4\" = 'auth token --hostname github.com' ] || exit 1\nprintf fake_token_123\n").unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
        let (token, _) = source_with_program(&data, &project, &identity, &cli).unwrap();
        assert_eq!(fs::read_to_string(token).unwrap(), "fake_token_123");
        fs::write(&cli, "#!/bin/sh\nexit 1\n").unwrap();
        assert!(source_with_program(&data, &project, &identity, &cli).is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn gitlab_reads_the_configured_host_token() {
        let dir = std::env::temp_dir().join(format!("jgt-glab-token-{}", std::process::id()));
        let project = dir.join("project"); let data = dir.join("data");
        fs::create_dir_all(&project).unwrap(); fs::create_dir_all(&data).unwrap();
        assert!(Command::new("git").args(["init", "-q"]).arg(&project).status().unwrap().success());
        assert!(Command::new("git").arg("-C").arg(&project).args(["remote", "add", "origin", "https://gitlab.com/acme/repo.git"]).status().unwrap().success());
        let identity = RepositoryIdentity::new(&project, RepositoryProvider::GitLab, "gitlab.com", "acme/repo").unwrap();
        RepositoryIdentityStore::new(&data).register(identity.clone()).unwrap();
        let cli = dir.join("glab");
        fs::write(&cli, "#!/bin/sh\n[ \"$1 $2 $3 $4 $5\" = 'config get token --host gitlab.com' ] || exit 1\nprintf glpat_test_123\n").unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
        let (token, _) = source_with_program(&data, &project, &identity, &cli).unwrap();
        assert_eq!(fs::read_to_string(token).unwrap(), "glpat_test_123");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    #[ignore = "requires a host gh login"]
    fn existing_github_login_is_available_to_a_registered_project() {
        let dir = std::env::temp_dir().join(format!("jgt-gh-auth-live-{}", std::process::id()));
        let project = dir.join("project"); let data = dir.join("data");
        fs::create_dir_all(&project).unwrap(); fs::create_dir_all(&data).unwrap();
        assert!(Command::new("git").args(["init", "-q"]).arg(&project).status().unwrap().success());
        assert!(Command::new("git").arg("-C").arg(&project).args(["remote", "add", "origin", "https://github.com/example/fixture.git"]).status().unwrap().success());
        let identity = RepositoryIdentity::new(&project, RepositoryProvider::GitHub, "github.com", "example/fixture").unwrap();
        RepositoryIdentityStore::new(&data).register(identity).unwrap();
        let result = source(&data, &project);
        let ok = result.as_ref().is_ok_and(|(file, _)| fs::metadata(file).is_ok_and(|m| m.mode() & 0o777 == 0o600));
        let _ = fs::remove_dir_all(&dir);
        assert!(ok, "host gh login could not be used");
    }

    #[test]
    fn token_is_private_and_bound_to_the_registered_origin() {
        let dir = std::env::temp_dir().join(format!("jgt-scoped-token-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let project = dir.join("project"); let data = dir.join("data");
        fs::create_dir_all(&project).unwrap(); fs::create_dir_all(&data).unwrap();
        assert!(Command::new("git").args(["init", "-q"]).arg(&project).status().unwrap().success());
        assert!(Command::new("git").arg("-C").arg(&project).args(["remote", "add", "origin", "https://github.com/acme/repo.git"]).status().unwrap().success());
        let identity = RepositoryIdentity::new(&project, RepositoryProvider::GitHub, "github.com", "acme/repo").unwrap();
        RepositoryIdentityStore::new(&data).register(identity.clone()).unwrap();
        assert!(stored_source(&data, &project).is_err());
        install(&data, &project, "fake_token_123").unwrap();
        let (path, loaded) = stored_source(&data, &project).unwrap();
        assert_eq!(loaded, identity);
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(stored_source(&data, &project).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(Command::new("git").arg("-C").arg(&project).args(["remote", "set-url", "origin", "https://github.com/acme/other.git"]).status().unwrap().success());
        assert!(stored_source(&data, &project).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
