//! Ollama Monitor for macOS.
//!
//! A thin Tauri shell over the shared `ollama_monitor` core: the proxy, parser, database
//! and hardware sampler are the library's — unchanged — and this crate only turns their
//! state into window events and commands. The terminal dashboard remains a separate
//! binary built from the same core.

mod commands;
mod settings;
mod tray;

use std::sync::{Mutex, RwLock};

use ollama_monitor::config;
use ollama_monitor::pricing::{self, PricingTable};
use ollama_monitor::service::ServiceHandle;
use tauri::{Manager, RunEvent, WindowEvent};

pub struct GuiState {
    pub service: Mutex<Option<ServiceHandle>>,
    /// The reason the last proxy bind failed, if it did. The window shows a banner and a
    /// Retry button; the app stays open so settings can be fixed.
    pub bind_error: Mutex<Option<String>>,
    pub settings: RwLock<settings::GuiSettings>,
    pub pricing: std::sync::Arc<PricingTable>,
    pub settings_file: std::path::PathBuf,
    pub db_file: std::path::PathBuf,
    pub config_file: std::path::PathBuf,
    pub log_file: std::path::PathBuf,
}

impl GuiState {
    /// The settings the service runs with. The service is built from these on startup and
    /// whenever they change through the settings pane.
    pub fn service_config(&self) -> (String, String) {
        let s = self.settings.read().unwrap_or_else(|p| p.into_inner());
        (s.ollama_url.clone(), s.proxy_listen.clone())
    }
}

fn main() {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .invoke_handler(tauri::generate_handler![
            commands::snapshot,
            commands::set_paused,
            commands::reset_session,
            commands::history,
            commands::sessions,
            commands::export_csv,
            commands::get_settings,
            commands::get_paths,
            commands::apply_settings,
            commands::retry_start,
        ]);

    app.setup(|app| {
        let handle = app.handle().clone();

        // Files: the GUI keeps the same data directory as the terminal app (one shared
        // usage.db), and adds gui-settings.json beside the CLI's config.toml.
        let (config_dir, data_dir) = config::default_dirs()?;
        let settings_file = config_dir.join("gui-settings.json");
        let settings = settings::load(&settings_file);
        let config_file = config_dir.join("config.toml");
        let user_config = ollama_monitor::config::load_user_config(&config_file).unwrap_or(None);
        let pricing = pricing::load(user_config.as_ref());

        std::fs::create_dir_all(&data_dir)?;
        let log_file = data_dir.join("ollama-monitor-gui.log");
        // Leak the writer guard: the app runs until quit, and a dropped guard stops the
        // log writer before the process ends.
        let guard = ollama_monitor::logging::init(&log_file, false)?;
        Box::leak(Box::new(guard));
        tracing::info!("desktop app starting");

        let state = GuiState {
            service: Mutex::new(None),
            bind_error: Mutex::new(None),
            settings: RwLock::new(settings),
            pricing,
            settings_file,
            db_file: data_dir.join("usage.db"),
            config_file,
            log_file,
        };
        app.manage(state);

        tray::install(&handle)?;

        // Start the monitor core. Failures (a taken proxy port, an unwritable database)
        // surface as a banner in the window, not a dead app.
        tauri::async_runtime::block_on(commands::start_service(&handle));

        // Snapshot pump: the whole UI re-renders from this event; 2 Hz matches the
        // hardware cadence and is invisible to the eye for the feed.
        {
            let handle = handle.clone();
            tauri::async_runtime::spawn(async move {
                let mut tick = tokio::time::interval(std::time::Duration::from_millis(500));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tick.tick().await;
                    commands::broadcast_snapshot(&handle);
                }
            });
        }

        Ok(())
    })
    .on_window_event(|window, event| {
        // Closing the window keeps the app (and its proxy) running in the tray, the way a
        // macOS utility is expected to behave. Quit from the tray menu or Cmd-Q.
        if let WindowEvent::CloseRequested { api, .. } = event {
            api.prevent_close();
            let _ = window.hide();
        }
    })
    .build(tauri::generate_context!())
    .expect("failed to build tauri app")
    .run(|app, event| {
        if let RunEvent::Exit = event {
            // Close the session row and stop the workers; blocking here is fine, the
            // process is on its way out.
            let state = app.state::<GuiState>();
            if let Some(mut service) = state
                .service
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take()
            {
                tauri::async_runtime::block_on(service.shutdown());
            }
        }
    });
}
