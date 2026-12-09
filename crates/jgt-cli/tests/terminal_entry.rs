use std::process::{Command, Stdio};

#[test]
fn non_tty_chat_points_to_script_commands() {
    for args in [vec![], vec!["chat"], vec!["chat", "--allow-unsandboxed"]] {
        let output = Command::new(env!("CARGO_BIN_EXE_jg-team-dev"))
            .env_clear()
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(!output.status.success());
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.contains("interactive TTY"));
        assert!(error.contains("jg-team-dev send"));
        assert!(error.contains("jg-team-dev messages"));
    }
}

#[test]
fn explicit_commands_are_available_without_a_tty() {
    for command in ["start", "send", "messages", "task", "status"] {
        let output = Command::new(env!("CARGO_BIN_EXE_jg-team-dev"))
            .env_clear()
            .args([command, "--help"])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(output.status.success(), "{command}");
        assert!(String::from_utf8(output.stdout).unwrap().contains("Usage:"));
    }
}

#[test]
fn a_coder_requires_a_board_card_before_contacting_the_hub() {
    let output = Command::new(env!("CARGO_BIN_EXE_jg-team-dev"))
        .env_clear()
        .args(["worker", "coder", "--task", "Fix the build"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("coder requires --task-id"));
}
