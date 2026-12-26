mod actions;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod apple_intelligence;
mod audio_feedback;
pub mod audio_toolkit;
mod autostart;
mod catalog;
mod chinese_script;
pub mod cli;
mod clipboard;
mod commands;
pub mod companion;
pub mod engine_supervisor;
mod helpers;
mod hindi_script;
mod input;
mod legacy_migration;
mod llm_client;
pub mod local_llm;
mod managers;
mod meetings;
mod memory;
mod notification_permission;
#[cfg(target_os = "macos")]
mod notify;
mod number_format;
mod overlay;
mod paste_tx;
mod persistent_notice;
pub mod portable;
pub mod post_process_runs;
mod secure_input;
mod settings;
mod shortcut;
mod signal_handle;
mod stall_watchdog;
mod transcription_coordinator;
mod tray;
mod tray_i18n;
mod utils;

pub use cli::CliArgs;
#[cfg(debug_assertions)]
use specta_typescript::{BigIntExportBehavior, Typescript};
use tauri_specta::{collect_commands, collect_events, Builder};
pub use utils::env_flag_enabled;

use env_filter::Builder as EnvFilterBuilder;
use managers::audio::AudioRecordingManager;
use managers::history::HistoryManager;
use managers::model::ModelManager;
use managers::transcription::TranscriptionManager;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;
use tauri::image::Image;
pub use transcription_coordinator::TranscriptionCoordinator;

use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Emitter, Listener, Manager};
use tauri_plugin_autostart::MacosLauncher;
use tauri_plugin_log::{Builder as LogBuilder, RotationStrategy, Target, TargetKind};

use crate::settings::get_settings;

// Global atomic to store the file log level filter
// We use u8 to store the log::LevelFilter as a number
pub static FILE_LOG_LEVEL: AtomicU8 = AtomicU8::new(log::LevelFilter::Debug as u8);

/// When `true`, log records are also forwarded to the webview via the
/// `log://log` event for the debug panel's live log viewer. Gated on debug
/// mode - the live log viewer is its only consumer and only exists in debug
/// mode - so normal runs never broadcast log records (which can include file
/// paths or transcribed text) onto the frontend event bus. Synced at startup
/// and whenever debug mode is toggled (see `shortcut::change_debug_mode_setting`).
pub static WEBVIEW_LOG_STREAMING: AtomicBool = AtomicBool::new(false);

fn level_filter_from_u8(value: u8) -> log::LevelFilter {
    match value {
        0 => log::LevelFilter::Off,
        1 => log::LevelFilter::Error,
        2 => log::LevelFilter::Warn,
        3 => log::LevelFilter::Info,
        4 => log::LevelFilter::Debug,
        5 => log::LevelFilter::Trace,
        _ => log::LevelFilter::Trace,
    }
}

fn build_console_filter() -> env_filter::Filter {
    let mut builder = EnvFilterBuilder::new();

    match std::env::var("RUST_LOG") {
        Ok(spec) if !spec.trim().is_empty() => {
            if let Err(err) = builder.try_parse(&spec) {
                log::warn!(
                    "Ignoring invalid RUST_LOG value '{}': {}. Falling back to info-level console logging",
                    spec,
                    err
                );
                builder.filter_level(log::LevelFilter::Info);
            }
        }
        _ => {
            builder.filter_level(log::LevelFilter::Info);
        }
    }

    builder.build()
}

pub(crate) fn show_main_window(app: &AppHandle) {
    if let Some(main_window) = app.get_webview_window("main") {
        if let Err(e) = main_window.unminimize() {
            log::error!("Failed to unminimize webview window: {}", e);
        }
        let shown = main_window.show().is_ok();
        if let Err(e) = main_window.set_focus() {
            log::error!("Failed to focus webview window: {}", e);
        }
        #[cfg(target_os = "macos")]
        {
            if let Err(e) = app.set_activation_policy(tauri::ActivationPolicy::Regular) {
                log::error!("Failed to set activation policy to Regular: {}", e);
            }
        }
        // AUD-03: tell the frontend the main window is visible. The
        // webview's document.visibilityState is unreliable while hidden
        // (tauri#10592), so src/lib/windowVisibility.ts is fed from this
        // event instead and every notifyDesktop gate reads it. Emitted on
        // every show call; the frontend store dedupes same-state repeats.
        if shown {
            if let Err(e) = app.emit("main-window-shown", ()) {
                log::error!("Failed to emit main-window-shown: {}", e);
            }
        }
        return;
    }

    let webview_labels = app.webview_windows().keys().cloned().collect::<Vec<_>>();
    log::error!(
        "Main window not found. Webview labels: {:?}",
        webview_labels
    );
}

/// Choose the macOS activation policy the process *launches* with.
///
/// Must run between `build()` and `run()`: that is the only point where
/// `App::set_activation_policy` sets tao's initial policy, which
/// `applicationDidFinishLaunching` then applies directly. Calling the
/// `AppHandle` variant from `setup` (which Tauri runs on `RunEvent::Ready`,
/// i.e. after launch) is instead a runtime Regular → Accessory demotion of an
/// already-activated foreground app - the transition Apple documents as
/// unreliable, and what left a Dock icon behind for start-hidden and
/// login-item launches on macOS 26+ (#1787). Launching as Accessory avoids the
/// transition entirely; showing the window later promotes to Regular, which is
/// the supported direction.
///
/// Mirrors the show-window decision in `setup`: the app launches without a
/// Dock icon only when it will start hidden (setting or `--start-hidden`) AND a
/// tray icon is available (setting and not `--no-tray`). With no tray the Dock
/// icon stays as the only way back into the app (#903). Headless one-shot
/// runs are left alone.
#[cfg(target_os = "macos")]
fn apply_startup_activation_policy(app: &mut tauri::App, headless_mode: bool) {
    if headless_mode {
        return;
    }

    let cli_args = app.state::<CliArgs>().inner().clone();
    let settings = settings::get_settings(app.handle());

    let should_hide = settings.start_hidden || cli_args.start_hidden;
    let tray_available = settings.show_tray_icon && !cli_args.no_tray;

    if should_hide && tray_available {
        log::info!("Starting hidden with tray available: launching as Accessory (no Dock icon)");
        app.set_activation_policy(tauri::ActivationPolicy::Accessory);
    }
}

#[allow(unused_variables)]
fn should_force_show_permissions_window(app: &AppHandle) -> bool {
    #[cfg(target_os = "windows")]
    {
        let model_manager = app.state::<Arc<ModelManager>>();
        let has_downloaded_models = model_manager
            .get_available_models()
            .iter()
            .any(|model| model.is_downloaded);

        if !has_downloaded_models {
            return false;
        }

        let status = commands::audio::get_windows_microphone_permission_status();
        if status.supported && status.overall_access == commands::audio::PermissionAccess::Denied {
            log::info!(
                "Windows microphone permissions are denied; forcing main window visible for onboarding"
            );
            return true;
        }
    }

    false
}

/// Tauri keys managed state by the exact resolved type. Every consumer of
/// the swap manager (the dictation stop path in actions.rs and the
/// delete_model/delete_local_llm_model commands) resolves
/// `Arc<LlmManager>`, so the managed value MUST be the Arc wrapper: a
/// bare `LlmManager` registration compiles fine, then panics at
/// `app.state::<Arc<LlmManager>>()` ("state not found for type") and
/// errors on the delete commands ("state not managed") at runtime. The
/// managed_state_tests::local_llm_manager_is_managed_as_arc regression
/// test pins this contract through this same helper.
fn manage_local_llm<R: tauri::Runtime>(app_handle: &tauri::AppHandle<R>) {
    app_handle.manage(Arc::new(local_llm::manager::LlmManager::new()));
}

fn initialize_core_logic(app_handle: &AppHandle) {
    // Note: Enigo (keyboard/mouse simulation) is NOT initialized here.
    // The frontend is responsible for calling the `initialize_enigo` command
    // after onboarding completes. This avoids triggering permission dialogs
    // on macOS before the user is ready.

    // Initialize the managers. The audio recorder receives the streaming router
    // explicitly, so always-on microphone startup can wire live-preview frames
    // even before Tauri state is populated.
    let model_manager =
        Arc::new(ModelManager::new(app_handle).expect("Failed to initialize model manager"));
    let transcription_manager = Arc::new(
        TranscriptionManager::new(app_handle, model_manager.clone())
            .expect("Failed to initialize transcription manager"),
    );
    let recording_manager = Arc::new(
        AudioRecordingManager::new(app_handle, transcription_manager.stream_router())
            .expect("Failed to initialize recording manager"),
    );
    let history_manager =
        Arc::new(HistoryManager::new(app_handle).expect("Failed to initialize history manager"));

    // Apply accelerator preferences before any model loads
    managers::transcription::apply_accelerator_settings(app_handle);

    // Add managers to Tauri's managed state
    app_handle.manage(recording_manager.clone());
    app_handle.manage(model_manager.clone());
    app_handle.manage(transcription_manager.clone());
    app_handle.manage(history_manager.clone());
    manage_local_llm(app_handle);
    app_handle.manage(tray::TrayState::new());
    app_handle.manage(tray::TrayRamRefresh::new());
    app_handle.manage(tray::TrayHistory::new());

    // Companion devices (phones as remote mics). Honors the OFF-by-default
    // setting: an inert manager with no listener/threads until enabled.
    companion::init(app_handle);

    #[cfg(target_os = "macos")]
    {
        let app = app_handle.clone();
        notify::listen(move |activation| persistent_notice::activated(&app, activation));
    }

    // Also rescues a recording cut short by a crash or a forced quit.
    meetings::init(app_handle);

    // KB-301: the stall watchdog (toggleable, default on). Probes the core
    // companion locks every few seconds ON THROWAWAY THREADS; a strand
    // becomes a logged error, a notification, and a self-restart instead
    // of a force-quit freeze for the user.
    stall_watchdog::start(app_handle.clone());

    // KB-010: watch the lid (clamshell) state so a warm always-on stream
    // re-resolves the desired microphone the moment the lid flips, instead
    // of waiting for the next recording. macOS-only (a no-op elsewhere);
    // the guarded restart lives in the recording manager.
    {
        let rm_for_lid = recording_manager.clone();
        crate::helpers::clamshell::spawn_clamshell_watcher(move || {
            rm_for_lid.handle_clamshell_change();
        });
    }

    // Note: Shortcuts are NOT initialized here.
    // The frontend is responsible for calling the `initialize_shortcuts` command
    // after permissions are confirmed (on macOS) or after onboarding completes.
    // This matches the pattern used for Enigo initialization.

    // Set up signal handlers for toggling transcription. On Linux, SIGUSR1 is
    // deliberately not handled - it belongs to WebKitGTK's garbage collector
    // (#1660) - see signal_handle.rs.
    #[cfg(unix)]
    signal_handle::setup_signal_handler(app_handle.clone());

    // The macOS activation policy for a start-hidden launch is applied before
    // the event loop runs (see `apply_startup_activation_policy`), not here:
    // by the time `setup` runs the app has already launched as a Regular
    // (Dock) app, and demoting it at runtime is unreliable (#1787).

    // Get the current theme to set the appropriate initial icon
    let initial_theme = tray::get_current_theme(app_handle);

    // Choose the appropriate initial icon based on theme
    let initial_icon_path = tray::get_icon_path(initial_theme, tray::TrayIconState::Idle, false);

    let mut tray_builder = TrayIconBuilder::new()
        .icon(
            Image::from_path(
                app_handle
                    .path()
                    .resolve(initial_icon_path, tauri::path::BaseDirectory::Resource)
                    .unwrap(),
            )
            .unwrap(),
        )
        .tooltip(tray::tray_tooltip())
        .icon_as_template(true);

    // Windows notification-area convention: left click opens the app, right click
    // shows the menu. Elsewhere (macOS menu bar, Linux) the menu stays on left click.
    #[cfg(target_os = "windows")]
    {
        tray_builder = tray_builder
            .show_menu_on_left_click(false)
            .on_tray_icon_event(|tray, event| {
                use tauri::tray::{MouseButton, MouseButtonState, TrayIconEvent};
                let opens_window = matches!(
                    event,
                    TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } | TrayIconEvent::DoubleClick {
                        button: MouseButton::Left,
                        ..
                    }
                );
                if opens_window {
                    show_main_window(tray.app_handle());
                }
            });
    }
    #[cfg(not(target_os = "windows"))]
    {
        tray_builder = tray_builder.show_menu_on_left_click(true);
    }

    let tray = tray_builder
        .on_menu_event(|app, event| match event.id.as_ref() {
            "settings" => {
                show_main_window(app);
            }
            "secure_input_warning" => {
                // Full explanation lives in the settings-window banner
                show_main_window(app);
            }
            "check_updates" => {
                // The frontend (App-level request-update-check listener)
                // runs the in-app update flow: check the releases endpoint,
                // confirm, download, install, relaunch. The confirm toast
                // renders in the main window's webview, and that window is
                // hidden (not destroyed) on close, so a tray click with the
                // window hidden would show the toast nowhere: reveal the
                // window first, exactly like the settings item.
                show_main_window(app);
                if let Err(err) = app.emit("request-update-check", ()) {
                    log::error!("Failed to emit request-update-check: {err}");
                }
            }
            "meeting_toggle" => meetings::toggle(app),
            "meeting_pill_toggle" => meetings::toggle_pill(app),
            "copy_last_transcript" => {
                tray::copy_last_transcript(app);
            }
            // Recent Dictations submenu (W1-L8): copies that entry's FINAL
            // text (post-processed when present, else raw). tray owns the
            // snapshot lookup and the clipboard write.
            id if id.starts_with("history_copy:") => match tray::parse_history_copy_id(id) {
                Some(entry_id) => tray::copy_recent_dictation(app, entry_id),
                None => log::warn!("Ignoring malformed tray history-copy id: {id}"),
            },
            "unload_model" => {
                let transcription_manager = app.state::<Arc<TranscriptionManager>>();
                if !transcription_manager.is_model_loaded() {
                    log::warn!("No model is currently loaded.");
                    return;
                }
                // KB-220: refuse the unload while a dictation session is
                // live (recording or the stop pipeline still working).
                // Unloading mid-session kills the streaming worker, drops
                // every fed frame, and leaves the stop pipeline's batch
                // fallback to die at transcribe_audio's residency check -
                // the full dictation lost to one tray click. No NoticeCode
                // fits this refusal honestly (BindingBusy is about hotkey
                // bindings), so the surface is the honest one: nothing
                // happens while dictating, the model stays loaded, and the
                // refusal is logged. The batch path itself also re-loads on
                // demand now (transcribe_audio), so even a refusal that
                // races the stop recovers the audio.
                if commands::models::dictation_session_live(app) {
                    log::warn!("Refusing tray model unload: a dictation session is live (KB-220).");
                    return;
                }
                transcription_manager.request_unload();
                log::info!("Model unloaded via tray.");
            }
            // "Unload After" presets persist immediately through the same
            // setting the app uses (the set_model_unload_timeout command's
            // write path); "custom" opens Settings focused on the custom
            // seconds field.
            id if id.starts_with("unload_after:") => {
                let selection = id.strip_prefix("unload_after:").unwrap().to_string();
                let app_clone = app.clone();
                std::thread::spawn(move || {
                    if selection == "custom" {
                        show_main_window(&app_clone);
                        let _ = app_clone.emit("open-settings-unload-timeout", ());
                        return;
                    }
                    let value = if selection == "never" {
                        settings::ModelUnloadTimeout::Never
                    } else {
                        match selection
                            .parse::<u64>()
                            .ok()
                            .and_then(settings::ModelUnloadTimeout::from_preset_seconds)
                        {
                            Some(value) => value,
                            None => {
                                log::warn!(
                                    "Ignoring unknown tray unload-after preset: {}",
                                    selection
                                );
                                return;
                            }
                        }
                    };
                    commands::transcription::set_model_unload_timeout(app_clone.clone(), value);
                    log::info!("Model unload timeout set to {:?} via tray.", value);
                    let _ = tray::update_tray_menu(&app_clone);
                });
            }
            "cancel" => {
                use crate::utils::cancel_current_operation;

                // Use centralized cancellation that handles all operations
                cancel_current_operation(app);
            }
            "quit" => {
                app.exit(0);
            }
            id if id.starts_with("model_select:") => {
                let model_id = id.strip_prefix("model_select:").unwrap().to_string();
                let current_model = settings::get_settings(app).selected_model;
                if model_id == current_model {
                    return;
                }
                let app_clone = app.clone();
                std::thread::spawn(move || {
                    match commands::models::switch_active_model(&app_clone, &model_id) {
                        Ok(()) => {
                            log::info!("Model switched to {} via tray.", model_id);
                        }
                        Err(e) => {
                            log::error!("Failed to switch model via tray: {}", e);
                        }
                    }
                    let _ = tray::update_tray_menu(&app_clone);
                });
            }
            // Post-process model submenu: persists through the same command
            // the settings UI uses (set_post_process_local_model), so the
            // tray and the settings panel can never disagree.
            id if id.starts_with("llm_select:") => {
                let model_id = id.strip_prefix("llm_select:").unwrap().to_string();
                let current = settings::get_settings(app).post_process_local_model_id;
                if model_id == current {
                    return;
                }
                let app_clone = app.clone();
                std::thread::spawn(move || {
                    match commands::local_llm::set_post_process_local_model_impl(
                        &app_clone, &model_id,
                    ) {
                        Ok(()) => {
                            log::info!("Post-process model set to {} via tray.", model_id);
                        }
                        Err(e) => {
                            log::error!("Failed to set post-process model via tray: {}", e);
                        }
                    }
                    let _ = tray::update_tray_menu(&app_clone);
                });
            }
            // Post-process prompt submenu: selects the template through the
            // same write path the settings dropdown uses, so the tray and
            // the settings panel can never disagree.
            id if id.starts_with("prompt_select:") => {
                let prompt_id = id.strip_prefix("prompt_select:").unwrap().to_string();
                let current = settings::get_settings(app).post_process_selected_prompt_id;
                if current.as_ref() == Some(&prompt_id) {
                    return;
                }
                let app_clone = app.clone();
                std::thread::spawn(move || {
                    match shortcut::set_post_process_selected_prompt(app_clone.clone(), prompt_id) {
                        Ok(()) => {
                            log::info!("Post-process prompt selected via tray.");
                        }
                        Err(e) => {
                            log::error!("Failed to set post-process prompt via tray: {}", e);
                        }
                    }
                    let _ = tray::update_tray_menu(&app_clone);
                });
            }
            _ => {}
        })
        .build(app_handle)
        .unwrap();
    app_handle.manage(tray);

    // Initialize tray menu with idle state
    let _ = tray::update_tray_menu(app_handle);
    // Fill the Recent Dictations submenu's snapshot (background thread; the
    // query never runs on the UI thread) and re-sync the menu when it lands.
    tray::refresh_tray_history(app_handle);

    // Apply show_tray_icon setting
    let settings = settings::get_settings(app_handle);
    if !settings.show_tray_icon {
        tray::set_tray_visibility(app_handle, false);
    }

    // Refresh tray menu when model state changes
    let app_handle_for_listener = app_handle.clone();
    app_handle.listen("model-state-changed", move |_| {
        let _ = tray::update_tray_menu(&app_handle_for_listener);
        // Keep the periodic RAM refresher in step with residency: running
        // while (and only while) a model is loaded, so the tray RAM segment
        // and menu-bar title track the live worker footprint. No-op when the
        // task is already in the right state.
        tray::reconcile_ram_refresh(&app_handle_for_listener);
    });

    // Keep the tray's Recent Dictations submenu current: every history
    // write (added/updated/deleted/toggled) refreshes the snapshot off the
    // UI thread, which re-syncs the menu when it lands (W1-L8).
    let app_handle_for_history = app_handle.clone();
    app_handle.listen("history-update-payload", move |_| {
        tray::refresh_tray_history(&app_handle_for_history);
    });

    // Apply the autostart preference (SMAppService login item on macOS 13+,
    // tauri-plugin-autostart elsewhere). Best effort at startup (the
    // companion-init rule, KB-112): the preference is re-applied on every
    // launch so a transient failure self-heals, and must not abort
    // initialization.
    if let Err(e) = autostart::apply_autostart(app_handle, settings.autostart_enabled) {
        log::warn!("Failed to apply the autostart preference at startup: {e}");
    }

    // Create the recording overlay window (hidden by default)
    utils::create_recording_overlay(app_handle);
}

#[tauri::command]
#[specta::specta]
fn show_main_window_command(app: AppHandle) -> Result<(), String> {
    show_main_window(&app);
    Ok(())
}

/// Convert an unexpected panic on the headless worker into a normal CLI
/// failure. Without this guard the Tauri event loop remains alive after the
/// worker exits, leaving `--transcribe-file` hung indefinitely.
fn run_headless_guarded<F>(operation: F) -> i32
where
    F: FnOnce() -> i32,
{
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(operation)) {
        Ok(code) => code,
        Err(payload) => {
            let message = if let Some(message) = payload.downcast_ref::<&str>() {
                (*message).to_string()
            } else if let Some(message) = payload.downcast_ref::<String>() {
                message.clone()
            } else {
                "unknown panic".to_string()
            };
            eprintln!("error: headless transcription panicked: {message}");
            1
        }
    }
}

#[cfg(test)]
mod headless_guard_tests {
    use super::run_headless_guarded;

    #[test]
    fn preserves_normal_exit_codes() {
        assert_eq!(run_headless_guarded(|| 2), 2);
    }

    #[test]
    fn converts_worker_panics_to_runtime_failures() {
        assert_eq!(run_headless_guarded(|| panic!("simulated failure")), 1);
    }
}

#[cfg(test)]
mod managed_state_tests {
    use super::manage_local_llm;
    use std::sync::Arc;
    use tauri::Manager;

    /// Regression test for the bare-type registration bug: the app used to
    /// manage `LlmManager` directly while every consumer (the local
    /// post-process swap path in actions.rs and the delete_model /
    /// delete_local_llm_model commands) resolves `Arc<LlmManager>`, which
    /// panics or errors at every resolve at runtime. Runs the same
    /// registration helper the real setup path uses, then resolves exactly
    /// the type the consumers ask for.
    #[test]
    fn local_llm_manager_is_managed_as_arc() {
        let app = tauri::test::mock_app();
        manage_local_llm(app.handle());

        let state: tauri::State<'_, Arc<crate::local_llm::manager::LlmManager>> = app.state();
        // The resolved state must be the live manager, not a stub.
        assert!(
            !state.swap_in_progress(),
            "a fresh manager must report no swap in progress"
        );
    }
}

/// Headless one-shot transcription for the `--transcribe-file` / `--list-devices`
/// path. Drives the same `TranscriptionManager::transcribe` the app uses; no
/// mic, no VAD, no download. Returns a process exit code (0 ok, 1 runtime
/// failure, 2 bad input/usage).
fn run_headless_transcription(app: &AppHandle, args: &CliArgs) -> i32 {
    use std::time::Instant;

    // --list-devices: print registered compute devices (with indices) and exit.
    // Useful on multi-GPU machines to discover the index for --device-index.
    if args.list_devices {
        let tm = app.state::<Arc<TranscriptionManager>>();
        let devices = match crate::managers::transcription::describe_compute_devices(&tm) {
            Ok(devices) => devices,
            Err(e) => {
                eprintln!("error: {}", e);
                return 1;
            }
        };
        if devices.is_empty() {
            println!("No transcribe-cpp compute devices registered.");
        } else {
            println!("transcribe-cpp compute devices:");
            for d in &devices {
                println!("  {}", d);
            }
        }
        if args.transcribe_file.is_none() {
            return 0;
        }
    }

    // --list-models: print the model registry (catalog + on-disk + custom) with
    // their ids - the same ids `--model` accepts - then exit. `--json` emits the
    // full ModelInfo array for scripting.
    if args.list_models {
        let model_manager = app.state::<Arc<ModelManager>>();
        let models = model_manager.get_available_models();
        if args.json {
            match serde_json::to_string_pretty(&models) {
                Ok(s) => println!("{}", s),
                Err(e) => {
                    eprintln!("error: failed to serialize models: {}", e);
                    return 1;
                }
            }
        } else if models.is_empty() {
            println!("No models available.");
        } else {
            println!("Available models (✓ = installed):");
            let width = models.iter().map(|m| m.id.len()).max().unwrap_or(0);
            for m in &models {
                let mark = if m.is_downloaded { "✓" } else { " " };
                let rec = if m.is_recommended {
                    "  [recommended]"
                } else {
                    ""
                };
                println!(
                    "  {}  {:<width$}  {}{}",
                    mark,
                    m.id,
                    m.name,
                    rec,
                    width = width
                );
            }
        }
        if args.transcribe_file.is_none() {
            return 0;
        }
    }

    let Some(wav) = args.transcribe_file.clone() else {
        return 0;
    };

    // read_wav_samples reads 16-bit int samples and does no validation; the app
    // only ever saves 16 kHz mono 16-bit PCM, so reject anything else rather than
    // transcribe garbage / mis-time / mis-decode.
    match hound::WavReader::open(&wav) {
        Ok(reader) => {
            let spec = reader.spec();
            if spec.sample_rate != 16_000
                || spec.channels != 1
                || spec.bits_per_sample != 16
                || spec.sample_format != hound::SampleFormat::Int
            {
                eprintln!(
                    "error: expected 16 kHz mono 16-bit PCM WAV, got {} Hz / {} ch / {}-bit {:?}",
                    spec.sample_rate, spec.channels, spec.bits_per_sample, spec.sample_format
                );
                return 2;
            }
        }
        Err(e) => {
            eprintln!("error: cannot open {}: {}", wav.display(), e);
            return 2;
        }
    }

    let samples = match crate::audio_toolkit::read_wav_samples(&wav) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: failed to read {}: {}", wav.display(), e);
            return 2;
        }
    };
    let audio_secs = samples.len() as f64 / 16_000.0;

    let tm = app.state::<Arc<TranscriptionManager>>();

    let model_id = args
        .model
        .clone()
        .unwrap_or_else(|| get_settings(app).selected_model);
    if model_id.is_empty() {
        eprintln!("error: no model selected (pass --model or pick one in the app)");
        return 2;
    }

    // --device-index hard-selects a compute device by its --list-devices registry
    // index (transcribe-cpp / whisper-family models only; not persisted). Omit it
    // to use the persisted accelerator setting.
    let device_index = args.device_index;
    let requested_device = match device_index {
        Some(idx) => format!("index {}", idx),
        None => "settings".to_string(),
    };

    // Cold load (timed).
    let load_start = Instant::now();
    if let Err(e) = tm.load_model_with_device(&model_id, device_index) {
        eprintln!("error: load_model('{}') failed: {}", model_id, e);
        return 1;
    }
    let load_ms = load_start.elapsed().as_millis() as u64;
    let bound_backend = tm.current_backend();

    let runs = args.repeat.unwrap_or(1).max(1);
    let mut times_ms: Vec<u64> = Vec::new();
    let mut text = String::new();
    for i in 0..runs {
        // If the model's unload-timeout is "Immediately", transcribe() unloads
        // the engine after each run; reload (untimed) so repeats keep working
        // and the inference timing below stays clean.
        if !tm.is_model_loaded() {
            if let Err(e) = tm.load_model_with_device(&model_id, device_index) {
                eprintln!("error: reload before run {} failed: {}", i + 1, e);
                return 1;
            }
        }
        let t = Instant::now();
        match tm.transcribe(samples.clone()) {
            Ok(out) => text = out,
            Err(e) => {
                eprintln!("error: transcribe failed: {}", e);
                return 1;
            }
        }
        times_ms.push(t.elapsed().as_millis() as u64);
    }
    let best_ms = times_ms.iter().copied().min().unwrap_or(0);
    let rtf = if best_ms > 0 {
        audio_secs / (best_ms as f64 / 1000.0)
    } else {
        0.0
    };

    if args.json {
        println!(
            "{}",
            serde_json::json!({
                "model": model_id,
                "requested_device": requested_device,
                "bound_backend": bound_backend,
                "audio_secs": audio_secs,
                "load_ms": load_ms,
                "transcribe_ms": times_ms,
                "best_ms": best_ms,
                "rtf": rtf,
                "text": text,
            })
        );
    } else {
        println!(
            "model={} device={} backend={} audio={:.2}s load={}ms best={}ms rtf={:.2}x",
            model_id,
            requested_device,
            bound_backend.as_deref().unwrap_or("?"),
            audio_secs,
            load_ms,
            best_ms,
            rtf,
        );
        println!("text: {}", text);
    }
    0
}

/// `--mcp`: serve meetings to an AI agent. Returns the exit code.
pub fn run_mcp() -> i32 {
    #[cfg(target_os = "macos")]
    return meetings::mcp::run();
    #[cfg(not(target_os = "macos"))]
    {
        eprintln!("voxbar: meetings are only recorded on macOS");
        1
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run(cli_args: CliArgs) {
    // Avoid ggml-metal residency-set teardown assertions when a native engine
    // outlives the Tauri shutdown sequence (#1902). This must happen before
    // transcribe-cpp initializes its Metal device. Advanced users can restore
    // upstream residency behavior with HANDY_METAL_RESIDENCY=1.
    #[cfg(target_os = "macos")]
    if std::env::var("HANDY_METAL_RESIDENCY").as_deref() == Ok("1") {
        // ggml treats GGML_METAL_NO_RESIDENCY as presence-based, so remove an
        // inherited value as well when explicitly opting back in.
        std::env::remove_var("GGML_METAL_NO_RESIDENCY");
    } else {
        std::env::set_var("GGML_METAL_NO_RESIDENCY", "1");
    }

    // Pin glibc's dynamic mmap threshold before the first large allocation,
    // so per-dictation transient buffers are returned to the OS on free
    // instead of accumulating in malloc arenas (#1792). No-op off Linux/glibc.
    memory::init_allocator();

    // Detect portable mode before anything else
    portable::init();

    // Parse console logging directives from RUST_LOG, falling back to info-level logging
    // when the variable is unset
    let console_filter = build_console_filter();

    let specta_builder = build_specta_builder();

    #[cfg(debug_assertions)] // <- Only export on non-release builds
    specta_builder
        .export(
            Typescript::default().bigint(BigIntExportBehavior::Number),
            "../src/bindings.ts",
        )
        .expect("Failed to export typescript bindings");

    let invoke_handler = specta_builder.invoke_handler();

    // The headless path must run as its own instance (see the single-instance
    // note below), not forward to an already-running app.
    let headless_mode =
        cli_args.transcribe_file.is_some() || cli_args.list_devices || cli_args.list_models;

    #[allow(unused_mut)]
    let mut builder = tauri::Builder::default()
        .device_event_filter(tauri::DeviceEventFilter::Always)
        .plugin(tauri_plugin_dialog::init())
        .plugin(
            LogBuilder::new()
                .level(log::LevelFilter::Trace) // Set to most verbose level globally
                // 2 MB x 3 files: the 500 KB keep-one rotation plus the
                // engine DEBUG flood left roughly two hours of history, far
                // too little to diagnose an overnight issue. Four-ish times
                // the bytes across three files keeps days of app-level
                // lines (the engine targets below are demoted in the file
                // target, so the growth is slow app logs, not engine spam).
                .max_file_size(2_000_000)
                .rotation_strategy(RotationStrategy::KeepSome(3))
                .clear_targets()
                .targets([
                    // Console output respects RUST_LOG environment variable. In
                    // headless mode (--transcribe-file/--list-devices/--list-models)
                    // stdout carries only the result (JSON or plain), so send console
                    // logs to stderr instead to keep stdout clean for CI parsing.
                    Target::new(if headless_mode {
                        TargetKind::Stderr
                    } else {
                        TargetKind::Stdout
                    })
                    .filter({
                        let console_filter = console_filter.clone();
                        move |metadata| console_filter.enabled(metadata)
                    }),
                    // File logs respect the user's settings (stored in FILE_LOG_LEVEL atomic)
                    Target::new(if let Some(data_dir) = portable::data_dir() {
                        TargetKind::Folder {
                            path: data_dir.join("logs"),
                            file_name: Some("voxbar".into()),
                        }
                    } else {
                        TargetKind::LogDir {
                            file_name: Some("voxbar".into()),
                        }
                    })
                    .filter(|metadata| {
                        let file_level = FILE_LOG_LEVEL.load(Ordering::Relaxed);
                        if metadata.level() > level_filter_from_u8(file_level) {
                            return false;
                        }
                        // The usage survey found ~46% of the file log was
                        // engine-library DEBUG spam (transcribe_cpp, the
                        // forwarded worker lines, symphonia, enigo). Demote
                        // those targets to Info in the FILE target only:
                        // the console keeps full verbosity, and app targets
                        // stay at Debug so first-party behavior remains
                        // diagnosable from voxbar.log.
                        const NOISY_DEBUG_TARGETS: [&str; 4] =
                            ["transcribe_cpp", "transcribe_worker", "symphonia", "enigo"];
                        if metadata.level() > log::LevelFilter::Info
                            && NOISY_DEBUG_TARGETS
                                .iter()
                                .any(|prefix| metadata.target().starts_with(prefix))
                        {
                            return false;
                        }
                        true
                    }),
                    // Stream logs to the webview (via the `log://log` event) so the
                    // debug panel's live log viewer can show them in real time. Only
                    // active while debug mode is on (its sole consumer), and shares the
                    // file log level so the "Log Level" setting controls verbosity.
                    Target::new(TargetKind::Webview).filter(|metadata| {
                        WEBVIEW_LOG_STREAMING.load(Ordering::Relaxed)
                            && metadata.level()
                                <= level_filter_from_u8(FILE_LOG_LEVEL.load(Ordering::Relaxed))
                    }),
                ])
                .build(),
        );

    #[cfg(target_os = "macos")]
    {
        builder = builder.plugin(tauri_nspanel::init());
    }

    // Single-instance forwards CLI args to an already-running Handy and exits.
    // That would make the headless path
    // (--transcribe-file/--list-devices/--list-models) a silent no-op whenever the
    // app is already open, so skip it in headless mode and run a standalone
    // instance instead.
    if !headless_mode {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            if args.iter().any(|a| a == "--toggle-transcription") {
                signal_handle::send_transcription_input(app, "transcribe", "CLI");
            } else if args.iter().any(|a| a == "--toggle-post-process") {
                signal_handle::send_transcription_input(app, "transcribe_with_post_process", "CLI");
            } else if args.iter().any(|a| a == "--cancel") {
                crate::utils::cancel_current_operation(app);
            } else {
                // A second process was launched without remote-control flags
                // (e.g. the binary run from a shell). On macOS, relaunching the
                // bundle from Spotlight/Finder/Dock does not start a process -
                // it arrives as RunEvent::Reopen below - but treat this the
                // same way: raise the window and recreate a possibly vanished
                // tray icon (#1948).
                #[cfg(target_os = "macos")]
                tray::recreate_tray_icon(app);
                show_main_window(app);
            }
        }));
    }

    #[allow(unused_mut)]
    let mut app = builder
        .plugin(tauri_plugin_fs::init())
        // In-app updates: the updater plugin itself is registered in setup()
        // (desktop-gated, per the plugin docs); tauri-plugin-process provides
        // the relaunch() used after an update installs. The "Check for
        // Updates" affordances (tray item and footer button) drive the
        // frontend flow in src/components/update-checker/.
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_os::init())
        // Notice routing (KB-020): the frontend posts a macOS notification
        // for overlay notices that arrive while the card cannot show them
        // (OverlayNoticeEvent.card_visible == false).
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_macos_permissions::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_store::Builder::default().build())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            Some(vec![]),
        ))
        .manage(cli_args.clone())
        .setup(move |app| {
            // One-line boot banner: the survey found no way to tell from
            // voxbar.log when the app restarted (or which version a session
            // belonged to). This is the first line of every session.
            log::info!(
                "VoxBar {} starting (platform {} {}, debug {})",
                app.package_info().version,
                std::env::consts::OS,
                std::env::consts::ARCH,
                cfg!(debug_assertions),
            );

            // In-app updater (desktop only, docs-verbatim registration). The
            // update endpoint and signing pubkey live in tauri.conf.json's
            // plugins.updater block; checks are driven by the frontend and
            // gated by update_checks_enabled / HANDY_DISABLE_UPDATER there.
            #[cfg(desktop)]
            app.handle()
                .plugin(tauri_plugin_updater::Builder::new().build())?;

            // Translocated installs keep working day to day but cannot
            // self-update (the bundle sits on a read-only mount), which
            // surfaces later as an opaque "read-only file system" install
            // failure. Log it loudly here; the frontend queries
            // commands::is_app_translocated on mount and shows the
            // actionable toast.
            if portable::app_is_translocated() {
                log::warn!(
                    "App Translocation detected: VoxBar is running from a read-only temporary location ({:?}). Updates cannot be installed until the app is moved to a writable folder such as /Applications.",
                    std::env::current_exe()
                );
            }

            // Installed-upgrade continuity (legacy Handy -> VoxBar): must be
            // the FIRST thing setup() does - the `get_settings` read below
            // WRITES defaults into a fresh store, and the headless branch's
            // `ModelManager::new` create_dir_all's `models/`; either would
            // defeat the migration's no-store trigger / skip-if-present.
            legacy_migration::run_first_run_migration(app.handle());

            #[cfg(target_os = "windows")]
            log::info!(
                "Vulkan layer policy: VK_LOADER_LAYERS_DISABLE={:?}, HANDY_KEEP_VULKAN_IMPLICIT_LAYERS={}",
                std::env::var_os("VK_LOADER_LAYERS_DISABLE"),
                utils::env_flag_enabled("HANDY_KEEP_VULKAN_IMPLICIT_LAYERS"),
            );

            specta_builder.mount_events(app);

            // Headless one-shot path (`--transcribe-file` / `--list-devices` /
            // `--list-models`): initialize only what transcription needs - the
            // store/paths plugins, the model + transcription managers, and the
            // transcribe-cpp backend + accelerator settings - then run on a worker
            // thread and exit. Deliberately skips the window, tray, overlay, audio
            // recorder (so it never opens the mic, even with always_on_microphone),
            // signal handlers, and autostart that initialize_core_logic sets up.
            if headless_mode {
                let app_handle = app.handle().clone();
                let model_manager = Arc::new(
                    ModelManager::new(&app_handle).expect("Failed to initialize model manager"),
                );
                let transcription_manager = Arc::new(
                    TranscriptionManager::new(&app_handle, model_manager.clone())
                        .expect("Failed to initialize transcription manager"),
                );
                managers::transcription::report_compute_devices(&transcription_manager);
                app_handle.manage(model_manager);
                app_handle.manage(transcription_manager);
                managers::transcription::apply_accelerator_settings(&app_handle);

                let handle = app_handle.clone();
                let args = cli_args.clone();
                std::thread::spawn(move || {
                    let code = run_headless_guarded(|| run_headless_transcription(&handle, &args));
                    // Drop the loaded engine before exit so its transcription
                    // worker is told to shut down cleanly.
                    if let Some(tm) = handle.try_state::<Arc<TranscriptionManager>>() {
                        let _ = tm.unload_model();
                    }
                    // process::exit (not app.exit, which exits 0 regardless) so the
                    // exit code propagates to the shell for CI gating. Flush first
                    // since process::exit runs no destructors / buffer flushes.
                    use std::io::Write;
                    let _ = std::io::stdout().flush();
                    let _ = std::io::stderr().flush();
                    std::process::exit(code);
                });
                return Ok(());
            }

            // Create main window programmatically so we can set data_directory
            // for portable mode (redirects WebView2 cache to portable Data dir)
            let mut win_builder =
                tauri::WebviewWindowBuilder::new(app, "main", tauri::WebviewUrl::App("/".into()))
                    .title("VoxBar")
                    .inner_size(680.0, 570.0)
                    .min_inner_size(680.0, 570.0)
                    .resizable(true)
                    .maximizable(true)
                    .visible(false);

            if let Some(data_dir) = portable::data_dir() {
                win_builder = win_builder.data_directory(data_dir.join("webview"));
            }

            // Only used on Windows, to disable WebView2 browser accelerators.
            #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
            let main_window = win_builder.build()?;

            // Disable WebView2 browser accelerators (F5, F6, Ctrl+F, F12, ...).
            // A settings window has no use for them, and pressing F6 while
            // recording a shortcut was reported to turn the whole window white
            // (cjpais/Handy#1940), likely by triggering WebView2 focus cycling.
            // DevTools stays enabled; only the F12 accelerator is lost.
            #[cfg(target_os = "windows")]
            {
                let _ = main_window.with_webview(|webview| unsafe {
                    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Settings3;
                    use windows::core::Interface;

                    let result = webview
                        .controller()
                        .CoreWebView2()
                        .and_then(|core| core.Settings())
                        .and_then(|settings| settings.cast::<ICoreWebView2Settings3>())
                        .and_then(|settings| settings.SetAreBrowserAcceleratorKeysEnabled(false));

                    if let Err(error) = result {
                        log::warn!("Failed to disable WebView2 browser accelerators: {error}");
                    }
                });
            }

            let mut settings = get_settings(app.handle());

            // Apply the persisted appearance theme to the native title bar before
            // the window is shown, so it matches the in-app palette without a flash
            // of the wrong theme. See `apply_window_theme` for what this does per
            // platform.
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            shortcut::apply_window_theme(app.handle(), settings.theme);

            // CLI --debug flag overrides debug_mode and log level (runtime-only, not persisted)
            if cli_args.debug {
                settings.debug_mode = true;
                settings.log_level = settings::LogLevel::Trace;
            }

            let tauri_log_level: tauri_plugin_log::LogLevel = settings.log_level.into();
            let file_log_level: log::Level = tauri_log_level.into();
            // Store the file log level in the atomic for the filter to use
            FILE_LOG_LEVEL.store(file_log_level.to_level_filter() as u8, Ordering::Relaxed);
            // Only forward logs to the webview while debug mode is on (the live log
            // viewer is the sole consumer and only exists in debug mode). This also
            // honors the runtime `--debug` override applied to `settings` above.
            WEBVIEW_LOG_STREAMING.store(settings.debug_mode, Ordering::Relaxed);
            let app_handle = app.handle().clone();
            app.manage(TranscriptionCoordinator::new(app_handle.clone()));

            initialize_core_logic(&app_handle);

            // Secure Input monitor (macOS): detects stuck secure input that
            // silently blocks keyed shortcuts, warns the user, and activates
            // the Carbon fallback. See secure_input.rs and issue #1578.
            secure_input::init(&app_handle);

            // Populate the overlay-enabled cache from initial settings so the
            // audio path (overlay::emit_levels, called ~24 Hz during recording)
            // can do a single atomic load instead of reading the Tauri store.
            // Kept in sync by shortcut::change_overlay_style_setting.
            overlay::update_overlay_enabled_cache(
                settings.overlay_style != settings::OverlayStyle::None,
            );

            // Pre-warm GPU/accelerator enumeration on a background thread. The first
            // device listing opens the GPU, which on macOS loads ggml's Metal library
            // and compiles it when the system shader cache does not have it yet, so it
            // stays off the startup path. get_available_accelerators then enumerates
            // ORT execution providers and transcribe-cpp compute devices; without this
            // the cost is paid synchronously when the user first opens Advanced
            // settings, freezing the UI. The device list is kept by the
            // transcription engine and refreshed by every worker it starts that may
            // use the GPU (CPU-only workers can't see it).
            let devices_app_handle = app_handle.clone();
            std::thread::spawn(move || {
                let tm = devices_app_handle.state::<Arc<TranscriptionManager>>();
                crate::managers::transcription::report_compute_devices(&tm);
                let _ = crate::managers::transcription::get_available_accelerators(&tm);
            });

            // Hide tray icon if --no-tray was passed
            if cli_args.no_tray {
                tray::set_tray_visibility(&app_handle, false);
            }

            // Show main window only if not starting hidden.
            // CLI --start-hidden flag overrides the setting.
            // But if permission onboarding is required, always show the window.
            let should_hide = settings.start_hidden || cli_args.start_hidden;
            let should_force_show = should_force_show_permissions_window(&app_handle);

            // If start_hidden but tray is disabled, we must show the window
            // anyway. Without a tray icon, the dock is the only way back in.
            // Keep in sync with `apply_startup_activation_policy` (macOS).
            let tray_available = settings.show_tray_icon && !cli_args.no_tray;
            if should_force_show || !should_hide || !tray_available {
                show_main_window(&app_handle);
            }

            Ok(())
        })
        .on_window_event(|window, event| match event {
            tauri::WindowEvent::CloseRequested { api, .. } => {
                api.prevent_close();
                // AUD-03/KB-160: the tray-dwell hide. Emit exactly once,
                // only for the main window (the only window with close
                // chrome today) and only when the hide actually took, so
                // the frontend visibility store - which gates notifyDesktop
                // in place of document.visibilityState (tauri#10592) -
                // never records a phantom transition, and an armed shortcut
                // recorder (KB-160) cancels exactly once per hide.
                if window.hide().is_ok() && window.label() == "main" {
                    if let Err(e) = window.app_handle().emit("main-window-hidden", ()) {
                        log::error!("Failed to emit main-window-hidden: {}", e);
                    }
                }

                #[cfg(target_os = "macos")]
                {
                    let settings = get_settings(window.app_handle());
                    let tray_visible =
                        settings.show_tray_icon && !window.app_handle().state::<CliArgs>().no_tray;
                    if tray_visible {
                        // Tray is available: hide the dock icon, app lives in the tray
                        let res = window
                            .app_handle()
                            .set_activation_policy(tauri::ActivationPolicy::Accessory);
                        if let Err(e) = res {
                            log::error!("Failed to set activation policy: {}", e);
                        }
                    }
                    // No tray: keep the dock icon visible so the user can reopen
                }
            }
            tauri::WindowEvent::ThemeChanged(theme) => {
                log::info!("Theme changed to: {:?}", theme);
                // Re-apply the current tray state with the new theme's icon set
                utils::refresh_tray_icon(window.app_handle());
            }
            _ => {}
        })
        .invoke_handler(invoke_handler)
        .build(tauri::generate_context!())
        .expect("error while building tauri application");

    // Must sit between build() and run(): see the doc comment.
    #[cfg(target_os = "macos")]
    apply_startup_activation_policy(&mut app, headless_mode);

    // `app` is only used by the macOS arm.
    #[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
    app.run(|app, event| match &event {
        #[cfg(target_os = "macos")]
        tauri::RunEvent::Reopen { .. } => {
            // Fired when the already-running bundle is launched again from
            // Spotlight/Finder or the Dock icon is clicked. If the settings
            // window is hidden, the user is likely looking for a tray icon
            // that vanished (#1948): recreate it. When the window is
            // already visible this is just a focus request and the tray is
            // left alone.
            let window_visible = app
                .get_webview_window("main")
                .and_then(|w| w.is_visible().ok())
                .unwrap_or(false);
            if !window_visible {
                tray::recreate_tray_icon(app);
            }
            show_main_window(app);
        }
        // Stop the resident-model RAM refresher with the event loop; the
        // async runtime would otherwise keep it (and its footprint probes)
        // alive past the UI it exists to update.
        tauri::RunEvent::Exit => {
            // KB-301: the quit fuse. Everything below is best effort and
            // historically strandable (the v1.6.8 quit freeze); the fuse
            // guarantees the process always completes its exit.
            stall_watchdog::arm_exit_fuse();
            // First after the fuse: a meeting being recorded is the one thing
            // here that cannot be redone.
            meetings::shutdown(app);
            // KB-151: quitting during an active mute_while_recording session
            // must not strand the macOS system output muted - restore the
            // snapshotted prior state (no-op when we did not mute). Best
            // effort; the process is exiting, so a missing manager is logged
            // rather than panicked on.
            match app.try_state::<Arc<AudioRecordingManager>>() {
                Some(recording) => {
                    // AUD-12: arm the exit gate (and drop the readiness
                    // generation, like stop/cancel do) BEFORE the restore, so
                    // the detached readiness watcher cannot apply the forced
                    // mute after it and re-strand the system muted.
                    recording.begin_exit_teardown();
                    recording.remove_mute();
                }
                None => log::warn!("Exit: recording manager unavailable; skipped mute restore"),
            }
            tray::stop_ram_refresh(app);
            // Companion server: close the listener and finalize any live
            // phone session. Best effort; the process is exiting.
            companion::shutdown(app);
        }
        // No transcription teardown on exit: transcribe.cpp runs only in the
        // worker process, which exits by itself as soon as this process's end
        // of its stdin closes, even if it is hung. Waiting on an unload here
        // could block quitting behind a hung model load.
        _ => {}
    });
}

/// The specta builder (commands + events) in one place so `run()` and the
/// bindings-regeneration test construct the exact same surface.
fn build_specta_builder() -> Builder<tauri::Wry> {
    Builder::<tauri::Wry>::new()
        .commands(collect_commands![
            shortcut::change_binding,
            shortcut::reset_binding,
            shortcut::change_shortcut_activation_setting,
            shortcut::change_hold_threshold_ms_setting,
            shortcut::change_audio_feedback_setting,
            shortcut::change_memory_pressure_guard_setting,
            shortcut::change_stall_watchdog_setting,
            shortcut::change_memory_gate_headroom_setting,
            shortcut::change_companion_devices_setting,
            shortcut::reset_companion_pairing,
            shortcut::get_companion_status,
            shortcut::change_companion_network_setting,
            shortcut::change_companion_tls_setting,
            shortcut::restart_companion_server,
            shortcut::change_auto_fallback_setting,
            shortcut::change_menu_bar_model_title_setting,
            shortcut::change_show_history_model_setting,
            shortcut::change_audio_feedback_volume_setting,
            shortcut::change_sound_theme_setting,
            shortcut::change_theme_setting,
            shortcut::change_accent_color_setting,
            shortcut::change_start_hidden_setting,
            shortcut::change_autostart_setting,
            shortcut::change_translate_to_english_setting,
            shortcut::change_selected_language_setting,
            shortcut::change_overlay_position_setting,
            shortcut::change_overlay_style_setting,
            shortcut::change_debug_mode_setting,
            shortcut::change_word_correction_threshold_setting,
            shortcut::change_extra_recording_buffer_setting,
            shortcut::change_streaming_release_tail_setting,
            shortcut::change_paste_delay_ms_setting,
            shortcut::change_paste_delay_after_ms_setting,
            shortcut::change_reliable_paste_setting,
            shortcut::change_paste_method_setting,
            shortcut::get_available_typing_tools,
            shortcut::change_typing_tool_setting,
            shortcut::change_external_script_path_setting,
            shortcut::change_clipboard_handling_setting,
            shortcut::change_auto_submit_setting,
            shortcut::change_auto_submit_key_setting,
            shortcut::change_post_process_enabled_setting,
            shortcut::change_experimental_enabled_setting,
            shortcut::change_post_process_base_url_setting,
            shortcut::change_post_process_api_key_setting,
            shortcut::change_post_process_model_setting,
            shortcut::set_post_process_provider,
            shortcut::fetch_post_process_models,
            shortcut::test_post_process_connection,
            shortcut::add_post_process_prompt,
            shortcut::update_post_process_prompt,
            shortcut::delete_post_process_prompt,
            shortcut::duplicate_post_process_prompt,
            shortcut::set_post_process_selected_prompt,
            shortcut::change_post_process_local_keep_warm_secs_setting,
            shortcut::cycle_post_process_prompt,
            shortcut::test_post_process_prompt,
            shortcut::test_post_process_prompt_batch,
            shortcut::cancel_post_process_prompt_batch,
            shortcut::update_custom_words,
            shortcut::suspend_all_bindings,
            shortcut::resume_all_bindings,
            shortcut::change_mute_while_recording_setting,
            shortcut::change_append_trailing_space_setting,
            shortcut::change_lazy_stream_close_setting,
            shortcut::change_vad_enabled_setting,
            shortcut::change_vad_backend_setting,
            shortcut::change_filler_word_removal_enabled_setting,
            shortcut::change_spoken_punctuation_setting,
            shortcut::change_auto_interpret_commands_setting,
            shortcut::update_command_matrix,
            shortcut::get_default_command_matrix,
            shortcut::change_terminal_punctuation_setting,
            shortcut::change_voice_deletion_commands_setting,
            shortcut::change_preview_before_paste_setting,
            shortcut::change_delete_last_word_enabled_setting,
            shortcut::change_undo_enabled_setting,
            shortcut::change_command_mode_enabled_setting,
            shortcut::change_chinese_script_setting,
            shortcut::change_number_format_setting,
            shortcut::change_update_policy_setting,
            commands::is_app_translocated,
            shortcut::change_app_language_setting,
            shortcut::change_update_checks_setting,
            shortcut::change_show_whats_new_on_update_setting,
            shortcut::change_whats_new_last_seen_version_setting,
            shortcut::change_keyboard_implementation_setting,
            shortcut::get_keyboard_implementation,
            shortcut::change_show_tray_icon_setting,
            shortcut::change_transcribe_accelerator_setting,
            shortcut::change_ort_accelerator_setting,
            shortcut::change_transcribe_gpu_device,
            shortcut::get_available_accelerators,
            shortcut::handy_keys::start_handy_keys_recording,
            shortcut::handy_keys::stop_handy_keys_recording,
            secure_input::get_secure_input_status,
            secure_input::run_keyboard_diagnostic,
            show_main_window_command,
            commands::cancel_operation,
            commands::is_portable,
            commands::is_update_checks_locked,
            commands::get_app_dir_path,
            commands::get_app_settings,
            commands::get_default_settings,
            commands::get_log_dir_path,
            commands::set_log_level,
            commands::open_recordings_folder,
            commands::open_log_dir,
            commands::open_app_data_dir,
            commands::check_apple_intelligence_available,
            commands::initialize_enigo,
            commands::initialize_shortcuts,
            commands::models::get_available_models,
            commands::models::get_model_info,
            commands::models::download_model,
            commands::models::delete_model,
            commands::models::cancel_download,
            commands::models::set_active_model,
            commands::models::set_active_model_deferred,
            commands::models::get_current_model,
            commands::models::get_transcription_model_status,
            commands::models::rescan_local_models,
            commands::models::resolve_hf_model,
            commands::models::add_hf_model,
            commands::local_llm::get_local_llm_model_status,
            commands::local_llm::download_local_llm_model,
            commands::local_llm::delete_local_llm_model,
            commands::local_llm::get_available_llm_models,
            commands::local_llm::set_post_process_local_model,
            commands::local_llm::resolve_llm_hf_model,
            commands::local_llm::add_llm_hf_model,
            commands::audio::update_microphone_mode,
            commands::audio::get_microphone_mode,
            commands::audio::get_windows_microphone_permission_status,
            commands::audio::open_microphone_privacy_settings,
            commands::audio::get_available_microphones,
            commands::audio::set_selected_microphone,
            commands::audio::get_selected_microphone,
            commands::audio::get_available_output_devices,
            commands::audio::set_selected_output_device,
            commands::audio::get_selected_output_device,
            commands::audio::play_test_sound,
            commands::audio::check_custom_sounds,
            commands::audio::set_clamshell_microphone,
            commands::audio::get_clamshell_microphone,
            commands::audio::is_recording,
            commands::audio::get_microphone_channels,
            commands::audio::set_selected_channel,
            commands::transcription::set_model_unload_timeout,
            commands::transcription::set_model_unload_timeout_custom_seconds,
            commands::transcription::set_post_process_timeout,
            commands::transcription::set_post_process_timeout_for_provider,
            commands::transcription::reset_post_process_timeout_for_provider,
            commands::transcription::get_model_load_status,
            commands::transcription::unload_model_manually,
            commands::updater::log_update_decision,
            meetings::commands::get_meeting_state,
            meetings::commands::start_meeting,
            meetings::commands::stop_meeting,
            meetings::commands::list_meetings,
            meetings::commands::get_meeting,
            meetings::commands::transcribe_meeting,
            meetings::commands::cancel_meeting_transcription,
            meetings::commands::rename_meeting,
            meetings::commands::rename_meeting_speaker,
            meetings::commands::delete_meeting,
            meetings::commands::open_meeting_folder,
            meetings::commands::set_meeting_settings,
            meetings::commands::open_meeting_pill,
            meetings::commands::drag_meeting_pill,
            meetings::commands::hide_meeting_pill,
            meetings::commands::polish_meeting,
            meetings::commands::get_mcp_program,
            meetings::commands::unpolish_meeting,
            meetings::commands::write_meeting_note,
            meetings::commands::edit_meeting_note,
            meetings::commands::test_meeting_polish,
            meetings::commands::set_meeting_polish_key,
            meetings::commands::save_meeting_lines,
            meetings::commands::restore_meeting_lines,
            meetings::commands::get_meeting_clip,
            meetings::commands::show_meetings_page,
            commands::history::get_history_entries,
            commands::history::get_recent_companion_entries,
            commands::history::toggle_history_entry_saved,
            commands::history::get_audio_file_path,
            commands::history::delete_history_entry,
            commands::history::retry_history_entry_transcription,
            commands::history::get_history_db_recovery,
            commands::history::update_history_limit,
            commands::history::update_recording_retention_period,
            post_process_runs::get_post_process_runs,
            helpers::clamshell::is_laptop,
            notification_permission::notification_permission_state,
            notification_permission::request_notification_permission,
            persistent_notice::post_persistent_notice,
        ])
        .events(collect_events![
            managers::history::HistoryUpdatePayload,
            meetings::MeetingsChangedEvent,
            meetings::MeetingLevelEvent,
            meetings::MeetingLiveEvent,
            meetings::MeetingPolishFailedEvent,
            managers::transcription::StreamTextEvent,
            managers::transcription::StreamPhaseEvent,
            managers::transcription::OverlayNoticeEvent,
            local_llm::manager::PostProcessSkipEvent,
            post_process_runs::PostProcessRunEvent,
        ])
}

/// Regenerate ../src/bindings.ts from the exact builder the app mounts, so
/// the frontend's typed surface can never drift from the backend between
/// releases (run via `cargo test export_bindings`).
#[cfg(debug_assertions)]
#[test]
fn export_bindings() {
    build_specta_builder()
        .export(
            Typescript::default().bigint(BigIntExportBehavior::Number),
            "../src/bindings.ts",
        )
        .expect("Failed to export typescript bindings");
}
