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
        (&on, TeamType::Independent, false, true),
        (&off, TeamType::Independent, true, true),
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
        let next = if approved || git.auto_merge_pr { "continue_pipeline" } else { "leave_pr_open" };
        assert_eq!(flow(input.clone()), next);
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

#[test]
fn independent_route_and_git_coder_reach_the_merge_decisions() {
    let coordinator = include_str!("../../../skills/coordinator/git.md");
    let routing = coordinator.split("## Git routing and completion").nth(1).unwrap();
    let brief = routing.split_once("**PR discovery before publication.**").unwrap().0;
    let brief = brief.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(brief.contains("In every delivery brief distinguish an absent URL, validated shortcut and numbered pin."));
    assert!(brief.contains("For a pinned update supply the verified earlier published commit, saved chain and prior delivery evidence."));
    assert!(routing.contains("Review routes to To merge"));
    assert!(routing.contains("the task stays in To merge"));
    let shared = routing.split("**PR handoff and completion.**").nth(1).unwrap()
        .split("**Independent pipeline.**").next().unwrap();
    for requirement in [
        "jg-team-dev git-flow", "stage: \"handoff\"", "stage: \"completion\"",
        "auto-merge-PR", "explicit user approval", "register_pr", "read_back_pr",
        "leave_pr_open", "check_trusted_merge", "close the run",
    ] {
        assert!(shared.contains(requirement), "missing {requirement}");
    }
    for guide in [
        include_str!("../../../skills/git-coder/SKILL.md"),
        include_str!("../../../skills/git-coder/git-coder/SKILL.md"),
    ] {
        let push = guide.split_once("2. **Push.**").unwrap().1
            .split_once("3. **Open PR.**").unwrap().0;
        let push = push.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(push.contains("Apply discovery and selection above first."));
        assert!(push.contains(r#"Only when a push is required and authorized, use `git -C <worktree> push -u origin "<branch>"`"#));
        assert!(push.contains("If it is rejected, stop with `blocked` and report the output; never retry with force."));
        let open_pr = guide.split("3. **Open PR.**").nth(1).unwrap()
            .split("4. **Merge PR.**").next().unwrap();
        let open_pr = open_pr.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(open_pr.contains("Apply the selection and race checks above."));
        assert!(open_pr.contains("For creation and reuse, repeat full discovery and numbered verification before registration."));
        assert!(open_pr.contains("For an exact merged PR, report it for trusted completion and stop."));
        assert!(open_pr.contains("awaitingManualMerge: true"));
        assert!(open_pr.contains("task register-pr"));
        assert!(open_pr.contains("readback"));
        assert!(open_pr.contains("does not by itself authorize merge"));
        assert!(guide.contains("provider's merged PR head"));
    }
}

#[test]
fn historical_branch_recovery_preserves_the_approved_delivery() {
    let coordinator = include_str!("../../../skills/coordinator/git.md");
    let (_, routing) = coordinator.split_once("## Git routing and completion").unwrap();
    let (_, recovery) = routing.split_once("**Blocked branch reuse recovery.**").unwrap();
    let (recovery, _) = recovery.split_once("- A verified CI failure").unwrap();
    let normalized = recovery.split_whitespace().collect::<Vec<_>>().join(" ");
    for requirement in [
        "Unrelated merged history alone is no collision.",
        "When authorized, verify it was the sole blocker from the activity log, blocked worker result, completed Git steps, previous column, saved review outcome and boundary, Board URL, branch and worktree binding.",
        "Never infer approval from round count. Exhausted review with outstanding changes is ineligible.",
        "Ensure the worker has corrected instructions via approved distribution or an explicit consistent recovery brief.",
        "Reactivate the original plan with its recorded cards if needed.",
        "use `task_move` to restore only the activity-log previous column (normally To merge).",
        "Start a fresh run on the same card and worktree. Preserve completed review, round count, commit receipts and fix boundary.",
        "Dispatch a fresh Git-coder with the original approved evidence and only remaining authorized steps.",
        r#"Require `jg-team-dev snapshot --task JGT-n --worktree "<worktree>" --verify-commits`, matching saved epoch, ordered boundaries, bound branch and exact local HEAD."#,
        "Reuse verified commits without recommitting, amending, rebasing or renaming the branch.",
        "Repeat full discovery above including Board URL and live remote, selection, registration and readback.",
        "Preserve manual handoff or separate merge authorization and fresh CI gates.",
    ] {
        assert!(normalized.contains(requirement), "missing {requirement}");
    }
}

#[test]
fn recorded_pr_retry_reaches_completion_without_a_handoff() {
    let coordinator = include_str!("../../../skills/coordinator/git.md");
    let shared = coordinator.split("**PR handoff and completion.**").nth(1).unwrap()
        .split("**Independent pipeline.**").next().unwrap();
    let completion_route = shared.split("After every confirmed merge").nth(1).unwrap();
    assert!(completion_route.contains("independently of the handoff"));
    assert!(completion_route.contains("already have a recorded PR"));
    assert!(completion_route.contains("stage: \"completion\""));
    assert!(completion_route.contains("check_trusted_merge"));

    let mut input = completion(&Git::default(), TeamType::Independent, false);
    assert_eq!(flow(input.clone()), "check_trusted_merge");
    input["hub_done"] = json!(false);
    assert_eq!(flow(input.clone()), "block");
    input["hub_done"] = json!(true);
    input["cleanup"] = json!("safe_deferred");
    assert_eq!(flow(input.clone()), "done_report_deferred_cleanup");
    input["cleanup"] = json!("unsafe");
    assert_eq!(flow(input.clone()), "block");
    input["cleanup"] = json!("complete");
    input["merge_confirmed"] = json!(false);
    assert_eq!(flow(input), "block");
}

#[test]
fn merge_guides_check_provider_head_before_and_after_merge() {
    for guide in [
        include_str!("../../../skills/git-coder/SKILL.md"),
        include_str!("../../../skills/git-coder/git-coder/SKILL.md"),
    ] {
        let merge = guide.split("4. **Merge PR.**").nth(1).unwrap()
            .split("## Independent pipeline gate").next().unwrap();
        let preflight = merge.find("Immediately before merging").unwrap();
        let command = merge.find("gh pr merge <n> --merge --match-head-commit <reviewed-head>").unwrap();
        let confirmation = merge.find("Confirm that the matching task PR is merged").unwrap();
        assert!(preflight < command && command < confirmation);
        let check = &merge[preflight..command];
        for requirement in ["url,state,headRefName,headRefOid", "authorized reviewed head",
            "current task branch HEAD", "unavailable or differs", "stop with `blocked`",
            "--match-head-commit <reviewed-head>"] {
            assert!(check.contains(requirement), "missing {requirement}");
        }
        assert!(merge[confirmation..].contains("identities or heads differ"));
        assert!(merge[confirmation..].contains("provider evidence is unavailable"));
    }
}
