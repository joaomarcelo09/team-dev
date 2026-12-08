//! Small `/proc` helpers used for liveness checks and session routing.

use std::{
    fs, io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
};

/// Programs that sit between a harness and the processes it spawns.
const WRAPPERS: &[&str] = &["sh", "bash", "zsh", "dash", "fish", "env", "timeout", "nohup", "jg-team-dev"];

/// Fields of `/proc/<pid>/stat` after the `(comm)` field, so index 0 is field 3 (state).
fn stat_fields(pid: i64) -> Option<Vec<String>> {
    read_stat_fields(pid).ok()
}

fn read_stat_fields(pid: i64) -> io::Result<Vec<String>> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let (_, rest) = stat.rsplit_once(')').ok_or(io::ErrorKind::InvalidData)?;
    Ok(rest.split_whitespace().map(str::to_owned).collect())
}

pub fn has_exited(pid: i64, start: Option<i64>) -> io::Result<bool> {
    let fields = match read_stat_fields(pid) {
        Ok(fields) => fields,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::metadata("/proc/self/stat")?;
            return Ok(true);
        }
        Err(error) => return Err(error),
    };
    let actual = fields.get(19).and_then(|field| field.parse::<i64>().ok())
        .ok_or(io::ErrorKind::InvalidData)?;
    Ok(fields[0] == "Z" || start.is_some_and(|expected| expected != actual))
}

pub fn stop_matching_process(pid: i64, start: i64) -> io::Result<()> {
    let pid = i32::try_from(pid).ok().filter(|pid| *pid > 1).ok_or(io::ErrorKind::InvalidInput)?;
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) };
    if fd < 0 {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(libc::ESRCH) { Ok(()) } else { Err(error) };
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    if has_exited(i64::from(pid), Some(start))? {
        return Ok(());
    }
    let result = unsafe {
        libc::syscall(libc::SYS_pidfd_send_signal, fd.as_raw_fd(), libc::SIGKILL,
            std::ptr::null::<libc::siginfo_t>(), 0u32)
    };
    if result < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(error);
        }
    }
    Ok(())
}

/// The process start time in clock ticks since boot (field 22), which together with the
/// PID identifies a process uniquely.
pub fn start_time(pid: i64) -> Option<i64> {
    stat_fields(pid)?.get(19)?.parse().ok()
}

pub fn parent_pid(pid: i64) -> Option<i64> {
    stat_fields(pid)?.get(1)?.parse().ok()
}

pub fn comm(pid: i64) -> Option<String> {
    fs::read_to_string(format!("/proc/{pid}/comm")).ok().map(|s| s.trim().to_string())
}

/// True when `pid` is running and, if `start` is known, is still the same process.
pub fn is_alive(pid: i64, start: Option<i64>) -> bool {
    let Some(fields) = stat_fields(pid) else { return false };
    if fields.first().map(String::as_str) == Some("Z") {
        return false;
    }
    match start {
        Some(expected) => fields.get(19).and_then(|s| s.parse::<i64>().ok()) == Some(expected),
        None => true,
    }
}

pub fn group_has_live_members(group: i64) -> std::io::Result<bool> {
    for entry in fs::read_dir("/proc")? {
        let entry = entry?;
        let Some(pid) = entry.file_name().to_str().and_then(|name| name.parse().ok()) else {
            continue;
        };
        let Some(fields) = stat_fields(pid) else {
            continue;
        };
        if fields.first().is_some_and(|state| state != "Z") && fields.get(2).and_then(|id| id.parse().ok()) == Some(group) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Kills the process (and its process group on Unix) if it is alive.
#[cfg(unix)]
pub fn kill(pid: i64) {
    if pid > 1 {
        unsafe {
            let _ = libc::kill(-(pid as i32), libc::SIGKILL);
            let _ = libc::kill(pid as i32, libc::SIGKILL);
        }
    }
}

#[cfg(not(unix))]
pub fn kill(_pid: i64) {}

/// The PID of the harness that spawned this process: the first ancestor that is not a
/// shell or other wrapper. Claude Code and opencode run hooks and MCP servers as children.
pub fn harness_pid() -> Option<i64> {
    let mut pid = std::os::unix::process::parent_id() as i64;
    for _ in 0..16 {
        if pid <= 1 {
            return None;
        }
        let name = comm(pid)?;
        if !WRAPPERS.contains(&name.as_str()) {
            return Some(pid);
        }
        pid = parent_pid(pid)?;
    }
    None
}

/// Whether the process reads from a terminal (someone can answer prompts there).
pub fn has_tty(pid: i64) -> bool {
    fs::read_link(format!("/proc/{pid}/fd/0"))
        .map(|p| {
            let p = p.to_string_lossy();
            p.starts_with("/dev/pts/") || p.starts_with("/dev/tty")
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    #[test]
    fn stopping_a_reused_pid_leaves_the_new_process_running() {
        let mut child = Command::new("/bin/sh").args(["-c", "read -r line"])
            .stdin(Stdio::piped()).spawn().unwrap();
        let pid = i64::from(child.id());
        let start = start_time(pid).unwrap();
        let stop = stop_matching_process(pid, start + 1);
        let input = std::io::Write::write_all(&mut child.stdin.take().unwrap(), b"exit\n");
        let status = child.wait().unwrap();
        stop.unwrap();
        input.unwrap();
        assert!(status.success());
    }
}
