// Fluence Windows - Main entry point
// Initializes Tauri v2 app, registers all IPC commands, sets up tray,
// hotkey, SQLite history, and handles first-run wizard detection.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![allow(
    clippy::needless_range_loop,
    clippy::needless_borrow,
    clippy::too_many_arguments
)]

mod account_scope;
mod acl;
mod agent;
mod agents;
mod app_icon;
mod applog;
mod audio;
mod auto_learn;
mod autostart;
mod clipboard;
mod credentials;
mod dictionary;
mod ducking;
mod file_export;
mod foreground;
mod history;
mod hotkey;
mod http_client;
mod installed_apps;
mod offline_downloader;
mod offline_transcribe;
mod overlay;
mod prompts;
mod settings;
mod snippets;
mod spoken_format;
mod suggestion;
// Sync layer. The Phase 7 scheduler, stores, and commands are live; the
// remaining dead-code seams (user resolution of quarantine, the future
// settings-toggle row API, and command variants used only from tests) are
// allowed until their owning features are wired.
mod silence_gate;
#[allow(dead_code)]
mod sync;
mod transcribe;
mod tray;
mod workflow;

use tauri::{Emitter, Manager};
use tauri_plugin_notification::NotificationExt;

#[tauri::command]
fn get_app_version(app: tauri::AppHandle) -> String {
    app.package_info().version.to_string()
}

pub fn run() {
    // env_logger writes to stderr; this tees the same records into
    // %LOCALAPPDATA%\Fluence\fluence.log so a packaged build (which has no
    // console to read) can still be diagnosed. Must run exactly once.
    applog::init();

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            log::info!("Second instance launched.");
            if let Some(wiz) = app.get_webview_window("wizard") {
                if wiz.is_visible().unwrap_or(false) {
                    let _ = wiz.unminimize();
                    let _ = wiz.set_focus();
                    return;
                }
            }
            if let Some(win) = app.get_webview_window("main") {
                let _ = win.show();
                let _ = win.set_focus();
                let _ = win.emit("window-visibility", true);
            }
        }))
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_fs::init())
        .on_window_event(|window, event| {
            match event {
                tauri::WindowEvent::CloseRequested { api, .. } => {
                    if window.label() == "wizard" {
                        // Never hide an unfinished wizard silently: ask the UI,
                        // which offers Keep Setting Up / Skip Setup.
                        let _ = window.emit_to("wizard", "wizard-close-requested", ());
                        api.prevent_close();
                        return;
                    }
                    // Pause canvas animations before hiding window
                    let _ = window.emit("window-visibility", false);
                    let _ = window.hide();
                    api.prevent_close();
                }
                tauri::WindowEvent::Focused(true) => {
                    // Resume animations when window gains focus (e.g. restored from minimize)
                    let _ = window.emit("window-visibility", true);
                }
                _ => {}
            }
        })
        .setup(|app| {
            // Initialize SQLite history DB
            if let Err(e) = history::init_db() {
                log::error!("Failed to init history DB: {}", e);
            }

            // Set up system tray
            if let Err(e) = tray::setup_tray(app.handle()) {
                log::error!("Failed to set up tray: {}", e);
            }

            // Load settings
            let app_settings = settings::load_settings().unwrap_or_default();

            // One-time first-run notification that Fluence is running in the tray (after setup is finished)
            if !app_settings.first_run {
                if let Ok(cfg_dir) = app.path().app_config_dir() {
                    let flag = cfg_dir.join("tray_notified.flag");
                    if !flag.exists() {
                        if let Err(e) = app
                            .notification()
                            .builder()
                            .title("Fluence is ready")
                            .body(
                                "Running in the system tray. Press your hotkey to start voice typing.",
                            )
                            .show()
                        {
                            log::warn!("Failed to show first-run tray notification: {}", e);
                        } else if let Err(e) =
                            std::fs::create_dir_all(&cfg_dir).and_then(|_| std::fs::write(&flag, "1"))
                        {
                            log::warn!("Failed to write tray notification flag file: {}", e);
                        }
                    }
                }
            }

            // Recover any background-app audio left ducked by a prior crash.
            ducking::replay_on_launch();

            // Expire stale suggestions at startup
            if app_settings.auto_learn_enabled {
                match suggestion::expire_stale_suggestions() {
                    Ok(count) if count > 0 => {
                        log::info!("Expired {} stale suggestions at startup", count);
                    }
                    Err(e) => {
                        log::warn!("Failed to expire stale suggestions: {}", e);
                    }
                    _ => {}
                }
            }

            // Register global hotkeys
            if let Err(e) = hotkey::register_hotkeys(
                app.handle(),
                &app_settings.hotkey,
                &app_settings.recording_mode,
                &app_settings.agent_hotkey,
                &app_settings.agent_recording_mode,
            ) {
                log::warn!("Failed to register hotkeys: {}", e);
            }

            // Start the background sync scheduler (Phase 7)
            let scheduler = sync::scheduler::Scheduler::spawn(app.handle().clone());
            app.manage(scheduler);

            // Determine which window to show on startup
            if app_settings.first_run {
                // Show setup wizard and notify frontend to start animations
                if let Some(win) = app.get_webview_window("wizard") {
                    let _ = win.show();
                    let _ = win.set_focus();
                    let _ = win.emit("window-visibility", true);
                }
            } else {
                // App runs in background - main window only shows from tray
                log::info!("Fluence started in background (tray)");
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            // Settings
            settings::get_settings,
            settings::update_settings,
            // Credentials
            credentials::save_api_key,
            credentials::get_api_key,
            credentials::delete_api_key,
            // Dictionary
            dictionary::get_dictionary,
            dictionary::add_dictionary_entry,
            dictionary::update_dictionary_entry,
            dictionary::set_dictionary_entry_enabled,
            dictionary::delete_dictionary_entry,
            dictionary::import_dictionary,
            dictionary::import_dictionary_report,
            dictionary::read_import_file,
            dictionary::export_dictionary,
            // Text expansion (snippets)
            snippets::get_snippets,
            snippets::set_snippets_enabled,
            snippets::add_snippet,
            snippets::update_snippet,
            snippets::set_snippet_enabled,
            snippets::delete_snippet,
            // Audio
            audio::list_audio_devices,
            audio::start_recording,
            audio::stop_recording,
            audio::is_recording,
            audio::cleanup_debug_recordings,
            // Transcription
            transcribe::transcribe_audio,
            transcribe::fetch_models,
            transcribe::fetch_stt_models,
            transcribe::test_stt_connection,
            // Agent
            agent::execute_agent_command,
            agent::execute_agent_command_secure,
            agent::test_llm_connection,
            // Custom agents board (Slice 4b, additive)
            agents::get_agents,
            agents::save_agent,
            agents::delete_agent,
            agents::set_default_agent,
            // One-tap legacy Agent/Style claim (explicit ownership transfer only)
            agents::claim_legacy_agent,
            // Custom AI cleanup prompts (Slice 4b, additive)
            prompts::get_prompts,
            prompts::save_prompt_style,
            prompts::delete_prompt_style,
            prompts::claim_legacy_prompt_style,
            prompts::set_prompt_override,
            prompts::clear_prompt_override,
            // Clipboard
            clipboard::inject_text,
            clipboard::copy_text,
            clipboard::execute_keyboard_action,
            clipboard::grab_active_selection,
            // History
            history::get_history,
            history::save_history_entry,
            history::delete_history_entry,
            history::clear_history,
            history::get_history_stats,
            history::get_weekly_activity,
            // Native text exports (history + dictionary)
            file_export::save_export_file,
            // Foreground app icon (overlay chip)
            app_icon::get_foreground_app_icon,
            // Installed apps enumeration (AI Post Processing picker)
            installed_apps::list_installed_apps,
            // Overlay
            overlay::show_overlay,
            overlay::hide_overlay,
            overlay::set_overlay_style,
            overlay::set_agent_picker_geometry,
            overlay::show_main_window,
            overlay::show_wizard_window,
            overlay::close_wizard,
            overlay::hide_main_window,
            overlay::minimize_main_window,
            overlay::toggle_maximize_main_window,
            overlay::minimize_wizard,
            // Hotkey
            hotkey::update_hotkeys,
            hotkey::get_hotkey_state,
            // End-to-end workflows
            workflow::stop_and_transcribe_recording,
            workflow::finish_transcription_flow,
            workflow::retry_transcription_flow,
            // Autostart
            autostart::set_autostart,
            // Offline ASR manager
            offline_downloader::download_offline_model,
            offline_downloader::get_offline_model_status,
            offline_downloader::cancel_offline_download,
            offline_downloader::delete_offline_model,
            // Moonshine v2 streaming offline ASR (small/medium)
            offline_downloader::download_moonshine_v2_small_model,
            offline_downloader::get_moonshine_v2_small_model_status,
            offline_downloader::delete_moonshine_v2_small_model,
            offline_downloader::download_moonshine_v2_medium_model,
            offline_downloader::get_moonshine_v2_medium_model_status,
            offline_downloader::delete_moonshine_v2_medium_model,
            // TinyASR offline ASR (Everyday)
            offline_downloader::download_tinyasr_model,
            offline_downloader::get_tinyasr_model_status,
            offline_downloader::delete_tinyasr_model,
            // Suggestions (auto-learn)
            suggestion::get_suggestions,
            suggestion::accept_suggestion_command,
            suggestion::dismiss_suggestion_command,
            suggestion::clear_dismissed_suggestions_command,
            suggestion::get_dismissed_count,
            suggestion::expire_stale_suggestions_command,
            suggestion::get_learning_suggestions,
            suggestion::get_auto_accepted_suggestions,
            suggestion::revert_auto_accepted_suggestion,
            // Sync
            sync::scheduler::sync_get_status,
            sync::scheduler::sync_toggle,
            sync::scheduler::sync_run_now,
            sync::scheduler::sync_sign_in,
            sync::scheduler::sync_sign_out,
            // Account-level combined statistics
            sync::scheduler::get_account_stats,
            sync::stores::get_account_activity,
            // Misc
            get_app_version,
        ])
        .build(tauri::generate_context!())
        .expect("error while building Fluence");

    app.run(|_app, event| {
        // Tray Quit calls app.exit(0), which fires ExitRequested. Window close only hides
        // to tray, so this is the only real exit - un-duck before the process leaves.
        if let tauri::RunEvent::ExitRequested { .. } = event {
            ducking::restore();
            offline_transcribe::shutdown_server();
        }
    });
}

fn main() {
    run();
}
