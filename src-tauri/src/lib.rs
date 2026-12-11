mod caret;
mod clipboard;
mod commands;
mod crypto;
mod db;
mod embed;
mod focus;
#[cfg(test)]
mod history_benchmark;
mod indexer;
mod model;
mod ocr;
mod position;
mod richtext;
mod shortcut;
#[cfg(test)]
mod smoke;
mod startup;
mod updater;

use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Emitter, Manager, WindowEvent,
};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};

use db::DbState;

/// Serializes the tests that take over the real system clipboard.
///
/// The clipboard is a single global resource and `cargo test` runs tests in
/// parallel, so without this the live tests clobber each other's payloads and
/// steal each other's `OpenClipboard` handle. Poisoning is ignored: one failing
/// test must not cascade into the rest.
#[cfg(test)]
pub(crate) fn clipboard_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Show and focus the main window.
fn show_window(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        // Snapshot whatever app is currently focused *before* Clipster steals
        // it, so a click-to-paste can hand focus back to it later. Skipped
        // when already visible so we don't capture Clipster itself.
        if !win.is_visible().unwrap_or(false) {
            focus::capture(app);
            // Place it while it's still hidden, so it never appears at the old
            // spot and then jumps.
            position::place(app, &win);
        }
        let _ = win.show();
        let _ = win.set_focus();
    }
}

/// Toggle the main window's visibility (hotkey + tray left-click).
fn toggle_window(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        if win.is_visible().unwrap_or(false) {
            let _ = win.hide();
        } else {
            focus::capture(app);
            position::place(app, &win);
            let _ = win.show();
            let _ = win.set_focus();
        }
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let mut builder = tauri::Builder::default();
    let show_on_launch = startup::should_show_window(std::env::args_os());

    // Single-instance guard. If Clipster is already running, a second launch
    // just surfaces the existing window (via the callback) and then exits. An
    // automatic startup invocation is the exception: it must not steal focus
    // from the user if Clipster is already running.
    // Without this, a rival process would fight over the OS clipboard — two
    // `clipboard-master` monitors both `OpenClipboard` on every change and
    // block each other, so neither records — and each instance emits
    // `clips-changed` only to its own WebView, leaving the window the user is
    // looking at perpetually stale/empty.
    //
    // Skipped when CLIPSTER_DATA_DIR is set (portable / test mode) so isolated
    // test instances can coexist with a real, running Clipster.
    if std::env::var_os("CLIPSTER_DATA_DIR").is_none() {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            if startup::should_show_window(argv) {
                show_window(app);
            }
        }));
    }

    builder
        .plugin(
            tauri_plugin_autostart::Builder::new()
                .arg(startup::AUTOSTART_ARG)
                .build(),
        )
        .plugin(tauri_plugin_opener::init())
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, _shortcut, event| {
                    // Only one shortcut is ever registered, so any press toggles.
                    if event.state == ShortcutState::Pressed {
                        toggle_window(app);
                    }
                })
                .build(),
        )
        .invoke_handler(tauri::generate_handler![
            commands::search_clips,
            commands::search_clips_page,
            commands::recent_clips,
            commands::paste_clip,
            commands::paste_edited_clip,
            commands::get_clip_image,
            commands::toggle_pin,
            commands::delete_clip,
            commands::clear_unpinned,
            commands::add_label,
            commands::remove_label,
            commands::list_labels,
            commands::rename_label,
            commands::delete_label,
            commands::get_settings,
            commands::set_ocr_enabled,
            commands::ocr_pending_count,
            commands::set_embeddings_enabled,
            commands::embedding_status,
            commands::set_retention,
            commands::set_clear_on_exit,
            commands::set_window_at_cursor,
            commands::set_frecency_enabled,
            commands::set_list_pane_width,
            commands::get_launch_at_startup,
            commands::set_launch_at_startup,
            commands::get_shortcut,
            commands::set_shortcut,
            commands::about_info,
            commands::check_for_update,
            commands::install_update,
        ])
        .on_window_event(|window, event| {
            // Closing the window hides Clipster to the tray instead of quitting.
            if let WindowEvent::CloseRequested { api, .. } = event {
                let _ = window.hide();
                api.prevent_close();
            }
        })
        .setup(move |app| {
            // --- Storage ------------------------------------------------------
            // Data lives in %APPDATA%\clipster (and the platform equivalents).
            // We derive it from the OS roaming data base rather than
            // app_data_dir() so the folder is named "clipster" instead of the
            // reverse-DNS bundle identifier (com.eapolinario.clipster).
            //
            // CLIPSTER_DATA_DIR overrides the location (portable mode / tests);
            // when set, the legacy-folder migration below is skipped so we never
            // touch the user's real store.
            let data_dir_override = std::env::var_os("CLIPSTER_DATA_DIR");
            let data_dir = match &data_dir_override {
                Some(path) => std::path::PathBuf::from(path),
                None => app.path().data_dir()?.join("clipster"),
            };
            // One-time migration: older builds stored data under the
            // identifier-named folder (app_data_dir = <base>\com.eapolinario.clipster).
            // If that legacy folder exists and the new one doesn't, move it over.
            if data_dir_override.is_none() {
                let legacy_dir = app.path().app_data_dir()?;
                if legacy_dir != data_dir && legacy_dir.exists() && !data_dir.exists() {
                    if let Some(parent) = data_dir.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    if let Err(e) = std::fs::rename(&legacy_dir, &data_dir) {
                        eprintln!(
                            "clipster: could not migrate data from {} to {}: {e}",
                            legacy_dir.display(),
                            data_dir.display()
                        );
                    }
                }
            }
            std::fs::create_dir_all(&data_dir)?;
            let images_dir = data_dir.join("images");
            std::fs::create_dir_all(&images_dir)?;
            // Data key for at-rest encryption: generated once and sealed with
            // Windows DPAPI under the current user (see `crypto`).
            let key = crypto::load_or_create_key(&data_dir)?;
            let cipher = std::sync::Arc::new(crypto::Cipher::new(&key));
            let db = DbState::open(&data_dir.join("clipster.db"), &images_dir, cipher)?;
            app.manage(db.clone());

            // Tracks the previously focused app, for click-to-paste (see `focus.rs`).
            app.manage(focus::FocusState::default());

            // One in-app update at a time, and whether Clipster is quitting for
            // the installer (see `updater.rs`).
            app.manage(updater::UpdateState::default());

            // Reads the caret of that app so the window opens where the paste
            // will land rather than where the mouse happens to be. Started here
            // so the UI Automation client is warm before the first summon.
            app.manage(caret::CaretService::spawn());

            // --- Background indexer (opt-in OCR + semantic embeddings) -------
            let model_dir = data_dir.join("models").join(embed::MODEL_ID);
            let indexer = indexer::spawn(app.handle().clone(), db.clone(), model_dir);
            app.manage(indexer.clone());

            // --- Event-driven clipboard monitor ------------------------------
            clipboard::spawn_monitor(app.handle().clone(), db, indexer);

            // --- Global toggle hotkey (user-configurable; default Ctrl+Shift+V)
            // Read the persisted binding; fall back to the default when it's
            // unset or no longer parses (e.g. an older/renamed key token). The
            // temporary `State` borrow is dropped at the end of the statement.
            let accel = app
                .state::<DbState>()
                .shortcut()
                .unwrap_or_else(|_| shortcut::DEFAULT_SHORTCUT.to_string());
            let toggle_shortcut = shortcut::parse(&accel).unwrap_or_else(|e| {
                eprintln!("clipster: stored hotkey \"{accel}\" is invalid ({e}); using default");
                shortcut::parse(shortcut::DEFAULT_SHORTCUT).expect("default hotkey must parse")
            });
            // A hotkey conflict (e.g. another app already holds it) shouldn't stop
            // Clipster from running; the tray and window still work, and the user
            // can pick a different binding in Settings.
            if let Err(e) = app.global_shortcut().register(toggle_shortcut) {
                eprintln!("clipster: could not register global hotkey ({accel}): {e}");
            }
            // Remember what's registered so a later rebind knows what to release.
            app.manage(shortcut::ActiveShortcut(std::sync::Mutex::new(
                toggle_shortcut,
            )));

            // --- System tray --------------------------------------------------
            let show_item = MenuItem::with_id(app, "show", "Show Clipster", true, None::<&str>)?;
            let about_item = MenuItem::with_id(app, "about", "About Clipster", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show_item, &about_item, &quit_item])?;

            let mut tray = TrayIconBuilder::new()
                .tooltip("Clipster")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => show_window(app),
                    "about" => {
                        show_window(app);
                        let _ = app.emit("open-about", ());
                    }
                    "quit" => app.exit(0),
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        toggle_window(tray.app_handle());
                    }
                });
            if let Some(icon) = app.default_window_icon() {
                tray = tray.icon(icon.clone());
            }
            tray.build(app)?;

            // The configured window starts hidden so an automatic login launch
            // can never flash or steal focus. Preserve normal launch behavior
            // by surfacing it explicitly once setup is complete.
            if show_on_launch {
                show_window(app.handle());
            }

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while running tauri application")
        .run(|app_handle, event| {
            // Honor the "clear on exit" privacy setting: wipe unpinned history
            // once the event loop has fully exited. An update quits Clipster
            // only so the installer can replace it, so that exit keeps history.
            if let tauri::RunEvent::Exit = event {
                let updating = app_handle
                    .try_state::<updater::UpdateState>()
                    .is_some_and(|state| state.restarting());
                if let Some(db) = app_handle.try_state::<DbState>() {
                    if !updating && db.clear_on_exit().unwrap_or(false) {
                        let _ = db.clear_unpinned();
                    }
                }
            }
        });
}
