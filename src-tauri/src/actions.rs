#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use crate::apple_intelligence;
use crate::audio_feedback::{play_feedback_sound, play_feedback_sound_blocking, SoundType};
use crate::audio_toolkit::{is_microphone_access_denied, is_no_input_device_error, VadPolicy};
use crate::managers::audio::{AudioRecordingManager, CaptureSource};
use crate::managers::history::HistoryManager;
use crate::managers::model::ModelManager;
use crate::managers::transcription::{StreamTextEvent, StreamWorkKind, TranscriptionManager};
use crate::settings::{
    get_settings, AppSettings, ModelUnloadTimeout, OverlayStyle, APPLE_INTELLIGENCE_PROVIDER_ID,
};
use crate::shortcut;
use crate::tray::{set_tray_state, TrayIconState};
use crate::utils::{
    self, show_processing_overlay, show_recording_overlay, show_transcribing_overlay,
};
use crate::TranscriptionCoordinator;
use log::{debug, error, info, warn};
use once_cell::sync::Lazy;
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::Manager;
use tauri::{AppHandle, Emitter};
use tauri_specta::Event as _;

const CANCELLATION_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// How long the final-text preview stays on screen before the paste fires
/// when `preview_before_paste` is enabled.
const PREVIEW_BEFORE_PASTE_DELAY: Duration = Duration::from_millis(1200);

/// v1.6.2 W1-L2: serializes the ASR-engine-consuming region of the stop
/// pipeline (stream finalize and its batch fallback) across CONCURRENT
/// pipelines. Several phones' sessions may record simultaneously (per-lane
/// recorders), so their stop pipelines can overlap - but the transcription
/// engine is a process singleton, and two pipelines driving it at once (a
/// finalize racing a batch, or two batches contending the resident model)
/// has no defined behavior. Capture stays fully concurrent; only the
/// engine step waits its turn.
static ENGINE_PIPELINE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Clone, serde::Serialize)]
struct RecordingErrorEvent {
    error_type: String,
    detail: Option<String>,
}

/// Drop guard that finishes the transcription pipeline, including immediate
/// model unloading on early exits. v1.6.2 W1-L2: carries the pipeline's
/// session key (a companion lane, or None for the keyboard session), so the
/// coordinator resumes exactly the machine whose pipeline drained when
/// several phones' pipelines overlap.
struct FinishGuard(AppHandle, Arc<TranscriptionManager>, Option<u64>);
impl Drop for FinishGuard {
    fn drop(&mut self) {
        // The cancel shortcut stays registered for the WHOLE pipeline
        // (Recording through Processing: finalize, batch, post-process,
        // paste). It used to be unregistered the moment stop() fired, which
        // left a wedged post-process request with no keyboard escape
        // (the handler gate also required a live recording), so only the
        // tray Cancel could break out. Unregistering here, at the true end
        // of the pipeline, keeps Escape alive the entire time. Fleet pass 2:
        // this releases ONLY this pipeline's session want - the key stays
        // armed while any OTHER session still wants it (overlapping
        // pipelines are a v1.6.2 design fact).
        crate::shortcut::unregister_cancel_shortcut(&self.0, self.2);
        // Fleet pass 2: leave the in-flight pipeline registry the same way
        // (the Escape path's abort-all resolution reads it).
        unregister_in_flight_pipeline(self.2);
        self.1.maybe_unload_immediately("transcription session");
        if let Some(c) = self.0.try_state::<TranscriptionCoordinator>() {
            c.notify_processing_finished_for(self.2);
        }
        // The pipeline just freed its large transient buffers (captured PCM,
        // WAV copy, engine scratch); hand the cached pages back to the OS so
        // they don't sit in malloc arenas until they get swapped out (#1792).
        crate::memory::trim_freed_memory();
    }
}

// v1.6.2 fleet pass 2: the session keys of the stop pipelines currently in
// flight (None = the keyboard's, Some(lane) = one phone's). The Escape
// path's abort-all resolution reads it: when a cancel resolves to NOTHING
// (no recording anywhere to tear down), the only work left in the process
// is these pipelines, and the Mac's Escape means "abort the current work"
// exactly as it did in the single-session era. Registered by each stop
// pipeline thread at spawn, removed by its FinishGuard at drain.
static IN_FLIGHT_PIPELINES: std::sync::Mutex<Vec<Option<u64>>> = std::sync::Mutex::new(Vec::new());

pub(crate) fn register_in_flight_pipeline(session: Option<u64>) {
    let mut in_flight = IN_FLIGHT_PIPELINES
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if !in_flight.contains(&session) {
        in_flight.push(session);
    }
}

pub(crate) fn unregister_in_flight_pipeline(session: Option<u64>) {
    IN_FLIGHT_PIPELINES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|key| *key != session);
}

/// The lane ids whose stop pipelines are in flight right now (the
/// abort-all resolution's targets). The keyboard's None key is deliberately
/// NOT returned: that pipeline gates on the local cancel generation, which
/// the cancel path already bumps.
pub(crate) fn in_flight_lane_pipelines() -> Vec<u64> {
    IN_FLIGHT_PIPELINES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter_map(|key| *key)
        .collect()
}

/// KB-293 (v1.6.6): is THIS lane's stop pipeline in flight right now? The
/// coordinator's lane-retirement rule consults the registry directly
/// (through lane_retirement_ready on the coordinator side): retirement
/// used to rely on the correlation that a Stage::Idle machine has no
/// pipeline in flight, which holds for every stop shape alive today but
/// guarantees nothing against a future shape that resets its machine
/// while the pipeline drains - and retirement's audio sweep
/// (drop_lane_cancel_generation) would break that pipeline's captured
/// generation. One registry lookup makes retirement by-construction safe
/// against any stop shape. The keyboard's None key is not a lane and
/// never matches.
pub(crate) fn lane_pipeline_in_flight(lane: u64) -> bool {
    IN_FLIGHT_PIPELINES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&Some(lane))
}

// Shortcut Action Trait
pub trait ShortcutAction: Send + Sync {
    fn start(&self, app: &AppHandle, binding_id: &str, shortcut_str: &str);
    fn stop(&self, app: &AppHandle, binding_id: &str, shortcut_str: &str);
}

// Transcribe Action
struct TranscribeAction {
    post_process: bool,
    /// Where this binding's audio comes from: the local cpal microphone, or
    /// a companion device pushing over the LAN. Everything else about the
    /// session (model gate, tray, overlay, streaming, chime, transcription,
    /// post-process, paste) is shared verbatim for both sources.
    source: CaptureSource,
}

/// Pure routing table from a transcribe binding id to its
/// [`TranscribeAction`] configuration: `post_process` and the capture
/// source.
///
/// Extracted from the ACTION_MAP literals so a test can pin the safety
/// property the operator relies on: only the dictation bindings
/// ("transcribe", "transcribe_with_post_process", "transcribe_companion")
/// route here. The command-mode binding ("transcribe_commands") is NOT a
/// recording action at all - it is a during-dictation modifier routed to
/// the coordinator's `send_command_modifier`, so no binding id can ever
/// start a command capture recording.
fn transcribe_action_config(binding_id: &str) -> Option<(bool, CaptureSource)> {
    match binding_id {
        "transcribe" => Some((false, CaptureSource::Local)),
        "transcribe_with_post_process" => Some((true, CaptureSource::Local)),
        // Static post_process is false: a companion session's post-process
        // leg is a PER-SESSION preference (v1.6.0), resolved at stop time by
        // session_runs_post_process, not a property of the binding.
        "transcribe_companion" => Some((false, CaptureSource::Remote)),
        _ => None,
    }
}

/// Where a finished session's transcript lands (v1.6.0). Local sessions
/// always paste on the Mac; a companion session pastes on the Mac unless
/// its per-session preference redirected output to the phone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TranscriptDelivery {
    /// The pre-v1.6.0 behavior verbatim: preview, paste, clipboard
    /// handling, auto-submit.
    MacPaste,
    /// Skip every Mac paste step; broadcast a TranscriptResult frame to the
    /// phone and still write history.
    PhoneSend,
}

/// v1.6.2 multi-phone review fix: retire the shared recording surfaces
/// (tray icon + overlay card) at ONE session's teardown, but only when no
/// OTHER session is still live. Overlapping sessions are a v1.6.2 design
/// fact - a second phone may still be mid-dictation when this pipeline
/// finishes - and the tray and overlay are singletons, so the
/// unconditional flip this code used to run showed TrayIconState::Idle
/// and hid the card under a live session's feet (the overlay's
/// show-generation guard only protects NEWER shows, not the still-live
/// session whose show predates this pipeline). At every call site the
/// caller's own recorder is already torn down (the stop pipeline's lane
/// entry, the cancel path's resolved target), so `is_recording()` reads
/// exactly the OTHER sessions' liveness - the failed-start path's guard,
/// applied to every teardown: the stop pipeline's drains, the
/// Escape-cancel route, and the hotkey model-load-failure teardown.
/// `readable_notice` picks the notice-readable delayed hide for paths
/// that just put an error on the card (the zero-audio notice, a failed
/// paste, the load-failure notice). A manager-less context (unit tests)
/// has no concurrent sessions and retires unconditionally.
pub(crate) fn retire_session_surfaces(app: &AppHandle, readable_notice: bool) {
    if app
        .try_state::<Arc<AudioRecordingManager>>()
        .is_some_and(|rm| rm.is_recording())
    {
        // Another session owns the shared surfaces until its own teardown.
        return;
    }
    set_tray_state(app, TrayIconState::Idle);
    if readable_notice {
        utils::hide_recording_overlay_after_error(app);
    } else {
        utils::hide_recording_overlay(app);
    }
}

/// The pure routing decision for one finished session: `source` is the
/// binding's capture source, `target` the companion session's frozen
/// output-target preference. Extracted so the phone-delivery path is
/// unit-testable without a pipeline.
fn transcript_delivery(
    source: CaptureSource,
    target: crate::companion::protocol::OutputTarget,
) -> TranscriptDelivery {
    match (source, target) {
        (CaptureSource::Remote, crate::companion::protocol::OutputTarget::Phone) => {
            TranscriptDelivery::PhoneSend
        }
        _ => TranscriptDelivery::MacPaste,
    }
}

/// The pure post-process resolution for one finished session (v1.6.0): the
/// static binding value (the pp hotkey) OR a companion session's
/// per-session preference, the latter still gated on the master
/// post-process toggle - the same off promise the pp hotkey's registration
/// enforces (a globally disabled layer must not ship transcripts to any
/// provider just because a phone asked). v1.6.0 W1-L7: the session
/// override ALWAYS wins when present - the coordinator resolves every
/// started session's mode at START (freezing the master toggle at that one
/// instant, so a mid-session flip can never make the badge and the shipped
/// behavior diverge) and each in-session pp-hotkey press flips it, so the
/// pipeline honors the session's final mode. The legacy resolution below
/// the override serves only the None case (no coordinator arm resolved a
/// mode: manager-less test contexts).
fn session_runs_post_process(
    static_post_process: bool,
    source: CaptureSource,
    session_pref: bool,
    master_enabled: bool,
    session_override: Option<bool>,
) -> bool {
    session_override.unwrap_or(
        static_post_process
            || (matches!(source, CaptureSource::Remote) && session_pref && master_enabled),
    )
}

/// The history provenance pair for one session: where the audio came from
/// and where the transcript was (or was meant to be) delivered.
fn history_provenance(source: CaptureSource, delivery: TranscriptDelivery) -> (String, String) {
    (
        match source {
            CaptureSource::Local => "local",
            CaptureSource::Remote => "companion",
        }
        .to_string(),
        match delivery {
            TranscriptDelivery::MacPaste => "mac",
            TranscriptDelivery::PhoneSend => "phone",
        }
        .to_string(),
    )
}

// THE shared output validator lives in post_process_runs.rs (pure,
// colocated with the lifecycle that reports its failures) and is re-exported
// here: every engine's success path (cloud structured, cloud legacy, Apple
// Intelligence, the local swap runner) validates through the one function,
// so local and cloud enforce identical rules (empty, length ratio both
// ways, language sanity).
pub(crate) use crate::post_process_runs::{
    strip_invisible_chars, strip_think_block, validate_post_process_output, PostProcessOutputMode,
    TRANSCRIPTION_FIELD,
};

/// Build a system prompt from the user's prompt template.
/// Removes `${output}` placeholder since the transcription is sent as the user message.
fn build_system_prompt(prompt_template: &str) -> String {
    prompt_template.replace("${output}", "").trim().to_string()
}

/// Returns `true` when a transcription has no meaningful content to
/// post-process (empty or whitespace-only). Used to skip the post-processing
/// LLM call when nothing was actually transcribed, which would otherwise make
/// the model reply with an error message such as "you need to provide the
/// transcription".
fn is_blank_transcription(transcription: &str) -> bool {
    transcription.trim().is_empty()
}

async fn complete_unless_cancelled<F, C>(operation: F, is_cancelled: C) -> Option<F::Output>
where
    F: Future,
    C: Fn() -> bool,
{
    tokio::pin!(operation);

    loop {
        if is_cancelled() {
            return None;
        }

        if let Ok(result) =
            tokio::time::timeout(CANCELLATION_POLL_INTERVAL, operation.as_mut()).await
        {
            return Some(result);
        }
    }
}

fn should_use_streaming_overlay(style: OverlayStyle, is_streaming: bool) -> bool {
    style == OverlayStyle::Live && is_streaming
}

/// KB-014: whether the final-preview step has anything to show, and with it
/// whether the stop pipeline should pay PREVIEW_BEFORE_PASTE_DELAY before
/// the paste. With `overlay_style = None` both preview branches are no-ops
/// (`show_final_preview_overlay` returns early and no streaming overlay
/// window was ever shown), so the 1.2 s wait delayed every paste while
/// showing nothing. Pure, like `should_use_streaming_overlay`.
fn preview_worth_waiting_for(style: OverlayStyle, preview_before_paste: bool) -> bool {
    preview_before_paste && style != OverlayStyle::None
}

/// What the stop pipeline does when a stream finalize produced no usable
/// text (`None`, or a blank/whitespace-only string). Extracted so the
/// decision is unit-testable.
enum EmptyFinalizeOutcome {
    /// Transcribe the captured samples in batch: the genuine fallback for
    /// stream failures and every ordinary configuration.
    Batch,
    /// Return the quiet empty result. With
    /// [`ModelUnloadTimeout::Immediately`] the stream's finalize already
    /// unloaded the model (a routine silent sub-second tap finalizes to
    /// empty because the audio is zero-padded to 1.25s), so a batch attempt
    /// dies at transcribe_audio's "Model is not loaded" check and turned
    /// the tap into an error toast plus a failed history entry.
    QuietEmpty,
}

/// The pure decision: `finalize outcome x unload timeout -> batch | quiet
/// empty`. `model_loaded` is the residency observed AFTER finalize_stream
/// returned (Immediately's unload reads as unloaded at once).
fn empty_finalize_outcome(unload_is_immediately: bool, model_loaded: bool) -> EmptyFinalizeOutcome {
    if unload_is_immediately && !model_loaded {
        EmptyFinalizeOutcome::QuietEmpty
    } else {
        EmptyFinalizeOutcome::Batch
    }
}

/// The per-dictation outcome summary (pure formatter, unit-tested): the
/// stop pipeline logs ONE such line at its true end, so voxbar.log can
/// answer the end-to-end questions the usage survey could not (what the
/// session did, from key release to paste).
pub(crate) struct SessionOutcomeSummary {
    pub binding: String,
    pub audio_seconds: f64,
    pub sample_count: usize,
    /// "stream-finalize" | "batch" | "quiet-empty" | "failed".
    pub source: &'static str,
    /// "off" | "processed" | "raw-fallback" | "failed".
    pub post_process: &'static str,
    /// "ok" | "failed" | "skipped-empty" | "dispatch-failed" | "error" |
    /// "sent-to-phone" (v1.6.0: delivered to the phone, no Mac paste).
    pub paste: &'static str,
    /// Key release (stop) to the pipeline's true end, in milliseconds.
    pub stop_to_end_ms: u128,
}

pub(crate) fn format_session_outcome(summary: &SessionOutcomeSummary) -> String {
    format!(
        "dictation outcome: binding={} audio={:.2}s samples={} source={} post_process={} paste={} stop_to_end={}ms",
        summary.binding,
        summary.audio_seconds,
        summary.sample_count,
        summary.source,
        summary.post_process,
        summary.paste,
        summary.stop_to_end_ms,
    )
}

/// Whether this provider id routes to the local on-device engine (T28's
/// routing predicate, extracted so the decision is testable and the branch
/// binds to it).
pub(crate) fn uses_local_engine(provider_id: &str) -> bool {
    provider_id == crate::settings::LOCAL_LLM_PROVIDER_ID
}

/// Which engine kind a post-process provider id routes to. The single
/// source of truth for the run-record's `engine` line (v1.6.0 W1-L6:
/// extracted from the inline chain so the Prompt Studio's engine override
/// and the dictation path classify identically, and so the classification
/// is exhaustively testable).
pub(crate) fn engine_kind_for_provider(
    provider_id: &str,
) -> crate::post_process_runs::PostProcessEngineKind {
    if uses_local_engine(provider_id) {
        crate::post_process_runs::PostProcessEngineKind::Local
    } else if provider_id == APPLE_INTELLIGENCE_PROVIDER_ID {
        crate::post_process_runs::PostProcessEngineKind::AppleIntelligence
    } else {
        crate::post_process_runs::PostProcessEngineKind::Cloud
    }
}

/// The local branch's availability decision (T28): the SELECTED model
/// (what the swap runner loads; the pinned builtin when no other model is
/// selected) must be downloaded before the engine can run; when it is not,
/// the branch skips with the download_missing reason and the raw transcript
/// is used.
pub(crate) fn local_engine_availability(
    model_downloaded: bool,
) -> Option<(crate::local_llm::SkipReason, Option<String>)> {
    if model_downloaded {
        None
    } else {
        Some((
            crate::local_llm::SkipReason::DownloadMissing,
            Some("the post-process model is not downloaded; download it in Settings".to_string()),
        ))
    }
}

/// The structured-output JSON schema for post-processing. Extracted
/// verbatim from the API path so the local engine's grammar is generated
/// from exactly the same contract (T28 pins the identity).
pub(crate) fn post_process_output_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            (TRANSCRIPTION_FIELD): {
                "type": "string",
                "description": "The cleaned and processed transcription text"
            }
        },
        "required": [TRANSCRIPTION_FIELD],
        "additionalProperties": false
    })
}

/// The result of one post-process attempt: the processed text (None means
/// the raw transcript must be used) plus the run summary for history.
#[derive(Default)]
pub(crate) struct PostProcessAttempt {
    pub text: Option<String>,
    pub summary: Option<crate::post_process_runs::PostProcessRunSummary>,
}

/// The injectable seam for cloud completions: production binds llm_client;
/// tests bind canned responses so the full requested->engine->generation->
/// outcome lifecycle (and its failure classes) is pinnable without a
/// network, a provider, or a Tauri app. Failures are the structured
/// [`PostProcessError`] (class + detail + retry count); success carries the
/// endpoint's content plus how many bounded network retries it took (the
/// pp: generation phase reports the total).
pub(crate) type CloudSendResult =
    Result<crate::llm_client::PostProcessCompletion, crate::llm_client::PostProcessError>;

pub(crate) trait CloudCompletionSeam: Send {
    fn send(
        &mut self,
        user_content: String,
        system_prompt: Option<String>,
        json_schema: Option<serde_json::Value>,
    ) -> std::pin::Pin<Box<dyn Future<Output = CloudSendResult> + Send + '_>>;
}

/// The production seam: one `send` per attempt, carrying everything the
/// provider needs (the legacy prompt shape is the schema-less call). The
/// stop path's cancellation closure rides along so llm_client's bounded
/// network retry never re-sends a request the dictation outlived.
struct LlmClientSeam {
    provider: crate::settings::PostProcessProvider,
    api_key: String,
    model: String,
    disable_reasoning: bool,
    timeout_secs: u64,
    is_cancelled: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl CloudCompletionSeam for LlmClientSeam {
    fn send(
        &mut self,
        user_content: String,
        system_prompt: Option<String>,
        json_schema: Option<serde_json::Value>,
    ) -> std::pin::Pin<Box<dyn Future<Output = CloudSendResult> + Send + '_>> {
        let provider = self.provider.clone();
        let api_key = self.api_key.clone();
        let model = self.model.clone();
        let disable_reasoning = self.disable_reasoning;
        let timeout_secs = self.timeout_secs;
        let is_cancelled = self.is_cancelled.clone();
        Box::pin(async move {
            crate::llm_client::send_chat_completion_with_schema(
                &provider,
                api_key,
                &model,
                user_content,
                system_prompt,
                json_schema,
                disable_reasoning,
                timeout_secs,
                is_cancelled
                    .as_ref()
                    .map(|closure| closure.as_ref() as &(dyn Fn() -> bool + Send + Sync)),
            )
            .await
        })
    }
}

/// The cloud/Apple lifecycle after the `requested` phase was already
/// emitted by the caller: engine phase (placeholders; no local swap), one
/// structured attempt with a legacy retry, validation on every success,
/// classified outcome on every failure. Returns the processed text or None
/// (the raw transcript always wins on failure). The generation phase's
/// retry count totals the transport retries (llm_client's bounded
/// network-only wrapper) plus the structured-to-legacy fallback.
#[allow(clippy::too_many_arguments)] // arity mirrors the session-snapshot precedent at managers/transcription.rs:822
async fn run_cloud_lifecycle(
    app: Option<&AppHandle>,
    seam: &mut dyn CloudCompletionSeam,
    run_id: u64,
    transcript: &str,
    system_prompt: Option<String>,
    structured_supported: bool,
    legacy_prompt: String,
    template_language: Option<&str>,
    template_id: Option<&str>,
    notify: impl Fn(crate::managers::transcription::NoticeCode, Option<String>),
) -> Option<String> {
    use crate::llm_client::PostProcessCompletion;
    use crate::llm_client::PostProcessFailureClass;
    use crate::post_process_runs::{runs, PostProcessOutcome};
    // Engine phase: cloud engines have no model load, no cache, no swap.
    runs().engine_phase(app, run_id, None, None);

    let generation_started = Instant::now();
    let mut retries: u32 = 0;

    // The terminal report shared by every arm below: one generation line
    // (ms + total retries) and one outcome line, with the failure's
    // detail riding the record (round 7: the Debug table's
    // fallback-reason surface) and the log line.
    macro_rules! conclude_generation {
        ($outcome:expr, $detail:expr) => {{
            let ms = generation_started.elapsed().as_millis() as u64;
            runs().generation_phase(app, run_id, Some(ms), Some(retries));
            runs().finish_with_detail(app, run_id, $outcome, None, Some(&$detail));
        }};
    }

    // A success carries content plus its transport retries; validation
    // decides whether the content pastes. Shared by both attempt shapes.
    macro_rules! handle_completion {
        ($completion:expr, $mode:expr) => {{
            let completion: PostProcessCompletion = $completion;
            retries += completion.transport_retries;
            match completion.content {
                Some(content) => {
                    // THE shared validator: nothing reaches the paste
                    // without passing it. A validation failure falls back
                    // to the raw transcript and says so through the notice
                    // channel.
                    return match validate_post_process_output(
                        transcript,
                        &content,
                        $mode,
                        template_language,
                        template_id,
                    ) {
                        Ok(result) => {
                            let ms =
                                generation_started.elapsed().as_millis() as u64;
                            runs().generation_phase(app, run_id, Some(ms), Some(retries));
                            // finish_applied (round 7): a verbatim echo of
                            // the transcript records `unchanged`, never
                            // `applied`, on every engine; the notice tells
                            // the operator the polish changed nothing (it
                            // did not fail, it did nothing).
                            let outcome =
                                runs().finish_applied(app, run_id, transcript, &result);
                            if outcome == PostProcessOutcome::Unchanged {
                                notify(
                                    crate::managers::transcription::NoticeCode::PostProcessUnchanged,
                                    Some(
                                        crate::post_process_runs::NO_OP_OUTPUT_DETAIL
                                            .to_string(),
                                    ),
                                );
                            }
                            debug!(
                                // KB-239: str::len() is BYTES; the label
                                // says chars, and non-ASCII post-processed
                                // text makes the two disagree.
                                "Post-processing succeeded. Output length: {} chars",
                                result.chars().count()
                            );
                            Some(result)
                        }
                        Err(failure) => {
                            let ms =
                                generation_started.elapsed().as_millis() as u64;
                            runs().generation_phase(app, run_id, Some(ms), Some(retries));
                            runs().finish_with_detail(
                                app,
                                run_id,
                                PostProcessOutcome::Failed {
                                    class: PostProcessFailureClass::OutputInvalid,
                                },
                                None,
                                Some(&failure.detail),
                            );
                            warn!(
                                "Post-process output failed validation: {}. Using the raw transcript.",
                                failure.detail
                            );
                            notify(
                                crate::managers::transcription::NoticeCode::PostProcessOutputInvalid,
                                Some(failure.detail.clone()),
                            );
                            None
                        }
                    };
                }
                None => {
                    warn!("Post-process failed: the API response had no content");
                    notify(
                        crate::managers::transcription::NoticeCode::PostProcessCloudFailed,
                        Some("the API response had no content".to_string()),
                    );
                    conclude_generation!(
                        PostProcessOutcome::Failed {
                            class: PostProcessFailureClass::OutputInvalid,
                        },
                        "the API response had no content"
                    );
                    return None;
                }
            }
        }};
    }

    // ---- Structured attempt (when the provider supports it) ----
    if structured_supported {
        let json_schema = post_process_output_schema();
        match seam
            .send(
                transcript.to_string(),
                system_prompt.clone(),
                Some(json_schema),
            )
            .await
        {
            Ok(completion) => {
                handle_completion!(completion, PostProcessOutputMode::StructuredJson);
            }
            Err(e) => {
                // A cancelled dictation never falls back to a second
                // request shape: the user is done waiting.
                if e.class == PostProcessFailureClass::Cancelled {
                    retries += e.retries;
                    warn!("Post-process cancelled mid-request: {e}");
                    conclude_generation!(
                        PostProcessOutcome::Failed {
                            class: PostProcessFailureClass::Cancelled,
                        },
                        e.detail
                    );
                    return None;
                }
                // Every other failure falls through to the legacy attempt;
                // the fallback counts as one retry (today's behavior, now
                // visible in the record alongside the transport retries).
                retries += 1 + e.retries;
                warn!(
                    "Structured output failed: {}. Falling back to legacy mode.",
                    e
                );
            }
        }
    }

    // ---- Legacy attempt (the retry, or the only mode) ----
    // KB-239: chars, not str::len()'s bytes - a non-ASCII template body
    // (any localized prompt) made the label overcount by its UTF-8 width.
    debug!(
        "Processed prompt length: {} chars",
        legacy_prompt.chars().count()
    );
    match seam.send(legacy_prompt, None, None).await {
        Ok(completion) => {
            handle_completion!(completion, PostProcessOutputMode::FreeText);
        }
        Err(e) => {
            retries += e.retries;
            conclude_generation!(
                PostProcessOutcome::Failed { class: e.class },
                e.detail.clone()
            );
            warn!(
                "LLM post-processing failed ({}): {}. Using the raw transcript.",
                crate::post_process_runs::failure_class_str(e.class),
                e.detail
            );
            notify(
                crate::managers::transcription::NoticeCode::PostProcessCloudFailed,
                Some(e.detail),
            );
            None
        }
    }
}

/// Why a REQUESTED post-process run can never start, as a stable
/// human-readable cause for the fallback notice (round 7). Pure and
/// exhaustive over the dictation seam's pre-run guards, mirroring their
/// resolution order exactly; `None` means the request is runnable. Before
/// this classifier those states only debug!-logged, so an enabled but
/// unusable polish silently pasted raw on every dictation - the exact
/// "post-processing has no effect" perception the truth pass chased.
pub(crate) fn post_process_request_gap(settings: &AppSettings) -> Option<String> {
    let provider = match settings.active_post_process_provider() {
        Some(provider) => provider,
        None => return Some("no post-process provider is selected".to_string()),
    };
    let model = settings
        .post_process_models
        .get(&provider.id)
        .cloned()
        .unwrap_or_default();
    if model.trim().is_empty() {
        return Some(format!(
            "the '{}' provider has no model configured",
            provider.id
        ));
    }
    let selected_prompt_id = match &settings.post_process_selected_prompt_id {
        Some(id) => id,
        None => return Some("no prompt template is selected".to_string()),
    };
    let prompt = match settings
        .post_process_prompts
        .iter()
        .find(|prompt| &prompt.id == selected_prompt_id)
    {
        Some(prompt) => prompt,
        None => return Some("the selected prompt template no longer exists".to_string()),
    };
    if prompt.prompt.trim().is_empty() {
        return Some("the selected prompt template is empty".to_string());
    }
    None
}

async fn post_process_transcription(
    app: &AppHandle,
    settings: &AppSettings,
    binding: &str,
    transcription: &str,
    is_cancelled: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
) -> PostProcessAttempt {
    if is_blank_transcription(transcription) {
        debug!("Post-processing skipped because the transcription is empty");
        return PostProcessAttempt::default();
    }

    // Round 7: the config-level fallback states (no provider, no model, no
    // usable template) are pre-run, not engine, states - the engines never
    // mint a run or emit anything for them. Emit the fallback notice here
    // so the operator learns the polish they asked for did not run and the
    // raw transcript is what they got.
    if let Some(cause) = post_process_request_gap(settings) {
        debug!("Post-processing skipped because {cause}");
        crate::managers::transcription::emit_overlay_notice(
            app,
            crate::managers::transcription::NoticeCode::PostProcessNotConfigured,
            Some(cause),
        );
        return PostProcessAttempt::default();
    }

    let provider = match settings.active_post_process_provider().cloned() {
        Some(provider) => provider,
        None => {
            debug!("Post-processing enabled but no provider is selected");
            return PostProcessAttempt::default();
        }
    };

    let model = settings
        .post_process_models
        .get(&provider.id)
        .cloned()
        .unwrap_or_default();

    if model.trim().is_empty() {
        debug!(
            "Post-processing skipped because provider '{}' has no model configured",
            provider.id
        );
        return PostProcessAttempt::default();
    }

    let selected_prompt_id = match &settings.post_process_selected_prompt_id {
        Some(id) => id.clone(),
        None => {
            debug!("Post-processing skipped because no prompt is selected");
            return PostProcessAttempt::default();
        }
    };

    let prompt_entry = match settings
        .post_process_prompts
        .iter()
        .find(|prompt| prompt.id == selected_prompt_id)
    {
        Some(prompt) => prompt.clone(),
        None => {
            debug!(
                "Post-processing skipped because prompt '{}' was not found",
                selected_prompt_id
            );
            return PostProcessAttempt::default();
        }
    };

    post_process_with_prompt(
        Some(app),
        settings,
        binding,
        transcription,
        &prompt_entry,
        is_cancelled,
        None,
        None,
    )
    .await
}

/// Run ONE resolved template through the engine lifecycle. Shared by the
/// dictation path above (the selected template) and the per-template
/// "test on my last transcript" command, so the pp: lifecycle records both
/// identically. `app` is optional: the engines that need app state (the
/// local swap, Apple Intelligence) record an engine skip without it, which
/// is what the unit tests exercise; the cloud path runs fine without one.
///
/// `provider_override` (v1.6.0 W1-L6) pins the engine to one provider id
/// regardless of the operator's active selection: the Prompt Studio runs
/// the SAME lifecycle a dictation runs, just on a chosen engine. None (the
/// dictation and the legacy tester) resolves the active provider. An
/// override naming an unknown provider refuses to run rather than silently
/// falling back to the active engine (a mislabeled result is worse than a
/// skipped one); the command layer validates ids up front, so this guard
/// is the pure seam's backstop.
///
/// `model_override` (KB-109) pins the model the same way: the history
/// retry resolves the entry's RECORDED model and must not silently fall
/// back to whatever model is configured for that provider today. None
/// (every other caller) resolves the settings' model map as before. An
/// empty override falls through to the settings map (an empty model is
/// no model).
///
/// Never pastes and never writes history: those live in the callers.
#[allow(clippy::too_many_arguments)] // the resolved request rides with its cancellation and pins
async fn post_process_with_prompt(
    app: Option<&AppHandle>,
    settings: &AppSettings,
    binding: &str,
    transcription: &str,
    prompt_entry: &crate::settings::LLMPrompt,
    is_cancelled: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    provider_override: Option<&str>,
    model_override: Option<&str>,
) -> PostProcessAttempt {
    if is_blank_transcription(transcription) {
        debug!("Post-processing skipped because the transcription is empty");
        return PostProcessAttempt::default();
    }

    let provider = match provider_override {
        Some(engine_id) => match settings.post_process_provider(engine_id) {
            Some(provider) => provider.clone(),
            None => {
                debug!(
                    "Post-processing skipped because the engine override '{}' is not a configured provider",
                    engine_id
                );
                return PostProcessAttempt::default();
            }
        },
        None => match settings.active_post_process_provider() {
            Some(provider) => provider.clone(),
            None => {
                debug!("Post-processing enabled but no provider is selected");
                return PostProcessAttempt::default();
            }
        },
    };

    let model = match model_override {
        Some(pinned) if !pinned.trim().is_empty() => pinned.to_string(),
        _ => settings
            .post_process_models
            .get(&provider.id)
            .cloned()
            .unwrap_or_default(),
    };

    if model.trim().is_empty() {
        debug!(
            "Post-processing skipped because provider '{}' has no model configured",
            provider.id
        );
        return PostProcessAttempt::default();
    }

    if prompt_entry.prompt.trim().is_empty() {
        debug!("Post-processing skipped because the selected prompt is empty");
        return PostProcessAttempt::default();
    }

    // The lifecycle starts here: a resolvable request (provider, model,
    // prompt) exists, so the run gets its id, its requested line, and its
    // record. The config-level guards above are pre-run states, not runs.
    let engine_kind = engine_kind_for_provider(&provider.id);
    let run_id = crate::post_process_runs::runs().begin(
        app,
        crate::post_process_runs::RunRequestMeta {
            binding: binding.to_string(),
            engine: engine_kind,
            provider_id: provider.id.clone(),
            model: model.clone(),
            prompt_id: Some(prompt_entry.id.clone()),
            prompt_name: Some(prompt_entry.name.clone()),
            // The template library's version and language tokens: stamped
            // into every run record so the Debug table can tell a user
            // edit of a template from its seeded original.
            prompt_version: Some(prompt_entry.version.to_string()),
            template_language: Some(prompt_entry.language.clone()),
            chars_in: transcription.chars().count() as u64,
        },
    );
    let summarize = |run_id: u64| build_run_summary(run_id, &provider.id, &model, &prompt_entry.id);

    debug!(
        "Starting LLM post-processing with provider '{}' (model: {})",
        provider.id, model
    );

    let api_key = settings
        .post_process_api_keys
        .get(&provider.id)
        .cloned()
        .unwrap_or_default();

    // Ask these providers to skip reasoning/thinking - post-processing rarely
    // benefits from it and it adds seconds of latency. llm_client picks the
    // field the endpoint understands and retries without it if rejected.
    let disable_reasoning = matches!(provider.id.as_str(), "custom" | "openrouter");

    let attempt = if uses_local_engine(&provider.id) {
        match app {
            Some(app) => {
                run_local_lifecycle(
                    app,
                    run_id,
                    settings,
                    transcription,
                    &prompt_entry.prompt,
                    &prompt_entry.language,
                    &prompt_entry.id,
                    is_cancelled,
                )
                .await
            }
            None => {
                debug!("Local post-process engine needs an app handle; skipping");
                crate::post_process_runs::runs().finish(
                    None,
                    run_id,
                    crate::post_process_runs::PostProcessOutcome::Skipped {
                        reason: crate::local_llm::SkipReason::EngineFailed,
                    },
                    None,
                );
                None
            }
        }
    } else if provider.id == APPLE_INTELLIGENCE_PROVIDER_ID {
        match app {
            Some(app) => {
                run_apple_intelligence_lifecycle(
                    app,
                    run_id,
                    transcription,
                    &prompt_entry.prompt,
                    &model,
                    &prompt_entry.language,
                    &prompt_entry.id,
                )
                .await
            }
            None => {
                debug!("Apple Intelligence needs an app handle; skipping");
                crate::post_process_runs::runs().finish(
                    None,
                    run_id,
                    crate::post_process_runs::PostProcessOutcome::Skipped {
                        reason: crate::local_llm::SkipReason::EngineFailed,
                    },
                    None,
                );
                None
            }
        }
    } else {
        let system_prompt = if provider.supports_structured_output {
            Some(build_system_prompt(&prompt_entry.prompt))
        } else {
            None
        };
        let legacy_prompt = prompt_entry.prompt.replace("${output}", transcription);
        let notify = |code: crate::managers::transcription::NoticeCode, detail: Option<String>| {
            if let Some(app) = app {
                crate::managers::transcription::emit_overlay_notice(app, code, detail);
            }
        };
        let mut seam = LlmClientSeam {
            provider: provider.clone(),
            api_key,
            model: model.clone(),
            disable_reasoning,
            timeout_secs: settings.post_process_timeout_secs_for(&provider.id),
            is_cancelled: is_cancelled.clone(),
        };
        run_cloud_lifecycle(
            app,
            &mut seam,
            run_id,
            transcription,
            system_prompt,
            provider.supports_structured_output,
            legacy_prompt,
            Some(prompt_entry.language.as_str()),
            Some(prompt_entry.id.as_str()),
            notify,
        )
        .await
    };

    PostProcessAttempt {
        summary: summarize(run_id),
        text: attempt,
    }
}

/// Build the per-run summary history persists. Reads the finished record so
/// the outcome token and latency are the same ones the Debug table shows.
fn build_run_summary(
    run_id: u64,
    provider_id: &str,
    model: &str,
    prompt_id: &str,
) -> Option<crate::post_process_runs::PostProcessRunSummary> {
    let record = crate::post_process_runs::runs().snapshot(run_id)?;
    Some(crate::post_process_runs::PostProcessRunSummary {
        provider_id: provider_id.to_string(),
        model: model.to_string(),
        prompt_id: prompt_id.to_string(),
        outcome: record.outcome?.token(),
        latency_ms: record.total_ms.unwrap_or(0),
    })
}

/// Binding tag the per-template tester records its pp: run under: the Debug
/// table's marker separating "the operator pressed Test on a template" from
/// real dictation runs.
pub(crate) const PROMPT_TEST_BINDING: &str = "prompt_test";

/// Binding tag the Prompt Studio records its runs under (v1.6.0 W1-L6):
/// same Debug-table separation as the tester marker, its own tag so studio
/// batches are distinguishable from single-template tests.
pub(crate) const STUDIO_BINDING: &str = "prompt_studio";

/// The outcome of testing one template against the last transcript. `after`
/// is None when the engine failed or skipped (the raw transcript would be
/// kept on the dictation path); `outcome` is the same token the run record
/// and history carry (`applied` | `skipped:<reason>` | `failed:<class>`,
/// or `skipped` for pre-run config states that never mint a run).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, specta::Type)]
pub struct PromptTestOutcome {
    pub before: String,
    pub after: Option<String>,
    pub outcome: String,
    pub latency_ms: u64,
}

/// Where a Prompt Studio batch polishes from (v1.6.0 W1-L6): the newest
/// history entry's transcript, or one picked entry. The RAW transcript in
/// both cases: that is what a dictation feeds the engine, so studio runs
/// replay the real input, not an already-polished output.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StudioSource {
    LastTranscript,
    HistoryEntry { id: i64 },
}

/// One studio run: a (template, engine) pair. The engine is the provider
/// id (local | apple_intelligence | a configured cloud id), exactly the
/// vocabulary the settings store and the run records use.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
pub struct StudioRunRequest {
    pub prompt_id: String,
    pub provider_id: String,
}

/// One studio result, labeled by the request that produced it so the cards
/// can render side by side no matter how the batch was ordered.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, specta::Type)]
pub struct StudioRunResult {
    pub request: StudioRunRequest,
    pub outcome: PromptTestOutcome,
}

/// Structured error for the test commands: the tag is the failure the UI
/// keys on (`no_history` when there is nothing to test against,
/// `prompt_not_found` for a dangling template id, `engine_not_found` and
/// `empty_batch` for studio batch validation, `entry_not_found` for a
/// deleted source entry, `other` for a history store read failure).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TestPromptError {
    NoHistory,
    PromptNotFound { id: String },
    EngineNotFound { id: String },
    EntryNotFound { id: i64 },
    EmptyBatch,
    Other { detail: String },
}

impl std::fmt::Display for TestPromptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TestPromptError::NoHistory => {
                write!(f, "no_history: no transcription history to test against")
            }
            TestPromptError::PromptNotFound { id } => {
                write!(f, "prompt_not_found: {id}")
            }
            TestPromptError::EngineNotFound { id } => {
                write!(f, "engine_not_found: {id}")
            }
            TestPromptError::EntryNotFound { id } => {
                write!(f, "entry_not_found: {id}")
            }
            TestPromptError::EmptyBatch => {
                write!(f, "empty_batch: no (prompt, engine) pairs to run")
            }
            TestPromptError::Other { detail } => write!(f, "other: {detail}"),
        }
    }
}

/// Pre-flight validation for a studio batch: every (prompt, engine) pair
/// must name an existing template and a configured provider BEFORE any run
/// starts, so a bad pair refuses the whole batch instead of half-running
/// it. Pure over settings, so the refusal rules are unit-testable without
/// an app. Duplicates are allowed (the UI re-runs a pair by sending it as
/// a single-pair batch, and a deliberate repeat comparison is harmless).
pub(crate) fn validate_studio_batch(
    settings: &AppSettings,
    runs: &[StudioRunRequest],
) -> Result<(), TestPromptError> {
    if runs.is_empty() {
        return Err(TestPromptError::EmptyBatch);
    }
    for run in runs {
        if !settings
            .post_process_prompts
            .iter()
            .any(|prompt| prompt.id == run.prompt_id)
        {
            return Err(TestPromptError::PromptNotFound {
                id: run.prompt_id.clone(),
            });
        }
        if settings.post_process_provider(&run.provider_id).is_none() {
            return Err(TestPromptError::EngineNotFound {
                id: run.provider_id.clone(),
            });
        }
    }
    Ok(())
}

/// Map one engine attempt to the tester/studio outcome frame both surfaces
/// share: the summary's outcome token and latency when a run minted, the
/// bare pre-run `skipped` token otherwise.
fn prompt_test_outcome_from_attempt(
    transcription: &str,
    attempt: PostProcessAttempt,
) -> PromptTestOutcome {
    match attempt.summary {
        Some(summary) => PromptTestOutcome {
            before: transcription.to_string(),
            after: attempt.text,
            outcome: summary.outcome,
            latency_ms: summary.latency_ms,
        },
        None => PromptTestOutcome {
            before: transcription.to_string(),
            after: attempt.text,
            outcome: "skipped".to_string(),
            latency_ms: 0,
        },
    }
}

/// Run one template over a transcript for the "test on my last transcript"
/// button: the same engine lifecycle a dictation runs (provider, model,
/// validator, pp: record), but without pasting and without writing any
/// history row. With `app` None (the unit-test path) the run is recorded
/// and there is structurally no way to reach the history pipeline.
pub(crate) async fn run_prompt_test(
    app: Option<&AppHandle>,
    settings: &AppSettings,
    prompt: &crate::settings::LLMPrompt,
    transcription: &str,
) -> PromptTestOutcome {
    let attempt = post_process_with_prompt(
        app,
        settings,
        PROMPT_TEST_BINDING,
        transcription,
        prompt,
        None,
        None,
        None,
    )
    .await;
    prompt_test_outcome_from_attempt(transcription, attempt)
}

/// The engine-override form of [`run_prompt_test`] the Prompt Studio drives
/// (v1.6.0 W1-L6): `engine_provider_id` Some pins the engine regardless of
/// the operator's active selection; None behaves like the legacy tester
/// (the active provider). Everything else is identical: same validator
/// lifecycle, same pp: record (under the studio marker), same no-paste
/// no-history guarantees.
pub(crate) async fn run_prompt_test_with_engine(
    app: Option<&AppHandle>,
    settings: &AppSettings,
    prompt: &crate::settings::LLMPrompt,
    transcription: &str,
    engine_provider_id: Option<&str>,
) -> PromptTestOutcome {
    let attempt = post_process_with_prompt(
        app,
        settings,
        STUDIO_BINDING,
        transcription,
        prompt,
        None,
        engine_provider_id,
        None,
    )
    .await;
    prompt_test_outcome_from_attempt(transcription, attempt)
}

/// The local on-device engine: the same branch shape as Apple Intelligence
/// (availability check, then the engine), but through the exclusive swap:
/// voice out (waited), LLM in, generate, LLM out (waited), voice restore.
/// Every failure returns None so the raw transcript is pasted; the runner
/// reports the engine/generation phases and concludes the run's outcome
/// itself (skips through the single skip sink, applied/raw at its terminal).
async fn run_local_lifecycle(
    app: &AppHandle,
    run_id: u64,
    _settings: &AppSettings,
    transcription: &str,
    prompt: &str,
    template_language: &str,
    template_id: &str,
    is_cancelled: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
) -> Option<String> {
    // Availability must be decided for the model the swap runner will
    // actually load: the SELECTED post-process model (which normalizes to
    // the pinned builtin when the selection is empty or stale). Gating on
    // the pinned id alone made every dictation silently skip with a false
    // "not downloaded" notice after the user selected a catalog model and
    // deleted the pinned one, while Test Connection - which reads the
    // selection - reported Ready (KB-019).
    let selected_model = crate::local_llm::manager::selected_llm_model_id(app);
    let downloaded = app
        .state::<Arc<ModelManager>>()
        .get_model_info(&selected_model)
        .is_some_and(|info| info.is_downloaded);
    if let Some((reason, detail)) = local_engine_availability(downloaded) {
        debug!("Local post-process unavailable; using the raw transcript");
        crate::local_llm::manager::emit_post_process_skip(app, Some(run_id), reason, detail);
        return None;
    }

    let system_prompt = build_system_prompt(prompt);
    let user_content = transcription.to_string();

    // The grammar is rendered from the exact schema the API path
    // uses, so both engines answer to the same contract.
    let grammar =
        match llama_cpp_2::json_schema_to_grammar(&post_process_output_schema().to_string()) {
            Ok(gbnf) => Some(gbnf),
            Err(e) => {
                warn!(
                    "Failed to render the post-process grammar: {}. Using the raw transcript.",
                    e
                );
                crate::post_process_runs::runs().finish(
                    Some(app),
                    run_id,
                    crate::post_process_runs::PostProcessOutcome::Failed {
                        class: crate::llm_client::PostProcessFailureClass::OutputInvalid,
                    },
                    None,
                );
                return None;
            }
        };

    let request = crate::local_llm::manager::SwapRequest {
        transcript: user_content,
        system_prompt,
        grammar,
        template_language: Some(template_language.to_string()),
        template_id: Some(template_id.to_string()),
        is_cancelled,
        run_id: Some(run_id),
    };
    let llm = app.state::<Arc<crate::local_llm::manager::LlmManager>>();
    // The runner is detached and bounded; awaiting the receiver
    // can be dropped at any instant without abandoning it (L6).
    let outcome = llm.run_swap(app, request).await;
    match outcome {
        Ok(crate::local_llm::manager::SwapOutcome::Processed(text)) => {
            // The runner already validated the structured output; this is
            // the final belt against a post-validation empty strip.
            let text = strip_invisible_chars(strip_think_block(&text));
            if text.trim().is_empty() {
                debug!("Local post-processing returned an empty response");
                crate::post_process_runs::runs().finish(
                    Some(app),
                    run_id,
                    crate::post_process_runs::PostProcessOutcome::Failed {
                        class: crate::llm_client::PostProcessFailureClass::OutputInvalid,
                    },
                    None,
                );
                None
            } else {
                // Round 7: the runner's finish_applied already recorded
                // `unchanged` for a verbatim echo; this is the local
                // engine's app-side notice for that outcome (the runner
                // has no app handle - the same reason its skips route
                // through the host's emit_skip).
                if crate::post_process_runs::is_no_op_output(transcription, &text) {
                    crate::managers::transcription::emit_overlay_notice(
                        app,
                        crate::managers::transcription::NoticeCode::PostProcessUnchanged,
                        Some(crate::post_process_runs::NO_OP_OUTPUT_DETAIL.to_string()),
                    );
                }
                debug!(
                    // KB-239: str::len() is BYTES; the label says chars, and
                    // for non-ASCII post-processed text the two disagree by
                    // the UTF-8 width.
                    "Local post-processing succeeded. Output length: {} chars",
                    text.chars().count()
                );
                Some(text)
            }
        }
        _ => {
            // The runner concluded the run (skip sink or terminal mapping).
            // If a panic belt or a failed runner spawn ended it without an
            // outcome, close the record defensively: those paths exist
            // precisely for memory exhaustion, so oom is the honest class.
            let finished = crate::post_process_runs::runs()
                .snapshot(run_id)
                .is_some_and(|r| r.outcome.is_some());
            if !finished {
                crate::post_process_runs::runs().finish(
                    Some(app),
                    run_id,
                    crate::post_process_runs::PostProcessOutcome::Failed {
                        class: crate::llm_client::PostProcessFailureClass::Oom,
                    },
                    None,
                );
            }
            None
        }
    }
}

/// Apple Intelligence: native Swift APIs, free-text output, so the shared
/// validator's free-text mode applies. The availability guards record a
/// skipped run (record-only; no toast, matching today's silent guard).
#[allow(unused_variables)]
async fn run_apple_intelligence_lifecycle(
    app: &AppHandle,
    run_id: u64,
    transcription: &str,
    prompt: &str,
    model: &str,
    template_language: &str,
    template_id: &str,
) -> Option<String> {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        use crate::post_process_runs::{runs, PostProcessOutcome};

        if !apple_intelligence::check_apple_intelligence_availability() {
            debug!("Apple Intelligence selected but not currently available on this device");
            runs().finish(
                Some(app),
                run_id,
                PostProcessOutcome::Skipped {
                    reason: crate::local_llm::SkipReason::EngineFailed,
                },
                None,
            );
            return None;
        }

        let system_prompt = build_system_prompt(prompt);
        let token_limit = model.trim().parse::<i32>().unwrap_or(0);
        runs().engine_phase(Some(app), run_id, None, None);
        let generation_started = Instant::now();
        // KB-239: the Swift side parks the calling thread on a
        // DispatchSemaphore until generation completes
        // (apple_intelligence.swift), so invoking the FFI straight from
        // this async fn blocked a tokio worker for the whole generation.
        // spawn_blocking moves that wait onto the dedicated blocking
        // pool; a join panic (engine wedged) maps to the same Err arm
        // the FFI's own failures take.
        let transcription_for_ffi = transcription.to_string();
        let generation = tokio::task::spawn_blocking(move || {
            apple_intelligence::process_text_with_system_prompt(
                &system_prompt,
                &transcription_for_ffi,
                token_limit,
            )
        })
        .await
        .unwrap_or_else(|join_err| Err(format!("Apple Intelligence task panicked: {join_err}")));
        match generation {
            Ok(result) => {
                let ms = generation_started.elapsed().as_millis() as u64;
                runs().generation_phase(Some(app), run_id, Some(ms), Some(0));
                match validate_post_process_output(
                    transcription,
                    &result,
                    PostProcessOutputMode::FreeText,
                    Some(template_language),
                    Some(template_id),
                ) {
                    Ok(clean) => {
                        // finish_applied (round 7): the no-op guard applies
                        // to this engine exactly like the cloud and local
                        // ones.
                        let outcome =
                            runs().finish_applied(Some(app), run_id, transcription, &clean);
                        if outcome == PostProcessOutcome::Unchanged {
                            crate::managers::transcription::emit_overlay_notice(
                                app,
                                crate::managers::transcription::NoticeCode::PostProcessUnchanged,
                                Some(crate::post_process_runs::NO_OP_OUTPUT_DETAIL.to_string()),
                            );
                        }
                        debug!(
                            // KB-239: chars, not str::len()'s bytes (CJK and
                            // Devanagari output made the old label lie).
                            "Apple Intelligence post-processing succeeded. Output length: {} chars",
                            clean.chars().count()
                        );
                        Some(clean)
                    }
                    Err(failure) => {
                        runs().finish(
                            Some(app),
                            run_id,
                            PostProcessOutcome::Failed {
                                class: crate::llm_client::PostProcessFailureClass::OutputInvalid,
                            },
                            None,
                        );
                        warn!(
                            "Apple Intelligence output failed validation: {}. Using the raw transcript.",
                            failure.detail
                        );
                        crate::managers::transcription::emit_overlay_notice(
                            app,
                            crate::managers::transcription::NoticeCode::PostProcessOutputInvalid,
                            Some(failure.detail.clone()),
                        );
                        None
                    }
                }
            }
            Err(err) => {
                let ms = generation_started.elapsed().as_millis() as u64;
                runs().generation_phase(Some(app), run_id, Some(ms), Some(0));
                runs().finish(
                    Some(app),
                    run_id,
                    PostProcessOutcome::Failed {
                        class: crate::llm_client::PostProcessFailureClass::OutputInvalid,
                    },
                    None,
                );
                error!("Apple Intelligence post-processing failed: {}", err);
                crate::managers::transcription::emit_overlay_notice(
                    app,
                    crate::managers::transcription::NoticeCode::PostProcessCloudFailed,
                    Some(err.to_string()),
                );
                None
            }
        }
    }

    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    {
        debug!("Apple Intelligence provider selected on unsupported platform");
        crate::post_process_runs::runs().finish(
            Some(app),
            run_id,
            crate::post_process_runs::PostProcessOutcome::Skipped {
                reason: crate::local_llm::SkipReason::EngineFailed,
            },
            None,
        );
        None
    }
}

pub(crate) struct ProcessedTranscription {
    pub final_text: String,
    pub post_processed_text: Option<String>,
    pub post_process_prompt: Option<String>,
    /// The pp: run summary (provider, model, prompt, outcome, latency)
    /// history persists per entry. None when post-process did not run.
    pub post_process_summary: Option<crate::post_process_runs::PostProcessRunSummary>,
}

/// Apply the optional LLM post-process layer to a finished transcription.
///
/// The layer is OPT-IN end to end: it runs only when `post_process` is on
/// AND a prompt is selected (`post_process_selected_prompt_id` defaults to
/// None, so stock installs never rewrite output). It rewrites the ENTIRE
/// text AFTER the command pipeline has already converted spoken commands
/// and inserted their punctuation, so an aggressive prompt can reflow or
/// drop command-inserted marks; that is the documented contract of the
/// feature, not a bug in the command passes.
pub(crate) async fn process_transcription_output(
    app: &AppHandle,
    binding: &str,
    transcription: &str,
    post_process: bool,
    is_cancelled: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
) -> ProcessedTranscription {
    let settings = get_settings(app);
    let mut final_text = transcription.to_string();
    let mut post_processed_text: Option<String> = None;
    let mut post_process_prompt: Option<String> = None;
    let mut post_process_summary: Option<crate::post_process_runs::PostProcessRunSummary> = None;

    if post_process {
        let attempt =
            post_process_transcription(app, &settings, binding, &final_text, is_cancelled).await;
        post_process_summary = attempt.summary;
        if let Some(processed_text) = attempt.text {
            post_processed_text = Some(processed_text.clone());
            final_text = processed_text;

            if let Some(prompt_id) = &settings.post_process_selected_prompt_id {
                if let Some(prompt) = settings
                    .post_process_prompts
                    .iter()
                    .find(|prompt| &prompt.id == prompt_id)
                {
                    post_process_prompt = Some(prompt.prompt.clone());
                }
            }
        }
    }

    ProcessedTranscription {
        final_text,
        post_processed_text,
        post_process_prompt,
        post_process_summary,
    }
}

/// KB-109: the engine triple a history retry's post-process leg targets.
/// Each field carries the entry's RECORDED value when it has one; the
/// resolver falls back to the current settings only for fields the entry
/// never recorded (pre-cycle rows carry no summary at all).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub(crate) struct RetryPostProcessTarget {
    pub provider_id: Option<String>,
    pub model: Option<String>,
    pub prompt_id: Option<String>,
}

/// KB-109: resolve the retry's provider/model/prompt. A recorded value
/// always wins (never re-ship the stored transcript to a different
/// engine, model, or template than the one that produced the original);
/// only fields with NO recorded value fall back to the current settings,
/// so an entry polished by a provider the operator has since unselected
/// still retries against that recorded provider. A recorded provider the
/// settings no longer know about fails later in the runner's
/// provider-lookup guard (a skip with a notice, never a silent
/// re-target).
pub(crate) fn resolve_retry_post_process_target(
    recorded: &RetryPostProcessTarget,
    settings: &AppSettings,
) -> RetryPostProcessTarget {
    let provider_id = recorded
        .provider_id
        .clone()
        .filter(|provider| !provider.trim().is_empty())
        .or_else(|| {
            settings
                .active_post_process_provider()
                .map(|provider| provider.id.clone())
        });
    let model = recorded
        .model
        .clone()
        .filter(|model| !model.trim().is_empty())
        .or_else(|| {
            provider_id
                .as_ref()
                .and_then(|provider| settings.post_process_models.get(provider).cloned())
        });
    let prompt_id = recorded
        .prompt_id
        .clone()
        .filter(|prompt| !prompt.trim().is_empty())
        .or_else(|| settings.post_process_selected_prompt_id.clone());
    RetryPostProcessTarget {
        provider_id,
        model,
        prompt_id,
    }
}

/// KB-109: the history retry's post-process leg. Same lifecycle as the
/// dictation's [`process_transcription_output`], but the engine triple is
/// resolved from the entry's recorded summary first (see
/// [`resolve_retry_post_process_target`]) instead of the current settings;
/// the config-level fallbacks (provider gone, model empty, template
/// missing or empty) emit the same round-7 PostProcessNotConfigured
/// notice so the operator learns the polish did not run. The retry owns
/// no cancel generation (no recording session is live).
pub(crate) async fn process_retry_transcription_output(
    app: &AppHandle,
    transcription: &str,
    recorded: &RetryPostProcessTarget,
) -> ProcessedTranscription {
    let settings = get_settings(app);
    let mut final_text = transcription.to_string();
    let mut post_processed_text: Option<String> = None;
    let mut post_process_prompt: Option<String> = None;
    let mut post_process_summary: Option<crate::post_process_runs::PostProcessRunSummary> = None;

    if is_blank_transcription(transcription) {
        debug!("Post-processing skipped because the transcription is empty");
        return ProcessedTranscription {
            final_text,
            post_processed_text,
            post_process_prompt,
            post_process_summary,
        };
    }

    let target = resolve_retry_post_process_target(recorded, &settings);

    let cause = if target.provider_id.is_none() {
        Some("no post-process provider is recorded or selected".to_string())
    } else if target
        .provider_id
        .as_deref()
        .is_some_and(|id| settings.post_process_provider(id).is_none())
    {
        Some(format!(
            "the recorded provider '{}' is no longer configured",
            target.provider_id.clone().unwrap_or_default()
        ))
    } else if target
        .model
        .as_deref()
        .map(|model| model.trim().is_empty())
        .unwrap_or(true)
    {
        Some("no model is recorded or configured for the provider".to_string())
    } else {
        None
    };
    if let Some(cause) = cause {
        debug!("History retry post-processing skipped because {cause}");
        crate::managers::transcription::emit_overlay_notice(
            app,
            crate::managers::transcription::NoticeCode::PostProcessNotConfigured,
            Some(cause),
        );
        return ProcessedTranscription {
            final_text,
            post_processed_text,
            post_process_prompt,
            post_process_summary,
        };
    }

    // The recorded prompt id must still name a template in the library:
    // re-polishing with a DIFFERENT template than the recorded one would
    // mislabel the entry, so a dangling id skips the leg (notice above
    // the surface, summary columns clear via KB-023).
    let prompt_entry = target.prompt_id.as_deref().and_then(|prompt_id| {
        settings
            .post_process_prompts
            .iter()
            .find(|prompt| prompt.id == prompt_id)
            .cloned()
    });
    let Some(prompt_entry) = prompt_entry else {
        let cause = "the recorded prompt template no longer exists".to_string();
        debug!("History retry post-processing skipped because {cause}");
        crate::managers::transcription::emit_overlay_notice(
            app,
            crate::managers::transcription::NoticeCode::PostProcessNotConfigured,
            Some(cause),
        );
        return ProcessedTranscription {
            final_text,
            post_processed_text,
            post_process_prompt,
            post_process_summary,
        };
    };
    if prompt_entry.prompt.trim().is_empty() {
        let cause = "the recorded prompt template is empty".to_string();
        debug!("History retry post-processing skipped because {cause}");
        crate::managers::transcription::emit_overlay_notice(
            app,
            crate::managers::transcription::NoticeCode::PostProcessNotConfigured,
            Some(cause),
        );
        return ProcessedTranscription {
            final_text,
            post_processed_text,
            post_process_prompt,
            post_process_summary,
        };
    }

    let attempt = post_process_with_prompt(
        Some(app),
        &settings,
        "history_retry",
        &final_text,
        &prompt_entry,
        None,
        target.provider_id.as_deref(),
        target.model.as_deref(),
    )
    .await;

    post_process_summary = attempt.summary;
    if let Some(processed_text) = attempt.text {
        post_processed_text = Some(processed_text.clone());
        final_text = processed_text;
        post_process_prompt = Some(prompt_entry.prompt.clone());
    }

    ProcessedTranscription {
        final_text,
        post_processed_text,
        post_process_prompt,
        post_process_summary,
    }
}

impl ShortcutAction for TranscribeAction {
    fn start(&self, app: &AppHandle, binding_id: &str, _shortcut_str: &str) {
        let start_time = Instant::now();
        debug!("TranscribeAction::start called for binding: {}", binding_id);

        // Load model in the background
        let tm = app.state::<Arc<TranscriptionManager>>();
        let rm = app.state::<Arc<AudioRecordingManager>>();

        // v1.6.2 W1-L2: the lane of the companion session this Start effect
        // commits (frozen a moment ago by the coordinator's begin_session,
        // on the same serialized thread). None for keyboard/signal starts.
        let starting_lane = crate::companion::starting_session_lane(app);

        // Load ASR model and VAD model in parallel
        let kickoff_started = Instant::now();
        tm.initiate_model_load();
        // The local VAD warm-up only pays off for the local capture path;
        // the companion server pre-warms each lane's recorder when the
        // phone connects, so a phone press skips this entirely.
        if matches!(self.source, CaptureSource::Local) {
            let rm_clone = Arc::clone(&rm);
            std::thread::spawn(move || {
                if let Err(e) = rm_clone.preload_vad() {
                    debug!("VAD pre-load failed: {}", e);
                }
            });
        }
        let kickoff_elapsed = kickoff_started.elapsed();

        // Don't open the mic if nothing can transcribe the recording; the load
        // kicked off above fails and reports why. Emit a user-facing event so
        // the hotkey explains itself instead of appearing broken (a bare
        // warn! log is invisible to the user).
        if !tm.is_model_loaded() {
            let selected_model = get_settings(app).selected_model;
            if let Err(e) = app
                .state::<Arc<ModelManager>>()
                .get_model_path(&selected_model)
            {
                warn!("Not starting recording: no model can transcribe it ({})", e);
                let _ = app.emit(
                    "recording-error",
                    RecordingErrorEvent {
                        error_type: "no_model_selected".to_string(),
                        detail: Some(e.to_string()),
                    },
                );
                crate::managers::transcription::emit_overlay_notice(
                    app,
                    crate::managers::transcription::NoticeCode::NoModelSelected,
                    Some(e.to_string()),
                );
                return;
            }
        }

        let binding_id = binding_id.to_string();
        let tray_started = Instant::now();
        set_tray_state(app, TrayIconState::Recording);
        let tray_elapsed = tray_started.elapsed();

        // Get the microphone mode to determine audio feedback timing
        let plan_started = Instant::now();
        let settings = get_settings(app);
        let is_always_on = settings.always_on_microphone;

        let selected_model_info = app
            .state::<Arc<ModelManager>>()
            .get_model_info(&settings.selected_model);

        // Use the app-facing model capability as the single pre-recording source
        // for live streaming decisions. Unknown support is represented as false
        // until the model registry is updated by discovery or runtime load.
        let model_supports_streaming = selected_model_info
            .as_ref()
            .map(|m| m.supports_streaming)
            .unwrap_or(false);
        // v1.6.2 W1-L2: the streaming engine is a process singleton, so at
        // most ONE live session may own it. The owner is decided HERE, on
        // the coordinator's serialized thread, before any recorder runs:
        // the first session to start claims it, and every concurrently
        // recording session (another phone, or a phone while the keyboard
        // drains) records with the offline VAD profile and
        // batch-transcribes its ring at stop.
        let stream_free =
            model_supports_streaming && !tm.is_streaming() && !tm.stream_router().is_open();
        let vad_policy = if !settings.vad_enabled {
            VadPolicy::Disabled
        } else if stream_free {
            VadPolicy::Streaming
        } else {
            VadPolicy::Offline
        };
        let claimed_owner = if stream_free {
            let owner = match (self.source, starting_lane) {
                (CaptureSource::Remote, Some(lane)) => {
                    crate::managers::audio::StreamOwner::Lane(lane)
                }
                _ => crate::managers::audio::StreamOwner::Local,
            };
            tm.start_stream();
            rm.set_stream_owner(owner);
            Some(owner)
        } else {
            None
        };
        let plan_elapsed = plan_started.elapsed();

        // Sizing the overlay follows the same advertised capability. A model that
        // doesn't stream (or whose capability is not known yet) gets the compact
        // pill instead of an oversized transparent live window.
        let overlay_started = Instant::now();
        match settings.overlay_style {
            OverlayStyle::Live if model_supports_streaming => utils::show_streaming_overlay(app),
            OverlayStyle::Live | OverlayStyle::Minimal => show_recording_overlay(app),
            OverlayStyle::None => {} // show_overlay_state no-ops on None anyway
        }
        // Everything above runs before capture can begin, so each span here is
        // added keypress->capture latency.
        debug!(
            "start-path pre-recording steps: model_kickoff={:?} tray={:?} settings+stream_plan={:?} overlay={:?}",
            kickoff_elapsed,
            tray_elapsed,
            plan_elapsed,
            overlay_started.elapsed()
        );
        debug!("Microphone mode - always_on: {}", is_always_on);

        let mut recording_error: Option<String> = None;
        let recording_start_time = Instant::now();
        let start_result = match (self.source, starting_lane) {
            (CaptureSource::Remote, Some(lane)) => {
                rm.try_start_remote_lane_recording(lane, &binding_id, vad_policy)
            }
            (CaptureSource::Remote, None) => Err("Companion session has no lane".to_string()),
            (CaptureSource::Local, _) => rm.try_start_recording_for(&binding_id, vad_policy),
        };
        match start_result {
            Ok(readiness) => {
                debug!(
                    "Recording request accepted in {:?}; waiting for first microphone samples",
                    recording_start_time.elapsed()
                );
                if let Some(lane) = starting_lane {
                    if matches!(self.source, CaptureSource::Remote) {
                        crate::companion::on_lane_session_changed(app, lane, true);
                    }
                }
                let generation = readiness.generation();
                let app_clone = app.clone();
                let rm_clone = Arc::clone(&rm);
                // v1.6.2 W1-L2: remote readiness validates per LANE (its
                // stop only ever removes its own entry), local readiness
                // against the global capture generation as before.
                let readiness_current: Arc<dyn Fn() -> bool + Send + Sync> =
                    match (self.source, starting_lane) {
                        (CaptureSource::Remote, Some(lane)) => {
                            let rm_check = Arc::clone(&rm);
                            Arc::new(move || rm_check.lane_readiness_current(lane, generation))
                        }
                        _ => {
                            let rm_check = Arc::clone(&rm_clone);
                            Arc::new(move || rm_check.is_recording_readiness_current(generation))
                        }
                    };
                std::thread::spawn(move || {
                    if !readiness.wait() {
                        debug!("Microphone readiness wait ended without receiving samples");
                        return;
                    }

                    // Development-only preview hook for evaluating the brief
                    // arming animation on hardware that normally starts too fast
                    // to make it visible.
                    #[cfg(debug_assertions)]
                    if let Ok(delay_ms) = std::env::var("HANDY_DEBUG_MIC_READY_DELAY_MS")
                        .unwrap_or_default()
                        .parse::<u64>()
                    {
                        let delay_ms = delay_ms.min(10_000);
                        if delay_ms > 0 {
                            debug!("Delaying microphone-ready cue by {delay_ms}ms for UI preview");
                            std::thread::sleep(Duration::from_millis(delay_ms));
                        }
                    }

                    if !readiness_current() {
                        debug!("Microphone became ready for an inactive recording");
                        return;
                    }

                    debug!("Microphone is receiving samples; recording is ready");
                    utils::emit_recording_ready(&app_clone);

                    // The start chime is a readiness cue, so it must follow the
                    // first real input callback rather than Stream::play() or a
                    // fixed delay. The helper returns immediately when feedback
                    // is disabled; mute still follows the same readiness point.
                    if readiness_current() {
                        play_feedback_sound_blocking(&app_clone, SoundType::Start);
                    }
                    if readiness_current() {
                        rm_clone.apply_mute();
                    }
                });
            }
            Err(e) => {
                debug!("Failed to start recording: {}", e);
                recording_error = Some(e);
                if let Some(lane) = starting_lane {
                    if matches!(self.source, CaptureSource::Remote) {
                        // The badge must never outlive a start that did not
                        // begin recording.
                        crate::companion::on_lane_session_changed(app, lane, false);
                    }
                }
                // v1.6.2 W1-L2: a start that claimed the streaming engine
                // but never recorded must give it back (the idle stream
                // worker would otherwise swallow the next session's frames
                // until its finalize).
                if let Some(owner) = claimed_owner {
                    rm.clear_stream_owner_if(owner);
                }
            }
        }

        if recording_error.is_none() {
            // Dynamically register the cancel shortcut in a separate task to avoid deadlock.
            // Fleet pass 2: THIS session's key (its lane for a phone start,
            // None for the keyboard) - the want is per session, so the first
            // overlapping pipeline to drain cannot disarm another's Escape.
            let session_key = match (self.source, starting_lane) {
                (CaptureSource::Remote, Some(lane)) => Some(lane),
                _ => None,
            };
            shortcut::register_cancel_shortcut(app, session_key);
        } else {
            // Starting failed (for example due to blocked microphone permissions).
            // Revert UI state so we don't stay stuck in the recording overlay.
            // The overlay hide is DELAYED so the notice row below stays
            // readable on the card; the show-generation guard cancels the
            // hide if a new session starts within the read window.
            //
            // Fleet pass 2: every teardown here is scoped to what THIS
            // failed start owns. The stream is cancelled only when this
            // start CLAIMED it (a failed non-owner start - another lane's
            // recorder open failure while a different session streams -
            // must not cancel that session's live stream); the claim is
            // also handed back, mirroring the early-return path above. The
            // tray and overlay are reverted only when NO other session is
            // live: this failed start holds no recorder, so is_recording()
            // is exactly the other sessions' liveness, and a concurrent
            // phone dictation owns the tray/overlay until it ends.
            if let Some(owner) = claimed_owner {
                tm.cancel_stream();
                rm.clear_stream_owner_if(owner);
            }
            let other_session_live = rm.is_recording();
            if !other_session_live {
                set_tray_state(app, TrayIconState::Idle);
            }
            if let Some(err) = recording_error {
                let error_type = if is_microphone_access_denied(&err) {
                    "microphone_permission_denied"
                } else if is_no_input_device_error(&err) {
                    "no_input_device"
                } else {
                    "unknown"
                };
                let _ = app.emit(
                    "recording-error",
                    RecordingErrorEvent {
                        error_type: error_type.to_string(),
                        detail: Some(err.clone()),
                    },
                );
                crate::managers::transcription::emit_overlay_notice(
                    app,
                    crate::managers::transcription::NoticeCode::from_recording_error_type(
                        error_type,
                    ),
                    Some(err),
                );
            }
            if !other_session_live {
                utils::hide_recording_overlay_after_error(app);
            }
        }

        debug!(
            "TranscribeAction::start completed in {:?}",
            start_time.elapsed()
        );
    }

    fn stop(&self, app: &AppHandle, binding_id: &str, _shortcut_str: &str) {
        // Prevent a slow microphone from emitting a ready event or start chime
        // after the user has already requested stop.
        app.state::<Arc<AudioRecordingManager>>()
            .invalidate_recording_readiness();

        // The cancel shortcut stays registered through the whole pipeline;
        // FinishGuard::drop (the pipeline's true end) unregisters it.
        let stop_time = Instant::now();
        debug!("TranscribeAction::stop called for binding: {}", binding_id);

        // v1.6.2 W1-L2: the stopping session's identity, handed over by the
        // coordinator's Stop effect (note_stopping_session). Everything the
        // pipeline resolves per session - the delivery target, the prefs,
        // the attribution device (KB-254), the recorder to stop, the
        // history device - comes from THIS record, never from a slot
        // another connection can claim.
        let stopping = crate::companion::take_stopping_session(app);
        let session_lane = stopping.as_ref().map(|(lane, _, _)| *lane);
        let session_device = match (&stopping, self.source) {
            (Some((_, device, _)), _) => Some(device.clone()),
            // Manager-less/test Remote contexts with no session record keep
            // the legacy name resolution; a keyboard session resolves no
            // device at all (and skips the settings read entirely).
            (None, CaptureSource::Remote) => crate::settings::get_settings(app)
                .companion_last_device
                .clone(),
            (None, CaptureSource::Local) => None,
        };
        let session_prefs = stopping.map(|(_, _, prefs)| prefs).unwrap_or_default();

        if let Some(lane) = session_lane {
            if matches!(self.source, CaptureSource::Remote) {
                // The phone session ends here; the pipeline below (finalize,
                // transcribe, deliver) is the shared one.
                crate::companion::on_lane_session_changed(app, lane, false);
            }
        }

        let ah = app.clone();
        let rm = Arc::clone(&app.state::<Arc<AudioRecordingManager>>());
        let tm = Arc::clone(&app.state::<Arc<TranscriptionManager>>());
        let hm = Arc::clone(&app.state::<Arc<HistoryManager>>());

        set_tray_state(app, TrayIconState::Transcribing);
        // Stop should give immediate visual feedback. Live streaming can keep
        // the larger panel, but it still switches from listening to a working
        // spinner while the stream finalizes. Non-streaming paths use the
        // compact transcribing pill (None no-ops in show_*).
        let style = get_settings(app).overlay_style;
        // Capture this before finalizing the stream so every later working state
        // targets the same overlay that was shown for this transcription.
        let use_streaming_overlay = should_use_streaming_overlay(style, tm.is_streaming());
        if use_streaming_overlay {
            tm.emit_stream_working(StreamWorkKind::Transcribing);
        } else {
            show_transcribing_overlay(app);
        }

        // Unmute before playing audio feedback so the stop sound is audible
        rm.remove_mute();

        // Play audio feedback for recording stop
        play_feedback_sound(app, SoundType::Stop);

        // v1.6.0 companion preferences, resolved ONCE here on the
        // coordinator's stop call (before any await): the session's prefs
        // were frozen into its per-lane record at the instant its start
        // committed on the coordinator thread, so a press racing this
        // pipeline can only arm the NEXT session's prefs and cannot
        // retarget this one.
        let binding_id = binding_id.to_string(); // Clone binding_id for the async task
        let capture_source = self.source;
        let delivery = transcript_delivery(capture_source, session_prefs.output_target);
        // v1.6.0 W1-L7: the session override rides above the legacy
        // resolution, so the pipeline honors the session's FINAL mode. The
        // coordinator resolved that mode at START (master toggle read at
        // that one instant; each mid-recording pp-hotkey press flips it),
        // so this reads exactly the mode the just-ended session had. The
        // live get_settings read below feeds only the override-less None
        // fallback (manager-less test contexts) and can never contradict
        // a badge the start arm lit or darkened. stop() runs inside the
        // coordinator's Stop effect, before its mirror republishes.
        // v1.6.2 W1-L2: a companion session's override reads from ITS
        // lane's mirror.
        let session_pp_override =
            app.try_state::<TranscriptionCoordinator>()
                .and_then(|c| match session_lane {
                    Some(lane) => c.lane_session_post_process_override(lane),
                    None => c.session_post_process_override(),
                });
        let post_process = session_runs_post_process(
            self.post_process,
            capture_source,
            session_prefs.post_process,
            get_settings(app).post_process_enabled,
            session_pp_override,
        );
        let (history_capture_source, history_destination) =
            history_provenance(capture_source, delivery);
        // v1.6.2 W1-L2: the history device (per-phone recents filter).
        let history_capture_device = match capture_source {
            CaptureSource::Remote => session_device.clone().unwrap_or_default(),
            CaptureSource::Local => String::new(),
        };
        // v1.6.2 fleet pass 1: this pipeline gates on ITS OWN session's
        // cancel generation - the local machine's shared one, or its lane's
        // private one - so a cancel that resolves to any OTHER session
        // (another lane's, or the local machine's while this is a lane
        // pipeline) can never discard this pipeline's captured audio.
        let cancel_lane = match capture_source {
            CaptureSource::Remote => session_lane,
            CaptureSource::Local => None,
        };
        let cancel_generation = rm.cancel_generation(cancel_lane);
        // v1.6.2 W1-L2: does THIS session own the streaming engine? Only
        // its Stop may finalize it - another lane's pipeline (or the
        // keyboard's) finalizing a stream it does not own would swallow
        // the owner's transcript and break its own batch fallback.
        let stream_owner = rm.stream_owner();
        let owns_stream = match capture_source {
            CaptureSource::Local => stream_owner == crate::managers::audio::StreamOwner::Local,
            CaptureSource::Remote => matches!(session_lane,
                Some(lane) if stream_owner == crate::managers::audio::StreamOwner::Lane(lane)),
        };

        // The stop pipeline runs on a dedicated std::thread (mirroring
        // run_stream_worker), entering the async world via block_on only for
        // its genuinely async seams (the WAV save, the post-process future,
        // the preview wait). It used to be spawned onto the shared async
        // runtime, pinning a tokio worker for the pipeline's whole blocking
        // tail: stop_recording's tail sleep, the finalize reply recv, a
        // synchronous batch transcription, the history SQLite insert, and
        // the 1.2s preview wait. stop() runs on the shortcut handler thread,
        // never inside the runtime, so block_on here cannot deadlock.
        //
        // KB-299 (v1.6.7): the whole pipeline body is panic-contained, the
        // spawn_worker convention. A panic ANYWHERE in the body used to
        // unwind the thread with no surface cleanup: the FinishGuard still
        // dropped (the registry drained), but retire_session_surfaces never
        // ran, so the streaming overlay stayed on screen mid-teardown and
        // the tray stayed busy until force quit - the shipped v1.6.6 and
        // earlier wedged exactly this way when the settings store's plugin
        // registration died mid-session (get_settings' .expect detonated
        // inside set_tray_state's compute_desired). The catch arm retires
        // the shared surfaces once more (post-fix get_settings can no
        // longer panic, but this makes ANY future tail panic a logged
        // one-session defect instead of a force-quit wedge).
        let ah_for_panic = ah.clone();
        std::thread::Builder::new()
            .name("stop-pipeline".into())
            .spawn(move || {
                let pipeline = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                tauri::async_runtime::block_on(async move {
            // Fleet pass 2: publish this pipeline as in flight (the Escape
            // path's abort-all resolution bumps exactly these lanes'
            // generations when nothing is recording anymore); the guard
            // below removes it at drain, on every exit path.
            register_in_flight_pipeline(session_lane);
            let _guard = FinishGuard(ah.clone(), Arc::clone(&tm), session_lane);
            debug!(
                "Starting async transcription task for binding: {}",
                binding_id
            );

            let stop_recording_time = Instant::now();
            let stopped_samples = match (capture_source, session_lane) {
                (CaptureSource::Remote, Some(lane)) => {
                    rm.stop_remote_lane_recording(lane, cancel_generation)
                }
                (CaptureSource::Remote, None) => None,
                (CaptureSource::Local, _) => {
                    rm.stop_recording(&binding_id, cancel_generation)
                }
            };
            if let Some(samples) = stopped_samples {
                debug!(
                    "Recording stopped and samples retrieved in {:?}, sample count: {}",
                    stop_recording_time.elapsed(),
                    samples.len()
                );

                if rm.was_cancelled_since(cancel_lane, cancel_generation) {
                    debug!("Transcription operation cancelled after recording stop");
                    tm.cancel_stream();
                    retire_session_surfaces(&ah, false);
                    return;
                }

                if samples.is_empty() {
                    debug!("Recording produced no audio samples; skipping persistence");
                    if matches!(capture_source, CaptureSource::Remote) {
                        // v1.6.0 zero-audio fix: a companion session that
                        // captured nothing used to drop SILENTLY here - no
                        // notice, no history - which is why phone output
                        // "vanished" (the dominant cause is a suspended
                        // AudioContext on the phone, which posts no chunks
                        // at all). This single emit reaches the Mac overlay
                        // through the notice channel AND the phone through
                        // the forwarder (companion_zero_audio is classified
                        // phone-forwarding); emitting anywhere else would
                        // double-broadcast. v1.6.2 W1-L2 (KB-254): the
                        // detail names THIS session's own device, from the
                        // stopping session record - never a claimable slot
                        // a spectating phone's hello could have renamed.
                        crate::managers::transcription::emit_overlay_notice(
                            &ah,
                            crate::managers::transcription::NoticeCode::CompanionZeroAudio,
                            session_device.clone(),
                        );
                        // The notice just landed on the card the stop path
                        // showed; the error-read hide keeps it readable
                        // (the same convention as every other error notice)
                        // while the frontend's session-cap-class routing
                        // offers the macOS notification independently of the
                        // card, because this hide WILL retire the card.
                        if owns_stream {
                            // Only the stream's owner may tear it down; a
                            // concurrent session's stream must survive this
                            // pipeline (W1-L2).
                            tm.cancel_stream();
                            rm.clear_stream_owner_if(stream_owner);
                        }
                        retire_session_surfaces(&ah, true);
                        return;
                    }
                    // Tear down any streaming worker so its channel doesn't leak
                    // and block the next start_stream.
                    tm.cancel_stream();
                    retire_session_surfaces(&ah, false);
                } else {
                    // Save WAV concurrently with transcription
                    let sample_count = samples.len();
                    let file_name = format!("voxbar-{}.wav", chrono::Utc::now().timestamp());
                    let wav_path = hm.recordings_dir().join(&file_name);
                    let wav_path_for_verify = wav_path.clone();
                    let samples_for_wav = samples.clone();
                    let wav_handle = tauri::async_runtime::spawn_blocking(move || {
                        crate::audio_toolkit::save_wav_file(&wav_path, &samples_for_wav)
                    });

                    // Transcribe concurrently with WAV save. If a live stream was
                    // running, finalize it and use its text (all audio was already
                    // fed to the stream); otherwise batch-transcribe the samples.
                    // The result also carries the model id that actually produced
                    // the text: after a RAM auto-fallback that can differ from
                    // the persisted selection, and history records it per entry.
                    // The streaming worker's model is read BEFORE finalize: an
                    // "unload immediately" setting clears it as soon as the
                    // stream ends.
                    //
                    // In-session command edits (the command-mode modifier) and
                    // manual buffer edits fold into the final text through the
                    // session buffer inside finalize_stream.
                    //
                    // v1.6.2 W1-L2: only the stream's OWNER finalizes it; a
                    // concurrent session's pipeline (which recorded batch)
                    // transcribes its own samples and never touches the
                    // owner's stream. The engine lock serializes the whole
                    // engine-consuming region across overlapping pipelines.
                    let transcription_time = Instant::now();
                    let stream_model = tm.get_current_model().unwrap_or_default();
                    // The summary line's source term: which arm produced the
                    // text (finalize-vs-batch, the survey's unanswerable
                    // question).
                    let mut outcome_source: &'static str = "stream-finalize";
                    let _engine_guard = ENGINE_PIPELINE_LOCK.lock().await;
                    let transcription_result = if owns_stream {
                        let finalize = tm.finalize_stream();
                        rm.clear_stream_owner_if(stream_owner);
                        // A finalized stream with usable text wins. An empty result
                        // (no active stream, produced nothing, or the stream failed
                        // or its worker crashed) falls back to a full batch
                        // transcription of the same audio. A cancelled finalize is
                        // surfaced instead, so a cancel never starts a batch run.
                        match finalize {
                            Ok(Some(text)) if !text.trim().is_empty() => {
                                Ok((text, stream_model.clone()))
                            }
                            Ok(empty) => {
                                // The one exception: an empty finalize with the
                                // model already evicted by the Immediately unload
                                // returns the quiet empty result instead of a
                                // batch run that can only fail (see
                                // empty_finalize_outcome).
                                let unload_is_immediately = get_settings(&ah)
                                    .model_unload_timeout
                                    == ModelUnloadTimeout::Immediately;
                                match empty_finalize_outcome(
                                    unload_is_immediately,
                                    tm.is_model_loaded(),
                                ) {
                                    EmptyFinalizeOutcome::QuietEmpty => {
                                        debug!(
                                            "Stream finalize produced no text ({}) and the model \
                                             was unloaded by the Immediately setting; returning the \
                                             quiet empty result",
                                            empty.as_deref().map(str::len).unwrap_or(0)
                                        );
                                        outcome_source = "quiet-empty";
                                        Ok((String::new(), stream_model.clone()))
                                    }
                                    EmptyFinalizeOutcome::Batch => {
                                        outcome_source = "batch";
                                        tm.transcribe_with_model(samples)
                                    }
                                }
                            }
                            Err(err) => Err(err),
                        }
                    } else {
                        // v1.6.2 W1-L2: a session that does not own the
                        // streaming engine (another session claimed it while
                        // this one recorded, or the model does not stream)
                        // batch-transcribes its own ring.
                        outcome_source = "batch";
                        tm.transcribe_with_model(samples)
                    };
                    drop(_engine_guard);

                    // Await WAV save and verify
                    let wav_saved = match wav_handle.await {
                        Ok(Ok(())) => {
                            match crate::audio_toolkit::verify_wav_file(
                                &wav_path_for_verify,
                                sample_count,
                            ) {
                                Ok(()) => true,
                                Err(e) => {
                                    error!("WAV verification failed: {}", e);
                                    false
                                }
                            }
                        }
                        Ok(Err(e)) => {
                            error!("Failed to save WAV file: {}", e);
                            false
                        }
                        Err(e) => {
                            error!("WAV save task panicked: {}", e);
                            false
                        }
                    };

                    if rm.was_cancelled_since(cancel_lane, cancel_generation) {
                        debug!("Transcription operation cancelled before output handling");
                        retire_session_surfaces(&ah, false);
                        return;
                    }

                    match transcription_result {
                        Ok((transcription, used_model)) => {
                            debug!(
                                "Transcription completed in {:?}: '{}'",
                                transcription_time.elapsed(),
                                utils::redact_text(&transcription)
                            );

                            if post_process {
                                if use_streaming_overlay {
                                    tm.emit_stream_working(StreamWorkKind::Polishing);
                                } else {
                                    show_processing_overlay(&ah);
                                }
                            }
                            // The same cancel generation the paste gates
                            // use, threaded into the swap runner so user
                            // cancellation aborts post-processing promptly
                            // (polled every 25ms, never awaited).
                            let rm_for_swap = Arc::clone(&rm);
                            let is_cancelled: Option<Arc<dyn Fn() -> bool + Send + Sync>> =
                                Some(Arc::new(move || {
                                    rm_for_swap.was_cancelled_since(cancel_lane, cancel_generation)
                                }));
                            let Some(processed) = complete_unless_cancelled(
                                process_transcription_output(
                                    &ah,
                                    &binding_id,
                                    &transcription,
                                    post_process,
                                    is_cancelled,
                                ),
                                || rm.was_cancelled_since(cancel_lane, cancel_generation),
                            )
                            .await
                            else {
                                debug!("Transcription operation cancelled during output handling");
                                // The dropped future leaves a cloud run's
                                // record unconcluded (no detached runner);
                                // close it as cancelled so the Debug table
                                // never shows a phantom live run.
                                crate::post_process_runs::runs()
                                    .cancel_live_dictation_runs();
                                retire_session_surfaces(&ah, false);
                                return;
                            };

                            if rm.was_cancelled_since(cancel_lane, cancel_generation) {
                                debug!("Transcription operation cancelled before paste");
                                retire_session_surfaces(&ah, false);
                                return;
                            }

                            // Save to history if WAV was saved
                            if wav_saved {
                                match hm.save_entry(
                                    file_name.clone(),
                                    transcription,
                                    post_process,
                                    processed.post_processed_text.clone(),
                                    processed.post_process_prompt.clone(),
                                    Some(used_model.clone()),
                                    processed.post_process_summary.clone(),
                                    history_capture_source.clone(),
                                    history_destination.clone(),
                                    history_capture_device.clone(),
                                ) {
                                    Ok(_) => {
                                        // v1.6.0: every companion write
                                        // refreshes the phones' recent lists
                                        // (the RecentHistory frame, each
                                        // phone its own). v1.6.3: strictly
                                        // OFF the stop pipeline. The proof
                                        // runs reproduced the stop task
                                        // wedging inside this broadcast (the
                                        // SQLite recents query plus the
                                        // registry lock), freezing the
                                        // pipeline between the history write
                                        // and the transcript delivery: the
                                        // phone never got its text and the
                                        // binding stayed busy until restart.
                                        // The refresh is best effort (the
                                        // write already succeeded), so it
                                        // runs on a blocking worker the
                                        // pipeline never waits on; the
                                        // transcript delivery below stays
                                        // synchronous because its send is
                                        // provably non-blocking (an
                                        // unbounded channel under a
                                        // momentary lock).
                                        if matches!(capture_source, CaptureSource::Remote) {
                                            let ah_for_recents = ah.clone();
                                            tauri::async_runtime::spawn_blocking(move || {
                                                let started = std::time::Instant::now();
                                                crate::companion::broadcast_recent_history(
                                                    &ah_for_recents,
                                                );
                                                log::debug!(
                                                    "companion: post-save recent-history refresh finished in {:?}",
                                                    started.elapsed()
                                                );
                                            });
                                        }
                                    }
                                    Err(err) => error!("Failed to save history entry: {}", err),
                                }
                            }

                            // The outcome line's post-process term, computed
                            // once for every exit below.
                            let post_process_term: &'static str = if !post_process {
                                "off"
                            } else if processed.post_processed_text.is_some() {
                                "processed"
                            } else {
                                "raw-fallback"
                            };

                            if processed.final_text.is_empty() {
                                info!(
                                    "{}",
                                    format_session_outcome(&SessionOutcomeSummary {
                                        binding: binding_id.clone(),
                                        audio_seconds: sample_count as f64 / 16_000.0,
                                        sample_count,
                                        source: outcome_source,
                                        post_process: post_process_term,
                                        paste: "skipped-empty",
                                        stop_to_end_ms: stop_time.elapsed().as_millis(),
                                    })
                                );
                                retire_session_surfaces(&ah, false);
                            } else if matches!(delivery, TranscriptDelivery::PhoneSend) {
                                // v1.6.0 phone-target delivery: skip every
                                // Mac paste step (preview, paste, clipboard
                                // handling, auto-submit all live inside the
                                // paste path below) and send the final
                                // transcript to the phone instead. History
                                // was already written above with
                                // destination=phone; the RecentHistory
                                // refresh rode that write. A send with no
                                // subscriber (the phone dropped) is a
                                // no-op - the transcript is safe in history.
                                // v1.6.2 W1-L2: the target is the stopping
                                // session's OWN lane.
                                if let Some(lane) = session_lane {
                                    crate::companion::deliver_transcript_to_lane(
                                        &ah,
                                        lane,
                                        &processed.final_text,
                                        processed.post_processed_text.is_some(),
                                        &used_model,
                                    );
                                }
                                info!(
                                    "{}",
                                    format_session_outcome(&SessionOutcomeSummary {
                                        binding: binding_id.clone(),
                                        audio_seconds: sample_count as f64 / 16_000.0,
                                        sample_count,
                                        source: outcome_source,
                                        post_process: post_process_term,
                                        paste: "sent-to-phone",
                                        stop_to_end_ms: stop_time.elapsed().as_millis(),
                                    })
                                );
                                retire_session_surfaces(&ah, false);
                            } else {
                                // Final-text preview before the paste: batch
                                // models show nothing while recording, so
                                // this is the operator's only look at the
                                // text before it lands. The streaming overlay
                                // already showed interim text; its final
                                // preview swaps in exactly what will be
                                // pasted. The delay sits BEFORE the single
                                // utils::paste call, and paste performs the
                                // paste, auto-submit, and clipboard handling
                                // as one unit, so the preview can never
                                // stack with auto-submit into a double
                                // paste; cancelling during the window skips
                                // the paste entirely (the loop below polls
                                // the same cancellation generation the paste
                                // closure checks).
                                //
                                // KB-014: read the settings CURRENT here
                                // (mirroring show_final_preview_overlay's
                                // own overlay-style check): overlay_style
                                // None makes the preview a no-op, so the
                                // 1.2 s read delay is skipped - the paste
                                // lands immediately instead of 1.2 s late
                                // with nothing shown for it.
                                let preview_settings = get_settings(&ah);
                                if preview_worth_waiting_for(
                                    preview_settings.overlay_style,
                                    preview_settings.preview_before_paste,
                                ) {
                                    if use_streaming_overlay {
                                        let _ = StreamTextEvent {
                                            committed: processed.final_text.clone(),
                                            tentative: String::new(),
                                            // The final preview shows the
                                            // finished text; no deletion to
                                            // report.
                                            deleted: None,
                                        }
                                        .emit(&ah);
                                    } else {
                                        utils::show_final_preview_overlay(
                                            &ah,
                                            &processed.final_text,
                                        );
                                    }

                                    let mut waited = Duration::ZERO;
                                    while waited < PREVIEW_BEFORE_PASTE_DELAY {
                                        if rm.was_cancelled_since(cancel_lane, cancel_generation) {
                                            debug!(
                                                "Transcription operation cancelled during final preview"
                                            );
                                            retire_session_surfaces(&ah, false);
                                            return;
                                        }
                                        tokio::time::sleep(CANCELLATION_POLL_INTERVAL).await;
                                        waited += CANCELLATION_POLL_INTERVAL;
                                    }
                                }

                                let ah_clone = ah.clone();
                                let paste_time = Instant::now();
                                let final_text = processed.final_text;
                                let rm_for_paste = Arc::clone(&rm);
                                let paste_failed = Arc::new(std::sync::atomic::AtomicBool::new(
                                    false,
                                ));
                                let paste_failed_flag = Arc::clone(&paste_failed);
                                // The outcome summary completes inside the
                                // paste closure: only there is the paste's
                                // ok/failed known, and the closure runs at
                                // the pipeline's true end.
                                let outcome_summary = SessionOutcomeSummary {
                                    binding: binding_id.clone(),
                                    audio_seconds: sample_count as f64 / 16_000.0,
                                    sample_count,
                                    source: outcome_source,
                                    post_process: post_process_term,
                                    // Filled in by the paste outcome below.
                                    paste: "ok",
                                    stop_to_end_ms: 0,
                                };
                                ah.run_on_main_thread(move || {
                                    if rm_for_paste.was_cancelled_since(cancel_lane, cancel_generation) {
                                        debug!("Transcription operation cancelled before paste");
                                        retire_session_surfaces(&ah_clone, false);
                                        return;
                                    }

                                    let paste_ok = match utils::paste(
                                        final_text,
                                        ah_clone.clone(),
                                    ) {
                                        Ok(()) => {
                                            debug!(
                                                "Text pasted successfully in {:?}",
                                                paste_time.elapsed()
                                            );
                                            true
                                        }
                                        Err(e) => {
                                            error!("Failed to paste transcription: {}", e);
                                            let _ = ah_clone.emit("paste-error", ());
                                            crate::managers::transcription::emit_overlay_notice(
                                                &ah_clone,
                                                crate::managers::transcription::NoticeCode::PasteFailed,
                                                Some(e.to_string()),
                                            );
                                            paste_failed_flag.store(
                                                true,
                                                std::sync::atomic::Ordering::Release,
                                            );
                                            false
                                        }
                                    };
                                    let mut outcome_summary = outcome_summary;
                                    outcome_summary.paste =
                                        if paste_ok { "ok" } else { "failed" };
                                    outcome_summary.stop_to_end_ms =
                                        stop_time.elapsed().as_millis();
                                    info!("{}", format_session_outcome(&outcome_summary));
                                    retire_session_surfaces(
                                        &ah_clone,
                                        paste_failed_flag.load(std::sync::atomic::Ordering::Acquire),
                                    );
                                })
                                .unwrap_or_else(|e| {
                                    error!("Failed to run paste on main thread: {:?}", e);
                                    info!(
                                        "{}",
                                        format_session_outcome(&SessionOutcomeSummary {
                                            binding: binding_id.clone(),
                                            audio_seconds: sample_count as f64 / 16_000.0,
                                            sample_count,
                                            source: outcome_source,
                                            post_process: post_process_term,
                                            paste: "dispatch-failed",
                                            stop_to_end_ms: stop_time.elapsed().as_millis(),
                                        })
                                    );
                                    retire_session_surfaces(&ah, false);
                                });
                            }
                        }
                        Err(err) => {
                            if rm.was_cancelled_since(cancel_lane, cancel_generation) {
                                debug!(
                                    "Transcription operation cancelled after transcription error"
                                );
                                retire_session_surfaces(&ah, false);
                                return;
                            }

                            error!("Transcription failed: {}", err);
                            info!(
                                "{}",
                                format_session_outcome(&SessionOutcomeSummary {
                                    binding: binding_id.clone(),
                                    audio_seconds: sample_count as f64 / 16_000.0,
                                    sample_count,
                                    source: "failed",
                                    post_process: if post_process { "failed" } else { "off" },
                                    paste: "error",
                                    stop_to_end_ms: stop_time.elapsed().as_millis(),
                                })
                            );
                            // Surface the failure to the UI (toast). The full
                            // message is also in voxbar.log via the line above.
                            let _ = ah.emit("transcription-error", err.to_string());
                            crate::managers::transcription::emit_overlay_notice(
                                &ah,
                                crate::managers::transcription::NoticeCode::TranscriptionFailed,
                                Some(err.to_string()),
                            );
                            // Save entry with empty text so user can retry
                            if wav_saved {
                                if let Err(save_err) = hm.save_entry(
                                    file_name,
                                    String::new(),
                                    post_process,
                                    None,
                                    None,
                                    Some(stream_model),
                                    None,
                                    history_capture_source.clone(),
                                    history_destination.clone(),
                                    history_capture_device.clone(),
                                ) {
                                    error!("Failed to save failed history entry: {}", save_err);
                                }
                            }
                            // Delayed hide so the in-card error stays readable.
                            retire_session_surfaces(&ah, true);
                        }
                    }
                }
            } else {
                debug!("No samples retrieved from recording stop");
                // Tear down any streaming worker so its channel doesn't leak.
                // v1.6.2 W1-L2: only the stream's owner may (a concurrent
                // session's stream must survive this pipeline's no-sample
                // exit).
                if owns_stream {
                    tm.cancel_stream();
                    rm.clear_stream_owner_if(stream_owner);
                }
                retire_session_surfaces(&ah, false);
            }
                })
                }));
                // KB-299: the FinishGuard already dropped during the unwind
                // (the in-flight registry drained with it); the surfaces are
                // the gap, so one best-effort retire closes the card and the
                // busy tray instead of leaving the "transcribing" overlay on
                // screen until force quit.
                if let Err(panic) = pipeline {
                    error!("stop pipeline panicked: {panic:?}");
                    retire_session_surfaces(&ah_for_panic, false);
                }
            })
            .expect("failed to spawn the stop pipeline thread");

        debug!(
            "TranscribeAction::stop completed in {:?}",
            stop_time.elapsed()
        );
    }
}

// Cancel Action
struct CancelAction;

impl ShortcutAction for CancelAction {
    fn start(&self, app: &AppHandle, _binding_id: &str, _shortcut_str: &str) {
        utils::cancel_current_operation(app);
    }

    fn stop(&self, _app: &AppHandle, _binding_id: &str, _shortcut_str: &str) {
        // Nothing to do on stop for cancel
    }
}

// Delete Last Word Action
struct DeleteLastWordAction;

impl ShortcutAction for DeleteLastWordAction {
    fn start(&self, app: &AppHandle, _binding_id: &str, _shortcut_str: &str) {
        if !get_settings(app).delete_last_word_enabled {
            debug!("Delete-last-word action disabled by its settings toggle");
            return;
        }

        // Session-scoped by design: delete-last-word edits THIS dictation's
        // accumulated transcript only. While no recording session is live
        // there is no dictation buffer to edit, and injecting the
        // word-delete chord into the focused app would edit text the
        // operator never dictated here - the idle fallback that did that
        // was revoked. A press with no live session is a logged no-op.
        let Some(coordinator) = app.try_state::<TranscriptionCoordinator>() else {
            debug!("Delete-last-word pressed with no coordinator; ignoring");
            return;
        };
        if !coordinator.is_recording_session() {
            debug!("Delete-last-word pressed with no live dictation session; ignoring");
            // Not silent: the usage log showed idle presses the operator
            // believed were editing text. One info notice explains the
            // session-scoped rule (the frontend rate-limits repeats).
            crate::managers::transcription::emit_overlay_notice(
                app,
                crate::managers::transcription::NoticeCode::DeleteLastWordNoSession,
                None,
            );
            return;
        }

        let tm = app.state::<Arc<TranscriptionManager>>();
        if !tm.apply_session_buffer_word_deletion() {
            // A recording is live but has no stream buffer to edit (a
            // batch/non-streaming model, or the stream has not begun).
            // There is nothing in the buffer to delete and keystroke
            // injection would hit the wrong text, so this is a deliberate
            // no-op.
            debug!("Delete-last-word skipped: recording session active but no live buffer to edit");
            crate::managers::transcription::emit_overlay_notice(
                app,
                crate::managers::transcription::NoticeCode::DeleteLastWordNoBuffer,
                None,
            );
        }
    }

    fn stop(&self, _app: &AppHandle, _binding_id: &str, _shortcut_str: &str) {
        // One-shot action: nothing to do on release
    }
}

// Undo Action
struct UndoAction;

impl ShortcutAction for UndoAction {
    fn start(&self, app: &AppHandle, _binding_id: &str, _shortcut_str: &str) {
        if !get_settings(app).undo_enabled {
            debug!("Undo action disabled by its settings toggle");
            return;
        }

        // Operator rule: the ONLY always-on binding is the transcribe
        // trigger. Undo is a dictation-flow key: it may fire while a
        // recording session is LIVE, never after it ends. In a live
        // session it clears the accumulated dictation buffer (a key-based
        // start-over). There is intentionally no post-paste undo.
        let Some(coordinator) = app.try_state::<TranscriptionCoordinator>() else {
            debug!("Undo pressed with no coordinator; ignoring");
            return;
        };
        if !coordinator.is_undo_active() {
            debug!("Undo pressed with no live dictation session; ignoring");
            // Same treatment as delete-last-word: the revocation made this
            // key session-scoped, and the press explains itself once.
            crate::managers::transcription::emit_overlay_notice(
                app,
                crate::managers::transcription::NoticeCode::UndoNoSession,
                None,
            );
            return;
        }

        let tm = app.state::<Arc<TranscriptionManager>>();
        if !tm.clear_session_buffer() {
            // A recording is live but has no stream buffer to clear (a
            // batch/non-streaming model, or the stream has not begun).
            debug!("Undo skipped: recording session active but no live buffer to clear");
            crate::managers::transcription::emit_overlay_notice(
                app,
                crate::managers::transcription::NoticeCode::UndoNoBuffer,
                None,
            );
        }
    }

    fn stop(&self, _app: &AppHandle, _binding_id: &str, _shortcut_str: &str) {
        // One-shot action: nothing to do on release
    }
}

// Cycle Post-Process Prompt Action
struct CyclePromptAction;

impl ShortcutAction for CyclePromptAction {
    fn start(&self, app: &AppHandle, _binding_id: &str, _shortcut_str: &str) {
        // Ships unbound and rides the post-process master toggle: inert on
        // stock installs, and off whenever post-processing itself is off.
        if !get_settings(app).post_process_enabled {
            debug!("Cycle-prompt action disabled with post-processing off");
            return;
        }
        if let Err(e) = shortcut::cycle_prompt_and_notify(app) {
            debug!("Cycle post-process prompt refused: {}", e);
        }
    }

    fn stop(&self, _app: &AppHandle, _binding_id: &str, _shortcut_str: &str) {
        // One-shot action: nothing to do on release
    }
}

// Test Action
struct TestAction;

impl ShortcutAction for TestAction {
    fn start(&self, app: &AppHandle, binding_id: &str, shortcut_str: &str) {
        log::info!(
            "Shortcut ID '{}': Started - {} (App: {})", // Changed "Pressed" to "Started" for consistency
            binding_id,
            shortcut_str,
            app.package_info().name
        );
    }

    fn stop(&self, app: &AppHandle, binding_id: &str, shortcut_str: &str) {
        log::info!(
            "Shortcut ID '{}': Stopped - {} (App: {})", // Changed "Released" to "Stopped" for consistency
            binding_id,
            shortcut_str,
            app.package_info().name
        );
    }
}

// Static Action Map
pub static ACTION_MAP: Lazy<HashMap<String, Arc<dyn ShortcutAction>>> = Lazy::new(|| {
    let mut map = HashMap::new();
    for binding_id in [
        "transcribe",
        "transcribe_with_post_process",
        "transcribe_companion",
    ] {
        let (post_process, source) =
            transcribe_action_config(binding_id).expect("known transcribe binding id");
        map.insert(
            binding_id.to_string(),
            Arc::new(TranscribeAction {
                post_process,
                source,
            }) as Arc<dyn ShortcutAction>,
        );
    }
    map.insert(
        "cancel".to_string(),
        Arc::new(CancelAction) as Arc<dyn ShortcutAction>,
    );
    map.insert(
        "delete_last_word".to_string(),
        Arc::new(DeleteLastWordAction) as Arc<dyn ShortcutAction>,
    );
    map.insert(
        "undo".to_string(),
        Arc::new(UndoAction) as Arc<dyn ShortcutAction>,
    );
    map.insert(
        "cycle_post_process_prompt".to_string(),
        Arc::new(CyclePromptAction) as Arc<dyn ShortcutAction>,
    );
    map.insert(
        "test".to_string(),
        Arc::new(TestAction) as Arc<dyn ShortcutAction>,
    );
    map
});

/// Run a meeting's own instructions through the engine the Post Process page
/// has selected. `None` when it could not answer; the run record says why.
/// `id` and `language` tell the output checks what kind of answer to expect.
pub(crate) async fn post_process_for_meeting(
    app: &AppHandle,
    settings: &AppSettings,
    text: &str,
    instructions: &str,
    id: &str,
    language: &str,
    is_cancelled: Arc<dyn Fn() -> bool + Send + Sync>,
) -> Option<String> {
    let prompt = crate::settings::LLMPrompt {
        id: id.into(),
        name: "Meeting".into(),
        prompt: instructions.into(),
        language: language.into(),
        register: Default::default(),
        description: String::new(),
        is_builtin: false,
        version: 1,
    };
    post_process_with_prompt(
        Some(app),
        settings,
        "meeting",
        text,
        &prompt,
        Some(is_cancelled),
        None,
        None,
    )
    .await
    .text
}

#[cfg(test)]
mod tests {
    use super::{
        complete_unless_cancelled, is_blank_transcription, local_engine_availability,
        post_process_output_schema, preview_worth_waiting_for, should_use_streaming_overlay,
        strip_think_block, uses_local_engine, TRANSCRIPTION_FIELD,
    };
    use crate::settings::OverlayStyle;
    use std::future;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn blank_transcription_is_detected() {
        assert!(is_blank_transcription(""));
        assert!(is_blank_transcription("   "));
        assert!(is_blank_transcription("\t\n  \r\n"));
    }

    /// KB-239: every log whose label says "chars" must be fed by
    /// chars().count(), never str::len() (bytes). The engines' outputs are
    /// routinely non-ASCII (any localized template or transcript), where the
    /// byte count overstates the char count by the UTF-8 width. Pinned
    /// against this committed source because the values only exist at
    /// runtime inside debug! calls (the KB-242 source-pin convention).
    #[test]
    fn output_length_logs_count_chars_not_bytes_kb239() {
        let source = include_str!("actions.rs");
        for needle in [
            "\"Post-processing succeeded. Output length: {} chars\"",
            "\"Processed prompt length: {} chars\"",
            "\"Local post-processing succeeded. Output length: {} chars\"",
            "\"Apple Intelligence post-processing succeeded. Output length: {} chars\"",
        ] {
            let mut from = 0usize;
            let mut hits = 0usize;
            while let Some(at) = source[from..].find(needle) {
                let window = &source[from + at..from + at + needle.len() + 200];
                assert!(
                    window.contains("chars().count()"),
                    "a \"chars\" log line is not fed by chars().count(): {needle}"
                );
                hits += 1;
                from += at + needle.len();
            }
            assert!(hits > 0, "the log line this pin guards is gone: {needle}");
        }
    }

    #[test]
    fn non_blank_transcription_is_kept() {
        assert!(!is_blank_transcription("hello"));
        assert!(!is_blank_transcription("  hello  "));
    }

    #[test]
    fn completed_operation_returns_its_output() {
        let result = tauri::async_runtime::block_on(complete_unless_cancelled(
            future::ready("done"),
            || false,
        ));

        assert_eq!(result, Some("done"));
    }

    /// The per-session outcome summary line: one line, every field present,
    /// stable order. This is the line the stop pipeline info!s at its true
    /// end, so the shape is pinned here.
    #[test]
    fn session_outcome_line_shape() {
        use super::{format_session_outcome, SessionOutcomeSummary};

        let line = format_session_outcome(&SessionOutcomeSummary {
            binding: "transcribe_with_post_process".to_string(),
            audio_seconds: 12.5,
            sample_count: 200_000,
            source: "stream-finalize",
            post_process: "processed",
            paste: "ok",
            stop_to_end_ms: 3210,
        });
        assert_eq!(
            line,
            "dictation outcome: binding=transcribe_with_post_process audio=12.50s \
             samples=200000 source=stream-finalize post_process=processed paste=ok \
             stop_to_end=3210ms"
        );
        assert!(!line.contains('\n'), "one line per session");

        // The failure shapes stay single-line too.
        let failed = format_session_outcome(&SessionOutcomeSummary {
            binding: "transcribe".to_string(),
            audio_seconds: 0.0,
            sample_count: 0,
            source: "failed",
            post_process: "off",
            paste: "error",
            stop_to_end_ms: 42,
        });
        assert!(failed.contains("source=failed"));
        assert!(failed.contains("paste=error"));
        assert!(!failed.contains('\n'));
    }

    #[test]
    fn pending_operation_stops_after_cancellation() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancelled_for_thread = Arc::clone(&cancelled);
        let cancel_thread = thread::spawn(move || {
            thread::sleep(Duration::from_millis(10));
            cancelled_for_thread.store(true, Ordering::Release);
        });

        let result = tauri::async_runtime::block_on(complete_unless_cancelled(
            future::pending::<()>(),
            || cancelled.load(Ordering::Acquire),
        ));

        cancel_thread.join().unwrap();
        assert_eq!(result, None);
    }

    /// WS5: a cancelled flag during a cloud call returns within ONE poll
    /// interval of the flip. The Escape binding's mid-post-process escape
    /// depends on the poll loop noticing the cancel at the next 25ms tick,
    /// never on the request's own timeout.
    #[test]
    fn cancelled_cloud_call_returns_within_one_poll_interval() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancelled_for_thread = Arc::clone(&cancelled);
        // A "cloud request" that never resolves on its own: only the
        // cancel poll can end it.
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            let flipped_at = std::time::Instant::now();
            cancelled_for_thread.store(true, Ordering::Release);
            flipped_at
        });

        let started = std::time::Instant::now();
        let result = tauri::async_runtime::block_on(complete_unless_cancelled(
            future::pending::<Option<String>>(),
            || cancelled.load(Ordering::Acquire),
        ));
        let elapsed = started.elapsed();

        assert_eq!(
            result, None,
            "a cancelled cloud call resolves None: the raw transcript is pasted"
        );
        // 30ms flip + at most one poll interval (25ms) + scheduler slack.
        assert!(
            elapsed < Duration::from_millis(30 + 25 + 50),
            "the cancel must land within one poll interval (took {elapsed:?})"
        );
    }

    /// WS5: the cancelled cloud run's observability. The stop pipeline
    /// drops the post-process future and calls
    /// cancel_live_dictation_runs; the live dictation run must conclude
    /// failed(cancelled) so the Debug table never shows a phantom live
    /// run, while a history-retry run stays live (it concludes itself).
    #[test]
    fn cancelled_dictation_concludes_its_run_failed_cancelled() {
        // The pipeline's run, begun the moment the cloud call started. On
        // an ISOLATED registry: the sweep cancels every live dictation
        // run, and the parallel tests hold live runs of their own.
        let registry = crate::post_process_runs::RunsRegistry::isolated_for_test();
        let run_id = registry.begin(
            None,
            crate::post_process_runs::RunRequestMeta {
                binding: "transcribe_with_post_process".to_string(),
                engine: crate::post_process_runs::PostProcessEngineKind::Cloud,
                provider_id: "openai".to_string(),
                model: "gpt-4o-mini".to_string(),
                prompt_id: Some("clean".to_string()),
                prompt_name: None,
                prompt_version: None,
                template_language: None,
                chars_in: 42,
            },
        );
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancelled_for_thread = Arc::clone(&cancelled);
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(10));
            cancelled_for_thread.store(true, Ordering::Release);
        });

        let processed = tauri::async_runtime::block_on(complete_unless_cancelled(
            future::pending::<Option<String>>(),
            || cancelled.load(Ordering::Acquire),
        ));

        // The stop pipeline's exact tail on this arm: conclude the run,
        // keep the raw transcript (processed is None).
        assert_eq!(processed, None);
        registry.cancel_live_dictation_runs();
        let record = registry.snapshot(run_id).unwrap();
        assert_eq!(
            record.outcome,
            Some(crate::post_process_runs::PostProcessOutcome::Failed {
                class: crate::llm_client::PostProcessFailureClass::Cancelled
            }),
            "the cancelled run records failed(cancelled)"
        );
    }

    #[test]
    fn leading_think_block_is_stripped() {
        assert_eq!(
            strip_think_block("<think>pondering...</think>Cleaned text."),
            "Cleaned text."
        );
        assert_eq!(
            strip_think_block("  \n<think>multi\nline</think>\n  Cleaned text."),
            "Cleaned text."
        );
    }

    #[test]
    fn content_without_think_block_is_unchanged() {
        assert_eq!(strip_think_block("Cleaned text."), "Cleaned text.");
        assert_eq!(
            strip_think_block("Mentions <think> mid-sentence."),
            "Mentions <think> mid-sentence."
        );
        // Unclosed block: leave untouched rather than guess
        assert_eq!(
            strip_think_block("<think>never closed"),
            "<think>never closed"
        );
    }

    #[test]
    fn live_overlay_uses_streaming_states_only_for_streaming_models() {
        assert!(should_use_streaming_overlay(OverlayStyle::Live, true));
        assert!(!should_use_streaming_overlay(OverlayStyle::Live, false));
        assert!(!should_use_streaming_overlay(OverlayStyle::Minimal, true));
        assert!(!should_use_streaming_overlay(OverlayStyle::None, true));
    }

    /// KB-014 pin: the preview wait only runs when the preview can render.
    /// The exhaustive overlay-style x toggle table - a None style with the
    /// toggle ON is the bug's exact configuration (show_final_preview_overlay
    /// no-ops, yet the 1.2 s delay still ran before every paste).
    #[test]
    fn kb014_preview_wait_runs_only_when_something_can_show() {
        assert!(preview_worth_waiting_for(OverlayStyle::Live, true));
        assert!(preview_worth_waiting_for(OverlayStyle::Minimal, true));
        // The bug: overlay off, preview toggle on - nothing to show, so no
        // delay.
        assert!(!preview_worth_waiting_for(OverlayStyle::None, true));
        // Toggle off: no preview step at all, in any style.
        assert!(!preview_worth_waiting_for(OverlayStyle::Live, false));
        assert!(!preview_worth_waiting_for(OverlayStyle::Minimal, false));
        assert!(!preview_worth_waiting_for(OverlayStyle::None, false));
    }

    /// KB-014 wiring pin: the stop pipeline's preview block must gate on
    /// `preview_worth_waiting_for` (the overlay-style-aware decision), not
    /// on `preview_before_paste` alone. The pipeline needs a full app a unit
    /// test cannot mount, so the call is pinned against this committed
    /// source - the same convention as the v1.6.0 companion wiring pin.
    #[test]
    fn kb014_stop_pipeline_gates_the_preview_wait_on_the_overlay_style() {
        let source = include_str!("actions.rs");
        let impl_at = source
            .find("impl ShortcutAction for TranscribeAction")
            .expect("the TranscribeAction impl");
        let stop_at = impl_at + source[impl_at..].find("fn stop(").expect("its stop fn");
        let end_at = stop_at
            + source[stop_at..]
                .find("\n// Cancel Action")
                .expect("the end of the impl");
        let stop_body = &source[stop_at..end_at];

        assert!(
            stop_body.contains("preview_worth_waiting_for("),
            "the preview wait must go through the overlay-style-aware gate"
        );
        // ...and the raw toggle-only condition that burned the full delay
        // with nothing to show is gone from the pipeline.
        assert!(
            !stop_body.contains("if get_settings(&ah).preview_before_paste {"),
            "the preview block must not gate on preview_before_paste alone"
        );
    }

    /// Fleet pass 2: the in-flight pipeline registry the Escape path's
    /// abort-all resolution reads. Registered at pipeline spawn, removed at
    /// FinishGuard drain; the lane view deliberately hides the keyboard's
    /// None key (that pipeline gates on the local generation the cancel
    /// path already bumps). Self-cleaning so it can live on the process
    /// static.
    #[test]
    fn in_flight_pipeline_registry_tracks_lanes_and_drains() {
        use super::{
            in_flight_lane_pipelines, register_in_flight_pipeline, unregister_in_flight_pipeline,
        };

        register_in_flight_pipeline(None);
        register_in_flight_pipeline(Some(7));
        register_in_flight_pipeline(Some(9));
        // Duplicate registration (the same lane twice) is one entry.
        register_in_flight_pipeline(Some(7));
        let mut lanes = in_flight_lane_pipelines();
        lanes.sort_unstable();
        assert_eq!(
            lanes,
            vec![7, 9],
            "lane keys only; the keyboard's None key is not an abort-all target"
        );

        // A lane's drain removes exactly its own entry.
        unregister_in_flight_pipeline(Some(7));
        assert_eq!(in_flight_lane_pipelines(), vec![9]);
        // Idempotent removal (its FinishGuard may fire again on a teardown
        // path that already released it).
        unregister_in_flight_pipeline(Some(7));
        assert_eq!(in_flight_lane_pipelines(), vec![9]);
        // The keyboard pipeline's drain removes its own key without
        // touching any lane's.
        unregister_in_flight_pipeline(None);
        assert_eq!(in_flight_lane_pipelines(), vec![9]);
        unregister_in_flight_pipeline(Some(9));
        assert!(in_flight_lane_pipelines().is_empty());
    }

    /// KB-293 (v1.6.6): the single-lane registry read the coordinator's
    /// retirement guard consumes (through lane_retirement_ready on the
    /// coordinator side). Truth table against the live registry: a lane
    /// reads in flight exactly while its own pipeline is registered, a
    /// neighboring lane's registration never reads as this lane's, and
    /// the keyboard's None key never matches. Lane ids here touch no id
    /// another test uses (the registry is a process static and tests run
    /// in parallel).
    #[test]
    fn kb293_lane_pipeline_in_flight_reads_the_live_registry() {
        use super::{
            lane_pipeline_in_flight, register_in_flight_pipeline, unregister_in_flight_pipeline,
        };

        const LANE: u64 = 4242;
        const NEIGHBOR: u64 = 4243;
        assert!(
            !lane_pipeline_in_flight(LANE),
            "an unregistered lane reads not-in-flight"
        );
        register_in_flight_pipeline(Some(LANE));
        assert!(
            lane_pipeline_in_flight(LANE),
            "the lane's own registration reads in flight"
        );
        // A neighboring lane's registration is not this lane's.
        register_in_flight_pipeline(Some(NEIGHBOR));
        assert!(lane_pipeline_in_flight(NEIGHBOR));
        // The drain removes exactly its own entry.
        unregister_in_flight_pipeline(Some(LANE));
        assert!(
            !lane_pipeline_in_flight(LANE),
            "the drain clears the lane's own entry"
        );
        assert!(lane_pipeline_in_flight(NEIGHBOR));
        unregister_in_flight_pipeline(Some(NEIGHBOR));
        // The keyboard's None key never reads as a lane pipeline.
        register_in_flight_pipeline(None);
        assert!(
            !lane_pipeline_in_flight(LANE),
            "the keyboard's None key is not a lane key"
        );
        unregister_in_flight_pipeline(None);
    }

    /// Fleet pass 2 wiring pin: the pipeline publishes itself as in flight
    /// BEFORE its FinishGuard exists (so every exit path removes it), and
    /// the guard releases exactly its own session key from BOTH the cancel
    /// want set and the registry.
    #[test]
    fn stop_pipeline_registers_in_flight_and_guard_releases_its_own_key() {
        let source = include_str!("actions.rs");
        let spawn_at = source
            .find(".name(\"stop-pipeline\"")
            .expect("the stop pipeline spawn");
        let guard_at = spawn_at
            + source[spawn_at..]
                .find("let _guard = FinishGuard")
                .expect("the guard");
        let register_at = spawn_at
            + source[spawn_at..]
                .find("register_in_flight_pipeline(session_lane);")
                .expect("the pipeline registers itself as in flight");
        assert!(
            register_at < guard_at,
            "the in-flight registration must precede the FinishGuard so every exit path drains it"
        );
        let guard_at = source
            .find("impl Drop for FinishGuard")
            .expect("the guard impl");
        let guard_end = guard_at
            + source[guard_at..]
                .find("\n    }\n}\n")
                .expect("the guard impl end");
        let guard_body = &source[guard_at..guard_end];
        assert!(
            guard_body.contains("unregister_cancel_shortcut(&self.0, self.2)"),
            "the guard releases exactly ITS session's cancel want: a global unregister killed Escape for every concurrently-live session"
        );
        assert!(
            guard_body.contains("unregister_in_flight_pipeline(self.2);"),
            "the guard leaves the in-flight registry on every exit path"
        );
    }

    /// KB-299 (v1.6.7): the stop pipeline body is panic-contained. The
    /// shipped wedge: a panic anywhere in the body (the settings store's
    /// plugin registration dying mid-session detonated get_settings'
    /// .expect inside set_tray_state) unwound the thread with the registry
    /// drained but the shared surfaces stranded - the "transcribing"
    /// overlay stuck on screen and no new recording from any source until
    /// force quit. Pin: the block_on rides inside catch_unwind, and the
    /// catch arm retires the shared surfaces so any future tail panic is a
    /// logged one-session defect, never a force-quit wedge.
    #[test]
    fn stop_pipeline_body_is_panic_contained() {
        let source = include_str!("actions.rs");
        let spawn_at = source
            .find(".name(\"stop-pipeline\"")
            .expect("the stop pipeline spawn");
        let catch_at = spawn_at
            + source[spawn_at..]
                .find("std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {")
                .expect("the pipeline body wrapped in catch_unwind");
        let block_on_at = catch_at
            + source[catch_at..]
                .find("tauri::async_runtime::block_on(async move {")
                .expect("block_on inside the catch");
        let arm_at = block_on_at
            + source[block_on_at..]
                .find("if let Err(panic) = pipeline {")
                .expect("the panic arm after the body");
        let arm_end = arm_at
            + source[arm_at..]
                .find("\n            })\n")
                .expect("the spawn close");
        let arm = &source[arm_at..arm_end];
        assert!(
            arm.contains("retire_session_surfaces(&ah_for_panic, false);"),
            "the panic arm must retire the shared surfaces: without it a tail panic leaves the overlay stuck until force quit"
        );
        // Mutation check hook: the guard-handled clone must exist BEFORE the
        // spawn so the catch arm can retire without borrowing the moved body.
        let clone_at = source[..spawn_at]
            .rfind("let ah_for_panic = ah.clone();")
            .expect("the panic-arm handle cloned before the spawn");
        assert!(
            clone_at < spawn_at,
            "the panic arm's AppHandle must be cloned before the thread takes ownership"
        );
    }

    /// Fleet pass 2: a failed start must tear down only what IT owns. The
    /// stream is cancelled only when this start claimed it (a failed
    /// non-owner start would otherwise cancel another session's live
    /// stream), the claim is handed back, and the tray/overlay revert only
    /// when no other session is live. Source pin: the start arm needs a
    /// full app a unit test cannot mount.
    #[test]
    fn failed_start_teardown_is_scoped_to_what_it_owns() {
        let source = include_str!("actions.rs");
        let impl_at = source
            .find("impl ShortcutAction for TranscribeAction")
            .expect("the TranscribeAction impl");
        let start_at = impl_at + source[impl_at..].find("fn start(").expect("its start fn");
        let start_body =
            &source[start_at..start_at + source[start_at..].find("fn stop(").expect("its stop fn")];
        let failed_at = start_body.find("} else {").expect("the failed-start arm");
        let failed = &start_body[failed_at..];
        let cancel_stream_at = failed
            .find("tm.cancel_stream();")
            .expect("the stream teardown");
        let claim_guard_at = failed
            .find("if let Some(owner) = claimed_owner {")
            .expect("the claim guard");
        assert!(
            claim_guard_at < cancel_stream_at,
            "a failed start may cancel the stream ONLY when it claimed the singleton: a non-owner's failure must not kill the owner's live stream"
        );
        assert!(
            failed[claim_guard_at..].contains("rm.clear_stream_owner_if(owner);"),
            "a failed claim is handed back, mirroring the early-return path"
        );
        let tray_at = failed
            .find("set_tray_state(app, TrayIconState::Idle);")
            .expect("the tray revert");
        let liveness_guard_at = failed
            .find("let other_session_live = rm.is_recording();")
            .expect("the other-session liveness guard");
        assert!(
            liveness_guard_at < tray_at,
            "the tray may revert to Idle only when no other session is live"
        );
        let hide_at = failed
            .rfind("utils::hide_recording_overlay_after_error(app);")
            .expect("the overlay hide");
        let hide_guard_at = failed[..hide_at]
            .rfind("if !other_session_live {")
            .expect("the liveness guard before the overlay hide");
        assert!(
            hide_guard_at < hide_at,
            "the overlay hide rides the same liveness guard: a concurrent session's overlay must survive this start's failure"
        );
    }

    /// v1.6.2 multi-phone review pin: EVERY stop-pipeline drain retires the
    /// shared surfaces (tray icon + overlay card) through the
    /// other-session liveness guard. The drains used to flip
    /// TrayIconState::Idle and hide the overlay unconditionally; with two
    /// phones dictating at once, the first pipeline to finish showed Idle
    /// and hid the card while the second phone was still recording (the
    /// overlay's show-generation guard only protects NEWER shows, not the
    /// still-live session whose show predates the pipeline). Pinned
    /// against this committed source (the pipeline needs live recorders),
    /// the same convention as the failed-start guard pin above: the
    /// helper's guard precedes its tray flip, and no drain site may flip
    /// the tray or hide the overlay directly.
    #[test]
    fn stop_pipeline_drains_retire_shared_surfaces_only_when_no_other_session_is_live() {
        let source = include_str!("actions.rs");
        // The helper reads the other-session truth before touching either
        // surface.
        let helper_at = source
            .find("fn retire_session_surfaces(")
            .expect("the retire helper");
        let helper = &source[helper_at
            ..helper_at
                + source[helper_at..]
                    .find("fn transcript_delivery(")
                    .expect("the helper's end")];
        let guard_at = helper
            .find(".is_some_and(|rm| rm.is_recording())")
            .expect("the other-session liveness guard");
        let tray_at = helper
            .find("set_tray_state(app, TrayIconState::Idle);")
            .expect("the tray flip");
        assert!(
            guard_at < tray_at,
            "the helper may retire the surfaces only when no other session is live"
        );
        // And no drain site bypasses the helper: the pipeline body holds no
        // direct Idle flip or overlay hide of its own. Scoped to
        // TranscribeAction::stop's own body (the trait declaration and the
        // failed-start arm inside `fn start` legitimately use the plain
        // calls with their own guard).
        let impl_at = source
            .find("impl ShortcutAction for TranscribeAction")
            .expect("the TranscribeAction impl");
        let stop_at = impl_at
            + source[impl_at..]
                .find("fn stop(&self")
                .expect("its stop fn");
        let stop_end = stop_at
            + source[stop_at..]
                .find("\n// Cancel Action")
                .expect("the end of the impl");
        let pipeline = &source[stop_at..stop_end];
        assert!(
            !pipeline.contains("TrayIconState::Idle"),
            "every drain routes its tray flip through retire_session_surfaces"
        );
        assert!(
            !pipeline.contains("utils::hide_recording_overlay"),
            "every drain routes its overlay hide through retire_session_surfaces"
        );
        // The drains are all there: every exit of the spawned pipeline
        // (cancel paths, empty audio, empty text, phone delivery, paste
        // tail, error tails) calls the helper exactly once. The helper's
        // own definition sits before `fn stop`, outside this slice.
        let calls = pipeline.matches("retire_session_surfaces(").count();
        assert!(
            calls >= 15,
            "every pipeline exit must retire the surfaces through the helper (found {calls})"
        );
    }

    /// The finalize-outcome x unload-timeout decision table: batch stays the
    /// fallback for every ordinary configuration and every state where the
    /// model is still resident; ONLY the Immediately configuration with the
    /// model actually evicted by the finalize returns the quiet empty
    /// result (the silent-tap toast fix).
    #[test]
    fn empty_finalize_decision_table() {
        use super::{empty_finalize_outcome, EmptyFinalizeOutcome};

        // Immediately + model evicted by the finalize: quiet empty.
        assert!(matches!(
            empty_finalize_outcome(true, false),
            EmptyFinalizeOutcome::QuietEmpty
        ));
        // Still Immediately-configured, but the model is resident (e.g. the
        // stream never ran and never unloaded): batch is safe and ordinary.
        assert!(matches!(
            empty_finalize_outcome(true, true),
            EmptyFinalizeOutcome::Batch
        ));
        // Any other unload configuration: always batch, model or not.
        assert!(matches!(
            empty_finalize_outcome(false, false),
            EmptyFinalizeOutcome::Batch
        ));
        assert!(matches!(
            empty_finalize_outcome(false, true),
            EmptyFinalizeOutcome::Batch
        ));
    }

    /// The assignable editing actions must exist in ACTION_MAP (so presses
    /// dispatch to them) and must NOT be transcribe bindings (so they never
    /// route into the recording coordinator or collide with the PTT trigger
    /// by sharing its lifecycle).
    #[test]
    fn editing_actions_are_mapped_and_not_recording_bindings() {
        use crate::actions::ACTION_MAP;

        assert!(ACTION_MAP.contains_key("delete_last_word"));
        assert!(ACTION_MAP.contains_key("undo"));
        assert!(ACTION_MAP.contains_key("cycle_post_process_prompt"));
        assert!(!crate::transcription_coordinator::is_transcribe_binding(
            "delete_last_word"
        ));
        assert!(!crate::transcription_coordinator::is_transcribe_binding(
            "undo"
        ));
        assert!(!crate::transcription_coordinator::is_transcribe_binding(
            "cycle_post_process_prompt"
        ));
    }

    /// Routing safety for the command-mode redesign: the command binding
    /// has NO entry in the action map (it is a during-dictation modifier
    /// routed to the coordinator's `send_command_modifier`, never a
    /// recording action), while the dictation bindings route only to
    /// dictation. This is the single table the ACTION_MAP is built from, so
    /// the property holds for every dispatch path (shortcut handler,
    /// coordinator effects): nothing can start a command capture recording.
    #[test]
    fn command_mode_binding_has_no_recording_action() {
        use super::transcribe_action_config;
        use crate::actions::ACTION_MAP;
        use crate::managers::audio::CaptureSource;

        assert_eq!(
            transcribe_action_config("transcribe"),
            Some((false, CaptureSource::Local))
        );
        assert_eq!(
            transcribe_action_config("transcribe_with_post_process"),
            Some((true, CaptureSource::Local))
        );
        // The companion trigger is the remote capture source: same shared
        // pipeline, audio from the phone.
        assert_eq!(
            transcribe_action_config("transcribe_companion"),
            Some((false, CaptureSource::Remote))
        );
        assert!(
            ACTION_MAP.contains_key("transcribe_companion"),
            "the companion binding must dispatch through the shared TranscribeAction"
        );
        assert_eq!(
            transcribe_action_config("transcribe_commands"),
            None,
            "command mode must never route to a recording action"
        );
        assert!(
            !ACTION_MAP.contains_key("transcribe_commands"),
            "the command binding dispatches through the coordinator's modifier path, not ACTION_MAP"
        );
        assert_eq!(transcribe_action_config("delete_last_word"), None);
        assert_eq!(transcribe_action_config("undo"), None);
        assert_eq!(transcribe_action_config("unknown"), None);
        // The cycle binding is an assignable action, never a recording one.
        assert_eq!(transcribe_action_config("cycle_post_process_prompt"), None);
    }

    /// v1.6.0 routing table: the exhaustive delivery decision for every
    /// (capture source, output target) pair. Only one combination sends to
    /// the phone; everything else - including a phone session that did not
    /// opt in - pastes on the Mac exactly as before.
    #[test]
    fn transcript_delivery_routes_only_companion_phone_sessions_to_the_phone() {
        use super::{transcript_delivery, TranscriptDelivery};
        use crate::companion::protocol::OutputTarget;
        use crate::managers::audio::CaptureSource;

        assert_eq!(
            transcript_delivery(CaptureSource::Remote, OutputTarget::Phone),
            TranscriptDelivery::PhoneSend,
            "the one phone-target combination"
        );
        assert_eq!(
            transcript_delivery(CaptureSource::Remote, OutputTarget::Pc),
            TranscriptDelivery::MacPaste,
            "a companion session without the phone preference keeps today's behavior"
        );
        assert_eq!(
            transcript_delivery(CaptureSource::Local, OutputTarget::Pc),
            TranscriptDelivery::MacPaste
        );
        assert_eq!(
            transcript_delivery(CaptureSource::Local, OutputTarget::Phone),
            TranscriptDelivery::MacPaste,
            "the phone preference is companion-only: keyboard sessions always paste on the Mac"
        );
    }

    /// v1.6.0 post-process resolution: the static binding value wins
    /// unchanged (the pp hotkey), a companion session's per-session pref
    /// runs the leg only with the master toggle on, and everything off
    /// means off. W1-L7: an in-session decision (None here) changes
    /// nothing - the legacy table applies verbatim.
    #[test]
    fn session_post_process_resolution_honors_the_pref_and_the_master_toggle() {
        use super::session_runs_post_process;
        use crate::managers::audio::CaptureSource;

        // The pp hotkey's static value is unaffected by the new machinery.
        assert!(session_runs_post_process(
            true,
            CaptureSource::Local,
            false,
            false,
            None
        ));
        assert!(!session_runs_post_process(
            false,
            CaptureSource::Local,
            true,
            true,
            None
        ));

        // A companion session's pref runs the leg with the master toggle on.
        assert!(session_runs_post_process(
            false,
            CaptureSource::Remote,
            true,
            true,
            None
        ));
        // Master toggle off: no transcript ships to any provider, even when
        // the phone asked (the same off promise the pp hotkey's
        // registration enforces).
        assert!(!session_runs_post_process(
            false,
            CaptureSource::Remote,
            true,
            false,
            None
        ));
        // Pref off: today's behavior, no leg.
        assert!(!session_runs_post_process(
            false,
            CaptureSource::Remote,
            false,
            true,
            None
        ));
    }

    /// W1-L7 mid-session switching: the coordinator's in-session decision
    /// overrides every legacy input, in both directions - an upgrade runs
    /// the leg for an otherwise-normal session, and a revert skips it for
    /// a session that would otherwise have post-processed (the pp hotkey's
    /// own start, a phone pp session, or a prior upgrade).
    #[test]
    fn session_post_process_override_wins_in_both_directions() {
        use super::session_runs_post_process;
        use crate::managers::audio::CaptureSource;

        // An upgrade: everything else off, the override alone runs the leg.
        assert!(session_runs_post_process(
            false,
            CaptureSource::Local,
            false,
            false,
            Some(true)
        ));
        assert!(session_runs_post_process(
            false,
            CaptureSource::Remote,
            false,
            false,
            Some(true)
        ));

        // A revert: static true, a phone pp session, master on - still off.
        assert!(!session_runs_post_process(
            true,
            CaptureSource::Local,
            false,
            true,
            Some(false)
        ));
        assert!(!session_runs_post_process(
            false,
            CaptureSource::Remote,
            true,
            true,
            Some(false)
        ));
    }

    /// v1.6.0 provenance pair: the history row records where the audio came
    /// from and where the transcript went, for every combination.
    #[test]
    fn history_provenance_pairs_source_with_destination() {
        use super::{history_provenance, transcript_delivery, TranscriptDelivery};
        use crate::companion::protocol::OutputTarget;
        use crate::managers::audio::CaptureSource;

        assert_eq!(
            history_provenance(CaptureSource::Local, TranscriptDelivery::MacPaste),
            ("local".to_string(), "mac".to_string())
        );
        assert_eq!(
            history_provenance(
                CaptureSource::Remote,
                transcript_delivery(CaptureSource::Remote, OutputTarget::Pc)
            ),
            ("companion".to_string(), "mac".to_string())
        );
        assert_eq!(
            history_provenance(
                CaptureSource::Remote,
                transcript_delivery(CaptureSource::Remote, OutputTarget::Phone)
            ),
            ("companion".to_string(), "phone".to_string())
        );
    }

    /// v1.6.0 wiring pin for the stop pipeline itself. The pipeline needs a
    /// full app (recorder, resident model, history dirs) a unit test
    /// cannot mount, and every pure helper above stays green if the
    /// pipeline simply stops CALLING them - so the two v1.6.0 companion
    /// branches are pinned against this committed source, the same
    /// technique companion/client_page.rs uses to pin the phone asset's
    /// tap handler. Deleting the phone-delivery branch, the zero-audio
    /// emit, the error-read hide, or the provenance-bearing history writes
    /// fails HERE even though every other test would stay green.
    #[test]
    fn stop_pipeline_keeps_the_v160_companion_wiring() {
        let source = include_str!("actions.rs");
        // Scope to TranscribeAction::stop's own body: the pure helpers
        // above live outside it, so a match here means the pipeline calls
        // the seam, not that the seam exists.
        let impl_at = source
            .find("impl ShortcutAction for TranscribeAction")
            .expect("the TranscribeAction impl");
        let stop_at = impl_at + source[impl_at..].find("fn stop(").expect("its stop fn");
        let end_at = stop_at
            + source[stop_at..]
                .find("\n// Cancel Action")
                .expect("the end of the impl");
        let stop_body = &source[stop_at..end_at];

        // The zero-audio emit exists, and its arm retires the surfaces
        // through the readable-notice path (the error-read delay, not the
        // plain 300 ms hide: a plain hide retires the card ~300 ms after
        // the notice landed on it - review finding: the notice was
        // effectively unreadable on the Mac). Multi-phone review: the
        // retirement now rides the shared retire_session_surfaces guard,
        // so the `true` argument IS the error-read choice.
        let emit_at = stop_body
            .find("NoticeCode::CompanionZeroAudio")
            .expect("the zero-audio emit in the empty-samples branch");
        let local_cleanup_at = stop_body
            .find("// Tear down any streaming worker")
            .expect("the local-empty cleanup that follows the remote arm");
        let zero_audio_arm = &stop_body[emit_at..local_cleanup_at];
        assert!(
            zero_audio_arm.contains("retire_session_surfaces(&ah, true)"),
            "the zero-audio notice must stay readable: the arm retires through the error-read delay, not the plain 300 ms hide"
        );

        // The phone-delivery branch: the transcript goes to the session's
        // own targeted lane (v1.6.2 W1-L2) and the outcome line records
        // the delivery.
        let phone_branch_at = stop_body
            .find("TranscriptDelivery::PhoneSend")
            .expect("the PhoneSend branch");
        let phone_arm = &stop_body[phone_branch_at..];
        assert!(
            phone_arm.contains("deliver_transcript_to_lane"),
            "the branch must deliver through the session's own targeted lane"
        );
        assert!(
            phone_arm.contains("\"sent-to-phone\""),
            "the outcome line must record the phone delivery"
        );

        // The history writes carry the provenance triple (source,
        // destination, device), and every companion write refreshes the
        // phones' recent lists (each its own).
        assert!(
            stop_body.contains("history_capture_source.clone()"),
            "the pipeline must pass the capture source into the history write"
        );
        assert!(
            stop_body.contains("history_destination.clone()"),
            "the pipeline must pass the delivery destination into the history write"
        );
        assert!(
            stop_body.contains("history_capture_device.clone()"),
            "the pipeline must pass the capture device into the history write (per-phone recents)"
        );
        assert!(
            stop_body.contains("broadcast_recent_history"),
            "a companion history write must refresh the phones' recent lists"
        );
    }

    /// The per-template tester: with a dead endpoint the run is recorded
    /// under the `prompt_test` binding marker (the Debug table's tag), the
    /// prompt id/version/language are stamped into the record, the outcome
    /// is the run's failure class, and the raw transcript comes back as
    /// `before` with no `after`. No history write is possible on this path:
    /// it runs without an app handle and shares nothing with the history
    /// pipeline.
    #[test]
    fn prompt_test_records_a_marker_run_and_returns_before_after_outcome() {
        use super::{run_prompt_test, PROMPT_TEST_BINDING};

        let mut settings = crate::settings::get_default_settings();
        // A cloud provider aimed at a port nothing listens on: the request
        // fails fast with a transport error (network class), deterministically.
        settings.post_process_provider_id = "custom".to_string();
        if let Some(provider) = settings
            .post_process_providers
            .iter_mut()
            .find(|p| p.id == "custom")
        {
            provider.base_url = "http://127.0.0.1:1/v1".to_string();
        }
        settings
            .post_process_models
            .insert("custom".to_string(), "test-model".to_string());

        let prompt = crate::settings::builtin_prompt_seeds()
            .into_iter()
            .find(|p| p.id == "english_casual")
            .unwrap();

        let outcome = tauri::async_runtime::block_on(run_prompt_test(
            None,
            &settings,
            &prompt,
            "hey um world",
        ));

        assert_eq!(outcome.before, "hey um world");
        assert_eq!(outcome.after, None, "a failed run never rewrites the text");
        assert!(
            outcome.outcome.starts_with("failed:"),
            "the transport failure is classified: {}",
            outcome.outcome
        );

        // The run is in the registry under the test marker, with the
        // template's id/version/language stamped (the WS3 fields). Looked
        // up by marker (tests share the process-wide registry).
        let record = crate::post_process_runs::runs()
            .latest(None)
            .into_iter()
            .find(|r| {
                r.binding == PROMPT_TEST_BINDING && r.prompt_id.as_deref() == Some("english_casual")
            })
            .expect("the test run is recorded under the prompt_test marker");
        assert_eq!(
            record.prompt_version,
            Some(crate::settings::BUILTIN_PROMPT_GENERATION.to_string())
        );
        assert_eq!(record.template_language.as_deref(), Some("en"));
    }

    /// The local engine under the tester without an app handle: there is
    /// no model manager to consult, so the run is recorded as an engine
    /// skip and the outcome token says so (the raw transcript is kept).
    #[test]
    fn prompt_test_local_engine_without_app_records_an_engine_skip() {
        use super::{run_prompt_test, PROMPT_TEST_BINDING};

        let mut settings = crate::settings::get_default_settings();
        settings.post_process_provider_id = crate::settings::LOCAL_LLM_PROVIDER_ID.to_string();

        let prompt = crate::settings::builtin_prompt_seeds().remove(0);

        let outcome = tauri::async_runtime::block_on(run_prompt_test(
            None,
            &settings,
            &prompt,
            "hello there",
        ));

        assert_eq!(outcome.before, "hello there");
        assert_eq!(outcome.after, None);
        assert_eq!(outcome.outcome, "skipped:engine_failed");
        assert!(
            crate::post_process_runs::runs()
                .latest(None)
                .into_iter()
                .any(|r| r.binding == PROMPT_TEST_BINDING
                    && r.prompt_id.as_deref() == Some("default_improve_transcriptions")),
            "the skip run is recorded under the prompt_test marker"
        );
    }

    /// W1-L6 studio batch validation: an empty batch refuses, a dangling
    /// template id names itself, an engine id that is not a configured
    /// provider names itself, and a fully valid batch (including a
    /// deliberate duplicate pair) passes.
    #[test]
    fn validate_studio_batch_refuses_empty_dangling_prompts_and_engines() {
        use super::{validate_studio_batch, StudioRunRequest, TestPromptError};

        let settings = crate::settings::get_default_settings();

        assert_eq!(
            validate_studio_batch(&settings, &[]),
            Err(TestPromptError::EmptyBatch),
            "an empty batch is refused before anything runs"
        );

        assert_eq!(
            validate_studio_batch(
                &settings,
                &[StudioRunRequest {
                    prompt_id: "no_such_prompt".to_string(),
                    provider_id: "custom".to_string(),
                }],
            ),
            Err(TestPromptError::PromptNotFound {
                id: "no_such_prompt".to_string()
            }),
            "a dangling template id refuses the whole batch"
        );

        assert_eq!(
            validate_studio_batch(
                &settings,
                &[StudioRunRequest {
                    prompt_id: "english_casual".to_string(),
                    provider_id: "no_such_engine".to_string(),
                }],
            ),
            Err(TestPromptError::EngineNotFound {
                id: "no_such_engine".to_string()
            }),
            "an engine id that is not a configured provider refuses the batch"
        );

        let valid = [
            StudioRunRequest {
                prompt_id: "english_casual".to_string(),
                provider_id: crate::settings::LOCAL_LLM_PROVIDER_ID.to_string(),
            },
            // A duplicate pair is allowed: re-runs are single-pair batches
            // and a deliberate repeat comparison is harmless.
            StudioRunRequest {
                prompt_id: "english_casual".to_string(),
                provider_id: crate::settings::LOCAL_LLM_PROVIDER_ID.to_string(),
            },
            StudioRunRequest {
                prompt_id: "english_casual".to_string(),
                provider_id: "custom".to_string(),
            },
        ];
        assert_eq!(validate_studio_batch(&settings, &valid), Ok(()));
    }

    /// W1-L6 engine override: with the ACTIVE provider set to local (which
    /// records an engine skip without an app handle) the same template run
    /// with a custom-engine override aimed at a dead endpoint records a
    /// network failure instead. The override routed the run; the active
    /// selection did not. The studio marker binds the record.
    #[test]
    fn studio_engine_override_routes_the_run_through_the_overridden_engine() {
        use super::{run_prompt_test_with_engine, STUDIO_BINDING};

        let mut settings = crate::settings::get_default_settings();
        settings.post_process_provider_id = crate::settings::LOCAL_LLM_PROVIDER_ID.to_string();
        // The override target: a cloud provider aimed at a port nothing
        // listens on, with a model configured so the run actually starts.
        if let Some(provider) = settings
            .post_process_providers
            .iter_mut()
            .find(|p| p.id == "custom")
        {
            provider.base_url = "http://127.0.0.1:1/v1".to_string();
        }
        settings
            .post_process_models
            .insert("custom".to_string(), "test-model".to_string());

        let prompt = crate::settings::builtin_prompt_seeds()
            .into_iter()
            .find(|p| p.id == "english_casual")
            .unwrap();

        // Sanity anchor: no override, the ACTIVE local engine records an
        // engine skip (no app handle in the unit-test path).
        let active = tauri::async_runtime::block_on(run_prompt_test_with_engine(
            None,
            &settings,
            &prompt,
            "hey um world",
            None,
        ));
        assert_eq!(active.outcome, "skipped:engine_failed");

        // The override: same settings, same prompt, pinned to custom. The
        // transport failure class proves the run reached the cloud path.
        let overridden = tauri::async_runtime::block_on(run_prompt_test_with_engine(
            None,
            &settings,
            &prompt,
            "hey um world",
            Some("custom"),
        ));
        assert_eq!(overridden.before, "hey um world");
        assert_eq!(overridden.after, None);
        assert!(
            overridden.outcome.starts_with("failed:"),
            "the overridden engine actually ran: {}",
            overridden.outcome
        );

        assert!(
            crate::post_process_runs::runs()
                .latest(None)
                .into_iter()
                .any(|r| r.binding == STUDIO_BINDING
                    && r.provider_id == "custom"
                    && r.prompt_id.as_deref() == Some("english_casual")),
            "the studio run is recorded under the prompt_studio marker with the overridden engine"
        );

        // An override naming an unknown provider refuses to run rather
        // than silently falling back to the active engine: no run record,
        // the bare pre-run skip token.
        let unknown = tauri::async_runtime::block_on(run_prompt_test_with_engine(
            None,
            &settings,
            &prompt,
            "hey um world",
            Some("no_such_engine"),
        ));
        assert_eq!(unknown.outcome, "skipped");
        assert_eq!(unknown.latency_ms, 0);
    }

    /// W1-L6 engine classification: the single-list macro pattern from
    /// companion/mod.rs's phone_visibility test. One invocation generates
    /// BOTH the exhaustive classification match (no wildcard arm, so a new
    /// provider family added to the defaults breaks compilation of this
    /// test until it consciously joins a group) AND the iterated id array,
    /// so the classified match and the runtime check cannot drift apart.
    /// The loop pins that `engine_kind_for_provider` agrees for every id,
    /// that every default-registry provider id is classified, and that an
    /// unregistered id classifies as cloud (the residual family).
    #[test]
    fn every_provider_id_has_a_deliberate_engine_classification() {
        use super::engine_kind_for_provider;
        use crate::post_process_runs::PostProcessEngineKind;

        macro_rules! engine_classification {
            (
                local [ $( $local:literal ),* $(,)? ]
                apple [ $( $apple:literal ),* $(,)? ]
                cloud [ $( $cloud:literal ),* $(,)? ]
            ) => {
                // A str match can never be exhaustive (rustc demands a
                // wildcard), so the generated classifier is an if-chain
                // terminated by unreachable: the drift guard is the loop
                // below plus the disjointness assert, not the match
                // exhaustiveness the enum-backed pattern gets for free.
                fn classified(id: &str) -> PostProcessEngineKind {
                    $( if id == $local { return PostProcessEngineKind::Local; } )*
                    $( if id == $apple { return PostProcessEngineKind::AppleIntelligence; } )*
                    $( if id == $cloud { return PostProcessEngineKind::Cloud; } )*
                    unreachable!("every classification list member is covered above")
                }
                fn every_id() -> Vec<&'static str> {
                    vec![ $( $local, )* $( $apple, )* $( $cloud, )* ]
                }
            };
        }

        // The sentinel ids are pinned to their literals before the list
        // uses them: this pin is what breaks first if a sentinel value
        // ever changes.
        assert_eq!(crate::settings::LOCAL_LLM_PROVIDER_ID, "local");
        assert_eq!(
            crate::settings::APPLE_INTELLIGENCE_PROVIDER_ID,
            "apple_intelligence"
        );

        engine_classification! {
            local [
                // The on-device swap engine ("local", the sentinel
                // LOCAL_LLM_PROVIDER_ID pins above).
                "local",
            ]
            apple [
                "apple_intelligence",
            ]
            cloud [
                // Every cloud provider the default registry carries, plus
                // the two shape probes: an unknown id and the empty id.
                "openai",
                "zai",
                "openrouter",
                "anthropic",
                "groq",
                "cerebras",
                "bedrock_mantle",
                "custom",
                "mystery_provider",
                "",
            ]
        }

        // Disjointness: an id joining two groups would make the first
        // group silently win, so refuse duplicates outright.
        let all_ids = every_id();
        assert_eq!(
            all_ids.len(),
            all_ids
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len(),
            "each id must sit in exactly one classification group"
        );

        for id in every_id() {
            assert_eq!(
                engine_kind_for_provider(id),
                classified(id),
                "engine classification for '{id}'"
            );
        }

        // The default registry is fully covered: no provider id ships
        // unclassified (which would silently mean cloud).
        let settings = crate::settings::get_default_settings();
        for provider in &settings.post_process_providers {
            assert!(
                every_id().contains(&provider.id.as_str()),
                "default provider '{}' must join the classification list",
                provider.id
            );
            assert_eq!(
                engine_kind_for_provider(&provider.id),
                classified(&provider.id),
                "default provider '{}' classifies correctly",
                provider.id
            );
        }
    }

    /// T28: provider routing. The local provider routes to the on-device
    /// engine; every API provider (including custom and openai, the off
    /// path) keeps today's llm_client behavior.
    #[test]
    fn provider_routing_separates_local_from_api_paths() {
        assert!(uses_local_engine(crate::settings::LOCAL_LLM_PROVIDER_ID));
        assert!(uses_local_engine("local"));
        assert!(!uses_local_engine("openai"));
        assert!(!uses_local_engine("custom"));
        assert!(!uses_local_engine("anthropic"));
        assert!(!uses_local_engine(
            crate::settings::APPLE_INTELLIGENCE_PROVIDER_ID
        ));
        assert!(!uses_local_engine(""));
    }

    /// T28: the local branch's availability decision. Not downloaded ->
    /// skip with download_missing (raw transcript, never blocks dictation,
    /// never auto-downloads); downloaded -> no skip, the engine runs.
    #[test]
    fn local_branch_skips_only_when_model_not_downloaded() {
        assert_eq!(
            local_engine_availability(false).map(|(r, _)| r),
            Some(crate::local_llm::SkipReason::DownloadMissing)
        );
        assert!(local_engine_availability(false).unwrap().1.is_some());
        assert_eq!(local_engine_availability(true), None);
    }

    /// KB-019: the gate's input is the SELECTED model's download state (the
    /// same resolution the swap runner loads), never the pinned model's.
    /// The scenario that was broken: a catalog model downloaded and
    /// selected, the pinned model deleted - the pinned state is
    /// not-downloaded, but post-processing must still run. The lookup
    /// itself is AppHandle-bound; this pins the decision chain the caller
    /// now assembles (selected_llm_model_id -> get_model_info ->
    /// local_engine_availability) over the pure halves.
    #[test]
    fn local_availability_follows_the_selected_model_not_the_pinned_one() {
        use crate::local_llm::manager::effective_llm_selection;

        let pinned = crate::local_llm::LOCAL_LLM_MODEL_ID;
        let catalog = "org/some-model/Q4_K_M.gguf";

        // Catalog model selected and known: the effective model is the
        // catalog one, so the pinned model's not-downloaded state must not
        // produce a skip.
        let effective = effective_llm_selection(catalog, true);
        assert_eq!(effective, catalog);
        assert_ne!(effective, pinned);
        assert_eq!(
            local_engine_availability(true),
            None,
            "the downloaded SELECTED model keeps post-processing alive"
        );

        // Deleting the pinned model while the catalog model is selected
        // changes neither the effective model nor availability.
        assert_eq!(effective_llm_selection(catalog, true), catalog);

        // The off path stays: nothing selected, pinned builtin deleted ->
        // skip with the download-missing reason.
        assert_eq!(effective_llm_selection("", false), pinned);
        assert_eq!(
            local_engine_availability(false).map(|(r, _)| r),
            Some(crate::local_llm::SkipReason::DownloadMissing)
        );
    }

    /// T28: the extracted schema is byte-identical to the literal the API
    /// path used before the extraction, so both engines answer to the
    /// exact same structured-output contract.
    #[test]
    fn post_process_schema_matches_the_api_literal_verbatim() {
        let expected = serde_json::json!({
            "type": "object",
            "properties": {
                (TRANSCRIPTION_FIELD): {
                    "type": "string",
                    "description": "The cleaned and processed transcription text"
                }
            },
            "required": [TRANSCRIPTION_FIELD],
            "additionalProperties": false
        });
        assert_eq!(post_process_output_schema(), expected);
        // And the grammar renderer accepts it (the local branch feeds its
        // serialization straight into json_schema_to_grammar).
        let rendered = llama_cpp_2::json_schema_to_grammar(&expected.to_string());
        assert!(rendered.is_ok(), "{:?}", rendered.err());
        assert!(rendered.unwrap().contains("transcription"));
    }

    /// The in-session command contract, applier half: a blank or
    /// unrecognized delta edits nothing, so a mis-held modifier with no
    /// recognizable speech leaves the live buffer untouched.
    #[test]
    fn blank_or_unrecognized_command_delta_edits_nothing() {
        let matrix = crate::audio_toolkit::command_matrix::default_compiled_matrix();
        let mut buffer = "hello world".to_string();
        crate::audio_toolkit::apply_command_delta_to_buffer(&mut buffer, "", &matrix);
        crate::audio_toolkit::apply_command_delta_to_buffer(&mut buffer, "   ", &matrix);
        crate::audio_toolkit::apply_command_delta_to_buffer(&mut buffer, "\n\t", &matrix);
        crate::audio_toolkit::apply_command_delta_to_buffer(
            &mut buffer,
            "um nothing here",
            &matrix,
        );
        assert_eq!(buffer, "hello world");
    }

    /// WS5: the dictation post-process path driven against a scripted
    /// cloud "engine" (a one-shot HTTP server) that answers an English
    /// transcript in Japanese: the shared validator's language-sanity rule
    /// rejects the output, the run records output_invalid, and None comes
    /// back so the raw transcript pastes. Driven through
    /// `post_process_with_prompt` (the engine path the dictation entry
    /// resolves its selected prompt into; the resolution wrapper needs a
    /// Wry app handle, the engine path takes Option).
    #[test]
    fn post_process_transcription_against_a_garbage_engine_falls_back_raw() {
        use crate::actions::post_process_with_prompt;

        // One canned 200 whose content is a Japanese "cleanup".
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let body = format!(
            "{{\"choices\":[{{\"message\":{{\"content\":\"こんにちは、これはテストです。\"}}}}]}}"
        );
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                use std::io::{Read, Write};
                let mut request = [0_u8; 8192];
                let _ = stream.read(&mut request);
                let _ = stream.write_all(response.as_bytes());
            }
        });

        let mut settings = crate::settings::get_default_settings();
        settings.post_process_provider_id = "custom".to_string();
        if let Some(provider) = settings
            .post_process_providers
            .iter_mut()
            .find(|p| p.id == "custom")
        {
            provider.base_url = format!("http://{address}/v1");
        }
        settings
            .post_process_models
            .insert("custom".to_string(), "test-model".to_string());
        let seed = crate::settings::builtin_prompt_seeds()
            .into_iter()
            .find(|p| p.id == "english_casual")
            .unwrap();
        settings.post_process_prompts = vec![seed.clone()];
        settings.post_process_selected_prompt_id = Some(seed.id.clone());

        let transcript = "hello um world this is a test transcript with words";
        let attempt = tauri::async_runtime::block_on(post_process_with_prompt(
            None,
            &settings,
            "transcribe_with_post_process",
            transcript,
            &seed,
            None,
            None,
            None,
        ));

        assert_eq!(
            attempt.text, None,
            "garbage output never replaces the transcript"
        );
        let summary = attempt.summary.expect("the run is recorded");
        assert_eq!(
            summary.outcome, "failed:output_invalid",
            "the script switch classifies output_invalid"
        );
        // Round 7: the validation failure's reason rides the run record
        // (the Debug table's fallback-reason surface), matching the
        // script-switch detail the shared validator reports.
        let record = crate::post_process_runs::runs()
            .latest(None)
            .into_iter()
            .find(|r| {
                r.binding == "transcribe_with_post_process"
                    && r.prompt_id.as_deref() == Some("english_casual")
            })
            .expect("the run is in the registry");
        assert_eq!(
            record.outcome_detail.as_deref(),
            Some("the output switched script from latin to kana"),
            "the cloud validation failure's cause surfaces in the record"
        );
    }

    /// Round 7's config-gap table, pinned exhaustively: every pre-run
    /// state that makes a REQUESTED post-process run fall back to raw
    /// names its cause (the fallback notice's detail), and a fully
    /// resolved request reads as runnable (None). These are the states
    /// that previously only debug!-logged while the operator pressed the
    /// post-process binding and saw nothing happen.
    #[test]
    fn post_process_request_gap_tables_every_config_fallback() {
        use crate::actions::post_process_request_gap;

        // Stock defaults: provider local, model the pinned builtin, but no
        // template selected - the default-selection trap.
        let mut settings = crate::settings::get_default_settings();
        assert_eq!(
            post_process_request_gap(&settings).as_deref(),
            Some("no prompt template is selected"),
            "enabled with no selection: the most common silent no-op"
        );

        // A dangling selection (the template was deleted).
        settings.post_process_selected_prompt_id = Some("deleted_long_ago".to_string());
        assert_eq!(
            post_process_request_gap(&settings).as_deref(),
            Some("the selected prompt template no longer exists")
        );

        // An empty prompt body on an otherwise valid selection.
        settings.post_process_selected_prompt_id = Some("english_casual".to_string());
        if let Some(prompt) = settings
            .post_process_prompts
            .iter_mut()
            .find(|p| p.id == "english_casual")
        {
            prompt.prompt = "   ".to_string();
        }
        assert_eq!(
            post_process_request_gap(&settings).as_deref(),
            Some("the selected prompt template is empty")
        );

        // No provider resolves the stored provider id.
        settings.post_process_provider_id = "ghost".to_string();
        assert_eq!(
            post_process_request_gap(&settings).as_deref(),
            Some("no post-process provider is selected")
        );

        // A resolvable provider with no model configured.
        settings.post_process_provider_id = "openai".to_string();
        settings
            .post_process_models
            .insert("openai".to_string(), String::new());
        assert_eq!(
            post_process_request_gap(&settings).as_deref(),
            Some("the 'openai' provider has no model configured")
        );

        // Fully resolved: runnable (the local default model is non-empty).
        settings.post_process_provider_id = "local".to_string();
        settings.post_process_prompts = crate::settings::builtin_prompt_seeds();
        settings.post_process_selected_prompt_id = Some("english_casual".to_string());
        assert_eq!(
            post_process_request_gap(&settings),
            None,
            "a resolved request must run"
        );
    }

    // ---- The pp: lifecycle with a mock cloud seam ----

    use super::{run_cloud_lifecycle, CloudCompletionSeam, PostProcessOutputMode};

    /// A scripted cloud seam: each `send` pops the next canned result. The
    /// recorded calls let tests pin which attempt shape ran (structured vs
    /// legacy) and how many attempts fired.
    struct MockCloud {
        results: Vec<super::CloudSendResult>,
        calls: std::sync::Mutex<Vec<bool>>, // true = carried a schema
    }

    impl MockCloud {
        fn new(results: Vec<super::CloudSendResult>) -> Self {
            Self {
                results,
                calls: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    /// A canned success carrying content and transport retries.
    fn cloud_ok(content: &str, transport_retries: u32) -> super::CloudSendResult {
        Ok(crate::llm_client::PostProcessCompletion {
            content: Some(content.to_string()),
            transport_retries,
            prompt_tokens: 0,
        })
    }

    /// A canned structured failure.
    fn cloud_err(
        class: crate::llm_client::PostProcessFailureClass,
        detail: &str,
    ) -> super::CloudSendResult {
        Err(crate::llm_client::PostProcessError::new(
            class,
            detail.to_string(),
        ))
    }

    impl CloudCompletionSeam for MockCloud {
        fn send(
            &mut self,
            _user_content: String,
            _system_prompt: Option<String>,
            json_schema: Option<serde_json::Value>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = super::CloudSendResult> + Send + '_>>
        {
            self.calls.lock().unwrap().push(json_schema.is_some());
            let result = self.results.pop().expect("no scripted response left");
            Box::pin(async move { result })
        }
    }

    fn begin_cloud_run() -> u64 {
        crate::post_process_runs::runs().begin(
            None,
            crate::post_process_runs::RunRequestMeta {
                binding: "transcribe_with_post_process".to_string(),
                engine: crate::post_process_runs::PostProcessEngineKind::Cloud,
                provider_id: "openai".to_string(),
                model: "gpt-4o-mini".to_string(),
                prompt_id: Some("clean".to_string()),
                prompt_name: Some("Clean up".to_string()),
                prompt_version: None,
                template_language: None,
                chars_in: 42,
            },
        )
    }

    /// One happy cloud run produces the full requested -> engine ->
    /// generation -> outcome line sequence with matching run ids, and the
    /// validated text is returned.
    #[test]
    fn cloud_lifecycle_emits_the_full_phase_sequence() {
        let run_id = begin_cloud_run();
        let mut seam = MockCloud::new(vec![cloud_ok("{\"transcription\":\"Hello, world.\"}", 0)]);
        let notices: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        let text = tauri::async_runtime::block_on(run_cloud_lifecycle(
            None,
            &mut seam,
            run_id,
            "um hello world",
            Some("clean it".to_string()),
            true,
            "clean: um hello world".to_string(),
            None,
            None,
            |code, _detail| notices.lock().unwrap().push(code.as_str().to_string()),
        ));
        assert_eq!(text.as_deref(), Some("Hello, world."));

        let record = crate::post_process_runs::runs().snapshot(run_id).unwrap();
        assert_eq!(
            record
                .log_lines
                .iter()
                .map(|l| l.split("phase=").nth(1).unwrap().split(' ').next().unwrap())
                .collect::<Vec<_>>(),
            vec!["requested", "engine", "generation", "outcome"],
            "phases in order: {:?}",
            record.log_lines
        );
        assert!(record
            .log_lines
            .iter()
            .all(|l| l.starts_with(&format!("pp: run={run_id} "))));
        assert_eq!(
            record.outcome,
            Some(crate::post_process_runs::PostProcessOutcome::Applied)
        );
        assert_eq!(record.chars_out, Some(13));
        // One structured attempt, no retry.
        assert_eq!(*seam.calls.lock().unwrap(), vec![true]);
        assert!(notices.lock().unwrap().is_empty(), "no notice on success");
    }

    /// Round 7's no-op guard end to end on the cloud path: an engine that
    /// answers with the transcript VERBATIM still validates (same text,
    /// same script, same length), but the run records `unchanged` with the
    /// no-op fallback reason, the text still returns (the pasted bytes are
    /// identical either way), and the unchanged notice fires through the
    /// same channel the failure notices use.
    #[test]
    fn verbatim_echo_cloud_run_records_unchanged_and_notices() {
        let run_id = begin_cloud_run();
        let transcript = "um hello world this is a test transcript with words";
        // Structured mode: the echo rides the transcription field verbatim.
        let echo = format!("{{\"transcription\":\"{transcript}\"}}");
        let mut seam = MockCloud::new(vec![cloud_ok(&echo, 0)]);
        let notices: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        let text = tauri::async_runtime::block_on(run_cloud_lifecycle(
            None,
            &mut seam,
            run_id,
            transcript,
            Some("clean it".to_string()),
            true,
            format!("clean: {transcript}"),
            None,
            None,
            |code, _detail| notices.lock().unwrap().push(code.as_str().to_string()),
        ));
        assert_eq!(
            text.as_deref(),
            Some(transcript),
            "an unchanged output still pastes (identical bytes to the raw)"
        );

        let record = crate::post_process_runs::runs().snapshot(run_id).unwrap();
        assert_eq!(
            record.outcome,
            Some(crate::post_process_runs::PostProcessOutcome::Unchanged),
            "a verbatim echo is never `applied`"
        );
        assert_eq!(
            record.outcome_detail.as_deref(),
            Some(crate::post_process_runs::NO_OP_OUTPUT_DETAIL)
        );
        assert_eq!(
            record.chars_out,
            Some(transcript.chars().count() as u64),
            "the echo's output is the transcript itself"
        );
        // The run meta fixture carries chars_in=42, so the ratio here is
        // output/input against that fixture, not 1.0; the
        // finish_applied-distinguishes test pins the true 1.0 case.
        assert!(record.changed_ratio.is_some());
        assert_eq!(
            notices.lock().unwrap().as_slice(),
            ["post_process_unchanged"],
            "the unchanged notice fires once, at info level, not a failure"
        );
    }

    /// A cloud 401 (structured rejected, legacy retry also rejected with
    /// 401) classifies as failed(auth) and returns None: the raw
    /// transcript is what gets pasted. The retry count totals the
    /// structured-to-legacy fallback (1) plus any transport retries (0:
    /// auth never earns one).
    #[test]
    fn cloud_401_is_failed_auth_and_raw_transcript() {
        let run_id = begin_cloud_run();
        // The seam pops from the END: legacy attempt first, structured second.
        let mut seam = MockCloud::new(vec![
            cloud_err(
                crate::llm_client::PostProcessFailureClass::Auth,
                "API request failed with status 401: unauthorized",
            ),
            cloud_err(
                crate::llm_client::PostProcessFailureClass::Auth,
                "API request failed with status 401: unauthorized",
            ),
        ]);
        let notices: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        let text = tauri::async_runtime::block_on(run_cloud_lifecycle(
            None,
            &mut seam,
            run_id,
            "hello world",
            Some("clean it".to_string()),
            true,
            "clean: hello world".to_string(),
            None,
            None,
            |code, _detail| notices.lock().unwrap().push(code.as_str().to_string()),
        ));
        assert_eq!(text, None, "the raw transcript is used, never model text");

        let record = crate::post_process_runs::runs().snapshot(run_id).unwrap();
        assert_eq!(
            record.outcome,
            Some(crate::post_process_runs::PostProcessOutcome::Failed {
                class: crate::llm_client::PostProcessFailureClass::Auth
            })
        );
        // Round 7: the cloud failure's cause rides the record too (the
        // Debug table's fallback-reason surface), not just the notice.
        assert_eq!(
            record.outcome_detail.as_deref(),
            Some("API request failed with status 401: unauthorized")
        );
        // The structured failure counted as one retry before legacy; the
        // auth class earned zero transport retries on either attempt.
        assert_eq!(record.phases_generation.retries, Some(1));
        assert_eq!(*seam.calls.lock().unwrap(), vec![true, false]);
        assert_eq!(
            notices.lock().unwrap().as_slice(),
            ["post_process_cloud_failed"],
            "cloud failures reach the notice channel"
        );
    }

    /// Transport retries ride the pp: generation phase on SUCCESS too: a
    /// request that needed one bounded network retry before answering
    /// reports retries=1 in the record, and the text still pastes.
    #[test]
    fn transport_retries_ride_the_generation_phase_on_success() {
        let run_id = begin_cloud_run();
        let mut seam = MockCloud::new(vec![cloud_ok("{\"transcription\":\"Hello, world.\"}", 1)]);
        let text = tauri::async_runtime::block_on(run_cloud_lifecycle(
            None,
            &mut seam,
            run_id,
            "um hello world",
            Some("clean it".to_string()),
            true,
            "clean: um hello world".to_string(),
            None,
            None,
            |_code, _detail| {},
        ));
        assert_eq!(text.as_deref(), Some("Hello, world."));
        let record = crate::post_process_runs::runs().snapshot(run_id).unwrap();
        assert_eq!(
            record.phases_generation.retries,
            Some(1),
            "the transport retry is visible in the generation phase"
        );
        assert_eq!(
            record.outcome,
            Some(crate::post_process_runs::PostProcessOutcome::Applied)
        );
    }

    /// A cancellation mid-request never falls back to the legacy attempt:
    /// exactly one call (the structured one), the run concludes
    /// failed(cancelled), and the raw transcript is used.
    #[test]
    fn cancelled_cloud_run_never_falls_back_and_concludes_cancelled() {
        let run_id = begin_cloud_run();
        let mut seam = MockCloud::new(vec![cloud_err(
            crate::llm_client::PostProcessFailureClass::Cancelled,
            "the dictation was cancelled before the retry ran",
        )
        .map_err(|e| e.with_retries(0))]);
        let text = tauri::async_runtime::block_on(run_cloud_lifecycle(
            None,
            &mut seam,
            run_id,
            "hello world",
            Some("clean it".to_string()),
            true,
            "clean: hello world".to_string(),
            None,
            None,
            |_code, _detail| {},
        ));
        assert_eq!(text, None, "a cancelled run pastes the raw transcript");
        assert_eq!(
            *seam.calls.lock().unwrap(),
            vec![true],
            "no legacy attempt after a cancellation"
        );
        let record = crate::post_process_runs::runs().snapshot(run_id).unwrap();
        assert_eq!(
            record.outcome,
            Some(crate::post_process_runs::PostProcessOutcome::Failed {
                class: crate::llm_client::PostProcessFailureClass::Cancelled
            })
        );
    }

    /// The never-lose-the-transcript rule, cloud half: a structured
    /// response whose JSON cannot be parsed (or is missing the field) used
    /// to paste the raw model content; now it fails validation, classifies
    /// output_invalid, notifies, and returns None.
    #[test]
    fn unparseable_cloud_output_never_replaces_the_transcript() {
        for bad in [
            "not json at all",
            "{\"wrong\": \"shape\"}",
            "{\"transcription\": \"\"}",
        ] {
            let run_id = begin_cloud_run();
            let mut seam = MockCloud::new(vec![cloud_ok(bad, 0)]);
            let notices: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
            let text = tauri::async_runtime::block_on(run_cloud_lifecycle(
                None,
                &mut seam,
                run_id,
                "hello world this is a longer transcript",
                Some("clean it".to_string()),
                true,
                "clean: hello world this is a longer transcript".to_string(),
                None,
                None,
                |code, _detail| notices.lock().unwrap().push(code.as_str().to_string()),
            ));
            assert_eq!(text, None, "raw model content must not paste: {bad}");
            let record = crate::post_process_runs::runs().snapshot(run_id).unwrap();
            assert_eq!(
                record.outcome,
                Some(crate::post_process_runs::PostProcessOutcome::Failed {
                    class: crate::llm_client::PostProcessFailureClass::OutputInvalid
                }),
                "bad output: {bad}"
            );
            assert_eq!(
                notices.lock().unwrap().as_slice(),
                ["post_process_output_invalid"],
                "the fallback is visible: {bad}"
            );
        }
    }

    /// The shared validator, local-half parity: the same function the
    /// cloud paths use also guards the local engine's structured output
    /// and the free-text engines, with the skip vocabulary the local toasts
    /// key off (engine_failed / length_guard).
    #[test]
    fn shared_validator_covers_both_output_modes() {
        use super::validate_post_process_output;
        use crate::local_llm::SkipReason;

        // Structured: happy path extracts and strips.
        assert_eq!(
            validate_post_process_output(
                "hello world",
                "{\"transcription\":\"Hello, world.\"}",
                PostProcessOutputMode::StructuredJson,
                None,
                None,
            )
            .unwrap(),
            "Hello, world."
        );
        // Structured: unparseable and field-missing fold to engine_failed.
        for bad in ["nope", "{}"] {
            let failure = validate_post_process_output(
                "hello world",
                bad,
                PostProcessOutputMode::StructuredJson,
                None,
                None,
            )
            .unwrap_err();
            assert_eq!(failure.skip_reason, SkipReason::EngineFailed, "bad: {bad}");
        }
        // Fidelity collapse (either mode) is length_guard.
        let long = "word ".repeat(40);
        let failure = validate_post_process_output(
            long.trim(),
            "{\"transcription\":\"gone\"}",
            PostProcessOutputMode::StructuredJson,
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(failure.skip_reason, SkipReason::LengthGuard);
        let failure = validate_post_process_output(
            long.trim(),
            "gone",
            PostProcessOutputMode::FreeText,
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(failure.skip_reason, SkipReason::LengthGuard);
        // Free text: happy path passes through stripped.
        assert_eq!(
            validate_post_process_output(
                "hello world",
                "Hello, world.",
                PostProcessOutputMode::FreeText,
                None,
                None,
            )
            .unwrap(),
            "Hello, world."
        );
        // Empty free text never validates.
        let failure = validate_post_process_output(
            "hello world",
            "  ",
            PostProcessOutputMode::FreeText,
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(failure.skip_reason, SkipReason::EngineFailed);
    }

    /// The Prompt Enhancer exemption from the length-collapse guard: its
    /// core use case condenses a rambling >= 20-unit dictation into a
    /// tight structured prompt below 40% of the original length, which the
    /// cleanup-shaped collapse guard would reject (raw-transcript
    /// fallback + a failure notice). The enhancer template id validates;
    /// the same output under a cleanup template id (and the no-template
    /// legacy callers) still trips the guard, and the enhancer keeps the
    /// empty and expansion guards.
    #[test]
    fn prompt_enhancer_output_is_exempt_from_the_collapse_guard_only() {
        use super::validate_post_process_output;
        use crate::local_llm::SkipReason;

        let rambling = "um so basically I want you to write a thing that
            summarizes my notes and, uh, also sends them somewhere maybe
            email or slack I do not care also it should be short and, like,
            use bullets or whatever"
            .replace('\n', " ");
        // A tight restructure far below 40% of the input's units.
        let structured_prompt =
            "Goal: summarize notes and deliver them. Constraints: short, bullets.";
        let structured_json = format!("{{\"transcription\":\"{structured_prompt}\"}}");

        // The enhancer template id accepts the condensed restructure.
        assert_eq!(
            validate_post_process_output(
                &rambling,
                &structured_json,
                PostProcessOutputMode::StructuredJson,
                None,
                Some(crate::settings::PROMPT_ENHANCER_TEMPLATE_ID),
            )
            .unwrap(),
            structured_prompt
        );
        // Free-text engines too.
        assert_eq!(
            validate_post_process_output(
                &rambling,
                structured_prompt,
                PostProcessOutputMode::FreeText,
                None,
                Some(crate::settings::PROMPT_ENHANCER_TEMPLATE_ID),
            )
            .unwrap(),
            structured_prompt
        );

        // The same collapse under a cleanup template id still fails.
        let failure = validate_post_process_output(
            &rambling,
            &structured_json,
            PostProcessOutputMode::StructuredJson,
            None,
            Some("german"),
        )
        .unwrap_err();
        assert_eq!(failure.skip_reason, SkipReason::LengthGuard);
        // And with no template id at all (the legacy caller shape).
        let failure = validate_post_process_output(
            &rambling,
            &structured_json,
            PostProcessOutputMode::StructuredJson,
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(failure.skip_reason, SkipReason::LengthGuard);

        // The exemption is scoped to the collapse guard: an empty output
        // still never validates, and a runaway expansion still trips.
        let failure = validate_post_process_output(
            &rambling,
            "  ",
            PostProcessOutputMode::FreeText,
            None,
            Some(crate::settings::PROMPT_ENHANCER_TEMPLATE_ID),
        )
        .unwrap_err();
        assert_eq!(failure.skip_reason, SkipReason::EngineFailed);
        // The expansion ceiling is 10x the input's units.
        let expanded = format!("{{\"transcription\":\"{}\"}}", "padded filler ".repeat(300));
        let failure = validate_post_process_output(
            &rambling,
            &expanded,
            PostProcessOutputMode::StructuredJson,
            None,
            Some(crate::settings::PROMPT_ENHANCER_TEMPLATE_ID),
        )
        .unwrap_err();
        assert_eq!(failure.skip_reason, SkipReason::LengthGuard);
    }

    /// KB-109: the history retry's post-process leg resolves its
    /// provider/model/prompt from the entry's RECORDED summary first.
    /// Recorded values always win (the retry never re-ships the stored
    /// transcript to a different engine than the recorded one); only
    /// fields the entry never recorded fall back to the current settings.
    #[test]
    fn retry_post_process_resolution_prefers_the_recorded_summary() {
        use super::{resolve_retry_post_process_target, RetryPostProcessTarget};
        use crate::settings::get_default_settings;

        let mut settings = get_default_settings();
        let active_provider = settings
            .active_post_process_provider()
            .expect("defaults carry an active provider")
            .id
            .clone();
        let active_model = settings
            .post_process_models
            .get(&active_provider)
            .cloned()
            .unwrap_or_default();
        settings.post_process_selected_prompt_id = Some("english_casual".to_string());

        // A fully recorded entry: every field survives untouched, even
        // though the settings now point somewhere else entirely.
        let recorded = RetryPostProcessTarget {
            provider_id: Some("anthropic".to_string()),
            model: Some("claude-3-haiku".to_string()),
            prompt_id: Some("german".to_string()),
        };
        assert_eq!(
            resolve_retry_post_process_target(&recorded, &settings),
            recorded,
            "recorded provider, model, and prompt win over the current settings"
        );

        // A pre-cycle entry (nothing recorded): everything falls back to
        // the current settings - the active provider, that provider's
        // configured model, and the selected template.
        let fallback =
            resolve_retry_post_process_target(&RetryPostProcessTarget::default(), &settings);
        assert_eq!(
            fallback.provider_id.as_deref(),
            Some(active_provider.as_str())
        );
        assert_eq!(fallback.model.as_deref(), Some(active_model.as_str()));
        assert_eq!(fallback.prompt_id.as_deref(), Some("english_casual"));

        // A partially recorded entry resolves per FIELD: the recorded
        // provider and prompt stand, but the model it never recorded falls
        // back to the RECORDED provider's configured model (not the active
        // provider's).
        settings
            .post_process_models
            .insert("anthropic".to_string(), "claude-3-opus".to_string());
        let partial = resolve_retry_post_process_target(
            &RetryPostProcessTarget {
                provider_id: Some("anthropic".to_string()),
                model: None,
                prompt_id: Some("german".to_string()),
            },
            &settings,
        );
        assert_eq!(partial.provider_id.as_deref(), Some("anthropic"));
        assert_eq!(partial.model.as_deref(), Some("claude-3-opus"));
        assert_eq!(partial.prompt_id.as_deref(), Some("german"));

        // Blank recordings (empty strings read back from nullable columns)
        // count as absent: the settings fallback applies.
        let blank = resolve_retry_post_process_target(
            &RetryPostProcessTarget {
                provider_id: Some("   ".to_string()),
                model: Some(String::new()),
                prompt_id: Some(String::new()),
            },
            &settings,
        );
        assert_eq!(
            blank,
            resolve_retry_post_process_target(&RetryPostProcessTarget::default(), &settings),
            "blank recorded values behave exactly like absent ones"
        );
    }
}
