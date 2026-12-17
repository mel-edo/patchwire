mod cli;
mod cli_client;
mod dbus_server;
mod graph;
mod link_manager;
mod messages;
mod pw_thread;
mod state;

use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::{Seek, SeekFrom, Write},
    os::fd::AsRawFd,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use anyhow::anyhow;
use clap::Parser;
use tracing::{error, info};

use crate::messages::SinkLinkStatus;

fn main() -> anyhow::Result<()> {
    // Initialise structured logging.
    // RUST_LOG=debug - verbose, info - normal
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "patchwire=info".into()),
        )
        .with_timer(tracing_subscriber::fmt::time::ChronoLocal::new(
            "%H:%M:%S".to_string(),
        ))
        .compact()
        .init();
    let cli = cli::Cli::parse();

    match cli.command {
        cli::Command::Daemon => {
            info!("patchwire daemon starting");
            run_daemon()?;
        }
        cli::Command::List => {
            run_async(cli_client::cmd_list())?;
        }
        cli::Command::Toggle { sink } => {
            run_async(cli_client::cmd_toggle(&sink))?;
        }
        cli::Command::Volume { sink, volume } => {
            run_async(cli_client::cmd_volume(&sink, volume))?;
        }
        cli::Command::Default { sink } => {
            run_async(cli_client::cmd_default(&sink))?;
        }
    }

    Ok(())
}

/// Run a single async future to completion on a throwaway tokio runtime
/// Used by CLI subcommands which are short lived - connect, call, print, exit
fn run_async<F>(fut: F) -> anyhow::Result<()>
where
    F: std::future::Future<Output = anyhow::Result<()>>,
{
    tokio::runtime::Runtime::new()?.block_on(fut)
}

fn lock_path() -> PathBuf {
    if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        let dir = PathBuf::from(runtime_dir);
        if dir.is_dir() {
            return dir.join("patchwire.lock");
        }
    }
    let uid = unsafe { libc::getuid() };
    std::env::temp_dir().join(format!("patchwire-{uid}.lock"))
}

fn acquire_lock() -> anyhow::Result<File> {
    let path = lock_path();
    let mut lock_file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)?;

    let ret = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if ret != 0 {
        anyhow::bail!(
            "Another instance of patchwire daemon is already running (lock: {}).",
            path.display()
        );
    }
    lock_file.set_len(0)?;
    lock_file.seek(SeekFrom::Start(0))?;
    write!(&mut lock_file, "{}", std::process::id())?;
    Ok(lock_file)
}

fn run_daemon() -> anyhow::Result<()> {
    pipewire::init();

    let _lock_file = acquire_lock()?;
    info!("Acquired single-instance lock (pid {})", std::process::id());
    let state = Arc::new(Mutex::new(state::State::load()?));

    // wrap shared data in Arc<Mutex<>> so the D-Bus server and event loop can both access them
    let graph = Arc::new(Mutex::new(graph::Graph::new()));
    let default_sink = Arc::new(Mutex::new(None::<String>));
    let statuses = Arc::new(Mutex::new(HashMap::<String, SinkLinkStatus>::new()));

    // pipewire::channel for commands going down to PW thread
    // (PW thread is not async, so it uses blocking recv)
    let (cmd_tx, cmd_rx) = pipewire::channel::channel::<messages::PwCommand>();

    // tokio::sync::mpsc for events coming up from PW thread
    let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel::<messages::PwEvent>();

    let graph_for_pw = Arc::clone(&graph);
    let default_sink_for_pw = Arc::clone(&default_sink);
    let state_for_pw = Arc::clone(&state);
    let statuses_for_pw = Arc::clone(&statuses);
    // spawn the pw thread first - it blocks on its own main loop
    let pw_handle = std::thread::spawn(move || {
        pw_thread::run(
            cmd_rx,
            event_tx,
            graph_for_pw,
            default_sink_for_pw,
            state_for_pw,
            statuses_for_pw,
        )
    });

    // tokio runtime for everything async: D-Bus, subprocesses, CLI
    let rt = tokio::runtime::Runtime::new()?;

    let cmd_tx_for_shutdown = cmd_tx.clone();
    let dbus_result = rt.block_on(async move {
        info!("tokio runtime ready");

        let result = tokio::select! {
            res = dbus_server::run(
                state,
                graph,
                default_sink,
                cmd_tx,
                event_rx,
                statuses,
            ) => res,
            _ = shutdown_signal() => {
                info!("shutdown signal received");
                Ok(())
            }
        };

        // Always stop the PipeWire loop once the async side is done.
        let _ = cmd_tx_for_shutdown.send(messages::PwCommand::Quit);
        result
    });

    let pw_result = pw_handle
        .join()
        .map_err(|_| anyhow!("PipeWire thread panicked"))?;

    if let Err(e) = &dbus_result {
        error!("D-Bus server error: {e:#}");
    }
    if let Err(e) = &pw_result {
        error!("PipeWire thread error: {e:#}");
    }

    dbus_result?;
    pw_result?;
    Ok(())
}

async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};

    let mut term = match signal(SignalKind::terminate()) {
        Ok(signal) => signal,
        Err(e) => {
            error!("failed to install SIGTERM handler: {e}");
            std::future::pending::<()>().await;
            return;
        }
    };
    let mut int = match signal(SignalKind::interrupt()) {
        Ok(signal) => signal,
        Err(e) => {
            error!("failed to install SIGINT handler: {e}");
            std::future::pending::<()>().await;
            return;
        }
    };

    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
}
