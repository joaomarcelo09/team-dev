//! `jg-team-dev`: the command line side of jg-team-dev — MCP server and hooks for agents,
//! connectors for harnesses, and a few terminal helpers.

mod agents;
mod auto_reset;
mod codex_coordinator;
mod workspace_scheduler;
mod commands;
mod hooks;
mod git_flow;
mod boundary_commit;
mod mcp;
mod runs;
mod scoped_git;
mod settings;
mod snapshot;
mod tasks;
mod team;
mod terminal_chat;
mod terminal_ui;
mod workers;
mod worktree;

use clap::{Parser, Subcommand};
use jgt_core::Harness;

#[derive(Parser)]
#[command(name = "jg-team-dev", version, about = "Talk with your AI agents from the jg-team-dev desktop app")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    #[command(about = "Open the workspace terminal interface")]
    Chat {
        folder: Option<std::path::PathBuf>,
        #[arg(long, hide = true)] allow_unsandboxed: bool,
        /// Override the desktop color style for this invocation.
        #[arg(long, value_enum)] theme: Option<terminal_ui::ThemeName>,
    },
    /// Start (or wake) the Coordinator for a project folder (the current folder when omitted).
    Start { folder: Option<std::path::PathBuf> },
    /// Start a worker for the Coordinator running this command; returns at once and the result
    /// reaches the Coordinator as a message.
    Worker(workers::WorkerArgs),
    /// List the workers of the Coordinator running this command.
    Workers {
        /// Coordinator session id (default: the Coordinator running this command).
        #[arg(long)]
        parent: Option<String>,
        #[command(subcommand)]
        command: Option<WorkersCommand>,
    },
    /// Run records under .team/runs/: open one per request, close it with a final report.
    #[command(subcommand)]
    Run(runs::RunCommand),
    /// The workspace Board: list, create, move and inspect tasks (`JGT-<n>`).
    Task(tasks::TaskArgs),
    /// Save what a verification checked as `refs/jgt/<key>/checked-<round>`, or print the diff
    /// since then (`--diff`), so the next round looks only at the fix.
    Snapshot(snapshot::SnapshotArgs),
    /// Create or resume the saved review-boundary commit plan on its bound task branch.
    CommitBoundary(boundary_commit::Args),
    #[command(hide = true)]
    GitFlow,
    /// Runs a worker and relays its result (started by `worker`).
    #[command(hide = true)]
    WorkerRun(workers::WorkerRunArgs),
    #[command(hide = true)]
    WorkerReconnect { ticket: std::path::PathBuf },
    #[command(hide = true)]
    WorkerTerminal { socket: std::path::PathBuf },
    /// Runs a Coordinator on Codex, one turn at a time (started by `start` and reconnect).
    #[command(hide = true)]
    CodexCoordinator(codex_coordinator::CodexCoordinatorArgs),
    #[command(hide = true)]
    WorkspaceScheduler(workspace_scheduler::Args),
    /// Legacy token storage; Git workers use the host's gh or glab login.
    GitToken {
        /// Registered team project; defaults to the current directory.
        #[arg(long)]
        project: Option<std::path::PathBuf>,
    },
    /// Internal sandbox entry point for a Git worker.
    #[command(hide = true)]
    ScopedGitRun {
        #[arg(long)] host: String,
        #[arg(long)] repository: String,
        #[arg(long)] provider: String,
        #[arg(last = true, required = true)] command: Vec<std::ffi::OsString>,
    },
    /// Run a command in the project's bubblewrap sandbox.
    Sandbox {
        /// Project folder. Defaults to the current folder's team folder.
        #[arg(long)]
        project: Option<std::path::PathBuf>,
        /// Command and arguments to run after `--`.
        #[arg(last = true, required = true)]
        command: Vec<std::ffi::OsString>,
    },
    /// Hand the Coordinator's folder to a fresh Coordinator (run by the Coordinator after the user
    /// agreed); this one is retired.
    Reset {
        /// The task summary the fresh Coordinator should pick up from (under .team/tasks/).
        #[arg(long)]
        summary: Option<std::path::PathBuf>,
    },
    /// Print the Claude Code settings (hooks) that jg-team-dev sessions load with `--settings`.
    Settings {
        /// Print the MCP config for `--mcp-config` instead.
        #[arg(long)]
        mcp: bool,
    },
    /// Show whether the hub is running.
    Status {
        /// Output machine-readable hub status.
        #[arg(long)] json: bool,
    },
    /// List sessions.
    Sessions {
        /// Include archived sessions.
        #[arg(long)]
        all: bool,
    },
    /// Show a session's messages.
    Messages {
        /// Session id, id prefix or title.
        session: String,
        #[arg(short = 'n', long, default_value_t = 20)]
        count: i64,
    },
    /// Send a message to a session as the user.
    Send {
        /// Session id, id prefix or title.
        session: String,
        text: Vec<String>,
    },
    /// Start a disconnected session again.
    Reconnect {
        /// Session id, id prefix or title.
        session: String,
        /// Open a native terminal for sessions that support it. Claude Coordinators use the workspace scheduler.
        #[arg(long)]
        terminal: bool,
    },
    /// Open the desktop app (on a session, when given).
    Open { session: Option<String> },
    /// Talk to the user from your own scripts or agents.
    #[command(subcommand)]
    Agent(commands::AgentCommand),
    /// Print what git actions the Coordinator may run without asking.
    GitPolicy,
    /// MCP server for agents (started by the harness).
    Mcp {
        #[arg(long, value_parser = parse_harness, default_value = "claude-code")]
        harness: Harness,
    },
    /// View or change the team's agent settings.
    Agents(agents::AgentsArgs),
    /// Claim the Coordinator role for this Claude Code session.
    ClaimCoordinator,
    /// Claude Code hook (started by Claude Code).
    Hook {
        /// Role of the session calling this hook (coordinator, worker, etc.).
        #[arg(long)]
        role: Option<String>,
        event: hooks::HookEvent,
    },
}

#[derive(Subcommand)]
enum WorkersCommand {
    Dispatch {
        worker: String,
        #[arg(long)]
        generation: Option<String>,
    },
    /// List workers (also the default when no subcommand is supplied).
    List {
        /// Coordinator session id (default: the Coordinator running this command).
        #[arg(long)] parent: Option<String>,
    },
    /// Show a worker and its complete result, if available.
    Inspect { session: String },
    /// Read a worker's execution log.
    Logs {
        session: String,
        /// Follow output as it arrives.
        #[arg(long)] follow: bool,
    },
}

pub(crate) fn parse_harness(s: &str) -> Result<Harness, String> {
    match s.parse::<Harness>() {
        Ok(Harness::Custom) | Err(_) => {
            Err(format!("unknown harness `{s}` (use claude-code, opencode, antigravity, claude-ds or codex)"))
        }
        Ok(h) => Ok(h),
    }
}

#[tokio::main]
async fn main() {
    // Exit quietly when the output pipe closes (`jg-team-dev sessions | head`) instead of panicking.
    // SAFETY: only changes the process-wide disposition of SIGPIPE back to the default.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    let cli = Cli::parse();
    let terminal = matches!(&cli.command, None | Some(Command::Chat { .. }));
    let result = match cli.command {
        None => terminal_chat::run(None, false, None).await,
        Some(Command::Chat { folder, allow_unsandboxed, theme }) => terminal_chat::run(folder, allow_unsandboxed, theme).await,
        Some(Command::Agents(args)) => agents::run(args).await,
        Some(Command::Mcp { harness }) => mcp::run(harness).await,
        Some(Command::ClaimCoordinator) => team::claim_coordinator().await,
        Some(Command::Hook { role, event }) => hooks::run(event, role).await,
        Some(Command::Start { folder }) => team::start(folder).await,
        Some(Command::Worker(args)) => workers::start(args).await,
        Some(Command::Workers { parent, command }) => match command {
            None => workers::list(parent).await,
            Some(WorkersCommand::List { parent: selected }) => workers::list(selected.or(parent)).await,
            Some(WorkersCommand::Dispatch { worker, generation }) => workers::dispatch(worker, generation).await,
            Some(WorkersCommand::Inspect { session }) => terminal_ui::inspect_worker(&session).await,
            Some(WorkersCommand::Logs { session, follow }) => terminal_ui::worker_logs(&session, follow).await,
        },
        Some(Command::WorkerRun(args)) => workers::run(args).await,
        Some(Command::WorkerReconnect { ticket }) => workers::reconnect(&ticket),
        Some(Command::WorkerTerminal { socket }) => workers::worker_terminal(&socket),
        Some(Command::CodexCoordinator(args)) => codex_coordinator::run(args).await,
        Some(Command::WorkspaceScheduler(args)) => workspace_scheduler::run(args).await,
        Some(Command::GitToken { project }) => scoped_git::install(project),
        Some(Command::ScopedGitRun { host, repository, provider, command }) => scoped_git::run(host, repository, provider, command),
        Some(Command::Snapshot(args)) => snapshot::run(args).await,
        Some(Command::CommitBoundary(args)) => boundary_commit::run(args).await,
        Some(Command::GitFlow) => git_flow::run(),
        Some(Command::Run(cmd)) => runs::command(cmd).await,
        Some(Command::Task(args)) => tasks::command(args).await,
        Some(Command::Sandbox { project, command }) => commands::sandbox(project, command),
        Some(Command::Reset { summary }) => team::reset(summary).await,
        Some(Command::Settings { mcp }) => settings::print(mcp),
        Some(Command::Status { json }) => commands::status(json).await,
        Some(Command::Sessions { all }) => commands::sessions(all).await,
        Some(Command::Messages { session, count }) => commands::messages(&session, count).await,
        Some(Command::Send { session, text }) => commands::send(&session, &text.join(" ")).await,
        Some(Command::Reconnect { session, terminal }) => commands::reconnect(&session, terminal).await,
        Some(Command::Open { session }) => commands::open(session.as_deref()).await,
        Some(Command::Agent(cmd)) => commands::agent(cmd).await,
        Some(Command::GitPolicy) => commands::git_policy().await,
    };
    if let Err(e) = result {
        let message = format!("{e:#}");
        eprintln!("jg-team-dev: {}", if terminal { terminal_chat::clean(&message) } else { message });
        std::process::exit(1);
    }
}

#[cfg(test)]
mod cli_tests {
    use super::*;

    #[test]
    fn chat_entry_points_keep_explicit_commands() {
        assert!(matches!(Cli::try_parse_from(["jg-team-dev"]).unwrap().command, None));
        assert!(matches!(Cli::try_parse_from(["jg-team-dev", "chat", "folder", "--allow-unsandboxed"]).unwrap().command, Some(Command::Chat { folder: Some(_), allow_unsandboxed: true, .. })));
        assert!(matches!(Cli::try_parse_from(["jg-team-dev", "status"]).unwrap().command, Some(Command::Status { json: false })));
        assert!(matches!(Cli::try_parse_from(["jg-team-dev", "workers", "--parent", "c1"]).unwrap().command,
            Some(Command::Workers { parent: Some(_), command: None })));
        assert!(matches!(Cli::try_parse_from(["jg-team-dev", "workers", "logs", "w1", "--follow"]).unwrap().command,
            Some(Command::Workers { command: Some(WorkersCommand::Logs { follow: true, .. }), .. })));
    }
}
