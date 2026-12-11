//! Command-line surface. Lives in the library so the binary and the tests share one
//! definition; the desktop app configures the same values through its settings pane.

use std::path::PathBuf;

use clap::Parser;

#[derive(Parser, Debug, Clone)]
#[command(name = "ollama-monitor", version, about)]
pub struct Cli {
    /// Address the reverse proxy listens on. Clients should target this; it forwards to --ollama-url.
    #[arg(long, default_value = "127.0.0.1:11435")]
    pub proxy_listen: String,

    /// Upstream Ollama base URL. The proxy forwards to it; the poller queries it directly.
    #[arg(long, default_value = "http://127.0.0.1:11434", env = "OLLAMA_URL")]
    pub ollama_url: String,

    /// Optional user config TOML. Default: config.toml under ~/Library/Application Support/ollama-monitor (macOS) or $XDG_CONFIG_HOME/ollama-monitor (Linux; ~/.config).
    #[arg(long)]
    pub config: Option<PathBuf>,

    /// SQLite usage DB. Default: usage.db under ~/Library/Application Support/ollama-monitor (macOS) or $XDG_DATA_HOME/ollama-monitor (Linux; ~/.local/share).
    #[arg(long)]
    pub db: Option<PathBuf>,

    /// Headless mode: print one summary line per completed or failed inference request to stderr; no TUI.
    #[arg(long)]
    pub no_tui: bool,
}
