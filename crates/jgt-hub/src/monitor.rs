//! Background checks: notices dead harness processes, deleted transcripts and expired
//! questions, so the UI always shows the truth even when no hook fired.

use crate::state::SharedHub;
use jgt_core::{Harness, SessionStatus, procs};
use std::time::Duration;

pub fn start(hub: SharedHub) {
    tokio::spawn(async move {
        let mut tick: u64 = 0;
        let mut interval = tokio::time::interval(Duration::from_secs(3));
        loop {
            interval.tick().await;
            if let Err(e) = check(&hub, tick.is_multiple_of(10)) {
                tracing::warn!("monitor: {e:?}");
            }
            tick = tick.wrapping_add(1);
        }
    });
}

fn check(hub: &SharedHub, slow: bool) -> Result<(), crate::state::HubError> {
    for session in hub.db.connected_sessions()? {
        if let Some(pid) = session.pid
            && if session.uses_workspace_scheduler() {
                session.process_has_exited().unwrap_or(false)
            } else {
                !procs::is_alive(pid, session.pid_start)
            }
        {
            tracing::info!("session {} lost its process {pid}", session.id);
            hub.mark_disconnected(&session, "process exited")?;
        }
    }
    for session in hub.db.sessions(false)? {
        if ready_for_scheduler(hub, &session)? {
            wake(session);
        }
    }
    if slow {
        for session in hub.db.sessions_with_status(SessionStatus::Disconnected)? {
            if session.uses_workspace_scheduler() && !session.process_has_exited().unwrap_or(false) {
                continue;
            }
            let gone = session.harness == Harness::ClaudeCode
                && !sandboxed_transcript(&session)
                && session
                    .transcript_path
                    .as_deref()
                    .is_some_and(|p| !std::path::Path::new(p).exists());
            if gone {
                hub.mark_ended(&session, "transcript deleted")?;
            }
        }
        hub.archive_done_tasks()?;
        for coordinator in hub.resume_usage_limits()? {
            wake(coordinator);
        }
        for coordinator in hub.check_stalled_tasks()? {
            wake(coordinator);
        }
    }
    hub.expire_questions()?;
    hub.check_reconnects()?;
    Ok(())
}

pub(super) fn ready_for_scheduler(hub: &SharedHub, session: &jgt_core::Session) -> anyhow::Result<bool> {
    if !session.uses_workspace_scheduler() || !session.status.accepts_messages() {
        return Ok(false);
    }
    let Some(workspace) = session.cwd.as_deref() else { return Ok(false) };
    if !hub.db.current_coordinator(workspace)?.is_some_and(|owner| owner.id == session.id)
        || hub.db.next_workspace_turn(workspace)?.is_none()
    {
        return Ok(false);
    }
    if session.status == SessionStatus::Disconnected && session.process_has_exited().unwrap_or(false) {
        return Ok(true);
    }
    if let Err(error) = hub.db.stop_idle_native_coordinator(session, workspace) {
        tracing::warn!("could not stop native Coordinator {}: {error}", session.id);
    }
    Ok(false)
}

/// Whether `session` keeps its transcript inside the sandbox's per-team state folder. The path it
/// reports is the fake-home path, which does not exist on the host, so a missing transcript there
/// must not end the session. A session tagged by its launch token is always sandboxed, even if the
/// host registry changed since.
fn sandboxed_transcript(session: &jgt_core::Session) -> bool {
    if session.sandbox_project.is_some() {
        return true;
    }
    let data_dir = jgt_core::paths::data_dir();
    let Some(cwd) = session.cwd.as_deref() else { return false };
    let project = match jgt_core::registry::owning_project(&data_dir, std::path::Path::new(cwd)) {
        Ok(Some(project)) => project,
        Ok(None) => return false,
        Err(_) => return true,
    };
    jgt_core::registry::team_type(&data_dir, &project)
        .map(|team_type| team_type == Some(jgt_core::config::TeamType::Independent))
        .unwrap_or(true)
}

/// Wakes a sleeping Coordinator after a usage-limit reset or a stalled card. The one place the hub starts an
/// agent: no app or CLI is there to do it at the reset time. It runs the same reconnect plan the
/// app would, in the background; the queued message reaches the Coordinator either way.
pub(crate) fn wake(session: jgt_core::Session) {
    if !(session.is_coordinator() && session.status == SessionStatus::Disconnected)
        || (session.uses_workspace_scheduler() && !session.process_has_exited().unwrap_or(false))
    {
        return;
    }
    tokio::spawn(async move {
        let client = jgt_core::HubClient::default();
        match jgt_core::launch::reconnect(&client, &session, jgt_core::ReconnectMode::Background)
            .await
        {
            Ok(started) => tracing::info!(
                "woke {} after a usage-limit reset or a stalled card: {started}",
                session.id
            ),
            Err(e) => tracing::warn!(
                "could not wake {} after a usage-limit reset or a stalled card: {e}",
                session.id
            ),
        }
    });
}
