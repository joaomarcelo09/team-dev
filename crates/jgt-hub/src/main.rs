//! jg-team-dev-hub: the background service that stores and routes messages between you and
//! your agents. Listens on a unix socket only.

mod db;
mod monitor;
mod notifier;
mod routes;
mod state;
mod tray;

use anyhow::{Context, Result};
use jgt_core::{config::Config, paths};
use std::{future::IntoFuture, os::unix::fs::{MetadataExt, PermissionsExt}};

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::args().any(|a| a == "--version" || a == "-V") {
        println!("jg-team-dev-hub {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "jgt_hub=info".into()),
        )
        .with_target(false)
        .init();

    let socket = paths::socket_path();
    if let Some(dir) = socket.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    if socket.exists() {
        if tokio::net::UnixStream::connect(&socket).await.is_ok() {
            anyhow::bail!("another jg-team-dev-hub is already listening on {}", socket.display());
        }
        std::fs::remove_file(&socket)?;
    }

    // The second listener authenticates sandboxed processes. The host socket serves the UI and CLI.
    let sandbox_socket = paths::sandbox_socket_path(&paths::data_dir());
    if let Some(dir) = sandbox_socket.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let metadata = std::fs::symlink_metadata(dir)?;
        let uid = std::fs::metadata("/proc/self")?.uid();
        if !metadata.file_type().is_dir() || metadata.uid() != uid {
            anyhow::bail!("sandbox hub directory must be a user-owned real directory");
        }
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    if sandbox_socket.exists() {
        if tokio::net::UnixStream::connect(&sandbox_socket).await.is_ok() {
            anyhow::bail!("another jg-team-dev-hub is already listening on {}", sandbox_socket.display());
        }
        std::fs::remove_file(&sandbox_socket)?;
    }

    let db_path = paths::db_path();
    let new_install = !db_path.exists() && !jgt_core::registry::file(&paths::data_dir()).exists();
    jgt_core::registry::prepare_new_install(&paths::data_dir(), &db_path)
        .context("checking host team registry initialization")?;
    jgt_core::registry::enable_independent_only(&paths::data_dir())
        .context("migrating team workspaces to Independent mode")?;
    if new_install && !paths::config_path().exists() {
        Config::try_create_default_if_missing(&paths::config_path()).context("initializing new host settings")?;
    }
    let db = db::Db::open(&db_path).with_context(|| format!("opening {}", db_path.display()))?;
    db.interrupt_claimed_turns()?;
    db.migrate_independent_workflow()?;
    // Waiters from a previous run are gone; their hooks re-park when they reconnect.
    let reset = db.reset_listening()?;
    if reset > 0 {
        tracing::info!("{reset} session(s) were listening before the restart; now idle until they wait again");
    }
    let hub = state::Hub::new(db, Config::load());
    notifier::start(hub.clone());
    monitor::start(hub.clone());
    tray::start(hub.clone());

    let listener = tokio::net::UnixListener::bind(&socket).with_context(|| format!("binding {}", socket.display()))?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
    let sandbox_listener = tokio::net::UnixListener::bind(&sandbox_socket)
        .with_context(|| format!("binding {}", sandbox_socket.display()))?;
    std::fs::set_permissions(&sandbox_socket, std::fs::Permissions::from_mode(0o600))?;
    tracing::info!(
        "listening on {} and {} (db: {})",
        socket.display(),
        sandbox_socket.display(),
        db_path.display()
    );

    // `watch` keeps the stop signal even if it is sent before a server polls it.
    let (stop, stopped) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        shutdown().await;
        let _ = stop.send(true);
    });
    let wait_stop = |mut stopped: tokio::sync::watch::Receiver<bool>| async move {
        let _ = stopped.wait_for(|stop| *stop).await;
    };
    let server = axum::serve(listener, routes::router(hub.clone()).into_make_service_with_connect_info::<routes::SandboxPeer>())
        .with_graceful_shutdown(wait_stop(stopped.clone()));
    let sandbox_server = axum::serve(sandbox_listener, routes::sandbox_router(hub).into_make_service_with_connect_info::<routes::SandboxPeer>())
        .with_graceful_shutdown(wait_stop(stopped.clone()));
    let mut stopped = stopped;
    // Long-polls (parked agents, the app's event stream) never finish on their own: give
    // in-flight requests a moment, then exit. Their clients reconnect to the next hub.
    tokio::select! {
        result = async {
            tokio::try_join!(server.into_future(), sandbox_server.into_future())
        } => {
            result?;
        },
        _ = async {
            let _ = stopped.wait_for(|stop| *stop).await;
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        } => {}
    }
    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_file(&sandbox_socket);
    tracing::info!("stopped");
    Ok(())
}

async fn shutdown() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("signal handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}

#[cfg(test)]
mod tests;
