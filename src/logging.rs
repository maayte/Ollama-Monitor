//! Logging setup shared by the terminal front end and the desktop app.
//!
//! Both write the same rolling-never file in the app's data directory; the terminal also
//! mirrors warnings and the headless request lines to stderr. The writability check
//! matters: an earlier run under `sudo` leaves root-owned files behind, and without this
//! check the process would panic inside `tracing-appender` instead of explaining why.

use std::path::Path;

use anyhow::{Context, Result};
use tracing_subscriber::{EnvFilter, fmt, prelude::*};

/// Install the tracing subscriber. `allow_stderr` mirrors log lines to stderr for the
/// terminal front ends (the desktop app keeps the log file only). Returns the guard that
/// flushes the non-blocking writer on shutdown.
pub fn init(
    log_path: &Path,
    allow_stderr: bool,
) -> Result<tracing_appender::non_blocking::WorkerGuard> {
    let parent = log_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("log path has no parent: {}", log_path.display()))?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("create log directory {}", parent.display()))?;

    // Fail with a labelled error, not the appender's panic, when the directory (or a file
    // left by a previous sudo run) is not writable by this user.
    let probe = parent.join(format!(".ollama-monitor-write-test-{}", std::process::id()));
    std::fs::File::create(&probe).with_context(|| {
        format!(
            "cannot write in {} — if an earlier `sudo` run left root-owned files, fix with: \
                 sudo chown -R \"$USER\":staff {}",
            parent.display(),
            parent.display()
        )
    })?;
    let _ = std::fs::remove_file(&probe);

    let file_appender = tracing_appender::rolling::never(
        parent,
        log_path
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("log path has no filename"))?,
    );
    let (file_writer, guard) = tracing_appender::non_blocking(file_appender);

    let env =
        EnvFilter::try_from_env("OLLAMA_MONITOR_LOG").unwrap_or_else(|_| EnvFilter::new("info"));

    let file_layer = fmt::layer()
        .with_writer(file_writer)
        .with_ansi(false)
        .with_target(false);

    let registry = tracing_subscriber::registry().with(env).with(file_layer);
    if allow_stderr {
        let stderr_layer = fmt::layer()
            .with_writer(std::io::stderr)
            .with_ansi(true)
            .with_target(false);
        registry.with(stderr_layer).init();
    } else {
        registry.init();
    }
    Ok(guard)
}
