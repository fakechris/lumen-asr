//! Session-local speculative cleanup for confirmed dictation snapshots.
//! Only accumulated, confirmed speech goes to the configured corrector.
//! No screen capture, other applications' text or dictionary is attached.
use crate::config::{AppConfig, VolcDictationMode};
use crate::corrector_svc::{
    run_correct_with_intent_and_context, run_identity, CorrectorRunIdentity,
};
use lumen_corrector::{CorrectOutcome, CorrectorFallbackReason};
use lumen_prompts::IntentSpec;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

const MAX_EARLY_REQUESTS: usize = 8;
const MAX_EARLY_BYTES: usize = 8192;
const FINAL_BUDGET: Duration = Duration::from_millis(1500);

pub(crate) struct Revision {
    input: watch::Sender<String>,
    output: watch::Receiver<Option<(String, CorrectOutcome)>>,
    task: tokio::task::JoinHandle<()>,
    identity: CorrectorRunIdentity,
    snapshot: Arc<AppConfig>,
}
impl Drop for Revision {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn enabled(config: &AppConfig, intent: &IntentSpec) -> bool {
    matches!(intent, IntentSpec::Default)
        && config.asr.provider == "volcengine"
        && config.asr.realtime_enabled
        && config.asr.volc_dictation_mode == VolcDictationMode::Incremental
        && run_identity(config, IntentSpec::Default).provider != "none"
}

impl Revision {
    pub fn start(config: AppConfig, intent: &IntentSpec) -> Option<Self> {
        if !enabled(&config, intent) {
            return None;
        }
        let identity = run_identity(&config, IntentSpec::Default);
        let snapshot = Arc::new(config);
        let config = Arc::clone(&snapshot);
        let (input, mut changes) = watch::channel(String::new());
        let (results, output) = watch::channel(None);
        let task = tokio::spawn(async move {
            let mut requests = 0;
            while changes.changed().await.is_ok() {
                // Coalesce nearby corrections. Only the newest snapshot can win.
                tokio::time::sleep(Duration::from_millis(100)).await;
                let text = changes.borrow_and_update().clone();
                if text.trim().is_empty() || text.len() > MAX_EARLY_BYTES {
                    continue;
                }
                if requests >= MAX_EARLY_REQUESTS {
                    break;
                }
                requests += 1;
                let answer = run_correct_with_intent_and_context(
                    &config,
                    &text,
                    &[],
                    IntentSpec::Default,
                    None,
                )
                .await;
                if results.send(Some((text, answer))).is_err() {
                    break;
                }
            }
        });
        Some(Self {
            input,
            output,
            task,
            identity,
            snapshot,
        })
    }
    pub fn sender(&self) -> watch::Sender<String> {
        self.input.clone()
    }

    pub fn matches(&self, config: &AppConfig, intent: &IntentSpec) -> bool {
        enabled(config, intent)
            && self.identity == run_identity(config, IntentSpec::Default)
            && self.snapshot.corrector.active_profile_id == config.corrector.active_profile_id
            && self.snapshot.corrector.base_url == config.corrector.base_url
            && self.snapshot.corrector.effective_api_key() == config.corrector.effective_api_key()
    }

    // A correction, a changed number or a late tail invalidates the previous
    // hypothesis. Never splice an edited prefix onto an unverified suffix.
    pub async fn finish(mut self, config: &AppConfig, text: &str) -> CorrectOutcome {
        let pending = *self.input.borrow() == text && !self.task.is_finished();
        let request = async {
            loop {
                if let Some((source, answer)) = self.output.borrow_and_update().as_ref() {
                    if source == text {
                        return answer.clone();
                    }
                }
                if !pending || self.output.changed().await.is_err() {
                    break;
                }
            }
            self.task.abort();
            run_correct_with_intent_and_context(config, text, &[], IntentSpec::Default, None).await
        };
        let mut answer = match tokio::time::timeout(FINAL_BUDGET, request).await {
            Ok(answer) => answer,
            Err(_) => {
                let mut result = lumen_corrector::preprocess_only(text, &Default::default());
                result.fallback_reason = Some(CorrectorFallbackReason::Timeout);
                result.into()
            }
        };
        if !answer.result.model_applied || answer.result.text.trim().is_empty() {
            answer.result.model_applied = false;
            answer.result.text = text.to_owned();
        }
        answer
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn config() -> AppConfig {
        let mut cfg = AppConfig::default();
        cfg.asr.provider = "volcengine".into();
        cfg.asr.realtime_enabled = true;
        cfg.asr.volc_dictation_mode = VolcDictationMode::Incremental;
        cfg.corrector.enabled = true;
        cfg.corrector.provider = "openai_compatible".into();
        cfg.corrector.model = "fixture".into();
        cfg.corrector.api_key.clear();
        cfg.corrector.base_url = "http://127.0.0.1:1/v1".into();
        cfg.output.cleanup = "medium".into();
        cfg
    }

    #[test]
    fn legacy_configuration_never_enables_background_requests() {
        let old: crate::config::AsrServiceConfig =
            toml::from_str("provider='volcengine'\nrealtime_enabled=true").unwrap();
        assert_eq!(old.volc_dictation_mode, VolcDictationMode::Legacy);
        let mut cfg = config();
        assert!(enabled(&cfg, &IntentSpec::Default));
        assert!(!enabled(&cfg, &IntentSpec::Raw));
        cfg.asr.volc_dictation_mode = VolcDictationMode::TwoPass;
        assert!(!enabled(&cfg, &IntentSpec::Default));
        cfg.asr.volc_dictation_mode = VolcDictationMode::Incremental;
        cfg.corrector.enabled = false;
        assert!(!enabled(&cfg, &IntentSpec::Default));
        cfg.corrector.enabled = true;
        cfg.asr.provider = "openai_audio".into();
        assert!(!enabled(&cfg, &IntentSpec::Default));
    }

    async fn mock(answers: Vec<&'static str>) -> (AppConfig, tokio::task::JoinHandle<Vec<String>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut cfg = config();
        cfg.corrector.base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let mut messages = vec![];
            for answer in answers {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut data = Vec::new();
                loop {
                    let n = stream.read_buf(&mut data).await.unwrap();
                    assert!(n > 0 && data.len() < 100000);
                    if let Some(end) = data.windows(4).position(|p| p == b"\r\n\r\n") {
                        let header = String::from_utf8_lossy(&data[..end]).to_ascii_lowercase();
                        let size: usize = header
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .unwrap()
                            .trim()
                            .parse()
                            .unwrap();
                        if data.len() >= end + 4 + size {
                            let body: serde_json::Value =
                                serde_json::from_slice(&data[end + 4..]).unwrap();
                            messages
                                .push(body["messages"][1]["content"].as_str().unwrap().to_string());
                            break;
                        }
                    }
                }
                let body=serde_json::json!({"choices":[{"message":{"content":answer},"finish_reason":"stop"}]}).to_string();
                stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",body.len(),body).as_bytes()).await.unwrap();
            }
            messages
        });
        (cfg, task)
    }

    #[tokio::test]
    async fn confirmed_text_reuses_one_checked_answer() {
        let (cfg, server) = mock(vec!["明天开会。"]).await;
        let mut worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        worker.sender().send_replace("明天开会".into());
        tokio::time::timeout(Duration::from_secs(3), worker.output.changed())
            .await
            .unwrap()
            .unwrap();
        let answer = worker.finish(&cfg, "明天开会").await;
        assert!(answer.result.model_applied);
        assert_eq!(answer.result.text, "明天开会。");
        assert_eq!(server.await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn burst_only_sends_the_newest_confirmed_snapshot() {
        let (cfg, server) = mock(vec!["明天开会。"]).await;
        let worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        let input = worker.sender();
        input.send_replace("明天".into());
        input.send_replace("明天开会".into());
        let answer = worker.finish(&cfg, "明天开会").await;
        assert_eq!(answer.result.text, "明天开会。");
        let requests = server.await.unwrap();
        assert!(requests[0].contains("明天开会"));
    }

    #[tokio::test]
    async fn corrected_final_cannot_reuse_superseded_text() {
        let (cfg, server) = mock(vec!["明天开会。", "后天开会。"]).await;
        let mut worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        worker.sender().send_replace("明天开会".into());
        tokio::time::timeout(Duration::from_secs(3), worker.output.changed())
            .await
            .unwrap()
            .unwrap();
        let answer = worker.finish(&cfg, "后天开会").await;
        assert_eq!(answer.result.text, "后天开会。");
        let requests = tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
        assert!(requests[1].contains("后天开会"));
    }

    #[tokio::test]
    async fn changed_profile_and_cancel_discard_the_worker() {
        let mut cfg = config();
        let worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        let sender = worker.sender();
        assert!(worker.matches(&cfg, &IntentSpec::Default));
        cfg.corrector.api_key = "test-replacement".into();
        assert!(!worker.matches(&cfg, &IntentSpec::Default));
        cfg.corrector.api_key.clear();
        cfg.corrector.active_profile_id.push_str("-other");
        assert!(!worker.matches(&cfg, &IntentSpec::Default));
        drop(worker);
        tokio::time::timeout(Duration::from_secs(1), sender.closed())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn stalled_model_returns_exact_asr_text() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut cfg = config();
        cfg.corrector.base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        let answer = worker.finish(&cfg, "明天开会").await;
        assert_eq!(answer.result.text, "明天开会");
        assert!(!answer.result.model_applied);
        assert_eq!(
            answer.result.fallback_reason,
            Some(CorrectorFallbackReason::Timeout)
        );
    }
}
