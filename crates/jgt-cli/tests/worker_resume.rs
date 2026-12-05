use std::{
    fs,
    io::{Read, Write},
    os::unix::{fs::PermissionsExt, net::UnixListener},
    process::Command,
    thread,
    time::{Duration, Instant},
};

#[test]
fn git_coder_continuation_reaches_host_registration_and_honors_its_refusal() {
    let root = std::env::temp_dir().join(format!("jgt-resume-host-{}", std::process::id()));
    let project = root.join("project");
    let data = root.join("data");
    let config = root.join("config");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir_all(&config).unwrap();
    jgt_core::registry::set_team_type(&data, &project, jgt_core::config::TeamType::Default)
        .unwrap();
    let marker = root.join("launched-args");
    let program = root.join("fake-codex");
    fs::write(&program, format!("#!/bin/sh\nif [ \"$1 $2\" = 'exec resume' ]; then\n printf '%s\\n' \"$@\" > '{}'\nelse\n printf '%s\\n' '{{\"models\":[]}}'\nfi\n", marker.display())).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(config.join("config.toml"), format!("[commands]\ncodex={}\n[team.skills.git-coder]\nharness='codex'\nmodel='saved-model'\neffort='low'\n", serde_json::to_string(&program).unwrap())).unwrap();
    let brief = project.join("brief.md");
    fs::write(&brief, "Continue only the authorized Git step.").unwrap();
    let socket = root.join("hub.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let expected_marker = marker.clone();
    let server = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    let mut bytes = Vec::new();
                    let mut chunk = [0; 4096];
                    loop {
                        let n = stream.read(&mut chunk).unwrap();
                        bytes.extend_from_slice(&chunk[..n]);
                        if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                            let headers =
                                String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
                            let length = headers
                                .lines()
                                .find_map(|line| line.strip_prefix("content-length:"))
                                .unwrap()
                                .trim()
                                .parse::<usize>()
                                .unwrap();
                            if bytes.len() >= end + 4 + length {
                                break;
                            }
                        }
                        if n == 0 {
                            break;
                        }
                    }
                    while !expected_marker.exists() && Instant::now() < deadline {
                        thread::sleep(Duration::from_millis(10));
                    }
                    let body = r#"{"error":"fixture registration refusal"}"#;
                    write!(stream, "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                    return Some(String::from_utf8(bytes).unwrap());
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10))
                }
                Err(e) => panic!("{e}"),
            }
        }
        None
    });
    let output = Command::new(env!("CARGO_BIN_EXE_jg-team-dev"))
        .args([
            "worker-run",
            "--skill",
            "git-coder",
            "--task",
            "resume test",
            "--parent",
            "parent",
            "--session-id",
            "original-worker",
            "--resume-thread",
            "saved-thread",
            "--cwd",
        ])
        .arg(&project)
        .arg("--run-dir")
        .arg(&project)
        .arg("--brief-file")
        .arg(&brief)
        .env("JGT_DATA_DIR", &data)
        .env("JGT_CONFIG_DIR", &config)
        .env("JGT_SOCKET", &socket)
        .env("JGT_TEAM_FILES_DIR", data.join("team-files"))
        .env_remove("JGT_SANDBOX_PROJECT")
        .env_remove("JGT_WORKER_LAUNCH")
        .env_remove("JGT_SANDBOX_TOKEN")
        .output()
        .unwrap();
    let request = server.join().unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("worker registration was refused"),
        "{stderr}"
    );
    let request = request.expect("host runner never reached registration");
    assert!(request.starts_with("POST /v1/sessions/register "));
    assert!(request.contains("\"role\":\"git-coder\""));
    assert!(request.contains("\"external_id\":\"original-worker\""));
    let args = fs::read_to_string(marker).unwrap();
    assert!(args.starts_with("exec\nresume\n"), "{args}");
    assert!(args.contains("saved-thread\n"));
    assert!(args.contains("saved-model\n"));
    fs::remove_dir_all(root).unwrap();
}
