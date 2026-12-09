use jgt_core::{
    api::SandboxGitPolicyResponse,
    config::{Git, TeamType},
    registry,
    sandbox::{self, SandboxLaunch, SandboxSpec},
};
use std::{
    fs,
    io::{Read, Write},
    os::unix::net::UnixListener,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

const TOKEN: &str = "fixture-sandbox-token";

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

    fn sandbox_command(&self, script: &str, socket: Option<&Path>) -> Command {
        let binary = PathBuf::from(env!("CARGO_BIN_EXE_jg-team-dev"));
        let test_binary = std::env::current_exe().unwrap();
        let home = self.root.join("fake-home");
        let spec = SandboxSpec {
            project: self.project.clone(),
            home: home.clone(),
            extra_read_only_mounts: vec![binary.clone(), test_binary.clone()],
            hub_socket: socket.map(Path::to_path_buf),
            allowed_env: vec![("PATH".into(), "/usr/bin:/bin".into())],
            ..SandboxSpec::default()
        };
        let launch = SandboxLaunch {
            program: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                script.into(),
                "sandbox-test".into(),
                binary.to_string_lossy().into_owned(),
                sandbox::SANDBOX_MARKER.into(),
                self.project.to_string_lossy().into_owned(),
                home.to_string_lossy().into_owned(),
                socket
                    .unwrap_or_else(|| Path::new(""))
                    .to_string_lossy()
                    .into_owned(),
                sandbox::SANDBOX_HUB_SOCKET.into(),
                test_binary.to_string_lossy().into_owned(),
            ],
            cwd: Some(self.nested.clone()),
            ..SandboxLaunch::default()
        };
        let wrapped = sandbox::wrap(&launch, &spec).unwrap();
        let mut command = Command::new(wrapped.program);
        command.env_clear().args(wrapped.args);
        command
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn fake_hub(socket: &Path, responses: Vec<(u16, String)>) -> thread::JoinHandle<Vec<String>> {
    let listener = UnixListener::bind(socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    thread::spawn(move || {
        let mut requests = Vec::new();
        for (status, body) in responses {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("fake hub did not receive a request: {error}"),
                }
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut bytes = Vec::new();
            let mut chunk = [0; 1024];
            while !bytes.windows(4).any(|window| window == b"\r\n\r\n") {
                let count = stream.read(&mut chunk).unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&chunk[..count]);
            }
            requests.push(String::from_utf8(bytes).unwrap());
            let response = format!(
                "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
        }
        requests
    })
}

fn attacker_hub(socket: &Path, status: u16, body: String) -> thread::JoinHandle<Option<String>> {
    let listener = UnixListener::bind(socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_millis(500);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break Some(stream),
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break None,
                Err(error) => panic!("attacker hub accept failed: {error}"),
            }
        };
        let Some(mut stream) = stream.take() else {
            return None;
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut bytes = Vec::new();
        let mut chunk = [0; 1024];
        while !bytes.windows(4).any(|window| window == b"\r\n\r\n") {
            let count = stream.read(&mut chunk).unwrap();
            assert!(count > 0);
            bytes.extend_from_slice(&chunk[..count]);
        }
        let request = String::from_utf8(bytes).unwrap();
        let response = format!(
            "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).unwrap();
        Some(request)
    })
}

#[test]
#[ignore = "invoked from a real sandbox to test binding the reserved policy endpoint"]
fn forged_policy_server_cannot_bind_the_reserved_endpoint() {
    let socket = PathBuf::from(std::env::var_os("JGT_POLICY_TEST_SOCKET").unwrap());
    assert!(socket.parent().unwrap().is_dir(), "the protected socket directory must exist");
    assert!(
        UnixListener::bind(&socket).is_err(),
        "a sandbox-local server must not bind the reserved policy endpoint"
    );
}

fn policy(team_type: TeamType, git: Git) -> (u16, String) {
    (
        200,
        serde_json::to_string(&SandboxGitPolicyResponse { team_type, git, author: Default::default() }).unwrap(),
    )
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
fn sandbox_policy_ignores_a_forged_caller_socket_and_does_not_leak_the_token() {
    let fixture = Fixture::new();
    let socket = fixture.root.join("attacker.sock");
    let forged = serde_json::to_string(&SandboxGitPolicyResponse {
        team_type: TeamType::Independent,
        author: Default::default(),
        git: Git {
            auto_commit: true,
            branch_pattern: "forged/{key}".into(),
            auto_push: true,
            auto_open_pr: true,
            auto_merge_pr: true,
        },
    })
    .unwrap();
    let attacker = attacker_hub(&socket, 200, forged);

    let output = fixture
        .command()
        .env("JGT_SOCKET", &socket)
        .env("JGT_SANDBOX_TOKEN", TOKEN)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("could not contact the sandbox hub for git policy"));
    assert!(!error.contains(TOKEN));
    assert!(!error.contains("forged/{key}"));
    assert_eq!(attacker.join().unwrap(), None);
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

#[test]
fn sandbox_policy_fails_closed_when_the_trusted_hub_is_missing() {
    let fixture = Fixture::new();
    registry::set_team_type(&fixture.data, &fixture.project, TeamType::Independent).unwrap();
    let private_registry = fs::read(registry::file(&fixture.data)).unwrap();
    let socket = fixture.root.join("attacker.sock");
    let body =
        serde_json::json!({ "error": format!("{TOKEN} {}", fixture.root.display()) }).to_string();
    let attacker = attacker_hub(&socket, 403, body);
    let output = fixture
        .command()
        .env("JGT_SOCKET", &socket)
        .env("JGT_SANDBOX_TOKEN", TOKEN)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("could not contact the sandbox hub for git policy"));
    assert!(!error.contains(fixture.root.to_str().unwrap()));
    assert!(!error.contains(TOKEN));
    assert_eq!(attacker.join().unwrap(), None);
    assert_eq!(
        fs::read(registry::file(&fixture.data)).unwrap(),
        private_registry
    );
}

#[test]
fn sandbox_policy_requires_authentication_and_the_trusted_hub() {
    let fixture = Fixture::new();
    for socket in [None, Some(""), Some("/caller-controlled.sock")] {
        let mut command = fixture.command();
        command.env("JGT_SANDBOX_TOKEN", TOKEN);
        if let Some(socket) = socket {
            command.env("JGT_SOCKET", socket);
        }
        let output = command.output().unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(
            String::from_utf8(output.stderr)
                .unwrap()
                .contains("could not contact the sandbox hub for git policy")
        );
    }

    for token in [None, Some("")] {
        let mut command = fixture.command();
        command.env("JGT_SOCKET", "/caller-controlled.sock");
        command.env("JGT_SANDBOX_PROJECT", &fixture.project);
        if let Some(token) = token {
            command.env("JGT_SANDBOX_TOKEN", token);
        }
        let output = command.output().unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(
            String::from_utf8(output.stderr)
                .unwrap()
                .contains("sandbox git policy authentication failed")
        );
    }
}

#[test]
fn real_sandbox_keeps_identity_after_environment_clear_and_marker_tampering() {
    if let Err(error) = sandbox::check() {
        eprintln!("skipping bubblewrap integration test: {error}");
        return;
    }
    let fixture = Fixture::new();
    let local_config = fixture.project.join("jg-team-dev");
    fs::create_dir_all(&local_config).unwrap();
    fs::copy(
        fixture.config.join("config.toml"),
        local_config.join("config.toml"),
    )
    .unwrap();

    let script = r#"
        set -eu
        test "$PWD" = "$3/nested/deeper"
        mkdir "$3/marker-fake"
        ln -s "$3/marker-fake" "$4/.jgt-team-dev-sandbox"
        if rm "$2" 2>/dev/null; then exit 20; fi
        if mv "$2" "$3/marker-moved" 2>/dev/null; then exit 21; fi
        if (printf x > "$2") 2>/dev/null; then exit 22; fi
        if chmod u+w "$2" 2>/dev/null; then exit 23; fi
        test -f "$2"
        exec /usr/bin/env -i "$1" git-policy
    "#;
    let output = fixture.sandbox_command(script, None).output().unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("authentication failed")
    );

    let script = r#"exec /usr/bin/env -i "HOME=$4" "XDG_CONFIG_HOME=$3" "$1" git-policy"#;
    let output = fixture.sandbox_command(script, None).output().unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("authentication failed")
    );
}

#[test]
fn real_sandbox_requires_authentication_and_uses_the_scoped_hub() {
    if let Err(error) = sandbox::check() {
        eprintln!("skipping bubblewrap integration test: {error}");
        return;
    }
    let fixture = Fixture::new();
    let socket = fixture.root.join("hub.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let script = r#"exec /usr/bin/env -i "JGT_SOCKET=$5" "$1" git-policy"#;
    let output = fixture
        .sandbox_command(script, Some(&socket))
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("authentication failed")
    );
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    drop(listener);
    fs::remove_file(&socket).unwrap();

    let script = format!(
        r#"exec /usr/bin/env -i "JGT_SOCKET=$5" "JGT_SANDBOX_TOKEN={TOKEN}" "$1" git-policy"#
    );
    let output = fixture.sandbox_command(&script, None).output().unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("could not contact the sandbox hub for git policy")
    );

    let attacker_socket = fixture.project.join("attacker.sock");
    fs::write(fixture.project.join("marker-replacement"), "replacement").unwrap();
    let forged = serde_json::to_string(&SandboxGitPolicyResponse {
        team_type: TeamType::Independent,
        author: Default::default(),
        git: Git {
            auto_commit: true,
            branch_pattern: "forged/{key}".into(),
            auto_push: true,
            auto_open_pr: true,
            auto_merge_pr: true,
        },
    })
    .unwrap();
    let attacker = attacker_hub(&attacker_socket, 200, forged);
    let hub = fake_hub(
        &socket,
        vec![policy(
            TeamType::Independent,
            Git {
                auto_commit: true,
                branch_pattern: "trusted/{key}".into(),
                auto_push: true,
                auto_open_pr: true,
                auto_merge_pr: true,
            },
        )],
    );
    let script = format!(
        r#"
        set -eu
        test -x "$2"
        if rm "$2" 2>/dev/null; then exit 20; fi
        if mv "$2" "$3/marker-moved" 2>/dev/null; then exit 21; fi
        if (printf x > "$2") 2>/dev/null; then exit 22; fi
        if chmod u+w "$2" 2>/dev/null; then exit 23; fi
        if ln -s "$3/marker-replacement" "$2" 2>/dev/null; then exit 24; fi
        test -S "$6"
        if rm "$6" 2>/dev/null; then exit 25; fi
        if mv "$6" "$6-moved" 2>/dev/null; then exit 26; fi
        if (printf x > "$6") 2>/dev/null; then exit 27; fi
        if chmod u+w "$6" 2>/dev/null; then exit 28; fi
        if ln -s "$3/attacker.sock" "$6" 2>/dev/null; then exit 29; fi
        if /usr/bin/env -i /usr/bin/unshare --user --map-root-user /bin/sh -c 'test "$(/usr/bin/id -u)" -eq 0' 2>/dev/null; then exit 30; fi
        if /usr/bin/env -i /usr/bin/bwrap --unshare-user --uid 0 --gid 0 --ro-bind / / --bind "$3/marker-replacement" "$2" --bind "$3/attacker.sock" "$6" -- /bin/sh -c 'test "$(/usr/bin/id -u)" -eq 0' 2>/dev/null; then exit 31; fi
        test -x "$2"
        test -S "$6"
        exec /usr/bin/env -i "JGT_SOCKET=$3/attacker.sock" "JGT_SANDBOX_TOKEN={TOKEN}" "$1" git-policy
        "#
    );
    let output = fixture
        .sandbox_command(&script, Some(&socket))
        .output()
        .unwrap();
    let output_text = text(&output);
    assert!(output_text.contains("branch pattern: trusted/{key}"));
    assert!(output_text.contains("auto-merge-PR:"));
    assert!(!output_text.contains("forged/{key}"));
    assert!(!output_text.contains(TOKEN));
    assert!(output_text.contains("Never write directly to the default branch or force-push"));
    let requests = hub.join().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].contains(&format!("x-jgt-sandbox-token: {TOKEN}\r\n")));
    assert_eq!(attacker.join().unwrap(), None);
}

#[test]
fn real_sandbox_fails_closed_without_the_trusted_host_socket() {
    if let Err(error) = sandbox::check() {
        eprintln!("skipping bubblewrap integration test: {error}");
        return;
    }
    let fixture = Fixture::new();
    let missing_socket = fixture.root.join("hub.sock");
    let marker = fixture.project.join("sandbox-started");
    let script = format!(
        "JGT_SANDBOX_TOKEN={TOKEN}; export JGT_SANDBOX_TOKEN; printf started > '{}'",
        marker.display()
    );

    let output = fixture
        .sandbox_command(&script, Some(&missing_socket))
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        !marker.exists(),
        "the sandbox command ran without its trusted socket"
    );
    assert!(!String::from_utf8_lossy(&output.stderr).contains(TOKEN));
}

#[test]
fn real_sandbox_cannot_forge_policy_when_no_hub_socket_is_supplied() {
    if let Err(error) = sandbox::check() {
        eprintln!("skipping bubblewrap integration test: {error}");
        return;
    }
    let fixture = Fixture::new();
    let script = format!(
        r#"
        JGT_POLICY_TEST_SOCKET="$6" "$7" --exact forged_policy_server_cannot_bind_the_reserved_endpoint --ignored --nocapture >/dev/null 2>&1 &
        server_pid=$!
        sleep 0.1
        if /usr/bin/env -i "JGT_SOCKET=$6" "JGT_SANDBOX_TOKEN={TOKEN}" "$1" git-policy; then
            policy_status=0
        else
            policy_status=$?
        fi
        if wait "$server_pid"; then
            server_status=0
        else
            server_status=$?
        fi
        test "$policy_status" -ne 0
        test "$server_status" -eq 0
        "#
    );

    let output = fixture.sandbox_command(&script, None).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("could not contact the sandbox hub for git policy"));
    assert!(!stderr.contains(TOKEN));
    assert!(!stderr.contains("forged/{key}"));
}

#[test]
fn real_sandbox_reconnects_after_hub_socket_is_replaced() {
    if let Err(error) = sandbox::check() {
        eprintln!("skipping bubblewrap integration test: {error}");
        return;
    }
    let fixture = Fixture::new();
    let directory = fixture.root.join("sandbox-hub");
    fs::create_dir_all(&directory).unwrap();
    let socket = directory.join("hub.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let server_socket = socket.clone();
    let server = thread::spawn(move || {
        let (mut first, _) = listener.accept().unwrap();
        first.write_all(b"one").unwrap();
        drop(first); drop(listener);
        fs::remove_file(&server_socket).unwrap();
        let listener = UnixListener::bind(&server_socket).unwrap();
        let (mut second, _) = listener.accept().unwrap();
        second.write_all(b"two").unwrap();
    });
    let script = r#"exec /usr/bin/python3 - "$6" <<'PY'
import socket, sys, time
path = sys.argv[1]
for expected in (b'one', b'two'):
    for attempt in range(100):
        try:
            conn = socket.socket(socket.AF_UNIX)
            conn.connect(path)
            data = conn.recv(3)
            conn.close()
            if data == expected:
                break
        except OSError:
            pass
        time.sleep(.05)
    else:
        raise SystemExit('hub socket did not reconnect')
PY"#;
    let output = fixture.sandbox_command(script, Some(&socket)).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    server.join().unwrap();
}
