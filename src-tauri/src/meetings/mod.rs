//! Meetings: record everything the Mac plays plus the microphone, then turn
//! the recording into an attributed transcript with a high-quality model
//! whenever the user asks.
//!
//! - `capture`: the recording itself. Nothing else may slow or stop it.
//! - `live`: the optional rough transcript during the meeting.
//! - `pipeline`: the quality pass afterwards.
//! - `align`: the pure logic the two passes share.
//!
//! Each meeting is a plain folder under `<app data>/meetings`, apart from
//! dictation history and its retention rules: only the user deletes one.

#[cfg(target_os = "macos")]
mod agent;
mod align;
mod capture;
pub mod commands;
mod listen;
mod live;
#[cfg(target_os = "macos")]
pub mod mcp;
mod notes;
mod pill;
mod pipeline;
mod polish;
mod store;
mod voiceprint;
mod watch;

use crate::engine_supervisor::{EngineSupervisor, LoadSpec};
use crate::llm_client::PostProcessFailureClass;
use crate::managers::model::{
    effective_language, EngineType, ModelInfo, ModelManager, HINGLISH_MODEL_ID,
};
use crate::managers::transcription::{meeting_engine, settings_load_spec};
use crate::settings::{get_settings, AppSettings, PostProcessProvider};
use capture::{Capture, CaptureStatus};
use live::Live;
use log::{error, info, warn};
use notes::NotePreset;
use pipeline::{Cancelled, Job, Plan, Stage};
use polish::PolishPreset;
use serde::{Deserialize, Serialize};
use specta::Type;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use store::Store;
use tauri::{AppHandle, Manager};
use tauri_specta::Event;
use watch::{Reminder, Watch};

pub const SPEAKER_ME: &str = "me";
pub const SPEAKER_OTHERS: &str = "others";
/// The language choice for mixed Hindi and English in Roman letters.
const HINGLISH: &str = "hi-Latn";
/// The model that tells voices apart.
pub const SPEAKER_MODEL_REPO: &str = "handy-computer/moss-transcribe-diarize-gguf";
const DEFAULT_MODEL_REPO: &str = "handy-computer/cohere-transcribe-03-2026-gguf";
const DEFAULT_LIVE_MODEL_REPO: &str = "handy-computer/parakeet-unified-en-0.6b-gguf";
/// About four hours of recording.
#[cfg(unix)]
const MIN_FREE_BYTES: u64 = 1 << 30;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Type)]
#[serde(default)]
pub struct MeetingSettings {
    /// Model for the transcript after the meeting. Empty: the default.
    pub model: String,
    /// `"auto"` or a language code.
    pub language: String,
    pub separate_speakers: bool,
    pub live_enabled: bool,
    /// Small model for the live view. Empty: the default.
    pub live_model: String,
    /// Where the on-screen pill sits while recording.
    pub pill: PillPosition,
    /// Where the user dragged it, instead.
    pub pill_spot: Option<PillSpot>,
    /// Take it off the screen while the screen is shared or recorded.
    pub pill_hides_when_shared: bool,
    /// Remind the user of a recording that seems forgotten.
    pub reminders: bool,
    /// What corrects a transcript when the user asks for it.
    pub polish: PolishSettings,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, Type)]
#[serde(default)]
pub struct PolishSettings {
    /// Use the server below instead of the Post Process page's engine.
    pub own_server: bool,
    /// An OpenAI-compatible endpoint, such as `http://localhost:8000/v1`.
    pub base_url: String,
    pub model: String,
    /// Added to the built-in instructions.
    pub instructions: String,
}

/// Where the key for the user's own server is kept, with the other keys.
pub const POLISH_KEY: &str = "meetings";
/// A model at home may think for a while about each part.
const POLISH_TIMEOUT_SECS: u64 = 600;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum PillPosition {
    Off,
    Top,
    Bottom,
}

/// The middle of the closed pill, on the desktop.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Type)]
pub struct PillSpot {
    pub x: f64,
    pub y: f64,
}

impl Default for MeetingSettings {
    fn default() -> Self {
        Self {
            model: String::new(),
            language: "auto".into(),
            separate_speakers: true,
            live_enabled: false,
            live_model: String::new(),
            pill: PillPosition::Bottom,
            pill_spot: None,
            pill_hides_when_shared: true,
            reminders: true,
            polish: PolishSettings::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum MeetingStatus {
    Recording,
    Recorded,
    Transcribed,
}

#[derive(Debug, Clone, Serialize, Deserialize, Type)]
pub struct Meeting {
    pub id: String,
    #[serde(default)]
    pub title: String,
    /// Unix seconds.
    pub started_at: i64,
    pub duration_ms: u64,
    pub status: MeetingStatus,
    /// VoxBar quit or crashed mid-recording; the audio up to then is kept.
    #[serde(default)]
    pub interrupted: bool,
    #[serde(default)]
    pub mic_heard: bool,
    #[serde(default)]
    pub system_heard: bool,
    /// Why the last transcription attempt failed.
    #[serde(default)]
    pub error: Option<String>,
    /// Name of the model that wrote the transcript.
    #[serde(default)]
    pub model: Option<String>,
    /// Clips the model could not transcribe.
    #[serde(default)]
    pub skipped: u32,
    /// Where the call ended, when the recording ran on after it.
    #[serde(default)]
    pub call_end_ms: Option<i64>,
    /// The transcript covers what was recorded after the call too.
    #[serde(default)]
    pub whole: bool,
    /// The transcript was changed after the models wrote it.
    #[serde(default)]
    pub edited: bool,
    /// The language model whose corrections the transcript holds.
    #[serde(default)]
    pub polished_by: Option<String>,
    /// What it was asked to do.
    #[serde(default)]
    pub polished_as: Option<PolishPreset>,
    /// Names the user gave speakers, by speaker key.
    #[serde(default)]
    pub speaker_names: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct TranscriptLine {
    /// `me`, `others`, or `s1`, `s2`, ...
    pub speaker: String,
    pub start_ms: i64,
    pub end_ms: i64,
    pub text: String,
}

/// A document a language model wrote from the transcript.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Type)]
pub struct MeetingNote {
    pub preset: NotePreset,
    /// Markdown.
    pub text: String,
    /// Name of the model that wrote it.
    pub model: String,
    /// Unix seconds.
    pub made_at: i64,
    /// Fingerprint of the transcript it was written from.
    pub made_from: String,
    /// The user changed it.
    #[serde(default)]
    pub edited: bool,
    /// The transcript changed since. Worked out on reading.
    #[serde(default)]
    pub outdated: bool,
}

#[derive(Debug, Clone, Serialize, Type)]
pub struct MeetingDetail {
    pub meeting: Meeting,
    pub lines: Vec<TranscriptLine>,
    /// The rough live transcript, shown until the real one exists.
    pub live_lines: Vec<TranscriptLine>,
    pub notes: Vec<MeetingNote>,
    pub markdown: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Type)]
pub struct MeetingProgress {
    pub id: String,
    pub stage: Stage,
    pub done: u32,
    pub total: u32,
}

#[derive(Debug, Clone, Serialize, Type)]
pub struct MeetingState {
    pub supported: bool,
    pub recording: Option<Meeting>,
    pub live: bool,
    pub live_lines: Vec<TranscriptLine>,
    pub job: Option<MeetingProgress>,
    pub settings: MeetingSettings,
    /// Id of the model that tells voices apart.
    pub speaker_model: Option<String>,
    /// Id of the model that writes the English parts of mixed speech.
    pub english_model: Option<String>,
    /// A key for the user's own correction server is saved.
    pub polish_key: bool,
    /// The user hid the pill for this recording.
    pub pill_away: bool,
}

/// Something in [`MeetingState`] or the meeting list changed.
#[derive(Debug, Clone, Serialize, Deserialize, Type, Event)]
pub struct MeetingsChangedEvent;

#[derive(Debug, Clone, Serialize, Deserialize, Type, Event)]
pub struct MeetingLevelEvent {
    pub elapsed_ms: u64,
    pub mic_level: f32,
    pub system_level: f32,
    pub mic_heard: bool,
    pub system_heard: bool,
    pub mic_name: Option<String>,
    pub mic_error: Option<String>,
    pub system_error: Option<String>,
    pub write_error: Option<String>,
    pub live_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Type, Event)]
pub struct MeetingLiveEvent {
    pub lines: Vec<TranscriptLine>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Type, Event)]
pub struct MeetingPolishFailedEvent {
    pub id: String,
    /// The document that was not written; none when it was a correction.
    pub note: Option<NotePreset>,
    pub error: String,
}

/// The language model that works on transcripts.
enum Writer {
    /// An OpenAI-compatible server, the user's or a cloud one.
    Server {
        provider: PostProcessProvider,
        key: String,
        model: String,
        timeout_secs: u64,
    },
    /// The Post Process page's on-device engine.
    OnDevice {
        app: AppHandle,
        settings: Box<AppSettings>,
        model: String,
    },
}

impl Writer {
    fn new(app: &AppHandle, settings: &AppSettings) -> Outcome<Self> {
        let own = &settings.meetings.polish;
        if own.own_server {
            let url = own.base_url.trim();
            let valid = reqwest::Url::parse(url)
                .is_ok_and(|u| matches!(u.scheme(), "http" | "https") && u.has_host());
            if !valid || own.model.trim().is_empty() {
                return Err("polish-server".into());
            }
            let mut provider = settings
                .post_process_provider("custom")
                .cloned()
                .ok_or("polish-server")?;
            provider.base_url = url.into();
            return Ok(Self::Server {
                provider,
                key: key_of(settings, POLISH_KEY),
                model: own.model.trim().into(),
                timeout_secs: POLISH_TIMEOUT_SECS,
            });
        }
        let provider = settings
            .active_post_process_provider()
            .cloned()
            .ok_or("polish-engine")?;
        let model = settings
            .post_process_models
            .get(&provider.id)
            .filter(|model| !model.trim().is_empty())
            .cloned()
            .ok_or("polish-engine")?;
        if provider.base_url.starts_with("http") {
            return Ok(Self::Server {
                key: key_of(settings, &provider.id),
                timeout_secs: settings
                    .post_process_timeout_secs_for(&provider.id)
                    .max(120),
                provider,
                model,
            });
        }
        Ok(Self::OnDevice {
            app: app.clone(),
            settings: Box::new(settings.clone()),
            model,
        })
    }

    fn name(&self) -> String {
        match self {
            Self::Server { model, .. } | Self::OnDevice { model, .. } => {
                // The file's name says enough about an on-device model.
                model.rsplit('/').next().unwrap_or(model).into()
            }
        }
    }

    /// The model VoxBar comes with for dictation. It corrects a sentence, but
    /// of a meeting it makes nonsense that looks like notes.
    fn is_tiny(&self) -> bool {
        matches!(self, Self::OnDevice { model, .. } if model == crate::local_llm::LOCAL_LLM_MODEL_ID)
    }

    fn chunk_lines(&self) -> usize {
        match self {
            Self::Server { .. } => polish::CHUNK_LINES,
            Self::OnDevice { .. } => polish::CHUNK_LINES_ON_DEVICE,
        }
    }

    /// Estimated tokens of a transcript to send for a document: to begin
    /// with, and at the least.
    fn reads(&self) -> (u64, u64) {
        match self {
            Self::Server { .. } => (15_000, 1_500),
            // The engine takes no more, less the lines about the meeting.
            Self::OnDevice { .. } => {
                let most = crate::local_llm::forecast::INPUT_TOKEN_CAP - 200;
                (most, most)
            }
        }
    }

    /// `task` tells the on-device engine's checks what to expect.
    fn ask(
        &self,
        task: Task,
        system: &str,
        message: &str,
        cancelled: &Arc<AtomicBool>,
    ) -> anyhow::Result<String> {
        let flag = Arc::clone(cancelled);
        let is_cancelled = Arc::new(move || flag.load(Ordering::SeqCst));
        if is_cancelled() {
            return Err(Cancelled.into());
        }
        let answer = tauri::async_runtime::block_on(async {
            let work = async {
                match self {
                    Self::Server {
                        provider,
                        key,
                        model,
                        timeout_secs,
                    } => crate::llm_client::send_chat_completion_with_schema(
                        provider,
                        key.clone(),
                        model,
                        message.into(),
                        Some(system.into()),
                        None,
                        matches!(provider.id.as_str(), "custom" | "openrouter"),
                        *timeout_secs,
                        Some(&*is_cancelled),
                    )
                    .await
                    .map_err(|e| {
                        let class = crate::post_process_runs::failure_class_str(e.class);
                        warn!("The language model server failed: {class}");
                        if e.class == PostProcessFailureClass::ContextLength {
                            return notes::TooLong.into();
                        }
                        anyhow::anyhow!("{e}")
                    })
                    .and_then(|done| {
                        if notes::was_cut(message, done.prompt_tokens) {
                            return Err(notes::TooLong.into());
                        }
                        Ok(done.content)
                    }),
                    Self::OnDevice { app, settings, .. } => {
                        crate::actions::post_process_for_meeting(
                            app,
                            settings,
                            message,
                            system,
                            task.id,
                            task.language,
                            is_cancelled.clone(),
                        )
                        .await
                        .map(Some)
                        // The log's run record has the engine's own reason.
                        .ok_or_else(|| anyhow::anyhow!("polish-weak"))
                    }
                }
            };
            let stop = async {
                while !is_cancelled() {
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
            };
            tokio::select! {
                answer = work => answer,
                () = stop => Err(Cancelled.into()),
            }
        })?;
        answer
            .filter(|text| !text.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("the model gave no answer"))
    }
}

#[derive(Clone, Copy)]
struct Task {
    id: &'static str,
    language: &'static str,
}

impl Task {
    const NOTES: Self = Self {
        id: crate::settings::MEETING_NOTES_TEMPLATE_ID,
        // Notes of a meeting in Hindi and English are in English.
        language: "en-Latn",
    };

    fn correct(preset: PolishPreset) -> Self {
        Self {
            id: "meeting",
            language: preset.language(),
        }
    }
}

/// Scheme, host and port.
fn origin(url: &str) -> Option<String> {
    let url = reqwest::Url::parse(url.trim()).ok()?;
    Some(url.origin().ascii_serialization())
}

fn key_of(settings: &AppSettings, id: &str) -> String {
    settings
        .post_process_api_keys
        .get(id)
        .cloned()
        .unwrap_or_default()
}

/// What a language model's work on a meeting needs.
struct Work<'a> {
    manager: &'a MeetingManager,
    id: &'a str,
    settings: &'a AppSettings,
    writer: &'a Writer,
    cancelled: &'a Arc<AtomicBool>,
}

impl Work<'_> {
    fn ask(&self, task: Task, system: &str, message: &str) -> anyhow::Result<String> {
        self.writer.ask(task, system, message, self.cancelled)
    }
}

struct Recording {
    meeting: Meeting,
    capture: Capture,
    live: Option<Live>,
    live_lines: Arc<Mutex<Vec<TranscriptLine>>>,
}

struct Running {
    progress: MeetingProgress,
    cancelled: Arc<AtomicBool>,
}

pub struct MeetingManager {
    app: AppHandle,
    store: Store,
    recording: Mutex<Option<Recording>>,
    /// Why the last work of a language model failed.
    polish_failure: Mutex<Option<String>>,
    job: Mutex<Option<Running>>,
    /// Holds the quality pass while a meeting is being recorded: the call
    /// gets the whole machine.
    paused: AtomicBool,
    engine: OnceLock<EngineSupervisor>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Errors cross to the UI as codes it translates; anything else is shown
/// as is.
type Outcome<T> = Result<T, String>;

pub fn init(app: &AppHandle) {
    let root = match crate::portable::resolve_app_data(app, "meetings") {
        Ok(root) => root,
        Err(e) => {
            error!("Meetings are unavailable, no app data directory: {e}");
            return;
        }
    };
    let store = Store::new(root);
    store.recover();
    let manager = Arc::new(MeetingManager {
        app: app.clone(),
        store,
        recording: Mutex::new(None),
        job: Mutex::new(None),
        polish_failure: Mutex::new(None),
        paused: AtomicBool::new(false),
        engine: OnceLock::new(),
    });
    #[cfg(target_os = "macos")]
    if let Ok(data) = crate::portable::app_data_dir(app) {
        agent::listen(Arc::clone(&manager), &data);
    }
    app.manage(manager);
}

/// Close a recording in progress properly when VoxBar quits.
pub fn shutdown(app: &AppHandle) {
    if let Some(manager) = app.try_state::<Arc<MeetingManager>>() {
        if let Some(running) = lock(&manager.job).as_ref() {
            running.cancelled.store(true, Ordering::SeqCst);
        }
        if manager.is_recording() {
            if let Err(e) = manager.stop() {
                error!("Could not finish the meeting recording on quit: {e}");
            }
        }
    }
}

/// Whether a meeting is being recorded; `None` where that is not possible.
pub fn tray_state(app: &AppHandle) -> Option<bool> {
    let manager = app.try_state::<Arc<MeetingManager>>()?;
    // Not `is_recording`: this runs on the UI thread, and that lock is held
    // while macOS shows a permission prompt.
    capture::supported().then(|| manager.paused.load(Ordering::SeqCst))
}

/// The tray's Start/Stop item.
/// Whether the tray offers to hide the pill (`true`) or to show it; `None`
/// when there is no pill to speak of.
pub fn tray_pill(app: &AppHandle) -> Option<bool> {
    let on = get_settings(app).meetings.pill != PillPosition::Off;
    (on && tray_state(app) == Some(true)).then(|| !pill::is_away())
}

pub fn toggle_pill(app: &AppHandle) {
    if let Some(manager) = app.try_state::<Arc<MeetingManager>>() {
        manager.set_pill_away(!pill::is_away());
    }
}

pub fn toggle(app: &AppHandle) {
    let Some(manager) = app.try_state::<Arc<MeetingManager>>() else {
        return;
    };
    let manager = Arc::clone(&manager);
    std::thread::spawn(move || {
        let result = if manager.is_recording() {
            manager.stop().map(|_| ())
        } else {
            manager.start()
        };
        if let Err(e) = result {
            error!("Meeting toggle from the tray failed: {e}");
            crate::show_main_window(&manager.app);
        }
    });
}

/// Id and category of the reminder, and the id of its Stop button.
const REMINDER: &str = "meeting-reminder";
const STOP: &str = "meeting-stop";
const KEEP: &str = "meeting-keep";

fn remind(app: &AppHandle, reminder: Reminder, elapsed_ms: u64) {
    let settings = get_settings(app);
    if !settings.meetings.reminders {
        return;
    }
    info!("Meeting reminder: {reminder:?} at {elapsed_ms} ms");
    let strings = crate::tray_i18n::get_tray_translations(Some(settings.app_language));
    let body = match reminder {
        Reminder::CallOver => strings.meeting_remind_over,
        Reminder::Quiet => strings.meeting_remind_quiet,
        Reminder::Long => strings.meeting_remind_long,
    }
    .replace("{{minutes}}", &(elapsed_ms / 60_000).to_string());
    #[cfg(target_os = "macos")]
    std::thread::spawn(move || {
        use crate::notify::{Button, Notice};
        let sent = crate::notify::send(Notice {
            title: strings.meeting_remind_title,
            body,
            code: REMINDER.into(),
            target: "meetings".into(),
            buttons: vec![
                Button {
                    id: STOP,
                    title: strings.meeting_stop,
                },
                Button {
                    id: KEEP,
                    title: strings.meeting_remind_keep,
                },
            ],
            id: Some(REMINDER.into()),
        });
        if let Err(e) = sent {
            warn!("The meeting reminder was not shown: {e}");
        }
    });
    #[cfg(not(target_os = "macos"))]
    let _ = (body, REMINDER, KEEP);
}

/// A button on the reminder. Returns whether it was one of ours.
pub fn reminder_action(app: &AppHandle, action: &str) -> bool {
    if action == STOP {
        if let Some(manager) = app.try_state::<Arc<MeetingManager>>() {
            let manager = Arc::clone(&manager);
            std::thread::spawn(move || {
                if let Err(e) = manager.stop() {
                    error!("Stopping the meeting from its reminder failed: {e}");
                }
            });
        }
    }
    action == STOP || action == KEEP
}

impl MeetingManager {
    pub fn is_recording(&self) -> bool {
        lock(&self.recording).is_some()
    }

    fn changed(&self) {
        let _ = MeetingsChangedEvent.emit(&self.app);
        let _ = crate::tray::update_tray_menu(&self.app);
    }

    fn models(&self) -> Arc<ModelManager> {
        Arc::clone(&self.app.state::<Arc<ModelManager>>())
    }

    /// Settings with the empty model choices filled in.
    pub fn settings(&self) -> MeetingSettings {
        let mut settings = get_settings(&self.app).meetings;
        let models = self.models();
        if settings.model.is_empty() {
            settings.model = model_in(&models, DEFAULT_MODEL_REPO).unwrap_or_default();
        }
        if settings.live_model.is_empty() {
            settings.live_model = model_in(&models, DEFAULT_LIVE_MODEL_REPO).unwrap_or_default();
        }
        settings
    }

    pub fn save_settings(&self, meetings: MeetingSettings) {
        let mut settings = get_settings(&self.app);
        // A key goes to the server it was typed for and nowhere else.
        if origin(&meetings.polish.base_url) != origin(&settings.meetings.polish.base_url) {
            settings.post_process_api_keys.remove(POLISH_KEY);
        }
        settings.meetings = meetings;
        crate::settings::write_settings(&self.app, settings);
        pill::refresh(&self.app);
        self.changed();
    }

    /// Hide the pill for this recording, or bring it back.
    pub fn set_pill_away(&self, away: bool) {
        pill::set_away(&self.app, away);
        self.changed();
    }

    pub fn drag_pill(self: &Arc<Self>, grabbed: (f64, f64)) {
        let manager = Arc::clone(self);
        pill::drag(&self.app, grabbed, move |spot| {
            let mut settings = manager.settings();
            settings.pill_spot = Some(spot);
            manager.save_settings(settings);
        });
    }

    pub fn state(&self) -> MeetingState {
        let (recording, live, live_lines) = match lock(&self.recording).as_ref() {
            Some(r) => (
                Some(r.meeting.clone()),
                r.live.is_some(),
                lock(&r.live_lines).clone(),
            ),
            None => (None, false, Vec::new()),
        };
        MeetingState {
            supported: capture::supported(),
            recording,
            live,
            live_lines,
            job: lock(&self.job).as_ref().map(|j| j.progress.clone()),
            settings: self.settings(),
            speaker_model: model_in(&self.models(), SPEAKER_MODEL_REPO),
            english_model: model_in(&self.models(), DEFAULT_MODEL_REPO),
            polish_key: get_settings(&self.app)
                .post_process_api_keys
                .get(POLISH_KEY)
                .is_some_and(|key| !key.is_empty()),
            pill_away: pill::is_away(),
        }
    }

    pub fn start(self: &Arc<Self>) -> Outcome<()> {
        let mut recording = lock(&self.recording);
        if recording.is_some() {
            return Ok(());
        }
        #[cfg(unix)]
        if self.store.free_bytes().is_some_and(|f| f < MIN_FREE_BYTES) {
            return Err("low-disk".into());
        }
        let meeting = self.store.create().map_err(|e| format!("{e:#}"))?;
        let folder = self.store.folder(&meeting.id)?;
        let live_lines = Arc::new(Mutex::new(Vec::new()));
        let live_error = Arc::new(Mutex::new(None));

        // The live view is a bonus: whatever goes wrong with it, record.
        let live = self.settings().live_enabled.then(|| {
            self.start_live(
                folder.clone(),
                Arc::clone(&live_lines),
                Arc::clone(&live_error),
            )
        });
        let (live, live_audio) = match live {
            Some(Ok((live, audio))) => (Some(live), Some(audio)),
            Some(Err(e)) => {
                warn!("Recording without live transcription: {e}");
                *lock(&live_error) = Some(e);
                (None, None)
            }
            None => (None, None),
        };

        let app = self.app.clone();
        let manager = Arc::downgrade(self);
        let stopping = AtomicBool::new(false);
        let watch = Mutex::new(Watch::default());
        let on_status = move |status: &CaptureStatus| {
            let _ = level_event(status, lock(&live_error).clone()).emit(&app);
            pill::tick(&app);
            let forgotten =
                lock(&watch).tick(status.elapsed_ms, status.mic_level, status.system_level);
            if let Some(reminder) = forgotten {
                remind(&app, reminder, status.elapsed_ms);
            }
            if status.write_error.is_some() && !stopping.swap(true, Ordering::SeqCst) {
                // From another thread: stopping joins the one calling this.
                if let Some(manager) = manager.upgrade() {
                    std::thread::spawn(move || manager.stop());
                }
            }
        };
        let microphone = get_settings(&self.app).selected_microphone;
        let watched = pill::screen_watched();
        let capture = Capture::start(&folder, microphone.as_deref(), live_audio, on_status);
        let capture = match capture {
            Ok(capture) => capture,
            Err(e) => {
                if let Some(live) = live {
                    std::thread::spawn(move || live.stop());
                }
                let _ = self.store.delete(&meeting.id);
                return Err(format!("{e:#}"));
            }
        };
        info!("Meeting {} started", meeting.id);
        self.paused.store(true, Ordering::SeqCst);
        *recording = Some(Recording {
            meeting,
            capture,
            live,
            live_lines,
        });
        drop(recording);
        self.changed();
        pill::started(&self.app, watched);
        crate::tray::pin_for_meeting(&self.app, true);
        // Ask now, not hours later when the reminder is due.
        #[cfg(target_os = "macos")]
        if self.settings().reminders {
            std::thread::spawn(crate::notification_permission::request_if_needed);
        }
        Ok(())
    }

    fn start_live(
        &self,
        folder: PathBuf,
        lines: Arc<Mutex<Vec<TranscriptLine>>>,
        error: Arc<Mutex<Option<String>>>,
    ) -> Outcome<(Live, std::sync::mpsc::Sender<capture::LiveAudio>)> {
        let settings = self.settings();
        let (info, model) = self.model(&settings.live_model)?;
        let app = self.app.clone();
        Live::start(
            model,
            &self.vad_path()?,
            language_for(&settings.language, &info),
            writes_hinglish(&settings.language, &info),
            crate::managers::transcription::meeting_gpu_allowed(),
            move |all| {
                *lock(&lines) = all.to_vec();
                if let Err(e) = store::write_json(&folder.join(store::LIVE_FILE), &all) {
                    warn!("Saving the live transcript failed: {e:#}");
                }
                let _ = MeetingLiveEvent {
                    lines: all.to_vec(),
                }
                .emit(&app);
            },
            move |message| *lock(&error) = Some(message),
        )
        .map_err(|e| format!("{e:#}"))
    }

    pub fn stop(&self) -> Outcome<Option<String>> {
        let Some(recording) = lock(&self.recording).take() else {
            return Ok(None);
        };
        let mut meeting = recording.meeting;
        let result = recording.capture.stop();
        if let Some(live) = recording.live {
            // Off this thread: a model still loading takes a while to stop.
            std::thread::spawn(move || live.stop());
        }
        self.paused.store(false, Ordering::SeqCst);
        pill::stopped(&self.app);
        crate::tray::pin_for_meeting(&self.app, false);
        #[cfg(target_os = "macos")]
        crate::notify::withdraw(REMINDER);
        let id = meeting.id.clone();
        let saved = match result {
            Ok(recorded) => {
                meeting.duration_ms = recorded.duration_ms;
                meeting.mic_heard = recorded.status.mic_heard;
                meeting.system_heard = recorded.status.system_heard;
                meeting.error = recorded.status.write_error;
                meeting.status = MeetingStatus::Recorded;
                info!("Meeting {id} stopped after {} ms", meeting.duration_ms);
                self.store.save(&meeting).map_err(|e| format!("{e:#}"))
            }
            Err(e) => {
                error!("Meeting {id} did not close cleanly, repairing: {e:#}");
                self.store.recover();
                Ok(())
            }
        };
        self.changed();
        saved.map(|()| Some(id))
    }

    /// `whole`: also what was recorded after the call ended.
    pub fn transcribe(self: &Arc<Self>, id: &str, whole: bool) -> Outcome<()> {
        if self.is_recording() {
            return Err("recording".into());
        }
        let settings = self.settings();
        let mut meeting = self.store.load(id)?;
        let folder = self.store.folder(id)?;
        let (info, model) = self.model(&settings.model)?;
        let speaker_model = if settings.separate_speakers {
            let id = model_in(&self.models(), SPEAKER_MODEL_REPO).ok_or("speaker-model-missing")?;
            Some(self.model(&id).map_err(|_| "speaker-model-missing")?.1)
        } else {
            None
        };
        // Mixed speech gets the English model's help when it is here.
        let english_model = (info.id == HINGLISH_MODEL_ID)
            .then(|| model_in(&self.models(), DEFAULT_MODEL_REPO))
            .flatten()
            .and_then(|id| self.model(&id).ok());
        let model_name = match &english_model {
            Some((english, _)) => format!("{} + {}", info.name, english.name),
            None => info.name.clone(),
        };
        let app_settings = get_settings(&self.app);
        if app_settings.memory_pressure_guard {
            let needed = info.size_mb.saturating_mul(1024 * 1024) * 3 / 2;
            let free = crate::memory::probe_availability().available_bytes;
            if free.is_some_and(|free| free < needed) {
                return Err("memory".into());
            }
        }
        let plan = Plan {
            mic: folder.join(capture::MIC_FILE),
            system: folder.join(capture::SYSTEM_FILE),
            vad: self.vad_path()?,
            model,
            english_model: english_model.map(|(_, model)| model),
            voiceprints: crate::portable::resolve_app_data(&self.app, "models")
                .map_err(|e| e.to_string())?,
            whole,
            speaker_model,
            language: language_for(&settings.language, &info),
            hinglish: writes_hinglish(&settings.language, &info),
            vocabulary: app_settings.custom_words,
        };

        let cancelled = self.begin(id, Stage::Listening)?;

        let manager = Arc::clone(self);
        let id = id.to_string();
        std::thread::spawn(move || {
            let started = std::time::Instant::now();
            let engine = manager.engine.get_or_init(meeting_engine);
            let run = std::panic::AssertUnwindSafe(|| {
                Job {
                    engine,
                    cancelled: &cancelled,
                    paused: &manager.paused,
                    progress: &|stage, done, total| manager.progress(stage, done, total),
                }
                .run(plan)
            });
            let result = std::panic::catch_unwind(run)
                .unwrap_or_else(|_| Err(anyhow::anyhow!("transcription crashed")));
            engine.unload();
            // The title or speaker names may have changed meanwhile.
            if let Ok(current) = manager.store.load(&id) {
                meeting = current;
            }
            let saved = match result {
                Ok(outcome) => {
                    info!("Meeting {id} transcribed in {:.0?}", started.elapsed());
                    meeting.status = MeetingStatus::Transcribed;
                    meeting.model = Some(model_name);
                    meeting.error = None;
                    meeting.skipped = outcome.skipped as u32;
                    meeting.call_end_ms = outcome.report.call_end_ms;
                    meeting.whole = whole;
                    meeting.edited = false;
                    meeting.polished_by = None;
                    meeting.polished_as = None;
                    // Speaker numbers are new on every run.
                    meeting.speaker_names.retain(|key, _| key == SPEAKER_ME);
                    manager
                        .store
                        .save_transcript(&meeting, &outcome.lines, &outcome.report)
                }
                Err(e) if e.is::<Cancelled>() => Ok(()),
                Err(e) => {
                    error!("Meeting {id} transcription failed: {e:#}");
                    meeting.error = Some(format!("{e:#}"));
                    manager.store.save(&meeting)
                }
            };
            if let Err(e) = saved {
                error!("Saving meeting {id} failed: {e:#}");
            }
            *lock(&manager.job) = None;
            manager.changed();
        });
        Ok(())
    }

    /// Claim the one job there can be. Returns its cancel flag.
    fn begin(&self, id: &str, stage: Stage) -> Outcome<Arc<AtomicBool>> {
        let cancelled = Arc::new(AtomicBool::new(false));
        let mut job = lock(&self.job);
        if job.is_some() {
            return Err("busy".into());
        }
        *job = Some(Running {
            progress: MeetingProgress {
                id: id.to_string(),
                stage,
                done: 0,
                total: 0,
            },
            cancelled: Arc::clone(&cancelled),
        });
        drop(job);
        self.changed();
        Ok(cancelled)
    }

    pub fn set_polish_key(&self, key: &str) {
        let mut settings = get_settings(&self.app);
        settings
            .post_process_api_keys
            .insert(POLISH_KEY.into(), key.trim().into());
        crate::settings::write_settings(&self.app, settings);
        self.changed();
    }

    /// Have a language model work on the transcript's words.
    pub fn polish(self: &Arc<Self>, id: &str, preset: PolishPreset) -> Outcome<()> {
        let lines = self.store.lines(id)?;
        self.with_writer(id, Stage::Polishing, None, move |work| {
            let meeting = work
                .manager
                .store
                .load(work.id)
                .map_err(anyhow::Error::msg)?;
            let request = polish::Request {
                preset,
                lines: &lines,
                speaker: &|key| store::speaker_name(&meeting, key),
                vocabulary: &work.settings.custom_words,
                instructions: &work.settings.meetings.polish.instructions,
                chunk_lines: work.writer.chunk_lines(),
            };
            let polished = polish::polish(
                &request,
                &|system, message| work.ask(Task::correct(preset), system, message),
                &|done, total| work.manager.progress(Stage::Polishing, done, total),
            )?;
            work.manager
                .store
                .save_polished(work.id, polished.lines, work.writer.name(), preset)
                .map_err(anyhow::Error::msg)
        })
    }

    /// Have a language model write a document from the transcript.
    pub fn write_note(self: &Arc<Self>, id: &str, preset: NotePreset) -> Outcome<()> {
        let transcript = self.store.transcript_text(id)?;
        if transcript.is_empty() {
            return Err("nothing-said".into());
        }
        let about = self.store.about(id)?;
        self.with_writer(id, Stage::Writing, Some(preset), move |work| {
            let (most, least) = work.writer.reads();
            let request = notes::Request {
                preset,
                about: &about,
                transcript: &transcript,
                vocabulary: &work.settings.custom_words,
                instructions: &work.settings.meetings.polish.instructions,
                most,
                least,
            };
            let text = notes::write(
                &request,
                &|system, message| work.ask(Task::NOTES, system, message),
                &|done, total| work.manager.progress(Stage::Writing, done, total),
            )?;
            let note = MeetingNote {
                preset,
                text,
                model: work.writer.name(),
                made_at: chrono::Utc::now().timestamp(),
                made_from: store::fingerprint(&transcript),
                edited: false,
                outdated: false,
            };
            work.manager
                .store
                .save_note(work.id, note)
                .map_err(anyhow::Error::msg)
        })
    }

    /// Run a language model's work on a meeting in the background.
    fn with_writer(
        self: &Arc<Self>,
        id: &str,
        stage: Stage,
        note: Option<NotePreset>,
        run: impl FnOnce(&Work) -> anyhow::Result<()> + Send + 'static,
    ) -> Outcome<()> {
        let settings = get_settings(&self.app);
        let writer = Writer::new(&self.app, &settings)?;
        if note.is_some() && writer.is_tiny() {
            return Err("notes-tiny".into());
        }
        let cancelled = self.begin(id, stage)?;
        *lock(&self.polish_failure) = None;
        let manager = Arc::clone(self);
        let id = id.to_string();
        std::thread::spawn(move || {
            let work = Work {
                manager: &manager,
                id: &id,
                settings: &settings,
                writer: &writer,
                cancelled: &cancelled,
            };
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&work)))
                .unwrap_or_else(|_| Err(anyhow::anyhow!("working on the transcript crashed")));
            if let Err(e) = result {
                if !e.is::<Cancelled>() {
                    error!("A language model's work on meeting {id} failed");
                    let error = format!("{e:#}");
                    *lock(&manager.polish_failure) = Some(error.clone());
                    let _ = MeetingPolishFailedEvent {
                        id: id.clone(),
                        note,
                        error,
                    }
                    .emit(&manager.app);
                }
            }
            *lock(&manager.job) = None;
            manager.changed();
        });
        Ok(())
    }

    /// Change a document's words; empty deletes it.
    pub fn edit_note(&self, id: &str, preset: NotePreset, text: &str) -> Outcome<()> {
        self.not_working_on(id)?;
        self.store.edit_note(id, preset, text)?;
        self.changed();
        Ok(())
    }

    /// Ask the user's own server for a word, to see that it answers.
    pub fn test_polish(&self) -> Outcome<String> {
        let settings = get_settings(&self.app);
        let writer = Writer::new(&self.app, &settings)?;
        writer
            .ask(
                Task::NOTES,
                "Answer with one short sentence.",
                "Say that you are ready.",
                &Arc::new(AtomicBool::new(false)),
            )
            .map_err(|e| format!("{e:#}"))
    }

    pub fn unpolish(&self, id: &str) -> Outcome<()> {
        self.not_working_on(id)?;
        self.store.unpolish(id)?;
        self.changed();
        Ok(())
    }

    fn progress(&self, stage: Stage, done: usize, total: usize) {
        if let Some(job) = lock(&self.job).as_mut() {
            job.progress.stage = stage;
            job.progress.done = done as u32;
            job.progress.total = total as u32;
        }
        let _ = MeetingsChangedEvent.emit(&self.app);
    }

    pub fn cancel_transcription(&self) {
        if let Some(job) = lock(&self.job).as_ref() {
            job.cancelled.store(true, Ordering::SeqCst);
            if let Some(engine) = self.engine.get() {
                engine.cancel();
            }
        }
    }

    pub fn list(&self) -> Vec<Meeting> {
        let mut meetings = self.store.list();
        meetings.retain(|m| m.status != MeetingStatus::Recording);
        meetings
    }

    pub fn detail(&self, id: &str) -> Outcome<MeetingDetail> {
        self.store.detail(id)
    }

    pub fn rename(&self, id: &str, title: &str) -> Outcome<()> {
        self.edit(id, |meeting| meeting.title = title.trim().to_string())
    }

    pub fn rename_speaker(&self, id: &str, speaker: &str, name: &str) -> Outcome<()> {
        self.edit(id, |meeting| {
            let name = name.trim();
            if name.is_empty() {
                meeting.speaker_names.remove(speaker);
            } else {
                meeting.speaker_names.insert(speaker.into(), name.into());
            }
        })
    }

    /// Replace the transcript with an edited one. The models' version stays.
    pub fn save_lines(&self, id: &str, lines: Vec<TranscriptLine>) -> Outcome<()> {
        self.not_working_on(id)?;
        self.store.save_edited(id, lines)?;
        self.changed();
        Ok(())
    }

    /// Undo every change since the models wrote the transcript.
    pub fn restore_lines(&self, id: &str) -> Outcome<()> {
        self.not_working_on(id)?;
        self.store.restore(id)?;
        self.changed();
        Ok(())
    }

    fn not_working_on(&self, id: &str) -> Outcome<()> {
        let working = lock(&self.job)
            .as_ref()
            .is_some_and(|j| j.progress.id == id);
        if working {
            return Err("busy".into());
        }
        Ok(())
    }

    fn edit(&self, id: &str, change: impl FnOnce(&mut Meeting)) -> Outcome<()> {
        let mut meeting = self.store.load(id)?;
        change(&mut meeting);
        self.store.save(&meeting).map_err(|e| format!("{e:#}"))?;
        self.changed();
        Ok(())
    }

    pub fn delete(&self, id: &str) -> Outcome<()> {
        if lock(&self.recording)
            .as_ref()
            .is_some_and(|r| r.meeting.id == id)
        {
            return Err("recording".into());
        }
        self.not_working_on(id)?;
        self.store.delete(id)?;
        self.changed();
        Ok(())
    }

    /// Part of the recording, both tracks together, as a WAV file.
    pub fn clip(&self, id: &str, start_ms: i64, end_ms: i64) -> Outcome<Vec<u8>> {
        listen::clip(&self.store.folder(id)?, start_ms, end_ms).map_err(|e| format!("{e:#}"))
    }

    pub fn folder(&self, id: &str) -> Outcome<PathBuf> {
        self.store.folder(id)
    }

    fn model(&self, id: &str) -> Outcome<(ModelInfo, LoadSpec)> {
        let models = self.models();
        let info = models
            .get_model_info(id)
            .filter(|m| m.is_downloaded && matches!(m.engine_type, EngineType::TranscribeCpp))
            .ok_or("model-missing")?;
        let path = models.get_model_path(id).map_err(|e| e.to_string())?;
        Ok((info, settings_load_spec(&self.app, path)))
    }

    fn vad_path(&self) -> Outcome<PathBuf> {
        self.app
            .path()
            .resolve(
                "resources/models/silero_vad_v4.onnx",
                tauri::path::BaseDirectory::Resource,
            )
            .map_err(|e| e.to_string())
    }
}

/// The installed file of a repo when there is one, else its default file.
fn model_in(models: &ModelManager, repo: &str) -> Option<String> {
    let mut found: Vec<ModelInfo> = models
        .get_available_models()
        .into_iter()
        .filter(|m| m.id == repo || m.id.strip_prefix(repo).is_some_and(|r| r.starts_with('/')))
        .collect();
    found.sort_by_key(|m| !m.is_downloaded);
    found.into_iter().next().map(|m| m.id)
}

/// The language to ask for, or `None` to let the model detect it.
fn language_for(wanted: &str, model: &ModelInfo) -> Option<String> {
    let language = effective_language(
        wanted,
        &model.supported_languages,
        model.supports_language_detection,
    );
    (language != "auto").then_some(language)
}

fn writes_hinglish(language: &str, model: &ModelInfo) -> bool {
    language == HINGLISH || model.id == HINGLISH_MODEL_ID
}

fn level_event(status: &CaptureStatus, live_error: Option<String>) -> MeetingLevelEvent {
    MeetingLevelEvent {
        elapsed_ms: status.elapsed_ms,
        mic_level: status.mic_level,
        system_level: status.system_level,
        mic_heard: status.mic_heard,
        system_heard: status.system_heard,
        mic_name: status.mic_name.clone(),
        mic_error: status.mic_error.clone(),
        system_error: status.system_error.clone(),
        write_error: status.write_error.clone(),
        live_error,
    }
}

#[cfg(test)]
mod polish_key {
    use super::origin;

    #[test]
    fn a_key_stays_with_its_server() {
        let home = origin("http://localhost:8000/v1");
        assert_eq!(home, origin(" http://localhost:8000/v2 "));
        for other in [
            "",
            "https://localhost:8000/v1",
            "http://localhost:8001/v1",
            "http://localhost.example.com:8000/v1",
        ] {
            assert_ne!(home, origin(other), "{other}");
        }
    }
}

#[cfg(test)]
mod polish_live {
    use super::*;

    fn set(name: &str) -> String {
        std::env::var(name).unwrap_or_else(|_| panic!("set {name}"))
    }

    fn server() -> Writer {
        let provider = PostProcessProvider {
            id: "custom".into(),
            label: "Test".into(),
            base_url: set("POLISH_URL"),
            allow_base_url_edit: true,
            models_endpoint: None,
            supports_structured_output: false,
            default_timeout_secs: 60,
        };
        Writer::Server {
            provider,
            key: String::new(),
            model: set("POLISH_MODEL"),
            timeout_secs: POLISH_TIMEOUT_SECS,
        }
    }

    /// `POLISH_URL`, `POLISH_MODEL`, and `NOTES_MEETING` (a meeting's folder).
    #[test]
    #[ignore = "needs a language model server"]
    fn a_real_server_writes_every_document() {
        let writer = server();
        let folder = PathBuf::from(set("NOTES_MEETING"));
        let id = folder.file_name().unwrap().to_str().unwrap();
        let store = Store::new(folder.parent().unwrap().into());
        let transcript = store.transcript_text(id).unwrap();
        let about = store.about(id).unwrap();
        let only = std::env::var("NOTES_ONLY").unwrap_or_default();
        let (mut most, least) = writer.reads();
        if let Ok(tokens) = std::env::var("NOTES_TOKENS") {
            most = tokens.parse().unwrap();
        }
        let never = Arc::new(AtomicBool::new(false));
        for preset in NotePreset::ALL {
            if !preset.title().contains(&only) {
                continue;
            }
            let started = std::time::Instant::now();
            let request = notes::Request {
                preset,
                about: &about,
                transcript: &transcript,
                vocabulary: &[],
                instructions: "",
                most,
                least: least.min(most),
            };
            let steps = std::cell::Cell::new(1);
            let note = notes::write(
                &request,
                &|s, m| writer.ask(Task::NOTES, s, m, &never),
                &|_, total| steps.set(total),
            );
            println!(
                "=== {} ({:.0?}, {} steps)\n{}\n",
                preset.title(),
                started.elapsed(),
                steps.get(),
                note.unwrap_or_else(|e| format!("FAILED: {e:#}"))
            );
        }
    }

    /// `POLISH_URL`, `POLISH_MODEL` and `POLISH_LINES` (a transcript.json).
    #[test]
    #[ignore = "needs a language model server"]
    fn a_real_server_corrects_a_transcript() {
        let writer = server();
        let lines: Vec<TranscriptLine> =
            serde_json::from_slice(&std::fs::read(set("POLISH_LINES")).unwrap()).unwrap();
        let words: Vec<String> = std::env::var("POLISH_WORDS")
            .map(|w| w.split(',').map(str::to_string).collect())
            .unwrap_or_default();
        let preset = std::env::var("POLISH_AS")
            .map(|p| serde_json::from_value(p.into()).unwrap())
            .unwrap_or_default();
        let request = polish::Request {
            preset,
            lines: &lines,
            speaker: &|key| key.to_string(),
            vocabulary: &words,
            instructions: "",
            chunk_lines: polish::CHUNK_LINES,
        };
        let started = std::time::Instant::now();
        let never = Arc::new(AtomicBool::new(false));
        let polished = polish::polish(
            &request,
            &|s, m| writer.ask(Task::correct(preset), s, m, &never),
            &|_, _| {},
        )
        .unwrap();
        for (old, new) in lines.iter().zip(&polished.lines) {
            if old.text != new.text {
                println!("- {}\n+ {}", old.text, new.text);
            }
        }
        println!(
            "{} of {} changed, {} untouched, {:.0?}",
            polished.changed,
            lines.len(),
            polished.untouched,
            started.elapsed()
        );
    }
}
