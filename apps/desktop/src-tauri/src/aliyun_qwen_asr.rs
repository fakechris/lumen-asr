//! Aliyun Qwen-Audio-4-ASR-Streaming batch adapter for dictation and meeting
//! cloud turns. The model only exposes the streaming WebSocket API, so this
//! engine runs one complete streaming session per request: open, send the
//! whole 16 kHz PCM payload in ~100 ms frames, finish-task, and collect the
//! final transcript. The live dictation path uses [`crate::realtime_asr`]
//! directly; this adapter exists for fallback and per-turn meeting ASR.

use async_trait::async_trait;
use lumen_asr::{AsrEngine, AsrEngineId, AsrError, AsrRequest, AsrResult};
use std::time::Duration;

use crate::realtime_asr::{QWEN_DEFAULT_ENDPOINT, QWEN_DEFAULT_MODEL};

pub const ENGINE_LABEL: &str = "aliyun_qwen";

#[derive(Debug, Clone)]
pub struct AliyunQwenAsrConfig {
    /// WebSocket endpoint (or base host; normalized by the realtime route).
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub language: String,
    pub timeout: Duration,
    pub smooth_level: u8,
    pub smooth_prompt: String,
    pub hotwords: Vec<String>,
}

impl Default for AliyunQwenAsrConfig {
    fn default() -> Self {
        Self {
            base_url: QWEN_DEFAULT_ENDPOINT.into(),
            api_key: String::new(),
            model: QWEN_DEFAULT_MODEL.into(),
            language: String::new(),
            timeout: Duration::from_secs(120),
            smooth_level: 0,
            smooth_prompt: String::new(),
            hotwords: Vec::new(),
        }
    }
}

pub struct AliyunQwenAsr {
    config: AliyunQwenAsrConfig,
}

impl AliyunQwenAsr {
    pub fn new(config: AliyunQwenAsrConfig) -> Result<Self, AsrError> {
        Ok(Self { config })
    }

    fn model(&self) -> String {
        let model = self.config.model.trim();
        if model.is_empty() {
            QWEN_DEFAULT_MODEL.to_string()
        } else {
            model.to_string()
        }
    }
}

/// Convert mono f32 samples to PCM16 little-endian bytes (16 kHz input).
fn pcm16_bytes(samples: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(samples.len() * 2);
    for &sample in samples {
        let clamped = sample.clamp(-1.0, 1.0);
        let value = (clamped * i16::MAX as f32).round() as i16;
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes
}

#[async_trait]
impl AsrEngine for AliyunQwenAsr {
    fn id(&self) -> AsrEngineId {
        // No dedicated EngineKind variant exists; the product label travels in
        // `engine_label`.
        AsrEngineId::Other
    }

    fn is_supported(&self) -> bool {
        !self.config.api_key.trim().is_empty()
    }

    fn max_audio_bytes(&self) -> Option<usize> {
        // Streaming frames have no single-request payload cap.
        None
    }

    async fn transcribe(&self, req: AsrRequest) -> Result<AsrResult, AsrError> {
        if req.samples.is_empty() {
            return Err(AsrError::EmptyAudio);
        }
        if !self.is_supported() {
            return Err(AsrError::Unsupported(
                "aliyun_qwen api key not configured".into(),
            ));
        }
        let samples = if req.sample_rate == 16_000 {
            req.samples
        } else {
            lumen_asr::prepare_for_asr(&req.samples, req.sample_rate)
        };
        let language = req
            .language_hint
            .as_deref()
            .map(str::trim)
            .filter(|hint| !hint.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.config.language.clone());
        let hotwords = if req.hotwords.is_empty() {
            self.config.hotwords.clone()
        } else {
            req.hotwords
        };
        let realtime_config = crate::realtime_asr::RealtimeConfig {
            provider: "aliyun_qwen".into(),
            api_key: self.config.api_key.clone(),
            base_url: self.config.base_url.clone(),
            language,
            hotwords,
            model: self.model(),
            qwen_smooth_level: self.config.smooth_level,
            qwen_smooth_prompt: self.config.smooth_prompt.clone(),
            ..Default::default()
        };
        let timeout = self.config.timeout;
        let pcm = pcm16_bytes(&samples);
        // One overall deadline covers connection setup, upload, and final
        // result collection; a stalled handshake/upload must not block meeting
        // transcription past the configured timeout.
        let flow = async move {
            let mut session = crate::realtime_asr::RealtimeSession::open(&realtime_config)
                .await
                .map_err(AsrError::Inference)?;
            // ~100 ms per frame at 16 kHz mono (3200 bytes) per the docs.
            for chunk in pcm.chunks(3200) {
                session
                    .send_audio(chunk)
                    .await
                    .map_err(AsrError::Inference)?;
                tokio::task::yield_now().await;
            }
            // The batch adapter can wait up to its overall deadline for
            // task-finished instead of the 10 s live idle default.
            session
                .with_finish_timeout(timeout)
                .finish()
                .await
                .map_err(AsrError::Inference)
        };
        let outcome = tokio::time::timeout(timeout, flow)
            .await
            .map_err(|_| AsrError::Inference("aliyun_qwen timeout".into()))??;
        let text = outcome.text;
        let mut result = AsrResult::new(text, AsrEngineId::Other);
        result.engine_label = ENGINE_LABEL.into();
        result.diagnostics.model = Some(self.model());
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm16_conversion_clamps_and_encodes_le() {
        let bytes = pcm16_bytes(&[0.0, 1.0, -2.0]);
        assert_eq!(&bytes[0..2], &0i16.to_le_bytes());
        assert_eq!(&bytes[2..4], &i16::MAX.to_le_bytes());
        assert_eq!(&bytes[4..6], &(-i16::MAX).to_le_bytes());
    }

    #[test]
    fn config_defaults_and_readiness() {
        let engine = AliyunQwenAsr::new(AliyunQwenAsrConfig::default()).unwrap();
        assert!(!engine.is_supported());
        assert_eq!(engine.id(), AsrEngineId::Other);
        assert_eq!(engine.model(), QWEN_DEFAULT_MODEL);
        assert!(engine.max_audio_bytes().is_none());

        let configured = AliyunQwenAsr::new(AliyunQwenAsrConfig {
            api_key: "sk-test".into(),
            model: "qwen-audio-4-asr-streaming".into(),
            ..Default::default()
        })
        .unwrap();
        assert!(configured.is_supported());
    }
}
