//! Tray (status item): show window, pause, reset, quit; live tok/s in the menu bar.

use tauri::menu::{CheckMenuItem, MenuBuilder, MenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Manager, Wry};

pub struct TrayState {
    pub pause: CheckMenuItem<Wry>,
}

pub fn install(app: &AppHandle) -> Result<(), Box<dyn std::error::Error>> {
    let show = MenuItem::with_id(app, "show", "Show Dashboard", true, None::<&str>)?;
    let pause =
        CheckMenuItem::with_id(app, "pause", "Pause Monitoring", true, false, None::<&str>)?;
    let reset = MenuItem::with_id(app, "reset", "Reset Session", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit Ollama Monitor", true, None::<&str>)?;

    let menu = MenuBuilder::new(app)
        .item(&show)
        .separator()
        .item(&pause)
        .item(&reset)
        .separator()
        .item(&quit)
        .build()?;

    let icon = app
        .default_window_icon()
        .cloned()
        .ok_or("no default window icon")?;

    let tray = TrayIconBuilder::with_id("main")
        .icon(icon)
        .menu(&menu)
        .tooltip("Ollama Monitor")
        .show_menu_on_left_click(true)
        .build(app)?;

    tray.on_menu_event(|app, event| {
        let state = app.state::<TrayState>();
        match event.id().as_ref() {
            "show" => {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.show();
                    let _ = window.unminimize();
                    let _ = window.set_focus();
                }
            }
            "pause" => {
                let gui = app.state::<crate::GuiState>();
                if let Some(view) = gui
                    .service
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_ref()
                {
                    view.view.toggle_pause();
                    let paused = view.view.read().paused;
                    let _ = state.pause.set_checked(paused);
                } else {
                    let _ = state.pause.set_checked(false);
                }
            }
            "reset" => {
                let gui = app.state::<crate::GuiState>();
                if let Some(view) = gui
                    .service
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_ref()
                {
                    view.view.reset_session();
                }
            }
            "quit" => {
                app.exit(0);
            }
            _ => {}
        }
    });

    app.manage(TrayState { pause });
    Ok(())
}

/// Menu-bar title + tooltip + pause checkbox, run on the main thread.
pub fn update(app: &AppHandle, tok_per_sec: f64, requests_1m: u64, paused: bool, reachable: bool) {
    let title = if !reachable {
        "—".to_string()
    } else if tok_per_sec > 0.0 {
        format!("{tok_per_sec:.1} t/s")
    } else if requests_1m > 0 {
        format!("{requests_1m} req")
    } else {
        "idle".to_string()
    };
    let tooltip = if paused {
        "Ollama Monitor — paused".to_string()
    } else {
        format!("Ollama Monitor — {requests_1m} requests in the last minute")
    };

    let handle = app.clone();
    let _ = handle.clone().run_on_main_thread(move || {
        if let Some(tray) = handle.tray_by_id("main") {
            let _ = tray.set_title(Some(&title));
            let _ = tray.set_tooltip(Some(&tooltip));
        }
        if let Some(state) = handle.try_state::<TrayState>() {
            let _ = state.pause.set_checked(paused);
        }
    });
}
