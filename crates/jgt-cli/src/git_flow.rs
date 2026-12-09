use serde::{Deserialize, Serialize};
use std::io::Read;

#[derive(Debug, Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case", deny_unknown_fields)]
enum Observation {
    Plan {
        committed: Option<bool>,
        verified: bool,
    },
    Handoff {
        independent: bool,
        link_required: bool,
        identity_matches: bool,
        url_present: bool,
        recorded: bool,
        read_back_matches: Option<bool>,
        approved: bool,
        #[serde(default)]
        auto_merge_pr: bool,
    },
    Completion {
        independent: bool,
        merge_confirmed: bool,
        cleanup: Cleanup,
        hub_done: Option<bool>,
        approved: bool,
        #[serde(default)]
        auto_merge_pr: bool,
    },
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Cleanup {
    Complete,
    SafeDeferred,
    Unsafe,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    ResolvePlanState,
    VerifyCommits,
    PlanCommits,
    ContinueAfterCommits,
    Block,
    RequestApproval,
    RegisterPr,
    ReadBackPr,
    ContinuePipeline,
    LeavePrOpen,
    CheckTrustedMerge,
    Done,
    DoneReportDeferredCleanup,
}

fn decide(observation: Observation) -> Action {
    match observation {
        Observation::Plan {
            committed: None, ..
        } => Action::ResolvePlanState,
        Observation::Plan {
            committed: Some(false),
            ..
        } => Action::PlanCommits,
        Observation::Plan {
            committed: Some(true),
            verified: false,
        } => Action::VerifyCommits,
        Observation::Plan {
            committed: Some(true),
            verified: true,
        } => Action::ContinueAfterCommits,
        Observation::Handoff {
            independent,
            link_required,
            identity_matches,
            url_present,
            recorded,
            read_back_matches,
            approved,
            auto_merge_pr,
        } => {
            if !independent && !approved && !auto_merge_pr {
                return Action::RequestApproval;
            }
            if !link_required || !identity_matches || !url_present {
                return Action::Block;
            }
            if !recorded {
                return Action::RegisterPr;
            }
            match read_back_matches {
                None => Action::ReadBackPr,
                Some(false) => Action::Block,
                Some(true) if approved || auto_merge_pr => Action::ContinuePipeline,
                Some(true) => Action::LeavePrOpen,
            }
        }
        Observation::Completion {
            independent,
            merge_confirmed,
            cleanup,
            hub_done,
            approved,
            auto_merge_pr,
        } => {
            if !independent && !approved && !auto_merge_pr {
                return Action::RequestApproval;
            }
            if !merge_confirmed || matches!(cleanup, Cleanup::Unsafe) {
                return Action::Block;
            }
            if !independent && matches!(cleanup, Cleanup::SafeDeferred) {
                return Action::Block;
            }
            match hub_done {
                None => Action::CheckTrustedMerge,
                Some(false) => Action::Block,
                Some(true) => match cleanup {
                    Cleanup::Complete => Action::Done,
                    Cleanup::SafeDeferred => Action::DoneReportDeferredCleanup,
                    Cleanup::Unsafe => Action::Block,
                },
            }
        }
    }
}

pub fn run() -> anyhow::Result<()> {
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input)?;
    let observation = serde_json::from_str(&input)?;
    println!("{}", serde_json::to_string(&decide(observation))?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn action(input: &str) -> Action {
        decide(serde_json::from_str(input).unwrap())
    }

    #[test]
    fn handoff_requires_registration_and_readback_before_pipeline() {
        let input =
            |identity_matches, url_present, recorded, read_back_matches| Observation::Handoff {
                independent: true,
                link_required: true,
                identity_matches,
                url_present,
                recorded,
                read_back_matches,
                approved: false,
                auto_merge_pr: false,
            };
        assert_eq!(decide(input(true, true, false, None)), Action::RegisterPr);
        assert_eq!(decide(input(true, true, true, None)), Action::ReadBackPr);
        assert_eq!(decide(input(true, true, true, Some(false))), Action::Block);
        assert_eq!(
            decide(input(true, true, true, Some(true))),
            Action::LeavePrOpen
        );
        assert_eq!(decide(input(false, true, true, Some(true))), Action::Block);
        assert_eq!(decide(input(true, false, false, None)), Action::Block);
        assert_eq!(
            action(
                r#"{"stage":"handoff","independent":true,"link_required":false,"identity_matches":true,"url_present":true,"recorded":true,"read_back_matches":true,"approved":false}"#
            ),
            Action::Block
        );
    }

    #[test]
    fn committed_plan_must_be_verified_before_continuing() {
        assert_eq!(
            action(r#"{"stage":"plan","committed":null,"verified":false}"#),
            Action::ResolvePlanState
        );
        assert_eq!(
            action(r#"{"stage":"plan","committed":false,"verified":false}"#),
            Action::PlanCommits
        );
        assert_eq!(
            action(r#"{"stage":"plan","committed":true,"verified":false}"#),
            Action::VerifyCommits
        );
        assert_eq!(
            action(r#"{"stage":"plan","committed":true,"verified":true}"#),
            Action::ContinueAfterCommits
        );
    }

    #[test]
    fn deferred_cleanup_requires_confirmed_merge_and_hub_acceptance() {
        let input = |merge_confirmed, cleanup, hub_done| Observation::Completion {
            independent: true,
            merge_confirmed,
            cleanup,
            hub_done,
            approved: false,
            auto_merge_pr: false,
        };
        assert_eq!(
            decide(input(false, Cleanup::SafeDeferred, None)),
            Action::Block
        );
        assert_eq!(
            decide(input(true, Cleanup::SafeDeferred, None)),
            Action::CheckTrustedMerge
        );
        assert_eq!(
            decide(input(true, Cleanup::SafeDeferred, Some(false))),
            Action::Block
        );
        assert_eq!(
            decide(input(true, Cleanup::SafeDeferred, Some(true))),
            Action::DoneReportDeferredCleanup
        );
        assert_eq!(
            decide(input(true, Cleanup::Unsafe, Some(true))),
            Action::Block
        );
        assert_eq!(
            decide(input(true, Cleanup::Complete, Some(true))),
            Action::Done
        );
    }

    #[test]
    fn default_team_requires_approval_and_does_not_accept_deferred_cleanup() {
        let handoff = Observation::Handoff {
            independent: false,
            link_required: true,
            identity_matches: true,
            url_present: true,
            recorded: true,
            read_back_matches: Some(true),
            approved: false,
            auto_merge_pr: false,
        };
        assert_eq!(decide(handoff), Action::RequestApproval);
        let completion = |approved, cleanup| Observation::Completion {
            independent: false,
            merge_confirmed: true,
            cleanup,
            hub_done: Some(true),
            approved,
            auto_merge_pr: false,
        };
        assert_eq!(
            decide(completion(false, Cleanup::Complete)),
            Action::RequestApproval
        );
        assert_eq!(
            decide(completion(true, Cleanup::SafeDeferred)),
            Action::Block
        );
        assert_eq!(decide(completion(true, Cleanup::Complete)), Action::Done);
    }
}
