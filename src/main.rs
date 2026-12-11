//! Terminal front end: parses the CLI, sets up logging, binds the proxy and hands the
//! shared monitor service to either the TUI or the headless printer.

use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use clap::Parser;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{broadcast, watch};
use tracing::{info, warn};

use ollama_monitor::hardware::TelemetryMode;
use ollama_monitor::service::{MonitorEvent, ServiceOptions, ServiceView};
use ollama_monitor::{Cli, config, db, hardware, pricing, proxy, service, tui};

fn main() -> Result<()> {
    let cli = Cli::parse();
    let paths = config::resolve_paths(&cli)?;

    // Logging first, so warnings from loading the config and pricing reach the log.
    let log_writer = init_tracing(&paths.log_file, cli.no_tui)?;
    info!(
        proxy = %cli.proxy_listen,
        upstream = %cli.ollama_url,
        db = %paths.db_file.display(),
        log = %paths.log_file.display(),
        "ollama-monitor starting"
    );
    let user_config = config::load_user_config(&paths.config_file)?;
    let pricing = pricing::load(user_config.as_ref());

    // Claim the proxy port before the telemetry prime step (the sudo prompt on macOS) and
    // the TUI: a taken port or a bad address should stop us here, not leave a dashboard
    // with nothing behind it.
    let listener = proxy::bind(&cli.proxy_listen)
        .inspect_err(|err| tracing::error!("proxy could not start: {err:#}"))?;

    if !cli.no_tui && !hardware::HardwareSnapshot::macmon_available() {
        // Prime the telemetry backend BEFORE entering raw mode: on macOS that's the sudo
        // prompt for the powermetrics fallback, which needs a cooked terminal. Skipped
        // when macmon is installed (it needs no privilege). A no-op on Linux.
        hardware::prime();
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    let result = runtime.block_on(async_main(cli, paths, pricing, listener));

    runtime.shutdown_background();
    drop(log_writer);
    result
}

async fn async_main(
    cli: Cli,
    paths: config::Paths,
    pricing: Arc<pricing::PricingTable>,
    listener: std::net::TcpListener,
) -> Result<()> {
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let db_handle = db::open_and_spawn_writer(&paths.db_file, shutdown_rx.clone()).await?;
    let session_id = db_handle.start_session().await?;
    info!(session_id, "db opened, session started");

    spawn_signal_task(shutdown_tx.clone());

    let mut service = service::start(ServiceOptions {
        listener,
        ollama_url: cli.ollama_url.clone(),
        proxy_listen: cli.proxy_listen.clone(),
        pricing,
        db: db_handle,
        session_id,
        poll_background: !cli.no_tui,
        telemetry: if cli.no_tui {
            TelemetryMode::Off
        } else {
            TelemetryMode::Privileged
        },
        shutdown_tx: shutdown_tx.clone(),
        shutdown_rx: shutdown_rx.clone(),
    });

    let view = service.view.clone();

    // No `?` on the UI: even when it fails, workers still get shut down and the session
    // row still gets its ended_at.
    let ui_result = if cli.no_tui {
        run_headless(view).await
    } else {
        tui::run(view).await
    };
    if let Err(err) = &ui_result {
        tracing::error!("ui failed: {err:#}");
    }

    info!("ui exited; shutting down workers");
    service.shutdown().await;
    info!("shutdown complete");
    ui_result
}

fn spawn_signal_task(shutdown_tx: watch::Sender<bool>) {
    tokio::spawn(async move {
        let mut sigterm = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        let mut sigint = signal(SignalKind::interrupt()).expect("install SIGINT handler");
        // Closing the terminal window sends SIGHUP; shut down cleanly instead of dying.
        let mut sighup = signal(SignalKind::hangup()).expect("install SIGHUP handler");
        info!("signal handlers installed (SIGTERM, SIGINT, SIGHUP)");
        tokio::select! {
            _ = sigterm.recv() => info!("SIGTERM received"),
            _ = sigint.recv() => info!("SIGINT received"),
            _ = sighup.recv() => info!("SIGHUP received (terminal closed)"),
        }
        if let Err(err) = shutdown_tx.send(true) {
            warn!(error = %err, "failed to broadcast shutdown");
        }
    });
}

/// One summary line per completed or failed request on stderr (alongside the log's info
/// lines). The service has already persisted the record; this only prints.
async fn run_headless(view: ServiceView) -> Result<()> {
    let mut events = view.events.subscribe();
    let mut shutdown_rx = view.shutdown_receiver();
    loop {
        tokio::select! {
            biased;
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() { break; }
            }
            event = events.recv() => match event {
                Ok(MonitorEvent::Record(record)) => {
                    // ~ prefixes flag approximate captures from the cloud fallback path.
                    let approx = record.envelope == "openai-sse-approx";
                    let p = if approx { "~" } else { "" };
                    // writeln!, not eprintln!: once a SIGHUP has taken the terminal away,
                    // eprintln! would panic on the failed write.
                    let _ = writeln!(
                        std::io::stderr(),
                        "[{}] {} | prompt={} gen={}{} tok/s={}{:.1} ttft={:.2}s total={:.2}s ({}{})",
                        record.completed_at.with_timezone(&chrono::Local).format("%H:%M:%S"),
                        record.model_id,
                        record.prompt_tokens,
                        p,
                        record.gen_tokens,
                        p,
                        record.tokens_per_sec,
                        record.ttft_sec,
                        record.total_time_sec,
                        record.stop_reason,
                        if approx { ", approx" } else { "" },
                    );
                }
                Ok(MonitorEvent::Failure(failure)) => {
                    let _ = writeln!(
                        std::io::stderr(),
                        "[{}] {} | {} {}",
                        failure.failed_at.with_timezone(&chrono::Local).format("%H:%M:%S"),
                        failure.model_id.as_deref().unwrap_or("?"),
                        failure.summary(),
                        failure.path,
                    );
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    warn!(dropped = n, "headless printer lagged behind the event stream");
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    }
    Ok(())
}

fn init_tracing(
    log_path: &Path,
    allow_stderr: bool,
) -> Result<tracing_appender::non_blocking::WorkerGuard> {
    ollama_monitor::logging::init(log_path, allow_stderr)
}
