use jgt_core::{
    registry, config::TeamType,
};
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
};
struct Fixture {
    root: PathBuf,
    project: PathBuf,
    nested: PathBuf,
    config: PathBuf,
    data: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "jgt-policy-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let project = root.join("project");
        let nested = project.join("nested/deeper");
        let config = root.join("fake-home/config");
        let data = root.join("fake-home/data");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir_all(&config).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::write(
            config.join("config.toml"),
            "[git]\nauto_commit = true\nbranch_pattern = 'fake-home/{key}'\nauto_push = false\nauto_open_pr = false\nauto_merge_pr = true\n",
        )
        .unwrap();
        Self {
            root,
            project,
            nested,
            config,
            data,
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_jg-team-dev"));
        command
            .env_clear()
            .env("HOME", self.root.join("fake-home"))
            .env("JGT_CONFIG_DIR", &self.config)
            .env("JGT_DATA_DIR", &self.data)
            .current_dir(&self.nested)
            .arg("git-policy");
        command
    }

}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn text(output: &Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn assert_safety_text(output: &str) {
    assert!(output.contains(
        "Always: reviewer approval (card past Review) before any commit, push or pull request"
    ));
    assert!(output.contains("Never: commit, merge or push on main; force-push."));
}

#[test]
fn local_policy_still_uses_config_and_registered_team_type() {
    let fixture = Fixture::new();
    registry::set_team_type(&fixture.data, &fixture.project, TeamType::Default).unwrap();
    let default = text(&fixture.command().output().unwrap());
    assert!(default.contains("branch pattern: fake-home/{key}"));
    assert!(default.contains("auto-commit: ON"));
    assert!(default.contains("auto-push: OFF"));
    assert!(default.contains("auto-open-PR: OFF"));
    assert!(default.contains("auto-merge-PR: ON"));
    assert!(!default.contains("independent"));
    assert_safety_text(&default);

    registry::set_team_type(&fixture.data, &fixture.project, TeamType::Independent).unwrap();
    let independent = text(&fixture.command().output().unwrap());
    assert!(independent.contains("branch pattern: fake-home/{key}"));
    assert!(independent.contains("auto-merge-PR: ON"));
    for step in ["auto-commit", "auto-push", "auto-open-PR"] {
        assert!(!independent.contains(step), "{independent}");
    }
    assert!(independent.contains("Existing review and Git authorization gates apply"));
    assert!(independent.contains("Never write directly to the default branch or force-push"));
}
