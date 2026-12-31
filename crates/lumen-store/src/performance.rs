use super::*;

// Do not serialize whole attempts here. In particular, metrics can contain a
// discarded correction and free-form error messages.
#[derive(Serialize)]
pub struct PerformanceRow {
    created_at: String,
    engine: String,
    model: Option<String>,
    audio_ms: u64,
    preprocess_ms: f64,
    asr_ms: f64,
    enhancement_ms: f64,
    corrector_ms: f64,
    insert_ms: f64,
    total_ms: f64,
    fallback: bool,
    timeout: bool,
    outcome: InsertionOutcome,
    timing: Option<lumen_core::performance::DictationTiming>,
}

impl Store {
    /// Only the initial completed attempt measures the original release.
    /// Retranscribing an old recording must not skew hotkey statistics.
    pub fn dictation_performance(&self, since: DateTime<Utc>) -> Result<Vec<PerformanceRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT a.created_at, a.pipeline_identity_json, a.pipeline_metrics_json
             FROM sessions s JOIN dictation_attempts a ON a.session_id = s.id AND a.attempt_ordinal=1
             WHERE s.history_visible=1 AND s.created_at >= ?1 AND a.status='completed'
             ORDER BY s.created_at DESC LIMIT 5001"
        )?;
        let mut rows = stmt.query([since.to_rfc3339()])?;
        let mut result = Vec::new();
        while let Some(row) = rows.next()? {
            let Ok(m) = serde_json::from_str::<PipelineMetrics>(row.get_ref(2)?.as_str()?) else {
                continue;
            };
            let id = serde_json::from_str::<PipelineIdentity>(row.get_ref(1)?.as_str()?)
                .unwrap_or_default();
            let timeout = m.stage_issues.iter().any(|issue| {
                issue.stage == PipelineStage::Corrector
                    && matches!(issue.message.as_str(), "timeout" | "tail_timeout")
            });
            result.push(PerformanceRow {
                created_at: row.get(0)?,
                engine: id.asr_engine,
                model: id.corrector_model,
                audio_ms: m.audio_duration_ms,
                preprocess_ms: m.preprocess_ms,
                asr_ms: m.asr_ms,
                enhancement_ms: m.enhancement_ms,
                corrector_ms: m.corrector_ms,
                insert_ms: m.insert_ms,
                total_ms: m.total_ms,
                fallback: m.corrector_fallback,
                timeout,
                outcome: m.insertion_outcome,
                timing: m.timing,
            });
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn performance_excludes_private_fields_retries_and_deleted_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let db = Store::open(dir.path().join("test.sqlite")).unwrap();
        let mut session = SessionRecord::new();
        session.status = SessionStatus::Completed;
        db.save_session(&session).unwrap();
        let mut a = DictationAttemptRecord::new(session.id);
        a.status = AttemptStatus::Completed;
        a.asr_raw = Some("private input".into());
        a.pipeline_metrics.corrector_candidate = Some("private candidate".into());
        a.pipeline_metrics.stage_issues.push(PipelineStageIssue {
            stage: PipelineStage::Corrector,
            kind: PipelineIssueKind::Fallback,
            message: "tail_timeout".into(),
        });
        a.pipeline_metrics
            .timing
            .get_or_insert_with(Default::default)
            .ai
            .input_tokens = Some(34);
        db.append_dictation_attempt(a).unwrap();
        let mut retry = DictationAttemptRecord::new(session.id);
        retry.status = AttemptStatus::Completed;
        db.append_dictation_attempt(retry).unwrap();
        let since = Utc::now() - chrono::Duration::days(1);
        let rows = db.dictation_performance(since).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].timeout);
        assert_eq!(rows[0].timing.as_ref().unwrap().ai.input_tokens, Some(34));
        assert!(!serde_json::to_string(&rows).unwrap().contains("private"));
        assert!(db
            .dictation_performance(Utc::now() + chrono::Duration::days(1))
            .unwrap()
            .is_empty());
        db.delete_session(session.id).unwrap();
        assert!(db.dictation_performance(since).unwrap().is_empty());
    }
}
