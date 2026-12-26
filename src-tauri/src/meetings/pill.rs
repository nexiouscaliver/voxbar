//! The small always-on-top pill that shows a meeting is being recorded. It
//! opens into a card with the levels and a Stop button when clicked.

use super::PillPosition;
use tauri::{AppHandle, Emitter, LogicalPosition, LogicalSize, Manager};

const LABEL: &str = "meeting_pill";
/// Logical window sizes; keep in sync with src/meeting-pill/MeetingPill.tsx.
const CLOSED: (f64, f64) = (116.0, 44.0);
const OPEN: (f64, f64) = (300.0, 148.0);
const EDGE: f64 = 10.0;
/// Room for the dictation overlay when both sit at the same edge.
const DICTATION: f64 = 60.0;
const MENU_BAR: f64 = 34.0;

#[cfg(target_os = "macos")]
tauri_nspanel::tauri_panel! {
    panel!(MeetingPillPanel {
        config: {
            can_become_key_window: false,
            is_floating_panel: true
        }
    })
}

pub fn show(app: &AppHandle, position: PillPosition) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        create(&handle);
        place(&handle, CLOSED, position);
        if let Some(window) = handle.get_webview_window(LABEL) {
            let _ = window.emit("meeting-pill-shown", ());
            let _ = window.show();
        }
    });
}

pub fn hide(app: &AppHandle) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Some(window) = handle.get_webview_window(LABEL) {
            let _ = window.hide();
        }
    });
}

pub fn resize(app: &AppHandle, open: bool, position: PillPosition) {
    let handle = app.clone();
    let _ =
        app.run_on_main_thread(move || place(&handle, if open { OPEN } else { CLOSED }, position));
}

/// Centred at the chosen edge of the screen the pill is on, or that the
/// pointer is on when it first appears.
fn place(app: &AppHandle, (width, height): (f64, f64), position: PillPosition) {
    let Some(window) = app.get_webview_window(LABEL) else {
        return;
    };
    let current = window
        .is_visible()
        .unwrap_or(false)
        .then(|| window.current_monitor().ok().flatten())
        .flatten();
    let Some(monitor) = current.or_else(|| crate::overlay::get_monitor_with_cursor(app)) else {
        return;
    };
    let scale = monitor.scale_factor();
    let screen = monitor.position().to_logical::<f64>(scale);
    let screen_width = monitor.size().to_logical::<f64>(scale).width;
    let area = monitor.work_area();
    let bottom = (area.position.y as f64 + area.size.height as f64) / scale;
    let dictation_on_top = crate::settings::get_settings(app).overlay_position
        == crate::settings::OverlayPosition::Top;
    let beside = |same_edge: bool| if same_edge { DICTATION } else { 0.0 };
    let y = match position {
        PillPosition::Top => screen.y + MENU_BAR + EDGE + beside(dictation_on_top),
        PillPosition::Bottom | PillPosition::Off => {
            bottom - height - EDGE - beside(!dictation_on_top)
        }
    };
    let x = screen.x + (screen_width - width) / 2.0;
    let _ = window.set_size(LogicalSize { width, height });
    let _ = window.set_position(LogicalPosition { x, y });
}

#[cfg(target_os = "macos")]
fn create(app: &AppHandle) {
    use tauri_nspanel::{CollectionBehavior, PanelBuilder, PanelLevel, StyleMask};
    if app.get_webview_window(LABEL).is_some() {
        return;
    }
    let (width, height) = CLOSED;
    let built = PanelBuilder::<_, MeetingPillPanel>::new(app, LABEL)
        .url(tauri::WebviewUrl::App("src/meeting-pill/index.html".into()))
        .title("VoxBar")
        .level(PanelLevel::Status)
        .size(tauri::Size::Logical(LogicalSize { width, height }))
        .has_shadow(false)
        .transparent(true)
        .no_activate(true)
        .corner_radius(0.0)
        .style_mask(StyleMask::empty().borderless().nonactivating_panel())
        .with_window(|w| {
            w.decorations(false)
                .transparent(true)
                .focusable(false)
                .visible(false)
                .accept_first_mouse(true)
        })
        .collection_behavior(
            CollectionBehavior::new()
                .can_join_all_spaces()
                .full_screen_auxiliary(),
        )
        .build();
    if let Err(e) = built {
        log::error!("The meeting pill could not be created: {e}");
    }
}

/// Meetings are only recorded on macOS.
#[cfg(not(target_os = "macos"))]
fn create(_app: &AppHandle) {}
