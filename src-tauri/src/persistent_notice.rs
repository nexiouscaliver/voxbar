// v1.6.0 W1-L4: the persistent-notice notification surface, Rust side.
//
// The frontend's persistent surface (src/lib/desktopNotify.ts,
// notifyDesktopPersistent) funnels every persistent post through the
// post_persistent_notice command here: ONE send path per platform.
//
// On macOS the sender is notify.rs (UNUserNotificationCenter), whose click
// report comes back through `activated`. The tauri plugin and the
// mac-notification-sys crate under it post through the deprecated
// NSUserNotification under a swizzled identity, so nothing uses them here.
//
// On a content click: raise the main window (show_main_window: unminimize,
// show, focus, activation policy Regular - the same path the tray uses)
// and emit notice-notification-click with the notice payload, which the
// frontend click bus (desktopNotify.ts) turns into section navigation.

use serde::Serialize;
use tauri::{AppHandle, Emitter};

/// The event name the webview listens for (src/lib/desktopNotify.ts,
/// attachNativeNoticeClickSource). Plain string event, same wiring style
/// as main-window-shown.
pub const NOTICE_CLICK_EVENT: &str = "notice-notification-click";

/// Payload for one notification activation, delivered to the webview.
/// Field names are the contract the frontend click bus reads (it accepts
/// string code/target and nothing else).
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct NoticeNotificationClick {
    pub code: String,
    pub target: String,
}

/// Raise the main window and tell it where to go.
pub fn open_target(app: &AppHandle, code: &str, target: &str) {
    crate::show_main_window(app);
    let payload = NoticeNotificationClick {
        code: code.into(),
        target: target.into(),
    };
    if let Err(e) = app.emit(NOTICE_CLICK_EVENT, &payload) {
        log::error!("Failed to emit {NOTICE_CLICK_EVENT}: {e}");
    }
}

/// The user clicked a notification or one of its buttons.
#[cfg(target_os = "macos")]
pub fn activated(app: &AppHandle, activation: crate::notify::Activation) {
    match activation.action {
        // Dismissing is not a request to open anything.
        Some(action) => {
            crate::meetings::reminder_action(app, &action);
        }
        None => open_target(app, &activation.code, &activation.target),
    }
}

/// Post one persistent notice. The command returns as soon as the notice
/// is handed to the platform; the click wait happens on its own thread.
///
/// Fleet pass 2: the send is gated on the REAL macOS authorization state
/// (notification_permission), because the tauri plugin's desktop build
/// stubs every permission query as granted, so the old path posted into a
/// void with no log, no error, and no state anywhere. Denied and Unknown are LOUD here (an actionable warn plus an
/// Err the frontend logs); NotDetermined resolves with the system prompt
/// first, which is what makes the app's asks-once claim true.
#[tauri::command]
#[specta::specta]
pub fn post_persistent_notice(
    app: AppHandle,
    body: String,
    code: String,
    target: String,
) -> Result<(), String> {
    match crate::notification_permission::request_if_needed() {
        crate::notification_permission::NotificationPermissionState::Denied => {
            let detail = "persistent notice not delivered: macOS notifications are denied for                 this app. Re-enable them in System Settings > Notifications > VoxBar.";
            log::warn!("{detail}");
            Err(detail.to_string())
        }
        crate::notification_permission::NotificationPermissionState::Unknown => {
            let detail =
                "persistent notice not delivered: the macOS notification authorization state                 could not be queried; skipping rather than posting into an unreadable void.";
            log::warn!("{detail}");
            Err(detail.to_string())
        }
        crate::notification_permission::NotificationPermissionState::Granted
        | crate::notification_permission::NotificationPermissionState::NotDetermined => {
            // Granted posts. NotDetermined cannot survive request_if_needed
            // (it resolves the prompt and returns the outcome), so this arm
            // is Granted in practice; the match keeps every state named.
            let payload = NoticeNotificationClick { code, target };
            post_and_watch(&app, body, payload);
            Ok(())
        }
    }
}

#[cfg(target_os = "macos")]
fn post_and_watch(_app: &AppHandle, body: String, payload: NoticeNotificationClick) {
    // Off this thread: macOS confirms asynchronously.
    std::thread::spawn(move || {
        let sent = crate::notify::send(crate::notify::Notice {
            title: "VoxBar".into(),
            body,
            code: payload.code,
            target: payload.target,
            ..Default::default()
        });
        if let Err(e) = sent {
            log::warn!("Persistent notice send failed: {e}");
        }
    });
}

/// Non-macOS desktop keeps the exact delivery the frontend had before the
/// Rust seam existed: the tauri notification plugin (same backend the JS
/// API drives). No click leg: those platforms have no wired click source
/// yet, matching the pre-seam behavior.
#[cfg(not(target_os = "macos"))]
fn post_and_watch(app: &AppHandle, body: String, _payload: NoticeNotificationClick) {
    use tauri_plugin_notification::NotificationExt;
    if let Err(e) = app
        .notification()
        .builder()
        .title("VoxBar")
        .body(&body)
        .show()
    {
        log::warn!("Persistent notice send failed: {}", e);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn click_payload_serializes_to_the_frontend_bus_shape() {
        let payload = NoticeNotificationClick {
            code: "recording_failed".to_string(),
            target: "notifications".to_string(),
        };
        assert_eq!(
            serde_json::to_value(&payload).unwrap(),
            serde_json::json!({ "code": "recording_failed", "target": "notifications" })
        );
        // The event name is a wire contract with the webview listener.
        assert_eq!(NOTICE_CLICK_EVENT, "notice-notification-click");
    }

    /// Fleet pass 2 wiring pin: the macOS send path must gate on the REAL
    /// authorization state (notification_permission) BEFORE any
    /// platform send, and Denied/Unknown must be loud (warn +
    /// Err). The gate needs a live UNUserNotificationCenter a unit test
    /// cannot mount headless, so the wiring is pinned against this
    /// committed source - the same convention as the coordinator's emit
    /// pins. Before the fix the plugin's desktop stub made every state
    /// read Granted, so a System-Settings denial posted into a void with
    /// no log on any surface.
    #[test]
    fn send_path_gates_on_the_real_authorization_and_fails_loud() {
        let source = include_str!("persistent_notice.rs");
        let at = source
            .find("pub fn post_persistent_notice")
            .expect("post_persistent_notice");
        let end = at
            + source[at..]
                .find("fn post_and_watch")
                .expect("the fn after the command");
        let body = &source[at..end];
        let gate = body
            .find("notification_permission::request_if_needed()")
            .expect("the command consults the real authorization state");
        let send = body
            .find("post_and_watch(&app, body, payload)")
            .expect("the send call");
        assert!(
            gate < send,
            "the authorization gate must run BEFORE the platform send"
        );
        for needle in [
            "NotificationPermissionState::Denied =>",
            "NotificationPermissionState::Unknown =>",
            "log::warn!",
            "Err(detail.to_string())",
        ] {
            assert!(
                body.contains(needle),
                "the denied/unknown paths must stay loud: `{needle}` missing"
            );
        }
    }
}
