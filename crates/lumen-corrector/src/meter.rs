//! The preview worker and the final request share one meter per dictation.
//! It lives outside the request future so a timeout retains previous turns.
use lumen_core::performance::AiTiming;
use std::{
    future::Future,
    sync::{Arc, Mutex},
    time::Instant,
};

#[derive(Clone, Default)]
pub struct Meter(Arc<Mutex<AiTiming>>);
tokio::task_local! { static ACTIVE: Meter; }

impl Meter {
    pub async fn scope<F: Future>(&self, work: F) -> F::Output {
        ACTIVE.scope(self.clone(), work).await
    }
    pub fn mark_stop(&self) {
        if let Ok(mut stats) = self.0.lock() {
            stats.before_stop = stats.requests;
        }
    }
    pub fn final_budget(&self, remaining: std::time::Duration) {
        if let Ok(mut stats) = self.0.lock() {
            stats.final_budget_ms = Some(remaining.as_millis() as u64);
        }
    }
    pub fn revision_reuse(&self, reuse: lumen_core::performance::RevisionReuse) {
        if let Ok(mut stats) = self.0.lock() {
            stats.revision_reuse = Some(reuse);
        }
    }
    pub fn snapshot(&self) -> AiTiming {
        self.0.lock().map(|v| v.clone()).unwrap_or_default()
    }
}

fn update(f: impl FnOnce(&mut AiTiming)) {
    let _ = ACTIVE.try_with(|meter| {
        if let Ok(mut timing) = meter.0.lock() {
            f(&mut timing);
        }
    });
}

pub(crate) fn sent() -> Instant {
    update(|m| m.requests += 1);
    Instant::now()
}

pub(crate) fn headers(start: Instant) {
    update(|m| {
        m.first_headers_ms
            .get_or_insert(start.elapsed().as_millis() as u64);
    });
}

pub(crate) fn received(start: Instant, has_text: bool, usage: Option<&serde_json::Value>) {
    update(|m| {
        let ms = start.elapsed().as_millis() as u64;
        m.responses += 1;
        m.response_sum_ms += ms;
        if has_text {
            m.first_text_ms.get_or_insert(ms);
        }
        let Some(usage) = usage else {
            return;
        };
        let count = |key: &str| usage.get(key).and_then(|v| v.as_u64());
        let input = count("prompt_tokens").or_else(|| count("input_tokens"));
        let output = count("completion_tokens").or_else(|| count("output_tokens"));
        if let Some(n) = input {
            m.input_tokens = Some(m.input_tokens.unwrap_or_default().saturating_add(n));
        }
        if let Some(n) = output {
            m.output_tokens = Some(m.output_tokens.unwrap_or_default().saturating_add(n));
        }
        if input.is_some() && output.is_some() {
            m.usage_reports += 1;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn meters_are_scoped_and_preserve_partial_usage() {
        let a = Meter::default();
        let b = Meter::default();
        a.scope(async {
            let start = sent();
            headers(start);
            received(
                start,
                true,
                Some(&serde_json::json!({"prompt_tokens":12,"completion_tokens":4})),
            );
            b.scope(async {
                received(sent(), false, None);
            })
            .await;
            received(
                sent(),
                true,
                Some(&serde_json::json!({"input_tokens":3,"output_tokens":0})),
            );
            sent(); // pending at cancellation
        })
        .await;
        let stats = a.snapshot();
        assert_eq!(
            (stats.requests, stats.responses, stats.usage_reports),
            (3, 2, 2)
        );
        assert_eq!(
            (stats.input_tokens, stats.output_tokens),
            (Some(15), Some(4))
        );
        assert!(stats.first_text_ms.is_some());
        assert_eq!(b.snapshot().input_tokens, None);
        assert_eq!(b.snapshot().first_text_ms, None);
    }
}
