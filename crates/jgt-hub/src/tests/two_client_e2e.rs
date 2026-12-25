use super::*;
use crate::routes;
use jgt_core::{HubClient, api::SendRequest};
use std::{
    fs::{self, File},
    io::{Read, Write},
    os::{fd::FromRawFd, unix::fs::PermissionsExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Instant,
};

struct Processes {
    terminal: Child,
    hub: SharedHub,
    data: PathBuf,
}

impl Drop for Processes {
    fn drop(&mut self) {
        let _ = self.terminal.kill();
        let _ = self.terminal.wait();
        if let Ok(entries) = fs::read_dir(self.data.join("workspace-schedulers")) {
            for entry in entries.flatten() {
                if entry.path().extension().is_some_and(|ext| ext == "executor") {
                    if let Ok(bytes) = fs::read(entry.path()) {
                        if let Ok(record) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                            if let (Some(pid), Some(start)) = (record["pid"].as_i64(), record["start"].as_i64()) {
                                if jgt_core::procs::start_time(pid) == Some(start) {
                                    unsafe { libc::kill(-(pid as i32), libc::SIGKILL); }
                                }
                            }
                        }
                    }
                }
            }
        }
        if let Ok(sessions) = self.hub.db.sessions(false) {
            for pid in sessions.into_iter().filter(|s| s.is_coordinator()).filter_map(|s| s.pid) {
                unsafe { libc::kill(pid as i32, libc::SIGTERM); }
            }
        }
        let _ = fs::remove_dir_all(&self.data);
    }
}

fn cli() -> PathBuf {
    static CLI: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    CLI.get_or_init(|| {
        let test = std::env::current_exe().unwrap();
        let profile = test.ancestors().find(|p| p.ends_with("debug") || p.ends_with("release")).unwrap();
        let mut command = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
        command.args(["build", "-p", "jgt-cli", "--bin", "jg-team-dev"]);
        if profile.file_name().is_some_and(|name| name == "release") {
            command.arg("--release");
        }
        assert!(command.status().unwrap().success(), "building the CLI fixture failed");
        let binary = profile.join("jg-team-dev");
        assert!(binary.is_file(), "CLI binary missing at {}", binary.display());
        binary
    }).clone()
}

fn pty() -> (File, File) {
    let mut master = -1;
    let mut slave = -1;
    let size = libc::winsize { ws_row: 24, ws_col: 100, ws_xpixel: 0, ws_ypixel: 0 };
    assert_eq!(unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null(), &size) }, 0);
    unsafe {
        libc::fcntl(master, libc::F_SETFL, libc::O_NONBLOCK);
        (File::from_raw_fd(master), File::from_raw_fd(slave))
    }
}

async fn until(mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(25);
    while !predicate() {
        assert!(Instant::now() < deadline, "timed out waiting for fixture");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn drain(terminal: &mut File, output: &mut String) {
    let mut bytes = [0; 8192];
    while let Ok(n) = terminal.read(&mut bytes) {
        if n == 0 { break; }
        output.push_str(&String::from_utf8_lossy(&bytes[..n]));
    }
}

fn write_harness(path: &Path) {
    fs::write(path, r##"#!/bin/sh
kind=desktop
case "$JGT_EXECUTOR_CONVERSATION" in desktop:*) ;; *) kind=terminal ;; esac
label=greeting
thread=
next=
resume=no
for arg in "$@"; do
    if [ "$next" = thread ]; then thread=$arg; next=; fi
    case "$arg" in
        --session-id) next=thread ;;
        --resume) next=thread; resume=yes ;;
        resume) resume=yes ;;
        *terminal-one*) label=terminal-one ;;
        *terminal-two*) label=terminal-two ;;
        *desktop-one*) label=desktop-one ;;
        *desktop-two*) label=desktop-two ;;
        desktop-thread|terminal-thread) thread=$arg ;;
    esac
done
if [ "$JGT_HARNESS" = codex ] && [ -z "$thread" ]; then thread="$kind-thread"; fi
printf '%s %s %s %s\n' "$kind" "$label" "$thread" "$resume" >> "$JGT_DATA_DIR/invocations"
if [ "$label" = terminal-one ]; then
    touch "$JGT_DATA_DIR/terminal-started"
    while [ ! -f "$JGT_DATA_DIR/release" ]; do sleep 0.05; done
fi
if [ "$JGT_HARNESS" = codex ]; then
    printf '{"type":"thread.started","thread_id":"%s"}\n' "$thread"
    printf '{"type":"item.completed","item":{"type":"agent_message","text":"reply-%s"}}\n' "$label"
    printf '{"type":"turn.completed"}\n'
else
    mkdir -p "$HOME/.claude/projects/fixture"
    touch "$HOME/.claude/projects/fixture/$thread.jsonl"
    printf '{"is_error":false,"result":"reply-%s"}\n' "$label"
fi
"##).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn harness_fixture_outputs_json_and_invocations_on_separate_lines() {
    let (_hub, data) = token_test_hub("two-client-fixture");
    let fixture = data.join("harness");
    write_harness(&fixture);
    for (harness, expected_lines) in [("codex", 3), ("claude-code", 1)] {
        let output = Command::new(&fixture)
            .args(["--session-id", "desktop-thread", "desktop-one"])
            .env("JGT_EXECUTOR_CONVERSATION", "desktop:test")
            .env("JGT_HARNESS", harness)
            .env("JGT_DATA_DIR", &data)
            .env("HOME", &data)
            .output().unwrap();
        assert!(output.status.success());
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.ends_with('\n'));
        let lines: Vec<_> = stdout.lines().collect();
        assert_eq!(lines.len(), expected_lines);
        for line in lines {
            serde_json::from_str::<serde_json::Value>(line).unwrap();
        }
    }
    let log = fs::read_to_string(data.join("invocations")).unwrap();
    assert!(log.ends_with('\n'));
    assert_eq!(log.lines().collect::<Vec<_>>(), ["desktop desktop-one desktop-thread no"; 2]);
    fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn terminal_and_desktop_share_a_serial_scheduler_with_separate_memory() {
    let cli = cli();
    for harness in ["claude-code", "codex"] {
        exercise(&cli, harness).await;
    }
}

async fn exercise(cli: &Path, harness: &str) {
    let (hub, data) = token_test_hub("two-client-e2e");
    let project = data.join("project");
    let home = data.join("home");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir_all(&home).unwrap();
    let fixture = data.join("harness");
    write_harness(&fixture);
    let mut config = Config::default();
    config.notifications.enabled = false;
    config.commands.claude = Some(fixture.to_string_lossy().into_owned());
    config.commands.codex = Some(fixture.to_string_lossy().into_owned());
    config.team.skills.entry("coordinator".into()).or_default().harness = Some(harness.into());
    save_test_config(&hub, config);
    jgt_core::registry::enable_independent_only(&data).unwrap();
    jgt_core::registry::register_terminal_workspace(&data, &project).unwrap();
    let socket = data.join("host.sock");
    let server = serve_hub(routes::router(hub.clone()), &socket).await;
    let client = HubClient::new(socket.clone());
    let (mut master, slave) = pty();
    let terminal = Command::new(cli)
        .arg("chat")
        .current_dir(&project)
        .env_clear()
        .env("HOME", &home)
        .env("PATH", "/usr/bin:/bin")
        .env("JGT_DATA_DIR", &data)
        .env("JGT_CONFIG_DIR", &data)
        .env("JGT_SOCKET", &socket)
        .stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::from(slave))
        .spawn().unwrap();
    let _processes = Processes { terminal, hub: hub.clone(), data: data.clone() };
    let mut output = String::new();
    until(|| { drain(&mut master, &mut output); output.contains("NORMAL") }).await;
    master.write_all(b"s").unwrap();
    until(|| { drain(&mut master, &mut output); output.contains("Auto-merge PR") }).await;
    master.write_all(&vec![b'j'; jgt_core::config::roles().count()]).unwrap();
    master.write_all(b"\r").unwrap();
    let settings = data.join("config.toml");
    until(|| Config::try_load_from(&settings).unwrap().git.auto_merge_pr && hub.config().git.auto_merge_pr).await;
    master.write_all(b" ").unwrap();
    until(|| !Config::try_load_from(&settings).unwrap().git.auto_merge_pr && !hub.config().git.auto_merge_pr).await;
    master.write_all(b"c").unwrap();
    let session = hub.db.sessions(false).unwrap().into_iter().find(|s| s.is_coordinator()).unwrap();
    let desktop_id = format!("desktop:{}", session.id);
    let terminal_conversation = hub.db.open_conversation(project.to_str().unwrap(), &session.id, "terminal").unwrap();
    until(|| fs::read_to_string(data.join("invocations")).unwrap_or_default().contains("greeting")).await;
    master.write_all(b"i").unwrap();
    until(|| { drain(&mut master, &mut output); output.contains("INSERT") }).await;
    master.write_all(b"terminal-one\r").unwrap();
    until(|| data.join("terminal-started").exists()).await;
    let _: jgt_core::Message = client.post(&format!("/v1/sessions/{}/send", session.id), &SendRequest { text: "desktop-one".into() }).await.unwrap();
    let turns = hub.db.conversation_turns(&desktop_id).unwrap();
    assert!(turns.iter().any(|turn| turn.status == "queued"));
    assert!(!fs::read_to_string(data.join("invocations")).unwrap().contains("desktop-one"));
    fs::write(data.join("release"), "release").unwrap();
    until(|| { drain(&mut master, &mut output); output.contains("reply-terminal-one") }).await;
    until(|| fs::read_to_string(data.join("invocations")).unwrap_or_default().contains("desktop-one")).await;
    master.write_all(b"terminal-two\r").unwrap();
    let _: jgt_core::Message = client.post(&format!("/v1/sessions/{}/send", session.id), &SendRequest { text: "desktop-two".into() }).await.unwrap();
    until(|| { drain(&mut master, &mut output); output.contains("reply-terminal-two") }).await;
    until(|| hub.db.messages(&session.id, None, 200).unwrap().iter().any(|message| message.body == "reply-desktop-two")).await;
    let terminal_history = hub.db.terminal_messages(&terminal_conversation.id, None, 200).unwrap();
    let desktop_history = hub.db.messages(&session.id, None, 200).unwrap();
    let terminal_text = serde_json::to_string(&terminal_history).unwrap();
    let desktop_text = serde_json::to_string(&desktop_history).unwrap();
    assert!(terminal_text.contains("reply-terminal-one") && terminal_text.contains("reply-terminal-two"));
    assert!(!terminal_text.contains("desktop-one") && !output.contains("reply-desktop-one"));
    assert!(desktop_text.contains("reply-desktop-one") && desktop_text.contains("reply-desktop-two") && !desktop_text.contains("terminal-one"));
    let terminal_memory = hub.db.conversation(&terminal_conversation.id).unwrap().unwrap();
    let desktop_memory = hub.db.conversation(&desktop_id).unwrap().unwrap();
    assert_ne!(terminal_memory.harness_thread, desktop_memory.harness_thread);
    let log = fs::read_to_string(data.join("invocations")).unwrap();
    for (kind, label, memory) in [("terminal", "terminal-two", terminal_memory.harness_thread), ("desktop", "desktop-two", desktop_memory.harness_thread)] {
        let expected = format!("{kind} {label} {} yes", memory.unwrap());
        assert!(log.lines().any(|line| line == expected), "{log}");
    }
    master.write_all(b"/exit\r").unwrap();
    server.abort();
}
