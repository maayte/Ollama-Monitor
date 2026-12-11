//! GUI settings, persisted as JSON next to the CLI's config file.

use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GuiSettings {
    /// Upstream Ollama the proxy forwards to.
    pub ollama_url: String,
    /// Address the proxy listens on; clients point here.
    pub proxy_listen: String,
    pub launch_at_login: bool,
    /// Native notification for each failed request.
    pub notify_on_failure: bool,
}

impl Default for GuiSettings {
    fn default() -> Self {
        Self {
            ollama_url: "http://127.0.0.1:11434".into(),
            proxy_listen: "127.0.0.1:11435".into(),
            launch_at_login: false,
            notify_on_failure: true,
        }
    }
}

pub fn load(path: &Path) -> GuiSettings {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_else(|err| {
            tracing::warn!(error = %err, "unreadable gui settings; using defaults");
            GuiSettings::default()
        }),
        Err(_) => GuiSettings::default(),
    }
}

pub fn save(path: &Path, settings: &GuiSettings) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let text = serde_json::to_string_pretty(settings).map_err(|e| e.to_string())?;
    std::fs::write(path, text).map_err(|e| e.to_string())
}
