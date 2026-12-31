//! Recording + local ASR + model corrector IPC (M2–M5).

use crate::config::{AsrServiceConfig, VadConfig};
use crate::context_capture::{
    ActiveContextCapture, CorrectorContextProjection, StageUsageInput, TargetHint,
};
use crate::pipeline_attempt::{
    apply_asr_result, build_pipeline_identity, elapsed_ms, mark_attempt_failed, persist_attempt,
    run_corrector_stage, write_attempt_debug, AttemptDebug, CorrectionStageOutput,
};
use crate::session_debug;
use crate::AppState;
use lumen_asr::{
    lumen_models_dir, paraformer_offline_ready, prepare_for_asr, probe_status, sensevoice_ready,
    whisper_ready, AsrEngine, AsrEngineId, AsrRequest, AsrResult, AudioDeviceInfo, EngineKind,
    EngineStatus, OpenAiAudioAsr, OpenAiAudioConfig, ParaformerAsr,
};
use lumen_core::{FocusInfo, InsertStrategy, SessionRecord, SessionStatus};
use lumen_platform_macos::{
    activate_target, frontmost_app_name, frontmost_target, is_self_target, FrontmostTarget,
};
use lumen_prompts::IntentSpec;
use lumen_store::{
    should_discard_short_silent_capture, AttemptStatus, ContextStageUsage, DictationAttemptRecord,
    InsertionOutcome, PipelineIssueKind, PipelineStage, PipelineStageIssue,
};
use serde::Serialize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager, State};

/// Frontmost app captured when hotkey dictation starts — restored before paste.
static TARGET: Mutex<Option<FrontmostTarget>> = Mutex::new(None);
// Bound to the capture rather than a view. Navigating away must not turn
// a spoken edit instruction into a paste or a saved dictation.
static INSTRUCTION_CAPTURE: AtomicBool = AtomicBool::new(false);
static SELECTION: Mutex<Option<lumen_platform_macos::SelectionTarget>> = Mutex::new(None);

fn rewrite_command(text: &str) -> bool {
    text.trim()
        .strip_prefix("改写选区")
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(['，', ',', '：', ':', '。', ' ']))
}

fn rewrite_instruction(text: &str) -> Option<&str> {
    let rest = text.trim().strip_prefix("改写选区")?;
    let instruction = rest.trim_start_matches(['，', ',', '：', ':', '。', ' ']);
    (rest != instruction && !instruction.trim().is_empty()).then_some(instruction)
}

static PANE_TARGET: Mutex<PaneTargetState> = Mutex::new(PaneTargetState {
    generation: 0,
    completed: true,
    deadline: None,
    cancellation: None,
    pane: None,
});
static PANE_TARGET_READY: Condvar = Condvar::new();
const PANE_DISCOVERY_BUDGET: Duration = Duration::from_secs(2);

struct PaneTargetState {
    generation: u64,
    completed: bool,
    deadline: Option<Instant>,
    cancellation: Option<Arc<AtomicBool>>,
    pane: Option<crate::pane_observer::LockedPane>,
}

struct PaneDiscoveryStart {
    generation: u64,
    deadline: Instant,
    cancellation: Arc<AtomicBool>,
}

/// Intent bound to the current dictation session (default / translate / raw).
static SESSION_INTENT: Mutex<IntentSpec> = Mutex::new(IntentSpec::Default);
/// UI-facing copy of session intent; kept until capsule goes idle so processing
/// phase still knows “翻译” after take_session_intent() for the corrector.
static UI_SESSION_INTENT: Mutex<IntentSpec> = Mutex::new(IntentSpec::Default);

pub fn set_session_intent(intent: IntentSpec) {
    if let Ok(mut g) = SESSION_INTENT.lock() {
        *g = intent.clone();
    }
    if let Ok(mut g) = UI_SESSION_INTENT.lock() {
        *g = intent;
    }
}

fn take_session_intent() -> IntentSpec {
    SESSION_INTENT
        .lock()
        .map(|mut g| std::mem::take(&mut *g))
        .unwrap_or(IntentSpec::Default)
}

fn peek_ui_intent() -> IntentSpec {
    UI_SESSION_INTENT
        .lock()
        .map(|g| g.clone())
        .unwrap_or(IntentSpec::Default)
}

fn clear_ui_intent() {
    if let Ok(mut g) = UI_SESSION_INTENT.lock() {
        *g = IntentSpec::Default;
    }
}

/// Serial dictation lifecycle — prevents overlapping start/stop thrash (felt like crash).
const PHASE_IDLE: u8 = 0;
const PHASE_RECORDING: u8 = 1;
const PHASE_PROCESSING: u8 = 2;
static PHASE: AtomicU8 = AtomicU8::new(PHASE_IDLE);
static UI_NOTICE_EPOCH: AtomicU64 = AtomicU64::new(0);
static UI_TRANSITION: Mutex<()> = Mutex::new(());
static RECORD_STARTED: Mutex<Option<Instant>> = Mutex::new(None);
static PROCESSING_CANCEL: Mutex<ProcessingCancel> = Mutex::new(ProcessingCancel::new());

/// Cancellation point for the processing stage (ASR → correction → output).
///
/// A cancel is accepted only before the pipeline commits to output; once the
/// paste/copy has been committed it can no longer be retracted, so a late Esc
/// is ignored rather than leaving a half-reported insertion behind.
struct ProcessingCancel {
    session: Option<ProcessingSession>,
}

struct ProcessingSession {
    cancelled: bool,
    committed: bool,
    notify: Arc<tokio::sync::Notify>,
}

impl ProcessingCancel {
    const fn new() -> Self {
        Self { session: None }
    }

    /// Start a processing session; the returned notify fires on cancel.
    fn arm(&mut self) -> Arc<tokio::sync::Notify> {
        let notify = Arc::new(tokio::sync::Notify::new());
        self.session = Some(ProcessingSession {
            cancelled: false,
            committed: false,
            notify: notify.clone(),
        });
        notify
    }

    /// True when the cancel was accepted (output not committed yet).
    fn request_cancel(&mut self) -> bool {
        match self.session.as_mut() {
            Some(session) if !session.committed => {
                session.cancelled = true;
                // notify_one keeps a permit, so a cancel that lands before the
                // waiter is polled is not lost.
                session.notify.notify_one();
                true
            }
            _ => false,
        }
    }

    /// Commit to producing output. False means the session was cancelled and
    /// nothing may be pasted or copied. Unarmed callers (UI-driven stop) are
    /// never cancellable and always commit.
    fn commit_output(&mut self) -> bool {
        match self.session.as_mut() {
            Some(session) if session.cancelled => false,
            Some(session) => {
                session.committed = true;
                true
            }
            None => true,
        }
    }

    /// End the session; returns whether it was cancelled.
    fn disarm(&mut self) -> bool {
        self.session.take().is_some_and(|session| session.cancelled)
    }
}

fn processing_cancel() -> std::sync::MutexGuard<'static, ProcessingCancel> {
    PROCESSING_CANCEL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

const DICTATION_CANCELLED: &str = "dictation cancelled";

/// Esc is grabbed exactly while a dictation is recording or processing.
fn esc_cancel_wanted(phase: u8) -> bool {
    phase != PHASE_IDLE
}

/// Converge the global Esc grab on the current phase. Runs on the main thread
/// and re-reads the phase there, so out-of-order requests still settle on the
/// latest state.
fn sync_esc_cancel(app: &AppHandle) {
    let result = app.run_on_main_thread(|| {
        let active = esc_cancel_wanted(PHASE.load(Ordering::SeqCst));
        if let Err(error) = lumen_platform_macos::set_esc_cancel_active(active) {
            tracing::warn!(%error, active, "esc cancel hotkey sync failed");
        }
    });
    if let Err(error) = result {
        tracing::warn!(%error, "could not schedule esc cancel hotkey sync");
    }
}

fn set_phase_idle(app: &AppHandle) {
    PHASE.store(PHASE_IDLE, Ordering::SeqCst);
    sync_esc_cancel(app);
}

/// Wire the global Esc to [`cancel_active_dictation`]. Call once at startup.
pub fn install_esc_cancel(app: &AppHandle) {
    let app = app.clone();
    lumen_platform_macos::set_esc_cancel_handler(move || {
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            cancel_active_dictation(&app);
        });
    });
}

/// Cancel the current dictation (Esc). Recording audio is discarded; a
/// processing pipeline is abandoned before it pastes or copies anything.
/// Returns false when there was nothing cancellable.
pub fn cancel_active_dictation(app: &AppHandle) -> bool {
    let state = app.state::<AppState>();
    {
        let _transition = UI_TRANSITION
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match PHASE.load(Ordering::SeqCst) {
            PHASE_RECORDING => {
                if let Err(error) = cancel_recording_inner(&state) {
                    tracing::warn!(%error, "cancel recording failed");
                }
                let _ = take_session_intent();
                tracing::info!("dictation cancelled while recording (Esc)");
            }
            PHASE_PROCESSING => {
                if !processing_cancel().request_cancel() {
                    tracing::info!("Esc ignored: dictation output already committed");
                    return false;
                }
                state
                    .edit_learning
                    .clear_pending("dictation_cancelled_before_insertion");
                cancel_pane_target_discovery();
                tracing::info!("dictation cancelled while processing (Esc)");
            }
            _ => return false,
        }
        if let Ok(mut started) = RECORD_STARTED.lock() {
            *started = None;
        }
        clear_ui_intent();
        UI_NOTICE_EPOCH.fetch_add(1, Ordering::SeqCst);
        PHASE.store(PHASE_IDLE, Ordering::SeqCst);
        emit_dictation(app, DictationUiEvent::Cancelled);
        emit_dictation(app, DictationUiEvent::Idle);
        crate::capsule::set_capsule_visible(app, false, "cancelled");
    }
    sync_esc_cancel(app);
    true
}

/// Only discard as bounce if shorter than this *and* almost no audio.
const BOUNCE_MS: u128 = 80;
/// Reject only digital silence / sub-quantization noise. A peak above 1e-6 is
/// still sent to ASR, so quiet human speech remains fail-open.
const ABSOLUTE_SILENCE_PEAK: f32 = 1.0e-6;
const ABSOLUTE_SILENCE_ISSUE: &str = "absolute_silence";
const ABSOLUTE_SILENCE_MESSAGE: &str =
    "未检测到麦克风信号。请检查麦克风权限、输入设备或静音状态后重试。";
const INVALID_CAPTURE_MESSAGE: &str = "录音数据无效，请检查输入设备后重试。";
const INVALID_CAPTURE_ISSUE: &str = "invalid_audio_signal";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureSignalIssue {
    AbsoluteSilence,
    InvalidSignal,
}

impl CaptureSignalIssue {
    fn message(self) -> &'static str {
        match self {
            Self::AbsoluteSilence => ABSOLUTE_SILENCE_MESSAGE,
            Self::InvalidSignal => INVALID_CAPTURE_MESSAGE,
        }
    }
}

/// Snapshot frontmost app into process-local cache (sync, preferred at press).
fn remember_target_app() -> (Option<FrontmostTarget>, PaneDiscoveryStart) {
    let t = frontmost_target();
    let target = match &t {
        Some(t) if !is_self_target(t) => {
            tracing::info!(
                name = ?t.name,
                bundle = ?t.bundle_id,
                "dictation target remembered"
            );
            Some(t.clone())
        }
        other => {
            tracing::warn!(?other, "could not remember non-self frontmost target");
            None
        }
    };
    // Never reuse a target from an earlier dictation generation.
    if let Ok(mut current) = TARGET.lock() {
        *current = target.clone();
    }
    let deadline = Instant::now() + PANE_DISCOVERY_BUDGET;
    let cancellation = Arc::new(AtomicBool::new(false));
    let generation = PANE_TARGET
        .lock()
        .map(|mut state| {
            if let Some(previous) = state.cancellation.take() {
                previous.store(true, Ordering::Release);
            }
            state.generation = state.generation.wrapping_add(1);
            state.completed = false;
            state.deadline = Some(deadline);
            state.cancellation = Some(cancellation.clone());
            state.pane = None;
            state.generation
        })
        .unwrap_or_default();
    (
        target,
        PaneDiscoveryStart {
            generation,
            deadline,
            cancellation,
        },
    )
}

fn discover_pane_target(
    target: Option<crate::pane_observer::PaneDiscoveryTarget>,
    generation: u64,
) {
    std::thread::spawn(move || {
        let pane = match target.map(crate::pane_observer::identify_pane) {
            Some(Ok(pane)) => pane,
            Some(Err(reason)) => {
                tracing::warn!(
                    %reason,
                    "terminal pane discovery failed; edit observation may use Accessibility fallback"
                );
                None
            }
            None => None,
        };
        if let Some(pane) = pane.as_ref() {
            tracing::info!(
                observer = pane.observer_id(),
                "terminal pane target remembered"
            );
        }
        if let Ok(mut state) = PANE_TARGET.lock() {
            if state.generation != generation {
                return;
            }
            state.pane = pane;
            state.completed = true;
            state.deadline = None;
            PANE_TARGET_READY.notify_all();
        }
    });
}

fn take_discovered_pane_target() -> Option<crate::pane_observer::LockedPane> {
    let mut state = PANE_TARGET.lock().ok()?;
    while !state.completed {
        let Some(remaining) = state
            .deadline
            .and_then(|deadline| deadline.checked_duration_since(Instant::now()))
        else {
            break;
        };
        let waited = PANE_TARGET_READY.wait_timeout(state, remaining);
        let (next_state, timeout) = match waited {
            Ok(result) => result,
            Err(poisoned) => poisoned.into_inner(),
        };
        state = next_state;
        if timeout.timed_out() {
            break;
        }
    }
    let pane = state.pane.clone();
    if let Some(cancellation) = state.cancellation.take() {
        cancellation.store(true, Ordering::Release);
    }
    state.generation = state.generation.wrapping_add(1);
    state.completed = true;
    state.deadline = None;
    pane
}

fn cancel_pane_target_discovery() {
    if let Ok(mut state) = PANE_TARGET.lock() {
        if let Some(cancellation) = state.cancellation.take() {
            cancellation.store(true, Ordering::Release);
        }
        state.generation = state.generation.wrapping_add(1);
        state.completed = true;
        state.deadline = None;
        state.pane = None;
        PANE_TARGET_READY.notify_all();
    }
}

// Never redirect a completed dictation to another application just
// because it acquired focus while recognition was running.
fn target_matches(target: Option<&FrontmostTarget>, current: Option<&FrontmostTarget>) -> bool {
    let Some(current) = current.filter(|app| !is_self_target(app)) else {
        return false;
    };
    let Some(target) = target else { return false };
    if let Some(pid) = target.process_id {
        return current.process_id == Some(pid);
    }
    if let Some(bundle) = target.bundle_id.as_ref() {
        return current.bundle_id.as_ref() == Some(bundle);
    }
    target.name.is_some() && target.name == current.name
}

async fn prepare_insert(
    app: Option<&AppHandle>,
    target: Option<&FrontmostTarget>,
) -> (Option<String>, bool) {
    if let Some(app) = app {
        crate::capsule::set_capsule_visible(app, false, "pre-insert");
        crate::capsule::ensure_main_stays_background(app);
    }
    #[cfg(target_os = "windows")]
    tokio::time::sleep(Duration::from_millis(60)).await;
    let mut current = frontmost_target();
    if current.as_ref().is_none_or(is_self_target) {
        if let Some(target) = target.filter(|t| !is_self_target(t)) {
            let _ = activate_target(target);
            let start = Instant::now();
            loop {
                current = frontmost_target();
                if current.as_ref().is_some_and(|app| !is_self_target(app))
                    || start.elapsed() >= Duration::from_millis(380)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        }
    }
    let ready = !cfg!(target_os = "macos") || target_matches(target, current.as_ref());
    (current.and_then(|app| app.name), ready)
}

fn apply_app_cleanup(cfg: &mut crate::config::AppConfig, target: Option<&FrontmostTarget>) {
    let Some(target) = target else { return };
    let level = cfg
        .output
        .speech_tools
        .scene(target.bundle_id.as_deref(), target.name.as_deref(), None)
        .map(|s| &s.cleanup)
        .filter(|level| !level.is_empty())
        .or_else(|| {
            [target.bundle_id.as_ref(), target.name.as_ref()]
                .into_iter()
                .flatten()
                .find_map(|key| cfg.output.app_cleanup.get(key))
        })
        .cloned();
    if let Some(level) = level {
        let _ = cfg
            .output
            .set_cleanup_for_asr_provider(&cfg.asr.provider, &level);
    }
}

fn insertion_outcome_for_strategy(strategy: InsertStrategy, confirmed: bool) -> InsertionOutcome {
    match strategy {
        InsertStrategy::Paste | InsertStrategy::Ax | InsertStrategy::Type => {
            if confirmed {
                InsertionOutcome::Inserted
            } else {
                InsertionOutcome::Sent
            }
        }
        InsertStrategy::CopyOnly => InsertionOutcome::Copied,
        InsertStrategy::None => InsertionOutcome::Blocked,
    }
}

/// Capsule / overlay copy confirmation. Keep this short — the HUD is a pill.
fn copied_toast_notice() -> String {
    "已复制".into()
}

/// The paste verifiably did not reach the focused field, so the text was left
/// on the clipboard. Unlike a plain copy, the user has to act on this.
fn paste_not_landed_notice() -> String {
    "未能插入，已复制到剪贴板".into()
}

/// Notice for an insert that returned an outcome (not an error).
fn insert_outcome_notice(outcome: &lumen_inject::InsertOutcome) -> Option<String> {
    if outcome.strategy == InsertStrategy::None {
        Some("未插入文字，请检查输入框或剪贴板".into())
    } else if outcome.paste_not_landed {
        Some(paste_not_landed_notice())
    } else if outcome.strategy == InsertStrategy::CopyOnly {
        Some(copied_toast_notice())
    } else {
        None
    }
}

fn copy_only_fallback_notice(clipboard_copied: bool) -> String {
    #[cfg(target_os = "macos")]
    {
        if clipboard_copied {
            "已复制 · 请开启辅助功能后可自动插入".into()
        } else {
            "需要「辅助功能」权限才能插入到其他 App，并且复制到剪贴板也失败了。请先从历史记录复制结果，并到 系统设置 → 隐私与安全性 → 辅助功能 打开 Lumen（或 lumen-asr-desktop）后重试。"
                .into()
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        if clipboard_copied {
            copied_toast_notice()
        } else {
            "未能插入，也无法写入剪贴板。请从历史记录复制结果。".into()
        }
    }
}

fn insert_failure_notice(error: &str, copied: bool) -> String {
    let elevated = error.to_ascii_lowercase().contains("elevated");
    match (copied, elevated) {
        (true, true) => "已复制 · 目标窗口可能以管理员运行".into(),
        (true, false) => copied_toast_notice(),
        (false, true) => {
            "目标窗口拒绝输入（可能正在以管理员身份运行）。也无法写入剪贴板，请从历史记录复制结果。"
                .into()
        }
        (false, false) => "未能插入，也无法写入剪贴板。请从历史记录复制结果。".into(),
    }
}

fn capsule_notice_hold(outcome: &TranscribeOutcome) -> Duration {
    let copy_only = outcome
        .insert_notice
        .as_deref()
        .is_some_and(|notice| notice.starts_with("已复制"));
    if copy_only && outcome.fallback_reason.is_none() {
        Duration::from_secs(2)
    } else {
        Duration::from_secs(4)
    }
}

/// When cloud ASR is selected and a local engine is ready, do not wait out the
/// full HTTP timeout before giving the user text.
const CLOUD_ASR_HEDGE: Duration = Duration::from_secs(8);

fn cloud_asr_hedge_deadline(configured: Duration, local_ready: bool) -> Duration {
    if local_ready {
        configured.min(CLOUD_ASR_HEDGE)
    } else {
        configured
    }
}

fn cloud_asr_error_is_hedgeable(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    error.contains("timeout")
        || error.contains("timed out")
        || error.contains("error sending request")
        || error.contains("connection")
        || error.contains("connect error")
        || error.contains("dns error")
        || error.contains("network")
}

fn asr_engine_hedge_label(selected_provider: &str, local_engine: EngineKind) -> String {
    format!("{selected_provider}→{}", local_engine.as_str())
}

#[derive(Debug, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct AsrStatus {
    pub recording: bool,
    /// Local runtime engine when the selected provider runs on-device.
    pub engine: EngineKind,
    /// Settings provider id (local_sensevoice | local_qwen | openai_audio | …).
    pub provider: String,
    pub sensevoice: EngineStatus,
    pub qwen: EngineStatus,
    pub whisper: EngineStatus,
    pub active_ready: bool,
    /// Short label for UI (e.g. "OpenAI Audio · whisper-1").
    pub provider_label: String,
}

#[tauri::command]
pub fn list_audio_devices() -> Result<Vec<AudioDeviceInfo>, String> {
    lumen_asr::AudioCapture::list_devices().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_audio_device(state: State<'_, AppState>) -> Result<Option<String>, String> {
    state
        .config
        .lock()
        .map(|cfg| cfg.audio.device_name.clone())
        .map_err(|_| "config lock poisoned".to_string())
}

#[tauri::command]
pub fn set_audio_device(state: State<'_, AppState>, name: Option<String>) -> Result<(), String> {
    state.audio.set_device(name.clone());
    // Persist preferred device for onboarding + next launch.
    if let Ok(mut cfg) = state.config.lock() {
        cfg.audio.device_name = name.filter(|s| !s.is_empty());
        let _ = cfg.save();
    }
    Ok(())
}

fn ensure_audible_capture(rms: f32, peak: f32) -> Result<(), CaptureSignalIssue> {
    if !rms.is_finite() || !peak.is_finite() {
        Err(CaptureSignalIssue::InvalidSignal)
    } else if peak > ABSOLUTE_SILENCE_PEAK {
        Ok(())
    } else {
        Err(CaptureSignalIssue::AbsoluteSilence)
    }
}

fn record_capture_signal_issue(attempt: &mut DictationAttemptRecord, issue: CaptureSignalIssue) {
    let (kind, message) = match issue {
        CaptureSignalIssue::AbsoluteSilence => {
            (PipelineIssueKind::AbsoluteSilence, ABSOLUTE_SILENCE_ISSUE)
        }
        CaptureSignalIssue::InvalidSignal => {
            (PipelineIssueKind::InputUnavailable, INVALID_CAPTURE_ISSUE)
        }
    };
    attempt
        .pipeline_metrics
        .stage_issues
        .push(PipelineStageIssue {
            stage: PipelineStage::Capture,
            kind,
            message: message.into(),
        });
}

/// Providers that transcribe in the cloud (with a local fallback on network
/// failure).
const CLOUD_ASR_PROVIDERS: [&str; 5] = [
    "openai_audio",
    "custom",
    "volcengine",
    "minimax",
    "aliyun_qwen",
];
/// Providers with a preset endpoint but no client yet.
const PRESET_ONLY_ASR_PROVIDERS: [&str; 3] = ["soniox", "stepfun", "mimo"];

pub(crate) fn canonical_asr_provider(provider: &str) -> String {
    match provider.trim().to_ascii_lowercase().as_str() {
        "sensevoice" | "local_sensevoice" => "local_sensevoice".into(),
        "qwen" | "qwen3_asr" | "local_qwen" => "local_qwen".into(),
        "whisper" | "local_whisper" => "local_whisper".into(),
        other => other.into(),
    }
}

pub(crate) fn engine_kind_for_provider(provider: &str) -> Option<EngineKind> {
    match canonical_asr_provider(provider).as_str() {
        "local_sensevoice" => Some(EngineKind::SenseVoice),
        "local_qwen" => Some(EngineKind::Qwen),
        "local_whisper" => Some(EngineKind::Whisper),
        _ => None,
    }
}

#[tauri::command]
pub fn set_asr_engine(
    app: AppHandle,
    state: State<'_, AppState>,
    engine: String,
) -> Result<EngineKind, String> {
    let _ = &app;
    // Accept either local engine names or full provider ids from Settings.
    let provider_id = canonical_asr_provider(&engine);
    let kind = match provider_id.as_str() {
        "local_sensevoice" => EngineKind::SenseVoice,
        "local_qwen" => EngineKind::Qwen,
        "local_whisper" => EngineKind::Whisper,
        "openai_audio" | "custom" => EngineKind::SenseVoice,
        other if other.starts_with("local_") => {
            return Err(format!("unknown local engine: {engine}"));
        }
        other => {
            // Cloud / config_only providers: store in asr config; local engine unchanged.
            if let Ok(mut cfg) = state.config.lock() {
                if let Some(p) = crate::provider_presets::asr_preset_by_id(other) {
                    if !p.base_url.is_empty() {
                        cfg.asr.base_url = p.base_url;
                    }
                    if !p.default_model.is_empty() {
                        cfg.asr.model = p.default_model;
                    }
                    // Provider-scoped key slots: park the outgoing provider's
                    // key and load the incoming one (see AppConfig's helper).
                    cfg.switch_asr_provider(&p.id, crate::secret_store::platform_store());
                    let _ = cfg.save();
                } else {
                    cfg.switch_asr_provider(other, crate::secret_store::platform_store());
                    let _ = cfg.save();
                }
            }
            unload_qwen(&state);
            return Ok(state
                .engine
                .lock()
                .map(|g| *g)
                .unwrap_or(EngineKind::SenseVoice));
        }
    };
    *state
        .engine
        .lock()
        .map_err(|_| "engine lock poisoned".to_string())? = kind;
    if kind != EngineKind::Qwen {
        unload_qwen(&state);
    }
    if let Ok(mut cfg) = state.config.lock() {
        // Local engines take the same slot swap: parking the outgoing cloud
        // provider's key keeps it restorable when the user switches back.
        cfg.switch_asr_provider(&provider_id, crate::secret_store::platform_store());
        if provider_id == "openai_audio" {
            if cfg.asr.base_url.is_empty() {
                cfg.asr.base_url = "https://api.openai.com/v1".into();
            }
            if cfg.asr.model.is_empty() {
                cfg.asr.model = "gpt-transcribe".into();
            }
        }
        let _ = cfg.save();
    }
    Ok(kind)
}

pub(crate) fn unload_qwen(state: &AppState) {
    // sherpa-onnx Qwen3-ASR: dropping the cached recognizer releases the model;
    // the next request reloads it lazily. False just means nothing was loaded.
    // Every local engine replacement passes through here, so it also resets
    // the prewarm bookkeeping and any in-flight chunked worker.
    shutdown_chunked(state);
    if let Ok(engine) = state.qwen.lock() {
        engine.unload();
    }
    crate::asr_prewarm::invalidate();
}

#[tauri::command]
pub fn get_asr_status(state: State<'_, AppState>) -> Result<AsrStatus, String> {
    Ok(asr_status_from(&state))
}

pub fn asr_status_from(state: &AppState) -> AsrStatus {
    let engine = state
        .engine
        .lock()
        .map(|g| *g)
        .unwrap_or(EngineKind::SenseVoice);
    let asr_cfg = state
        .config
        .lock()
        .map(|c| c.asr.clone())
        .unwrap_or_default();
    let provider = if asr_cfg.provider.is_empty() {
        match engine {
            EngineKind::Qwen => "local_qwen".into(),
            EngineKind::Whisper => "local_whisper".into(),
            // The runtime engine slot only ever holds a local engine.
            _ => "local_sensevoice".into(),
        }
    } else {
        canonical_asr_provider(&asr_cfg.provider)
    };
    let mut sv = state
        .sensevoice
        .lock()
        .map(|engine| probe_status(EngineKind::SenseVoice, Some(&engine.model_dir())))
        .unwrap_or_else(|_| lumen_asr::sensevoice_status());
    let mut wh = state
        .whisper
        .lock()
        .map(|engine| probe_status(EngineKind::Whisper, Some(&engine.model_dir())))
        .unwrap_or_else(|_| lumen_asr::whisper_status());
    let mut qwen = state
        .qwen
        .lock()
        .map(|engine| probe_status(EngineKind::Qwen, Some(engine.model_dir())))
        .unwrap_or_else(|_| lumen_asr::qwen_status());
    sv.model_dir = crate::display_path(std::path::Path::new(&sv.model_dir));
    wh.model_dir = crate::display_path(std::path::Path::new(&wh.model_dir));
    qwen.model_dir = crate::display_path(std::path::Path::new(&qwen.model_dir));
    let active_ready = match provider.as_str() {
        "local_sensevoice" => sv.ready,
        "local_qwen" => qwen.ready,
        "local_whisper" => wh.ready,
        // The keyed cloud providers need their *own* key: keyed_cloud_key_ready
        // also refuses a key left in the field for the outgoing provider when
        // the keychain could not complete a provider switch.
        "openai_audio" | "volcengine" | "minimax" | "aliyun_qwen" => {
            asr_cfg.keyed_cloud_key_ready()
        }
        // A custom endpoint may be an auth-free gateway; a base_url alone is
        // enough to try.
        "custom" => !asr_cfg.api_key.is_empty() || !asr_cfg.base_url.is_empty(),
        // config_only: selectable but not runnable yet
        _ => false,
    };
    let provider_label = crate::provider_presets::asr_preset_by_id(&provider)
        .map(|p| {
            if provider.starts_with("local_") || asr_cfg.model.is_empty() {
                p.label
            } else {
                format!("{} · {}", p.label, asr_cfg.model)
            }
        })
        .unwrap_or_else(|| provider.clone());
    AsrStatus {
        recording: state.audio.is_recording(),
        engine,
        provider,
        sensevoice: sv,
        qwen,
        whisper: wh,
        active_ready,
        provider_label,
    }
}

#[tauri::command]
pub fn start_recording(
    app: AppHandle,
    state: State<'_, AppState>,
    instruction_only: Option<bool>,
) -> Result<(), String> {
    begin_capture(&state, Some(&app), instruction_only.unwrap_or(false))
}

pub(crate) fn ensure_active_asr_ready(
    provider: &str,
    provider_label: &str,
    ready: bool,
) -> Result<(), String> {
    if ready {
        return Ok(());
    }
    let guidance = match canonical_asr_provider(provider).as_str() {
        "local_qwen" => "请先在「设置 → 语音识别」下载或选择有效的 Qwen3-ASR（sherpa-onnx）模型。",
        "local_sensevoice" => "请先安装或选择有效的 SenseVoice 模型。",
        "local_whisper" => "请先选择有效的 Whisper 模型。",
        "openai_audio" | "custom" => "请先完成在线 ASR 的地址与凭据配置。",
        "volcengine" => "请先在「设置 → 语音识别」填写火山引擎的 Access Token（新版控制台填 APP Key；旧版控制台还需 App ID）。",
        "minimax" => "请先在「设置 → 语音识别」填写 MiniMax 的 API Key（platform.minimaxi.com 接口密钥）。",
        "aliyun_qwen" => "请先在「设置 → 语音识别」填写阿里云百炼（DashScope）API Key，并确认已开通 Qwen-Audio-4-ASR-Streaming。",
        _ => "当前 ASR 尚未接入可运行的识别客户端。",
    };
    Err(format!("{provider_label} 未就绪。{guidance}"))
}

/// Arm the configured VAD backend for the upcoming dictation recording.
///
/// Must run before `state.audio.start()`: silero mode attaches the silero VAD
/// (the model loads here, off the audio thread, on first use); rms / disabled
/// / model-unavailable all detach it so the capture callback does zero extra
/// work. Fail-open throughout — a silero problem logs and leaves the RMS path
/// in charge, recording is never affected.
fn configure_session_vad(state: &AppState) {
    let vad = state.config.lock().ok().map(|config| config.vad.clone());
    let Some(vad) = vad else { return };
    if !vad.enabled || vad.mode != "silero" {
        let _ = state.audio.set_silero_vad(None);
        return;
    }
    let Some(model_path) = resolve_silero_model_path(&vad) else {
        tracing::warn!("vad.mode=silero but the model is not installed; using rms this session");
        let _ = state.audio.set_silero_vad(None);
        kick_silero_model_download();
        return;
    };
    match state.audio.set_silero_vad(Some(&model_path)) {
        Ok(()) => tracing::info!(path = %model_path.display(), "silero vad armed"),
        Err(error) => {
            tracing::warn!(%error, "silero vad unavailable; using rms this session");
            let _ = state.audio.set_silero_vad(None);
        }
    }
}

/// Configured silero model path wins; empty config resolves the shared
/// lumen-models install. Returns `None` when no usable model file exists.
fn resolve_silero_model_path(vad: &VadConfig) -> Option<PathBuf> {
    let configured = vad.silero_model_path.trim();
    if !configured.is_empty() {
        let path = PathBuf::from(configured);
        return path.is_file().then_some(path);
    }
    lumen_asr::silero_vad_model_path(&lumen_asr::default_silero_vad_dir())
}

/// First silero session downloads the model in the background (~2 MB); the
/// current session runs RMS, the next one picks silero up. Runs at most once
/// per process.
fn kick_silero_model_download() {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(|| {
        let cancel = AtomicBool::new(false);
        match lumen_asr::download_silero_vad_package(
            &lumen_asr::lumen_models_dir(),
            &cancel,
            |p| tracing::debug!(phase = %p.phase, "silero vad model download"),
        ) {
            Ok(dir) => tracing::info!(dir = %dir.display(), "silero vad model installed"),
            Err(error) => tracing::warn!(%error, "silero vad model download failed"),
        }
    });
}

pub fn start_recording_inner(state: &AppState, app: Option<&AppHandle>) -> Result<(), String> {
    begin_capture(state, app, false)
}
fn begin_capture(
    state: &AppState,
    app: Option<&AppHandle>,
    instruction: bool,
) -> Result<(), String> {
    let mut ducking = state
        .dictation_ducking
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if state.audio.is_recording() {
        if instruction || INSTRUCTION_CAPTURE.load(Ordering::Acquire) {
            return Err("已有录音正在进行".into());
        }
        return Ok(());
    }
    // Readiness self-heal: a keyed cloud provider whose key is missing may
    // be a pending legacy-slot migration or an unanswered keychain prompt —
    // one bounded recovery attempt here (which also adopts a pending legacy
    // key) turns 未就绪 into a working start instead of blocking the gate.
    let mut status = asr_status_from(state);
    if !status.active_ready && cloud_asr_requires_key(&status.provider) {
        if !recover_asr_key_sync(state).trim().is_empty() {
            status = asr_status_from(state);
        }
    }
    ensure_active_asr_ready(
        &status.provider,
        &status.provider_label,
        status.active_ready,
    )?;
    let (target, pane_discovery) = remember_target_app();
    if let Ok(mut slot) = SELECTION.lock() {
        *slot = None;
    }
    let hint = target.as_ref().map(|target| TargetHint {
        app_name: target.name.clone(),
        bundle_id: target.bundle_id.clone(),
        ..TargetHint::default()
    });
    INSTRUCTION_CAPTURE.store(instruction, Ordering::Release);
    if !instruction {
        state.context.begin(hint);
    }
    configure_session_vad(state);
    maybe_start_realtime(state, app);
    maybe_start_chunked(state);
    let audio_config = state
        .config
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .audio
        .clone();
    let device = crate::input_device::effective_input_device(&audio_config, "dictation");
    let realtime = state.realtime.lock().is_some();
    let spool = realtime && state.config.lock().is_ok_and(|cfg| cfg.output.disk_capture);
    let guard = if audio_config.duck_output {
        match lumen_platform_macos::AudioDuckingGuard::acquire(audio_config.duck_volume) {
            Ok(guard) => Some(guard),
            Err(error) => {
                tracing::warn!(%error, "output ducking unavailable; continuing recording");
                None
            }
        }
    } else {
        None
    };
    state.audio.begin(device, spool).map_err(|error| {
        INSTRUCTION_CAPTURE.store(false, Ordering::Release);
        // Both workers are created before capture starts.
        abort_realtime(state);
        cancel_pane_target_discovery();
        state.context.clear_active();
        error.to_string()
    })?;
    if let Some(handle) = state.realtime.lock().as_ref() {
        handle.clock.capture_started();
    }
    *ducking = guard;
    let reserve = !instruction
        && state.config.lock().is_ok_and(|cfg| {
            cfg.output.selection_rewrite
                && cfg.inject.auto_insert
                && matches!(cfg.inject.mode.as_str(), "auto" | "paste")
        });
    if reserve && matches!(peek_ui_intent(), IntentSpec::Default) {
        let selection = target
            .as_ref()
            .and_then(|t| t.process_id)
            .and_then(lumen_platform_macos::SelectionTarget::capture);
        if let Ok(mut slot) = SELECTION.lock() {
            *slot = selection;
        }
    }
    crate::permissions_cmd::mark_microphone_capture_started();
    // Notify the capture arbiter that a dictation is now live (CaptureMode::
    // Dictation). Recording is already running here, so this is a state-only
    // signal — it never touches the audio/hotkey path. A meeting suspends the
    // dictation hotkey, so this normally can't collide; log if it ever does.
    if let Err(e) = state.capture.begin_dictation() {
        tracing::warn!(error = %e, "arbiter begin_dictation (meeting active?)");
    }
    drop(ducking);
    prewarm_dictation_asr(state);
    let pane_observation_enabled = state
        .config
        .lock()
        .map(|config| config.inject.auto_insert && config.learning.post_paste_capture)
        .unwrap_or(false);
    if !instruction && pane_observation_enabled {
        let reserved = state.edit_learning.reserve_target(target.as_ref());
        tracing::info!(
            target_bundle_id = ?target.as_ref().and_then(|value| value.bundle_id.as_deref()),
            reserved,
            "edit-learning target reservation attempted at recording start"
        );
        // Recording is already live while we synchronously lock the exact outer
        // surface; provider-specific probing then continues in the background.
        let pane_target = target.as_ref().and_then(|target| {
            crate::pane_observer::capture_pane_target(
                target,
                pane_discovery.deadline,
                pane_discovery.cancellation,
            )
        });
        // A generation guard discards any result that arrives after this
        // dictation has moved on.
        discover_pane_target(pane_target, pane_discovery.generation);
    } else {
        state
            .edit_learning
            .clear_pending("post_paste_capture_disabled");
        cancel_pane_target_discovery();
    }
    Ok(())
}

#[derive(Debug, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct TranscribeOutcome {
    pub text: String,
    pub asr_text: String,
    pub corrected_text: String,
    pub model_applied: bool,
    pub fallback_reason: Option<String>,
    pub asr_engine: String,
    pub corrector_engine: String,
    pub sample_rate: u32,
    pub num_samples: usize,
    pub duration_ms: u64,
    pub session: SessionRecord,
    /// True when the backend successfully anchored and started post-paste edit watch.
    pub watch_post_paste: bool,
    pub post_paste_seconds: u64,
    /// Human-readable insert fallback. Distinct from ASR failure and corrector fallback.
    pub insert_notice: Option<String>,
}

#[tauri::command]
pub async fn stop_and_transcribe(
    app: AppHandle,
    state: State<'_, AppState>,
    save: Option<bool>,
    instruction_only: Option<bool>,
) -> Result<TranscribeOutcome, String> {
    if instruction_only.unwrap_or(false) {
        return finish_capture(&state, false, Some(&app), true).await;
    }
    stop_and_transcribe_inner(&state, save.unwrap_or(true), Some(&app)).await
}

struct FrozenContextAttachment {
    corrector_projection: Option<CorrectorContextProjection>,
    late_archive: Option<ActiveContextCapture>,
}

fn schedule_late_context_archive(active: Option<ActiveContextCapture>, app: Option<&AppHandle>) {
    let (Some(active), Some(app)) = (active, app) else {
        return;
    };
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let state = app.state::<AppState>();
        if let Err(error) = active.archive(&state.store).await {
            tracing::warn!(error = %error, "late context archive failed");
        }
    });
}

async fn attach_frozen_context(
    state: &AppState,
    active: Option<&ActiveContextCapture>,
    attempt: &mut DictationAttemptRecord,
) -> FrozenContextAttachment {
    let Some(active) = active else {
        attempt
            .pipeline_inputs
            .stage_usages
            .push(ContextStageUsage {
                stage: PipelineStage::Asr,
                sources: vec!["captured_context".into()],
                captured: false,
                not_used_reason: Some("capture_session_missing".into()),
                ..ContextStageUsage::default()
            });
        return FrozenContextAttachment {
            corrector_projection: None,
            late_archive: None,
        };
    };

    match active.freeze(&state.store).await {
        Ok(frozen) => {
            let input_ref = frozen.input_ref;
            let captured = input_ref.source_presence_bitmap != 0;
            let should_archive = input_ref.source_status_summary == "partial";
            attempt.pipeline_inputs.context = Some(input_ref);
            match state.context.record_stage_usage(StageUsageInput {
                capture_id: Some(active.capture_id.0),
                attempt_id: attempt.id,
                stage: PipelineStage::Asr,
                sources: vec!["captured_context".into()],
                projection: None,
                captured,
                selected: false,
                consumed: false,
                sent: false,
                not_used_reason: Some("captured_context_not_projected_to_asr".into()),
            }) {
                Ok(usage) => attempt.pipeline_inputs.stage_usages.push(usage),
                Err(error) => tracing::warn!(error = %error, "failed to record ASR context usage"),
            }
            FrozenContextAttachment {
                corrector_projection: frozen.corrector_projection,
                late_archive: should_archive.then(|| active.clone()),
            }
        }
        Err(error) => {
            attempt
                .pipeline_metrics
                .stage_issues
                .push(PipelineStageIssue {
                    stage: PipelineStage::Capture,
                    kind: PipelineIssueKind::InputUnavailable,
                    message: error.clone(),
                });
            attempt
                .pipeline_inputs
                .stage_usages
                .push(ContextStageUsage {
                    stage: PipelineStage::Asr,
                    sources: vec!["captured_context".into()],
                    captured: false,
                    not_used_reason: Some("context_persistence_failed".into()),
                    ..ContextStageUsage::default()
                });
            tracing::warn!(error = %error, "failed to freeze context input");
            FrozenContextAttachment {
                corrector_projection: None,
                late_archive: None,
            }
        }
    }
}

pub async fn stop_and_transcribe_inner(
    state: &AppState,
    save: bool,
    app: Option<&AppHandle>,
) -> Result<TranscribeOutcome, String> {
    let instruction = INSTRUCTION_CAPTURE.load(Ordering::Acquire);
    finish_capture(state, save && !instruction, app, instruction).await
}

async fn finish_capture(
    state: &AppState,
    save: bool,
    app: Option<&AppHandle>,
    instruction_only: bool,
) -> Result<TranscribeOutcome, String> {
    let pipeline_started = Instant::now();
    let meter = state
        .realtime
        .lock()
        .as_ref()
        .and_then(|h| h.revision.as_ref())
        .map(|r| r.meter.clone())
        .unwrap_or_default();
    let log = state
        .realtime
        .lock()
        .as_ref()
        .and_then(|h| h.revision.as_ref())
        .map(|r| r.log.clone())
        .unwrap_or_default();
    meter.mark_stop();
    let clear_unconsumed_edit_target = || {
        state
            .edit_learning
            .clear_pending("dictation_ended_before_observed_insertion");
        cancel_pane_target_discovery();
    };
    let selection = SELECTION.lock().ok().and_then(|mut slot| slot.take());
    let active_context = state.context.take_active();
    let target = TARGET.lock().ok().and_then(|guard| guard.clone());
    let mut rec = SessionRecord::new();
    if let Some(active) = active_context.as_ref() {
        rec.id = active.session_id;
    }
    rec.focus = FocusInfo {
        app_name: target.as_ref().and_then(|value| value.name.clone()),
        bundle_id: target.as_ref().and_then(|value| value.bundle_id.clone()),
        window_title: None,
    };
    let engine_kind = *state.engine.lock().unwrap_or_else(|poisoned| {
        tracing::warn!("engine lock poisoned before capture stop; recovering snapshot");
        poisoned.into_inner()
    });
    let mut cfg = state
        .config
        .lock()
        .unwrap_or_else(|poisoned| {
            tracing::warn!("config lock poisoned before capture stop; recovering snapshot");
            poisoned.into_inner()
        })
        .clone();
    apply_app_cleanup(&mut cfg, target.as_ref());
    let asr_cfg = cfg.asr.clone();
    let asr_engine_str = if asr_cfg.provider.starts_with("local") {
        engine_kind.as_str().to_string()
    } else {
        asr_cfg.provider.clone()
    };
    let mut intent = take_session_intent();
    if instruction_only {
        cfg.inject.auto_insert = false;
        cfg.output.selection_rewrite = false;
        intent = IntentSpec::Raw;
    }
    let mut attempt = DictationAttemptRecord::new(rec.id);
    attempt.id = log.id;
    let persist_attempt =
        |state: &AppState, save: bool, rec: &SessionRecord, mut attempt: DictationAttemptRecord| {
            log.attach(&mut attempt);
            crate::pipeline_attempt::persist_attempt(state, save, rec, attempt)
        };
    attempt.pipeline_identity = build_pipeline_identity(
        state,
        &cfg,
        engine_kind,
        &asr_engine_str,
        "not_run",
        intent.clone(),
    );

    let capture_result = {
        let mut ducking = state
            .dictation_ducking
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let result = state.audio.finish();
        INSTRUCTION_CAPTURE.store(false, Ordering::Release);
        drop(ducking.take());
        state.capture.end_dictation();
        result
    };
    // Disconnect only the realtime tap. Its bridge drains queued samples,
    // then sends EOS while context sealing and preprocessing are running.
    // Keep the handle in state so early returns can still cancel the task.
    if capture_result.is_ok() && state.realtime.lock().is_some() {
        let _ = state.audio.set_live_tap(None);
    }
    let FrozenContextAttachment {
        corrector_projection: captured_context,
        late_archive: mut late_context_archive,
    } = attach_frozen_context(state, active_context.as_ref(), &mut attempt).await;
    let (mut capture, recorded_samples) = match capture_result {
        Ok(capture) => capture,
        Err(error) => {
            abort_realtime(state);
            let error = error.to_string();
            mark_attempt_failed(
                &mut attempt,
                PipelineStage::Capture,
                &error,
                pipeline_started,
            );
            rec.status = SessionStatus::Failed;
            rec.asr_engine = Some(engine_kind.as_str().into());
            schedule_late_context_archive(late_context_archive.take(), app);
            if let Err(persist_error) = persist_attempt(state, save, &rec, attempt) {
                tracing::warn!(error = %persist_error, "failed to persist capture stop failure");
            }
            clear_unconsumed_edit_target();
            return Err(error);
        }
    };

    // VAD: drop the silent tail so ASR does not scan dead air (300ms padding
    // kept so the last syllable is never clipped).
    if cfg.vad.enabled && cfg.vad.trim_trailing {
        let cut = lumen_asr::trim_trailing_silence(
            &capture.samples,
            capture.sample_rate,
            cfg.vad.end_threshold,
            Duration::from_millis(100),
            Duration::from_millis(300),
        );
        if cut < capture.samples.len() {
            tracing::info!(
                dropped_samples = capture.samples.len() - cut,
                "vad trimmed trailing silence"
            );
            capture.samples.truncate(cut);
        }
    }
    let num_samples = capture.samples.len();
    let sample_rate = capture.sample_rate;
    let duration_ms = if sample_rate > 0 {
        (num_samples as u64 * 1000) / sample_rate as u64
    } else {
        0
    };
    let (rms_cap, peak_cap) = session_debug::audio_stats(&capture.samples);
    tracing::info!(
        num_samples,
        sample_rate,
        duration_ms,
        rms = rms_cap,
        peak = peak_cap,
        "audio capture stopped"
    );

    attempt.pipeline_metrics.audio_duration_ms = duration_ms;

    if capture.samples.is_empty() {
        abort_realtime(state);
        record_capture_signal_issue(&mut attempt, CaptureSignalIssue::AbsoluteSilence);
        let error = "no audio captured (0 samples) — hold longer or check mic".to_string();
        mark_attempt_failed(
            &mut attempt,
            PipelineStage::Capture,
            &error,
            pipeline_started,
        );
        rec.status = SessionStatus::Failed;
        rec.asr_engine = Some(engine_kind.as_str().into());
        let discard = should_discard_short_silent_capture(&rec, &attempt);
        if !discard {
            if !instruction_only {
                write_attempt_debug(
                    &mut rec,
                    &attempt,
                    AttemptDebug {
                        target: target.as_ref(),
                        frontmost_before_insert: None,
                        sample_rate_capture: sample_rate,
                        num_samples_capture: num_samples,
                        samples_asr: &[],
                        rms: 0.0,
                        peak: 0.0,
                        notes: vec!["empty capture".into()],
                    },
                );
            }
            schedule_late_context_archive(late_context_archive.take(), app);
        }
        if let Err(persist_error) = persist_attempt(state, save, &rec, attempt) {
            tracing::warn!(error = %persist_error, "failed to persist capture failure");
        }
        clear_unconsumed_edit_target();
        return Err(error);
    }

    let preprocess_started = Instant::now();
    let samples_16k = if capture.sample_rate == 16_000 {
        std::mem::take(&mut capture.samples)
    } else {
        prepare_for_asr(&capture.samples, capture.sample_rate)
    };
    drop(capture);
    attempt.pipeline_metrics.preprocess_ms = elapsed_ms(preprocess_started);
    let (rms, peak) = session_debug::audio_stats(&samples_16k);
    if let Err(issue) = ensure_audible_capture(rms, peak) {
        abort_realtime(state);
        let error = issue.message();
        tracing::error!(peak, rms, ?issue, "audio capture rejected before ASR");
        record_capture_signal_issue(&mut attempt, issue);
        mark_attempt_failed(
            &mut attempt,
            PipelineStage::Capture,
            error,
            pipeline_started,
        );
        rec.status = SessionStatus::Failed;
        rec.asr_engine = Some(engine_kind.as_str().into());
        let discard = should_discard_short_silent_capture(&rec, &attempt);
        if !discard {
            if !instruction_only {
                write_attempt_debug(
                    &mut rec,
                    &attempt,
                    AttemptDebug {
                        target: target.as_ref(),
                        frontmost_before_insert: None,
                        sample_rate_capture: sample_rate,
                        num_samples_capture: num_samples,
                        samples_asr: &samples_16k,
                        rms,
                        peak,
                        notes: vec!["near-silent capture rejected before ASR".into()],
                    },
                );
            }
            schedule_late_context_archive(late_context_archive.take(), app);
        }
        if let Err(persist_error) = persist_attempt(state, save, &rec, attempt) {
            tracing::warn!(error = %persist_error, "failed to persist silent capture failure");
        }
        clear_unconsumed_edit_target();
        return Err(error.to_string());
    }

    schedule_late_context_archive(late_context_archive.take(), app);

    let asr_started = Instant::now();
    let mut revision = None;
    let (vocabulary, clock) = state
        .realtime
        .lock()
        .as_ref()
        .map(|handle| (handle.vocabulary.clone(), Some(handle.clock.clone())))
        .unwrap_or_default();
    let realtime_final =
        finish_realtime(state, &mut attempt, &mut revision, recorded_samples).await;
    let realtime_used = matches!(&realtime_final, Some(Ok(text)) if !text.trim().is_empty());
    let asr_run = if realtime_used {
        // Realtime produced the final transcript during speech; the batch
        // ASR round trip (and, for plain intents, the LLM correction pass)
        // is skipped entirely.
        let provider = canonical_asr_provider(&asr_cfg.provider);
        let label = format!("{provider}_realtime");
        let text = realtime_final
            .expect("realtime_used implies a final transcript")
            .expect("checked non-empty");
        // INV-1806: a no-speech stretch can make the recognizer write the
        // injected dictionary back out ("…嗯。Lumen、Tauri。"); contrast the
        // same audio without hot words and drop only unspoken terms.
        let text = guard_realtime_hotword_echo(
            state,
            text,
            &samples_16k,
            &crate::speech_tools::hints(&vocabulary),
        )
        .await;
        let mut result = AsrResult::new(text, AsrEngineId::Other);
        result.engine_label = label.clone();
        if let Some(runtime) = attempt.pipeline_metrics.asr_runtime.clone() {
            result.diagnostics = runtime;
        }
        AsrRun {
            result,
            engine_label: label,
        }
    } else {
        match run_asr(state, engine_kind, &asr_cfg, &samples_16k, &mut attempt).await {
            Ok(run) => run,
            Err(error) => {
                attempt.pipeline_metrics.asr_ms = elapsed_ms(asr_started);
                attempt.pipeline_metrics.set_asr_rtf();
                mark_attempt_failed(&mut attempt, PipelineStage::Asr, &error, pipeline_started);
                rec.status = SessionStatus::Failed;
                rec.asr_engine = Some(asr_engine_str.clone());
                if !instruction_only {
                    write_attempt_debug(
                        &mut rec,
                        &attempt,
                        AttemptDebug {
                            target: target.as_ref(),
                            frontmost_before_insert: None,
                            sample_rate_capture: sample_rate,
                            num_samples_capture: num_samples,
                            samples_asr: &samples_16k,
                            rms,
                            peak,
                            notes: vec!["ASR failed".into()],
                        },
                    );
                }
                if let Err(persist_error) = persist_attempt(state, save, &rec, attempt) {
                    tracing::warn!(error = %persist_error, "failed to persist ASR failure");
                }
                clear_unconsumed_edit_target();
                return Err(error);
            }
        }
    };
    let asr_engine_label = asr_run.engine_label;
    attempt.pipeline_identity.asr_engine = asr_engine_label.clone();
    let (asr_text, mut enhanced_text) =
        apply_asr_result(&mut attempt, &asr_run.result, asr_started);
    tracing::info!(
        attempt_id = %attempt.id,
        asr_chars = asr_text.chars().count(),
        engine = %asr_engine_label,
        "ASR result"
    );

    let requested_rewrite = cfg.output.selection_rewrite
        && matches!(intent, IntentSpec::Default)
        && rewrite_command(&asr_text);
    let rewrite = requested_rewrite
        .then(|| rewrite_instruction(&asr_text))
        .flatten();
    let ordinary = matches!(intent, IntentSpec::Default) && !requested_rewrite;
    let tools = cfg.output.speech_tools.clone();
    let snippet = ordinary.then(|| tools.expansion(&asr_text)).flatten();
    if ordinary && snippet.is_none() && realtime_used {
        if tools.local_review {
            let parts = clock
                .as_ref()
                .map(|c| c.take_segments())
                .unwrap_or_default();
            if let Some(plan) =
                crate::speech_tools::review(&enhanced_text, &vocabulary, &parts, samples_16k.len())
            {
                if let Some(engine) =
                    local_hedge_engine_kind(state).and_then(|k| local_asr_engine(state, k).ok())
                {
                    let start = Instant::now();
                    let req = AsrRequest::new(samples_16k[plan.range.clone()].to_vec(), 16_000);
                    let answer =
                        tokio::time::timeout(Duration::from_millis(800), engine.transcribe(req))
                            .await;
                    let update = answer
                        .ok()
                        .and_then(Result::ok)
                        .and_then(|r| plan.apply(&enhanced_text, &r.text));
                    if let Some(stream) = attempt
                        .pipeline_metrics
                        .timing
                        .as_mut()
                        .and_then(|t| t.stream.as_mut())
                    {
                        stream.local_review_ms = Some(elapsed_ms(start));
                        stream.local_review_applied = Some(update.is_some());
                    }
                    if let Some(updated) = update {
                        enhanced_text = updated;
                        attempt.asr_enhanced = Some(enhanced_text.clone());
                    }
                }
            }
        }
        // The privacy-filtered domain arrives after opening the audio socket.
        // Never reuse an application-only answer for a different site policy.
        let domain = captured_context
            .as_ref()
            .and_then(|c| c.browser.as_ref())
            .and_then(|b| b.domain.as_deref());
        if let Some(scene) = tools
            .scene(None, None, domain)
            .filter(|_| cfg.corrector.use_captured_context && !tools.scenes.is_empty())
        {
            if !scene.cleanup.is_empty() {
                let _ = cfg
                    .output
                    .set_cleanup_for_asr_provider(&cfg.asr.provider, &scene.cleanup);
            }
            if revision.is_some() {
                let scoped = crate::speech_tools::vocabulary(load_dictionary(state), Some(scene));
                revision = crate::incremental_revision::Revision::recorded(
                    cfg.clone(),
                    &intent,
                    Arc::new(scoped),
                    log.clone(),
                );
                if let Some(worker) = revision.as_mut() {
                    worker.meter = meter.clone();
                }
            }
        }
    }
    let correction = if instruction_only || snippet.is_some() {
        drop(revision);
        let text = snippet.unwrap_or_else(|| asr_text.clone());
        let engine = if instruction_only {
            "instruction"
        } else {
            "snippet"
        }
        .to_owned();
        attempt.corrected = Some(text.clone());
        attempt.pipeline_identity.corrector_engine = engine.clone();
        CorrectionStageOutput {
            text,
            engine,
            model_applied: false,
            fallback_reason: None,
        }
    } else if let Some(instruction) = rewrite {
        drop(revision);
        clear_unconsumed_edit_target();
        let selected = selection
            .as_ref()
            .and_then(|s| s.current_text())
            .filter(|_| {
                cfg.inject.auto_insert && matches!(cfg.inject.mode.as_str(), "auto" | "paste")
            });
        if let Some(source) = selected {
            let mut local = cfg.clone();
            local.output.custom_enabled = true;
            local.output.custom_instruction = instruction.to_owned();
            local.corrector.use_captured_context = false;
            let start = Instant::now();
            let run = crate::corrector_svc::run_identity(&local, IntentSpec::Default);
            let mut answer = meter
                .scope(crate::corrector_svc::run_correct_with_intent_and_context(
                    &local,
                    source,
                    &[],
                    IntentSpec::Default,
                    None,
                ))
                .await;
            if !answer.result.model_applied {
                answer.result.text.clone_from(&asr_text);
                answer.result.discarded_text = None;
            }
            attempt.pipeline_metrics.corrector_ms = elapsed_ms(start);
            crate::pipeline_attempt::record_correction(&mut attempt, &run, answer)
        } else {
            CorrectionStageOutput {
                text: asr_text.clone(),
                engine: "none".into(),
                model_applied: false,
                fallback_reason: None,
            }
        }
    } else if requested_rewrite {
        clear_unconsumed_edit_target();
        CorrectionStageOutput {
            text: asr_text.clone(),
            engine: "none".into(),
            model_applied: false,
            fallback_reason: None,
        }
    } else if let Some(mut worker) =
        revision.filter(|r| r.matches(&cfg, &intent) && !enhanced_text.trim().is_empty())
    {
        worker.bind_final(&cfg, &intent, captured_context.as_ref());
        let start = Instant::now();
        let answer = meter
            .scope(worker.finish_after(&cfg, &enhanced_text, pipeline_started.elapsed()))
            .await;
        attempt.pipeline_metrics.corrector_ms = elapsed_ms(start);
        let run = crate::corrector_svc::run_identity(&cfg, IntentSpec::Default);
        crate::pipeline_attempt::record_correction(&mut attempt, &run, answer)
    } else if realtime_used && matches!(intent, IntentSpec::Default | IntentSpec::Raw) {
        // Without opt-in incremental cleanup, realtime skips correction:
        // the streaming recognizer already emits punctuation/ITN and the
        // settings copy says so (「跳过 AI 修正」). Explicit polish or
        // translate requests still run the model: realtime replaces the ASR
        // stage, never an explicit user instruction.
        tracing::info!(attempt_id = %attempt.id, "corrector bypassed (realtime ASR + plain intent)");
        CorrectionStageOutput {
            text: enhanced_text.clone(),
            engine: "realtime".into(),
            model_applied: false,
            fallback_reason: None,
        }
    } else {
        tracing::info!(?intent, "running corrector with session intent");
        match meter
            .scope(run_corrector_stage(
                state,
                &cfg,
                &enhanced_text,
                intent.clone(),
                captured_context.as_ref(),
                &mut attempt,
            ))
            .await
        {
            Ok(correction) => correction,
            Err(error) => {
                clear_unconsumed_edit_target();
                return Err(error);
            }
        }
    };
    let timing = attempt
        .pipeline_metrics
        .timing
        .get_or_insert_with(Default::default);
    timing.ai = meter.snapshot();
    timing.text_ready_ms = Some(elapsed_ms(pipeline_started));
    let corrected_text = correction.text;
    let corrector_engine = correction.engine;
    let fallback_reason = correction.fallback_reason;
    if !correction.model_applied && matches!(intent, IntentSpec::Translate { .. }) {
        tracing::warn!(
            %corrector_engine,
            "translate intent but model not applied — output stays ASR language"
        );
    }

    let mut notes: Vec<String> = Vec::new();
    if asr_text.is_empty() || asr_text == "." {
        notes.push("empty/dot ASR".into());
    }
    if matches!(intent, IntentSpec::Translate { .. }) && !correction.model_applied {
        notes.push(translate_not_applied_note(
            &corrector_engine,
            fallback_reason.as_deref(),
        ));
    }

    // Last point an Esc cancel can win: after this the text may be pasted or
    // copied, so a cancelled session must stop here without any output.
    if !processing_cancel().commit_output() {
        abort_realtime(state);
        clear_unconsumed_edit_target();
        return Err(DICTATION_CANCELLED.into());
    }

    // Discovery started with recording. Join it before insertion so the
    // post-insert anchor itself is never delayed by provider probing.
    let mut pane_target = if !requested_rewrite
        && cfg.inject.auto_insert
        && !corrected_text.is_empty()
        && cfg.learning.post_paste_capture
    {
        take_discovered_pane_target()
    } else {
        state
            .edit_learning
            .clear_pending("observed_insertion_not_requested");
        cancel_pane_target_discovery();
        None
    };

    let mut insert_strategy = InsertStrategy::None;
    let mut did_insert = false;
    let mut observation_started = false;
    let mut insertion_outcome = InsertionOutcome::NotRequested;
    let mut insert_notice: Option<String> = None;
    let mut frontmost_before_insert = None;
    let insert_started = Instant::now();
    if requested_rewrite {
        let result = selection
            .filter(|_| correction.model_applied && !corrected_text.is_empty())
            .map(|s| s.replace_with_policy(&corrected_text, cfg.inject.preserve_clipboard));
        match result {
            Some(Ok(receipt)) => {
                insert_strategy = InsertStrategy::Paste;
                insertion_outcome =
                    insertion_outcome_for_strategy(insert_strategy, receipt.confirmed);
                did_insert = receipt.confirmed;
                if !did_insert {
                    insert_notice = Some("已发送改写，请检查选区".into());
                }
            }
            Some(Err(lumen_inject::InjectError::NotLanded(_))) => {
                insert_strategy = InsertStrategy::CopyOnly;
                insertion_outcome = InsertionOutcome::Copied;
                insert_notice = Some(paste_not_landed_notice());
            }
            _ => {
                insertion_outcome = InsertionOutcome::Blocked;
                insert_notice = Some("未替换，请检查选区和校对设置".into());
            }
        }
    } else if cfg.inject.auto_insert && !corrected_text.is_empty() {
        #[cfg(target_os = "windows")]
        let insert_available = true;
        #[cfg(target_os = "macos")]
        let insert_available = lumen_platform_macos::is_accessibility_trusted();
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let insert_available = false;
        if !insert_available {
            state
                .edit_learning
                .clear_pending("cross_app_insertion_unavailable");
            #[cfg(target_os = "macos")]
            tracing::error!(
                "Accessibility not granted; cannot inject into other apps. Open System Settings → Privacy & Security → Accessibility and enable this process"
            );
            #[cfg(not(target_os = "macos"))]
            tracing::info!("platform uses copy-only output; skipping cross-app injection");
            let clipboard_copied = match crate::inject_cmd::copy_only(&corrected_text).await {
                Ok(()) => {
                    insert_strategy = InsertStrategy::CopyOnly;
                    insertion_outcome = InsertionOutcome::Copied;
                    #[cfg(target_os = "macos")]
                    notes.push(
                        "accessibility denied — text copied to clipboard; enable Accessibility for insert"
                            .into(),
                    );
                    #[cfg(not(target_os = "macos"))]
                    notes.push("platform copy-only mode — text copied to clipboard".into());
                    tracing::info!("copied result to clipboard (no AX)");
                    true
                }
                Err(e) => {
                    insertion_outcome = InsertionOutcome::Failed;
                    notes.push(format!("clipboard copy failed: {e}"));
                    attempt
                        .pipeline_metrics
                        .stage_issues
                        .push(PipelineStageIssue {
                            stage: PipelineStage::Insert,
                            kind: PipelineIssueKind::ClipboardFailure,
                            message: e.to_string(),
                        });
                    false
                }
            };
            insert_notice = Some(copy_only_fallback_notice(clipboard_copied));
        } else {
            let focus = Instant::now();
            let (current, ready) = prepare_insert(app, target.as_ref()).await;
            timing.focus_ms = Some(elapsed_ms(focus));
            let delivery = Instant::now();
            frontmost_before_insert = current;
            let mut window = None;
            let insertion = if !ready {
                state
                    .edit_learning
                    .clear_pending("dictation_target_changed");
                notes.push("dictation target changed before insertion".into());
                crate::inject_cmd::copy_only(&corrected_text)
                    .await
                    .map(|_| lumen_inject::InsertOutcome {
                        strategy: InsertStrategy::CopyOnly,
                        confirmed: false,
                        restored_clipboard: false,
                        paste_not_landed: false,
                    })
            } else if cfg.learning.post_paste_capture {
                state
                    .edit_learning
                    .insert(
                        &cfg.inject,
                        rec.id,
                        attempt.id,
                        &corrected_text,
                        target.as_ref(),
                        pane_target.take(),
                    )
                    .await
                    .map(|outcome| {
                        window = outcome.window;
                        observation_started = outcome.observation_started;
                        outcome.insertion
                    })
            } else {
                crate::inject_cmd::insert_with_config(
                    &cfg.inject,
                    &corrected_text,
                    target.as_ref().and_then(|app| app.process_id),
                )
                .await
            };
            let done = Instant::now();
            timing.delivery_ms = Some(done.duration_since(delivery).as_secs_f64() * 1000.);
            if let Some((start, end)) = window {
                timing.before_inject_ms =
                    Some(start.saturating_duration_since(delivery).as_secs_f64() * 1000.);
                timing.inject_ms = Some(end.duration_since(start).as_secs_f64() * 1000.);
                timing.after_inject_ms =
                    Some(done.saturating_duration_since(end).as_secs_f64() * 1000.);
            } else if ready && !cfg.learning.post_paste_capture {
                timing.inject_ms = timing.delivery_ms;
            }
            match insertion {
                Ok(out) => {
                    insert_strategy = out.strategy;
                    insertion_outcome =
                        insertion_outcome_for_strategy(insert_strategy, out.confirmed);
                    did_insert = insertion_outcome == InsertionOutcome::Inserted;
                    insert_notice = if ready {
                        insert_outcome_notice(&out)
                    } else if target.is_none() {
                        Some("开始听写时未识别到输入目标，已复制到剪贴板".into())
                    } else if frontmost_before_insert.is_none() {
                        Some("无法确认当前输入目标，已复制到剪贴板".into())
                    } else {
                        Some("目标应用已切换，已复制到剪贴板".into())
                    };
                    if out.paste_not_landed || insert_strategy == InsertStrategy::None {
                        let message = if out.paste_not_landed {
                            "paste did not reach the target field; text left on clipboard"
                        } else {
                            "automatic insertion blocked by field or clipboard state"
                        };
                        notes.push(message.into());
                        attempt
                            .pipeline_metrics
                            .stage_issues
                            .push(PipelineStageIssue {
                                stage: PipelineStage::Insert,
                                kind: PipelineIssueKind::InjectionFailure,
                                message: message.into(),
                            });
                    }
                    tracing::info!(
                        ?insert_strategy,
                        observation_started,
                        frontmost = ?frontmost_app_name(),
                        "auto-insert done"
                    );
                }
                Err(e) => {
                    notes.push(format!("insert error: {e}"));
                    attempt
                        .pipeline_metrics
                        .stage_issues
                        .push(PipelineStageIssue {
                            stage: PipelineStage::Insert,
                            kind: PipelineIssueKind::InjectionFailure,
                            message: e.to_string(),
                        });
                    tracing::warn!(error = %e, "auto-insert failed");
                    match crate::inject_cmd::copy_only(&corrected_text).await {
                        Ok(()) => {
                            insert_strategy = InsertStrategy::CopyOnly;
                            insertion_outcome = InsertionOutcome::Copied;
                            insert_notice = Some(insert_failure_notice(&e, true));
                            tracing::info!("copied result to clipboard after insert failure");
                        }
                        Err(copy_err) => {
                            insertion_outcome = InsertionOutcome::Failed;
                            notes.push(format!("clipboard copy failed: {copy_err}"));
                            attempt
                                .pipeline_metrics
                                .stage_issues
                                .push(PipelineStageIssue {
                                    stage: PipelineStage::Insert,
                                    kind: PipelineIssueKind::ClipboardFailure,
                                    message: copy_err,
                                });
                            insert_notice = Some(insert_failure_notice(&e, false));
                        }
                    }
                }
            }
        }
    }
    attempt.pipeline_metrics.insert_ms = elapsed_ms(insert_started);
    attempt
        .pipeline_metrics
        .set_insertion_outcome(insertion_outcome);
    let watch_post_paste =
        (did_insert || insertion_outcome == InsertionOutcome::Sent) && observation_started;
    attempt.inserted = did_insert.then(|| corrected_text.clone());
    attempt.status = AttemptStatus::Completed;
    attempt.pipeline_metrics.total_ms = elapsed_ms(pipeline_started);

    rec.status = SessionStatus::Completed;
    rec.insert_strategy = insert_strategy;
    rec.asr_raw = Some(asr_text.clone());
    rec.corrected = Some(corrected_text.clone());
    rec.pasted = Some(corrected_text.clone());
    rec.asr_engine = Some(asr_engine_label.clone());
    rec.corrector_engine = Some(corrector_engine.clone());
    if !instruction_only {
        write_attempt_debug(
            &mut rec,
            &attempt,
            AttemptDebug {
                target: target.as_ref(),
                frontmost_before_insert,
                sample_rate_capture: sample_rate,
                num_samples_capture: num_samples,
                samples_asr: &samples_16k,
                rms,
                peak,
                notes,
            },
        );
    }
    persist_attempt(state, save, &rec, attempt)?;

    Ok(TranscribeOutcome {
        text: corrected_text.clone(),
        asr_text,
        corrected_text,
        model_applied: correction.model_applied,
        fallback_reason,
        asr_engine: asr_engine_label,
        corrector_engine,
        sample_rate,
        num_samples,
        duration_ms,
        session: rec,
        watch_post_paste,
        post_paste_seconds: cfg.learning.post_paste_seconds,
        insert_notice,
    })
}

/// Load session WAV as raw bytes for frontend playback (Blob URL).
#[tauri::command]
pub fn get_session_audio(state: State<'_, AppState>, id: String) -> Result<Vec<u8>, String> {
    let uuid = uuid::Uuid::parse_str(&id).map_err(|e| e.to_string())?;
    let rec = {
        let guard = state
            .store
            .lock()
            .map_err(|_| "store lock poisoned".to_string())?;
        let store = guard
            .as_ref()
            .ok_or_else(|| "database not available".to_string())?;
        store
            .get_session(uuid)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "session not found".to_string())?
    };
    let path = rec
        .audio_path
        .as_ref()
        .ok_or_else(|| "此会话没有保存音频".to_string())?;
    let p = std::path::Path::new(path);
    if !p.is_file() {
        return Err(format!("音频文件不存在: {path}"));
    }
    std::fs::read(p).map_err(|e| format!("read audio: {e}"))
}

#[derive(Debug, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct RetryOutcome {
    pub session: SessionRecord,
    pub asr_text: String,
    pub corrected_text: String,
    pub asr_engine: String,
    pub corrector_engine: String,
    pub model_applied: bool,
    pub fallback_reason: Option<String>,
}

/// Re-run ASR + corrector from saved session audio (no re-record, no auto-insert).
#[tauri::command]
pub async fn retry_session_transcription(
    state: State<'_, AppState>,
    id: String,
) -> Result<RetryOutcome, String> {
    let pipeline_started = Instant::now();
    let uuid = uuid::Uuid::parse_str(&id).map_err(|e| e.to_string())?;
    let mut rec = {
        let guard = state
            .store
            .lock()
            .map_err(|_| "store lock poisoned".to_string())?;
        let store = guard
            .as_ref()
            .ok_or_else(|| "database not available".to_string())?;
        store
            .get_session(uuid)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "session not found".to_string())?
    };
    let engine_kind = *state
        .engine
        .lock()
        .map_err(|_| "engine lock poisoned".to_string())?;
    let cfg = state
        .config
        .lock()
        .map_err(|_| "config lock poisoned".to_string())?
        .clone();
    let asr_engine_str = if cfg.asr.provider.starts_with("local") {
        engine_kind.as_str().to_string()
    } else {
        cfg.asr.provider.clone()
    };
    let mut attempt = DictationAttemptRecord::new(rec.id);
    attempt.pipeline_identity = build_pipeline_identity(
        &state,
        &cfg,
        engine_kind,
        &asr_engine_str,
        "not_run",
        IntentSpec::Default,
    );
    let prior_attempts = state
        .store
        .lock()
        .ok()
        .and_then(|guard| {
            guard
                .as_ref()
                .and_then(|store| store.list_dictation_attempts(rec.id, 100, None).ok())
        })
        .unwrap_or_default();
    let mut retry_context_projection = None;
    for prior in &prior_attempts {
        let Some(context_ref) = prior.pipeline_inputs.context.as_ref() else {
            continue;
        };
        let Some(usage) = prior.pipeline_inputs.stage_usages.iter().find(|usage| {
            usage.stage == PipelineStage::Corrector
                && usage.sent
                && usage.projection_path.is_some()
                && !usage
                    .sources
                    .iter()
                    .any(|source| source == "personal_dictionary")
        }) else {
            continue;
        };
        match state
            .context
            .load_stage_projection(Some(context_ref.capture_id), prior.id, usage)
        {
            Ok(projection) => {
                match serde_json::from_slice::<crate::context_capture::CorrectorContextProjection>(
                    &projection,
                ) {
                    Ok(projection) => {
                        attempt.pipeline_inputs.context = Some(context_ref.clone());
                        retry_context_projection = Some(projection);
                        break;
                    }
                    Err(error) => {
                        tracing::warn!(
                            prior_attempt_id = %prior.id,
                            error = %error,
                            "historical context projection could not be decoded"
                        );
                    }
                }
            }
            Err(error) => {
                tracing::warn!(
                    prior_attempt_id = %prior.id,
                    %error,
                    "historical context projection could not be opened"
                );
            }
        }
    }
    if attempt.pipeline_inputs.context.is_none() {
        attempt.pipeline_inputs.context = prior_attempts
            .iter()
            .find_map(|prior| prior.pipeline_inputs.context.clone());
    }
    attempt
        .pipeline_inputs
        .stage_usages
        .push(ContextStageUsage {
            stage: PipelineStage::Asr,
            sources: vec!["captured_context".into()],
            captured: attempt
                .pipeline_inputs
                .context
                .as_ref()
                .is_some_and(|input| input.source_presence_bitmap != 0),
            not_used_reason: Some("captured_context_not_projected_to_asr".into()),
            ..ContextStageUsage::default()
        });

    let preprocess_started = Instant::now();
    let path = match rec.audio_path.clone() {
        Some(path) => path,
        None => {
            let error = "此会话没有音频，无法重新转写".to_string();
            attempt.pipeline_metrics.preprocess_ms = elapsed_ms(preprocess_started);
            mark_attempt_failed(
                &mut attempt,
                PipelineStage::Preprocess,
                &error,
                pipeline_started,
            );
            if let Err(persist_error) = persist_attempt(&state, true, &rec, attempt) {
                tracing::warn!(error = %persist_error, "failed to persist retry failure");
            }
            return Err(error);
        }
    };
    let (samples, sample_rate) = match session_debug::read_wav_mono_f32(std::path::Path::new(&path))
    {
        Ok(audio) => audio,
        Err(error) => {
            attempt.pipeline_metrics.preprocess_ms = elapsed_ms(preprocess_started);
            mark_attempt_failed(
                &mut attempt,
                PipelineStage::Preprocess,
                &error,
                pipeline_started,
            );
            if let Err(persist_error) = persist_attempt(&state, true, &rec, attempt) {
                tracing::warn!(error = %persist_error, "failed to persist retry failure");
            }
            return Err(error);
        }
    };
    if samples.is_empty() {
        let error = "音频为空".to_string();
        attempt.pipeline_metrics.preprocess_ms = elapsed_ms(preprocess_started);
        mark_attempt_failed(
            &mut attempt,
            PipelineStage::Preprocess,
            &error,
            pipeline_started,
        );
        if let Err(persist_error) = persist_attempt(&state, true, &rec, attempt) {
            tracing::warn!(error = %persist_error, "failed to persist retry failure");
        }
        return Err(error);
    }

    let samples_16k = if sample_rate == 16_000 {
        samples
    } else {
        lumen_asr::resample_linear(&samples, sample_rate, 16_000)
    };
    attempt.pipeline_metrics.preprocess_ms = elapsed_ms(preprocess_started);
    attempt.pipeline_metrics.audio_duration_ms = (samples_16k.len() as u64 * 1_000) / 16_000;

    tracing::info!(
        %id,
        engine = engine_kind.as_str(),
        samples = samples_16k.len(),
        "retry transcription start"
    );

    let asr_started = Instant::now();
    let asr_run = match run_asr(&state, engine_kind, &cfg.asr, &samples_16k, &mut attempt).await {
        Ok(run) => run,
        Err(error) => {
            attempt.pipeline_metrics.asr_ms = elapsed_ms(asr_started);
            attempt.pipeline_metrics.set_asr_rtf();
            mark_attempt_failed(&mut attempt, PipelineStage::Asr, &error, pipeline_started);
            if let Err(persist_error) = persist_attempt(&state, true, &rec, attempt) {
                tracing::warn!(error = %persist_error, "failed to persist retry ASR failure");
            }
            return Err(error);
        }
    };
    let asr_engine_label = asr_run.engine_label;
    attempt.pipeline_identity.asr_engine = asr_engine_label.clone();
    let (asr_text, enhanced_text) = apply_asr_result(&mut attempt, &asr_run.result, asr_started);
    let correction = run_corrector_stage(
        &state,
        &cfg,
        &enhanced_text,
        IntentSpec::Default,
        retry_context_projection.as_ref(),
        &mut attempt,
    )
    .await?;
    let corrected_text = correction.text;
    let corrector_engine = correction.engine;
    let fallback_reason = correction.fallback_reason;
    attempt.status = AttemptStatus::Completed;
    attempt.pipeline_metrics.total_ms = elapsed_ms(pipeline_started);

    rec.asr_raw = Some(asr_text.clone());
    rec.corrected = Some(corrected_text.clone());
    rec.pasted = Some(corrected_text.clone());
    rec.asr_engine = Some(asr_engine_label.clone());
    rec.corrector_engine = Some(corrector_engine.clone());
    rec.status = SessionStatus::Completed;

    // The original debug text files remain immutable. The retry result is a
    // new attempt row rather than overwriting the first attempt's sidecars.
    persist_attempt(&state, true, &rec, attempt)?;

    // INV-1804 A3: the recording served its retry purpose — drop it so a
    // failed session's 7-day audio exemption ends the moment it succeeds.
    let retry_audio = rec.audio_path.clone().filter(|p| !p.trim().is_empty());
    if let Some(audio) = retry_audio.as_deref() {
        match std::fs::remove_file(audio) {
            Ok(()) => {
                rec.audio_path = None;
                let _ = state
                    .store
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                    .map(|store| store.save_session(&rec));
                tracing::info!(audio, "retry succeeded; failed-session audio deleted");
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                rec.audio_path = None;
            }
            Err(error) => tracing::warn!(%error, audio, "could not delete retry audio"),
        }
    }

    tracing::info!(
        %id,
        asr_chars = asr_text.chars().count(),
        corrected_chars = corrected_text.chars().count(),
        "retry transcription done"
    );
    Ok(RetryOutcome {
        session: rec,
        asr_text,
        corrected_text,
        asr_engine: asr_engine_label,
        corrector_engine,
        model_applied: correction.model_applied,
        fallback_reason,
    })
}

#[tauri::command]
pub fn cancel_recording(state: State<'_, AppState>) -> Result<(), String> {
    cancel_recording_inner(&state)
}

pub fn cancel_recording_inner(state: &AppState) -> Result<(), String> {
    if let Ok(mut slot) = SELECTION.lock() {
        *slot = None;
    }
    let mut ducking = state
        .dictation_ducking
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    INSTRUCTION_CAPTURE.store(false, Ordering::Release);
    state.context.clear_active();
    state
        .edit_learning
        .clear_pending("dictation_cancelled_before_insertion");
    cancel_pane_target_discovery();
    abort_realtime(state);
    if state.audio.is_recording() {
        state.audio.cancel();
    }
    drop(ducking.take());
    // Cancelled dictation still owns the arbiter — release it back to Idle.
    state.capture.end_dictation();
    Ok(())
}

/// Build the offline meeting-transcription ASR engine.
///
/// Meeting transcription is **diarization-first**: the audio is segmented into
/// speaker turns and each turn is transcribed independently, so speaker
/// attribution comes from the diarizer and does not depend on Paraformer's
/// word-level timestamps. Given that, SenseVoice is preferred for the final
/// transcript — it produces punctuation and handles multiple languages, so its
/// quality is higher, and it is the same model dictation already provisions
/// (shared via the cluster resolver). Post-ASR dictionary correction still runs
/// afterward. This is the meeting path only; dictation keeps its own configured
/// provider (SenseVoice/Whisper/Qwen/cloud).
///
/// Resolution:
/// 1. Use the already-provisioned SenseVoice engine (`state.sensevoice`), whose
///    model dir was resolved at startup via the shared cluster resolver (shared
///    root + legacy dirs incl. Shandianshuo). Preferred when ready.
/// 2. Legacy fallback: if SenseVoice is somehow unprovisioned but an offline
///    Paraformer model exists under `<lumen_models_dir>/paraformer/offline/`,
///    transcribe with [`ParaformerAsr`] rather than fail.
/// 3. Otherwise return an error — no usable meeting ASR model is installed.
///
/// The returned engine is `Send + Sync` (trait requirement), so it can be moved
/// into the background meeting-processing task.
pub(crate) fn build_meeting_asr_engine(state: &AppState) -> Result<Arc<dyn AsrEngine>, String> {
    // Preferred: the shared SenseVoice engine (punctuation + multilingual),
    // resolved at startup from the shared cluster root / legacy dirs.
    let sensevoice = state
        .sensevoice
        .lock()
        .map_err(|_| "asr lock poisoned".to_string())?
        .clone();
    if sensevoice_ready(&sensevoice.model_dir()) {
        tracing::info!(
            dir = %sensevoice.model_dir().display(),
            "meeting ASR engine: SenseVoice (punctuation + multilingual, shared with dictation)"
        );
        return Ok(Arc::new(sensevoice));
    }

    // Legacy fallback: SenseVoice not provisioned, but an offline Paraformer model
    // is installed under the shared convention `<root>/paraformer/offline/`. Kept
    // so meetings still transcribe rather than fail; no longer the preferred path.
    let paraformer_dir = lumen_models_dir().join("paraformer").join("offline");
    if paraformer_offline_ready(&paraformer_dir) {
        tracing::warn!(
            dir = %paraformer_dir.display(),
            "SenseVoice model not provisioned; meeting falls back to offline Paraformer"
        );
        return Ok(Arc::new(ParaformerAsr::new(paraformer_dir)));
    }

    Err(
        "meeting transcription needs a provisioned SenseVoice model, but none was found \
         (install SenseVoice or select an existing model dir)"
            .to_string(),
    )
}

struct AsrRun {
    result: AsrResult,
    engine_label: String,
}

async fn run_asr(
    state: &AppState,
    engine_kind: EngineKind,
    asr_cfg: &AsrServiceConfig,
    samples_16k: &[f32],
    attempt: &mut DictationAttemptRecord,
) -> Result<AsrRun, String> {
    let provider = canonical_asr_provider(&asr_cfg.provider);
    let provider = provider.as_str();

    if PRESET_ONLY_ASR_PROVIDERS.contains(&provider) {
        return Err(format!(
            "ASR「{provider}」仅预置了 endpoint，完整流式客户端尚未接入。请改用本地 SenseVoice 或 OpenAI Audio。"
        ));
    }

    if CLOUD_ASR_PROVIDERS.contains(&provider) {
        // Refresh the snapshot from the keychain when its key is missing (a
        // startup read may have timed out on the macOS access prompt).
        let mut asr_cfg = asr_cfg.clone();
        if cloud_asr_requires_key(provider) && !asr_cfg.keyed_cloud_key_ready() {
            let key = recover_asr_key_sync(state);
            if !key.is_empty() {
                asr_cfg.adopt_recovered_key(key);
            }
        }
        let outcome =
            run_cloud_asr_with_local_hedge(state, provider, &asr_cfg, samples_16k, attempt).await;
        // One extra cycle on the missing-key failure: the user may have just
        // answered the keychain prompt (or unlocked the keychain) while the
        // first attempt was failing — re-read once and try once more before
        // surfacing the error.
        if let Err(error) = outcome {
            if error == CLOUD_ASR_MISSING_KEY {
                let mut retry_cfg = asr_cfg;
                retry_cfg.api_key = recover_asr_key_sync(state);
                if !retry_cfg.api_key.trim().is_empty() {
                    return run_cloud_asr_with_local_hedge(
                        state,
                        provider,
                        &retry_cfg,
                        samples_16k,
                        attempt,
                    )
                    .await;
                }
            }
            return Err(error);
        }
        return outcome;
    }

    let selected_local_engine = engine_kind_for_provider(provider).unwrap_or(engine_kind);
    let result = run_local_asr(state, selected_local_engine, samples_16k.to_vec()).await?;
    Ok(AsrRun {
        result,
        engine_label: selected_local_engine.as_str().into(),
    })
}

/// Cloud providers whose endpoints always reject a request without a key.
/// `custom` is deliberately absent: a user-entered gateway may be auth-free.
fn cloud_asr_requires_key(provider: &str) -> bool {
    matches!(
        provider,
        "openai_audio" | "minimax" | "volcengine" | "aliyun_qwen"
    )
}

/// One bounded keychain retry (the store caps reads at 3 s) for the ASR key.
/// The in-memory config can predate a successful read: startup keychain
/// reads can time out on the macOS access prompt and leave the key empty for
/// the session. Fills the live config and returns the key when one appears;
/// empty when nothing was recovered (or the user deliberately cleared it).
pub(crate) fn recover_asr_key_sync(state: &AppState) -> String {
    // The keychain slot is scoped to the *current* provider; a stale key for
    // a provider the user switched away from must never fill the field.
    let provider = state
        .config
        .lock()
        .map(|cfg| cfg.asr.provider.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let slot = crate::secret_store::SecretSlot::AsrApiKey {
        provider: provider.into(),
    };
    let Some(store) = crate::secret_store::platform_store() else {
        return String::new();
    };
    let scoped = store
        .get(slot.clone())
        .ok()
        .flatten()
        .filter(|k| !k.trim().is_empty());
    if scoped.is_none() {
        // Pending pre-scoping migration (the startup read of the legacy item
        // timed out on its access prompt): finish it right here — the user
        // answering the prompt now unblocks the very request, no restart.
        if let Some(legacy) = state
            .config
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .adopt_legacy_key_if_pending(store)
        {
            return legacy;
        }
        return String::new();
    }
    let key = scoped.expect("non-empty scoped key");
    let mut cfg = state
        .config
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if cfg.set_secret_from_retry(slot.clone(), &key) {
        tracing::warn!(
            account = slot.account(),
            "cloud ASR key recovered from keychain after a failed startup read"
        );
        return key;
    }
    // The slot was not Unknown — typically the startup retry won the race and
    // filled it while we held a keyless snapshot. The live field is the
    // answer only when it may actually be sent to the current provider; a
    // key parked for the outgoing provider (degraded switch) must not be
    // handed back and re-labelled as the current provider's.
    if cfg.asr.keyed_cloud_key_ready() {
        cfg.asr.api_key.clone()
    } else {
        String::new()
    }
}

fn load_dictionary(state: &AppState) -> Vec<lumen_dictionary::DictionaryEntry> {
    state
        .store
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|store| store.list_dictionary().ok())
        .unwrap_or_default()
}

/// Personal-dictionary hotwords for a batch dictation request, using the same
/// scene-aware vocabulary as the live realtime path.
fn dictation_dictionary_hotwords(state: &AppState) -> Vec<String> {
    let target = TARGET.lock().ok().and_then(|guard| guard.clone());
    let cfg = state
        .config
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let scene = cfg.output.speech_tools.scene(
        target.as_ref().and_then(|t| t.bundle_id.as_deref()),
        target.as_ref().and_then(|t| t.name.as_deref()),
        None,
    );
    let vocabulary = crate::speech_tools::vocabulary(load_dictionary(state), scene);
    crate::speech_tools::hints(&vocabulary)
}

#[cfg(test)]
fn realtime_hotwords_from_entries(entries: &[lumen_dictionary::DictionaryEntry]) -> Vec<String> {
    crate::speech_tools::hints(&crate::speech_tools::vocabulary(entries.to_vec(), None))
}

/// Realtime dictation is active when the user enabled it, the selected
/// provider has a streaming engine, and its key is loaded.
pub(crate) fn realtime_active(asr_cfg: &AsrServiceConfig) -> bool {
    asr_cfg.realtime_enabled
        && crate::realtime_asr::provider_supports_realtime(&asr_cfg.provider)
        && asr_cfg.keyed_cloud_key_ready()
}

/// Open the realtime session for a recording and install the mic live tap.
/// Called before `state.audio.start()`; failure is logged and dictation
/// proceeds on the normal batch path (the run handle stays `None`).
fn maybe_start_realtime(state: &AppState, app: Option<&AppHandle>) {
    let mut asr_cfg = state
        .config
        .lock()
        .map(|cfg| cfg.asr.clone())
        .unwrap_or_default();
    // Keychain recovery runs BEFORE the readiness check: with a pending
    // access prompt the field is empty, and checking first would fall back
    // to batch without ever attempting recovery.
    if asr_cfg.realtime_enabled && asr_cfg.api_key.trim().is_empty() {
        let key = recover_asr_key_sync(state);
        if !key.is_empty() {
            asr_cfg.adopt_recovered_key(key);
        }
    }
    if !realtime_active(&asr_cfg) {
        let _ = state.audio.set_live_tap(None);
        return;
    }
    let provider = canonical_asr_provider(&asr_cfg.provider);
    let (tap, rx) = lumen_asr::live_tap();
    let _ = state.audio.set_live_tap(Some(tap));
    let target = TARGET.lock().ok().and_then(|guard| guard.clone());
    let cfg = state
        .config
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let scene = cfg.output.speech_tools.scene(
        target.as_ref().and_then(|t| t.bundle_id.as_deref()),
        target.as_ref().and_then(|t| t.name.as_deref()),
        None,
    );
    let vocabulary = Arc::new(crate::speech_tools::vocabulary(
        load_dictionary(state),
        scene,
    ));
    let hotwords = crate::speech_tools::hints(&vocabulary);
    if !hotwords.is_empty() {
        tracing::debug!(
            count = hotwords.len(),
            "realtime hotwords from personal dictionary"
        );
    }
    let two_pass = provider == "volcengine"
        && asr_cfg.volc_dictation_mode != crate::config::VolcDictationMode::Legacy;
    let revision = if two_pass && !INSTRUCTION_CAPTURE.load(Ordering::Acquire) {
        state
            .config
            .lock()
            .ok()
            .map(|cfg| cfg.clone())
            .and_then(|mut cfg| {
                apply_app_cleanup(&mut cfg, target.as_ref());
                let log = state
                    .context
                    .revision_log(cfg.corrector.use_captured_context);
                crate::incremental_revision::Revision::recorded(
                    cfg,
                    &peek_ui_intent(),
                    vocabulary.clone(),
                    log,
                )
            })
    } else {
        None
    };
    let config = crate::realtime_asr::RealtimeConfig {
        two_pass,
        preview_on_pause: asr_cfg.volc_dictation_mode == crate::config::VolcDictationMode::Adaptive,
        confirmed: revision.as_ref().map(|r| r.sender()),
        clock: None,
        boundaries: revision.as_ref().map(|r| r.boundary_sender()),
        provider: provider.clone(),
        api_key: asr_cfg.api_key.clone(),
        app_id: asr_cfg.volcengine_app_id.clone(),
        base_url: asr_cfg.base_url.clone(),
        language: asr_cfg.language.clone(),
        hotwords,
        model: if provider == "aliyun_qwen" {
            asr_cfg.model.clone()
        } else {
            String::new()
        },
        qwen_smooth_level: asr_cfg.qwen_smooth_level,
        qwen_smooth_prompt: asr_cfg.qwen_smooth_prompt.clone(),
    };
    // Live partial preview: the capsule shows the streaming text while the
    // key is still held. No AppHandle (e.g. headless paths) → no preview.
    let on_partial = app.map(|app| {
        let app = app.clone();
        std::sync::Arc::new(move |text: &str| {
            emit_dictation(
                &app,
                DictationUiEvent::Partial {
                    text: text.to_string(),
                },
            );
        }) as std::sync::Arc<dyn Fn(&str) + Send + Sync>
    });
    let mut handle = crate::realtime_asr::spawn_realtime_run(config, rx, on_partial);
    handle.vocabulary = vocabulary;
    handle.revision = revision;
    tracing::info!(provider, "realtime dictation session starting");
    *state.realtime.lock() = Some(handle);
}

/// Abort any live realtime run without waiting for its transcript: used on
/// every non-finishing exit (capture failure, silent audio, cancel) so no
/// stale handle is left for a later stop to wait on.
pub(crate) fn abort_realtime(state: &AppState) {
    if let Some(handle) = state.realtime.lock().take() {
        tracing::info!(
            provider = handle.provider,
            "aborting realtime dictation run"
        );
        drop(handle); // dropping `end` breaks the pump; the task winds down
    }
    shutdown_chunked(state);
    let _ = state.audio.set_live_tap(None);
}

/// INV-1807: local batch engines segment long dictations at pauses and
/// transcribe finished stretches in the background while the user keeps
/// talking; stop only pays for the tail. Mutually exclusive with realtime
/// (cloud streaming) — one provider is either local batch or realtime, and
/// realtime owns the live tap for its recording, so this is a no-op then.
fn maybe_start_chunked(state: &AppState) {
    if state.realtime.lock().is_some() {
        return; // realtime owns the live tap for this recording
    }
    let (provider, engine_kind) = {
        let cfg = state.config.lock().unwrap_or_else(|e| e.into_inner());
        let engine = *state.engine.lock().unwrap_or_else(|e| e.into_inner());
        (cfg.asr.provider.clone(), engine)
    };
    let Some(kind) = dictation_local_engine_kind(&provider, engine_kind) else {
        return;
    };
    // `local_asr_engine` serves every non-Qwen/Whisper kind from SenseVoice.
    let kind = match kind {
        EngineKind::Whisper | EngineKind::Qwen => kind,
        _ => EngineKind::SenseVoice,
    };
    let engine = match local_asr_engine(state, kind) {
        Ok(engine) => engine,
        Err(error) => {
            tracing::debug!(%error, "skipping chunked transcription (no engine)");
            return;
        }
    };
    let (tap, rx) = lumen_asr::live_tap();
    let _ = state.audio.set_live_tap(Some(tap));
    *state.chunked.lock() = Some(crate::chunked_asr::spawn_chunked_worker(
        kind,
        engine,
        rx,
        lumen_asr::SegmentPlannerConfig::default(),
    ));
    tracing::info!(engine = kind.as_str(), "chunked dictation session starting");
}

/// Stop and drop any active chunked worker without waiting for its text
/// (cancel, engine switch, non-finishing exits). Dropping the worker sets
/// its stop flag; the loop exits after any in-flight engine call and logs
/// whatever it had transcribed.
pub(crate) fn shutdown_chunked(state: &AppState) {
    if let Some(worker) = state.chunked.lock().take() {
        tracing::info!("chunked dictation session stopped");
        drop(worker);
    }
}

/// Finish the realtime run at stop, if one is active. Returns the final
/// transcript on success; a failed/empty realtime run falls back to the
/// batch pipeline (the captured samples are still available).
async fn finish_realtime(
    state: &AppState,
    attempt: &mut DictationAttemptRecord,
    revision: &mut Option<crate::incremental_revision::Revision>,
    recorded_samples: usize,
) -> Option<Result<String, String>> {
    let mut handle = state.realtime.lock().take()?;
    let clock = handle.clock.clone();
    let started_revision = handle.revision.take();
    let two_pass = handle.two_pass;
    let started = Instant::now();
    let provider = handle.provider.clone();
    let partial = handle.partial.lock().clone();
    let outcome = match tokio::time::timeout(Duration::from_secs(15), handle.finish()).await {
        Ok(Ok(result)) if two_pass => result.and_then(|out| out.verify_capture(recorded_samples)),
        Ok(Ok(result)) => result,
        Ok(Err(_)) => Err("realtime task ended without a result".into()),
        Err(_) => Err("realtime ASR timed out".into()),
    };
    let elapsed = elapsed_ms(started);
    let mut stream = clock.snapshot();
    stream.recorded_samples = Some(recorded_samples as u64);
    stream.finish_ms = Some(elapsed);
    stream.batch_fallback = !matches!(&outcome, Ok(out) if !out.text.trim().is_empty());
    attempt
        .pipeline_metrics
        .timing
        .get_or_insert_with(Default::default)
        .stream = Some(stream);
    attempt.pipeline_metrics.asr_ms = elapsed;
    attempt.pipeline_metrics.asr_rtf = None;
    let mut runtime = lumen_asr::AsrRuntimeDiagnostics::default();
    runtime.model = Some(if two_pass {
        "volc.seedasr.sauc.duration".into()
    } else {
        format!("{provider}_realtime")
    });
    attempt.pipeline_metrics.asr_runtime = Some(runtime);
    match outcome {
        Ok(out) if !out.text.trim().is_empty() => {
            tracing::info!(
                provider,
                partial_chars = partial.chars().count(),
                chars = out.text.chars().count(),
                finish_ms = elapsed,
                "realtime dictation final transcript"
            );
            *revision = started_revision;
            Some(Ok(out.text))
        }
        Ok(_) => {
            tracing::warn!(
                provider,
                "realtime dictation returned no transcript; falling back to batch"
            );
            Some(Err("realtime transcript was empty".into()))
        }
        Err(error) => {
            tracing::warn!(provider, %error, "realtime dictation failed; falling back to batch");
            attempt
                .pipeline_metrics
                .stage_issues
                .push(PipelineStageIssue {
                    stage: PipelineStage::Asr,
                    kind: PipelineIssueKind::Fallback,
                    message: format!("realtime failed ({error}); used batch ASR"),
                });
            Some(Err(error))
        }
    }
}

/// INV-1806: clean a hot-word echo out of a realtime transcript. The same
/// audio is transcribed once more by a local engine **without** any
/// dictionary injected, and only terms the contrast pass does not contain
/// are removed — a term the user really said (sentence-final included)
/// survives. Fails open: no dictionary, no detection, no local engine, or
/// a contrast error all return the text unchanged.
async fn guard_realtime_hotword_echo(
    state: &AppState,
    text: String,
    samples_16k: &[f32],
    hotwords: &[String],
) -> String {
    if hotwords.is_empty() || text.trim().is_empty() {
        return text;
    }
    let Some(run) = lumen_dictionary::detect_term_echo(&text, hotwords) else {
        return text;
    };
    let (provider_cfg, engine_kind) = {
        let cfg = state.config.lock().unwrap_or_else(|e| e.into_inner());
        let engine = *state.engine.lock().unwrap_or_else(|e| e.into_inner());
        (cfg.asr.provider.clone(), engine)
    };
    let Some(kind) = dictation_local_engine_kind(&provider_cfg, engine_kind) else {
        tracing::debug!("echo detected but no local engine for a contrast pass; keeping text");
        return text;
    };
    let engine = match local_asr_engine(state, kind) {
        Ok(engine) => engine,
        Err(error) => {
            tracing::debug!(%error, "echo contrast engine unavailable; keeping text");
            return text;
        }
    };
    let contrast = match engine
        .transcribe(AsrRequest::new(samples_16k.to_vec(), 16_000))
        .await
    {
        Ok(result) => result.text,
        Err(error) => {
            tracing::warn!(%error, "echo contrast transcription failed; keeping text");
            return text;
        }
    };
    let cleaned = realtime_echo_clean(&text, &run, &contrast);
    if !cleaned.removed.is_empty() {
        tracing::info!(
            removed = ?cleaned.removed,
            kept = ?cleaned.kept,
            "removed hot-word echo from realtime transcript"
        );
    }
    cleaned.text
}

/// Pure seam of [`guard_realtime_hotword_echo`]: detection has already
/// fired; apply the contrast decision. Separate so tests cover the exact
/// pipeline the guard runs without an engine.
pub(crate) fn realtime_echo_clean(
    text: &str,
    run: &lumen_dictionary::EchoRun,
    contrast: &str,
) -> lumen_dictionary::EchoCleaned {
    lumen_dictionary::clean_with_contrast(text, run, contrast)
}

/// Surfaced (and matched for the one extra retry cycle in `run_asr`) when a
/// keyed cloud provider would be asked to transcribe without a key.
const CLOUD_ASR_MISSING_KEY: &str = "在线 ASR 的 API Key 未加载（钥匙串读取超时或未配置）。若 macOS 弹出钥匙串访问确认，请选择「始终允许」；或在「设置 → 语音识别」重新保存 API Key。";

async fn run_cloud_asr_with_local_hedge(
    state: &AppState,
    provider: &str,
    asr_cfg: &AsrServiceConfig,
    samples_16k: &[f32],
    attempt: &mut DictationAttemptRecord,
) -> Result<AsrRun, String> {
    // A provider that needs a key and still has none fails here with an
    // actionable message — sending the request anyway just gets a confusing
    // provider-side 401 ("You didn't provide an API key").
    if cloud_asr_requires_key(provider) && !asr_cfg.keyed_cloud_key_ready() {
        return Err(CLOUD_ASR_MISSING_KEY.into());
    }
    let local_kind = local_hedge_engine_kind(state);
    let configured = Duration::from_secs(asr_cfg.timeout_secs.max(30));
    let deadline = cloud_asr_hedge_deadline(configured, local_kind.is_some());
    let hotwords = dictation_dictionary_hotwords(state);
    let cloud_outcome =
        transcribe_cloud_asr(provider, asr_cfg, samples_16k, deadline, &hotwords).await;
    match cloud_outcome {
        Ok(result) => Ok(AsrRun {
            result,
            engine_label: provider.to_owned(),
        }),
        Err(error) => {
            let Some(local_kind) = local_kind.filter(|_| cloud_asr_error_is_hedgeable(&error))
            else {
                return Err(if error == "timeout" {
                    "在线 ASR 超时".into()
                } else {
                    error
                });
            };
            tracing::warn!(
                %provider,
                hedge = %local_kind.as_str(),
                error = %error,
                "cloud ASR timed out or dropped; falling back to local engine"
            );
            match run_local_asr(state, local_kind, samples_16k.to_vec()).await {
                Ok(result) => {
                    attempt
                        .pipeline_metrics
                        .stage_issues
                        .push(PipelineStageIssue {
                            stage: PipelineStage::Asr,
                            kind: PipelineIssueKind::Fallback,
                            message: format!("{provider} timeout; used {}", local_kind.as_str()),
                        });
                    Ok(AsrRun {
                        result,
                        engine_label: asr_engine_hedge_label(provider, local_kind),
                    })
                }
                Err(local_error) => Err(format!(
                    "在线 ASR 超时，本地 {} 也失败：{local_error}",
                    local_kind.as_str()
                )),
            }
        }
    }
}

fn local_hedge_engine_kind(state: &AppState) -> Option<EngineKind> {
    if let Ok(engine) = state.sensevoice.lock() {
        if sensevoice_ready(&engine.model_dir()) {
            return Some(EngineKind::SenseVoice);
        }
    }
    if let Ok(engine) = state.whisper.lock() {
        if whisper_ready(&engine.model_dir()) {
            return Some(EngineKind::Whisper);
        }
    }
    None
}

// WAV contains a 44-byte header and two bytes per mono sample. Balance
// requests and prefer a quiet 200 ms window close to the intended split.
fn recording_ranges(samples: &[f32], max_samples: usize) -> Vec<std::ops::Range<usize>> {
    let mut ranges = Vec::new();
    let mut start = 0;
    while samples.len() - start > max_samples {
        let remaining = samples.len() - start;
        let target = start + remaining / remaining.div_ceil(max_samples);
        let radius = (max_samples / 8).min(8 * 16_000);
        let left = target - radius;
        let right = (target + radius).min(start + max_samples);
        let cut = samples[left..right]
            .chunks_exact(3200)
            .enumerate()
            .map(|(i, frame)| {
                let center = left + i * 3200 + 1600;
                let energy = frame.iter().map(|x| x * x).sum::<f32>();
                (energy, center)
            })
            .min_by(|(a, x), (b, y)| {
                a.total_cmp(b)
                    .then_with(|| x.abs_diff(target).cmp(&y.abs_diff(target)))
            })
            .map_or(target, |(_, center)| center);
        ranges.push(start..cut);
        start = cut;
    }
    ranges.push(start..samples.len());
    ranges
}

async fn transcribe_cloud_asr(
    provider: &str,
    asr_cfg: &AsrServiceConfig,
    samples: &[f32],
    deadline: Duration,
    hotwords: &[String],
) -> Result<AsrResult, String> {
    let engine = build_cloud_asr_engine(provider, asr_cfg, hotwords)?;
    transcribe_recording(provider, engine, samples, deadline).await
}

async fn transcribe_recording(
    provider: &str,
    engine: Arc<dyn AsrEngine>,
    samples: &[f32],
    deadline: Duration,
) -> Result<AsrResult, String> {
    let request = |audio: &[f32]| {
        let req = AsrRequest::new(audio.to_vec(), 16_000);
        let engine = engine.clone();
        async move {
            tokio::time::timeout(deadline, engine.transcribe(req))
                .await
                .map_err(|_| "timeout".to_owned())?
                .map_err(|e| e.to_string())
        }
    };
    let limit = engine
        .max_audio_bytes()
        .unwrap_or(usize::MAX)
        .saturating_sub(44)
        / 2;
    if provider != "volcengine" || samples.len() <= limit || limit == 0 {
        return request(samples).await;
    }
    // Never return a successful prefix if any later request fails.
    let ranges = recording_ranges(samples, limit);
    let mut combined = AsrResult::new(String::new(), AsrEngineId::Other);
    combined.engine_label = provider.to_owned();
    for range in ranges {
        let audio = &samples[range];
        if audio.iter().all(|x| *x == 0.0) {
            continue;
        }
        let part = request(audio).await?;
        let text = part.text.trim();
        if text.is_empty() {
            return Err("长录音分段识别未返回文本".into());
        }
        if !combined.text.is_empty() {
            combined.text.push(' ');
        }
        combined.text.push_str(text);
        combined.diagnostics = part.diagnostics;
    }
    if combined.text.is_empty() {
        return Err("录音未检测到语音".into());
    }
    Ok(combined)
}

/// OpenAI diarize models are whole-file, multi-speaker transcribers. Every
/// engine this app builds sends short single-speaker audio — one dictation
/// utterance, or one diarized ≤20 s meeting turn — so a model whose name
/// contains "diarize" would switch the shared engine to
/// `response_format=diarized_json` and only lose punctuation, prefix "A:" to
/// the text, and slow the request down. Substitute the recommended plain
/// model instead (2026-10 replay evaluation). Applied only to the curated
/// `openai_audio` preset: a `custom` endpoint's model names are the user's
/// contract with that vendor and pass through untouched.
fn openai_diarize_model_override(model: &str) -> Option<String> {
    if model.contains("diarize") {
        Some("gpt-transcribe".into())
    } else {
        None
    }
}

/// Build the online ASR engine for a wired cloud provider, honoring the
/// per-provider endpoint/model defaults plus the shared language hint and
/// timeout. Shared by dictation and the cloud meeting-transcription mode.
pub(crate) fn build_cloud_asr_engine(
    provider: &str,
    asr_cfg: &AsrServiceConfig,
    hotwords: &[String],
) -> Result<Arc<dyn AsrEngine>, String> {
    let timeout = Duration::from_secs(asr_cfg.timeout_secs.max(30));
    match provider {
        "volcengine" => {
            use crate::volcengine_asr::{VolcengineAsr, VolcengineAsrConfig, DEFAULT_FLASH_URL};
            let eng = VolcengineAsr::new(VolcengineAsrConfig {
                base_url: if asr_cfg.base_url.trim().is_empty() {
                    DEFAULT_FLASH_URL.into()
                } else {
                    asr_cfg.base_url.clone()
                },
                app_id: asr_cfg.volcengine_app_id.clone(),
                access_token: asr_cfg.api_key.clone(),
                timeout,
                ..VolcengineAsrConfig::default()
            })
            .map_err(|e| e.to_string())?;
            Ok(Arc::new(eng))
        }
        "minimax" => {
            use crate::minimax_asr::{MinimaxAsr, MinimaxAsrConfig, DEFAULT_SPEECH_TO_TEXT_URL};
            let eng = MinimaxAsr::new(MinimaxAsrConfig {
                base_url: if asr_cfg.base_url.trim().is_empty() {
                    DEFAULT_SPEECH_TO_TEXT_URL.into()
                } else {
                    asr_cfg.base_url.clone()
                },
                api_key: asr_cfg.api_key.clone(),
                model: asr_cfg.model.clone(),
                language: asr_cfg.language.clone(),
                timeout,
                ..MinimaxAsrConfig::default()
            })
            .map_err(|e| e.to_string())?;
            Ok(Arc::new(eng))
        }
        "aliyun_qwen" => {
            use crate::aliyun_qwen_asr::{AliyunQwenAsr, AliyunQwenAsrConfig};
            let eng = AliyunQwenAsr::new(AliyunQwenAsrConfig {
                base_url: if asr_cfg.base_url.trim().is_empty() {
                    crate::realtime_asr::QWEN_DEFAULT_ENDPOINT.into()
                } else {
                    asr_cfg.base_url.clone()
                },
                api_key: asr_cfg.api_key.clone(),
                model: asr_cfg.model.clone(),
                language: asr_cfg.language.clone(),
                timeout,
                smooth_level: asr_cfg.qwen_smooth_level,
                smooth_prompt: asr_cfg.qwen_smooth_prompt.clone(),
                hotwords: hotwords.to_vec(),
            })
            .map_err(|e| e.to_string())?;
            Ok(Arc::new(eng))
        }
        "openai_audio" | "custom" => {
            let model = if provider == "openai_audio" {
                match openai_diarize_model_override(&asr_cfg.model) {
                    Some(model) => {
                        tracing::warn!(
                            from = %asr_cfg.model,
                            to = %model,
                            "openai_audio: diarize model replaced with the plain short-audio model"
                        );
                        model
                    }
                    None if asr_cfg.model.trim().is_empty() => "gpt-transcribe".into(),
                    None => asr_cfg.model.clone(),
                }
            } else if asr_cfg.model.trim().is_empty() {
                "gpt-transcribe".into()
            } else {
                asr_cfg.model.clone()
            };
            let eng = OpenAiAudioAsr::new(OpenAiAudioConfig {
                base_url: if asr_cfg.base_url.trim().is_empty() {
                    "https://api.openai.com/v1".into()
                } else {
                    asr_cfg.base_url.clone()
                },
                api_key: asr_cfg.api_key.clone(),
                model,
                timeout,
                language: if asr_cfg.language.trim().is_empty() {
                    None
                } else {
                    Some(asr_cfg.language.clone())
                },
                // Keep the shared engine's defaults for the new knobs
                // (8 MiB request cap, "openai_audio" transcript label).
                ..OpenAiAudioConfig::default()
            })
            .map_err(|e| e.to_string())?;
            Ok(Arc::new(eng))
        }
        other => Err(format!(
            "在线 ASR「{other}」仅预置了 endpoint，完整客户端尚未接入。"
        )),
    }
}

/// The current local engine instance for `engine_kind`. Clones share the
/// loaded recognizer, so the prewarm and the real transcription use the same
/// model.
fn local_asr_engine(
    state: &AppState,
    engine_kind: EngineKind,
) -> Result<Arc<dyn AsrEngine>, String> {
    fn poisoned<T>(_: T) -> String {
        "asr lock poisoned".to_string()
    }
    Ok(match engine_kind {
        EngineKind::Whisper => Arc::new(state.whisper.lock().map_err(poisoned)?.clone()),
        EngineKind::Qwen => Arc::new(state.qwen.lock().map_err(poisoned)?.clone()),
        _ => Arc::new(state.sensevoice.lock().map_err(poisoned)?.clone()),
    })
}

async fn run_local_asr(
    state: &AppState,
    engine_kind: EngineKind,
    samples_16k: Vec<f32>,
) -> Result<AsrResult, String> {
    // INV-1807: when background chunked transcription ran for this engine,
    // reuse its segments and transcribe only the tail instead of the whole
    // buffer. Any failed segment (or a missing run) falls back to the
    // whole-buffer pass below.
    // Bound separately so the lock guard drops before any await below.
    let chunked_worker = state.chunked.lock().take();
    if let Some(worker) = chunked_worker {
        if worker.engine_kind() == engine_kind {
            // finish() blocks on a channel read for up to 90s; keep that
            // off the async executor so other commands keep running.
            let run = tokio::task::spawn_blocking(move || worker.finish())
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "chunked finish panicked; using unusable run");
                    crate::chunked_asr::ChunkedRun {
                        segments: Vec::new(),
                        boundary_samples: 0,
                        segment_ms: Vec::new(),
                        tap_dropped: false,
                    }
                });
            if run.usable() {
                let boundary = run.boundary_samples.min(samples_16k.len());
                tracing::info!(
                    segments = run.segments.len(),
                    boundary_samples = boundary,
                    tail_samples = samples_16k.len() - boundary,
                    segment_ms = ?run.segment_ms,
                    "chunked run accepted; transcribing tail"
                );
                let engine = local_asr_engine(state, engine_kind)?;
                let mut parts: Vec<String> = run
                    .segments
                    .iter()
                    .map(|s| s.clone().unwrap_or_default())
                    .collect();
                let tail = &samples_16k[boundary..];
                // A tail worth a pass; below ~250 ms it is trailing silence,
                // but only when it is silent — a short voiced tail after a
                // hard-cap split still carries speech and must transcribe.
                let tail_has_speech =
                    tail.len() >= 16_000 / 4 || crate::chunked_asr::tail_has_speech(tail);
                if tail_has_speech {
                    match engine
                        .transcribe(AsrRequest::new(tail.to_vec(), 16_000))
                        .await
                    {
                        Ok(result) => parts.push(result.text),
                        Err(error) => {
                            // Tail failed; the closed segments are good but
                            // the whole-buffer fallback is the honest path.
                            tracing::warn!(%error, "chunked tail transcription failed; whole-buffer pass");
                            parts.clear(); // signal: fall through below
                        }
                    }
                }
                if parts.is_empty() && !run.segments.is_empty() {
                    // Tail error: segments were fine but the run is not
                    // complete without the tail; use the whole buffer.
                    tracing::info!("chunked tail error; whole-buffer fallback");
                    return local_asr_engine(state, engine_kind)?
                        .transcribe(AsrRequest::new(samples_16k, 16_000))
                        .await
                        .map_err(|e| e.to_string());
                }
                let part_refs: Vec<&str> = parts.iter().map(String::as_str).collect();
                let text = lumen_asr::join_transcripts(&part_refs);
                if !text.trim().is_empty() {
                    let mut result = AsrResult::new(text, AsrEngineId::Other);
                    result.engine_label = format!("{}+chunked", engine_kind.as_str());
                    return Ok(result);
                }
                tracing::warn!("chunked run produced empty text; whole-buffer pass instead");
            } else {
                tracing::info!(
                    segments = run.segments.len(),
                    "chunked run unusable; whole-buffer transcription"
                );
            }
        } else {
            tracing::info!(
                expected = engine_kind.as_str(),
                "chunked run engine mismatch; whole-buffer transcription"
            );
        }
    }
    // sherpa-onnx Qwen3-ASR auto-detects the language and has no per-request
    // hotword/shadow channel — a plain transcribe is the whole contract for
    // every local engine.
    local_asr_engine(state, engine_kind)?
        .transcribe(AsrRequest::new(samples_16k, 16_000))
        .await
        .map_err(|e| e.to_string())
}

/// Local engine a dictation with `provider` will transcribe on, mirroring
/// [`run_asr`]; `None` for cloud and preset-only providers. The cloud path's
/// local fallback is deliberately not covered: loading a model for every cloud
/// dictation on the chance the network fails costs memory most sessions never
/// use.
fn dictation_local_engine_kind(provider: &str, engine_kind: EngineKind) -> Option<EngineKind> {
    let provider = canonical_asr_provider(provider);
    let provider = provider.as_str();
    if CLOUD_ASR_PROVIDERS.contains(&provider) || PRESET_ONLY_ASR_PROVIDERS.contains(&provider) {
        return None;
    }
    Some(engine_kind_for_provider(provider).unwrap_or(engine_kind))
}

/// Starts loading the local model the coming transcription will use while the
/// user is still speaking. Off the hotkey path: only a lock-and-clone here.
fn prewarm_dictation_asr(state: &AppState) {
    let provider = match state.config.lock() {
        Ok(config) => config.asr.provider.clone(),
        Err(_) => return,
    };
    let engine_kind = *state.engine.lock().unwrap_or_else(|e| e.into_inner());
    let kind = match dictation_local_engine_kind(&provider, engine_kind) {
        Some(kind @ (EngineKind::Whisper | EngineKind::Qwen)) => kind,
        // `local_asr_engine` serves every other kind from SenseVoice.
        Some(_) => EngineKind::SenseVoice,
        None => return,
    };
    match local_asr_engine(state, kind) {
        Ok(engine) => crate::asr_prewarm::spawn(kind, engine),
        Err(error) => tracing::debug!(%error, "skipping ASR prewarm"),
    }
}

/// Capsule / hotkey lifecycle events for the UI.
#[derive(Debug, Clone, Serialize)]
/// Variant names and their fields are both camelCase (`rename_all` alone only
/// renames variants, which left `target_language` unreadable by the capsule).
#[serde(
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    tag = "phase"
)]
pub enum DictationUiEvent {
    Idle,
    Listening {
        message: String,
        /// default | translate | raw — for capsule styling
        intent: String,
        /// e.g. "en" when translating
        target_language: Option<String>,
        /// Global Esc cancels this dictation (capsule shows the hint).
        esc_cancel: bool,
    },
    Processing {
        message: String,
        intent: String,
        target_language: Option<String>,
        esc_cancel: bool,
    },
    Done {
        outcome: TranscribeOutcome,
    },
    Error {
        message: String,
    },
    Notice {
        message: String,
    },
    /// Realtime ASR live partial (capsule preview while still holding).
    Partial {
        text: String,
    },
    Cancelled,
}

fn intent_ui_label(intent: &IntentSpec) -> (String, Option<String>, String) {
    match intent {
        IntentSpec::Translate {
            target_language, ..
        } => (
            "translate".into(),
            Some(target_language.clone()),
            format!("翻译→{target_language}"),
        ),
        IntentSpec::Raw => ("raw".into(), None, "仅原文".into()),
        // Never call normal path “录音” during processing — user confuses with translate.
        IntentSpec::Default | IntentSpec::PolishOverride => ("default".into(), None, "整理".into()),
    }
}

pub fn emit_dictation(app: &AppHandle, event: DictationUiEvent) {
    let _ = app.emit("dictation", &event);
}

/// Shows background edit-learning feedback in the capsule only while the
/// dictation UI is idle. Active recording/processing feedback always wins.
pub(crate) fn show_transient_background_notice(
    app: &AppHandle,
    message: String,
    is_error: bool,
) -> bool {
    let notice_epoch = {
        let _transition = UI_TRANSITION
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if PHASE.load(Ordering::SeqCst) != PHASE_IDLE {
            tracing::debug!(
                is_error,
                "edit-learning capsule notice deferred because dictation UI is active"
            );
            return false;
        }
        let notice_epoch = UI_NOTICE_EPOCH.fetch_add(1, Ordering::SeqCst) + 1;
        crate::capsule::set_capsule_visible(app, true, "edit-learning");
        let event = if is_error {
            DictationUiEvent::Error { message }
        } else {
            DictationUiEvent::Notice { message }
        };
        emit_dictation(app, event);
        notice_epoch
    };

    let app_for_notice = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(4)).await;
        let _transition = UI_TRANSITION
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if UI_NOTICE_EPOCH.load(Ordering::SeqCst) == notice_epoch
            && PHASE.load(Ordering::SeqCst) == PHASE_IDLE
        {
            emit_dictation(&app_for_notice, DictationUiEvent::Idle);
            crate::capsule::set_capsule_visible(&app_for_notice, false, "idle");
        }
    });
    true
}

/// Debug note when a translate hotkey kept the ASR text. Names the fallback
/// reason. It does not suggest an Ollama model: cloud providers fail for
/// other reasons, and the engine id is already in `engine`.
fn translate_not_applied_note(engine: &str, reason: Option<&str>) -> String {
    let why = match reason.unwrap_or("").trim() {
        "" => "没有返回可用结果",
        "authentication" => "鉴权失败",
        "rate_limited" => "请求过于频繁",
        "timeout" => "响应超时",
        "provider_client_error" => "服务拒绝了请求",
        "provider_server_error" => "服务暂时不可用",
        "http" => "网络请求失败",
        "empty_output" | "empty_after_sanitization" => "没有返回可用文本",
        other => {
            return format!("翻译未执行：没有采用模型结果（{other}，{engine}）。");
        }
    };
    format!("翻译未执行：{why}（{engine}）。")
}

fn finish_with_transient_error(app: &AppHandle, message: String) {
    let notice_epoch = {
        let _transition = UI_TRANSITION
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        set_phase_idle(app);
        let notice_epoch = UI_NOTICE_EPOCH.fetch_add(1, Ordering::SeqCst) + 1;
        crate::capsule::set_capsule_visible(app, true, "error");
        emit_dictation(app, DictationUiEvent::Error { message });
        notice_epoch
    };

    let app_for_notice = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(4)).await;
        let _transition = UI_TRANSITION
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if UI_NOTICE_EPOCH.load(Ordering::SeqCst) == notice_epoch
            && PHASE.load(Ordering::SeqCst) == PHASE_IDLE
        {
            emit_dictation(&app_for_notice, DictationUiEvent::Idle);
            crate::capsule::set_capsule_visible(&app_for_notice, false, "idle");
        }
    });
}

fn finish_with_transient_fallback(app: &AppHandle, outcome: TranscribeOutcome) {
    let hold = capsule_notice_hold(&outcome);
    let notice_epoch = {
        let _transition = UI_TRANSITION
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        set_phase_idle(app);
        let notice_epoch = UI_NOTICE_EPOCH.fetch_add(1, Ordering::SeqCst) + 1;
        crate::capsule::set_capsule_visible(app, true, "fallback");
        emit_dictation(app, DictationUiEvent::Done { outcome });
        notice_epoch
    };

    let app_for_notice = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(hold).await;
        let _transition = UI_TRANSITION
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if UI_NOTICE_EPOCH.load(Ordering::SeqCst) == notice_epoch
            && PHASE.load(Ordering::SeqCst) == PHASE_IDLE
        {
            emit_dictation(&app_for_notice, DictationUiEvent::Idle);
            crate::capsule::set_capsule_visible(&app_for_notice, false, "idle");
        }
    });
}

/// Start recording if idle (push-to-talk press / toggle start).
/// When `[vad] enabled`, end the dictation after a sustained silent stretch.
/// Uses the same stop path as a hotkey release — `dictation_stop` is
/// phase-guarded, so a racing manual stop wins cleanly.
///
/// Two backends, same "stop only after a sustained silent stretch" policy:
/// silero (`AudioCapture` feeds the VAD from the capture callback; this
/// watcher reads its last-speech timestamp) or rms (polls `latest_rms` into
/// `SilenceAutoStop`). silero configured but not active (model missing /
/// failed to load) falls back to rms with a warning.
fn spawn_vad_autostop(app: &AppHandle) {
    let state = app.state::<AppState>();
    let vad = state.config.lock().ok().map(|config| config.vad.clone());
    let Some(vad) = vad else { return };
    if !vad.enabled {
        return;
    }
    let timeout = Duration::from_millis(vad.silence_timeout_ms.clamp(300, 30_000));
    let silero_active = state.audio.silero_vad_active();
    if vad.mode == "silero" && silero_active {
        let watcher = lumen_asr::TimestampAutoStop::new(timeout);
        let app = app.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(100));
            loop {
                interval.tick().await;
                let state = app.state::<AppState>();
                let Some(elapsed_ms) = state.audio.silero_elapsed_ms() else {
                    break; // recording already ended (hotkey release, error, …)
                };
                let last_speech = state.audio.silero_last_speech_at_ms();
                if watcher.update(last_speech, elapsed_ms) == lumen_asr::VadAction::AutoStop {
                    tracing::info!("silero vad silence timeout — auto-stopping dictation");
                    if let Err(error) = dictation_stop(app.clone()).await {
                        tracing::warn!(error = %error, "vad auto-stop failed");
                    }
                    break;
                }
            }
        });
        return;
    }
    if vad.mode == "silero" {
        tracing::warn!("vad.mode=silero but the silero backend is not active, falling back to rms");
    } else if vad.mode != "rms" {
        tracing::warn!(mode = %vad.mode, "vad mode not implemented, falling back to rms");
    }
    let mut watcher =
        lumen_asr::SilenceAutoStop::new(vad.start_threshold, vad.end_threshold, timeout);
    let app = app.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(100));
        loop {
            interval.tick().await;
            let state = app.state::<AppState>();
            let Some(rms) = state.audio.latest_rms() else {
                break; // recording already ended (hotkey release, error, …)
            };
            if watcher.update(rms, Instant::now()) == lumen_asr::VadAction::AutoStop {
                tracing::info!("vad silence timeout — auto-stopping dictation");
                if let Err(error) = dictation_stop(app.clone()).await {
                    tracing::warn!(error = %error, "vad auto-stop failed");
                }
                break;
            }
        }
    });
}

pub async fn dictation_start(app: AppHandle) -> Result<(), String> {
    dictation_start_with_intent(app, IntentSpec::Default).await
}

pub async fn dictation_start_with_intent(app: AppHandle, intent: IntentSpec) -> Result<(), String> {
    // Only one session at a time.
    let phase_transition = {
        let _transition = UI_TRANSITION
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        PHASE.compare_exchange(
            PHASE_IDLE,
            PHASE_RECORDING,
            Ordering::SeqCst,
            Ordering::SeqCst,
        )
    };
    if phase_transition.is_err() {
        tracing::info!(
            phase = PHASE.load(Ordering::SeqCst),
            "dictation_start ignored (not idle)"
        );
        return Ok(());
    }
    UI_NOTICE_EPOCH.fetch_add(1, Ordering::SeqCst);

    set_session_intent(intent.clone());
    let (intent_kind, target_lang, intent_label) = intent_ui_label(&intent);

    // Stamp immediately so a racing stop does not see held_ms=0.
    if let Ok(mut g) = RECORD_STARTED.lock() {
        *g = Some(Instant::now());
    }

    let state = app.state::<AppState>();
    if state.audio.is_recording() {
        // Already capturing — stay in RECORDING.
        return Ok(());
    }

    // Always show capsule while recording — primary UX feedback for hotkey users.
    let show_capsule = state
        .config
        .lock()
        .map(|c| c.hotkey.show_capsule)
        .unwrap_or(true);

    match start_recording_inner(&state, Some(&app)) {
        Ok(()) => {
            // Serialize the final state check and UI publication with stop's
            // RECORDING -> PROCESSING transition. A quick release can finish
            // while pane discovery is still returning from start_recording_inner.
            let _transition = UI_TRANSITION
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if PHASE.load(Ordering::SeqCst) != PHASE_RECORDING || !state.audio.is_recording() {
                if PHASE.load(Ordering::SeqCst) == PHASE_IDLE && state.audio.is_recording() {
                    // Esc landed while capture was still starting: nobody else
                    // will stop this capture, so discard it here.
                    tracing::info!("dictation cancelled during start; discarding capture");
                    if let Err(error) = cancel_recording_inner(&state) {
                        tracing::warn!(%error, "discarding cancelled capture failed");
                    }
                }
                tracing::debug!("recording ended before start feedback was published");
                return Ok(());
            }
            tracing::info!(%intent_kind, ?target_lang, "dictation recording live");
            // Force-show capsule on hotkey start so user always sees feedback.
            crate::capsule::set_capsule_visible(&app, true, "listening");
            if !show_capsule {
                tracing::debug!(
                    "config show_capsule=false but forcing visible for hotkey feedback"
                );
            }
            emit_dictation(
                &app,
                DictationUiEvent::Listening {
                    message: format!("按住·{intent_label}"),
                    intent: intent_kind,
                    target_language: target_lang,
                    esc_cancel: lumen_platform_macos::esc_cancel_supported(),
                },
            );
            sync_esc_cancel(&app);
            spawn_vad_autostop(&app);
            Ok(())
        }
        Err(e) => {
            tracing::warn!(error = %e, "start_recording failed");
            if let Ok(mut g) = RECORD_STARTED.lock() {
                *g = None;
            }
            finish_with_transient_error(&app, e.clone());
            Err(e)
        }
    }
}

/// Stop recording + ASR + correct + paste into target (push-to-talk release / toggle stop).
pub async fn dictation_stop(app: AppHandle) -> Result<(), String> {
    // Only stop if we are actively recording.
    let phase_transition = {
        let _transition = UI_TRANSITION
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        PHASE.compare_exchange(
            PHASE_RECORDING,
            PHASE_PROCESSING,
            Ordering::SeqCst,
            Ordering::SeqCst,
        )
    };
    if phase_transition.is_err() {
        tracing::info!(
            phase = PHASE.load(Ordering::SeqCst),
            "dictation_stop ignored (not recording)"
        );
        return Ok(());
    }

    let held_ms = RECORD_STARTED
        .lock()
        .ok()
        .and_then(|g| g.map(|t| t.elapsed().as_millis()))
        .unwrap_or(0);

    let state = app.state::<AppState>();

    // True bounce only: very short + nothing useful yet.
    if held_ms < BOUNCE_MS && !state.audio.is_recording() {
        tracing::info!(held_ms, "bounce stop — nothing to process");
        if let Ok(mut g) = RECORD_STARTED.lock() {
            *g = None;
        }
        set_phase_idle(&app);
        emit_dictation(&app, DictationUiEvent::Idle);
        return Ok(());
    }

    if !state.audio.is_recording() {
        tracing::warn!(held_ms, "stop but audio not recording — reset idle");
        if let Ok(mut g) = RECORD_STARTED.lock() {
            *g = None;
        }
        set_phase_idle(&app);
        return Ok(());
    }

    // UI intent survives take_session_intent inside stop_and_transcribe_inner.
    let intent_peek = peek_ui_intent();
    let (intent_kind, target_lang, intent_label) = intent_ui_label(&intent_peek);
    tracing::info!(held_ms, %intent_kind, "dictation stop → ASR");
    let processing_msg = if intent_kind == "translate" {
        format!("正在翻译 → {}…", target_lang.as_deref().unwrap_or("en"))
    } else if intent_kind == "raw" {
        "转写中（不整理）…".into()
    } else {
        "转写与整理中…".into()
    };
    let _ = intent_label;
    emit_dictation(
        &app,
        DictationUiEvent::Processing {
            message: processing_msg,
            intent: intent_kind,
            target_language: target_lang,
            esc_cancel: lumen_platform_macos::esc_cancel_supported(),
        },
    );
    // Keep capsule visible during processing so user sees work in progress.
    crate::capsule::set_capsule_visible(&app, true, "processing");

    // Esc stays grabbed through processing (no-op if listening already did it).
    sync_esc_cancel(&app);
    let cancelled = processing_cancel().arm();
    let result = tokio::select! {
        result = stop_and_transcribe_inner(&state, true, Some(&app)) => Some(result),
        _ = cancelled.notified() => None,
    };
    // A cancel accepted while the pipeline was finishing still wins: its UI and
    // phase were already reset, and a new dictation may own them by now.
    let was_cancelled = processing_cancel().disarm();
    let Some(result) = result.filter(|_| !was_cancelled) else {
        tracing::info!("dictation processing cancelled; output discarded");
        return Ok(());
    };
    if let Ok(mut g) = RECORD_STARTED.lock() {
        *g = None;
    }

    clear_ui_intent();
    match result {
        Ok(outcome) => {
            if outcome.fallback_reason.is_some() || outcome.insert_notice.is_some() {
                finish_with_transient_fallback(&app, outcome);
            } else {
                crate::capsule::set_capsule_visible(&app, false, "idle");
                emit_dictation(&app, DictationUiEvent::Done { outcome });
                emit_dictation(&app, DictationUiEvent::Idle);
                set_phase_idle(&app);
            }
            Ok(())
        }
        Err(e) => {
            finish_with_transient_error(&app, e.clone());
            Err(e)
        }
    }
}

/// Legacy toggle: start if idle, stop if recording (UI button / toggle mode).
pub async fn toggle_dictation(app: AppHandle) -> Result<(), String> {
    match PHASE.load(Ordering::SeqCst) {
        PHASE_RECORDING => dictation_stop(app).await,
        PHASE_IDLE => dictation_start(app).await,
        _ => {
            tracing::debug!("toggle ignored (processing)");
            Ok(())
        }
    }
}

#[tauri::command]
pub async fn toggle_dictation_cmd(app: AppHandle) -> Result<(), String> {
    toggle_dictation(app).await
}

#[cfg(test)]
mod esc_cancel_tests {
    use super::*;

    #[test]
    fn esc_is_grabbed_only_while_recording_or_processing() {
        assert!(!esc_cancel_wanted(PHASE_IDLE));
        assert!(esc_cancel_wanted(PHASE_RECORDING));
        assert!(esc_cancel_wanted(PHASE_PROCESSING));
    }

    #[test]
    fn cancel_before_commit_blocks_output_and_wakes_the_pipeline() {
        let mut gate = ProcessingCancel::new();
        let notify = gate.arm();
        assert!(gate.request_cancel());
        assert!(
            !gate.commit_output(),
            "a cancelled session must never paste"
        );
        assert!(gate.disarm());
        // The stored permit resolves immediately even though nobody was waiting.
        let woke = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async {
                tokio::time::timeout(Duration::from_millis(50), notify.notified())
                    .await
                    .is_ok()
            });
        assert!(woke);
    }

    #[test]
    fn cancel_after_commit_is_rejected_and_output_proceeds() {
        let mut gate = ProcessingCancel::new();
        gate.arm();
        assert!(gate.commit_output());
        assert!(!gate.request_cancel());
        assert!(!gate.disarm());
    }

    #[test]
    fn unarmed_gate_ignores_cancel_and_always_commits() {
        let mut gate = ProcessingCancel::new();
        assert!(!gate.request_cancel());
        assert!(gate.commit_output());
        assert!(!gate.disarm());
    }

    #[test]
    fn rearming_starts_a_fresh_uncancelled_session() {
        let mut gate = ProcessingCancel::new();
        gate.arm();
        assert!(gate.request_cancel());
        assert!(gate.disarm());
        gate.arm();
        assert!(gate.commit_output());
        assert!(!gate.disarm());
    }

    #[test]
    fn active_phase_events_advertise_esc_cancel() {
        let value = serde_json::to_value(DictationUiEvent::Listening {
            message: "按住·整理".into(),
            intent: "default".into(),
            target_language: None,
            esc_cancel: true,
        })
        .unwrap();
        assert_eq!(value["phase"], "listening");
        assert_eq!(value["escCancel"], true);
        let value = serde_json::to_value(DictationUiEvent::Cancelled).unwrap();
        assert_eq!(value["phase"], "cancelled");
    }

    #[test]
    fn translate_failure_note_names_the_provider_reason() {
        let note = translate_not_applied_note(
            "openai:gpt-6-luna|medium:fallback",
            Some("provider_client_error"),
        );
        assert_eq!(
            note,
            "翻译未执行：服务拒绝了请求（openai:gpt-6-luna|medium:fallback）。"
        );
        assert!(!note.contains("Ollama"));
        assert!(!note.contains("qwen"));
        let rate = translate_not_applied_note("minimax:MiniMax-M3.1-Flash", Some("rate_limited"));
        assert!(rate.contains("请求过于频繁"));
    }

    #[test]
    fn ui_event_fields_are_camel_case_for_the_capsule() {
        let value = serde_json::to_value(DictationUiEvent::Processing {
            message: "翻译中".into(),
            intent: "translate".into(),
            target_language: Some("en".into()),
            esc_cancel: false,
        })
        .unwrap();
        assert_eq!(value["phase"], "processing");
        assert_eq!(value["targetLanguage"], "en");
        assert!(value.get("target_language").is_none());
    }
}

#[cfg(test)]
mod attempt_metric_tests {
    use super::*;
    use crate::config::AppConfig;
    use crate::AppState;
    use lumen_asr::{AsrEngineId, SenseVoiceSherpaAsr, WhisperAsr};
    use lumen_store::{Store, MAX_ATTEMPT_PAGE_SIZE};
    use std::path::Path;
    use std::sync::{Arc, Mutex};
    use uuid::Uuid;

    #[test]
    fn background_notice_has_a_capsule_safe_serialization_contract() {
        let value = serde_json::to_value(DictationUiEvent::Notice {
            message: "已记录修改".into(),
        })
        .unwrap();

        assert_eq!(value["phase"], "notice");
        assert_eq!(value["message"], "已记录修改");
    }

    /// Minimal `AppState` for meeting-engine selection tests, pointing SenseVoice
    /// at `sensevoice_dir`. All other engines/dirs are placeholders under `dir`.
    fn test_state_with_sensevoice(dir: &Path, sensevoice_dir: std::path::PathBuf) -> AppState {
        let config = AppConfig::default();
        let context = crate::context_capture::ContextRecorder::new(&config.context, dir);
        let qwen = crate::qwen_engine_from_config(&config.asr);
        let store = Arc::new(Mutex::new(Some(
            Store::open(dir.join("capture.sqlite")).unwrap(),
        )));
        AppState {
            meeting_realtime: parking_lot::Mutex::new(None),
            meeting_audio_diag: std::sync::Mutex::new(None),
            realtime: parking_lot::Mutex::new(None),
            chunked: parking_lot::Mutex::new(None),
            edit_learning: crate::edit_learning_runtime::DesktopEditLearning::new(
                store.clone(),
                false,
            ),
            store,
            audio: crate::dictation_audio::DictationAudio::default(),
            dictation_ducking: Mutex::new(None),
            meeting_recorder: crate::meeting_input::MeetingInput::default(),
            meeting_power_guard: std::sync::Mutex::new(None),
            meeting_battery_poll: std::sync::Mutex::new(None),
            meeting_watchdog: std::sync::Mutex::new(None),
            meeting_max_duration_watchdog: std::sync::Mutex::new(None),
            meeting_recording_owner: std::sync::Mutex::new(
                crate::meeting_cmd::MeetingRecordingOwner::default(),
            ),
            meeting_audio_edit: tokio::sync::Mutex::new(()),
            meeting_recovery_notices: std::sync::Mutex::new(Vec::new()),
            meeting_playback_cache: std::sync::Mutex::new(None),
            meeting_live: crate::meeting_live::MeetingLive::default(),
            meeting_system_audio: crate::meeting_system_audio::MeetingSystemAudio::default(),
            meeting_mic_aec: crate::meeting_mic_aec::MeetingMicAec::default(),
            capture: crate::mode_arbiter::CaptureArbiter::new(),
            meeting_detection: crate::meeting_detection::MeetingDetectionService::new(),
            last_finished_meeting: Mutex::new(None),
            engine: Mutex::new(EngineKind::SenseVoice),
            sensevoice: Mutex::new(SenseVoiceSherpaAsr::new(sensevoice_dir)),
            qwen: Mutex::new(qwen),
            whisper: Mutex::new(WhisperAsr::new(dir.join("whisper"))),
            config: Mutex::new(config),
            context,
        }
    }

    #[test]
    fn meeting_engine_prefers_sensevoice_when_provisioned() {
        let dir = tempfile::tempdir().unwrap();
        // Make the SenseVoice dir "ready": model + tokens files present.
        let sensevoice_dir = dir.path().join("sensevoice");
        std::fs::create_dir_all(&sensevoice_dir).unwrap();
        std::fs::write(sensevoice_dir.join("model.int8.onnx"), b"model").unwrap();
        std::fs::write(sensevoice_dir.join("tokens.txt"), b"tokens").unwrap();

        let state = test_state_with_sensevoice(dir.path(), sensevoice_dir);
        let engine = build_meeting_asr_engine(&state).unwrap();
        // Meeting final transcript now uses SenseVoice (punctuation + multilingual),
        // not Paraformer offline. SenseVoice being ready short-circuits before any
        // real shared-root Paraformer lookup, so this stays environment-isolated.
        assert_eq!(engine.id(), AsrEngineId::SenseVoiceSherpa);
    }

    #[test]
    fn selection_commands_require_an_explicit_prefix_and_instruction() {
        assert_eq!(
            rewrite_instruction("改写选区，正式一些。"),
            Some("正式一些。")
        );
        assert_eq!(rewrite_instruction("改写选区。"), None);
        assert_eq!(rewrite_instruction("请解释改写选区，正式一些"), None);
        assert_eq!(rewrite_instruction("改写选区功能"), None);
        assert!(!rewrite_command("改写选区功能需要测试"));
        assert!(rewrite_command("改写选区。"));
        assert!(rewrite_command("改写选区，简短一些"));
    }

    #[test]
    fn app_cleanup_is_session_local_and_prefers_bundle_id() {
        let mut cfg = crate::config::AppConfig::default();
        cfg.asr.provider = "volcengine".into();
        cfg.output
            .app_cleanup
            .insert("Editor".into(), "light".into());
        cfg.output
            .app_cleanup
            .insert("example.editor".into(), "none".into());
        let mut target = FrontmostTarget {
            name: Some("Editor".into()),
            bundle_id: Some("example.editor".into()),
            process_id: None,
        };
        let mut session = cfg.clone();
        apply_app_cleanup(&mut session, Some(&target));
        assert_eq!(session.output.cleanup, "none");
        target.bundle_id = None;
        apply_app_cleanup(&mut session, Some(&target));
        assert_eq!(session.output.cleanup, "light");
        assert_eq!(cfg.output.cleanup, "medium");
    }

    #[test]
    fn insertion_strategies_map_to_distinct_metric_outcomes() {
        for strategy in [
            InsertStrategy::Paste,
            InsertStrategy::Ax,
            InsertStrategy::Type,
        ] {
            assert_eq!(
                insertion_outcome_for_strategy(strategy, false),
                InsertionOutcome::Sent
            );
            assert_eq!(
                insertion_outcome_for_strategy(strategy, true),
                InsertionOutcome::Inserted
            );
        }
        assert_eq!(
            insertion_outcome_for_strategy(InsertStrategy::CopyOnly, false),
            InsertionOutcome::Copied
        );
        assert_eq!(
            insertion_outcome_for_strategy(InsertStrategy::None, false),
            InsertionOutcome::Blocked
        );
    }

    #[test]
    fn paste_that_did_not_land_tells_the_user_it_was_copied() {
        let outcome = |strategy, paste_not_landed| lumen_inject::InsertOutcome {
            strategy,
            confirmed: false,
            restored_clipboard: false,
            paste_not_landed,
        };
        assert_eq!(
            insert_outcome_notice(&outcome(InsertStrategy::CopyOnly, true)).as_deref(),
            Some("未能插入，已复制到剪贴板")
        );
        assert_eq!(
            insert_outcome_notice(&outcome(InsertStrategy::CopyOnly, false)).as_deref(),
            Some("已复制")
        );
        assert_eq!(
            insert_outcome_notice(&outcome(InsertStrategy::None, false)).as_deref(),
            Some("未插入文字，请检查输入框或剪贴板")
        );
        assert_eq!(
            insert_outcome_notice(&outcome(InsertStrategy::Paste, false)),
            None
        );
        assert_eq!(
            insertion_outcome_for_strategy(InsertStrategy::CopyOnly, false),
            InsertionOutcome::Copied
        );
    }

    #[test]
    fn copy_only_feedback_matches_platform_contract() {
        let copied = copy_only_fallback_notice(true);
        assert!(copied.starts_with("已复制"));
        #[cfg(target_os = "windows")]
        {
            assert!(!copied.contains("辅助功能"));
            let failure = copy_only_fallback_notice(false);
            assert!(failure.contains("剪贴板"));
            assert!(!failure.contains("辅助功能"));
        }
        #[cfg(not(target_os = "windows"))]
        {
            assert!(copied.contains("辅助功能"));
        }
    }

    #[test]
    fn insert_failure_notice_separates_elevated_targets_from_generic_failures() {
        let elevated = insert_failure_notice(
            "Windows blocked simulated keyboard input; elevated apps cannot receive input from a non-elevated Lumen process",
            true,
        );
        assert!(elevated.starts_with("已复制"));
        assert!(elevated.contains("管理员"));
        let generic = insert_failure_notice("paste failed", true);
        assert_eq!(generic, "已复制");
        let both_failed = insert_failure_notice("paste failed", false);
        assert!(both_failed.contains("历史记录"));
    }

    #[tokio::test]
    async fn segmented_recovery_preserves_order_and_never_returns_partial_success() {
        struct Engine(bool);
        #[async_trait::async_trait]
        impl AsrEngine for Engine {
            fn id(&self) -> AsrEngineId {
                AsrEngineId::Other
            }
            fn max_audio_bytes(&self) -> Option<usize> {
                Some(44 + 8)
            }
            async fn transcribe(&self, req: AsrRequest) -> Result<AsrResult, lumen_asr::AsrError> {
                assert_eq!(req.samples.len(), 4);
                if req.samples[0] == 0.1 {
                    return Ok(AsrResult::new("first", self.id()));
                }
                assert_eq!(req.samples[0], 0.2);
                if self.0 {
                    return Err(lumen_asr::AsrError::Inference("second failed".into()));
                }
                Ok(AsrResult::new("second", self.id()))
            }
        }
        let samples = [0.1, 0.1, 0.1, 0.1, 0.2, 0.2, 0.2, 0.2];
        let run = |fail| {
            transcribe_recording(
                "volcengine",
                Arc::new(Engine(fail)),
                &samples,
                Duration::from_secs(1),
            )
        };
        assert_eq!(run(false).await.unwrap().text, "first second");
        assert!(run(true).await.unwrap_err().contains("second failed"));
    }

    #[test]
    fn long_recording_splits_at_quiet_frames_and_preserves_every_sample() {
        let mut audio = vec![0.4; 150_000];
        audio[68_400..71_600].fill(0.0);
        let parts = recording_ranges(&audio, 104_000);
        assert_eq!(parts, vec![0..70_000, 70_000..150_000]);
        for n in [1, 103_999, 104_000, 104_001, 208_000, 1_200_003] {
            let parts = recording_ranges(&vec![0.5; n], 104_000);
            assert_eq!(parts.first().unwrap().start, 0);
            assert_eq!(parts.last().unwrap().end, n);
            assert!(parts.windows(2).all(|w| w[0].end == w[1].start));
            assert!(parts.iter().all(|r| !r.is_empty() && r.len() <= 104_000));
        }
    }

    #[test]
    fn shared_name_prefix_is_not_our_app_and_focus_changes_still_block_delivery() {
        let editor = FrontmostTarget {
            name: Some("Lumen Notes".into()),
            bundle_id: Some("example.lumenasr.notes".into()),
            process_id: Some(std::process::id().wrapping_add(1)),
        };
        assert!(!is_self_target(&editor));
        assert!(target_matches(Some(&editor), Some(&editor)));
        for changed in [
            FrontmostTarget {
                process_id: Some(std::process::id().wrapping_add(2)),
                ..editor.clone()
            },
            FrontmostTarget {
                process_id: Some(std::process::id()),
                ..editor.clone()
            },
            FrontmostTarget {
                bundle_id: Some("com.lumenopen.asr".into()),
                ..editor.clone()
            },
            FrontmostTarget {
                name: Some("Lumen ASR".into()),
                ..Default::default()
            },
        ] {
            assert!(!target_matches(Some(&editor), Some(&changed)));
        }
        let name_only = FrontmostTarget {
            name: editor.name.clone(),
            ..Default::default()
        };
        assert!(target_matches(Some(&name_only), Some(&name_only)));
        assert!(is_self_target(&FrontmostTarget {
            name: Some("lumen-asr-desktop".into()),
            ..Default::default()
        }));
    }

    #[test]
    fn process_identity_wins_over_equal_editor_names() {
        let app = FrontmostTarget {
            name: Some("Editor".into()),
            bundle_id: Some("example.editor".into()),
            process_id: Some(17),
        };
        let other = FrontmostTarget {
            process_id: Some(18),
            ..app.clone()
        };
        assert!(target_matches(Some(&app), Some(&app)));
        assert!(!target_matches(Some(&app), Some(&other)));
        assert!(!target_matches(Some(&app), None));
        assert!(!target_matches(None, Some(&app)));
        let fallback = FrontmostTarget {
            process_id: None,
            ..app.clone()
        };
        assert!(!target_matches(Some(&app), Some(&fallback)));
        assert!(target_matches(Some(&fallback), Some(&app)));
    }

    #[test]
    fn keyed_cloud_providers_fail_fast_without_a_key() {
        for provider in ["openai_audio", "minimax", "volcengine"] {
            assert!(cloud_asr_requires_key(provider), "{provider}");
        }
        // A custom gateway may be auth-free; local engines never reach here.
        assert!(!cloud_asr_requires_key("custom"));
        assert!(!cloud_asr_requires_key("local_sensevoice"));
    }

    #[test]
    fn missing_key_error_is_stable_for_the_retry_cycle_match() {
        // run_asr matches this exact string to trigger its one extra
        // re-read-and-retry cycle, so it must stay a compile-time constant.
        assert!(!CLOUD_ASR_MISSING_KEY.is_empty());
        assert!(CLOUD_ASR_MISSING_KEY.contains("API Key"));
    }

    #[test]
    fn cloud_asr_hedge_prefers_a_short_deadline_when_local_is_ready() {
        let configured = Duration::from_secs(120);
        assert_eq!(
            cloud_asr_hedge_deadline(configured, true),
            Duration::from_secs(8)
        );
        assert_eq!(cloud_asr_hedge_deadline(configured, false), configured);
        assert_eq!(
            cloud_asr_hedge_deadline(Duration::from_secs(5), true),
            Duration::from_secs(5)
        );
    }

    #[test]
    fn openai_diarize_models_swap_to_the_plain_short_audio_model() {
        assert_eq!(
            openai_diarize_model_override("gpt-4o-transcribe-diarize"),
            Some("gpt-transcribe".into())
        );
        // Everything else — including the empty "use the default" case, which
        // the engine arm resolves separately — passes through untouched. The
        // swap itself only runs for the curated `openai_audio` provider; a
        // `custom` endpoint keeps whatever model name the user entered.
        assert_eq!(openai_diarize_model_override("gpt-transcribe"), None);
        assert_eq!(
            openai_diarize_model_override("gpt-4o-mini-transcribe"),
            None
        );
        assert_eq!(openai_diarize_model_override("whisper-1"), None);
        assert_eq!(openai_diarize_model_override(""), None);
    }

    #[tokio::test]
    async fn maybe_start_realtime_starts_a_run_when_enabled_and_keyed() {
        // Regression: a dead unconditional return once sat between the
        // readiness gate and the tap install, so realtime never started at
        // all. The handle must exist whenever the mode is configured.
        let dir = tempfile::tempdir().unwrap();
        let state = {
            let mut s = test_state_with_sensevoice(dir.path(), dir.path().join("sv"));
            s.config.lock().unwrap().asr = crate::config::AsrServiceConfig {
                provider: "openai_audio".into(),
                api_key: "sk-test".into(),
                realtime_enabled: true,
                ..Default::default()
            };
            s
        };
        maybe_start_realtime(&state, None);
        let handle = state.realtime.lock().take();
        assert!(
            handle.is_some(),
            "realtime run must start when enabled+keyed"
        );
        // Disabled or unsupported providers must not start one.
        {
            let mut s = test_state_with_sensevoice(dir.path(), dir.path().join("sv2"));
            s.config.lock().unwrap().asr = crate::config::AsrServiceConfig {
                provider: "minimax".into(),
                api_key: "sk-test".into(),
                realtime_enabled: true,
                ..Default::default()
            };
            maybe_start_realtime(&s, None);
            assert!(
                s.realtime.lock().is_none(),
                "minimax has no realtime engine"
            );
        }
    }

    #[tokio::test]
    async fn cancel_detaches_the_realtime_worker_before_audio_starts() {
        let dir = tempfile::tempdir().unwrap();
        let state = test_state_with_sensevoice(dir.path(), dir.path().join("sv"));
        {
            let mut cfg = state.config.lock().unwrap();
            cfg.asr.provider = "volcengine".into();
            cfg.asr.api_key = "test-only".into();
            cfg.asr.realtime_enabled = true;
            cfg.asr.volc_dictation_mode = crate::config::VolcDictationMode::Incremental;
            cfg.corrector.enabled = true;
            cfg.corrector.provider = "openai_compatible".into();
            cfg.output.cleanup = "medium".into();
        }
        maybe_start_realtime(&state, None);
        let sender = state
            .realtime
            .lock()
            .as_ref()
            .unwrap()
            .revision
            .as_ref()
            .unwrap()
            .sender();
        cancel_recording_inner(&state).unwrap();
        assert!(state.realtime.lock().is_none());
        tokio::time::timeout(std::time::Duration::from_secs(1), sender.closed())
            .await
            .unwrap();
    }

    #[test]
    fn realtime_hotwords_dedupe_trim_and_cap() {
        use lumen_dictionary::DictionaryEntry;
        let entry = |term: Option<&str>| DictionaryEntry {
            id: uuid::Uuid::new_v4(),
            kind: lumen_core::DictEntryKind::Term,
            term: term.map(str::to_string),
            from_text: None,
            to_text: None,
            source: lumen_core::DictEntrySource::Manual,
            hit_count: 0,
            confirmed: true,
            updated_at: chrono::Utc::now(),
        };
        let mut entries: Vec<_> = ["Lumen", " 豆包 ", "MiniMax", "Lumen"]
            .iter()
            .map(|t| entry(Some(t)))
            .collect();
        entries.push(entry(None)); // malformed entry contributes nothing
        let hotwords = realtime_hotwords_from_entries(&entries);
        assert_eq!(hotwords, ["Lumen", "MiniMax", "豆包"]);
        let many: Vec<_> = (0..80).map(|i| entry(Some(&format!("term{i}")))).collect();
        assert_eq!(
            realtime_hotwords_from_entries(&many).len(),
            lumen_dictionary::REALTIME_HOTWORDS.max_terms
        );
    }

    #[test]
    fn partial_ui_event_serializes_camelcase() {
        let value = serde_json::to_value(DictationUiEvent::Partial {
            text: "你好".into(),
        })
        .unwrap();
        assert_eq!(value["phase"], "partial");
        assert_eq!(value["text"], "你好");
    }

    #[test]
    fn cloud_asr_timeouts_are_hedgeable_but_auth_rejects_are_not() {
        assert!(cloud_asr_error_is_hedgeable("timeout"));
        assert!(cloud_asr_error_is_hedgeable("http: error sending request"));
        assert!(cloud_asr_error_is_hedgeable("timed out"));
        assert!(!cloud_asr_error_is_hedgeable(
            "provider rejected request with status 401 Unauthorized"
        ));
        assert!(!cloud_asr_error_is_hedgeable(
            "provider rejected request with status 400: bad request"
        ));
    }

    #[test]
    fn asr_engine_hedge_label_records_the_path_that_actually_ran() {
        assert_eq!(
            asr_engine_hedge_label("openai_audio", EngineKind::SenseVoice),
            "openai_audio→sensevoice"
        );
    }

    #[test]
    fn prewarm_targets_the_engine_the_local_path_will_run() {
        assert_eq!(
            dictation_local_engine_kind("qwen3_asr", EngineKind::SenseVoice),
            Some(EngineKind::Qwen)
        );
        assert_eq!(
            dictation_local_engine_kind("local", EngineKind::Whisper),
            Some(EngineKind::Whisper),
            "unrecognised local provider falls back to the selected engine, like run_asr"
        );
        for provider in CLOUD_ASR_PROVIDERS
            .iter()
            .chain(PRESET_ONLY_ASR_PROVIDERS.iter())
        {
            assert_eq!(
                dictation_local_engine_kind(provider, EngineKind::SenseVoice),
                None,
                "{provider} does not transcribe locally"
            );
        }
    }

    #[test]
    fn copy_toast_holds_the_capsule_briefly() {
        let outcome = TranscribeOutcome {
            text: "你好".into(),
            asr_text: "你好".into(),
            corrected_text: "你好".into(),
            model_applied: true,
            fallback_reason: None,
            asr_engine: "sensevoice".into(),
            corrector_engine: "none".into(),
            sample_rate: 16_000,
            num_samples: 0,
            duration_ms: 0,
            session: SessionRecord::new(),
            watch_post_paste: false,
            post_paste_seconds: 0,
            insert_notice: Some("已复制".into()),
        };
        assert_eq!(capsule_notice_hold(&outcome), Duration::from_secs(2));
        let mut with_fallback = outcome.clone();
        with_fallback.fallback_reason = Some("timeout".into());
        assert_eq!(capsule_notice_hold(&with_fallback), Duration::from_secs(4));
    }

    #[test]
    fn near_silent_capture_threshold_rejects_invalid_or_inaudible_peaks() {
        assert_eq!(
            ensure_audible_capture(0.0, 0.0),
            Err(CaptureSignalIssue::AbsoluteSilence)
        );
        assert_eq!(
            ensure_audible_capture(f32::NAN, 0.0),
            Err(CaptureSignalIssue::InvalidSignal)
        );
        assert_eq!(
            ensure_audible_capture(0.0, f32::INFINITY),
            Err(CaptureSignalIssue::InvalidSignal)
        );
        assert_eq!(
            ensure_audible_capture(1.0e-7, 1.0e-7),
            Err(CaptureSignalIssue::AbsoluteSilence)
        );
        assert_eq!(
            ensure_audible_capture(1.0e-7, ABSOLUTE_SILENCE_PEAK),
            Err(CaptureSignalIssue::AbsoluteSilence)
        );
        assert!(ensure_audible_capture(1.0e-7, 1.000_001e-6).is_ok());
        assert!(ensure_audible_capture(1.0e-6, 1.0e-5).is_ok());
        assert!(ensure_audible_capture(0.001, 0.005).is_ok());
    }

    #[test]
    fn absolute_silence_uses_a_stable_structured_issue() {
        let mut attempt = DictationAttemptRecord::new(Uuid::new_v4());
        record_capture_signal_issue(&mut attempt, CaptureSignalIssue::AbsoluteSilence);

        assert_eq!(attempt.pipeline_metrics.stage_issues.len(), 1);
        let issue = &attempt.pipeline_metrics.stage_issues[0];
        assert_eq!(issue.stage, PipelineStage::Capture);
        assert_eq!(issue.kind, PipelineIssueKind::AbsoluteSilence);
        assert_eq!(issue.message, ABSOLUTE_SILENCE_ISSUE);
    }

    #[test]
    fn invalid_audio_signal_is_not_classified_as_absolute_silence() {
        let mut attempt = DictationAttemptRecord::new(Uuid::new_v4());
        record_capture_signal_issue(&mut attempt, CaptureSignalIssue::InvalidSignal);

        let issue = &attempt.pipeline_metrics.stage_issues[0];
        assert_eq!(issue.stage, PipelineStage::Capture);
        assert_eq!(issue.kind, PipelineIssueKind::InputUnavailable);
        assert_eq!(issue.message, INVALID_CAPTURE_ISSUE);
    }

    #[tokio::test]
    async fn capture_stop_runs_and_failure_is_persisted_after_snapshot_lock_poisoning() {
        let dir = tempfile::tempdir().unwrap();
        let config = AppConfig::default();
        let context = crate::context_capture::ContextRecorder::new(&config.context, dir.path());
        let qwen = crate::qwen_engine_from_config(&config.asr);
        let store = Arc::new(Mutex::new(Some(
            Store::open(dir.path().join("capture.sqlite")).unwrap(),
        )));
        let state = AppState {
            meeting_realtime: parking_lot::Mutex::new(None),
            meeting_audio_diag: std::sync::Mutex::new(None),
            realtime: parking_lot::Mutex::new(None),
            chunked: parking_lot::Mutex::new(None),
            edit_learning: crate::edit_learning_runtime::DesktopEditLearning::new(
                store.clone(),
                false,
            ),
            store,
            audio: crate::dictation_audio::DictationAudio::default(),
            dictation_ducking: Mutex::new(None),
            meeting_recorder: crate::meeting_input::MeetingInput::default(),
            meeting_power_guard: std::sync::Mutex::new(None),
            meeting_battery_poll: std::sync::Mutex::new(None),
            meeting_watchdog: std::sync::Mutex::new(None),
            meeting_max_duration_watchdog: std::sync::Mutex::new(None),
            meeting_recording_owner: std::sync::Mutex::new(
                crate::meeting_cmd::MeetingRecordingOwner::default(),
            ),
            meeting_audio_edit: tokio::sync::Mutex::new(()),
            meeting_recovery_notices: std::sync::Mutex::new(Vec::new()),
            meeting_playback_cache: std::sync::Mutex::new(None),
            meeting_live: crate::meeting_live::MeetingLive::default(),
            meeting_system_audio: crate::meeting_system_audio::MeetingSystemAudio::default(),
            meeting_mic_aec: crate::meeting_mic_aec::MeetingMicAec::default(),
            capture: crate::mode_arbiter::CaptureArbiter::new(),
            meeting_detection: crate::meeting_detection::MeetingDetectionService::new(),
            last_finished_meeting: Mutex::new(None),
            engine: Mutex::new(EngineKind::SenseVoice),
            sensevoice: Mutex::new(SenseVoiceSherpaAsr::new(dir.path().join("sensevoice"))),
            qwen: Mutex::new(qwen),
            whisper: Mutex::new(WhisperAsr::new(dir.path().join("whisper"))),
            config: Mutex::new(config),
            context,
        };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = state.engine.lock().unwrap();
            panic!("poison engine snapshot lock");
        }));
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = state.config.lock().unwrap();
            panic!("poison config snapshot lock");
        }));

        let error = stop_and_transcribe_inner(&state, true, None)
            .await
            .unwrap_err();

        assert!(error.contains("not recording"));
        let store = state.store.lock().unwrap();
        let store = store.as_ref().unwrap();
        let sessions = store.list_sessions(1).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].status, SessionStatus::Failed);
        let attempts = store
            .list_dictation_attempts(sessions[0].id, MAX_ATTEMPT_PAGE_SIZE, None)
            .unwrap();
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].status, AttemptStatus::Failed);
        assert_eq!(attempts[0].failed_stage, Some(PipelineStage::Capture));
    }

    #[test]
    fn silero_model_path_prefers_configured_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("silero_vad.onnx");
        std::fs::write(&model, b"model").unwrap();
        let vad = VadConfig {
            silero_model_path: model.to_string_lossy().into_owned(),
            ..VadConfig::default()
        };
        assert_eq!(resolve_silero_model_path(&vad), Some(model));
    }

    #[test]
    fn silero_model_path_rejects_missing_configured_file() {
        // An explicit but wrong path must not silently fall through to the
        // shared install — surfacing the typo beats picking another model.
        let vad = VadConfig {
            silero_model_path: "/nonexistent/silero_vad.onnx".into(),
            ..VadConfig::default()
        };
        assert_eq!(resolve_silero_model_path(&vad), None);
    }

    /// INV-1806 A3: the sauc realtime text pipeline end to end — a final
    /// transcript with the injected dictionary echoed after a pause, a
    /// contrast pass without the terms, echo gone, spoken tail kept.
    #[test]
    fn realtime_echo_pipeline_removes_only_unspoken_terms() {
        let hotwords: Vec<String> = ["Lumen", "Tauri", "sherpa-onnx", "欧阳明远"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let text = "我们下周三开会讨论预算，问了欧阳明远。嗯。Lumen、Tauri、sherpa-onnx。";
        let run = lumen_dictionary::detect_term_echo(text, &hotwords)
            .expect("echo run detected in realtime transcript");
        // Contrast pass (no hot words injected) heard the person and the
        // sentence-final term, not the echoed list.
        let contrast = "我们下周三开会讨论预算，问了欧阳明远 Lumen";
        let cleaned = realtime_echo_clean(text, &run, contrast);
        assert_eq!(
            cleaned.text,
            "我们下周三开会讨论预算，问了欧阳明远。嗯。Lumen。"
        );
        assert_eq!(cleaned.removed, vec!["Tauri", "sherpa-onnx"]);
        assert_eq!(cleaned.kept, vec!["Lumen"]);
    }

    /// INV-1806 A4: a transcript whose chained terms were all really said
    /// is byte-for-byte unchanged — zero false deletions.
    #[test]
    fn realtime_echo_pipeline_keeps_fully_spoken_runs() {
        let hotwords: Vec<String> = ["Lumen", "Tauri"].iter().map(|s| s.to_string()).collect();
        let text = "演示开始。Lumen、Tauri。";
        let run = lumen_dictionary::detect_term_echo(text, &hotwords).unwrap();
        let cleaned = realtime_echo_clean(text, &run, "演示开始 Lumen 和 Tauri");
        assert_eq!(cleaned.text, text);
        assert!(cleaned.removed.is_empty());
    }
}
