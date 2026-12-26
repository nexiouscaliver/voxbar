use super::model_capabilities::{
    CapabilityProbe, CapabilityProber, Compatibility, GgufHeaderProber,
};
use crate::settings::{get_settings, write_settings};
use anyhow::Result;
use flate2::read::GzDecoder;
use hf_hub::api::tokio::{ApiBuilder, CancellationToken, Progress};
use hf_hub::{Cache, Repo, RepoType};
use log::{debug, error, info, warn};
use serde::{Deserialize, Serialize};
use specta::Type;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tar::Archive;
use tauri::{AppHandle, Emitter, Manager};

mod download;
mod hf_add;

pub use hf_add::{resolve_hf_repo, resolve_llm_hf_repo, HfModelError, HfModelResolution};

use download::{HttpDownloadOutcome, DOWNLOAD_STALL_TIMEOUT};

#[derive(Debug, Clone, Serialize, Deserialize, Type)]
pub enum EngineType {
    /// Any GGML/GGUF model loaded through transcribe-cpp (Whisper, Parakeet,
    /// Voxtral, Qwen3-ASR, Nemotron, …). The architecture is auto-detected from
    /// the file, so this one variant covers the whole transcribe-cpp family.
    TranscribeCpp,
    Parakeet,
    Moonshine,
    MoonshineStreaming,
    SenseVoice,
    GigaAM,
    Canary,
    Cohere,
    /// The local post-process LLM (Qwen3-0.6B GGUF). Loaded only by the
    /// local post-process engine's worker process, never an ASR engine:
    /// every ASR path (load dispatch, fallback list, model pickers) refuses
    /// or filters it. Registered in the ModelManager so the download,
    /// delete, and status lifecycle is shared with voice models.
    LocalLlm,
}

/// Where a model comes from and how Handy obtains it - the routing discriminant
/// for downloading and on-disk resolution.
#[derive(Debug, Clone, Serialize, Deserialize, Type)]
pub enum ModelSource {
    /// Direct HTTP download from a URL (current blob.handy.computer hosting).
    Url {
        url: String,
        /// Expected SHA-256 for integrity verification; `None` skips it.
        sha256: Option<String>,
    },
    /// A file inside a Hugging Face Hub repo, fetched via hf-hub into the shared
    /// HF cache (so other tools reuse it). The file within the repo is
    /// [`ModelInfo::filename`].
    HuggingFace { repo_id: String, revision: String },
    /// Already present on disk - a user-provided custom model, or one discovered
    /// in a shared cache. Nothing to download.
    Local,
}

#[derive(Debug, Clone, Serialize, Deserialize, Type)]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    pub filename: String,
    pub source: ModelSource,
    pub size_mb: u64,
    pub is_downloaded: bool,
    pub is_downloading: bool,
    pub partial_size: u64,
    pub is_directory: bool,
    pub engine_type: EngineType,
    pub accuracy_score: f32,        // 0.0 to 1.0, higher is more accurate
    pub speed_score: f32,           // 0.0 to 1.0, higher is faster
    pub supports_translation: bool, // Whether the model supports translating to English
    pub is_recommended: bool,       // Whether this is the recommended model for new users
    pub supported_languages: Vec<String>, // Languages this model can transcribe
    pub supports_language_selection: bool, // Whether the user can explicitly pick a language
    pub is_custom: bool,            // Whether this is a user-provided custom model
    pub supports_streaming: bool, // Whether this model supports live streaming preview (transcribe-cpp)
    pub supports_language_detection: bool, // Whether the model can auto-detect language (gates the "Auto" option)
}

const CHINESE_LANGUAGE_CODE: &str = "zh";

fn recognition_language(language: &str) -> &str {
    match language {
        "zh-Hans" | "zh-Hant" => CHINESE_LANGUAGE_CODE,
        other => other,
    }
}

/// A tag's primary language subtag, with any BCP-47 region/script suffix
/// dropped (`en-US` → `en`, `zh-Hant` → `zh`).
fn base_language(language: &str) -> &str {
    language.split(&['-', '_'][..]).next().unwrap_or(language)
}

/// The stable user intent used to compare language codes across model
/// families. Norwegian Bokmål (`nb`) maps to Norwegian (`no`), while Nynorsk
/// (`nn`) remains distinct; Filipino (`fil`) maps to Tagalog (`tl`). This is
/// only for matching: callers must return/pass the model's original code.
pub(crate) fn canonical_language_code(language: &str) -> &str {
    match base_language(language) {
        "nb" => "no",
        "fil" => "tl",
        base => base,
    }
}

pub(crate) fn canonicalize_supported_languages(languages: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut canonical = Vec::with_capacity(languages.len());

    for language in languages {
        let language = recognition_language(&language).to_string();
        if seen.insert(language.clone()) {
            canonical.push(language);
        }
    }

    canonical
}

/// One downloadable quantization of a model. Mirrors a `files[]` entry in
/// `catalog.json`, so it deserializes straight from the catalog.
#[derive(Debug, Clone, Deserialize)]
pub struct QuantFile {
    pub filename: String,
    pub quant: String,
    pub size_bytes: u64,
    /// Content sha256 - the trust anchor for downloads from any source (HF or
    /// mirror). `None` only for catalogs predating the field.
    #[serde(default)]
    pub sha256: Option<String>,
}

/// The built-in local post-process LLM descriptor (spec 6.1): the one
/// pinned non-catalog model, registered at startup. Pure so the shape is
/// unit-testable (T23) without an app handle.
pub(crate) fn local_llm_model_info() -> ModelInfo {
    // The Qwen3 card claims "100+ languages and dialects". The list below
    // is inert metadata (the LocalLlm engine type is filtered out of every
    // ASR consumer), so it names the major languages from the card family
    // rather than embedding all 100+.
    let languages: Vec<String> = [
        "en", "zh", "de", "es", "ru", "ko", "fr", "ja", "pt", "it", "ar", "hi", "id", "vi", "tr",
        "pl", "nl", "th", "he", "uk", "el", "cs", "ro", "sv", "da", "fi", "no", "hu",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    ModelInfo {
        id: crate::local_llm::LOCAL_LLM_MODEL_ID.to_string(),
        name: "Qwen3 0.6B (post-process)".to_string(),
        description: "Local on-device post-process engine. Not a transcription model.".to_string(),
        filename: "Qwen3-0.6B-Q8_0.gguf".to_string(),
        source: ModelSource::HuggingFace {
            repo_id: "Qwen/Qwen3-0.6B-GGUF".to_string(),
            revision: crate::local_llm::LOCAL_LLM_MODEL_REVISION.to_string(),
        },
        size_mb: crate::local_llm::LOCAL_LLM_MODEL_SIZE_MB,
        is_downloaded: false,
        is_downloading: false,
        partial_size: 0,
        is_directory: false,
        engine_type: EngineType::LocalLlm,
        accuracy_score: 0.0,
        speed_score: 0.0,
        supports_translation: false,
        is_recommended: false,
        supported_languages: languages,
        supports_language_selection: false,
        is_custom: false,
        supports_streaming: false,
        supports_language_detection: false,
    }
}

/// Pick the default quant among `files`: the one whose `quant` matches
/// `default_quant`, else the first file. The single source of the "which file do
/// we surface" rule - shared by [`ModelDescriptor::default_file`] and the
/// catalog's id construction so the two can never drift.
pub(crate) fn default_quant_file<'a>(
    files: &'a [QuantFile],
    default_quant: Option<&str>,
) -> Option<&'a QuantFile> {
    files
        .iter()
        .find(|f| Some(f.quant.as_str()) == default_quant)
        .or_else(|| files.first())
}

/// Live, on-disk status - the half of [`ModelInfo`] that isn't part of the
/// static spec. Kept separate so a descriptor stays purely descriptive and
/// status can be recomputed without rebuilding it.
#[derive(Debug, Clone, Default)]
pub struct DiskStatus {
    pub is_downloaded: bool,
    pub is_downloading: bool,
    pub partial_size: u64,
}

/// The spec of a bundled catalog model: everything in `catalog.json` normalised
/// into one shape, rendered into the frontend-facing [`ModelInfo`] via
/// [`ModelDescriptor::to_model_info`] by combining it with a [`DiskStatus`].
/// (The catalog is the only producer that routes through this; the legacy table
/// and on-disk scans build `ModelInfo` directly.)
#[derive(Debug, Clone)]
pub struct ModelDescriptor {
    pub id: String,
    pub source: ModelSource,
    pub name: String,
    pub description: String,
    pub engine_type: EngineType,
    pub caps: CapabilityProbe,
    pub files: Vec<QuantFile>,
    pub default_quant: Option<String>,
    pub speed_score: f32,
    pub accuracy_score: f32,
    /// Editorial sort priority across the whole catalog (lower = higher). Drives
    /// list ordering; independent of `recommended`.
    pub recommended_rank: Option<u32>,
    /// Whether this is part of the small curated set shown to new users in
    /// onboarding (and badged "Recommended"). A model can be ranked for ordering
    /// without being in this set.
    pub recommended: bool,
}

impl ModelDescriptor {
    /// The quant we surface for download/size: the declared default, else the
    /// first file.
    fn default_file(&self) -> Option<&QuantFile> {
        default_quant_file(&self.files, self.default_quant.as_deref())
    }

    /// Render the frontend-facing [`ModelInfo`] by combining this spec with live
    /// disk `status`.
    pub fn to_model_info(&self, status: &DiskStatus) -> ModelInfo {
        self.render_model_info(self.default_file(), status)
    }

    /// [`ModelInfo`] for one specific quant `file` of this catalog model - how
    /// alternate-quant files found on disk surface with full catalog metadata
    /// instead of as anonymous customs. The default quant keeps the plain
    /// catalog name; any other quant appends it ("Name (Q4_K_M)") so two
    /// quants of one model stay tellable apart, and only the default carries
    /// the Recommended badge. Identity stays `"{repo_id}/{filename}"`, so the
    /// default quant renders identically to the seeded entry.
    pub fn to_model_info_for_file(&self, file: &QuantFile, status: &DiskStatus) -> ModelInfo {
        self.render_model_info(Some(file), status)
    }

    fn render_model_info(&self, file: Option<&QuantFile>, status: &DiskStatus) -> ModelInfo {
        let is_default = match (file, self.default_file()) {
            (Some(f), Some(d)) => f.filename == d.filename,
            _ => true,
        };
        let id = match (&self.source, file) {
            (ModelSource::HuggingFace { repo_id, .. }, Some(f)) => {
                format!("{}/{}", repo_id, f.filename)
            }
            _ => self.id.clone(),
        };
        let name = if is_default {
            self.name.clone()
        } else {
            format!(
                "{} ({})",
                self.name,
                file.map(|f| f.quant.as_str()).unwrap_or("")
            )
        };
        let languages =
            canonicalize_supported_languages(self.caps.languages.clone().unwrap_or_default());
        ModelInfo {
            id,
            name,
            description: self.description.clone(),
            filename: file.map(|f| f.filename.clone()).unwrap_or_default(),
            source: self.source.clone(),
            size_mb: file.map(|f| f.size_bytes / (1024 * 1024)).unwrap_or(0),
            is_downloaded: status.is_downloaded,
            is_downloading: status.is_downloading,
            partial_size: status.partial_size,
            is_directory: false,
            engine_type: self.engine_type.clone(),
            accuracy_score: self.accuracy_score,
            speed_score: self.speed_score,
            supports_translation: self.caps.supports_translation.unwrap_or(false),
            is_recommended: self.recommended && is_default,
            supports_language_selection: languages.len() > 1,
            supported_languages: languages,
            // Catalog models are always HF-sourced downloads, never user-dropped
            // custom files (those bypass the descriptor and set this directly).
            is_custom: false,
            supports_streaming: self.caps.supports_streaming.unwrap_or(false),
            supports_language_detection: self.caps.supports_language_detect.unwrap_or(false),
        }
    }
}

/// Resolve the user's persisted language *intent* (`"auto"` or a language code)
/// into the language a given model will actually use.
///
/// The canonical coercion used on every transcription path: computed at the
/// point of use and **never written back** to settings, so the user's last
/// explicit intent survives switching to an incompatible model and back.
///
/// Matching is base-aware ([`base_language`]) and returns the model's own
/// *concrete* code, so a bare intent (`en`) resolves to the exact string the
/// engine's prompt table expects (`en-US`) for models that advertise full
/// BCP-47 locales.
pub fn effective_language(
    intent: &str,
    supported_languages: &[String],
    supports_language_detection: bool,
) -> String {
    if supported_languages.is_empty() {
        return intent.to_string();
    }

    if intent != "auto" {
        // Prefer the same base code before considering an equivalence alias. If
        // a future model advertises both `no` and `nb`, an explicit `nb` intent
        // must select `nb`, regardless of capability-list order.
        let exact_base_match = supported_languages
            .iter()
            .find(|language| base_language(language) == base_language(intent));
        let equivalent_match = || {
            supported_languages.iter().find(|language| {
                canonical_language_code(language) == canonical_language_code(intent)
            })
        };

        if let Some(code) = exact_base_match.or_else(equivalent_match) {
            return code.clone();
        }
    }

    if supports_language_detection {
        return "auto".to_string();
    }

    // Model can't auto-detect and the intent isn't usable: fall back to a
    // concrete language (prefer English) so we never hand the engine "auto".
    if let Some(en) = supported_languages
        .iter()
        .find(|language| base_language(language) == "en")
    {
        return en.clone();
    }
    recognition_language(&supported_languages[0]).to_string()
}

/// The model for mixed Hindi and English speech. The Meetings page picks it
/// with the Hinglish language, so the id must match MeetingOptions.tsx.
pub const HINGLISH_MODEL_ID: &str = "hinglish-apex";

#[derive(Debug, Clone, Serialize, Deserialize, Type)]
pub struct DownloadProgress {
    pub model_id: String,
    pub downloaded: u64,
    pub total: u64,
    pub percentage: f64,
}

/// Whether `info` belongs on an ASR surface. Every LocalLlm entry (the
/// pinned builtin, the catalog seed, user-added post-process repos) is NOT
/// an ASR model: pickers, the tray, fallback lists, and auto-select must
/// never see one. Pure, so the filter itself is unit-testable.
pub(crate) fn is_asr_model(info: &ModelInfo) -> bool {
    !matches!(info.engine_type, EngineType::LocalLlm)
}

/// Return the active HF cache followed by the pre-v0.9.6 cache for portable
/// upgrades. Downloads still use `Cache::from_env()` and therefore only write
/// to the active portable cache.
fn hf_caches() -> Vec<Cache> {
    let current = Cache::from_env();
    let mut caches = vec![current.clone()];

    if crate::portable::is_portable() {
        let legacy = crate::portable::previous_hf_home()
            .map(|home| Cache::new(home.join("hub")))
            .unwrap_or_default();
        if legacy.path() != current.path() {
            caches.push(legacy);
        }
    }

    caches
}

fn hf_cached_path(repo_id: &str, revision: &str, filename: &str) -> Option<PathBuf> {
    hf_cached_path_in(&hf_caches(), repo_id, revision, filename)
}

/// The hf-hub Cache objects to consult for `engine`, in lookup order. Voice
/// models read the shared caches ([`hf_caches`]); LocalLlm models read the
/// dedicated `app_data/llm-models` cache FIRST and then fall back to the
/// shared caches - the grandfather pattern, so the pinned Qwen3-0.6B that
/// predates the dedicated cache (and any LLM GGUF another tool pulled into
/// the shared cache) keeps resolving. Downloads only ever write the first
/// entry ([`Self::download_cache_dir_for`]).
fn caches_for_engine(engine: &EngineType, llm_cache: &Cache) -> Vec<Cache> {
    if matches!(engine, EngineType::LocalLlm) {
        let mut caches = vec![Cache::new(llm_cache.path().to_path_buf())];
        caches.extend(hf_caches());
        caches
    } else {
        hf_caches()
    }
}

/// Resolve a Hugging Face model file in the supplied caches, if already present.
///
/// hf-hub resolves purely through `refs/<revision>`. Pinned downloads write
/// `refs/<commit-sha>`, but caches populated before pinning - or by other
/// tools, which download via `main` - only have `refs/main`, so lookup falls
/// back to it. Grandfathered `main` copies may predate the pin; per policy a
/// working local model is never invalidated by routine catalog regeneration.
fn hf_cached_path_in(
    caches: &[Cache],
    repo_id: &str,
    revision: &str,
    filename: &str,
) -> Option<PathBuf> {
    let get = |rev: &str| {
        caches.iter().find_map(|cache| {
            cache
                .repo(Repo::with_revision(
                    repo_id.to_string(),
                    RepoType::Model,
                    rev.to_string(),
                ))
                .get(filename)
        })
    };
    get(revision).or_else(|| (revision != "main").then(|| get("main")).flatten())
}

/// Friendly name advertised by GGUF metadata, if present. Empty strings are not
/// useful display names, so callers can keep their filename/repo fallback.
fn probed_display_name(probe: &CapabilityProbe) -> Option<String> {
    probe
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
}

/// Capability fields for a locally-discovered on-disk model, derived from its
/// GGUF header probe. Anything without readable GGUF metadata - a legacy `.bin`
/// file, or a header that simply omits a key - collapses to "no advertised
/// capability"; transcribe-cpp still reconciles the real values at load time.
/// Shared by both local discovery paths (custom models dir + HF cache) so they
/// surface capabilities identically.
struct LocalCaps {
    supports_streaming: bool,
    supports_translation: bool,
    supports_language_selection: bool,
    supports_language_detection: bool,
    supported_languages: Vec<String>,
}

fn local_caps(probe: &CapabilityProbe) -> LocalCaps {
    let languages = canonicalize_supported_languages(probe.languages.clone().unwrap_or_default());
    LocalCaps {
        supports_streaming: probe.supports_streaming.unwrap_or(false),
        supports_translation: probe.supports_translation.unwrap_or(false),
        // Only offer a language picker when there's more than one to choose.
        supports_language_selection: languages.len() > 1,
        supports_language_detection: probe.supports_language_detect.unwrap_or(false),
        supported_languages: languages,
    }
}

/// Bridges hf-hub's async download progress to Handy's `model-download-progress`
/// event. hf-hub clones the reporter, so shared state lives behind an `Arc`.
#[derive(Clone)]
struct HfDownloadProgress {
    app_handle: AppHandle,
    model_id: String,
    state: Arc<Mutex<HfProgressState>>,
}

struct HfProgressState {
    total: u64,
    downloaded: u64,
    last_emit: Instant,
    /// Every callback (even throttled-out ones) bumps this; the stall watchdog
    /// reads it. Starts at construction so a hang before the first byte -
    /// e.g. a wedged metadata/resolve request - also counts as a stall.
    last_activity: Instant,
}

impl HfDownloadProgress {
    fn new(app_handle: AppHandle, model_id: String) -> Self {
        Self {
            app_handle,
            model_id,
            state: Arc::new(Mutex::new(HfProgressState {
                total: 0,
                downloaded: 0,
                last_emit: Instant::now(),
                last_activity: Instant::now(),
            })),
        }
    }

    /// Instant of the most recent sign of life from the transfer.
    fn last_activity(&self) -> Instant {
        self.state.lock().unwrap().last_activity
    }

    fn emit(&self, downloaded: u64, total: u64) {
        let percentage = if total > 0 {
            (downloaded as f64 / total as f64) * 100.0
        } else {
            0.0
        };
        let _ = self.app_handle.emit(
            "model-download-progress",
            &DownloadProgress {
                model_id: self.model_id.clone(),
                downloaded,
                total,
                percentage,
            },
        );
    }
}

impl Progress for HfDownloadProgress {
    async fn init(&mut self, size: usize, _filename: &str) {
        {
            let mut st = self.state.lock().unwrap();
            st.total = size as u64;
            st.downloaded = 0;
            st.last_emit = Instant::now();
            st.last_activity = Instant::now();
        }
        self.emit(0, size as u64);
    }

    async fn update(&mut self, size: usize) {
        let (downloaded, total, emit) = {
            let mut st = self.state.lock().unwrap();
            st.downloaded = st.downloaded.saturating_add(size as u64);
            let now = Instant::now();
            st.last_activity = now;
            // Throttle to ~10 updates/sec, but always emit the final byte.
            let emit = now.duration_since(st.last_emit) >= Duration::from_millis(100)
                || (st.total > 0 && st.downloaded >= st.total);
            if emit {
                st.last_emit = now;
            }
            (st.downloaded, st.total, emit)
        };
        if emit {
            self.emit(downloaded, total);
        }
    }

    async fn finish(&mut self) {
        let total = {
            let st = self.state.lock().unwrap();
            st.total.max(st.downloaded)
        };
        self.emit(total, total);
    }
}

/// RAII guard that clears the `is_rescanning` single-flight flag on drop, so the
/// slot is released on every exit path (including early returns and `?`).
struct RescanGuard {
    flag: Arc<AtomicBool>,
}

impl Drop for RescanGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
    }
}

/// RAII guard that cleans up download state (`is_downloading` flag and cancel flag)
/// when dropped, unless explicitly disarmed. This ensures consistent cleanup on
/// every error path without requiring manual cleanup at each `?` or `return Err`.
///
/// KB-047: the guard removes ONLY ITS OWN token (identity compared through
/// the Arc). The old unconditional remove let any guard drop - including a
/// superseded or aborted transfer unwinding late - yank the token of a
/// DIFFERENT live download for the same model id, silently disarming
/// cancel_download for it.
struct DownloadCleanup<'a> {
    available_models: &'a Mutex<HashMap<String, ModelInfo>>,
    cancel_flags: &'a Arc<Mutex<HashMap<String, Arc<CancellationToken>>>>,
    model_id: String,
    /// The token THIS transfer registered; drop removes the map entry only
    /// while it is still this one (KB-047).
    token: Arc<CancellationToken>,
    disarmed: bool,
}

impl<'a> Drop for DownloadCleanup<'a> {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        {
            let mut models = self.available_models.lock().unwrap();
            if let Some(model) = models.get_mut(self.model_id.as_str()) {
                model.is_downloading = false;
            }
        }
        let mut flags = self.cancel_flags.lock().unwrap();
        ModelManager::remove_token_if_owner(&mut flags, &self.model_id, &self.token);
    }
}

pub struct ModelManager {
    app_handle: AppHandle,
    models_dir: PathBuf,
    /// Root of the dedicated HF-style cache for post-process LLM GGUFs
    /// (`app_data/llm-models`). Lookup falls back to the shared HF caches so
    /// the grandfathered pinned Qwen3-0.6B keeps resolving.
    llm_models_dir: PathBuf,
    available_models: Mutex<HashMap<String, ModelInfo>>,
    cancel_flags: Arc<Mutex<HashMap<String, Arc<CancellationToken>>>>,
    extracting_models: Arc<Mutex<HashSet<String>>>,
    /// Single-flight guard for [`Self::rescan_local_models`] so concurrent
    /// refresh requests coalesce instead of scanning the disk in parallel.
    is_rescanning: Arc<AtomicBool>,
}

impl ModelManager {
    pub fn new(app_handle: &AppHandle) -> Result<Self> {
        // Create models directory in app data
        let app_data_dir = crate::portable::app_data_dir(app_handle)
            .map_err(|e| anyhow::anyhow!("Failed to get app data dir: {}", e))?;
        let models_dir = app_data_dir.join("models");
        // Post-process LLM GGUFs download into their own HF-style cache root
        // so multi-GB LLM blobs never interleave with the ASR cache. Created
        // lazily by the first download; lookups on a missing dir just miss.
        let llm_models_dir = app_data_dir.join("llm-models");

        if !models_dir.exists() {
            fs::create_dir_all(&models_dir)?;
        }

        let mut available_models = HashMap::new();

        // Whisper supported languages (99 languages from tokenizer)
        let whisper_languages: Vec<String> = vec![
            "en", "zh", "de", "es", "ru", "ko", "fr", "ja", "pt", "tr", "pl", "ca", "nl", "ar",
            "sv", "it", "id", "hi", "fi", "vi", "he", "uk", "el", "ms", "cs", "ro", "da", "hu",
            "ta", "no", "th", "ur", "hr", "bg", "lt", "la", "mi", "ml", "cy", "sk", "te", "fa",
            "lv", "bn", "sr", "az", "sl", "kn", "et", "mk", "br", "eu", "is", "hy", "ne", "mn",
            "bs", "kk", "sq", "sw", "gl", "mr", "pa", "si", "km", "sn", "yo", "so", "af", "oc",
            "ka", "be", "tg", "sd", "gu", "am", "yi", "lo", "uz", "fo", "ht", "ps", "tk", "nn",
            "mt", "sa", "lb", "my", "bo", "tl", "mg", "as", "tt", "haw", "ln", "ha", "ba", "jw",
            "su", "yue",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        available_models.insert(
            "small".to_string(),
            ModelInfo {
                id: "small".to_string(),
                name: "Whisper Small".to_string(),
                description: "Fast and fairly accurate.".to_string(),
                filename: "ggml-small.bin".to_string(),
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/ggml-small.bin".to_string(),
                    sha256: Some(
                        "1be3a9b2063867b937e64e2ec7483364a79917e157fa98c5d94b5c1fffea987b"
                            .to_string(),
                    ),
                },
                size_mb: 465,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                is_directory: false,
                engine_type: EngineType::TranscribeCpp,
                accuracy_score: 0.60,
                speed_score: 0.85,
                supports_translation: true,
                is_recommended: false,
                supported_languages: whisper_languages.clone(),
                supports_language_selection: true,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: true,
            },
        );

        // Add downloadable models
        available_models.insert(
            "medium".to_string(),
            ModelInfo {
                id: "medium".to_string(),
                name: "Whisper Medium".to_string(),
                description: "Good accuracy, medium speed".to_string(),
                filename: "whisper-medium-q4_1.bin".to_string(),
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/whisper-medium-q4_1.bin".to_string(),
                    sha256: Some(
                        "79283fc1f9fe12ca3248543fbd54b73292164d8df5a16e095e2bceeaaabddf57"
                            .to_string(),
                    ),
                },
                size_mb: 469,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                is_directory: false,
                engine_type: EngineType::TranscribeCpp,
                accuracy_score: 0.75,
                speed_score: 0.60,
                supports_translation: true,
                is_recommended: false,
                supported_languages: whisper_languages.clone(),
                supports_language_selection: true,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: true,
            },
        );

        available_models.insert(
            "turbo".to_string(),
            ModelInfo {
                id: "turbo".to_string(),
                name: "Whisper Turbo".to_string(),
                description: "Balanced accuracy and speed.".to_string(),
                filename: "ggml-large-v3-turbo.bin".to_string(),
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/ggml-large-v3-turbo.bin".to_string(),
                    sha256: Some(
                        "1fc70f774d38eb169993ac391eea357ef47c88757ef72ee5943879b7e8e2bc69"
                            .to_string(),
                    ),
                },
                size_mb: 1549,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                is_directory: false,
                engine_type: EngineType::TranscribeCpp,
                accuracy_score: 0.80,
                speed_score: 0.40,
                supports_translation: false, // Turbo doesn't support translation
                is_recommended: false,
                supported_languages: whisper_languages.clone(),
                supports_language_selection: true,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: true,
            },
        );

        available_models.insert(
            "large".to_string(),
            ModelInfo {
                id: "large".to_string(),
                name: "Whisper Large".to_string(),
                description: "Good accuracy, but slow.".to_string(),
                filename: "ggml-large-v3-q5_0.bin".to_string(),
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/ggml-large-v3-q5_0.bin".to_string(),
                    sha256: Some(
                        "d75795ecff3f83b5faa89d1900604ad8c780abd5739fae406de19f23ecd98ad1"
                            .to_string(),
                    ),
                },
                size_mb: 1031,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                is_directory: false,
                engine_type: EngineType::TranscribeCpp,
                accuracy_score: 0.85,
                speed_score: 0.30,
                supports_translation: true,
                is_recommended: false,
                supported_languages: whisper_languages.clone(),
                supports_language_selection: true,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: true,
            },
        );

        available_models.insert(
            "breeze-asr".to_string(),
            ModelInfo {
                id: "breeze-asr".to_string(),
                name: "Breeze ASR".to_string(),
                description: "Optimized for Taiwanese Mandarin. Code-switching support."
                    .to_string(),
                filename: "breeze-asr-q5_k.bin".to_string(),
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/breeze-asr-q5_k.bin".to_string(),
                    sha256: Some(
                        "8efbf0ce8a3f50fe332b7617da787fb81354b358c288b008d3bdef8359df64c6"
                            .to_string(),
                    ),
                },
                size_mb: 1030,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                is_directory: false,
                engine_type: EngineType::TranscribeCpp,
                accuracy_score: 0.85,
                speed_score: 0.35,
                supports_translation: false,
                is_recommended: false,
                supported_languages: whisper_languages,
                supports_language_selection: true,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: true,
            },
        );

        // Hindi and English in one conversation, written the way people type
        // it: "kal ka meeting postpone kar do". No catalog model does this;
        // they write Hindi script and often respell the English in it. A
        // community conversion of Oriserve/Whisper-Hindi2Hinglish-Apex
        // (Apache-2.0), pinned by revision and hash.
        available_models.insert(
            HINGLISH_MODEL_ID.to_string(),
            ModelInfo {
                id: HINGLISH_MODEL_ID.to_string(),
                name: "Hinglish Apex".to_string(),
                description: "Hindi and English mixed together, written in Hinglish.".to_string(),
                filename: "ggml-apex-hinglish-q8_0.bin".to_string(),
                source: ModelSource::Url {
                    url: "https://huggingface.co/Marquestra/Whisper-Hindi2Hinglish-Apex-GGML/resolve/d1de3ff618856e5675c47d3158ca820506fb4d9e/ggml-apex-hinglish-q8_0.bin".to_string(),
                    sha256: Some(
                        "bef6d9d571e9e7bd3cd2ebba8b2d5c9cc4731e210d6750ae6a9c621a87e60d4c"
                            .to_string(),
                    ),
                },
                size_mb: 834,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                is_directory: false,
                engine_type: EngineType::TranscribeCpp,
                accuracy_score: 0.86,
                speed_score: 0.40,
                supports_translation: false,
                is_recommended: false,
                // Trained to hear both languages under the English tag. Asked
                // for "hi" it breaks down, so English is all it may offer.
                supported_languages: vec!["en".to_string()],
                supports_language_selection: false,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: false,
            },
        );

        // Add NVIDIA Parakeet models (directory-based)
        available_models.insert(
            "parakeet-tdt-0.6b-v2".to_string(),
            ModelInfo {
                id: "parakeet-tdt-0.6b-v2".to_string(),
                name: "Parakeet V2".to_string(),
                description: "English only. The best model for English speakers.".to_string(),
                filename: "parakeet-tdt-0.6b-v2-int8".to_string(), // Directory name
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/parakeet-v2-int8.tar.gz".to_string(),
                    sha256: Some(
                        "ac9b9429984dd565b25097337a887bb7f0f8ac393573661c651f0e7d31563991"
                            .to_string(),
                    ),
                },
                size_mb: 451,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                is_directory: true,
                engine_type: EngineType::Parakeet,
                accuracy_score: 0.85,
                speed_score: 0.85,
                supports_translation: false,
                is_recommended: false,
                supported_languages: vec!["en".to_string()],
                supports_language_selection: false,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: true,
            },
        );

        // Parakeet V3 supported languages (25 EU languages + Russian/Ukrainian):
        // bg, hr, cs, da, nl, en, et, fi, fr, de, el, hu, it, lv, lt, mt, pl, pt, ro, sk, sl, es, sv, ru, uk
        let parakeet_v3_languages: Vec<String> = vec![
            "bg", "hr", "cs", "da", "nl", "en", "et", "fi", "fr", "de", "el", "hu", "it", "lv",
            "lt", "mt", "pl", "pt", "ro", "sk", "sl", "es", "sv", "ru", "uk",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        available_models.insert(
            "parakeet-tdt-0.6b-v3".to_string(),
            ModelInfo {
                id: "parakeet-tdt-0.6b-v3".to_string(),
                name: "Parakeet V3".to_string(),
                description: "Fast and accurate. Supports 25 European languages.".to_string(),
                filename: "parakeet-tdt-0.6b-v3-int8".to_string(), // Directory name
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/parakeet-v3-int8.tar.gz".to_string(),
                    sha256: Some(
                        "43d37191602727524a7d8c6da0eef11c4ba24320f5b4730f1a2497befc2efa77"
                            .to_string(),
                    ),
                },
                size_mb: 456,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                is_directory: true,
                engine_type: EngineType::Parakeet,
                accuracy_score: 0.80,
                speed_score: 0.85,
                supports_translation: false,
                is_recommended: true,
                supported_languages: parakeet_v3_languages,
                supports_language_selection: false,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: true,
            },
        );

        available_models.insert(
            "moonshine-base".to_string(),
            ModelInfo {
                id: "moonshine-base".to_string(),
                name: "Moonshine Base".to_string(),
                description: "Very fast, English only. Handles accents well.".to_string(),
                filename: "moonshine-base".to_string(),
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/moonshine-base.tar.gz".to_string(),
                    sha256: Some(
                        "04bf6ab012cfceebd4ac7cf88c1b31d027bbdd3cd704649b692e2e935236b7e8"
                            .to_string(),
                    ),
                },
                size_mb: 55,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                is_directory: true,
                engine_type: EngineType::Moonshine,
                accuracy_score: 0.70,
                speed_score: 0.90,
                supports_translation: false,
                is_recommended: false,
                supported_languages: vec!["en".to_string()],
                supports_language_selection: false,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: true,
            },
        );

        available_models.insert(
            "moonshine-tiny-streaming-en".to_string(),
            ModelInfo {
                id: "moonshine-tiny-streaming-en".to_string(),
                name: "Moonshine V2 Tiny".to_string(),
                description: "Ultra-fast, English only".to_string(),
                filename: "moonshine-tiny-streaming-en".to_string(),
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/moonshine-tiny-streaming-en.tar.gz"
                        .to_string(),
                    sha256: Some(
                        "465addcfca9e86117415677dfdc98b21edc53537210333a3ecdb58509a80abaf"
                            .to_string(),
                    ),
                },
                size_mb: 31,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                is_directory: true,
                engine_type: EngineType::MoonshineStreaming,
                accuracy_score: 0.55,
                speed_score: 0.95,
                supports_translation: false,
                is_recommended: false,
                supported_languages: vec!["en".to_string()],
                supports_language_selection: false,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: true,
            },
        );

        available_models.insert(
            "moonshine-small-streaming-en".to_string(),
            ModelInfo {
                id: "moonshine-small-streaming-en".to_string(),
                name: "Moonshine V2 Small".to_string(),
                description: "Fast, English only. Good balance of speed and accuracy.".to_string(),
                filename: "moonshine-small-streaming-en".to_string(),
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/moonshine-small-streaming-en.tar.gz"
                        .to_string(),
                    sha256: Some(
                        "dbb3e1c1832bd88a4ac712f7449a136cc2c9a18c5fe33a12ed1b7cb1cfe9cdd5"
                            .to_string(),
                    ),
                },
                size_mb: 99,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                is_directory: true,
                engine_type: EngineType::MoonshineStreaming,
                accuracy_score: 0.65,
                speed_score: 0.90,
                supports_translation: false,
                is_recommended: false,
                supported_languages: vec!["en".to_string()],
                supports_language_selection: false,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: true,
            },
        );

        available_models.insert(
            "moonshine-medium-streaming-en".to_string(),
            ModelInfo {
                id: "moonshine-medium-streaming-en".to_string(),
                name: "Moonshine V2 Medium".to_string(),
                description: "English only. High quality.".to_string(),
                filename: "moonshine-medium-streaming-en".to_string(),
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/moonshine-medium-streaming-en.tar.gz"
                        .to_string(),
                    sha256: Some(
                        "07a66f3bff1c77e75a2f637e5a263928a08baae3c29c4c053fc968a9a9373d13"
                            .to_string(),
                    ),
                },
                size_mb: 192,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                is_directory: true,
                engine_type: EngineType::MoonshineStreaming,
                accuracy_score: 0.75,
                speed_score: 0.80,
                supports_translation: false,
                is_recommended: false,
                supported_languages: vec!["en".to_string()],
                supports_language_selection: false,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: true,
            },
        );

        // SenseVoice supported languages
        let sense_voice_languages: Vec<String> = vec!["zh", "en", "yue", "ja", "ko"]
            .into_iter()
            .map(String::from)
            .collect();

        available_models.insert(
            "sense-voice-int8".to_string(),
            ModelInfo {
                id: "sense-voice-int8".to_string(),
                name: "SenseVoice".to_string(),
                description: "Very fast. Chinese, English, Japanese, Korean, Cantonese."
                    .to_string(),
                filename: "sense-voice-int8".to_string(),
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/sense-voice-int8.tar.gz".to_string(),
                    sha256: Some(
                        "171d611fe5d353a50bbb741b6f3ef42559b1565685684e9aa888ef563ba3e8a4"
                            .to_string(),
                    ),
                },
                size_mb: 152,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                is_directory: true,
                engine_type: EngineType::SenseVoice,
                accuracy_score: 0.65,
                speed_score: 0.95,
                supports_translation: false,
                is_recommended: false,
                supported_languages: sense_voice_languages,
                supports_language_selection: true,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: true,
            },
        );

        // GigaAM v3 supported languages
        let gigaam_languages: Vec<String> = vec!["ru"].into_iter().map(String::from).collect();

        available_models.insert(
            "gigaam-v3-e2e-ctc".to_string(),
            ModelInfo {
                id: "gigaam-v3-e2e-ctc".to_string(),
                name: "GigaAM v3".to_string(),
                description: "Russian speech recognition. Fast and accurate.".to_string(),
                filename: "giga-am-v3-int8".to_string(),
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/giga-am-v3-int8.tar.gz".to_string(),
                    sha256: Some(
                        "d872462268430db140b69b72e0fc4b787b194c1dbe51b58de39444d55b6da45b"
                            .to_string(),
                    ),
                },
                size_mb: 151,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                is_directory: true,
                engine_type: EngineType::GigaAM,
                accuracy_score: 0.85,
                speed_score: 0.75,
                supports_translation: false,
                is_recommended: false,
                supported_languages: gigaam_languages,
                supports_language_selection: false,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: true,
            },
        );

        // Canary 180m Flash supported languages (4 languages)
        let canary_flash_languages: Vec<String> = vec!["en", "de", "es", "fr"]
            .into_iter()
            .map(String::from)
            .collect();

        available_models.insert(
            "canary-180m-flash".to_string(),
            ModelInfo {
                id: "canary-180m-flash".to_string(),
                name: "Canary 180M Flash".to_string(),
                description: "Very fast. English, German, Spanish, French. Supports translation."
                    .to_string(),
                filename: "canary-180m-flash".to_string(),
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/canary-180m-flash.tar.gz".to_string(),
                    sha256: Some(
                        "6d9cfca6118b296e196eaedc1c8fa9788305a7b0f1feafdb6dc91932ab6e53f7"
                            .to_string(),
                    ),
                },
                size_mb: 146,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                is_directory: true,
                engine_type: EngineType::Canary,
                accuracy_score: 0.75,
                speed_score: 0.85,
                supports_translation: true,
                is_recommended: false,
                supported_languages: canary_flash_languages,
                supports_language_selection: true,
                is_custom: false,
                supports_streaming: false,
                // Canary (NeMo) requires an explicit source language - no auto-detect.
                supports_language_detection: false,
            },
        );

        // Canary 1B v2 supported languages (25 EU languages)
        let canary_1b_languages: Vec<String> = vec![
            "bg", "hr", "cs", "da", "nl", "en", "et", "fi", "fr", "de", "el", "hu", "it", "lv",
            "lt", "mt", "pl", "pt", "ro", "sk", "sl", "es", "sv", "ru", "uk",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        available_models.insert(
            "canary-1b-v2".to_string(),
            ModelInfo {
                id: "canary-1b-v2".to_string(),
                name: "Canary 1B v2".to_string(),
                description: "Accurate multilingual. 25 European languages. Supports translation."
                    .to_string(),
                filename: "canary-1b-v2".to_string(),
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/canary-1b-v2.tar.gz".to_string(),
                    sha256: Some(
                        "02305b2a25f9cf3e7deaffa7f94df00efa44f442cd55c101c2cb9c000f904666"
                            .to_string(),
                    ),
                },
                size_mb: 691,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                is_directory: true,
                engine_type: EngineType::Canary,
                accuracy_score: 0.85,
                speed_score: 0.70,
                supports_translation: true,
                is_recommended: false,
                supported_languages: canary_1b_languages,
                supports_language_selection: true,
                is_custom: false,
                supports_streaming: false,
                // Canary (NeMo) requires an explicit source language - no auto-detect.
                supports_language_detection: false,
            },
        );

        let cohere_languages: Vec<String> = vec![
            "en", "fr", "de", "it", "es", "pt", "el", "nl", "pl", "zh", "ja", "ko", "vi", "ar",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        available_models.insert(
            "cohere-int8".to_string(),
            ModelInfo {
                id: "cohere-int8".to_string(),
                name: "Cohere".to_string(),
                description: "A large, slower, but very accurate multilingual model.".to_string(),
                filename: "cohere-int8".to_string(),
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/cohere-int8.tar.gz".to_string(),
                    sha256: Some(
                        "ea2257d52434f3644574f187dcdcf666e302cd11b92866116ab8e14cd9c887f0"
                            .to_string(),
                    ),
                },
                size_mb: 1708,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                is_directory: true,
                engine_type: EngineType::Cohere,
                accuracy_score: 0.90,
                speed_score: 0.60,
                supports_translation: false,
                is_recommended: false,
                supported_languages: cohere_languages,
                supports_language_selection: true,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: true,
            },
        );

        // Seed the bundled offline catalog before the on-disk scans, so a model
        // already in the HF cache dedups onto its richer catalog entry (the scans
        // only insert ids not already present) instead of showing as a bare cache
        // find. Additive - see `seed_catalog_models`.
        Self::seed_catalog_models(&mut available_models);

        // The post-process LLM catalog, seeded BEFORE the pinned builtin: the
        // catalog's Qwen3-0.6B entry folds onto the pinned id, and the builtin
        // then overwrites it in place, so the pinned model's identity (name,
        // size) can never drift when the catalog is regenerated. Additive for
        // every other id - see `register_llm_catalog`.
        Self::register_llm_catalog(&mut available_models);

        // The one built-in non-ASR model: the local post-process LLM. Pure
        // constructor + insert (HashMap keyed by id) so registration is
        // idempotent by construction; never offered as an ASR model (see
        // `get_available_models`'s LocalLlm filter).
        Self::register_builtin(&mut available_models, local_llm_model_info());

        // Dedicated-cache scan for LLM GGUFs added outside this app (the
        // post-process add-from-HF flow re-derives its entries through this
        // on restart, exactly like the shared-cache scan does for voice).
        Self::discover_llm_cache_models(&llm_models_dir, &mut available_models);

        // Auto-discover custom transcribe-cpp models (.bin / .gguf) in the models directory
        if let Err(e) = Self::discover_custom_transcribe_models(&models_dir, &mut available_models)
        {
            warn!("Failed to discover custom models: {}", e);
        }

        // Auto-discover transcribe-cpp GGUF models already in the shared HF cache.
        Self::discover_hf_cache_models(&mut available_models);

        let manager = Self {
            app_handle: app_handle.clone(),
            models_dir,
            llm_models_dir,
            available_models: Mutex::new(available_models),
            cancel_flags: Arc::new(Mutex::new(HashMap::new())),
            extracting_models: Arc::new(Mutex::new(HashSet::new())),
            is_rescanning: Arc::new(AtomicBool::new(false)),
        };

        // Migrate any bundled models to user directory
        manager.migrate_bundled_models()?;

        // Migrate GigaAM from single-file to directory format
        manager.migrate_gigaam_to_directory()?;

        // Check which models are already downloaded
        manager.update_download_status()?;

        // Auto-select a model if none is currently selected
        manager.auto_select_model_if_needed()?;

        Ok(manager)
    }

    pub fn get_available_models(&self) -> Vec<ModelInfo> {
        let mut list: Vec<ModelInfo> = {
            let models = self.available_models.lock().unwrap();
            models
                .values()
                // The local post-process LLM is NOT an ASR model: this one
                // function feeds the model picker, the tray menu, the
                // Windows permissions check, --list-models, the fallback
                // list, and auto-select (which would otherwise pick the
                // LLM as the ASR model when it is the only downloaded
                // one). The post-process surfaces read
                // get_available_llm_models, which is the LocalLlm-only
                // mirror.
                .filter(|info| is_asr_model(info))
                .cloned()
                .collect()
        };
        // Stable, reasonable order: catalog editorial rank first (lower = higher
        // priority), then any other recommended model, then by accuracy, speed,
        // and name. `ModelInfo` doesn't carry rank, so resolve it by id from the
        // catalog here.
        list.sort_by(|a, b| {
            crate::catalog::rank_of(&a.id)
                .cmp(&crate::catalog::rank_of(&b.id))
                .then((!a.is_recommended).cmp(&(!b.is_recommended)))
                .then(b.accuracy_score.total_cmp(&a.accuracy_score))
                .then(b.speed_score.total_cmp(&a.speed_score))
                .then_with(|| a.name.cmp(&b.name))
        });
        list
    }

    /// Seed the bundled catalog ([`crate::catalog::CATALOG`]) into the registry,
    /// inserting each model whose id isn't already present (additive).
    ///
    /// Catalog (`.gguf`, `HuggingFace`) and legacy (`.bin`/ONNX, `Url`) entries
    /// stay SEPARATE - different files, ids, and runtimes. Nothing is merged or
    /// removed; the UI just hides not-on-disk `Url` entries to deprecate legacy
    /// downloads, while already-downloaded ones stay runnable. Runs before the
    /// on-disk scans so a cached model dedups onto its catalog entry.
    fn seed_catalog_models(available_models: &mut HashMap<String, ModelInfo>) {
        use std::collections::hash_map::Entry;
        let mut added = 0usize;
        for desc in crate::catalog::CATALOG.iter() {
            if let Entry::Vacant(slot) = available_models.entry(desc.id.clone()) {
                slot.insert(desc.to_model_info(&DiskStatus::default()));
                added += 1;
            }
        }
        info!("Seeded {} catalog model(s) into the registry", added);
    }

    /// Seed the post-process LLM catalog ([`crate::catalog::llm::LLM_CATALOG`])
    /// the same additive way. Every entry renders an `EngineType::LocalLlm`
    /// ModelInfo, so the registry's download/cancel/delete/progress lifecycle
    /// applies to them for free while `get_available_models`' LocalLlm filter
    /// keeps them out of every ASR surface (picker, tray, fallback,
    /// auto-select). The Qwen3-0.6B entry folds onto the pinned builtin's id;
    /// `register_builtin` runs after this and overwrites that one slot, so the
    /// pinned model keeps its identity.
    fn register_llm_catalog(available_models: &mut HashMap<String, ModelInfo>) {
        use std::collections::hash_map::Entry;
        let mut added = 0usize;
        for model in crate::catalog::llm::LLM_CATALOG.iter() {
            let id = model.registry_id();
            if let Entry::Vacant(slot) = available_models.entry(id) {
                slot.insert(model.to_model_info(&DiskStatus::default()));
                added += 1;
            }
        }
        info!(
            "Seeded {} post-process LLM catalog model(s) into the registry",
            added
        );
    }

    /// The LocalLlm-only counterpart of [`Self::get_available_models`]: the
    /// post-process model list for the settings section and the tray submenu.
    /// Sorts small-first (the swap engine is sized for small models), then by
    /// name. Every other consumer keeps using `get_available_models`, which
    /// filters these entries OUT.
    pub fn get_available_llm_models(&self) -> Vec<ModelInfo> {
        let mut list: Vec<ModelInfo> = {
            let models = self.available_models.lock().unwrap();
            models
                .values()
                .filter(|info| matches!(info.engine_type, EngineType::LocalLlm))
                .cloned()
                .collect()
        };
        list.sort_by(|a, b| a.size_mb.cmp(&b.size_mb).then_with(|| a.name.cmp(&b.name)));
        list
    }

    /// Engine-aware cache lookup for one registry entry: the dedicated
    /// llm-models cache (then the shared caches) for LocalLlm entries, the
    /// shared caches for everything else. `Self.hf_caches` documents the
    /// portable/legacy fallback order inside the shared half.
    fn cached_path_for(&self, info: &ModelInfo) -> Option<PathBuf> {
        let llm_cache = Cache::new(self.llm_models_dir.clone());
        let caches = caches_for_engine(&info.engine_type, &llm_cache);
        match &info.source {
            ModelSource::HuggingFace { repo_id, revision } => {
                hf_cached_path_in(&caches, repo_id, revision, &info.filename)
            }
            _ => None,
        }
    }

    /// Where a download WRITES: the dedicated llm-models cache for LocalLlm
    /// entries, the active shared cache for everything else.
    fn download_cache_dir_for(&self, engine: &EngineType) -> PathBuf {
        if matches!(engine, EngineType::LocalLlm) {
            self.llm_models_dir.clone()
        } else {
            Cache::from_env().path().to_path_buf()
        }
    }

    /// Insert a built-in descriptor keyed by its id. HashMap semantics make
    /// registration idempotent: a second insert of the same id replaces in
    /// place (still exactly one entry, never a duplicate row).
    fn register_builtin(available_models: &mut HashMap<String, ModelInfo>, info: ModelInfo) {
        available_models.insert(info.id.clone(), info);
    }

    /// Claim the single rescan slot. Returns a guard that releases it on drop,
    /// or `None` if a rescan is already running (callers should just skip).
    fn try_start_rescan(&self) -> Option<RescanGuard> {
        if self.is_rescanning.swap(true, Ordering::SeqCst) {
            None
        } else {
            Some(RescanGuard {
                flag: self.is_rescanning.clone(),
            })
        }
    }

    /// Re-run the local discovery scans (custom models dir + shared HF cache) so
    /// models dropped in or downloaded outside Handy show up without a restart.
    /// The merge is additive: only new ids are inserted, so existing entries keep
    /// their values - including runtime-probed capabilities from
    /// [`Self::set_runtime_capabilities`]. It then runs [`Self::update_download_status`],
    /// which recomputes disk-derived flags for *every* entry; a rescan racing an
    /// in-flight download can briefly clear its `is_downloading`, but the download
    /// continues and the event-driven UI self-corrects.
    ///
    /// The disk walk and 64 KiB header probes run against a cloned snapshot
    /// *off-lock* so readers never block on I/O; only the brief merge takes the
    /// registry lock. Concurrent calls coalesce via [`Self::try_start_rescan`].
    pub fn rescan_local_models(&self) -> Result<()> {
        let _guard = match self.try_start_rescan() {
            Some(g) => g,
            None => {
                debug!("Model rescan already in progress; skipping");
                return Ok(());
            }
        };

        // Snapshot the current registry and discover against the copy off-lock.
        // The discover_* helpers are purely additive (they skip ids already in
        // the map), so the snapshot ends up as {current} ∪ {newly-found}.
        let mut snapshot = self.available_models.lock().unwrap().clone();
        if let Err(e) = Self::discover_custom_transcribe_models(&self.models_dir, &mut snapshot) {
            warn!("Rescan: failed to discover custom models: {}", e);
        }
        Self::discover_hf_cache_models(&mut snapshot);
        Self::discover_llm_cache_models(&self.llm_models_dir, &mut snapshot);

        // Merge only the genuinely-new ids back into the live registry. `or_insert`
        // leaves every existing entry exactly as it was.
        let mut added = 0usize;
        {
            let mut live = self.available_models.lock().unwrap();
            for (id, info) in snapshot {
                if let std::collections::hash_map::Entry::Vacant(entry) = live.entry(id) {
                    entry.insert(info);
                    added += 1;
                }
            }
        }

        self.update_download_status()?;
        self.auto_select_model_if_needed()?;
        if added > 0 {
            info!("Model rescan discovered {} new model(s)", added);
        }
        let _ = self.app_handle.emit("models-updated", ());
        Ok(())
    }

    pub fn get_model_info(&self, model_id: &str) -> Option<ModelInfo> {
        let models = self.available_models.lock().unwrap();
        models.get(model_id).cloned()
    }

    /// Reconcile a model's advertised capabilities with the ground truth from the
    /// loaded model (transcribe-cpp's GGUF-derived capabilities), overwriting the
    /// pre-download view (catalog metadata or a header probe - see
    /// [`super::model_capabilities`]).
    ///
    /// This corrects the header probe's gaps. It matters most for **streaming**
    /// (transcribe-cpp infers it at load for parakeet/streaming families, where
    /// the flat GGUF key can be absent, and it gates whether streaming is even
    /// attempted - see `actions.rs`) and for **language detection** / the
    /// **supported-language set**, which feed [`effective_language`]; a mislabeled
    /// header would otherwise coerce an "auto" intent to a forced language for good.
    /// Translate is reconciled too for badge accuracy, though run paths re-read it
    /// live regardless.
    pub fn set_runtime_capabilities(
        &self,
        model_id: &str,
        supports_streaming: bool,
        supports_translation: bool,
        supports_language_detection: bool,
        supported_languages: Vec<String>,
    ) {
        let supported_languages = canonicalize_supported_languages(supported_languages);
        let mut models = self.available_models.lock().unwrap();
        if let Some(model) = models.get_mut(model_id) {
            model.supports_streaming = supports_streaming;
            model.supports_translation = supports_translation;
            model.supports_language_detection = supports_language_detection;
            // An empty set means the model is language-agnostic - but it is also
            // what a failed capability read leaves behind, so keep the probed /
            // catalog list rather than blanking a known one to nothing.
            if !supported_languages.is_empty() {
                model.supports_language_selection = supported_languages.len() > 1;
                model.supported_languages = supported_languages;
            }
        }
    }

    fn migrate_bundled_models(&self) -> Result<()> {
        // Check for bundled models and copy them to user directory
        let bundled_models = ["ggml-small.bin"]; // Add other bundled models here if any

        for filename in &bundled_models {
            let bundled_path = self.app_handle.path().resolve(
                format!("resources/models/{}", filename),
                tauri::path::BaseDirectory::Resource,
            );

            if let Ok(bundled_path) = bundled_path {
                if bundled_path.exists() {
                    let user_path = self.models_dir.join(filename);

                    // Only copy if user doesn't already have the model
                    if !user_path.exists() {
                        info!("Migrating bundled model {} to user directory", filename);
                        fs::copy(&bundled_path, &user_path)?;
                        info!("Successfully migrated {}", filename);
                    }
                }
            }
        }

        Ok(())
    }

    /// Migrate GigaAM from the old single-file format (giga-am-v3.int8.onnx)
    /// to the new directory format (giga-am-v3-int8/model.int8.onnx + vocab.txt).
    /// This was required by the transcribe-rs 0.3.x upgrade.
    fn migrate_gigaam_to_directory(&self) -> Result<()> {
        let old_file = self.models_dir.join("giga-am-v3.int8.onnx");
        let new_dir = self.models_dir.join("giga-am-v3-int8");

        if !old_file.exists() || new_dir.exists() {
            return Ok(());
        }

        info!("Migrating GigaAM from single-file to directory format");

        let vocab_path = self
            .app_handle
            .path()
            .resolve(
                "resources/models/gigaam_vocab.txt",
                tauri::path::BaseDirectory::Resource,
            )
            .map_err(|e| anyhow::anyhow!("Failed to resolve GigaAM vocab path: {}", e))?;

        info!(
            "Resolved vocab path: {:?} (exists: {})",
            vocab_path,
            vocab_path.exists()
        );
        info!("Old file: {:?} (exists: {})", old_file, old_file.exists());
        info!("New dir: {:?} (exists: {})", new_dir, new_dir.exists());

        fs::create_dir_all(&new_dir)?;
        fs::rename(&old_file, new_dir.join("model.int8.onnx"))?;
        fs::copy(&vocab_path, new_dir.join("vocab.txt"))?;

        // Clean up old partial file if it exists
        let old_partial = self.models_dir.join("giga-am-v3.int8.onnx.partial");
        if old_partial.exists() {
            let _ = fs::remove_file(&old_partial);
        }

        info!("GigaAM migration complete");
        Ok(())
    }

    /// KB-045: claim a model's download slot in the token registry,
    /// atomically. None means a live transfer already owns the model id:
    /// the caller must NOT start a second download (the old overwrite
    /// replaced the first transfer's token, so a cancel then hit whichever
    /// transfer registered last and the guard drop of the other removed
    /// the survivor's token). Pure over the registry so the guard is
    /// unit-testable without a manager.
    fn claim_download_slot(
        flags: &mut HashMap<String, Arc<CancellationToken>>,
        model_id: &str,
    ) -> Option<Arc<CancellationToken>> {
        if flags.contains_key(model_id) {
            return None;
        }
        let token: Arc<CancellationToken> = Arc::new(CancellationToken::new());
        flags.insert(model_id.to_string(), token.clone());
        Some(token)
    }

    /// KB-047: remove the model's token ONLY while it is still THIS
    /// transfer's token (Arc identity). Pure over the registry so the
    /// ownership rule is unit-testable without a manager.
    fn remove_token_if_owner(
        flags: &mut HashMap<String, Arc<CancellationToken>>,
        model_id: &str,
        token: &Arc<CancellationToken>,
    ) {
        if flags
            .get(model_id)
            .map(|live| Arc::ptr_eq(live, token))
            .unwrap_or(false)
        {
            flags.remove(model_id);
        }
    }

    /// KB-045: the download-entry gate both transfer paths share: claim
    /// the slot first, and only when the claim wins mark the model
    /// downloading. Some(token) proceeds; None means another transfer is
    /// live and this caller returns Ok without touching any state (the
    /// live transfer's own events drive the UI).
    fn try_begin_download(&self, model_id: &str) -> Option<Arc<CancellationToken>> {
        let mut models = self.available_models.lock().unwrap();
        let mut flags = self.cancel_flags.lock().unwrap();
        let token = Self::claim_download_slot(&mut flags, model_id)?;
        if let Some(model) = models.get_mut(model_id) {
            model.is_downloading = true;
        }
        Some(token)
    }

    fn update_download_status(&self) -> Result<()> {
        // Snapshot in-flight download ids before taking the registry lock (the
        // two locks are never nested) so a mid-download entry is never dropped.
        let downloading_ids: HashSet<String> =
            self.cancel_flags.lock().unwrap().keys().cloned().collect();
        let mut models = self.available_models.lock().unwrap();
        let mut vanished_models: Vec<String> = Vec::new();

        for model in models.values_mut() {
            if let ModelSource::HuggingFace { .. } = &model.source {
                // A models-dir copy counts too: mirror-fallback downloads land
                // there, and it makes manual drop-ins of catalog files work.
                let local_path = self.models_dir.join(&model.filename);
                let partial_path = self.models_dir.join(format!("{}.partial", &model.filename));
                model.is_downloaded = self.cached_path_for(model).is_some() || local_path.exists();
                model.is_downloading = false;
                model.partial_size = partial_path.metadata().map(|m| m.len()).unwrap_or(0);
                // Alternate-quant entries exist only because their file was
                // discovered on disk - the catalog offers just the default
                // quant, so they are never presented for download. When the
                // file is gone, the entry goes with it.
                if !model.is_downloaded
                    && !downloading_ids.contains(&model.id)
                    && Self::disappears_when_missing(model)
                {
                    vanished_models.push(model.id.clone());
                }
                continue;
            }
            if model.is_directory {
                // For directory-based models, check if the directory exists
                let model_path = self.models_dir.join(&model.filename);
                let partial_path = self.models_dir.join(format!("{}.partial", &model.filename));
                let extracting_path = self
                    .models_dir
                    .join(format!("{}.extracting", &model.filename));

                // Clean up any leftover .extracting directories from interrupted extractions
                // But only if this model is NOT currently being extracted
                let is_currently_extracting = {
                    let extracting = self.extracting_models.lock().unwrap();
                    extracting.contains(&model.id)
                };
                if extracting_path.exists() && !is_currently_extracting {
                    warn!("Cleaning up interrupted extraction for model: {}", model.id);
                    let _ = fs::remove_dir_all(&extracting_path);
                }

                model.is_downloaded = model_path.exists() && model_path.is_dir();
                model.is_downloading = false;

                // Get partial file size if it exists (for the .tar.gz being downloaded)
                if partial_path.exists() {
                    model.partial_size = partial_path.metadata().map(|m| m.len()).unwrap_or(0);
                } else {
                    model.partial_size = 0;
                }
            } else {
                // For file-based models (existing logic)
                let model_path = self.models_dir.join(&model.filename);
                let partial_path = self.models_dir.join(format!("{}.partial", &model.filename));

                model.is_downloaded = model_path.exists();
                model.is_downloading = false;

                // Get partial file size if it exists
                if partial_path.exists() {
                    model.partial_size = partial_path.metadata().map(|m| m.len()).unwrap_or(0);
                } else {
                    model.partial_size = 0;
                }
            }

            // Custom entries are discovered from files and have no download
            // source. Once their file is gone, keeping the entry would offer a
            // Download action that can never succeed.
            if !model.is_downloaded
                && !downloading_ids.contains(&model.id)
                && Self::disappears_when_missing(model)
            {
                vanished_models.push(model.id.clone());
            }
        }

        for id in vanished_models {
            models.remove(&id);
        }

        Ok(())
    }

    /// Whether `filename` is a catalog-listed quant of `repo_id` other than
    /// the default - the only quant the catalog seeds and offers for download.
    /// Checks the LLM catalog too, so a post-process alternate quant (e.g. a
    /// user-added Q8_0 beside the catalog's Q4_K_M default) gets the same
    /// delete-only-own-file, vanish-when-missing semantics.
    fn is_catalog_alternate_quant(repo_id: &str, filename: &str) -> bool {
        crate::catalog::file_in_catalog(filename, Some(repo_id)).is_some_and(|(desc, file)| {
            desc.default_file()
                .is_some_and(|d| d.filename != file.filename)
        }) || crate::catalog::llm::file_in_llm_catalog(filename, Some(repo_id)).is_some_and(
            |(model, file)| {
                model
                    .default_file()
                    .is_some_and(|d| d.filename != file.filename)
            },
        )
    }

    /// Entries discovered exclusively from disk should disappear with their
    /// files. Catalog defaults remain so the UI can offer them for download.
    fn disappears_when_missing(model: &ModelInfo) -> bool {
        model.is_custom
            || match &model.source {
                ModelSource::HuggingFace { repo_id, .. } => {
                    Self::is_catalog_alternate_quant(repo_id, &model.filename)
                }
                _ => false,
            }
    }

    /// KB-230 decision, pure so the suppression boundary stays pinnable
    /// (the same pattern as the KB-117 delete guard in commands/models.rs):
    /// a finished download may announce `model-download-complete` only
    /// when the model is STILL registered AND its artifact actually
    /// landed. A delete that raced the transfer removes the registry
    /// entry (custom / alternate-quant deletes remove it synchronously)
    /// or the files (the repo dir removed from under the transfer), and
    /// either way the completion event for a deleted model must not
    /// reach the footer's auto-select.
    fn download_complete_event_allowed(still_registered: bool, artifact_landed: bool) -> bool {
        still_registered && artifact_landed
    }

    fn selected_model_is_available(models: &HashMap<String, ModelInfo>, model_id: &str) -> bool {
        models
            .get(model_id)
            .is_some_and(|model| model.is_downloaded)
    }

    /// Remove a single file from the shared HF cache: the snapshot pointer for
    /// the resolved revision and, when the pointer is a symlink, the blob it
    /// points to. Everything else in the repo (other quants, refs) is left
    /// untouched. Returns whether anything was removed.
    fn delete_hf_cache_file(repo_id: &str, revision: &str, filename: &str) -> bool {
        let Some(pointer) = hf_cached_path(repo_id, revision, filename) else {
            return false;
        };
        Self::remove_cache_pointer(&pointer)
    }

    /// Engine-aware single-file delete: resolves the pointer through the
    /// caches the model's engine actually uses (dedicated llm cache first for
    /// LocalLlm entries), then removes the pointer and its blob. Same
    /// only-own-file contract as [`Self::delete_hf_cache_file`].
    fn delete_cached_file_for(&self, info: &ModelInfo) -> bool {
        let Some(pointer) = self.cached_path_for(info) else {
            return false;
        };
        Self::remove_cache_pointer(&pointer)
    }

    /// The shared half of both single-file deletes: resolve the blob before
    /// the pointer goes away (on Windows the pointer may BE the blob, see
    /// hf-hub's symlink fallback), then remove both.
    fn remove_cache_pointer(pointer: &Path) -> bool {
        let is_symlink = fs::symlink_metadata(pointer)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
        if is_symlink {
            if let Ok(blob) = fs::canonicalize(pointer) {
                info!("Deleting HF cache blob at: {:?}", blob);
                let _ = fs::remove_file(&blob);
            }
        }
        info!("Deleting HF cache file at: {:?}", pointer);
        fs::remove_file(pointer).is_ok()
    }

    fn auto_select_model_if_needed(&self) -> Result<()> {
        let mut settings = get_settings(&self.app_handle);

        // A model cannot remain selected after its files disappear. Catalog
        // entries stay in the registry so they can be downloaded again, so
        // checking only whether the id exists is not sufficient.
        if !settings.selected_model.is_empty() {
            let is_available = {
                let models = self.available_models.lock().unwrap();
                Self::selected_model_is_available(&models, &settings.selected_model)
            };

            if !is_available {
                info!(
                    "Selected model '{}' is not available on disk; clearing selection",
                    settings.selected_model
                );
                settings.selected_model = String::new();
                write_settings(&self.app_handle, settings.clone());
            }
        }

        // If onboarding is still pending, do not auto-select just because a
        // compatible model exists on disk or in the shared HF cache. The
        // onboarding model step should present that choice explicitly.
        if !settings.onboarding_completed {
            debug!("Skipping model auto-selection until onboarding is complete");
            return Ok(());
        }

        // If no model is selected, pick the first downloaded one using the same
        // ranked order the UI receives.
        if settings.selected_model.is_empty() {
            if let Some(available_model) = self
                .get_available_models()
                .into_iter()
                .find(|model| model.is_downloaded)
            {
                info!(
                    "Auto-selecting model: {} ({})",
                    available_model.id, available_model.name
                );

                // Update settings with the selected model
                let mut updated_settings = settings;
                updated_settings.selected_model = available_model.id.clone();
                write_settings(&self.app_handle, updated_settings);

                info!("Successfully auto-selected model: {}", available_model.id);
            }
        }

        Ok(())
    }

    /// Discover custom Whisper-family models in the models directory: legacy
    /// GGML `.bin` files and `.gguf` files (both load through transcribe-cpp).
    /// Skips files that match predefined model filenames.
    fn discover_custom_transcribe_models(
        models_dir: &Path,
        available_models: &mut HashMap<String, ModelInfo>,
    ) -> Result<()> {
        if !models_dir.exists() {
            return Ok(());
        }

        // Collect filenames of predefined transcribe-cpp file-based models to skip
        let predefined_filenames: HashSet<String> = available_models
            .values()
            .filter(|m| matches!(m.engine_type, EngineType::TranscribeCpp) && !m.is_directory)
            .map(|m| m.filename.clone())
            .collect();

        // Scan models directory for .bin / .gguf files
        for entry in fs::read_dir(models_dir)? {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    warn!("Failed to read directory entry: {}", e);
                    continue;
                }
            };

            let path = entry.path();

            // Skip directories; the .bin / .gguf extension filter is below.
            if !path.is_file() {
                continue;
            }

            let filename = match path.file_name().and_then(|s| s.to_str()) {
                Some(name) => name.to_string(),
                None => continue,
            };

            // Skip hidden files
            if filename.starts_with('.') {
                continue;
            }

            // Only process Whisper-family model files: legacy GGML `.bin` or
            // GGUF `.gguf` (both load through transcribe-cpp). Anything else -
            // including `.partial` downloads like "model.bin.partial" - is
            // skipped, since it ends in neither extension. The model ID is the
            // filename with its extension removed.
            let (model_id, is_gguf) = if let Some(stem) = filename.strip_suffix(".bin") {
                (stem.to_string(), false)
            } else if let Some(stem) = filename.strip_suffix(".gguf") {
                (stem.to_string(), true)
            } else {
                continue;
            };

            // Skip predefined model files
            if predefined_filenames.contains(&filename) {
                continue;
            }

            // A file matching ANY catalog-listed quant surfaces as that catalog
            // model - full name/description/scores, quant-suffixed name for
            // non-defaults - instead of as an anonymous custom entry. (Default
            // quants never reach here: they're in `predefined_filenames`.)
            if let Some((desc, quant_file)) = crate::catalog::file_in_catalog(&filename, None) {
                let info = desc.to_model_info_for_file(
                    quant_file,
                    &DiskStatus {
                        is_downloaded: true,
                        ..Default::default()
                    },
                );
                if !available_models.contains_key(&info.id) {
                    info!(
                        "Discovered catalog quant in models dir: {} ({})",
                        info.id, filename
                    );
                    available_models.insert(info.id.clone(), info);
                }
                continue;
            }

            // Skip if model ID already exists (shouldn't happen, but be safe)
            if available_models.contains_key(&model_id) {
                continue;
            }

            // Generate display name: replace - and _ with space, capitalize words
            let fallback_display_name = model_id
                .replace(['-', '_'], " ")
                .split_whitespace()
                .map(|word| {
                    let mut chars = word.chars();
                    match chars.next() {
                        None => String::new(),
                        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                    }
                })
                .collect::<Vec<_>>()
                .join(" ");

            // Get file size in MB
            let size_mb = match path.metadata() {
                Ok(meta) => meta.len() / (1024 * 1024),
                Err(e) => {
                    warn!("Failed to get metadata for {}: {}", filename, e);
                    0
                }
            };

            // Probe GGUF headers for advertised capabilities so a dropped-in
            // model surfaces streaming / translation / languages just like a
            // Handy-downloaded one. Legacy `.bin` files have no GGUF header, so
            // they stay "unknown" until transcribe-cpp reconciles them at load.
            let probe = if is_gguf {
                GgufHeaderProber.probe_file(&path)
            } else {
                CapabilityProbe::default()
            };
            let caps = local_caps(&probe);
            let display_name = probed_display_name(&probe).unwrap_or(fallback_display_name);

            info!(
                "Discovered custom transcribe-cpp model: {} ({}, {} MB, streaming={})",
                model_id, filename, size_mb, caps.supports_streaming
            );

            available_models.insert(
                model_id.clone(),
                ModelInfo {
                    id: model_id,
                    name: display_name,
                    description: "Not officially supported".to_string(),
                    filename,
                    source: ModelSource::Local, // already on disk; nothing to download
                    size_mb,
                    is_downloaded: true, // Already present on disk
                    is_downloading: false,
                    partial_size: 0,
                    is_directory: false,
                    engine_type: EngineType::TranscribeCpp,
                    accuracy_score: 0.0, // Sentinel: UI hides score bars when both are 0
                    speed_score: 0.0,
                    supports_translation: caps.supports_translation,
                    is_recommended: false,
                    supported_languages: caps.supported_languages,
                    supports_language_selection: caps.supports_language_selection,
                    is_custom: true,
                    supports_streaming: caps.supports_streaming,
                    supports_language_detection: caps.supports_language_detection,
                },
            );
        }

        Ok(())
    }

    /// Discover transcribe-cpp-compatible GGUF models already present in the
    /// shared Hugging Face cache, so models downloaded by Handy (or any other
    /// tool) appear in "Your Models" without re-downloading. Only architectures
    /// transcribe-cpp recognises are surfaced; arbitrary (e.g. LLM) GGUFs that
    /// share the cache are ignored.
    fn discover_hf_cache_models(available_models: &mut HashMap<String, ModelInfo>) {
        for cache in hf_caches() {
            Self::discover_hf_cache_models_in(cache.path(), available_models);
        }
    }

    /// Scan a Hugging Face cache root (`<cache>/models--*`) for GGUF snapshots.
    /// Split from [`Self::discover_hf_cache_models`] so it can be tested against
    /// a synthetic cache directory.
    fn discover_hf_cache_models_in(
        cache_root: &Path,
        available_models: &mut HashMap<String, ModelInfo>,
    ) {
        if !cache_root.is_dir() {
            return;
        }

        // Repo+file pairs already represented (e.g. recommended/added models) so
        // the same file is not listed twice.
        let known_hf: HashSet<(String, String)> = available_models
            .values()
            .filter_map(|m| match &m.source {
                ModelSource::HuggingFace { repo_id, .. } => {
                    Some((repo_id.clone(), m.filename.clone()))
                }
                _ => None,
            })
            .collect();

        let prober = GgufHeaderProber;

        let entries = match fs::read_dir(cache_root) {
            Ok(entries) => entries,
            Err(_) => return,
        };

        for entry in entries.flatten() {
            let folder = entry.file_name();
            let folder = folder.to_string_lossy();
            let Some(rest) = folder.strip_prefix("models--") else {
                continue;
            };
            // Reverse hf-hub's `org/name` -> `models--org--name` folder naming.
            let repo_id = rest.replace("--", "/");

            let refs_dir = entry.path().join("refs");
            let Some(revision) = Self::pick_hf_revision(&refs_dir) else {
                continue;
            };
            let Ok(commit) = fs::read_to_string(refs_dir.join(&revision)) else {
                continue;
            };
            let snapshot = entry.path().join("snapshots").join(commit.trim());
            let Ok(files) = fs::read_dir(&snapshot) else {
                continue;
            };

            for file in files.flatten() {
                let fname = file.file_name().to_string_lossy().to_string();
                if !fname.ends_with(".gguf") {
                    continue;
                }
                if known_hf.contains(&(repo_id.clone(), fname.clone())) {
                    continue;
                }
                let model_id = format!("{}/{}", repo_id, fname);
                if available_models.contains_key(&model_id) {
                    continue;
                }

                // Catalog-listed quants (same repo) surface with full catalog
                // metadata - quant-suffixed name for non-defaults - and skip
                // the header probe (the catalog is authoritative for its own
                // models). Everything else keeps the generic probed path.
                if let Some((desc, quant_file)) =
                    crate::catalog::file_in_catalog(&fname, Some(&repo_id))
                {
                    let info = desc.to_model_info_for_file(
                        quant_file,
                        &DiskStatus {
                            is_downloaded: true,
                            ..Default::default()
                        },
                    );
                    info!(
                        "Discovered catalog quant in HF cache: {} ({})",
                        info.id, repo_id
                    );
                    available_models.insert(info.id.clone(), info);
                    continue;
                }

                let path = snapshot.join(&fname);
                let probe = prober.probe_file(&path);
                // Only surface models transcribe-cpp recognises.
                if probe.verdict != Compatibility::Compatible {
                    continue;
                }
                let caps = local_caps(&probe);

                let size_mb = path
                    .metadata()
                    .map(|m| m.len() / (1024 * 1024))
                    .unwrap_or(0);
                let display = probed_display_name(&probe)
                    .unwrap_or_else(|| fname.trim_end_matches(".gguf").to_string());

                info!("Discovered HF cache model: {} ({})", model_id, repo_id);
                available_models.insert(
                    model_id.clone(),
                    ModelInfo {
                        id: model_id,
                        name: display,
                        description: format!("From Hugging Face cache: {}", repo_id),
                        filename: fname,
                        source: ModelSource::HuggingFace {
                            repo_id: repo_id.clone(),
                            revision: revision.clone(),
                        },
                        size_mb,
                        is_downloaded: true,
                        is_downloading: false,
                        partial_size: 0,
                        is_directory: false,
                        engine_type: EngineType::TranscribeCpp,
                        accuracy_score: 0.0,
                        speed_score: 0.0,
                        supports_translation: caps.supports_translation,
                        is_recommended: false,
                        supported_languages: caps.supported_languages,
                        supports_language_selection: caps.supports_language_selection,
                        is_custom: false,
                        supports_streaming: caps.supports_streaming,
                        supports_language_detection: caps.supports_language_detection,
                    },
                );
            }
        }
    }

    /// Pick a cache ref to resolve a snapshot from, preferring `main`.
    fn pick_hf_revision(refs_dir: &Path) -> Option<String> {
        if refs_dir.join("main").is_file() {
            return Some("main".to_string());
        }
        fs::read_dir(refs_dir).ok()?.flatten().find_map(|e| {
            if e.path().is_file() {
                e.file_name().to_str().map(str::to_string)
            } else {
                None
            }
        })
    }

    /// Scan the dedicated llm-models cache root for post-process GGUFs, the
    /// LLM sibling of [`Self::discover_hf_cache_models_in`]. Only
    /// architectures in [`LLM_ARCHES`] surface (an ASR GGUF someone dropped
    /// here is ignored, exactly like an LLM GGUF in the shared cache is);
    /// catalog-listed files keep their catalog metadata (alternate quants get
    /// the quant-suffixed name), everything else registers as a user-style
    /// LocalLlm entry the add-from-HF flow can re-derive identically.
    fn discover_llm_cache_models(
        cache_root: &Path,
        available_models: &mut HashMap<String, ModelInfo>,
    ) {
        use crate::managers::model_capabilities::LLM_ARCHES;

        if !cache_root.is_dir() {
            return;
        }

        let known_hf: HashSet<(String, String)> = available_models
            .values()
            .filter_map(|m| match &m.source {
                ModelSource::HuggingFace { repo_id, .. } => {
                    Some((repo_id.clone(), m.filename.clone()))
                }
                _ => None,
            })
            .collect();

        let prober = GgufHeaderProber;
        let entries = match fs::read_dir(cache_root) {
            Ok(entries) => entries,
            Err(_) => return,
        };

        for entry in entries.flatten() {
            let folder = entry.file_name();
            let folder = folder.to_string_lossy();
            let Some(rest) = folder.strip_prefix("models--") else {
                continue;
            };
            let repo_id = rest.replace("--", "/");

            let refs_dir = entry.path().join("refs");
            let Some(revision) = Self::pick_hf_revision(&refs_dir) else {
                continue;
            };
            let Ok(commit) = fs::read_to_string(refs_dir.join(&revision)) else {
                continue;
            };
            let snapshot = entry.path().join("snapshots").join(commit.trim());
            let Ok(files) = fs::read_dir(&snapshot) else {
                continue;
            };

            for file in files.flatten() {
                let fname = file.file_name().to_string_lossy().to_string();
                if !fname.ends_with(".gguf") {
                    continue;
                }
                if known_hf.contains(&(repo_id.clone(), fname.clone())) {
                    continue;
                }
                let model_id = format!("{}/{}", repo_id, fname);
                if available_models.contains_key(&model_id) {
                    continue;
                }

                // Catalog-listed LLM quants surface with full catalog
                // metadata (default or alternate) and skip the probe - the
                // catalog is authoritative for its own models.
                if let Some((model, quant_file)) =
                    crate::catalog::llm::file_in_llm_catalog(&fname, Some(&repo_id))
                {
                    let info = model.to_model_info_for_file(
                        quant_file,
                        &DiskStatus {
                            is_downloaded: true,
                            ..Default::default()
                        },
                    );
                    info!(
                        "Discovered LLM catalog quant in llm cache: {} ({})",
                        info.id, repo_id
                    );
                    available_models.insert(info.id.clone(), info);
                    continue;
                }

                let path = snapshot.join(&fname);
                let probe = prober.probe_file(&path);
                // Only surface models the llama.cpp worker can load.
                let arch_ok = probe
                    .architecture
                    .as_deref()
                    .is_some_and(|arch| LLM_ARCHES.contains(&arch));
                if !arch_ok {
                    continue;
                }

                let size_mb = path
                    .metadata()
                    .map(|m| m.len() / (1024 * 1024))
                    .unwrap_or(0);
                let context_tokens = hf_add::probe_llm_context_tokens(&path);
                let mut info = hf_add::user_added_llm_model_info(
                    &repo_id,
                    &revision,
                    &fname,
                    Some(&probe),
                    context_tokens,
                );
                info.size_mb = size_mb;
                info.is_downloaded = true;

                info!(
                    "Discovered local LLM cache model: {} ({})",
                    model_id, repo_id
                );
                available_models.insert(model_id, info);
            }
        }
    }

    /// Download a Hugging Face-sourced model into the shared HF cache via
    /// hf-hub, reporting progress through the same `model-download-progress`
    /// event the URL path uses. Uses hf-hub's stock cache, but deliberately
    /// disables authentication because every catalog repository is public.
    async fn download_hf_model(
        &self,
        model_info: &ModelInfo,
        repo_id: String,
        revision: String,
    ) -> Result<()> {
        let model_id = model_info.id.clone();
        let filename = model_info.filename.clone();
        // LocalLlm models download into the dedicated llm-models cache
        // (`app_data/llm-models`); everything else keeps the env/shared cache.
        let download_cache_dir = self.download_cache_dir_for(&model_info.engine_type);

        // Already in the engine's cache (possibly from another tool, or the
        // grandfathered shared cache), or dropped into the models dir (mirror
        // fallback / manual install)? Done.
        if self.cached_path_for(model_info).is_some() || self.models_dir.join(&filename).exists() {
            self.update_download_status()?;
            let _ = self.app_handle.emit("model-download-complete", &model_id);
            return Ok(());
        }

        // KB-045: claim the download slot BEFORE marking anything. A live
        // transfer already owning this model id means this caller is a
        // duplicate start (double-click, two surfaces): return Ok without
        // touching state - the live transfer's events drive the UI, and
        // overwriting its token would break cancel for it.
        let cancel_token = match self.try_begin_download(&model_id) {
            Some(token) => token,
            None => {
                info!(
                    "Download of {} already in progress; ignoring the duplicate start",
                    model_id
                );
                return Ok(());
            }
        };

        // Guard resets the flag on any error path and removes only this
        // transfer's own token (KB-047).
        let mut cleanup = DownloadCleanup {
            available_models: &self.available_models,
            cancel_flags: &self.cancel_flags,
            model_id: model_id.clone(),
            token: cancel_token.clone(),
            disarmed: false,
        };

        info!(
            "Downloading HF model {} from {}@{} ({})",
            model_id, repo_id, revision, filename
        );

        // hf-hub has no working internal retry (its retry knobs are hardcoded
        // to zero), so a single transient fault - dropped connection, a 429
        // from the resolve endpoint, a CDN blip - would otherwise fail the
        // whole download. Each attempt resumes from the `.sync.part`
        // committed-offset marker, so a retry only re-fetches what the failed
        // attempt hadn't finished.
        // Start moderately parallel for normal-network throughput, then stay
        // sequential after the first failure. Eight simultaneous connections
        // were all reset on an affected network in #1579, while one stream
        // succeeded; four is a less aggressive fast path, and every retry uses
        // the known-compatible request pattern.
        const ATTEMPT_STREAMS: [usize; 4] = [4, 1, 1, 1];
        let mut attempt: usize = 1;
        let hf_error = loop {
            let stream_count = ATTEMPT_STREAMS[attempt - 1];
            info!(
                "HF download attempt {}/{} for {} using {} concurrent stream(s)",
                attempt,
                ATTEMPT_STREAMS.len(),
                model_id,
                stream_count
            );

            // Fresh client per attempt so a wedged connection from the previous
            // try can't poison the retry. The cache dir routes LLM downloads
            // to the dedicated llm-models root (with_cache_dir overrides the
            // env-resolved default; identical behavior for voice models).
            let api = ApiBuilder::from_env()
                // Ignore cached and environment-provided credentials. A stale token
                // can make otherwise-public downloads fail authentication.
                .with_token(None)
                .with_progress(false)
                .with_max_files(stream_count)
                .with_cache_dir(download_cache_dir.clone())
                .build()
                .map_err(|e| anyhow::anyhow!("Failed to init Hugging Face API: {}", e))?;
            let repo = api.repo(Repo::with_revision(
                repo_id.clone(),
                RepoType::Model,
                revision.clone(),
            ));
            let progress = HfDownloadProgress::new(self.app_handle.clone(), model_id.clone());

            // hf-hub has no internal timeouts, so a wedged connection would
            // otherwise hang this attempt forever and neither the retry loop
            // nor the mirror fallback would ever fire. The watchdog cancels a
            // per-attempt child token when progress goes stale; a user cancel
            // on the parent propagates through the same child.
            let attempt_token = cancel_token.child_token();
            let watchdog = tokio::spawn({
                let probe = progress.clone();
                let attempt_token = attempt_token.clone();
                async move {
                    loop {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        if attempt_token.is_cancelled() {
                            break;
                        }
                        if probe.last_activity().elapsed() > DOWNLOAD_STALL_TIMEOUT {
                            attempt_token.cancel();
                            break;
                        }
                    }
                }
            });
            // hf-hub only observes its token inside the chunk loop - the
            // metadata/resolve request and cache lock run before it, so a hang
            // there would ignore the cancel entirely. Race the whole future
            // against the token: on cancel, grant a short grace so an attempt
            // that IS in the chunk loop can unwind gracefully (committing the
            // `.sync.part` resume offset), then drop the future outright,
            // which aborts whatever request it was wedged in.
            let mut download = std::pin::pin!(repo.download_with_progress_cancellable(
                &filename,
                progress,
                attempt_token.clone()
            ));
            let result = tokio::select! {
                r = &mut download => r,
                _ = attempt_token.cancelled() => {
                    match tokio::time::timeout(Duration::from_secs(5), &mut download).await {
                        Ok(r) => r,
                        Err(_) => Err(hf_hub::api::tokio::ApiError::Cancelled),
                    }
                }
            };
            watchdog.abort();

            match result {
                Ok(_) => break None,
                Err(hf_hub::api::tokio::ApiError::Cancelled) if cancel_token.is_cancelled() => {
                    // User cancelled. hf-hub leaves the partially downloaded
                    // `.sync.part` in the shared cache, so a later attempt resumes
                    // instead of restarting. The guard resets is_downloading and
                    // drops the token; `cancel_download` already emitted
                    // `model-download-cancelled`.
                    info!("HF download cancelled for: {}", model_id);
                    return Ok(());
                }
                Err(hf_hub::api::tokio::ApiError::Cancelled) => {
                    let err = anyhow::anyhow!(
                        "transfer stalled: no progress for {}s",
                        DOWNLOAD_STALL_TIMEOUT.as_secs()
                    );
                    // A parallel attempt may be what wedged the network. Give
                    // the connection pool a brief pause, then retry once using
                    // the known-compatible single-stream path. A sequential
                    // stall already cost DOWNLOAD_STALL_TIMEOUT, so further
                    // retries would likely just repeat it - use the mirror.
                    if stream_count == 1 || attempt >= ATTEMPT_STREAMS.len() {
                        break Some(err);
                    }
                    let delay = Duration::from_secs(1_u64 << attempt);
                    warn!(
                        "HF download attempt {}/{} stalled for {} using {} concurrent stream(s); retrying with {} stream(s) in {}s",
                        attempt,
                        ATTEMPT_STREAMS.len(),
                        model_id,
                        stream_count,
                        ATTEMPT_STREAMS[attempt],
                        delay.as_secs()
                    );
                    tokio::select! {
                        _ = tokio::time::sleep(delay) => {}
                        _ = cancel_token.cancelled() => {
                            info!("HF download cancelled for: {}", model_id);
                            return Ok(());
                        }
                    }
                    attempt += 1;
                }
                Err(e) => {
                    // {:?} keeps the error source chain (reset vs TLS vs timeout);
                    // Display truncates it to "error sending request".
                    let err = anyhow::anyhow!("{:?}", e);
                    if attempt >= ATTEMPT_STREAMS.len() {
                        break Some(err);
                    }
                    let delay = Duration::from_secs(1_u64 << attempt);
                    warn!(
                        "HF download attempt {}/{} failed for {} using {} concurrent stream(s): {}; retrying with {} stream(s) in {}s",
                        attempt,
                        ATTEMPT_STREAMS.len(),
                        model_id,
                        stream_count,
                        err,
                        ATTEMPT_STREAMS[attempt],
                        delay.as_secs()
                    );
                    tokio::select! {
                        _ = tokio::time::sleep(delay) => {}
                        _ = cancel_token.cancelled() => {
                            info!("HF download cancelled for: {}", model_id);
                            return Ok(());
                        }
                    }
                    attempt += 1;
                }
            }
        };

        if let Some(hf_error) = hf_error {
            // `attempt`, not the schedule length: a sequential stall breaks out early.
            error!(
                "HF download failed for {} after {} attempt(s): {:?}",
                model_id, attempt, hf_error
            );
            let mirrors = crate::catalog::mirror_fallbacks(&model_id);
            if mirrors.is_empty() {
                return Err(anyhow::anyhow!(
                    "Hugging Face download failed after {} attempt(s): {}",
                    attempt,
                    hf_error
                ));
            }
            let mut completed = false;
            for mirror in &mirrors {
                info!("Falling back to mirror for {}: {}", model_id, mirror.url);
                match self
                    .download_from_mirror(&model_id, &filename, mirror, cancel_token.clone())
                    .await
                {
                    Ok(true) => {
                        completed = true;
                        break;
                    }
                    Ok(false) => {
                        info!("Mirror download cancelled for: {}", model_id);
                        return Ok(());
                    }
                    Err(e) => {
                        warn!(
                            "Mirror download failed for {} from {}: {:?}",
                            model_id, mirror.url, e
                        );
                    }
                }
            }
            if !completed {
                return Err(anyhow::anyhow!(
                    "Download failed from Hugging Face ({}) and {} mirror(s)",
                    hf_error,
                    mirrors.len()
                ));
            }
        }

        // KB-171 residual: a user-added repo has no catalog trust anchor, so
        // the download verifies against the Hub's own LFS digest for the
        // exact pinned revision instead. This gate sits at the single funnel
        // every HF download goes through, so the voice add flow, the
        // post-process LLM add flow, and plain redownloads of user-added
        // entries are all covered. Catalog entries keep their own anchors
        // (the post-process command's post-download check, the mirror
        // fallback's catalog sha) and skip this. Files the Hub lists
        // without an LFS digest, and a digest listing that itself fails,
        // are logged and left unverified: no anchor exists to fail against.
        // Only bytes this call fetched are at stake - the entry short
        // circuit above already returned when the artifact pre-existed.
        if !Self::has_static_trust_anchor(&model_id, &repo_id, &filename) {
            match hf_add::hf_file_sha256(&repo_id, &revision, &filename).await {
                Some(expected) => {
                    let _ = self.app_handle.emit("model-verification-started", &model_id);
                    let verified = if let Some(pointer) = self.cached_path_for(model_info) {
                        let id = model_id.clone();
                        let path = pointer.clone();
                        let digest = expected.clone();
                        tokio::task::spawn_blocking(move || {
                            Self::verify_user_added_download(&path, &digest, &id)
                        })
                        .await
                        .map_err(|e| anyhow::anyhow!("SHA256 task panicked: {}", e))?
                    } else {
                        warn!(
                            "no landed artifact to verify for {}; skipping the digest check",
                            model_id
                        );
                        Ok(())
                    };
                    // Same pairing as the HTTP path's verify_file_with_events:
                    // completed only lands on success, so the store's
                    // verifying flag never outlives a refused download.
                    if verified.is_ok() {
                        let _ = self.app_handle.emit("model-verification-completed", &model_id);
                    }
                    verified?;
                }
                None => warn!(
                    "KB-171: no Hub digest available for {} at revision {}; download left unverified",
                    model_id, revision
                ),
            }
        }

        cleanup.disarmed = true;
        self.update_download_status()?;
        // KB-047: owner-checked removal (disarmed above, so this is the
        // success path's own cleanup): a token that is no longer this
        // transfer's must belong to a newer live download.
        Self::remove_token_if_owner(
            &mut self.cancel_flags.lock().unwrap(),
            &model_id,
            &cancel_token,
        );
        // KB-230 belt-and-braces: delete_model cancels this transfer's
        // token before removing files, but a final-chunk attempt can
        // still complete after the delete - hf-hub reports Ok even when
        // the repo dir (and the `.sync_part` with it) was removed from
        // under the transfer. A completion event for a model whose
        // registry entry is gone (custom / alternate-quant deletes
        // remove it synchronously) or whose artifact never landed (the
        // same probe as the entry check above) must not reach the
        // footer's auto-select; the log line stays quiet because the
        // delete already told the UI everything.
        let still_registered = self
            .available_models
            .lock()
            .unwrap()
            .contains_key(&model_id);
        let artifact_landed =
            self.cached_path_for(model_info).is_some() || self.models_dir.join(&filename).exists();
        if Self::download_complete_event_allowed(still_registered, artifact_landed) {
            let _ = self.app_handle.emit("model-download-complete", &model_id);
            info!("HF model {} downloaded", model_id);
        } else {
            warn!(
                "HF download of {} finished after the model was deleted; not emitting completion",
                model_id
            );
        }
        Ok(())
    }

    /// Direct-HTTP download of a catalog model's file from a mirror into the
    /// models dir (HF-model resolution accepts that location too). Returns
    /// `Ok(true)` on completion, `Ok(false)` if cancelled (partial kept).
    async fn download_from_mirror(
        &self,
        model_id: &str,
        filename: &str,
        mirror: &crate::catalog::MirrorFile,
        cancel_token: Arc<CancellationToken>,
    ) -> Result<bool> {
        fs::create_dir_all(&self.models_dir)?;
        let model_path = self.models_dir.join(filename);
        let partial_path = self.models_dir.join(format!("{}.partial", filename));

        if model_path.exists() {
            return Ok(true);
        }

        match self
            .download_http_resumable(
                model_id,
                &mirror.url,
                &partial_path,
                Some(mirror.size_bytes),
                Some(&mirror.sha256),
                &cancel_token,
            )
            .await?
        {
            HttpDownloadOutcome::Cancelled => Ok(false),
            HttpDownloadOutcome::Completed => {
                fs::rename(&partial_path, &model_path)?;
                info!(
                    "Mirror download of {} completed and verified ({:?})",
                    model_id, model_path
                );
                Ok(true)
            }
        }
    }

    pub async fn download_model(&self, model_id: &str) -> Result<()> {
        let model_info = {
            let models = self.available_models.lock().unwrap();
            models.get(model_id).cloned()
        };

        let model_info =
            model_info.ok_or_else(|| anyhow::anyhow!("Model not found: {}", model_id))?;

        let (url, expected_sha256) = match &model_info.source {
            ModelSource::Url { url, sha256 } => (url.clone(), sha256.clone()),
            ModelSource::HuggingFace { repo_id, revision } => {
                return self
                    .download_hf_model(&model_info, repo_id.clone(), revision.clone())
                    .await;
            }
            ModelSource::Local => {
                return Err(anyhow::anyhow!("No download source for model"));
            }
        };
        let model_path = self.models_dir.join(&model_info.filename);
        let partial_path = self
            .models_dir
            .join(format!("{}.partial", &model_info.filename));

        // Don't download if complete version already exists
        if model_path.exists() {
            // Clean up any partial file that might exist
            if partial_path.exists() {
                let _ = fs::remove_file(&partial_path);
            }
            self.update_download_status()?;
            return Ok(());
        }

        // KB-045: claim the download slot BEFORE marking anything; a
        // duplicate start (the model already has a live transfer) returns
        // Ok without touching state, and the live transfer keeps its token.
        let cancel_token = match self.try_begin_download(model_id) {
            Some(token) => token,
            None => {
                info!(
                    "Download of {} already in progress; ignoring the duplicate start",
                    model_id
                );
                return Ok(());
            }
        };

        // Guard ensures is_downloading and cancel_flags are cleaned up on every
        // error path, removing only this transfer's own token (KB-047).
        // Disarmed only on success (which sets is_downloaded = true).
        let mut cleanup = DownloadCleanup {
            available_models: &self.available_models,
            cancel_flags: &self.cancel_flags,
            model_id: model_id.to_string(),
            token: cancel_token.clone(),
            disarmed: false,
        };

        // URL sources carry no authoritative size, so the helper falls back to
        // the server's content-length for progress and completeness checks.
        match self
            .download_http_resumable(
                model_id,
                &url,
                &partial_path,
                None,
                expected_sha256.as_deref(),
                &cancel_token,
            )
            .await?
        {
            HttpDownloadOutcome::Cancelled => {
                info!("Download cancelled for: {}", model_id);
                // Keep partial file for resume functionality.
                // Guard handles is_downloading + cancel_flags cleanup on drop.
                return Ok(());
            }
            HttpDownloadOutcome::Completed => {}
        }

        // Handle directory-based models (extract tar.gz) vs file-based models
        if model_info.is_directory {
            // Track that this model is being extracted
            {
                let mut extracting = self.extracting_models.lock().unwrap();
                extracting.insert(model_id.to_string());
            }

            // Emit extraction started event
            let _ = self.app_handle.emit("model-extraction-started", model_id);
            info!("Extracting archive for directory-based model: {}", model_id);

            // Use a temporary extraction directory to ensure atomic operations
            let temp_extract_dir = self
                .models_dir
                .join(format!("{}.extracting", &model_info.filename));
            let final_model_dir = self.models_dir.join(&model_info.filename);

            // Clean up any previous incomplete extraction
            if temp_extract_dir.exists() {
                let _ = fs::remove_dir_all(&temp_extract_dir);
            }

            // Create temporary extraction directory
            fs::create_dir_all(&temp_extract_dir)?;

            // Open the downloaded tar.gz file
            let tar_gz = File::open(&partial_path)?;
            let tar = GzDecoder::new(tar_gz);
            let mut archive = Archive::new(tar);

            // Extract to the temporary directory first
            archive.unpack(&temp_extract_dir).map_err(|e| {
                let error_msg = format!("Failed to extract archive: {}", e);
                // Clean up failed extraction
                let _ = fs::remove_dir_all(&temp_extract_dir);
                // Delete the corrupt partial file so the next download attempt starts fresh
                // instead of resuming from a broken archive (issue #858).
                let _ = fs::remove_file(&partial_path);
                // Remove from extracting set
                {
                    let mut extracting = self.extracting_models.lock().unwrap();
                    extracting.remove(model_id);
                }
                let _ = self.app_handle.emit(
                    "model-extraction-failed",
                    &serde_json::json!({
                        "model_id": model_id,
                        "error": error_msg
                    }),
                );
                anyhow::anyhow!(error_msg)
            })?;

            // Find the actual extracted directory (archive might have a nested structure)
            let extracted_dirs: Vec<_> = fs::read_dir(&temp_extract_dir)?
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false))
                .collect();

            if extracted_dirs.len() == 1 {
                // Single directory extracted, move it to the final location
                let source_dir = extracted_dirs[0].path();
                if final_model_dir.exists() {
                    fs::remove_dir_all(&final_model_dir)?;
                }
                fs::rename(&source_dir, &final_model_dir)?;
                // Clean up temp directory
                let _ = fs::remove_dir_all(&temp_extract_dir);
            } else {
                // Multiple items or no directories, rename the temp directory itself
                if final_model_dir.exists() {
                    fs::remove_dir_all(&final_model_dir)?;
                }
                fs::rename(&temp_extract_dir, &final_model_dir)?;
            }

            info!("Successfully extracted archive for model: {}", model_id);
            // Remove from extracting set
            {
                let mut extracting = self.extracting_models.lock().unwrap();
                extracting.remove(model_id);
            }
            // Emit extraction completed event
            let _ = self.app_handle.emit("model-extraction-completed", model_id);

            // Remove the downloaded tar.gz file
            let _ = fs::remove_file(&partial_path);
        } else {
            // Move partial file to final location for file-based models
            fs::rename(&partial_path, &model_path)?;
        }

        // Disarm the guard - success path does its own cleanup because it
        // additionally sets is_downloaded = true.
        cleanup.disarmed = true;
        {
            let mut models = self.available_models.lock().unwrap();
            if let Some(model) = models.get_mut(model_id) {
                model.is_downloading = false;
                model.is_downloaded = true;
                model.partial_size = 0;
            }
        }
        // KB-047: owner-checked removal (the guard is disarmed on this
        // success path): never yank a newer live transfer's token.
        Self::remove_token_if_owner(
            &mut self.cancel_flags.lock().unwrap(),
            model_id,
            &cancel_token,
        );

        // KB-230 belt-and-braces: a model deleted mid-download (delete
        // cancels this transfer first, but the final chunk can still
        // complete) must not announce completion - the registry entry is
        // gone for custom deletes, and the artifact can have been removed
        // with the delete. Suppressed quietly; the delete already told
        // the UI everything.
        let still_registered = self.available_models.lock().unwrap().contains_key(model_id);
        if Self::download_complete_event_allowed(still_registered, model_path.exists()) {
            let _ = self.app_handle.emit("model-download-complete", model_id);
            info!(
                "Successfully downloaded model {} to {:?}",
                model_id, model_path
            );
        } else {
            warn!(
                "Download of {} finished after the model was deleted; not emitting completion",
                model_id
            );
        }

        Ok(())
    }

    pub fn delete_model(&self, model_id: &str) -> Result<()> {
        debug!("ModelManager: delete_model called for: {}", model_id);

        let model_info = {
            let models = self.available_models.lock().unwrap();
            models.get(model_id).cloned()
        };

        let model_info =
            model_info.ok_or_else(|| anyhow::anyhow!("Model not found: {}", model_id))?;

        // KB-230: abort any in-flight transfer for this model BEFORE its
        // files are removed. Without the cancel, hf-hub keeps writing to
        // the unlinked `.sync_part` and its final attempt can still
        // report Ok - the completion path would then emit
        // `model-download-complete` for a model the operator just deleted
        // (tripping the footer auto-select), and the URL path fails on
        // the vanished `.partial` and surfaces a spurious
        // `model-download-failed`. Cancelling the token unwinds both
        // paths through their Cancelled arms, which emit nothing.
        // Deliberately quiet: no `model-download-cancelled` event (the
        // delete is the user-visible outcome), and the DownloadCleanup
        // guard still resets `is_downloading` when the transfer task
        // unwinds.
        let in_flight = self.cancel_flags.lock().unwrap().get(model_id).cloned();
        if let Some(token) = in_flight {
            token.cancel();
            info!(
                "Cancelled in-flight download for deleted model: {}",
                model_id
            );
        }

        debug!("ModelManager: Found model info: {:?}", model_info);

        if let ModelSource::HuggingFace { repo_id, .. } = &model_info.source {
            let is_alternate_quant =
                Self::is_catalog_alternate_quant(repo_id, &model_info.filename);
            let mut deleted = false;
            if is_alternate_quant {
                // Only this quant's own file: the snapshot pointer and its
                // blob, resolved through the engine's own caches (the llm
                // cache first for LocalLlm entries). The default (and any
                // other quants) survive in the cache - the entry never owned
                // more than its one file.
                deleted |= self.delete_cached_file_for(&model_info);
            } else if let Some(file) = self.cached_path_for(&model_info) {
                // Cached at <cache>/models--org--name/snapshots/<rev>/<file>; remove
                // the whole repo dir (blobs + refs + snapshots). Per product decision,
                // delete hard-removes from the shared HF cache (or the dedicated
                // llm cache, for post-process models).
                if let Some(repo_dir) = file.ancestors().nth(3) {
                    if repo_dir
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("models--"))
                    {
                        info!("Deleting HF cache repo at: {:?}", repo_dir);
                        fs::remove_dir_all(repo_dir)?;
                        deleted = true;
                    }
                }
            }
            // Also remove a models-dir copy (mirror fallback / manual drop-in)
            // and any resumable partial next to it.
            for path in [
                self.models_dir.join(&model_info.filename),
                self.models_dir
                    .join(format!("{}.partial", &model_info.filename)),
            ] {
                if path.exists() {
                    info!("Deleting model file at: {:?}", path);
                    fs::remove_file(&path)?;
                    deleted = true;
                }
            }
            // Files already missing (e.g. removed outside Handy) is not a failure -
            // deleting is idempotent, so this still needs to fall through and clear
            // the stale "Downloaded" entry rather than erroring out and leaving it stuck.
            if !deleted {
                debug!(
                    "ModelManager: no HF cache/model files found on disk for {}; clearing stale entry",
                    model_id
                );
            }
            // Alternate-quant entries are discovery-created (the catalog only
            // seeds defaults), so deleting one un-discovers it rather than
            // leaving a permanent "(Q4_K_M)" row in the list.
            if is_alternate_quant {
                self.available_models.lock().unwrap().remove(model_id);
            }
            self.update_download_status()?;
            let _ = self.app_handle.emit("model-deleted", model_id);
            return Ok(());
        }

        let model_path = self.models_dir.join(&model_info.filename);
        let partial_path = self
            .models_dir
            .join(format!("{}.partial", &model_info.filename));
        debug!("ModelManager: Model path: {:?}", model_path);
        debug!("ModelManager: Partial path: {:?}", partial_path);

        let mut deleted_something = false;

        if model_info.is_directory {
            // Delete complete model directory if it exists
            if model_path.exists() && model_path.is_dir() {
                info!("Deleting model directory at: {:?}", model_path);
                fs::remove_dir_all(&model_path)?;
                info!("Model directory deleted successfully");
                deleted_something = true;
            }
        } else {
            // Delete complete model file if it exists
            if model_path.exists() {
                info!("Deleting model file at: {:?}", model_path);
                fs::remove_file(&model_path)?;
                info!("Model file deleted successfully");
                deleted_something = true;
            }
        }

        // Delete partial file if it exists (same for both types)
        if partial_path.exists() {
            info!("Deleting partial file at: {:?}", partial_path);
            fs::remove_file(&partial_path)?;
            info!("Partial file deleted successfully");
            deleted_something = true;
        }

        // Files already missing (e.g. removed outside Handy) is not a failure -
        // deleting is idempotent, so this still needs to fall through and clear
        // the stale "Downloaded" entry rather than erroring out and leaving it stuck.
        if !deleted_something {
            debug!(
                "ModelManager: no files found on disk for {}; clearing stale entry",
                model_id
            );
        }

        // Custom models should be removed from the list entirely since they
        // have no download URL and can't be re-downloaded
        if model_info.is_custom {
            let mut models = self.available_models.lock().unwrap();
            models.remove(model_id);
            debug!("ModelManager: removed custom model from available models");
        } else {
            // Update download status (marks predefined models as not downloaded)
            self.update_download_status()?;
            debug!("ModelManager: download status updated");
        }

        // Emit event to notify UI
        let _ = self.app_handle.emit("model-deleted", model_id);

        Ok(())
    }

    /// Reconcile a model that was advertised as downloaded but whose path has
    /// since disappeared. This is deliberately narrower than a full rescan: it
    /// only runs after a definitive missing-path check and cannot disturb an
    /// unrelated in-flight download.
    fn mark_model_unavailable(&self, model_id: &str) {
        let removed = {
            let mut models = self.available_models.lock().unwrap();
            let should_remove = models
                .get(model_id)
                .is_some_and(Self::disappears_when_missing);
            if should_remove {
                models.remove(model_id);
                true
            } else if let Some(model) = models.get_mut(model_id) {
                model.is_downloaded = false;
                false
            } else {
                return;
            }
        };

        if removed {
            info!("Removing vanished discovered model '{}'", model_id);
        } else {
            info!("Marking model '{}' as unavailable on disk", model_id);
        }
        // Keep the persisted preference here: an already-loaded engine may
        // still be usable, and re-downloading this model should restore it.
        // Startup and explicit Rescan perform the broader selection cleanup.
        let _ = self.app_handle.emit("models-updated", ());
    }

    pub fn get_model_path(&self, model_id: &str) -> Result<PathBuf> {
        let model_info = self
            .get_model_info(model_id)
            .ok_or_else(|| anyhow::anyhow!("Model not found: {}", model_id))?;

        if !model_info.is_downloaded {
            return Err(anyhow::anyhow!("Model not available: {}", model_id));
        }

        // Ensure we don't return partial files/directories
        if model_info.is_downloading {
            return Err(anyhow::anyhow!(
                "Model is currently downloading: {}",
                model_id
            ));
        }

        if let ModelSource::HuggingFace { .. } = &model_info.source {
            if let Some(path) = self.cached_path_for(&model_info) {
                return Ok(path);
            }
            // Mirror-fallback download or manual drop-in in the models dir.
            // The complete file only ever appears after verification, so a
            // stale `.partial` alongside it is leftover noise, not a veto -
            // clear it rather than declaring the model missing.
            let local_path = self.models_dir.join(&model_info.filename);
            if local_path.exists() {
                let partial_path = self
                    .models_dir
                    .join(format!("{}.partial", &model_info.filename));
                if partial_path.exists() {
                    let _ = fs::remove_file(&partial_path);
                }
                return Ok(local_path);
            }
            self.mark_model_unavailable(model_id);
            return Err(anyhow::anyhow!(
                "Complete model file not found in HF cache or models dir: {}",
                model_id
            ));
        }

        let model_path = self.models_dir.join(&model_info.filename);
        let partial_path = self
            .models_dir
            .join(format!("{}.partial", &model_info.filename));

        if model_info.is_directory {
            if !model_path.exists() || !model_path.is_dir() {
                self.mark_model_unavailable(model_id);
                return Err(anyhow::anyhow!(
                    "Complete model directory not found: {}",
                    model_id
                ));
            }
            if partial_path.exists() {
                return Err(anyhow::anyhow!(
                    "Model directory is incomplete: {}",
                    model_id
                ));
            }
            Ok(model_path)
        } else {
            if !model_path.exists() {
                self.mark_model_unavailable(model_id);
                return Err(anyhow::anyhow!(
                    "Complete model file not found: {}",
                    model_id
                ));
            }
            if partial_path.exists() {
                return Err(anyhow::anyhow!("Model file is incomplete: {}", model_id));
            }
            Ok(model_path)
        }
    }

    pub fn cancel_download(&self, model_id: &str) -> Result<()> {
        debug!("ModelManager: cancel_download called for: {}", model_id);

        // KB-047: no registered token means no live download for this
        // model. The old path still cleared is_downloading, re-synced the
        // status registry, and emitted model-download-cancelled - so a
        // stray cancel (a late UI button, a double cancel) reported a
        // cancellation that cancelled nothing and could clear the flag of
        // a download that had just claimed the slot between the checks.
        // A no-op with a quiet log instead: no state, no event, no error.
        let token = {
            let flags = self.cancel_flags.lock().unwrap();
            match flags.get(model_id) {
                Some(token) => token.clone(),
                None => {
                    debug!(
                        "cancel_download for {} with no live download: nothing to do",
                        model_id
                    );
                    return Ok(());
                }
            }
        };

        // Trigger the cancellation token to stop the download. The HF path
        // aborts its in-flight chunk tasks and unwinds promptly; the URL path
        // observes it on the next chunk of its stream loop.
        token.cancel();
        info!("Cancellation token triggered for: {}", model_id);

        // Update state immediately for UI responsiveness
        {
            let mut models = self.available_models.lock().unwrap();
            if let Some(model) = models.get_mut(model_id) {
                model.is_downloading = false;
            }
        }

        // Update download status to reflect current state
        self.update_download_status()?;

        // Emit cancellation event so all UI components can clear their state
        let _ = self.app_handle.emit("model-download-cancelled", model_id);

        info!("Download cancellation initiated for: {}", model_id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::TempDir;

    fn add_cached_model(cache: &Path, repo_id: &str, revision: &str, filename: &str) -> PathBuf {
        let repo_dir = cache.join(format!("models--{}", repo_id.replace('/', "--")));
        let snapshot = repo_dir.join("snapshots").join(revision).join(filename);
        fs::create_dir_all(snapshot.parent().unwrap()).unwrap();
        fs::create_dir_all(repo_dir.join("refs")).unwrap();
        fs::write(repo_dir.join("refs").join(revision), revision).unwrap();
        fs::write(&snapshot, b"model").unwrap();
        snapshot
    }

    /// T23: the built-in local post-process LLM descriptor is present
    /// exactly once even after a double registration attempt (idempotent
    /// startup by construction), and its shape matches the pinned constants.
    #[test]
    fn local_llm_builtin_descriptor_registers_exactly_once() {
        let mut models: HashMap<String, ModelInfo> = HashMap::new();
        ModelManager::register_builtin(&mut models, local_llm_model_info());
        ModelManager::register_builtin(&mut models, local_llm_model_info());
        assert_eq!(
            models
                .values()
                .filter(|m| matches!(m.engine_type, EngineType::LocalLlm))
                .count(),
            1,
            "double registration must not duplicate the entry"
        );

        let info = models.get(crate::local_llm::LOCAL_LLM_MODEL_ID).unwrap();
        assert_eq!(info.id, crate::local_llm::LOCAL_LLM_MODEL_ID);
        assert_eq!(info.name, "Qwen3 0.6B (post-process)");
        assert_eq!(info.filename, "Qwen3-0.6B-Q8_0.gguf");
        assert_eq!(info.size_mb, crate::local_llm::LOCAL_LLM_MODEL_SIZE_MB);
        assert!(!info.is_downloaded);
        assert!(!info.is_custom);
        assert!(!info.supports_streaming);
        assert!(!info.supports_language_selection);
        match &info.source {
            ModelSource::HuggingFace { repo_id, revision } => {
                assert_eq!(repo_id, "Qwen/Qwen3-0.6B-GGUF");
                assert_eq!(revision, crate::local_llm::LOCAL_LLM_MODEL_REVISION);
            }
            other => panic!("expected a pinned HuggingFace source, got {:?}", other),
        }
        assert!(!info.supported_languages.is_empty());
    }

    /// Registering the LLM catalog seeds one LocalLlm entry per catalog
    /// model beside the pinned builtin; the Qwen3-0.6B entry folds onto the
    /// pinned id and the builtin's register_builtin overwrite keeps the
    /// pinned identity (name and pinned size), never a duplicate row.
    #[test]
    fn llm_catalog_registration_adds_entries_and_keeps_the_pinned_identity() {
        let mut models: HashMap<String, ModelInfo> = HashMap::new();
        ModelManager::register_llm_catalog(&mut models);
        let seeded = models.len();
        assert_eq!(
            seeded,
            crate::catalog::llm::LLM_CATALOG.len(),
            "one entry per catalog model"
        );

        // The builtin registration afterwards overwrites the shared id in
        // place (still exactly one row) with the pinned shape.
        ModelManager::register_builtin(&mut models, local_llm_model_info());
        assert_eq!(models.len(), seeded);
        let pinned = models
            .get(crate::local_llm::LOCAL_LLM_MODEL_ID)
            .expect("the pinned id is present exactly once");
        assert_eq!(pinned.name, local_llm_model_info().name);
        assert_eq!(pinned.size_mb, crate::local_llm::LOCAL_LLM_MODEL_SIZE_MB);

        // Every entry is LocalLlm (the ASR filter excludes them all) and
        // carries the catalog's pinned revision.
        for info in models.values() {
            assert!(matches!(info.engine_type, EngineType::LocalLlm));
            assert!(!is_asr_model(info));
            match &info.source {
                ModelSource::HuggingFace { revision, .. } => assert_eq!(revision.len(), 40),
                other => panic!("catalog LLM entries are HF-sourced, got {:?}", other),
            }
        }

        // And the ASR filter keeps passing real ASR engines.
        let mut asr = local_llm_model_info();
        asr.engine_type = EngineType::TranscribeCpp;
        assert!(is_asr_model(&asr));
    }

    /// The dedicated llm-models cache is the FIRST lookup for LocalLlm
    /// entries with the shared caches as grandfather fallback, while voice
    /// models never see the llm cache at all (caches_for_engine, pure).
    #[test]
    fn caches_for_engine_routes_llm_models_to_the_dedicated_cache_first() {
        let tmp = TempDir::new().unwrap();
        let llm_cache = Cache::new(tmp.path().join("llm-models"));
        // An LLM blob in the dedicated cache.
        add_cached_model(
            tmp.path().join("llm-models").as_path(),
            "org/llm",
            "rev1",
            "m.gguf",
        );

        let llm_caches = caches_for_engine(&EngineType::LocalLlm, &llm_cache);
        assert!(
            hf_cached_path_in(&llm_caches, "org/llm", "rev1", "m.gguf").is_some(),
            "LocalLlm entries resolve through the dedicated cache"
        );
        let voice_caches = caches_for_engine(&EngineType::TranscribeCpp, &llm_cache);
        assert!(
            hf_cached_path_in(&voice_caches, "org/llm", "rev1", "m.gguf").is_none(),
            "voice lookups never read the llm cache"
        );
    }

    /// LLM catalog alternate quants get the same delete semantics as ASR
    /// alternates: a non-default quant file deletes only its own blob,
    /// while the default (and every other repo) is untouched.
    #[test]
    fn llm_catalog_alternate_quants_delete_only_their_own_file() {
        // Q8_0 is an alternate (default is Q4_K_M) for the Qwen3-1.7B entry.
        assert!(ModelManager::is_catalog_alternate_quant(
            "unsloth/Qwen3-1.7B-GGUF",
            "Qwen3-1.7B-Q8_0.gguf"
        ));
        // The default quant is NOT an alternate.
        assert!(!ModelManager::is_catalog_alternate_quant(
            "unsloth/Qwen3-1.7B-GGUF",
            "Qwen3-1.7B-Q4_K_M.gguf"
        ));
        // The pinned model's file is a catalog default, not an alternate.
        assert!(!ModelManager::is_catalog_alternate_quant(
            "Qwen/Qwen3-0.6B-GGUF",
            "Qwen3-0.6B-Q8_0.gguf"
        ));

        // End to end against a synthetic dedicated cache: deleting the
        // alternate's pointer leaves the default's file and an unrelated
        // ASR repo untouched (the pinned mirror of the ASR behavior at
        // delete_hf_cache_file).
        let tmp = TempDir::new().unwrap();
        let llm_root = tmp.path().join("llm-models");
        let alt = add_cached_model(
            &llm_root,
            "unsloth/Qwen3-1.7B-GGUF",
            "rev1",
            "Qwen3-1.7B-Q8_0.gguf",
        );
        let default = add_cached_model(
            &llm_root,
            "unsloth/Qwen3-1.7B-GGUF",
            "rev1",
            "Qwen3-1.7B-Q4_K_M.gguf",
        );
        assert!(ModelManager::remove_cache_pointer(&alt));
        assert!(!alt.exists(), "the alternate's own pointer is gone");
        assert!(default.exists(), "the default quant survives");
        assert!(
            llm_root.join("models--unsloth--Qwen3-1.7B-GGUF").is_dir(),
            "the repo (refs, snapshots) survives an alternate delete"
        );
    }

    /// The llm cache scan mirrors the shared-cache scan: catalog files
    /// surface with catalog metadata (alternates with the quant-suffixed
    /// name), unknown LLM archs register as user-style entries, and ASR
    /// GGUFs dropped into the llm cache are ignored - as are LLM GGUFs in
    /// the SHARED cache, which the ASR scan refuses (the two worlds stay
    /// disjoint).
    #[test]
    fn llm_cache_discovery_surfaces_only_llm_architectries() {
        fn gguf_with_arch(path: &Path, arch: &str, context: Option<u32>) {
            let mut out: Vec<u8> = Vec::new();
            out.extend_from_slice(&0x4655_4747u32.to_le_bytes());
            out.extend_from_slice(&3u32.to_le_bytes());
            out.extend_from_slice(&0u64.to_le_bytes());
            let kv_count: u64 = if context.is_some() { 3 } else { 1 };
            out.extend_from_slice(&kv_count.to_le_bytes());
            let push_str = |out: &mut Vec<u8>, key: &str, val: &str| {
                out.extend_from_slice(&(key.len() as u64).to_le_bytes());
                out.extend_from_slice(key.as_bytes());
                out.extend_from_slice(&8u32.to_le_bytes());
                out.extend_from_slice(&(val.len() as u64).to_le_bytes());
                out.extend_from_slice(val.as_bytes());
            };
            push_str(&mut out, "general.architecture", arch);
            if let Some(ctx) = context {
                let key = format!("{arch}.context_length");
                out.extend_from_slice(&(key.len() as u64).to_le_bytes());
                out.extend_from_slice(key.as_bytes());
                out.extend_from_slice(&4u32.to_le_bytes()); // U32
                out.extend_from_slice(&ctx.to_le_bytes());
                push_str(&mut out, "general.name", "Custom LLM");
            }
            fs::write(path, out).unwrap();
        }

        let tmp = TempDir::new().unwrap();
        let llm_root = tmp.path().join("llm-models");

        // A catalog alternate quant on disk.
        let qwen_repo = llm_root.join("models--unsloth--Qwen3-1.7B-GGUF/snapshots/abc");
        fs::create_dir_all(&qwen_repo).unwrap();
        fs::create_dir_all(llm_root.join("models--unsloth--Qwen3-1.7B-GGUF/refs")).unwrap();
        fs::write(
            llm_root.join("models--unsloth--Qwen3-1.7B-GGUF/refs/main"),
            "abc",
        )
        .unwrap();
        gguf_with_arch(&qwen_repo.join("Qwen3-1.7B-Q8_0.gguf"), "qwen3", None);

        // A user-style LLM repo with a context length in its header.
        let custom_repo = llm_root.join("models--org--custom-llm/snapshots/def");
        fs::create_dir_all(&custom_repo).unwrap();
        fs::create_dir_all(llm_root.join("models--org--custom-llm/refs")).unwrap();
        fs::write(llm_root.join("models--org--custom-llm/refs/main"), "def").unwrap();
        gguf_with_arch(&custom_repo.join("custom-Q4_K_M.gguf"), "llama", Some(8192));

        // An ASR GGUF that does not belong here.
        let whisper_repo = llm_root.join("models--org--whisper-gguf/snapshots/xyz");
        fs::create_dir_all(&whisper_repo).unwrap();
        fs::create_dir_all(llm_root.join("models--org--whisper-gguf/refs")).unwrap();
        fs::write(llm_root.join("models--org--whisper-gguf/refs/main"), "xyz").unwrap();
        gguf_with_arch(&whisper_repo.join("whisper-small.gguf"), "whisper", None);

        let mut models: HashMap<String, ModelInfo> = HashMap::new();
        ModelManager::discover_llm_cache_models(&llm_root, &mut models);
        assert_eq!(models.len(), 2, "only the two LLM archs surface");

        // Catalog metadata for the alternate quant, quant-suffixed name.
        let alt = models
            .get("unsloth/Qwen3-1.7B-GGUF/Qwen3-1.7B-Q8_0.gguf")
            .expect("catalog alternate surfaces");
        assert!(
            alt.name.contains("Q8_0"),
            "alternate name carries the quant"
        );
        assert!(alt.is_downloaded);
        assert!(!alt.is_custom, "catalog entries are never custom");

        // The user-style entry with its probed context registered for the
        // swap runner.
        let custom = models
            .get("org/custom-llm/custom-Q4_K_M.gguf")
            .expect("user-added LLM surfaces");
        assert!(matches!(custom.engine_type, EngineType::LocalLlm));
        assert!(custom.is_custom);
        assert_eq!(
            crate::catalog::llm::context_tokens_for(&custom.id),
            8192,
            "the GGUF's own context_length is registered"
        );

        assert!(models.get("org/whisper-gguf/whisper-small.gguf").is_none());
    }

    #[test]
    fn test_hf_cached_path_falls_back_to_legacy_cache() {
        let active = TempDir::new().unwrap();
        let legacy = TempDir::new().unwrap();
        let expected = add_cached_model(
            legacy.path(),
            "handy-computer/test-model",
            "old-revision",
            "model.gguf",
        );
        let caches = vec![
            Cache::new(active.path().to_path_buf()),
            Cache::new(legacy.path().to_path_buf()),
        ];

        assert_eq!(
            hf_cached_path_in(
                &caches,
                "handy-computer/test-model",
                "old-revision",
                "model.gguf"
            ),
            Some(expected)
        );
    }

    #[test]
    fn test_hf_cached_path_prefers_active_cache() {
        let active = TempDir::new().unwrap();
        let legacy = TempDir::new().unwrap();
        let expected = add_cached_model(
            active.path(),
            "handy-computer/test-model",
            "revision",
            "model.gguf",
        );
        add_cached_model(
            legacy.path(),
            "handy-computer/test-model",
            "revision",
            "model.gguf",
        );
        let caches = vec![
            Cache::new(active.path().to_path_buf()),
            Cache::new(legacy.path().to_path_buf()),
        ];

        assert_eq!(
            hf_cached_path_in(
                &caches,
                "handy-computer/test-model",
                "revision",
                "model.gguf"
            ),
            Some(expected)
        );
    }

    #[test]
    fn test_effective_language_falls_back_to_canonical_chinese() {
        let languages = vec!["zh-Hant".to_string()];

        assert_eq!(effective_language("auto", &languages, false), "zh");
    }

    /// The Hinglish picker value carries its script intent in the subtag;
    /// base-language matching resolves it to the model's own "hi" code,
    /// which the run plan then forces. Passes today; pinned so it cannot
    /// regress (spec F7).
    #[test]
    fn hinglish_script_intent_base_matches_hi_model() {
        let languages = vec!["en".to_string(), "hi".to_string()];
        assert_eq!(effective_language("hi-Latn", &languages, true), "hi");
        // Detection never wins over a concrete usable intent.
        assert_eq!(effective_language("hi-Latn", &languages, false), "hi");
    }

    #[test]
    fn test_effective_language_resolves_bare_intent_to_concrete_locale() {
        // A model advertising full BCP-47 locales (e.g. Nemotron Streaming):
        // a bare intent must resolve to the exact code the engine expects, not
        // be handed back as the bare form the prompt table may not contain.
        let languages = vec![
            "en-US".to_string(),
            "en-GB".to_string(),
            "es-ES".to_string(),
            "zh-CN".to_string(),
            "ja-JP".to_string(),
        ];

        assert_eq!(effective_language("en", &languages, true), "en-US");
        assert_eq!(effective_language("es", &languages, true), "es-ES");
        // `zh`/`ja` have no bare entry in this model's table; resolve to locale.
        assert_eq!(effective_language("zh", &languages, true), "zh-CN");
        assert_eq!(effective_language("ja", &languages, true), "ja-JP");
        // An unsupported intent still auto-detects when the model can.
        assert_eq!(effective_language("fr", &languages, true), "auto");
    }

    #[test]
    fn test_effective_language_preserves_intent_across_model_code_variants() {
        assert_eq!(effective_language("no", &["nb".to_string()], true), "nb");
        assert_eq!(effective_language("nb", &["no".to_string()], true), "no");
        assert_eq!(effective_language("tl", &["fil".to_string()], true), "fil");
        assert_eq!(effective_language("fil", &["tl".to_string()], true), "tl");
    }

    #[test]
    fn test_effective_language_prefers_exact_norwegian_code() {
        let languages = vec!["no".to_string(), "nb".to_string()];

        assert_eq!(effective_language("nb", &languages, true), "nb");
        assert_eq!(effective_language("no", &languages, true), "no");
    }

    #[test]
    fn test_canonicalize_supported_languages_collapses_chinese_scripts() {
        let languages = canonicalize_supported_languages(
            vec!["en", "zh", "zh-Hans", "zh-Hant", "yue"]
                .into_iter()
                .map(String::from)
                .collect(),
        );

        assert_eq!(languages, vec!["en", "zh", "yue"]);
    }

    fn build_test_gguf_string_metadata(kvs: &[(&str, &str)]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"GGUF");
        out.extend_from_slice(&3u32.to_le_bytes());
        out.extend_from_slice(&0u64.to_le_bytes());
        out.extend_from_slice(&(kvs.len() as u64).to_le_bytes());
        for (key, value) in kvs {
            push_gguf_str(&mut out, key);
            out.extend_from_slice(&8u32.to_le_bytes()); // GGUF string value type.
            push_gguf_str(&mut out, value);
        }
        out
    }

    #[test]
    fn test_discover_custom_transcribe_models() {
        let temp_dir = TempDir::new().unwrap();
        let models_dir = temp_dir.path().to_path_buf();

        // Create test .bin files
        let mut custom_file = File::create(models_dir.join("my-custom-model.bin")).unwrap();
        custom_file.write_all(b"fake model data").unwrap();

        let mut another_file = File::create(models_dir.join("whisper_medical_v2.bin")).unwrap();
        another_file.write_all(b"another fake model").unwrap();

        // Custom GGUF model (also supported by transcribe-cpp)
        let mut gguf_file = File::create(models_dir.join("my-gguf-model.gguf")).unwrap();
        gguf_file
            .write_all(&build_test_gguf_string_metadata(&[(
                "general.name",
                "Friendly GGUF Name",
            )]))
            .unwrap();

        // Create files that should be ignored
        File::create(models_dir.join(".hidden-model.bin")).unwrap(); // Hidden file
        File::create(models_dir.join("readme.txt")).unwrap(); // Non-model file
        File::create(models_dir.join("ggml-small.bin")).unwrap(); // Predefined filename
        File::create(models_dir.join("download.bin.partial")).unwrap(); // Partial download
        fs::create_dir(models_dir.join("some-directory.bin")).unwrap(); // Directory

        // Set up available_models with a predefined Whisper model
        let mut models = HashMap::new();
        models.insert(
            "small".to_string(),
            ModelInfo {
                id: "small".to_string(),
                name: "Whisper Small".to_string(),
                description: "Test".to_string(),
                filename: "ggml-small.bin".to_string(),
                source: ModelSource::Url {
                    url: "https://example.com".to_string(),
                    sha256: None,
                },
                size_mb: 100,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                is_directory: false,
                engine_type: EngineType::TranscribeCpp,
                accuracy_score: 0.5,
                speed_score: 0.5,
                supports_translation: true,
                is_recommended: false,
                supported_languages: vec!["en".to_string()],
                supports_language_selection: true,
                is_custom: false,
                supports_streaming: false,
                // Legacy entry: preserve the historical "Auto offered" behavior.
                // (Catalog GGUFs and on-disk probes derive this from metadata.)
                supports_language_detection: true,
            },
        );

        // Discover custom models
        ModelManager::discover_custom_transcribe_models(&models_dir, &mut models).unwrap();

        // Should have discovered 2 custom models (my-custom-model and whisper_medical_v2)
        assert!(models.contains_key("my-custom-model"));
        assert!(models.contains_key("whisper_medical_v2"));

        // Verify custom model properties
        let custom = models.get("my-custom-model").unwrap();
        assert_eq!(custom.name, "My Custom Model");
        assert_eq!(custom.filename, "my-custom-model.bin");
        assert!(matches!(custom.source, ModelSource::Local)); // Custom models have no remote source
        assert!(custom.is_downloaded);
        assert!(custom.is_custom);
        assert!(ModelManager::disappears_when_missing(custom));
        assert_eq!(custom.accuracy_score, 0.0);
        assert_eq!(custom.speed_score, 0.0);
        assert!(custom.supported_languages.is_empty());

        // Verify underscore handling
        let medical = models.get("whisper_medical_v2").unwrap();
        assert_eq!(medical.name, "Whisper Medical V2");

        // Verify .gguf models are discovered too (extension stripped for the id)
        assert!(models.contains_key("my-gguf-model"));
        let gguf = models.get("my-gguf-model").unwrap();
        assert_eq!(gguf.filename, "my-gguf-model.gguf");
        assert_eq!(gguf.name, "Friendly GGUF Name");
        assert!(gguf.is_custom);
        assert!(matches!(gguf.engine_type, EngineType::TranscribeCpp));

        // Should NOT have discovered hidden, non-model, predefined, partial, or directories
        assert!(!models.contains_key(".hidden-model"));
        assert!(!models.contains_key("readme"));
        assert!(!models.contains_key("download.bin"));
        assert!(!models.contains_key("some-directory"));
    }

    #[test]
    fn test_discover_custom_models_empty_dir() {
        let temp_dir = TempDir::new().unwrap();
        let models_dir = temp_dir.path().to_path_buf();

        let mut models = HashMap::new();
        let count_before = models.len();

        ModelManager::discover_custom_transcribe_models(&models_dir, &mut models).unwrap();

        // No new models should be added
        assert_eq!(models.len(), count_before);
    }

    #[test]
    fn test_discover_custom_models_nonexistent_dir() {
        let models_dir = PathBuf::from("/nonexistent/path/that/does/not/exist");

        let mut models = HashMap::new();
        let count_before = models.len();

        // Should not error, just return Ok
        let result = ModelManager::discover_custom_transcribe_models(&models_dir, &mut models);
        assert!(result.is_ok());
        assert_eq!(models.len(), count_before);
    }

    #[test]
    fn test_catalog_quant_rendering() {
        let desc = ModelDescriptor {
            id: "org/repo/model-Q8_0.gguf".to_string(),
            source: ModelSource::HuggingFace {
                repo_id: "org/repo".to_string(),
                revision: "main".to_string(),
            },
            name: "Model".to_string(),
            description: "desc".to_string(),
            engine_type: EngineType::TranscribeCpp,
            caps: CapabilityProbe::default(),
            files: vec![
                QuantFile {
                    filename: "model-Q4_K_M.gguf".to_string(),
                    quant: "Q4_K_M".to_string(),
                    size_bytes: 1,
                    sha256: None,
                },
                QuantFile {
                    filename: "model-Q8_0.gguf".to_string(),
                    quant: "Q8_0".to_string(),
                    size_bytes: 2,
                    sha256: None,
                },
            ],
            default_quant: Some("Q8_0".to_string()),
            speed_score: 0.5,
            accuracy_score: 0.5,
            recommended_rank: None,
            recommended: true,
        };
        let status = DiskStatus::default();

        // Default quant: plain name, badge intact.
        let default_info = desc.to_model_info(&status);
        assert_eq!(default_info.name, "Model");
        assert!(default_info.is_recommended);

        // Alternate quant: suffixed name, own id, no badge.
        let alt_info = desc.to_model_info_for_file(&desc.files[0], &status);
        assert_eq!(alt_info.id, "org/repo/model-Q4_K_M.gguf");
        assert_eq!(alt_info.name, "Model (Q4_K_M)");
        assert_eq!(alt_info.filename, "model-Q4_K_M.gguf");
        assert!(!alt_info.is_recommended);
        assert!(!alt_info.is_custom);

        // Catalog defaults stay visible for re-download when their file is gone.
        assert!(!ModelManager::disappears_when_missing(&default_info));

        let mut selection_models = HashMap::new();
        selection_models.insert(default_info.id.clone(), default_info.clone());
        assert!(!ModelManager::selected_model_is_available(
            &selection_models,
            &default_info.id
        ));
        selection_models
            .get_mut(&default_info.id)
            .unwrap()
            .is_downloaded = true;
        assert!(ModelManager::selected_model_is_available(
            &selection_models,
            &default_info.id
        ));

        // The default rendered through the per-file path matches to_model_info,
        // so seeded entries and discovered defaults can never diverge.
        let same = desc.to_model_info_for_file(&desc.files[1], &status);
        assert_eq!(same.id, default_info.id);
        assert_eq!(same.name, default_info.name);
        assert_eq!(same.is_recommended, default_info.is_recommended);
    }

    #[test]
    fn test_discover_catalog_alternate_quant_in_models_dir() {
        // A real catalog model with more than one quant.
        let desc = crate::catalog::CATALOG
            .iter()
            .find(|d| d.files.len() > 1)
            .expect("catalog has multi-quant models");
        let default_filename = default_quant_file(&desc.files, desc.default_quant.as_deref())
            .unwrap()
            .filename
            .clone();
        let alt = desc
            .files
            .iter()
            .find(|f| f.filename != default_filename)
            .unwrap();

        let temp_dir = TempDir::new().unwrap();
        // Content is never probed for catalog-matched files, so empty files do.
        fs::write(temp_dir.path().join(&alt.filename), b"").unwrap();
        fs::write(temp_dir.path().join(&default_filename), b"").unwrap();

        let mut models = HashMap::new();
        ModelManager::seed_catalog_models(&mut models);
        let seeded = models.len();
        ModelManager::discover_custom_transcribe_models(temp_dir.path(), &mut models).unwrap();

        // The alternate quant surfaces as a catalog-grade HF entry…
        let ModelSource::HuggingFace { repo_id, .. } = &desc.source else {
            panic!("catalog descriptors are HF-sourced");
        };
        let alt_id = format!("{}/{}", repo_id, alt.filename);
        let info = models.get(&alt_id).expect("alternate quant discovered");
        assert_eq!(info.name, format!("{} ({})", desc.name, alt.quant));
        assert_eq!(info.description, desc.description);
        assert!(info.is_downloaded);
        assert!(!info.is_custom);
        assert!(matches!(info.source, ModelSource::HuggingFace { .. }));
        assert!(ModelManager::disappears_when_missing(info));

        // …while the default-quant file dedups onto its seeded entry: exactly
        // one new id, and no filename-stem custom entries for either file.
        assert_eq!(models.len(), seeded + 1);
        assert!(!models.contains_key(alt.filename.trim_end_matches(".gguf")));
        assert!(!models.contains_key(default_filename.trim_end_matches(".gguf")));
    }

    fn push_gguf_str(out: &mut Vec<u8>, val: &str) {
        out.extend_from_slice(&(val.len() as u64).to_le_bytes());
        out.extend_from_slice(val.as_bytes());
    }

    fn write_synthetic_gguf(path: &Path, arch: &str, languages: &[&str]) {
        let mut out: Vec<u8> = Vec::new();
        out.extend_from_slice(&0x4655_4747u32.to_le_bytes()); // magic "GGUF"
        out.extend_from_slice(&3u32.to_le_bytes()); // version
        out.extend_from_slice(&0u64.to_le_bytes()); // tensor_count
        out.extend_from_slice(&2u64.to_le_bytes()); // kv_count
                                                    // general.architecture : string
        push_gguf_str(&mut out, "general.architecture");
        out.extend_from_slice(&8u32.to_le_bytes()); // STRING
        push_gguf_str(&mut out, arch);
        // general.languages : array<string>
        push_gguf_str(&mut out, "general.languages");
        out.extend_from_slice(&9u32.to_le_bytes()); // ARRAY
        out.extend_from_slice(&8u32.to_le_bytes()); // elem STRING
        out.extend_from_slice(&(languages.len() as u64).to_le_bytes());
        for l in languages {
            push_gguf_str(&mut out, l);
        }
        fs::write(path, out).unwrap();
    }

    #[test]
    fn test_discover_hf_cache_models_filters_by_arch() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();

        // ASR repo: a whisper gguf -> should be discovered.
        let repo = root.join("models--handy-computer--whisper-test");
        fs::create_dir_all(repo.join("snapshots").join("abc123")).unwrap();
        fs::create_dir_all(repo.join("refs")).unwrap();
        fs::write(repo.join("refs").join("main"), "abc123").unwrap();
        write_synthetic_gguf(
            &repo
                .join("snapshots")
                .join("abc123")
                .join("whisper-q8.gguf"),
            "whisper",
            &["en", "de"],
        );

        // Non-ASR (llama) gguf -> must be ignored.
        let repo2 = root.join("models--someone--llama-7b");
        fs::create_dir_all(repo2.join("snapshots").join("def456")).unwrap();
        fs::create_dir_all(repo2.join("refs")).unwrap();
        fs::write(repo2.join("refs").join("main"), "def456").unwrap();
        write_synthetic_gguf(
            &repo2.join("snapshots").join("def456").join("llama-q8.gguf"),
            "llama",
            &[],
        );

        let mut models = HashMap::new();
        ModelManager::discover_hf_cache_models_in(root, &mut models);

        let id = "handy-computer/whisper-test/whisper-q8.gguf";
        let m = models.get(id).expect("whisper gguf should be discovered");
        assert!(m.is_downloaded);
        assert!(
            matches!(&m.source, ModelSource::HuggingFace { repo_id, revision }
            if repo_id == "handy-computer/whisper-test" && revision == "main")
        );
        assert_eq!(
            m.supported_languages,
            vec!["en".to_string(), "de".to_string()]
        );
        assert!(
            !models.contains_key("someone/llama-7b/llama-q8.gguf"),
            "non-ASR gguf must be ignored"
        );
    }

    /// KB-230 suppression boundary: a download that finishes after its
    /// model was deleted must not emit `model-download-complete`. Either
    /// observable alone suppresses - the registry entry gone (custom /
    /// alternate-quant deletes remove it synchronously) OR the artifact
    /// missing (the fleet case: the HF repo dir was removed from under
    /// the transfer, hf-hub still reported Ok). A normal completion
    /// (registered, artifact landed) is the only emitting combination.
    #[test]
    fn download_complete_event_suppressed_for_a_mid_download_delete() {
        assert!(
            ModelManager::download_complete_event_allowed(true, true),
            "a normal completion (registered, artifact landed) emits"
        );
        assert!(
            !ModelManager::download_complete_event_allowed(true, false),
            "artifact gone (repo dir deleted mid-transfer) must not emit"
        );
        assert!(
            !ModelManager::download_complete_event_allowed(false, true),
            "registry entry gone (custom / alternate-quant delete) must not emit"
        );
        assert!(
            !ModelManager::download_complete_event_allowed(false, false),
            "deleted on both axes must not emit"
        );
    }

    /// KB-045: the download slot is claimed atomically. The first claim
    /// wins and registers its token; a second claim for the same model id
    /// gets None (the duplicate start no-ops instead of overwriting the
    /// live transfer's token, which used to disarm cancel for whichever
    /// transfer had registered first). A DIFFERENT model's slot is
    /// unaffected.
    #[test]
    fn download_slot_claim_is_exclusive_per_model() {
        let mut flags: HashMap<String, Arc<CancellationToken>> = HashMap::new();

        let first =
            ModelManager::claim_download_slot(&mut flags, "small").expect("the first claim wins");
        assert!(
            ModelManager::claim_download_slot(&mut flags, "small").is_none(),
            "a second claim for the same model is refused"
        );
        // The refusal did not touch the live transfer's token.
        let live = flags.get("small").expect("the live token stays registered");
        assert!(
            Arc::ptr_eq(&first, live),
            "the refused claim never overwrote the live token"
        );

        // A different model claims its own slot fine.
        let other = ModelManager::claim_download_slot(&mut flags, "large")
            .expect("another model's slot is independent");
        assert!(!Arc::ptr_eq(&first, &other));
        assert!(flags.contains_key("large"));
    }

    /// KB-047: token removal is ownership-checked. A guard (or success
    /// path) removes the map entry ONLY while it is still ITS token: a
    /// superseded transfer unwinding late must not yank the newer live
    /// transfer's token, and its own token always comes out.
    #[test]
    fn token_removal_is_scoped_to_the_owning_transfer() {
        let mut flags: HashMap<String, Arc<CancellationToken>> = HashMap::new();

        // Own token: removed.
        let mine = ModelManager::claim_download_slot(&mut flags, "small").unwrap();
        ModelManager::remove_token_if_owner(&mut flags, "small", &mine);
        assert!(!flags.contains_key("small"), "the owner's token is removed");

        // Someone else's token: kept.
        let live = ModelManager::claim_download_slot(&mut flags, "small").unwrap();
        let stale = Arc::new(CancellationToken::new());
        ModelManager::remove_token_if_owner(&mut flags, "small", &stale);
        assert!(
            flags.contains_key("small"),
            "a stale transfer's cleanup never removes the live token"
        );
        let kept = flags.get("small").unwrap();
        assert!(Arc::ptr_eq(&kept, &live));

        // An absent entry is a quiet no-op.
        ModelManager::remove_token_if_owner(&mut flags, "ghost", &stale);
    }

    /// KB-045 + KB-047 wiring pins. Both transfer paths and cancel_download
    /// need a live AppHandle a unit test cannot mount headless, so the
    /// wiring is pinned against this committed source (the same convention
    /// as the authorization-gate pin in persistent_notice.rs): every
    /// download path gates its start on try_begin_download (the shared
    /// claim), the cleanup guard carries its own token, and cancel_download
    /// returns BEFORE touching state or emitting when no token exists.
    #[test]
    fn download_paths_gate_on_the_slot_claim_and_cancel_no_ops_without_a_token() {
        let source = include_str!("model.rs");

        // Both transfer paths call try_begin_download before marking state.
        for marker in ["async fn download_hf_model", "pub async fn download_model"] {
            let at = source
                .find(marker)
                .unwrap_or_else(|| panic!("the download path `{marker}` must stay in model.rs"));
            let rest = &source[at..];
            let body_end = rest
                .find("\n    pub fn cancel_download")
                .unwrap_or(rest.len());
            let body = &rest[..body_end];
            let claim = body
                .find("match self.try_begin_download(")
                .unwrap_or_else(|| panic!("`{marker}` gates its start on the slot claim"));
            let transfer = body
                .find("download_http_resumable(")
                .or_else(|| body.find("download_with_progress_cancellable("))
                .expect("the transfer itself");
            assert!(
                claim < transfer,
                "`{marker}` claims the slot before any transfer starts"
            );
        }

        // The cleanup guard owns its token for the owner-checked removal.
        let guard_at = source.find("struct DownloadCleanup").expect("the guard");
        let guard_end = source[guard_at..]
            .find("\npub struct ModelManager")
            .map(|end| guard_at + end)
            .unwrap_or(source.len());
        let guard_body = &source[guard_at..guard_end];
        assert!(
            guard_body.contains("remove_token_if_owner"),
            "the guard's drop is ownership-checked (KB-047)"
        );
        assert!(
            guard_body.contains("token: Arc<CancellationToken>"),
            "the guard struct carries its own token"
        );

        // cancel_download's no-op return precedes every state mutation and
        // the cancelled event.
        let at = source
            .find("pub fn cancel_download")
            .expect("cancel_download");
        let rest = &source[at..];
        let body_end = rest.find("\n}").unwrap_or(rest.len());
        let body = &rest[..body_end];
        let no_token_return = body.find("None => {").expect("the no-token arm exists");
        let no_op_return = body
            .find("return Ok(());")
            .expect("the no-token arm returns without error");
        let state_clear = body
            .find("model.is_downloading = false")
            .expect("the state clear");
        let emit = body
            .find(".emit(\"model-download-cancelled\"")
            .expect("the cancel event emit call");
        assert!(
            no_token_return < no_op_return && no_op_return < state_clear && no_op_return < emit,
            "without a token, cancel touches no state and emits nothing"
        );
    }
}
