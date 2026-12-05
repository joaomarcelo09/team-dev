use jgt_core::config::{Git, TeamType};
use serde_json::{json, Value};
use std::io::Write;
use std::process::{Command, Stdio};

fn flow(input: Value) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_jg-team-dev"))
        .arg("git-flow")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    write!(child.stdin.take().unwrap(), "{input}").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    serde_json::from_slice(&output.stdout).unwrap()
}

fn handoff(git: &Git, team: TeamType, approved: bool) -> Value {
    json!({
        "stage": "handoff", "independent": team == TeamType::Independent,
        "link_required": true, "identity_matches": true, "url_present": true,
        "recorded": false, "read_back_matches": null, "approved": approved,
        "auto_merge_pr": git.for_team(team).auto_merge_pr
    })
}

fn completion(git: &Git, team: TeamType, approved: bool) -> Value {
    json!({
        "stage": "completion", "independent": team == TeamType::Independent,
        "merge_confirmed": true, "cleanup": "complete", "hub_done": null,
        "approved": approved, "auto_merge_pr": git.for_team(team).auto_merge_pr
    })
}

#[test]
fn merge_policy_controls_the_full_handoff_and_completion() {
    let off = Git { auto_commit: true, auto_push: true, auto_open_pr: true, ..Git::default() };
    let on = Git { auto_merge_pr: true, ..Git::default() };
    for (git, team, approved, authorized) in [
        (&on, TeamType::Default, false, true),
        (&off, TeamType::Default, false, false),
        (&off, TeamType::Default, true, true),
        (&off, TeamType::Independent, false, true),
    ] {
        let mut input = handoff(git, team, approved);
        if !authorized {
            assert_eq!(flow(input), "request_approval");
            assert_eq!(flow(completion(git, team, approved)), "request_approval");
            continue;
        }
        assert_eq!(flow(input.clone()), "register_pr");
        input["recorded"] = json!(true);
        assert_eq!(flow(input.clone()), "read_back_pr");
        input["read_back_matches"] = json!(false);
        assert_eq!(flow(input.clone()), "block");
        input["read_back_matches"] = json!(true);
        assert_eq!(flow(input.clone()), "continue_pipeline");
        input["identity_matches"] = json!(false);
        assert_eq!(flow(input.clone()), "block");
        input["identity_matches"] = json!(true);
        input["url_present"] = json!(false);
        assert_eq!(flow(input), "block");

        let mut done = completion(git, team, approved);
        assert_eq!(flow(done.clone()), "check_trusted_merge");
        done["hub_done"] = json!(false);
        assert_eq!(flow(done.clone()), "block");
        done["hub_done"] = json!(true);
        assert_eq!(flow(done.clone()), "done");
        done["cleanup"] = json!("unsafe");
        assert_eq!(flow(done.clone()), "block");
        done["cleanup"] = json!("complete");
        done["merge_confirmed"] = json!(false);
        assert_eq!(flow(done), "block");
    }
}

#[test]
fn independent_handoff_does_not_require_a_policy_switch() {
    let mut input = handoff(&Git::default(), TeamType::Independent, false);
    input["auto_merge_pr"] = json!(false);
    assert_eq!(flow(input), "register_pr");
    let mut input = completion(&Git::default(), TeamType::Independent, false);
    input["auto_merge_pr"] = json!(false);
    input["cleanup"] = json!("safe_deferred");
    input["hub_done"] = json!(true);
    assert_eq!(flow(input), "done_report_deferred_cleanup");
}

#[test]
fn absent_policy_is_not_authorization() {
    let mut input = handoff(&Git::default(), TeamType::Default, false);
    input.as_object_mut().unwrap().remove("auto_merge_pr");
    assert_eq!(flow(input), "request_approval");
    let mut input = completion(&Git::default(), TeamType::Default, false);
    input.as_object_mut().unwrap().remove("auto_merge_pr");
    assert_eq!(flow(input), "request_approval");
}
