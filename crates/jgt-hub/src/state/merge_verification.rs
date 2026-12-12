//! Matching-PR verification contract for the independent team's Done transition.
//!
//! The Hub resolves provider identity from trusted host-launch registration, then verifies the
//! matching PR through the host user's `gh` or `glab` login.

use crate::db::TaskMergeBinding;
use jgt_core::{
    Task,
    config::Git,
    pipeline::{
        CheckState, PipelineCheck, PipelineEvidence, PipelineIdentity, PipelineObservation,
        PipelineOutcome,
    },
    repository_identity::{RepositoryIdentityStore, RepositoryProvider},
};
use sha1::{Digest, Sha1};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ffi::OsStr,
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, mpsc::sync_channel},
    thread,
    time::{Duration, Instant},
};

use super::Hub;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExpectedPullRequest {
    pub task_id: String,
    pub task_updated_at: i64,
    /// The task workspace is only a lookup key for the trusted resolver.
    pub workspace: String,
    /// Provider identity captured during repository lookup and checked again during verification.
    pub provider: HostingProvider,
    /// Host identity captured during repository lookup and checked again during verification.
    pub hostname: String,
    /// Resolved from trusted workspace/repository context, never from the card's PR URL.
    pub repository: String,
    pub branch: String,
    /// The URL supplies only a candidate number; the provider must confirm the full identity.
    pub number: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ObservedPullRequest {
    pub number: Option<u64>,
    pub repository: Option<String>,
    pub head_branch: Option<String>,
    pub merged: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PullRequestVerification {
    /// Binds provider data to the identity supplied for this verification request.
    pub verified_for: ExpectedPullRequest,
    pub pull_request: ObservedPullRequest,
}

/// These identities must come from host-controlled review evidence, never task metadata.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReviewedTree(String);

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HeadCommit(String);

fn valid_object_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[allow(dead_code)]
impl ReviewedTree {
    pub(crate) fn new(value: &str) -> Result<Self, MergeVerificationError> {
        if !valid_object_id(value) {
            return Err(MergeVerificationError::ProviderError);
        }
        Ok(Self(value.to_owned()))
    }
}

impl HeadCommit {
    fn new(value: &str) -> Result<Self, MergeVerificationError> {
        if !valid_object_id(value) {
            return Err(MergeVerificationError::ProviderError);
        }
        Ok(Self(value.to_owned()))
    }
}

/// A durable host-controlled binding must include a generation that changes on every update,
/// including when an earlier value is restored. Callers must recheck it atomically at use time.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReviewedBinding {
    pub expected: ExpectedPullRequest,
    pub tree: ReviewedTree,
    pub generation: u64,
}

/// Implementations independently authenticate the exact commit-to-tree mapping in this repository.
/// A branch lookup, task claim, or unverified provider response cannot implement this contract.
#[allow(dead_code)]
pub(crate) trait CommitTreeVerifier {
    fn tree_for_commit(
        &self,
        repository: &TrustedRepository,
        commit: &HeadCommit,
    ) -> Result<ReviewedTree, MergeVerificationError>;
}

/// Reads the current host-controlled binding; missing evidence must return an error.
#[allow(dead_code)]
pub(crate) trait ReviewedBindingSource {
    fn current(&self) -> Result<ReviewedBinding, MergeVerificationError>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MergeVerificationError {
    Unavailable,
    ProviderError,
}

/// A trusted source for the workspace repository and provider-observed PR state.
///
/// Implementations must not derive the expected repository or branch from Coordinator/user claims.
pub(crate) trait MergeVerifier: Send + Sync {
    fn merge_conflict(&self, _expected: &ExpectedPullRequest, _head: &str, _base: &str, _base_branch: &str) -> Result<bool, MergeVerificationError> {
        Err(MergeVerificationError::Unavailable)
    }
    fn pipeline(&self, _expected: &ExpectedPullRequest, _head: &str) -> PipelineObservation {
        PipelineObservation::Invalid
    }

    fn verify_tree(
        &self,
        _expected: &ExpectedPullRequest,
        _tree: &ReviewedTree,
    ) -> Result<(), MergeVerificationError> {
        Err(MergeVerificationError::Unavailable)
    }
    fn trusted_repository(
        &self,
        workspace: &str,
    ) -> Result<Option<TrustedRepository>, MergeVerificationError>;

    fn verify(
        &self,
        expected: &ExpectedPullRequest,
    ) -> Result<Option<PullRequestVerification>, MergeVerificationError>;
}

/// Resolves a workspace to host and repository identity from host-controlled project metadata.
/// The workspace value is a lookup key; this must not derive identity from a task PR URL.
pub(crate) trait TrustedRepositoryResolver: Send + Sync {
    fn resolve(&self, workspace: &str)
    -> Result<Option<TrustedRepository>, MergeVerificationError>;
}

/// Reads identities from the host-only core store.
pub(crate) struct HostRepositoryResolver {
    store: RepositoryIdentityStore,
}

impl HostRepositoryResolver {
    pub(crate) fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            store: RepositoryIdentityStore::new(data_dir),
        }
    }
}

impl TrustedRepositoryResolver for HostRepositoryResolver {
    fn resolve(
        &self,
        workspace: &str,
    ) -> Result<Option<TrustedRepository>, MergeVerificationError> {
        let Some(identity) = self
            .store
            .lookup(Path::new(workspace))
            .map_err(|_| MergeVerificationError::Unavailable)?
        else {
            return Ok(None);
        };
        // An old workspace binding must not turn a repository container into a single repo.
        if !Path::new(workspace)
            .ancestors()
            .any(|path| path.join(".git").exists())
        {
            return Ok(None);
        }
        let provider = match identity.provider() {
            RepositoryProvider::GitHub => HostingProvider::GitHub,
            RepositoryProvider::GitLab => HostingProvider::GitLab,
        };
        TrustedRepository::new(provider, identity.hostname(), identity.repository()).map(Some)
    }
}

/// Fail-closed verifier retained for callers that explicitly need no provider access.
#[allow(dead_code)]
pub(crate) struct UnavailableMergeVerifier;

impl MergeVerifier for UnavailableMergeVerifier {
    fn trusted_repository(
        &self,
        _workspace: &str,
    ) -> Result<Option<TrustedRepository>, MergeVerificationError> {
        Err(MergeVerificationError::Unavailable)
    }

    fn verify(
        &self,
        _expected: &ExpectedPullRequest,
    ) -> Result<Option<PullRequestVerification>, MergeVerificationError> {
        Err(MergeVerificationError::Unavailable)
    }
}

/// Provider identity comes from trusted repository context. The PR URL is deliberately not an
/// input to either command construction or response parsing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HostingProvider {
    GitHub,
    GitLab,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TrustedRepository {
    provider: HostingProvider,
    hostname: String,
    repository: String,
}

impl TrustedRepository {
    pub(crate) fn new(
        provider: HostingProvider,
        hostname: impl Into<String>,
        repository: impl Into<String>,
    ) -> Result<Self, MergeVerificationError> {
        let trusted = Self {
            provider,
            hostname: hostname.into(),
            repository: repository.into(),
        };
        trusted.validate_identity()?;
        Ok(trusted)
    }

    fn validate_identity(&self) -> Result<(), MergeVerificationError> {
        if !valid_hostname(&self.hostname) {
            return Err(MergeVerificationError::ProviderError);
        }
        validate_repository_path(&self.repository, self.provider)
    }

    fn validate_expected(
        &self,
        expected: &ExpectedPullRequest,
        provider: HostingProvider,
    ) -> Result<(), MergeVerificationError> {
        self.validate_identity()?;
        if self.provider != provider
            || expected.provider != provider
            || self.hostname != expected.hostname
            || self.repository != expected.repository
            || expected.number == 0
            || !valid_branch(&expected.branch)
        {
            return Err(MergeVerificationError::ProviderError);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProviderCommandError {
    MissingExecutable,
    InvalidCommand,
    SpawnFailed,
    TimedOut,
    NonZeroExit,
    TransientFailure,
    OutputTooLarge,
    InvalidOutput,
}

fn pipeline_command_error(error: ProviderCommandError) -> MergeVerificationError {
    match error {
        ProviderCommandError::TimedOut | ProviderCommandError::TransientFailure => MergeVerificationError::Unavailable,
        _ => MergeVerificationError::ProviderError,
    }
}

/// Executes a validated provider command. Tests inject a fixture runner and never launch CLIs.
trait ProviderCommandRunner: Send + Sync {
    fn run(&self, command: &ProviderCommand) -> Result<String, ProviderCommandError>;
}

/// Runs the user's installed `gh` or `glab` on the host with no shell and bounded output/time.
struct HostCliRunner;

impl ProviderCommandRunner for HostCliRunner {
    fn run(&self, command: &ProviderCommand) -> Result<String, ProviderCommandError> {
        validate_provider_command(command)?;
        let executable =
            find_host_executable(command.program, std::env::var_os("PATH").as_deref())?;
        let mut process = Command::new(executable);
        process
            .args(&command.argv)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GH_PROMPT_DISABLED", "1")
            .env("GLAB_PROMPT_DISABLED", "1")
            .env_remove("GH_DEBUG")
            .env_remove("GH_DEBUG_FORMAT")
            .env_remove("GLAB_DEBUG")
            .env_remove("GIT_TRACE")
            .env_remove("GIT_TRACE_CURL")
            .env_remove("GIT_TRACE_PACKET")
            .env_remove("GIT_TRACE_SETUP")
            .env_remove("GIT_TRACE_PACK_ACCESS")
            .env_remove("GIT_TRACE_SHALLOW")
            .env_remove("GIT_TRACE_REFS")
            .env_remove("GIT_TRACE_FSMONITOR")
            .env_remove("GIT_TRACE_REDACT")
            .env_remove("GIT_TRACE2")
            .env_remove("GIT_TRACE2_EVENT")
            .env_remove("GIT_TRACE2_PERF")
            .env_remove("GIT_CURL_VERBOSE");
        for (name, value) in &command.environment {
            process.env(name, value);
        }
        let mut child = process
            .spawn()
            .map_err(|_| ProviderCommandError::SpawnFailed)?;
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(ProviderCommandError::SpawnFailed);
        };
        let Some(stderr) = child.stderr.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(ProviderCommandError::SpawnFailed);
        };
        let (error_tx, error_rx) = sync_channel(1);
        let error_reader = thread::spawn(move || {
            let _ = error_tx.send(read_bounded_output(stderr));
        });
        let (output_tx, output_rx) = sync_channel(1);
        let reader = match thread::Builder::new()
            .name("merge-verifier-output".into())
            .spawn(move || {
                let _ = output_tx.send(read_bounded_output(stdout));
            }) {
            Ok(reader) => reader,
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(ProviderCommandError::SpawnFailed);
            }
        };

        let deadline = Instant::now() + PROVIDER_COMMAND_TIMEOUT;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    let output = output_rx
                        .recv_timeout(remaining)
                        .map_err(|_| ProviderCommandError::TimedOut)?
                        .map_err(|_| ProviderCommandError::InvalidOutput)?;
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    let stderr = error_rx.recv_timeout(remaining)
                        .map_err(|_| ProviderCommandError::TimedOut)?
                        .map_err(|_| ProviderCommandError::InvalidOutput)?;
                    drop(reader);
                    drop(error_reader);
                    if !status.success() {
                        return Err(classify_provider_failure(&stderr));
                    }
                    if output.len() > MAX_PROVIDER_RESPONSE_BYTES {
                        return Err(ProviderCommandError::OutputTooLarge);
                    }
                    return String::from_utf8(output)
                        .map_err(|_| ProviderCommandError::InvalidOutput);
                }
                Ok(None) if Instant::now() < deadline => thread::sleep(PROVIDER_POLL_INTERVAL),
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    drop(reader);
                    return Err(ProviderCommandError::TimedOut);
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    drop(reader);
                    return Err(ProviderCommandError::SpawnFailed);
                }
            }
        }
    }
}

fn classify_provider_failure(stderr: &[u8]) -> ProviderCommandError {
    if stderr.len() > MAX_PROVIDER_RESPONSE_BYTES {
        return ProviderCommandError::OutputTooLarge;
    }
    let Ok(message) = std::str::from_utf8(stderr) else {
        return ProviderCommandError::InvalidOutput;
    };
    let message = message.to_ascii_lowercase();
    if ["authentication", "unauthorized", "forbidden", "http 401", "http 403", "invalid token", "login required"]
        .iter().any(|term| message.contains(term)) {
        return ProviderCommandError::NonZeroExit;
    }
    if ["connection refused", "connection reset", "connection timed out", "i/o timeout", "no such host", "temporary failure in name resolution", "could not resolve host", "network is unreachable", "tls handshake timeout"]
        .iter().any(|term| message.contains(term)) {
        return ProviderCommandError::TransientFailure;
    }
    for prefix in ["http ", "status code: ", "status: "] {
        if let Some(status) = message.split_once(prefix).map(|(_, suffix)| suffix) {
            let bytes = status.as_bytes();
            if bytes.len() >= 3 && bytes[0] == b'5' && bytes[1].is_ascii_digit()
                && bytes[2].is_ascii_digit() && bytes.get(3).is_none_or(|b| !b.is_ascii_digit()) {
                return ProviderCommandError::TransientFailure;
            }
        }
    }
    ProviderCommandError::NonZeroExit
}

const MAX_PROVIDER_RESPONSE_BYTES: usize = 1024 * 1024;
const PROVIDER_COMMAND_TIMEOUT: Duration = Duration::from_secs(15);
const PROVIDER_POLL_INTERVAL: Duration = Duration::from_millis(10);

fn read_bounded_output(stdout: impl Read) -> io::Result<Vec<u8>> {
    let mut limited = stdout.take((MAX_PROVIDER_RESPONSE_BYTES + 1) as u64);
    let mut output = Vec::new();
    limited.read_to_end(&mut output)?;
    Ok(output)
}

fn find_host_executable(
    program: &str,
    search_path: Option<&OsStr>,
) -> Result<PathBuf, ProviderCommandError> {
    if !matches!(program, "gh" | "glab") {
        return Err(ProviderCommandError::InvalidCommand);
    }
    let Some(search_path) = search_path else {
        return Err(ProviderCommandError::MissingExecutable);
    };
    for directory in std::env::split_paths(search_path) {
        if !directory.is_absolute() {
            continue;
        }
        let candidate = directory.join(program);
        if inside_git_worktree(&candidate) {
            continue;
        }
        let Some(candidate_directory) = candidate.parent() else {
            continue;
        };
        let Ok(candidate_directory) = candidate_directory.canonicalize() else {
            continue;
        };
        if inside_git_worktree(&candidate_directory) {
            continue;
        }
        let Ok(executable) = candidate.canonicalize() else {
            continue;
        };
        if executable.is_file() && !inside_git_worktree(&executable) {
            return Ok(executable);
        }
    }
    Err(ProviderCommandError::MissingExecutable)
}

fn inside_git_worktree(path: &Path) -> bool {
    path.ancestors()
        .any(|ancestor| ancestor.join(".git").exists())
}

fn validate_provider_command(command: &ProviderCommand) -> Result<(), ProviderCommandError> {
    let (host_key, valid_endpoint) = match command.program {
        "gh" => (
            "GH_HOST",
            ((command.argv.len() == 2
                || (command.argv.len() == 3 && command.argv[2] == "--include"))
                && command.argv[0] == "api"
                && valid_github_endpoint(&command.argv[1])
                && (command.argv.len() == 2 || command.argv[1].contains("?per_page=100&page=")))
                || valid_github_conflict_command(&command.argv),
        ),
        "glab" => (
            "GITLAB_HOST",
            (command.argv.len() == 2
                || (command.argv.len() == 3 && command.argv[2] == "--include"))
                && command.argv[0] == "api"
                && valid_gitlab_endpoint(&command.argv[1])
                && (command.argv.len() == 2
                    || command.argv[1].contains("?per_page=100&page=")
                    || command.argv[1].contains("/repository/tree?")),
        ),
        _ => return Err(ProviderCommandError::InvalidCommand),
    };
    if !valid_endpoint
        || command.environment.len() != 1
        || command.environment[0].0 != host_key
        || !valid_hostname(&command.environment[0].1)
    {
        return Err(ProviderCommandError::InvalidCommand);
    }
    Ok(())
}

const GITHUB_CONFLICT_QUERY: &str = concat!(
    "query=query($owner:String!,$name:String!,$number:Int!){",
    "repository(owner:$owner,name:$name){nameWithOwner pullRequest(number:$number){",
    "number state mergeable headRefName headRefOid headRepository{nameWithOwner} ",
    "baseRepository{nameWithOwner} baseRefName baseRef{target{oid}}}}}",
);

fn valid_github_conflict_command(argv: &[String]) -> bool {
    let args: Vec<&str> = argv.iter().map(String::as_str).collect();
    let ["api", "graphql", "-f", GITHUB_CONFLICT_QUERY, "-f", owner, "-f", name, "-F", number] = args.as_slice() else {
        return false;
    };
    let (Some(owner), Some(name), Some(number)) = (
        owner.strip_prefix("owner="), name.strip_prefix("name="), number.strip_prefix("number="),
    ) else {
        return false;
    };
    validate_repository_path(&format!("{owner}/{name}"), HostingProvider::GitHub).is_ok()
        && valid_positive_number(number)
}

fn valid_github_endpoint(endpoint: &str) -> bool {
    let Some(rest) = endpoint.strip_prefix("repos/") else {
        return false;
    };
    if let Some((repository, number)) = rest.split_once("/pulls/") {
        return validate_repository_path(repository, HostingProvider::GitHub).is_ok()
            && valid_positive_number(number);
    }
    if let Some((repository, commit)) = rest.split_once("/git/commits/") {
        return validate_repository_path(repository, HostingProvider::GitHub).is_ok()
            && valid_object_id(commit);
    }
    if let Some((repository, suffix)) = rest.split_once("/commits/") {
        if let Some((commit, resource)) = suffix.split_once('/') {
            return validate_repository_path(repository, HostingProvider::GitHub).is_ok()
                && valid_object_id(commit)
                && resource
                    .split_once("?per_page=100&page=")
                    .is_some_and(|(kind, page)| {
                        matches!(kind, "check-runs" | "status") && valid_positive_number(page)
                    });
        }
    }
    false
}

fn validate_github_pagination(
    headers: &str,
    repository: &TrustedRepository,
    head: &str,
    resource: &str,
    page: usize,
    pages: usize,
) -> Result<(), MergeVerificationError> {
    let error = MergeVerificationError::ProviderError;
    let mut lines = headers.lines();
    let status = lines.next().ok_or(error.clone())?.trim_end_matches('\r');
    if !matches!(
        status,
        "HTTP/1.1 200 OK" | "HTTP/2.0 200 OK" | "HTTP/2 200 OK" | "HTTP/2.0 200" | "HTTP/2 200"
    ) {
        return Err(error);
    }
    let mut links = None;
    for line in lines {
        let (name, value) = line
            .trim_end_matches('\r')
            .split_once(':')
            .ok_or(error.clone())?;
        if name.eq_ignore_ascii_case("link") && links.replace(value.trim()).is_some() {
            return Err(error);
        }
    }
    let mut relations = HashSet::new();
    if let Some(links) = links {
        for link in links.split(',') {
            let (url, relation) = link.trim().split_once(';').ok_or(error.clone())?;
            let url = url
                .trim()
                .strip_prefix('<')
                .and_then(|v| v.strip_suffix('>'))
                .ok_or(error.clone())?;
            let relation = relation
                .trim()
                .strip_prefix("rel=\"")
                .and_then(|v| v.strip_suffix('"'))
                .ok_or(error.clone())?;
            if !relations.insert(relation) {
                return Err(error);
            }
            let target = match relation {
                "next" if page < pages => page + 1,
                "prev" if page > 1 => page - 1,
                "first" if page > 1 => 1,
                "last" if page < pages => pages,
                _ => return Err(error),
            };
            let uri: axum::http::Uri = url.parse().map_err(|_| error.clone())?;
            let host = if repository.hostname == "github.com" {
                "api.github.com"
            } else {
                &repository.hostname
            };
            let prefix = if repository.hostname == "github.com" {
                ""
            } else {
                "/api/v3"
            };
            if uri.scheme_str() != Some("https")
                || uri.authority().map(|v| v.as_str()) != Some(host)
                || uri.path()
                    != format!(
                        "{prefix}/repos/{}/commits/{head}/{resource}",
                        repository.repository
                    )
            {
                return Err(error);
            }
            let mut params = HashMap::new();
            for param in uri.query().ok_or(error.clone())?.split('&') {
                let (key, value) = param.split_once('=').ok_or(error.clone())?;
                if params.insert(key, value).is_some() {
                    return Err(error);
                }
            }
            if params.len() != 2
                || params.get("per_page") != Some(&"100")
                || params.get("page") != Some(&target.to_string().as_str())
            {
                return Err(error);
            }
        }
    }
    if relations.contains("next") != (page < pages) || relations.contains("prev") != (page > 1) {
        return Err(error);
    }
    Ok(())
}

fn valid_gitlab_endpoint(endpoint: &str) -> bool {
    let Some(rest) = endpoint.strip_prefix("projects/") else {
        return false;
    };
    if let Some((repository, suffix)) = rest.split_once("/merge_requests/") {
        if let Some((number, page)) = suffix.split_once("/pipelines?per_page=100&page=") {
            return valid_encoded_gitlab_repository(repository)
                && valid_positive_number(number)
                && valid_positive_number(page);
        }
        return valid_encoded_gitlab_repository(repository) && valid_positive_number(suffix);
    }
    if let Some((repository, suffix)) = rest.split_once("/pipelines/") {
        if let Some((number, page)) = suffix.split_once("/jobs?per_page=100&page=") {
            return valid_encoded_gitlab_repository(repository)
                && valid_positive_number(number)
                && valid_positive_number(page);
        }
        return false;
    }
    let Some((repository, query)) = rest.split_once("/repository/tree?ref=") else {
        return false;
    };
    let Some((commit, page)) = query.split_once("&recursive=true&per_page=100&page=") else {
        return false;
    };
    valid_encoded_gitlab_repository(repository)
        && commit.len() == 40
        && valid_object_id(commit)
        && valid_positive_number(page)
}

fn valid_encoded_gitlab_repository(repository: &str) -> bool {
    let segments: Vec<_> = repository.split("%2F").collect();
    segments.len() >= 2
        && segments.iter().all(|segment| {
            !segment.is_empty()
                && *segment != "."
                && *segment != ".."
                && segment
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        })
}

fn valid_positive_number(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|byte| byte.is_ascii_digit())
        && value.parse::<u64>().ok().is_some_and(|number| number > 0)
}

/// Uses a trusted resolver plus the host's provider CLI.
pub(crate) struct CliMergeVerifier {
    resolver: Arc<dyn TrustedRepositoryResolver>,
    runner: Arc<dyn ProviderCommandRunner>,
}

impl CliMergeVerifier {
    fn new(
        resolver: Arc<dyn TrustedRepositoryResolver>,
        runner: Arc<dyn ProviderCommandRunner>,
    ) -> Self {
        Self { resolver, runner }
    }

    pub(crate) fn with_host_runner(resolver: Arc<dyn TrustedRepositoryResolver>) -> Self {
        Self::new(resolver, Arc::new(HostCliRunner))
    }

    /// Read complete evidence for a caller-supplied, independently trusted head.
    #[allow(dead_code)]
    pub(crate) fn github_pipeline(
        &self,
        expected: &ExpectedPullRequest,
        head: &str,
    ) -> PipelineObservation {
        self.github_pipeline_inner(expected, head)
            .unwrap_or(PipelineObservation::Unavailable)
    }

    fn github_pipeline_inner(
        &self,
        expected: &ExpectedPullRequest,
        head: &str,
    ) -> Result<PipelineObservation, MergeVerificationError> {
        HeadCommit::new(head)?;
        let repository = self
            .resolver
            .resolve(&expected.workspace)?
            .ok_or(MergeVerificationError::Unavailable)?;
        repository.validate_expected(expected, HostingProvider::GitHub)?;
        let pr = GitHubAdapter::lookup_command(&repository, expected)?;
        let verify_head = || -> Result<(), MergeVerificationError> {
            let response = self
                .runner
                .run(&pr)
                .map_err(pipeline_command_error)?;
            let value: serde_json::Value = serde_json::from_str(&response)
                .map_err(|_| MergeVerificationError::ProviderError)?;
            let observed_head = required_object(&value, "head")?;
            let base = required_object(&value, "base")?;
            if required_u64(&value, "number")? != expected.number
                || required_string(&value, "state")? != "open"
                || required_string(observed_head, "ref")? != expected.branch
                || required_string(observed_head, "sha")? != head
                || required_string(required_object(observed_head, "repo")?, "full_name")?
                    != repository.repository
                || required_string(required_object(base, "repo")?, "full_name")?
                    != repository.repository
            {
                return Err(MergeVerificationError::ProviderError);
            }
            Ok(())
        };
        verify_head()?;
        let mut checks = Vec::new();
        for (resource, field) in [("check-runs", "check_runs"), ("status", "statuses")] {
            let mut page = 1usize;
            let mut expected_total = None;
            let mut ids = HashSet::new();
            loop {
                let command = ProviderCommand {
                    program: "gh",
                    argv: vec![
                        "api".into(),
                        format!(
                            "repos/{}/commits/{head}/{resource}?per_page=100&page={page}",
                            repository.repository
                        ),
                        "--include".into(),
                    ],
                    environment: vec![("GH_HOST".into(), repository.hostname.clone())],
                };
                let response = self
                    .runner
                    .run(&command)
                    .map_err(pipeline_command_error)?;
                let (headers, body) = response
                    .split_once("\r\n\r\n")
                    .or_else(|| response.split_once("\n\n"))
                    .ok_or(MergeVerificationError::ProviderError)?;
                let value: serde_json::Value = serde_json::from_str(body)
                    .map_err(|_| MergeVerificationError::ProviderError)?;
                if resource == "status" && required_string(&value, "sha")? != head {
                    return Err(MergeVerificationError::ProviderError);
                }
                let items = value
                    .get(field)
                    .and_then(|v| v.as_array())
                    .ok_or(MergeVerificationError::ProviderError)?;
                let total = usize::try_from(
                    value
                        .get("total_count")
                        .and_then(serde_json::Value::as_u64)
                        .ok_or(MergeVerificationError::ProviderError)?,
                )
                .map_err(|_| MergeVerificationError::ProviderError)?;
                let pages = total.div_ceil(100).max(1);
                if pages > 1000
                    || page > pages
                    || expected_total.get_or_insert(total) != &total
                    || items.len() != total.saturating_sub((page - 1) * 100).min(100)
                {
                    return Err(MergeVerificationError::ProviderError);
                }
                validate_github_pagination(headers, &repository, head, resource, page, pages)?;
                for item in items {
                    if !ids.insert(required_u64(item, "id")?) {
                        return Err(MergeVerificationError::ProviderError);
                    }
                    let (name, state) = if resource == "check-runs" {
                        if required_string(item, "head_sha")? != head {
                            return Err(MergeVerificationError::ProviderError);
                        }
                        let state = match required_string(item, "status")? {
                            "queued" | "in_progress" | "waiting" | "requested" | "pending" => {
                                CheckState::Pending
                            }
                            "completed" => match required_string(item, "conclusion")? {
                                "success" | "neutral" | "skipped" => CheckState::Passed,
                                "failure" | "timed_out" | "cancelled" | "action_required"
                                | "startup_failure" | "stale" => CheckState::Failed,
                                _ => CheckState::Unknown,
                            },
                            _ => CheckState::Unknown,
                        };
                        (required_string(item, "name")?, state)
                    } else {
                        let state = match required_string(item, "state")? {
                            "success" => CheckState::Passed,
                            "failure" | "error" => CheckState::Failed,
                            "pending" => CheckState::Pending,
                            _ => CheckState::Unknown,
                        };
                        (required_string(item, "context")?, state)
                    };
                    if name.len() > 256 || name.chars().any(char::is_control) {
                        return Err(MergeVerificationError::ProviderError);
                    }
                    checks.push(PipelineCheck {
                        name: name.to_owned(),
                        head: head.to_owned(),
                        state,
                        log_excerpt: None,
                    });
                }
                if page == pages {
                    break;
                }
                page += 1;
            }
        }
        verify_head()?;
        if self.resolver.resolve(&expected.workspace)? != Some(repository.clone()) {
            return Err(MergeVerificationError::ProviderError);
        }
        Ok(PipelineObservation::Checks(PipelineEvidence {
            identity: PipelineIdentity {
                provider: "github".into(),
                host: repository.hostname,
                repository: repository.repository,
                pull_request: expected.number,
                head: head.into(),
            },
            complete: true,
            fresh: true,
            checks,
        }))
    }

    /// Read GitLab pipeline and job evidence for an independently trusted head.
    #[allow(dead_code)]
    pub(crate) fn gitlab_pipeline(
        &self,
        expected: &ExpectedPullRequest,
        head: &str,
    ) -> PipelineObservation {
        self.gitlab_pipeline_inner(expected, head)
            .unwrap_or(PipelineObservation::Unavailable)
    }

    fn gitlab_pipeline_inner(
        &self,
        expected: &ExpectedPullRequest,
        head: &str,
    ) -> Result<PipelineObservation, MergeVerificationError> {
        HeadCommit::new(head)?;
        let repository = self
            .resolver
            .resolve(&expected.workspace)?
            .ok_or(MergeVerificationError::Unavailable)?;
        repository.validate_expected(expected, HostingProvider::GitLab)?;
        let command = GitLabAdapter::lookup_command(&repository, expected)?;
        let verify_head = || -> Result<(), MergeVerificationError> {
            let response = self
                .runner
                .run(&command)
                .map_err(pipeline_command_error)?;
            let value: serde_json::Value = serde_json::from_str(&response)
                .map_err(|_| MergeVerificationError::ProviderError)?;
            let source = required_u64(&value, "source_project_id")?;
            let target = required_u64(&value, "target_project_id")?;
            let reference = required_string(required_object(&value, "references")?, "full")?;
            if required_u64(&value, "iid")? != expected.number
                || required_string(&value, "state")? != "opened"
                || required_string(&value, "source_branch")? != expected.branch
                || required_string(&value, "sha")? != head
                || source == 0
                || source != target
                || reference != format!("{}!{}", repository.repository, expected.number)
            {
                return Err(MergeVerificationError::ProviderError);
            }
            validate_optional_project_path(&value, "source_project", &repository.repository)?;
            validate_optional_project_path(&value, "target_project", &repository.repository)?;
            Ok(())
        };
        verify_head()?;
        let project = encode_url_path_component(&repository.repository);
        let pipelines_endpoint = format!("projects/{project}/merge_requests/{}/pipelines", expected.number);
        let find_latest = || -> Result<Option<(u64, String)>, MergeVerificationError> {
            let pipelines = gitlab_pages(self.runner.as_ref(), &repository, &pipelines_endpoint)?;
            let has_pipelines = !pipelines.is_empty();
            let mut ids = HashSet::new();
            let mut latest = None;
            for pipeline in pipelines {
                let id = required_u64(&pipeline, "id")?;
                if id == 0 || !ids.insert(id) { return Err(MergeVerificationError::ProviderError); }
                if required_string(&pipeline, "sha")? == head {
                    let status = required_string(&pipeline, "status")?.to_owned();
                    if latest.as_ref().is_none_or(|(latest_id, _)| id > *latest_id) {
                        latest = Some((id, status));
                    }
                }
            }
            if has_pipelines && latest.is_none() { return Err(MergeVerificationError::ProviderError); }
            Ok(latest)
        };
        let latest = find_latest()?;
        let mut checks = Vec::new();
        if let Some((id, status)) = &latest {
            let state = gitlab_check_state(status);
            checks.push(PipelineCheck {
                name: format!("pipeline {id}"),
                head: head.into(),
                state,
                log_excerpt: None,
            });
            let jobs = gitlab_pages(
                self.runner.as_ref(),
                &repository,
                &format!("projects/{project}/pipelines/{id}/jobs"),
            )?;
            let mut ids = HashSet::new();
            for job in jobs {
                let job_id = required_u64(&job, "id")?;
                let name = required_string(&job, "name")?;
                if job_id == 0
                    || !ids.insert(job_id)
                    || name.trim().is_empty()
                    || name.len() > 256
                    || name.chars().any(char::is_control)
                {
                    return Err(MergeVerificationError::ProviderError);
                }
                checks.push(PipelineCheck {
                    name: name.into(),
                    head: head.into(),
                    state: gitlab_check_state(required_string(&job, "status")?),
                    log_excerpt: None,
                });
            }
        }
        if find_latest()? != latest { return Err(MergeVerificationError::ProviderError); }
        verify_head()?;
        if self.resolver.resolve(&expected.workspace)? != Some(repository.clone()) {
            return Err(MergeVerificationError::ProviderError);
        }
        Ok(PipelineObservation::Checks(PipelineEvidence {
            identity: PipelineIdentity {
                provider: "gitlab".into(),
                host: repository.hostname,
                repository: repository.repository,
                pull_request: expected.number,
                head: head.into(),
            },
            complete: true,
            fresh: true,
            checks,
        }))
    }

    /// Foundation only: the caller must atomically recheck the returned binding before use.
    /// No production binding source is installed yet.
    #[allow(dead_code)]
    pub(crate) fn verify_reviewed(
        &self,
        binding: &ReviewedBinding,
        bindings: &dyn ReviewedBindingSource,
        trees: &dyn CommitTreeVerifier,
    ) -> Result<ReviewedBinding, MergeVerificationError> {
        if bindings.current()? != *binding {
            return Err(MergeVerificationError::Unavailable);
        }
        let expected = &binding.expected;
        let repository = self
            .resolver
            .resolve(&expected.workspace)?
            .ok_or(MergeVerificationError::Unavailable)?;
        repository.validate_expected(expected, repository.provider)?;
        let first = self.reviewed_head(&repository, expected)?;
        if trees.tree_for_commit(&repository, &first)? != binding.tree {
            return Err(MergeVerificationError::ProviderError);
        }
        let second = self.reviewed_head(&repository, expected)?;
        if first != second
            || self.resolver.resolve(&expected.workspace)? != Some(repository)
            || bindings.current()? != *binding
        {
            return Err(MergeVerificationError::Unavailable);
        }
        Ok(binding.clone())
    }

    fn reviewed_head(
        &self,
        repository: &TrustedRepository,
        expected: &ExpectedPullRequest,
    ) -> Result<HeadCommit, MergeVerificationError> {
        let command = match repository.provider {
            HostingProvider::GitHub => GitHubAdapter::lookup_command(repository, expected),
            HostingProvider::GitLab => GitLabAdapter::lookup_command(repository, expected),
        }?;
        let response = self
            .runner
            .run(&command)
            .map_err(|_| MergeVerificationError::ProviderError)?;
        match repository.provider {
            HostingProvider::GitHub => {
                GitHubAdapter::parse_fixture(repository, expected, &response)?
            }
            HostingProvider::GitLab => {
                GitLabAdapter::parse_fixture(repository, expected, &response)?
            }
        };
        let value: serde_json::Value =
            serde_json::from_str(&response).map_err(|_| MergeVerificationError::ProviderError)?;
        let head = match repository.provider {
            HostingProvider::GitHub => required_string(required_object(&value, "head")?, "sha")?,
            HostingProvider::GitLab => required_string(&value, "sha")?,
        };
        HeadCommit::new(head)
    }
}

#[derive(serde::Deserialize)]
struct GitHubCommitResponse {
    sha: String,
    url: String,
    tree: GitHubTreeResponse,
}

#[derive(serde::Deserialize)]
struct GitHubTreeResponse {
    sha: String,
    url: String,
}

impl CommitTreeVerifier for CliMergeVerifier {
    fn tree_for_commit(
        &self,
        repository: &TrustedRepository,
        commit: &HeadCommit,
    ) -> Result<ReviewedTree, MergeVerificationError> {
        repository.validate_identity()?;
        if !valid_object_id(&commit.0) {
            return Err(MergeVerificationError::ProviderError);
        }
        if repository.provider == HostingProvider::GitLab {
            return gitlab_tree_for_commit(self.runner.as_ref(), repository, commit);
        }
        let command = ProviderCommand {
            program: "gh",
            argv: vec![
                "api".into(),
                format!("repos/{}/git/commits/{}", repository.repository, commit.0),
            ],
            environment: vec![("GH_HOST".into(), repository.hostname.clone())],
        };
        let response = self
            .runner
            .run(&command)
            .map_err(|_| MergeVerificationError::ProviderError)?;
        let evidence: GitHubCommitResponse =
            serde_json::from_str(&response).map_err(|_| MergeVerificationError::ProviderError)?;
        let tree = ReviewedTree::new(&evidence.tree.sha)?;
        let api = if repository.hostname.eq_ignore_ascii_case("github.com") {
            "https://api.github.com".to_owned()
        } else {
            format!("https://{}/api/v3", repository.hostname)
        };
        let base = format!("{}/repos/{}/git", api, repository.repository);
        if evidence.sha != commit.0
            || evidence.url != format!("{}/commits/{}", base, commit.0)
            || evidence.tree.url != format!("{}/trees/{}", base, tree.0)
        {
            return Err(MergeVerificationError::ProviderError);
        }
        Ok(tree)
    }
}

// GitLab's tree endpoint does not expose the root ID. Rebuild every tree object from a
// complete recursive listing and check each advertised subtree ID before returning the root.
#[derive(serde::Deserialize)]
struct GitLabTreeEntry {
    id: String,
    name: String,
    path: String,
    #[serde(rename = "type")]
    kind: String,
    mode: String,
}

fn gitlab_check_state(status: &str) -> CheckState {
    match status {
        "success" | "skipped" => CheckState::Passed,
        "failed" | "canceled" => CheckState::Failed,
        "created"
        | "waiting_for_resource"
        | "preparing"
        | "pending"
        | "running"
        | "scheduled"
        | "manual" => CheckState::Pending,
        _ => CheckState::Unknown,
    }
}

fn gitlab_pages(
    runner: &dyn ProviderCommandRunner,
    repository: &TrustedRepository,
    endpoint: &str,
) -> Result<Vec<serde_json::Value>, MergeVerificationError> {
    let error = MergeVerificationError::ProviderError;
    let mut result = Vec::new();
    let mut totals = None;
    for page in 1..=1000usize {
        let command = ProviderCommand {
            program: "glab",
            argv: vec![
                "api".into(),
                format!("{endpoint}?per_page=100&page={page}"),
                "--include".into(),
            ],
            environment: vec![("GITLAB_HOST".into(), repository.hostname.clone())],
        };
        let response = runner
            .run(&command)
            .map_err(pipeline_command_error)?;
        let (headers, body) = response
            .split_once("\r\n\r\n")
            .or_else(|| response.split_once("\n\n"))
            .ok_or(error.clone())?;
        let mut lines = headers.lines();
        if !matches!(
            lines.next().ok_or(error.clone())?.trim_end_matches('\r'),
            "HTTP/1.1 200 OK" | "HTTP/2.0 200 OK" | "HTTP/2 200 OK" | "HTTP/2.0 200" | "HTTP/2 200"
        ) {
            return Err(error);
        }
        let mut metadata = HashMap::new();
        for line in lines {
            let (key, value) = line
                .trim_end_matches('\r')
                .split_once(':')
                .ok_or(error.clone())?;
            let key = key.to_ascii_lowercase();
            if matches!(
                key.as_str(),
                "x-page"
                    | "x-per-page"
                    | "x-total"
                    | "x-total-pages"
                    | "x-next-page"
                    | "x-prev-page"
            ) && metadata.insert(key, value.trim().to_owned()).is_some()
            {
                return Err(error);
            }
        }
        let get = |key: &str| metadata.get(key).map(String::as_str).ok_or(error.clone());
        let number = |key: &str| -> Result<usize, MergeVerificationError> {
            let value = get(key)?;
            let n: usize = value.parse().map_err(|_| error.clone())?;
            if n.to_string() != value {
                return Err(error.clone());
            }
            Ok(n)
        };
        let total = number("x-total")?;
        let pages = number("x-total-pages")?;
        if number("x-page")? != page
            || number("x-per-page")? != 100
            || pages != total.div_ceil(100)
            || pages > 1000
            || page > pages.max(1)
            || totals.get_or_insert((total, pages)) != &(total, pages)
            || get("x-prev-page")?
                != if page == 1 {
                    String::new()
                } else {
                    (page - 1).to_string()
                }
            || get("x-next-page")?
                != if page < pages {
                    (page + 1).to_string()
                } else {
                    String::new()
                }
        {
            return Err(error);
        }
        let batch: Vec<serde_json::Value> =
            serde_json::from_str(body).map_err(|_| error.clone())?;
        if batch.len() != total.saturating_sub((page - 1) * 100).min(100) {
            return Err(error);
        }
        result.extend(batch);
        if page >= pages {
            return Ok(result);
        }
    }
    Err(error)
}

fn gitlab_tree_for_commit(
    runner: &dyn ProviderCommandRunner,
    repository: &TrustedRepository,
    commit: &HeadCommit,
) -> Result<ReviewedTree, MergeVerificationError> {
    let error = MergeVerificationError::ProviderError;
    if commit.0.len() != 40 {
        return Err(error);
    }
    let project = encode_url_path_component(&repository.repository);
    let mut entries = Vec::new();
    let mut expected_totals = None;
    for page in 1..=1000usize {
        let command = ProviderCommand {
            program: "glab",
            argv: vec![
                "api".into(),
                format!(
                    "projects/{project}/repository/tree?ref={}&recursive=true&per_page=100&page={page}",
                    commit.0
                ),
                "--include".into(),
            ],
            environment: vec![("GITLAB_HOST".into(), repository.hostname.clone())],
        };
        let response = runner.run(&command).map_err(|_| error.clone())?;
        let (headers, body) = response
            .split_once("\r\n\r\n")
            .or_else(|| response.split_once("\n\n"))
            .ok_or(error.clone())?;
        let mut lines = headers.lines();
        let status = lines.next().ok_or(error.clone())?.trim_end_matches('\r');
        if !matches!(
            status,
            "HTTP/1.1 200 OK" | "HTTP/2.0 200 OK" | "HTTP/2 200 OK" | "HTTP/2.0 200" | "HTTP/2 200"
        ) {
            return Err(error);
        }
        let mut metadata = HashMap::new();
        for line in lines {
            let (key, value) = line
                .trim_end_matches('\r')
                .split_once(':')
                .ok_or(error.clone())?;
            let key = key.to_ascii_lowercase();
            if matches!(
                key.as_str(),
                "x-page"
                    | "x-per-page"
                    | "x-total"
                    | "x-total-pages"
                    | "x-next-page"
                    | "x-prev-page"
            ) && metadata.insert(key, value.trim().to_owned()).is_some()
            {
                return Err(error);
            }
        }
        let get = |key: &str| metadata.get(key).map(String::as_str).ok_or(error.clone());
        let number = |key: &str| -> Result<usize, MergeVerificationError> {
            let value = get(key)?;
            let parsed: usize = value.parse().map_err(|_| error.clone())?;
            if parsed.to_string() != value {
                return Err(error.clone());
            }
            Ok(parsed)
        };
        let total = number("x-total")?;
        let pages = number("x-total-pages")?;
        if number("x-page")? != page
            || number("x-per-page")? != 100
            || pages != total.div_ceil(100)
            || page > pages.max(1)
            || expected_totals.get_or_insert((total, pages)) != &(total, pages)
            || get("x-prev-page")?
                != if page == 1 {
                    String::new()
                } else {
                    (page - 1).to_string()
                }
            || get("x-next-page")?
                != if page < pages {
                    (page + 1).to_string()
                } else {
                    String::new()
                }
        {
            return Err(error);
        }
        let batch: Vec<GitLabTreeEntry> = serde_json::from_str(body).map_err(|_| error.clone())?;
        let remaining = total.saturating_sub((page - 1) * 100);
        if batch.len() != remaining.min(100) {
            return Err(error);
        }
        entries.extend(batch);
        if page >= pages {
            return gitlab_hash_tree(entries);
        }
    }
    Err(error)
}

fn gitlab_hash_tree(entries: Vec<GitLabTreeEntry>) -> Result<ReviewedTree, MergeVerificationError> {
    let error = MergeVerificationError::ProviderError;
    let mut paths = BTreeMap::new();
    for entry in entries {
        if entry.id.len() != 40
            || !valid_object_id(&entry.id)
            || entry.name.is_empty()
            || entry.name == "."
            || entry.name == ".."
            || entry.name.contains(['/', '\0'])
            || entry
                .path
                .split('/')
                .any(|part| part.is_empty() || part == "." || part == "..")
            || entry.path.rsplit('/').next() != Some(entry.name.as_str())
            || !matches!(
                (entry.kind.as_str(), entry.mode.as_str()),
                ("tree", "040000")
                    | ("blob", "100644" | "100755" | "120000")
                    | ("commit", "160000")
            )
        {
            return Err(error);
        }
        if paths.insert(entry.path.clone(), entry).is_some() {
            return Err(error);
        }
    }
    let mut directories: Vec<String> = paths
        .values()
        .filter(|e| e.kind == "tree")
        .map(|e| e.path.clone())
        .collect();
    directories.sort_by_key(|path| std::cmp::Reverse(path.matches('/').count()));
    directories.push(String::new());
    let mut children: HashMap<String, Vec<&GitLabTreeEntry>> = HashMap::new();
    for entry in paths.values() {
        let parent = entry.path.rsplit_once('/').map_or("", |(parent, _)| parent);
        if !parent.is_empty() && !paths.get(parent).is_some_and(|e| e.kind == "tree") {
            return Err(error);
        }
        children.entry(parent.to_owned()).or_default().push(entry);
    }
    let mut root = String::new();
    for directory in directories {
        let mut children = children.remove(&directory).unwrap_or_default();
        children.sort_by(|a, b| {
            let mut a_key = a.name.as_bytes().to_vec();
            let mut b_key = b.name.as_bytes().to_vec();
            if a.kind == "tree" {
                a_key.push(b'/');
            }
            if b.kind == "tree" {
                b_key.push(b'/');
            }
            a_key.cmp(&b_key)
        });
        let mut data = Vec::new();
        for entry in children {
            let mode = if entry.kind == "tree" {
                "40000"
            } else {
                &entry.mode
            };
            data.extend_from_slice(mode.as_bytes());
            data.push(b' ');
            data.extend_from_slice(entry.name.as_bytes());
            data.push(0);
            for i in (0..40).step_by(2) {
                data.push(u8::from_str_radix(&entry.id[i..i + 2], 16).map_err(|_| error.clone())?);
            }
        }
        let mut hasher = Sha1::new();
        hasher.update(format!("tree {}\0", data.len()).as_bytes());
        hasher.update(&data);
        let id = format!("{:x}", hasher.finalize());
        if directory.is_empty() {
            root = id;
        } else if paths.get(&directory).is_none_or(|entry| entry.id != id) {
            return Err(error);
        }
    }
    ReviewedTree::new(&root)
}

#[cfg(test)]
pub(crate) fn cli_merge_verifier_for_test<F>(
    resolver: Arc<dyn TrustedRepositoryResolver>,
    run: F,
) -> Arc<dyn MergeVerifier>
where
    F: Fn(&ProviderCommand) -> Option<String> + Send + Sync + 'static,
{
    struct FixtureRunner<F>(F);

    impl<F> ProviderCommandRunner for FixtureRunner<F>
    where
        F: Fn(&ProviderCommand) -> Option<String> + Send + Sync,
    {
        fn run(&self, command: &ProviderCommand) -> Result<String, ProviderCommandError> {
            (self.0)(command).ok_or(ProviderCommandError::SpawnFailed)
        }
    }

    Arc::new(CliMergeVerifier::new(
        resolver,
        Arc::new(FixtureRunner(run)),
    ))
}

impl MergeVerifier for CliMergeVerifier {
    fn merge_conflict(&self, expected: &ExpectedPullRequest, head: &str, base: &str, base_branch: &str) -> Result<bool, MergeVerificationError> {
        let repository = self.trusted_repository(&expected.workspace)?
            .ok_or(MergeVerificationError::Unavailable)?;
        let command = match repository.provider {
            HostingProvider::GitHub => GitHubAdapter::conflict_command(&repository, expected)?,
            HostingProvider::GitLab => return Err(MergeVerificationError::Unavailable),
        };
        let response = self.runner.run(&command).map_err(pipeline_command_error)?;
        let value: serde_json::Value = serde_json::from_str(&response)
            .map_err(|_| MergeVerificationError::ProviderError)?;
        if value.get("errors").is_some_and(|errors| errors.as_array().is_none_or(|errors| !errors.is_empty())) {
            return Err(MergeVerificationError::ProviderError);
        }
        let observed_repository = required_object(required_object(&value, "data")?, "repository")?;
        let pr = required_object(observed_repository, "pullRequest")?;
        // The PR's recorded base OID can stay pinned after the default branch advances.
        let live_base = required_object(required_object(pr, "baseRef")?, "target")?;
        Ok(required_string(observed_repository, "nameWithOwner")? == repository.repository
            && required_u64(pr, "number")? == expected.number
            && required_string(pr, "state")? == "OPEN"
            && required_string(pr, "mergeable")? == "CONFLICTING"
            && required_string(pr, "headRefOid")? == head
            && required_string(pr, "headRefName")? == expected.branch
            && required_string(live_base, "oid")? == base
            && required_string(pr, "baseRefName")? == base_branch
            && required_string(required_object(pr, "headRepository")?, "nameWithOwner")? == repository.repository
            && required_string(required_object(pr, "baseRepository")?, "nameWithOwner")? == repository.repository
            && self.trusted_repository(&expected.workspace)? == Some(repository))
    }

    fn pipeline(&self, expected: &ExpectedPullRequest, head: &str) -> PipelineObservation {
        let result = match expected.provider {
            HostingProvider::GitHub => self.github_pipeline_inner(expected, head),
            HostingProvider::GitLab => self.gitlab_pipeline_inner(expected, head),
        };
        match result {
            Ok(observation) => observation,
            Err(MergeVerificationError::Unavailable) => PipelineObservation::Unavailable,
            Err(MergeVerificationError::ProviderError) => PipelineObservation::Invalid,
        }
    }

    fn verify_tree(
        &self,
        expected: &ExpectedPullRequest,
        tree: &ReviewedTree,
    ) -> Result<(), MergeVerificationError> {
        let repository = self
            .resolver
            .resolve(&expected.workspace)?
            .ok_or(MergeVerificationError::Unavailable)?;
        repository.validate_expected(expected, repository.provider)?;
        let first = self.reviewed_head(&repository, expected)?;
        if self.tree_for_commit(&repository, &first)? != *tree {
            return Err(MergeVerificationError::ProviderError);
        }
        if self.reviewed_head(&repository, expected)? != first
            || self.resolver.resolve(&expected.workspace)? != Some(repository)
        {
            return Err(MergeVerificationError::Unavailable);
        }
        Ok(())
    }
    fn trusted_repository(
        &self,
        workspace: &str,
    ) -> Result<Option<TrustedRepository>, MergeVerificationError> {
        let Some(repository) = self.resolver.resolve(workspace)? else {
            return Ok(None);
        };
        repository.validate_identity()?;
        Ok(Some(repository))
    }

    fn verify(
        &self,
        expected: &ExpectedPullRequest,
    ) -> Result<Option<PullRequestVerification>, MergeVerificationError> {
        let repository = self
            .resolver
            .resolve(&expected.workspace)?
            .ok_or(MergeVerificationError::Unavailable)?;
        repository.validate_expected(expected, repository.provider)?;
        let command = match repository.provider {
            HostingProvider::GitHub => GitHubAdapter::lookup_command(&repository, expected),
            HostingProvider::GitLab => GitLabAdapter::lookup_command(&repository, expected),
        }?;
        let response = self
            .runner
            .run(&command)
            .map_err(|_| MergeVerificationError::ProviderError)?;
        let current_repository = self
            .resolver
            .resolve(&expected.workspace)?
            .ok_or(MergeVerificationError::Unavailable)?;
        if current_repository != repository {
            return Err(MergeVerificationError::Unavailable);
        }
        match repository.provider {
            HostingProvider::GitHub => {
                GitHubAdapter::parse_fixture(&repository, expected, &response)
            }
            HostingProvider::GitLab => {
                GitLabAdapter::parse_fixture(&repository, expected, &response)
            }
        }
        .map(Some)
    }
}

/// A process invocation plan. A caller can pass `program` and each `argv` entry directly to
/// `std::process::Command`; no shell or credential material is involved here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProviderCommand {
    pub program: &'static str,
    pub argv: Vec<String>,
    pub environment: Vec<(String, String)>,
}

pub(crate) struct GitHubAdapter;

impl GitHubAdapter {
    fn conflict_command(
        trusted: &TrustedRepository,
        expected: &ExpectedPullRequest,
    ) -> Result<ProviderCommand, MergeVerificationError> {
        trusted.validate_expected(expected, HostingProvider::GitHub)?;
        let (owner, name) = trusted.repository.split_once('/').ok_or(MergeVerificationError::Unavailable)?;
        Ok(ProviderCommand {
            program: "gh",
            argv: vec![
                "api".into(), "graphql".into(), "-f".into(), GITHUB_CONFLICT_QUERY.into(),
                "-f".into(), format!("owner={owner}"), "-f".into(), format!("name={name}"),
                "-F".into(), format!("number={}", expected.number),
            ],
            environment: vec![("GH_HOST".into(), trusted.hostname.clone())],
        })
    }

    pub(crate) fn lookup_command(
        trusted: &TrustedRepository,
        expected: &ExpectedPullRequest,
    ) -> Result<ProviderCommand, MergeVerificationError> {
        trusted.validate_expected(expected, HostingProvider::GitHub)?;
        Ok(ProviderCommand {
            program: "gh",
            argv: vec![
                "api".into(),
                format!("repos/{}/pulls/{}", trusted.repository, expected.number),
            ],
            environment: vec![("GH_HOST".into(), trusted.hostname.clone())],
        })
    }

    /// Parse a captured `gh api` response. This does not run the CLI or read its configuration.
    pub(crate) fn parse_fixture(
        trusted: &TrustedRepository,
        expected: &ExpectedPullRequest,
        response: &str,
    ) -> Result<PullRequestVerification, MergeVerificationError> {
        trusted.validate_expected(expected, HostingProvider::GitHub)?;
        let value: serde_json::Value =
            serde_json::from_str(response).map_err(|_| MergeVerificationError::ProviderError)?;
        let number = required_u64(&value, "number")?;
        let state = required_string(&value, "state")?;
        let head = required_object(&value, "head")?;
        let branch = required_string(head, "ref")?;
        let head_repository = required_object(head, "repo")?;
        let source_repository = required_string(head_repository, "full_name")?;
        let base = required_object(&value, "base")?;
        let base_repository = required_string(required_object(base, "repo")?, "full_name")?;
        let merged_at = value
            .get("merged_at")
            .ok_or(MergeVerificationError::ProviderError)?;
        let has_merge_time = match merged_at {
            serde_json::Value::Null => false,
            serde_json::Value::String(merged_at) if !merged_at.trim().is_empty() => true,
            serde_json::Value::String(_) => false,
            _ => return Err(MergeVerificationError::ProviderError),
        };
        let merged_flag = match value.get("merged") {
            None => None,
            Some(value) => Some(
                value
                    .as_bool()
                    .ok_or(MergeVerificationError::ProviderError)?,
            ),
        };
        let merged = state == "closed" && has_merge_time && merged_flag != Some(false);

        if number != expected.number
            || source_repository != trusted.repository
            || base_repository != trusted.repository
            || branch != expected.branch
            || !merged
        {
            return Err(MergeVerificationError::ProviderError);
        }

        Ok(PullRequestVerification {
            verified_for: expected.clone(),
            pull_request: ObservedPullRequest {
                number: Some(number),
                repository: Some(source_repository.to_owned()),
                head_branch: Some(branch.to_owned()),
                merged: Some(true),
            },
        })
    }
}

pub(crate) struct GitLabAdapter;

impl GitLabAdapter {
    pub(crate) fn lookup_command(
        trusted: &TrustedRepository,
        expected: &ExpectedPullRequest,
    ) -> Result<ProviderCommand, MergeVerificationError> {
        trusted.validate_expected(expected, HostingProvider::GitLab)?;
        let project = encode_url_path_component(&trusted.repository);
        Ok(ProviderCommand {
            program: "glab",
            argv: vec![
                "api".into(),
                format!("projects/{project}/merge_requests/{}", expected.number),
            ],
            environment: vec![("GITLAB_HOST".into(), trusted.hostname.clone())],
        })
    }

    /// Parse a captured `glab api` response. This does not run the CLI or read its configuration.
    pub(crate) fn parse_fixture(
        trusted: &TrustedRepository,
        expected: &ExpectedPullRequest,
        response: &str,
    ) -> Result<PullRequestVerification, MergeVerificationError> {
        trusted.validate_expected(expected, HostingProvider::GitLab)?;
        let value: serde_json::Value =
            serde_json::from_str(response).map_err(|_| MergeVerificationError::ProviderError)?;
        let number = required_u64(&value, "iid")?;
        let state = required_string(&value, "state")?;
        let branch = required_string(&value, "source_branch")?;
        let source_project_id = required_u64(&value, "source_project_id")?;
        let target_project_id = required_u64(&value, "target_project_id")?;
        let references = required_object(&value, "references")?;
        let full_reference = required_string(references, "full")?;
        let (repository, reference_number) = full_reference
            .rsplit_once('!')
            .ok_or(MergeVerificationError::ProviderError)?;

        if number != expected.number
            || reference_number != number.to_string()
            || repository != trusted.repository
            || source_project_id == 0
            || source_project_id != target_project_id
            || branch != expected.branch
            || state != "merged"
        {
            return Err(MergeVerificationError::ProviderError);
        }
        validate_optional_project_path(&value, "source_project", &trusted.repository)?;
        validate_optional_project_path(&value, "target_project", &trusted.repository)?;

        Ok(PullRequestVerification {
            verified_for: expected.clone(),
            pull_request: ObservedPullRequest {
                number: Some(number),
                repository: Some(repository.to_owned()),
                head_branch: Some(branch.to_owned()),
                merged: Some(true),
            },
        })
    }
}

fn required_object<'a>(
    value: &'a serde_json::Value,
    key: &str,
) -> Result<&'a serde_json::Value, MergeVerificationError> {
    value
        .get(key)
        .filter(|value| value.is_object())
        .ok_or(MergeVerificationError::ProviderError)
}

fn required_string<'a>(
    value: &'a serde_json::Value,
    key: &str,
) -> Result<&'a str, MergeVerificationError> {
    value
        .get(key)
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or(MergeVerificationError::ProviderError)
}

fn required_u64(value: &serde_json::Value, key: &str) -> Result<u64, MergeVerificationError> {
    value
        .get(key)
        .and_then(serde_json::Value::as_u64)
        .filter(|number| *number > 0)
        .ok_or(MergeVerificationError::ProviderError)
}

fn validate_optional_project_path(
    value: &serde_json::Value,
    key: &str,
    expected: &str,
) -> Result<(), MergeVerificationError> {
    match value.get(key) {
        None | Some(serde_json::Value::Null) => Ok(()),
        Some(project) => {
            let path = required_string(project, "path_with_namespace")?;
            if path == expected {
                Ok(())
            } else {
                Err(MergeVerificationError::ProviderError)
            }
        }
    }
}

fn validate_repository_path(
    value: &str,
    provider: HostingProvider,
) -> Result<(), MergeVerificationError> {
    let segments: Vec<_> = value.split('/').collect();
    let correct_depth = match provider {
        HostingProvider::GitHub => segments.len() == 2,
        HostingProvider::GitLab => segments.len() >= 2,
    };
    let safe_segments = segments.iter().all(|segment| {
        !segment.is_empty()
            && *segment != "."
            && *segment != ".."
            && segment
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    });
    if correct_depth && safe_segments {
        Ok(())
    } else {
        Err(MergeVerificationError::ProviderError)
    }
}

fn valid_hostname(value: &str) -> bool {
    if value.is_empty() || value.trim() != value || value.len() > 260 || value.contains('@') {
        return false;
    }
    let (host, port) = match value.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') && !port.is_empty() => (host, Some(port)),
        Some(_) => return false,
        None => (value, None),
    };
    if let Some(port) = port {
        if !port.bytes().all(|byte| byte.is_ascii_digit())
            || port.parse::<u16>().ok().filter(|port| *port > 0).is_none()
        {
            return false;
        }
    }
    if host.is_empty() || host.len() > 253 || host.starts_with('.') || host.ends_with('.') {
        return false;
    }
    host.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    })
}

fn valid_branch(value: &str) -> bool {
    !value.is_empty()
        && value.trim() == value
        && !value.chars().any(char::is_control)
        && !value.chars().any(char::is_whitespace)
}

fn encode_url_path_component(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push('%');
            encoded.push(
                char::from_digit((byte >> 4) as u32, 16)
                    .unwrap()
                    .to_ascii_uppercase(),
            );
            encoded.push(
                char::from_digit((byte & 0x0f) as u32, 16)
                    .unwrap()
                    .to_ascii_uppercase(),
            );
        }
    }
    encoded
}

#[cfg(test)]
mod adapter_tests {
    use super::{
        CliMergeVerifier, CommitTreeVerifier, ExpectedPullRequest, GitHubAdapter, GitLabAdapter,
        HeadCommit, HostRepositoryResolver, HostingProvider, MergeVerificationError, MergeVerifier,
        ProviderCommand, ProviderCommandError, ProviderCommandRunner, ReviewedBinding,
        ReviewedBindingSource, ReviewedTree, TrustedRepository, TrustedRepositoryResolver,
        find_host_executable, validate_provider_command,
    };
    use std::{
        path::PathBuf,
        sync::{Arc, Mutex},
    };

    #[test]
    fn github_conflict_requires_the_live_base_and_matching_pr_identity() {
        use serde_json::json;

        struct Runner(serde_json::Value);
        impl ProviderCommandRunner for Runner {
            fn run(&self, command: &ProviderCommand) -> Result<String, ProviderCommandError> {
                validate_provider_command(command)?;
                assert_eq!(&command.argv[5..], ["owner=acme", "-f", "name=project", "-F", "number=42"]);
                Ok(self.0.to_string())
            }
        }

        let repository = trusted(HostingProvider::GitHub, "acme/project");
        let expected = expected_for(HostingProvider::GitHub, "acme/project");
        let head = "a".repeat(40);
        let old_base = "b".repeat(40);
        let live_base = "c".repeat(40);
        let response = json!({
            "data": {
                "repository": {
                    "nameWithOwner": "acme/project",
                    "pullRequest": {
                        "number": 42,
                        "state": "OPEN",
                        "mergeable": "CONFLICTING",
                        "headRefName": expected.branch,
                        "headRefOid": head,
                        "headRepository": {"nameWithOwner": "acme/project"},
                        "baseRepository": {"nameWithOwner": "acme/project"},
                        "baseRefName": "main",
                        "baseRefOid": old_base,
                        "baseRef": {"target": {"oid": live_base}}
                    }
                }
            }
        });
        let verify = |value, base: &str| {
            let resolver = StaticResolver {
                workspace: expected.workspace.clone(),
                repository: Ok(Some(repository.clone())),
                requests: Mutex::new(vec![]),
            };
            CliMergeVerifier::new(Arc::new(resolver), Arc::new(Runner(value)))
                .merge_conflict(&expected, &head, base, "main")
        };
        assert_eq!(verify(response.clone(), &live_base), Ok(true));
        assert_eq!(verify(response.clone(), &old_base), Ok(false));
        for (field, value) in [
            ("headRefOid", json!("d".repeat(40))),
            ("mergeable", json!("UNKNOWN")),
            ("state", json!("CLOSED")),
            ("headRepository", json!({"nameWithOwner": "other/project"})),
            ("baseRefName", json!("other-branch")),
        ] {
            let mut changed = response.clone();
            changed["data"]["repository"]["pullRequest"][field] = value;
            assert_eq!(verify(changed, &live_base), Ok(false), "{field}");
        }
        let mut missing_base = response.clone();
        missing_base["data"]["repository"]["pullRequest"]["baseRef"] = serde_json::Value::Null;
        assert_eq!(verify(missing_base, &live_base), Err(MergeVerificationError::ProviderError));
        let mut partial = response;
        partial["errors"] = json!([{"message": "partial response"}]);
        assert_eq!(verify(partial, &live_base), Err(MergeVerificationError::ProviderError));

        let mut command = GitHubAdapter::conflict_command(&repository, &expected).unwrap();
        command.argv[3] = "query={viewer{login}}".into();
        assert_eq!(validate_provider_command(&command), Err(ProviderCommandError::InvalidCommand));
    }

    #[test]
    fn gitlab_pipeline_checks_complete_evidence() {
        use jgt_core::pipeline::{PipelineIdentity, PipelineOutcome, aggregate};
        use std::collections::VecDeque;
        struct Runner(Mutex<VecDeque<Result<String, ProviderCommandError>>>);
        impl ProviderCommandRunner for Runner {
            fn run(&self, command: &ProviderCommand) -> Result<String, ProviderCommandError> {
                validate_provider_command(command).unwrap();
                self.0.lock().unwrap().pop_front().unwrap()
            }
        }
        fn page(items: Vec<serde_json::Value>, page: usize, total: usize) -> String {
            let pages = total.div_ceil(100);
            format!(
                "HTTP/2 200 OK\r\nx-page: {page}\r\nx-per-page: 100\r\nx-total: {total}\r\nx-total-pages: {pages}\r\nx-prev-page: {}\r\nx-next-page: {}\r\n\r\n{}",
                if page > 1 {
                    (page - 1).to_string()
                } else {
                    String::new()
                },
                if page < pages {
                    (page + 1).to_string()
                } else {
                    String::new()
                },
                serde_json::to_string(&items).unwrap()
            )
        }
        let head = "a".repeat(40);
        let mr = serde_json::json!({"iid":42,"state":"opened","source_branch":"feature/task-123","sha":head,"source_project_id":1,"target_project_id":1,"references":{"full":"acme/project!42"}}).to_string();
        let identity = PipelineIdentity {
            provider: "gitlab".into(),
            host: "code.example.test".into(),
            repository: "acme/project".into(),
            pull_request: 42,
            head: head.clone(),
        };
        let run = |responses: Vec<Result<String, ProviderCommandError>>| {
            let resolver = StaticResolver {
                workspace: "/trusted/workspace".into(),
                repository: Ok(Some(trusted(HostingProvider::GitLab, "acme/project"))),
                requests: Mutex::new(vec![]),
            };
            let cli = CliMergeVerifier::new(
                Arc::new(resolver),
                Arc::new(Runner(Mutex::new(responses.into()))),
            );
            aggregate(
                &identity,
                cli.gitlab_pipeline(
                    &expected_for(HostingProvider::GitLab, "acme/project"),
                    &head,
                ),
            )
        };
        assert_eq!(
            run(vec![Ok(mr.clone()), Ok(page(vec![], 1, 0)), Ok(page(vec![], 1, 0)), Ok(mr.clone())]),
            PipelineOutcome::NoChecks
        );
        for (status, outcome) in [
            ("success", PipelineOutcome::Passed),
            ("running", PipelineOutcome::Pending),
        ] {
            let pipeline = serde_json::json!({"id":1,"sha":head,"status":status});
            assert_eq!(
                run(vec![
                    Ok(mr.clone()),
                    Ok(page(vec![pipeline.clone()], 1, 1)),
                    Ok(page(vec![], 1, 0)),
                    Ok(page(vec![pipeline], 1, 1)),
                    Ok(mr.clone())
                ]),
                outcome
            );
        }
        let superseded = serde_json::json!({"id": 1, "sha": head, "status": "failed"});
        let current = serde_json::json!({"id": 2, "sha": head, "status": "success"});
        assert_eq!(run(vec![Ok(mr.clone()), Ok(page(vec![superseded.clone(), current.clone()], 1, 2)), Ok(page(vec![], 1, 0)), Ok(page(vec![superseded.clone(), current.clone()], 1, 2)), Ok(mr.clone())]), PipelineOutcome::Passed);
        let new_pending = serde_json::json!({"id": 3, "sha": head, "status": "running"});
        assert_eq!(run(vec![Ok(mr.clone()), Ok(page(vec![current.clone()], 1, 1)), Ok(page(vec![], 1, 0)), Ok(page(vec![current, new_pending], 1, 2))]), PipelineOutcome::Unavailable);
        let pipeline = serde_json::json!({"id":1,"sha":head,"status":"failed"});
        let job = serde_json::json!({"id":2,"name":"unit tests","status":"failed"});
        let outcome = run(vec![
            Ok(mr.clone()),
            Ok(page(vec![pipeline.clone()], 1, 1)),
            Ok(page(vec![job], 1, 1)),
            Ok(page(vec![pipeline], 1, 1)),
            Ok(mr.clone()),
        ]);
        assert!(
            matches!(outcome, PipelineOutcome::Failed(checks) if checks.iter().any(|c| c.name == "unit tests"))
        );
        let old = serde_json::json!({"id":1,"sha":"b".repeat(40),"status":"success"});
        assert_eq!(run(vec![Ok(mr.clone()), Ok(page(vec![old.clone()], 1, 1))]), PipelineOutcome::Unavailable);
        let mut first = Vec::new();
        for id in 1..=100 {
            let mut item = old.clone();
            item["id"] = id.into();
            first.push(item);
        }
        let last = serde_json::json!({"id":101,"sha":head,"status":"success"});
        assert_eq!(
            run(vec![
                Ok(mr.clone()),
                Ok(page(first.clone(), 1, 101)),
                Ok(page(vec![last.clone()], 2, 101)),
                Ok(page(vec![], 1, 0)),
                Ok(page(first, 1, 101)),
                Ok(page(vec![last], 2, 101)),
                Ok(mr.clone())
            ]),
            PipelineOutcome::Passed
        );
        assert_eq!(
            run(vec![Ok(mr.clone()), Ok("bad".into())]),
            PipelineOutcome::Unavailable
        );
        assert_eq!(
            run(vec![
                Ok(mr.clone()),
                Err(ProviderCommandError::InvalidCommand)
            ]),
            PipelineOutcome::Unavailable
        );
        let stale = mr.replace(&head, &"b".repeat(40));
        assert_eq!(
            run(vec![Ok(mr.clone()), Ok(page(vec![], 1, 0)), Ok(page(vec![], 1, 0)), Ok(stale)]),
            PipelineOutcome::Unavailable
        );
    }

    #[test]
    fn provider_failures_only_retry_recognized_transient_diagnostics() {
        use super::{classify_provider_failure, pipeline_command_error, MergeVerificationError};
        for message in [
            "error connecting to api: connection reset by peer",
            "dial tcp: lookup example.test: no such host",
            "HTTP 500: internal server error",
            "HTTP 502: bad gateway",
            "HTTP 503: service unavailable",
            "HTTP 504: gateway timeout",
        ] {
            let error = classify_provider_failure(message.as_bytes());
            assert_eq!(error, ProviderCommandError::TransientFailure);
            assert_eq!(pipeline_command_error(error), MergeVerificationError::Unavailable);
        }
        for message in [
            "HTTP 401: authentication required",
            "HTTP 403: forbidden",
            "authentication failed: HTTP 503",
            "HTTP 404: not found",
            "unexpected provider error",
            "",
        ] {
            let error = classify_provider_failure(message.as_bytes());
            assert_eq!(error, ProviderCommandError::NonZeroExit);
            assert_eq!(pipeline_command_error(error), MergeVerificationError::ProviderError);
        }
        assert_eq!(classify_provider_failure(&[0xff]), ProviderCommandError::InvalidOutput);
        assert_eq!(classify_provider_failure(&vec![b'x'; super::MAX_PROVIDER_RESPONSE_BYTES + 1]), ProviderCommandError::OutputTooLarge);
    }

    #[test]
    fn github_pipeline_reads_both_sources_and_fails_closed() {
        use jgt_core::pipeline::{PipelineIdentity, PipelineObservation, PipelineOutcome, aggregate};
        use std::collections::VecDeque;

        struct SequenceRunner(Mutex<VecDeque<Result<String, ProviderCommandError>>>);
        impl ProviderCommandRunner for SequenceRunner {
            fn run(&self, command: &ProviderCommand) -> Result<String, ProviderCommandError> {
                validate_provider_command(command).unwrap();
                let response = self.0.lock().unwrap().pop_front().unwrap()?;
                if command.argv.len() == 3 {
                    Ok(format!("HTTP/2 200 OK\r\n\r\n{response}"))
                } else {
                    Ok(response)
                }
            }
        }
        let head = "a".repeat(40);
        let pr = serde_json::json!({"number":42,"state":"open","head":{"ref":"feature/task-123","sha":head,"repo":{"full_name":"acme/project"}},"base":{"repo":{"full_name":"acme/project"}}}).to_string();
        let identity = PipelineIdentity {
            provider: "github".into(),
            host: "code.example.test".into(),
            repository: "acme/project".into(),
            pull_request: 42,
            head: head.clone(),
        };
        let statuses = serde_json::json!({"sha":head,"total_count":0,"statuses":[]}).to_string();
        let run = |responses: Vec<Result<String, ProviderCommandError>>| {
            let resolver = StaticResolver {
                workspace: "/trusted/workspace".into(),
                repository: Ok(Some(trusted(HostingProvider::GitHub, "acme/project"))),
                requests: Mutex::new(vec![]),
            };
            let cli = CliMergeVerifier::new(
                Arc::new(resolver),
                Arc::new(SequenceRunner(Mutex::new(responses.into()))),
            );
            aggregate(
                &identity,
                cli.github_pipeline(&expected("acme/project"), &head),
            )
        };
        for (status, conclusion, outcome) in [
            ("completed", "success", PipelineOutcome::Passed),
            ("in_progress", "", PipelineOutcome::Pending),
            (
                "completed",
                "failure",
                PipelineOutcome::Failed(vec![jgt_core::pipeline::FailedCheck {
                    name: "build".into(),
                    log_excerpt: None,
                }]),
            ),
        ] {
            let checks = serde_json::json!({"total_count":1,"check_runs":[{"id":1,"name":"build","head_sha":head,"status":status,"conclusion":conclusion}]}).to_string();
            assert_eq!(
                run(vec![
                    Ok(pr.clone()),
                    Ok(checks),
                    Ok(statuses.clone()),
                    Ok(pr.clone())
                ]),
                outcome
            );
        }
        let empty = r#"{"total_count":0,"check_runs":[]}"#.to_string();
        assert_eq!(
            run(vec![
                Ok(pr.clone()),
                Ok(empty.clone()),
                Ok(statuses.clone()),
                Ok(pr.clone())
            ]),
            PipelineOutcome::NoChecks
        );
        let failed_status = serde_json::json!({"sha": head, "total_count": 1, "statuses": [{"id": 1, "context": "integration", "state": "error"}]}).to_string();
        assert_eq!(
            run(vec![
                Ok(pr.clone()),
                Ok(empty.clone()),
                Ok(failed_status),
                Ok(pr.clone())
            ]),
            PipelineOutcome::Failed(vec![jgt_core::pipeline::FailedCheck {
                name: "integration".into(),
                log_excerpt: None
            }])
        );
        let stale = pr.replace(&head, &"b".repeat(40));
        assert_eq!(
            run(vec![Ok(pr.clone()), Ok(empty), Ok(statuses), Ok(stale)]),
            PipelineOutcome::Unavailable
        );
        assert_eq!(
            run(vec![
                Ok(pr.clone()),
                Ok(r#"{"total_count":101,"check_runs":[]}"#.into())
            ]),
            PipelineOutcome::Unavailable
        );
        assert_eq!(
            run(vec![Ok(pr.clone()), Ok("invalid".into())]),
            PipelineOutcome::Unavailable
        );
        for error in [
            ProviderCommandError::MissingExecutable,
            ProviderCommandError::NonZeroExit,
        ] {
            assert_eq!(run(vec![Err(error)]), PipelineOutcome::Unavailable);
        }
        for (response, expected_observation) in [
            (Err(ProviderCommandError::TimedOut), PipelineObservation::Unavailable),
            (Err(ProviderCommandError::TransientFailure), PipelineObservation::Unavailable),
            (Err(ProviderCommandError::NonZeroExit), PipelineObservation::Invalid),
            (Ok(pr.replace(&head, &"b".repeat(40))), PipelineObservation::Invalid),
        ] {
            let resolver = StaticResolver {
                workspace: "/trusted/workspace".into(),
                repository: Ok(Some(trusted(HostingProvider::GitHub, "acme/project"))),
                requests: Mutex::new(vec![]),
            };
            let cli = CliMergeVerifier::new(Arc::new(resolver), Arc::new(SequenceRunner(Mutex::new(vec![response].into()))));
            assert_eq!(cli.pipeline(&expected("acme/project"), &head), expected_observation);
        }
    }

    #[test]
    fn github_pipeline_requires_complete_consistent_pages() {
        use jgt_core::pipeline::{PipelineIdentity, PipelineOutcome, aggregate};
        use std::collections::VecDeque;

        struct Pages(Mutex<VecDeque<String>>);
        impl ProviderCommandRunner for Pages {
            fn run(&self, command: &ProviderCommand) -> Result<String, ProviderCommandError> {
                validate_provider_command(command)?;
                self.0
                    .lock()
                    .unwrap()
                    .pop_front()
                    .ok_or(ProviderCommandError::InvalidOutput)
            }
        }
        let head = "a".repeat(40);
        let pr = serde_json::json!({"number":42,"state":"open","head":{"ref":"feature/task-123","sha":head,"repo":{"full_name":"acme/project"}},"base":{"repo":{"full_name":"acme/project"}}}).to_string();
        let identity = PipelineIdentity {
            provider: "github".into(),
            host: "code.example.test".into(),
            repository: "acme/project".into(),
            pull_request: 42,
            head: head.clone(),
        };
        let page = |resource: &str, number: usize, state: &str, bad: &str| {
            let start = if number == 1 { 0 } else { 100 };
            let end = if number == 1 {
                if bad == "truncated" { 99 } else { 100 }
            } else {
                101
            };
            let items: Vec<_> = (start..end).map(|i| {
                let id = if bad == "repeat" && number == 2 { 1 } else { i + 1 };
                if resource == "check-runs" {
                    serde_json::json!({"id":id,"name":format!("check-{i}"),"head_sha":head,"status":if number == 2 && state == "pending" {"in_progress"} else {"completed"},"conclusion":if number == 2 && state == "failure" {"failure"} else {"success"}})
                } else {
                    serde_json::json!({"id":id,"context":format!("status-{i}"),"state":if number == 2 { state } else { "success" }})
                }
            }).collect();
            let body = if resource == "check-runs" {
                serde_json::json!({"total_count":if bad == "total" && number == 2 {102} else {101},"check_runs":items})
            } else {
                serde_json::json!({"sha":head,"total_count":101,"statuses":items})
            };
            let target = if number == 1 { 2 } else { 1 };
            let rel = if number == 1 { "next" } else { "prev" };
            let link = if bad == "missing" {
                String::new()
            } else {
                format!(
                    "Link: <https://code.example.test/api/v3/repos/acme/project/commits/{head}/{resource}?per_page=100&page={target}>; rel=\"{rel}\"\r\n"
                )
            };
            format!("HTTP/2 200 OK\r\n{link}\r\n{body}")
        };
        let run = |resource: &str, state: &str, bad: &str| {
            let empty_checks =
                "HTTP/2 200 OK\r\n\r\n{\"total_count\":0,\"check_runs\":[]}".to_string();
            let empty_status = format!(
                "HTTP/2 200 OK\r\n\r\n{{\"sha\":\"{head}\",\"total_count\":0,\"statuses\":[]}}"
            );
            let mut responses = vec![pr.clone()];
            if resource == "check-runs" {
                responses.extend([
                    page(resource, 1, state, bad),
                    page(resource, 2, state, bad),
                    empty_status,
                ]);
            } else {
                responses.extend([
                    empty_checks,
                    page(resource, 1, state, bad),
                    page(resource, 2, state, bad),
                ]);
            }
            responses.push(if bad == "stale" {
                pr.replace(&head, &"b".repeat(40))
            } else {
                pr.clone()
            });
            let resolver = StaticResolver {
                workspace: "/trusted/workspace".into(),
                repository: Ok(Some(trusted(HostingProvider::GitHub, "acme/project"))),
                requests: Mutex::new(vec![]),
            };
            let cli = CliMergeVerifier::new(
                Arc::new(resolver),
                Arc::new(Pages(Mutex::new(responses.into()))),
            );
            aggregate(
                &identity,
                cli.github_pipeline(&expected("acme/project"), &head),
            )
        };
        for resource in ["check-runs", "status"] {
            assert_eq!(run(resource, "success", ""), PipelineOutcome::Passed);
            assert_eq!(run(resource, "pending", ""), PipelineOutcome::Pending);
            assert!(matches!(
                run(resource, "failure", ""),
                PipelineOutcome::Failed(_)
            ));
            for bad in ["missing", "repeat", "truncated", "stale"] {
                assert_eq!(run(resource, "success", bad), PipelineOutcome::Unavailable);
            }
        }
        assert_eq!(
            run("check-runs", "success", "total"),
            PipelineOutcome::Unavailable
        );
    }

    const GITHUB_FIXTURE: &str = r#"{
        "number": 42,
        "state": "closed",
        "merged_at": "2026-12-01T10:20:30Z",
        "head": {"ref": "feature/task-123", "repo": {"full_name": "acme/project"}},
        "base": {"repo": {"full_name": "acme/project"}}
    }"#;

    const GITLAB_FIXTURE: &str = r#"{
        "iid": 42,
        "state": "merged",
        "source_branch": "feature/task-123",
        "source_project_id": 7,
        "target_project_id": 7,
        "references": {"full": "acme/team/project!42"}
    }"#;

    fn trusted(provider: HostingProvider, repository: &str) -> TrustedRepository {
        TrustedRepository::new(provider, "code.example.test", repository).unwrap()
    }

    fn expected(repository: &str) -> ExpectedPullRequest {
        expected_for(HostingProvider::GitHub, repository)
    }

    fn expected_for(provider: HostingProvider, repository: &str) -> ExpectedPullRequest {
        ExpectedPullRequest {
            task_id: "task-123".into(),
            task_updated_at: 10,
            workspace: "/trusted/workspace".into(),
            provider,
            hostname: "code.example.test".into(),
            repository: repository.into(),
            branch: "feature/task-123".into(),
            number: 42,
        }
    }

    fn temporary_cli_test_directory(label: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "jgt-merge-verifier-cli-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn expected_for_trusted(repository: &TrustedRepository) -> ExpectedPullRequest {
        let mut expected = expected_for(repository.provider, &repository.repository);
        expected.hostname = repository.hostname.clone();
        expected
    }

    struct StaticResolver {
        workspace: String,
        repository: Result<Option<TrustedRepository>, MergeVerificationError>,
        requests: Mutex<Vec<String>>,
    }

    impl TrustedRepositoryResolver for StaticResolver {
        fn resolve(
            &self,
            workspace: &str,
        ) -> Result<Option<TrustedRepository>, MergeVerificationError> {
            self.requests.lock().unwrap().push(workspace.to_owned());
            if workspace != self.workspace {
                return Ok(None);
            }
            self.repository.clone()
        }
    }

    struct FixtureRunner {
        response: Result<String, ProviderCommandError>,
        commands: Mutex<Vec<ProviderCommand>>,
    }

    impl ProviderCommandRunner for FixtureRunner {
        fn run(&self, command: &ProviderCommand) -> Result<String, ProviderCommandError> {
            self.commands.lock().unwrap().push(command.clone());
            self.response.clone()
        }
    }

    struct MutableResolver {
        workspace: String,
        repository: Mutex<Option<TrustedRepository>>,
    }

    impl TrustedRepositoryResolver for MutableResolver {
        fn resolve(
            &self,
            workspace: &str,
        ) -> Result<Option<TrustedRepository>, MergeVerificationError> {
            if workspace != self.workspace {
                return Ok(None);
            }
            Ok(self.repository.lock().unwrap().clone())
        }
    }

    struct SwitchingRunner {
        response: String,
        commands: Mutex<Vec<ProviderCommand>>,
        resolver: Arc<MutableResolver>,
        replacement: TrustedRepository,
    }

    impl ProviderCommandRunner for SwitchingRunner {
        fn run(&self, command: &ProviderCommand) -> Result<String, ProviderCommandError> {
            self.commands.lock().unwrap().push(command.clone());
            *self.resolver.repository.lock().unwrap() = Some(self.replacement.clone());
            Ok(self.response.clone())
        }
    }

    fn verifier(
        repository: Result<Option<TrustedRepository>, MergeVerificationError>,
        response: Result<String, ProviderCommandError>,
    ) -> (CliMergeVerifier, Arc<FixtureRunner>) {
        let resolver = Arc::new(StaticResolver {
            workspace: "/trusted/workspace".into(),
            repository,
            requests: Mutex::new(Vec::new()),
        });
        let runner = Arc::new(FixtureRunner {
            response,
            commands: Mutex::new(Vec::new()),
        });
        (CliMergeVerifier::new(resolver, runner.clone()), runner)
    }

    struct BindingSource(Mutex<ReviewedBinding>);

    impl ReviewedBindingSource for BindingSource {
        fn current(&self) -> Result<ReviewedBinding, MergeVerificationError> {
            Ok(self.0.lock().unwrap().clone())
        }
    }

    struct TreeVerifier {
        tree: Result<ReviewedTree, MergeVerificationError>,
        commit: HeadCommit,
        repository: TrustedRepository,
        change_binding: Option<Arc<BindingSource>>,
    }

    struct ChangingResponse(Mutex<Vec<String>>);

    impl ProviderCommandRunner for ChangingResponse {
        fn run(&self, _: &ProviderCommand) -> Result<String, ProviderCommandError> {
            Ok(self.0.lock().unwrap().remove(0))
        }
    }

    #[test]
    fn reviewed_provider_head_rejects_changed_pr_and_repository() {
        let repository = trusted(HostingProvider::GitHub, "acme/project");
        let binding = ReviewedBinding {
            expected: expected("acme/project"),
            tree: ReviewedTree::new(&"b".repeat(40)).unwrap(),
            generation: 1,
        };
        let source = BindingSource(Mutex::new(binding.clone()));
        let trees = TreeVerifier {
            tree: Ok(binding.tree.clone()),
            commit: HeadCommit::new(&"a".repeat(40)).unwrap(),
            repository: repository.clone(),
            change_binding: None,
        };
        let mut value: serde_json::Value = serde_json::from_str(GITHUB_FIXTURE).unwrap();
        set_path(&mut value, "head.sha", serde_json::json!("a".repeat(40)));
        let first = value.to_string();
        set_path(&mut value, "head.sha", serde_json::json!("c".repeat(40)));
        let resolver = Arc::new(StaticResolver {
            workspace: binding.expected.workspace.clone(),
            repository: Ok(Some(repository.clone())),
            requests: Mutex::new(Vec::new()),
        });
        let cli = CliMergeVerifier::new(
            resolver,
            Arc::new(ChangingResponse(Mutex::new(vec![
                first.clone(),
                value.to_string(),
            ]))),
        );
        assert!(cli.verify_reviewed(&binding, &source, &trees).is_err());

        set_path(&mut value, "head.sha", serde_json::json!("a".repeat(40)));
        set_path(
            &mut value,
            "head.repo.full_name",
            serde_json::json!("wrong/project"),
        );
        let (cli, _) = verifier(Ok(Some(repository)), Ok(value.to_string()));
        assert!(cli.verify_reviewed(&binding, &source, &trees).is_err());
        let (cli, _) = verifier(Ok(None), Ok(first));
        assert!(cli.verify_reviewed(&binding, &source, &trees).is_err());
    }

    impl CommitTreeVerifier for TreeVerifier {
        fn tree_for_commit(
            &self,
            repository: &TrustedRepository,
            commit: &HeadCommit,
        ) -> Result<ReviewedTree, MergeVerificationError> {
            if let Some(binding) = &self.change_binding {
                binding.0.lock().unwrap().generation += 1;
            }
            if repository != &self.repository || commit != &self.commit {
                return Err(MergeVerificationError::ProviderError);
            }
            self.tree.clone()
        }
    }

    #[test]
    fn reviewed_provider_head_requires_independent_tree_and_current_binding() {
        let commit = "a".repeat(40);
        let tree = ReviewedTree::new(&"b".repeat(40)).unwrap();
        for (provider, name, fixture) in [
            (HostingProvider::GitHub, "acme/project", GITHUB_FIXTURE),
            (HostingProvider::GitLab, "acme/team/project", GITLAB_FIXTURE),
        ] {
            let repository = trusted(provider, name);
            let binding = ReviewedBinding {
                expected: expected_for(provider, name),
                tree: tree.clone(),
                generation: 1,
            };
            let source = Arc::new(BindingSource(Mutex::new(binding.clone())));
            let mut value: serde_json::Value = serde_json::from_str(fixture).unwrap();
            let path = if provider == HostingProvider::GitHub {
                "head.sha"
            } else {
                "sha"
            };
            set_path(&mut value, path, serde_json::json!(commit));
            let (cli, _) = verifier(Ok(Some(repository.clone())), Ok(value.to_string()));
            let mut trees = TreeVerifier {
                tree: Ok(tree.clone()),
                commit: HeadCommit::new(&commit).unwrap(),
                repository,
                change_binding: None,
            };
            assert_eq!(
                cli.verify_reviewed(&binding, source.as_ref(), &trees),
                Ok(binding.clone())
            );
            trees.tree = Ok(ReviewedTree::new(&"c".repeat(40)).unwrap());
            assert!(
                cli.verify_reviewed(&binding, source.as_ref(), &trees)
                    .is_err()
            );
            trees.tree = Err(MergeVerificationError::Unavailable);
            assert!(
                cli.verify_reviewed(&binding, source.as_ref(), &trees)
                    .is_err()
            );
            trees.tree = Ok(tree.clone());
            trees.commit = HeadCommit::new(&"d".repeat(40)).unwrap();
            assert!(
                cli.verify_reviewed(&binding, source.as_ref(), &trees)
                    .is_err()
            );
            trees.commit = HeadCommit::new(&commit).unwrap();
            trees.change_binding = Some(source.clone());
            assert!(
                cli.verify_reviewed(&binding, source.as_ref(), &trees)
                    .is_err()
            );
            assert!(
                cli.verify_reviewed(&binding, source.as_ref(), &trees)
                    .is_err()
            );
            for bad in [
                serde_json::Value::Null,
                serde_json::json!("abc"),
                serde_json::json!("A".repeat(40)),
            ] {
                set_path(&mut value, path, bad);
                let (bad_verifier, _) =
                    verifier(Ok(Some(trees.repository.clone())), Ok(value.to_string()));
                let fresh = BindingSource(Mutex::new(binding.clone()));
                assert!(
                    bad_verifier
                        .verify_reviewed(&binding, &fresh, &trees)
                        .is_err()
                );
            }
        }
        assert!(ReviewedTree::new("bad").is_err());
    }

    #[test]
    fn host_resolver_keeps_workspace_provider_and_host_bound_together() {
        use jgt_core::repository_identity::{
            RepositoryIdentity, RepositoryIdentityStore, RepositoryProvider,
        };

        let root = std::env::temp_dir().join(format!(
            "jgt-host-resolver-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let github_workspace = root.join("github-project");
        let gitlab_workspace = root.join("gitlab-project");
        let other_workspace = root.join("other-project");
        std::fs::create_dir_all(&github_workspace).unwrap();
        std::fs::create_dir_all(&gitlab_workspace).unwrap();
        std::fs::create_dir_all(&other_workspace).unwrap();
        std::fs::create_dir_all(github_workspace.join(".git")).unwrap();
        std::fs::create_dir_all(gitlab_workspace.join(".git")).unwrap();
        let github_workspace = github_workspace.canonicalize().unwrap();
        let gitlab_workspace = gitlab_workspace.canonicalize().unwrap();
        let other_workspace = other_workspace.canonicalize().unwrap();
        let data_dir = root.join("host-data");
        let store = RepositoryIdentityStore::new(&data_dir);
        store
            .register(
                RepositoryIdentity::new(
                    &github_workspace,
                    RepositoryProvider::GitHub,
                    "github.example.test",
                    "acme/project",
                )
                .unwrap(),
            )
            .unwrap();
        store
            .register(
                RepositoryIdentity::new(
                    &gitlab_workspace,
                    RepositoryProvider::GitLab,
                    "gitlab.example.test",
                    "acme/project",
                )
                .unwrap(),
            )
            .unwrap();
        let resolver = HostRepositoryResolver::new(&data_dir);

        assert_eq!(
            resolver
                .resolve(github_workspace.to_str().unwrap())
                .unwrap(),
            Some(
                TrustedRepository::new(
                    HostingProvider::GitHub,
                    "github.example.test",
                    "acme/project",
                )
                .unwrap()
            )
        );
        assert_eq!(
            resolver
                .resolve(gitlab_workspace.to_str().unwrap())
                .unwrap(),
            Some(
                TrustedRepository::new(
                    HostingProvider::GitLab,
                    "gitlab.example.test",
                    "acme/project",
                )
                .unwrap()
            )
        );
        assert_eq!(
            resolver.resolve(other_workspace.to_str().unwrap()).unwrap(),
            None
        );
        std::fs::remove_dir(github_workspace.join(".git")).unwrap();
        assert_eq!(
            resolver
                .resolve(github_workspace.to_str().unwrap())
                .unwrap(),
            None
        );
        assert_eq!(
            resolver.resolve(root.join("missing").to_str().unwrap()),
            Err(MergeVerificationError::Unavailable)
        );

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn host_resolver_fails_closed_on_corrupt_identity_state() {
        use jgt_core::repository_identity::{
            RepositoryIdentity, RepositoryIdentityStore, RepositoryProvider,
        };

        let root = std::env::temp_dir().join(format!(
            "jgt-host-resolver-corrupt-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let workspace = root.join("project");
        std::fs::create_dir_all(&workspace).unwrap();
        let workspace = workspace.canonicalize().unwrap();
        let data_dir = root.join("host-data");
        let store = RepositoryIdentityStore::new(&data_dir);
        store
            .register(
                RepositoryIdentity::new(
                    &workspace,
                    RepositoryProvider::GitHub,
                    "github.example.test",
                    "acme/project",
                )
                .unwrap(),
            )
            .unwrap();
        std::fs::write(store.file(), "version = 1\ncredential = 'rejected'\n").unwrap();

        let resolver = HostRepositoryResolver::new(&data_dir);
        assert_eq!(
            resolver.resolve(workspace.to_str().unwrap()),
            Err(MergeVerificationError::Unavailable)
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cli_verifier_rejects_provider_change_after_repository_lookup() {
        let original = TrustedRepository::new(
            HostingProvider::GitHub,
            "github.example.test",
            "acme/project",
        )
        .unwrap();
        let replacement = TrustedRepository::new(
            HostingProvider::GitLab,
            "gitlab.example.test",
            "acme/project",
        )
        .unwrap();
        let resolver = Arc::new(MutableResolver {
            workspace: "/trusted/workspace".into(),
            repository: Mutex::new(Some(original)),
        });
        let runner = Arc::new(FixtureRunner {
            response: Ok(GITHUB_FIXTURE.into()),
            commands: Mutex::new(Vec::new()),
        });
        let verifier = CliMergeVerifier::new(resolver.clone(), runner.clone());
        let repository = verifier
            .trusted_repository("/trusted/workspace")
            .unwrap()
            .unwrap();
        let expected = expected_for_trusted(&repository);
        *resolver.repository.lock().unwrap() = Some(replacement);

        assert_eq!(
            verifier.verify(&expected),
            Err(MergeVerificationError::ProviderError)
        );
        assert!(runner.commands.lock().unwrap().is_empty());
    }

    #[test]
    fn cli_verifier_rechecks_full_identity_after_provider_query() {
        let original = TrustedRepository::new(
            HostingProvider::GitHub,
            "github.example.test",
            "acme/project",
        )
        .unwrap();
        let replacement = TrustedRepository::new(
            HostingProvider::GitHub,
            "github.other.example.test",
            "acme/project",
        )
        .unwrap();
        let resolver = Arc::new(MutableResolver {
            workspace: "/trusted/workspace".into(),
            repository: Mutex::new(Some(original.clone())),
        });
        let runner = Arc::new(SwitchingRunner {
            response: GITHUB_FIXTURE.into(),
            commands: Mutex::new(Vec::new()),
            resolver: resolver.clone(),
            replacement,
        });
        let verifier = CliMergeVerifier::new(resolver, runner.clone());
        let expected = expected_for_trusted(&original);

        assert_eq!(
            verifier.verify(&expected),
            Err(MergeVerificationError::Unavailable)
        );
        assert_eq!(runner.commands.lock().unwrap().len(), 1);
        assert_eq!(
            runner.commands.lock().unwrap()[0].environment,
            vec![("GH_HOST".into(), "github.example.test".into())]
        );
    }

    #[test]
    fn github_lookup_uses_trusted_host_and_validated_repo() {
        let repo = trusted(HostingProvider::GitHub, "acme/project");
        let command = GitHubAdapter::lookup_command(&repo, &expected("acme/project")).unwrap();

        assert_eq!(command.program, "gh");
        assert_eq!(command.argv, vec!["api", "repos/acme/project/pulls/42"]);
        assert_eq!(
            command.environment,
            vec![("GH_HOST".into(), "code.example.test".into())]
        );
    }

    #[test]
    fn github_commit_tree_verification_checks_identity_and_evidence() {
        let repo = trusted(HostingProvider::GitHub, "acme/project");
        let commit = HeadCommit::new(&"a".repeat(40)).unwrap();
        let tree = "b".repeat(40);
        let base = "https://code.example.test/api/v3/repos/acme/project/git";
        let evidence = serde_json::json!({
            "sha": commit.0,
            "url": format!("{base}/commits/{}", commit.0),
            "tree": {"sha": tree, "url": format!("{base}/trees/{tree}")}
        });
        let (cli, runner) = verifier(Ok(Some(repo.clone())), Ok(evidence.to_string()));
        assert_eq!(
            cli.tree_for_commit(&repo, &commit),
            Ok(ReviewedTree::new(&tree).unwrap())
        );
        let command = runner.commands.lock().unwrap()[0].clone();
        assert_eq!(
            command.argv,
            vec![
                "api",
                &format!("repos/acme/project/git/commits/{}", commit.0)
            ]
        );
        assert_eq!(
            command.environment,
            vec![("GH_HOST".into(), "code.example.test".into())]
        );
        assert!(validate_provider_command(&command).is_ok());

        for (path, value) in [
            ("sha", serde_json::json!("c".repeat(40))),
            (
                "url",
                serde_json::json!("https://other.test/repos/acme/project/git/commits/x"),
            ),
            ("tree.sha", serde_json::json!("bad")),
            (
                "tree.url",
                serde_json::json!(
                    "https://code.example.test/api/v3/repos/other/project/git/trees/x"
                ),
            ),
            ("tree", serde_json::Value::Null),
        ] {
            let mut bad = evidence.clone();
            set_path(&mut bad, path, value);
            let (cli, _) = verifier(Ok(Some(repo.clone())), Ok(bad.to_string()));
            assert!(cli.tree_for_commit(&repo, &commit).is_err(), "{path}");
        }
        for response in [
            Err(ProviderCommandError::MissingExecutable),
            Err(ProviderCommandError::NonZeroExit),
            Ok("not json".into()),
            Ok(format!(
                "{{\"sha\":\"{}\",\"sha\":\"{}\"}}",
                commit.0, commit.0
            )),
        ] {
            let (cli, _) = verifier(Ok(Some(repo.clone())), response);
            assert!(cli.tree_for_commit(&repo, &commit).is_err());
        }
        let gitlab = trusted(HostingProvider::GitLab, "acme/project");
        assert!(cli.tree_for_commit(&gitlab, &commit).is_err());
        assert_eq!(runner.commands.lock().unwrap().len(), 2);
    }

    #[test]
    fn github_commit_tree_is_used_for_reviewed_comparison() {
        struct GitHubRunner;
        impl ProviderCommandRunner for GitHubRunner {
            fn run(&self, command: &ProviderCommand) -> Result<String, ProviderCommandError> {
                validate_provider_command(command)?;
                let commit = "a".repeat(40);
                let tree = "b".repeat(40);
                if command.argv[1].contains("/pulls/") {
                    let mut response: serde_json::Value =
                        serde_json::from_str(GITHUB_FIXTURE).unwrap();
                    response["head"]["sha"] = commit.into();
                    Ok(response.to_string())
                } else {
                    let base = "https://api.github.com/repos/acme/project/git";
                    Ok(serde_json::json!({"sha": commit, "url": format!("{base}/commits/{commit}"),
                        "tree": {"sha": tree, "url": format!("{base}/trees/{tree}")}}).to_string())
                }
            }
        }
        let repo =
            TrustedRepository::new(HostingProvider::GitHub, "github.com", "acme/project").unwrap();
        let binding = ReviewedBinding {
            expected: expected_for_trusted(&repo),
            tree: ReviewedTree::new(&"b".repeat(40)).unwrap(),
            generation: 1,
        };
        let source = BindingSource(Mutex::new(binding.clone()));
        let resolver = StaticResolver {
            workspace: binding.expected.workspace.clone(),
            repository: Ok(Some(repo)),
            requests: Mutex::new(Vec::new()),
        };
        let cli = CliMergeVerifier::new(Arc::new(resolver), Arc::new(GitHubRunner));
        assert_eq!(cli.verify_reviewed(&binding, &source, &cli), Ok(binding));
    }

    #[test]
    fn gitlab_commit_tree_checks_nested_objects_and_pagination() {
        struct Pages(Vec<String>);
        impl ProviderCommandRunner for Pages {
            fn run(&self, command: &ProviderCommand) -> Result<String, ProviderCommandError> {
                assert!(validate_provider_command(command).is_ok());
                assert!(command.argv[1].starts_with(&format!("projects/acme%2Fteam%2Fproject/repository/tree?ref={}&recursive=true&per_page=100&page=", "a".repeat(40))));
                assert_eq!(
                    command.environment,
                    vec![("GITLAB_HOST".into(), "code.example.test".into())]
                );
                let page: usize = command.argv[1]
                    .rsplit_once("&page=")
                    .unwrap()
                    .1
                    .parse()
                    .unwrap();
                self.0
                    .get(page - 1)
                    .cloned()
                    .ok_or(ProviderCommandError::NonZeroExit)
            }
        }
        fn response(page: usize, total: usize, entries: &serde_json::Value) -> String {
            let pages = total.div_ceil(100);
            format!(
                "HTTP/2.0 200 OK\r\nX-Page: {page}\r\nX-Per-Page: 100\r\nX-Total: {total}\r\nX-Total-Pages: {pages}\r\nX-Next-Page: {}\r\nX-Prev-Page: {}\r\n\r\n{entries}",
                if page < pages {
                    (page + 1).to_string()
                } else {
                    String::new()
                },
                if page > 1 {
                    (page - 1).to_string()
                } else {
                    String::new()
                }
            )
        }
        let repo = trusted(HostingProvider::GitLab, "acme/team/project");
        let commit = HeadCommit::new(&"a".repeat(40)).unwrap();
        let blob = "b6fc4c620b67d95f953a5c1c1230aaab5db5a1b0";
        let tree = "b52168be5ea341e918a9cbbb76012375170a439f";
        let entries = serde_json::json!([
            {"id":tree,"name":"dir","path":"dir","type":"tree","mode":"040000"},
            {"id":blob,"name":"hello","path":"dir/hello","type":"blob","mode":"100644"}
        ]);
        let call =
            |pages: Vec<String>| super::gitlab_tree_for_commit(&Pages(pages), &repo, &commit);
        assert_eq!(
            call(vec![response(1, 2, &entries)]).unwrap().0,
            "a1d2253fc36b254b8bc44635cf6653a74c8c20bf"
        );
        let mut broken = entries.clone();
        broken[0]["id"] = serde_json::json!("b".repeat(40));
        assert!(call(vec![response(1, 2, &broken)]).is_err());
        for field in ["path", "mode", "type", "id", "name"] {
            let mut broken = entries.clone();
            broken[1][field] = serde_json::json!("invalid");
            assert!(call(vec![response(1, 2, &broken)]).is_err(), "{field}");
        }
        let duplicate = serde_json::json!([entries[0], entries[0]]);
        assert!(call(vec![response(1, 2, &duplicate)]).is_err());
        let mut many = Vec::new();
        for i in 0..101 {
            many.push(serde_json::json!({"id":blob,"name":format!("file{i:03}"),"path":format!("file{i:03}"),"type":"blob","mode":"100644"}));
        }
        let first = response(1, 101, &serde_json::json!(many[..100]));
        let second = response(2, 101, &serde_json::json!(many[100..]));
        assert!(call(vec![first.clone(), second.clone()]).is_ok());
        assert!(call(vec![first.clone()]).is_err());
        assert!(
            call(vec![
                first.clone(),
                second.replace("X-Total: 101", "X-Total: 102")
            ])
            .is_err()
        );
        assert!(call(vec![first.replace("X-Next-Page: 2", "X-Next-Page: ")]).is_err());
        assert!(call(vec![response(1, 2, &entries).replace("X-Total: 2\r\n", "")]).is_err());
        assert!(
            call(vec![
                response(1, 2, &entries).replace("X-Total: 2\r\n", "X-Total: 2\r\nX-Total: 2\r\n")
            ])
            .is_err()
        );
        assert!(call(vec!["HTTP/2 500 Error\r\n\r\n[]".into()]).is_err());
        assert!(call(vec![]).is_err());
        let empty = response(1, 0, &serde_json::json!([]));
        assert_eq!(
            call(vec![empty]).unwrap().0,
            "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
        );
    }

    #[test]
    fn gitlab_lookup_encodes_the_full_project_path() {
        let repo = trusted(HostingProvider::GitLab, "acme/team/project");
        let command = GitLabAdapter::lookup_command(
            &repo,
            &expected_for(HostingProvider::GitLab, "acme/team/project"),
        )
        .unwrap();

        assert_eq!(command.program, "glab");
        assert_eq!(
            command.argv,
            vec!["api", "projects/acme%2Fteam%2Fproject/merge_requests/42"]
        );
        assert_eq!(
            command.environment,
            vec![("GITLAB_HOST".into(), "code.example.test".into())]
        );
    }

    #[test]
    fn adapters_reject_unsafe_or_untrusted_command_inputs() {
        assert!(
            TrustedRepository::new(
                HostingProvider::GitHub,
                "https://code.example.test",
                "acme/project"
            )
            .is_err()
        );
        assert!(
            TrustedRepository::new(
                HostingProvider::GitHub,
                "code.example.test",
                "acme/../project"
            )
            .is_err()
        );

        let github = trusted(HostingProvider::GitHub, "acme/project");
        assert_eq!(
            GitHubAdapter::lookup_command(&github, &expected("attacker/project")),
            Err(MergeVerificationError::ProviderError)
        );
        let mut invalid_number = expected("acme/project");
        invalid_number.number = 0;
        assert_eq!(
            GitHubAdapter::lookup_command(&github, &invalid_number),
            Err(MergeVerificationError::ProviderError)
        );
    }

    #[test]
    fn github_parser_accepts_only_a_matching_merged_pull_request() {
        let repo = trusted(HostingProvider::GitHub, "acme/project");
        let parsed =
            GitHubAdapter::parse_fixture(&repo, &expected("acme/project"), GITHUB_FIXTURE).unwrap();
        assert_eq!(parsed.pull_request.number, Some(42));
        assert_eq!(
            parsed.pull_request.repository.as_deref(),
            Some("acme/project")
        );
        assert_eq!(
            parsed.pull_request.head_branch.as_deref(),
            Some("feature/task-123")
        );
        assert_eq!(parsed.pull_request.merged, Some(true));

        let cases = [
            ("number", serde_json::json!(43)),
            ("state", serde_json::json!("open")),
            ("merged_at", serde_json::Value::Null),
            ("head.ref", serde_json::json!("feature/other")),
            ("head.repo.full_name", serde_json::json!("fork/project")),
            ("base.repo.full_name", serde_json::json!("other/project")),
        ];
        for (path, replacement) in cases {
            let mut fixture: serde_json::Value = serde_json::from_str(GITHUB_FIXTURE).unwrap();
            set_path(&mut fixture, path, replacement);
            assert!(
                GitHubAdapter::parse_fixture(
                    &repo,
                    &expected("acme/project"),
                    &fixture.to_string()
                )
                .is_err(),
                "{path}"
            );
        }
        assert!(
            GitHubAdapter::parse_fixture(&repo, &expected("acme/project"), "not json").is_err()
        );
    }

    #[test]
    fn gitlab_parser_accepts_only_a_matching_merged_merge_request() {
        let repo = trusted(HostingProvider::GitLab, "acme/team/project");
        let parsed = GitLabAdapter::parse_fixture(
            &repo,
            &expected_for(HostingProvider::GitLab, "acme/team/project"),
            GITLAB_FIXTURE,
        )
        .unwrap();
        assert_eq!(parsed.pull_request.number, Some(42));
        assert_eq!(
            parsed.pull_request.repository.as_deref(),
            Some("acme/team/project")
        );
        assert_eq!(
            parsed.pull_request.head_branch.as_deref(),
            Some("feature/task-123")
        );
        assert_eq!(parsed.pull_request.merged, Some(true));

        let cases = [
            ("iid", serde_json::json!(43)),
            ("state", serde_json::json!("opened")),
            ("state", serde_json::json!("closed")),
            ("source_branch", serde_json::json!("feature/other")),
            ("source_project_id", serde_json::json!(8)),
            ("references.full", serde_json::json!("other/project!42")),
        ];
        for (path, replacement) in cases {
            let mut fixture: serde_json::Value = serde_json::from_str(GITLAB_FIXTURE).unwrap();
            set_path(&mut fixture, path, replacement);
            assert!(
                GitLabAdapter::parse_fixture(
                    &repo,
                    &expected_for(HostingProvider::GitLab, "acme/team/project"),
                    &fixture.to_string()
                )
                .is_err(),
                "{path}"
            );
        }
        assert!(
            GitLabAdapter::parse_fixture(
                &repo,
                &expected_for(HostingProvider::GitLab, "acme/team/project"),
                "{}"
            )
            .is_err()
        );
        assert!(
            GitLabAdapter::parse_fixture(
                &repo,
                &expected_for(HostingProvider::GitLab, "acme/team/project"),
                "not json"
            )
            .is_err()
        );
    }

    #[test]
    fn cli_verifier_resolves_and_parses_github_response() {
        let repository = trusted(HostingProvider::GitHub, "acme/project");
        let (verifier, runner) = verifier(Ok(Some(repository)), Ok(GITHUB_FIXTURE.into()));
        let repository = verifier
            .trusted_repository("/trusted/workspace")
            .unwrap()
            .unwrap();
        let expected = expected_for_trusted(&repository);

        let result = verifier.verify(&expected).unwrap().unwrap();
        assert_eq!(result.verified_for, expected);
        assert_eq!(result.pull_request.number, Some(42));
        assert_eq!(
            result.pull_request.repository.as_deref(),
            Some("acme/project")
        );
        assert_eq!(
            result.pull_request.head_branch.as_deref(),
            Some("feature/task-123")
        );
        assert_eq!(result.pull_request.merged, Some(true));
        assert_eq!(
            runner.commands.lock().unwrap().as_slice(),
            [GitHubAdapter::lookup_command(
                &trusted(HostingProvider::GitHub, "acme/project"),
                &expected
            )
            .unwrap()]
        );
    }

    #[test]
    fn cli_verifier_resolves_and_parses_gitlab_response() {
        let repository = trusted(HostingProvider::GitLab, "acme/team/project");
        let (verifier, runner) = verifier(Ok(Some(repository)), Ok(GITLAB_FIXTURE.into()));
        let repository = verifier
            .trusted_repository("/trusted/workspace")
            .unwrap()
            .unwrap();
        let expected = expected_for_trusted(&repository);

        let result = verifier.verify(&expected).unwrap().unwrap();
        assert_eq!(result.verified_for, expected);
        assert_eq!(result.pull_request.number, Some(42));
        assert_eq!(
            result.pull_request.repository.as_deref(),
            Some("acme/team/project")
        );
        assert_eq!(
            result.pull_request.head_branch.as_deref(),
            Some("feature/task-123")
        );
        assert_eq!(result.pull_request.merged, Some(true));
        assert_eq!(
            runner.commands.lock().unwrap().as_slice(),
            [GitLabAdapter::lookup_command(
                &trusted(HostingProvider::GitLab, "acme/team/project"),
                &expected
            )
            .unwrap()]
        );
    }

    #[test]
    fn cli_verifier_refuses_missing_cli_nonzero_exit_timeout_and_malformed_output() {
        assert_eq!(
            find_host_executable("gh", None),
            Err(ProviderCommandError::MissingExecutable)
        );

        for failure in [
            ProviderCommandError::MissingExecutable,
            ProviderCommandError::NonZeroExit,
            ProviderCommandError::TimedOut,
        ] {
            let repository = trusted(HostingProvider::GitHub, "acme/project");
            let (verifier, runner) = verifier(Ok(Some(repository)), Err(failure));
            let trusted_repository = verifier
                .trusted_repository("/trusted/workspace")
                .unwrap()
                .unwrap();
            assert_eq!(
                verifier.verify(&expected_for_trusted(&trusted_repository)),
                Err(MergeVerificationError::ProviderError)
            );
            assert_eq!(runner.commands.lock().unwrap().len(), 1);
        }

        let repository = trusted(HostingProvider::GitHub, "acme/project");
        let (verifier, _) = verifier(Ok(Some(repository)), Ok("not json".into()));
        let trusted_repository = verifier
            .trusted_repository("/trusted/workspace")
            .unwrap()
            .unwrap();
        assert_eq!(
            verifier.verify(&expected_for_trusted(&trusted_repository)),
            Err(MergeVerificationError::ProviderError)
        );
    }

    #[test]
    fn host_cli_resolution_rejects_executables_from_git_worktrees() {
        let root = temporary_cli_test_directory("worktree-file");
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(root.join(".git"), "gitdir: /unused").unwrap();
        std::fs::write(bin.join("gh"), "fixture executable").unwrap();
        let search_path = std::env::join_paths([&bin]).unwrap();

        assert_eq!(
            find_host_executable("gh", Some(&search_path)),
            Err(ProviderCommandError::MissingExecutable)
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn host_cli_resolution_rejects_worktree_symlinks_and_uses_trusted_candidates() {
        #[cfg(unix)]
        use std::os::unix::fs::symlink;

        let root = temporary_cli_test_directory("symlink-candidates");
        let worktree = root.join("workspace");
        let worktree_bin = worktree.join("bin");
        let trusted_bin = root.join("host/bin");
        std::fs::create_dir_all(&worktree_bin).unwrap();
        std::fs::create_dir_all(&trusted_bin).unwrap();
        std::fs::write(worktree.join(".git"), "gitdir: /unused").unwrap();
        #[cfg(unix)]
        {
            let workspace_alias = root.join("workspace-bin-alias");
            symlink(&worktree_bin, &workspace_alias).unwrap();
        }

        for program in ["gh", "glab"] {
            let worktree_candidate = worktree_bin.join(program);
            let trusted_candidate = trusted_bin.join(program);
            std::fs::write(&trusted_candidate, "fixture host executable").unwrap();
            std::fs::write(&worktree_candidate, "fixture workspace executable").unwrap();
            let worktree_path = std::env::join_paths([&worktree_bin]).unwrap();
            assert_eq!(
                find_host_executable(program, Some(&worktree_path)),
                Err(ProviderCommandError::MissingExecutable)
            );

            #[cfg(unix)]
            {
                std::fs::remove_file(&worktree_candidate).unwrap();
                symlink(&trusted_candidate, &worktree_candidate).unwrap();
                assert_eq!(
                    find_host_executable(program, Some(&worktree_path)),
                    Err(ProviderCommandError::MissingExecutable)
                );

                let workspace_alias = root.join("workspace-bin-alias");
                let alias_path = std::env::join_paths([&workspace_alias]).unwrap();
                assert_eq!(
                    find_host_executable(program, Some(&alias_path)),
                    Err(ProviderCommandError::MissingExecutable)
                );
            }

            let trusted_path = std::env::join_paths([&worktree_bin, &trusted_bin]).unwrap();
            assert_eq!(
                find_host_executable(program, Some(&trusted_path)).unwrap(),
                trusted_candidate.canonicalize().unwrap()
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn host_cli_resolution_fails_closed_for_missing_and_invalid_candidates() {
        let root = temporary_cli_test_directory("failures");
        let empty_bin = root.join("empty-bin");
        std::fs::create_dir_all(&empty_bin).unwrap();
        let empty_path = std::env::join_paths([&empty_bin]).unwrap();
        let relative_path = std::env::join_paths(["relative-bin"]).unwrap();

        assert_eq!(
            find_host_executable("gh", None),
            Err(ProviderCommandError::MissingExecutable)
        );
        assert_eq!(
            find_host_executable("gh", Some(&empty_path)),
            Err(ProviderCommandError::MissingExecutable)
        );
        assert_eq!(
            find_host_executable("gh", Some(&relative_path)),
            Err(ProviderCommandError::MissingExecutable)
        );
        assert_eq!(
            find_host_executable("git", Some(&empty_path)),
            Err(ProviderCommandError::InvalidCommand)
        );

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cli_verifier_rejects_untrusted_repository_and_command_identity() {
        let repository = trusted(HostingProvider::GitHub, "acme/project");
        let (verifier, runner) = verifier(Ok(Some(repository)), Ok(GITHUB_FIXTURE.into()));
        let mut expected = expected("other/project");
        expected.workspace = "/trusted/workspace".into();
        assert_eq!(
            verifier.verify(&expected),
            Err(MergeVerificationError::ProviderError)
        );
        assert!(runner.commands.lock().unwrap().is_empty());

        let invalid = ProviderCommand {
            program: "sh",
            argv: vec!["-c".into(), "echo unsafe".into()],
            environment: vec![],
        };
        assert_eq!(
            validate_provider_command(&invalid),
            Err(ProviderCommandError::InvalidCommand)
        );
        let invalid_host = ProviderCommand {
            program: "gh",
            argv: vec!["api".into(), "repos/acme/project/pulls/42".into()],
            environment: vec![("GH_HOST".into(), "https://evil.test".into())],
        };
        assert_eq!(
            validate_provider_command(&invalid_host),
            Err(ProviderCommandError::InvalidCommand)
        );
    }

    #[test]
    fn hub_default_verifier_remains_fail_closed() {
        let root = std::env::temp_dir().join(format!(
            "jgt-merge-verifier-default-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let hub = super::super::Hub::with_data_dir(
            crate::db::Db::open(&root.join("hub.db")).unwrap(),
            jgt_core::config::Config::default(),
            root.clone(),
        );
        let verifier = hub
            .merge_verifier
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        assert_eq!(
            verifier.trusted_repository("/unconnected/workspace"),
            Err(MergeVerificationError::Unavailable)
        );
        drop(hub);
        std::fs::remove_dir_all(root).unwrap();
    }

    fn set_path(value: &mut serde_json::Value, path: &str, replacement: serde_json::Value) {
        let mut target = value;
        let mut keys = path.split('.').peekable();
        while let Some(key) = keys.next() {
            if keys.peek().is_none() {
                target[key] = replacement;
                return;
            }
            target = &mut target[key];
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MergeVerificationFailure {
    MissingPrNumber,
    Unavailable,
    ProviderError,
    MissingRepository,
    MissingBranch,
    MissingProviderResult,
    StaleProviderResult,
    MissingObservedPrNumber,
    MismatchedPrNumber,
    MissingObservedRepository,
    MismatchedRepository,
    MissingObservedBranch,
    MismatchedBranch,
    NotMerged,
    MissingReviewedContentEvidence,
    TaskChanged,
}

impl MergeVerificationFailure {
    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::MissingPrNumber => "the task has no PR number to verify",
            Self::Unavailable => "trusted merge verification is unavailable",
            Self::ProviderError => "the PR provider could not verify the merge",
            Self::MissingRepository => "the trusted expected repository is missing",
            Self::MissingBranch => {
                "the task has no authorized branch binding from Review to To merge"
            }
            Self::MissingProviderResult => "the provider returned no PR",
            Self::StaleProviderResult => "the provider result is stale for this task identity",
            Self::MissingObservedPrNumber => "the provider result has no PR number",
            Self::MismatchedPrNumber => "the provider returned a different PR number",
            Self::MissingObservedRepository => "the provider result has no repository identity",
            Self::MismatchedRepository => "the provider returned a different repository",
            Self::MissingObservedBranch => "the provider result has no head branch",
            Self::MismatchedBranch => "the provider returned a different task branch",
            Self::NotMerged => "the matching PR is not confirmed merged",
            Self::MissingReviewedContentEvidence => {
                "trustworthy reviewed-content-to-PR evidence is unavailable"
            }
            Self::TaskChanged => {
                "the task identity changed while the PR was being verified, including its Git policy"
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct TaskIdentitySnapshot {
    task: Task,
}

impl From<&Task> for TaskIdentitySnapshot {
    fn from(task: &Task) -> Self {
        Self { task: task.clone() }
    }
}

pub(crate) struct VerifiedTaskMerge {
    identity: TaskIdentitySnapshot,
    binding: TaskMergeBinding,
    pub expected: ExpectedPullRequest,
}

impl VerifiedTaskMerge {
    pub(crate) fn still_matches(
        &self,
        task: &Task,
        binding: &TaskMergeBinding,
        _current_policy: &Git,
    ) -> bool {
        self.identity == TaskIdentitySnapshot::from(task)
            && self.binding == *binding
            && binding_matches_task(binding, task)
            && self.expected.branch == binding.branch
            && single_repository_workspace(task).is_ok()
    }
}

/// Child PR metadata is display-only and cannot establish a complete set of changed repositories.
pub(crate) fn single_repository_workspace(task: &Task) -> Result<(), MergeVerificationFailure> {
    if !task.repository_prs.is_empty() {
        return Err(MergeVerificationFailure::MissingRepository);
    }
    let entries = std::fs::read_dir(&task.workspace)
        .map_err(|_| MergeVerificationFailure::MissingRepository)?;
    for entry in entries {
        let entry = entry.map_err(|_| MergeVerificationFailure::MissingRepository)?;
        let kind = entry
            .file_type()
            .map_err(|_| MergeVerificationFailure::MissingRepository)?;
        if kind.is_dir()
            && !entry.file_name().to_string_lossy().starts_with('.')
            && entry
                .path()
                .join(".git")
                .try_exists()
                .map_err(|_| MergeVerificationFailure::MissingRepository)?
        {
            return Err(MergeVerificationFailure::MissingRepository);
        }
    }
    Ok(())
}

fn binding_matches_task(binding: &TaskMergeBinding, task: &Task) -> bool {
    binding.task_id == task.id
        && binding.workspace == task.workspace
        && binding.task_key == task.key
}

/// Verify a provider result against trusted repo/branch identity. The PR URL contributes only its
/// trailing number as a lookup hint; no part of it, display pipeline status, or caller reason proves
/// that a PR is merged.
pub(crate) fn verify_task_merge(
    verifier: &dyn MergeVerifier,
    task: &Task,
    binding: &TaskMergeBinding,
    _current_policy: &Git,
) -> Result<VerifiedTaskMerge, MergeVerificationFailure> {
    single_repository_workspace(task)?;
    if !binding_matches_task(binding, task) {
        return Err(MergeVerificationFailure::TaskChanged);
    }
    if binding.branch.trim().is_empty() {
        return Err(MergeVerificationFailure::MissingBranch);
    }
    let number = task
        .pr_url
        .as_deref()
        .and_then(pr_number_from_url)
        .ok_or(MergeVerificationFailure::MissingPrNumber)?;
    let repository = verifier
        .trusted_repository(&task.workspace)
        .map_err(map_provider_error)?
        .ok_or(MergeVerificationFailure::MissingRepository)?;
    let expected = ExpectedPullRequest {
        task_id: task.id.clone(),
        task_updated_at: task.updated_at,
        workspace: task.workspace.clone(),
        provider: repository.provider,
        hostname: repository.hostname.clone(),
        repository: repository.repository.clone(),
        branch: binding.branch.clone(),
        number,
    };
    let result = verifier
        .verify(&expected)
        .map_err(map_provider_error)?
        .ok_or(MergeVerificationFailure::MissingProviderResult)?;
    if result.verified_for != expected {
        return Err(MergeVerificationFailure::StaleProviderResult);
    }

    let actual = result.pull_request;
    match actual.number {
        None => return Err(MergeVerificationFailure::MissingObservedPrNumber),
        Some(number) if number != expected.number => {
            return Err(MergeVerificationFailure::MismatchedPrNumber);
        }
        Some(_) => {}
    }
    match actual
        .repository
        .as_deref()
        .map(str::trim)
        .filter(|repository| !repository.is_empty())
    {
        None => return Err(MergeVerificationFailure::MissingObservedRepository),
        Some(repository) if repository != expected.repository => {
            return Err(MergeVerificationFailure::MismatchedRepository);
        }
        Some(_) => {}
    }
    match actual
        .head_branch
        .as_deref()
        .map(str::trim)
        .filter(|branch| !branch.is_empty())
    {
        None => return Err(MergeVerificationFailure::MissingObservedBranch),
        Some(branch) if branch != expected.branch => {
            return Err(MergeVerificationFailure::MismatchedBranch);
        }
        Some(_) => {}
    }
    if actual.merged != Some(true) {
        return Err(MergeVerificationFailure::NotMerged);
    }

    let tree = binding
        .reviewed_tree
        .as_deref()
        .and_then(|tree| ReviewedTree::new(tree).ok())
        .ok_or(MergeVerificationFailure::MissingReviewedContentEvidence)?;
    verifier
        .verify_tree(&expected, &tree)
        .map_err(map_provider_error)?;
    Ok(VerifiedTaskMerge {
        identity: TaskIdentitySnapshot::from(task),
        binding: binding.clone(),
        expected,
    })
}

pub(super) fn verify_task_conflict(
    verifier: &dyn MergeVerifier, task: &Task, binding: &TaskMergeBinding, head: &str, base: &str, base_branch: &str,
) -> Result<bool, MergeVerificationError> {
    if !binding_matches_task(binding, task) {
        return Ok(false);
    }
    verify_conflict_head(verifier, task, &binding.branch, head, base, base_branch)
}

pub(super) fn verify_conflict_head(
    verifier: &dyn MergeVerifier, task: &Task, branch: &str, head: &str, base: &str, base_branch: &str,
) -> Result<bool, MergeVerificationError> {
    let Some(number) = task.pr_url.as_deref().and_then(pr_number_from_url) else { return Ok(false); };
    let repository = verifier.trusted_repository(&task.workspace)?.ok_or(MergeVerificationError::Unavailable)?;
    let expected = ExpectedPullRequest {
        task_id: task.id.clone(), task_updated_at: task.updated_at, workspace: task.workspace.clone(),
        provider: repository.provider, hostname: repository.hostname, repository: repository.repository,
        branch: branch.to_owned(), number,
    };
    verifier.merge_conflict(&expected, head, base, base_branch)
}

fn map_provider_error(error: MergeVerificationError) -> MergeVerificationFailure {
    match error {
        MergeVerificationError::Unavailable => MergeVerificationFailure::Unavailable,
        MergeVerificationError::ProviderError => MergeVerificationFailure::ProviderError,
    }
}

pub(crate) fn pr_number_from_url(value: &str) -> Option<u64> {
    let uri = value.parse::<axum::http::Uri>().ok()?;
    if uri.scheme_str() != Some("https") || uri.authority().is_none() {
        return None;
    }
    uri.path()
        .trim_end_matches('/')
        .rsplit('/')
        .next()?
        .parse::<u64>()
        .ok()
        .filter(|number| *number > 0)
}

/// Observe CI for a bound independent task, failing closed when its identity changes.
impl Hub {
    #[allow(dead_code)]
    pub(crate) fn task_pipeline_observation(
        &self,
        id: &str,
        workspace: Option<&str>,
    ) -> (PipelineOutcome, Option<String>) {
        self.task_pipeline_diagnostic(id, workspace).unwrap_or((PipelineOutcome::Unavailable, None))
    }

    pub(crate) fn task_pipeline_diagnostic(
        &self,
        id: &str,
        workspace: Option<&str>,
    ) -> Result<(PipelineOutcome, Option<String>), &'static str> {
        let task = self.task(id, workspace).map_err(|_| "task is unavailable; check the task and workspace")?;
        if self
            .config()
            .team
            .team_type_in(&self.data_dir, Path::new(&task.workspace))
            != jgt_core::config::TeamType::Independent
        {
            return Err("pipeline observation requires an independent team");
        }
        let binding = self.db.board(|b| b.task_merge_binding(&task.id))
            .map_err(|_| "task binding is unavailable")?
            .ok_or("task has no merge binding; complete the review and routing gates")?;
        let verifier = self
            .merge_verifier
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let read_policy = || self.delivery_settings()
            .map(|settings| settings.verification.get(&task.workspace).cloned().unwrap_or_default())
            .map_err(|_| "host verification settings are unavailable");
        let policy = read_policy()?;
        let result = observe_pipeline_with_policy(verifier.as_ref(), &task, &binding, &policy, || {
            self.db
                .board(|b| -> rusqlite::Result<_> {
                    Ok((b.task(&task.id)?, b.task_merge_binding(&task.id)?))
                })
                .ok()
        })?;
        if self
            .config()
            .team
            .team_type_in(&self.data_dir, Path::new(&task.workspace))
            != jgt_core::config::TeamType::Independent
        {
            return Err("team mode changed during pipeline observation");
        }
        if read_policy()? != policy {
            return Err("verification policy changed during pipeline observation");
        }
        Ok(result)
    }
}

pub(crate) fn task_worktree_head(task: &Task) -> Option<(String, String)> {
    let name = task
        .worktree
        .clone()
        .unwrap_or_else(|| task.key.to_lowercase());
    let mut components = Path::new(&name).components();
    if !matches!(components.next(), Some(std::path::Component::Normal(_)))
        || components.next().is_some()
    {
        return None;
    }
    let path = Path::new(&task.workspace)
        .join(".team/worktrees")
        .join(name);
    if !path.join(".git").exists() {
        return None;
    }
    let git = |args: &[&str]| -> Option<String> {
        let output = Command::new("git")
            .arg("-C")
            .arg(&path)
            .args(args)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        Some(std::str::from_utf8(&output.stdout).ok()?.trim().to_owned())
    };
    let branch = git(&["branch", "--show-current"])?;
    let head = git(&["rev-parse", "--verify", "HEAD^{commit}"])?;
    if !valid_branch(&branch) || HeadCommit::new(&head).is_err() {
        return None;
    }
    Some((branch, head))
}

/// Resolve the tree of the same task worktree HEAD used for CI observations.
pub(super) fn task_worktree_head_tree(task: &Task) -> Option<String> {
    let name = task.worktree.as_deref().map(str::to_owned).unwrap_or_else(|| task.key.to_lowercase());
    let mut components = Path::new(&name).components();
    if !matches!(components.next(), Some(std::path::Component::Normal(_))) || components.next().is_some() {
        return None;
    }
    let path = Path::new(&task.workspace).join(".team/worktrees").join(name);
    if !path.join(".git").exists() { return None; }
    let output = Command::new("git").arg("-C").arg(path)
        .args(["rev-parse", "--verify", "HEAD^{tree}"]).output().ok()?;
    if !output.status.success() { return None; }
    let tree = std::str::from_utf8(&output.stdout).ok()?.trim().to_owned();
    if !matches!(tree.len(), 40 | 64) || !tree.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) { return None; }
    Some(tree)
}

#[cfg(test)]
fn observe_bound_pipeline(
    verifier: &dyn MergeVerifier,
    task: &Task,
    binding: &TaskMergeBinding,
    current: impl FnOnce() -> Option<(Option<Task>, Option<TaskMergeBinding>)>,
) -> Option<(PipelineOutcome, Option<String>)> {
    observe_bound_pipeline_diagnostic(verifier, task, binding, current).ok()
}

#[cfg(test)]
fn observe_bound_pipeline_diagnostic(
    verifier: &dyn MergeVerifier,
    task: &Task,
    binding: &TaskMergeBinding,
    current: impl FnOnce() -> Option<(Option<Task>, Option<TaskMergeBinding>)>,
) -> Result<(PipelineOutcome, Option<String>), &'static str> {
    observe_pipeline_with_policy(verifier, task, binding, &Default::default(), current)
}

fn observe_pipeline_with_policy(
    verifier: &dyn MergeVerifier,
    task: &Task,
    binding: &TaskMergeBinding,
    policy: &jgt_core::pipeline::Verification,
    current: impl FnOnce() -> Option<(Option<Task>, Option<TaskMergeBinding>)>,
) -> Result<(PipelineOutcome, Option<String>), &'static str> {
    single_repository_workspace(task).map_err(|_| "task repository mapping is ambiguous")?;
    if !binding_matches_task(binding, task) {
        return Err("task identity does not match its merge binding");
    }
    let (branch, head) = task_worktree_head(task).ok_or("task worktree branch or HEAD is unavailable")?;
    if branch != binding.branch {
        return Err("task worktree branch does not match its merge binding");
    }
    // A passing pipeline for a different tree must not authorize a merge.
    let tested_tree = binding.reviewed_tree.as_ref().ok_or("reviewed tree is missing from the merge binding")?;
    if task_worktree_head_tree(task).as_ref() != Some(tested_tree) {
        return Err("task HEAD tree does not match the reviewed tree");
    }
    let number = task.pr_url.as_deref().and_then(pr_number_from_url).ok_or("record a valid task PR link before observing the pipeline")?;
    let repository = verifier.trusted_repository(&task.workspace)
        .map_err(|_| "trusted repository identity is unavailable")?
        .ok_or("trusted repository identity is missing")?;
    repository.validate_identity().map_err(|_| "trusted repository identity is invalid")?;
    let expected = ExpectedPullRequest {
        task_id: task.id.clone(),
        task_updated_at: task.updated_at,
        workspace: task.workspace.clone(),
        provider: repository.provider,
        hostname: repository.hostname.clone(),
        repository: repository.repository.clone(),
        branch,
        number,
    };
    let identity = PipelineIdentity {
        provider: match repository.provider {
            HostingProvider::GitHub => "github",
            HostingProvider::GitLab => "gitlab",
        }
        .into(),
        host: repository.hostname.clone(),
        repository: repository.repository.clone(),
        pull_request: number,
        head: head.clone(),
    };
    let observation = verifier.pipeline(&expected, &head);
    let (current_task, current_binding) = current().ok_or("task binding could not be rechecked")?;
    if current_task.as_ref() != Some(task)
        || current_binding.as_ref() != Some(binding)
        || task_worktree_head(task) != Some((expected.branch.clone(), head))
        || task_worktree_head_tree(task).as_ref() != Some(tested_tree)
        || verifier.trusted_repository(&task.workspace).map_err(|_| "trusted repository identity could not be rechecked")? != Some(repository)
        || single_repository_workspace(task).is_err()
    {
        return Err("task, binding, worktree HEAD, reviewed tree, or repository changed during observation");
    }
    if matches!(observation, PipelineObservation::Invalid) {
        return Err("provider observation is invalid or mismatched; check PR identity, head, provider access and authentication");
    }
    if let PipelineObservation::Checks(evidence) = &observation {
        if evidence.identity != identity || !evidence.complete || !evidence.fresh
            || evidence.checks.iter().any(|check| check.head != identity.head || check.name.trim().is_empty() || check.state == CheckState::Unknown)
        {
            return Err("provider pipeline evidence is stale, incomplete, or mismatched; check the PR and head");
        }
    }
    let outcome = jgt_core::pipeline::aggregate_with_policy(&identity, observation, policy);
    let observed_head = (!matches!(outcome, PipelineOutcome::Unavailable | PipelineOutcome::Timeout))
        .then_some(identity.head);
    Ok((outcome, observed_head))
}

#[cfg(test)]
impl Hub {
    /// Tests may inject a fake provider; production builds have no runtime selection path.
    pub(crate) fn set_merge_verifier_for_test(&self, verifier: std::sync::Arc<dyn MergeVerifier>) {
        *self
            .merge_verifier
            .write()
            .unwrap_or_else(|error| error.into_inner()) = verifier;
    }
}

#[cfg(test)]
mod task_pipeline_tests {
    use super::*;
    use jgt_core::{
        TaskStatus,
        pipeline::{CheckState, FailedCheck},
    };
    use std::sync::Mutex;

    struct Provider {
        state: Option<CheckState>,
        unavailable: bool,
        during: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }
    impl MergeVerifier for Provider {
        fn trusted_repository(
            &self,
            _: &str,
        ) -> Result<Option<TrustedRepository>, MergeVerificationError> {
            Ok(Some(TrustedRepository::new(
                HostingProvider::GitHub,
                "github.com",
                "org/repo",
            )?))
        }
        fn verify(
            &self,
            _: &ExpectedPullRequest,
        ) -> Result<Option<PullRequestVerification>, MergeVerificationError> {
            unreachable!()
        }
        fn pipeline(&self, expected: &ExpectedPullRequest, head: &str) -> PipelineObservation {
            if let Some(action) = self.during.lock().unwrap().take() {
                action();
            }
            if self.unavailable {
                return PipelineObservation::Unavailable;
            }
            PipelineObservation::Checks(PipelineEvidence {
                identity: PipelineIdentity {
                    provider: "github".into(),
                    host: expected.hostname.clone(),
                    repository: expected.repository.clone(),
                    pull_request: expected.number,
                    head: head.into(),
                },
                complete: true,
                fresh: true,
                checks: self
                    .state
                    .map(|state| PipelineCheck {
                        name: "unit".into(),
                        head: head.into(),
                        state,
                        log_excerpt: None,
                    })
                    .into_iter()
                    .collect(),
            })
        }
    }
    struct TestDir(PathBuf);
    impl TestDir {
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn fixture() -> (TestDir, Task, TaskMergeBinding) {
        let dir = TestDir(
            std::env::temp_dir().join(format!(
                "jgt-pipeline-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            )),
        );
        let path = dir.path().join(".team/worktrees/jgt-1");
        std::fs::create_dir_all(&path).unwrap();
        let git = |args: &[&str]| {
            assert!(
                Command::new("git")
                    .arg("-C")
                    .arg(&path)
                    .args(args)
                    .output()
                    .unwrap()
                    .status
                    .success()
            )
        };
        git(&["init", "-q", "-b", "task-1"]);
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "initial",
        ]);
        let mut task = Task::new(dir.path().to_str().unwrap(), 1, "task", TaskStatus::ToMerge);
        task.pr_url = Some("https://github.com/org/repo/pull/1".into());
        let tree = task_worktree_head_tree(&task).unwrap();
        let binding = TaskMergeBinding {
            binding_id: "binding".into(),
            task_id: task.id.clone(),
            workspace: task.workspace.clone(),
            task_key: task.key.clone(),
            task_title: task.title.clone(),
            branch: "task-1".into(),
            reviewed_tree: Some(tree),
            policy: Git::default(),
        };
        (dir, task, binding)
    }
    fn provider(state: Option<CheckState>) -> Provider {
        Provider {
            state,
            unavailable: false,
            during: Mutex::new(None),
        }
    }
    #[test]
    fn pipeline_handoff_requires_recorded_pr_before_observation() {
        let (_dir, mut task, binding) = fixture();
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = calls.clone();
        let p = provider(Some(CheckState::Passed));
        *p.during.lock().unwrap() = Some(Box::new(move || {
            observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
        let url = task.pr_url.take().unwrap();
        assert_eq!(observe_bound_pipeline(&p, &task, &binding, || Some((Some(task.clone()), Some(binding.clone())))), None);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        task.pr_url = Some(url);
        assert_eq!(observe_bound_pipeline(&p, &task, &binding, || Some((Some(task.clone()), Some(binding.clone())))).unwrap().0, PipelineOutcome::Passed);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
    #[test]
    fn pipeline_diagnostics_distinguish_stale_tree_and_transient_provider_failure() {
        let (_dir, task, binding) = fixture();
        let current = || Some((Some(task.clone()), Some(binding.clone())));
        let mut unavailable = provider(None);
        unavailable.unavailable = true;
        assert_eq!(observe_bound_pipeline_diagnostic(&unavailable, &task, &binding, current).unwrap().0, PipelineOutcome::Unavailable);
        let mut stale = binding.clone();
        stale.reviewed_tree = Some("b".repeat(40));
        let reason = observe_bound_pipeline_diagnostic(&provider(None), &task, &stale, current).unwrap_err();
        assert!(reason.contains("reviewed tree"));
        let mut wrong = binding.clone();
        wrong.branch = "other".into();
        let reason = observe_bound_pipeline_diagnostic(&provider(None), &task, &wrong, current).unwrap_err();
        assert!(reason.contains("branch"));
    }
    #[test]
    fn task_pipeline_preserves_provider_outcomes() {
        let (_dir, task, binding) = fixture();
        for (state, expected) in [
            (Some(CheckState::Passed), PipelineOutcome::Passed),
            (Some(CheckState::Pending), PipelineOutcome::Pending),
            (
                Some(CheckState::Failed),
                PipelineOutcome::Failed(vec![FailedCheck {
                    name: "unit".into(),
                    log_excerpt: None,
                }]),
            ),
            (None, PipelineOutcome::NoChecks),
        ] {
            assert_eq!(
                observe_bound_pipeline(&provider(state), &task, &binding, || Some((
                    Some(task.clone()),
                    Some(binding.clone())
                ))),
                Some((expected, Some(task_worktree_head(&task).unwrap().1)))
            );
        }
        let mut unavailable = provider(None);
        unavailable.unavailable = true;
        assert_eq!(
            observe_bound_pipeline(&unavailable, &task, &binding, || Some((
                Some(task.clone()),
                Some(binding.clone())
            ))),
            Some((PipelineOutcome::Unavailable, None))
        );
        assert_eq!(
            observe_bound_pipeline(&provider(None), &task, &binding, || Some((
                Some(task.clone()),
                None
            ))),
            None
        );
        let mut changed = binding.clone();
        changed.binding_id = "new".into();
        assert_eq!(
            observe_bound_pipeline(&provider(None), &task, &binding, || Some((
                Some(task.clone()),
                Some(changed)
            ))),
            None
        );
        let mut changed_task = task.clone();
        changed_task.updated_at += 1;
        assert_eq!(
            observe_bound_pipeline(&provider(None), &task, &binding, || Some((
                Some(changed_task),
                Some(binding.clone())
            ))),
            None
        );
    }
    #[test]
    fn task_pipeline_rejects_changed_head_and_branch() {
        let (dir, task, binding) = fixture();
        let path = dir.path().join(".team/worktrees/jgt-1");
        let p = provider(Some(CheckState::Passed));
        *p.during.lock().unwrap() = Some(Box::new(move || {
            assert!(
                Command::new("git")
                    .arg("-C")
                    .arg(path)
                    .args([
                        "-c",
                        "user.name=Test",
                        "-c",
                        "user.email=test@example.invalid",
                        "commit",
                        "-q",
                        "--allow-empty",
                        "-m",
                        "next"
                    ])
                    .status()
                    .unwrap()
                    .success()
            );
        }));
        assert_eq!(
            observe_bound_pipeline(&p, &task, &binding, || Some((
                Some(task.clone()),
                Some(binding.clone())
            ))),
            None
        );
        let mut wrong = binding.clone();
        wrong.branch = "other".into();
        assert_eq!(
            observe_bound_pipeline(&provider(None), &task, &wrong, || Some((
                Some(task.clone()),
                Some(wrong.clone())
            ))),
            None
        );
    }
}
