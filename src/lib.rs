//! Ollama-Monitor's core: a transparent reverse proxy in front of a local Ollama, plus the
//! state machine and background tasks that turn its traffic into a live dashboard.
//!
//! Two front ends sit on this library: the terminal dashboard (`src/main.rs` + `tui`, the
//! original program) and the desktop app in `src-tauri`. Neither owns the proxy or the
//! database; both read a `service::MonitorState` and send it commands, so the two views
//! cannot drift apart.

pub mod aggregate;
pub mod api;
pub mod cli;
pub mod config;
pub mod db;
pub mod hardware;
pub mod inflight;
pub mod logging;
pub mod parser;
pub mod pricing;
pub mod proxy;
pub mod service;
pub mod snapshot;

#[cfg(feature = "tui")]
pub mod tui;

pub use cli::Cli;
