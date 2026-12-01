use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    process::Command,
};

/// Inputs for building a bubblewrap command.
#[derive(Clone, Debug, Default)]
pub struct SandboxSpec {
    /// The team's project folder, mounted read-write.
    pub project: PathBuf,
    /// The empty tmpfs path exposed as `HOME`.
    pub home: PathBuf,
    /// Command and arguments to run after `--`.
    pub command: Vec<OsString>,
    /// Additional read-only paths. Empty by default.
    pub extra_read_only_mounts: Vec<PathBuf>,
    /// Explicit environment pairs besides `HOME`, which is set from `home`.
    /// Callers should include `PATH`, optional `LANG` and `TERM`, and only approved extras.
    pub allowed_env: Vec<(OsString, OsString)>,
    /// Optional hub socket to expose read-write.
    pub hub_socket: Option<PathBuf>,
}

/// Ensures a read-write project mount cannot expose the real home directory.
/// Returns the canonical project path after validating its `.team` directory.
pub fn validate_project(project: &Path, real_home: &Path) -> Result<PathBuf, String> {
    let project = std::fs::canonicalize(project).map_err(|error| {
        format!(
            "could not resolve project folder {}: {error}",
            project.display()
        )
    })?;
    let real_home = std::fs::canonicalize(real_home).map_err(|error| {
        format!(
            "could not resolve the real home directory {}: {error}",
            real_home.display()
        )
    })?;

    if project == Path::new("/") {
        return Err("project folder resolves to `/` and cannot be sandboxed".into());
    }
    if project == real_home {
        return Err(format!(
            "project folder {} must not be the real home directory",
            project.display()
        ));
    }
    if real_home.starts_with(&project) {
        return Err(format!(
            "project folder {} must not contain the real home directory {}",
            project.display(),
            real_home.display()
        ));
    }

    validate_team_dir(&project)?;
    Ok(project)
}

fn validate_team_dir(project: &Path) -> Result<(), String> {
    let team_dir = project.join(".team");
    let metadata = match std::fs::symlink_metadata(&team_dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "could not inspect project .team path {}: {error}",
                team_dir.display()
            ));
        }
    };

    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        return Err(format!(
            "project .team path {} must be a real directory directly inside canonical project {}, not a symlink",
            team_dir.display(),
            project.display()
        ));
    }
    if !file_type.is_dir() {
        return Err(format!(
            "project .team path {} must be a real directory directly inside canonical project {}",
            team_dir.display(),
            project.display()
        ));
    }

    Ok(())
}

/// Builds the `bwrap` arguments without reading the filesystem or process environment.
pub fn build_args(spec: &SandboxSpec) -> Vec<OsString> {
    let mut args = Vec::new();
    args.extend(
        ["--unshare-all", "--share-net", "--die-with-parent"]
            .into_iter()
            .map(OsString::from),
    );

    push_mount(&mut args, "--ro-bind", "/usr", "/usr");
    args.extend(
        [
            "--symlink",
            "usr/bin",
            "/bin",
            "--symlink",
            "usr/lib",
            "/lib",
            "--symlink",
            "usr/lib",
            "/lib64",
            "--symlink",
            "usr/sbin",
            "/sbin",
        ]
        .into_iter()
        .map(OsString::from),
    );
    push_mount(
        &mut args,
        "--ro-bind",
        "/etc/resolv.conf",
        "/etc/resolv.conf",
    );
    push_mount(&mut args, "--ro-bind", "/etc/ssl", "/etc/ssl");
    push_mount(
        &mut args,
        "--ro-bind-try",
        "/etc/ca-certificates",
        "/etc/ca-certificates",
    );
    push_mount(&mut args, "--ro-bind", "/etc/passwd", "/etc/passwd");
    push_mount(&mut args, "--ro-bind", "/etc/group", "/etc/group");

    args.extend([
        "--proc".into(),
        "/proc".into(),
        "--dev".into(),
        "/dev".into(),
    ]);
    args.extend(["--tmpfs".into(), "/tmp".into()]);
    args.extend(["--tmpfs".into(), spec.home.as_os_str().to_os_string()]);

    let project = spec.project.as_os_str();
    push_mount(&mut args, "--bind", project, project);

    for path in &spec.extra_read_only_mounts {
        push_mount(&mut args, "--ro-bind", path.as_os_str(), path.as_os_str());
    }
    if let Some(socket) = &spec.hub_socket {
        push_mount(&mut args, "--bind", socket.as_os_str(), socket.as_os_str());
    }

    args.extend(["--chdir".into(), project.to_os_string()]);
    args.push("--clearenv".into());
    push_setenv(&mut args, OsStr::new("HOME"), spec.home.as_os_str());
    for (name, value) in &spec.allowed_env {
        push_setenv(&mut args, name, value);
    }
    args.push("--".into());
    args.extend(spec.command.iter().cloned());
    args
}

/// Checks that bubblewrap is installed and unprivileged user namespaces work.
pub fn check() -> Result<(), String> {
    const INSTALL_HINT: &str =
        "Install bubblewrap with `pacman -S bubblewrap` or `apt install bubblewrap`.";

    let output = Command::new("bwrap")
        .args(["--unshare-all", "--ro-bind", "/", "/", "true"])
        .output()
        .map_err(|error| {
            let reason = if error.kind() == std::io::ErrorKind::NotFound {
                "bwrap was not found on PATH".to_string()
            } else {
                format!("could not run bwrap: {error}")
            };
            format!("{reason}. {INSTALL_HINT}")
        })?;

    if output.status.success() {
        return Ok(());
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = stderr.trim();
    let reason = if detail.is_empty() {
        format!("the namespace check exited with {}", output.status)
    } else {
        detail.to_string()
    };
    Err(format!(
        "bubblewrap cannot create an unprivileged user namespace: {reason}. {INSTALL_HINT}"
    ))
}

fn push_mount(
    args: &mut Vec<OsString>,
    mode: &str,
    source: impl AsRef<OsStr>,
    destination: impl AsRef<OsStr>,
) {
    args.push(mode.into());
    args.push(source.as_ref().to_os_string());
    args.push(destination.as_ref().to_os_string());
}

fn push_setenv(args: &mut Vec<OsString>, name: &OsStr, value: &OsStr) {
    args.push("--setenv".into());
    args.push(name.to_os_string());
    args.push(value.to_os_string());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::atomic::{AtomicU64, Ordering},
    };

    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "jgt-sandbox-{}-{}",
                std::process::id(),
                NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn spec(root: &Path) -> SandboxSpec {
        SandboxSpec {
            project: root.join("project"),
            home: root.join("home"),
            command: vec!["sh".into(), "arg with spaces".into()],
            extra_read_only_mounts: vec![root.join("toolchain")],
            allowed_env: vec![
                ("PATH".into(), "/usr/bin:/bin".into()),
                ("LANG".into(), "C.UTF-8".into()),
                ("TERM".into(), "xterm-256color".into()),
                ("JG_EXTRA".into(), "explicit-value".into()),
            ],
            hub_socket: Some(root.join("hub.sock")),
        }
    }

    #[test]
    fn rejects_project_equal_to_real_home() {
        let temp = TempDir::new();

        let error = validate_project(&temp.0, &temp.0).unwrap_err();

        assert!(error.contains("real home directory"), "{error}");
    }

    #[test]
    fn rejects_project_that_contains_real_home() {
        let temp = TempDir::new();
        let home = temp.0.join("home");
        std::fs::create_dir_all(&home).unwrap();

        let error = validate_project(&temp.0, &home).unwrap_err();

        assert!(error.contains("contain the real home directory"), "{error}");
    }

    #[test]
    fn rejects_project_that_resolves_to_root() {
        let temp = TempDir::new();

        let error = validate_project(Path::new("/"), &temp.0).unwrap_err();

        assert!(error.contains("resolves to `/`"), "{error}");
    }

    #[test]
    fn allows_projects_inside_or_outside_real_home() {
        let temp = TempDir::new();
        let home = temp.0.join("home");
        let inside_home = home.join("project");
        let outside_home = temp.0.join("outside");
        std::fs::create_dir_all(&inside_home).unwrap();
        std::fs::create_dir_all(&outside_home).unwrap();

        validate_project(&inside_home, &home).unwrap();
        validate_project(&outside_home, &home).unwrap();
    }

    #[test]
    fn rejects_team_symlink_to_outside_project() {
        let temp = TempDir::new();
        let project = temp.0.join("project");
        let home = temp.0.join("home");
        let outside = temp.0.join("outside");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, project.join(".team")).unwrap();

        let error = validate_project(&project, &home).unwrap_err();

        assert!(error.contains(".team"), "{error}");
        assert!(error.contains("symlink"), "{error}");
    }

    #[test]
    fn builds_mounts_and_environment_in_design_order() {
        let temp = TempDir::new();
        let spec = spec(&temp.0);
        let project = spec.project.as_os_str().to_os_string();
        let home = spec.home.as_os_str().to_os_string();
        let extra = spec.extra_read_only_mounts[0].as_os_str().to_os_string();
        let socket = spec.hub_socket.as_ref().unwrap().as_os_str().to_os_string();

        let expected = vec![
            "--unshare-all".into(),
            "--share-net".into(),
            "--die-with-parent".into(),
            "--ro-bind".into(),
            "/usr".into(),
            "/usr".into(),
            "--symlink".into(),
            "usr/bin".into(),
            "/bin".into(),
            "--symlink".into(),
            "usr/lib".into(),
            "/lib".into(),
            "--symlink".into(),
            "usr/lib".into(),
            "/lib64".into(),
            "--symlink".into(),
            "usr/sbin".into(),
            "/sbin".into(),
            "--ro-bind".into(),
            "/etc/resolv.conf".into(),
            "/etc/resolv.conf".into(),
            "--ro-bind".into(),
            "/etc/ssl".into(),
            "/etc/ssl".into(),
            "--ro-bind-try".into(),
            "/etc/ca-certificates".into(),
            "/etc/ca-certificates".into(),
            "--ro-bind".into(),
            "/etc/passwd".into(),
            "/etc/passwd".into(),
            "--ro-bind".into(),
            "/etc/group".into(),
            "/etc/group".into(),
            "--proc".into(),
            "/proc".into(),
            "--dev".into(),
            "/dev".into(),
            "--tmpfs".into(),
            "/tmp".into(),
            "--tmpfs".into(),
            home.clone(),
            "--bind".into(),
            project.clone(),
            project.clone(),
            "--ro-bind".into(),
            extra.clone(),
            extra,
            "--bind".into(),
            socket.clone(),
            socket,
            "--chdir".into(),
            project,
            "--clearenv".into(),
            "--setenv".into(),
            "HOME".into(),
            home,
            "--setenv".into(),
            "PATH".into(),
            "/usr/bin:/bin".into(),
            "--setenv".into(),
            "LANG".into(),
            "C.UTF-8".into(),
            "--setenv".into(),
            "TERM".into(),
            "xterm-256color".into(),
            "--setenv".into(),
            "JG_EXTRA".into(),
            "explicit-value".into(),
            "--".into(),
            "sh".into(),
            "arg with spaces".into(),
        ];
        assert_eq!(build_args(&spec), expected);
    }

    #[test]
    fn clears_inherited_environment_and_defaults_optional_mounts_to_empty() {
        let temp = TempDir::new();
        let spec = SandboxSpec {
            project: temp.0.join("project"),
            home: temp.0.join("home"),
            command: vec!["true".into()],
            allowed_env: vec![("PATH".into(), "/usr/bin:/bin".into())],
            ..SandboxSpec::default()
        };
        let unlisted_path = temp.0.join("not-mounted");

        let args = build_args(&spec);
        let clearenv = args.iter().position(|arg| arg == "--clearenv").unwrap();
        let command = args.iter().position(|arg| arg == "--").unwrap();
        let expected_env = vec![
            "--clearenv".into(),
            "--setenv".into(),
            "HOME".into(),
            spec.home.as_os_str().to_os_string(),
            "--setenv".into(),
            "PATH".into(),
            "/usr/bin:/bin".into(),
        ];

        assert_eq!(&args[clearenv..command], expected_env);
        assert!(!args.contains(&unlisted_path.into_os_string()));
        assert!(
            !args
                .iter()
                .any(|arg| arg == OsStr::new("LANG") || arg == OsStr::new("TERM"))
        );
    }
}
