//! Realtime (streaming) cloud ASR sessions for dictation: audio streams up
//! while the user speaks. Two-pass dictation can forward confirmed snapshots
//! for optional cleanup. The final response owns the transcript.
//!
//! Three providers today:
//! - OpenAI Realtime **transcription session** (`gpt-realtime-transcribe`):
//!   WebSocket JSON events, `input_audio_buffer.append` with base64 pcm16,
//!   server VAD, per-utterance `transcription.completed` (plus `partial`
//!   events when the session emits them).
//! - Volcengine（豆包）大模型流式 ASR (`sauc/bigmodel`): the binary v3
//!   WebSocket protocol — 4-byte header + JSON payloads, per-packet
//!   responses, hotwords in the initial full request, punctuation + ITN on
//!   by default, final signaled by a negative-sequence audio packet.
//! - Aliyun Qwen-Audio-4-ASR-Streaming (`api-ws/v1/inference`): JSON
//!   `run-task` → wait `task-started` → binary 16 kHz PCM frames →
//!   `result-generated` sentences (partial + `sentence_end`) → `finish-task`
//!   → `task-finished`. Hotwords travel as `vocabulary`, text polish as
//!   `disfluency_removal_enabled` + `smooth_level` / `smooth_prompt`.
//!
//! MiniMax has no realtime ASR (file batch + "fake streaming" SSE only) and
//! is deliberately unsupported here.
//!
//! Lifecycle: `RealtimeSession::open` → `send_audio` (≈100 ms pcm16 chunks)
//! → `finish` (end-of-stream, drain to the final text). `next_event`
//! surfaces partials for live UI between sends.

use crate::incremental_revision::{Snapshot, MAX_SNAPSHOT_BYTES};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};

/// Providers with a realtime implementation.
pub const REALTIME_PROVIDERS: [&str; 3] = ["openai_audio", "volcengine", "aliyun_qwen"];

/// Default DashScope endpoint for Qwen-Audio streaming. Workspace-scoped
/// deployments can enter the full `wss://{WorkspaceId}.cn-beijing…` URL (or
/// the https base host) in Settings; the route helper normalizes it.
pub const QWEN_DEFAULT_ENDPOINT: &str = "wss://dashscope.aliyuncs.com/api-ws/v1/inference";
pub const QWEN_DEFAULT_MODEL: &str = "qwen-audio-4-asr-streaming";

pub fn provider_supports_realtime(provider: &str) -> bool {
    REALTIME_PROVIDERS.contains(&provider)
}

/// Target PCM16 sample rate the provider expects.
fn target_rate(provider: &str) -> u32 {
    // OpenAI Realtime pcm16 input is 24 kHz mono; Volcengine sauc and
    // Qwen-Audio streaming are 16 kHz.
    match provider {
        "openai_audio" => 24_000,
        _ => 16_000,
    }
}

#[derive(Debug, Clone)]
pub struct RealtimeConfig {
    pub(crate) clock: Option<StreamClock>,
    pub provider: String,
    pub api_key: String,
    /// Volcengine 旧版控制台 App ID（新版控制台留空）.
    pub app_id: String,
    pub base_url: String,
    /// Optional BCP-47 language hint.
    pub language: String,
    /// Hotwords biasing the recognizer.
    pub hotwords: Vec<String>,
    pub model: String,
    /// Qwen-Audio-4 文本润色等级：0 关闭，1–4 对应 `smooth_level`。
    pub qwen_smooth_level: u8,
    /// Qwen-Audio-4 润色提示词；非空时优先于等级（两者不同时下发）。
    pub qwen_smooth_prompt: String,
    pub two_pass: bool,
    pub preview_on_pause: bool,
    pub(crate) confirmed: Option<tokio::sync::watch::Sender<Snapshot>>,
    pub(crate) boundaries: Option<tokio::sync::mpsc::Sender<String>>,
}

impl Default for RealtimeConfig {
    fn default() -> Self {
        Self {
            provider: "openai_audio".into(),
            api_key: String::new(),
            app_id: String::new(),
            base_url: String::new(),
            language: String::new(),
            hotwords: Vec::new(),
            model: String::new(),
            qwen_smooth_level: 0,
            qwen_smooth_prompt: String::new(),
            two_pass: false,
            preview_on_pause: false,
            confirmed: None,
            boundaries: None,
            clock: None,
        }
    }
}

/// One streamed update from the recognizer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RealtimeEvent {
    /// Live partial text (the current utterance so far).
    Partial { text: String },
    /// A finalized utterance; more may follow.
    Utterance { text: String },
    /// The session is done; no further events.
    Done,
    /// The provider reported an error.
    Failed { message: String },
}

/// Result of a finished session.
#[derive(Debug, Clone, Default)]
pub struct RealtimeOutcome {
    /// Mono input samples delivered to the pump before resampling.
    pub input_samples: usize,
    /// All finalized utterances joined with a space (Chinese included — the
    /// providers already emit punctuation).
    pub text: String,
    /// The last partial snapshot (empty when every utterance finalized).
    pub trailing_partial: String,
}

impl RealtimeOutcome {
    // The audio callback uses a bounded nonblocking tap. A final frame
    // cannot account for samples that never reached the server.
    pub(crate) fn verify_capture(self, recorded: usize) -> Result<Self, String> {
        if self.input_samples != recorded {
            return Err(format!(
                "incomplete realtime audio: {} of {recorded} samples",
                self.input_samples
            ));
        }
        Ok(self)
    }
}

/// A live realtime session. Drop closes the socket (best-effort).
pub struct RealtimeSession {
    provider: String,
    /// Set once finish() sends the end-of-stream marker; the reader task
    /// observes it to emit the deterministic Done (see finish_with).
    commit_phase: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Writer half owned by the caller; reader runs in a task.
    writer: futures_util::stream::SplitSink<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        Message,
    >,
    events: mpsc::Receiver<RealtimeEvent>,
    /// Volcengine only: the last on-wire message sequence. The initial full
    /// request consumes `1`; audio packets continue from `2`.
    seq: i32,
    /// Aliyun Qwen only: the task_id shared by run-task and finish-task.
    task_id: String,
    /// Idle deadline while draining final results in `finish_with`.
    finish_timeout: Duration,
}

impl RealtimeSession {
    pub async fn open(config: &RealtimeConfig) -> Result<Self, String> {
        match config.provider.as_str() {
            "openai_audio" => Self::open_openai(config).await,
            "volcengine" => Self::open_volcengine(config).await,
            "aliyun_qwen" => Self::open_aliyun_qwen(config).await,
            other => Err(format!("provider {other} has no realtime ASR")),
        }
    }

    pub fn sample_rate(&self) -> u32 {
        target_rate(&self.provider)
    }

    /// Override the per-event idle deadline used while draining final results
    /// in [`Self::finish_with`] (default 10 s). Batch adapters pass their
    /// overall request deadline so a slow decode is not cut short.
    pub fn with_finish_timeout(mut self, timeout: Duration) -> Self {
        self.finish_timeout = timeout;
        self
    }

    /// Send one chunk of interleaved-free mono PCM16 little-endian bytes.
    pub async fn send_audio(&mut self, pcm16: &[u8]) -> Result<(), String> {
        if pcm16.is_empty() {
            return Ok(());
        }
        match self.provider.as_str() {
            "openai_audio" => {
                let audio = base64_encode(pcm16);
                self.writer
                    .send(Message::Text(
                        serde_json::json!({
                            "type": "input_audio_buffer.append",
                            "audio": audio,
                        })
                        .to_string(),
                    ))
                    .await
                    .map_err(|e| format!("ws send: {e}"))
            }
            "volcengine" => {
                self.seq += 1;
                let msg = encode_audio_packet(pcm16, self.seq);
                self.writer
                    .send(Message::Binary(msg))
                    .await
                    .map_err(|e| format!("ws send: {e}"))
            }
            "aliyun_qwen" => self
                .writer
                .send(Message::Binary(pcm16.to_vec()))
                .await
                .map_err(|e| format!("ws send: {e}")),
            _ => unreachable!("constructor validated the provider"),
        }
    }

    /// End the audio stream and drain events until the final text arrives.
    /// Convenience wrapper over [`Self::finish_with`].
    #[allow(dead_code)] // exercised via finish_with in production; direct tests use it too
    pub async fn finish(self) -> Result<RealtimeOutcome, String> {
        self.finish_with(&[], &mut |_| {}).await
    }

    /// [`Self::finish`] with a live tap into the drained events — the
    /// post-release delta stream (OpenAI flushes at commit) feeds the
    /// capsule preview through this.
    pub async fn finish_with(
        mut self,
        tail: &[u8],
        on_event: &mut (dyn FnMut(&RealtimeEvent) + Send),
    ) -> Result<RealtimeOutcome, String> {
        let provider = self.provider.clone();
        match self.provider.as_str() {
            "openai_audio" => {
                // Commit flushes the trailing utterance immediately (the
                // server VAD would otherwise wait out its silence window).
                // The socket is NOT closed yet: closing first truncates the
                // committed response still in flight.
                self.writer
                    .send(Message::Text(
                        serde_json::json!({ "type": "input_audio_buffer.commit" }).to_string(),
                    ))
                    .await
                    .map_err(|e| format!("ws commit: {e}"))?;
            }
            "volcengine" => {
                // Include any residual audio with EOS so the final syllable
                // and commit reach the remote decoder in a single frame.
                let last = encode_last_packet(tail, -(self.seq + 1));
                self.writer
                    .send(Message::Binary(last))
                    .await
                    .map_err(|e| format!("ws send last: {e}"))?;
            }
            "aliyun_qwen" => {
                // finish-task ends the audio stream; the remaining results
                // arrive until task-finished (the reader emits Done).
                self.writer
                    .send(Message::Text(
                        aliyun_qwen_finish_task(&self.task_id).to_string(),
                    ))
                    .await
                    .map_err(|e| format!("qwen finish-task send: {e}"))?;
            }
            _ => unreachable!(),
        }
        // Completion is EVENT-DRIVEN: the reader task emits Done when the
        // provider's own semantics say everything is finalized (OpenAI:
        // commit sent + every observed item received transcription.done;
        // volcengine: the last-server-frame flag). The deadline below is a
        // pure safety net, never the completion mechanism — on timeout we
        // return whatever arrived (the caller's merge joins the pump's
        // mid-speech utterances back in).
        self.commit_phase
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let deadline = self.finish_timeout;
        let mut outcome = RealtimeOutcome::default();
        let mut text_parts: Vec<String> = Vec::new();
        let mut completed = false;
        let mut timed_out = false;
        loop {
            let event = match tokio::time::timeout(deadline, self.events.recv()).await {
                Ok(event) => event,
                Err(_) => {
                    timed_out = true;
                    break; // safety net only (Qwen turns this into a failure below)
                }
            };
            let Some(event) = event else { break };
            on_event(&event);
            match event {
                RealtimeEvent::Partial { text } => outcome.trailing_partial = text,
                RealtimeEvent::Utterance { text } => {
                    if !text.trim().is_empty() {
                        text_parts.push(text.trim().to_string());
                    }
                }
                RealtimeEvent::Done => {
                    completed = true;
                    break;
                }
                RealtimeEvent::Failed { message } => return Err(message),
            }
        }
        if provider == "aliyun_qwen" && !completed {
            // Qwen defines `task-finished` (Done) as completion. A socket close
            // or idle expiry before it may have delivered only a prefix, so
            // callers must see an error and fall back to recovery instead of
            // accepting a partial transcript as success.
            return Err(if timed_out {
                "qwen realtime: timed out waiting for task-finished".into()
            } else {
                "qwen realtime: stream ended before task-finished".into()
            });
        }
        outcome.text = join_utterances(&provider, &text_parts);
        Ok(outcome)
    }

    // ── OpenAI Realtime transcription session ───────────────────────────

    async fn open_openai(config: &RealtimeConfig) -> Result<Self, String> {
        let base = if config.base_url.trim().is_empty() {
            "wss://api.openai.com/v1/realtime".to_string()
        } else {
            let trimmed = config.base_url.trim().trim_end_matches('/');
            if trimmed.starts_with("wss://") {
                // An explicit realtime endpoint passes through untouched.
                trimmed.to_string()
            } else {
                // A batch REST base URL (e.g. https://api.openai.com/v1) maps
                // onto the realtime endpoint by host only — keeping the /v1
                // path would produce wss://…/v1/v1/realtime.
                let host = trimmed
                    .strip_prefix("https://")
                    .or_else(|| trimmed.strip_prefix("http://"))
                    .unwrap_or(trimmed)
                    .split('/')
                    .next()
                    .unwrap_or(trimmed);
                format!("wss://{host}/v1/realtime")
            }
        };
        // GA: the session model must be a realtime model; the transcription
        // model rides inside audio.input.transcription (gpt-live-transcribe).
        let model = if config.model.trim().is_empty() {
            "gpt-realtime-mini"
        } else {
            config.model.trim()
        };
        let url = format!("{base}?model={model}");
        let mut request = url.into_client_request().map_err(|e| format!("url: {e}"))?;
        let headers = request.headers_mut();
        headers.insert(
            "Authorization",
            format!("Bearer {}", config.api_key.trim())
                .parse()
                .map_err(|_| "invalid authorization header".to_string())?,
        );
        // GA endpoints negotiate the "realtime" WS subprotocol.
        headers.insert("Sec-WebSocket-Protocol", "realtime".parse().unwrap());

        let (ws, _resp) = tokio_tungstenite::connect_async(request)
            .await
            .map_err(|e| format!("realtime connect: {e}"))?;
        let (writer, mut reader) = ws.split();
        let (tx, rx) = mpsc::channel(64);

        // Configure the session: pcm16 input, server VAD, transcription
        // model + language/prompt biasing (hotwords ride the prompt).
        let mut transcription = serde_json::json!({ "model": "gpt-live-transcribe" });
        if !config.language.trim().is_empty() {
            transcription["language"] = serde_json::json!(config.language.trim());
        }
        // Style steering: the transcription model is LLM-based and accepts
        // imperative cleanup instructions alongside vocabulary hints (the
        // batch API's prompt parameter behaves the same way). Keep it short —
        // long prompts risk echo-back on short/silent audio (known provider
        // issue), and this is a soft constraint, not a hard filter.
        let mut prompt_parts: Vec<String> = Vec::new();
        if !config.hotwords.is_empty() {
            prompt_parts.push(config.hotwords.join(", "));
        }
        prompt_parts.push("去除口头语（呃、啊、嗯），输出流畅规范的标点。".into());
        transcription["prompt"] = serde_json::json!(prompt_parts.join("\n"));
        // GA schema: audio.input.{format,transcription,turn_detection};
        // create_response=false keeps the session transcription-only (no
        // synthesized audio output, no response latency or cost).
        let session_update = serde_json::json!({
            "type": "session.update",
            "session": {
                "type": "realtime",
                "audio": {
                    "input": {
                        "format": { "type": "audio/pcm", "rate": 24000 },
                        "transcription": transcription,
                        "turn_detection": { "type": "server_vad", "create_response": false },
                    }
                }
            }
        });
        let mut writer = writer;
        writer
            .send(Message::Text(session_update.to_string()))
            .await
            .map_err(|e| format!("session update send: {e}"))?;

        let commit_phase = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let commit_phase_for_reader = std::sync::Arc::clone(&commit_phase);
        // Accumulates word-level deltas per utterance item, so Partial
        // events carry the item's transcript-so-far.
        let mut item_buffers: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        // Item-lifecycle completion set: an item exists from its first
        // lifecycle event (speech_started / committed / delta) and is
        // finalized by `transcription.completed(item_id)` — the last event
        // of every item, carrying the final transcript. After OUR commit no
        // new item can start (no further audio flows), so "commit sent +
        // set empty" IS completion — emitted as Done, with zero guessing.
        let mut awaiting_done: std::collections::HashSet<String> = std::collections::HashSet::new();
        let commit_sent = std::sync::Arc::clone(&commit_phase_for_reader);
        let is_complete = move |awaiting: &std::collections::HashSet<String>| {
            commit_sent.load(std::sync::atomic::Ordering::SeqCst) && awaiting.is_empty()
        };
        tokio::spawn(async move {
            while let Some(frame) =
                tokio::select! { frame=reader.next()=>frame, _=tx.closed()=>return }
            {
                let frame = match frame {
                    Ok(frame) => frame,
                    Err(error) => {
                        let _ = tx
                            .send(RealtimeEvent::Failed {
                                message: format!("ws read: {error}"),
                            })
                            .await;
                        break;
                    }
                };
                let text = match frame {
                    Message::Text(text) => text.to_string(),
                    Message::Close(_) => {
                        let _ = tx.send(RealtimeEvent::Done).await;
                        break;
                    }
                    _ => continue,
                };
                let value: serde_json::Value = match serde_json::from_str(&text) {
                    Ok(value) => value,
                    Err(_) => continue,
                };
                match value.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                    "session.created"
                    | "session.updated"
                    | "transcription_session.created"
                    | "transcription_session.updated" => {}
                    "input_audio_buffer.speech_started" => {
                        if let Some(item) = value.get("item_id").and_then(|v| v.as_str()) {
                            awaiting_done.insert(item.to_string());
                        }
                    }
                    "input_audio_buffer.speech_stopped" => {}
                    "input_audio_buffer.committed" => {
                        if let Some(item) = value.get("item_id").and_then(|v| v.as_str()) {
                            awaiting_done.insert(item.to_string());
                        }
                        if is_complete(&awaiting_done) {
                            let _ = tx.send(RealtimeEvent::Done).await;
                            return;
                        }
                    }
                    "conversation.item.input_audio_transcription.partial" => {
                        if let Some(t) = value.get("transcript").and_then(|v| v.as_str()) {
                            let _ = tx
                                .send(RealtimeEvent::Partial {
                                    text: t.to_string(),
                                })
                                .await;
                        }
                    }
                    "conversation.item.input_audio_transcription.delta" => {
                        let delta = value.get("delta").and_then(|v| v.as_str()).unwrap_or("");
                        if let Some(item) = value.get("item_id").and_then(|v| v.as_str()) {
                            // Deltas without an item_id cannot be tracked to
                            // completion — pass them through untracked rather
                            // than inserting a phantom id that would stall
                            // the completion set forever.
                            awaiting_done.insert(item.to_string());
                            let text = item_buffers.entry(item.to_string()).or_default();
                            text.push_str(delta);
                            let _ = tx.send(RealtimeEvent::Partial { text: text.clone() }).await;
                        } else {
                            let _ = tx
                                .send(RealtimeEvent::Partial {
                                    text: delta.to_string(),
                                })
                                .await;
                        }
                    }
                    "conversation.item.input_audio_transcription.completed" => {
                        if let Some(item) = value.get("item_id").and_then(|v| v.as_str()) {
                            item_buffers.remove(item);
                            // Live-verified terminal marker: every committed
                            // item ends with completed(item_id) carrying the
                            // final transcript (conversation.item.done fires
                            // EARLIER, before the last deltas). The session is
                            // complete when our commit is out and no item
                            // awaits its completed.
                            awaiting_done.remove(item);
                        }
                        if let Some(t) = value.get("transcript").and_then(|v| v.as_str()) {
                            let _ = tx
                                .send(RealtimeEvent::Utterance {
                                    text: t.to_string(),
                                })
                                .await;
                        }
                        if is_complete(&awaiting_done) {
                            let _ = tx.send(RealtimeEvent::Done).await;
                            return;
                        }
                    }
                    "conversation.item.input_audio_transcription.failed" => {
                        let error = value
                            .pointer("/error/message")
                            .and_then(|v| v.as_str())
                            .unwrap_or("transcription failed");
                        let _ = tx
                            .send(RealtimeEvent::Failed {
                                message: error.to_string(),
                            })
                            .await;
                        break;
                    }
                    "error" => {
                        let error = value
                            .pointer("/error/message")
                            .and_then(|v| v.as_str())
                            .unwrap_or("unknown realtime error");
                        // Committing after the server VAD already drained the
                        // buffer ("buffer too small … 0.00ms") is benign —
                        // everything was auto-committed at the pause. Treating
                        // it as fatal would throw away a complete transcript
                        // and fall back to batch (observed live).
                        if error.contains("buffer too small") {
                            tracing::debug!("commit on an already-drained buffer ignored");
                            if is_complete(&awaiting_done) {
                                let _ = tx.send(RealtimeEvent::Done).await;
                                return;
                            }
                            continue;
                        }
                        let _ = tx
                            .send(RealtimeEvent::Failed {
                                message: error.to_string(),
                            })
                            .await;
                        break;
                    }
                    _ => {}
                }
            }
            let _ = tx.send(RealtimeEvent::Done).await;
        });

        Ok(RealtimeSession {
            provider: "openai_audio".into(),
            commit_phase,
            writer,
            events: rx,
            seq: 0,
            task_id: String::new(),
            finish_timeout: Duration::from_secs(10),
        })
    }

    // ── Volcengine sauc bigmodel (binary v3) ────────────────────────────

    async fn open_volcengine(config: &RealtimeConfig) -> Result<Self, String> {
        // The config's base_url for volcengine is the batch HTTP endpoint
        // (…/auc/bigmodel/recognize/flash) — useless for WebSocket. Only an
        // explicit wss:// override replaces the default streaming endpoint.
        let (base, resource) = volc_route(config);
        let mut request = base
            .into_client_request()
            .map_err(|e| format!("url: {e}"))?;
        let headers = request.headers_mut();
        headers.insert("X-Api-Resource-Id", resource.parse().unwrap());
        headers.insert(
            "X-Api-Request-Id",
            uuid::Uuid::new_v4().to_string().parse().unwrap(),
        );
        if config.app_id.trim().is_empty() {
            headers.insert(
                "X-Api-Key",
                config
                    .api_key
                    .trim()
                    .parse()
                    .map_err(|_| "invalid key header".to_string())?,
            );
        } else {
            headers.insert("X-Api-App-Key", config.app_id.trim().parse().unwrap());
            headers.insert(
                "X-Api-Access-Key",
                config
                    .api_key
                    .trim()
                    .parse()
                    .map_err(|_| "invalid key header".to_string())?,
            );
        }

        let (ws, _resp) = tokio_tungstenite::connect_async(request)
            .await
            .map_err(|e| format!("realtime connect: {e}"))?;
        let (writer, mut reader) = ws.split();
        let (tx, rx) = mpsc::channel(64);

        let request_json = volc_payload(config);
        let clock = config.clock.clone();
        let confirmed = config.confirmed.clone();
        let boundaries = config.boundaries.clone();
        let adaptive = config.preview_on_pause;
        let two_pass = config.two_pass;
        let mut writer = writer;
        writer
            .send(Message::Binary(encode_full_request(
                &request_json.to_string(),
            )))
            .await
            .map_err(|e| format!("full request send: {e}"))?;

        tokio::spawn(async move {
            let mut finalized = false;
            let mut last_confirmed = String::new();
            while let Some(frame) =
                tokio::select! { frame=reader.next()=>frame, _=tx.closed()=>return }
            {
                let frame = match frame {
                    Ok(frame) => frame,
                    Err(error) => {
                        let _ = tx
                            .send(RealtimeEvent::Failed {
                                message: format!("ws read: {error}"),
                            })
                            .await;
                        break;
                    }
                };
                let bytes = match frame {
                    Message::Binary(bytes) => bytes,
                    Message::Close(_) => {
                        break;
                    }
                    _ => continue,
                };
                let parsed = match decode_server_frame(&bytes) {
                    Ok(parsed) => parsed,
                    Err(error) => {
                        let _ = tx.send(RealtimeEvent::Failed { message: error }).await;
                        break;
                    }
                };
                match parsed.kind {
                    ServerFrameKind::Error => {
                        let _ = tx
                            .send(RealtimeEvent::Failed {
                                message: parsed.error,
                            })
                            .await;
                        break;
                    }
                    ServerFrameKind::Result => {
                        // Cumulative previews never become independent turns.
                        // Only the final frame owns the inserted transcript.
                        let text = parsed
                            .payload
                            .pointer("/result/text")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        if parsed.is_last {
                            if let Some(clock) = &clock {
                                clock.samples.lock().segments =
                                    crate::speech_tools::segments(&parsed.payload);
                            }
                            finalized = true;
                            if two_pass && text.trim().is_empty() {
                                let _ = tx
                                    .send(RealtimeEvent::Failed {
                                        message: "missing two-pass final transcript".into(),
                                    })
                                    .await;
                                return;
                            }
                            if !text.trim().is_empty() {
                                let _ = tx.send(RealtimeEvent::Utterance { text }).await;
                            }
                            let _ = tx.send(RealtimeEvent::Done).await;
                            break;
                        } else if !text.trim().is_empty() {
                            if let Some(clock) = &clock {
                                if let Some(end) = parsed
                                    .payload
                                    .pointer("/result/utterances")
                                    .and_then(|rows| rows.as_array())
                                    .and_then(|rows| rows.last())
                                    .and_then(|row| row.get("end_time"))
                                    .and_then(|v| v.as_u64())
                                {
                                    clock.lag(end);
                                }
                            }
                            if let Some(sender) = confirmed.as_ref() {
                                if let Some(mut prefix) = confirmed_prefix(&parsed.payload) {
                                    if adaptive {
                                        keep_complete_sentences(&mut prefix);
                                    }
                                    // Repeated server snapshots must not displace a
                                    // newer pause draft in the shared worker queue.
                                    if prefix != last_confirmed {
                                        last_confirmed.clone_from(&prefix);
                                        if adaptive && prefix.len() <= MAX_SNAPSHOT_BYTES {
                                            if let Some(queue) = &boundaries {
                                                // Never stall ASR. The latest full snapshot
                                                // remains available even when the FIFO fills.
                                                let _ = queue.try_send(prefix.clone());
                                            }
                                        }
                                        sender.send_replace(Snapshot {
                                            text: prefix,
                                            preview: false,
                                            released: false,
                                            confirmed_bytes: 0,
                                        });
                                    }
                                }
                            }
                            let _ = tx.send(RealtimeEvent::Partial { text }).await;
                        }
                    }
                }
            }
            if two_pass && !finalized {
                let _ = tx
                    .send(RealtimeEvent::Failed {
                        message: "two-pass stream closed before final response".into(),
                    })
                    .await;
            } else if !finalized {
                let _ = tx.send(RealtimeEvent::Done).await;
            }
        });

        Ok(RealtimeSession {
            provider: "volcengine".into(),
            commit_phase: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            writer,
            events: rx,
            seq: 1,
            task_id: String::new(),
            finish_timeout: Duration::from_secs(10),
        })
    }

    // ── Aliyun Qwen-Audio-4-ASR-Streaming ───────────────────────────────

    async fn open_aliyun_qwen(config: &RealtimeConfig) -> Result<Self, String> {
        use serde_json::Value;
        let endpoint = aliyun_qwen_endpoint(&config.base_url);
        let mut request = endpoint
            .as_str()
            .into_client_request()
            .map_err(|e| format!("url: {e}"))?;
        request.headers_mut().insert(
            "Authorization",
            format!("bearer {}", config.api_key.trim())
                .parse()
                .map_err(|_| "invalid authorization header".to_string())?,
        );

        let (ws, _resp) = tokio_tungstenite::connect_async(request)
            .await
            .map_err(|e| format!("realtime connect: {e}"))?;
        let (mut writer, mut reader) = ws.split();
        let task_id = uuid::Uuid::new_v4().to_string();
        let model = if config.model.trim().is_empty() {
            QWEN_DEFAULT_MODEL.to_string()
        } else {
            config.model.trim().to_string()
        };
        let run_task = aliyun_qwen_run_task(&task_id, &model, config);
        writer
            .send(Message::Text(run_task.to_string()))
            .await
            .map_err(|e| format!("qwen run-task send: {e}"))?;

        // Audio must not be sent before task-started (docs: run-task only
        // starts/configures the task). Wait for it synchronously so the
        // caller's first `send_audio` is already legal.
        let mut started = false;
        let handshake_deadline = Duration::from_secs(10);
        while !started {
            let next = tokio::time::timeout(handshake_deadline, reader.next())
                .await
                .map_err(|_| "qwen realtime: timed out waiting for task-started".to_string())?;
            let frame = match next {
                Some(Ok(frame)) => frame,
                Some(Err(error)) => return Err(format!("ws read: {error}")),
                None => return Err("qwen realtime: connection closed before task-started".into()),
            };
            let text = match frame {
                Message::Text(text) => text.to_string(),
                Message::Close(_) => {
                    return Err("qwen realtime: connection closed before task-started".into());
                }
                _ => continue,
            };
            let value: Value = match serde_json::from_str(&text) {
                Ok(value) => value,
                Err(_) => continue,
            };
            match value
                .pointer("/header/event")
                .and_then(|v| v.as_str())
                .unwrap_or("")
            {
                "task-started" => started = true,
                "task-failed" => return Err(qwen_event_error(&value)),
                _ => {}
            }
        }

        let (tx, rx) = mpsc::channel(64);
        let commit_phase = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        tokio::spawn(async move {
            let mut state = QwenSentenceState::default();
            let mut finished = false;
            while let Some(frame) =
                tokio::select! { frame=reader.next()=>frame, _=tx.closed()=>return }
            {
                let frame = match frame {
                    Ok(frame) => frame,
                    Err(error) => {
                        let _ = tx
                            .send(RealtimeEvent::Failed {
                                message: format!("ws read: {error}"),
                            })
                            .await;
                        return;
                    }
                };
                let text = match frame {
                    Message::Text(text) => text.to_string(),
                    Message::Close(_) => break,
                    _ => continue,
                };
                let value: Value = match serde_json::from_str(&text) {
                    Ok(value) => value,
                    Err(_) => continue,
                };
                match value
                    .pointer("/header/event")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                {
                    "result-generated" => {
                        for event in qwen_result_events(&value, &mut state) {
                            if tx.send(event).await.is_err() {
                                return;
                            }
                        }
                    }
                    "task-finished" => {
                        finished = true;
                        let _ = tx.send(RealtimeEvent::Done).await;
                        break;
                    }
                    "task-failed" => {
                        let _ = tx
                            .send(RealtimeEvent::Failed {
                                message: qwen_event_error(&value),
                            })
                            .await;
                        return;
                    }
                    "error" => {
                        let message = value
                            .pointer("/payload/message")
                            .and_then(|v| v.as_str())
                            .or_else(|| {
                                value
                                    .pointer("/header/error_message")
                                    .and_then(|v| v.as_str())
                            })
                            .unwrap_or("qwen realtime error");
                        let _ = tx
                            .send(RealtimeEvent::Failed {
                                message: message.to_string(),
                            })
                            .await;
                        return;
                    }
                    _ => {}
                }
            }
            if !finished {
                // Only `task-finished` is completion; a close before it may
                // leave the transcript incomplete.
                let _ = tx
                    .send(RealtimeEvent::Failed {
                        message: "qwen realtime: stream ended before task-finished".into(),
                    })
                    .await;
            }
        });

        Ok(RealtimeSession {
            provider: "aliyun_qwen".into(),
            commit_phase,
            writer,
            events: rx,
            seq: 0,
            task_id,
            finish_timeout: Duration::from_secs(10),
        })
    }
}

// ── Aliyun Qwen-Audio-4-ASR-Streaming helpers ────────────────────────────

/// Normalize the configured Base URL to the inference WebSocket endpoint.
/// Accepts the full `wss://…/api-ws/v1/inference` URL, a bare base host
/// (`https://dashscope.aliyuncs.com`, `https://{WorkspaceId}.cn-beijing.…`),
/// or a `ws://` local test endpoint. The path follows the documented
/// `DASHSCOPE_BASE_URL` → `wss://<host>/api-ws/v1/inference` mapping.
pub(crate) fn aliyun_qwen_endpoint(base_url: &str) -> String {
    const INFERENCE_PATH: &str = "/api-ws/v1/inference";
    let raw = base_url.trim();
    let raw = if raw.is_empty() {
        QWEN_DEFAULT_ENDPOINT
    } else {
        raw
    };
    let (scheme, rest) = if let Some(rest) = raw.strip_prefix("wss://") {
        ("wss", rest)
    } else if let Some(rest) = raw.strip_prefix("ws://") {
        ("ws", rest)
    } else if let Some(rest) = raw.strip_prefix("https://") {
        ("wss", rest)
    } else if let Some(rest) = raw.strip_prefix("http://") {
        ("ws", rest)
    } else {
        ("wss", raw)
    };
    let rest = rest
        .split(['?', '#'])
        .next()
        .unwrap_or(rest)
        .trim_end_matches('/');
    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    let path = if path.contains("/api-ws/") {
        path.to_string()
    } else {
        INFERENCE_PATH.to_string()
    };
    format!("{scheme}://{authority}{path}")
}

/// Instant hotwords for Qwen: `vocabulary` maps each term to a weight in
/// `[1,5]` (or `50` for super hotwords, capped at 50 per request). The app's
/// dictionary terms use the strongest standard weight (5); the provider caps
/// the merged list at 2000 entries.
fn qwen_vocabulary(hotwords: &[String]) -> serde_json::Map<String, serde_json::Value> {
    let mut vocabulary = serde_json::Map::new();
    for term in hotwords {
        if vocabulary.len() >= 2000 {
            break;
        }
        let word = term.trim();
        if word.is_empty() || vocabulary.contains_key(word) {
            continue;
        }
        vocabulary.insert(word.to_string(), serde_json::Value::from(5));
    }
    vocabulary
}

const QWEN_LANGUAGE_CODES: [&str; 30] = [
    "zh", "en", "ja", "ko", "vi", "th", "id", "ms", "tl", "hi", "ar", "fr", "de", "es", "pt", "ru",
    "it", "nl", "sv", "da", "fi", "no", "el", "pl", "cs", "hu", "ro", "bg", "hr", "sk",
];

/// Map a BCP-47 / UI language hint to the primary Qwen language code.
/// Unsupported or empty hints are omitted so the model auto-detects.
fn qwen_language_hint(language: &str) -> Option<String> {
    let trimmed = language.trim();
    if trimmed.is_empty() {
        return None;
    }
    let primary = trimmed
        .split(['-', '_', ',', ' ', '/'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let normalized = match primary.as_str() {
        "cn" | "cmn" | "chinese" | "mandarin" => "zh",
        other => other,
    };
    QWEN_LANGUAGE_CODES
        .contains(&normalized)
        .then(|| normalized.to_string())
}

fn aliyun_qwen_run_task(task_id: &str, model: &str, config: &RealtimeConfig) -> serde_json::Value {
    use serde_json::{json, Value};
    let mut parameters = serde_json::Map::new();
    parameters.insert("format".into(), Value::from("pcm"));
    parameters.insert("sample_rate".into(), Value::from(16_000));
    // Keep long silent stretches alive (default false closes the socket) and
    // ask for intermediate previews explicitly (the documented default varies
    // by region; the parser already handles per-sentence partial events).
    parameters.insert("heartbeat".into(), Value::Bool(true));
    parameters.insert("intermediate_result_enabled".into(), Value::Bool(true));
    if let Some(code) = qwen_language_hint(&config.language) {
        parameters.insert("language_hints".into(), json!([code]));
    }
    let vocabulary = qwen_vocabulary(&config.hotwords);
    if !vocabulary.is_empty() {
        parameters.insert("vocabulary".into(), Value::Object(vocabulary));
    }
    // The provider rejects a level combined with a non-blank prompt, so the
    // prompt takes precedence and only one of the two is ever sent.
    let prompt = config.qwen_smooth_prompt.trim();
    if !prompt.is_empty() {
        parameters.insert("disfluency_removal_enabled".into(), Value::Bool(true));
        parameters.insert("smooth_prompt".into(), Value::from(prompt));
    } else if (1..=4).contains(&config.qwen_smooth_level) {
        parameters.insert("disfluency_removal_enabled".into(), Value::Bool(true));
        parameters.insert("smooth_level".into(), Value::from(config.qwen_smooth_level));
    }
    json!({
        "header": {
            "action": "run-task",
            "task_id": task_id,
            "streaming": "duplex"
        },
        "payload": {
            "task_group": "audio",
            "task": "asr",
            "function": "recognition",
            "model": model,
            "parameters": Value::Object(parameters),
            "input": {}
        }
    })
}

fn aliyun_qwen_finish_task(task_id: &str) -> serde_json::Value {
    serde_json::json!({
        "header": {
            "action": "finish-task",
            "task_id": task_id,
            "streaming": "duplex"
        },
        "payload": {
            "input": {}
        }
    })
}

fn qwen_event_error(value: &serde_json::Value) -> String {
    let code = value
        .pointer("/header/error_code")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let message = value
        .pointer("/header/error_message")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    match (code, message) {
        ("", "") => "qwen realtime task failed".into(),
        (code, "") => format!("qwen realtime task failed ({code})"),
        ("", message) => format!("qwen realtime task failed: {message}"),
        (code, message) if code == message => format!("qwen realtime task failed: {message}"),
        (code, message) => format!("qwen realtime task failed ({code}): {message}"),
    }
}

/// Accumulated final sentences for one Qwen task. `sentence` events are
/// per-sentence, not cumulative — the prefix keeps live previews and the
/// final join coherent across multiple sentences.
#[derive(Default)]
struct QwenSentenceState {
    finalized: String,
    last_final_sentence_id: i64,
}

/// Convert one server event into realtime events. Reads `payload.output.
/// sentence` only (the docs warn `output.text` / `output.output` may differ
/// or duplicate). Heartbeats (`heartbeat=true` / `sentence_id=0`) and
/// `stash` previews are ignored for the final transcript.
fn qwen_result_events(
    value: &serde_json::Value,
    state: &mut QwenSentenceState,
) -> Vec<RealtimeEvent> {
    if value.pointer("/header/event").and_then(|v| v.as_str()) != Some("result-generated") {
        return Vec::new();
    }
    let Some(sentence) = value.pointer("/payload/output/sentence") else {
        return Vec::new();
    };
    if sentence.get("heartbeat").and_then(|v| v.as_bool()) == Some(true) {
        return Vec::new();
    }
    let sentence_id = sentence
        .get("sentence_id")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    if sentence_id <= 0 {
        return Vec::new();
    }
    let text = sentence
        .get("text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let sentence_end = sentence.get("sentence_end").and_then(|v| v.as_bool()) == Some(true);
    let mut events = Vec::new();
    if sentence_end {
        if state.last_final_sentence_id >= sentence_id {
            return events;
        }
        state.last_final_sentence_id = sentence_id;
        if text.is_empty() {
            return events;
        }
        state.finalized = if state.finalized.is_empty() {
            text.to_string()
        } else {
            lumen_asr::join_transcripts(&[state.finalized.as_str(), text])
        };
        events.push(RealtimeEvent::Utterance {
            text: text.to_string(),
        });
        events.push(RealtimeEvent::Partial {
            text: state.finalized.clone(),
        });
    } else {
        if sentence_id <= state.last_final_sentence_id || text.is_empty() {
            return events;
        }
        let preview = if state.finalized.is_empty() {
            text.to_string()
        } else {
            lumen_asr::join_transcripts(&[state.finalized.as_str(), text])
        };
        events.push(RealtimeEvent::Partial { text: preview });
    }
    events
}

/// Join finalized utterances. Qwen emits per-sentence text with punctuation;
/// join_transcripts only inserts spaces at Latin↔Latin boundaries.
fn join_utterances(provider: &str, parts: &[String]) -> String {
    if provider == "aliyun_qwen" {
        let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
        lumen_asr::join_transcripts(&refs)
    } else {
        parts.join(" ")
    }
}

// ── Volcengine binary v3 framing ─────────────────────────────────────

const PROTOCOL_VERSION: u8 = 0b0001;
const HEADER_SIZE: u8 = 0b0001;
const VOLC_V2: &str = "volc.seedasr.sauc.duration";
const VOLC_V1: &str = "volc.bigasr.sauc.duration";

fn volc_route(config: &RealtimeConfig) -> (&str, &'static str) {
    let url = match config.base_url.trim() {
        #[cfg(test)]
        custom if custom.starts_with("ws://127.0.0.1:") => custom,
        custom if custom.starts_with("wss://") => custom,
        _ if config.two_pass => "wss://openspeech.bytedance.com/api/v3/sauc/bigmodel_async",
        _ => "wss://openspeech.bytedance.com/api/v3/sauc/bigmodel",
    };
    (url, if config.two_pass { VOLC_V2 } else { VOLC_V1 })
}

// Bound the hint list conservatively. Do not cut individual names in half.
fn bounded_hotwords(terms: &[String]) -> Vec<serde_json::Value> {
    let mut budget = 100;
    let mut words = vec![];
    for term in terms {
        let word = term.trim();
        let cost = word.chars().count() + 1;
        if !word.is_empty() && cost <= budget {
            budget -= cost;
            words.push(serde_json::json!({"word":word}));
        }
    }
    words
}

fn volc_payload(config: &RealtimeConfig) -> serde_json::Value {
    let mut request_json = serde_json::json!({
        "user": { "uid": "lumen-dictation" },
        "audio": { "format": "pcm", "codec": "raw", "rate": 16000, "bits": 16, "channel": 1 },
        "request": {
            "model_name": "bigmodel",
            "enable_punc": true,
            "enable_itn": true,
            "result_type": "full",
            "enable_ddc": true,
            "show_utterances": true,
        }
    });
    if config.two_pass {
        request_json["request"]["enable_nonstream"] = true.into();
        let terms = bounded_hotwords(&config.hotwords);
        if !terms.is_empty() {
            let context = serde_json::json!({"hotwords":terms}).to_string();
            request_json["request"]["corpus"] = serde_json::json!({"context":context});
        }
    } else if !config.hotwords.is_empty() {
        request_json["request"]["hotwords"] = serde_json::json!(config
            .hotwords
            .iter()
            .map(|w| serde_json::json!({ "word": w }))
            .collect::<Vec<_>>());
    }
    request_json
}

// A definite audio segment can span several sentences and end mid-clause.
// Retain a checked sentence boundary for later turns. The partial and final
// transcripts still contain the entire clause, including any self-correction.
fn keep_complete_sentences(prefix: &mut String) {
    if prefix.ends_with('.') {
        return;
    }
    if let Some((offset, mark)) = prefix
        .char_indices()
        .rev()
        .find(|(_, c)| matches!(c, '。' | '！' | '？' | '!' | '?'))
    {
        prefix.truncate(offset + mark.len_utf8());
    }
}

// With result_type=full, every update supersedes the previous snapshot.
// Never append these utterances to the final transcript.
fn confirmed_prefix(payload: &serde_json::Value) -> Option<String> {
    let rows = payload.pointer("/result/utterances")?.as_array()?;
    let full = payload.pointer("/result/text")?.as_str()?.trim_start();
    let mut rest = full;
    for row in rows {
        if row.get("definite").and_then(|v| v.as_bool()) != Some(true) {
            break;
        }
        // The aggregate transcript can insert whitespace between utterances.
        // Preserve those exact bytes and never skip non-whitespace characters.
        let piece = row.get("text")?.as_str()?.trim();
        if piece.is_empty() {
            continue;
        }
        rest = rest.trim_start().strip_prefix(piece)?;
        if full.len() - rest.len() > MAX_SNAPSHOT_BYTES {
            return None;
        }
    }
    let length = full.len() - rest.len();
    (length > 0).then(|| full[..length].to_owned())
}

const MSG_FULL_CLIENT: u8 = 0b0001;
const MSG_AUDIO_ONLY: u8 = 0b0010;
const MSG_FULL_SERVER: u8 = 0b1001;
const MSG_ERROR_SERVER: u8 = 0b1011;
/// Live-observed error frame type (decode-failure diagnostics).
const MSG_LAST_SERVER: u8 = 0b1111;
const FLAG_SEQ: u8 = 0b0001;
const FLAG_LAST: u8 = 0b0010;
const FLAG_GZIP: u8 = 0b0001;
const SERIAL_JSON: u8 = 0b0001;
const COMPRESSION_NONE: u8 = 0b0000;

fn header_byte0() -> u8 {
    (PROTOCOL_VERSION << 4) | HEADER_SIZE
}

/// The initial full client request: header + 4-byte size + JSON payload
/// (no sequence — the whole request is one shot).
fn encode_full_request(json: &str) -> Vec<u8> {
    let payload = json.as_bytes();
    let mut frame = Vec::with_capacity(4 + 4 + payload.len());
    frame.push(header_byte0());
    frame.push(MSG_FULL_CLIENT << 4);
    frame.push((SERIAL_JSON << 4) | COMPRESSION_NONE);
    frame.push(0);
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(payload);
    frame
}

/// An audio-only packet: header | sequence | payload size | payload. The
/// sequence increments per message on the wire — the initial full request
/// consumed `1`, so audio packets start at `2`. `sequence < 0` marks the
/// final packet.
fn encode_audio_packet(pcm16: &[u8], sequence: i32) -> Vec<u8> {
    let mut frame = Vec::with_capacity(4 + 4 + 4 + pcm16.len());
    frame.push(header_byte0());
    frame.push((MSG_AUDIO_ONLY << 4) | FLAG_SEQ);
    // Audio-only packets carry raw payload (no serialization byte meaning;
    // byte2 keeps 0 per protocol examples).
    frame.push(0);
    frame.push(0);
    frame.extend_from_slice(&sequence.to_be_bytes());
    frame.extend_from_slice(&(pcm16.len() as u32).to_be_bytes());
    frame.extend_from_slice(pcm16);
    frame
}

fn encode_last_packet(tail: &[u8], sequence: i32) -> Vec<u8> {
    let mut frame = encode_audio_packet(tail, sequence);
    frame[1] |= FLAG_LAST;
    frame
}

#[derive(Debug, PartialEq)]
enum ServerFrameKind {
    Result,
    Error,
}

struct ServerFrame {
    kind: ServerFrameKind,
    is_last: bool,
    payload: serde_json::Value,
    error: String,
}

fn decode_server_frame(bytes: &[u8]) -> Result<ServerFrame, String> {
    if bytes.len() < 8 {
        return Err(format!("short server frame ({} bytes)", bytes.len()));
    }
    let msg_type = bytes[1] >> 4;
    let flags = bytes[1] & 0x0f;
    let compression = bytes[2] & 0x0f;
    // The 0xF diagnostics frame does not follow the size framing at all (its
    // length word carries junk); handle it before any size math.
    if msg_type == MSG_LAST_SERVER {
        let start = bytes
            .iter()
            .skip(4)
            .position(|b| *b == b'{')
            .map(|p| p + 4)
            .ok_or("error frame without a JSON payload")?;
        let payload: serde_json::Value = serde_json::from_slice(&bytes[start..])
            .map_err(|_| "malformed server frame payload".to_string())?;
        let error = payload
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("provider error")
            .to_string();
        return Ok(ServerFrame {
            kind: ServerFrameKind::Error,
            is_last: true,
            payload,
            error,
        });
    }
    // Server frames put the sequence BEFORE the payload size (verified
    // against the live ACK frame: header | seq | size | payload), the
    // opposite of the client audio packet layout.
    let (payload_size, _sequence) = if flags & FLAG_SEQ != 0 {
        if bytes.len() < 12 {
            return Err("short sequenced server frame".into());
        }
        let seq = i32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        let size = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
        (size, seq)
    } else {
        (
            u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize,
            0,
        )
    };
    let offset = if flags & FLAG_SEQ != 0 { 12 } else { 8 };
    if bytes.len() < offset + payload_size {
        return Err("truncated server frame payload".into());
    }
    if !matches!(msg_type, MSG_FULL_SERVER | MSG_ERROR_SERVER) {
        return Err("unexpected server frame type".into());
    }
    let kind = if msg_type == MSG_ERROR_SERVER || msg_type == MSG_LAST_SERVER {
        ServerFrameKind::Error
    } else {
        ServerFrameKind::Result
    };
    // 0xB error frames prefix the JSON with a length word; parse from the
    // first '{' so both shapes decode.
    let mut payload_bytes = &bytes[offset..offset + payload_size];
    if kind == ServerFrameKind::Error && compression == COMPRESSION_NONE {
        if let Some(start) = payload_bytes.iter().position(|b| *b == b'{') {
            payload_bytes = &payload_bytes[start..];
        }
    }
    let mut inflated = Vec::new();
    if compression == FLAG_GZIP {
        use std::io::Read;
        const LIMIT: u64 = 4 * 1024 * 1024;
        flate2::read::GzDecoder::new(payload_bytes)
            .take(LIMIT + 1)
            .read_to_end(&mut inflated)
            .map_err(|_| "invalid gzip response")?;
        if inflated.len() as u64 > LIMIT {
            return Err("oversized gzip response".into());
        }
        payload_bytes = &inflated;
    } else if compression != COMPRESSION_NONE {
        return Err("unsupported server compression".into());
    }
    let payload: serde_json::Value = serde_json::from_slice(payload_bytes)
        .map_err(|_| "malformed server frame payload".to_string())?;
    let error = payload
        .get("error")
        .or_else(|| payload.get("status_message"))
        .or_else(|| payload.get("message"))
        .and_then(|v| v.as_str())
        .unwrap_or("provider error")
        .to_string();
    Ok(ServerFrame {
        kind,
        is_last: flags & FLAG_LAST != 0,
        payload,
        error,
    })
}

// Suppress dead-code warnings for framing constants used only in tests.
const _: (u8, u8) = (MSG_FULL_SERVER, SERIAL_JSON);

/// Standard-alphabet base64 (shared shape with volcengine_asr; kept local so
/// this module has no import coupling).
fn base64_encode(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(n >> 18) as usize & 0x3f] as char);
        out.push(ALPHABET[(n >> 12) as usize & 0x3f] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6) as usize & 0x3f] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[n as usize & 0x3f] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_request_frame_matches_the_documented_layout() {
        let frame = encode_full_request(r#"{"user":{"uid":"u"}}"#);
        assert_eq!(frame[0], 0x11);
        assert_eq!(frame[1], 0x10); // full client request, no flags
        let size = u32::from_be_bytes([frame[4], frame[5], frame[6], frame[7]]);
        assert_eq!(size as usize, frame.len() - 8);
        assert_eq!(&frame[8..], br#"{"user":{"uid":"u"}}"#);
    }

    #[test]
    fn audio_packet_carries_its_sequence_and_last_marker() {
        let frame = encode_audio_packet(b"abcd", 3);
        assert_eq!(frame[0], 0x11);
        assert_eq!(frame[1], 0x21); // audio-only + seq flag
                                    // Sequence first (offset 4), then the payload size — the live
                                    // protocol rejects the opposite order.
        assert_eq!(
            i32::from_be_bytes([frame[4], frame[5], frame[6], frame[7]]),
            3
        );
        let size = u32::from_be_bytes([frame[8], frame[9], frame[10], frame[11]]);
        assert_eq!(size, 4);
        assert_eq!(&frame[12..], b"abcd");

        let last = encode_audio_packet(&[], -1);
        assert_eq!(i32::from_be_bytes([last[4], last[5], last[6], last[7]]), -1);
    }

    #[test]
    fn server_frames_decode_result_error_and_last_flag() {
        let payload = r#"{"result":{"text":"你好","utterances":[]}}"#.as_bytes().to_vec();
        // No-seq frame: header | size | payload.
        let mut frame = vec![0x11, 0x90, 0x10, 0x00];
        frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        frame.extend_from_slice(&payload);
        let parsed = decode_server_frame(&frame).unwrap();
        assert_eq!(parsed.kind, ServerFrameKind::Result);
        assert!(!parsed.is_last);
        assert_eq!(
            parsed
                .payload
                .pointer("/result/text")
                .and_then(|v| v.as_str()),
            Some("你好")
        );

        let mut last = vec![0x11, 0x92, 0x10, 0x00];
        last.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        last.extend_from_slice(&payload);
        assert!(decode_server_frame(&last).unwrap().is_last);

        // Sequenced server frame: header | seq | size | payload (the live
        // ACK layout — sequence first, then the payload size).
        let mut seq_frame = vec![0x11, 0x91, 0x10, 0x00];
        seq_frame.extend_from_slice(&1i32.to_be_bytes());
        seq_frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        seq_frame.extend_from_slice(&payload);
        let parsed = decode_server_frame(&seq_frame).unwrap();
        assert_eq!(parsed.kind, ServerFrameKind::Result);
        assert_eq!(
            parsed
                .payload
                .pointer("/result/text")
                .and_then(|v| v.as_str()),
            Some("你好")
        );

        let err_payload = br#"{"status_code":45000001,"status_message":"bad param"}"#.to_vec();
        let mut err = vec![0x11, 0xB0, 0x10, 0x00];
        err.extend_from_slice(&(err_payload.len() as u32).to_be_bytes());
        err.extend_from_slice(&err_payload);
        let parsed = decode_server_frame(&err).unwrap();
        assert_eq!(parsed.kind, ServerFrameKind::Error);
        assert_eq!(parsed.error, "bad param");
    }

    #[test]
    fn last_packet_sets_the_last_flag_on_the_negated_sequence() {
        let last = encode_last_packet(&[], -75);
        assert_eq!(last[0], 0x11);
        assert_eq!(last[1], 0x23); // audio-only + seq + last
        assert_eq!(
            i32::from_be_bytes([last[4], last[5], last[6], last[7]]),
            -75
        );
        assert_eq!(
            u32::from_be_bytes([last[8], last[9], last[10], last[11]]),
            0
        );
        assert_eq!(last.len(), 12);
    }

    #[test]
    fn realtime_support_matrix_matches_the_providers() {
        assert!(provider_supports_realtime("openai_audio"));
        assert!(provider_supports_realtime("volcengine"));
        assert!(provider_supports_realtime("aliyun_qwen"));
        assert!(!provider_supports_realtime("minimax"));
        assert!(!provider_supports_realtime("soniox"));
        assert!(!provider_supports_realtime("local_sensevoice"));
        assert_eq!(target_rate("openai_audio"), 24_000);
        assert_eq!(target_rate("volcengine"), 16_000);
        assert_eq!(target_rate("aliyun_qwen"), 16_000);
    }

    #[test]
    fn aliyun_qwen_endpoint_normalizes_hosts_and_paths() {
        assert_eq!(aliyun_qwen_endpoint(""), QWEN_DEFAULT_ENDPOINT);
        assert_eq!(
            aliyun_qwen_endpoint("https://dashscope.aliyuncs.com"),
            "wss://dashscope.aliyuncs.com/api-ws/v1/inference"
        );
        assert_eq!(
            aliyun_qwen_endpoint("https://ws-abc.cn-beijing.maas.aliyuncs.com/"),
            "wss://ws-abc.cn-beijing.maas.aliyuncs.com/api-ws/v1/inference"
        );
        assert_eq!(
            aliyun_qwen_endpoint(
                "wss://ws-abc.ap-southeast-1.maas.aliyuncs.com/api-ws/v1/inference"
            ),
            "wss://ws-abc.ap-southeast-1.maas.aliyuncs.com/api-ws/v1/inference"
        );
        assert_eq!(
            aliyun_qwen_endpoint("ws://127.0.0.1:1234"),
            "ws://127.0.0.1:1234/api-ws/v1/inference"
        );
    }

    #[test]
    fn aliyun_qwen_run_task_carries_hotwords_language_and_polish() {
        let config = RealtimeConfig {
            provider: "aliyun_qwen".into(),
            language: "zh-CN".into(),
            hotwords: vec![
                "Lumen".into(),
                " 豆包 ".into(),
                "Lumen".into(),
                "   ".into(),
            ],
            qwen_smooth_level: 3,
            ..Default::default()
        };
        let body = aliyun_qwen_run_task("task-123", QWEN_DEFAULT_MODEL, &config);
        assert_eq!(body["header"]["action"], "run-task");
        assert_eq!(body["header"]["task_id"], "task-123");
        assert_eq!(body["header"]["streaming"], "duplex");
        assert_eq!(body["payload"]["task_group"], "audio");
        assert_eq!(body["payload"]["task"], "asr");
        assert_eq!(body["payload"]["function"], "recognition");
        assert_eq!(body["payload"]["model"], QWEN_DEFAULT_MODEL);
        let parameters = &body["payload"]["parameters"];
        assert_eq!(parameters["format"], "pcm");
        assert_eq!(parameters["sample_rate"], 16_000);
        assert_eq!(parameters["vocabulary"]["Lumen"], 5);
        assert_eq!(parameters["vocabulary"]["豆包"], 5);
        assert_eq!(parameters["vocabulary"].as_object().unwrap().len(), 2);
        assert_eq!(parameters["language_hints"], serde_json::json!(["zh"]));
        assert_eq!(parameters["disfluency_removal_enabled"], true);
        assert_eq!(parameters["smooth_level"], 3);
        assert!(parameters.get("smooth_prompt").is_none());
        assert_eq!(parameters["heartbeat"], true);
        assert_eq!(parameters["intermediate_result_enabled"], true);
        assert_eq!(body["payload"]["input"], serde_json::json!({}));
    }

    #[test]
    fn aliyun_qwen_polish_prompt_wins_and_never_sends_both_fields() {
        let mut config = RealtimeConfig {
            provider: "aliyun_qwen".into(),
            qwen_smooth_level: 4,
            qwen_smooth_prompt: " 去除重复表达，保留时间数字 ".into(),
            ..Default::default()
        };
        let body = aliyun_qwen_run_task("t", QWEN_DEFAULT_MODEL, &config);
        let parameters = &body["payload"]["parameters"];
        assert_eq!(parameters["disfluency_removal_enabled"], true);
        assert_eq!(parameters["smooth_prompt"], "去除重复表达，保留时间数字");
        assert!(parameters.get("smooth_level").is_none());

        config.qwen_smooth_prompt.clear();
        config.qwen_smooth_level = 0;
        let body = aliyun_qwen_run_task("t", QWEN_DEFAULT_MODEL, &config);
        let parameters = &body["payload"]["parameters"];
        assert!(parameters.get("disfluency_removal_enabled").is_none());
        assert!(parameters.get("smooth_level").is_none());
        assert!(parameters.get("smooth_prompt").is_none());

        // Out-of-range levels are ignored defensively (save clamps too).
        config.qwen_smooth_level = 9;
        let body = aliyun_qwen_run_task("t", QWEN_DEFAULT_MODEL, &config);
        assert!(body["payload"]["parameters"]
            .get("disfluency_removal_enabled")
            .is_none());
    }

    #[test]
    fn aliyun_qwen_language_and_finish_task_shapes() {
        assert_eq!(qwen_language_hint("en_US"), Some("en".into()));
        assert_eq!(qwen_language_hint("zh-Hans"), Some("zh".into()));
        assert_eq!(qwen_language_hint("pt-BR"), Some("pt".into()));
        assert_eq!(qwen_language_hint("xx-YY"), None);
        assert_eq!(qwen_language_hint(""), None);

        let finish = aliyun_qwen_finish_task("task-9");
        assert_eq!(finish["header"]["action"], "finish-task");
        assert_eq!(finish["header"]["task_id"], "task-9");
        assert_eq!(finish["header"]["streaming"], "duplex");
        assert_eq!(finish["payload"]["input"], serde_json::json!({}));

        let failed = serde_json::json!({
            "header": {"event": "task-failed", "error_code": "UNSUPPORTED_FORMAT", "error_message": "bad format"}
        });
        assert_eq!(
            qwen_event_error(&failed),
            "qwen realtime task failed (UNSUPPORTED_FORMAT): bad format"
        );
    }

    #[test]
    fn qwen_result_events_track_sentences_and_ignore_heartbeat_stash() {
        let event = |sentence: serde_json::Value| {
            serde_json::json!({
                "header": {"event": "result-generated"},
                "payload": {"output": {"sentence": sentence}}
            })
        };
        let mut state = QwenSentenceState::default();
        assert_eq!(
            qwen_result_events(
                &event(
                    serde_json::json!({"sentence_id": 1, "sentence_end": false, "text": "情感"})
                ),
                &mut state
            ),
            vec![RealtimeEvent::Partial {
                text: "情感".into()
            }]
        );
        assert_eq!(
            qwen_result_events(
                &event(
                    serde_json::json!({"sentence_id": 1, "sentence_end": true, "text": "请把report发给罗科。"})
                ),
                &mut state
            ),
            vec![
                RealtimeEvent::Utterance {
                    text: "请把report发给罗科。".into()
                },
                RealtimeEvent::Partial {
                    text: "请把report发给罗科。".into()
                }
            ]
        );
        assert_eq!(
            qwen_result_events(
                &event(
                    serde_json::json!({"sentence_id": 2, "sentence_end": false, "text": "下周"})
                ),
                &mut state
            ),
            vec![RealtimeEvent::Partial {
                text: "请把report发给罗科。下周".into()
            }]
        );
        assert_eq!(
            qwen_result_events(
                &event(serde_json::json!({
                    "sentence_id": 2,
                    "sentence_end": true,
                    "text": "下周上线。",
                    "stash": {"sentence_id": 3, "text": "别忘记"}
                })),
                &mut state
            ),
            vec![
                RealtimeEvent::Utterance {
                    text: "下周上线。".into()
                },
                RealtimeEvent::Partial {
                    text: "请把report发给罗科。下周上线。".into()
                }
            ]
        );
        // Duplicate final, heartbeat and stale partial never emit anything.
        assert!(qwen_result_events(
            &event(serde_json::json!({"sentence_id": 2, "sentence_end": true, "text": "重复"})),
            &mut state
        )
        .is_empty());
        assert!(qwen_result_events(
            &event(serde_json::json!({"sentence_id": 0, "heartbeat": true, "sentence_end": false, "text": ""})),
            &mut state
        )
        .is_empty());
        assert!(qwen_result_events(
            &event(serde_json::json!({"sentence_id": 2, "sentence_end": false, "text": "旧结果"})),
            &mut state
        )
        .is_empty());

        let mut english = QwenSentenceState::default();
        qwen_result_events(
            &event(serde_json::json!({"sentence_id": 1, "sentence_end": true, "text": "Hello."})),
            &mut english,
        );
        assert_eq!(
            qwen_result_events(
                &event(
                    serde_json::json!({"sentence_id": 2, "sentence_end": false, "text": "World"})
                ),
                &mut english
            ),
            vec![RealtimeEvent::Partial {
                text: "Hello. World".into()
            }]
        );
    }

    #[test]
    fn base64_matches_standard_alphabet() {
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
    }

    /// Live smoke test (OpenAI): run with a real key and a spoken wav.
    /// Prep:  say -o /tmp/rt.aiff "你好，这是一段实时识别测试" && \
    ///        afconvert -f WAVE -d LEI16@24000 -c 1 /tmp/rt.aiff /tmp/rt.wav
    /// Run:   OPENAI_API_KEY=… REALTIME_WAV=/tmp/rt.wav \
    ///          cargo test -p lumen-asr-desktop realtime_openai_smoke --ignored -- --nocapture
    #[tokio::test]
    #[ignore = "live network test; needs OPENAI_API_KEY and REALTIME_WAV"]
    async fn realtime_openai_smoke() {
        let key = std::env::var("OPENAI_API_KEY").expect("OPENAI_API_KEY");
        let wav_path = std::env::var("REALTIME_WAV").expect("REALTIME_WAV");
        let pcm16 = std::fs::read(&wav_path).expect("wav");
        let data = wav_payload(&pcm16);
        let config = RealtimeConfig {
            provider: "openai_audio".into(),
            api_key: key,
            ..RealtimeConfig::default()
        };
        let mut session = RealtimeSession::open(&config).await.expect("open");
        assert_eq!(session.sample_rate(), 24_000);
        for chunk in data.chunks(4800) {
            session.send_audio(chunk).await.expect("send");
            // Realtime pacing (100 ms of audio per 100 ms tick) — matches
            // production streaming.
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // Release-after-a-pause: let the server VAD commit the trailing
        // utterance first, so finish()'s commit hits a drained buffer —
        // the exact live scenario that used to fail the whole session.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let outcome = session.finish().await.expect("finish");
        println!("FINAL: [{}]", outcome.text);
        assert!(!outcome.text.trim().is_empty(), "expected a transcript");
    }

    /// Live smoke test (Volcengine): run with real credentials and a 16 kHz
    /// spoken wav. REALTIME_WAV must be 16 kHz mono pcm16 wav.
    #[tokio::test]
    #[ignore = "live network test; needs VOLC_APP_ID/VOLC_KEY and REALTIME_WAV"]
    async fn realtime_volcengine_smoke() {
        let key = std::env::var("VOLC_KEY").expect("VOLC_KEY");
        let app_id = std::env::var("VOLC_APP_ID").unwrap_or_default();
        let wav_path = std::env::var("REALTIME_WAV").expect("REALTIME_WAV");
        let pcm16 = std::fs::read(&wav_path).expect("wav");
        let data = wav_payload(&pcm16);
        let config = RealtimeConfig {
            provider: "volcengine".into(),
            api_key: key,
            app_id,
            ..RealtimeConfig::default()
        };
        let mut session = RealtimeSession::open(&config).await.expect("open");
        assert_eq!(session.sample_rate(), 16_000);
        // Drain any handshake error frames before streaming.
        tokio::time::sleep(Duration::from_millis(700)).await;
        while let Ok(event) = session.events.try_recv() {
            println!("pre-audio event: {event:?}");
        }
        for chunk in data.chunks(3200) {
            session.send_audio(chunk).await.expect("send");
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
        let outcome = session.finish().await.expect("finish");
        println!("FINAL: [{}]", outcome.text);
        assert!(!outcome.text.trim().is_empty(), "expected a transcript");
    }

    /// Live smoke test (Aliyun Qwen-Audio-4-ASR-Streaming): run with a Bailian
    /// / DashScope key and a 16 kHz mono PCM16 spoken wav. `DASHSCOPE_BASE_URL`
    /// optionally selects a workspace-scoped host (e.g.
    /// `https://{WorkspaceId}.cn-beijing.maas.aliyuncs.com`). Run:
    ///   DASHSCOPE_API_KEY=… REALTIME_WAV=/tmp/rt16k.wav \
    ///     cargo test -p lumen-asr-desktop realtime_aliyun_qwen_smoke --ignored -- --nocapture
    #[tokio::test]
    #[ignore = "live network test; needs DASHSCOPE_API_KEY and REALTIME_WAV"]
    async fn realtime_aliyun_qwen_smoke() {
        let key = std::env::var("DASHSCOPE_API_KEY").expect("DASHSCOPE_API_KEY");
        let base_url = std::env::var("DASHSCOPE_BASE_URL").unwrap_or_default();
        let wav_path = std::env::var("REALTIME_WAV").expect("REALTIME_WAV");
        let pcm16 = std::fs::read(&wav_path).expect("wav");
        let data = wav_payload(&pcm16);
        let config = RealtimeConfig {
            provider: "aliyun_qwen".into(),
            api_key: key,
            base_url,
            hotwords: vec!["Lumen".into()],
            qwen_smooth_level: 2,
            ..RealtimeConfig::default()
        };
        let mut session = RealtimeSession::open(&config).await.expect("open");
        assert_eq!(session.sample_rate(), 16_000);
        for chunk in data.chunks(3200) {
            session.send_audio(chunk).await.expect("send");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let outcome = session.finish().await.expect("finish");
        println!("FINAL: [{}]", outcome.text);
        assert!(!outcome.text.trim().is_empty(), "expected a transcript");
    }

    /// Skip a RIFF/WAVE header and return the data chunk (naive but fine for
    /// smoke-test fixtures produced by afconvert).
    fn wav_payload(bytes: &[u8]) -> Vec<u8> {
        let mut offset = 12;
        while offset + 8 <= bytes.len() {
            let id = &bytes[offset..4 + offset];
            let size = u32::from_le_bytes([
                bytes[offset + 4],
                bytes[offset + 5],
                bytes[offset + 6],
                bytes[offset + 7],
            ]) as usize;
            if id == b"data" {
                let end = (offset + 8 + size).min(bytes.len());
                return bytes[offset + 8..end].to_vec();
            }
            offset += 8 + size + (size % 2);
        }
        panic!("no data chunk in wav fixture");
    }

    /// Playback comparison tool: replays each debug bundle's recorded
    /// `audio_16k.wav` into a Volcengine realtime session (same framing,
    /// pacing and request config as production) and prints the result next
    /// to the transcript the OpenAI realtime session produced for the very
    /// same audio. Also reports wall time and time-to-first-partial.
    ///
    /// Run:
    ///   VOLC_KEY=… PLAYBACK_DIRS="dir1,dir2" \
    ///     cargo test -p lumen-asr-desktop realtime_playback_volc --ignored -- --nocapture
    #[tokio::test]
    #[ignore = "live network test; needs VOLC_KEY and PLAYBACK_DIRS"]
    async fn realtime_playback_volc() {
        let key = std::env::var("VOLC_KEY").expect("VOLC_KEY");
        let app_id = std::env::var("VOLC_APP_ID").unwrap_or_default();
        let dirs = std::env::var("PLAYBACK_DIRS").expect("PLAYBACK_DIRS");
        for dir in dirs.split(',').map(str::trim).filter(|d| !d.is_empty()) {
            let base = std::path::Path::new(dir);
            let recorded = std::fs::read_to_string(base.join("asr.txt")).unwrap_or_default();
            let wav = std::fs::read(base.join("audio_16k.wav")).expect("audio_16k.wav");
            let data = wav_payload(&wav);
            let secs = data.len() as f64 / 32_000.0;

            let config = RealtimeConfig {
                provider: "volcengine".into(),
                api_key: key.clone(),
                app_id: app_id.clone(),
                ..RealtimeConfig::default()
            };
            let started = std::time::Instant::now();
            let mut session = match RealtimeSession::open(&config).await {
                Ok(session) => session,
                Err(error) => {
                    println!("=== {dir}: connect failed: {error}");
                    continue;
                }
            };
            tokio::time::sleep(Duration::from_millis(500)).await;
            while let Ok(event) = session.events.try_recv() {
                if let RealtimeEvent::Failed { message } = event {
                    println!("=== {dir}: pre-audio failure: {message}");
                }
            }
            let mut first_partial: Option<f64> = None;
            let send = async {
                for chunk in data.chunks(3200) {
                    session.send_audio(chunk).await.expect("send");
                    // ~1.7x realtime pacing (same as the smoke test).
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    while let Ok(event) = session.events.try_recv() {
                        if let RealtimeEvent::Partial { .. } = event {
                            first_partial.get_or_insert(started.elapsed().as_secs_f64());
                        }
                    }
                }
            };
            send.await;
            let outcome = session.finish().await;
            let elapsed = started.elapsed().as_secs_f64();
            println!(
                "=== {dir} ({secs:.1}s audio, wall {elapsed:.1}s, first-partial {:?})",
                first_partial
            );
            println!("OPENAI  : {}", recorded.trim());
            match outcome {
                Ok(out) => println!("VOLC    : {}", out.text.trim()),
                Err(error) => println!("VOLC    : <finish error {error}>"),
            }
            println!();
        }
    }
}

// ── Streaming pump (tap → resample → session) ────────────────────────

/// Incremental linear resampler with cross-chunk phase continuity.
pub struct LinearResampler {
    in_rate: f64,
    out_rate: f64,
    last_input: f32,
    /// Fractional position between `last_input` and the next input sample,
    /// carried across chunks so concatenation is seamless.
    pos: f64,
    /// False until the first chunk primes `last_input`, so the very first
    /// output never interpolates against a phantom zero.
    primed: bool,
}

impl LinearResampler {
    pub fn new(in_rate: u32, out_rate: u32) -> Self {
        Self {
            in_rate: f64::from(in_rate.max(1)),
            out_rate: f64::from(out_rate.max(1)),
            last_input: 0.0,
            pos: 0.0,
            primed: false,
        }
    }

    pub fn process(&mut self, input: &[f32]) -> Vec<f32> {
        if input.is_empty() || self.in_rate == self.out_rate {
            return input.to_vec();
        }
        // Distance between output positions, in input-sample units: the
        // inverse ratio (in/out) — each input sample advances the phase by
        // one, and every `in/out` input samples one output is produced.
        let step = self.in_rate / self.out_rate;
        let mut out =
            Vec::with_capacity(((input.len() as f64) * self.out_rate / self.in_rate) as usize + 2);
        if !self.primed {
            if let Some(&first) = input.first() {
                self.last_input = first;
            }
            self.primed = true;
        }
        for &sample in input {
            // Emit every output position that falls before this input sample.
            while self.pos < 1.0 {
                out.push(self.last_input + (sample - self.last_input) * self.pos as f32);
                self.pos += step;
            }
            self.pos -= 1.0;
            self.last_input = sample;
        }
        out
    }
}

/// Live-partial callback (capsule preview); `None` disables it.
type PartialSink = Option<std::sync::Arc<dyn Fn(&str) + Send + Sync>>;

#[derive(Clone, Debug)]
pub(crate) struct StreamClock {
    start: std::time::Instant,
    samples: std::sync::Arc<parking_lot::Mutex<StreamSamples>>,
}

#[derive(Debug, Default)]
struct StreamSamples {
    capture_start: Option<std::time::Instant>,
    last_update: Option<u64>,
    last_end: u64,
    data: lumen_core::performance::StreamTiming,
    segments: Vec<crate::speech_tools::Segment>,
}

impl StreamClock {
    fn new() -> Self {
        Self {
            start: std::time::Instant::now(),
            samples: Default::default(),
        }
    }
    pub(crate) fn take_segments(&self) -> Vec<crate::speech_tools::Segment> {
        std::mem::take(&mut self.samples.lock().segments)
    }
    pub(crate) fn capture_started(&self) {
        self.samples.lock().capture_start = Some(std::time::Instant::now());
    }
    pub(super) fn feed_finished(&self, samples: usize, peak: usize, overflow: bool) {
        let mut state = self.samples.lock();
        state.data.queued_samples = Some(samples as u64);
        state.data.peak_buffer_units = Some(peak as u64);
        state.data.queue_overflow = Some(overflow);
    }
    fn update(&self) {
        let ms = self.start.elapsed().as_millis() as u64;
        let mut s = self.samples.lock();
        let previous = s.last_update.replace(ms);
        let data = &mut s.data;
        let first = *data.first_partial_ms.get_or_insert(ms);
        if let Some(previous) = previous {
            data.max_gap_ms = Some(
                data.max_gap_ms
                    .unwrap_or_default()
                    .max(ms.saturating_sub(previous)),
            );
            data.mean_gap_ms = Some(ms.saturating_sub(first) as f64 / data.updates as f64);
        }
        data.updates += 1;
    }
    // Only count advancing provider timestamps. Old utterances may be
    // repeated in every cumulative preview, including during silence.
    fn lag(&self, end: u64) {
        let mut s = self.samples.lock();
        let Some(origin) = s.capture_start else {
            return;
        };
        let now = origin.elapsed().as_millis() as u64;
        if end <= s.last_end || end > now {
            return;
        }
        s.last_end = end;
        let data = &mut s.data;
        let mean = data.mean_lag_ms.unwrap_or_default();
        data.lag_samples += 1;
        data.mean_lag_ms = Some(mean + ((now - end) as f64 - mean) / data.lag_samples as f64);
    }
    pub(crate) fn snapshot(&self) -> lumen_core::performance::StreamTiming {
        self.samples.lock().data.clone()
    }
}

#[test]
fn stream_clock_ignores_duplicate_and_invalid_audio_cursors() {
    let mut clock = StreamClock::new();
    clock.start -= Duration::from_secs(2);
    clock.update();
    clock.lag(1);
    assert_eq!(clock.snapshot().lag_samples, 0);
    clock.capture_started();
    clock.lag(1500);
    assert_eq!(clock.snapshot().lag_samples, 0);
    clock.samples.lock().capture_start = Some(clock.start);
    clock.lag(1500);
    clock.lag(1500);
    clock.lag(1200);
    clock.lag(u64::MAX);
    assert_eq!(clock.snapshot().lag_samples, 1);
    assert!(clock.snapshot().mean_lag_ms.unwrap() >= 500.);
    assert_eq!(clock.snapshot().mean_gap_ms, None);
    clock.update();
    assert_eq!(clock.snapshot().updates, 2);
    assert!(clock.snapshot().mean_gap_ms.is_some());
}

/// Handle to one live realtime dictation run. The owning task pumps the mic
/// tap into the session and finishes it on `end`.
pub struct RealtimeHandle {
    pub(crate) vocabulary: std::sync::Arc<Vec<lumen_dictionary::DictionaryEntry>>,
    pub(crate) clock: StreamClock,
    pub(crate) revision: Option<crate::incremental_revision::Revision>,
    pub two_pass: bool,
    pub provider: String,
    pub started_at: std::time::Instant,
    /// Latest cumulative partial transcript (live preview).
    pub partial: std::sync::Arc<parking_lot::Mutex<String>>,
    end: tokio::sync::oneshot::Sender<()>,
    outcome: tokio::sync::oneshot::Receiver<Result<RealtimeOutcome, String>>,
}

impl RealtimeHandle {
    /// Signal end-of-speech and await the final transcript. Consumes the
    /// handle (the session cannot outlive its recording).
    pub async fn finish(
        self,
    ) -> Result<Result<RealtimeOutcome, String>, tokio::sync::oneshot::error::RecvError> {
        let _ = self.end.send(());
        self.outcome.await
    }
}

/// Spawn the pump task for one recording. `tap` yields device-rate mono
/// chunks; the task resamples to the provider rate, forwards ~100 ms PCM16
/// chunks, tracks the latest partial, and on `end` flushes and finishes the
/// session.
pub fn spawn_realtime_run(
    mut config: RealtimeConfig,
    tap: std::sync::mpsc::Receiver<lumen_asr::LiveChunk>,
    on_partial: PartialSink,
) -> RealtimeHandle {
    let provider = config.provider.clone();
    let two_pass = config.two_pass;
    let partial = std::sync::Arc::new(parking_lot::Mutex::new(String::new()));
    let (end_tx, end_rx) = tokio::sync::oneshot::channel::<()>();
    let (mut outcome_tx, outcome_rx) = tokio::sync::oneshot::channel();
    let partial_for_task = std::sync::Arc::clone(&partial);
    let provider_for_join = provider.clone();
    let collected = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
    let collected_for_task = std::sync::Arc::clone(&collected);
    let collected_for_merge = std::sync::Arc::clone(&collected_for_task);
    let clock = StreamClock::new();
    {
        let mut stats = clock.samples.lock();
        stats.data.two_pass = config.two_pass;
        stats.data.incremental = config.confirmed.is_some();
        stats.data.pause_preview = config.preview_on_pause && stats.data.incremental;
    }
    config.clock = Some(clock.clone());
    let observer = clock.clone();
    let on_partial: PartialSink = Some(std::sync::Arc::new(move |text: &str| {
        if !text.trim().is_empty() {
            observer.update();
        }
        if let Some(sink) = &on_partial {
            sink(text);
        }
    }));
    tokio::spawn(async move {
        let pump = run_pump(
            config,
            tap,
            end_rx,
            partial_for_task,
            collected_for_task,
            on_partial,
        );
        // A cancelled recording or an expired finish timeout drops the receiver.
        let mut outcome = tokio::select! {
            biased;
            _ = outcome_tx.closed() => return,
            result = pump => result,
        };
        if let Ok(res) = outcome.as_mut() {
            // The recognizer finalized some sentences while the user was
            // still speaking (server VAD); merge them ahead of anything the
            // final drain produced — the two event sets are disjoint.
            let mut parts: Vec<String> = std::mem::take(&mut *collected_for_merge.lock());
            if !res.text.trim().is_empty() {
                parts.push(res.text.trim().to_string());
            }
            if !two_pass && parts.is_empty() && !res.trailing_partial.trim().is_empty() {
                // Speech stopped mid-utterance: the trailing partial is the
                // transcript.
                parts.push(res.trailing_partial.trim().to_string());
            }
            res.text = join_utterances(&provider_for_join, &parts);
        }
        let _ = outcome_tx.send(outcome);
    });
    RealtimeHandle {
        vocabulary: Default::default(),
        clock,
        revision: None,
        two_pass,
        provider,
        started_at: std::time::Instant::now(),
        partial,
        end: end_tx,
        outcome: outcome_rx,
    }
}

async fn run_pump(
    config: RealtimeConfig,
    tap: std::sync::mpsc::Receiver<lumen_asr::LiveChunk>,
    mut end: tokio::sync::oneshot::Receiver<()>,
    partial: std::sync::Arc<parking_lot::Mutex<String>>,
    collected: std::sync::Arc<parking_lot::Mutex<Vec<String>>>,
    on_partial: PartialSink,
) -> Result<RealtimeOutcome, String> {
    let mut chunk_rx = crate::dictation_feed::Feed::start(tap, config.clock.clone());
    run_pump_inner(
        config,
        &mut chunk_rx,
        &mut end,
        partial,
        collected,
        on_partial,
    )
    .await
}

/// Counts captured samples rather than wall time, so a blocked socket
/// or a delayed audio callback cannot manufacture silence.
#[derive(Default)]
struct Pause {
    voiced: bool,
    quiet: usize,
    ready: bool,
}

impl Pause {
    fn push(&mut self, samples: &[f32], rate: u32) {
        if samples.is_empty() || rate == 0 {
            return;
        }
        let energy = samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32;
        if energy >= crate::chunked_asr::VOICED_RMS.powi(2) {
            self.voiced = true;
            self.quiet = 0;
            self.ready = false;
        } else if self.voiced {
            self.quiet = self.quiet.saturating_add(samples.len());
            self.ready = self.quiet >= rate as usize / 2;
        }
    }

    // A short trailing pause is meaningful once the user has released the
    // hotkey. No further partial is guaranteed before the final response.
    fn release(&self, rate: u32, text: &str, sender: &tokio::sync::watch::Sender<Snapshot>) {
        // A confirmed prefix makes even a zero-pause tail worth trying.
        // Keep the silence gate for short, wholly speculative utterances.
        let has_tail = {
            let current = sender.borrow();
            let end = if current.preview {
                current.confirmed_bytes
            } else {
                current.text.len()
            };
            end > 0
                && current.text.get(..end).is_some_and(|prefix| {
                    text.strip_prefix(prefix)
                        .is_some_and(|tail| !tail.trim().is_empty())
                })
        };
        if has_tail || (self.voiced && rate > 0 && self.quiet >= rate as usize / 5) {
            offer_preview(text, sender, true);
        }
    }

    fn submit(&mut self, text: &str, sender: &tokio::sync::watch::Sender<Snapshot>) {
        let text = text.trim();
        if !self.ready || text.is_empty() {
            return;
        }
        offer_preview(text, sender, false);
        self.voiced = false;
        self.ready = false;
    }
}

fn offer_preview(text: &str, sender: &tokio::sync::watch::Sender<Snapshot>, released: bool) {
    let text = text.trim();
    if text.is_empty() || text.len() > MAX_SNAPSHOT_BYTES {
        return;
    }
    sender.send_if_modified(|previous| {
        if previous.text == text && previous.preview && released && !previous.released {
            previous.released = true;
            return true;
        }
        if previous.text.starts_with(text) {
            return false;
        }
        let boundary = if previous.preview {
            previous.confirmed_bytes
        } else {
            previous.text.len()
        };
        let confirmed_bytes = previous
            .text
            .get(..boundary)
            .filter(|prefix| text.starts_with(*prefix))
            .map_or(0, str::len);
        *previous = Snapshot {
            text: text.to_owned(),
            preview: true,
            released,
            confirmed_bytes,
        };
        true
    });
}

async fn run_pump_inner(
    config: RealtimeConfig,
    chunk_rx: &mut crate::dictation_feed::Feed,
    end: &mut tokio::sync::oneshot::Receiver<()>,
    partial: std::sync::Arc<parking_lot::Mutex<String>>,
    collected: std::sync::Arc<parking_lot::Mutex<Vec<String>>>,
    on_partial: PartialSink,
) -> Result<RealtimeOutcome, String> {
    let mut session = match RealtimeSession::open(&config).await {
        Ok(session) => session,
        Err(error) => return Err(format!("realtime connect: {error}")),
    };
    let target_rate = session.sample_rate();
    let mut resampler = LinearResampler::new(44_100, target_rate);
    let mut pcm16_buffer: Vec<u8> = Vec::new();
    // ~100 ms of PCM16 per send (matches the providers' recommendation).
    let chunk_bytes = (target_rate as usize / 10) * 2;
    let mut input_rate = 44_100u32;

    let mut draining = false;
    let mut input_samples = 0usize;
    let mut pause = Pause::default();
    let preview = config
        .confirmed
        .as_ref()
        .filter(|_| config.two_pass && config.preview_on_pause);
    loop {
        tokio::select! {
            chunk = chunk_rx.recv() => match chunk? {
                Some(chunk) => {
                    input_samples += chunk.samples.len();
                    if chunk.sample_rate > 0 {
                        input_rate = chunk.sample_rate;
                    }
                    if chunk.sample_rate != resampler_input_rate(&resampler) {
                        resampler = LinearResampler::new(input_rate, target_rate);
                    }
                    if preview.is_some() && !draining {
                        pause.push(&chunk.samples, input_rate);
                    }
                    for sample in resampler.process(&chunk.samples) {
                        push_pcm16(&mut pcm16_buffer, sample);
                    }
                    while pcm16_buffer.len() >= chunk_bytes {
                        let rest = pcm16_buffer.split_off(chunk_bytes);
                        let chunk = std::mem::replace(&mut pcm16_buffer, rest);
                        // Do not park the bridge behind an unwritable socket.
                        // Capture continues independently for batch recovery.
                        tokio::time::timeout(Duration::from_secs(5), session.send_audio(&chunk))
                            .await.map_err(|_| "realtime audio send timeout".to_owned())?
                            .map_err(|error|format!("realtime send: {error}"))?;
                    }
                }
                None => break, // capture stopped (tap dropped)
            },
            signal = &mut *end, if !draining => {
                if signal.is_err() { return Err("dictation cancelled".into()); }
                // The stop path detaches the live tap before signalling.
                // Wait for queued audio, including the last syllable.
                draining = true;
            },
        }
        // Server VAD finalizes sentences mid-speech: keep them.
        while let Ok(event) = session.events.try_recv() {
            match event {
                RealtimeEvent::Partial { text } => {
                    let changed = {
                        let mut guard = partial.lock();
                        let changed = *guard != text;
                        *guard = text.clone();
                        changed
                    };
                    if changed {
                        if let Some(sink) = on_partial.as_ref() {
                            sink(&text);
                        }
                    }
                }
                RealtimeEvent::Utterance { text } => {
                    if !text.trim().is_empty() {
                        collected.lock().push(text.trim().to_string());
                    }
                }
                RealtimeEvent::Done => {}
                RealtimeEvent::Failed { message } => {
                    return Err(format!("realtime failed: {message}"));
                }
            }
        }
        if !draining && pause.ready {
            if let Some(sender) = preview {
                pause.submit(&partial.lock(), sender);
            }
        }
    }
    if let Some(sender) = preview {
        pause.release(input_rate, &partial.lock(), sender);
    }
    let combine_tail = config.provider == "volcengine" && config.two_pass;
    if !combine_tail && !pcm16_buffer.is_empty() {
        if let Err(error) = session.send_audio(&pcm16_buffer).await {
            return Err(format!("realtime send tail: {error}"));
        }
    }
    // The server can finish decoding the tail after release, well before
    // the second pass. Coalesce new previews while awaiting the final frame.
    let mut forward = |event: &RealtimeEvent| {
        if let RealtimeEvent::Partial { text } = event {
            if let Some(sender) = preview {
                offer_preview(text, sender, true);
            }
            let mut previous = partial.lock();
            if *previous == *text {
                return;
            }
            previous.clone_from(text);
            drop(previous);
            if let Some(sink) = on_partial.as_ref() {
                sink(text);
            }
        }
    };
    let mut outcome = session
        .finish_with(if combine_tail { &pcm16_buffer } else { &[] }, &mut forward)
        .await?;
    outcome.input_samples = input_samples;
    Ok(outcome)
}

fn resampler_input_rate(resampler: &LinearResampler) -> u32 {
    // The resampler only needs its source rate for step computation; expose
    // it through a tiny helper to detect device-rate changes.
    resampler.in_rate as u32
}

fn push_pcm16(buffer: &mut Vec<u8>, sample: f32) {
    let clamped = sample.clamp(-1.0, 1.0);
    let value = (clamped * i16::MAX as f32).round() as i16;
    buffer.extend_from_slice(&value.to_le_bytes());
}

#[cfg(test)]
mod pump_tests {
    use super::*;

    #[test]
    fn resampler_output_length_matches_the_ratio() {
        let mut r = LinearResampler::new(44_100, 16_000);
        let out = r.process(&vec![0.5f32; 44_100]);
        // 1s in → ~1s out (±2 samples for phase carry).
        assert!((out.len() as i64 - 16_000).abs() < 2, "{}", out.len());

        let mut r = LinearResampler::new(44_100, 24_000);
        let out = r.process(&vec![0.5f32; 44_100]);
        assert!((out.len() as i64 - 24_000).abs() < 2, "{}", out.len());
    }

    #[test]
    fn resampler_is_continuous_across_chunks() {
        // Constant input stays constant regardless of chunking.
        let mut r = LinearResampler::new(44_100, 16_000);
        let a = r.process(&vec![0.25f32; 1_000]);
        let b = r.process(&vec![0.25f32; 1_000]);
        for sample in a.iter().chain(b.iter()) {
            assert!((sample - 0.25).abs() < 1e-6);
        }
    }

    #[test]
    fn pcm16_push_clamps_and_encodes_le() {
        let mut buffer = Vec::new();
        push_pcm16(&mut buffer, 0.0);
        push_pcm16(&mut buffer, 1.0);
        push_pcm16(&mut buffer, -2.0); // clamps to -1.0 → -32767 (x i16::MAX)
        assert_eq!(&buffer[0..2], &0i16.to_le_bytes());
        assert_eq!(&buffer[2..4], &i16::MAX.to_le_bytes());
        assert_eq!(&buffer[4..6], &(-32767i16).to_le_bytes());
    }
}

// ── Meeting realtime pump (per-track, long-lived) ────────────────────

/// One finalized utterance from a meeting realtime session, stamped on the
/// meeting's unified timeline (matches the WAV-based diar turns).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RealtimeUtterance {
    /// "mic" | "system"
    pub track: String,
    pub start_seconds: f64,
    pub end_seconds: f64,
    /// Final transcript with punctuation (the provider's own cleanup).
    pub text: String,
}

/// The sidecar persisted next to the meeting WAV: the collected realtime
/// utterances for the offline pipeline's gap-filling.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RealtimeTranscriptSidecar {
    pub schema: u32,
    pub provider: String,
    pub utterances: Vec<RealtimeUtterance>,
}

/// Anchors the audio stream to the meeting timeline the same way the local
/// live worker does: the first packet's arrival fixes the origin, and every
/// later position is `origin + samples_fed / rate` (glued to the WAV sample
/// count, immune to callback jitter and pauses). Arrival times are also kept
/// so stop can report arrival-vs-sample-count drift, and rate changes are
/// recorded as stream-change events for the audio diagnostics sidecar.
struct MeetingSampleClock {
    /// Unified-timeline position (seconds) of the first sample ever fed.
    origin_seconds: Option<f64>,
    /// Arrival timestamp of the first / most recent packet (same timeline).
    first_arrival: Option<f64>,
    last_arrival: f64,
    samples_fed: u64,
    sample_rate: u32,
    rate_change_events: Vec<crate::meeting_audio_diagnostics::StreamChangeEvent>,
}

impl MeetingSampleClock {
    fn new() -> Self {
        Self {
            origin_seconds: None,
            first_arrival: None,
            last_arrival: 0.0,
            samples_fed: 0,
            sample_rate: 0,
            rate_change_events: Vec::new(),
        }
    }

    /// Observe a packet: the first one fixes the origin; later ones advance
    /// by sample count (authoritative — the packet's own `start_seconds` is
    /// callback-arrival-based and jittery, the sample count is not).
    fn observe(&mut self, packet_start_seconds: f64, samples: usize, rate: u32) {
        let rate = rate.max(1);
        if self.origin_seconds.is_none() {
            self.origin_seconds = Some(packet_start_seconds);
            self.first_arrival = Some(packet_start_seconds);
            self.sample_rate = rate;
        } else if rate != self.sample_rate {
            // Device rate change mid-meeting: trust the new rate for the
            // increment (the provider resampler handles the format change)
            // and record the event for the audio diagnostics sidecar.
            self.rate_change_events
                .push(crate::meeting_audio_diagnostics::StreamChangeEvent {
                    at_seconds: self.now_seconds(),
                    kind: "sample_rate".into(),
                    from: self.sample_rate.to_string(),
                    to: rate.to_string(),
                });
            self.sample_rate = rate;
        }
        self.last_arrival = packet_start_seconds;
        self.samples_fed += samples as u64;
    }

    /// Current position on the unified timeline (seconds).
    fn now_seconds(&self) -> f64 {
        match self.origin_seconds {
            Some(origin) => origin + self.samples_fed as f64 / self.sample_rate as f64,
            None => 0.0,
        }
    }

    /// Arrival span minus sample-count span. Healthy real-time delivery
    /// reads as ≈ -(one packet duration): every packet's samples are
    /// attributed to its own arrival, so the sample span runs one packet
    /// ahead of the arrival span. Values near zero or positive mean the pump
    /// received less audio than wall time delivered (upstream drops /
    /// stalls); strongly negative means over-delivery. `None` when no audio
    /// ever arrived.
    fn drift_seconds(&self) -> Option<f64> {
        let first = self.first_arrival?;
        let sample_span = self.samples_fed as f64 / self.sample_rate as f64;
        Some((self.last_arrival - first) - sample_span)
    }
}

/// Session health for one meeting realtime track, collected while the pump
/// runs and persisted in the audio diagnostics sidecar at stop.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RealtimePumpDiagnostics {
    pub track: String,
    pub sessions_started: u32,
    pub reconnects: u32,
    pub failures: Vec<String>,
    pub packets_observed: u64,
    pub samples_fed: u64,
    pub resampler_initializations: u32,
    pub stream_change_events: Vec<crate::meeting_audio_diagnostics::StreamChangeEvent>,
    pub clock_drift_seconds: Option<f64>,
    /// True when the stop path's bounded wait for the session to finish
    /// timed out: whatever was collected is partial, and a `None` drift then
    /// means "not finalized", not "no audio".
    pub collection_timed_out: bool,
    pub utterance_count: usize,
}

/// What a meeting pump hands back at stop: the transcript fragments plus the
/// track's session-health diagnostics for the audio sidecar.
pub struct PumpCollect {
    pub utterances: Vec<RealtimeUtterance>,
    pub diagnostics: RealtimePumpDiagnostics,
}

/// Handle to one track's cloud realtime session for a meeting.
pub struct MeetingRealtimePump {
    pub track: String,
    end: tokio::sync::oneshot::Sender<()>,
    outcome: tokio::sync::oneshot::Receiver<Result<RealtimeOutcome, String>>,
    /// Utterances finalized during the meeting (shared with the pump task).
    utterances: std::sync::Arc<parking_lot::Mutex<Vec<RealtimeUtterance>>>,
    /// Latest live partial (for the meeting-live-transcript event).
    pub partial: std::sync::Arc<parking_lot::Mutex<String>>,
    /// Session health (shared with the pump task, finalized at stop).
    diagnostics: std::sync::Arc<parking_lot::Mutex<RealtimePumpDiagnostics>>,
}

impl MeetingRealtimePump {
    /// Signal end-of-audio and collect all finalized utterances plus the
    /// track's session diagnostics.
    pub async fn stop_and_collect(self, deadline: std::time::Duration) -> PumpCollect {
        let _ = self.end.send(());
        let outcome = tokio::time::timeout(deadline, self.outcome).await;
        let mut collected = self.utterances.lock().clone();
        collected.sort_by(|a, b| {
            a.start_seconds
                .partial_cmp(&b.start_seconds)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let mut diagnostics = self.diagnostics.lock().clone();
        diagnostics.track = self.track.clone();
        diagnostics.utterance_count = collected.len();
        // Distinguish "collection timed out" (the session is still finishing
        // or hung) from "no audio ever arrived" so the sidecar never reads a
        // quiet-but-hung session as a clean empty one.
        diagnostics.collection_timed_out = outcome.is_err();
        PumpCollect {
            utterances: collected,
            diagnostics,
        }
    }
}

/// Spawn a long-lived cloud realtime pump for one meeting track.
///
/// Unlike the dictation pump (seconds-long, timestamp-free), this runs for
/// the entire meeting, stamps every finalized utterance on the unified
/// timeline, and collects them for the offline pipeline's gap-filling.
pub fn spawn_meeting_pump(
    config: RealtimeConfig,
    track: &str,
    tap_rx: std::sync::mpsc::Receiver<lumen_asr::LiveAudioPacket>,
    capture_rate: u32,
    on_partial: PartialSink,
) -> MeetingRealtimePump {
    let track = track.to_string();
    let utterances = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
    let partial = std::sync::Arc::new(parking_lot::Mutex::new(String::new()));
    let diagnostics = std::sync::Arc::new(parking_lot::Mutex::new(RealtimePumpDiagnostics {
        track: track.clone(),
        sessions_started: 1,
        resampler_initializations: 1,
        ..Default::default()
    }));
    let (end_tx, end_rx) = tokio::sync::oneshot::channel::<()>();
    let (outcome_tx, outcome_rx) = tokio::sync::oneshot::channel();

    let utterances_for_task = std::sync::Arc::clone(&utterances);
    let partial_for_task = std::sync::Arc::clone(&partial);
    let diagnostics_for_task = std::sync::Arc::clone(&diagnostics);
    let track_for_task = track.clone();
    tokio::spawn(async move {
        let refs = MeetingPumpRefs {
            partial: partial_for_task,
            utterances: utterances_for_task,
            diagnostics: diagnostics_for_task.clone(),
            on_partial,
        };
        let result =
            run_meeting_pump(config, &track_for_task, tap_rx, capture_rate, end_rx, refs).await;
        if let Err(message) = &result {
            diagnostics_for_task.lock().failures.push(message.clone());
        }
        let _ = outcome_tx.send(result.map(|_| RealtimeOutcome::default()));
    });

    MeetingRealtimePump {
        track,
        end: end_tx,
        outcome: outcome_rx,
        utterances,
        partial,
        diagnostics,
    }
}

/// Shared state one meeting pump task works against: the live partial
/// preview, the finalized utterances, and the session-health diagnostics it
/// accumulates. Owned so the spawned task is 'static.
struct MeetingPumpRefs {
    partial: std::sync::Arc<parking_lot::Mutex<String>>,
    utterances: std::sync::Arc<parking_lot::Mutex<Vec<RealtimeUtterance>>>,
    diagnostics: std::sync::Arc<parking_lot::Mutex<RealtimePumpDiagnostics>>,
    on_partial: PartialSink,
}

async fn run_meeting_pump(
    config: RealtimeConfig,
    track: &str,
    tap_rx: std::sync::mpsc::Receiver<lumen_asr::LiveAudioPacket>,
    capture_rate: u32,
    mut end: tokio::sync::oneshot::Receiver<()>,
    refs: MeetingPumpRefs,
) -> Result<(), String> {
    // Bridge the blocking std tap onto the async runtime.
    let (chunk_tx, mut chunk_rx) = tokio::sync::mpsc::channel::<lumen_asr::LiveAudioPacket>(64);
    let bridge = std::thread::spawn(move || {
        while let Ok(packet) = tap_rx.recv() {
            if chunk_tx.blocking_send(packet).is_err() {
                break;
            }
        }
    });

    let result =
        run_meeting_pump_inner(config, track, &mut chunk_rx, capture_rate, &mut end, &refs).await;
    drop(chunk_rx);
    let _ = bridge.join();
    result
}

async fn run_meeting_pump_inner(
    config: RealtimeConfig,
    track: &str,
    chunk_rx: &mut tokio::sync::mpsc::Receiver<lumen_asr::LiveAudioPacket>,
    capture_rate: u32,
    end: &mut tokio::sync::oneshot::Receiver<()>,
    refs: &MeetingPumpRefs,
) -> Result<(), String> {
    let MeetingPumpRefs {
        partial,
        utterances,
        diagnostics,
        on_partial,
    } = refs;
    // The whole session runs in an inner block so the sample-clock snapshot
    // below finalizes on every exit path — send / provider failures included
    // — and the sidecar keeps the clock picture of a session that died
    // mid-meeting.
    let mut clock = MeetingSampleClock::new();
    let result = async {
        let mut session = match RealtimeSession::open(&config).await {
            Ok(session) => session,
            Err(error) => return Err(format!("meeting realtime connect: {error}")),
        };
        let target_rate = session.sample_rate();
        let mut resampler = LinearResampler::new(capture_rate.max(1), target_rate);
        let mut pcm16_buffer: Vec<u8> = Vec::new();
        let chunk_bytes = (target_rate as usize / 10) * 2; // ~100 ms
        let mut last_utterance_end = 0.0f64;

        loop {
            tokio::select! {
                chunk = chunk_rx.recv() => match chunk {
                    Some(packet) => {
                        clock.observe(packet.start_seconds, packet.samples.len(), capture_rate.max(1));
                        {
                            let mut diag = diagnostics.lock();
                            diag.packets_observed += 1;
                            diag.samples_fed += packet.samples.len() as u64;
                        }
                        for sample in resampler.process(&packet.samples) {
                            push_pcm16(&mut pcm16_buffer, sample);
                        }
                        while pcm16_buffer.len() >= chunk_bytes {
                            let rest = pcm16_buffer.split_off(chunk_bytes);
                            let chunk = std::mem::replace(&mut pcm16_buffer, rest);
                            if let Err(error) = session.send_audio(&chunk).await {
                                tracing::warn!(track, %error, "meeting realtime send failed; ending session");
                                return Err(format!("send: {error}"));
                            }
                        }
                    }
                    None => break, // track stopped (tap dropped)
                },
                _ = &mut *end => break,
            }
            // Drain events: collect finalized utterances with timeline stamps.
            while let Ok(event) = session.events.try_recv() {
                match event {
                    RealtimeEvent::Partial { text } => {
                        let changed = {
                            let mut guard = partial.lock();
                            let changed = *guard != text;
                            *guard = text.clone();
                            changed
                        };
                        if changed {
                            if let Some(sink) = on_partial.as_ref() {
                                sink(&partial.lock().clone());
                            }
                        }
                    }
                    RealtimeEvent::Utterance { text } => {
                        let text = text.trim().to_string();
                        if text.is_empty() {
                            continue;
                        }
                        let end_seconds = clock.now_seconds();
                        let start_seconds = last_utterance_end.max(0.0);
                        last_utterance_end = end_seconds;
                        utterances.lock().push(RealtimeUtterance {
                            track: track.to_string(),
                            start_seconds,
                            end_seconds,
                            text,
                        });
                    }
                    RealtimeEvent::Done => {}
                    RealtimeEvent::Failed { message } => {
                        tracing::warn!(track, %message, "meeting realtime failed; collecting what we have");
                        return Err(format!("failed: {message}"));
                    }
                }
            }
        }

        // Flush tail + finish: collect any remaining utterances, including
        // those delivered during the final drain. They are preserved even when
        // finish reports an error (e.g. Qwen closed before task-finished), and
        // the error is returned so diagnostics record the failure.
        if !pcm16_buffer.is_empty() {
            let _ = session.send_audio(&pcm16_buffer).await;
        }
        let outcome = {
            let mut forward = |event: &RealtimeEvent| {
                if let RealtimeEvent::Utterance { text } = event {
                    let text = text.trim().to_string();
                    if text.is_empty() {
                        return;
                    }
                    let end_seconds = clock.now_seconds();
                    let start_seconds = last_utterance_end.max(0.0);
                    last_utterance_end = end_seconds;
                    utterances.lock().push(RealtimeUtterance {
                        track: track.to_string(),
                        start_seconds,
                        end_seconds,
                        text,
                    });
                }
            };
            session.finish_with(&[], &mut forward).await
        };
        if let Err(error) = outcome {
            tracing::warn!(
                track,
                %error,
                "meeting realtime finish failed; keeping collected utterances"
            );
            return Err(format!("finish: {error}"));
        }
        Ok(())
    }
    .await;
    // Finalize the session-health numbers from the sample clock on every
    // exit path.
    {
        let mut diag = diagnostics.lock();
        diag.stream_change_events = clock.rate_change_events.clone();
        diag.clock_drift_seconds = clock.drift_seconds();
    }
    result
}

#[cfg(test)]
mod meeting_pump_tests {
    use super::*;

    #[test]
    fn sample_clock_anchors_to_first_packet() {
        let mut clock = MeetingSampleClock::new();
        clock.observe(5.0, 0, 16_000); // first packet at t=5.0s on the timeline
        clock.observe(5.1, 16_000, 16_000); // 1s of audio
        assert!(
            (clock.now_seconds() - 6.0).abs() < 0.01,
            "{}",
            clock.now_seconds()
        );
    }

    #[test]
    fn sample_clock_ignores_arrival_jitter() {
        let mut clock = MeetingSampleClock::new();
        clock.observe(0.0, 0, 16_000);
        clock.observe(0.2, 16_000, 16_000); // "late" arrival, still 1s of audio
        clock.observe(0.21, 16_000, 16_000); // jittery but same audio count
        assert!((clock.now_seconds() - 2.0).abs() < 0.01);
    }

    #[test]
    fn sidecar_serializes_roundtrip() {
        let sidecar = RealtimeTranscriptSidecar {
            schema: 1,
            provider: "volcengine".into(),
            utterances: vec![RealtimeUtterance {
                track: "mic".into(),
                start_seconds: 0.5,
                end_seconds: 3.2,
                text: "你好".into(),
            }],
        };
        let json = serde_json::to_string(&sidecar).unwrap();
        let back: RealtimeTranscriptSidecar = serde_json::from_str(&json).unwrap();
        assert_eq!(back.utterances[0].text, "你好");
        assert_eq!(back.utterances[0].start_seconds, 0.5);
    }

    #[test]
    fn sample_clock_records_rate_changes_with_timeline_position() {
        let mut clock = MeetingSampleClock::new();
        clock.observe(0.0, 0, 16_000);
        clock.observe(0.1, 16_000, 16_000); // 1s fed, timeline at 1.0
        clock.observe(1.1, 8_000, 44_100); // rate change mid-meeting
        assert_eq!(clock.rate_change_events.len(), 1);
        let event = &clock.rate_change_events[0];
        assert_eq!(event.kind, "sample_rate");
        assert_eq!(event.from, "16000");
        assert_eq!(event.to, "44100");
        assert!(
            (event.at_seconds - 1.0).abs() < 0.01,
            "{}",
            event.at_seconds
        );
        // No further event for a stable rate.
        clock.observe(1.2, 44_100, 44_100);
        assert_eq!(clock.rate_change_events.len(), 1);
    }

    #[test]
    fn sample_clock_drift_arrival_minus_sample_span() {
        // Steady real-time delivery: one packet duration of audio arriving
        // every packet duration. Drift reads as -(last packet duration) —
        // the inherent bias of attributing each packet's samples to its own
        // arrival.
        let mut clock = MeetingSampleClock::new();
        clock.observe(0.0, 16_000, 16_000);
        clock.observe(1.0, 16_000, 16_000);
        assert!((clock.drift_seconds().unwrap() + 1.0).abs() < 1e-6);
        // Missing upstream audio (a half packet lost): arrivals keep wall
        // pace but fewer samples are fed, so drift moves toward positive.
        clock.observe(2.0, 8_000, 16_000);
        let drift = clock.drift_seconds().unwrap();
        assert!((drift + 0.5).abs() < 1e-6, "{drift}");
        // No audio ever → no drift estimate.
        assert!(MeetingSampleClock::new().drift_seconds().is_none());
    }
}

#[cfg(test)]
mod two_pass_tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    fn config() -> RealtimeConfig {
        RealtimeConfig {
            provider: "volcengine".into(),
            api_key: "test-only".into(),
            two_pass: true,
            hotwords: vec!["蓝星".into(), "Mira".into()],
            ..Default::default()
        }
    }

    #[test]
    fn a_nonempty_final_is_invalid_when_the_capture_and_stream_diverge() {
        let result = RealtimeOutcome {
            text: "complete sentence.".into(),
            input_samples: 16000,
            ..Default::default()
        };
        assert!(result.clone().verify_capture(16320).is_err());
        assert!(result.clone().verify_capture(15999).is_err());
        assert_eq!(
            result.verify_capture(16000).unwrap().text,
            "complete sentence."
        );
    }

    #[test]
    fn release_can_use_a_short_pause_without_waiting_for_another_packet() {
        let (sender, rx) = tokio::sync::watch::channel(Snapshot::default());
        let mut pause = Pause::default();
        pause.push(&[0.1; 320], 16000);
        pause.release(16000, "明天", &sender);
        assert!(rx.borrow().text.is_empty());
        pause.push(&[0.0; 3200], 16000);
        pause.submit("明天开会", &sender);
        assert!(rx.borrow().text.is_empty());
        pause.release(16000, "明天开会", &sender);
        assert!(rx.borrow().preview);
        assert_eq!(rx.borrow().text, "明天开会");
        sender.send_replace("明天开会。".into());
        pause.release(16000, "明天开会", &sender);
        assert!(!rx.borrow().preview);
    }

    #[test]
    fn immediate_release_offers_only_a_matching_confirmed_tail() {
        let (tx, rx) = tokio::sync::watch::channel(Snapshot::from("周五开会。"));
        let mut pause = Pause::default();
        pause.push(&[0.1; 320], 16000);
        pause.release(16000, "周三开会。带电脑", &tx);
        assert!(!rx.borrow().released);
        pause.release(16000, "周五开会。带电脑", &tx);
        assert!(rx.borrow().released);
        assert_eq!(rx.borrow().confirmed_bytes, "周五开会。".len());
    }

    #[test]
    fn only_verbatim_confirmations_survive_successive_previews() {
        let (sender, rx) = tokio::sync::watch::channel(Snapshot::from("明天。"));
        for text in ["明天。下", "明天。下午见"] {
            offer_preview(text, &sender, false);
            assert_eq!(rx.borrow().confirmed_bytes, "明天。".len());
        }
        offer_preview("后天。下午见", &sender, false);
        assert_eq!(rx.borrow().confirmed_bytes, 0);
        offer_preview("明天。下午见。", &sender, false);
        assert_eq!(rx.borrow().confirmed_bytes, 0);
    }

    #[test]
    fn one_preview_per_voiced_pause_without_downgrading_a_confirmation() {
        let (sender, rx) = tokio::sync::watch::channel(Snapshot::default());
        let mut pause = Pause::default();
        pause.push(&[0.0; 8000], 16000);
        pause.submit("静音", &sender);
        assert!(rx.borrow().text.is_empty());
        pause.push(&[0.1; 320], 16000);
        pause.push(&[0.0; 7999], 16000);
        pause.submit("明天", &sender);
        assert!(rx.borrow().text.is_empty());
        pause.push(&[0.0], 16000);
        pause.submit("明天开会", &sender);
        assert!(rx.borrow().preview);
        pause.submit("更多文字", &sender);
        assert_eq!(rx.borrow().text, "明天开会");
        sender.send_replace("明天开会。".into());
        pause.push(&[0.1; 320], 16000);
        pause.push(&[0.0; 8000], 16000);
        pause.submit("明天开会", &sender);
        assert!(!rx.borrow().preview);
    }

    #[test]
    fn version_routes_and_hotwords_are_separate() {
        let mut cfg = config();
        let (url, id) = volc_route(&cfg);
        assert!(url.ends_with("/bigmodel_async"));
        assert_eq!(id, "volc.seedasr.sauc.duration");
        let body = volc_payload(&cfg);
        assert_eq!(body["request"]["enable_nonstream"], true);
        let corpus: serde_json::Value =
            serde_json::from_str(body["request"]["corpus"]["context"].as_str().unwrap()).unwrap();
        assert_eq!(corpus["hotwords"][1]["word"], "Mira");
        assert!(body["request"].get("hotwords").is_none());
        cfg.two_pass = false;
        assert!(volc_route(&cfg).0.ends_with("/bigmodel"));
        assert_eq!(volc_route(&cfg).1, "volc.bigasr.sauc.duration");
        assert!(volc_payload(&cfg)["request"]
            .get("enable_nonstream")
            .is_none());
        assert_eq!(volc_payload(&cfg)["request"]["hotwords"][0]["word"], "蓝星");
    }

    fn preview() -> serde_json::Value {
        json!({"result":{"text":"明天开会。先别发","utterances":[
            {"text":"明天开会。","definite":true},
            {"text":"先别发","definite":false}
        ]}})
    }

    #[test]
    fn confirmed_clause_preserves_the_last_complete_sentence_for_reuse() {
        for (text, expected) in [
            ("已经送达。今天，", "已经送达。"),
            ("已经送达。要改吗？日期是", "已经送达。要改吗？"),
            ("温度 23.5，", "温度 23.5，"),
            ("先等等。Next.", "先等等。Next."),
            ("未结束", "未结束"),
        ] {
            let mut prefix = text.to_string();
            keep_complete_sentences(&mut prefix);
            assert_eq!(prefix, expected);
        }
    }

    #[test]
    fn stop_at_first_unstable_sentence_and_reject_outdated_segments() {
        let mut data = preview();
        assert_eq!(confirmed_prefix(&data).as_deref(), Some("明天开会。"));
        data["result"]["utterances"][0]["definite"] = false.into();
        data["result"]["utterances"][1]["definite"] = true.into();
        assert!(confirmed_prefix(&data).is_none());
        data = preview();
        data["result"]["text"] = "后天开会。".into();
        assert!(confirmed_prefix(&data).is_none());
    }

    #[test]
    fn confirmed_boundaries_preserve_spaces_without_crossing_an_edit() {
        let mut data = json!({"result":{"text":"前句  下一句。未定","utterances":[
            {"text":"前句","definite":true},
            {"text":" 下一句。","definite":true},
            {"text":"未定","definite":false}
        ]}});
        assert_eq!(confirmed_prefix(&data).as_deref(), Some("前句  下一句。"));
        data["result"]["text"] = "前句别下一句。未定".into();
        assert!(confirmed_prefix(&data).is_none());
    }

    fn response(payload: serde_json::Value, last: bool) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(payload.to_string().as_bytes()).unwrap();
        let body = encoder.finish().unwrap();
        let mut bytes = vec![0x11, if last { 0x93 } else { 0x91 }, 0x11, 0];
        bytes.extend_from_slice(&(if last { -3i32 } else { 2i32 }).to_be_bytes());
        bytes.extend_from_slice(&(body.len() as u32).to_be_bytes());
        bytes.extend(body);
        bytes
    }

    #[test]
    fn compressed_replies_are_bounded_and_fail_closed() {
        let mut frame = response(preview(), false);
        assert_eq!(decode_server_frame(&frame).unwrap().payload, preview());
        frame[12] = 0;
        assert!(decode_server_frame(&frame).is_err());
        assert!(decode_server_frame(&response(json!("x".repeat(4 * 1024 * 1024)), true)).is_err());
    }

    async fn replay(close_early: bool, preview_on_pause: bool) -> Result<RealtimeOutcome, String> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut cfg = config();
        cfg.base_url = format!(
            "ws://{}/api/v3/sauc/bigmodel_async",
            listener.local_addr().unwrap()
        );
        let (tx, mut rx) = tokio::sync::watch::channel(Snapshot::default());
        cfg.confirmed = Some(tx.clone());
        cfg.preview_on_pause = preview_on_pause;
        let server = tokio::spawn(async move {
            let (conn, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_hdr_async(conn, |r: &Request, res: Response| {
                assert_eq!(r.headers()["X-Api-Resource-Id"], VOLC_V2);
                assert_eq!(r.headers()["X-Api-Key"], "test-only");
                Ok(res)
            })
            .await
            .unwrap();
            let first = ws.next().await.unwrap().unwrap().into_data();
            let init: serde_json::Value = serde_json::from_slice(&first[8..]).unwrap();
            assert_eq!(init["request"]["enable_nonstream"], true);
            for _ in 0..2 {
                ws.send(Message::Binary(response(preview(), false)))
                    .await
                    .unwrap();
            }
            let mut audio = 0;
            loop {
                let frame = ws.next().await.unwrap().unwrap().into_data();
                if frame[1] & FLAG_LAST != 0 {
                    assert_eq!(i32::from_be_bytes(frame[4..8].try_into().unwrap()), -5);
                    assert_eq!(u32::from_be_bytes(frame[8..12].try_into().unwrap()), 26);
                    assert_eq!(frame.len(), 12 + 26);
                    audio += frame.len() - 12;
                    break;
                }
                if audio == 0 {
                    ws.send(Message::Binary(response(preview(), false)))
                        .await
                        .unwrap();
                }
                audio += frame.len() - 12;
            }
            assert_eq!(audio, 2 * 4813, "the queued tail must be sent before EOS");
            ws.send(Message::Binary(response(
                json!({"result":{"text":"明天开会。先别发通知"}}),
                false,
            )))
            .await
            .unwrap();
            if close_early {
                ws.close(None).await.unwrap();
            } else {
                ws.send(Message::Binary(response(
                    json!({"result":{"text":"改到后天开会。"}}),
                    true,
                )))
                .await
                .unwrap();
            }
        });
        let (tap, chunks) = lumen_asr::live_tap();
        let run = spawn_realtime_run(cfg, chunks, None);
        tokio::time::timeout(Duration::from_secs(3), rx.changed())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rx.borrow_and_update().text, "明天开会。");
        tx.send_replace(Snapshot {
            text: "明天开会。先别发".into(),
            preview: true,
            released: false,
            confirmed_bytes: 0,
        });
        tap.send(lumen_asr::LiveChunk {
            sample_rate: 16000,
            samples: vec![0.25; 4813],
        })
        .unwrap();
        drop(tap);
        // The server must see the entire tail and EOS without waiting
        // for the caller to collect the result.
        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(3), run.finish())
            .await
            .unwrap()
            .unwrap();
        assert!(
            rx.borrow().preview,
            "a repeated confirmation displaced the pause draft"
        );
        if !close_early {
            assert_eq!(outcome.as_ref().unwrap().input_samples, 4813);
            let expected = if preview_on_pause {
                "明天开会。先别发通知"
            } else {
                "明天开会。先别发"
            };
            assert_eq!(rx.borrow().text, expected);
        }
        outcome
    }

    #[tokio::test]
    async fn cancel_during_handshake_closes_connection_with_tap_still_live() {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut cfg = config();
        cfg.base_url = format!("ws://{}/", listener.local_addr().unwrap());
        let (tap, chunks) = lumen_asr::live_tap();
        let run = spawn_realtime_run(cfg, chunks, None);
        tokio::time::timeout(Duration::from_secs(3), async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut byte = [0];
            socket.read_exact(&mut byte).await.unwrap();
            drop(run);
            let mut rest = Vec::new();
            socket.read_to_end(&mut rest).await.unwrap();
        })
        .await
        .unwrap();
        drop(tap);
    }

    #[tokio::test]
    async fn two_pass_final_supersedes_repeated_previews() {
        assert_eq!(replay(false, false).await.unwrap().text, "改到后天开会。");
        assert_eq!(replay(false, true).await.unwrap().text, "改到后天开会。");
    }
    #[tokio::test]
    async fn disconnect_never_promotes_a_partial() {
        assert!(replay(true, false).await.is_err());
    }

    #[tokio::test]
    async fn aliyun_qwen_streaming_session_round_trip_against_local_server() {
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (conn, _) = listener.accept().await.unwrap();
            let mut ws =
                tokio_tungstenite::accept_hdr_async(conn, |req: &Request, res: Response| {
                    assert_eq!(req.headers()["Authorization"], "bearer test-key");
                    Ok(res)
                })
                .await
                .unwrap();
            let run_text = match ws.next().await.unwrap().unwrap() {
                Message::Text(text) => text.to_string(),
                other => panic!("expected run-task text frame, got {other:?}"),
            };
            let run: serde_json::Value = serde_json::from_str(&run_text).unwrap();
            assert_eq!(run["header"]["action"], "run-task");
            assert_eq!(run["payload"]["model"], QWEN_DEFAULT_MODEL);
            assert_eq!(run["payload"]["parameters"]["vocabulary"]["Lumen"], 5);
            assert_eq!(run["payload"]["parameters"]["smooth_level"], 2);
            assert_eq!(run["payload"]["parameters"]["heartbeat"], true);
            assert_eq!(
                run["payload"]["parameters"]["intermediate_result_enabled"],
                true
            );
            let task_id = run["header"]["task_id"].as_str().unwrap().to_string();
            ws.send(Message::Text(
                json!({
                    "header": {"event": "task-started", "task_id": task_id},
                    "payload": {}
                })
                .to_string(),
            ))
            .await
            .unwrap();

            let mut audio_bytes = 0usize;
            loop {
                match ws.next().await.unwrap().unwrap() {
                    Message::Binary(bytes) => audio_bytes += bytes.len(),
                    Message::Text(text) => {
                        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                        assert_eq!(value["header"]["action"], "finish-task");
                        assert_eq!(value["header"]["task_id"], task_id);
                        assert_eq!(value["payload"]["input"], json!({}));
                        break;
                    }
                    Message::Close(_) => panic!("closed before finish-task"),
                    _ => {}
                }
            }
            assert!(audio_bytes > 0, "audio frames must precede finish-task");
            let result = |id: i64, text: &str, end: bool| {
                json!({
                    "header": {"event": "result-generated"},
                    "payload": {"output": {"sentence": {
                        "sentence_id": id,
                        "sentence_end": end,
                        "text": text
                    }}}
                })
                .to_string()
            };
            ws.send(Message::Text(result(1, "你好", false)))
                .await
                .unwrap();
            ws.send(Message::Text(result(1, "你好。", true)))
                .await
                .unwrap();
            ws.send(Message::Text(result(2, "世界。", true)))
                .await
                .unwrap();
            ws.send(Message::Text(
                json!({
                    "header": {"event": "task-finished"},
                    "payload": {"output": {}, "usage": {"duration": 1}}
                })
                .to_string(),
            ))
            .await
            .unwrap();
        });

        let (tap, chunks) = lumen_asr::live_tap();
        let cfg = RealtimeConfig {
            provider: "aliyun_qwen".into(),
            api_key: "test-key".into(),
            base_url: format!("ws://{addr}"),
            language: "zh-CN".into(),
            hotwords: vec!["Lumen".into()],
            qwen_smooth_level: 2,
            ..Default::default()
        };
        let run = spawn_realtime_run(cfg, chunks, None);
        tap.send(lumen_asr::LiveChunk {
            sample_rate: 16_000,
            samples: vec![0.25; 1600],
        })
        .unwrap();
        drop(tap);
        let outcome = tokio::time::timeout(Duration::from_secs(3), run.finish())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(outcome.text, "你好。世界。");
        assert_eq!(outcome.input_samples, 1600);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn aliyun_qwen_close_before_task_finished_is_an_error() {
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (conn, _) = listener.accept().await.unwrap();
            let mut ws =
                tokio_tungstenite::accept_hdr_async(conn, |_req: &Request, res: Response| Ok(res))
                    .await
                    .unwrap();
            let run_text = match ws.next().await.unwrap().unwrap() {
                Message::Text(text) => text.to_string(),
                other => panic!("expected run-task text frame, got {other:?}"),
            };
            let run: serde_json::Value = serde_json::from_str(&run_text).unwrap();
            let task_id = run["header"]["task_id"].as_str().unwrap().to_string();
            ws.send(Message::Text(
                json!({
                    "header": {"event": "task-started", "task_id": task_id},
                    "payload": {}
                })
                .to_string(),
            ))
            .await
            .unwrap();
            loop {
                match ws.next().await.unwrap().unwrap() {
                    Message::Binary(_) => {}
                    Message::Text(text) => {
                        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                        assert_eq!(value["header"]["action"], "finish-task");
                        break;
                    }
                    Message::Close(_) => panic!("closed before finish-task"),
                    _ => {}
                }
            }
            ws.send(Message::Text(
                json!({
                    "header": {"event": "result-generated"},
                    "payload": {"output": {"sentence": {
                        "sentence_id": 1,
                        "sentence_end": true,
                        "text": "只有一半。"
                    }}}
                })
                .to_string(),
            ))
            .await
            .unwrap();
            // Close without sending task-finished: the prefix must not count
            // as a completed transcript.
            ws.close(None).await.unwrap();
        });
        let config = RealtimeConfig {
            provider: "aliyun_qwen".into(),
            api_key: "test-key".into(),
            base_url: format!("ws://{addr}"),
            ..Default::default()
        };
        let mut session = RealtimeSession::open(&config).await.expect("open");
        session.send_audio(&[0u8; 320]).await.expect("send");
        let error = session.finish().await.err().expect("must fail");
        assert!(error.contains("task-finished"), "{error}");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn aliyun_qwen_finish_timeout_is_an_error() {
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (conn, _) = listener.accept().await.unwrap();
            let mut ws =
                tokio_tungstenite::accept_hdr_async(conn, |_req: &Request, res: Response| Ok(res))
                    .await
                    .unwrap();
            let run_text = match ws.next().await.unwrap().unwrap() {
                Message::Text(text) => text.to_string(),
                other => panic!("expected run-task text frame, got {other:?}"),
            };
            let run: serde_json::Value = serde_json::from_str(&run_text).unwrap();
            let task_id = run["header"]["task_id"].as_str().unwrap().to_string();
            ws.send(Message::Text(
                json!({
                    "header": {"event": "task-started", "task_id": task_id},
                    "payload": {}
                })
                .to_string(),
            ))
            .await
            .unwrap();
            // Hold the socket open without ever sending task-finished; the
            // client's finish deadline must surface an error and close.
            while let Some(Ok(_)) = ws.next().await {}
        });
        let config = RealtimeConfig {
            provider: "aliyun_qwen".into(),
            api_key: "test-key".into(),
            base_url: format!("ws://{addr}"),
            ..Default::default()
        };
        let session = RealtimeSession::open(&config).await.expect("open");
        let error = session
            .with_finish_timeout(Duration::from_millis(100))
            .finish()
            .await
            .err()
            .expect("must fail");
        assert!(error.contains("timed out"), "{error}");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn aliyun_qwen_task_failed_before_started_surfaces_error() {
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (conn, _) = listener.accept().await.unwrap();
            let mut ws =
                tokio_tungstenite::accept_hdr_async(conn, |_req: &Request, res: Response| Ok(res))
                    .await
                    .unwrap();
            let _ = ws.next().await.unwrap().unwrap();
            ws.send(Message::Text(
                json!({
                    "header": {
                        "event": "task-failed",
                        "error_code": "INVALID_API_KEY",
                        "error_message": "Invalid API-key provided."
                    },
                    "payload": {}
                })
                .to_string(),
            ))
            .await
            .unwrap();
        });
        let cfg = RealtimeConfig {
            provider: "aliyun_qwen".into(),
            api_key: "bad-key".into(),
            base_url: format!("ws://{addr}"),
            ..Default::default()
        };
        let error = RealtimeSession::open(&cfg).await.err().expect("must fail");
        assert!(error.contains("INVALID_API_KEY"), "{error}");
        assert!(error.contains("Invalid API-key provided."), "{error}");
        server.await.unwrap();
    }
}
