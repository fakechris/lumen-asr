//! App settings persisted as TOML under Application Support.

use lumen_llm_settings::{Endpoint, LlmProfile, LlmProfileBook};
use lumen_platform::default_config_path;

use crate::secret_store::{self, LoadOutcome, SecretSlot, SecretStore, SecretSync, SlotSync};
use serde::{Deserialize, Deserializer, Serialize};
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub corrector: CorrectorConfig,
    pub output: OutputConfig,
    pub inject: InjectConfig,
    pub hotkey: HotkeyConfig,
    pub learning: LearningConfig,
    pub onboarding: OnboardingConfig,
    pub audio: AudioConfig,
    /// Desktop UI preferences (sound cues, …).
    pub ui: UiConfig,
    /// Voice-activity detection (silence auto-stop / trailing trim).
    pub vad: VadConfig,
    pub history: HistoryConfig,
    /// Speech recognition backend (local or cloud).
    pub asr: AsrServiceConfig,
    /// Local, encrypted context capture used for replay and pipeline provenance.
    pub context: ContextCaptureConfig,
    /// Meeting recording / processing options.
    pub meeting: MeetingConfig,
    /// Last value synced to the platform credential store for each API key.
    /// Never serialized; see [`crate::secret_store`].
    #[serde(skip)]
    pub secrets: SecretSync,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            corrector: CorrectorConfig::default(),
            output: OutputConfig::default(),
            inject: InjectConfig::default(),
            hotkey: HotkeyConfig::default(),
            learning: LearningConfig::default(),
            onboarding: OnboardingConfig::default(),
            audio: AudioConfig::default(),
            ui: UiConfig::default(),
            vad: VadConfig::default(),
            history: HistoryConfig::default(),
            asr: AsrServiceConfig::default(),
            context: ContextCaptureConfig::default(),
            meeting: MeetingConfig::default(),
            secrets: SecretSync::default(),
        }
    }
}

/// Meeting-specific processing options.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MeetingConfig {
    /// Run the batched LLM cleanup of the verbatim transcript (fillers /
    /// punctuation / Chinese-English code-switch), boundary-preserving. Requires
    /// an LLM corrector; when none is configured the pass is skipped regardless.
    /// Defaults to `true` so a user with an LLM configured gets a cleaned
    /// transcript automatically.
    pub transcript_cleanup: bool,
    /// Automatic meeting detection: watch for audio-input activity from apps
    /// enabled in the external runtime catalog and *prompt* (never
    /// auto-record) to start a meeting.
    /// Defaults to `true` — a prompt only fires while a known meeting app is
    /// actually holding microphone input, and recording starts solely on the
    /// user's acceptance, so shipping it on costs non-meeting users nothing
    /// and saves everyone a settings hunt. An explicit value in the config
    /// file always wins (opt out in Settings). Only runs when the OS
    /// capability is present.
    pub detection_enabled: bool,
    /// Link a just-started recording to the calendar: look up the current /
    /// imminent (EventKit) event once at recording start, auto-title an
    /// untitled meeting with the event title, and note the attendee names.
    /// Read-only and best-effort — without calendar permission (or with no
    /// matching event) the recording proceeds exactly as before. Defaults to
    /// `true`; macOS-only (a no-op elsewhere).
    pub calendar_link: bool,
    /// Minutes of continuous microphone silence after which an unattended
    /// recording auto-stops (a meeting nobody stopped). `0` disables the
    /// auto-stop entirely. Defaults to `15`. The recorder measures silence from
    /// the mic track only; when it cannot tell (e.g. the system-AEC mic path is
    /// active) nothing is auto-stopped.
    #[serde(default = "default_silence_auto_stop_minutes")]
    pub silence_auto_stop_minutes: u32,
    /// Hard cap on a meeting's wall-clock length in minutes (" forgot to stop
    /// the recording" protection): past this limit the UI warns with a 60-second
    /// countdown, then asks the front-end to stop. `0` disables the cap.
    /// Defaults to `480` (8 hours). Unlike the silence watchdog — which measures
    /// captured samples so a pause pauses it — this cap is wall-clock on
    /// purpose: pausing must not extend it.
    #[serde(default = "default_max_duration_minutes")]
    pub max_duration_minutes: u32,
    /// When a calendar-linked meeting's end time passes, prompt the user to stop
    /// recording (a reminder with a Stop button — never an auto-stop, since a
    /// calendar end is not necessarily the real end). Defaults to `true`; only
    /// meaningful when the meeting was linked to a calendar event.
    #[serde(default = "default_calendar_end_reminder")]
    pub calendar_end_reminder: bool,
    /// Record configured meeting-app process audio (remote participants) as a
    /// second, synchronized meeting track via a Core Audio process tap. Defaults to
    /// `true` but only takes effect when the OS capability (macOS 14.2+) and
    /// the system-audio permission are present — otherwise recording degrades
    /// to mic-only, never fails.
    pub system_audio: bool,
    /// Also feed the system-audio track into the recording-time live
    /// transcript (a second decoding stream on the already-loaded streaming
    /// model). Defaults to `true`; turn off to cut live-preview CPU on weaker
    /// machines — the system track is still recorded to WAV and fully
    /// transcribed offline either way. No effect when `system_audio` is off or
    /// the streaming model is absent.
    pub system_live_preview: bool,
    /// Hide mic-track echo duplicates of remote speech from the final
    /// transcript: without headphones the remote voice plays through the
    /// loudspeaker and is picked up by the mic again, so the same utterance
    /// would appear once per track. Suppression is multi-evidence (timing,
    /// coverage, text similarity, audio cross-correlation) and fail-open, so
    /// headphone meetings and uncertain pairs are untouched. Defaults to
    /// `true`; only meaningful when a system track was recorded.
    pub echo_suppression: bool,
    /// Spread the user's manual speaker marks to unlabelled segments by
    /// voiceprint: after offline reconciliation, a diar cluster the user never
    /// marked whose voice matches (in this meeting) a cluster they *did* mark
    /// inherits that name, so one person's unmarked speech joins their name
    /// instead of becoming a stray "说话人N". Conservative (confident,
    /// clearly-winning match only) and gated on diarization embeddings; a no-op
    /// on builds without them or when the user made no marks. Defaults to `true`.
    pub annotation_voiceprint_spread: bool,
    /// After a meeting is attributed, enroll each **manually named** speaker's
    /// voiceprint into the global identity library so future meetings
    /// auto-identify the same person (cross-meeting propagation). Trusts the
    /// user's name; withholds only on a confident different-name voiceprint
    /// conflict. The library is local-only (never uploaded). Defaults to `true`.
    pub auto_enroll_speakers: bool,
    /// The enrolled voiceprint identity that is *the user themself* ("这是我").
    /// Purely a rendering hint: when live/offline attribution matches this
    /// identity, the UI shows "我" instead of the enrolled name. `None` until
    /// the user marks an identity as self in the voiceprint library.
    pub self_identity_id: Option<String>,
    /// On-disk format for new meeting recordings: `"opus"` (Ogg-Opus 16 kHz
    /// mono, ~10× smaller than PCM16; the default) or `"wav"` (legacy raw
    /// PCM16). Only recordings started after a change use the new value;
    /// existing files of either format stay playable/editable/processable.
    /// Unknown values fall back to `"opus"` at use time.
    #[serde(default = "default_meeting_audio_format")]
    pub audio_format: String,
    /// Minutes style template name (see `lumen_meeting::minutes_template`):
    /// a built-in (`default` / `action-items` / `decision-log` / `write-email`)
    /// or the `name` of a user template dropped into
    /// `<data_dir>/minutes-templates/*.md`. Empty = the default template.
    /// An unknown name falls back to the default at generation time, so a
    /// hand-edited config can never break minutes.
    pub minutes_template: String,
    /// Engine that produces the final (offline) meeting transcript: `"local"`
    /// (default; the on-device SenseVoice engine — meeting audio never leaves
    /// this machine) or `"cloud"` (the online ASR configured under
    /// 设置 → 语音识别, e.g. MiniMax ASR — every turn's audio is uploaded to
    /// the provider, and a ready local engine silently covers failed turns).
    /// Unknown values fall back to `"local"` at use time.
    pub transcribe_engine: String,
    /// Cloud realtime transcription during meeting recording: mic + system
    /// audio stream to the cloud realtime ASR for the entire meeting, and
    /// the offline per-turn batch ASR becomes a gap-filler only. Requires
    /// a provider with realtime support (openai_audio / volcengine).
    #[serde(default)]
    pub realtime_transcription: bool,
}

impl Default for MeetingConfig {
    fn default() -> Self {
        Self {
            transcript_cleanup: true,
            detection_enabled: true,
            calendar_link: true,
            silence_auto_stop_minutes: default_silence_auto_stop_minutes(),
            max_duration_minutes: default_max_duration_minutes(),
            calendar_end_reminder: default_calendar_end_reminder(),
            system_audio: true,
            system_live_preview: true,
            echo_suppression: true,
            annotation_voiceprint_spread: true,
            auto_enroll_speakers: true,
            self_identity_id: None,
            audio_format: default_meeting_audio_format(),
            minutes_template: String::new(),
            transcribe_engine: "local".into(),
            realtime_transcription: false,
        }
    }
}

impl MeetingConfig {
    /// Parsed recording format; an unknown or blank value falls back to Opus
    /// (the default), so a hand-edited config can never break recording.
    pub fn audio_format(&self) -> lumen_asr::MeetingAudioFormat {
        lumen_asr::MeetingAudioFormat::parse(&self.audio_format)
            .unwrap_or(lumen_asr::MeetingAudioFormat::Opus)
    }
}

/// Default on-disk format for new meeting recordings (Ogg-Opus; ~10× smaller
/// than PCM16 WAV for speech).
fn default_meeting_audio_format() -> String {
    "opus".to_string()
}

/// Default minutes of continuous mic silence before an unattended recording
/// auto-stops. `0` would disable the feature.
fn default_silence_auto_stop_minutes() -> u32 {
    15
}

/// Default wall-clock cap on one meeting recording: 8 hours. `0` would
/// disable the cap.
fn default_max_duration_minutes() -> u32 {
    480
}

/// Default for the calendar-end stop reminder (a prompt, never an auto-stop).
fn default_calendar_end_reminder() -> bool {
    true
}

impl AppConfig {
    fn apply_platform_fallbacks(&mut self) -> bool {
        #[cfg(target_os = "windows")]
        {
            let mut changed = false;
            if self.asr.migrate_windows_shared_model_dirs() {
                changed = true;
            }
            // Alt+Space is commonly reserved by Windows shell/utilities. Fn is
            // handled by keyboard firmware and is not exposed as a registrable
            // Windows global key, so migrate configurations that could never fire.
            if (self.hotkey.toggle.eq_ignore_ascii_case("Alt+Space") && !self.onboarding.completed)
                || crate::hotkey_validate::contains_fn_key(&self.hotkey.toggle)
            {
                self.hotkey.toggle = "Ctrl+Shift+Space".into();
                changed = true;
            }
            for intent in &mut self.hotkey.intents {
                if crate::hotkey_validate::contains_fn_key(&intent.chord) {
                    intent.chord = "Alt+Shift+T".into();
                    intent.enabled = false;
                    changed = true;
                }
            }
            return changed;
        }
        #[cfg(not(target_os = "windows"))]
        false
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ContextCaptureConfig {
    pub enabled: bool,
    /// metadata | editor | visible. Vision sources are intentionally excluded.
    pub profile: String,
    pub max_chars: usize,
    pub freeze_deadline_ms: u64,
    pub late_deadline_ms: u64,
    /// Days to keep sealed context payloads before they are removed. Snapshot
    /// metadata rows remain for provenance. `0` (the default) keeps payloads
    /// indefinitely; retention is opt-in so existing captures are never
    /// deleted by an upgrade.
    pub retention_days: u32,
}

impl Default for ContextCaptureConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            profile: "visible".into(),
            max_chars: 200_000,
            freeze_deadline_ms: 500,
            late_deadline_ms: 5_000,
            retention_days: 0,
        }
    }
}

/// Applies only to realtime Volcengine dictation. Existing installations
/// keep the original resource and never opt into extra model requests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VolcDictationMode {
    #[default]
    Legacy,
    TwoPass,
    Incremental,
    Adaptive,
}

fn default_qwen_smooth_level() -> u8 {
    2
}

/// ASR provider selection across local and cloud transcription engines.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AsrServiceConfig {
    /// local_sensevoice | local_qwen | local_whisper | openai_audio | …
    pub provider: String,
    /// Legacy/current-engine model directory retained for backward compatibility.
    pub model_dir: String,
    /// Engine-specific paths preserve independent local pipelines across switches.
    pub sensevoice_model_dir: String,
    pub qwen_model_dir: String,
    pub whisper_model_dir: String,
    /// Legacy: Python executable for the former MLX Qwen engine. Still read by
    /// the headless mlx-whisper path; the sherpa-onnx Qwen engine ignores it.
    pub runtime_path: String,
    /// Legacy: opt-in flag for the removed MLX Qwen shadow analysis. Tolerated
    /// on load (older configs carry it) but no longer read anywhere.
    pub qwen_shadow_enabled: bool,
    pub base_url: String,
    pub model: String,
    pub api_key: String,
    /// Volcengine（火山引擎）App ID (`X-Api-App-Key`, 旧版控制台). Empty means
    /// the 新版控制台 single-APP-Key auth, where `api_key` alone authenticates.
    pub volcengine_app_id: String,
    /// Optional BCP-47 / ISO language hint for cloud ASR.
    pub language: String,
    /// Realtime (streaming) dictation for providers that support it
    /// (openai_audio / volcengine): audio streams while speaking, the final
    /// transcript is requested after speech ends. Incremental cleanup is
    /// opt-in for Volcengine two-pass dictation.
    /// Inert for providers without realtime support.
    #[serde(default)]
    pub realtime_enabled: bool,
    #[serde(default)]
    pub volc_dictation_mode: VolcDictationMode,
    /// Qwen-Audio-4-ASR-Streaming 文本润色：`0` 关闭（disfluency_removal_enabled=false），
    /// `1..=4` 对应 `smooth_level`。`qwen_smooth_prompt` 非空时以提示词为准，
    /// 两者不会同时下发（服务端会拒绝非空等级 + 非空白提示词的组合）。
    #[serde(default = "default_qwen_smooth_level")]
    pub qwen_smooth_level: u8,
    #[serde(default)]
    pub qwen_smooth_prompt: String,
    pub timeout_secs: u64,
    /// Schema version of the ASR key keychain scoping. `0` = pre-scoping
    /// (single `asr-api-key` item shared by every provider) — the loader
    /// migrates it into the current provider's scoped item and bumps this to
    /// `1` so a deliberately cleared key can never be resurrected by a
    /// re-run. Purely a migration flag; nothing reads it otherwise.
    #[serde(default)]
    pub key_slot_version: u32,
    /// Which provider the `api_key` field's value belongs to (canonical id).
    /// Empty = unscoped (pre-marker config, or a key just typed into
    /// Settings): treated as belonging to the current provider, preserving
    /// the old single-field behaviour. A non-empty marker that *differs* from
    /// the current provider means the field still holds the outgoing
    /// provider's key after a switch the keychain could not complete —
    /// [`AsrServiceConfig::keyed_cloud_key_ready`] then reports the key as
    /// not usable, so one vendor's key is never sent to another.
    #[serde(default)]
    pub api_key_provider: String,
}

impl Default for AsrServiceConfig {
    fn default() -> Self {
        Self {
            provider: "local_sensevoice".into(),
            model_dir: String::new(),
            sensevoice_model_dir: String::new(),
            qwen_model_dir: String::new(),
            whisper_model_dir: String::new(),
            runtime_path: String::new(),
            qwen_shadow_enabled: false,
            base_url: String::new(),
            model: String::new(),
            api_key: String::new(),
            volcengine_app_id: String::new(),
            language: String::new(),
            realtime_enabled: false,
            volc_dictation_mode: VolcDictationMode::Legacy,
            qwen_smooth_level: 2,
            qwen_smooth_prompt: String::new(),
            timeout_secs: 120,
            key_slot_version: 0,
            api_key_provider: String::new(),
        }
    }
}

impl AsrServiceConfig {
    fn provider_id(&self) -> String {
        self.provider.trim().to_ascii_lowercase()
    }

    /// The keyed cloud providers whose engine sends `api_key` as the vendor
    /// credential. (`custom` stays permissive: its endpoints may be
    /// auth-free gateways and its model/key names are the user's contract.)
    pub fn keyed_cloud_provider(&self) -> bool {
        matches!(
            self.provider_id().as_str(),
            "openai_audio" | "minimax" | "volcengine" | "aliyun_qwen"
        )
    }

    /// Whether `api_key` may be sent to the currently configured provider:
    /// present, and — for the keyed providers — either unmarked (legacy
    /// single-field semantics) or marked as this provider's key. A key the
    /// keychain could not re-scope during a provider switch stays in the
    /// field (never lost) but is marked for the outgoing provider and thus
    /// not usable until the user re-enters it.
    pub fn keyed_cloud_key_ready(&self) -> bool {
        if self.api_key.trim().is_empty() {
            return false;
        }
        if !self.keyed_cloud_provider() {
            return true;
        }
        let marker = self.api_key_provider.trim().to_ascii_lowercase();
        marker.is_empty() || marker == self.provider_id()
    }

    /// Adopt a key recovered for the *current* provider (keychain retry
    /// paths), so the ownership marker matches what will actually be sent.
    pub fn adopt_recovered_key(&mut self, key: String) {
        self.api_key_provider = self.provider_id();
        self.api_key = key;
    }
}

impl AsrServiceConfig {
    /// Migrate settings saved from the pre-streaming Aliyun Qwen preset: the
    /// old preset used `wss://dashscope.aliyuncs.com/api-ws/v1/realtime` with
    /// model `qwen-audio-asr`, which now speaks the wrong protocol/model.
    /// Only exact legacy values are rewritten; custom endpoints/models stay.
    fn migrate_legacy_qwen_preset(&mut self) -> bool {
        const LEGACY_URL: &str = "wss://dashscope.aliyuncs.com/api-ws/v1/realtime";
        const LEGACY_MODEL: &str = "qwen-audio-asr";
        if self.provider.trim().to_ascii_lowercase() != "aliyun_qwen" {
            return false;
        }
        let Some(preset) = crate::provider_presets::asr_preset_by_id("aliyun_qwen") else {
            return false;
        };
        let mut changed = false;
        if self.base_url.trim() == LEGACY_URL {
            self.base_url = preset.base_url;
            changed = true;
        }
        if self.model.trim() == LEGACY_MODEL {
            self.model = preset.default_model;
            changed = true;
        }
        changed
    }

    fn migrate_legacy_model_dir(&mut self) {
        let legacy = self.model_dir.trim().to_owned();
        if legacy.is_empty() {
            return;
        }
        let legacy_path = std::path::Path::new(&legacy);
        if lumen_asr::sensevoice_ready(legacy_path) {
            if self.sensevoice_model_dir.trim().is_empty() {
                self.sensevoice_model_dir = legacy.clone();
            }
            return;
        }
        if lumen_asr::qwen_ready(legacy_path) {
            if self.qwen_model_dir.trim().is_empty() {
                self.qwen_model_dir = legacy.clone();
            }
            return;
        }
        if lumen_asr::whisper_ready(legacy_path) {
            if self.whisper_model_dir.trim().is_empty() {
                self.whisper_model_dir = legacy.clone();
            }
            return;
        }
        match self.provider.trim().to_ascii_lowercase().as_str() {
            "sensevoice" | "local_sensevoice" if self.sensevoice_model_dir.trim().is_empty() => {
                self.sensevoice_model_dir = legacy.clone();
            }
            "qwen" | "qwen3_asr" | "local_qwen" if self.qwen_model_dir.trim().is_empty() => {
                self.qwen_model_dir = legacy.clone();
            }
            "whisper" | "local_whisper" if self.whisper_model_dir.trim().is_empty() => {
                self.whisper_model_dir = legacy;
            }
            _ => {}
        }
    }

    /// Older Windows builds persisted the Unix-style `~/.lumen/models` path.
    /// Move that *selection* to the canonical LocalAppData root only when the
    /// same engine is already ready there; model files are never moved or
    /// deleted, and custom user paths are never rewritten.
    #[cfg(target_os = "windows")]
    fn migrate_windows_shared_model_dirs(&mut self) -> bool {
        let Some(home) = std::env::var_os("USERPROFILE")
            .filter(|value| !value.to_string_lossy().trim().is_empty())
            .map(PathBuf::from)
        else {
            return false;
        };
        let legacy_root = home.join(".lumen").join("models");
        let shared_root = lumen_asr::lumen_models_dir();
        if legacy_root == shared_root {
            return false;
        }

        let mut changed = false;
        let legacy_sensevoice = legacy_root.join("sensevoice");
        let shared_sensevoice = shared_root.join("sensevoice");
        if PathBuf::from(self.sensevoice_model_dir.trim()) == legacy_sensevoice
            && lumen_asr::sensevoice_ready(&shared_sensevoice)
        {
            self.sensevoice_model_dir = shared_sensevoice.display().to_string();
            changed = true;
        }

        let legacy_whisper = legacy_root.join("whisper");
        let shared_whisper = shared_root.join("whisper");
        if PathBuf::from(self.whisper_model_dir.trim()) == legacy_whisper
            && lumen_asr::whisper_ready(&shared_whisper)
        {
            self.whisper_model_dir = shared_whisper.display().to_string();
            changed = true;
        }

        if PathBuf::from(self.model_dir.trim()) == legacy_sensevoice
            && lumen_asr::sensevoice_ready(&shared_sensevoice)
        {
            self.model_dir = shared_sensevoice.display().to_string();
            changed = true;
        } else if PathBuf::from(self.model_dir.trim()) == legacy_whisper
            && lumen_asr::whisper_ready(&shared_whisper)
        {
            self.model_dir = shared_whisper.display().to_string();
            changed = true;
        }
        changed
    }

    pub fn model_dir_for(&self, engine: lumen_asr::EngineKind) -> PathBuf {
        let engine_specific = match engine {
            lumen_asr::EngineKind::SenseVoice => self.sensevoice_model_dir.trim(),
            lumen_asr::EngineKind::Qwen => self.qwen_model_dir.trim(),
            lumen_asr::EngineKind::Whisper => self.whisper_model_dir.trim(),
            // Speech / OpenAiAudio (shared EngineKind superset) have no local
            // model directory in this app.
            _ => "",
        };
        PathBuf::from(if engine_specific.is_empty() {
            self.model_dir.trim()
        } else {
            engine_specific
        })
    }

    pub fn set_model_dir_for(&mut self, engine: lumen_asr::EngineKind, path: &std::path::Path) {
        self.migrate_legacy_model_dir();
        let value = path.display().to_string();
        match engine {
            lumen_asr::EngineKind::SenseVoice => self.sensevoice_model_dir = value.clone(),
            lumen_asr::EngineKind::Qwen => self.qwen_model_dir = value.clone(),
            lumen_asr::EngineKind::Whisper => self.whisper_model_dir = value.clone(),
            // Non-local engines (Speech / OpenAiAudio) carry no model dir.
            _ => return,
        }
        // Older builds still read this field, so keep it pointed at the active engine.
        self.model_dir = value;
    }

    /// Python executable for the Python-backed mlx-whisper worker. Backed by
    /// the legacy `runtime_path` field (which used to configure the MLX Qwen
    /// engine) so existing configs keep working.
    pub fn python_executable(&self) -> PathBuf {
        let configured = self.runtime_path.trim();
        if !configured.is_empty() {
            return expand_user_path(configured);
        }
        std::env::var_os("LUMEN_QWEN_PYTHON")
            .filter(|value| !value.is_empty())
            .map(|value| expand_user_path(&value.to_string_lossy()))
            .unwrap_or_else(|| PathBuf::from(if cfg!(windows) { "python" } else { "python3" }))
    }
}

fn expand_user_path(value: &str) -> PathBuf {
    if value == "~" {
        return lumen_asr::user_home_dir();
    }
    if let Some(relative) = value
        .strip_prefix("~/")
        .or_else(|| value.strip_prefix("~\\"))
    {
        return lumen_asr::user_home_dir().join(relative);
    }
    PathBuf::from(value)
}

/// Post-ASR text shaping profile.
#[derive(Debug, Clone, Serialize)]
pub struct OutputConfig {
    /// Default cleanup for SenseVoice and providers without a dedicated profile.
    pub cleanup: String,
    /// Qwen-specific cleanup. Kept separate so switching ASR does not overwrite
    /// the user's lower-resource SenseVoice pipeline.
    pub qwen_cleanup: String,
    pub app_cleanup: std::collections::BTreeMap<String, String>,
    pub speech_tools: crate::speech_tools::SpeechTools,
    pub selection_rewrite: bool,
    pub disk_capture: bool,
    /// formal | neutral | casual | very_casual
    pub style: String,
    /// preserve | sentence | lower
    pub casing: String,
    /// preserve | standard | light
    pub punctuation: String,
    /// multi: concise, clarity, reorder, structure, keep_tone
    pub polish: Vec<String>,
    pub custom_enabled: bool,
    pub custom_instruction: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct OutputConfigWire {
    cleanup: Option<String>,
    qwen_cleanup: Option<String>,
    app_cleanup: std::collections::BTreeMap<String, String>,
    speech_tools: crate::speech_tools::SpeechTools,
    selection_rewrite: bool,
    disk_capture: bool,
    style: Option<String>,
    casing: Option<String>,
    punctuation: Option<String>,
    polish: Option<Vec<String>>,
    custom_enabled: Option<bool>,
    custom_instruction: Option<String>,
}

impl<'de> Deserialize<'de> for OutputConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = OutputConfigWire::deserialize(deserializer)?;
        let mut output = Self::default();
        match (wire.cleanup, wire.qwen_cleanup) {
            (Some(cleanup), qwen_cleanup) => {
                output.cleanup = cleanup.clone();
                // Before Qwen had its own profile, an explicit `cleanup` value
                // controlled every ASR and must keep doing so after upgrade.
                output.qwen_cleanup = qwen_cleanup.unwrap_or(cleanup);
            }
            (None, Some(qwen_cleanup)) => output.qwen_cleanup = qwen_cleanup,
            // No prior choice exists, so retain the new-profile default (`light`).
            (None, None) => {}
        }
        output.app_cleanup = wire.app_cleanup;
        output.speech_tools = wire.speech_tools;
        output.selection_rewrite = wire.selection_rewrite;
        output.disk_capture = wire.disk_capture;
        if let Some(value) = wire.style {
            output.style = value;
        }
        if let Some(value) = wire.casing {
            output.casing = value;
        }
        if let Some(value) = wire.punctuation {
            output.punctuation = value;
        }
        if let Some(value) = wire.polish {
            output.polish = value;
        }
        if let Some(value) = wire.custom_enabled {
            output.custom_enabled = value;
        }
        if let Some(value) = wire.custom_instruction {
            output.custom_instruction = value;
        }
        Ok(output)
    }
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self {
            cleanup: "medium".into(),
            qwen_cleanup: "light".into(),
            app_cleanup: Default::default(),
            speech_tools: Default::default(),
            selection_rewrite: false,
            disk_capture: false,
            style: "neutral".into(),
            casing: "sentence".into(),
            punctuation: "standard".into(),
            polish: vec![],
            custom_enabled: false,
            custom_instruction: String::new(),
        }
    }
}

impl OutputConfig {
    pub fn cleanup_level(&self) -> lumen_prompts::CleanupLevel {
        lumen_prompts::CleanupLevel::parse(&self.cleanup)
            .unwrap_or(lumen_prompts::CleanupLevel::Medium)
    }

    pub fn cleanup_level_for_asr_provider(&self, provider: &str) -> lumen_prompts::CleanupLevel {
        if is_qwen_provider(provider) {
            lumen_prompts::CleanupLevel::parse(&self.qwen_cleanup)
                .unwrap_or(lumen_prompts::CleanupLevel::Light)
        } else {
            self.cleanup_level()
        }
    }

    pub fn cleanup_profile_for_asr_provider(&self, provider: &str) -> &'static str {
        if is_qwen_provider(provider) {
            "qwen"
        } else {
            "default"
        }
    }

    pub fn set_cleanup_for_asr_provider(
        &mut self,
        provider: &str,
        value: &str,
    ) -> Result<(), String> {
        let Some(level) = lumen_prompts::CleanupLevel::parse(value) else {
            return Err(format!("unknown cleanup level: {value}"));
        };
        if is_qwen_provider(provider) {
            self.qwen_cleanup = level.as_str().into();
        } else {
            self.cleanup = level.as_str().into();
        }
        Ok(())
    }

    pub fn style(&self) -> lumen_prompts::Style {
        lumen_prompts::Style::parse(&self.style).unwrap_or_default()
    }

    pub fn casing(&self) -> lumen_prompts::Casing {
        lumen_prompts::Casing::parse(&self.casing).unwrap_or_default()
    }

    pub fn punctuation(&self) -> lumen_prompts::PunctPolicy {
        lumen_prompts::PunctPolicy::parse(&self.punctuation).unwrap_or_default()
    }

    pub fn polish_rules(&self) -> Vec<lumen_prompts::PolishRule> {
        self.polish
            .iter()
            .filter_map(|s| lumen_prompts::PolishRule::parse(s))
            .collect()
    }

    pub fn prompt_input(
        &self,
        intent: lumen_prompts::IntentSpec,
    ) -> lumen_prompts::PromptBuildInput {
        let custom = if self.custom_enabled {
            let t = self.custom_instruction.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        } else {
            None
        };
        lumen_prompts::PromptBuildInput {
            cleanup: self.cleanup_level(),
            style: self.style(),
            casing: self.casing(),
            punctuation: self.punctuation(),
            polish: self.polish_rules(),
            custom,
            intent,
        }
    }

    pub fn prompt_input_for_asr_provider(
        &self,
        provider: &str,
        intent: lumen_prompts::IntentSpec,
    ) -> lumen_prompts::PromptBuildInput {
        let mut input = self.prompt_input(intent);
        input.cleanup = self.cleanup_level_for_asr_provider(provider);
        input
    }
}

fn is_qwen_provider(provider: &str) -> bool {
    lumen_asr::EngineKind::parse(&provider.trim().to_ascii_lowercase())
        == Some(lumen_asr::EngineKind::Qwen)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct OnboardingConfig {
    pub completed: bool,
    pub skipped: bool,
    /// Bump to re-prompt critical setup after product changes.
    pub version: u32,
    /// Current wizard step (0 = welcome …).
    pub step: u32,
    pub completed_at: Option<String>,
}

impl Default for OnboardingConfig {
    fn default() -> Self {
        Self {
            completed: false,
            skipped: false,
            version: 1,
            step: 0,
            completed_at: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    /// macOS only: lower output while dictation captures audio.
    pub duck_output: bool,
    /// Absolute output volume ceiling in [0, 1]; never raises quiet output.
    pub duck_volume: f32,
    /// Empty = system default input.
    pub device_name: Option<String>,
    /// With no explicit device, record from the built-in mic when the system
    /// default input is Bluetooth, so headsets keep their high-quality
    /// playback profile.
    pub prefer_builtin_over_bluetooth: bool,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            device_name: None,
            prefer_builtin_over_bluetooth: true,
            duck_output: false,
            duck_volume: 0.15,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    /// Short start/done/error cues on dictation phase transitions.
    pub sounds: bool,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self { sounds: true }
    }
}

/// History lifecycle settings (INV-1804). Defaults: retention off.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HistoryConfig {
    /// Delete sessions older than this many days; `None` = no age rule.
    pub retention_days: Option<u32>,
    /// Keep at most this many sessions (newest kept); `None` = no cap.
    pub max_sessions: Option<u32>,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self {
            retention_days: None,
            max_sessions: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VadConfig {
    /// Silence auto-stop for dictation. Off by default: a wrong threshold
    /// cutting a session mid-thought is worse than holding the key longer.
    pub enabled: bool,
    /// rms (built-in) | silero (sherpa-onnx silero VAD, 16 kHz mono); unknown
    /// modes fall back to rms with a warning.
    pub mode: String,
    /// RMS marking speech onset (≈ clear speech at the mic).
    pub start_threshold: f32,
    /// RMS below which input counts as silence once speaking. Matches the
    /// 0.005 (≈ −46 dBFS) gate used by meeting preflight / diar-rs.
    pub end_threshold: f32,
    /// Sustained silence that ends the current dictation. Long enough to wait
    /// out natural mid-thought pauses — a short timeout cuts people off while
    /// they are still thinking.
    pub silence_timeout_ms: u64,
    /// Drop the silent tail before ASR (keeps a 300ms padding).
    pub trim_trailing: bool,
    /// silero mode only: path to `silero_vad.onnx`. Empty = the shared
    /// lumen-models install (`<models>/silero-vad/silero_vad.onnx`), downloaded
    /// on demand the first time silero mode is used. Missing/unloadable model
    /// falls back to rms for that session.
    pub silero_model_path: String,
}

impl Default for VadConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: "rms".into(),
            start_threshold: 0.02,
            end_threshold: 0.005,
            silence_timeout_ms: 10_000,
            trim_trailing: true,
            silero_model_path: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CorrectorConfig {
    /// When false, only rule preprocess + dictionary replacements run.
    pub enabled: bool,
    /// Send a bounded, source-labelled projection of the current app/editor
    /// context to the configured model corrector.
    pub use_captured_context: bool,
    /// ollama | openai_compatible | none
    pub provider: String,
    pub base_url: String,
    pub model: String,
    pub api_key: String,
    pub timeout_secs: u64,
    /// Saved endpoints. Empty on old files; [`CorrectorConfig::ensure_profiles`]
    /// copies `provider` / `base_url` / `model` into one profile named `default`.
    ///
    /// This default is the field's empty list, not [`CorrectorConfig::default`].
    /// The struct default already builds a profile from `LUMEN_CORRECTOR_MODEL`.
    /// A file that predates profiles would otherwise keep that model and then
    /// overwrite the model it had actually stored.
    #[serde(default)]
    pub profiles: Vec<LlmProfile>,
    /// Id of the profile projected onto `provider` / `base_url` / `model`.
    pub active_profile_id: String,
    /// Which profile owns the key currently in `api_key`. Empty means the
    /// legacy unmarked key, treated as the active profile's. A degraded
    /// switch leaves the outgoing profile's id here so that key is not sent
    /// to the profile that is now active.
    pub api_key_profile: String,
    /// `0` until the unscoped `corrector-api-key` item has been copied into
    /// the active profile's slot.
    pub key_slot_version: u32,
    /// Keys for profiles that are not active. Written to the file only when
    /// the credential store refuses them. With a store, each entry is copied
    /// into `corrector-api-key-<id>` and then omitted from the file.
    pub parked_keys: Vec<ParkedCorrectorKey>,
}

/// A non-active profile's API key, kept beside the config when no credential
/// store is available.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ParkedCorrectorKey {
    pub profile_id: String,
    pub api_key: String,
}

impl Default for ParkedCorrectorKey {
    fn default() -> Self {
        Self {
            profile_id: String::new(),
            api_key: String::new(),
        }
    }
}

impl Default for CorrectorConfig {
    fn default() -> Self {
        let mut cfg = Self {
            enabled: true,
            use_captured_context: false,
            provider: "ollama".into(),
            base_url: "http://127.0.0.1:11434/v1".into(),
            model: std::env::var("LUMEN_CORRECTOR_MODEL").unwrap_or_else(|_| "qwen3.5:9b".into()),
            api_key: std::env::var("LUMEN_CORRECTOR_API_KEY").unwrap_or_default(),
            timeout_secs: 60,
            profiles: Vec::new(),
            active_profile_id: String::new(),
            api_key_profile: String::new(),
            key_slot_version: 0,
            parked_keys: Vec::new(),
        };
        cfg.ensure_profiles();
        if !cfg.api_key.is_empty() {
            cfg.api_key_profile = cfg.active_profile_id.clone();
        }
        cfg
    }
}

impl CorrectorConfig {
    /// The key the corrector may send. A key parked for another profile
    /// stays in the field so it is not lost, and is not returned here.
    pub fn effective_api_key(&self) -> String {
        if self.key_owned_by_active() {
            self.api_key.clone()
        } else {
            String::new()
        }
    }

    pub fn has_api_key(&self) -> bool {
        !self.effective_api_key().trim().is_empty()
    }

    pub fn key_owned_by_active(&self) -> bool {
        let marker = self.api_key_profile.trim();
        marker.is_empty() || marker == self.active_profile_id.trim()
    }

    /// Seed one profile from the single-slot fields when an old config has
    /// none, and point `active_profile_id` at a profile that exists.
    /// Does not copy a profile back onto the fields; load does that separately
    /// so an in-progress edit is not overwritten.
    pub fn ensure_profiles(&mut self) -> bool {
        let before = (self.profiles.clone(), self.active_profile_id.clone());
        let book = LlmProfileBook::ensure(
            std::mem::take(&mut self.profiles),
            std::mem::take(&mut self.active_profile_id),
            Endpoint {
                provider: self.provider.clone(),
                base_url: self.base_url.clone(),
                model: self.model.clone(),
            },
            "default",
        );
        self.profiles = book.profiles;
        self.active_profile_id = book.active_id;
        self.parked_keys
            .retain(|key| key.profile_id != self.active_profile_id && !key.api_key.is_empty());
        before != (self.profiles.clone(), self.active_profile_id.clone())
    }

    pub fn active_profile(&self) -> Option<&LlmProfile> {
        self.profiles
            .iter()
            .find(|profile| profile.id == self.active_profile_id)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct InjectConfig {
    /// auto | paste | type | copy_only
    pub mode: String,
    pub preserve_clipboard: bool,
    /// After stop_and_transcribe, insert into frontmost app when accessibility allows.
    pub auto_insert: bool,
}

impl Default for InjectConfig {
    fn default() -> Self {
        Self {
            mode: "auto".into(),
            preserve_clipboard: true,
            auto_insert: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeyConfig {
    pub enabled: bool,
    /// Tauri/global-shortcut format, e.g. "Alt+Space" (set via click-to-record UI)
    pub toggle: String,
    /// Show floating capsule while recording / processing.
    pub show_capsule: bool,
    /// `hold` = push-to-talk (press start, release stop). `toggle` = press to start/stop.
    pub mode: String,
    /// Independent intent chords (translate, raw, …).
    pub intents: Vec<HotkeyIntentConfig>,
}

/// Secondary hold-to-talk with a different post-ASR intent.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeyIntentConfig {
    pub id: String,
    pub chord: String,
    /// hold | toggle (default hold)
    pub mode: String,
    /// default | translate | raw
    pub intent: String,
    /// For intent=translate
    pub target_language: String,
    /// For intent=translate: optional translation style / register.
    /// A preset key (`faithful` | `formal` | `casual` | `social`) or free-form
    /// custom text. `#[serde(default)]` → old configs without it load as `None`
    /// (= faithful translation), so this is backward-compatible.
    #[serde(default)]
    pub translate_style: Option<String>,
    pub enabled: bool,
}

impl Default for HotkeyIntentConfig {
    fn default() -> Self {
        Self {
            id: "translate".into(),
            chord: "Alt+Shift+T".into(),
            mode: "hold".into(),
            intent: "translate".into(),
            target_language: "en".into(),
            translate_style: None,
            // Ship enabled: secondary translate chord is a core product path.
            enabled: true,
        }
    }
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            toggle: default_hotkey_toggle().into(),
            show_capsule: true,
            mode: "hold".into(),
            intents: vec![HotkeyIntentConfig::default()],
        }
    }
}

fn default_hotkey_toggle() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        "Ctrl+Shift+Space"
    }
    #[cfg(not(target_os = "windows"))]
    {
        "Alt+Space"
    }
}

/// Ensure a usable translate intent exists; align mode with primary hotkey.
pub fn ensure_default_intents(cfg: &mut HotkeyConfig) {
    let primary_mode = if cfg.is_hold_mode() { "hold" } else { "toggle" };
    if cfg.intents.is_empty() {
        cfg.intents.push(HotkeyIntentConfig {
            mode: primary_mode.into(),
            ..HotkeyIntentConfig::default()
        });
        return;
    }
    for i in &mut cfg.intents {
        // One global hold/toggle setting — per-intent mode confused users.
        i.mode = primary_mode.into();
        if i.chord.trim().is_empty() {
            i.chord = "Alt+Shift+T".into();
        }
        if i.intent.eq_ignore_ascii_case("translate") && i.target_language.trim().is_empty() {
            i.target_language = "en".into();
        }
        // Never rewrite a user-chosen chord (including pure modifiers like Control+Alt).
    }
    if !cfg
        .intents
        .iter()
        .any(|i| i.intent.eq_ignore_ascii_case("translate"))
    {
        cfg.intents.insert(
            0,
            HotkeyIntentConfig {
                mode: primary_mode.into(),
                ..HotkeyIntentConfig::default()
            },
        );
    }
}

// Note: session audio/ASR dumps land in:
//   ~/Library/Application Support/LumenAsr/debug/

impl HotkeyConfig {
    pub fn is_hold_mode(&self) -> bool {
        !matches!(self.mode.to_ascii_lowercase().as_str(), "toggle" | "click")
    }
}

impl HotkeyIntentConfig {
    pub fn to_intent_spec(&self) -> lumen_prompts::IntentSpec {
        match self.intent.to_ascii_lowercase().as_str() {
            "translate" => lumen_prompts::IntentSpec::Translate {
                target_language: if self.target_language.trim().is_empty() {
                    "en".into()
                } else {
                    self.target_language.clone()
                },
                style: self
                    .translate_style
                    .as_ref()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty()),
            },
            "raw" => lumen_prompts::IntentSpec::Raw,
            _ => lumen_prompts::IntentSpec::Default,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LearningConfig {
    /// When true, promote a replacement after it appears `auto_promote_threshold` times.
    pub auto_promote: bool,
    pub auto_promote_threshold: u32,
    /// After successful insert, observe a pinned pane API or Accessibility field for user edits.
    pub post_paste_capture: bool,
    /// Seconds to watch after paste before giving up.
    pub post_paste_seconds: u64,
    /// Persist full dictated/edited evidence locally. Disabled by default;
    /// hashes and compact review proposals are still stored.
    pub persist_edit_evidence_text: bool,
}

impl Default for LearningConfig {
    fn default() -> Self {
        Self {
            auto_promote: false,
            auto_promote_threshold: 3,
            post_paste_capture: true,
            post_paste_seconds: 20,
            persist_edit_evidence_text: false,
        }
    }
}

impl InjectConfig {
    pub fn to_policy(&self) -> lumen_inject::InsertPolicy {
        use lumen_inject::{InjectMode, InsertPolicy};
        let mode = match self.mode.as_str() {
            "paste" => InjectMode::Paste,
            "type" => InjectMode::Type,
            "copy_only" | "copy" => InjectMode::CopyOnly,
            "ax" => InjectMode::Ax,
            _ => InjectMode::Auto,
        };
        InsertPolicy {
            mode,
            preserve_clipboard: self.preserve_clipboard,
            paste_first: true,
        }
    }
}

impl AppConfig {
    pub fn corrector_prompt_input(
        &self,
        intent: lumen_prompts::IntentSpec,
    ) -> lumen_prompts::PromptBuildInput {
        self.output
            .prompt_input_for_asr_provider(&self.asr.provider, intent)
    }

    pub fn load() -> Self {
        Self::load_with(&default_config_path(), secret_store::platform_store())
    }

    /// Load without a credential store: API keys stay exactly as written in
    /// the file. Used by tests and anything that must not touch the Keychain.
    pub fn load_from(path: &PathBuf) -> Self {
        Self::load_with(path, None)
    }

    fn load_with(path: &PathBuf, store: Option<&dyn SecretStore>) -> Self {
        if !path.exists() {
            let mut cfg = Self::default();
            cfg.apply_platform_fallbacks();
            if let Err(e) = cfg.save_with(path, store) {
                tracing::warn!(error = %e, "failed to write default config");
            }
            return cfg;
        }
        match fs::read_to_string(path) {
            Ok(s) => match toml::from_str::<Self>(&s) {
                Ok(mut c) => {
                    ensure_default_intents(&mut c.hotkey);
                    c.asr.migrate_legacy_model_dir();
                    let mut needs_save = c.asr.migrate_legacy_qwen_preset();
                    needs_save |= c.apply_platform_fallbacks();
                    needs_save |= c.ensure_llm_profiles();
                    needs_save |= c.adopt_active_llm_profile();
                    if let Some(store) = store {
                        needs_save |= c.load_secrets(store);
                        needs_save |= c.migrate_asr_key_slot(store);
                        needs_save |= c.migrate_corrector_key_slot(store);
                    }
                    if needs_save {
                        if let Err(error) = c.save_with(path, store) {
                            tracing::warn!(%error, "failed to persist config migrations");
                        }
                    }
                    c
                }
                Err(e) => {
                    tracing::warn!(error = %e, "config parse failed, using defaults");
                    Self::default()
                }
            },
            Err(e) => {
                tracing::warn!(error = %e, "config read failed, using defaults");
                Self::default()
            }
        }
    }

    fn secret_value(&self, slot: &SecretSlot) -> &str {
        match slot {
            // Both ASR accounts back the same single field: only the scoped
            // variant ever appears in the active set, the legacy one is the
            // migration's read source.
            SecretSlot::AsrApiKey { .. } | SecretSlot::AsrApiKeyLegacy => &self.asr.api_key,
            SecretSlot::CorrectorApiKey { .. } | SecretSlot::CorrectorApiKeyLegacy => {
                &self.corrector.api_key
            }
        }
    }

    fn secret_field(&mut self, slot: &SecretSlot) -> &mut String {
        match slot {
            SecretSlot::AsrApiKey { .. } | SecretSlot::AsrApiKeyLegacy => &mut self.asr.api_key,
            SecretSlot::CorrectorApiKey { .. } | SecretSlot::CorrectorApiKeyLegacy => {
                &mut self.corrector.api_key
            }
        }
    }

    /// Whether the `api_key` field's value belongs to the configured
    /// provider (empty marker = legacy unmarked semantics). While false —
    /// a degraded provider switch left the outgoing provider's key in the
    /// field — the key must not be synced into the current provider's
    /// keychain slot (load) nor cleared from the file for it (save): it
    /// stays parked in the field, unusable, until the user re-enters a key
    /// or switches back to its owner.
    fn asr_key_owned_by_current_provider(&self) -> bool {
        let marker = self.asr.api_key_provider.trim().to_ascii_lowercase();
        marker.is_empty() || marker == self.asr.provider.trim().to_ascii_lowercase()
    }

    /// A retried/recovered key may only land in the slot the config is
    /// actually using: an ASR slot scoped to a provider the user has since
    /// switched away from must not overwrite the current provider's field.
    fn slot_is_active(&self, slot: &SecretSlot) -> bool {
        match slot {
            SecretSlot::AsrApiKey { provider } => {
                provider.as_ref() == self.asr.provider.trim().to_ascii_lowercase()
            }
            SecretSlot::CorrectorApiKey { profile_id } => {
                profile_id.as_ref() == self.corrector.active_profile_id.trim()
            }
            SecretSlot::AsrApiKeyLegacy | SecretSlot::CorrectorApiKeyLegacy => false,
        }
    }

    /// Fill one credential from a retried keychain read. Only a slot whose
    /// stored value is still unknown AND whose field is empty can be filled:
    /// a non-empty field holds a plaintext key the store refused to take
    /// over (a failed startup write), and `Known(empty)` means the user
    /// cleared the key on purpose — neither may be replaced by whatever an
    /// older keychain item happens to hold. Returns `true` when the key was
    /// applied.
    pub fn set_secret_from_retry(&mut self, slot: SecretSlot, value: &str) -> bool {
        if value.is_empty()
            || !self.slot_is_active(&slot)
            || !self.secret_value(&slot).is_empty()
            || self.secrets.get(&slot) != SlotSync::Unknown
        {
            return false;
        }
        {
            let field = self.secret_field(&slot);
            *field = value.to_owned();
        }
        // A recovered key comes from the slot's own account, so it belongs to
        // that provider — keep the ownership marker in step.
        if let SecretSlot::AsrApiKey { provider } = &slot {
            self.asr.api_key_provider = provider.as_ref().to_owned();
        }
        if let SecretSlot::CorrectorApiKey { profile_id } = &slot {
            self.corrector.api_key_profile = profile_id.as_ref().to_owned();
        }
        self.secrets.set(&slot, SlotSync::Known(value.to_owned()));
        true
    }

    #[cfg(test)]
    fn set_secret_sync(&mut self, slot: SecretSlot, state: SlotSync) {
        self.secrets.set(&slot, state);
    }

    /// Settle a slot whose retried read succeeded but found nothing stored:
    /// the value is known to be absent (not blocked behind a prompt), so the
    /// retry loop can stop polling. A pending plaintext write (field set,
    /// slot Unknown) keeps its field untouched; the next save re-attempts it.
    pub fn mark_secret_absent(&mut self, slot: SecretSlot) {
        if self.slot_is_active(&slot) && self.secrets.get(&slot) == SlotSync::Unknown {
            self.secrets.set(&slot, SlotSync::Known(String::new()));
        }
    }

    /// Fill API keys from the store, moving any plaintext key into it.
    /// Returns `true` when the file should be rewritten without plaintext.
    fn load_secrets(&mut self, store: &dyn SecretStore) -> bool {
        let sync = self.secrets.clone();
        let mut migrated = false;
        for slot in self.active_secret_slots() {
            // A key still owned by the outgoing provider or profile (degraded
            // switch) must not be written into — nor replaced from — the
            // current slot; it stays parked in the file's field.
            if self.secret_is_parked_foreign(&slot) {
                continue;
            }
            let field = self.secret_field(&slot);
            migrated |= secret_store::load_slot(store, &sync, slot, field) == LoadOutcome::Migrated;
        }
        migrated
    }

    /// One-time migration of the pre-scoping `asr-api-key` keychain item into
    /// the current provider's scoped item. The legacy item authenticated
    /// whatever provider was configured, so scoping it to that provider is
    /// exactly right. Runs only while [`AsrServiceConfig::key_slot_version`]
    /// is `0`; every observable outcome except a failing store bumps the
    /// version, and a later deliberate clear of the scoped key can then never
    /// be resurrected from the still-present legacy item. Returns `true` when
    /// the version bump needs persisting.
    fn migrate_asr_key_slot(&mut self, store: &dyn SecretStore) -> bool {
        if self.asr.key_slot_version >= 1 {
            return false;
        }
        let slot = SecretSlot::AsrApiKey {
            provider: self.asr.provider.trim().to_ascii_lowercase().into(),
        };
        match store.get(slot.clone()) {
            // Scoped item already there (an earlier partial migration): done.
            Ok(Some(_)) => {
                self.asr.key_slot_version = 1;
                true
            }
            Ok(None) => match store.get(SecretSlot::AsrApiKeyLegacy) {
                Ok(Some(legacy)) if !legacy.is_empty() => match store.set(slot.clone(), &legacy) {
                    Ok(()) => {
                        tracing::info!(
                            account = %slot.account(),
                            "legacy asr-api-key item migrated into the provider-scoped slot"
                        );
                        if self.asr.api_key.is_empty() {
                            self.asr.api_key = legacy.clone();
                            self.secrets.set(&slot, SlotSync::Known(legacy.clone()));
                        }
                        self.asr.key_slot_version = 1;
                        true
                    }
                    Err(error) => {
                        tracing::warn!(
                            account = %slot.account(),
                            %error,
                            "asr key slot migration write failed; retrying next launch"
                        );
                        false
                    }
                },
                // Nothing stored pre-scoping (or an empty legacy item):
                // nothing to migrate.
                Ok(_) => {
                    self.asr.key_slot_version = 1;
                    true
                }
                // The legacy read failed (e.g. its access prompt is still
                // pending): retry the whole migration next launch by leaving
                // the version at 0 — bumping here would abandon the key.
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "legacy asr-api-key read failed; slot migration retries next launch"
                    );
                    false
                }
            },
            // The scoped read itself failed (e.g. prompt pending): retry the
            // whole migration on the next launch by leaving the version at 0.
            Err(error) => {
                tracing::warn!(
                    account = %slot.account(),
                    %error,
                    "asr key slot migration read failed; retrying next launch"
                );
                false
            }
        }
    }

    /// Request-path completion of a pending key-slot migration: when the
    /// startup migration could not read the legacy item in time (its access
    /// prompt was pending or denied) and the config is still in the
    /// pre-scoping state, adopt a successfully read legacy key for the
    /// current provider — the same assumption the load-time migration makes
    /// (the legacy key authenticated whatever provider was configured).
    /// Returns the adopted key, or `None` when the state is not pending or
    /// the store refuses the write.
    pub fn adopt_legacy_key_if_pending(&mut self, store: &dyn SecretStore) -> Option<String> {
        // State guards BEFORE the legacy read: once the migration is done
        // (or a key is held), no recovery attempt may touch the legacy item —
        // each read risks re-prompting the keychain access dialog.
        if self.asr.key_slot_version != 0
            || !self.asr.api_key_provider.trim().is_empty()
            || !self.asr.api_key.trim().is_empty()
        {
            return None;
        }
        let legacy = store.get(SecretSlot::AsrApiKeyLegacy).ok().flatten()?;
        self.adopt_legacy_key(store, &legacy)
    }

    /// [`adopt_legacy_key_if_pending`] with the legacy value already read
    /// (e.g. by a patient read that waited out the access prompt): finishes
    /// the pending migration without re-reading — and thus without risking
    /// another prompt.
    pub fn adopt_legacy_key(&mut self, store: &dyn SecretStore, legacy: &str) -> Option<String> {
        if self.asr.key_slot_version != 0
            || !self.asr.api_key_provider.trim().is_empty()
            || !self.asr.api_key.trim().is_empty()
            || legacy.trim().is_empty()
        {
            return None;
        }
        let slot = SecretSlot::AsrApiKey {
            provider: self.asr.provider.trim().to_ascii_lowercase().into(),
        };
        // The scoped slot must still be absent: a completed (or partially
        // completed) migration means there is nothing to adopt.
        if !matches!(store.get(slot.clone()), Ok(None)) {
            return None;
        }
        let legacy = legacy.to_owned();
        store.set(slot.clone(), &legacy).ok()?;
        self.asr.api_key = legacy.clone();
        self.asr.api_key_provider = self.asr.provider.trim().to_ascii_lowercase();
        self.asr.key_slot_version = 1;
        self.secrets.set(&slot, SlotSync::Known(legacy.clone()));
        tracing::info!(
            account = %slot.account(),
            "legacy asr-api-key adopted into the provider-scoped slot on first use"
        );
        Some(legacy)
    }

    /// Apply the incoming provider's preset defaults on a switch. The preset
    /// is the authority for whether a model name applies: assigning
    /// `default_model` unconditionally (including empty — e.g. Volcengine)
    /// clears the outgoing provider's model instead of leaving a stale
    /// `gpt-transcribe` in the config. `base_url` stays conditional so a
    /// preset without an endpoint never blanks a user's custom value.
    /// A same-provider call is a no-op: re-saving the current provider must
    /// not reset a user's customized model back to the preset default.
    pub fn apply_asr_preset_defaults(&mut self, new_provider: &str) {
        let new_provider = new_provider.trim().to_ascii_lowercase();
        if new_provider == self.asr.provider.trim().to_ascii_lowercase() {
            return;
        }
        if let Some(p) = crate::provider_presets::asr_preset_by_id(&new_provider) {
            if !p.base_url.is_empty() {
                self.asr.base_url = p.base_url;
            }
            self.asr.model = p.default_model;
        }
    }

    /// Switch the configured ASR provider, keeping each provider's key in its
    /// own keychain slot: the outgoing provider's key is persisted under its
    /// account and the incoming provider's key (empty when never configured)
    /// is loaded into the field. Without this, one shared item would hand
    /// e.g. a MiniMax key to Volcengine on every switch. With no credential
    /// store (plaintext platforms) the single field simply carries over, as
    /// before.
    pub fn switch_asr_provider(&mut self, new_provider: &str, store: Option<&dyn SecretStore>) {
        let new_provider = new_provider.trim().to_ascii_lowercase();
        let old_provider = self.asr.provider.trim().to_ascii_lowercase();
        if new_provider == old_provider {
            // Normalize the stored casing even on a no-op switch.
            self.asr.provider = new_provider;
            return;
        }
        let Some(store) = store else {
            // No credential store (plaintext platforms): the single field
            // carries over unchanged, so it still belongs to the outgoing
            // provider — mark it as such, which makes `keyed_cloud_key_ready`
            // false until the user re-enters a key (empty field: marker is
            // moot, point it at the new provider).
            self.asr.api_key_provider = if self.asr.api_key.trim().is_empty() {
                new_provider.clone()
            } else {
                old_provider.clone()
            };
            self.asr.provider = new_provider;
            return;
        };
        // The field's key belongs to its ownership marker (set by an earlier
        // degraded switch), falling back to the configured provider for
        // unmarked legacy configs — parking it under the *owner* is what lets
        // a degraded switch round-trip back without mis-attributing the key.
        let key_owner = {
            let marker = self.asr.api_key_provider.trim().to_ascii_lowercase();
            if marker.is_empty() {
                old_provider.clone()
            } else {
                marker
            }
        };
        let old_slot = SecretSlot::AsrApiKey {
            provider: key_owner.clone().into(),
        };
        // Persist the current key under the outgoing provider first. If the
        // store refuses (it stayed in the file as plaintext), keep it in the
        // field rather than losing it — but leave the ownership marker on the
        // outgoing provider so the keyed providers never send it to the new
        // one: `keyed_cloud_key_ready` stays false until the user re-enters
        // the key, and switching back re-validates it. Never data loss.
        let current = self.asr.api_key.clone();
        if !secret_store::save_slot(store, &self.secrets, old_slot.clone(), &current) {
            tracing::warn!(
                account = %old_slot.account(),
                "could not persist the outgoing provider's key; keeping it in the config field"
            );
            // The field keeps the outgoing provider's key (never dropped),
            // and the marker pins it to that provider: the keyed providers
            // refuse to send it until the user re-enters a key, and
            // switching back re-validates it without retyping.
            self.asr.api_key_provider = if current.trim().is_empty() {
                new_provider.clone()
            } else {
                key_owner.clone()
            };
            self.asr.provider = new_provider;
            return;
        }
        self.asr.provider = new_provider.clone();
        self.asr.api_key_provider = new_provider.clone();
        let new_slot = SecretSlot::AsrApiKey {
            provider: new_provider.into(),
        };
        match store.get(new_slot.clone()) {
            Ok(stored) => {
                let value = stored.unwrap_or_default();
                self.asr.api_key = value.clone();
                self.secrets.set(&new_slot, SlotSync::Known(value));
            }
            // The read failed (prompt pending): run keyless rather than leak
            // the old provider's key to the new one. The field stays empty
            // and the slot Unknown, so the patient-read retry can still fill
            // it once the prompt is answered.
            Err(error) => {
                tracing::warn!(
                    account = %new_slot.account(),
                    %error,
                    "could not read the incoming provider's key; continuing without it"
                );
                self.asr.api_key.clear();
                self.secrets.set(&new_slot, SlotSync::Unknown);
            }
        }
    }

    fn active_secret_slots(&self) -> Vec<SecretSlot> {
        SecretSlot::active(&self.asr.provider, &self.corrector.active_profile_id)
    }

    fn secret_is_parked_foreign(&self, slot: &SecretSlot) -> bool {
        match slot {
            SecretSlot::AsrApiKey { .. } => !self.asr_key_owned_by_current_provider(),
            SecretSlot::CorrectorApiKey { .. } => !self.corrector.key_owned_by_active(),
            SecretSlot::AsrApiKeyLegacy | SecretSlot::CorrectorApiKeyLegacy => false,
        }
    }

    pub(crate) fn ensure_llm_profiles(&mut self) -> bool {
        self.corrector.ensure_profiles()
    }

    /// Make `provider` / `base_url` / `model` follow the active profile.
    fn adopt_active_llm_profile(&mut self) -> bool {
        let Some(active) = self.corrector.active_profile().cloned() else {
            return false;
        };
        if self.corrector.provider == active.provider
            && self.corrector.base_url == active.base_url
            && self.corrector.model == active.model
        {
            return false;
        }
        self.corrector.provider = active.provider;
        self.corrector.base_url = active.base_url;
        self.corrector.model = active.model;
        true
    }

    /// Copy the live endpoint fields onto the active profile.
    pub(crate) fn sync_active_profile_from_fields(&mut self, name: Option<String>) {
        self.ensure_llm_profiles();
        let endpoint = Endpoint {
            provider: self.corrector.provider.clone(),
            base_url: self.corrector.base_url.clone(),
            model: self.corrector.model.clone(),
        };
        let mut book = self.profile_book();
        if book.write_active(endpoint, name.as_deref()).is_ok() {
            self.corrector.profiles = book.profiles;
        }
    }

    fn profile_book(&self) -> LlmProfileBook {
        LlmProfileBook {
            profiles: self.corrector.profiles.clone(),
            active_id: self.corrector.active_profile_id.clone(),
        }
    }

    fn corrector_key_owner(&self) -> String {
        let marker = self.corrector.api_key_profile.trim();
        if marker.is_empty() {
            self.corrector.active_profile_id.clone()
        } else {
            marker.to_string()
        }
    }

    fn stash_parked_key(&mut self, profile_id: &str, api_key: &str) {
        let profile_id = profile_id.trim();
        if profile_id.is_empty() {
            return;
        }
        self.corrector
            .parked_keys
            .retain(|key| key.profile_id != profile_id);
        if !api_key.is_empty() {
            self.corrector.parked_keys.push(ParkedCorrectorKey {
                profile_id: profile_id.to_string(),
                api_key: api_key.to_string(),
            });
        }
    }

    fn take_parked_key(&mut self, profile_id: &str) -> String {
        let profile_id = profile_id.trim();
        if let Some(index) = self
            .corrector
            .parked_keys
            .iter()
            .position(|key| key.profile_id == profile_id)
        {
            return self.corrector.parked_keys.remove(index).api_key;
        }
        String::new()
    }

    fn project_active_profile(&mut self) {
        if let Some(active) = self.corrector.active_profile().cloned() {
            self.corrector.provider = active.provider;
            self.corrector.base_url = active.base_url;
            self.corrector.model = active.model;
        }
    }

    /// One-time copy of the unscoped `corrector-api-key` item into the active
    /// profile's slot. A failing read leaves the version at 0 so the next
    /// launch tries again instead of abandoning the key.
    fn migrate_corrector_key_slot(&mut self, store: &dyn SecretStore) -> bool {
        if self.corrector.key_slot_version >= 1 {
            return false;
        }
        self.ensure_llm_profiles();
        let slot = SecretSlot::corrector(&self.corrector.active_profile_id);
        match store.get(slot.clone()) {
            Ok(Some(_)) => {
                self.corrector.key_slot_version = 1;
                true
            }
            Ok(None) => match store.get(SecretSlot::CorrectorApiKeyLegacy) {
                Ok(Some(legacy)) if !legacy.is_empty() => match store.set(slot.clone(), &legacy) {
                    Ok(()) => {
                        tracing::info!(
                            account = %slot.account(),
                            "legacy corrector-api-key item migrated into the profile slot"
                        );
                        if self.corrector.api_key.is_empty() {
                            self.corrector.api_key = legacy.clone();
                            self.corrector.api_key_profile =
                                self.corrector.active_profile_id.clone();
                            self.secrets.set(&slot, SlotSync::Known(legacy));
                        }
                        self.corrector.key_slot_version = 1;
                        true
                    }
                    Err(error) => {
                        tracing::warn!(
                            account = %slot.account(),
                            %error,
                            "corrector key slot migration write failed; retrying next launch"
                        );
                        false
                    }
                },
                Ok(_) => {
                    self.corrector.key_slot_version = 1;
                    true
                }
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "legacy corrector-api-key read failed; slot migration retries next launch"
                    );
                    false
                }
            },
            Err(error) => {
                tracing::warn!(
                    account = %slot.account(),
                    %error,
                    "corrector key slot migration read failed; retrying next launch"
                );
                false
            }
        }
    }

    /// Request-path completion of a pending corrector key migration. Same
    /// rule as the ASR legacy item: the unscoped key authenticated whatever
    /// endpoint was configured, so it belongs to the profile that was active.
    pub fn adopt_legacy_corrector_key(
        &mut self,
        store: &dyn SecretStore,
        legacy: &str,
    ) -> Option<String> {
        if self.corrector.key_slot_version != 0
            || !self.corrector.api_key_profile.trim().is_empty()
            || !self.corrector.api_key.trim().is_empty()
            || legacy.trim().is_empty()
        {
            return None;
        }
        self.ensure_llm_profiles();
        let slot = SecretSlot::corrector(&self.corrector.active_profile_id);
        if !matches!(store.get(slot.clone()), Ok(None)) {
            return None;
        }
        let legacy = legacy.to_owned();
        store.set(slot.clone(), &legacy).ok()?;
        self.corrector.api_key = legacy.clone();
        self.corrector.api_key_profile = self.corrector.active_profile_id.clone();
        self.corrector.key_slot_version = 1;
        self.secrets.set(&slot, SlotSync::Known(legacy.clone()));
        tracing::info!(
            account = %slot.account(),
            "legacy corrector-api-key adopted into the profile slot on first use"
        );
        Some(legacy)
    }

    /// Switch the active endpoint profile. Each profile's key stays in its
    /// own slot. With no credential store the keys swap through `parked_keys`.
    /// A store that refuses the outgoing key keeps that key in the field and
    /// marks its owner, so it is never sent to the profile that is now active.
    pub(crate) fn switch_llm_profile(
        &mut self,
        target_id: &str,
        store: Option<&dyn SecretStore>,
    ) -> Result<(), String> {
        self.ensure_llm_profiles();
        let target_id = target_id.trim();
        if !self
            .corrector
            .profiles
            .iter()
            .any(|profile| profile.id == target_id)
        {
            return Err("没有这份模型配置".into());
        }
        if target_id == self.corrector.active_profile_id {
            self.project_active_profile();
            return Ok(());
        }
        let owner = self.corrector_key_owner();
        let current = self.corrector.api_key.clone();
        let Some(store) = store else {
            self.stash_parked_key(&owner, &current);
            let incoming = self.take_parked_key(target_id);
            self.corrector.api_key = incoming;
            self.corrector.api_key_profile = target_id.to_string();
            self.corrector.active_profile_id = target_id.to_string();
            self.project_active_profile();
            return Ok(());
        };
        let old_slot = SecretSlot::corrector(&owner);
        if !secret_store::save_slot(store, &self.secrets, old_slot.clone(), &current) {
            tracing::warn!(
                account = %old_slot.account(),
                "could not persist the outgoing profile's key; keeping it in the config field"
            );
            self.corrector.api_key_profile = if current.trim().is_empty() {
                target_id.to_string()
            } else {
                owner
            };
            self.corrector.active_profile_id = target_id.to_string();
            self.project_active_profile();
            return Ok(());
        }
        self.stash_parked_key(&owner, &current);
        self.corrector.active_profile_id = target_id.to_string();
        self.corrector.api_key_profile = target_id.to_string();
        let new_slot = SecretSlot::corrector(target_id);
        match store.get(new_slot.clone()) {
            Ok(stored) => {
                let mut value = stored.unwrap_or_default();
                if value.is_empty() {
                    value = self.take_parked_key(target_id);
                } else {
                    self.corrector
                        .parked_keys
                        .retain(|key| key.profile_id != target_id);
                }
                self.corrector.api_key = value.clone();
                self.secrets.set(&new_slot, SlotSync::Known(value));
            }
            Err(error) => {
                tracing::warn!(
                    account = %new_slot.account(),
                    %error,
                    "could not read the incoming profile's key; continuing without it"
                );
                let parked = self.take_parked_key(target_id);
                if parked.is_empty() {
                    self.corrector.api_key.clear();
                    self.secrets.set(&new_slot, SlotSync::Unknown);
                } else {
                    self.corrector.api_key = parked;
                    self.secrets.set(&new_slot, SlotSync::Unknown);
                }
            }
        }
        self.project_active_profile();
        Ok(())
    }

    /// Append a profile and make it active. The previous profile keeps the
    /// endpoint it already had. Its key is parked first; if the store refuses
    /// that write, nothing is added.
    pub(crate) fn add_llm_profile(
        &mut self,
        profile: LlmProfile,
        api_key: String,
        store: Option<&dyn SecretStore>,
    ) -> Result<(), String> {
        self.ensure_llm_profiles();
        let mut book = self.profile_book();
        book.insert(profile.clone()).map_err(|error| match error {
            lumen_llm_settings::ProfileError::DuplicateId => "这份配置已经存在".to_string(),
            lumen_llm_settings::ProfileError::InvalidId => "配置 id 无效".to_string(),
            other => other.to_string(),
        })?;
        let owner = self.corrector_key_owner();
        let current = self.corrector.api_key.clone();
        if let Some(store) = store {
            let slot = SecretSlot::corrector(&owner);
            if !secret_store::save_slot(store, &self.secrets, slot, &current) {
                return Err("当前配置的 API Key 没能写入钥匙串，没有新建配置。".into());
            }
        }
        if owner != profile.id {
            self.stash_parked_key(&owner, &current);
        }
        self.corrector.profiles = book.profiles;
        self.corrector.active_profile_id = profile.id.clone();
        self.corrector.provider = profile.provider;
        self.corrector.base_url = profile.base_url;
        self.corrector.model = profile.model;
        self.corrector.api_key = api_key;
        self.corrector.api_key_profile = profile.id;
        Ok(())
    }

    /// Remove a profile and its key. The last profile stays. Removing the
    /// active one first switches to the neighbor, and aborts if that switch
    /// cannot put the current key away.
    pub(crate) fn delete_llm_profile(
        &mut self,
        id: &str,
        store: Option<&dyn SecretStore>,
    ) -> Result<(), String> {
        self.ensure_llm_profiles();
        let id = id.trim();
        let mut book = self.profile_book();
        let was_active = book.active_id == id;
        book.delete(id).map_err(|error| match error {
            lumen_llm_settings::ProfileError::LastProfile => "至少保留一份模型配置".to_string(),
            lumen_llm_settings::ProfileError::Missing => "没有这份模型配置".to_string(),
            other => other.to_string(),
        })?;
        let successor = book.active_id.clone();
        if was_active && successor != id {
            if let Some(store) = store {
                let owner = self.corrector_key_owner();
                let current = self.corrector.api_key.clone();
                if !current.trim().is_empty()
                    && !secret_store::save_slot(
                        store,
                        &self.secrets,
                        SecretSlot::corrector(&owner),
                        &current,
                    )
                {
                    return Err("当前配置的 API Key 没能写入钥匙串，没有删除。".into());
                }
            }
            self.switch_llm_profile(&successor, store)?;
        }
        self.corrector.profiles.retain(|profile| profile.id != id);
        self.corrector
            .parked_keys
            .retain(|key| key.profile_id != id);
        if let Some(store) = store {
            if let Err(error) = store.delete(SecretSlot::corrector(id)) {
                tracing::warn!(%error, "could not delete the removed profile's key");
            }
        }
        if self.corrector.active_profile_id == id {
            self.corrector.active_profile_id = successor;
            self.project_active_profile();
        }
        Ok(())
    }

    pub fn save(&self) -> Result<(), String> {
        self.save_with(&default_config_path(), secret_store::platform_store())
    }

    /// Save without a credential store (API keys written as-is).
    pub fn save_to(&self, path: &PathBuf) -> Result<(), String> {
        self.save_with(path, None)
    }

    fn save_with(&self, path: &PathBuf, store: Option<&dyn SecretStore>) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        // Load treats the active profile as the endpoint. Copy the live fields
        // onto it before writing, or the next launch puts the previous model back.
        let mut persisted = self.clone();
        persisted.sync_active_profile_from_fields(None);
        let Some(store) = store else {
            let s = toml::to_string_pretty(&persisted).map_err(|e| e.to_string())?;
            return write_private(path, s.as_bytes());
        };
        // Write the file first, without keys: if that fails the Keychain is
        // left untouched, so a stale plaintext key in the old file can never
        // be migrated over a newer Keychain value on the next load.
        let mut on_disk = persisted;
        let parked: Vec<ParkedCorrectorKey> = self
            .corrector
            .parked_keys
            .iter()
            .filter(|key| {
                key.profile_id != self.corrector.active_profile_id && !key.api_key.is_empty()
            })
            .cloned()
            .collect();
        on_disk.corrector.parked_keys.clear();
        for slot in self.active_secret_slots() {
            if self.secret_is_parked_foreign(&slot) {
                // The field parks the outgoing owner’s key; it stays in the
                // file instead of being cleared and mis-filed under the
                // current slot.
                continue;
            }
            on_disk.secret_field(&slot).clear();
        }
        let s = toml::to_string_pretty(&on_disk).map_err(|e| e.to_string())?;
        write_private(path, s.as_bytes())?;

        // Then sync the Keychain; any key it refuses goes back into the file so
        // it is never lost.
        let mut kept_plaintext = false;
        for slot in self.active_secret_slots() {
            if self.secret_is_parked_foreign(&slot) {
                kept_plaintext = true;
                continue;
            }
            let mut value = self.secret_value(&slot).to_owned();
            if !secret_store::save_slot(store, &self.secrets, slot.clone(), &value) {
                let field = on_disk.secret_field(&slot);
                std::mem::swap(field, &mut value);
                kept_plaintext = true;
            }
        }
        for key in parked {
            let slot = SecretSlot::corrector(&key.profile_id);
            // Parked profiles do not share the active slot's sync record:
            // writing them through `save_slot` would treat another profile's
            // last-known value as this one's.
            match store.set(slot, &key.api_key) {
                Ok(()) => {}
                Err(error) => {
                    tracing::warn!(
                        profile_id = %key.profile_id,
                        %error,
                        "keychain write failed; keeping the parked API key in the config file"
                    );
                    on_disk.corrector.parked_keys.push(key);
                    kept_plaintext = true;
                }
            }
        }
        if kept_plaintext {
            let s = toml::to_string_pretty(&on_disk).map_err(|e| e.to_string())?;
            write_private(path, s.as_bytes())?;
        }
        Ok(())
    }
}

/// Write the config file readable only by the current user: it may still hold
/// API keys where no credential store is available.
fn write_private(path: &PathBuf, contents: &[u8]) -> Result<(), String> {
    // Write a sibling temp file and rename it over the config, so a failure at
    // any step leaves the previous file intact instead of a truncated one.
    let file_name = path
        .file_name()
        .ok_or_else(|| format!("config path has no file name: {}", path.display()))?;
    let mut tmp_name = file_name.to_os_string();
    tmp_name.push(".tmp");
    let tmp = path.with_file_name(tmp_name);
    let written = write_new_private(&tmp, contents)
        .and_then(|()| fs::rename(&tmp, path).map_err(|e| e.to_string()));
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

fn write_new_private(path: &PathBuf, contents: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        // `mode` only applies on creation; a leftover temp file may be wider.
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|e| e.to_string())?;
    }
    file.write_all(contents).map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn roundtrip_toml() {
        let mut cfg = AppConfig::default();
        cfg.corrector.model = "test-model".into();
        cfg.asr.model_dir = "/models/custom-sensevoice".into();
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("lumen-cfg-{n}.toml"));
        cfg.save_to(&path).unwrap();
        let loaded = AppConfig::load_from(&path);
        assert_eq!(loaded.corrector.model, "test-model");
        assert_eq!(loaded.asr.model_dir, "/models/custom-sensevoice");
        assert_eq!(loaded.asr.sensevoice_model_dir, "/models/custom-sensevoice");
        let _ = fs::remove_file(path);
    }

    fn temp_config_path(tag: &str) -> PathBuf {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("lumen-cfg-{tag}-{n}.toml"))
    }

    #[test]
    fn retried_secret_read_fills_only_unknown_slots() {
        use crate::secret_store::SlotSync;
        let mut cfg = AppConfig::default();
        // Default provider is local_sensevoice — the slot the config starts with.
        let asr = || SecretSlot::AsrApiKey {
            provider: "local_sensevoice".into(),
        };

        // Unknown (a startup read timed out on the keychain prompt): the
        // retried key is applied and remembered.
        assert!(cfg.set_secret_from_retry(asr(), "sk-recovered"));
        assert_eq!(cfg.asr.api_key, "sk-recovered");

        // A later retry of the same slot no longer applies (state is Known).
        assert!(!cfg.set_secret_from_retry(asr(), "sk-other"));
        assert_eq!(cfg.asr.api_key, "sk-recovered");

        // A retried read for a provider the config has switched away from
        // must not touch the field (the parked task outlived the switch).
        let mut switched = AppConfig::default();
        switched.asr.provider = "minimax".into();
        let stale = SecretSlot::AsrApiKey {
            provider: "volcengine".into(),
        };
        assert!(!switched.set_secret_from_retry(stale, "sk-stale-vendor"));
        assert_eq!(switched.asr.api_key, "");

        // Known(empty) — the user cleared the key on purpose — must not be
        // resurrected by a retry.
        let mut cleared = AppConfig::default();
        cleared.set_secret_sync(
            SecretSlot::corrector("default"),
            SlotSync::Known(String::new()),
        );
        assert!(!cleared.set_secret_from_retry(SecretSlot::corrector("default"), "sk-ghost"));
        assert_eq!(cleared.corrector.api_key, "");

        // An empty recovery value never writes anything.
        let mut empty = AppConfig::default();
        assert!(!empty.set_secret_from_retry(
            SecretSlot::AsrApiKey {
                provider: empty.asr.provider.clone().into()
            },
            ""
        ));

        // A plaintext key the store refused to take over (failed startup
        // write leaves the field set and the slot Unknown) is never replaced
        // by an older keychain item.
        let mut plaintext = AppConfig::default();
        plaintext.asr.api_key = "sk-kept-plaintext".into();
        assert!(!plaintext.set_secret_from_retry(
            SecretSlot::AsrApiKey {
                provider: plaintext.asr.provider.clone().into()
            },
            "sk-stale"
        ));
        assert_eq!(plaintext.asr.api_key, "sk-kept-plaintext");
    }

    #[test]
    fn marking_a_slot_absent_settles_the_retry_loop() {
        use crate::secret_store::SlotSync;
        let mut cfg = AppConfig::default();

        // A read that succeeds but finds nothing settles the slot as known
        // and empty; the loop stops polling and a later key cannot appear.
        cfg.mark_secret_absent(SecretSlot::corrector("default"));
        assert_eq!(
            cfg.secrets.get(&SecretSlot::corrector("default")),
            SlotSync::Known(String::new())
        );
        assert!(!cfg.set_secret_from_retry(SecretSlot::corrector("default"), "sk-late"));

        // Settling never disturbs a slot that is already known.
        let mut known = AppConfig::default();
        let known_asr = SecretSlot::AsrApiKey {
            provider: known.asr.provider.trim().to_ascii_lowercase().into(),
        };
        known.set_secret_sync(known_asr.clone(), SlotSync::Known("sk-live".into()));
        known.mark_secret_absent(known_asr.clone());
        assert_eq!(
            known.secrets.get(&known_asr),
            SlotSync::Known("sk-live".into())
        );
    }

    #[test]
    fn plaintext_api_keys_move_into_store_and_out_of_file() {
        use crate::secret_store::tests::FakeStore;
        let store = FakeStore::default();
        let path = temp_config_path("secrets");
        let mut cfg = AppConfig::default();
        cfg.asr.api_key = "sk-asr".into();
        cfg.corrector.api_key = "sk-llm".into();
        cfg.save_to(&path).unwrap();

        let loaded = AppConfig::load_with(&path, Some(&store));
        assert_eq!(loaded.asr.api_key, "sk-asr");
        assert_eq!(loaded.corrector.api_key, "sk-llm");
        let on_disk = fs::read_to_string(&path).unwrap();
        assert!(!on_disk.contains("sk-asr"), "{on_disk}");
        assert!(!on_disk.contains("sk-llm"), "{on_disk}");

        // A later launch reads the keys back from the store.
        let reloaded = AppConfig::load_with(&path, Some(&store));
        assert_eq!(reloaded.asr.api_key, "sk-asr");
        assert_eq!(reloaded.corrector.api_key, "sk-llm");
        let _ = fs::remove_file(path);
    }

    #[test]
    fn old_corrector_toml_becomes_one_profile() {
        let path = temp_config_path("legacy-llm");
        fs::write(
            &path,
            r#"
[corrector]
enabled = true
use_captured_context = false
provider = "minimax"
base_url = "https://api.minimaxi.com/v1"
model = "MiniMax-M3"
api_key = "sk-old"
timeout_secs = 60
"#,
        )
        .unwrap();
        let loaded = AppConfig::load_from(&path);
        assert_eq!(loaded.corrector.profiles.len(), 1);
        assert_eq!(loaded.corrector.active_profile_id, "default");
        assert_eq!(loaded.corrector.profiles[0].model, "MiniMax-M3");
        assert_eq!(loaded.corrector.profiles[0].provider, "minimax");
        assert_eq!(loaded.corrector.provider, "minimax");
        assert_eq!(loaded.corrector.api_key, "sk-old");
        let _ = fs::remove_file(path);
    }

    #[test]
    fn llm_profiles_switch_keys_without_a_store() {
        let mut cfg = AppConfig::default();
        cfg.corrector.provider = "minimax".into();
        cfg.corrector.base_url = "https://api.minimaxi.com/v1".into();
        cfg.corrector.model = "MiniMax-M3".into();
        cfg.corrector.api_key = "sk-mini".into();
        cfg.corrector.api_key_profile = "default".into();
        cfg.sync_active_profile_from_fields(Some("MiniMax".into()));
        cfg.add_llm_profile(
            lumen_llm_settings::LlmProfile {
                id: "other".into(),
                name: "OpenAI".into(),
                provider: "openai".into(),
                base_url: "https://api.openai.com/v1".into(),
                model: "gpt-4o-mini".into(),
            },
            "sk-openai".into(),
            None,
        )
        .unwrap();
        assert_eq!(cfg.corrector.model, "gpt-4o-mini");
        assert_eq!(cfg.corrector.api_key, "sk-openai");
        cfg.switch_llm_profile("default", None).unwrap();
        assert_eq!(cfg.corrector.provider, "minimax");
        assert_eq!(cfg.corrector.model, "MiniMax-M3");
        assert_eq!(cfg.corrector.api_key, "sk-mini");
        cfg.switch_llm_profile("other", None).unwrap();
        assert_eq!(cfg.corrector.api_key, "sk-openai");
        cfg.delete_llm_profile("default", None).unwrap();
        assert_eq!(cfg.corrector.profiles.len(), 1);
        assert!(cfg.delete_llm_profile("other", None).is_err());
    }

    #[test]
    fn llm_profile_keys_stay_in_separate_store_slots() {
        use crate::secret_store::tests::FakeStore;
        let store = FakeStore::default();
        let mut cfg = AppConfig::default();
        cfg.corrector.api_key = "sk-default".into();
        cfg.corrector.api_key_profile = cfg.corrector.active_profile_id.clone();
        cfg.add_llm_profile(
            lumen_llm_settings::LlmProfile {
                id: "other".into(),
                name: "OpenAI".into(),
                provider: "openai".into(),
                base_url: "https://api.openai.com/v1".into(),
                model: "gpt-4o-mini".into(),
            },
            "sk-other".into(),
            Some(&store),
        )
        .unwrap();
        assert_eq!(
            store
                .get(SecretSlot::corrector("default"))
                .unwrap()
                .as_deref(),
            Some("sk-default")
        );
        assert_eq!(cfg.corrector.api_key, "sk-other");
        cfg.switch_llm_profile("default", Some(&store)).unwrap();
        assert_eq!(cfg.corrector.api_key, "sk-default");
        assert_eq!(cfg.corrector.active_profile_id, "default");
        assert_eq!(
            store
                .get(SecretSlot::corrector("other"))
                .unwrap()
                .as_deref(),
            Some("sk-other")
        );
        assert_eq!(
            store
                .get(SecretSlot::corrector("default"))
                .unwrap()
                .as_deref(),
            Some("sk-default")
        );
    }

    #[test]
    fn legacy_corrector_key_migrates_into_the_default_profile_slot() {
        use crate::secret_store::tests::FakeStore;
        let store = FakeStore::default();
        store
            .items
            .lock()
            .insert("corrector-api-key".into(), "sk-legacy".into());
        let path = temp_config_path("corrector-slot");
        let mut cfg = AppConfig::default();
        cfg.corrector.api_key.clear();
        cfg.corrector.api_key_profile.clear();
        cfg.save_to(&path).unwrap();

        let loaded = AppConfig::load_with(&path, Some(&store));
        assert_eq!(loaded.corrector.api_key, "sk-legacy");
        assert_eq!(
            store
                .items
                .lock()
                .get("corrector-api-key-default")
                .map(String::as_str),
            Some("sk-legacy")
        );
        assert_eq!(loaded.corrector.key_slot_version, 1);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn failed_profile_switch_does_not_send_the_old_key() {
        use crate::secret_store::tests::FakeStore;
        let store = FakeStore::default();
        *store.fail.lock() = true;
        let mut cfg = AppConfig::default();
        cfg.corrector.api_key = "sk-old".into();
        cfg.corrector.api_key_profile = "default".into();
        cfg.corrector.profiles.push(lumen_llm_settings::LlmProfile {
            id: "other".into(),
            name: "OpenAI".into(),
            provider: "openai".into(),
            base_url: "https://api.openai.com/v1".into(),
            model: "gpt-4o-mini".into(),
        });
        cfg.switch_llm_profile("other", Some(&store)).unwrap();
        assert_eq!(cfg.corrector.active_profile_id, "other");
        assert_eq!(cfg.corrector.provider, "openai");
        assert_eq!(cfg.corrector.api_key, "sk-old");
        assert!(cfg.corrector.effective_api_key().is_empty());
    }

    #[test]
    fn preset_defaults_clear_the_model_for_no_model_providers() {
        // OpenAI carries a model name; Volcengine's preset has neither a
        // default model nor a model list — switching to it must clear the
        // outgoing provider's model instead of leaving a stale gpt-transcribe.
        let mut cfg = AppConfig::default();
        cfg.asr.provider = "openai_audio".into();
        cfg.asr.model = "gpt-transcribe".into();
        cfg.asr.base_url = "https://api.openai.com/v1".into();

        cfg.apply_asr_preset_defaults("volcengine");
        assert_eq!(cfg.asr.model, "");
        assert_eq!(
            cfg.asr.base_url,
            "https://openspeech.bytedance.com/api/v3/auc/bigmodel/recognize/flash"
        );

        // Switching back restores the OpenAI preset default (the command
        // flow updates the provider field via switch_asr_provider first —
        // mirror that here).
        cfg.asr.provider = "volcengine".into();
        cfg.apply_asr_preset_defaults("openai_audio");
        assert_eq!(cfg.asr.model, "gpt-transcribe");

        // Re-saving the same provider is a no-op: a user-customized model
        // survives (and a casing-only difference is not a switch).
        cfg.asr.provider = "openai_audio".into();
        cfg.asr.model = "gpt-4o-transcribe".into();
        cfg.apply_asr_preset_defaults("OpenAI_Audio");
        assert_eq!(cfg.asr.model, "gpt-4o-transcribe");

        // An unknown provider id leaves the fields untouched.
        cfg.apply_asr_preset_defaults("not_a_provider");
        assert_eq!(cfg.asr.model, "gpt-4o-transcribe");
    }

    #[test]
    fn provider_switch_parks_the_outgoing_key_and_loads_the_incoming_one() {
        use crate::secret_store::tests::FakeStore;
        let store = FakeStore::default();
        let mut cfg = AppConfig::default();
        cfg.asr.provider = "minimax".into();
        cfg.asr.api_key = "sk-minimax".into();

        cfg.switch_asr_provider("volcengine", Some(&store));
        assert_eq!(cfg.asr.provider, "volcengine");
        // Volcengine was never configured: field empty, slot settled.
        assert_eq!(cfg.asr.api_key, "");
        // The MiniMax key lives under its own account, ready to restore.
        assert_eq!(
            store
                .items
                .lock()
                .get("asr-api-key-minimax")
                .map(String::as_str),
            Some("sk-minimax")
        );

        // Switching back restores it without any typing.
        cfg.switch_asr_provider("minimax", Some(&store));
        assert_eq!(cfg.asr.api_key, "sk-minimax");
        assert_eq!(cfg.asr.provider, "minimax");

        // A same-provider call is a casing-normalizing no-op.
        cfg.switch_asr_provider("  MiniMax ", Some(&store));
        assert_eq!(cfg.asr.provider, "minimax");
        assert_eq!(cfg.asr.api_key, "sk-minimax");

        // Without a credential store (plaintext platforms) the field simply
        // carries over — the documented pre-scoping behaviour.
        let mut plain = AppConfig::default();
        plain.asr.provider = "minimax".into();
        plain.asr.api_key = "sk-plain".into();
        plain.switch_asr_provider("volcengine", None);
        assert_eq!(plain.asr.provider, "volcengine");
        assert_eq!(plain.asr.api_key, "sk-plain");
        // Plaintext platforms carry the field over, but the key stays pinned
        // to the outgoing provider — never sent to the new one.
        assert_eq!(plain.asr.api_key_provider, "minimax");
        assert!(!plain.asr.keyed_cloud_key_ready());
    }

    #[test]
    fn provider_switch_with_pending_prompt_runs_keyless_but_recoverable() {
        use crate::secret_store::tests::FakeStore;
        use crate::secret_store::SlotSync;
        let store = FakeStore::default();
        // The incoming provider's slot read fails (access prompt pending):
        // the old vendor's key must not leak into the new provider's field.
        store
            .items
            .lock()
            .insert("asr-api-key-volcengine".into(), "sk-volcengine".into());
        *store.fail_get.lock() = true;
        let mut cfg = AppConfig::default();
        cfg.asr.provider = "minimax".into();
        cfg.asr.api_key = "sk-minimax".into();
        cfg.switch_asr_provider("volcengine", Some(&store));
        assert_eq!(cfg.asr.provider, "volcengine");
        assert_eq!(cfg.asr.api_key, "");
        let volc = SecretSlot::AsrApiKey {
            provider: "volcengine".into(),
        };
        assert_eq!(cfg.secrets.get(&volc), SlotSync::Unknown);
        // Once the prompt is answered, the parked patient read still fills it.
        *store.fail.lock() = false;
        assert!(cfg.set_secret_from_retry(volc, "sk-volcengine"));
        assert_eq!(cfg.asr.api_key, "sk-volcengine");
    }

    #[test]
    fn provider_switch_never_loses_a_key_the_store_refused() {
        use crate::secret_store::tests::FakeStore;
        let store = FakeStore::default();
        *store.fail.lock() = true;
        let mut cfg = AppConfig::default();
        cfg.asr.provider = "minimax".into();
        cfg.asr.api_key = "sk-plaintext".into();
        cfg.switch_asr_provider("volcengine", Some(&store));
        // Store down: degrade to the pre-scoping single-field behaviour —
        // the key stays in the field (never dropped), provider still flips.
        assert_eq!(cfg.asr.provider, "volcengine");
        assert_eq!(cfg.asr.api_key, "sk-plaintext");
        // The key is pinned to the outgoing provider: the keyed providers
        // must refuse to send it until the user re-enters one…
        assert_eq!(cfg.asr.api_key_provider, "minimax");
        assert!(!cfg.asr.keyed_cloud_key_ready());
        // …and switching back re-validates it without retyping (the store
        // must accept writes again for the re-scope to complete).
        *store.fail.lock() = false;
        cfg.switch_asr_provider("minimax", Some(&store));
        assert_eq!(cfg.asr.provider, "minimax");
        assert!(cfg.asr.keyed_cloud_key_ready());
    }

    #[test]
    fn a_key_marked_for_another_provider_is_never_usable_by_the_keyed_clouds() {
        // Legacy configs carry no marker: the key is assumed to belong to
        // the configured provider (pre-scoping single-field semantics).
        let mut cfg = AppConfig::default();
        cfg.asr.provider = "minimax".into();
        cfg.asr.api_key = "sk-legacy-unmarked".into();
        assert!(cfg.asr.keyed_cloud_key_ready());

        // A marker for a different provider blocks the keyed clouds…
        cfg.asr.api_key_provider = "volcengine".into();
        assert!(!cfg.asr.keyed_cloud_key_ready());
        // …while permissive providers (custom / local) never consult it.
        cfg.asr.provider = "custom".into();
        assert!(cfg.asr.keyed_cloud_key_ready());

        // A recovered key re-marks ownership for its provider.
        let mut recovered = AppConfig::default();
        recovered.asr.provider = "minimax".into();
        recovered.asr.adopt_recovered_key("sk-back".into());
        assert_eq!(recovered.asr.api_key_provider, "minimax");
        assert!(recovered.asr.keyed_cloud_key_ready());
    }

    #[test]
    fn aliyun_qwen_is_keyed_and_uses_polish_defaults() {
        let cfg: AppConfig =
            toml::from_str("[asr]\nprovider = 'aliyun_qwen'\napi_key = 'sk-qwen'\n").unwrap();
        assert_eq!(cfg.asr.qwen_smooth_level, 2);
        assert!(cfg.asr.qwen_smooth_prompt.is_empty());
        assert!(cfg.asr.keyed_cloud_provider());
        assert!(cfg.asr.keyed_cloud_key_ready());

        let mut foreign = cfg.clone();
        foreign.asr.api_key_provider = "volcengine".into();
        assert!(!foreign.asr.keyed_cloud_key_ready());

        let mut switched = AppConfig::default();
        switched.asr.provider = "openai_audio".into();
        switched.asr.base_url = "https://api.openai.com/v1".into();
        switched.asr.model = "gpt-transcribe".into();
        switched.apply_asr_preset_defaults("aliyun_qwen");
        assert_eq!(
            switched.asr.base_url,
            "wss://dashscope.aliyuncs.com/api-ws/v1/inference"
        );
        assert_eq!(switched.asr.model, "qwen-audio-4-asr-streaming");
    }

    #[test]
    fn legacy_qwen_preset_url_and_model_are_migrated_on_load() {
        let path = temp_config_path("legacy-qwen");
        fs::write(
            &path,
            "[asr]\nprovider = 'aliyun_qwen'\nbase_url = 'wss://dashscope.aliyuncs.com/api-ws/v1/realtime'\nmodel = 'qwen-audio-asr'\n",
        )
        .unwrap();
        let loaded = AppConfig::load_from(&path);
        assert_eq!(
            loaded.asr.base_url,
            "wss://dashscope.aliyuncs.com/api-ws/v1/inference"
        );
        assert_eq!(loaded.asr.model, "qwen-audio-4-asr-streaming");
        let _ = fs::remove_file(&path);

        // Custom endpoint or model values must be preserved untouched.
        let path = temp_config_path("custom-qwen");
        fs::write(
            &path,
            "[asr]\nprovider = 'aliyun_qwen'\nbase_url = 'wss://ws-abc.cn-beijing.maas.aliyuncs.com/api-ws/v1/inference'\nmodel = 'my-custom-model'\n",
        )
        .unwrap();
        let loaded = AppConfig::load_from(&path);
        assert_eq!(
            loaded.asr.base_url,
            "wss://ws-abc.cn-beijing.maas.aliyuncs.com/api-ws/v1/inference"
        );
        assert_eq!(loaded.asr.model, "my-custom-model");
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn a_pending_migration_adopts_the_legacy_key_on_first_use() {
        use crate::secret_store::tests::FakeStore;
        let store = FakeStore::default();
        store
            .items
            .lock()
            .insert("asr-api-key".to_owned(), "sk-legacy".into());
        let mut cfg = AppConfig::default();
        cfg.asr.provider = "openai_audio".into();
        // The startup migration could not read the legacy item in time; the
        // first cloud request finishes the migration in place.
        assert_eq!(
            cfg.adopt_legacy_key_if_pending(&store),
            Some("sk-legacy".to_owned())
        );
        assert_eq!(cfg.asr.api_key, "sk-legacy");
        assert_eq!(cfg.asr.api_key_provider, "openai_audio");
        assert_eq!(cfg.asr.key_slot_version, 1);
        assert_eq!(
            store
                .items
                .lock()
                .get("asr-api-key-openai_audio")
                .map(String::as_str),
            Some("sk-legacy")
        );
        // Already migrated / marked / holding a key: never adopts again.
        let mut done = cfg.clone();
        assert_eq!(done.adopt_legacy_key_if_pending(&store), None);
        let mut marked = AppConfig::default();
        marked.asr.provider = "openai_audio".into();
        marked.asr.api_key_provider = "minimax".into();
        assert_eq!(marked.adopt_legacy_key_if_pending(&store), None);
        let mut held = AppConfig::default();
        held.asr.provider = "openai_audio".into();
        held.asr.api_key = "sk-field".into();
        assert_eq!(held.adopt_legacy_key_if_pending(&store), None);
    }

    #[test]
    fn a_parked_foreign_key_never_lands_in_the_new_providers_slot() {
        use crate::secret_store::tests::FakeStore;
        let store = FakeStore::default();
        *store.fail.lock() = true;
        let path = temp_config_path("parked-foreign");
        let mut cfg = AppConfig::default();
        cfg.asr.provider = "minimax".into();
        cfg.asr.api_key = "sk-minimax".into();
        cfg.save_to(&path).unwrap();

        // Degraded switch: the field keeps MiniMax's key, provider flips.
        cfg.switch_asr_provider("volcengine", Some(&store));
        assert_eq!(cfg.asr.api_key_provider, "minimax");

        // The store recovers: neither a save nor a reload may file the parked
        // key under volcengine — it stays parked in the config file.
        *store.fail.lock() = false;
        cfg.save_with(&path, Some(&store)).unwrap();
        assert!(store.items.lock().get("asr-api-key-volcengine").is_none());
        let on_disk = fs::read_to_string(&path).unwrap();
        assert!(on_disk.contains("sk-minimax"), "{on_disk}");

        let reloaded = AppConfig::load_with(&path, Some(&store));
        assert_eq!(reloaded.asr.api_key, "sk-minimax");
        assert_eq!(reloaded.asr.api_key_provider, "minimax");
        assert!(!reloaded.asr.keyed_cloud_key_ready());
        let _ = fs::remove_file(path);
    }

    #[test]
    fn legacy_key_read_failure_leaves_the_migration_to_retry() {
        use crate::secret_store::tests::FakeStore;
        let store = FakeStore::default();
        store
            .items
            .lock()
            .insert("asr-api-key".to_owned(), "sk-legacy".into());
        // The legacy item's read fails (its access prompt is pending): the
        // version must stay 0 so the migration retries next launch instead
        // of abandoning the key.
        *store.fail_get.lock() = true;
        let mut cfg = AppConfig::default();
        cfg.asr.provider = "minimax".into();
        assert!(!cfg.migrate_asr_key_slot(&store));
        assert_eq!(cfg.asr.key_slot_version, 0);
        assert_eq!(cfg.asr.api_key, "");
        // The prompt gets answered; the next launch migrates normally.
        *store.fail_get.lock() = false;
        assert!(cfg.migrate_asr_key_slot(&store));
        assert_eq!(cfg.asr.key_slot_version, 1);
        assert_eq!(cfg.asr.api_key, "sk-legacy");
    }

    #[test]
    fn legacy_asr_key_migrates_once_into_the_scoped_slot() {
        use crate::secret_store::tests::FakeStore;
        let store = FakeStore::default();
        // Pre-scoping layout: one shared item, provider = whoever used it.
        store
            .items
            .lock()
            .insert("asr-api-key".into(), "sk-legacy".into());
        let path = temp_config_path("slot-migrate");
        let mut cfg = AppConfig::default();
        cfg.asr.provider = "minimax".into();
        cfg.save_to(&path).unwrap();

        let loaded = AppConfig::load_with(&path, Some(&store));
        // The legacy item scoped to the configured provider, field filled.
        assert_eq!(loaded.asr.api_key, "sk-legacy");
        assert_eq!(
            store
                .items
                .lock()
                .get("asr-api-key-minimax")
                .map(String::as_str),
            Some("sk-legacy")
        );
        assert_eq!(loaded.asr.key_slot_version, 1);

        // The user then clears the key deliberately…
        let mut cleared = loaded.clone();
        cleared.asr.api_key.clear();
        cleared.save_with(&path, Some(&store)).unwrap();
        // …so the legacy item (still present) must not resurrect it.
        let reloaded = AppConfig::load_with(&path, Some(&store));
        assert_eq!(reloaded.asr.api_key, "");
        assert_eq!(reloaded.asr.key_slot_version, 1);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn unavailable_store_keeps_api_keys_in_file() {
        use crate::secret_store::tests::FakeStore;
        let store = FakeStore::default();
        *store.fail.lock() = true;
        let path = temp_config_path("secrets-fail");
        let mut cfg = AppConfig::default();
        cfg.corrector.api_key = "sk-llm".into();
        cfg.save_to(&path).unwrap();

        let loaded = AppConfig::load_with(&path, Some(&store));
        assert_eq!(loaded.corrector.api_key, "sk-llm");
        loaded.save_with(&path, Some(&store)).unwrap();
        assert!(fs::read_to_string(&path).unwrap().contains("sk-llm"));
        let _ = fs::remove_file(path);
    }

    #[test]
    fn failed_config_write_leaves_keychain_untouched() {
        use crate::secret_store::tests::FakeStore;
        let store = FakeStore::default();
        // A directory at the config path makes the final rename fail.
        let path = temp_config_path("write-fails");
        fs::create_dir_all(&path).unwrap();
        let mut cfg = AppConfig::default();
        cfg.corrector.api_key = "sk-new".into();

        assert!(cfg.save_with(&path, Some(&store)).is_err());
        assert!(store.items.lock().is_empty());
        assert_eq!(*store.writes.lock(), 0);
        let _ = fs::remove_dir_all(&path);
    }

    #[test]
    fn failed_config_write_keeps_the_previous_file() {
        let path = temp_config_path("keep-previous");
        AppConfig::default().save_to(&path).unwrap();
        let before = fs::read_to_string(&path).unwrap();
        // Block the temp file so the write fails before touching the config.
        let mut tmp = path.clone().into_os_string();
        tmp.push(".tmp");
        fs::create_dir_all(&tmp).unwrap();
        let mut cfg = AppConfig::default();
        cfg.meeting.detection_enabled = !cfg.meeting.detection_enabled;

        assert!(cfg.save_to(&path).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
        let _ = fs::remove_dir_all(&tmp);
        let _ = fs::remove_file(&path);
    }

    #[cfg(unix)]
    #[test]
    fn config_file_is_private_to_the_user() {
        use std::os::unix::fs::PermissionsExt;
        let path = temp_config_path("mode");
        fs::write(&path, "").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        AppConfig::default().save_to(&path).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn local_engine_model_paths_survive_provider_round_trips() {
        let mut asr = AsrServiceConfig::default();
        asr.model_dir = "/models/original-sensevoice".into();
        asr.set_model_dir_for(
            lumen_asr::EngineKind::Qwen,
            std::path::Path::new("/models/qwen"),
        );
        asr.provider = "local_qwen".into();
        asr.set_model_dir_for(
            lumen_asr::EngineKind::Whisper,
            std::path::Path::new("/models/whisper"),
        );

        assert_eq!(
            asr.model_dir_for(lumen_asr::EngineKind::SenseVoice),
            PathBuf::from("/models/original-sensevoice")
        );
        assert_eq!(
            asr.model_dir_for(lumen_asr::EngineKind::Qwen),
            PathBuf::from("/models/qwen")
        );
        assert_eq!(
            asr.model_dir_for(lumen_asr::EngineKind::Whisper),
            PathBuf::from("/models/whisper")
        );
    }

    #[test]
    fn legacy_model_migration_does_not_reassign_a_known_model_to_another_engine() {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let model_dir = std::env::temp_dir().join(format!("lumen-sensevoice-model-{n}"));
        std::fs::create_dir_all(&model_dir).unwrap();
        std::fs::write(model_dir.join("model.int8.onnx"), b"model").unwrap();
        std::fs::write(model_dir.join("tokens.txt"), b"tokens").unwrap();

        let mut asr = AsrServiceConfig::default();
        asr.model_dir = model_dir.display().to_string();
        asr.migrate_legacy_model_dir();
        asr.provider = "local_qwen".into();
        asr.migrate_legacy_model_dir();

        assert_eq!(asr.sensevoice_model_dir, model_dir.display().to_string());
        assert!(asr.qwen_model_dir.is_empty());
        let _ = std::fs::remove_dir_all(model_dir);
    }

    #[test]
    fn runtime_path_expands_home_prefix() {
        let mut asr = AsrServiceConfig::default();
        asr.runtime_path = "~/mlx-env/bin/python".into();

        assert_eq!(
            asr.python_executable(),
            lumen_asr::user_home_dir().join("mlx-env/bin/python")
        );
    }

    #[test]
    fn legacy_qwen_shadow_flag_is_tolerated_and_ignored() {
        let asr: AsrServiceConfig = toml::from_str(
            r#"
provider = "local_qwen"
runtime_path = "/qwen/bin/python"
qwen_shadow_enabled = true
"#,
        )
        .unwrap();

        // Legacy field still deserializes; nothing reads it anymore.
        assert!(asr.qwen_shadow_enabled);
        assert_eq!(asr.runtime_path, "/qwen/bin/python");
    }

    #[test]
    fn existing_config_without_volcengine_app_id_loads_unchanged() {
        let asr: AsrServiceConfig = toml::from_str(
            r#"
provider = "volcengine"
api_key = "token"
"#,
        )
        .unwrap();

        // New credential field defaults to empty; nothing else changes.
        assert_eq!(asr.volcengine_app_id, "");
        assert_eq!(asr.provider, "volcengine");
        assert_eq!(asr.api_key, "token");
    }

    #[test]
    fn output_cleanup_defaults_are_isolated_by_asr_provider() {
        let output = OutputConfig::default();

        assert_eq!(
            output.cleanup_level_for_asr_provider("local_sensevoice"),
            lumen_prompts::CleanupLevel::Medium
        );
        assert_eq!(
            output.cleanup_level_for_asr_provider("local_qwen"),
            lumen_prompts::CleanupLevel::Light
        );
    }

    #[test]
    fn existing_config_without_qwen_cleanup_preserves_the_previous_cleanup() {
        let config: AppConfig = toml::from_str(
            r#"
[output]
cleanup = "strong"

[asr]
provider = "local_sensevoice"
"#,
        )
        .unwrap();

        assert_eq!(
            config
                .output
                .cleanup_level_for_asr_provider("local_sensevoice"),
            lumen_prompts::CleanupLevel::Strong
        );
        assert_eq!(
            config.output.cleanup_level_for_asr_provider("local_qwen"),
            lumen_prompts::CleanupLevel::Strong
        );
    }

    #[test]
    fn existing_disabled_cleanup_does_not_enable_qwen_correction_on_upgrade() {
        let config: AppConfig = toml::from_str(
            r#"
[output]
cleanup = "none"

[asr]
provider = "local_qwen"
"#,
        )
        .unwrap();

        assert_eq!(
            config.output.cleanup_level_for_asr_provider("local_qwen"),
            lumen_prompts::CleanupLevel::None
        );
    }

    #[test]
    fn config_without_an_explicit_cleanup_uses_the_new_qwen_default() {
        let config: AppConfig = toml::from_str("[output]").unwrap();

        assert_eq!(
            config.output.cleanup_level_for_asr_provider("local_qwen"),
            lumen_prompts::CleanupLevel::Light
        );
    }

    #[test]
    fn cleanup_profiles_can_be_changed_without_cross_contamination() {
        let mut output = OutputConfig::default();

        output
            .set_cleanup_for_asr_provider("local_qwen", "strong")
            .unwrap();
        assert_eq!(
            output.cleanup_level_for_asr_provider("local_qwen"),
            lumen_prompts::CleanupLevel::Strong
        );
        assert_eq!(
            output.cleanup_level_for_asr_provider("local_sensevoice"),
            lumen_prompts::CleanupLevel::Medium
        );

        output
            .set_cleanup_for_asr_provider("local_sensevoice", "none")
            .unwrap();
        assert_eq!(
            output.cleanup_level_for_asr_provider("local_sensevoice"),
            lumen_prompts::CleanupLevel::None
        );
        assert_eq!(
            output.cleanup_level_for_asr_provider("local_qwen"),
            lumen_prompts::CleanupLevel::Strong
        );
    }

    #[test]
    fn meeting_transcript_cleanup_defaults_on() {
        assert!(MeetingConfig::default().transcript_cleanup);
        assert!(AppConfig::default().meeting.transcript_cleanup);
    }

    #[test]
    fn minutes_template_defaults_empty_and_tolerates_missing_or_unknown() {
        // New installs default to the built-in default template (empty name).
        assert_eq!(MeetingConfig::default().minutes_template, "");
        // Absent from an existing config → still empty (the default template).
        let existing: AppConfig = toml::from_str(
            r#"
[meeting]
transcript_cleanup = true
"#,
        )
        .unwrap();
        assert_eq!(existing.meeting.minutes_template, "");
        // Any name round-trips verbatim; unknown names are resolved to the
        // default template at minutes-generation time (never a config error).
        let custom: AppConfig = toml::from_str(
            r#"
[meeting]
minutes_template = "action-items"
"#,
        )
        .unwrap();
        assert_eq!(custom.meeting.minutes_template, "action-items");
    }

    #[test]
    fn meeting_audio_format_defaults_to_opus_and_tolerates_missing_or_unknown() {
        use lumen_asr::MeetingAudioFormat;
        // New installs default to Opus.
        assert_eq!(
            MeetingConfig::default().audio_format(),
            MeetingAudioFormat::Opus
        );
        // Absent from an existing config → still Opus.
        let existing: AppConfig = toml::from_str(
            r#"
[meeting]
transcript_cleanup = true
"#,
        )
        .unwrap();
        assert_eq!(existing.meeting.audio_format(), MeetingAudioFormat::Opus);
        // An explicit WAV opt-out is honored.
        let wav: AppConfig = toml::from_str(
            r#"
[meeting]
audio_format = "wav"
"#,
        )
        .unwrap();
        assert_eq!(wav.meeting.audio_format(), MeetingAudioFormat::Wav);
        // A hand-edited unknown value parses (it is a plain string) and falls
        // back to Opus at use time instead of failing the whole config.
        let unknown: AppConfig = toml::from_str(
            r#"
[meeting]
audio_format = "flac"
"#,
        )
        .unwrap();
        assert_eq!(unknown.meeting.audio_format(), MeetingAudioFormat::Opus);
    }

    #[test]
    fn meeting_system_audio_defaults_on_and_can_opt_out() {
        // Defaults on (capability-gated at runtime)…
        assert!(MeetingConfig::default().system_audio);
        assert!(AppConfig::default().meeting.system_audio);
        // …absent from an existing config → still on…
        let existing: AppConfig = toml::from_str(
            r#"
[meeting]
transcript_cleanup = true
"#,
        )
        .unwrap();
        assert!(existing.meeting.system_audio);
        // …and an explicit opt-out is honored.
        let off: AppConfig = toml::from_str(
            r#"
[meeting]
system_audio = false
"#,
        )
        .unwrap();
        assert!(!off.meeting.system_audio);
    }

    #[test]
    fn meeting_echo_suppression_defaults_on_and_can_opt_out() {
        // Defaults on (only meaningful for dual-track meetings)…
        assert!(MeetingConfig::default().echo_suppression);
        assert!(AppConfig::default().meeting.echo_suppression);
        // …absent from an existing config → still on…
        let existing: AppConfig = toml::from_str(
            r#"
[meeting]
transcript_cleanup = true
"#,
        )
        .unwrap();
        assert!(existing.meeting.echo_suppression);
        // …and an explicit opt-out is honored.
        let off: AppConfig = toml::from_str(
            r#"
[meeting]
echo_suppression = false
"#,
        )
        .unwrap();
        assert!(!off.meeting.echo_suppression);
    }

    #[test]
    fn legacy_meeting_mic_aec_setting_is_ignored() {
        let legacy: AppConfig = toml::from_str(
            r#"
[meeting]
mic_aec = true
"#,
        )
        .unwrap();
        let serialized = toml::to_string(&legacy).unwrap();
        assert!(!serialized.contains("mic_aec"));
    }

    #[test]
    fn meeting_calendar_link_defaults_on_and_can_opt_out() {
        // Defaults on (permission-gated at runtime)…
        assert!(MeetingConfig::default().calendar_link);
        assert!(AppConfig::default().meeting.calendar_link);
        // …absent from an existing config → still on…
        let existing: AppConfig = toml::from_str(
            r#"
[meeting]
transcript_cleanup = true
"#,
        )
        .unwrap();
        assert!(existing.meeting.calendar_link);
        // …and an explicit opt-out is honored.
        let off: AppConfig = toml::from_str(
            r#"
[meeting]
calendar_link = false
"#,
        )
        .unwrap();
        assert!(!off.meeting.calendar_link);
    }

    #[test]
    fn meeting_silence_auto_stop_defaults_to_fifteen_minutes_and_can_opt_out() {
        // Ships at 15 minutes…
        assert_eq!(MeetingConfig::default().silence_auto_stop_minutes, 15);
        assert_eq!(AppConfig::default().meeting.silence_auto_stop_minutes, 15);
        // …absent from an existing config → still 15…
        let existing: AppConfig = toml::from_str(
            r#"
[meeting]
transcript_cleanup = true
"#,
        )
        .unwrap();
        assert_eq!(existing.meeting.silence_auto_stop_minutes, 15);
        // …and an explicit value (including 0 = disabled) is honored.
        let off: AppConfig = toml::from_str(
            r#"
[meeting]
silence_auto_stop_minutes = 0
"#,
        )
        .unwrap();
        assert_eq!(off.meeting.silence_auto_stop_minutes, 0);
    }

    #[test]
    fn meeting_calendar_end_reminder_defaults_on_and_can_opt_out() {
        // Defaults on…
        assert!(MeetingConfig::default().calendar_end_reminder);
        assert!(AppConfig::default().meeting.calendar_end_reminder);
        // …absent from an existing config → still on…
        let existing: AppConfig = toml::from_str(
            r#"
[meeting]
transcript_cleanup = true
"#,
        )
        .unwrap();
        assert!(existing.meeting.calendar_end_reminder);
        // …and an explicit opt-out is honored.
        let off: AppConfig = toml::from_str(
            r#"
[meeting]
calendar_end_reminder = false
"#,
        )
        .unwrap();
        assert!(!off.meeting.calendar_end_reminder);
    }

    #[test]
    fn existing_config_without_meeting_section_defaults_cleanup_on() {
        let config: AppConfig = toml::from_str(
            r#"
[asr]
provider = "local_sensevoice"
"#,
        )
        .unwrap();
        assert!(config.meeting.transcript_cleanup);
    }

    #[test]
    fn meeting_self_identity_defaults_none_and_round_trips() {
        // Unset by default and for existing configs without the field…
        assert_eq!(MeetingConfig::default().self_identity_id, None);
        let existing: AppConfig = toml::from_str(
            r#"
[meeting]
transcript_cleanup = true
"#,
        )
        .unwrap();
        assert_eq!(existing.meeting.self_identity_id, None);
        // …and an explicit value is honored.
        let set: AppConfig = toml::from_str(
            r#"
[meeting]
self_identity_id = "11111111-2222-3333-4444-555555555555"
"#,
        )
        .unwrap();
        assert_eq!(
            set.meeting.self_identity_id.as_deref(),
            Some("11111111-2222-3333-4444-555555555555")
        );
    }

    #[test]
    fn meeting_detection_defaults_on_and_opts_out() {
        // Ships on by default…
        assert!(MeetingConfig::default().detection_enabled);
        assert!(AppConfig::default().meeting.detection_enabled);
        // …absent from an existing config → still on…
        let existing: AppConfig = toml::from_str(
            r#"
[asr]
provider = "local_sensevoice"
"#,
        )
        .unwrap();
        assert!(existing.meeting.detection_enabled);
        // …and an explicit opt-out is honored.
        let disabled: AppConfig = toml::from_str(
            r#"
[meeting]
detection_enabled = false
"#,
        )
        .unwrap();
        assert!(!disabled.meeting.detection_enabled);
    }

    #[test]
    fn meeting_transcript_cleanup_can_be_disabled() {
        let config: AppConfig = toml::from_str(
            r#"
[meeting]
transcript_cleanup = false
"#,
        )
        .unwrap();
        assert!(!config.meeting.transcript_cleanup);
    }

    #[test]
    fn context_capture_defaults_to_bounded_text_without_vision_sources() {
        let context = ContextCaptureConfig::default();

        assert!(context.enabled);
        assert_eq!(context.profile, "visible");
        assert_eq!(context.max_chars, 200_000);
    }

    #[test]
    fn existing_config_without_context_section_enables_auditable_capture() {
        let config: AppConfig = toml::from_str(
            r#"
[asr]
provider = "local_qwen"
"#,
        )
        .unwrap();

        assert!(config.context.enabled);
        assert_eq!(config.context.profile, "visible");
        assert_eq!(config.context.retention_days, 0);
    }

    #[test]
    fn existing_corrector_config_keeps_context_upload_opt_in() {
        let config: AppConfig = toml::from_str(
            r#"
[corrector]
enabled = true
provider = "minimax"
"#,
        )
        .unwrap();

        assert!(!config.corrector.use_captured_context);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_migrates_default_hotkey() {
        let mut config = AppConfig::default();
        config.hotkey.toggle = "Alt+Space".into();

        assert!(config.apply_platform_fallbacks());
        assert_eq!(config.hotkey.toggle, "Ctrl+Shift+Space");
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_migrates_unobservable_fn_hotkeys() {
        let mut config = AppConfig::default();
        config.hotkey.toggle = "Fn".into();
        config.hotkey.intents[0].chord = "Fn+T".into();

        assert!(config.apply_platform_fallbacks());
        assert_eq!(config.hotkey.toggle, "Ctrl+Shift+Space");
        assert_eq!(config.hotkey.intents[0].chord, "Alt+Shift+T");
        assert!(!config.hotkey.intents[0].enabled);
    }
}

#[cfg(test)]
mod ducking_config_tests {
    use super::*;
    #[test]
    fn existing_audio_config_keeps_ducking_off() {
        let old: AudioConfig = toml::from_str("device_name = 'Microphone'").unwrap();
        assert!(!old.duck_output);
        assert_eq!(old.duck_volume, 0.15);
        let enabled: AudioConfig = toml::from_str("duck_output = true\nduck_volume = 0.0").unwrap();
        assert!(enabled.duck_output);
        assert_eq!(enabled.duck_volume, 0.0);
        let roundtrip: AudioConfig = toml::from_str(&toml::to_string(&enabled).unwrap()).unwrap();
        assert!(roundtrip.duck_output);
    }

    #[test]
    fn bluetooth_fallback_defaults_on_and_can_be_turned_off() {
        let old: AudioConfig = toml::from_str("device_name = 'Microphone'").unwrap();
        assert!(old.prefer_builtin_over_bluetooth);
        let off: AudioConfig = toml::from_str("prefer_builtin_over_bluetooth = false").unwrap();
        assert!(!off.prefer_builtin_over_bluetooth);
        let roundtrip: AudioConfig = toml::from_str(&toml::to_string(&off).unwrap()).unwrap();
        assert!(!roundtrip.prefer_builtin_over_bluetooth);
    }
}
