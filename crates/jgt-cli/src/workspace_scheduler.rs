use std::{
    fs::{File, OpenOptions},
    os::{
        fd::AsRawFd,
        unix::{fs::OpenOptionsExt, net::UnixStream},
    },
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};

use crate::auto_reset;
use anyhow::{Context, Result, bail, ensure};
use jgt_core::{
    COORDINATOR, Harness, HubClient, Session, SessionStatus,
    api::{
        Conversation, ConversationMemoryRequest, ConversationTurn, EndRequest,
        OpenConversationRequest, PatchSessionRequest, RegisterRequest, SendRequest,
        SessionsResponse, StateRequest, TasksResponse,
    },
    config::Config,
    harness::Outcome,
    launch::LaunchPlan,
    paths, registry, sandbox, sandbox_token, team,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, Command},
    time::{sleep, timeout},
};

const POLL: Duration = Duration::from_secs(1);
const START_GATE: &str = "IFS= read -r start && [ \"$start\" = run ] && exec \"$@\" </dev/null";

#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    #[arg(long)]
    folder: PathBuf,
    #[arg(long)]
    harness: Harness,
    #[arg(long)]
    external_id: Option<String>,
    #[arg(long)]
    prompt: Option<String>,
    #[arg(long)]
    sandboxed: bool,
}

struct Scheduler {
    client: HubClient,
    config: Config,
    folder: PathBuf,
    data: PathBuf,
    exe: PathBuf,
    program: PathBuf,
    lock: File,
    executor_record: PathBuf,
    session: Session,
}

async fn lock_workspace(path: &Path) -> Result<File> {
    std::fs::create_dir_all(
        path.parent()
            .context("workspace lock directory unavailable")?,
    )?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(lock);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::WouldBlock {
            return Err(error.into());
        }
        ensure!(
            Instant::now() < deadline,
            "workspace already has a supervisor"
        );
        sleep(POLL).await;
    }
}

#[derive(serde::Deserialize, serde::Serialize)]
struct ExecutorProcess {
    pid: i64,
    start: i64,
    #[serde(default)]
    process_group: bool,
    #[serde(default)]
    boot: Option<String>,
}

fn boot_id() -> std::io::Result<String> {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
}

fn read_executor(path: &Path) -> Result<Option<ExecutorProcess>> {
    match std::fs::read(path) {
        Ok(record) => Ok(Some(serde_json::from_slice(&record)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn terminate_previous_host_executor(path: &Path) -> Result<()> {
    if let Some(record) = read_executor(path)?
        && record.process_group
        && record.boot.as_ref() == Some(&boot_id()?)
        && jgt_core::procs::start_time(record.pid) == Some(record.start)
    {
        jgt_core::procs::kill(record.pid);
    }
    Ok(())
}

async fn settle_executor(path: &Path) -> Result<()> {
    let Some(record) = read_executor(path)? else {
        return Ok(());
    };
    let same_boot = match &record.boot {
        Some(boot) => boot == &boot_id()?,
        None => true,
    };
    while same_boot {
        if !jgt_core::procs::is_alive(record.pid, Some(record.start)) {
            let reused =
                jgt_core::procs::start_time(record.pid).is_some_and(|start| start != record.start);
            if !record.process_group
                || reused
                || !jgt_core::procs::group_has_live_members(record.pid)?
            {
                break;
            }
        }
        sleep(POLL).await;
    }
    std::fs::remove_file(path)?;
    Ok(())
}

pub(crate) async fn run(args: Args) -> Result<()> {
    ensure!(
        !sandbox_token::is_present() && !Path::new(sandbox::SANDBOX_MARKER).exists(),
        "workspace supervision requires an authorized host launch"
    );
    let data = paths::data_dir();
    let folder = registry::project_root(&data, &args.folder.canonicalize()?)?;
    let sandboxed = args.sandboxed || sandbox::try_is_independent_in(&data, &folder)?;
    let lock_path = data
        .join("workspace-schedulers")
        .join(sandbox::team_key(&folder));
    let lock = lock_workspace(&lock_path).await?;
    let executor_record = lock_path.with_extension("executor");
    terminate_previous_host_executor(&executor_record)?;
    timeout(Duration::from_secs(45), settle_executor(&executor_record)).await??;
    let host = HubClient::new(paths::socket_path());
    let sessions: SessionsResponse = host.get("/v1/sessions?archived=true").await?;
    let current = sessions
        .sessions
        .into_iter()
        .filter(|session| {
            session.is_coordinator()
                && session.status.accepts_messages()
                && session
                    .cwd
                    .as_deref()
                    .and_then(|cwd| registry::project_root(&data, Path::new(cwd)).ok())
                    .as_deref()
                    == Some(folder.as_path())
        })
        .max_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
    let resume = args.external_id.is_some();
    match (&current, &args.external_id) {
        (None, None) => {}
        (Some(session), Some(external_id))
            if session.external_id == *external_id && session.harness == args.harness =>
        {
            ensure!(
                session.process_has_exited()?,
                "the existing Coordinator still owns the workspace"
            );
        }
        _ => bail!("the workspace Coordinator changed before launch"),
    }
    let config: Config = host.get("/v1/config").await?;
    let exe = jgt_core::launch::cli_exe().map_err(anyhow::Error::msg)?;
    let program = jgt_core::harness::adapter(args.harness)
        .context("Coordinator harness is unavailable")?
        .find(&config)
        .map_err(anyhow::Error::msg)?;
    let external_id = match args.external_id {
        Some(id) => id,
        None => crate::workers::new_uuid()?,
    };
    let (token, _) = sandbox_token::issue_workspace_supervisor(
        &data,
        &folder,
        &external_id,
        resume,
        args.harness,
        sandboxed,
    )
    .map_err(anyhow::Error::msg)?;
    let client = host.with_token(Some(token.clone()));
    let req = RegisterRequest {
        harness: args.harness,
        external_id,
        cwd: Some(folder.to_string_lossy().into_owned()),
        title: Some(format!(
            "{COORDINATOR} · {}",
            folder.file_name().unwrap_or_default().to_string_lossy()
        )),
        pid: Some(i64::from(std::process::id())),
        transcript_path: None,
        source: Some(if resume { "resume" } else { "startup" }.into()),
        role: Some(COORDINATOR.into()),
        parent: None,
        token: Some(token.clone()),
    };
    let result = async {
        let session: Session = client.post("/v1/sessions/register", &req).await?;
        let scheduler = Scheduler {
            client,
            config,
            folder,
            data: data.clone(),
            exe,
            program,
            lock,
            executor_record,
            session,
        };
        scheduler.serve(!resume, args.prompt.as_deref()).await
    }
    .await;
    let _ = std::fs::remove_file(sandbox_token::file(&data, &token));
    result
}

impl Scheduler {
    fn session_path(&self) -> String {
        format!("/v1/sessions/{}", self.session.id)
    }

    async fn serve(&self, fresh: bool, handover: Option<&str>) -> Result<()> {
        let path = self.session_path();
        let _: Conversation = self
            .client
            .post(
                &format!("{path}/conversations"),
                &OpenConversationRequest {
                    workspace: self.folder.to_string_lossy().into_owned(),
                    kind: "desktop".into(),
                    allow_unsandboxed: false,
                },
            )
            .await?;
        let _: () = self
            .client
            .post(&format!("{path}/conversations/reconcile"), &())
            .await?;
        if fresh {
            let text = handover
                .unwrap_or("Greet the user and review the workspace Board.")
                .to_string();
            let _: jgt_core::Message = self
                .client
                .post(&format!("{path}/native-submit"), &SendRequest { text })
                .await?;
        }
        let idle = Duration::from_secs(self.config.timeouts.listen_secs.clamp(10, 3500));
        let mut since = Instant::now();
        loop {
            let next = self
                .client
                .get::<Option<ConversationTurn>>(&format!("{path}/conversations/next"))
                .await;
            match next {
                Ok(Some(turn)) => {
                    settle_executor(&self.executor_record).await?;
                    self.dispatch(&turn, fresh).await;
                    since = Instant::now();
                    sleep(Duration::from_millis(100)).await;
                }
                Ok(None) if since.elapsed() < idle => sleep(POLL).await,
                Ok(None) => {
                    if self.client.get::<bool>(&format!("{path}/conversations/terminal-attached")).await.unwrap_or(false) {
                        since = Instant::now();
                        sleep(POLL).await;
                        continue;
                    }
                    settle_executor(&self.executor_record).await?;
                    let _: Session = self
                        .client
                        .post(
                            &format!("{path}/end"),
                            &EndRequest {
                                reason: "asleep without messages".into(),
                                gone: false,
                            },
                        )
                        .await?;
                    return Ok(());
                }
                Err(jgt_core::ClientError::Status { status, .. })
                    if matches!(status.as_u16(), 403 | 404 | 410) =>
                {
                    return Ok(());
                }
                Err(error) => {
                    eprintln!("jg-team-dev: workspace queue unavailable ({error})");
                    sleep(POLL).await;
                }
            }
        }
    }

    async fn dispatch(&self, turn: &ConversationTurn, fresh: bool) {
        let base = format!(
            "{}/conversations/{}",
            self.session_path(),
            turn.conversation_id
        );
        let path = format!("{base}/turns/{}", turn.id);
        let result: Result<ConversationTurn, _> =
            self.client.post(&format!("{path}/claim"), &()).await;
        if result.is_ok() {
            self.set_state(SessionStatus::Active).await;
            let result = self.execute(turn, fresh, &base, &path).await;
            if let Err(error) = result {
                eprintln!("jg-team-dev: turn {} interrupted ({error})", turn.id);
            }
        }
        loop {
            let result: Result<ConversationTurn, _> =
                self.client.post(&format!("{path}/interrupt"), &()).await;
            match result {
                Ok(_) => break,
                Err(jgt_core::ClientError::Status { status, .. })
                    if matches!(status.as_u16(), 403 | 404 | 409 | 410) =>
                {
                    break;
                }
                Err(_) => sleep(POLL).await,
            }
        }
        if result.is_ok() {
            self.set_state(SessionStatus::Idle).await;
        }
    }

    async fn set_state(&self, status: SessionStatus) {
        let _: Result<Session, _> = self
            .client
            .post(
                &format!("{}/state", self.session_path()),
                &StateRequest {
                    status,
                    last_reply: None,
                },
            )
            .await;
    }

    async fn execute(
        &self,
        turn: &ConversationTurn,
        fresh: bool,
        base: &str,
        path: &str,
    ) -> Result<()> {
        let conversation: Conversation = self.client.get(base).await?;
        let input: SendRequest = self.client.get(&format!("{path}/input")).await?;
        let grant: Grant = self.client.post(&format!("{path}/executor"), &()).await?;
        let terminal = conversation.kind == "terminal";
        let inherited = self.legacy_thread(terminal, fresh);
        let thread = conversation.harness_thread.or(inherited);
        let (thread, resume) = self.prepare_thread(path, terminal, thread).await?;
        let prompt = if resume {
            input.text
        } else {
            let context = crate::codex_coordinator::first_prompt(
                &team::files_dir_in(&self.data),
                &self.exe,
                None,
            )?;
            format!("{context}\n\n---\n\n{}", input.text)
        };
        let outcome = self
            .run_executor(
                turn,
                path,
                &grant.token,
                terminal,
                thread.as_deref(),
                resume,
                &prompt,
            )
            .await?;
        if let Some(thread) = &outcome.conversation {
            save_thread(&self.client, path, thread).await?;
        }
        let settings = self.config.team.for_skill(COORDINATOR, &self.folder);
        let _: Result<Session, _> = self
            .client
            .patch(
                &format!("{}?source=agent", self.session_path()),
                &PatchSessionRequest {
                    model: Some(settings.model.clone()),
                    effort: Some(settings.effort.clone()),
                    tokens_in: outcome.tokens_in,
                    tokens_out: outcome.tokens_out,
                    ..Default::default()
                },
            )
            .await;
        let endpoint = if outcome.ok { "reply" } else { "failure" };
        let text = if terminal && !outcome.ok {
            "The Coordinator turn failed.".into()
        } else if outcome.text.trim().is_empty() {
            "The Coordinator returned no message.".into()
        } else {
            outcome.text
        };
        let _: ConversationTurn = self
            .client
            .post(&format!("{path}/{endpoint}"), &SendRequest { text })
            .await?;
        if outcome.ok && self.session.harness != Harness::Codex {
            self.queue_reset_notice(base, terminal, thread.as_deref(), outcome.tokens_in)
                .await;
        }
        Ok(())
    }

    async fn queue_reset_notice(&self, base: &str, terminal: bool, thread: Option<&str>, reported_tokens: Option<i64>) {
        let Some(limit) = self
            .config
            .team
            .for_skill(COORDINATOR, &self.folder)
            .reset_window
        else {
            return;
        };
        let measured = match self.session.harness {
            Harness::ClaudeCode => thread
                .and_then(|thread| {
                    sandbox::claude_executor_transcript(
                        &self.data,
                        &self.folder,
                        thread,
                        terminal,
                        self.session.sandbox_project.is_some(),
                    )
                })
                .and_then(|path| auto_reset::context_tokens(&path)),
            _ => reported_tokens.and_then(|tokens| u64::try_from(tokens).ok()),
        };
        let Some(tokens) = auto_reset::over_limit(measured, Some(limit)) else {
            return;
        };
        let marker = auto_reset::marker_path(&self.session.id);
        let workspace = jgt_core::client::encode_query(&self.folder.to_string_lossy());
        let Ok(tasks) = self
            .client
            .get::<TasksResponse>(&format!("/v1/tasks?workspace={workspace}"))
            .await
        else {
            return;
        };
        let Ok(sessions) = self
            .client
            .get::<SessionsResponse>("/v1/sessions?archived=true")
            .await
        else {
            return;
        };
        let blockers =
            auto_reset::safe_point_blockers(&self.session.id, &tasks.tasks, &sessions.sessions);
        let notice = if blockers.is_empty() {
            auto_reset::Notice::Safe
        } else {
            auto_reset::Notice::Blocked
        };
        if auto_reset::should_notify(auto_reset::read_marker(&marker), notice)
            && auto_reset::write_marker(&marker, notice).is_ok()
        {
            let text =
                auto_reset::notice_text(tokens, limit, &blockers, &self.exe.to_string_lossy());
            if terminal {
                let _: Result<ConversationTurn, _> = self.client.post(&format!("{base}/messages"), &SendRequest { text }).await;
            } else {
                let _: Result<jgt_core::Message, _> = self.client.post(&format!("{}/native-submit", self.session_path()), &SendRequest { text }).await;
            }
        }
    }

    async fn prepare_thread(
        &self,
        path: &str,
        terminal: bool,
        existing: Option<String>,
    ) -> Result<(Option<String>, bool)> {
        if self.session.harness == Harness::Codex {
            let resume = existing.is_some();
            return Ok((existing, resume));
        }
        let thread = match existing {
            Some(thread) => thread,
            None if !terminal => self.session.external_id.clone(),
            None => crate::workers::new_uuid()?,
        };
        let resume = sandbox::claude_executor_transcript(
            &self.data,
            &self.folder,
            &thread,
            terminal,
            self.session.sandbox_project.is_some(),
        )
        .is_some();
        save_thread(&self.client, path, &thread).await?;
        Ok((Some(thread), resume))
    }

    fn legacy_thread(&self, terminal: bool, fresh: bool) -> Option<String> {
        if terminal || fresh {
            return None;
        }
        match self.session.harness {
            Harness::Codex => {
                crate::codex_coordinator::read_thread(&self.folder, &self.session.external_id)
            }
            Harness::ClaudeCode
                if self.session.sandbox_project.is_some()
                    || self.session.transcript_path.is_some() =>
            {
                Some(self.session.external_id.clone())
            }
            _ => None,
        }
    }

    async fn run_executor(
        &self,
        turn: &ConversationTurn,
        path: &str,
        token: &str,
        terminal: bool,
        thread: Option<&str>,
        resume: bool,
        prompt: &str,
    ) -> Result<Outcome> {
        let settings = self.config.team.for_skill(COORDINATOR, &self.folder);
        let args = match self.session.harness {
            Harness::ClaudeCode => {
                let id = thread.context("Claude Code conversation id is missing")?;
                let mut args = claude_args(resume, id, prompt);
                args.extend(team::coordinator_args(
                    &team::files_dir_in(&self.data),
                    &self.folder,
                    &self.config,
                ));
                args
            }
            Harness::Codex => jgt_core::harness::codex::coordinator_executor_turn_args(
                &self.exe,
                &settings,
                &self.session.external_id,
                thread,
                prompt,
            ),
            _ => bail!("unsupported Coordinator harness"),
        };
        let plan = LaunchPlan {
            program: self.program.clone(),
            args,
            cwd: Some(self.folder.clone()),
            path_prepend: None,
            wait: true,
            log: None,
            env: vec![
                (team::ROLE_ENV.into(), COORDINATOR.into()),
                (
                    team::HARNESS_ENV.into(),
                    self.session.harness.as_str().into(),
                ),
                (team::SESSION_ENV.into(), self.session.external_id.clone()),
                ("JGT_EXECUTOR_SESSION".into(), self.session.id.clone()),
                (
                    "JGT_EXECUTOR_CONVERSATION".into(),
                    turn.conversation_id.clone(),
                ),
                ("JGT_EXECUTOR_TURN".into(), turn.id.to_string()),
            ],
            env_remove: vec![],
        };
        let credential =
            sandbox_token::launch(&self.data, token).context("executor launch expired")?;
        ensure!(
            credential.host == self.session.sandbox_project.is_none(),
            "executor origin disagrees with the Coordinator launch"
        );
        let result = if credential.host {
            self.run_host_executor(&plan, path, token).await
        } else {
            self.run_isolated_executor(&plan, path, token, terminal)
                .await
        };
        let _ = std::fs::remove_file(self.data.join("sandbox-bearers").join(&credential.id));
        let _ = std::fs::remove_file(sandbox_token::file(&self.data, token));
        let (status, stdout, stderr) = result?;
        let adapter = jgt_core::harness::adapter(self.session.harness)
            .context("Coordinator harness is unavailable")?;
        Ok(adapter.parse_result(
            &String::from_utf8_lossy(&stdout),
            &String::from_utf8_lossy(&stderr),
            status.success(),
        ))
    }

    async fn run_host_executor(
        &self,
        plan: &LaunchPlan,
        path: &str,
        token: &str,
    ) -> Result<(std::process::ExitStatus, Vec<u8>, Vec<u8>)> {
        let mut command = host_executor_command(plan, token, self.client.socket(), &self.data);
        command.process_group(0);
        let child = executor_stdio(&mut command)
            .spawn()
            .context("starting the host Coordinator executor")?;
        let pid = child
            .id()
            .map(i64::from)
            .context("host executor process identity is missing")?;
        self.run_process(child, pid, true, path).await
    }

    async fn run_isolated_executor(
        &self,
        plan: &LaunchPlan,
        path: &str,
        token: &str,
        terminal: bool,
    ) -> Result<(std::process::ExitStatus, Vec<u8>, Vec<u8>)> {
        let wrapped = sandbox::wrap_workspace_executor(
            plan,
            &self.config,
            &self.folder,
            &self.data,
            &self.exe,
            token,
            terminal,
        )
        .map_err(anyhow::Error::msg)?;
        let program = jgt_core::launch::which("bwrap").context("bubblewrap is unavailable")?;
        let fd = self.lock.as_raw_fd();
        let (reader, writer) = UnixStream::pair()?;
        reader.set_nonblocking(true)?;
        let info_fd = writer.as_raw_fd();
        let mut cmd = Command::new(program);
        let mut args = wrapped.args;
        let command = args
            .iter()
            .position(|arg| arg == "--")
            .context("executor command is missing")?
            + 1;
        args.splice(
            command..command,
            ["/bin/sh", "-c", START_GATE, "jg-workspace-executor"].map(std::ffi::OsString::from),
        );
        cmd.env_clear()
            .args([
                "--sync-fd",
                &fd.to_string(),
                "--info-fd",
                &info_fd.to_string(),
            ])
            .args(args);
        executor_stdio(&mut cmd);
        unsafe {
            cmd.pre_exec(move || {
                for fd in [fd, info_fd] {
                    if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let child = cmd
            .spawn()
            .context("starting the isolated Coordinator executor")?;
        drop(writer);
        let info = timeout(Duration::from_secs(10), read_process_info(reader)).await??;
        let pid = info["child-pid"]
            .as_i64()
            .filter(|pid| *pid > 0)
            .context("executor process identity is missing")?;
        self.run_process(child, pid, false, path).await
    }

    async fn run_process(
        &self,
        mut child: Child,
        pid: i64,
        process_group: bool,
        path: &str,
    ) -> Result<(std::process::ExitStatus, Vec<u8>, Vec<u8>)> {
        let start =
            jgt_core::procs::start_time(pid).context("executor exited before authorization")?;
        let record = serde_json::to_vec(&ExecutorProcess {
            pid,
            start,
            process_group,
            boot: Some(boot_id()?),
        })?;
        let temporary = self.executor_record.with_extension("pending");
        jgt_core::confined::write_private(&temporary, &record)?;
        std::fs::rename(temporary, &self.executor_record)?;
        let _: SendRequest = self.client.get(&format!("{path}/input")).await?;
        let _: ConversationTurn = self.client.post(&format!("{path}/ack"), &()).await?;
        let mut gate = child
            .stdin
            .take()
            .context("executor start gate is unavailable")?;
        gate.write_all(b"run\n").await?;
        drop(gate);
        let output = child.stdout.take().context("executor stdout unavailable")?;
        let stdout = if self.session.harness == Harness::Codex {
            tokio::spawn(read_codex_output(
                output,
                self.client.clone(),
                path.to_string(),
            ))
        } else {
            tokio::spawn(read_output(output))
        };
        let stderr = tokio::spawn(read_output(
            child.stderr.take().context("executor stderr unavailable")?,
        ));
        let stopped = if process_group {
            let exited = tokio::select! {
                _ = wait_for_host_exit(pid, start) => true,
                _ = self.wait_for_lease_loss(path) => false,
            };
            if jgt_core::procs::start_time(pid) == Some(start) {
                jgt_core::procs::kill(pid);
            }
            let status = child.wait().await?;
            exited.then_some(status)
        } else {
            tokio::select! {
                status = child.wait() => Some(status?),
                _ = self.wait_for_lease_loss(path) => {
                    let _ = child.kill().await;
                    None
                }
            }
        };
        settle_executor(&self.executor_record).await?;
        let Some(status) = stopped else {
            stdout.abort();
            stderr.abort();
            bail!("the hub no longer recognizes the running turn");
        };
        Ok((status, stdout.await??, stderr.await??))
    }
    async fn wait_for_lease_loss(&self, path: &str) {
        loop {
            sleep(POLL).await;
            if self
                .client
                .get::<SendRequest>(&format!("{path}/input"))
                .await
                .is_err()
            {
                return;
            }
        }
    }
}

async fn wait_for_host_exit(pid: i64, start: i64) {
    while jgt_core::procs::is_alive(pid, Some(start)) {
        sleep(Duration::from_millis(100)).await;
    }
}

fn host_executor_command(plan: &LaunchPlan, token: &str, socket: &Path, data: &Path) -> Command {
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", START_GATE, "jg-workspace-executor"])
        .arg(&plan.program)
        .args(&plan.args)
        .envs(plan.env.iter().map(|(key, value)| (key, value)));
    if let Some(folder) = &plan.cwd {
        command.current_dir(folder);
    }
    for key in [
        sandbox_token::ENV,
        sandbox_token::HOST_ENV,
        sandbox_token::MOUNT_ENV,
        sandbox_token::WORKER_ENV,
        sandbox_token::RESUME_ENV,
        sandbox::FORCED_PROJECT_ENV,
        team::PARENT_ENV,
        team::TASK_ENV,
    ] {
        command.env_remove(key);
    }
    command
        .env(sandbox_token::EXECUTOR_ENV, token)
        .env("JGT_SOCKET", socket)
        .env("JGT_DATA_DIR", data)
        .env("JGT_TEAM_FILES_DIR", team::files_dir_in(data));
    command
}

fn executor_stdio(command: &mut Command) -> &mut Command {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
}

#[derive(serde::Deserialize)]
struct Grant {
    token: String,
}

async fn read_process_info(reader: UnixStream) -> Result<serde_json::Value> {
    let mut reader = tokio::net::UnixStream::from_std(reader)?;
    let mut info = Vec::new();
    let mut chunk = [0; 256];
    loop {
        let n = reader.read(&mut chunk).await?;
        ensure!(
            n > 0 && info.len() < 4096,
            "executor process identity is unavailable"
        );
        info.extend_from_slice(&chunk[..n]);
        if let Ok(info) = serde_json::from_slice(&info) {
            return Ok(info);
        }
    }
}

async fn save_thread(client: &HubClient, path: &str, thread: &str) -> Result<()> {
    let _: Conversation = client
        .post(
            &format!("{path}/memory"),
            &ConversationMemoryRequest {
                harness_thread: Some(thread.into()),
            },
        )
        .await?;
    Ok(())
}

async fn read_codex_output(
    stdout: tokio::process::ChildStdout,
    client: HubClient,
    path: String,
) -> std::io::Result<Vec<u8>> {
    let mut stdout = BufReader::new(stdout);
    let mut output = Vec::new();
    let mut recorded = false;
    loop {
        let offset = output.len();
        if stdout.read_until(b'\n', &mut output).await? == 0 {
            return Ok(output);
        }
        if !recorded
            && let Ok(event) = serde_json::from_slice::<serde_json::Value>(&output[offset..])
            && event["type"] == "thread.started"
            && let Some(thread) = event["thread_id"].as_str()
        {
            recorded = save_thread(&client, &path, thread).await.is_ok();
        }
    }
}

async fn read_output(mut stream: impl tokio::io::AsyncRead + Unpin) -> std::io::Result<Vec<u8>> {
    let mut output = Vec::new();
    stream.read_to_end(&mut output).await?;
    Ok(output)
}

fn claude_args(resume: bool, thread: &str, prompt: &str) -> Vec<String> {
    vec![
        "-p".into(),
        prompt.into(),
        if resume {
            "--resume".into()
        } else {
            "--session-id".into()
        },
        thread.into(),
        "--output-format".into(),
        "json".into(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_resume_uses_the_addressed_conversation_thread() {
        let desktop = claude_args(false, "desktop-thread", "desktop prompt");
        let terminal = claude_args(false, "terminal-thread", "terminal prompt");
        assert!(
            desktop
                .windows(2)
                .any(|args| args == ["--session-id", "desktop-thread"])
        );
        assert!(
            terminal
                .windows(2)
                .any(|args| args == ["--session-id", "terminal-thread"])
        );
        let resumed = claude_args(true, "terminal-thread", "later");
        assert!(
            resumed
                .windows(2)
                .any(|args| args == ["--resume", "terminal-thread"])
        );
        assert!(!resumed.iter().any(|arg| arg == "desktop-thread"));
    }

    #[tokio::test]
    async fn harness_process_output_is_decoded_for_each_conversation() {
        for harness in [Harness::ClaudeCode, Harness::Codex] {
            for (thread, expected) in [("desktop-thread", "desktop reply"), ("terminal-thread", "terminal reply")] {
                let output = match harness {
                    Harness::ClaudeCode => serde_json::json!({"is_error": false, "result": expected}).to_string(),
                    _ => format!("{}\n{}\n{}", serde_json::json!({"type": "thread.started", "thread_id": thread}), serde_json::json!({"type": "item.completed", "item": {"type": "agent_message", "text": expected}}), serde_json::json!({"type": "turn.completed"})),
                };
                let plan = LaunchPlan {
                    program: "/bin/sh".into(),
                    args: vec!["-c".into(), "printf '%s' \"$1\"".into(), "fixture".into(), output],
                    cwd: Some("/tmp".into()),
                    path_prepend: None,
                    wait: true,
                    log: None,
                    env: vec![],
                    env_remove: vec![],
                };
                let mut command = host_executor_command(&plan, "fixture", Path::new("/tmp/host.sock"), Path::new("/tmp"));
                let mut child = executor_stdio(&mut command).spawn().unwrap();
                child.stdin.take().unwrap().write_all(b"run\n").await.unwrap();
                let result = child.wait_with_output().await.unwrap();
                let adapter = jgt_core::harness::adapter(harness).unwrap();
                let outcome = adapter.parse_result(&String::from_utf8(result.stdout).unwrap(), "", result.status.success());
                assert!(outcome.ok);
                assert_eq!(outcome.text, expected);
                if harness == Harness::Codex {
                    assert_eq!(outcome.conversation.as_deref(), Some(thread));
                }
            }
        }
    }

    #[tokio::test]
    async fn default_harnesses_use_host_execution_with_only_the_turn_credential() {
        for harness in [Harness::ClaudeCode, Harness::Codex] {
            let config = Config::default();
            let settings = config.team.for_skill(COORDINATOR, Path::new("/tmp"));
            let harness_args = match harness {
                Harness::ClaudeCode => claude_args(true, "thread", "prompt"),
                _ => jgt_core::harness::codex::coordinator_executor_turn_args(
                    Path::new("/bin/jg-team-dev"),
                    &settings,
                    "owner",
                    Some("thread"),
                    "prompt",
                ),
            };
            let names = [
                sandbox_token::ENV,
                sandbox_token::HOST_ENV,
                sandbox_token::MOUNT_ENV,
                sandbox_token::WORKER_ENV,
            ];
            let mut args = vec![
                "-c".into(),
                "test -z \"${JGT_HOST_COORDINATOR+x}${JGT_SANDBOX_TOKEN+x}${JGT_SESSION_MOUNTED+x}${JGT_WORKER_LAUNCH+x}\" && test \"$JGT_EXECUTOR_CREDENTIAL\" = scoped-placeholder && test \"$JGT_SOCKET\" = /tmp/host.sock && printf '%s' \"$1\"".into(),
                "harness".into(),
            ];
            args.extend(harness_args);
            let plan = LaunchPlan {
                program: "/bin/sh".into(),
                args,
                cwd: Some("/tmp".into()),
                path_prepend: None,
                wait: true,
                log: None,
                env: names
                    .into_iter()
                    .map(|name| (name.into(), "parent-placeholder".into()))
                    .collect(),
                env_remove: vec![],
            };
            let mut command = host_executor_command(
                &plan,
                "scoped-placeholder",
                Path::new("/tmp/host.sock"),
                Path::new("/tmp"),
            );
            let mut child = executor_stdio(&mut command).spawn().unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(b"run\n")
                .await
                .unwrap();
            let output = child.wait_with_output().await.unwrap();
            assert!(output.status.success());
            let first = if harness == Harness::ClaudeCode {
                b"-p".as_slice()
            } else {
                b"exec".as_slice()
            };
            assert_eq!(output.stdout, first);
        }
    }

    #[tokio::test]
    async fn replacement_terminates_a_recorded_default_process_group() {
        let temp = std::env::temp_dir().join(crate::workers::new_uuid().unwrap());
        std::fs::create_dir(&temp).unwrap();
        let record = temp.join("executor");
        let mut child = Command::new("/bin/sleep")
            .arg("30")
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = i64::from(child.id().unwrap());
        let start = jgt_core::procs::start_time(pid).unwrap();
        let process = ExecutorProcess {
            pid,
            start,
            process_group: true,
            boot: Some(boot_id().unwrap()),
        };
        std::fs::write(&record, serde_json::to_vec(&process).unwrap()).unwrap();
        terminate_previous_host_executor(&record).unwrap();
        assert!(
            !timeout(Duration::from_secs(2), child.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
        settle_executor(&record).await.unwrap();
        std::fs::remove_dir(temp).unwrap();
    }

    #[tokio::test]
    async fn replacement_waits_for_the_previous_executor_identity() {
        let temp = std::env::temp_dir().join(crate::workers::new_uuid().unwrap());
        std::fs::create_dir(&temp).unwrap();
        let record = temp.join("executor");
        let mut child = Command::new("/bin/sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = i64::from(child.id().unwrap());
        let start = jgt_core::procs::start_time(pid).unwrap();
        std::fs::write(
            &record,
            serde_json::to_vec(&ExecutorProcess {
                pid,
                start,
                process_group: false,
                boot: None,
            })
            .unwrap(),
        )
        .unwrap();
        assert!(
            timeout(Duration::from_millis(20), settle_executor(&record))
                .await
                .is_err()
        );
        child.kill().await.unwrap();
        settle_executor(&record).await.unwrap();
        assert!(!record.exists());
        std::fs::remove_dir(temp).unwrap();
    }
}
