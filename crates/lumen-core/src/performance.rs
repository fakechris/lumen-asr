//! Numeric diagnostics only. Missing observations are not zero-duration events.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DictationTiming {
    pub stream: Option<StreamTiming>,
    pub ai: AiTiming,
    pub focus_ms: Option<f64>,
    pub delivery_ms: Option<f64>,
    pub before_inject_ms: Option<f64>,
    pub inject_ms: Option<f64>,
    pub after_inject_ms: Option<f64>,
    pub text_ready_ms: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StreamTiming {
    pub local_review_ms: Option<f64>,
    pub local_review_applied: Option<bool>,
    pub recorded_samples: Option<u64>,
    pub queued_samples: Option<u64>,
    pub peak_buffer_units: Option<u64>,
    pub queue_overflow: Option<bool>,
    pub batch_fallback: bool,
    pub two_pass: bool,
    pub pause_preview: bool,
    pub incremental: bool,
    pub first_partial_ms: Option<u64>,
    pub updates: u32,
    pub mean_gap_ms: Option<f64>,
    pub max_gap_ms: Option<u64>,
    pub mean_lag_ms: Option<f64>,
    pub lag_samples: u32,
    pub finish_ms: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AiTiming {
    pub revision_reuse: Option<RevisionReuse>,
    pub requests: u32,
    pub before_stop: u32,
    pub final_budget_ms: Option<u64>,
    pub responses: u32,
    pub first_headers_ms: Option<u64>,
    pub first_text_ms: Option<u64>,
    pub response_sum_ms: u64,
    pub usage_reports: u32,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RevisionReuse {
    Full,
    Prefix,
    Miss,
}
