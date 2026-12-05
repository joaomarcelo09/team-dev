use std::{fs, path::PathBuf, process::Command};

#[test]
fn missing_subjects_file_is_reported_before_contacting_the_hub() {
    let root = std::env::temp_dir().join(format!("jgt-subjects-cli-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let missing = root.join("subjects.json");
    let output = Command::new(env!("CARGO_BIN_EXE_jg-team-dev"))
        .args(["commit-boundary", "--task", "JGT-152", "--worktree"])
        .arg(&root)
        .arg("--subjects-file")
        .arg(&missing)
        .env("JGT_SOCKET", root.join("absent-hub.sock"))
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("reading commit subjects file"), "{stderr}");
    assert!(stderr.contains(&missing.display().to_string()), "{stderr}");
    assert!(stderr.contains("create this JSON file"), "{stderr}");
    assert!(!PathBuf::from(&missing).exists());
    fs::remove_dir_all(root).unwrap();
}
