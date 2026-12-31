mod aliyun_qwen_asr;
mod app_notifications;
mod asr_models;
mod asr_prewarm;
mod audio_convert;
mod capsule;
mod chunked_asr;
mod commands;
mod config;
#[cfg(target_os = "macos")]
mod context_capture;
#[cfg(not(target_os = "macos"))]
#[path = "context_capture_stub.rs"]
mod context_capture;
mod corrector_cmd;
mod corrector_probe;
mod corrector_svc;
mod detection_stats;
mod dictation;
mod dictation_audio;
mod dictation_feed;
mod dictionary_budget;
mod edit_learning_runtime;
mod eval_cmd;
mod headless;
mod hotkey;
mod hotkey_validate;
mod incremental_revision;
mod inject_cmd;
mod input_device;
mod learning;
mod meeting_apps;
mod meeting_asr;
mod meeting_audio_diagnostics;
mod meeting_cmd;
mod meeting_detection;
mod meeting_draft;
mod meeting_input;
mod meeting_journal;
mod meeting_live;
mod meeting_mic_aec;
mod meeting_queue;
mod meeting_realtime;
mod meeting_system_audio;
mod minimax_asr;
mod mod_chord;
mod mode_arbiter;
mod model_integrity;
mod onboard;
mod pane_observer;
mod permissions_cmd;
mod pipeline_attempt;
mod provider_presets;
mod realtime_asr;
mod secret_store;
mod session_debug;
mod speech_tools;
mod ui_cmd;
mod volcengine_asr;
mod volume_mon;

pub use headless::maybe_run_cli;

#[cfg(test)]
pub(crate) static MACOS_LIVE_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

use config::AppConfig;
use lumen_asr::{
    default_qwen_dir, default_sensevoice_dir, default_whisper_dir, qwen_ready,
    resolve_qwen_asr_dir, resolve_sensevoice_dir, sensevoice_ready, whisper_ready, EngineKind,
    QwenAsr, QwenAsrConfig, SenseVoiceSherpaAsr, WhisperAsr,
};
use lumen_platform::{default_data_dir, default_db_path};
use lumen_store::{SessionArtifactPaths, Store};
use mode_arbiter::CaptureArbiter;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tauri::Manager;

/// Render filesystem paths with native separators in user-facing DTOs.
/// `PathBuf` accepts `/` on Windows, but exposing mixed separators in Settings
/// made a valid model directory look broken.
pub(crate) fn display_path(path: &Path) -> String {
    let value = path.display().to_string();
    #[cfg(target_os = "windows")]
    {
        value.replace('/', "\\")
    }
    #[cfg(not(target_os = "windows"))]
    {
        value
    }
}

/// Keep Windows installs on the documented shared model root even while the
/// pinned lumen-models revision still treats every non-macOS platform as Unix.
/// An explicit user/environment override always wins.
#[cfg(target_os = "windows")]
fn configure_windows_models_root() {
    let configured = std::env::var_os("LUMEN_MODELS_DIR")
        .filter(|value| !value.to_string_lossy().trim().is_empty());
    if configured.is_some() {
        return;
    }
    if let Some(local_app_data) =
        std::env::var_os("LOCALAPPDATA").filter(|value| !value.to_string_lossy().trim().is_empty())
    {
        std::env::set_var(
            "LUMEN_MODELS_DIR",
            PathBuf::from(local_app_data).join("Lumen").join("models"),
        );
    }
}

fn remove_session_artifacts(
    data_dir: &Path,
    artifacts: &SessionArtifactPaths,
) -> Result<(), String> {
    if let Some(audio_path) = artifacts.audio_path.as_deref() {
        let audio_path = Path::new(audio_path);
        let artifact_exists = audio_path.exists() || audio_path.parent().is_some_and(Path::exists);
        match session_debug::remove_session_debug_artifacts_from(
            data_dir,
            audio_path,
            &artifacts.session_id.to_string(),
        ) {
            Ok(true) => {}
            Ok(false) if !artifact_exists => {}
            Ok(false) => return Err(format!("refused to remove debug artifact: {audio_path:?}")),
            Err(error) => return Err(format!("remove debug artifact: {error}")),
        }
    }
    for artifact in &artifacts.context_artifacts {
        if artifact.manifest_path.is_empty() {
            continue;
        }
        let manifest_path = Path::new(&artifact.manifest_path);
        let artifact_exists =
            manifest_path.exists() || manifest_path.parent().is_some_and(Path::exists);
        match context_capture::remove_context_manifest_artifact(
            data_dir,
            artifact.capture_id,
            &artifact.manifest_path,
        ) {
            Ok(true) => {}
            Ok(false) if !artifact_exists => {}
            Ok(false) => {
                return Err(format!(
                    "refused to remove context artifact: {}",
                    artifact.manifest_path
                ))
            }
            Err(error) => return Err(format!("remove context artifact: {error}")),
        }
    }
    Ok(())
}

#[cfg(test)]
fn purge_legacy_short_silent_sessions(store: &Store, data_dir: &Path) -> Result<usize, String> {
    let discarded = store
        .hidden_short_silent_session_artifacts()
        .map_err(|error| error.to_string())?;
    let mut removable = Vec::new();
    for artifacts in &discarded {
        match remove_session_artifacts(data_dir, artifacts) {
            Ok(()) => removable.push(artifacts.session_id),
            Err(error) => tracing::warn!(
                session_id = %artifacts.session_id,
                %error,
                "legacy silent capture cleanup will retry on next startup"
            ),
        }
    }
    store
        .delete_sessions(&removable)
        .map_err(|error| error.to_string())
}

/// Recover credentials whose startup keychain read timed out.
///
/// A startup read can time out on the macOS keychain access prompt (3 s cap),
/// which leaves the API key empty in memory — cloud requests then go out
/// without an Authorization header and fail with a confusing provider-side
/// 401. The user may answer that prompt minutes or hours later, so instead of
/// polling (each new read risks stacking another password prompt), one
/// patient untimed read is parked per unknown slot: it blocks exactly as long
/// as the access prompt stays unanswered and completes the moment the user
/// clicks "Always Allow" — recovering the key in place, with no extra prompt
/// and no app restart. A read that returns having found nothing settles the
/// slot (a never-configured machine parks nothing); a read the user denies or
/// that errors stops for the session — dictation and meetings still re-read
/// once per request, so a later answer still recovers on first use.
enum SecretRecovery {
    AsrLegacy,
    CorrectorLegacy,
    Slot(crate::secret_store::SecretSlot),
}

fn schedule_secret_retry(app: tauri::AppHandle) {
    tauri::async_runtime::spawn(async move {
        // Let the launch path settle first; the parking read then attaches to
        // the still-pending prompt rather than racing the startup reads.
        tokio::time::sleep(std::time::Duration::from_secs(15)).await;
        let (unknown, legacy_pending, corrector_legacy_pending) = {
            let state = app.state::<AppState>();
            let Ok(config) = state.config.lock() else {
                return;
            };
            let unknown: Vec<crate::secret_store::SecretSlot> =
                crate::secret_store::SecretSlot::active(
                    &config.asr.provider,
                    &config.corrector.active_profile_id,
                )
                .into_iter()
                .filter(|slot| config.secrets.get(slot) == crate::secret_store::SlotSync::Unknown)
                .collect();
            // A pre-scoping migration whose legacy read timed out at launch:
            // its prompt may still be up, waiting for the user to see it.
            let legacy_pending = config.asr.key_slot_version == 0
                && config.asr.api_key.trim().is_empty()
                && config.asr.api_key_provider.trim().is_empty();
            let corrector_legacy_pending = config.corrector.key_slot_version == 0
                && config.corrector.api_key.trim().is_empty()
                && config.corrector.api_key_profile.trim().is_empty();
            (unknown, legacy_pending, corrector_legacy_pending)
        };
        if unknown.is_empty() && !legacy_pending && !corrector_legacy_pending {
            return;
        }
        // One blocking task per unknown slot: each patient read parks on its
        // own prompt, and a recovered key is applied the moment ITS read
        // returns — not after every prompt has been answered (the second
        // prompt may stay up for hours).
        let store = crate::secret_store::platform_store();
        let mut tasks = tokio::task::JoinSet::new();
        // The legacy read starts FIRST-CLASS alongside the active slots: an
        // unanswered active-slot prompt can park its task for hours, and the
        // pending migration must not serialize behind it.
        if legacy_pending {
            if let Some(store) = store {
                tasks.spawn_blocking(move || {
                    (
                        SecretRecovery::AsrLegacy,
                        store.get_patient(crate::secret_store::SecretSlot::AsrApiKeyLegacy),
                    )
                });
            }
        }
        if corrector_legacy_pending {
            if let Some(store) = store {
                tasks.spawn_blocking(move || {
                    (
                        SecretRecovery::CorrectorLegacy,
                        store.get_patient(crate::secret_store::SecretSlot::CorrectorApiKeyLegacy),
                    )
                });
            }
        }
        for slot in unknown {
            let Some(store) = store else { continue };
            tasks.spawn_blocking(move || {
                (SecretRecovery::Slot(slot.clone()), store.get_patient(slot))
            });
        }
        while let Some(joined) = tasks.join_next().await {
            let Ok((task, outcome)) = joined else {
                continue;
            };
            let state = app.state::<AppState>();
            let Ok(mut config) = state.config.lock() else {
                break;
            };
            match task {
                // The pending-migration read: adopt the legacy key in place
                // the moment its prompt is answered — no restart, nothing
                // re-entered, no timed read discarding the answer.
                SecretRecovery::AsrLegacy => {
                    let Some(store) = store else {
                        unreachable!("legacy task only spawns with a store")
                    };
                    if let Ok(Some(legacy)) = outcome {
                        if !legacy.trim().is_empty()
                            && config.adopt_legacy_key(store, &legacy).is_some()
                        {
                            tracing::info!(
                                "legacy asr-api-key adopted after the access prompt was answered"
                            );
                        }
                    }
                }
                SecretRecovery::CorrectorLegacy => {
                    let Some(store) = store else {
                        unreachable!("legacy task only spawns with a store")
                    };
                    if let Ok(Some(legacy)) = outcome {
                        if !legacy.trim().is_empty()
                            && config.adopt_legacy_corrector_key(store, &legacy).is_some()
                        {
                            tracing::info!(
                                "legacy corrector-api-key adopted after the access prompt was answered"
                            );
                        }
                    }
                }
                SecretRecovery::Slot(slot) => match outcome {
                    Ok(Some(key)) if !key.is_empty() => {
                        if config.set_secret_from_retry(slot.clone(), &key) {
                            tracing::info!(
                                account = slot.account(),
                                "API key recovered from keychain after the access prompt was answered"
                            );
                        }
                    }
                    // The store answered and holds nothing: settled.
                    Ok(_) => config.mark_secret_absent(slot),
                    // Denied or failed: give up for this session — never
                    // re-prompt on a timer.
                    Err(error) => tracing::warn!(
                        account = slot.account(),
                        error = %error,
                        "keychain recovery read failed; giving up for this session"
                    ),
                },
            }
        }
    });
}

fn schedule_legacy_short_silent_session_purge(app: tauri::AppHandle) {
    tauri::async_runtime::spawn_blocking(move || {
        let data_dir = default_data_dir();
        let mut after_session_id = String::new();
        let mut purged_count = 0;
        loop {
            let batch = {
                let state = app.state::<AppState>();
                let guard = match state.store.lock() {
                    Ok(guard) => guard,
                    Err(_) => {
                        tracing::warn!("store lock poisoned during silent capture cleanup");
                        return;
                    }
                };
                let Some(store) = guard.as_ref() else {
                    return;
                };
                match store.hidden_short_silent_session_artifact_batch(&after_session_id, 128) {
                    Ok(batch) => batch,
                    Err(error) => {
                        tracing::warn!(%error, "failed to list legacy short silent captures");
                        return;
                    }
                }
            };
            let Some(last_scanned_session_id) = batch.last_scanned_session_id else {
                break;
            };
            after_session_id = last_scanned_session_id;

            let mut removable = Vec::new();
            for artifacts in &batch.artifacts {
                match remove_session_artifacts(&data_dir, artifacts) {
                    Ok(()) => removable.push(artifacts.session_id),
                    Err(error) => tracing::warn!(
                        session_id = %artifacts.session_id,
                        %error,
                        "legacy silent capture cleanup will retry on next startup"
                    ),
                }
            }
            if removable.is_empty() {
                continue;
            }
            let state = app.state::<AppState>();
            let guard = match state.store.lock() {
                Ok(guard) => guard,
                Err(_) => {
                    tracing::warn!("store lock poisoned while deleting silent capture rows");
                    return;
                }
            };
            let Some(store) = guard.as_ref() else {
                return;
            };
            match store.delete_sessions(&removable) {
                Ok(deleted) => purged_count += deleted,
                Err(error) => tracing::warn!(
                    %error,
                    "failed to delete cleaned legacy short silent capture rows"
                ),
            }
        }
        if purged_count > 0 {
            tracing::info!(
                count = purged_count,
                "purged legacy short silent captures and local artifacts"
            );
        }
    });
}

/// How often a long-running app re-checks context retention after startup.
const CONTEXT_RETENTION_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(24 * 60 * 60);

/// Remove sealed context payloads older than `cutoff`, keeping their snapshot
/// rows as metadata-only provenance. The store lock is released while files are
/// removed; a capture whose files cannot be removed keeps its row and is
/// retried on the next run.
fn expire_context_payloads(
    store: &Mutex<Option<Store>>,
    data_dir: &Path,
    cutoff: chrono::DateTime<chrono::Utc>,
) -> Result<usize, String> {
    let mut expired_count = 0;
    loop {
        let batch = {
            let guard = store
                .lock()
                .map_err(|_| "store lock poisoned during context retention".to_owned())?;
            let Some(store) = guard.as_ref() else {
                return Ok(expired_count);
            };
            store
                .expired_context_capture_batch(cutoff, 128)
                .map_err(|error| error.to_string())?
        };
        if batch.is_empty() {
            return Ok(expired_count);
        }
        let mut removed = Vec::new();
        for capture in &batch {
            match context_capture::remove_expired_capture_payloads(data_dir, capture) {
                Ok(()) => removed.push(capture.capture_id),
                Err(error) => tracing::warn!(
                    capture_id = %capture.capture_id,
                    %error,
                    "context retention cleanup will retry later"
                ),
            }
        }
        if removed.is_empty() {
            return Ok(expired_count);
        }
        let guard = store
            .lock()
            .map_err(|_| "store lock poisoned while expiring context rows".to_owned())?;
        let Some(store) = guard.as_ref() else {
            return Ok(expired_count);
        };
        store
            .mark_context_captures_expired(&removed)
            .map_err(|error| error.to_string())?;
        expired_count += removed.len();
    }
}

fn schedule_context_retention(app: tauri::AppHandle) {
    tauri::async_runtime::spawn(async move {
        loop {
            let retention_days = app
                .state::<AppState>()
                .config
                .lock()
                .map(|config| config.context.retention_days)
                .unwrap_or(0);
            if retention_days > 0 {
                let handle = app.clone();
                let cutoff = chrono::Utc::now() - chrono::Duration::days(i64::from(retention_days));
                let result = tauri::async_runtime::spawn_blocking(move || {
                    let state = handle.state::<AppState>();
                    expire_context_payloads(&state.store, &default_data_dir(), cutoff)
                })
                .await;
                match result {
                    Ok(Ok(count)) if count > 0 => {
                        tracing::info!(count, retention_days, "expired sealed context payloads");
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => tracing::warn!(%error, "context retention cleanup failed"),
                    Err(error) => tracing::warn!(%error, "context retention task failed"),
                }
            }
            tokio::time::sleep(CONTEXT_RETENTION_INTERVAL).await;
        }
    });
}

pub(crate) fn delete_session_with_artifacts(
    store: &Store,
    data_dir: &Path,
    session_id: uuid::Uuid,
) -> Result<bool, String> {
    let Some(artifacts) = store
        .session_artifacts(session_id)
        .map_err(|error| error.to_string())?
    else {
        return Ok(false);
    };
    remove_session_artifacts(data_dir, &artifacts)?;
    store
        .delete_session(session_id)
        .map_err(|error| error.to_string())
}

pub struct AppState {
    pub store: Arc<Mutex<Option<Store>>>,
    /// Live realtime dictation run for the active recording (streaming cloud
    /// ASR). `None` when realtime is off, unsupported, or not recording.
    pub realtime: parking_lot::Mutex<Option<crate::realtime_asr::RealtimeHandle>>,
    /// Background chunked transcription for the active recording (local
    /// batch engines only; INV-1807). Mutually exclusive with `realtime`
    /// by provider: only one of the two is ever spawned.
    pub chunked: parking_lot::Mutex<Option<crate::chunked_asr::ChunkedWorker>>,
    /// Cloud realtime pumps for the active meeting recording.
    pub meeting_realtime: parking_lot::Mutex<Option<crate::meeting_realtime::MeetingRealtimeOwner>>,
    /// Fan-out drop-counter handles retained across the active recording so
    /// the stop path can write the audio diagnostics sidecar (INV-1629).
    pub meeting_audio_diag:
        std::sync::Mutex<Option<crate::meeting_audio_diagnostics::MeetingAudioDiagSession>>,
    pub(crate) edit_learning: edit_learning_runtime::DesktopEditLearning,
    pub audio: dictation_audio::DictationAudio,
    /// Serializes capture transitions and holds attenuation only while recording.
    pub dictation_ducking: Mutex<Option<lumen_platform_macos::AudioDuckingGuard>>,
    /// Independent continuous recorder for meetings (never touches `audio`).
    pub meeting_recorder: meeting_input::MeetingInput,
    /// Held while a meeting is recording to prevent idle system sleep and App
    /// Nap so the audio capture callbacks are not suspended. `None` when no
    /// recording is active. Best-effort — acquiring never blocks recording.
    pub meeting_power_guard: std::sync::Mutex<Option<lumen_platform_macos::MeetingPowerGuard>>,
    /// Low-battery poll thread for the active recording: its stop flag and join
    /// handle, so `stop_meeting_recording` can signal + join it. `None` when no
    /// recording is active. All `Send`/`Sync` — never holds an objc2 object.
    pub meeting_battery_poll: std::sync::Mutex<
        Option<(
            std::sync::Arc<std::sync::atomic::AtomicBool>,
            std::thread::JoinHandle<()>,
        )>,
    >,
    /// Silence-watchdog poll thread for the active recording: its stop flag and
    /// join handle, so `stop_meeting_recording` can signal + join it. `None`
    /// when no recording is active (or the silence auto-stop is disabled). All
    /// `Send`/`Sync` — never holds an objc2 object.
    pub meeting_watchdog: std::sync::Mutex<Option<meeting_cmd::MeetingWatchdogHandle>>,
    /// Max-duration watchdog thread for the active recording (the "forgot to
    /// stop" cap). Same stop/continue shape as the silence watchdog; `None`
    /// when no recording is active or the cap is disabled.
    pub meeting_max_duration_watchdog: std::sync::Mutex<Option<meeting_cmd::MeetingWatchdogHandle>>,
    /// Serializes meeting start/stop and binds the global capture engines to
    /// the meeting id that owns them. A delayed stop event from an older
    /// meeting must never finalize a newer recording.
    pub meeting_recording_owner: std::sync::Mutex<meeting_cmd::MeetingRecordingOwner>,
    /// Serializes destructive source-audio operations. In particular, delete
    /// cannot interleave with trim's prepare/DB-swap/file-cleanup sequence and
    /// leave an unowned WAV behind.
    pub meeting_audio_edit: tokio::sync::Mutex<()>,
    /// Interrupted-recording recovery outcomes buffered at startup until the
    /// front-end drains them (it can miss the live event if recovery runs before
    /// its listener is ready). See `meeting_cmd::take_recovery_notices`.
    pub meeting_recovery_notices: std::sync::Mutex<Vec<meeting_cmd::MeetingRecoveryEvent>>,
    /// Single-slot cache for the last Opus meeting track decoded to WAV bytes
    /// for playback (`meeting_cmd::read_meeting_audio_wav`), keyed by path +
    /// (length, mtime) so a trimmed/replaced file is never served stale.
    /// `Arc` keeps cache hits from re-decoding; the bytes are cloned out per
    /// IPC response.
    #[allow(clippy::type_complexity)]
    pub meeting_playback_cache: std::sync::Mutex<
        Option<(
            std::path::PathBuf,
            (u64, Option<std::time::SystemTime>),
            std::sync::Arc<Vec<u8>>,
        )>,
    >,
    /// Real-time (P3) streaming-Paraformer live-transcript worker for the
    /// active recording. Idle (no worker) unless a recording is streaming.
    pub meeting_live: meeting_live::MeetingLive,
    /// Optional system-audio (remote participants) track for the active
    /// meeting recording. Capability-gated (macOS 14.2+ process tap);
    /// best-effort — idle everywhere else.
    pub meeting_system_audio: meeting_system_audio::MeetingSystemAudio,
    /// System-AEC (VoiceProcessingIO) mic capture support for meetings.
    /// Dictation never touches this holder.
    pub meeting_mic_aec: meeting_mic_aec::MeetingMicAec,
    /// Mutual-exclusion arbiter between dictation and meeting recording.
    pub capture: CaptureArbiter,
    /// Opt-in, capability-gated meeting activity detection + prompt policy.
    pub meeting_detection: meeting_detection::MeetingDetectionService,
    /// Meeting the completion notification last pointed at, so a macOS dock /
    /// notification click (`RunEvent::Reopen`) can navigate the front-end
    /// back to it. Consumed on the first reopen after completion.
    pub last_finished_meeting: std::sync::Mutex<Option<String>>,
    pub engine: Mutex<EngineKind>,
    pub sensevoice: Mutex<SenseVoiceSherpaAsr>,
    pub qwen: Mutex<QwenAsr>,
    pub whisper: Mutex<WhisperAsr>,
    pub config: Mutex<AppConfig>,
    pub context: context_capture::ContextRecorder,
}

/// Shared model-dir resolution policy for local engines (dictation + startup).
///
/// Backward compatible: a non-empty, valid `configured` override always wins.
/// When the user's config is empty or points at an unready dir, defer to the
/// shared cluster resolver (`shared` — shared root plus read-only legacy dirs),
/// and finally to the shared-root `default` (which may not exist yet) so
/// "not installed" reporting and downloads keep targeting the right place.
fn resolve_local_model_dir(
    configured: PathBuf,
    ready: impl Fn(&Path) -> bool,
    shared: impl FnOnce() -> Option<PathBuf>,
    default: impl FnOnce() -> PathBuf,
) -> PathBuf {
    if !configured.as_os_str().is_empty() && ready(&configured) {
        configured
    } else {
        shared().unwrap_or_else(default)
    }
}

fn qwen_engine_from_config(config: &config::AsrServiceConfig) -> QwenAsr {
    let model_dir = resolve_local_model_dir(
        config.model_dir_for(EngineKind::Qwen),
        qwen_ready,
        || resolve_qwen_asr_dir(None),
        default_qwen_dir,
    );
    QwenAsr::new(QwenAsrConfig::product(
        model_dir,
        // sherpa Qwen3-ASR auto-detects the language; this is informational.
        (!config.language.trim().is_empty()).then(|| config.language.clone()),
        std::time::Duration::from_secs(config.timeout_secs.max(30)),
    ))
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[cfg(target_os = "windows")]
    configure_windows_models_root();

    let data_dir = default_data_dir();
    let _ = std::fs::create_dir_all(&data_dir);
    let _ = std::fs::create_dir_all(data_dir.join("models"));
    let _ = std::fs::create_dir_all(data_dir.join("debug"));
    let _ = std::fs::create_dir_all(data_dir.join("logs"));

    // File + stderr logging so we can debug "ASR died" / paste target issues.
    let log_path = data_dir.join("logs/lumen.log");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path);
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "lumen_asr_desktop=info,lumen=info,warn".into());
    match file {
        Ok(f) => {
            use tracing_subscriber::fmt::writer::MakeWriterExt;
            let writer = std::io::stderr.and(f);
            tracing_subscriber::fmt()
                .with_env_filter(env_filter)
                .with_writer(writer)
                .init();
            tracing::info!(path = %log_path.display(), "file logging enabled");
        }
        Err(e) => {
            tracing_subscriber::fmt().with_env_filter(env_filter).init();
            tracing::warn!(error = %e, "file logging unavailable");
        }
    }

    let app_config = AppConfig::load();
    tracing::info!(
        provider = %app_config.corrector.provider,
        model = %app_config.corrector.model,
        hotkey = %app_config.hotkey.toggle,
        onboarding_completed = app_config.onboarding.completed,
        "config loaded"
    );

    let audio = dictation_audio::DictationAudio::default();
    let context = context_capture::ContextRecorder::new(&app_config.context, &data_dir);
    if let Some(ref name) = app_config.audio.device_name {
        if !name.is_empty() {
            audio.set_device(Some(name.clone()));
        }
    }

    let store = match Store::open(default_db_path()) {
        Ok(s) => {
            tracing::info!(path = %s.path().display(), "store opened");
            Some(s)
        }
        Err(e) => {
            tracing::error!(error = %e, "failed to open store");
            None
        }
    };

    let store = Arc::new(Mutex::new(store));
    let edit_learning = edit_learning_runtime::DesktopEditLearning::new(
        store.clone(),
        app_config.learning.persist_edit_evidence_text,
    );

    edit_learning.configure_promotion(&app_config.learning);
    let initial_engine = dictation::engine_kind_for_provider(&app_config.asr.provider)
        .unwrap_or(EngineKind::SenseVoice);
    // Backward compatible: an explicit, valid config override wins; otherwise the
    // shared resolver finds the first ready SenseVoice across the shared cluster
    // root and legacy dirs (incl. Shandianshuo `sensevoice-small`, read-only), and
    // finally the shared-root default so "not installed" reporting / downloads work.
    let sv_dir = resolve_local_model_dir(
        app_config.asr.model_dir_for(EngineKind::SenseVoice),
        sensevoice_ready,
        || resolve_sensevoice_dir(None),
        default_sensevoice_dir,
    );
    let selected_whisper_dir = app_config.asr.model_dir_for(EngineKind::Whisper);
    let wh_dir = (!selected_whisper_dir.as_os_str().is_empty()
        && whisper_ready(&selected_whisper_dir))
    .then_some(selected_whisper_dir)
    .unwrap_or_else(default_whisper_dir);
    let qwen = qwen_engine_from_config(&app_config.asr);
    tracing::info!(dir = %sv_dir.display(), ready = lumen_asr::sensevoice_ready(&sv_dir), "SenseVoice model dir");
    tracing::info!(dir = %wh_dir.display(), ready = lumen_asr::whisper_ready(&wh_dir), "Whisper model dir");
    tracing::info!(
        dir = %qwen.model_dir().display(),
        ready = lumen_asr::qwen_ready(qwen.model_dir()),
        "Qwen model config"
    );

    tauri::Builder::default()
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .plugin(tauri_plugin_notification::init())
        .on_window_event(|window, event| {
            // macOS idiom: the red close button hides the main window and the
            // app (dictation hotkeys, meeting detection) keeps running. That
            // is what makes the detection prompt reachable while "closed" —
            // `app_notifications::ensure_main_window_visible` re-shows it.
            // Other platforms keep close-quits (there is no tray to live in).
            #[cfg(target_os = "macos")]
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                if window.label() == "main" {
                    let _ = window.hide();
                    api.prevent_close();
                }
            }
            #[cfg(not(target_os = "macos"))]
            let _ = (window, event);
        })
        .manage(AppState {
            store,
            realtime: parking_lot::Mutex::new(None),
            chunked: parking_lot::Mutex::new(None),
            meeting_realtime: parking_lot::Mutex::new(None),
            meeting_audio_diag: std::sync::Mutex::new(None),
            edit_learning,
            audio,
            dictation_ducking: Mutex::new(None),
            meeting_recorder: meeting_input::MeetingInput::default(),
            meeting_power_guard: Mutex::new(None),
            meeting_battery_poll: Mutex::new(None),
            meeting_watchdog: Mutex::new(None),
            meeting_max_duration_watchdog: Mutex::new(None),
            meeting_recording_owner: Mutex::new(meeting_cmd::MeetingRecordingOwner::default()),
            meeting_audio_edit: tokio::sync::Mutex::new(()),
            meeting_recovery_notices: Mutex::new(Vec::new()),
            meeting_playback_cache: Mutex::new(None),
            meeting_live: meeting_live::MeetingLive::default(),
            meeting_system_audio: meeting_system_audio::MeetingSystemAudio::default(),
            meeting_mic_aec: meeting_mic_aec::MeetingMicAec::default(),
            capture: CaptureArbiter::new(),
            meeting_detection: meeting_detection::MeetingDetectionService::new(),
            last_finished_meeting: Mutex::new(None),
            engine: Mutex::new(initial_engine),
            sensevoice: Mutex::new(SenseVoiceSherpaAsr::new(sv_dir)),
            qwen: Mutex::new(qwen),
            whisper: Mutex::new(WhisperAsr::new(wh_dir)),
            config: Mutex::new(app_config),
            context,
        })
        .invoke_handler(tauri::generate_handler![
            commands::app_health,
            commands::build_info,
            commands::list_sessions,
            commands::dictation_performance,
            commands::get_session,
            commands::list_session_attempts,
            commands::list_context_snapshots,
            commands::delete_session,
            commands::export_session_transcript,
            commands::export_history,
            commands::history_retention_preview,
            commands::history_retention_apply,
            commands::save_session,
            commands::seed_demo_session,
            commands::list_edit_events,
            commands::list_edit_observations,
            commands::record_edit_event,
            commands::suggest_from_edit,
            commands::confirm_learn,
            commands::list_dictionary,
            commands::add_dictionary_term,
            commands::add_dictionary_replacement,
            commands::delete_dictionary_entry,
            commands::reveal_audio_in_folder,
            dictation::list_audio_devices,
            dictation::get_audio_device,
            dictation::set_audio_device,
            dictation::set_asr_engine,
            dictation::get_asr_status,
            dictation::start_recording,
            dictation::stop_and_transcribe,
            dictation::cancel_recording,
            dictation::toggle_dictation_cmd,
            dictation::get_session_audio,
            dictation::retry_session_transcription,
            corrector_cmd::get_corrector_config,
            corrector_cmd::save_corrector_config,
            corrector_cmd::correct_text,
            corrector_cmd::default_corrector_config,
            corrector_cmd::list_llm_presets,
            corrector_cmd::list_asr_presets,
            corrector_cmd::get_asr_service_config,
            corrector_cmd::save_asr_service_config,
            permissions_cmd::get_permission_status,
            permissions_cmd::poll_permissions,
            permissions_cmd::open_microphone_settings,
            permissions_cmd::open_accessibility_settings,
            permissions_cmd::request_accessibility_access,
            permissions_cmd::dismiss_accessibility_drag_overlay_cmd,
            permissions_cmd::request_microphone_access,
            inject_cmd::get_inject_config,
            inject_cmd::save_inject_config,
            inject_cmd::insert_text,
            hotkey::get_hotkey_config,
            hotkey::save_hotkey_config,
            hotkey::pause_hotkeys,
            hotkey::resume_hotkeys,
            hotkey::start_fn_capture,
            hotkey::stop_fn_capture,
            meeting_cmd::meeting_brief,
            meeting_cmd::start_meeting_recording,
            meeting_cmd::stop_meeting_recording,
            meeting_cmd::pause_meeting_recording,
            meeting_cmd::resume_meeting_recording,
            meeting_cmd::get_meeting_detection,
            meeting_cmd::set_meeting_detection_enabled,
            meeting_cmd::get_meeting_app_catalog,
            meeting_cmd::save_meeting_app_catalog,
            meeting_cmd::reload_meeting_app_catalog,
            meeting_cmd::accept_meeting_detection,
            meeting_cmd::dismiss_meeting_detection,
            meeting_cmd::accept_meeting_detection_stop,
            meeting_cmd::decline_meeting_detection_stop,
            meeting_cmd::get_meeting_detection_stats,
            meeting_cmd::get_meeting_watchdog_config,
            meeting_cmd::set_meeting_watchdog_config,
            meeting_cmd::get_meeting_audio_format,
            meeting_cmd::set_meeting_audio_format,
            meeting_cmd::meeting_style,
            meeting_cmd::list_minutes_templates,
            meeting_cmd::get_minutes_template,
            meeting_cmd::set_minutes_template,
            meeting_cmd::get_meeting_transcribe_engine,
            meeting_cmd::set_meeting_transcribe_engine,
            meeting_cmd::get_meeting_realtime_config,
            meeting_cmd::set_meeting_realtime_config,
            meeting_cmd::read_meeting_audio_wav,
            meeting_cmd::continue_meeting_after_silence,
            meeting_cmd::continue_meeting_after_max_duration,
            meeting_cmd::process_meeting_now,
            meeting_cmd::import_meeting_file,
            meeting_cmd::meeting_capture_health,
            meeting_cmd::retry_meeting_track,
            meeting_cmd::list_meetings,
            meeting_cmd::continue_meeting,
            meeting_cmd::recording_parts,
            meeting_cmd::search_meetings,
            meeting_cmd::live_snapshot,
            meeting_cmd::ask_live,
            meeting_cmd::ask_meetings,
            meeting_cmd::get_meeting_detail,
            meeting_cmd::edit_review,
            meeting_cmd::suggest_review,
            meeting_cmd::save_meeting_notes,
            meeting_cmd::rename_meeting,
            meeting_cmd::trim_meeting_audio,
            meeting_cmd::delete_meeting,
            meeting_cmd::edit_meeting_segment,
            meeting_cmd::annotate_live_segment,
            meeting_cmd::list_live_annotations,
            meeting_cmd::delete_live_annotation,
            meeting_cmd::rename_live_annotations,
            meeting_cmd::take_recovery_notices,
            meeting_cmd::rename_speaker,
            meeting_cmd::reassign_segment_speaker,
            meeting_cmd::merge_speakers,
            meeting_cmd::enroll_speaker,
            meeting_cmd::list_enrolled_speakers,
            meeting_cmd::remove_enrolled_speaker,
            meeting_cmd::rename_enrolled_speaker,
            meeting_cmd::merge_enrolled_speakers,
            meeting_cmd::remove_speaker_sample,
            meeting_cmd::read_voiceprint_sample_audio,
            meeting_cmd::list_enroll_conflicts,
            meeting_cmd::resolve_enroll_conflict,
            meeting_cmd::get_meeting_voiceprints,
            meeting_cmd::reidentify_meeting,
            meeting_cmd::get_self_identity,
            meeting_cmd::set_self_identity,
            meeting_cmd::enroll_self_from_recordings,
            meeting_cmd::export_meeting,
            meeting_cmd::export_meeting_audio,
            meeting_cmd::export_meeting_file,
            learning::get_learning_config,
            learning::save_learning_config,
            ui_cmd::get_ui_config,
            ui_cmd::save_ui_config,
            learning::process_edit,
            edit_learning_runtime::get_edit_learning_observability,
            edit_learning_runtime::list_edit_learning_feedback,
            edit_learning_runtime::acknowledge_edit_learning_feedback,
            edit_learning_runtime::edit_learning_inbox,
            edit_learning_runtime::list_edit_learning_proposals,
            edit_learning_runtime::decide_edit_learning_proposal,
            onboard::get_onboarding_state,
            onboard::set_onboarding_step,
            onboard::skip_onboarding,
            onboard::complete_onboarding,
            onboard::reopen_onboarding,
            volume_mon::start_volume_monitoring_cmd,
            volume_mon::stop_volume_monitoring_cmd,
            asr_models::check_asr_model_status,
            asr_models::list_local_asr_models,
            asr_models::use_existing_asr_model,
            asr_models::start_asr_model_download,
            asr_models::start_qwen3_sherpa_download,
            asr_models::start_paraformer_offline_download,
            asr_models::start_paraformer_streaming_download,
            asr_models::cancel_asr_model_download,
            corrector_probe::probe_corrector,
            corrector_probe::ollama_list_models,
            corrector_probe::list_provider_models,
            corrector_probe::ollama_pull_model,
            corrector_probe::cancel_ollama_pull,
            corrector_probe::apply_corrector_suggestion,
            hotkey_validate::validate_hotkey,
        ])
        .setup(|app| {
            // Keep Regular activation policy. Focus preservation: non-focusable
            // capsule + restore typing-target only when we stole frontmost.

            if let Err(e) = capsule::ensure_capsule(app.handle()) {
                tracing::warn!(error = %e, "capsule window create failed");
            }

            app.state::<AppState>()
                .edit_learning
                .attach_app_handle(app.handle().clone());

            if let Err(error) = app
                .state::<AppState>()
                .meeting_detection
                .install_and_load_app_catalog(app.handle())
            {
                tracing::error!(%error, "meeting-app catalog unavailable; app detection and system-audio targeting disabled");
            }

            // Log AX status only — wizard/settings open System Settings on demand.
            permissions_cmd::bootstrap_permissions();

            // Esc is only grabbed while a dictation is active; this just wires
            // the press to the cancel path.
            dictation::install_esc_cancel(app.handle());

            if let Err(e) = hotkey::setup_hotkeys(app.handle()) {
                tracing::warn!(error = %e, "hotkey setup failed");
            }

            // Crash recovery: if a previous run was killed mid-recording, its
            // meeting is stuck in `Recording` with an un-finalized WAV on disk.
            // Salvage it (repair the header, transcribe the captured audio) or
            // mark it failed — off the launch path so the UI never blocks.
            meeting_cmd::recover_interrupted_meetings(app.handle().clone());
            schedule_legacy_short_silent_session_purge(app.handle().clone());
            schedule_context_retention(app.handle().clone());
            schedule_secret_retry(app.handle().clone());

            // Register the imminent-sleep observer once, on the main thread
            // (Tauri setup runs on the main thread). It fires whenever the system
            // is about to sleep (lid close / forced sleep). Only warn when a
            // meeting is actually recording, so a routine sleep with no meeting
            // stays silent. The observer lives for the app's lifetime (its token
            // is leaked inside the platform layer).
            {
                let handle = app.handle().clone();
                lumen_platform_macos::install_will_sleep_observer(move || {
                    if handle
                        .try_state::<AppState>()
                        .is_some_and(|state| state.capture.is_meeting_recording())
                    {
                        meeting_cmd::emit_power_warning(&handle, "will-sleep", None);
                    }
                });
            }

            // Meeting detection: on by default, so start it unless the user
            // opted out in Settings AND only when the OS capability is
            // present. Failure to start (unavailable capability) is silent —
            // the feature just stays dark.
            let detection_enabled = app
                .state::<AppState>()
                .config
                .lock()
                .map(|cfg| cfg.meeting.detection_enabled)
                .unwrap_or(false);
            if detection_enabled {
                app.state::<AppState>()
                    .meeting_detection
                    .start(app.handle().clone());
            }
            #[cfg(target_os = "macos")]
            if !lumen_platform_macos::is_accessibility_trusted() {
                tracing::warn!(
                    "hotkey event-tap needs Accessibility; using fallback monitors until granted"
                );
            }

            let debug_dir = session_debug::debug_root();
            let _ = std::fs::create_dir_all(&debug_dir);
            let log_path = lumen_platform::default_data_dir().join("logs/lumen.log");
            #[cfg(target_os = "macos")]
            tracing::info!(
                name = app.package_info().name,
                debug = %debug_dir.display(),
                log = %log_path.display(),
                accessibility = lumen_platform_macos::is_accessibility_trusted(),
                "Lumen ASR desktop starting (session debug enabled)"
            );
            #[cfg(not(target_os = "macos"))]
            tracing::info!(
                name = app.package_info().name,
                debug = %debug_dir.display(),
                log = %log_path.display(),
                "Lumen ASR desktop starting (Windows insert + clipboard fallback)"
            );
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            match event {
                tauri::RunEvent::Exit => {
                    let state = app.state::<AppState>();
                    let _ = dictation::cancel_recording_inner(&state);
                }
                // macOS dock icon / notification-banner click while the app
                // runs: surface the window and let the front-end open the
                // meeting the completion notification pointed at.
                #[cfg(target_os = "macos")]
                tauri::RunEvent::Reopen { .. } => {
                    app_notifications::handle_reopen(app);
                }
                _ => {}
            }
        });
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use chrono::Utc;
    use lumen_core::{SessionRecord, SessionStatus};
    use lumen_store::{
        AttemptStatus, ContextSnapshotRecord, DictationAttemptRecord, PipelineIssueKind,
        PipelineStage, PipelineStageIssue,
    };
    use uuid::Uuid;

    fn short_silent_marker(store: &Store, audio_path: Option<PathBuf>) -> Uuid {
        let mut session = SessionRecord::new();
        session.status = SessionStatus::Failed;
        session.audio_path = audio_path.map(|path| path.display().to_string());
        let mut attempt = DictationAttemptRecord::new(session.id);
        attempt.status = AttemptStatus::Failed;
        attempt.failed_stage = Some(PipelineStage::Capture);
        attempt.pipeline_metrics.audio_duration_ms = 500;
        attempt
            .pipeline_metrics
            .stage_issues
            .push(PipelineStageIssue {
                stage: PipelineStage::Capture,
                kind: PipelineIssueKind::AbsoluteSilence,
                message: "absolute_silence".into(),
            });
        store
            .save_short_silent_cleanup_marker(&session, &attempt)
            .unwrap();
        session.id
    }

    #[test]
    fn legacy_silence_purge_deletes_artifacts_and_retries_refused_paths() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("data");
        let store = Store::open(directory.path().join("history.sqlite")).unwrap();

        let valid_session_dir = data_dir.join("debug/valid-session");
        let valid_audio = valid_session_dir.join("audio_16k.wav");
        std::fs::create_dir_all(&valid_session_dir).unwrap();
        std::fs::write(&valid_audio, b"wav").unwrap();
        let valid_id = short_silent_marker(&store, Some(valid_audio));
        std::fs::write(
            valid_session_dir.join("meta.json"),
            format!(r#"{{"sessionId":"{valid_id}"}}"#),
        )
        .unwrap();
        let capture_id = Uuid::new_v4();
        let capture_dir = data_dir.join("context").join(capture_id.to_string());
        let manifest_path = capture_dir.join("manifest.r0001.v1.sealed.json");
        std::fs::create_dir_all(&capture_dir).unwrap();
        std::fs::write(&manifest_path, b"sealed").unwrap();
        let now = Utc::now();
        store
            .save_context_snapshot(&ContextSnapshotRecord {
                capture_id,
                session_id: valid_id,
                revision: 1,
                schema_version: 1,
                profile: "metadata".into(),
                target_generation: 1,
                started_at: now,
                frozen_at: now,
                completed_at: Some(now),
                manifest_path: manifest_path.display().to_string(),
                source_presence_bitmap: 0,
                source_status_json: "{}".into(),
                sanitized_hash: "hash".into(),
                encryption: "none".into(),
                status: "complete".into(),
            })
            .unwrap();

        let missing_id = short_silent_marker(
            &store,
            Some(data_dir.join("debug/missing-session/audio_16k.wav")),
        );

        let outside_dir = directory.path().join("outside");
        let outside_audio = outside_dir.join("audio_16k.wav");
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::write(&outside_audio, b"wav").unwrap();
        let refused_id = short_silent_marker(&store, Some(outside_audio));
        std::fs::write(
            outside_dir.join("meta.json"),
            format!(r#"{{"sessionId":"{refused_id}"}}"#),
        )
        .unwrap();

        assert_eq!(
            purge_legacy_short_silent_sessions(&store, &data_dir).unwrap(),
            2
        );
        assert!(!valid_session_dir.exists());
        assert!(!capture_dir.exists());
        assert!(store.get_session(valid_id).unwrap().is_none());
        assert!(store.get_session(missing_id).unwrap().is_none());
        assert!(store.get_session(refused_id).unwrap().is_some());
        assert!(outside_dir.exists());
    }

    #[test]
    fn context_retention_removes_old_payloads_but_keeps_rows_and_sent_projections() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("data");
        let store = Store::open(directory.path().join("history.sqlite")).unwrap();
        let mut session = SessionRecord::new();
        session.status = SessionStatus::Completed;
        session.asr_raw = Some("kept history".into());
        store.save_session(&session).unwrap();
        let now = Utc::now();
        let old = now - chrono::Duration::days(45);
        let save = |capture_id: Uuid, frozen_at, manifest_path: &Path| {
            store
                .save_context_snapshot(&ContextSnapshotRecord {
                    capture_id,
                    session_id: session.id,
                    revision: 1,
                    schema_version: 1,
                    profile: "visible".into(),
                    target_generation: 1,
                    started_at: frozen_at,
                    frozen_at,
                    completed_at: Some(frozen_at),
                    manifest_path: manifest_path.display().to_string(),
                    source_presence_bitmap: 1,
                    source_status_json: "{}".into(),
                    sanitized_hash: "hash".into(),
                    encryption: "keychain".into(),
                    status: "complete".into(),
                })
                .unwrap();
        };

        let expired_id = Uuid::new_v4();
        let expired_dir = data_dir.join("context").join(expired_id.to_string());
        let expired_manifest = expired_dir.join("manifest.r0001.v1.sealed.json");
        let expired_artifact = expired_dir.join("artifact.r0001-editor.sealed.json");
        let sent_projection = expired_dir
            .join("usage")
            .join(Uuid::new_v4().to_string())
            .join("corrector-0123456789abcdef.sealed.json");
        std::fs::create_dir_all(sent_projection.parent().unwrap()).unwrap();
        for path in [&expired_manifest, &expired_artifact, &sent_projection] {
            std::fs::write(path, b"sealed").unwrap();
        }
        save(expired_id, old, &expired_manifest);

        let payload_only_id = Uuid::new_v4();
        let payload_only_dir = data_dir.join("context").join(payload_only_id.to_string());
        let payload_only_manifest = payload_only_dir.join("manifest.r0001.v1.sealed.json");
        std::fs::create_dir_all(&payload_only_dir).unwrap();
        std::fs::write(&payload_only_manifest, b"sealed").unwrap();
        save(payload_only_id, old, &payload_only_manifest);

        let recent_id = Uuid::new_v4();
        let recent_dir = data_dir.join("context").join(recent_id.to_string());
        let recent_manifest = recent_dir.join("manifest.r0001.v1.sealed.json");
        std::fs::create_dir_all(&recent_dir).unwrap();
        std::fs::write(&recent_manifest, b"sealed").unwrap();
        save(recent_id, now, &recent_manifest);

        let refused_id = Uuid::new_v4();
        let outside_manifest = directory
            .path()
            .join("outside/manifest.r0001.v1.sealed.json");
        std::fs::create_dir_all(outside_manifest.parent().unwrap()).unwrap();
        std::fs::write(&outside_manifest, b"sealed").unwrap();
        save(refused_id, old, &outside_manifest);

        let store = Mutex::new(Some(store));
        let cutoff = now - chrono::Duration::days(30);
        assert_eq!(
            expire_context_payloads(&store, &data_dir, cutoff).unwrap(),
            2
        );

        assert!(!expired_manifest.exists());
        assert!(!expired_artifact.exists());
        assert!(sent_projection.exists());
        assert!(!payload_only_dir.exists());
        assert!(recent_manifest.exists());
        assert!(outside_manifest.exists());

        let guard = store.lock().unwrap();
        let store = guard.as_ref().unwrap();
        assert!(store.get_session(session.id).unwrap().is_some());
        let rows = store.list_context_snapshots(session.id).unwrap();
        assert_eq!(rows.len(), 4);
        let status = |capture_id: Uuid| {
            let row = rows
                .iter()
                .find(|row| row.capture_id == capture_id)
                .unwrap();
            (row.status.clone(), row.manifest_path.is_empty())
        };
        assert_eq!(status(expired_id), ("expired".to_owned(), true));
        assert_eq!(status(payload_only_id), ("expired".to_owned(), true));
        assert_eq!(status(recent_id), ("complete".to_owned(), false));
        assert_eq!(status(refused_id), ("complete".to_owned(), false));
    }

    #[test]
    fn explicit_session_deletion_removes_owned_audio_and_context() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("data");
        let store = Store::open(directory.path().join("history.sqlite")).unwrap();
        let mut session = SessionRecord::new();
        session.status = SessionStatus::Completed;
        session.asr_raw = Some("useful transcript".into());
        let debug_dir = data_dir.join("debug/visible-session");
        let audio_path = debug_dir.join("audio_16k.wav");
        std::fs::create_dir_all(&debug_dir).unwrap();
        std::fs::write(&audio_path, b"wav").unwrap();
        std::fs::write(
            debug_dir.join("meta.json"),
            format!(r#"{{"sessionId":"{}"}}"#, session.id),
        )
        .unwrap();
        session.audio_path = Some(audio_path.display().to_string());
        store.save_session(&session).unwrap();

        let capture_id = Uuid::new_v4();
        let capture_dir = data_dir.join("context").join(capture_id.to_string());
        let manifest_path = capture_dir.join("manifest.r0001.v1.sealed.json");
        std::fs::create_dir_all(&capture_dir).unwrap();
        std::fs::write(&manifest_path, b"sealed").unwrap();
        let now = Utc::now();
        store
            .save_context_snapshot(&ContextSnapshotRecord {
                capture_id,
                session_id: session.id,
                revision: 1,
                schema_version: 1,
                profile: "metadata".into(),
                target_generation: 1,
                started_at: now,
                frozen_at: now,
                completed_at: Some(now),
                manifest_path: manifest_path.display().to_string(),
                source_presence_bitmap: 0,
                source_status_json: "{}".into(),
                sanitized_hash: "hash".into(),
                encryption: "none".into(),
                status: "complete".into(),
            })
            .unwrap();

        assert!(delete_session_with_artifacts(&store, &data_dir, session.id).unwrap());
        assert!(!debug_dir.exists());
        assert!(!capture_dir.exists());
        assert!(store.get_session(session.id).unwrap().is_none());
        assert!(store.list_context_snapshots(session.id).unwrap().is_empty());
    }

    #[test]
    fn qwen_provider_aliases_share_one_canonical_engine_contract() {
        for alias in ["qwen", "qwen3_asr", "local_qwen"] {
            assert_eq!(dictation::canonical_asr_provider(alias), "local_qwen");
            assert_eq!(
                dictation::engine_kind_for_provider(alias),
                Some(EngineKind::Qwen)
            );
        }
    }

    #[test]
    fn backend_recording_gate_rejects_unready_qwen() {
        let error =
            dictation::ensure_active_asr_ready("local_qwen", "本地 Qwen3-ASR（高准确率）", false)
                .unwrap_err();
        assert!(error.contains("Qwen"));
        assert!(error.contains("未就绪"));
        assert!(dictation::ensure_active_asr_ready("local_qwen", "Qwen", true).is_ok());
    }
}

/// Cross-platform (incl. Windows) unit tests for the shared model-dir resolution
/// policy that backs both dictation-engine startup and Qwen construction.
#[cfg(test)]
mod resolution_tests {
    use super::resolve_local_model_dir;
    use std::path::PathBuf;

    #[test]
    fn valid_config_override_wins_over_shared_and_default() {
        let dir = tempfile::tempdir().unwrap();
        let configured = dir.path().join("user-model");
        let picked = resolve_local_model_dir(
            configured.clone(),
            |_| true, // configured dir is "ready"
            || panic!("shared resolver must not run when config override is valid"),
            || panic!("default must not run when config override is valid"),
        );
        assert_eq!(picked, configured);
    }

    #[test]
    fn empty_config_falls_back_to_shared_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("shared-root-model");
        let shared_for_closure = shared.clone();
        let picked = resolve_local_model_dir(
            PathBuf::new(), // no config override
            |_| true,
            move || Some(shared_for_closure),
            || panic!("default must not run when shared resolution succeeds"),
        );
        assert_eq!(picked, shared);
    }

    #[test]
    fn unready_config_override_is_ignored_for_shared_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let configured = dir.path().join("stale-user-model");
        let shared = dir.path().join("shared-root-model");
        let shared_for_closure = shared.clone();
        let picked = resolve_local_model_dir(
            configured,
            |_| false, // configured dir exists in config but is not ready
            move || Some(shared_for_closure),
            || panic!("default must not run when shared resolution succeeds"),
        );
        assert_eq!(picked, shared);
    }

    #[test]
    fn nothing_installed_falls_back_to_default_for_not_installed_status() {
        let dir = tempfile::tempdir().unwrap();
        let default = dir.path().join("shared-download-target");
        let default_for_closure = default.clone();
        let picked = resolve_local_model_dir(
            PathBuf::new(),
            |_| true,
            || None, // shared resolver finds nothing ready anywhere
            move || default_for_closure,
        );
        assert_eq!(picked, default);
    }
}
