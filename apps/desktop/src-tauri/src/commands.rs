//! Tauri IPC for store, dictionary, and edit learning (M1).

use crate::AppState;
use lumen_core::{EditSource, FocusInfo, InsertStrategy, SessionRecord, SessionStatus};
use lumen_dictionary::{candidates_from_edit, DictionaryEntry, LearnCandidate};
use lumen_platform::{default_data_dir, default_db_path};
use lumen_store::{
    ContextSnapshotRecord, DictationAttemptRecord, EditEventRecord, EditObservationRecord,
    DEFAULT_ATTEMPT_PAGE_SIZE,
};
use serde::{Deserialize, Serialize};
use tauri::State;
use uuid::Uuid;

fn with_store<T>(
    state: &State<'_, AppState>,
    f: impl FnOnce(&lumen_store::Store) -> Result<T, String>,
) -> Result<T, String> {
    let guard = state
        .store
        .lock()
        .map_err(|_| "store lock poisoned".to_string())?;
    let store = guard
        .as_ref()
        .ok_or_else(|| "database not available".to_string())?;
    f(store)
}

#[derive(Debug, Serialize)]
pub struct Health {
    pub app: String,
    pub version: String,
    pub data_dir: String,
    pub db_path: String,
    pub db_ok: bool,
    pub session_count: u32,
    pub dictionary_count: u32,
    pub sensevoice_ready: bool,
    pub qwen_ready: bool,
    pub whisper_ready: bool,
    pub active_asr_ready: bool,
    pub active_asr_label: String,
    pub recording: bool,
    pub corrector_enabled: bool,
    pub corrector_label: String,
}

#[tauri::command]
pub fn app_health(state: State<'_, AppState>) -> Health {
    let (db_ok, session_count, dictionary_count) = match state.store.lock() {
        Ok(g) => match g.as_ref() {
            Some(s) => {
                let sc = s.list_sessions(10_000).map(|v| v.len() as u32).unwrap_or(0);
                let dc = s.list_dictionary().map(|v| v.len() as u32).unwrap_or(0);
                (true, sc, dc)
            }
            None => (false, 0, 0),
        },
        Err(_) => (false, 0, 0),
    };

    let asr = crate::dictation::asr_status_from(&state);
    let (corrector_enabled, corrector_label) = match state.config.lock() {
        Ok(c) => (c.corrector.enabled, crate::corrector_svc::engine_label(&c)),
        Err(_) => (false, "unknown".into()),
    };

    Health {
        app: "Lumen ASR".into(),
        version: env!("LUMEN_DESKTOP_VERSION").into(),
        data_dir: default_data_dir().display().to_string(),
        db_path: default_db_path().display().to_string(),
        db_ok,
        session_count,
        dictionary_count,
        sensevoice_ready: asr.sensevoice.ready,
        qwen_ready: asr.qwen.ready,
        whisper_ready: asr.whisper.ready,
        active_asr_ready: asr.active_ready,
        active_asr_label: asr.provider_label,
        recording: state.audio.is_recording(),
        corrector_enabled,
        corrector_label,
    }
}

/// Visible build identity, so users can confirm which source a running build
/// came from (dev builds otherwise report a constant `0.1.0` with no sha).
#[derive(Debug, Serialize)]
pub struct BuildInfo {
    /// Desktop version shared with the installed bundle and CLI.
    pub version: String,
    /// Git short sha at build time, or `"unknown"` when git was unavailable.
    pub git_sha: String,
    /// UTC build timestamp, e.g. `2026-07-29 14:03 UTC`.
    pub build_time: String,
}

#[tauri::command]
pub fn build_info() -> BuildInfo {
    BuildInfo {
        version: env!("LUMEN_DESKTOP_VERSION").into(),
        git_sha: env!("LUMEN_GIT_SHA").into(),
        build_time: env!("LUMEN_BUILD_TIME").into(),
    }
}

// ── Sessions ──────────────────────────────────────────────────────────────

#[tauri::command]
pub async fn dictation_performance(
    state: State<'_, AppState>,
    hours: u32,
) -> Result<Vec<lumen_store::PerformanceRow>, String> {
    let since = chrono::Utc::now() - chrono::Duration::hours(hours.clamp(1, 2160) as i64);
    with_store(&state, |store| {
        store
            .dictation_performance(since)
            .map_err(|e| e.to_string())
    })
}

#[tauri::command]
pub fn list_sessions(
    state: State<'_, AppState>,
    limit: Option<u32>,
) -> Result<Vec<SessionRecord>, String> {
    let limit = limit.unwrap_or(50).clamp(1, 500);
    with_store(&state, |s| {
        s.list_history_sessions(limit)
            .map_err(|error| error.to_string())
    })
}

#[tauri::command]
pub fn get_session(
    state: State<'_, AppState>,
    id: String,
) -> Result<Option<SessionRecord>, String> {
    let id = Uuid::parse_str(&id).map_err(|e| e.to_string())?;
    with_store(&state, |s| s.get_session(id).map_err(|e| e.to_string()))
}

#[tauri::command]
pub fn list_session_attempts(
    state: State<'_, AppState>,
    session_id: String,
    limit: Option<u32>,
    before_ordinal: Option<u32>,
) -> Result<Vec<DictationAttemptRecord>, String> {
    let id = Uuid::parse_str(&session_id).map_err(|e| e.to_string())?;
    with_store(&state, |store| {
        store
            .list_dictation_attempts(
                id,
                limit.unwrap_or(DEFAULT_ATTEMPT_PAGE_SIZE),
                before_ordinal,
            )
            .map_err(|error| error.to_string())
    })
}

#[tauri::command]
pub fn list_context_snapshots(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<Vec<ContextSnapshotRecord>, String> {
    let id = Uuid::parse_str(&session_id).map_err(|error| error.to_string())?;
    with_store(&state, |store| {
        store
            .list_context_snapshots(id)
            .map_err(|error| error.to_string())
    })
}

#[tauri::command]
pub fn delete_session(state: State<'_, AppState>, id: String) -> Result<bool, String> {
    let id = Uuid::parse_str(&id).map_err(|e| e.to_string())?;
    with_store(&state, |store| {
        crate::delete_session_with_artifacts(store, &default_data_dir(), id)
    })
}

/// Export one session as a pretty-printed `lumen-transcript.v1` JSON string.
///
/// Duration is probed from the session WAV when it still exists; otherwise
/// the export degrades gracefully (no `media` block, zero-length segment).
#[tauri::command]
pub fn export_session_transcript(state: State<'_, AppState>, id: String) -> Result<String, String> {
    let id = Uuid::parse_str(&id).map_err(|e| e.to_string())?;
    let record = with_store(&state, |s| s.get_session(id).map_err(|e| e.to_string()))?
        .ok_or_else(|| "session not found".to_string())?;
    let mut transcript = lumen_core::export_session_transcript(&record);
    if let Some(provenance) = transcript.provenance.as_mut() {
        provenance.app_version = Some(env!("LUMEN_DESKTOP_VERSION").into());
    }
    transcript
        .to_json_string_pretty()
        .map_err(|e| e.to_string())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateSessionInput {
    pub asr_raw: Option<String>,
    pub corrected: Option<String>,
    pub pasted: Option<String>,
    pub focused_app: Option<String>,
    /// When true, also record an edit event if asr/corrected differ from pasted.
    pub record_edit_if_changed: Option<bool>,
}

/// Save a completed (or partial) session — used by sample seed and the dictation loop.
#[tauri::command]
pub fn save_session(
    state: State<'_, AppState>,
    input: CreateSessionInput,
) -> Result<SessionRecord, String> {
    let mut rec = SessionRecord::new();
    rec.status = SessionStatus::Completed;
    rec.insert_strategy = InsertStrategy::CopyOnly;
    rec.asr_engine = Some("manual".into());
    rec.corrector_engine = Some("none".into());
    rec.asr_raw = input.asr_raw.clone();
    rec.corrected = input.corrected.clone();
    rec.pasted = input
        .pasted
        .clone()
        .or_else(|| input.corrected.clone())
        .or_else(|| input.asr_raw.clone());
    rec.focus = FocusInfo {
        app_name: input.focused_app,
        bundle_id: None,
        window_title: None,
    };

    with_store(&state, |s| {
        s.save_session(&rec).map_err(|e| e.to_string())?;

        if input.record_edit_if_changed.unwrap_or(false) {
            let before = rec
                .corrected
                .clone()
                .or_else(|| rec.asr_raw.clone())
                .unwrap_or_default();
            let after = rec.pasted.clone().unwrap_or_default();
            if !before.is_empty() && before != after {
                s.add_edit_event(rec.id, EditSource::PreInsertUi, &before, &after)
                    .map_err(|e| e.to_string())?;
            }
        }
        Ok(rec)
    })
}

/// Seed one sample history row for empty-state UI testing.
#[tauri::command]
pub fn seed_demo_session(state: State<'_, AppState>) -> Result<SessionRecord, String> {
    save_session(
        state,
        CreateSessionInput {
            asr_raw: Some("你好  世界 用脱肯鉴权".into()),
            corrected: Some("你好，世界。用 Token 鉴权。".into()),
            pasted: Some("你好，世界。用 Token 鉴权。".into()),
            focused_app: Some("Notes".into()),
            record_edit_if_changed: Some(false),
        },
    )
}

// ── Edit events & learning ────────────────────────────────────────────────

#[tauri::command]
pub fn list_edit_events(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<Vec<EditEventRecord>, String> {
    let id = Uuid::parse_str(&session_id).map_err(|e| e.to_string())?;
    with_store(&state, |s| {
        s.list_edit_events(id).map_err(|e| e.to_string())
    })
}

#[tauri::command]
pub fn list_edit_observations(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<Vec<EditObservationRecord>, String> {
    let id = Uuid::parse_str(&session_id).map_err(|error| error.to_string())?;
    with_store(&state, |store| {
        store
            .list_edit_observations(id)
            .map_err(|error| error.to_string())
    })
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordEditInput {
    pub session_id: String,
    pub before_text: String,
    pub after_text: String,
    /// pre_insert_ui | post_paste_ax | post_paste_pane | manual
    pub source: Option<String>,
}

#[tauri::command]
pub fn record_edit_event(
    state: State<'_, AppState>,
    input: RecordEditInput,
) -> Result<String, String> {
    let session_id = Uuid::parse_str(&input.session_id).map_err(|e| e.to_string())?;
    let source = match input.source.as_deref() {
        Some("post_paste_ax") => EditSource::PostPasteAx,
        Some("post_paste_pane") => EditSource::PostPastePane,
        Some("manual") => EditSource::Manual,
        _ => EditSource::PreInsertUi,
    };
    with_store(&state, |s| {
        // Ensure session exists
        if s.get_session(session_id)
            .map_err(|e| e.to_string())?
            .is_none()
        {
            return Err("session not found".into());
        }
        s.add_edit_event(session_id, source, &input.before_text, &input.after_text)
            .map(|id| id.to_string())
            .map_err(|e| e.to_string())
    })
}

#[tauri::command]
pub fn suggest_from_edit(before: String, after: String) -> Vec<LearnCandidate> {
    candidates_from_edit(&before, &after)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfirmLearnInput {
    pub kind: String, // term | replacement
    pub term: Option<String>,
    pub from_text: Option<String>,
    pub to_text: Option<String>,
    /// Optional session to attach an edit_event audit trail.
    pub session_id: Option<String>,
    pub before_text: Option<String>,
    pub after_text: Option<String>,
    /// Durable proposal to confirm atomically with the dictionary write.
    pub proposal_id: Option<String>,
}

#[tauri::command]
pub fn confirm_learn(
    state: State<'_, AppState>,
    input: ConfirmLearnInput,
) -> Result<DictionaryEntry, String> {
    let proposal_id = input
        .proposal_id
        .as_deref()
        .map(Uuid::parse_str)
        .transpose()
        .map_err(|error| error.to_string())?;
    let mut entry = match input.kind.as_str() {
        "replacement" => {
            let from = input
                .from_text
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "from_text required for replacement".to_string())?;
            let to = input
                .to_text
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "to_text required for replacement".to_string())?;
            let mut e = DictionaryEntry::replacement(from, to);
            e.source = lumen_core::DictEntrySource::Learned;
            e
        }
        "term" => {
            let term = input
                .term
                .or(input.to_text)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "term required".to_string())?;
            let mut e = DictionaryEntry::term(term);
            e.source = lumen_core::DictEntrySource::Learned;
            e
        }
        other => return Err(format!("unknown kind: {other}")),
    };

    // Manual add from settings still uses confirmed=true via constructors.
    entry.confirmed = true;

    with_store(&state, |s| {
        if let Some(proposal_id) = proposal_id {
            let confirmed = s
                .confirm_edit_learning_proposal(proposal_id, &entry)
                .map_err(|error| error.to_string())?;
            if !confirmed {
                return Err("learning proposal is no longer pending".into());
            }
        } else {
            s.upsert_dictionary_entry(&entry)
                .map_err(|error| error.to_string())?;
        }
        if let (Some(sid), Some(before), Some(after)) = (
            input.session_id.as_ref(),
            input.before_text.as_ref(),
            input.after_text.as_ref(),
        ) {
            if let Ok(uuid) = Uuid::parse_str(sid) {
                if s.get_session(uuid).ok().flatten().is_some() && before != after {
                    let _ = s.add_edit_event(uuid, EditSource::Manual, before, after);
                }
            }
        }
        Ok(entry)
    })
}

// ── Dictionary CRUD ───────────────────────────────────────────────────────

#[tauri::command]
pub fn list_dictionary(state: State<'_, AppState>) -> Result<Vec<DictionaryEntry>, String> {
    with_store(&state, |s| s.list_dictionary().map_err(|e| e.to_string()))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddTermInput {
    pub term: String,
}

#[tauri::command]
pub fn add_dictionary_term(
    state: State<'_, AppState>,
    input: AddTermInput,
) -> Result<DictionaryEntry, String> {
    let term = input.term.trim();
    if term.is_empty() {
        return Err("term cannot be empty".into());
    }
    let entry = DictionaryEntry::term(term);
    with_store(&state, |s| {
        s.upsert_dictionary_entry(&entry)
            .map_err(|e| e.to_string())?;
        Ok(entry)
    })
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddReplacementInput {
    pub from_text: String,
    pub to_text: String,
}

#[tauri::command]
pub fn add_dictionary_replacement(
    state: State<'_, AppState>,
    input: AddReplacementInput,
) -> Result<DictionaryEntry, String> {
    let from = input.from_text.trim();
    let to = input.to_text.trim();
    if from.is_empty() || to.is_empty() {
        return Err("from_text and to_text required".into());
    }
    let entry = DictionaryEntry::replacement(from, to);
    with_store(&state, |s| {
        s.upsert_dictionary_entry(&entry)
            .map_err(|e| e.to_string())?;
        Ok(entry)
    })
}

#[tauri::command]
pub fn delete_dictionary_entry(state: State<'_, AppState>, id: String) -> Result<(), String> {
    let id = Uuid::parse_str(&id).map_err(|e| e.to_string())?;
    with_store(&state, |s| {
        s.delete_dictionary_entry(id).map_err(|e| e.to_string())
    })
}

// ── Reveal audio in folder ────────────────────────────────────────────────

/// Reveal a session or meeting audio file in the platform file manager
/// (Finder on macOS, Explorer on Windows). The path never crosses the IPC
/// boundary: it is resolved from the database by id, and only files inside
/// Lumen's own data directory are ever revealed.
#[tauri::command]
pub fn reveal_audio_in_folder(
    state: State<'_, AppState>,
    kind: String,
    id: String,
) -> Result<(), String> {
    let id = Uuid::parse_str(&id).map_err(|e| e.to_string())?;
    let path = match kind.as_str() {
        "session" => {
            let rec = with_store(&state, |s| {
                s.get_session(id)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| "session not found".to_string())
            })?;
            rec.audio_path
                .ok_or_else(|| "此会话没有保存音频".to_string())?
        }
        "meeting" => {
            let meeting = with_store(&state, |s| {
                s.get_meeting(id)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| "meeting not found".to_string())
            })?;
            meeting
                .audio_path
                .or(meeting.system_audio_path)
                .ok_or_else(|| "此会议没有保存音频".to_string())?
        }
        other => return Err(format!("unknown audio kind: {other}")),
    };

    let path = std::path::Path::new(&path);
    if !is_app_owned_audio(path) || !path.is_file() {
        return Err("音频文件不存在或不在 Lumen 数据目录中".to_string());
    }
    reveal_in_file_manager(path)
}

/// Prove the stored path resolves to a real file inside the app data
/// directory (guards against tampered rows in the database).
fn is_app_owned_audio(path: &std::path::Path) -> bool {
    let Ok(data_dir) = default_data_dir().canonicalize() else {
        return false;
    };
    matches!(path.canonicalize(), Ok(resolved) if resolved.starts_with(&data_dir))
}

pub fn reveal_in_file_manager(path: &std::path::Path) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg("-R")
            .arg(path)
            .spawn()
            .map(|_| ())
            .map_err(|error| format!("打开文件夹失败：{error}"))
    }
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer.exe")
            .arg(format!("/select,{}", path.display()))
            .spawn()
            .map(|_| ())
            .map_err(|error| format!("打开文件夹失败：{error}"))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = path;
        Err("当前平台不支持打开文件夹".into())
    }
}

// ── INV-1804: history batch export + retention ─────────────────────────────

#[derive(Debug, Clone, serde::Serialize)]
pub struct HistoryExportOutcome {
    pub path: String,
    pub sessions: usize,
    pub bytes: usize,
}

fn first_words(text: &str, max_chars: usize) -> String {
    let clean: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    clean.chars().take(max_chars).collect()
}

/// Export the dictation history to one file. `format`: "md" (human-readable,
/// 清理前后 per session) or "jsonl" (one full session record per line,
/// machine-readable). `scope`: "all" | "dictation" — meetings keep their
/// per-meeting export (`export_meeting_file`); no audio is included.
#[tauri::command]
pub fn export_history(
    state: State<'_, AppState>,
    target: String,
    format: String,
    scope: String,
) -> Result<HistoryExportOutcome, String> {
    if !matches!(scope.as_str(), "all" | "dictation") {
        return Err(format!(
            "scope `{scope}` not supported for batch export — meetings use per-meeting export"
        ));
    }
    let sessions = with_store(&state, |s| {
        s.list_sessions(100_000).map_err(|e| e.to_string())
    })?;
    let content = match format.as_str() {
        "jsonl" => {
            let mut out = String::new();
            for rec in &sessions {
                out.push_str(&serde_json::to_string(rec).map_err(|e| e.to_string())?);
                out.push('\n');
            }
            out
        }
        "md" => {
            let mut out = String::from("# Lumen ASR 历史导出\n\n");
            for rec in &sessions {
                let title = first_words(rec.asr_raw.as_deref().unwrap_or("(无文本)"), 12);
                out.push_str(&format!(
                    "## {} · {}\n\n- 引擎：{} / 修正：{}\n- 状态：{}\n\n**清理前**：{}\n\n**清理后**：{}\n\n---\n\n",
                    rec.created_at.format("%Y-%m-%d %H:%M"),
                    title,
                    rec.asr_engine.as_deref().unwrap_or("-"),
                    rec.corrector_engine.as_deref().unwrap_or("-"),
                    serde_json::to_string(&rec.status).unwrap_or_default(),
                    rec.asr_raw.as_deref().unwrap_or(""),
                    rec.pasted.as_deref().or(rec.corrected.as_deref()).unwrap_or(""),
                ));
            }
            out
        }
        other => return Err(format!("format `{other}` must be md or jsonl")),
    };
    std::fs::write(&target, content.as_bytes()).map_err(|e| e.to_string())?;
    Ok(HistoryExportOutcome {
        path: target,
        sessions: sessions.len(),
        bytes: content.len(),
    })
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct HistoryRetentionPreview {
    pub would_delete: usize,
}

/// How many sessions the configured retention policy would delete now.
#[tauri::command]
pub fn history_retention_preview(
    state: State<'_, AppState>,
) -> Result<HistoryRetentionPreview, String> {
    let policy = history_policy_from_config(&state);
    let now = chrono::Utc::now();
    with_store(&state, |s| {
        Ok(HistoryRetentionPreview {
            would_delete: s
                .retention_candidates(&policy, now)
                .map_err(|e| e.to_string())?
                .len(),
        })
    })
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct HistoryRetentionApplied {
    pub deleted: usize,
}

/// Apply the configured retention policy: delete the candidate rows with
/// their artifacts (audio files included). Audit-logged.
#[tauri::command]
pub fn history_retention_apply(
    state: State<'_, AppState>,
) -> Result<HistoryRetentionApplied, String> {
    let policy = history_policy_from_config(&state);
    let now = chrono::Utc::now();
    let ids = with_store(&state, |s| {
        s.retention_candidates(&policy, now)
            .map_err(|e| e.to_string())
    })?;
    let data_dir = lumen_platform::default_data_dir();
    let mut deleted = 0usize;
    with_store(&state, |store| -> Result<(), String> {
        for id in &ids {
            if crate::delete_session_with_artifacts(store, &data_dir, *id)? {
                deleted += 1;
            }
        }
        Ok(())
    })?;
    let _ = &state;
    tracing::info!(
        deleted,
        candidates = ids.len(),
        max_age_days = ?policy.max_age_days,
        max_sessions = ?policy.max_sessions,
        "history retention applied (INV-1804)"
    );
    Ok(HistoryRetentionApplied { deleted })
}

fn history_policy_from_config(state: &State<'_, AppState>) -> lumen_store::RetentionPolicy {
    let cfg = state.config.lock().unwrap_or_else(|e| e.into_inner());
    lumen_store::RetentionPolicy {
        max_age_days: cfg.history.retention_days,
        max_sessions: cfg.history.max_sessions,
    }
}
