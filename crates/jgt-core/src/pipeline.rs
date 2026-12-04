//! Provider-neutral CI evidence. Display metadata is not merge authorization.

/// Identity independently verified by the provider, including the exact commit being checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PipelineIdentity {
    pub provider: String,
    pub host: String,
    pub repository: String,
    pub pull_request: u64,
    pub head: String,
}

impl PipelineIdentity {
    fn valid(&self) -> bool {
        !self.provider.trim().is_empty()
            && !self.host.trim().is_empty()
            && !self.repository.trim().is_empty()
            && self.pull_request != 0
            && matches!(self.head.len(), 40 | 64)
            && self
                .head
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckState {
    Passed,
    Failed,
    Pending,
    Unknown,
}

/// Opaque identifier in a trusted log store, never a URL, path, or log contents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogExcerptRef(pub u64);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PipelineCheck {
    pub name: String,
    pub head: String,
    pub state: CheckState,
    pub log_excerpt: Option<LogExcerptRef>,
}

/// `complete` means all pages and check sources were read; `fresh` means the provider
/// confirmed the PR still points at this head after collecting the checks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PipelineEvidence {
    pub identity: PipelineIdentity,
    pub complete: bool,
    pub fresh: bool,
    pub checks: Vec<PipelineCheck>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PipelineObservation {
    Checks(PipelineEvidence),
    Unavailable,
    Timeout,
    Invalid,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailedCheck {
    pub name: String,
    pub log_excerpt: Option<LogExcerptRef>,
}

/// Preserve ordinary check names while refusing potentially sensitive or unsafe provider text.
pub fn safe_check_label(label: &str) -> &str {
    let lower = label.to_ascii_lowercase();
    // Provider names are untrusted and may contain credentials. Only show combinations of
    // known CI words and numeric versions; arbitrary words are never echoed to chat or disk.
    let safe_words = ["build", "test", "tests", "unit", "integration", "lint", "check", "checks", "ci", "pipeline", "job", "ubuntu", "linux", "windows", "macos", "latest", "stable", "nightly", "debug", "release", "rust", "cargo", "node", "python", "fmt", "clippy", "x86", "x64", "arm", "coverage", "security"];
    if label.is_empty() || label.len() > 64
        || !label.bytes().all(|b| b.is_ascii_alphanumeric() || b" -_./()[]".contains(&b))
        || ["secret", "token", "password", "credential", "private", "apikey", "api-key", "bearer"].iter().any(|s| lower.contains(s))
        || lower.split(|c: char| !c.is_ascii_alphanumeric()).filter(|s| !s.is_empty()).any(|s| !safe_words.contains(&s) && !s.bytes().all(|b| b.is_ascii_digit()))
    {
        "[omitted label]"
    } else {
        label
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PipelineOutcome {
    Passed,
    Failed(Vec<FailedCheck>),
    Pending,
    NoChecks,
    Unavailable,
    Timeout,
}

impl PipelineOutcome {
    pub fn permits_merge(&self) -> bool {
        matches!(self, Self::Passed | Self::NoChecks)
    }
}

/// Aggregate only complete, fresh evidence for the requested PR and exact head.
pub fn aggregate(expected: &PipelineIdentity, observation: PipelineObservation) -> PipelineOutcome {
    if !expected.valid() {
        return PipelineOutcome::Unavailable;
    }
    let evidence = match observation {
        PipelineObservation::Unavailable | PipelineObservation::Invalid => return PipelineOutcome::Unavailable,
        PipelineObservation::Timeout => return PipelineOutcome::Timeout,
        PipelineObservation::Checks(evidence) => evidence,
    };
    if evidence.identity != *expected || !evidence.complete || !evidence.fresh {
        return PipelineOutcome::Unavailable;
    }
    if evidence.checks.iter().any(|check| {
        check.head != expected.head
            || check.name.trim().is_empty()
            || check.state == CheckState::Unknown
    }) {
        return PipelineOutcome::Unavailable;
    }
    if evidence.checks.is_empty() {
        return PipelineOutcome::NoChecks;
    }
    let failures: Vec<_> = evidence
        .checks
        .iter()
        .filter(|check| check.state == CheckState::Failed)
        .map(|check| FailedCheck {
            name: check.name.clone(),
            log_excerpt: check.log_excerpt,
        })
        .collect();
    if !failures.is_empty() {
        return PipelineOutcome::Failed(failures);
    }
    if evidence
        .checks
        .iter()
        .any(|check| check.state == CheckState::Pending)
    {
        return PipelineOutcome::Pending;
    }
    PipelineOutcome::Passed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_labels_preserve_useful_names_and_reject_sensitive_or_unsafe_text() {
        assert_eq!(safe_check_label("unit tests / ubuntu-latest"), "unit tests / ubuntu-latest");
        assert_eq!(safe_check_label("secret-token-123"), "[omitted label]");
        assert_eq!(safe_check_label("test\nspoof"), "[omitted label]");
        assert_eq!(safe_check_label(&"a".repeat(80)), "[omitted label]");
    }

    fn identity() -> PipelineIdentity {
        PipelineIdentity {
            provider: "github".into(),
            host: "example.com".into(),
            repository: "org/repo".into(),
            pull_request: 1,
            head: "a".repeat(40),
        }
    }

    fn evidence(states: &[CheckState]) -> PipelineEvidence {
        let identity = identity();
        let checks = states
            .iter()
            .enumerate()
            .map(|(i, &state)| PipelineCheck {
                name: format!("check {i}"),
                head: identity.head.clone(),
                state,
                log_excerpt: Some(LogExcerptRef(i as u64)),
            })
            .collect();
        PipelineEvidence {
            identity,
            complete: true,
            fresh: true,
            checks,
        }
    }

    #[test]
    fn aggregates_mixed_checks_and_preserves_failures() {
        let expected = identity();
        let result = aggregate(
            &expected,
            PipelineObservation::Checks(evidence(&[
                CheckState::Passed,
                CheckState::Pending,
                CheckState::Failed,
            ])),
        );
        assert_eq!(
            result,
            PipelineOutcome::Failed(vec![FailedCheck {
                name: "check 2".into(),
                log_excerpt: Some(LogExcerptRef(2))
            }])
        );
        assert!(!result.permits_merge());
        assert_eq!(
            aggregate(
                &expected,
                PipelineObservation::Checks(evidence(&[CheckState::Passed, CheckState::Pending]))
            ),
            PipelineOutcome::Pending
        );
        assert!(
            aggregate(
                &expected,
                PipelineObservation::Checks(evidence(&[CheckState::Passed]))
            )
            .permits_merge()
        );
    }

    #[test]
    fn distinguishes_no_checks_unavailable_and_timeout() {
        let expected = identity();
        assert!(aggregate(&expected, PipelineObservation::Checks(evidence(&[]))).permits_merge());
        let mut incomplete = evidence(&[]);
        incomplete.complete = false;
        assert_eq!(
            aggregate(&expected, PipelineObservation::Checks(incomplete)),
            PipelineOutcome::Unavailable
        );
        assert_eq!(
            aggregate(&expected, PipelineObservation::Unavailable),
            PipelineOutcome::Unavailable
        );
        assert_eq!(
            aggregate(&expected, PipelineObservation::Timeout),
            PipelineOutcome::Timeout
        );
        assert!(!PipelineOutcome::Timeout.permits_merge());
    }

    #[test]
    fn rejects_wrong_pr_head_stale_and_unknown_evidence() {
        let expected = identity();
        let mut wrong_pr = evidence(&[CheckState::Passed]);
        wrong_pr.identity.pull_request += 1;
        let mut wrong_head = evidence(&[CheckState::Passed]);
        wrong_head.checks[0].head = "b".repeat(40);
        let mut stale = evidence(&[CheckState::Passed]);
        stale.fresh = false;
        for invalid in [
            wrong_pr,
            wrong_head,
            stale,
            evidence(&[CheckState::Unknown]),
        ] {
            assert_eq!(
                aggregate(&expected, PipelineObservation::Checks(invalid)),
                PipelineOutcome::Unavailable
            );
        }
    }
}
