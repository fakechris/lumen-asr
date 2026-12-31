//! SQLite store for Lumen ASR.

mod meeting;
mod meeting_search;
mod performance;
mod schema;
pub use performance::PerformanceRow;

pub use meeting::{EnrollConflictRecord, NewEnrollConflict};
pub use meeting_search::{
    MeetingRecallHit, MeetingSearchField, MeetingSearchHit, RECALL_MAX_SEGMENTS,
    SEARCH_SNIPPET_MARK_END, SEARCH_SNIPPET_MARK_START,
};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use lumen_core::{
    AsrRuntimeDiagnostics, DictEntryKind, DictEntrySource, EditSource, FocusInfo, InsertStrategy,
    SessionRecord, SessionStatus,
};
use lumen_dictionary::DictionaryEntry;
use lumen_edit_learning::{
    EditRevisionRecord, EditSessionRecord, EditSessionState, FeedbackNotice, LearningProposalRecord,
};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;
use uuid::Uuid;

const SQLITE_BUSY_TIMEOUT: Duration = Duration::from_secs(5);
pub const SHORT_SILENT_CAPTURE_MAX_MS: u64 = 2_000;
pub(crate) const LEGACY_EMPTY_CAPTURE_MESSAGE: &str =
    "no audio captured (0 samples) — hold longer or check mic";
pub const DEFAULT_ATTEMPT_PAGE_SIZE: u32 = 100;
pub const MAX_ATTEMPT_PAGE_SIZE: u32 = 500;
pub const MAX_FEEDBACK_PAGE_SIZE: u32 = 500;
pub const EDIT_LEARNING_PARENT_NOT_READY: &str = "edit-learning parent attempt not ready";

/// One user edit associated with a session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditEventRecord {
    pub id: Uuid,
    pub session_id: Uuid,
    pub source: EditSource,
    pub before_text: String,
    pub after_text: String,
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub attribution: EditAttribution,
}

/// Evidence tying an edit to one dictation attempt and one focused control.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct EditAttribution {
    pub schema_version: u32,
    pub attempt_id: Option<Uuid>,
    pub target_app_name: Option<String>,
    pub target_bundle_id: Option<String>,
    pub observer: Option<String>,
    pub target_fingerprint_hash: Option<String>,
    pub field_before_hash: Option<String>,
    pub field_after_hash: Option<String>,
    pub status: String,
}

impl Default for EditAttribution {
    fn default() -> Self {
        Self {
            schema_version: 1,
            attempt_id: None,
            target_app_name: None,
            target_bundle_id: None,
            observer: None,
            target_fingerprint_hash: None,
            field_before_hash: None,
            field_after_hash: None,
            status: "unattributed".into(),
        }
    }
}

/// Terminal outcome of the post-insert observation protocol. Unlike an edit
/// event, this record also exists when no edit was captured or tracking failed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EditObservationRecord {
    pub id: Uuid,
    pub session_id: Uuid,
    pub attempt_id: Uuid,
    pub source: String,
    pub status: String,
    pub end_reason: String,
    pub target_app_name: Option<String>,
    pub target_bundle_id: Option<String>,
    pub target_fingerprint_hash: Option<String>,
    pub inserted_text_hash: String,
    pub field_initial_hash: Option<String>,
    pub field_final_hash: Option<String>,
    pub normalized_edit_distance: Option<f64>,
    pub started_at: DateTime<Utc>,
    pub completed_at: DateTime<Utc>,
    pub edit_event_id: Option<Uuid>,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AttemptStatus {
    #[default]
    InProgress,
    Completed,
    Failed,
    #[serde(other)]
    Unknown,
}

impl AttemptStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
        }
    }
}

fn parse_attempt_status(value: &str) -> AttemptStatus {
    match value {
        "completed" => AttemptStatus::Completed,
        "failed" => AttemptStatus::Failed,
        "in_progress" => AttemptStatus::InProgress,
        _ => AttemptStatus::Unknown,
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PipelineStage {
    Capture,
    Preprocess,
    Asr,
    Enhancement,
    Corrector,
    Insert,
    #[serde(other)]
    Unknown,
}

impl PipelineStage {
    fn as_str(self) -> &'static str {
        match self {
            Self::Capture => "capture",
            Self::Preprocess => "preprocess",
            Self::Asr => "asr",
            Self::Enhancement => "enhancement",
            Self::Corrector => "corrector",
            Self::Insert => "insert",
            Self::Unknown => "unknown",
        }
    }
}

fn parse_pipeline_stage(value: &str) -> Option<PipelineStage> {
    match value {
        "capture" => Some(PipelineStage::Capture),
        "preprocess" => Some(PipelineStage::Preprocess),
        "asr" => Some(PipelineStage::Asr),
        "enhancement" => Some(PipelineStage::Enhancement),
        "corrector" => Some(PipelineStage::Corrector),
        "insert" => Some(PipelineStage::Insert),
        _ => Some(PipelineStage::Unknown),
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EnhancementMode {
    #[default]
    None,
    /// Legacy: produced by the removed MLX Qwen shadow pass. Kept so older
    /// persisted attempts still deserialize; new attempts never set it.
    QwenShadow,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PipelineIssueKind {
    Fallback,
    InputUnavailable,
    AbsoluteSilence,
    ClipboardFailure,
    InjectionFailure,
    /// The corrector's answer was adopted although something was odd about
    /// it, such as a translation far longer or shorter than its input.
    OutputWarning,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InsertionOutcome {
    #[default]
    NotRequested,
    Copied,
    Sent,
    Blocked,
    Inserted,
    Failed,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PipelineIdentity {
    pub schema_version: u32,
    pub asr_provider: String,
    pub asr_engine: String,
    pub asr_model: Option<String>,
    pub asr_model_revision: Option<String>,
    pub corrector_provider: String,
    pub corrector_engine: String,
    pub corrector_model: Option<String>,
    pub prompt_hash: Option<String>,
    pub prompt_hash_algorithm: Option<String>,
    pub temperature: Option<f64>,
    pub dictionary_context_hash: Option<String>,
    pub dictionary_context_hash_algorithm: Option<String>,
    /// Terms injected into the corrector prompt (covered by the hash).
    pub dictionary_term_count: u32,
    /// Replacement rules injected into the corrector prompt (covered by the hash).
    pub dictionary_replacement_count: u32,
    /// Confirmed terms available before the prompt budget selected a subset.
    /// Zero on records written before the budget existed.
    pub dictionary_total_term_count: u32,
    /// Confirmed replacement rules available before the prompt budget.
    /// Zero on records written before the budget existed.
    pub dictionary_total_replacement_count: u32,
    pub enhancement_mode: EnhancementMode,
}

impl Default for PipelineIdentity {
    fn default() -> Self {
        Self {
            schema_version: 2,
            asr_provider: String::new(),
            asr_engine: String::new(),
            asr_model: None,
            asr_model_revision: None,
            corrector_provider: String::new(),
            corrector_engine: String::new(),
            corrector_model: None,
            prompt_hash: None,
            prompt_hash_algorithm: None,
            temperature: None,
            dictionary_context_hash: None,
            dictionary_context_hash_algorithm: None,
            dictionary_term_count: 0,
            dictionary_replacement_count: 0,
            dictionary_total_term_count: 0,
            dictionary_total_replacement_count: 0,
            enhancement_mode: EnhancementMode::None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PipelineStageIssue {
    pub stage: PipelineStage,
    pub kind: PipelineIssueKind,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ContextSnapshotRecord {
    pub capture_id: Uuid,
    pub session_id: Uuid,
    pub revision: u64,
    pub schema_version: u32,
    pub profile: String,
    pub target_generation: u64,
    pub started_at: DateTime<Utc>,
    pub frozen_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
    pub manifest_path: String,
    pub source_presence_bitmap: u64,
    pub source_status_json: String,
    pub sanitized_hash: String,
    pub encryption: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionArtifactPaths {
    pub session_id: Uuid,
    pub audio_path: Option<String>,
    pub context_artifacts: Vec<ContextArtifactPath>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextArtifactPath {
    pub capture_id: Uuid,
    pub manifest_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpiredContextCapture {
    pub capture_id: Uuid,
    pub manifest_paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionArtifactBatch {
    pub artifacts: Vec<SessionArtifactPaths>,
    pub last_scanned_session_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ContextInputRef {
    pub capture_id: Uuid,
    pub revision: u64,
    pub snapshot_hash: String,
    pub context_schema_version: u32,
    pub capture_profile: String,
    pub source_presence_bitmap: u64,
    pub source_status_summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ContextStageUsage {
    pub stage: PipelineStage,
    pub sources: Vec<String>,
    pub projection_schema_version: u32,
    pub projection_path: Option<String>,
    pub projection_hash: Option<String>,
    pub projection_chars: u32,
    pub captured: bool,
    pub selected: bool,
    pub consumed: bool,
    pub sent: bool,
    pub not_used_reason: Option<String>,
}

impl Default for ContextStageUsage {
    fn default() -> Self {
        Self {
            stage: PipelineStage::Unknown,
            sources: Vec::new(),
            projection_schema_version: 1,
            projection_path: None,
            projection_hash: None,
            projection_chars: 0,
            captured: false,
            selected: false,
            consumed: false,
            sent: false,
            not_used_reason: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PipelineInputs {
    pub schema_version: u32,
    pub context: Option<ContextInputRef>,
    pub stage_usages: Vec<ContextStageUsage>,
}

impl Default for PipelineInputs {
    fn default() -> Self {
        Self {
            schema_version: 1,
            context: None,
            stage_usages: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct PipelineMetrics {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timing: Option<lumen_core::performance::DictationTiming>,
    pub schema_version: u32,
    pub audio_duration_ms: u64,
    pub preprocess_ms: f64,
    pub asr_ms: f64,
    pub enhancement_ms: f64,
    pub corrector_ms: f64,
    pub insert_ms: f64,
    pub total_ms: f64,
    pub asr_rtf: Option<f64>,
    pub asr_worker_reused: Option<bool>,
    pub asr_runtime: Option<AsrRuntimeDiagnostics>,
    pub corrector_fallback: bool,
    /// Model text kept when an integrity check rejected it. Absent on older rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub corrector_candidate: Option<String>,
    pub insertion_outcome: InsertionOutcome,
    /// Compatibility field derived from `insertion_outcome`.
    pub insert_succeeded: bool,
    pub stage_issues: Vec<PipelineStageIssue>,
}

#[derive(Deserialize)]
#[serde(default)]
struct PipelineMetricsDeserialize {
    timing: Option<lumen_core::performance::DictationTiming>,
    schema_version: u32,
    audio_duration_ms: u64,
    preprocess_ms: f64,
    asr_ms: f64,
    enhancement_ms: f64,
    corrector_ms: f64,
    insert_ms: f64,
    total_ms: f64,
    asr_rtf: Option<f64>,
    asr_worker_reused: Option<bool>,
    asr_runtime: Option<AsrRuntimeDiagnostics>,
    corrector_fallback: bool,
    #[serde(default)]
    corrector_candidate: Option<String>,
    insertion_outcome: Option<InsertionOutcome>,
    insert_succeeded: bool,
    stage_issues: Vec<PipelineStageIssue>,
}

impl Default for PipelineMetricsDeserialize {
    fn default() -> Self {
        let current = PipelineMetrics::default();
        Self {
            timing: None,
            schema_version: current.schema_version,
            audio_duration_ms: current.audio_duration_ms,
            preprocess_ms: current.preprocess_ms,
            asr_ms: current.asr_ms,
            enhancement_ms: current.enhancement_ms,
            corrector_ms: current.corrector_ms,
            insert_ms: current.insert_ms,
            total_ms: current.total_ms,
            asr_rtf: current.asr_rtf,
            asr_worker_reused: current.asr_worker_reused,
            asr_runtime: current.asr_runtime,
            corrector_fallback: current.corrector_fallback,
            corrector_candidate: current.corrector_candidate,
            insertion_outcome: None,
            insert_succeeded: current.insert_succeeded,
            stage_issues: current.stage_issues,
        }
    }
}

impl<'de> Deserialize<'de> for PipelineMetrics {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = PipelineMetricsDeserialize::deserialize(deserializer)?;
        let insertion_outcome = value.insertion_outcome.unwrap_or_else(|| {
            if value.insert_succeeded {
                InsertionOutcome::Inserted
            } else {
                InsertionOutcome::Unknown
            }
        });
        Ok(Self {
            timing: value.timing,
            schema_version: value.schema_version,
            audio_duration_ms: value.audio_duration_ms,
            preprocess_ms: value.preprocess_ms,
            asr_ms: value.asr_ms,
            enhancement_ms: value.enhancement_ms,
            corrector_ms: value.corrector_ms,
            insert_ms: value.insert_ms,
            total_ms: value.total_ms,
            asr_rtf: value.asr_rtf,
            asr_worker_reused: value.asr_worker_reused,
            asr_runtime: value.asr_runtime,
            corrector_fallback: value.corrector_fallback,
            corrector_candidate: value.corrector_candidate,
            insertion_outcome,
            insert_succeeded: insertion_outcome == InsertionOutcome::Inserted,
            stage_issues: value.stage_issues,
        })
    }
}

impl Default for PipelineMetrics {
    fn default() -> Self {
        Self {
            timing: None,
            schema_version: 3,
            audio_duration_ms: 0,
            preprocess_ms: 0.0,
            asr_ms: 0.0,
            enhancement_ms: 0.0,
            corrector_ms: 0.0,
            insert_ms: 0.0,
            total_ms: 0.0,
            asr_rtf: None,
            asr_worker_reused: None,
            asr_runtime: None,
            corrector_fallback: false,
            corrector_candidate: None,
            insertion_outcome: InsertionOutcome::NotRequested,
            insert_succeeded: false,
            stage_issues: Vec::new(),
        }
    }
}

impl PipelineMetrics {
    pub fn set_asr_rtf(&mut self) {
        self.asr_rtf =
            (self.audio_duration_ms > 0).then(|| self.asr_ms / self.audio_duration_ms as f64);
    }

    pub fn set_insertion_outcome(&mut self, outcome: InsertionOutcome) {
        self.insertion_outcome = outcome;
        self.insert_succeeded = outcome == InsertionOutcome::Inserted;
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DictationAttemptRecord {
    pub id: Uuid,
    pub session_id: Uuid,
    pub attempt_ordinal: u32,
    pub created_at: DateTime<Utc>,
    pub asr_raw: Option<String>,
    pub asr_enhanced: Option<String>,
    pub corrected: Option<String>,
    pub inserted: Option<String>,
    pub pipeline_identity: PipelineIdentity,
    pub pipeline_metrics: PipelineMetrics,
    pub pipeline_inputs: PipelineInputs,
    pub status: AttemptStatus,
    pub failed_stage: Option<PipelineStage>,
    pub failure_message: Option<String>,
    pub supersedes_attempt_id: Option<Uuid>,
}

impl DictationAttemptRecord {
    pub fn new(session_id: Uuid) -> Self {
        Self {
            id: Uuid::new_v4(),
            session_id,
            attempt_ordinal: 0,
            created_at: Utc::now(),
            asr_raw: None,
            asr_enhanced: None,
            corrected: None,
            inserted: None,
            pipeline_identity: PipelineIdentity::default(),
            pipeline_metrics: PipelineMetrics::default(),
            pipeline_inputs: PipelineInputs::default(),
            status: AttemptStatus::InProgress,
            failed_stage: None,
            failure_message: None,
            supersedes_attempt_id: None,
        }
    }
}

pub struct Store {
    conn: Connection,
    path: PathBuf,
}

impl Store {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn =
            Connection::open(&path).with_context(|| format!("open db {}", path.display()))?;
        conn.busy_timeout(SQLITE_BUSY_TIMEOUT)?;
        conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA journal_mode = WAL;")?;
        schema::migrate(&conn)?;
        Ok(Self { conn, path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn save_session(&self, rec: &SessionRecord) -> Result<()> {
        save_session_on(&self.conn, rec)?;
        Ok(())
    }

    /// Append one immutable pipeline attempt and link it to the prior attempt.
    /// A first attempt that proves a short textless absolute-silence capture is
    /// deleted with its session in the same transaction, so the returned
    /// record may no longer be queryable.
    pub fn append_dictation_attempt(
        &self,
        mut record: DictationAttemptRecord,
    ) -> Result<DictationAttemptRecord> {
        let transaction = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        record = append_dictation_attempt_on(&transaction, record)?;
        if record.attempt_ordinal == 1 {
            if let Some(session) = get_session_on(&transaction, record.session_id)? {
                apply_initial_session_retention_policy(&transaction, &session, &record)?;
            }
        }
        transaction.commit()?;
        Ok(record)
    }

    /// Persist the mutable session snapshot and its immutable attempt atomically.
    /// A first attempt that proves a short textless absolute-silence capture is
    /// deleted with its session in the same transaction, so the returned
    /// record may no longer be queryable.
    pub fn save_session_and_append_attempt(
        &self,
        session: &SessionRecord,
        record: DictationAttemptRecord,
    ) -> Result<DictationAttemptRecord> {
        if session.id != record.session_id {
            anyhow::bail!(
                "attempt session mismatch: session_id={}, attempt_session_id={}",
                session.id,
                record.session_id
            );
        }
        let transaction = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        save_session_on(&transaction, session)?;
        let record = append_dictation_attempt_on(&transaction, record)?;
        if record.attempt_ordinal == 1 {
            apply_initial_session_retention_policy(&transaction, session, &record)?;
        }
        transaction.commit()?;
        Ok(record)
    }

    pub fn list_dictation_attempts(
        &self,
        session_id: Uuid,
        limit: u32,
        before_ordinal: Option<u32>,
    ) -> Result<Vec<DictationAttemptRecord>> {
        let limit = limit.clamp(1, MAX_ATTEMPT_PAGE_SIZE);
        let mut statement = self.conn.prepare(
            r#"
            SELECT id, session_id, attempt_ordinal, created_at,
                   asr_raw, asr_enhanced, corrected, inserted,
                   pipeline_identity_json, pipeline_metrics_json, pipeline_inputs_json,
                   status, failed_stage, failure_message, supersedes_attempt_id
            FROM dictation_attempts
            WHERE session_id=?1
              AND (?2 IS NULL OR attempt_ordinal < ?2)
            ORDER BY attempt_ordinal DESC
            LIMIT ?3
            "#,
        )?;
        let rows = statement.query_map(
            params![
                session_id.to_string(),
                before_ordinal.map(i64::from),
                i64::from(limit)
            ],
            map_attempt,
        )?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn save_context_snapshot(&self, record: &ContextSnapshotRecord) -> Result<()> {
        self.conn.execute(
            r#"
            INSERT INTO context_snapshots (
              capture_id, session_id, revision, schema_version, profile,
              target_generation, started_at, frozen_at, completed_at,
              manifest_path, source_presence_bitmap, source_status_json,
              sanitized_hash, encryption, status
            ) VALUES (
              ?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15
            )
            "#,
            params![
                record.capture_id.to_string(),
                record.session_id.to_string(),
                i64::try_from(record.revision)?,
                i64::from(record.schema_version),
                record.profile,
                i64::try_from(record.target_generation)?,
                record.started_at.to_rfc3339(),
                record.frozen_at.to_rfc3339(),
                record.completed_at.map(|value| value.to_rfc3339()),
                record.manifest_path,
                i64::try_from(record.source_presence_bitmap)?,
                record.source_status_json,
                record.sanitized_hash,
                record.encryption,
                record.status,
            ],
        )?;
        Ok(())
    }

    pub fn create_edit_learning_session(&self, record: &EditSessionRecord) -> Result<()> {
        create_edit_learning_session_on(&self.conn, record)
    }

    pub fn update_edit_learning_session(&self, record: &EditSessionRecord) -> Result<()> {
        let changed = self.conn.execute(
            r#"
            UPDATE edit_sessions
            SET state=?2,
                last_seen_at=?3,
                last_edit_at=?4,
                finalized_at=?5,
                end_reason=?6,
                relocation_attempts=?7,
                revision_count=?8,
                final_edit_distance=?9
            WHERE id=?1
            "#,
            params![
                record.id.to_string(),
                record.state.as_str(),
                record.last_seen_at.to_rfc3339(),
                record.last_edit_at.map(|value| value.to_rfc3339()),
                record.finalized_at.map(|value| value.to_rfc3339()),
                record.end_reason,
                i64::from(record.relocation_attempts),
                i64::from(record.revision_count),
                record.final_edit_distance,
            ],
        )?;
        if changed != 1 {
            anyhow::bail!("edit-learning session not found: {}", record.id);
        }
        Ok(())
    }

    pub fn append_edit_learning_revision(&self, record: &EditRevisionRecord) -> Result<()> {
        self.conn.execute(
            r#"
            INSERT INTO edit_revisions (
              id, edit_session_id, ordinal, observed_at, trigger,
              after_text, after_text_hash, normalized_edit_distance,
              locator_confidence, bounded, quiescent, final_revision
            ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
            "#,
            params![
                record.id.to_string(),
                record.edit_session_id.to_string(),
                i64::from(record.ordinal),
                record.observed_at.to_rfc3339(),
                record.trigger,
                record.after_text,
                record.after_text_hash,
                record.normalized_edit_distance,
                record.locator_confidence,
                record.bounded,
                record.quiescent,
                record.final_revision,
            ],
        )?;
        Ok(())
    }

    /// Append a fresh revision and retire every older pending candidate and
    /// candidate notice for the same edit session in one transaction.
    pub fn append_edit_learning_revision_and_supersede(
        &self,
        record: &EditRevisionRecord,
    ) -> Result<Vec<Uuid>> {
        let transaction = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        transaction.execute(
            r#"
            INSERT INTO edit_revisions (
              id, edit_session_id, ordinal, observed_at, trigger,
              after_text, after_text_hash, normalized_edit_distance,
              locator_confidence, bounded, quiescent, final_revision
            ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
            "#,
            params![
                record.id.to_string(),
                record.edit_session_id.to_string(),
                i64::from(record.ordinal),
                record.observed_at.to_rfc3339(),
                record.trigger,
                record.after_text,
                record.after_text_hash,
                record.normalized_edit_distance,
                record.locator_confidence,
                record.bounded,
                record.quiescent,
                record.final_revision,
            ],
        )?;
        let now = Utc::now().to_rfc3339();
        let proposal_ids = supersede_other_revision_proposals_on(
            &transaction,
            record.edit_session_id,
            record.id,
            &now,
        )?;
        transaction.execute(
            r#"
            UPDATE feedback_outbox
            SET acknowledged_at=?2
            WHERE edit_session_id=?1
              AND acknowledged_at IS NULL
              AND kind='edit_recorded'
            "#,
            params![record.edit_session_id.to_string(), now],
        )?;
        if !proposal_ids.is_empty() {
            transaction.execute(
                r#"
                UPDATE feedback_outbox
                SET acknowledged_at=?2
                WHERE edit_session_id=?1
                  AND acknowledged_at IS NULL
                  AND kind IN (
                    'learning_candidates_ready',
                    'learning_confirmation_required'
                  )
                "#,
                params![record.edit_session_id.to_string(), now],
            )?;
        }
        transaction.commit()?;
        Ok(proposal_ids)
    }

    /// Persist review candidates and their durable notification as one unit.
    /// This prevents a crash from leaving proposals that can no longer reach
    /// the user through the feedback outbox.
    pub fn save_edit_learning_proposals_with_feedback(
        &self,
        records: &[LearningProposalRecord],
        notice: &FeedbackNotice,
    ) -> Result<()> {
        self.save_review_batch(records, &mut notice.clone(), 0)
    }

    pub fn save_review_batch(
        &self,
        records: &[LearningProposalRecord],
        notice: &mut FeedbackNotice,
        threshold: u32,
    ) -> Result<()> {
        if records.is_empty() {
            anyhow::bail!("cannot enqueue proposal feedback without proposals");
        }
        if records
            .iter()
            .any(|record| record.edit_session_id != notice.edit_session_id)
        {
            anyhow::bail!("proposal feedback crosses edit-learning sessions");
        }
        let proposal_ids = records
            .iter()
            .map(|record| record.id)
            .collect::<HashSet<_>>();
        let notice_ids = notice.proposal_ids.iter().copied().collect::<HashSet<_>>();
        if proposal_ids != notice_ids || notice.proposal_ids.len() != records.len() {
            anyhow::bail!("proposal feedback ids do not match persisted proposals");
        }
        let transaction = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        acknowledge_replaced_edit_learning_feedback_on(&transaction, notice.edit_session_id)?;
        save_edit_learning_proposals_on(&transaction, records)?;
        let mut promoted = 0;
        for row in records {
            let rejected: bool = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM learning_proposals
                 WHERE status='rejected' AND kind=?1 AND julianday(decided_at)>julianday('now','-90 days')
                   AND json_extract(payload_json,'$.term') IS json_extract(?2,'$.term')
                   AND json_extract(payload_json,'$.fromText') IS json_extract(?2,'$.fromText')
                   AND json_extract(payload_json,'$.toText') IS json_extract(?2,'$.toText'))",
                params![row.kind, row.payload_json],
                |r| r.get(0),
            )?;
            if rejected {
                transaction.execute("UPDATE learning_proposals SET status='superseded' WHERE id=?1 AND status='proposed'",[row.id.to_string()])?;
            } else if let Some((from, to)) = eligible_mapping(row).filter(|_| threshold >= 2) {
                let (votes, conflict): (u32, bool) = transaction.query_row(
                    "SELECT count(DISTINCT CASE WHEN p.status='proposed' AND json_extract(p.payload_json,'$.toText')=?2 AND p.confidence>=0.85 THEN e.dictation_session_id END),
                     count(CASE WHEN p.status='confirmed' OR (p.status='proposed' AND json_extract(p.payload_json,'$.toText')<>?2) THEN 1 END)>0
                     FROM learning_proposals p JOIN edit_sessions e ON e.id=p.edit_session_id
                     WHERE p.kind='replacement' AND json_extract(p.payload_json,'$.fromText')=?1",
                    params![from, to],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                if votes < threshold || conflict {
                    continue;
                }
                let existing: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM dictionary_entries
                     WHERE from_text=?1 COLLATE NOCASE OR term=?1 COLLATE NOCASE)",
                    [&from],
                    |r| r.get(0),
                )?;
                if existing {
                    continue;
                }
                let mut entry = DictionaryEntry::replacement(&from, &to);
                entry.source = DictEntrySource::Learned;
                entry.hit_count = votes;
                upsert_dictionary_entry_on(&transaction, &entry)?;
                transaction.execute(
                    "UPDATE learning_proposals SET status='confirmed', decided_at=?2 WHERE id=?1 AND status='proposed'",
                    params![row.id.to_string(), Utc::now().to_rfc3339()],
                )?;
                retire_matching_proposals(&transaction, row.id)?;
                promoted += 1;
            } else {
                continue;
            }
            notice.proposal_ids.retain(|id| *id != row.id);
        }
        if notice.proposal_ids.len() != records.len() {
            let pending = notice.proposal_ids.len();
            if pending == 0 {
                notice.kind = "edit_recorded".into();
            }
            notice.message = match (promoted, pending) {
                (0, 0) => {
                    notice.acknowledged_at = Some(Utc::now());
                    "已跳过此前忽略的建议。".into()
                }
                (0, n) => format!("有 {n} 条学习建议待确认。"),
                (n, 0) => format!("已自动加入 {n} 条替换。"),
                (n, m) => format!("已自动加入 {n} 条替换，另有 {m} 条待确认。"),
            };
        }
        enqueue_edit_learning_feedback_on(&transaction, notice)?;
        transaction.commit()?;
        Ok(())
    }

    /// Persist a terminal observation failure and its durable notice together.
    pub fn save_edit_learning_observation_failure_with_feedback(
        &self,
        record: &EditSessionRecord,
        notice: &FeedbackNotice,
    ) -> Result<()> {
        if record.id != notice.edit_session_id {
            anyhow::bail!("observation failure feedback crosses edit-learning sessions");
        }
        if record.state != EditSessionState::Failed || notice.kind != "observation_unavailable" {
            anyhow::bail!("observation failure transaction requires terminal failure records");
        }
        if !notice.proposal_ids.is_empty() {
            anyhow::bail!("observation failure feedback cannot reference proposals");
        }
        let transaction = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        create_edit_learning_session_on(&transaction, record)?;
        enqueue_edit_learning_feedback_on(&transaction, notice)?;
        transaction.commit()?;
        Ok(())
    }

    pub fn supersede_edit_learning_proposals(
        &self,
        edit_session_id: Uuid,
        current_revision_id: Uuid,
    ) -> Result<Vec<Uuid>> {
        let transaction = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let revision_belongs_to_session: bool = transaction.query_row(
            r#"
            SELECT EXISTS(
              SELECT 1 FROM edit_revisions
              WHERE id=?1 AND edit_session_id=?2
            )
            "#,
            params![current_revision_id.to_string(), edit_session_id.to_string()],
            |row| row.get(0),
        )?;
        if !revision_belongs_to_session {
            anyhow::bail!(
                "edit-learning revision does not belong to session: revision_id={}, session_id={}",
                current_revision_id,
                edit_session_id
            );
        }
        let now = Utc::now().to_rfc3339();
        let proposal_ids = supersede_other_revision_proposals_on(
            &transaction,
            edit_session_id,
            current_revision_id,
            &now,
        )?;
        if !proposal_ids.is_empty() {
            let proposal_statuses = {
                let mut statement = transaction.prepare(
                    "SELECT id, status FROM learning_proposals WHERE edit_session_id=?1",
                )?;
                let rows = statement.query_map([edit_session_id.to_string()], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?;
                rows.map(|row| {
                    let (id, status) = row?;
                    let id = Uuid::parse_str(&id).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            0,
                            rusqlite::types::Type::Text,
                            Box::new(error),
                        )
                    })?;
                    Ok((id, status))
                })
                .collect::<rusqlite::Result<HashMap<_, _>>>()?
            };
            let notices_to_acknowledge = {
                let mut statement = transaction.prepare(
                    r#"
                    SELECT id, proposal_ids_json
                    FROM feedback_outbox
                    WHERE edit_session_id=?1
                      AND acknowledged_at IS NULL
                      AND kind IN (
                        'learning_candidates_ready',
                        'learning_confirmation_required'
                      )
                    "#,
                )?;
                let rows = statement.query_map([edit_session_id.to_string()], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?;
                rows.map(|row| {
                    let (notice_id, proposal_ids_json) = row?;
                    let proposal_ids: Vec<Uuid> = serde_json::from_str(&proposal_ids_json)
                        .map_err(|error| {
                            rusqlite::Error::FromSqlConversionFailure(
                                1,
                                rusqlite::types::Type::Text,
                                Box::new(error),
                            )
                        })?;
                    Ok((notice_id, proposal_ids))
                })
                .collect::<rusqlite::Result<Vec<_>>>()?
            };
            for (notice_id, notice_proposal_ids) in notices_to_acknowledge {
                let has_only_resolved_proposals = !notice_proposal_ids.is_empty()
                    && notice_proposal_ids.iter().all(|proposal_id| {
                        proposal_statuses
                            .get(proposal_id)
                            .is_some_and(|status| status != "proposed")
                    });
                if has_only_resolved_proposals {
                    transaction.execute(
                        "UPDATE feedback_outbox SET acknowledged_at=?2 WHERE id=?1",
                        params![notice_id, now],
                    )?;
                }
            }
        }
        transaction.commit()?;
        Ok(proposal_ids)
    }

    pub fn decide_edit_learning_proposal(&self, proposal_id: Uuid, decision: &str) -> Result<bool> {
        if decision != "rejected" {
            anyhow::bail!("unsupported edit-learning proposal decision");
        }
        let transaction = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let changed = transaction.execute(
            r#"
            UPDATE learning_proposals
            SET status='rejected', decided_at=?2
            WHERE id=?1 AND status='proposed'
            "#,
            params![proposal_id.to_string(), Utc::now().to_rfc3339()],
        )?;
        if changed == 1 {
            retire_matching_proposals(&transaction, proposal_id)?;
        }
        transaction.commit()?;
        Ok(changed == 1)
    }

    pub fn confirm_edit_learning_proposal(
        &self,
        proposal_id: Uuid,
        entry: &DictionaryEntry,
    ) -> Result<bool> {
        let transaction = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let proposal = transaction
            .query_row(
                r#"
                SELECT kind, payload_json
                FROM learning_proposals
                WHERE id=?1 AND status='proposed'
                "#,
                params![proposal_id.to_string()],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;
        let Some((proposal_kind, payload_json)) = proposal else {
            transaction.rollback()?;
            return Ok(false);
        };
        let payload: serde_json::Value = serde_json::from_str(&payload_json)
            .context("invalid persisted learning proposal payload")?;
        let matches_proposal = match proposal_kind.as_str() {
            "term" => {
                entry.kind == DictEntryKind::Term
                    && entry.term.as_deref() == payload.get("term").and_then(|value| value.as_str())
                    && entry.from_text.is_none()
                    && entry.to_text.is_none()
            }
            "replacement" => {
                entry.kind == DictEntryKind::Replacement
                    && entry.from_text.as_deref()
                        == payload.get("fromText").and_then(|value| value.as_str())
                    && entry.to_text.as_deref()
                        == payload.get("toText").and_then(|value| value.as_str())
                    && entry.term.is_none()
            }
            _ => false,
        } && entry.source == DictEntrySource::Learned
            && entry.confirmed;
        if !matches_proposal {
            anyhow::bail!("dictionary entry does not match learning proposal");
        }
        let matching_dictionary_entry_exists: bool = match entry.kind {
            DictEntryKind::Term => transaction.query_row(
                r#"
                SELECT EXISTS(
                  SELECT 1 FROM dictionary_entries
                  WHERE kind='term'
                    AND term=?1
                    AND from_text IS NULL
                    AND to_text IS NULL
                    AND confirmed=1
                )
                "#,
                [entry.term.as_deref()],
                |row| row.get(0),
            )?,
            DictEntryKind::Replacement => transaction.query_row(
                r#"
                SELECT EXISTS(
                  SELECT 1 FROM dictionary_entries
                  WHERE kind='replacement'
                    AND from_text=?1
                    AND to_text=?2
                    AND term IS NULL
                    AND confirmed=1
                )
                "#,
                params![entry.from_text.as_deref(), entry.to_text.as_deref()],
                |row| row.get(0),
            )?,
        };
        let changed = transaction.execute(
            r#"
            UPDATE learning_proposals
            SET status='confirmed', decided_at=?2
            WHERE id=?1 AND status='proposed'
            "#,
            params![proposal_id.to_string(), Utc::now().to_rfc3339()],
        )?;
        if changed != 1 {
            transaction.rollback()?;
            return Ok(false);
        }
        if !matching_dictionary_entry_exists {
            upsert_dictionary_entry_on(&transaction, entry)?;
        }
        retire_matching_proposals(&transaction, proposal_id)?;
        transaction.commit()?;
        Ok(true)
    }

    /// Remove stored full-text edit evidence while preserving hashes, lifecycle
    /// metadata, and compact review proposals.
    pub fn redact_edit_learning_evidence_text(&self) -> Result<(usize, usize)> {
        let transaction = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let sessions = transaction.execute(
            "UPDATE edit_sessions SET original_text='' WHERE original_text<>''",
            [],
        )?;
        let revisions = transaction.execute(
            "UPDATE edit_revisions SET after_text='' WHERE after_text<>''",
            [],
        )?;
        transaction.commit()?;
        Ok((sessions, revisions))
    }

    /// A native surface handle cannot survive a desktop process restart. Close
    /// stale non-terminal rows explicitly so persisted lifecycle state matches
    /// the in-memory observer set after launch.
    pub fn finalize_incomplete_edit_learning_sessions(&self, reason: &str) -> Result<usize> {
        let changed = self.conn.execute(
            r#"
            UPDATE edit_sessions
            SET state='finalized', finalized_at=?1, end_reason=?2
            WHERE state NOT IN ('finalized', 'failed')
            "#,
            params![Utc::now().to_rfc3339(), reason],
        )?;
        Ok(changed)
    }

    pub fn enqueue_edit_learning_feedback(&self, notice: &FeedbackNotice) -> Result<()> {
        if notice.kind != "edit_recorded" {
            return enqueue_edit_learning_feedback_on(&self.conn, notice);
        }
        let transaction = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        acknowledge_replaced_edit_learning_feedback_on(&transaction, notice.edit_session_id)?;
        enqueue_edit_learning_feedback_on(&transaction, notice)?;
        transaction.commit()?;
        Ok(())
    }

    /// Delete only feedback that the user already acknowledged and that is
    /// older than the supplied cutoff. Pending notices remain durable.
    pub fn purge_acknowledged_edit_learning_feedback_before(
        &self,
        cutoff: DateTime<Utc>,
    ) -> Result<usize> {
        self.conn
            .execute(
                "DELETE FROM feedback_outbox WHERE acknowledged_at IS NOT NULL AND acknowledged_at<?1",
                [cutoff.to_rfc3339()],
            )
            .map_err(Into::into)
    }

    pub fn list_edit_learning_revisions(
        &self,
        edit_session_id: Uuid,
    ) -> Result<Vec<EditRevisionRecord>> {
        let mut statement = self.conn.prepare(
            r#"
            SELECT id, edit_session_id, ordinal, observed_at, trigger,
                   after_text, after_text_hash, normalized_edit_distance,
                   locator_confidence, bounded, quiescent, final_revision
            FROM edit_revisions
            WHERE edit_session_id=?1
            ORDER BY ordinal ASC
            "#,
        )?;
        let rows = statement.query_map([edit_session_id.to_string()], map_edit_revision)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn list_edit_learning_proposals(
        &self,
        edit_session_id: Uuid,
    ) -> Result<Vec<LearningProposalRecord>> {
        let mut statement = self.conn.prepare(
            r#"
            SELECT id, edit_session_id, revision_id, kind, payload_json,
                   confidence, risk, status, policy_version, created_at
            FROM learning_proposals
            WHERE edit_session_id=?1
            ORDER BY created_at ASC, id ASC
            "#,
        )?;
        let rows = statement.query_map([edit_session_id.to_string()], map_learning_proposal)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn edit_learning_inbox(&self) -> Result<LearningInbox> {
        let mut stmt=self.conn.prepare("SELECT id,edit_session_id,revision_id,kind,payload_json,confidence,risk,status,policy_version,created_at
            FROM learning_proposals WHERE status='proposed' ORDER BY created_at DESC,id DESC LIMIT 200")?;
        let items = stmt
            .query_map([], map_learning_proposal)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let (attempts,tracked,edited,suggested)=self.conn.query_row("SELECT count(*),count(CASE WHEN adapter_kind<>'unavailable' THEN 1 END),
            count(CASE WHEN revision_count>0 THEN 1 END),count(CASE WHEN EXISTS(SELECT 1 FROM learning_proposals p WHERE p.edit_session_id=e.id) THEN 1 END)
            FROM (SELECT id,adapter_kind,revision_count FROM edit_sessions ORDER BY started_at DESC LIMIT 100) e",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
        let (pending,confirmed,rejected)=self.conn.query_row("SELECT count(CASE WHEN status='proposed' THEN 1 END),count(CASE WHEN status='confirmed' THEN 1 END),count(CASE WHEN status='rejected' THEN 1 END) FROM learning_proposals",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
        Ok(LearningInbox {
            items,
            attempts,
            tracked,
            edited,
            suggested,
            pending,
            confirmed,
            rejected,
        })
    }

    pub fn list_pending_edit_learning_feedback(&self, limit: u32) -> Result<Vec<FeedbackNotice>> {
        let mut statement = self.conn.prepare(
            r#"
            SELECT id, edit_session_id, kind, message, proposal_ids_json,
                   created_at, delivered_at, acknowledged_at
            FROM feedback_outbox
            WHERE acknowledged_at IS NULL
            ORDER BY created_at ASC
            LIMIT ?1
            "#,
        )?;
        let rows = statement.query_map(
            [i64::from(limit.clamp(1, MAX_FEEDBACK_PAGE_SIZE))],
            map_feedback_notice,
        )?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn mark_edit_learning_feedback_delivered(&self, notice_id: Uuid) -> Result<()> {
        let changed = self.conn.execute(
            "UPDATE feedback_outbox SET delivered_at=COALESCE(delivered_at, ?2) WHERE id=?1",
            params![notice_id.to_string(), Utc::now().to_rfc3339()],
        )?;
        if changed != 1 {
            anyhow::bail!("edit-learning feedback notice not found: {notice_id}");
        }
        Ok(())
    }

    pub fn acknowledge_edit_learning_feedback(&self, notice_id: Uuid) -> Result<()> {
        let changed = self.conn.execute(
            "UPDATE feedback_outbox SET acknowledged_at=COALESCE(acknowledged_at, ?2) WHERE id=?1",
            params![notice_id.to_string(), Utc::now().to_rfc3339()],
        )?;
        if changed != 1 {
            anyhow::bail!("edit-learning feedback notice not found: {notice_id}");
        }
        Ok(())
    }

    pub fn list_context_snapshots(&self, session_id: Uuid) -> Result<Vec<ContextSnapshotRecord>> {
        let mut statement = self.conn.prepare(
            r#"
            SELECT capture_id, session_id, revision, schema_version, profile,
                   target_generation, started_at, frozen_at, completed_at,
                   manifest_path, source_presence_bitmap, source_status_json,
                   sanitized_hash, encryption, status
            FROM context_snapshots
            WHERE session_id=?1
            ORDER BY revision ASC
            "#,
        )?;
        let rows = statement.query_map(params![session_id.to_string()], map_context_snapshot)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn list_sessions(&self, limit: u32) -> Result<Vec<SessionRecord>> {
        let mut stmt = self.conn.prepare(
            r#"
            SELECT id, created_at, focused_app, focused_bundle_id,
                   asr_raw, corrected, pasted, asr_engine, corrector_engine,
                   insert_strategy, audio_path, status
            FROM sessions
            ORDER BY created_at DESC
            LIMIT ?1
            "#,
        )?;
        let rows = stmt.query_map(params![limit], map_session)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// List user-visible sessions. Visibility is persisted when the first
    /// immutable attempt arrives, keeping this hot path bounded by its index.
    pub fn list_history_sessions(&self, limit: u32) -> Result<Vec<SessionRecord>> {
        let mut stmt = self.conn.prepare(
            r#"
            SELECT id, created_at, focused_app, focused_bundle_id,
                   asr_raw, corrected, pasted, asr_engine, corrector_engine,
                   insert_strategy, audio_path, status
            FROM sessions
            WHERE history_visible=1
            ORDER BY created_at DESC
            LIMIT ?1
            "#,
        )?;
        let rows = stmt.query_map(params![limit], map_session)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn get_session(&self, id: Uuid) -> Result<Option<SessionRecord>> {
        self.conn
            .query_row(
                r#"
                SELECT id, created_at, focused_app, focused_bundle_id,
                       asr_raw, corrected, pasted, asr_engine, corrector_engine,
                       insert_strategy, audio_path, status
                FROM sessions WHERE id=?1
                "#,
                params![id.to_string()],
                map_session,
            )
            .optional()
            .map_err(Into::into)
    }

    /// Clear the audio_path of a session without touching any other
    /// field; a targeted UPDATE that cannot insert a new row (INV-1804).
    pub fn clear_session_audio(&self, id: Uuid) -> Result<()> {
        self.conn.execute(
            "UPDATE sessions SET audio_path=NULL WHERE id=?1",
            params![id.to_string()],
        )?;
        Ok(())
    }

    pub fn delete_session(&self, id: Uuid) -> Result<bool> {
        Ok(self.delete_sessions(&[id])? > 0)
    }

    pub fn delete_sessions(&self, ids: &[Uuid]) -> Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        let transaction = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let mut deleted = 0;
        for id in ids {
            deleted += usize::from(delete_session_on(&transaction, *id)?);
        }
        transaction.commit()?;
        Ok(deleted)
    }

    /// Persist an invisible cleanup marker only when artifact deletion failed.
    /// The next startup revalidates the immutable silence evidence before
    /// retrying filesystem cleanup and deleting this row.
    pub fn save_short_silent_cleanup_marker(
        &self,
        session: &SessionRecord,
        attempt: &DictationAttemptRecord,
    ) -> Result<()> {
        if !should_discard_short_silent_capture(session, attempt) {
            anyhow::bail!("cleanup marker requires short absolute-silence evidence");
        }
        let transaction = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        save_session_on(&transaction, session)?;
        append_dictation_attempt_on(&transaction, attempt.clone())?;
        transaction.execute(
            "UPDATE sessions SET history_visible=0 WHERE id=?1",
            params![session.id.to_string()],
        )?;
        transaction.commit()?;
        Ok(())
    }

    /// Return rows hidden by the v14 short-silence migration together with
    /// their filesystem artifacts. The desktop removes files first, then calls
    /// `delete_session`, so transient filesystem failures remain retryable.
    pub fn hidden_short_silent_session_artifacts(&self) -> Result<Vec<SessionArtifactPaths>> {
        let mut artifacts = Vec::new();
        let mut after_session_id = String::new();
        loop {
            let batch = self.hidden_short_silent_session_artifact_batch(&after_session_id, 128)?;
            artifacts.extend(batch.artifacts);
            let Some(last_scanned_session_id) = batch.last_scanned_session_id else {
                break;
            };
            after_session_id = last_scanned_session_id;
        }
        Ok(artifacts)
    }

    pub fn hidden_short_silent_session_artifact_batch(
        &self,
        after_session_id: &str,
        limit: u32,
    ) -> Result<SessionArtifactBatch> {
        let limit = limit.clamp(1, MAX_ATTEMPT_PAGE_SIZE);
        let mut statement = self.conn.prepare(
            r#"
            WITH candidate_sessions AS (
              SELECT id
              FROM sessions
              WHERE history_visible=0 AND id > ?1
              ORDER BY id
              LIMIT ?2
            )
            SELECT sessions.id, sessions.audio_path, sessions.status,
                   sessions.asr_raw, sessions.corrected, sessions.pasted,
                   first_attempt.status, first_attempt.failed_stage,
                   first_attempt.pipeline_metrics_json, first_attempt.failure_message,
                   context_snapshots.capture_id, context_snapshots.manifest_path
            FROM sessions
            JOIN candidate_sessions ON candidate_sessions.id = sessions.id
            LEFT JOIN dictation_attempts AS first_attempt
              ON first_attempt.session_id = sessions.id
             AND first_attempt.attempt_ordinal = 1
            LEFT JOIN context_snapshots
              ON context_snapshots.session_id = sessions.id
             AND NOT EXISTS (
                   SELECT 1
                   FROM context_snapshots AS other_context
                   WHERE other_context.capture_id = context_snapshots.capture_id
                     AND other_context.session_id <> sessions.id
                 )
            ORDER BY sessions.id, context_snapshots.revision
            "#,
        )?;
        let rows = statement.query_map(params![after_session_id, i64::from(limit)], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, Option<String>>(9)?,
                row.get::<_, Option<String>>(10)?,
                row.get::<_, Option<String>>(11)?,
            ))
        })?;

        let mut artifacts: Vec<SessionArtifactPaths> = Vec::new();
        let mut last_scanned_session_id = None;
        let mut unsafe_session_id = None;
        for row in rows {
            let Ok(row) = row else {
                tracing::warn!("skipping malformed hidden session artifact row");
                continue;
            };
            let (
                session_id_raw,
                audio_path,
                session_status,
                asr_raw,
                corrected,
                pasted,
                attempt_status,
                failed_stage,
                metrics_json,
                failure_message,
                capture_id_raw,
                manifest_path,
            ) = row;
            last_scanned_session_id = Some(session_id_raw.clone());
            let (Some(attempt_status), Some(metrics_json)) = (attempt_status, metrics_json) else {
                tracing::warn!(
                    session_id = session_id_raw,
                    "skipping hidden session without a first attempt"
                );
                continue;
            };
            let Ok(session_id) = Uuid::parse_str(&session_id_raw) else {
                tracing::warn!(
                    session_id = session_id_raw,
                    "skipping malformed hidden session id"
                );
                continue;
            };
            if unsafe_session_id == Some(session_id) {
                continue;
            }
            let Ok(metrics) = serde_json::from_str::<PipelineMetrics>(&metrics_json) else {
                tracing::warn!(%session_id, "skipping malformed hidden session metrics");
                continue;
            };
            let session = SessionRecord {
                id: session_id,
                status: parse_status(&session_status),
                asr_raw,
                corrected,
                pasted,
                audio_path: audio_path.clone(),
                ..SessionRecord::new()
            };
            if !should_discard_short_silent_evidence(
                &session,
                parse_attempt_status(&attempt_status),
                failed_stage.as_deref().and_then(parse_pipeline_stage),
                &metrics,
                failure_message.as_deref(),
                true,
            ) {
                continue;
            }

            if artifacts.last().map(|value| value.session_id) != Some(session_id) {
                artifacts.push(SessionArtifactPaths {
                    session_id,
                    audio_path,
                    context_artifacts: Vec::new(),
                });
            }
            if let (Some(capture_id_raw), Some(manifest_path)) = (capture_id_raw, manifest_path) {
                let Ok(capture_id) = Uuid::parse_str(&capture_id_raw) else {
                    tracing::warn!(
                        %session_id,
                        capture_id = capture_id_raw,
                        "skipping malformed hidden context capture id"
                    );
                    if artifacts.last().map(|artifact| artifact.session_id) == Some(session_id) {
                        artifacts.pop();
                    }
                    unsafe_session_id = Some(session_id);
                    continue;
                };
                let candidate = artifacts
                    .last_mut()
                    .expect("validated candidate was just inserted");
                if !candidate
                    .context_artifacts
                    .iter()
                    .any(|artifact| artifact.capture_id == capture_id)
                {
                    candidate.context_artifacts.push(ContextArtifactPath {
                        capture_id,
                        manifest_path,
                    });
                }
            }
        }
        Ok(SessionArtifactBatch {
            artifacts,
            last_scanned_session_id,
        })
    }

    pub fn session_artifacts(&self, session_id: Uuid) -> Result<Option<SessionArtifactPaths>> {
        let audio_path = self
            .conn
            .query_row(
                "SELECT audio_path FROM sessions WHERE id=?1",
                params![session_id.to_string()],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?;
        let Some(audio_path) = audio_path else {
            return Ok(None);
        };

        let mut statement = self.conn.prepare(
            r#"
            SELECT context_snapshots.capture_id, context_snapshots.manifest_path
            FROM context_snapshots
            WHERE context_snapshots.session_id=?1
              AND NOT EXISTS (
                    SELECT 1
                    FROM context_snapshots AS other_context
                    WHERE other_context.capture_id = context_snapshots.capture_id
                      AND other_context.session_id <> context_snapshots.session_id
                  )
            ORDER BY context_snapshots.revision
            "#,
        )?;
        let rows = statement.query_map(params![session_id.to_string()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut context_artifacts = Vec::new();
        for row in rows {
            let (capture_id, manifest_path) = row?;
            let capture_id = Uuid::parse_str(&capture_id)
                .map_err(|error| anyhow::anyhow!("invalid context capture id: {error}"))?;
            if !context_artifacts
                .iter()
                .any(|artifact: &ContextArtifactPath| artifact.capture_id == capture_id)
            {
                context_artifacts.push(ContextArtifactPath {
                    capture_id,
                    manifest_path,
                });
            }
        }
        Ok(Some(SessionArtifactPaths {
            session_id,
            audio_path,
            context_artifacts,
        }))
    }

    /// Context captures whose newest revision was frozen before `cutoff` and
    /// that still reference sealed payload files. Rows stay in the table after
    /// expiry (metadata-only) so attempts keep resolving their context reference.
    pub fn expired_context_capture_batch(
        &self,
        cutoff: DateTime<Utc>,
        limit: u32,
    ) -> Result<Vec<ExpiredContextCapture>> {
        let limit = limit.clamp(1, MAX_ATTEMPT_PAGE_SIZE);
        let mut statement = self.conn.prepare(
            r#"
            WITH expired AS (
              SELECT capture_id
              FROM context_snapshots
              GROUP BY capture_id
              HAVING MAX(frozen_at) < ?1
                 AND SUM(CASE WHEN manifest_path <> '' THEN 1 ELSE 0 END) > 0
              ORDER BY capture_id
              LIMIT ?2
            )
            SELECT context_snapshots.capture_id, context_snapshots.manifest_path
            FROM context_snapshots
            JOIN expired ON expired.capture_id = context_snapshots.capture_id
            WHERE context_snapshots.manifest_path <> ''
            ORDER BY context_snapshots.capture_id, context_snapshots.revision
            "#,
        )?;
        let rows = statement.query_map(params![cutoff.to_rfc3339(), i64::from(limit)], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut captures: Vec<ExpiredContextCapture> = Vec::new();
        for row in rows {
            let (capture_id_raw, manifest_path) = row?;
            let Ok(capture_id) = Uuid::parse_str(&capture_id_raw) else {
                tracing::warn!(
                    capture_id = capture_id_raw,
                    "skipping malformed expired context capture id"
                );
                continue;
            };
            match captures.last_mut() {
                Some(capture) if capture.capture_id == capture_id => {
                    capture.manifest_paths.push(manifest_path);
                }
                _ => captures.push(ExpiredContextCapture {
                    capture_id,
                    manifest_paths: vec![manifest_path],
                }),
            }
        }
        Ok(captures)
    }

    /// Mark captures whose sealed payloads were removed: the rows keep their
    /// hashes and source status for provenance but no longer point at files.
    pub fn mark_context_captures_expired(&self, capture_ids: &[Uuid]) -> Result<usize> {
        if capture_ids.is_empty() {
            return Ok(0);
        }
        let transaction = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let mut updated = 0;
        for capture_id in capture_ids {
            updated += transaction.execute(
                "UPDATE context_snapshots SET manifest_path='', status='expired' WHERE capture_id=?1",
                params![capture_id.to_string()],
            )?;
        }
        transaction.commit()?;
        Ok(updated)
    }

    pub fn add_edit_event(
        &self,
        session_id: Uuid,
        source: EditSource,
        before: &str,
        after: &str,
    ) -> Result<Uuid> {
        self.add_edit_event_with_attribution(
            session_id,
            source,
            before,
            after,
            &EditAttribution::default(),
        )
    }

    /// Persists an edit together with evidence linking it to its insertion attempt.
    pub fn add_edit_event_with_attribution(
        &self,
        session_id: Uuid,
        source: EditSource,
        before: &str,
        after: &str,
        attribution: &EditAttribution,
    ) -> Result<Uuid> {
        let id = Uuid::new_v4();
        let attribution_json = serde_json::to_string(attribution)?;
        self.conn.execute(
            r#"
            INSERT INTO edit_events (
              id, session_id, source, before_text, after_text, created_at, attribution_json
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
            "#,
            params![
                id.to_string(),
                session_id.to_string(),
                edit_source_str(source),
                before,
                after,
                Utc::now().to_rfc3339(),
                attribution_json,
            ],
        )?;
        Ok(id)
    }

    /// Atomically persists an attributed edit and its terminal observation.
    /// Dictionary learning runs after this transaction so it cannot hide or
    /// split the primary audit record.
    pub fn add_edit_event_with_observation(
        &self,
        session_id: Uuid,
        source: EditSource,
        before: &str,
        after: &str,
        attribution: &EditAttribution,
        observation: &EditObservationRecord,
    ) -> Result<Uuid> {
        anyhow::ensure!(
            observation.session_id == session_id
                && attribution.attempt_id == Some(observation.attempt_id),
            "edit event and observation attribution must identify the same attempt"
        );
        let transaction = self.conn.unchecked_transaction()?;
        let edit_event_id = Uuid::new_v4();
        transaction.execute(
            r#"
            INSERT INTO edit_events (
              id, session_id, source, before_text, after_text, created_at, attribution_json
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
            "#,
            params![
                edit_event_id.to_string(),
                session_id.to_string(),
                edit_source_str(source),
                before,
                after,
                Utc::now().to_rfc3339(),
                serde_json::to_string(attribution)?,
            ],
        )?;
        let mut linked_observation = observation.clone();
        linked_observation.edit_event_id = Some(edit_event_id);
        save_edit_observation_on(&transaction, &linked_observation)?;
        transaction.commit()?;
        Ok(edit_event_id)
    }

    pub fn list_edit_events(&self, session_id: Uuid) -> Result<Vec<EditEventRecord>> {
        let mut stmt = self.conn.prepare(
            r#"
            SELECT id, session_id, source, before_text, after_text, created_at, attribution_json
            FROM edit_events
            WHERE session_id=?1
            ORDER BY created_at ASC
            "#,
        )?;
        let rows = stmt.query_map(params![session_id.to_string()], map_edit)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn save_edit_observation(&self, record: &EditObservationRecord) -> Result<()> {
        save_edit_observation_on(&self.conn, record)
    }

    pub fn list_edit_observations(&self, session_id: Uuid) -> Result<Vec<EditObservationRecord>> {
        let mut statement = self.conn.prepare(
            r#"
            SELECT id, session_id, attempt_id, source, status, end_reason,
                   target_app_name, target_bundle_id, target_fingerprint_hash,
                   inserted_text_hash, field_initial_hash, field_final_hash,
                   normalized_edit_distance, started_at, completed_at, edit_event_id
            FROM edit_observations
            WHERE session_id=?1
            ORDER BY completed_at ASC
            "#,
        )?;
        let rows = statement.query_map(params![session_id.to_string()], map_edit_observation)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn upsert_dictionary_entry(&self, e: &DictionaryEntry) -> Result<()> {
        upsert_dictionary_entry_on(&self.conn, e)
    }

    pub fn list_dictionary(&self) -> Result<Vec<DictionaryEntry>> {
        let mut stmt = self.conn.prepare(
            r#"
            SELECT id, kind, term, from_text, to_text, source, hit_count, confirmed, updated_at
            FROM dictionary_entries
            ORDER BY updated_at DESC
            "#,
        )?;
        let rows = stmt.query_map([], map_dict)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn delete_dictionary_entry(&self, id: Uuid) -> Result<()> {
        self.conn.execute(
            "DELETE FROM dictionary_entries WHERE id=?1",
            params![id.to_string()],
        )?;
        Ok(())
    }

    pub fn get_dictionary_entry(&self, id: Uuid) -> Result<Option<DictionaryEntry>> {
        self.conn
            .query_row(
                r#"
                SELECT id, kind, term, from_text, to_text, source, hit_count, confirmed, updated_at
                FROM dictionary_entries WHERE id=?1
                "#,
                params![id.to_string()],
                map_dict,
            )
            .optional()
            .map_err(Into::into)
    }

    /// Find a replacement entry by exact from/to pair.
    pub fn find_replacement(&self, from: &str, to: &str) -> Result<Option<DictionaryEntry>> {
        self.conn
            .query_row(
                r#"
                SELECT id, kind, term, from_text, to_text, source, hit_count, confirmed, updated_at
                FROM dictionary_entries
                WHERE kind='replacement' AND from_text=?1 AND to_text=?2
                LIMIT 1
                "#,
                params![from, to],
                map_dict,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn find_term(&self, term: &str) -> Result<Option<DictionaryEntry>> {
        self.conn
            .query_row(
                r#"
                SELECT id, kind, term, from_text, to_text, source, hit_count, confirmed, updated_at
                FROM dictionary_entries
                WHERE kind='term' AND term=?1
                LIMIT 1
                "#,
                params![term],
                map_dict,
            )
            .optional()
            .map_err(Into::into)
    }

    /// Count edit_events whose before/after contain the same replacement middle
    /// (exact match on before_text/after_text pair, or exact from→to as full strings).
    pub fn count_identical_edits(&self, before: &str, after: &str) -> Result<u32> {
        let n: i64 = self.conn.query_row(
            r#"
            SELECT COUNT(*) FROM edit_events
            WHERE before_text=?1 AND after_text=?2
            "#,
            params![before, after],
            |r| r.get(0),
        )?;
        Ok(n as u32)
    }

    pub fn list_recent_edit_events(&self, limit: u32) -> Result<Vec<EditEventRecord>> {
        let mut stmt = self.conn.prepare(
            r#"
            SELECT id, session_id, source, before_text, after_text, created_at, attribution_json
            FROM edit_events
            ORDER BY created_at DESC
            LIMIT ?1
            "#,
        )?;
        let rows = stmt.query_map(params![limit], map_edit)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }
}

fn upsert_dictionary_entry_on(connection: &Connection, entry: &DictionaryEntry) -> Result<()> {
    connection.execute(
        r#"
        INSERT INTO dictionary_entries (
          id, kind, term, from_text, to_text, source, hit_count, confirmed, updated_at
        ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
        ON CONFLICT(id) DO UPDATE SET
          kind=excluded.kind,
          term=excluded.term,
          from_text=excluded.from_text,
          to_text=excluded.to_text,
          source=excluded.source,
          hit_count=excluded.hit_count,
          confirmed=excluded.confirmed,
          updated_at=excluded.updated_at
        "#,
        params![
            entry.id.to_string(),
            dict_kind_str(entry.kind),
            entry.term,
            entry.from_text,
            entry.to_text,
            dict_source_str(entry.source),
            entry.hit_count,
            entry.confirmed as i32,
            entry.updated_at.to_rfc3339(),
        ],
    )?;
    Ok(())
}

#[derive(Serialize)]
pub struct LearningInbox {
    pub items: Vec<LearningProposalRecord>,
    pub attempts: u64,
    pub tracked: u64,
    pub edited: u64,
    pub suggested: u64,
    pub pending: u64,
    pub confirmed: u64,
    pub rejected: u64,
}

// Only near-identical technical spellings with an internal capital may
// become automatic rules. Ambiguous words, numbers and prose stay manual.
fn eligible_mapping(row: &LearningProposalRecord) -> Option<(String, String)> {
    if row.kind != "replacement" || row.status != "proposed" || row.confidence < 0.85 {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(&row.payload_json).ok()?;
    let (from, to) = (value["fromText"].as_str()?, value["toText"].as_str()?);
    if !(5..=32).contains(&from.len())
        || from.len() != to.len()
        || from == to
        || !from
            .bytes()
            .chain(to.bytes())
            .all(|c| c.is_ascii_alphabetic())
        || !to
            .as_bytes()
            .windows(2)
            .any(|w| w[0].is_ascii_lowercase() && w[1].is_ascii_uppercase())
        || !from[..1].eq_ignore_ascii_case(&to[..1])
        || from
            .bytes()
            .zip(to.bytes())
            .filter(|(a, b)| !a.eq_ignore_ascii_case(b))
            .count()
            > 1
    {
        return None;
    }
    Some((from.into(), to.into()))
}

fn save_edit_learning_proposals_on(
    connection: &Connection,
    records: &[LearningProposalRecord],
) -> Result<()> {
    let mut statement = connection.prepare(
        r#"
        INSERT INTO learning_proposals (
          id, edit_session_id, revision_id, kind, payload_json,
          confidence, risk, status, policy_version, created_at
        ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
        "#,
    )?;
    for record in records {
        serde_json::from_str::<serde_json::Value>(&record.payload_json)
            .context("learning proposal payload must be valid JSON")?;
        statement.execute(params![
            record.id.to_string(),
            record.edit_session_id.to_string(),
            record.revision_id.to_string(),
            record.kind,
            record.payload_json,
            record.confidence,
            record.risk,
            record.status,
            i64::from(record.policy_version),
            record.created_at.to_rfc3339(),
        ])?;
    }
    Ok(())
}

fn create_edit_learning_session_on(
    connection: &Connection,
    record: &EditSessionRecord,
) -> Result<()> {
    let changed = connection.execute(
        r#"
        INSERT INTO edit_sessions (
          id, dictation_session_id, attempt_id, surface_key_hash, adapter_kind,
          state, target_app_name, target_bundle_id, target_fingerprint_hash,
          original_text, original_text_hash, started_at, last_seen_at,
          last_edit_at, finalized_at, end_reason, relocation_attempts,
          revision_count, final_edit_distance
        )
        SELECT
          ?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19
        FROM dictation_attempts AS attempt
        WHERE attempt.id=?3 AND attempt.session_id=?2
        "#,
        params![
            record.id.to_string(),
            record.dictation_session_id.to_string(),
            record.attempt_id.to_string(),
            record.surface_key_hash,
            record.adapter_kind,
            record.state.as_str(),
            record.target_app_name,
            record.target_bundle_id,
            record.target_fingerprint_hash,
            record.original_text,
            record.original_text_hash,
            record.started_at.to_rfc3339(),
            record.last_seen_at.to_rfc3339(),
            record.last_edit_at.map(|value| value.to_rfc3339()),
            record.finalized_at.map(|value| value.to_rfc3339()),
            record.end_reason,
            i64::from(record.relocation_attempts),
            i64::from(record.revision_count),
            record.final_edit_distance,
        ],
    )?;
    if changed != 1 {
        anyhow::bail!(
            "{EDIT_LEARNING_PARENT_NOT_READY}: session_id={}, attempt_id={}",
            record.dictation_session_id,
            record.attempt_id
        );
    }
    Ok(())
}

fn supersede_other_revision_proposals_on(
    connection: &Connection,
    edit_session_id: Uuid,
    current_revision_id: Uuid,
    decided_at: &str,
) -> Result<Vec<Uuid>> {
    let proposal_ids = {
        let mut statement = connection.prepare(
            r#"
            SELECT id
            FROM learning_proposals
            WHERE edit_session_id=?1
              AND revision_id<>?2
              AND status='proposed'
            ORDER BY created_at, id
            "#,
        )?;
        let rows = statement.query_map(
            params![edit_session_id.to_string(), current_revision_id.to_string()],
            |row| row.get::<_, String>(0),
        )?;
        rows.map(|row| {
            let value = row?;
            Uuid::parse_str(&value).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })
        })
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    if !proposal_ids.is_empty() {
        connection.execute(
            r#"
            UPDATE learning_proposals
            SET status='superseded', decided_at=?3
            WHERE edit_session_id=?1
              AND revision_id<>?2
              AND status='proposed'
            "#,
            params![
                edit_session_id.to_string(),
                current_revision_id.to_string(),
                decided_at,
            ],
        )?;
    }
    Ok(proposal_ids)
}

fn retire_matching_proposals(connection: &Connection, id: Uuid) -> Result<()> {
    connection.execute(
        r#"UPDATE learning_proposals AS pending SET status='superseded', decided_at=?2
           WHERE pending.status='proposed' AND EXISTS (
             SELECT 1 FROM learning_proposals AS decided
             WHERE decided.id=?1 AND decided.kind=pending.kind
               AND json_extract(pending.payload_json,'$.term') IS json_extract(decided.payload_json,'$.term')
               AND json_extract(pending.payload_json,'$.fromText') IS json_extract(decided.payload_json,'$.fromText')
               AND json_extract(pending.payload_json,'$.toText') IS json_extract(decided.payload_json,'$.toText')
           )"#,
        params![id.to_string(), Utc::now().to_rfc3339()],
    )?;
    connection.execute(
        r#"UPDATE feedback_outbox SET acknowledged_at=?1
           WHERE acknowledged_at IS NULL AND json_array_length(proposal_ids_json)>0
             AND NOT EXISTS (
               SELECT 1 FROM json_each(feedback_outbox.proposal_ids_json) ids
               LEFT JOIN learning_proposals p ON p.id=ids.value
               WHERE p.id IS NULL OR p.status='proposed'
             )"#,
        [Utc::now().to_rfc3339()],
    )?;
    Ok(())
}

fn enqueue_edit_learning_feedback_on(
    connection: &Connection,
    notice: &FeedbackNotice,
) -> Result<()> {
    connection.execute(
        r#"
        INSERT INTO feedback_outbox (
          id, edit_session_id, kind, message, proposal_ids_json,
          created_at, delivered_at, acknowledged_at
        ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
        "#,
        params![
            notice.id.to_string(),
            notice.edit_session_id.to_string(),
            notice.kind,
            notice.message,
            serde_json::to_string(&notice.proposal_ids)?,
            notice.created_at.to_rfc3339(),
            notice.delivered_at.map(|value| value.to_rfc3339()),
            notice.acknowledged_at.map(|value| value.to_rfc3339()),
        ],
    )?;
    Ok(())
}

fn acknowledge_replaced_edit_learning_feedback_on(
    connection: &Connection,
    edit_session_id: Uuid,
) -> Result<()> {
    connection.execute(
        r#"
        UPDATE feedback_outbox
        SET acknowledged_at=?2
        WHERE edit_session_id=?1
          AND acknowledged_at IS NULL
          AND kind IN ('edit_recorded', 'learning_candidates_superseded')
        "#,
        params![edit_session_id.to_string(), Utc::now().to_rfc3339(),],
    )?;
    Ok(())
}

fn save_edit_observation_on(connection: &Connection, record: &EditObservationRecord) -> Result<()> {
    let changed = connection.execute(
        r#"
        INSERT INTO edit_observations (
          id, session_id, attempt_id, source, status, end_reason,
          target_app_name, target_bundle_id, target_fingerprint_hash,
          inserted_text_hash, field_initial_hash, field_final_hash,
          normalized_edit_distance, started_at, completed_at, edit_event_id
        )
        SELECT
          ?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16
        FROM dictation_attempts AS attempt
        WHERE attempt.id=?3
          AND attempt.session_id=?2
          AND (
            ?16 IS NULL OR EXISTS (
              SELECT 1
              FROM edit_events AS edit
              WHERE edit.id=?16 AND edit.session_id=?2
            )
          )
        ON CONFLICT(attempt_id) DO UPDATE SET
          status=excluded.status,
          end_reason=excluded.end_reason,
          target_app_name=excluded.target_app_name,
          target_bundle_id=excluded.target_bundle_id,
          target_fingerprint_hash=excluded.target_fingerprint_hash,
          inserted_text_hash=excluded.inserted_text_hash,
          field_initial_hash=excluded.field_initial_hash,
          field_final_hash=excluded.field_final_hash,
          normalized_edit_distance=excluded.normalized_edit_distance,
          completed_at=excluded.completed_at,
          edit_event_id=excluded.edit_event_id
        "#,
        params![
            record.id.to_string(),
            record.session_id.to_string(),
            record.attempt_id.to_string(),
            record.source,
            record.status,
            record.end_reason,
            record.target_app_name,
            record.target_bundle_id,
            record.target_fingerprint_hash,
            record.inserted_text_hash,
            record.field_initial_hash,
            record.field_final_hash,
            record.normalized_edit_distance,
            record.started_at.to_rfc3339(),
            record.completed_at.to_rfc3339(),
            record.edit_event_id.map(|value| value.to_string()),
        ],
    )?;
    if changed == 0 {
        anyhow::bail!(
            "edit observation must reference an attempt and edit event from the same session"
        );
    }
    Ok(())
}

fn map_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRecord> {
    Ok(SessionRecord {
        id: Uuid::parse_str(&row.get::<_, String>(0)?).unwrap_or_default(),
        created_at: parse_dt(&row.get::<_, String>(1)?),
        focus: FocusInfo {
            app_name: row.get(2)?,
            bundle_id: row.get(3)?,
            window_title: None,
        },
        asr_raw: row.get(4)?,
        corrected: row.get(5)?,
        pasted: row.get(6)?,
        asr_engine: row.get(7)?,
        corrector_engine: row.get(8)?,
        insert_strategy: parse_strategy(&row.get::<_, String>(9)?),
        audio_path: row.get(10)?,
        status: parse_status(&row.get::<_, String>(11)?),
    })
}

fn map_attempt(row: &rusqlite::Row<'_>) -> rusqlite::Result<DictationAttemptRecord> {
    let identity_json: String = row.get(8)?;
    let metrics_json: String = row.get(9)?;
    let inputs_json: String = row.get(10)?;
    let pipeline_identity = serde_json::from_str(&identity_json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(8, rusqlite::types::Type::Text, Box::new(error))
    })?;
    let pipeline_metrics = serde_json::from_str(&metrics_json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(9, rusqlite::types::Type::Text, Box::new(error))
    })?;
    let pipeline_inputs = serde_json::from_str(&inputs_json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(10, rusqlite::types::Type::Text, Box::new(error))
    })?;
    let id = parse_uuid_column(row, 0)?;
    let session_id = parse_uuid_column(row, 1)?;
    let attempt_ordinal = parse_u32_column(row, 2)?;
    let supersedes_attempt_id = match row.get::<_, Option<String>>(14)? {
        Some(value) => Some(Uuid::parse_str(&value).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                14,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?),
        None => None,
    };
    Ok(DictationAttemptRecord {
        id,
        session_id,
        attempt_ordinal,
        created_at: parse_dt(&row.get::<_, String>(3)?),
        asr_raw: row.get(4)?,
        asr_enhanced: row.get(5)?,
        corrected: row.get(6)?,
        inserted: row.get(7)?,
        pipeline_identity,
        pipeline_metrics,
        pipeline_inputs,
        status: parse_attempt_status(&row.get::<_, String>(11)?),
        failed_stage: row
            .get::<_, Option<String>>(12)?
            .and_then(|value| parse_pipeline_stage(&value)),
        failure_message: row.get(13)?,
        supersedes_attempt_id,
    })
}

fn map_context_snapshot(row: &rusqlite::Row<'_>) -> rusqlite::Result<ContextSnapshotRecord> {
    Ok(ContextSnapshotRecord {
        capture_id: parse_uuid_column(row, 0)?,
        session_id: parse_uuid_column(row, 1)?,
        revision: parse_u64_column(row, 2)?,
        schema_version: parse_u32_column(row, 3)?,
        profile: row.get(4)?,
        target_generation: parse_u64_column(row, 5)?,
        started_at: parse_dt(&row.get::<_, String>(6)?),
        frozen_at: parse_dt(&row.get::<_, String>(7)?),
        completed_at: row
            .get::<_, Option<String>>(8)?
            .map(|value| parse_dt(&value)),
        manifest_path: row.get(9)?,
        source_presence_bitmap: parse_u64_column(row, 10)?,
        source_status_json: row.get(11)?,
        sanitized_hash: row.get(12)?,
        encryption: row.get(13)?,
        status: row.get(14)?,
    })
}

fn map_edit_observation(row: &rusqlite::Row<'_>) -> rusqlite::Result<EditObservationRecord> {
    Ok(EditObservationRecord {
        id: parse_uuid_column(row, 0)?,
        session_id: parse_uuid_column(row, 1)?,
        attempt_id: parse_uuid_column(row, 2)?,
        source: row.get(3)?,
        status: row.get(4)?,
        end_reason: row.get(5)?,
        target_app_name: row.get(6)?,
        target_bundle_id: row.get(7)?,
        target_fingerprint_hash: row.get(8)?,
        inserted_text_hash: row.get(9)?,
        field_initial_hash: row.get(10)?,
        field_final_hash: row.get(11)?,
        normalized_edit_distance: row.get(12)?,
        started_at: parse_dt(&row.get::<_, String>(13)?),
        completed_at: parse_dt(&row.get::<_, String>(14)?),
        edit_event_id: row
            .get::<_, Option<String>>(15)?
            .map(|value| Uuid::parse_str(&value))
            .transpose()
            .map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    15,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?,
    })
}

fn parse_uuid_column(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<Uuid> {
    let value: String = row.get(index)?;
    Uuid::parse_str(&value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

fn parse_u32_column(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<u32> {
    let value: i64 = row.get(index)?;
    u32::try_from(value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Integer,
            Box::new(error),
        )
    })
}

fn parse_u64_column(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<u64> {
    let value: i64 = row.get(index)?;
    u64::try_from(value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Integer,
            Box::new(error),
        )
    })
}

fn save_session_on(conn: &Connection, rec: &SessionRecord) -> Result<()> {
    conn.execute(
        r#"
        INSERT INTO sessions (
          id, created_at, focused_app, focused_bundle_id,
          asr_raw, corrected, pasted, asr_engine, corrector_engine,
          insert_strategy, audio_path, status
        ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
        ON CONFLICT(id) DO UPDATE SET
          asr_raw=excluded.asr_raw,
          corrected=excluded.corrected,
          pasted=excluded.pasted,
          asr_engine=excluded.asr_engine,
          corrector_engine=excluded.corrector_engine,
          insert_strategy=excluded.insert_strategy,
          audio_path=excluded.audio_path,
          status=excluded.status
        "#,
        params![
            rec.id.to_string(),
            rec.created_at.to_rfc3339(),
            rec.focus.app_name,
            rec.focus.bundle_id,
            rec.asr_raw,
            rec.corrected,
            rec.pasted,
            rec.asr_engine,
            rec.corrector_engine,
            strategy_str(rec.insert_strategy),
            rec.audio_path,
            status_str(rec.status),
        ],
    )?;
    if session_must_be_visible(rec) {
        conn.execute(
            "UPDATE sessions SET history_visible=1 WHERE id=?1",
            params![rec.id.to_string()],
        )?;
    }
    Ok(())
}

fn get_session_on(conn: &Connection, id: Uuid) -> Result<Option<SessionRecord>> {
    conn.query_row(
        r#"
        SELECT id, created_at, focused_app, focused_bundle_id,
               asr_raw, corrected, pasted, asr_engine, corrector_engine,
               insert_strategy, audio_path, status
        FROM sessions WHERE id=?1
        "#,
        params![id.to_string()],
        map_session,
    )
    .optional()
    .map_err(Into::into)
}

fn session_has_history_text(session: &SessionRecord) -> bool {
    [&session.corrected, &session.pasted, &session.asr_raw]
        .into_iter()
        .flatten()
        .any(|text| {
            !text
                .trim_matches(|character| schema::HISTORY_TEXT_WHITESPACE.contains(character))
                .is_empty()
        })
}

fn session_must_be_visible(session: &SessionRecord) -> bool {
    !matches!(
        session.status,
        SessionStatus::Failed | SessionStatus::Cancelled
    ) || session_has_history_text(session)
}

pub fn should_discard_short_silent_capture(
    session: &SessionRecord,
    attempt: &DictationAttemptRecord,
) -> bool {
    should_discard_short_silent_evidence(
        session,
        attempt.status,
        attempt.failed_stage,
        &attempt.pipeline_metrics,
        attempt.failure_message.as_deref(),
        false,
    )
}

fn should_discard_short_silent_evidence(
    session: &SessionRecord,
    attempt_status: AttemptStatus,
    failed_stage: Option<PipelineStage>,
    metrics: &PipelineMetrics,
    failure_message: Option<&str>,
    accept_legacy_zero_samples: bool,
) -> bool {
    !session_must_be_visible(session)
        && attempt_status == AttemptStatus::Failed
        && failed_stage == Some(PipelineStage::Capture)
        && metrics.audio_duration_ms < SHORT_SILENT_CAPTURE_MAX_MS
        && (metrics.stage_issues.iter().any(|issue| {
            issue.stage == PipelineStage::Capture
                && issue.kind == PipelineIssueKind::AbsoluteSilence
        }) || (accept_legacy_zero_samples
            && metrics.audio_duration_ms == 0
            && failure_message == Some(LEGACY_EMPTY_CAPTURE_MESSAGE)))
}

fn apply_initial_session_retention_policy(
    conn: &Connection,
    session: &SessionRecord,
    attempt: &DictationAttemptRecord,
) -> Result<()> {
    if should_discard_short_silent_capture(session, attempt) {
        delete_session_on(conn, session.id)?;
    } else {
        conn.execute(
            "UPDATE sessions SET history_visible=1 WHERE id=?1",
            params![session.id.to_string()],
        )?;
    }
    Ok(())
}

fn delete_session_on(conn: &Connection, id: Uuid) -> Result<bool> {
    conn.execute(
        "DELETE FROM context_snapshots WHERE session_id=?1",
        params![id.to_string()],
    )?;
    // Attempts, edit observations, and edit events cascade via foreign keys.
    let deleted = conn.execute("DELETE FROM sessions WHERE id=?1", params![id.to_string()])?;
    Ok(deleted > 0)
}

fn append_dictation_attempt_on(
    transaction: &Transaction<'_>,
    mut record: DictationAttemptRecord,
) -> Result<DictationAttemptRecord> {
    let latest: Option<(Uuid, u32)> = transaction
        .query_row(
            r#"
            SELECT id, attempt_ordinal
            FROM dictation_attempts
            WHERE session_id=?1
            ORDER BY attempt_ordinal DESC
            LIMIT 1
            "#,
            params![record.session_id.to_string()],
            |row| Ok((parse_uuid_column(row, 0)?, parse_u32_column(row, 1)?)),
        )
        .optional()?;
    record.attempt_ordinal = match latest.as_ref() {
        Some((_, ordinal)) => ordinal.checked_add(1).context("attempt ordinal overflow")?,
        None => 1,
    };
    record.supersedes_attempt_id = latest.map(|(id, _)| id);
    let identity_json = serde_json::to_string(&record.pipeline_identity)?;
    let metrics_json = serde_json::to_string(&record.pipeline_metrics)?;
    let inputs_json = serde_json::to_string(&record.pipeline_inputs)?;
    transaction.execute(
        r#"
        INSERT INTO dictation_attempts (
          id, session_id, attempt_ordinal, created_at,
          asr_raw, asr_enhanced, corrected, inserted,
          pipeline_identity_json, pipeline_metrics_json, pipeline_inputs_json,
          status, failed_stage, failure_message, supersedes_attempt_id
        ) VALUES (
          ?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15
        )
        "#,
        params![
            record.id.to_string(),
            record.session_id.to_string(),
            record.attempt_ordinal as i64,
            record.created_at.to_rfc3339(),
            record.asr_raw,
            record.asr_enhanced,
            record.corrected,
            record.inserted,
            identity_json,
            metrics_json,
            inputs_json,
            record.status.as_str(),
            record.failed_stage.map(PipelineStage::as_str),
            record.failure_message,
            record.supersedes_attempt_id.map(|value| value.to_string()),
        ],
    )?;
    Ok(record)
}

fn map_dict(row: &rusqlite::Row<'_>) -> rusqlite::Result<DictionaryEntry> {
    Ok(DictionaryEntry {
        id: Uuid::parse_str(&row.get::<_, String>(0)?).unwrap_or_default(),
        kind: parse_dict_kind(&row.get::<_, String>(1)?),
        term: row.get(2)?,
        from_text: row.get(3)?,
        to_text: row.get(4)?,
        source: parse_dict_source(&row.get::<_, String>(5)?),
        hit_count: row.get::<_, i64>(6)? as u32,
        confirmed: row.get::<_, i64>(7)? != 0,
        updated_at: parse_dt(&row.get::<_, String>(8)?),
    })
}

fn map_edit(row: &rusqlite::Row<'_>) -> rusqlite::Result<EditEventRecord> {
    let attribution_json: String = row.get(6)?;
    let attribution = serde_json::from_str(&attribution_json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(6, rusqlite::types::Type::Text, Box::new(error))
    })?;
    Ok(EditEventRecord {
        id: Uuid::parse_str(&row.get::<_, String>(0)?).unwrap_or_default(),
        session_id: Uuid::parse_str(&row.get::<_, String>(1)?).unwrap_or_default(),
        source: parse_edit_source(&row.get::<_, String>(2)?),
        before_text: row.get(3)?,
        after_text: row.get(4)?,
        created_at: parse_dt(&row.get::<_, String>(5)?),
        attribution,
    })
}

fn map_edit_revision(row: &rusqlite::Row<'_>) -> rusqlite::Result<EditRevisionRecord> {
    Ok(EditRevisionRecord {
        id: parse_uuid_column(row, 0)?,
        edit_session_id: parse_uuid_column(row, 1)?,
        ordinal: row.get::<_, u32>(2)?,
        observed_at: parse_dt(&row.get::<_, String>(3)?),
        trigger: row.get(4)?,
        after_text: row.get(5)?,
        after_text_hash: row.get(6)?,
        normalized_edit_distance: row.get(7)?,
        locator_confidence: row.get(8)?,
        bounded: row.get(9)?,
        quiescent: row.get(10)?,
        final_revision: row.get(11)?,
    })
}

fn map_learning_proposal(row: &rusqlite::Row<'_>) -> rusqlite::Result<LearningProposalRecord> {
    Ok(LearningProposalRecord {
        id: parse_uuid_column(row, 0)?,
        edit_session_id: parse_uuid_column(row, 1)?,
        revision_id: parse_uuid_column(row, 2)?,
        kind: row.get(3)?,
        payload_json: row.get(4)?,
        confidence: row.get(5)?,
        risk: row.get(6)?,
        status: row.get(7)?,
        policy_version: row.get::<_, u32>(8)?,
        created_at: parse_dt(&row.get::<_, String>(9)?),
    })
}

fn map_feedback_notice(row: &rusqlite::Row<'_>) -> rusqlite::Result<FeedbackNotice> {
    let proposal_ids_json: String = row.get(4)?;
    let proposal_ids = serde_json::from_str(&proposal_ids_json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, Box::new(error))
    })?;
    Ok(FeedbackNotice {
        id: parse_uuid_column(row, 0)?,
        edit_session_id: parse_uuid_column(row, 1)?,
        kind: row.get(2)?,
        message: row.get(3)?,
        proposal_ids,
        created_at: parse_dt(&row.get::<_, String>(5)?),
        delivered_at: row.get::<_, Option<String>>(6)?.as_deref().map(parse_dt),
        acknowledged_at: row.get::<_, Option<String>>(7)?.as_deref().map(parse_dt),
    })
}

fn parse_edit_source(s: &str) -> EditSource {
    match s {
        "post_paste_ax" => EditSource::PostPasteAx,
        "post_paste_pane" => EditSource::PostPastePane,
        "manual" => EditSource::Manual,
        _ => EditSource::PreInsertUi,
    }
}

fn parse_dt(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s)
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

fn strategy_str(s: InsertStrategy) -> &'static str {
    match s {
        InsertStrategy::Paste => "paste",
        InsertStrategy::Ax => "ax",
        InsertStrategy::Type => "type",
        InsertStrategy::CopyOnly => "copy_only",
        InsertStrategy::None => "none",
    }
}

fn parse_strategy(s: &str) -> InsertStrategy {
    match s {
        "paste" => InsertStrategy::Paste,
        "ax" => InsertStrategy::Ax,
        "type" => InsertStrategy::Type,
        "copy_only" => InsertStrategy::CopyOnly,
        _ => InsertStrategy::None,
    }
}

// ── INV-1804: history retention ────────────────────────────────────────────

/// Retention rules for the dictation history. `None` disables a rule; both
/// `None` (the default) means retention is off.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionPolicy {
    /// Delete sessions older than this many days.
    #[serde(default)]
    pub max_age_days: Option<u32>,
    /// Keep at most this many sessions (newest kept).
    #[serde(default)]
    pub max_sessions: Option<u32>,
}

/// A `failed` session that still has its recording is exempt from retention
/// for this many days: the recording is what `retry_session_transcription`
/// needs (INV-1804). A successful retry (or the expiry) ends the exemption.
pub const FAILED_AUDIO_KEEP_DAYS: i64 = 7;

impl Store {
    /// Session ids the policy would delete at `now` — the age rule, the
    /// cap rule, or both. Both rules exempt a `failed` session whose audio
    /// still exists and is younger than [`FAILED_AUDIO_KEEP_DAYS`].
    pub fn retention_candidates(
        &self,
        policy: &RetentionPolicy,
        now: DateTime<Utc>,
    ) -> Result<Vec<Uuid>> {
        if policy.max_age_days.is_none() && policy.max_sessions.is_none() {
            return Ok(Vec::new());
        }
        let audio_cutoff = (now - chrono::Duration::days(FAILED_AUDIO_KEEP_DAYS)).to_rfc3339();
        let mut ids: Vec<Uuid> = Vec::new();
        let mut push_rows =
            |stmt_text: &str, params: &[&dyn rusqlite::ToSql], ids: &mut Vec<Uuid>| -> Result<()> {
                let mut stmt = self.conn.prepare(stmt_text)?;
                let rows = stmt.query_map(params, |row| row.get::<_, String>(0))?;
                for id in rows {
                    let id = id?;
                    let parsed =
                        Uuid::parse_str(&id).map_err(|_| rusqlite::Error::QueryReturnedNoRows)?;
                    ids.push(parsed);
                }
                Ok(())
            };
        if let Some(days) = policy.max_age_days {
            let cutoff = (now - chrono::Duration::days(days as i64)).to_rfc3339();
            push_rows(
                r#"SELECT id FROM sessions
                   WHERE created_at < ?1
                     AND NOT (status='failed' AND audio_path IS NOT NULL AND created_at >= ?2)"#,
                &[&cutoff, &audio_cutoff],
                &mut ids,
            )?;
        }
        if let Some(cap) = policy.max_sessions {
            let cap = i64::from(cap);
            push_rows(
                r#"SELECT id FROM (
                     SELECT id, created_at,
                            ROW_NUMBER() OVER (ORDER BY created_at DESC) AS rn
                     FROM sessions
                     WHERE NOT (status='failed' AND audio_path IS NOT NULL AND created_at >= ?1)
                   ) WHERE rn > ?2 ORDER BY created_at ASC"#,
                &[&audio_cutoff, &cap],
                &mut ids,
            )?;
        }
        ids.sort();
        ids.dedup();
        Ok(ids)
    }
}

fn status_str(s: SessionStatus) -> &'static str {
    match s {
        SessionStatus::InProgress => "in_progress",
        SessionStatus::Completed => "completed",
        SessionStatus::Cancelled => "cancelled",
        SessionStatus::Failed => "failed",
    }
}

fn parse_status(s: &str) -> SessionStatus {
    match s {
        "completed" => SessionStatus::Completed,
        "cancelled" => SessionStatus::Cancelled,
        "failed" => SessionStatus::Failed,
        _ => SessionStatus::InProgress,
    }
}

fn edit_source_str(s: EditSource) -> &'static str {
    match s {
        EditSource::PreInsertUi => "pre_insert_ui",
        EditSource::PostPasteAx => "post_paste_ax",
        EditSource::PostPastePane => "post_paste_pane",
        EditSource::Manual => "manual",
    }
}

fn dict_kind_str(k: DictEntryKind) -> &'static str {
    match k {
        DictEntryKind::Term => "term",
        DictEntryKind::Replacement => "replacement",
    }
}

fn parse_dict_kind(s: &str) -> DictEntryKind {
    match s {
        "replacement" => DictEntryKind::Replacement,
        _ => DictEntryKind::Term,
    }
}

fn dict_source_str(s: DictEntrySource) -> &'static str {
    match s {
        DictEntrySource::Manual => "manual",
        DictEntrySource::Learned => "learned",
    }
}

fn parse_dict_source(s: &str) -> DictEntrySource {
    match s {
        "learned" => DictEntrySource::Learned,
        _ => DictEntrySource::Manual,
    }
}

#[cfg(test)]
mod tests {

    // ── INV-1804 retention ─────────────────────────────────────────────

    fn retention_store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t.sqlite")).unwrap();
        (dir, store)
    }

    fn seed(
        rec_id: &str,
        days_ago: i64,
        status: SessionStatus,
        audio: Option<&str>,
    ) -> SessionRecord {
        let mut rec = SessionRecord::new();
        rec.id = Uuid::parse_str(rec_id).unwrap();
        rec.created_at = Utc::now() - chrono::Duration::days(days_ago);
        rec.status = status;
        rec.audio_path = audio.map(str::to_string);
        rec
    }

    #[test]
    fn retention_age_rule_respects_boundary_and_failed_audio() {
        let (_dir, store) = retention_store();
        store
            .save_session(&seed(
                "00000000-0000-0000-0000-000000000001",
                31,
                SessionStatus::Completed,
                None,
            ))
            .unwrap();
        store
            .save_session(&seed(
                "00000000-0000-0000-0000-000000000002",
                29,
                SessionStatus::Completed,
                None,
            ))
            .unwrap();
        // Failed without audio, old: purgeable immediately.
        store
            .save_session(&seed(
                "00000000-0000-0000-0000-000000000005",
                40,
                SessionStatus::Failed,
                None,
            ))
            .unwrap();
        let policy = RetentionPolicy {
            max_age_days: Some(30),
            max_sessions: None,
        };
        let ids = store.retention_candidates(&policy, Utc::now()).unwrap();
        let ids: Vec<String> = ids.iter().map(|i| i.to_string()).collect();
        assert!(
            ids.contains(&"00000000-0000-0000-0000-000000000001".to_string()),
            "31d completed deleted"
        );
        assert!(
            !ids.contains(&"00000000-0000-0000-0000-000000000002".to_string()),
            "29d kept"
        );
        assert!(
            ids.contains(&"00000000-0000-0000-0000-000000000005".to_string()),
            "failed no audio purgeable"
        );

        // Tight age window exercises the failed-audio exemption: a failed
        // session with audio is purgeable by age only after 7 days.
        store
            .save_session(&seed(
                "00000000-0000-0000-0000-000000000006",
                6,
                SessionStatus::Failed,
                Some("/tmp/a.wav"),
            ))
            .unwrap();
        store
            .save_session(&seed(
                "00000000-0000-0000-0000-000000000007",
                8,
                SessionStatus::Failed,
                Some("/tmp/b.wav"),
            ))
            .unwrap();
        let tight = RetentionPolicy {
            max_age_days: Some(5),
            max_sessions: None,
        };
        let ids = store.retention_candidates(&tight, Utc::now()).unwrap();
        let ids: Vec<String> = ids.iter().map(|i| i.to_string()).collect();
        assert!(
            !ids.contains(&"00000000-0000-0000-0000-000000000006".to_string()),
            "failed+audio within 7d exempt from age rule"
        );
        assert!(
            ids.contains(&"00000000-0000-0000-0000-000000000007".to_string()),
            "failed+audio past 7d purgeable"
        );
    }

    #[test]
    fn retention_cap_keeps_newest_and_both_rules_union() {
        let (_dir, store) = retention_store();
        for (i, days) in [1u8, 2, 3, 4, 5].iter().enumerate() {
            store
                .save_session(&seed(
                    &format!("00000000-0000-0000-0000-{0:012}", i as u64 + 1),
                    *days as i64,
                    SessionStatus::Completed,
                    None,
                ))
                .unwrap();
        }
        let cap_only = RetentionPolicy {
            max_age_days: None,
            max_sessions: Some(3),
        };
        let ids = store.retention_candidates(&cap_only, Utc::now()).unwrap();
        assert_eq!(ids.len(), 2, "5 sessions capped at 3 delete the 2 oldest");
        assert!(!ids.contains(&Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap()));

        let both = RetentionPolicy {
            max_age_days: Some(3),
            max_sessions: Some(3),
        };
        let ids = store.retention_candidates(&both, Utc::now()).unwrap();
        assert_eq!(ids.len(), 3, "age (4d,5d) and cap overlap dedups");
    }

    #[test]
    fn retention_disabled_deletes_nothing() {
        let (_dir, store) = retention_store();
        store
            .save_session(&seed(
                "00000000-0000-0000-0000-000000000009",
                400,
                SessionStatus::Completed,
                None,
            ))
            .unwrap();
        let ids = store
            .retention_candidates(&RetentionPolicy::default(), Utc::now())
            .unwrap();
        assert!(ids.is_empty());
    }
    use super::*;
    use lumen_dictionary::DictionaryEntry;
    use lumen_edit_learning::{
        EditRevisionRecord, EditSessionRecord, EditSessionState, FeedbackNotice,
        LearningProposalRecord,
    };

    #[test]
    fn session_and_dict_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.sqlite");
        let store = Store::open(&db).unwrap();

        let mut rec = SessionRecord::new();
        rec.asr_raw = Some("hello".into());
        rec.status = SessionStatus::Completed;
        rec.insert_strategy = InsertStrategy::Paste;
        store.save_session(&rec).unwrap();

        let list = store.list_sessions(10).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].asr_raw.as_deref(), Some("hello"));

        let entry = DictionaryEntry::term("Morpho");
        store.upsert_dictionary_entry(&entry).unwrap();
        let d = store.list_dictionary().unwrap();
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].term.as_deref(), Some("Morpho"));

        store
            .add_edit_event(rec.id, EditSource::PreInsertUi, "a", "b")
            .unwrap();

        let got = store.get_session(rec.id).unwrap().expect("session");
        assert_eq!(got.asr_raw.as_deref(), Some("hello"));

        let edits = store.list_edit_events(rec.id).unwrap();
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].before_text, "a");
        assert_eq!(edits[0].after_text, "b");

        assert!(store.delete_session(rec.id).unwrap());
        assert!(store.get_session(rec.id).unwrap().is_none());
        assert!(store.list_edit_events(rec.id).unwrap().is_empty());
    }

    fn save_history_case(
        store: &Store,
        mut session: SessionRecord,
        duration_ms: u64,
        issue_kind: Option<PipelineIssueKind>,
        failure_message: Option<&str>,
    ) -> Uuid {
        session.status = SessionStatus::Failed;
        let session_id = session.id;
        store.save_session(&session).unwrap();

        let mut attempt = DictationAttemptRecord::new(session_id);
        attempt.status = AttemptStatus::Failed;
        attempt.failed_stage = Some(PipelineStage::Capture);
        attempt.failure_message = failure_message.map(str::to_owned);
        attempt.pipeline_metrics.audio_duration_ms = duration_ms;
        if let Some(kind) = issue_kind {
            attempt
                .pipeline_metrics
                .stage_issues
                .push(PipelineStageIssue {
                    stage: PipelineStage::Capture,
                    kind,
                    message: "capture issue".into(),
                });
        }
        store.append_dictation_attempt(attempt).unwrap();
        session_id
    }

    #[test]
    fn short_textless_absolute_silence_is_deleted_instead_of_hidden() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("history.sqlite")).unwrap();

        let structured_hidden = save_history_case(
            &store,
            SessionRecord::new(),
            750,
            Some(PipelineIssueKind::AbsoluteSilence),
            None,
        );

        let boundary_visible = save_history_case(
            &store,
            SessionRecord::new(),
            2_000,
            Some(PipelineIssueKind::AbsoluteSilence),
            None,
        );

        let mut with_fallback_text = SessionRecord::new();
        with_fallback_text.corrected = Some("  ".into());
        with_fallback_text.pasted = Some("保留粘贴文本".into());
        let text_visible = save_history_case(
            &store,
            with_fallback_text,
            500,
            Some(PipelineIssueKind::AbsoluteSilence),
            None,
        );

        let other_failure_visible = save_history_case(
            &store,
            SessionRecord::new(),
            500,
            Some(PipelineIssueKind::InputUnavailable),
            Some("device disconnected"),
        );

        let mut whitespace_only = SessionRecord::new();
        whitespace_only.corrected = Some("\t\n\u{00a0}\u{feff}".into());
        let whitespace_hidden = save_history_case(
            &store,
            whitespace_only,
            500,
            Some(PipelineIssueKind::AbsoluteSilence),
            None,
        );

        let mut inconsistent_session = SessionRecord::new();
        let mut inconsistent_attempt = DictationAttemptRecord::new(inconsistent_session.id);
        inconsistent_attempt.status = AttemptStatus::Completed;
        inconsistent_attempt.failed_stage = Some(PipelineStage::Capture);
        inconsistent_attempt.pipeline_metrics.audio_duration_ms = 500;
        inconsistent_attempt
            .pipeline_metrics
            .stage_issues
            .push(PipelineStageIssue {
                stage: PipelineStage::Capture,
                kind: PipelineIssueKind::AbsoluteSilence,
                message: "inconsistent evidence".into(),
            });
        inconsistent_session.status = SessionStatus::Failed;
        let inconsistent_attempt_visible = inconsistent_session.id;
        store
            .save_session_and_append_attempt(&inconsistent_session, inconsistent_attempt)
            .unwrap();

        let history = store.list_history_sessions(10).unwrap();
        let ids = history.iter().map(|session| session.id).collect::<Vec<_>>();
        assert!(!ids.contains(&structured_hidden));
        assert!(ids.contains(&boundary_visible));
        assert!(ids.contains(&text_visible));
        assert!(ids.contains(&other_failure_visible));
        assert!(!ids.contains(&whitespace_hidden));
        assert!(ids.contains(&inconsistent_attempt_visible));
        assert!(store.get_session(structured_hidden).unwrap().is_none());
        assert!(store.get_session(whitespace_hidden).unwrap().is_none());
        assert!(store
            .list_dictation_attempts(structured_hidden, 10, None)
            .unwrap()
            .is_empty());
        assert_eq!(store.list_sessions(10).unwrap().len(), 4);
    }

    #[test]
    fn legacy_hidden_silence_lists_artifacts_before_database_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("history-purge.sqlite")).unwrap();
        let audio_path = dir.path().join("debug/capture/audio_16k.wav");
        let mut session = SessionRecord::new();
        session.status = SessionStatus::Failed;
        session.audio_path = Some(audio_path.display().to_string());
        let hidden = session.id;
        let mut attempt = DictationAttemptRecord::new(hidden);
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

        let non_silent_hidden = save_history_case(
            &store,
            SessionRecord::new(),
            500,
            Some(PipelineIssueKind::InputUnavailable),
            Some("device unavailable"),
        );
        store
            .conn
            .execute(
                "UPDATE sessions SET history_visible=0 WHERE id=?1",
                params![non_silent_hidden.to_string()],
            )
            .unwrap();
        store
            .conn
            .execute_batch(
                r#"
                INSERT INTO sessions (id, created_at, status, history_visible)
                VALUES ('!not-a-uuid', '2026-08-02T00:00:00Z', 'failed', 0);
                INSERT INTO dictation_attempts (
                  id, session_id, attempt_ordinal, created_at,
                  pipeline_identity_json, pipeline_metrics_json,
                  status, failed_stage
                ) VALUES (
                  'malformed-attempt', '!not-a-uuid', 1, '2026-08-02T00:00:00Z',
                  '{}',
                  '{"audio_duration_ms":500,"stage_issues":[{"stage":"capture","kind":"absolute_silence","message":"absolute_silence"}]}',
                  'failed', 'capture'
                );
                "#,
            )
            .unwrap();
        let capture_id = Uuid::new_v4();
        let manifest_path = dir.path().join(format!(
            "context/{capture_id}/manifest.r0001.v1.sealed.json"
        ));
        let now = Utc::now();
        store
            .save_context_snapshot(&ContextSnapshotRecord {
                capture_id,
                session_id: hidden,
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
        let mut visible_session = SessionRecord::new();
        visible_session.status = SessionStatus::Completed;
        visible_session.asr_raw = Some("keep shared context".into());
        store.save_session(&visible_session).unwrap();
        let shared_capture_id = Uuid::new_v4();
        for (session_id, revision) in [(hidden, 1), (visible_session.id, 2)] {
            store
                .save_context_snapshot(&ContextSnapshotRecord {
                    capture_id: shared_capture_id,
                    session_id,
                    revision,
                    schema_version: 1,
                    profile: "metadata".into(),
                    target_generation: 1,
                    started_at: now,
                    frozen_at: now,
                    completed_at: Some(now),
                    manifest_path: dir
                        .path()
                        .join(format!(
                            "context/{shared_capture_id}/manifest.r{revision:04}.v1.sealed.json"
                        ))
                        .display()
                        .to_string(),
                    source_presence_bitmap: 0,
                    source_status_json: "{}".into(),
                    sanitized_hash: "shared".into(),
                    encryption: "none".into(),
                    status: "complete".into(),
                })
                .unwrap();
        }

        let artifacts = store.hidden_short_silent_session_artifacts().unwrap();
        assert_eq!(artifacts.len(), 1);
        assert_eq!(artifacts[0].session_id, hidden);
        assert_eq!(artifacts[0].audio_path.as_deref(), audio_path.to_str());
        assert_eq!(
            artifacts[0].context_artifacts,
            vec![ContextArtifactPath {
                capture_id,
                manifest_path: manifest_path.display().to_string(),
            }]
        );
        assert!(store.get_session(non_silent_hidden).unwrap().is_some());
        assert!(store.get_session(hidden).unwrap().is_some());
        assert!(store.delete_session(hidden).unwrap());
        assert!(store.get_session(hidden).unwrap().is_none());
        assert!(store
            .list_dictation_attempts(hidden, 10, None)
            .unwrap()
            .is_empty());
        assert!(store.list_context_snapshots(hidden).unwrap().is_empty());
    }

    #[test]
    fn expired_context_captures_keep_metadata_rows() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("context-retention.sqlite")).unwrap();
        let mut session = SessionRecord::new();
        session.status = SessionStatus::Completed;
        store.save_session(&session).unwrap();
        let now = Utc::now();
        let old = now - chrono::Duration::days(40);
        let snapshot = |capture_id: Uuid, revision: u64, frozen_at, manifest_path: &str| {
            ContextSnapshotRecord {
                capture_id,
                session_id: session.id,
                revision,
                schema_version: 1,
                profile: "visible".into(),
                target_generation: 1,
                started_at: frozen_at,
                frozen_at,
                completed_at: Some(frozen_at),
                manifest_path: manifest_path.into(),
                source_presence_bitmap: 1,
                source_status_json: "{}".into(),
                sanitized_hash: format!("hash-{revision}"),
                encryption: "keychain".into(),
                status: "complete".into(),
            }
        };
        let expired = Uuid::new_v4();
        let recent = Uuid::new_v4();
        let unavailable = Uuid::new_v4();
        // An old capture with a late archival revision that is also old.
        store
            .save_context_snapshot(&snapshot(expired, 1, old, "context/a/manifest.r0001"))
            .unwrap();
        store
            .save_context_snapshot(&snapshot(expired, 2, old, "context/a/manifest.r0002"))
            .unwrap();
        // An old first revision with a recent archival revision is still live.
        store
            .save_context_snapshot(&snapshot(recent, 1, old, "context/b/manifest.r0001"))
            .unwrap();
        store
            .save_context_snapshot(&snapshot(recent, 2, now, "context/b/manifest.r0002"))
            .unwrap();
        // Unavailable captures never had payload files.
        store
            .save_context_snapshot(&snapshot(unavailable, 1, old, ""))
            .unwrap();

        let cutoff = now - chrono::Duration::days(30);
        let batch = store.expired_context_capture_batch(cutoff, 128).unwrap();
        assert_eq!(
            batch,
            vec![ExpiredContextCapture {
                capture_id: expired,
                manifest_paths: vec![
                    "context/a/manifest.r0001".into(),
                    "context/a/manifest.r0002".into()
                ],
            }]
        );

        assert_eq!(store.mark_context_captures_expired(&[expired]).unwrap(), 2);
        assert!(store
            .expired_context_capture_batch(cutoff, 128)
            .unwrap()
            .is_empty());
        let rows = store.list_context_snapshots(session.id).unwrap();
        assert_eq!(rows.len(), 5);
        for row in rows.iter().filter(|row| row.capture_id == expired) {
            assert_eq!(row.manifest_path, "");
            assert_eq!(row.status, "expired");
            assert!(row.sanitized_hash.starts_with("hash-"));
        }
        assert!(rows
            .iter()
            .filter(|row| row.capture_id == recent)
            .all(|row| row.status == "complete" && !row.manifest_path.is_empty()));
    }

    #[test]
    fn history_limit_applies_after_silent_filtering() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("history-limit.sqlite")).unwrap();
        let mut visible = SessionRecord::new();
        visible.status = SessionStatus::Completed;
        visible.asr_raw = Some("older useful result".into());
        let visible_id = visible.id;
        store.save_session(&visible).unwrap();

        for _ in 0..5 {
            save_history_case(
                &store,
                SessionRecord::new(),
                400,
                Some(PipelineIssueKind::AbsoluteSilence),
                None,
            );
        }

        let history = store.list_history_sessions(1).unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].id, visible_id);
    }

    #[test]
    fn attributed_edit_round_trips_attempt_target_and_field_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("attributed-edit.sqlite")).unwrap();
        let session = SessionRecord::new();
        store.save_session(&session).unwrap();
        let attempt_id = Uuid::new_v4();
        let attribution = EditAttribution {
            attempt_id: Some(attempt_id),
            target_app_name: Some("TextEdit".into()),
            target_bundle_id: Some("com.apple.TextEdit".into()),
            observer: Some("focused_field_poll_v2".into()),
            target_fingerprint_hash: Some("target-hash".into()),
            field_before_hash: Some("before-hash".into()),
            field_after_hash: Some("after-hash".into()),
            status: "confirmed_same_field_span".into(),
            ..EditAttribution::default()
        };

        store
            .add_edit_event_with_attribution(
                session.id,
                EditSource::PostPasteAx,
                "Lumen Asr",
                "Lumen ASR",
                &attribution,
            )
            .unwrap();

        let edits = store.list_edit_events(session.id).unwrap();
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].before_text, "Lumen Asr");
        assert_eq!(edits[0].after_text, "Lumen ASR");
        assert_eq!(edits[0].attribution, attribution);
        let recent = store.list_recent_edit_events(1).unwrap();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].attribution, attribution);
    }

    #[test]
    fn pane_edit_source_round_trips_without_collapsing_to_ax() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("pane-edit.sqlite")).unwrap();
        let session = SessionRecord::new();
        store.save_session(&session).unwrap();

        store
            .add_edit_event(
                session.id,
                EditSource::PostPastePane,
                "Lumen Asr",
                "Lumen ASR",
            )
            .unwrap();

        let edits = store.list_edit_events(session.id).unwrap();
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].source, EditSource::PostPastePane);
    }

    #[test]
    fn edit_observation_records_both_terminal_reason_and_linked_edit() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("edit-observation.sqlite")).unwrap();
        let session = SessionRecord::new();
        store.save_session(&session).unwrap();
        let attempt = store
            .append_dictation_attempt(DictationAttemptRecord::new(session.id))
            .unwrap();
        let edit_id = store
            .add_edit_event(session.id, EditSource::PostPasteAx, "Cortex", "Codex")
            .unwrap();
        let now = Utc::now();
        let observation = EditObservationRecord {
            id: Uuid::new_v4(),
            session_id: session.id,
            attempt_id: attempt.id,
            source: "focused_field_poll_v3".into(),
            status: "completed_with_edit".into(),
            end_reason: "stable_edit_captured".into(),
            target_app_name: Some("TextEdit".into()),
            target_bundle_id: Some("com.apple.TextEdit".into()),
            target_fingerprint_hash: Some("target".into()),
            inserted_text_hash: "inserted".into(),
            field_initial_hash: Some("initial".into()),
            field_final_hash: Some("final".into()),
            normalized_edit_distance: Some(0.33),
            started_at: now,
            completed_at: now,
            edit_event_id: Some(edit_id),
        };

        store.save_edit_observation(&observation).unwrap();
        let records = store.list_edit_observations(session.id).unwrap();

        assert_eq!(records, vec![observation]);
    }

    #[test]
    fn edit_observation_rejects_cross_session_attempts_and_edit_events() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("edit-observation-integrity.sqlite")).unwrap();
        let first = SessionRecord::new();
        let second = SessionRecord::new();
        store.save_session(&first).unwrap();
        store.save_session(&second).unwrap();
        let first_attempt = store
            .append_dictation_attempt(DictationAttemptRecord::new(first.id))
            .unwrap();
        let second_attempt = store
            .append_dictation_attempt(DictationAttemptRecord::new(second.id))
            .unwrap();
        let second_edit = store
            .add_edit_event(second.id, EditSource::PostPasteAx, "before", "after")
            .unwrap();
        let now = Utc::now();
        let base = EditObservationRecord {
            id: Uuid::new_v4(),
            session_id: first.id,
            attempt_id: first_attempt.id,
            source: "focused_field_poll_v3".into(),
            status: "completed_no_edit".into(),
            end_reason: "observation_window_elapsed".into(),
            target_app_name: None,
            target_bundle_id: None,
            target_fingerprint_hash: None,
            inserted_text_hash: "inserted".into(),
            field_initial_hash: None,
            field_final_hash: None,
            normalized_edit_distance: Some(0.0),
            started_at: now,
            completed_at: now,
            edit_event_id: None,
        };

        let mut wrong_attempt = base.clone();
        wrong_attempt.attempt_id = second_attempt.id;
        assert!(store.save_edit_observation(&wrong_attempt).is_err());

        let mut wrong_edit = base;
        wrong_edit.edit_event_id = Some(second_edit);
        assert!(store.save_edit_observation(&wrong_edit).is_err());
        assert!(store.list_edit_observations(first.id).unwrap().is_empty());
    }

    #[test]
    fn attributed_edit_and_terminal_observation_commit_or_roll_back_together() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("atomic-edit-observation.sqlite")).unwrap();
        let first = SessionRecord::new();
        let second = SessionRecord::new();
        store.save_session(&first).unwrap();
        store.save_session(&second).unwrap();
        let first_attempt = store
            .append_dictation_attempt(DictationAttemptRecord::new(first.id))
            .unwrap();
        let second_attempt = store
            .append_dictation_attempt(DictationAttemptRecord::new(second.id))
            .unwrap();
        let now = Utc::now();
        let observation = EditObservationRecord {
            id: Uuid::new_v4(),
            session_id: first.id,
            attempt_id: first_attempt.id,
            source: "focused_field_poll_v3".into(),
            status: "completed_with_edit".into(),
            end_reason: "stable_edit_captured".into(),
            target_app_name: Some("TextEdit".into()),
            target_bundle_id: Some("com.apple.TextEdit".into()),
            target_fingerprint_hash: Some("target".into()),
            inserted_text_hash: "inserted".into(),
            field_initial_hash: Some("before".into()),
            field_final_hash: Some("after".into()),
            normalized_edit_distance: Some(0.25),
            started_at: now,
            completed_at: now,
            edit_event_id: None,
        };
        let attribution = EditAttribution {
            attempt_id: Some(first_attempt.id),
            status: "confirmed_same_field_span".into(),
            ..EditAttribution::default()
        };
        let edit_event_id = store
            .add_edit_event_with_observation(
                first.id,
                EditSource::PostPasteAx,
                "Cortex",
                "Codex",
                &attribution,
                &observation,
            )
            .unwrap();
        assert_eq!(
            store.list_edit_observations(first.id).unwrap()[0].edit_event_id,
            Some(edit_event_id)
        );
        assert_eq!(store.list_edit_events(first.id).unwrap().len(), 1);

        let mut invalid_observation = observation;
        invalid_observation.id = Uuid::new_v4();
        invalid_observation.attempt_id = second_attempt.id;
        let invalid_attribution = EditAttribution {
            attempt_id: Some(second_attempt.id),
            status: "confirmed_same_field_span".into(),
            ..EditAttribution::default()
        };
        assert!(store
            .add_edit_event_with_observation(
                first.id,
                EditSource::PostPasteAx,
                "bad",
                "data",
                &invalid_attribution,
                &invalid_observation,
            )
            .is_err());
        assert_eq!(store.list_edit_events(first.id).unwrap().len(), 1);
    }

    #[test]
    fn migrated_legacy_edit_defaults_deserialize_through_all_store_views() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("legacy-edit.sqlite");
        let session_id = Uuid::new_v4();
        {
            let connection = Connection::open(&database).unwrap();
            connection
                .execute_batch(
                    r#"
                    CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY);
                    INSERT INTO schema_migrations (version) VALUES (3);
                    CREATE TABLE sessions (
                      id TEXT PRIMARY KEY NOT NULL,
                      created_at TEXT NOT NULL,
                      focused_app TEXT,
                      focused_bundle_id TEXT,
                      asr_raw TEXT,
                      corrected TEXT,
                      pasted TEXT,
                      asr_engine TEXT,
                      corrector_engine TEXT,
                      insert_strategy TEXT NOT NULL DEFAULT 'none',
                      audio_path TEXT,
                      status TEXT NOT NULL DEFAULT 'in_progress'
                    );
                    CREATE TABLE edit_events (
                      id TEXT PRIMARY KEY NOT NULL,
                      session_id TEXT NOT NULL,
                      source TEXT NOT NULL,
                      before_text TEXT NOT NULL,
                      after_text TEXT NOT NULL,
                      created_at TEXT NOT NULL
                    );
                    "#,
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO sessions (id, created_at, status) VALUES (?1, ?2, ?3)",
                    params![session_id.to_string(), "2026-07-23T00:00:00Z", "completed"],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO edit_events (
                       id, session_id, source, before_text, after_text, created_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        Uuid::new_v4().to_string(),
                        session_id.to_string(),
                        "post_paste_ax",
                        "旧",
                        "新",
                        "2026-07-23T00:00:01Z"
                    ],
                )
                .unwrap();
        }

        let store = Store::open(&database).unwrap();
        let by_session = store.list_edit_events(session_id).unwrap();
        let recent = store.list_recent_edit_events(1).unwrap();

        assert_eq!(by_session.len(), 1);
        assert_eq!(by_session[0].attribution, EditAttribution::default());
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].attribution, EditAttribution::default());
    }

    #[test]
    fn attempts_are_append_only_and_preserve_pipeline_stages() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("attempts.sqlite")).unwrap();
        let mut session = SessionRecord::new();
        session.status = SessionStatus::Completed;
        store.save_session(&session).unwrap();

        let mut first = DictationAttemptRecord::new(session.id);
        first.status = AttemptStatus::Completed;
        first.asr_raw = Some("cotex".into());
        first.asr_enhanced = Some("cotex".into());
        first.corrected = Some("Codex".into());
        first.inserted = Some("Codex".into());
        first.pipeline_identity.asr_engine = "qwen".into();
        first.pipeline_identity.enhancement_mode = EnhancementMode::None;
        first.pipeline_metrics.audio_duration_ms = 1_000;
        first.pipeline_metrics.asr_ms = 80.0;
        first
            .pipeline_metrics
            .stage_issues
            .push(PipelineStageIssue {
                stage: PipelineStage::Corrector,
                kind: PipelineIssueKind::Fallback,
                message: "timeout".into(),
            });
        first.pipeline_metrics.set_asr_rtf();
        let first = store.append_dictation_attempt(first).unwrap();

        let mut retry = DictationAttemptRecord::new(session.id);
        retry.status = AttemptStatus::Failed;
        retry.failed_stage = Some(PipelineStage::Asr);
        retry.failure_message = Some("worker exited".into());
        let retry = store.append_dictation_attempt(retry).unwrap();

        let attempts = store
            .list_dictation_attempts(session.id, MAX_ATTEMPT_PAGE_SIZE, None)
            .unwrap();
        let stored_first = attempts
            .iter()
            .find(|attempt| attempt.attempt_ordinal == 1)
            .unwrap();
        let stored_retry = attempts
            .iter()
            .find(|attempt| attempt.attempt_ordinal == 2)
            .unwrap();
        assert_eq!(attempts.len(), 2);
        assert_eq!(stored_first.id, first.id);
        assert_eq!(stored_first.asr_raw.as_deref(), Some("cotex"));
        assert_eq!(stored_first.asr_enhanced.as_deref(), Some("cotex"));
        assert_eq!(stored_first.corrected.as_deref(), Some("Codex"));
        assert_eq!(stored_first.inserted.as_deref(), Some("Codex"));
        assert_eq!(stored_first.pipeline_metrics.asr_rtf, Some(0.08));
        assert_eq!(
            stored_first.pipeline_metrics.stage_issues,
            vec![PipelineStageIssue {
                stage: PipelineStage::Corrector,
                kind: PipelineIssueKind::Fallback,
                message: "timeout".into(),
            }]
        );
        assert_eq!(stored_retry.supersedes_attempt_id, Some(first.id));
        assert_eq!(stored_retry.failed_stage, Some(PipelineStage::Asr));
        assert_eq!(retry.supersedes_attempt_id, Some(first.id));
    }

    #[test]
    fn attempt_round_trips_asr_runtime_diagnostics() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("runtime-diagnostics.sqlite")).unwrap();
        let session = SessionRecord::new();
        store.save_session(&session).unwrap();

        let mut attempt = DictationAttemptRecord::new(session.id);
        attempt.pipeline_metrics.asr_runtime = Some(AsrRuntimeDiagnostics {
            worker_reused: Some(true),
            model: Some("Qwen3-ASR-0.6B".into()),
            model_revision: Some("revision-1".into()),
        });
        store.append_dictation_attempt(attempt).unwrap();

        let stored = store
            .list_dictation_attempts(session.id, MAX_ATTEMPT_PAGE_SIZE, None)
            .unwrap();
        let diagnostics = stored[0].pipeline_metrics.asr_runtime.as_ref().unwrap();
        assert_eq!(stored[0].pipeline_metrics.schema_version, 3);
        assert_eq!(diagnostics.worker_reused, Some(true));
        assert_eq!(diagnostics.model.as_deref(), Some("Qwen3-ASR-0.6B"));
        assert_eq!(diagnostics.model_revision.as_deref(), Some("revision-1"));
    }

    #[test]
    fn deleting_session_cascades_attempts() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("cascade.sqlite")).unwrap();
        let session = SessionRecord::new();
        store.save_session(&session).unwrap();
        store
            .append_dictation_attempt(DictationAttemptRecord::new(session.id))
            .unwrap();

        assert!(store.delete_session(session.id).unwrap());
        assert!(store
            .list_dictation_attempts(session.id, MAX_ATTEMPT_PAGE_SIZE, None)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn zero_duration_does_not_produce_invalid_rtf() {
        let mut metrics = PipelineMetrics {
            audio_duration_ms: 0,
            asr_ms: 42.0,
            ..PipelineMetrics::default()
        };
        metrics.set_asr_rtf();
        assert_eq!(metrics.asr_rtf, None);
    }

    #[test]
    fn insertion_success_is_derived_without_collapsing_other_outcomes() {
        let mut metrics = PipelineMetrics::default();
        for outcome in [
            InsertionOutcome::NotRequested,
            InsertionOutcome::Copied,
            InsertionOutcome::Sent,
            InsertionOutcome::Blocked,
            InsertionOutcome::Failed,
        ] {
            metrics.set_insertion_outcome(outcome);
            assert_eq!(metrics.insertion_outcome, outcome);
            assert!(!metrics.insert_succeeded);
        }

        metrics.set_insertion_outcome(InsertionOutcome::Inserted);
        assert_eq!(metrics.insertion_outcome, InsertionOutcome::Inserted);
        assert!(metrics.insert_succeeded);
    }

    #[test]
    fn future_enum_values_degrade_to_unknown() {
        let identity: PipelineIdentity = serde_json::from_str(
            r#"{
                "schema_version": 2,
                "enhancement_mode": "future_context_repair"
            }"#,
        )
        .unwrap();
        assert_eq!(identity.enhancement_mode, EnhancementMode::Unknown);

        let metrics: PipelineMetrics = serde_json::from_str(
            r#"{
                "schema_version": 2,
                "stage_issues": [{
                    "stage": "future_stage",
                    "kind": "future_issue",
                    "message": "newer writer"
                }]
            }"#,
        )
        .unwrap();
        assert_eq!(metrics.stage_issues[0].stage, PipelineStage::Unknown);
        assert_eq!(metrics.stage_issues[0].kind, PipelineIssueKind::Unknown);
        assert_eq!(metrics.insertion_outcome, InsertionOutcome::Unknown);
    }

    #[test]
    fn legacy_insertion_boolean_migrates_without_inventing_a_denominator() {
        let inserted: PipelineMetrics = serde_json::from_str(
            r#"{
                "schema_version": 1,
                "insert_succeeded": true
            }"#,
        )
        .unwrap();
        assert_eq!(inserted.insertion_outcome, InsertionOutcome::Inserted);
        assert!(inserted.insert_succeeded);
        assert_eq!(inserted.corrector_candidate, None);

        let ambiguous_false: PipelineMetrics = serde_json::from_str(
            r#"{
                "schema_version": 1,
                "insert_succeeded": false
            }"#,
        )
        .unwrap();
        assert_eq!(ambiguous_false.insertion_outcome, InsertionOutcome::Unknown);
        assert!(!ambiguous_false.insert_succeeded);
    }

    #[test]
    fn corrector_candidate_roundtrips_and_stays_absent_on_older_rows() {
        let mut metrics = PipelineMetrics::default();
        metrics.corrector_candidate = Some("So you decide based on task complexity?".into());
        let json = serde_json::to_string(&metrics).unwrap();
        let restored: PipelineMetrics = serde_json::from_str(&json).unwrap();
        assert_eq!(
            restored.corrector_candidate.as_deref(),
            Some("So you decide based on task complexity?")
        );

        let legacy: PipelineMetrics = serde_json::from_str(r#"{"schema_version":3}"#).unwrap();
        assert_eq!(legacy.corrector_candidate, None);
    }

    #[test]
    fn session_snapshot_and_attempt_commit_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("atomic.sqlite")).unwrap();
        let mut session = SessionRecord::new();
        session.asr_raw = Some("before".into());
        store.save_session(&session).unwrap();

        let attempt = DictationAttemptRecord::new(session.id);
        store
            .save_session_and_append_attempt(&session, attempt.clone())
            .unwrap();

        session.asr_raw = Some("must roll back".into());
        assert!(store
            .save_session_and_append_attempt(&session, attempt)
            .is_err());

        let stored = store.get_session(session.id).unwrap().unwrap();
        assert_eq!(stored.asr_raw.as_deref(), Some("before"));
        assert_eq!(
            store
                .list_dictation_attempts(session.id, MAX_ATTEMPT_PAGE_SIZE, None)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn session_snapshot_rejects_an_attempt_for_another_session() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("session-mismatch.sqlite")).unwrap();
        let session = SessionRecord::new();
        let other_session = SessionRecord::new();
        store.save_session(&session).unwrap();

        let result = store.save_session_and_append_attempt(
            &session,
            DictationAttemptRecord::new(other_session.id),
        );

        let error = result.unwrap_err().to_string();
        assert!(error.contains(&session.id.to_string()));
        assert!(error.contains(&other_session.id.to_string()));
        assert!(store
            .list_dictation_attempts(session.id, MAX_ATTEMPT_PAGE_SIZE, None)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn malformed_attempt_identifiers_are_rejected_on_read() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("malformed-read.sqlite")).unwrap();
        let session = SessionRecord::new();
        store.save_session(&session).unwrap();
        let attempt = store
            .append_dictation_attempt(DictationAttemptRecord::new(session.id))
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE dictation_attempts SET id='not-a-uuid' WHERE id=?1",
                params![attempt.id.to_string()],
            )
            .unwrap();

        assert!(store
            .list_dictation_attempts(session.id, MAX_ATTEMPT_PAGE_SIZE, None)
            .is_err());
    }

    #[test]
    fn malformed_latest_ordinal_is_rejected_before_allocation() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("malformed-latest.sqlite")).unwrap();
        let session = SessionRecord::new();
        store.save_session(&session).unwrap();
        let attempt = store
            .append_dictation_attempt(DictationAttemptRecord::new(session.id))
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE dictation_attempts SET attempt_ordinal=-1 WHERE id=?1",
                params![attempt.id.to_string()],
            )
            .unwrap();

        assert!(store
            .append_dictation_attempt(DictationAttemptRecord::new(session.id))
            .is_err());
    }

    #[test]
    fn concurrent_connections_append_without_losing_attempts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("concurrent.sqlite");
        let setup = Store::open(&path).unwrap();
        let session = SessionRecord::new();
        setup.save_session(&session).unwrap();
        drop(setup);

        // Open both independent connections before spawning either writer.
        // A setup failure must never strand the other writer at the barrier.
        let writers = [Store::open(&path).unwrap(), Store::open(&path).unwrap()];
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(writers.len()));
        let handles = writers
            .into_iter()
            .map(|store| {
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    for _ in 0..25 {
                        store
                            .append_dictation_attempt(DictationAttemptRecord::new(session.id))
                            .unwrap();
                    }
                })
            })
            .collect::<Vec<_>>();

        for handle in handles {
            handle.join().unwrap();
        }

        let store = Store::open(path).unwrap();
        let attempts = store
            .list_dictation_attempts(session.id, MAX_ATTEMPT_PAGE_SIZE, None)
            .unwrap();
        assert_eq!(attempts.len(), 50);
        assert_eq!(
            attempts
                .iter()
                .map(|attempt| attempt.attempt_ordinal)
                .collect::<Vec<_>>(),
            (1..=50).rev().collect::<Vec<_>>()
        );
        for pair in attempts.windows(2) {
            assert_eq!(pair[0].supersedes_attempt_id, Some(pair[1].id));
        }
        assert_eq!(attempts.last().unwrap().supersedes_attempt_id, None);
    }

    #[test]
    fn attempts_are_returned_in_bounded_cursor_pages() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("pages.sqlite")).unwrap();
        let session = SessionRecord::new();
        store.save_session(&session).unwrap();
        for _ in 0..5 {
            store
                .append_dictation_attempt(DictationAttemptRecord::new(session.id))
                .unwrap();
        }

        let newest = store.list_dictation_attempts(session.id, 2, None).unwrap();
        assert_eq!(
            newest
                .iter()
                .map(|attempt| attempt.attempt_ordinal)
                .collect::<Vec<_>>(),
            vec![5, 4]
        );

        let older = store
            .list_dictation_attempts(session.id, 2, Some(4))
            .unwrap();
        assert_eq!(
            older
                .iter()
                .map(|attempt| attempt.attempt_ordinal)
                .collect::<Vec<_>>(),
            vec![3, 2]
        );
    }

    #[test]
    fn context_snapshot_and_exact_stage_usage_round_trip_with_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("context-round-trip.sqlite")).unwrap();
        let session = SessionRecord::new();
        store.save_session(&session).unwrap();

        let capture_id = Uuid::new_v4();
        let frozen_at = Utc::now();
        let snapshot = ContextSnapshotRecord {
            capture_id,
            session_id: session.id,
            revision: 1,
            schema_version: 1,
            profile: "visible".into(),
            target_generation: 7,
            started_at: frozen_at,
            frozen_at,
            completed_at: Some(frozen_at),
            manifest_path: "context/example/revision-1.envelope.json".into(),
            source_presence_bitmap: 0b111,
            source_status_json: r#"{"target":"succeeded","editor_ax":"succeeded"}"#.into(),
            sanitized_hash: "snapshot-hash".into(),
            encryption: "xchacha20poly1305".into(),
            status: "complete".into(),
        };
        store.save_context_snapshot(&snapshot).unwrap();

        let mut attempt = DictationAttemptRecord::new(session.id);
        attempt.pipeline_inputs = PipelineInputs {
            schema_version: 1,
            context: Some(ContextInputRef {
                capture_id,
                revision: 1,
                snapshot_hash: "snapshot-hash".into(),
                context_schema_version: 1,
                capture_profile: "visible".into(),
                source_presence_bitmap: 0b111,
                source_status_summary: "complete".into(),
            }),
            stage_usages: vec![
                ContextStageUsage {
                    stage: PipelineStage::Asr,
                    sources: vec!["captured_context".into()],
                    projection_schema_version: 1,
                    projection_path: None,
                    projection_hash: None,
                    projection_chars: 0,
                    captured: true,
                    selected: false,
                    consumed: false,
                    sent: false,
                    not_used_reason: Some("engine_context_disabled".into()),
                },
                ContextStageUsage {
                    stage: PipelineStage::Corrector,
                    sources: vec!["personal_dictionary".into()],
                    projection_schema_version: 1,
                    projection_path: Some("context/example/attempt/corrector.envelope.json".into()),
                    projection_hash: Some("corrector-input-hash".into()),
                    projection_chars: 42,
                    captured: true,
                    selected: true,
                    consumed: true,
                    sent: true,
                    not_used_reason: None,
                },
            ],
        };
        attempt.status = AttemptStatus::Completed;
        let saved = store.append_dictation_attempt(attempt).unwrap();

        let snapshots = store.list_context_snapshots(session.id).unwrap();
        assert_eq!(snapshots, vec![snapshot]);
        let attempts = store.list_dictation_attempts(session.id, 10, None).unwrap();
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].id, saved.id);
        assert_eq!(
            attempts[0]
                .pipeline_inputs
                .context
                .as_ref()
                .unwrap()
                .capture_id,
            capture_id
        );
        assert_eq!(attempts[0].pipeline_inputs.stage_usages.len(), 2);
        assert!(!attempts[0].pipeline_inputs.stage_usages[0].sent);
        assert_eq!(
            attempts[0].pipeline_inputs.stage_usages[1]
                .projection_hash
                .as_deref(),
            Some("corrector-input-hash")
        );
    }

    #[test]
    fn context_snapshot_revisions_are_append_only() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("context-revisions.sqlite")).unwrap();
        let session = SessionRecord::new();
        store.save_session(&session).unwrap();
        let capture_id = Uuid::new_v4();
        let frozen_at = Utc::now();
        let snapshot = ContextSnapshotRecord {
            capture_id,
            session_id: session.id,
            revision: 1,
            schema_version: 1,
            profile: "visible".into(),
            target_generation: 1,
            started_at: frozen_at,
            frozen_at,
            completed_at: None,
            manifest_path: "context/revision-1.envelope.json".into(),
            source_presence_bitmap: 1,
            source_status_json: "{}".into(),
            sanitized_hash: "first".into(),
            encryption: "xchacha20poly1305".into(),
            status: "partial".into(),
        };
        store.save_context_snapshot(&snapshot).unwrap();

        let mut conflicting = snapshot.clone();
        conflicting.sanitized_hash = "mutated".into();
        assert!(store.save_context_snapshot(&conflicting).is_err());

        let mut revision_two = snapshot;
        revision_two.revision = 2;
        revision_two.sanitized_hash = "second".into();
        revision_two.status = "complete".into();
        store.save_context_snapshot(&revision_two).unwrap();

        let snapshots = store.list_context_snapshots(session.id).unwrap();
        assert_eq!(snapshots.len(), 2);
        assert_eq!(snapshots[0].sanitized_hash, "first");
        assert_eq!(snapshots[1].sanitized_hash, "second");
    }

    #[test]
    fn pending_learning_survives_notice_ack_and_uses_distinct_dictations() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("review.sqlite")).unwrap();
        let add = |from: &str, to: &str, threshold: u32| {
            let dictation = SessionRecord::new();
            store.save_session(&dictation).unwrap();
            let attempt = store
                .append_dictation_attempt(DictationAttemptRecord::new(dictation.id))
                .unwrap();
            let now = Utc::now();
            let session = EditSessionRecord {
                id: Uuid::new_v4(),
                dictation_session_id: dictation.id,
                attempt_id: attempt.id,
                surface_key_hash: "surface".into(),
                adapter_kind: "test".into(),
                state: EditSessionState::Observing,
                target_app_name: Some("Editor".into()),
                target_bundle_id: Some("test.editor".into()),
                target_fingerprint_hash: "fingerprint".into(),
                original_text: "original".into(),
                original_text_hash: "original-hash".into(),
                started_at: now,
                last_seen_at: now,
                last_edit_at: None,
                finalized_at: None,
                end_reason: None,
                relocation_attempts: 0,
                revision_count: 0,
                final_edit_distance: None,
            };
            store.create_edit_learning_session(&session).unwrap();

            let first = EditRevisionRecord {
                id: Uuid::new_v4(),
                edit_session_id: session.id,
                ordinal: 1,
                observed_at: now,
                trigger: "burst_quiescence".into(),
                after_text: "first edit".into(),
                after_text_hash: "first-hash".into(),
                normalized_edit_distance: 0.5,
                locator_confidence: 1.0,
                bounded: true,
                quiescent: true,
                final_revision: false,
            };
            store.append_edit_learning_revision(&first).unwrap();
            let proposal = LearningProposalRecord {
                id: Uuid::new_v4(),
                edit_session_id: session.id,
                revision_id: first.id,
                kind: "replacement".into(),
                payload_json:
                    serde_json::json!({"fromText":from,"toText":to,"evidenceRevisionId":first.id})
                        .to_string(),
                confidence: 0.86,
                risk: "confirmation_required".into(),
                status: "proposed".into(),
                policy_version: 1,
                created_at: now,
            };
            let mut notice = FeedbackNotice {
                id: Uuid::new_v4(),
                edit_session_id: session.id,
                kind: "learning_candidates_ready".into(),
                message: "候选已准备".into(),
                proposal_ids: vec![proposal.id],
                created_at: now,
                delivered_at: None,
                acknowledged_at: None,
            };
            let id = proposal.id;
            store
                .save_review_batch(&[proposal], &mut notice, threshold)
                .unwrap();
            if notice.message == "已跳过此前忽略的建议。" {
                assert!(notice.acknowledged_at.is_some());
            } else {
                store.acknowledge_edit_learning_feedback(notice.id).unwrap();
            }
            id
        };
        add("OrchadDB", "OrchidDB", 0);
        assert_eq!(store.edit_learning_inbox().unwrap().items.len(), 1);
        assert!(store.list_dictionary().unwrap().is_empty());
        add("OrchadDB", "OrchidDB", 2);
        assert_eq!(store.edit_learning_inbox().unwrap().pending, 0);
        assert_eq!(store.list_dictionary().unwrap()[0].hit_count, 2);
        add("ClondHub", "CloudHub", 0);
        let id = add("ClondHub", "CloudHub", 0);
        assert_eq!(store.edit_learning_inbox().unwrap().pending, 2);
        assert!(store.decide_edit_learning_proposal(id, "rejected").unwrap());
        add("ClondHub", "CloudHub", 2);
        assert_eq!(store.edit_learning_inbox().unwrap().pending, 0);
        add("山谷", "杉谷", 2);
        add("山谷", "杉谷", 2);
        assert_eq!(store.list_dictionary().unwrap().len(), 1);
        assert_eq!(store.edit_learning_inbox().unwrap().pending, 2);
    }

    #[test]
    fn edit_learning_sessions_keep_append_only_revisions_and_durable_feedback() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("edit-learning.sqlite")).unwrap();
        let dictation = SessionRecord::new();
        store.save_session(&dictation).unwrap();
        let attempt = store
            .append_dictation_attempt(DictationAttemptRecord::new(dictation.id))
            .unwrap();
        let now = Utc::now();
        let session = EditSessionRecord {
            id: Uuid::new_v4(),
            dictation_session_id: dictation.id,
            attempt_id: attempt.id,
            surface_key_hash: "surface".into(),
            adapter_kind: "test".into(),
            state: EditSessionState::Observing,
            target_app_name: Some("Editor".into()),
            target_bundle_id: Some("test.editor".into()),
            target_fingerprint_hash: "fingerprint".into(),
            original_text: "original".into(),
            original_text_hash: "original-hash".into(),
            started_at: now,
            last_seen_at: now,
            last_edit_at: None,
            finalized_at: None,
            end_reason: None,
            relocation_attempts: 0,
            revision_count: 0,
            final_edit_distance: None,
        };
        store.create_edit_learning_session(&session).unwrap();

        let first = EditRevisionRecord {
            id: Uuid::new_v4(),
            edit_session_id: session.id,
            ordinal: 1,
            observed_at: now,
            trigger: "burst_quiescence".into(),
            after_text: "first edit".into(),
            after_text_hash: "first-hash".into(),
            normalized_edit_distance: 0.5,
            locator_confidence: 1.0,
            bounded: true,
            quiescent: true,
            final_revision: false,
        };
        let mut second = first.clone();
        second.id = Uuid::new_v4();
        second.ordinal = 2;
        second.after_text = "second edit".into();
        second.after_text_hash = "second-hash".into();
        store.append_edit_learning_revision(&first).unwrap();
        store.append_edit_learning_revision(&second).unwrap();

        let proposal = LearningProposalRecord {
            id: Uuid::new_v4(),
            edit_session_id: session.id,
            revision_id: second.id,
            kind: "term".into(),
            payload_json: r#"{"term":"DSH"}"#.into(),
            confidence: 0.8,
            risk: "reviewable".into(),
            status: "proposed".into(),
            policy_version: 1,
            created_at: now,
        };
        let mut confirmed_proposal = proposal.clone();
        confirmed_proposal.id = Uuid::new_v4();
        confirmed_proposal.revision_id = first.id;
        confirmed_proposal.payload_json = r#"{"term":"ConfirmedTerm"}"#.into();
        let notice = FeedbackNotice {
            id: Uuid::new_v4(),
            edit_session_id: session.id,
            kind: "learning_candidates_ready".into(),
            message: "候选已准备".into(),
            proposal_ids: vec![proposal.id, confirmed_proposal.id],
            created_at: now,
            delivered_at: None,
            acknowledged_at: None,
        };
        store
            .save_edit_learning_proposals_with_feedback(
                &[proposal.clone(), confirmed_proposal.clone()],
                &notice,
            )
            .unwrap();
        assert!(store
            .conn
            .execute(
                "UPDATE edit_sessions SET state='invalid' WHERE id=?1",
                [session.id.to_string()],
            )
            .is_err());
        assert!(store
            .conn
            .execute(
                "UPDATE learning_proposals SET status='invalid' WHERE id=?1",
                [proposal.id.to_string()],
            )
            .is_err());
        let mut rollback_valid = proposal.clone();
        rollback_valid.id = Uuid::new_v4();
        let mut rollback_invalid = proposal.clone();
        rollback_invalid.id = Uuid::new_v4();
        rollback_invalid.payload_json = "not-json".into();
        let rollback_notice = FeedbackNotice {
            id: Uuid::new_v4(),
            proposal_ids: vec![rollback_valid.id, rollback_invalid.id],
            ..notice.clone()
        };
        assert!(store
            .save_edit_learning_proposals_with_feedback(
                &[rollback_valid.clone(), rollback_invalid.clone()],
                &rollback_notice,
            )
            .is_err());
        let proposal_ids = store
            .list_edit_learning_proposals(session.id)
            .unwrap()
            .into_iter()
            .map(|candidate| candidate.id)
            .collect::<Vec<_>>();
        assert!(!proposal_ids.contains(&rollback_valid.id));
        assert!(!proposal_ids.contains(&rollback_invalid.id));
        assert!(!store
            .list_pending_edit_learning_feedback(10)
            .unwrap()
            .iter()
            .any(|pending| pending.id == rollback_notice.id));
        let mut mismatched_entry = DictionaryEntry::term("UnrelatedTerm");
        mismatched_entry.source = DictEntrySource::Learned;
        let mismatch = store
            .confirm_edit_learning_proposal(confirmed_proposal.id, &mismatched_entry)
            .unwrap_err();
        assert!(mismatch
            .to_string()
            .contains("does not match learning proposal"));
        assert!(store.find_term("UnrelatedTerm").unwrap().is_none());
        assert!(store
            .list_edit_learning_proposals(session.id)
            .unwrap()
            .iter()
            .any(|candidate| {
                candidate.id == confirmed_proposal.id && candidate.status == "proposed"
            }));
        let mut confirmed_entry = DictionaryEntry::term("ConfirmedTerm");
        confirmed_entry.source = DictEntrySource::Learned;
        assert!(store
            .confirm_edit_learning_proposal(confirmed_proposal.id, &confirmed_entry)
            .unwrap());
        assert!(store
            .find_term("ConfirmedTerm")
            .unwrap()
            .is_some_and(|entry| entry.confirmed));

        let mut duplicate_proposal = confirmed_proposal.clone();
        duplicate_proposal.id = Uuid::new_v4();
        duplicate_proposal.status = "proposed".into();
        let duplicate_notice = FeedbackNotice {
            id: Uuid::new_v4(),
            proposal_ids: vec![duplicate_proposal.id],
            ..notice.clone()
        };
        store
            .save_edit_learning_proposals_with_feedback(
                &[duplicate_proposal.clone()],
                &duplicate_notice,
            )
            .unwrap();
        let mut duplicate_entry = DictionaryEntry::term("ConfirmedTerm");
        duplicate_entry.source = DictEntrySource::Learned;
        assert!(store
            .confirm_edit_learning_proposal(duplicate_proposal.id, &duplicate_entry)
            .unwrap());
        let duplicate_count: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM dictionary_entries WHERE kind='term' AND term='ConfirmedTerm'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(duplicate_count, 1);

        let mut rejected_proposal = proposal.clone();
        rejected_proposal.id = Uuid::new_v4();
        rejected_proposal.payload_json = r#"{"term":"RejectedTerm"}"#.into();
        let rejected_notice = FeedbackNotice {
            id: Uuid::new_v4(),
            proposal_ids: vec![rejected_proposal.id],
            ..notice.clone()
        };
        store
            .save_edit_learning_proposals_with_feedback(
                &[rejected_proposal.clone()],
                &rejected_notice,
            )
            .unwrap();
        assert!(store
            .decide_edit_learning_proposal(rejected_proposal.id, "rejected")
            .unwrap());
        assert!(!store
            .decide_edit_learning_proposal(rejected_proposal.id, "rejected")
            .unwrap());
        assert!(store
            .decide_edit_learning_proposal(rejected_proposal.id, "reverted")
            .is_err());

        let mut third = second.clone();
        third.id = Uuid::new_v4();
        third.ordinal = 3;
        third.after_text = "third edit".into();
        third.after_text_hash = "third-hash".into();
        let recorded_notice = FeedbackNotice {
            id: Uuid::new_v4(),
            edit_session_id: session.id,
            kind: "edit_recorded".into(),
            message: "修改已记录".into(),
            proposal_ids: Vec::new(),
            created_at: now,
            delivered_at: None,
            acknowledged_at: None,
        };
        store
            .enqueue_edit_learning_feedback(&recorded_notice)
            .unwrap();
        let mut rolled_back_revision = third.clone();
        rolled_back_revision.id = Uuid::new_v4();
        rolled_back_revision.ordinal = 30;
        assert!(store
            .supersede_edit_learning_proposals(session.id, Uuid::new_v4())
            .is_err());
        assert!(store
            .list_edit_learning_proposals(session.id)
            .unwrap()
            .iter()
            .any(|candidate| candidate.id == proposal.id && candidate.status == "proposed"));
        store
            .conn
            .execute_batch(
                r#"
                CREATE TEMP TRIGGER reject_proposal_supersession
                BEFORE UPDATE OF status ON learning_proposals
                WHEN NEW.status='superseded'
                BEGIN
                  SELECT RAISE(ABORT, 'forced supersession failure');
                END;
                "#,
            )
            .unwrap();
        assert!(store
            .append_edit_learning_revision_and_supersede(&rolled_back_revision)
            .is_err());
        assert!(!store
            .list_edit_learning_revisions(session.id)
            .unwrap()
            .iter()
            .any(|revision| revision.id == rolled_back_revision.id));
        assert!(store
            .list_pending_edit_learning_feedback(20)
            .unwrap()
            .iter()
            .any(|pending| pending.id == recorded_notice.id));
        store
            .conn
            .execute_batch("DROP TRIGGER reject_proposal_supersession")
            .unwrap();
        assert_eq!(
            store
                .append_edit_learning_revision_and_supersede(&third)
                .unwrap(),
            vec![proposal.id]
        );
        assert!(!store
            .list_pending_edit_learning_feedback(20)
            .unwrap()
            .iter()
            .any(|pending| pending.id == recorded_notice.id));
        let superseded_notice = FeedbackNotice {
            id: Uuid::new_v4(),
            edit_session_id: session.id,
            kind: "learning_candidates_superseded".into(),
            message: "旧候选已撤回".into(),
            proposal_ids: Vec::new(),
            created_at: now,
            delivered_at: None,
            acknowledged_at: None,
        };
        store
            .enqueue_edit_learning_feedback(&superseded_notice)
            .unwrap();
        let final_recorded_notice = FeedbackNotice {
            id: Uuid::new_v4(),
            ..recorded_notice.clone()
        };
        store
            .enqueue_edit_learning_feedback(&final_recorded_notice)
            .unwrap();
        let pending = store.list_pending_edit_learning_feedback(20).unwrap();
        assert!(pending
            .iter()
            .any(|notice| notice.id == final_recorded_notice.id));
        assert!(!pending
            .iter()
            .any(|notice| notice.id == superseded_notice.id));
        let mut current_proposal = proposal.clone();
        current_proposal.id = Uuid::new_v4();
        current_proposal.revision_id = third.id;
        current_proposal.payload_json = r#"{"term":"CurrentTerm"}"#.into();
        let current_notice = FeedbackNotice {
            id: Uuid::new_v4(),
            proposal_ids: vec![current_proposal.id],
            ..notice.clone()
        };
        store
            .save_edit_learning_proposals_with_feedback(
                &[current_proposal.clone()],
                &current_notice,
            )
            .unwrap();

        let proposals = store.list_edit_learning_proposals(session.id).unwrap();
        assert_eq!(
            proposals
                .iter()
                .find(|candidate| candidate.id == proposal.id)
                .unwrap()
                .status,
            "superseded"
        );
        assert_eq!(
            proposals
                .iter()
                .find(|candidate| candidate.id == confirmed_proposal.id)
                .unwrap()
                .status,
            "confirmed"
        );
        assert_eq!(
            proposals
                .iter()
                .find(|candidate| candidate.id == current_proposal.id)
                .unwrap()
                .status,
            "proposed"
        );

        assert_eq!(
            store.list_edit_learning_revisions(session.id).unwrap(),
            vec![first, second, third]
        );
        assert_eq!(
            store.list_pending_edit_learning_feedback(10).unwrap(),
            vec![current_notice.clone()]
        );
        store
            .mark_edit_learning_feedback_delivered(current_notice.id)
            .unwrap();
        store
            .acknowledge_edit_learning_feedback(current_notice.id)
            .unwrap();
        assert!(store
            .mark_edit_learning_feedback_delivered(Uuid::new_v4())
            .is_err());
        assert!(store
            .acknowledge_edit_learning_feedback(Uuid::new_v4())
            .is_err());
        assert!(store
            .list_pending_edit_learning_feedback(10)
            .unwrap()
            .is_empty());

        let mut failed_session = session.clone();
        failed_session.id = Uuid::new_v4();
        failed_session.state = EditSessionState::Failed;
        failed_session.finalized_at = Some(now);
        failed_session.end_reason = Some("surface_unavailable".into());
        let failed_notice = FeedbackNotice {
            id: Uuid::new_v4(),
            edit_session_id: failed_session.id,
            kind: "observation_unavailable".into(),
            message: "监听不可用".into(),
            proposal_ids: Vec::new(),
            created_at: now,
            delivered_at: None,
            acknowledged_at: None,
        };
        store
            .conn
            .execute_batch(&format!(
                r#"
                CREATE TEMP TRIGGER reject_failure_notice
                BEFORE INSERT ON feedback_outbox
                WHEN NEW.id='{}'
                BEGIN
                  SELECT RAISE(ABORT, 'forced feedback failure');
                END;
                "#,
                failed_notice.id
            ))
            .unwrap();
        assert!(store
            .save_edit_learning_observation_failure_with_feedback(&failed_session, &failed_notice,)
            .is_err());
        let failed_session_count: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM edit_sessions WHERE id=?1",
                [failed_session.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(failed_session_count, 0);
        store
            .conn
            .execute_batch("DROP TRIGGER reject_failure_notice")
            .unwrap();

        let (sessions_redacted, revisions_redacted) =
            store.redact_edit_learning_evidence_text().unwrap();
        assert_eq!((sessions_redacted, revisions_redacted), (1, 3));
        assert_eq!(store.redact_edit_learning_evidence_text().unwrap(), (0, 0));
        assert!(store
            .list_edit_learning_revisions(session.id)
            .unwrap()
            .iter()
            .all(|revision| revision.after_text.is_empty()));
        let persisted_original: String = store
            .conn
            .query_row(
                "SELECT original_text FROM edit_sessions WHERE id=?1",
                [session.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert!(persisted_original.is_empty());

        assert_eq!(
            store
                .finalize_incomplete_edit_learning_sessions("application_restarted")
                .unwrap(),
            1
        );
        assert_eq!(
            store
                .finalize_incomplete_edit_learning_sessions("application_restarted")
                .unwrap(),
            0
        );
        let persisted_lifecycle: (String, Option<String>) = store
            .conn
            .query_row(
                "SELECT state, end_reason FROM edit_sessions WHERE id=?1",
                [session.id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(persisted_lifecycle.0, "finalized");
        assert_eq!(
            persisted_lifecycle.1.as_deref(),
            Some("application_restarted")
        );
    }

    #[test]
    fn acknowledged_edit_learning_feedback_is_indexed_and_purged_without_losing_pending_rows() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("feedback-retention.sqlite")).unwrap();
        let dictation = SessionRecord::new();
        store.save_session(&dictation).unwrap();
        let attempt = store
            .append_dictation_attempt(DictationAttemptRecord::new(dictation.id))
            .unwrap();
        let now = Utc::now();
        let session = EditSessionRecord {
            id: Uuid::new_v4(),
            dictation_session_id: dictation.id,
            attempt_id: attempt.id,
            surface_key_hash: "surface".into(),
            adapter_kind: "test".into(),
            state: EditSessionState::Observing,
            target_app_name: Some("Editor".into()),
            target_bundle_id: Some("test.editor".into()),
            target_fingerprint_hash: "fingerprint".into(),
            original_text: String::new(),
            original_text_hash: "original-hash".into(),
            started_at: now,
            last_seen_at: now,
            last_edit_at: None,
            finalized_at: None,
            end_reason: None,
            relocation_attempts: 0,
            revision_count: 0,
            final_edit_distance: None,
        };
        store.create_edit_learning_session(&session).unwrap();

        let acknowledged = FeedbackNotice {
            id: Uuid::new_v4(),
            edit_session_id: session.id,
            kind: "edit_recorded".into(),
            message: "已记录".into(),
            proposal_ids: Vec::new(),
            created_at: now,
            delivered_at: None,
            acknowledged_at: None,
        };
        store.enqueue_edit_learning_feedback(&acknowledged).unwrap();
        store
            .acknowledge_edit_learning_feedback(acknowledged.id)
            .unwrap();
        let pending = FeedbackNotice {
            id: Uuid::new_v4(),
            kind: "observation_unavailable".into(),
            message: "待处理".into(),
            ..acknowledged.clone()
        };
        store.enqueue_edit_learning_feedback(&pending).unwrap();

        let indexes = store
            .conn
            .prepare("PRAGMA index_list(feedback_outbox)")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(indexes
            .iter()
            .any(|name| name == "idx_feedback_outbox_session_pending_kind"));
        assert_eq!(
            store
                .purge_acknowledged_edit_learning_feedback_before(
                    Utc::now() + chrono::Duration::seconds(1),
                )
                .unwrap(),
            1
        );
        assert_eq!(
            store.list_pending_edit_learning_feedback(10).unwrap(),
            vec![pending]
        );
    }
}
