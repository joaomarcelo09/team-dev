use jgt_core::sandbox::{self, SandboxSpec};
use std::{
    ffi::OsString,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "jgt-sandbox-integration-{}-{}",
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

#[test]
fn sandbox_writes_only_to_the_project() {
    if let Err(error) = sandbox::check() {
        eprintln!("skipping bubblewrap integration test: {error}");
        return;
    }

    let temp = TempDir::new();
    let project = temp.0.join("project");
    let home = temp.0.join("home");
    let host_only_file = temp.0.join("host-only.txt");
    std::fs::create_dir_all(project.join(".team")).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(&host_only_file, "host-only").unwrap();

    let data = temp.0.join("data");
    let (token, _) =
        jgt_core::sandbox_token::issue_launch(&data, &project, None, None, None, false).unwrap();
    let credential = jgt_core::sandbox_token::mount_source(&data, &token).unwrap();
    let write_probe = format!(
        "/usr/.jgt-sandbox-write-test-{}-{}",
        std::process::id(),
        NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed)
    );
    let script = r#"
        set -eu
        touch .jgt-sandbox-project-write
        test -f .jgt-sandbox-project-write
        test ! -e "$1"
        if [ -e "$2" ]; then
            echo "write probe already exists" >&2
            exit 1
        fi
        if touch "$2" 2>/dev/null; then
            rm -f "$2"
            echo "/usr is writable" >&2
            exit 1
        fi
        test -z "${JGT_SANDBOX_TEST_INHERITED+x}"
        test -s /run/jgt-session
        test ! -w /run/jgt-session
    "#;
    let spec = SandboxSpec {
        session_credential: Some(credential),
        project: project.clone(),
        home,
        command: vec![
            OsString::from("sh"),
            OsString::from("-c"),
            OsString::from(script),
            OsString::from("sandbox-test"),
            host_only_file.as_os_str().to_os_string(),
            OsString::from(write_probe),
        ],
        allowed_env: vec![("PATH".into(), "/usr/bin:/bin".into())],
        ..SandboxSpec::default()
    };
    let args = sandbox::build_args(&spec);
    assert!(
        !args
            .iter()
            .any(|arg| arg.to_string_lossy().contains(&token))
    );
    let status = Command::new("bwrap")
        .env("JGT_SANDBOX_TEST_INHERITED", "not-allowed")
        .args(args)
        .status()
        .unwrap();

    assert!(status.success(), "sandbox command exited with {status}");
    assert!(project.join(".jgt-sandbox-project-write").is_file());
}
