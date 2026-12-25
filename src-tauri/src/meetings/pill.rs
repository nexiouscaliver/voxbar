//! The small always-on-top pill that shows a meeting is being recorded. It
//! opens into a card with the levels and a Stop button when clicked, goes
//! where it is dragged, and steps aside while the screen is shared.

use super::{lock, MeetingSettings, PillPosition, PillSpot};
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, LogicalPosition, LogicalSize, Manager, WebviewWindow};

const LABEL: &str = "meeting_pill";
/// Logical window sizes; keep in sync with src/meeting-pill/MeetingPill.tsx.
const CLOSED: (f64, f64) = (116.0, 44.0);
const OPEN: (f64, f64) = (300.0, 148.0);
const EDGE: f64 = 10.0;
/// Room for the dictation overlay when both sit at the same edge.
const DICTATION: f64 = 60.0;

static PILL: Mutex<Pill> = Mutex::new(Pill {
    recording: false,
    away: false,
    open: false,
    shown: false,
    sharing: Sharing {
        now: false,
        ours: None,
    },
});

struct Pill {
    recording: bool,
    /// The user hid it for this recording.
    away: bool,
    open: bool,
    shown: bool,
    sharing: Sharing,
}

/// Whether someone else captures the screen.
#[derive(Default)]
struct Sharing {
    now: bool,
    /// The capture appeared with our own recording, so it is ours. Unknown
    /// until the first look after the start.
    ours: Option<bool>,
}

impl Sharing {
    /// Returns whether the answer changed.
    fn look(&mut self, before_start: bool, watched: bool) -> bool {
        let ours = self.ours.get_or_insert(watched && !before_start);
        *ours &= watched;
        let now = watched && !*ours;
        std::mem::replace(&mut self.now, now) != now
    }
}

/// `watched` is what [`screen_watched`] said just before recording began.
pub fn started(app: &AppHandle, watched: bool) {
    {
        let mut pill = lock(&PILL);
        pill.recording = true;
        pill.away = false;
        pill.sharing = Sharing::default();
        pill.sharing.look(watched, screen_watched());
    }
    refresh(app);
}

pub fn stopped(app: &AppHandle) {
    lock(&PILL).recording = false;
    refresh(app);
}

/// Called a few times a second while recording.
pub fn tick(app: &AppHandle) {
    let changed = {
        let mut pill = lock(&PILL);
        pill.recording && pill.sharing.look(false, screen_watched())
    };
    if changed {
        refresh(app);
    }
}

/// Whether the user hid it for this recording.
pub fn is_away() -> bool {
    lock(&PILL).away
}

pub fn set_away(app: &AppHandle, away: bool) {
    lock(&PILL).away = away;
    refresh(app);
}

/// Show, hide or move it to fit everything that has a say.
pub fn refresh(app: &AppHandle) {
    let settings = crate::settings::get_settings(app).meetings;
    let (wanted, was) = {
        let mut pill = lock(&PILL);
        let wanted = pill.recording
            && !pill.away
            && settings.pill != PillPosition::Off
            && !(pill.sharing.now && settings.pill_hides_when_shared);
        if !wanted || !pill.shown {
            pill.open = false;
        }
        (wanted, std::mem::replace(&mut pill.shown, wanted))
    };
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        if !wanted {
            if let Some(window) = handle.get_webview_window(LABEL) {
                let _ = window.hide();
            }
            return;
        }
        create(&handle);
        place(&handle, &settings);
        if was {
            return;
        }
        if let Some(window) = handle.get_webview_window(LABEL) {
            let _ = window.emit("meeting-pill-shown", ());
            let _ = window.show();
        }
    });
}

pub fn resize(app: &AppHandle, open: bool) {
    lock(&PILL).open = open;
    refresh(app);
}

fn size() -> (f64, f64) {
    if lock(&PILL).open {
        OPEN
    } else {
        CLOSED
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Area {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

impl Area {
    fn holds(&self, spot: PillSpot) -> bool {
        (self.x..self.x + self.width).contains(&spot.x)
            && (self.y..self.y + self.height).contains(&spot.y)
    }

    /// Where a pill of this size goes: it opens away from the nearest edge,
    /// and never leaves the screen.
    fn place(&self, spot: PillSpot, (width, height): (f64, f64)) -> (f64, f64) {
        let half = CLOSED.1 / 2.0;
        let y = if self.is_low(spot.y) {
            spot.y + half - height
        } else {
            spot.y - half
        };
        let x = spot.x - width / 2.0;
        (
            x.clamp(self.x, self.x + (self.width - width).max(0.0)),
            y.clamp(self.y, self.y + (self.height - height).max(0.0)),
        )
    }

    /// The other way round: the spot of a window that was dragged here.
    fn spot(&self, (x, y): (f64, f64), (width, height): (f64, f64)) -> PillSpot {
        let half = CLOSED.1 / 2.0;
        let low = y + height - half;
        PillSpot {
            x: x + width / 2.0,
            y: if self.is_low(low) { low } else { y + half },
        }
    }

    fn is_low(&self, y: f64) -> bool {
        y > self.y + self.height / 2.0
    }
}

fn area_of(monitor: &tauri::Monitor) -> Area {
    let scale = monitor.scale_factor();
    let area = monitor.work_area();
    Area {
        x: f64::from(area.position.x) / scale,
        y: f64::from(area.position.y) / scale,
        width: f64::from(area.size.width) / scale,
        height: f64::from(area.size.height) / scale,
    }
}

fn place(app: &AppHandle, settings: &MeetingSettings) {
    let Some(window) = app.get_webview_window(LABEL) else {
        return;
    };
    // The screen it was dragged to may be gone.
    let chosen = settings.pill_spot.and_then(|spot| {
        let monitors = app.available_monitors().ok()?;
        let area = monitors.iter().map(area_of).find(|a| a.holds(spot))?;
        Some((area, spot))
    });
    let Some((area, spot)) = chosen.or_else(|| usual(app, &window, settings.pill)) else {
        return;
    };
    let (width, height) = size();
    let (x, y) = area.place(spot, (width, height));
    let _ = window.set_size(LogicalSize { width, height });
    let _ = window.set_position(LogicalPosition { x, y });
}

/// Centred at the chosen edge of the screen the pill is on, or that the
/// pointer is on when it first appears.
fn usual(
    app: &AppHandle,
    window: &WebviewWindow,
    position: PillPosition,
) -> Option<(Area, PillSpot)> {
    let current = window
        .is_visible()
        .unwrap_or(false)
        .then(|| window.current_monitor().ok().flatten())
        .flatten();
    let monitor = current.or_else(|| crate::overlay::get_monitor_with_cursor(app))?;
    let area = area_of(&monitor);
    let dictation_on_top = crate::settings::get_settings(app).overlay_position
        == crate::settings::OverlayPosition::Top;
    let beside = |same_edge: bool| if same_edge { DICTATION } else { 0.0 };
    let half = CLOSED.1 / 2.0;
    let y = match position {
        PillPosition::Top => area.y + EDGE + beside(dictation_on_top) + half,
        PillPosition::Bottom | PillPosition::Off => {
            area.y + area.height - EDGE - beside(!dictation_on_top) - half
        }
    };
    let x = area.x + area.width / 2.0;
    Some((area, PillSpot { x, y }))
}

/// Follow the pointer until the button is let go. `grabbed` is where in the
/// window the pointer took hold; `dropped` gets the place to remember.
///
/// Not the system's own window drag: that starts counting when it is asked,
/// by which time a quick pointer has left the pill behind.
#[cfg(target_os = "macos")]
pub fn drag(app: &AppHandle, grabbed: (f64, f64), dropped: impl FnOnce(PillSpot) + Send + 'static) {
    let Some(window) = app.get_webview_window(LABEL) else {
        return;
    };
    std::thread::spawn(move || {
        while pointer::is_down() {
            if let Some((x, y)) = pointer::location() {
                let (x, y) = (x - grabbed.0, y - grabbed.1);
                let _ = window.set_position(LogicalPosition { x, y });
            }
            std::thread::sleep(std::time::Duration::from_millis(8));
        }
        if let Some(spot) = spot_of(&window) {
            dropped(spot);
        }
    });
}

#[cfg(not(target_os = "macos"))]
pub fn drag(
    _app: &AppHandle,
    _grabbed: (f64, f64),
    _dropped: impl FnOnce(PillSpot) + Send + 'static,
) {
}

#[cfg(target_os = "macos")]
mod pointer {
    use std::ffi::c_void;

    #[repr(C)]
    struct Point {
        x: f64,
        y: f64,
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGEventSourceButtonState(state: i32, button: u32) -> bool;
        fn CGEventCreate(source: *const c_void) -> *const c_void;
        fn CGEventGetLocation(event: *const c_void) -> Point;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFRelease(object: *const c_void);
    }

    pub fn is_down() -> bool {
        const SESSION: i32 = 0;
        const LEFT: u32 = 0;
        // SAFETY: only reads the state of a mouse button.
        unsafe { CGEventSourceButtonState(SESSION, LEFT) }
    }

    /// On the desktop, in points from the top left of the main screen.
    pub fn location() -> Option<(f64, f64)> {
        // SAFETY: an event made here, checked, read once and released.
        unsafe {
            let event = CGEventCreate(std::ptr::null());
            if event.is_null() {
                return None;
            }
            let point = CGEventGetLocation(event);
            CFRelease(event);
            Some((point.x, point.y))
        }
    }
}

#[cfg(target_os = "macos")]
fn spot_of(window: &WebviewWindow) -> Option<PillSpot> {
    let monitor = window.current_monitor().ok()??;
    let scale = window.scale_factor().ok()?;
    let at = window.outer_position().ok()?.to_logical::<f64>(scale);
    Some(area_of(&monitor).spot((at.x, at.y), size()))
}

/// Whether anything is capturing the screen: a share, a screen recording.
///
/// Since macOS 15.4 a window can no longer keep itself out of a capture, so
/// the pill has to leave instead. macOS tells only through this private
/// call, which is looked up so that VoxBar still runs if it goes away.
#[cfg(target_os = "macos")]
pub fn screen_watched() -> bool {
    use std::sync::OnceLock;
    type Ask = unsafe extern "C" fn() -> bool;
    static ASK: OnceLock<Option<Ask>> = OnceLock::new();
    let ask = ASK.get_or_init(|| {
        // SAFETY: a lookup by a constant name; the function takes nothing
        // and returns a C bool.
        unsafe {
            let found = libc::dlsym(libc::RTLD_DEFAULT, c"CGSIsScreenWatcherPresent".as_ptr());
            (!found.is_null()).then(|| std::mem::transmute::<*mut libc::c_void, Ask>(found))
        }
    });
    // SAFETY: as above.
    ask.is_some_and(|ask| unsafe { ask() })
}

#[cfg(not(target_os = "macos"))]
pub fn screen_watched() -> bool {
    false
}

#[cfg(target_os = "macos")]
tauri_nspanel::tauri_panel! {
    panel!(MeetingPillPanel {
        config: {
            can_become_key_window: false,
            is_floating_panel: true
        }
    })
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

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: Area = Area {
        x: 1_000.0,
        y: 30.0,
        width: 1_400.0,
        height: 800.0,
    };

    #[test]
    fn opens_away_from_the_nearest_edge() {
        let low = PillSpot {
            x: 1_700.0,
            y: 790.0,
        };
        let (_, closed) = SCREEN.place(low, CLOSED);
        let (_, open) = SCREEN.place(low, OPEN);
        assert_eq!(closed + CLOSED.1, open + OPEN.1, "the bottom stays");
        let high = PillSpot { y: 60.0, ..low };
        assert_eq!(SCREEN.place(high, CLOSED).1, SCREEN.place(high, OPEN).1);
    }

    #[test]
    fn stays_on_the_screen_and_where_it_was_dropped() {
        for at in [(1_000.0, 30.0), (2_100.0, 680.0), (1_500.0, 300.0)] {
            for size in [CLOSED, OPEN] {
                assert_eq!(SCREEN.place(SCREEN.spot(at, size), size), at);
            }
        }
        let corner = SCREEN.spot((2_284.0, 786.0), CLOSED);
        assert_eq!(SCREEN.place(corner, OPEN), (2_100.0, 682.0));
    }

    #[test]
    fn leaves_for_a_share_but_not_for_our_own_recording() {
        // Shared before and during; then the share ends.
        let mut sharing = Sharing::default();
        assert!(sharing.look(true, true) && sharing.now);
        assert!(sharing.look(false, false) && !sharing.now);
        // Shared halfway through.
        assert!(sharing.look(false, true) && sharing.now);

        // Appeared as our own recording began.
        let mut ours = Sharing::default();
        assert!(!ours.look(false, true) && !ours.now);
        assert!(!ours.look(false, true));
    }
}
