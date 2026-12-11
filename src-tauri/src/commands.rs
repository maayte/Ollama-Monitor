//! Tauri commands and the background tasks that feed the window: the snapshot pump and
//! the failure notifier. Everything heavy already lives in the shared core; these fns
//! only adapt it to the window.

use tauri::{AppHandle, Emitter, Manager, Wry};

use ollama_monitor::db::{HistoryReport, SessionRow};
use ollama_monitor::hardware::TelemetryMode;
use ollama_monitor::service::{MonitorEvent, ServiceOptions};
use ollama_monitor::snapshot::Snapshot;

use crate::settings::GuiSettings;
use crate::{GuiState, tray};

/// Start (or restart) the monitor core with the current settings. On failure the app
/// stays up with `bind_error` set; the window shows a banner and a Retry button.
pub async fn start_service(app: &AppHandle<Wry>) {
    let state = app.state::<GuiState>();

    // Stop any running instance first (drop the lock before awaiting).
    let old = state
        .service
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(mut service) = old {
        service.shutdown().await;
    }
    *state.bind_error.lock().unwrap_or_else(|p| p.into_inner()) = None;

    let (ollama_url, proxy_listen) = state.service_config();
    let fail = |state: &tauri::State<GuiState>, err: String| {
        tracing::error!(error = %err, "monitor core failed to start");
        *state.bind_error.lock().unwrap_or_else(|p| p.into_inner()) = Some(err);
    };

    let listener = match ollama_monitor::proxy::bind(&proxy_listen) {
        Ok(l) => l,
        Err(err) => {
            fail(&state, format!("proxy could not start: {err:#}"));
            return;
        }
    };

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let db = match ollama_monitor::db::open_and_spawn_writer(&state.db_file, shutdown_rx.clone())
        .await
    {
        Ok(db) => db,
        Err(err) => {
            fail(&state, format!("database could not be opened: {err:#}"));
            return;
        }
    };
    let session_id = match db.start_session().await {
        Ok(id) => id,
        Err(err) => {
            fail(&state, format!("session could not be started: {err:#}"));
            return;
        }
    };

    let service = ollama_monitor::service::start(ServiceOptions {
        listener,
        ollama_url,
        proxy_listen,
        pricing: state.pricing.clone(),
        db,
        session_id,
        poll_background: true,
        // The app cannot prompt for a sudo password, so powermetrics stays off; the
        // unprivileged IOKit readings still give GPU utilisation and GPU memory.
        telemetry: TelemetryMode::Off,
        shutdown_tx,
        shutdown_rx,
    });

    spawn_failure_notifier(app, service.view.events.subscribe());
    // Keep the handle alive for shutdown, not just the view.
    *state.service.lock().unwrap_or_else(|p| p.into_inner()) = Some(service);
    tracing::info!("monitor core started");
}

/// Native notification per failed request (rate-limited), when enabled in settings.
fn spawn_failure_notifier(
    app: &AppHandle<Wry>,
    mut events: tokio::sync::broadcast::Receiver<MonitorEvent>,
) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        use tauri_plugin_notification::NotificationExt;

        let mut last_notify = tokio::time::Instant::now() - std::time::Duration::from_secs(60);
        loop {
            match events.recv().await {
                Ok(MonitorEvent::Failure(failure)) => {
                    let enabled = {
                        let state = app.state::<GuiState>();
                        let s = state.settings.read().unwrap_or_else(|p| p.into_inner());
                        s.notify_on_failure
                    };
                    if !enabled {
                        continue;
                    }
                    // A client that retries in a loop must not become a notification storm.
                    if last_notify.elapsed() < std::time::Duration::from_secs(10) {
                        continue;
                    }
                    last_notify = tokio::time::Instant::now();
                    let model = failure.model_id.clone().unwrap_or_else(|| "?".into());
                    let _ = app
                        .notification()
                        .builder()
                        .title("Request failed")
                        .body(format!("{model} — {}", failure.summary()))
                        .show();
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

/// Capture the live state and push it to the window; also drives the tray. Runs on the
/// snapshot pump (2 Hz).
pub fn broadcast_snapshot(app: &AppHandle<Wry>) {
    let state = app.state::<GuiState>();
    let guard = state.service.lock().unwrap_or_else(|p| p.into_inner());
    let Some(service) = guard.as_ref() else {
        drop(guard);
        let err = state
            .bind_error
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            .unwrap_or_else(|| "the monitor is not running".into());
        let _ = app.emit("service-error", serde_json::json!({ "error": err }));
        tray::update(app, 0.0, 0, false, false);
        return;
    };

    let now = chrono::Utc::now();
    let snap = Snapshot::capture(&service.view.read(), now);
    let tps = snap.windows.one_minute.mean_tps;
    let requests = snap.windows.one_minute.request_count;
    let paused = snap.paused;
    let reachable = snap.server_status == "reachable";
    drop(guard);

    let _ = app.emit("snapshot", &snap);
    tray::update(app, tps, requests, paused, reachable);
}

// ---- commands ----

#[tauri::command]
pub fn snapshot(state: tauri::State<GuiState>) -> Result<Snapshot, String> {
    let guard = state.service.lock().map_err(|e| e.to_string())?;
    let service = guard.as_ref().ok_or("monitor not running")?;
    Ok(Snapshot::capture(&service.view.read(), chrono::Utc::now()))
}

#[tauri::command]
pub fn set_paused(state: tauri::State<GuiState>, paused: bool) -> Result<(), String> {
    let guard = state.service.lock().map_err(|e| e.to_string())?;
    let service = guard.as_ref().ok_or("monitor not running")?;
    service.view.set_paused(paused);
    Ok(())
}

#[tauri::command]
pub fn reset_session(state: tauri::State<GuiState>) -> Result<(), String> {
    let guard = state.service.lock().map_err(|e| e.to_string())?;
    let service = guard.as_ref().ok_or("monitor not running")?;
    service.view.reset_session();
    Ok(())
}

/// One of `24h`, `7d`, `30d`.
#[tauri::command]
pub async fn history(
    state: tauri::State<'_, GuiState>,
    range: String,
) -> Result<HistoryReport, String> {
    let db_file = state.db_file.clone();
    let (since_secs, bucket_secs) = match range.as_str() {
        "24h" => (24 * 3600, 3600),
        "7d" => (7 * 86400, 3 * 3600),
        "30d" => (30 * 86400, 86400),
        other => return Err(format!("unknown range {other:?}")),
    };
    let since = chrono::Utc::now().timestamp() - since_secs;
    tauri::async_runtime::spawn_blocking(move || {
        let conn = ollama_monitor::db::open_reader_path(&db_file).map_err(|e| format!("{e:#}"))?;
        ollama_monitor::db::history_report(&conn, since, bucket_secs).map_err(|e| format!("{e:#}"))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn sessions(state: tauri::State<'_, GuiState>) -> Result<Vec<SessionRow>, String> {
    let db_file = state.db_file.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let conn = ollama_monitor::db::open_reader_path(&db_file).map_err(|e| format!("{e:#}"))?;
        ollama_monitor::db::recent_sessions(&conn, 20).map_err(|e| format!("{e:#}"))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportResult {
    pub path: String,
    pub rows: u64,
}

/// Native save dialog, then write every recorded request as CSV.
#[tauri::command]
pub async fn export_csv(
    state: tauri::State<'_, GuiState>,
    app: AppHandle<Wry>,
) -> Result<ExportResult, String> {
    use tauri_plugin_dialog::DialogExt;

    let picked = tauri::async_runtime::spawn_blocking(move || {
        app.dialog()
            .file()
            .set_file_name("ollama-monitor-history.csv")
            .add_filter("CSV", &["csv"])
            .blocking_save_file()
    })
    .await
    .map_err(|e| e.to_string())?;

    let Some(picked) = picked else {
        return Err("cancelled".into());
    };
    let path = match picked {
        tauri_plugin_dialog::FilePath::Path(p) => p,
        other => return Err(format!("unexpected file path: {other:?}")),
    };

    let db_file = state.db_file.clone();
    let write_path = path.clone();
    let written = tauri::async_runtime::spawn_blocking(move || {
        let conn = ollama_monitor::db::open_reader_path(&db_file).map_err(|e| format!("{e:#}"))?;
        ollama_monitor::db::export_records_csv(&conn, &write_path).map_err(|e| format!("{e:#}"))
    })
    .await
    .map_err(|e| e.to_string())??;

    let path_text = path.to_string_lossy().to_string();
    tracing::info!(rows = written, path = %path_text, "history exported");
    Ok(ExportResult {
        path: path_text,
        rows: written,
    })
}

#[tauri::command]
pub fn get_settings(state: tauri::State<GuiState>) -> GuiSettings {
    state
        .settings
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppPaths {
    pub db_file: String,
    pub config_file: String,
    pub log_file: String,
}

#[tauri::command]
pub fn get_paths(state: tauri::State<GuiState>) -> AppPaths {
    AppPaths {
        db_file: state.db_file.to_string_lossy().to_string(),
        config_file: state.config_file.to_string_lossy().to_string(),
        log_file: state.log_file.to_string_lossy().to_string(),
    }
}

#[tauri::command]
pub async fn apply_settings(app: AppHandle<Wry>, settings: GuiSettings) -> Result<(), String> {
    let state = app.state::<GuiState>();
    let (old_url, old_listen) = state.service_config();
    let service_changed = old_url != settings.ollama_url || old_listen != settings.proxy_listen;
    let login_changed = {
        let s = state.settings.read().unwrap_or_else(|p| p.into_inner());
        s.launch_at_login != settings.launch_at_login
    };

    crate::settings::save(&state.settings_file, &settings)
        .map_err(|e| format!("could not save settings: {e}"))?;
    *state.settings.write().unwrap_or_else(|p| p.into_inner()) = settings.clone();

    if login_changed {
        use tauri_plugin_autostart::ManagerExt;
        let manager = app.autolaunch();
        let result = if settings.launch_at_login {
            manager.enable()
        } else {
            manager.disable()
        };
        if let Err(err) = result {
            tracing::warn!(error = %err, "launch-at-login could not be updated");
        }
    }

    if service_changed {
        tracing::info!("endpoints changed; restarting monitor core");
        start_service(&app).await;
    }
    Ok(())
}

/// Retry after a failed start (e.g. the proxy port was taken).
#[tauri::command]
pub async fn retry_start(app: AppHandle<Wry>) -> Result<(), String> {
    start_service(&app).await;
    let state = app.state::<GuiState>();
    match state
        .bind_error
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
    {
        Some(err) => Err(err),
        None => Ok(()),
    }
}
