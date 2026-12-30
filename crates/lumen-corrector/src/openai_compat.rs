//! OpenAI-compatible chat completions corrector (Ollama, LM Studio, cloud, …).

use crate::{CorrectRequest, CorrectResult, Corrector, CorrectorError, DictionaryContext};
use async_trait::async_trait;
use lumen_core::CorrectorEngineId;
use lumen_prompts::{
    build_system_prompt, corrector_user_message_with_context, format_dictionary_block, CleanupLevel,
};
use once_cell::sync::Lazy;
use regex::Regex;
use reqwest::Client;
use serde::Deserialize;
use serde_json::json;
use std::time::Duration;

/// Floor of the output-token budget: enough for any short dictation.
const MIN_OUTPUT_TOKENS: u32 = 1024;
/// Ceiling of the derived budget; an explicit `CorrectRequest::max_tokens` is
/// not capped by it.
const MAX_OUTPUT_TOKENS: u32 = 8192;
/// Tokens allowed per input character. A CJK character costs about one to two
/// tokens on common tokenizers, so two per character covers cleanup (output
/// close to input length) and translation with headroom.
const OUTPUT_TOKENS_PER_INPUT_CHAR: u32 = 2;
/// Fixed headroom on top of the per-character estimate (punctuation, line
/// breaks, residual thinking tags the provider could not suppress).
const OUTPUT_TOKEN_HEADROOM: u32 = 256;
/// Context window requested from Ollama for short requests.
const OLLAMA_MIN_CTX: u32 = 4096;
/// Upper bound on the Ollama context window we request.
const OLLAMA_MAX_CTX: u32 = 32768;

/// Output-token budget for an input transcript when the caller sets none:
/// `chars * 2 + 256`, clamped to `[1024, 8192]`.
pub fn output_token_budget(input: &str) -> u32 {
    let chars = u32::try_from(input.chars().count()).unwrap_or(u32::MAX);
    chars
        .saturating_mul(OUTPUT_TOKENS_PER_INPUT_CHAR)
        .saturating_add(OUTPUT_TOKEN_HEADROOM)
        .clamp(MIN_OUTPUT_TOKENS, MAX_OUTPUT_TOKENS)
}

/// Tokens charged per message for role markers and chat-template framing.
const PROMPT_TOKENS_PER_MESSAGE: u32 = 8;
/// Slack added to the Ollama window on top of prompt + output estimates.
const OLLAMA_CTX_MARGIN: u32 = 256;
/// The Ollama window is rounded up to a multiple of this.
const OLLAMA_CTX_GRANULARITY: u32 = 1024;

/// Upper-bound token estimate for prompt text. CJK and other wide characters
/// cost at most about two tokens each on common tokenizers; ASCII and other
/// narrow text averages three or more characters per token, so it is charged
/// one token per three characters, rounded up.
fn estimate_prompt_tokens(text: &str) -> u32 {
    let (wide, narrow) = text.chars().fold((0u64, 0u64), |(wide, narrow), c| {
        if is_wide_char(c) {
            (wide + 1, narrow)
        } else {
            (wide, narrow + 1)
        }
    });
    u32::try_from(wide * 2 + narrow.div_ceil(3)).unwrap_or(u32::MAX)
}

/// CJK ideographs, kana, hangul, CJK punctuation and fullwidth forms.
fn is_wide_char(c: char) -> bool {
    matches!(
        c as u32,
        0x1100..=0x11FF
            | 0x2E80..=0x9FFF
            | 0xA960..=0xA97F
            | 0xAC00..=0xD7FF
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE4F
            | 0xFF00..=0xFFEF
            | 0x20000..=0x3FFFF
    )
}

/// Ollama `num_ctx` that holds every prompt message plus `max_tokens` of
/// output. Ollama keeps only the tail of a prompt that overflows `num_ctx`, so
/// an undersized window silently drops the head of the system prompt.
fn ollama_num_ctx(messages: &[&str], max_tokens: u32) -> u32 {
    let prompt = messages.iter().fold(0u32, |total, message| {
        total
            .saturating_add(estimate_prompt_tokens(message))
            .saturating_add(PROMPT_TOKENS_PER_MESSAGE)
    });
    let needed = prompt
        .saturating_add(max_tokens)
        .saturating_add(OLLAMA_CTX_MARGIN);
    if needed > OLLAMA_MAX_CTX {
        tracing::warn!(
            prompt_tokens = prompt,
            max_tokens,
            needed,
            cap = OLLAMA_MAX_CTX,
            "ollama context estimate exceeds the cap; the prompt head may be dropped"
        );
    }
    needed
        .div_ceil(OLLAMA_CTX_GRANULARITY)
        .saturating_mul(OLLAMA_CTX_GRANULARITY)
        .clamp(OLLAMA_MIN_CTX, OLLAMA_MAX_CTX)
}

/// Strip common model thinking wrappers (+ unclosed Qwen-style think blocks).
static THINKING_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?s)<think>.*?</think>|<thought>.*?</thought>|<thinking>.*?</thinking>|</?think_[a-zA-Z0-9_]+>|💭.*?\n|<think>.*",
    )
    .expect("thinking regex")
});

#[derive(Debug, Clone)]
pub struct OpenAiCompatConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub engine_id: CorrectorEngineId,
    pub timeout: Duration,
}

impl OpenAiCompatConfig {
    pub fn ollama(model: impl Into<String>) -> Self {
        Self {
            base_url: "http://127.0.0.1:11434/v1".into(),
            api_key: String::new(),
            model: model.into(),
            engine_id: CorrectorEngineId::Ollama,
            timeout: Duration::from_secs(60),
        }
    }
}

pub struct OpenAiCompatCorrector {
    client: Client,
    config: OpenAiCompatConfig,
    previous: Option<(String, String)>,
    realtime: bool,
}

impl OpenAiCompatCorrector {
    pub fn new(config: OpenAiCompatConfig) -> Result<Self, CorrectorError> {
        let client = Client::builder()
            .timeout(config.timeout)
            .build()
            .map_err(|e| CorrectorError::Http(e.to_string()))?;
        Ok(Self {
            client,
            config,
            previous: None,
            realtime: false,
        })
    }

    /// Share the transport across dictation turns. Auth, input, history and
    /// timeouts belong to the individual request, never to the pooled client.
    pub fn for_dictation(
        config: OpenAiCompatConfig,
        previous: Option<(&str, &str)>,
    ) -> Result<Self, CorrectorError> {
        static POOL: std::sync::OnceLock<Client> = std::sync::OnceLock::new();
        let client = if let Some(client) = POOL.get() {
            client.clone()
        } else {
            let client = Client::builder()
                .build()
                .map_err(|e| CorrectorError::Http(e.to_string()))?;
            POOL.get_or_init(|| client).clone()
        };
        Ok(Self {
            client,
            config,
            previous: previous.map(|(raw, output)| (raw.to_owned(), output.to_owned())),
            realtime: true,
        })
    }

    /// POST one chat-completions payload; timeouts stay `Timeout` and
    /// transport failures carry their message.
    async fn post_json(
        &self,
        url: &str,
        payload: serde_json::Value,
    ) -> Result<reqwest::Response, CorrectorError> {
        let mut builder = self
            .client
            .post(url)
            .timeout(self.config.timeout)
            .json(&payload);
        if !self.config.api_key.is_empty() {
            builder = builder.bearer_auth(&self.config.api_key);
        }
        builder.send().await.map_err(|error| {
            if error.is_timeout() {
                CorrectorError::Timeout
            } else {
                CorrectorError::Http(error.to_string())
            }
        })
    }
}

#[derive(Debug, Deserialize)]
struct ChatCompletionResponse {
    choices: Vec<Choice>,
    usage: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct Choice {
    message: Message,
    /// `"stop"` on a complete answer, `"length"` when the provider hit the
    /// output-token limit. Missing on some gateways; treated as complete.
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Message {
    content: Option<String>,
}

#[async_trait]
impl Corrector for OpenAiCompatCorrector {
    fn id(&self) -> CorrectorEngineId {
        self.config.engine_id.clone()
    }

    async fn correct(&self, req: CorrectRequest) -> Result<CorrectResult, CorrectorError> {
        let dict_block = dict_block_opt(&req.dictionary);
        let user = corrector_user_message_with_context(
            &req.text,
            dict_block.as_deref(),
            req.context_json.as_deref(),
        );
        let system = if req.system_prompt.trim().is_empty() {
            build_system_prompt(CleanupLevel::Medium)
        } else {
            req.system_prompt.clone()
        };
        let temperature = if req.temperature > 0.0 {
            req.temperature
        } else {
            0.3
        };

        let base = self.config.base_url.trim_end_matches('/');
        let url = format!("{base}/chat/completions");

        // Size the output budget from the transcript so long dictation is not
        // cut off; long-form callers (minutes) set `req.max_tokens` explicitly.
        let max_tokens = req
            .max_tokens
            .unwrap_or_else(|| output_token_budget(&req.text));
        let mut messages = vec![json!({ "role": "system", "content": system })];
        if let Some((source, revision)) = &self.previous {
            messages.push(json!({ "role": "user", "content": source }));
            messages.push(json!({ "role": "assistant", "content": revision }));
        }
        messages.push(json!({ "role": "user", "content": user }));
        let mut body = json!({ "model": self.config.model, "messages": messages });
        // GPT-5+, GPT-6, and the o-series reject `max_tokens` and any
        // temperature other than the default. Older compatible APIs still
        // require `max_tokens` plus an explicit temperature.
        if rejects_legacy_sampling(&self.config) {
            body["max_completion_tokens"] = json!(max_tokens);
        } else {
            body["temperature"] = json!(temperature.clamp(0.01, 1.0));
            body["max_tokens"] = json!(max_tokens);
        }

        let mut suppression = inject_no_thinking_params(&self.config, &mut body, max_tokens);
        if self.realtime && self.config.model == "gpt-6-luna" {
            body["reasoning_effort"] = json!("none");
            suppression.push("reasoning_effort");
        }
        // Pre-injection copy: the retry body when a provider rejects the
        // suppression params.
        let plain_body = if suppression.is_empty() {
            None
        } else {
            let mut plain = body.clone();
            for key in &suppression {
                plain.as_object_mut().unwrap().remove(*key);
            }
            Some(plain)
        };

        let sent = body.clone();
        let mut started = crate::meter::sent();
        let mut resp = self.post_json(&url, body).await?;

        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let error_body = resp.text().await.unwrap_or_default();
            tracing::warn!(
                status,
                model = %self.config.model,
                body = %error_body.chars().take(300).collect::<String>(),
                "corrector request rejected"
            );
            // One retry, only when the 400 names a parameter we can drop:
            // thinking suppression (MiniMax M3.1) or legacy sampling
            // (`max_tokens` / non-default `temperature`, as on GPT-6 Luna).
            let retry_body = if status == 400 {
                let mut retry = plain_body.unwrap_or_else(|| sent.clone());
                if let Some(adapted) = adapt_legacy_sampling_rejection(&retry, &error_body) {
                    retry = adapted;
                }
                (retry != sent).then_some(retry)
            } else {
                None
            };
            if let Some(retry_body) = retry_body {
                started = crate::meter::sent();
                resp = self.post_json(&url, retry_body).await?;
                if resp.status().is_success() {
                    tracing::info!(
                        model = %self.config.model,
                        "corrector succeeded after dropping rejected request parameters"
                    );
                } else {
                    let retry_status = resp.status().as_u16();
                    let retry_body = resp.text().await.unwrap_or_default();
                    tracing::warn!(
                        status = retry_status,
                        model = %self.config.model,
                        body = %retry_body.chars().take(300).collect::<String>(),
                        "corrector retry after a rejected request also failed"
                    );
                    return Err(CorrectorError::ProviderRejected(retry_status));
                }
            } else {
                return Err(CorrectorError::ProviderRejected(status));
            }
        }

        crate::meter::headers(started);
        let parsed: ChatCompletionResponse = resp
            .json()
            .await
            .map_err(|_| CorrectorError::MalformedResponse)?;

        let choice = parsed.choices.first();
        crate::meter::received(
            started,
            choice
                .and_then(|c| c.message.content.as_deref())
                .is_some_and(|s| !s.trim().is_empty()),
            parsed.usage.as_ref(),
        );
        // A length stop means the answer is only a prefix; inserting it would
        // drop the end of what the user said.
        if choice.and_then(|c| c.finish_reason.as_deref()) == Some("length") {
            return Err(CorrectorError::OutputTruncated);
        }

        let text = choice
            .and_then(|c| c.message.content.clone())
            .map(|s| strip_fences(&s))
            .map(|s| strip_thinking_tags(&s))
            .filter(|s| !s.is_empty())
            .ok_or(CorrectorError::EmptyOutput)?;

        Ok(CorrectResult {
            text,
            engine: self.id(),
            model_applied: true,
            fallback_reason: None,
            discarded_text: None,
        })
    }
}

/// GPT-5+, GPT-6, and o-series chat models. Local Ollama keeps `max_tokens`
/// even when the pulled model uses one of these names.
fn rejects_legacy_sampling(cfg: &OpenAiCompatConfig) -> bool {
    !is_local_ollama(cfg) && openai_sampling_model(&cfg.model)
}

/// Model id stem, without an OpenRouter-style org prefix or an Ollama tag.
fn model_stem(model: &str) -> &str {
    let tail = model.trim().rsplit('/').next().unwrap_or(model).trim();
    match tail.rsplit_once(':') {
        Some((name, tag)) if !name.is_empty() && !tag.is_empty() => name,
        _ => tail,
    }
}

fn openai_sampling_model(model: &str) -> bool {
    let stem = model_stem(model).to_ascii_lowercase();
    stem.starts_with("gpt-5") || stem.starts_with("gpt-6") || is_o_series(&stem)
}

/// `o1`, `o3-mini`, `o4`. Names that merely start with "o" (`olmo`, `orca`) do not match.
fn is_o_series(stem: &str) -> bool {
    let Some(rest) = stem.strip_prefix('o') else {
        return false;
    };
    let version = rest.split(['-', '.']).next().unwrap_or("");
    !version.is_empty() && version.chars().all(|c| c.is_ascii_digit())
}

/// Rewrite one rejected body when the provider names `max_tokens` or `temperature`.
/// A `max_tokens` rejection also drops temperature: those models only allow the default.
fn adapt_legacy_sampling_rejection(
    body: &serde_json::Value,
    error_body: &str,
) -> Option<serde_json::Value> {
    let lower = error_body.to_ascii_lowercase();
    let rejects_max_tokens = body.get("max_tokens").is_some()
        && lower.contains("max_tokens")
        && (lower.contains("not supported")
            || lower.contains("unsupported")
            || lower.contains("max_completion_tokens"));
    let rejects_temperature = body.get("temperature").is_some()
        && lower.contains("temperature")
        && (lower.contains("not support")
            || lower.contains("unsupported")
            || lower.contains("only the default"));
    if !rejects_max_tokens && !rejects_temperature {
        return None;
    }
    let mut next = body.clone();
    let obj = next.as_object_mut()?;
    if rejects_max_tokens {
        if let Some(limit) = obj.remove("max_tokens") {
            obj.insert("max_completion_tokens".to_string(), limit);
        }
        obj.remove("temperature");
    } else if rejects_temperature {
        obj.remove("temperature");
    }
    Some(next)
}

/// Local Ollama (any model): disable thinking chain for speed.
fn is_local_ollama(cfg: &OpenAiCompatConfig) -> bool {
    if matches!(cfg.engine_id, CorrectorEngineId::Ollama) {
        return true;
    }
    let u = cfg.base_url.to_ascii_lowercase();
    u.contains("127.0.0.1:11434") || u.contains("localhost:11434") || u.contains("0.0.0.0:11434")
}

/// Request-side: turn off thinking for providers that support it.
///
/// Dictation / short translate should not pay CoT cost:
/// - Ollama: `think: false`
/// - Qwen/DashScope: `enable_thinking` + `think`
/// - DeepSeek reasoner: `thinking: {type:disabled}`
/// - Gemini: thinkingBudget 0 / thinkingConfig
/// - MiniMax-M3 (OpenAI path): `thinking: {type:disabled}` — works (dictation default)
/// - MiniMax-M2.x / `*-highspeed`: cannot fully disable CoT; prefer M3 for cleanup
/// Inject provider-specific "don't think, answer directly" parameters.
/// Returns the top-level keys it injected (`thinking`/`enable_thinking`/`think`),
/// so a request rejected with 400 can be retried once without them — newer
/// adaptive-thinking models (e.g. MiniMax M3.1, API error 2013: "requires
/// adaptive thinking; thinking.type=disabled is not allowed") forbid the
/// suppression outright.
fn inject_no_thinking_params(
    cfg: &OpenAiCompatConfig,
    body: &mut serde_json::Value,
    max_tokens: u32,
) -> Vec<&'static str> {
    let url = cfg.base_url.to_ascii_lowercase();
    let model = cfg.model.to_ascii_lowercase();
    let mut injected: Vec<&'static str> = Vec::new();

    if is_local_ollama(cfg) {
        body["think"] = json!(false);
        // Ollama applies `options.num_predict` over the OpenAI `max_tokens`, so
        // both carry the same budget. `num_ctx` must also hold the prompt.
        let messages: Vec<&str> = body["messages"]
            .as_array()
            .map(|messages| {
                messages
                    .iter()
                    .filter_map(|message| message["content"].as_str())
                    .collect()
            })
            .unwrap_or_default();
        let num_ctx = ollama_num_ctx(&messages, max_tokens);
        body["options"] = json!({
            "num_ctx": num_ctx,
            "num_predict": max_tokens,
        });
        // Ollama would emit thinking output without the flag; no retry.
        return injected;
    }

    // DashScope / Qwen3 compatible mode.
    if url.contains("dashscope") || model.contains("qwen3") || model.starts_with("qwen") {
        body["enable_thinking"] = json!(false);
        body["think"] = json!(false);
        injected.extend(["enable_thinking", "think"]);
    }

    // DeepSeek reasoner / thinking models.
    if model.contains("reasoner") || model.contains("r1") || model.contains("thinking") {
        body["thinking"] = json!({ "type": "disabled" });
        injected.push("thinking");
    }

    // MiniMax (OpenAI-compatible Chat Completions).
    // M3: on this path omit ⇒ thinking ON — must send disabled explicitly.
    // M2.x: official docs say thinking cannot be fully disabled (param ignored);
    // we still send disabled for forward-compat + strip residual tags.
    // M3.1+ adaptive-thinking models reject the flag with 400; the caller
    // retries without it (see `correct`).
    let is_minimax = url.contains("minimax") || model.contains("minimax");
    if is_minimax {
        body["thinking"] = json!({ "type": "disabled" });
        // Prefer split fields so answer stays in `content` when gateway supports it.
        body["reasoning_split"] = json!(true);
        // Cap the reasoning budget: dictation correction needs a quick pass,
        // not deep thought (measured 2026-11: ~1.5 s stable at low vs
        // 1.8–12 s with full adaptive). Older models ignore the param; it is
        // NOT a suppression key, so the 400-retry keeps it.
        body["reasoning_effort"] = json!("low");
        injected.push("thinking");
    }

    // Gemini OpenAI-compat: some builds honor thinkingBudget 0.
    if url.contains("generativelanguage") || model.contains("gemini") {
        body["extra_body"] = json!({
            "google": {
                "thinking_config": { "thinking_budget": 0 }
            }
        });
    }

    // OpenRouter-style reasoning disable.
    if url.contains("openrouter") {
        body["reasoning"] = json!({ "effort": "none", "exclude": true });
    }

    injected.sort_unstable();
    injected.dedup();
    injected
}

/// Response-side strip of thinking tags. Always run for dictation safety.
pub fn strip_thinking_tags(text: &str) -> String {
    let cleaned = THINKING_RE.replace_all(text, "");
    // Fallback: if still starts with residual open tag without close.
    let cleaned = cleaned.trim();
    if let Some(idx) = cleaned.rfind("</think>") {
        return cleaned[idx + "</think>".len()..].trim().to_string();
    }
    cleaned.to_string()
}

fn dict_block_opt(d: &DictionaryContext) -> Option<String> {
    if d.terms.is_empty() && d.replacements.is_empty() {
        None
    } else {
        Some(format_dictionary_block(&d.terms, &d.replacements))
    }
}

fn strip_fences(s: &str) -> String {
    let t = s.trim();
    if let Some(rest) = t.strip_prefix("```") {
        let rest = rest
            .strip_prefix("text")
            .or_else(|| rest.strip_prefix("markdown"))
            .unwrap_or(rest);
        let rest = rest.trim_start_matches('\n');
        if let Some(idx) = rest.rfind("```") {
            return rest[..idx].trim().to_string();
        }
    }
    t.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_qwen_think_block() {
        let raw = r#"<think>
The user said something.
I should only output clean text.
</think>

Hello world."#;
        let out = strip_thinking_tags(raw);
        assert_eq!(out, "Hello world.");
        assert!(!out.contains("think"));
    }

    #[test]
    fn minimax_injection_reports_the_suppression_keys_for_retry() {
        let mut body = json!({ "model": "MiniMax-M3.1-Flash", "messages": [] });
        let cfg = OpenAiCompatConfig {
            base_url: "https://api.minimaxi.com/v1".into(),
            api_key: String::new(),
            model: "MiniMax-M3.1-Flash".into(),
            engine_id: CorrectorEngineId::OpenAiCompatible,
            timeout: Duration::from_secs(5),
        };
        let injected = inject_no_thinking_params(&cfg, &mut body, 256);
        assert_eq!(injected, vec!["thinking"]);
        assert_eq!(body["thinking"]["type"], "disabled");
        assert_eq!(body["reasoning_split"], json!(true));
        assert_eq!(body["reasoning_effort"], json!("low"));

        // A plain OpenAI-compatible endpoint injects nothing.
        let mut plain = json!({ "model": "x", "messages": [] });
        let plain_cfg = OpenAiCompatConfig {
            base_url: "https://api.example.com/v1".into(),
            api_key: String::new(),
            model: "gpt-x".into(),
            engine_id: CorrectorEngineId::OpenAiCompatible,
            timeout: Duration::from_secs(5),
        };
        assert!(inject_no_thinking_params(&plain_cfg, &mut plain, 256).is_empty());
    }

    #[test]
    fn sampling_mode_matches_openai_reasoning_ids_only() {
        assert!(openai_sampling_model("gpt-6-luna"));
        assert!(openai_sampling_model("OpenAI/gpt-6-sol"));
        assert!(openai_sampling_model("gpt-5.4"));
        assert!(openai_sampling_model("o3-mini"));
        assert!(openai_sampling_model("o1"));
        assert!(!openai_sampling_model("gpt-4o"));
        assert!(!openai_sampling_model("gpt-4.1"));
        assert!(!openai_sampling_model("gpt-4o-mini"));
        assert!(!openai_sampling_model("qwen3.5:9b"));
        assert!(!openai_sampling_model("MiniMax-M3.1-Flash"));
        assert!(!rejects_legacy_sampling(&OpenAiCompatConfig::ollama(
            "gpt-6-luna"
        )));
    }

    #[test]
    fn sampling_rejection_rewrites_the_body_the_provider_named() {
        let body = json!({ "model": "custom", "temperature": 0.3, "max_tokens": 1024 });
        let max_tokens = "Unsupported parameter: 'max_tokens' is not supported with this model. Use 'max_completion_tokens' instead.";
        let next = adapt_legacy_sampling_rejection(&body, max_tokens).unwrap();
        assert!(next.get("max_tokens").is_none());
        assert!(next.get("temperature").is_none());
        assert_eq!(next["max_completion_tokens"], 1024);

        let temperature = "Unsupported value: 'temperature' does not support 0.3 with this model. Only the default (1) value is supported.";
        let next = adapt_legacy_sampling_rejection(&body, temperature).unwrap();
        assert!(next.get("temperature").is_none());
        assert_eq!(next["max_tokens"], 1024);

        assert!(
            adapt_legacy_sampling_rejection(&body, "thinking.type=disabled is not allowed")
                .is_none()
        );
    }

    #[tokio::test]
    async fn thinking_suppression_rejection_retries_once_without_it() {
        // First response mirrors MiniMax M3.1's adaptive-thinking rejection
        // (400, error 2013); the retry without the suppression succeeds.
        let (base, server) = serve_sequence(vec![
            (
                400,
                r#"{"type":"error","error":{"message":"invalid params, model requires adaptive thinking; thinking.type=\"disabled\" is not allowed (2013)"}}"#,
            ),
            (
                200,
                r#"{"choices":[{"message":{"content":"fixed text"},"finish_reason":"stop"}]}"#,
            ),
        ]);
        let corrector = OpenAiCompatCorrector::new(OpenAiCompatConfig {
            base_url: base,
            api_key: String::new(),
            model: "MiniMax-M3.1-Flash".into(),
            engine_id: CorrectorEngineId::OpenAiCompatible,
            timeout: Duration::from_secs(5),
        })
        .unwrap();

        let result = corrector
            .correct(request("fix me", Some(64)))
            .await
            .unwrap();
        let requests = server.join().unwrap();
        assert_eq!(result.text, "fixed text");
        assert!(result.model_applied);

        let first = request_json(&requests[0]);
        let second = request_json(&requests[1]);
        assert_eq!(first["thinking"]["type"], "disabled");
        assert!(
            second.get("thinking").is_none(),
            "retry drops the suppression"
        );
        assert_eq!(second["reasoning_split"], json!(true));
        // The low reasoning budget survives the retry — that is the point.
        assert_eq!(second["reasoning_effort"], json!("low"));
    }

    #[tokio::test]
    async fn thinking_suppression_retry_failure_reports_the_retry_status() {
        let (base, server) = serve_sequence(vec![
            (400, r#"{"error":"requires adaptive thinking"}"#),
            (400, r#"{"error":"still bad"}"#),
        ]);
        let corrector = OpenAiCompatCorrector::new(OpenAiCompatConfig {
            base_url: base,
            api_key: String::new(),
            model: "MiniMax-M3.1-Flash".into(),
            engine_id: CorrectorEngineId::OpenAiCompatible,
            timeout: Duration::from_secs(5),
        })
        .unwrap();

        let err = corrector
            .correct(request("fix me", Some(64)))
            .await
            .unwrap_err();
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(matches!(err, CorrectorError::ProviderRejected(400)));
    }

    #[tokio::test]
    async fn gpt6_luna_omits_legacy_sampling_on_the_first_request() {
        let (base, server) = serve_once(
            r#"{"choices":[{"message":{"content":"Let's test it."},"finish_reason":"stop"}]}"#,
        );
        let result = corrector_with(base, "gpt-6-luna")
            .correct(request("测试一下", None))
            .await
            .unwrap();
        let body = request_json(&server.join().unwrap());

        assert_eq!(result.text, "Let's test it.");
        assert_eq!(body["model"], "gpt-6-luna");
        assert!(body.get("reasoning_effort").is_none());
        assert!(body.get("max_tokens").is_none());
        assert!(body.get("temperature").is_none());
        assert_eq!(
            body["max_completion_tokens"],
            output_token_budget("测试一下")
        );
    }

    #[tokio::test]
    async fn realtime_luna_carries_only_the_supplied_turn_and_skips_reasoning() {
        let (base, server) =
            serve_once(r#"{"choices":[{"message":{"content":"Next."},"finish_reason":"stop"}]}"#);
        let cfg = corrector_with(base, "gpt-6-luna").config;
        let model = OpenAiCompatCorrector::for_dictation(cfg, Some(("first", "First."))).unwrap();
        model.correct(request("Next.", None)).await.unwrap();
        let body = request_json(&server.join().unwrap());
        assert_eq!(body["reasoning_effort"], "none");
        assert_eq!(body["messages"][1]["content"], "first");
        assert_eq!(body["messages"][2]["content"], "First.");
        assert_eq!(body["messages"][3]["content"], "Next.");
    }

    #[tokio::test]
    async fn legacy_chat_model_still_sends_max_tokens_and_temperature() {
        let (base, server) =
            serve_once(r#"{"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]}"#);
        corrector_with(base, "gpt-4o")
            .correct(request("hello", Some(64)))
            .await
            .unwrap();
        let body = request_json(&server.join().unwrap());

        assert_eq!(body["max_tokens"], 64);
        let temperature = body["temperature"].as_f64().unwrap();
        assert!(
            (temperature - 0.3).abs() < 1e-6,
            "temperature {temperature}"
        );
        assert!(body.get("max_completion_tokens").is_none());
    }

    #[tokio::test]
    async fn unsupported_max_tokens_retries_once_without_legacy_sampling() {
        // An unrecognized model id still hits the live rejection. The mock
        // records both bodies so a 200-only fake server cannot hide this.
        let (base, server) = serve_sequence(vec![
            (
                400,
                r#"{"error":{"message":"Unsupported parameter: 'max_tokens' is not supported with this model. Use 'max_completion_tokens' instead.","param":"max_tokens","code":"unsupported_parameter"}}"#,
            ),
            (
                200,
                r#"{"choices":[{"message":{"content":"Let's test it."},"finish_reason":"stop"}]}"#,
            ),
        ]);
        let result = corrector_with(base, "custom-gateway-model")
            .correct(request("测试一下", Some(128)))
            .await
            .unwrap();
        let requests = server.join().unwrap();

        assert_eq!(result.text, "Let's test it.");
        assert_eq!(requests.len(), 2);
        let first = request_json(&requests[0]);
        let second = request_json(&requests[1]);
        assert_eq!(first["max_tokens"], 128);
        assert!((first["temperature"].as_f64().unwrap() - 0.3).abs() < 1e-6);
        assert!(second.get("max_tokens").is_none());
        assert!(second.get("temperature").is_none());
        assert_eq!(second["max_completion_tokens"], 128);
    }

    #[tokio::test]
    async fn unrelated_client_error_is_not_retried() {
        let (base, server) =
            serve_sequence(vec![(400, r#"{"error":{"message":"invalid prompt"}}"#)]);
        let err = corrector_with(base, "gpt-4o")
            .correct(request("hello", Some(32)))
            .await
            .unwrap_err();
        let requests = server.join().unwrap();

        assert_eq!(requests.len(), 1);
        assert!(matches!(err, CorrectorError::ProviderRejected(400)));
    }

    #[test]
    fn strips_thinking_xml() {
        let raw = "<thinking>plan</thinking>final";
        assert_eq!(strip_thinking_tags(raw), "final");
    }

    #[test]
    fn output_budget_scales_with_input_and_is_clamped() {
        assert_eq!(output_token_budget(""), MIN_OUTPUT_TOKENS);
        assert_eq!(output_token_budget(&"字".repeat(100)), MIN_OUTPUT_TOKENS);
        assert_eq!(output_token_budget(&"字".repeat(1000)), 2256);
        assert_eq!(output_token_budget(&"字".repeat(10_000)), MAX_OUTPUT_TOKENS);
    }

    #[test]
    fn prompt_estimate_charges_wide_chars_more_than_ascii() {
        assert_eq!(estimate_prompt_tokens(""), 0);
        assert_eq!(estimate_prompt_tokens("字字字"), 6);
        assert_eq!(estimate_prompt_tokens("かなカナ한글"), 12);
        assert_eq!(estimate_prompt_tokens("，。"), 4);
        assert_eq!(estimate_prompt_tokens("abcdefg"), 3);
        assert_eq!(estimate_prompt_tokens("ab字"), 3);
    }

    #[test]
    fn ollama_window_covers_prompt_and_output() {
        // Short prompt: floor.
        assert_eq!(ollama_num_ctx(&["system", "hello"], 1024), OLLAMA_MIN_CTX);
        // 6000 CJK chars of prompt (12000) + 8 + 4096 output + 256 margin
        // = 16360, rounded up to 16384.
        let prompt = "字".repeat(6000);
        assert_eq!(ollama_num_ctx(&[&prompt], 4096), 16384);
        // Output alone no longer decides the window.
        assert!(ollama_num_ctx(&[&prompt], 1024) > 2 * 1024);
        // Over the cap: clamped.
        let huge = "字".repeat(40_000);
        assert_eq!(ollama_num_ctx(&[&huge], 8192), OLLAMA_MAX_CTX);
        assert_eq!(ollama_num_ctx(&[], u32::MAX), OLLAMA_MAX_CTX);
    }

    /// Serves one canned chat-completions response on loopback and returns
    /// the base URL plus a handle yielding the raw request it received.
    fn serve_once(body: &'static str) -> (String, std::thread::JoinHandle<String>) {
        let (base, handle) = serve_sequence(vec![(200, body)]);
        let joined = std::thread::spawn(move || handle.join().unwrap().remove(0));
        (base, joined)
    }

    /// Serves one canned response per connection, in order, and yields every
    /// raw request received — for retry-path tests.
    fn serve_sequence(
        responses: Vec<(u16, &'static str)>,
    ) -> (String, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                let mut buf = [0u8; 8192];
                loop {
                    let n = stream.read(&mut buf).unwrap();
                    request.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&request);
                    if let Some(head_end) = text.find("\r\n\r\n") {
                        let length = text[..head_end]
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())?
                            })
                            .unwrap_or(0);
                        if request.len() >= head_end + 4 + length {
                            break;
                        }
                    }
                    if n == 0 {
                        break;
                    }
                }
                let reason = if status == 200 { "OK" } else { "Bad Request" };
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(response.as_bytes()).unwrap();
                requests.push(String::from_utf8_lossy(&request).into_owned());
            }
            requests
        });
        (base, handle)
    }

    fn corrector_for(base_url: String, engine_id: CorrectorEngineId) -> OpenAiCompatCorrector {
        OpenAiCompatCorrector::new(OpenAiCompatConfig {
            base_url,
            api_key: String::new(),
            model: "test-model".into(),
            engine_id,
            timeout: Duration::from_secs(5),
        })
        .unwrap()
    }

    fn corrector_with(base_url: String, model: &str) -> OpenAiCompatCorrector {
        OpenAiCompatCorrector::new(OpenAiCompatConfig {
            base_url,
            api_key: String::new(),
            model: model.into(),
            engine_id: CorrectorEngineId::OpenAiCompatible,
            timeout: Duration::from_secs(5),
        })
        .unwrap()
    }

    fn request(text: &str, max_tokens: Option<u32>) -> CorrectRequest {
        CorrectRequest {
            text: text.into(),
            dictionary: DictionaryContext::default(),
            context_json: None,
            system_prompt: String::new(),
            temperature: 0.3,
            max_tokens,
        }
    }

    fn request_json(raw: &str) -> serde_json::Value {
        let body = raw.split_once("\r\n\r\n").unwrap().1;
        serde_json::from_str(body).unwrap()
    }

    #[tokio::test]
    async fn length_finish_reason_is_reported_as_truncation() {
        let (base, server) = serve_once(
            r#"{"choices":[{"message":{"content":"half of the"},"finish_reason":"length"}]}"#,
        );
        let corrector = corrector_for(base, CorrectorEngineId::OpenAiCompatible);

        let err = corrector
            .correct(request("half of the sentence", None))
            .await
            .unwrap_err();
        server.join().unwrap();

        assert!(matches!(err, CorrectorError::OutputTruncated));
        assert_eq!(
            err.fallback_reason(),
            crate::CorrectorFallbackReason::OutputTruncated
        );
    }

    #[tokio::test]
    async fn completion_usage_is_metered_without_changing_the_request() {
        let (base, server) = serve_once(
            r#"{"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":23,"completion_tokens":7}}"#,
        );
        let corrector = corrector_for(base, CorrectorEngineId::OpenAiCompatible);
        let meter = crate::meter::Meter::default();
        meter
            .scope(corrector.correct(request("ok", None)))
            .await
            .unwrap();
        server.join().unwrap();
        let stats = meter.snapshot();
        assert_eq!(
            (
                stats.requests,
                stats.responses,
                stats.input_tokens,
                stats.output_tokens
            ),
            (1, 1, Some(23), Some(7))
        );
        assert!(stats.first_text_ms.is_some() && stats.first_headers_ms <= stats.first_text_ms);
    }

    #[tokio::test]
    async fn stop_finish_reason_returns_text() {
        let (base, server) = serve_once(
            r#"{"choices":[{"message":{"content":"Hello world."},"finish_reason":"stop"}]}"#,
        );
        let corrector = corrector_for(base, CorrectorEngineId::OpenAiCompatible);

        let result = corrector
            .correct(request("hello world", None))
            .await
            .unwrap();
        server.join().unwrap();

        assert_eq!(result.text, "Hello world.");
        assert!(result.model_applied);
    }

    #[tokio::test]
    async fn missing_finish_reason_is_treated_as_complete() {
        let (base, server) = serve_once(r#"{"choices":[{"message":{"content":"ok"}}]}"#);
        let corrector = corrector_for(base, CorrectorEngineId::OpenAiCompatible);

        let result = corrector.correct(request("ok", None)).await.unwrap();
        server.join().unwrap();

        assert_eq!(result.text, "ok");
    }

    #[tokio::test]
    async fn derived_budget_is_sent_to_cloud_and_ollama() {
        let long_input = "字".repeat(2000);

        let (base, server) = serve_once(r#"{"choices":[{"message":{"content":"x"}}]}"#);
        corrector_for(base, CorrectorEngineId::OpenAiCompatible)
            .correct(request(&long_input, None))
            .await
            .unwrap();
        let cloud = request_json(&server.join().unwrap());
        assert_eq!(cloud["max_tokens"], 4256);
        assert!(cloud.get("options").is_none());

        let (base, server) = serve_once(r#"{"choices":[{"message":{"content":"x"}}]}"#);
        corrector_for(base, CorrectorEngineId::Ollama)
            .correct(request(&long_input, None))
            .await
            .unwrap();
        let ollama = request_json(&server.join().unwrap());
        assert_eq!(ollama["max_tokens"], 4256);
        assert_eq!(ollama["options"]["num_predict"], 4256);
        assert_eq!(
            ollama["options"]["num_ctx"],
            sent_window(&ollama, 4256),
            "num_ctx is derived from the messages actually sent"
        );
    }

    /// Recomputes the expected window from the messages in a captured body.
    fn sent_window(body: &serde_json::Value, max_tokens: u32) -> u32 {
        let messages: Vec<&str> = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|message| message["content"].as_str().unwrap())
            .collect();
        ollama_num_ctx(&messages, max_tokens)
    }

    #[tokio::test]
    async fn ollama_window_holds_a_long_minutes_prompt() {
        // A minutes-style call: ~12k-char CJK window in the system prompt and
        // an explicit output budget.
        let mut req = request("会议记录", Some(4096));
        req.system_prompt = "纪".repeat(12_000);

        let (base, server) = serve_once(r#"{"choices":[{"message":{"content":"x"}}]}"#);
        corrector_for(base, CorrectorEngineId::Ollama)
            .correct(req)
            .await
            .unwrap();
        let body = request_json(&server.join().unwrap());

        let num_ctx = body["options"]["num_ctx"].as_u64().unwrap() as u32;
        // 12k CJK chars alone estimate to 24k tokens; plus 4096 of output.
        assert!(
            num_ctx >= 24_000 + 4096,
            "num_ctx {num_ctx} drops the prompt head"
        );
        assert!(num_ctx <= OLLAMA_MAX_CTX);
        assert_eq!(num_ctx % OLLAMA_CTX_GRANULARITY, 0);
        assert_eq!(num_ctx, sent_window(&body, 4096));
        assert_eq!(body["options"]["num_predict"], 4096);
    }

    #[tokio::test]
    async fn explicit_budget_overrides_the_derived_one() {
        let (base, server) = serve_once(r#"{"choices":[{"message":{"content":"x"}}]}"#);
        corrector_for(base, CorrectorEngineId::Ollama)
            .correct(request("short", Some(12_000)))
            .await
            .unwrap();
        let body = request_json(&server.join().unwrap());
        assert_eq!(body["max_tokens"], 12_000);
        assert_eq!(body["options"]["num_predict"], 12_000);
    }
}
