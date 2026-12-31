//! Built-in LLM / ASR provider catalogs (endpoints + default models).
//!
//! LLM presets use OpenAI-compatible chat completions unless noted.
//! Cloud ASR: `openai_audio` + `volcengine` + `minimax` + local engines are
//! fully wired; other entries may be config-only.

use serde::Serialize;

// ── Corrector / LLM ──────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmProviderPreset {
    pub id: String,
    pub label: String,
    /// openai_compatible | ollama | none
    pub kind: String,
    pub base_url: String,
    pub default_model: String,
    /// Optional secondary models shown in UI.
    pub models: Vec<String>,
    pub needs_api_key: bool,
    pub notes: String,
}

pub fn llm_presets() -> Vec<LlmProviderPreset> {
    vec![
        LlmProviderPreset {
            id: "ollama".into(),
            label: "Ollama（本地）".into(),
            kind: "ollama".into(),
            base_url: "http://127.0.0.1:11434/v1".into(),
            default_model: "qwen3.5:9b".into(),
            models: vec!["qwen3.5:9b".into(), "qwen2.5:7b".into(), "llama3.2".into()],
            needs_api_key: false,
            notes: "自动注入 think:false 关闭思考链；需本机 ollama serve".into(),
        },
        LlmProviderPreset {
            id: "lm_studio".into(),
            label: "LM Studio（本地）".into(),
            kind: "openai_compatible".into(),
            base_url: "http://127.0.0.1:1234/v1".into(),
            default_model: "local-model".into(),
            models: vec![],
            needs_api_key: false,
            notes: "OpenAI 兼容本地服务".into(),
        },
        LlmProviderPreset {
            id: "openai".into(),
            label: "OpenAI".into(),
            kind: "openai_compatible".into(),
            base_url: "https://api.openai.com/v1".into(),
            default_model: "gpt-4o-mini".into(),
            models: vec![
                "gpt-4o-mini".into(),
                "gpt-4o".into(),
                "gpt-4.1-mini".into(),
                "gpt-4.1".into(),
            ],
            needs_api_key: true,
            notes: "官方 Chat Completions".into(),
        },
        LlmProviderPreset {
            id: "anthropic".into(),
            label: "Anthropic Claude（OpenAI 兼容网关）".into(),
            kind: "openai_compatible".into(),
            // Many gateways expose Claude as OpenAI-compatible; native /messages later.
            base_url: "https://api.anthropic.com/v1".into(),
            default_model: "claude-sonnet-4-6".into(),
            models: vec![
                "claude-sonnet-4-6".into(),
                "claude-opus-4-6".into(),
                "claude-3-5-haiku-latest".into(),
            ],
            needs_api_key: true,
            notes: "Anthropic Messages API 可后续增强；当前可按兼容层填写".into(),
        },
        LlmProviderPreset {
            id: "gemini".into(),
            label: "Google Gemini".into(),
            kind: "openai_compatible".into(),
            base_url: "https://generativelanguage.googleapis.com/v1beta/openai".into(),
            default_model: "gemini-2.0-flash".into(),
            models: vec!["gemini-2.0-flash".into(), "gemini-2.5-flash".into()],
            needs_api_key: true,
            notes: "Google OpenAI-compatible endpoint".into(),
        },
        LlmProviderPreset {
            id: "deepseek".into(),
            label: "DeepSeek".into(),
            kind: "openai_compatible".into(),
            base_url: "https://api.deepseek.com/v1".into(),
            default_model: "deepseek-chat".into(),
            models: vec!["deepseek-chat".into(), "deepseek-v4-flash".into()],
            needs_api_key: true,
            notes: String::new(),
        },
        LlmProviderPreset {
            id: "qwen".into(),
            label: "通义千问（DashScope）".into(),
            kind: "openai_compatible".into(),
            base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1".into(),
            default_model: "qwen-turbo".into(),
            models: vec![
                "qwen-turbo".into(),
                "qwen-plus".into(),
                "qwen3.5-flash".into(),
                "qwen3.6-flash".into(),
            ],
            needs_api_key: true,
            notes: "阿里云兼容模式".into(),
        },
        LlmProviderPreset {
            id: "zhipu".into(),
            label: "智谱 GLM".into(),
            kind: "openai_compatible".into(),
            base_url: "https://open.bigmodel.cn/api/paas/v4".into(),
            default_model: "glm-4-flash".into(),
            models: vec!["glm-4-flash".into(), "glm-4.7".into(), "glm-5".into()],
            needs_api_key: true,
            notes: String::new(),
        },
        LlmProviderPreset {
            id: "kimi".into(),
            label: "Kimi（Moonshot）".into(),
            kind: "openai_compatible".into(),
            base_url: "https://api.moonshot.cn/v1".into(),
            default_model: "kimi-k2.5".into(),
            models: vec!["kimi-k2.5".into(), "kimi-k2.6".into(), "moonshot-v1-8k".into()],
            needs_api_key: true,
            notes: String::new(),
        },
        LlmProviderPreset {
            id: "minimax".into(),
            label: "MiniMax".into(),
            kind: "openai_compatible".into(),
            base_url: "https://api.minimaxi.com/v1".into(),
            // Dictation: M3 + thinking disabled ≈ 3× faster end-to-end than M2.7-highspeed
            // (M2.x cannot turn off CoT; "highspeed" still burns hundreds of think tokens).
            default_model: "MiniMax-M3".into(),
            models: vec![
                "MiniMax-M3".into(),
                "MiniMax-M2.7".into(),
                "MiniMax-M2.7-highspeed".into(),
                "MiniMax-M2.5".into(),
            ],
            needs_api_key: true,
            notes: "听写请用 MiniMax-M3（请求侧自动 thinking=OFF）。M2.x/highspeed 无法关思考，纠错会慢且浪费 token。".into(),
        },
        LlmProviderPreset {
            id: "volcengine".into(),
            label: "火山引擎 / 豆包".into(),
            kind: "openai_compatible".into(),
            base_url: "https://ark.cn-beijing.volces.com/api/v3".into(),
            default_model: "doubao-seed-2-0-lite".into(),
            models: vec![
                "doubao-seed-2-0-lite".into(),
                "doubao-seed-2-0-lite-260428".into(),
            ],
            needs_api_key: true,
            notes: "方舟 ARK API Key；模型名为接入点 ID 或公开模型名".into(),
        },
        LlmProviderPreset {
            id: "siliconflow".into(),
            label: "硅基流动".into(),
            kind: "openai_compatible".into(),
            base_url: "https://api.siliconflow.cn/v1".into(),
            default_model: "deepseek-ai/DeepSeek-V3.2".into(),
            models: vec![
                "deepseek-ai/DeepSeek-V3.2".into(),
                "Qwen/Qwen2.5-7B-Instruct".into(),
            ],
            needs_api_key: true,
            notes: String::new(),
        },
        LlmProviderPreset {
            id: "openrouter".into(),
            label: "OpenRouter".into(),
            kind: "openai_compatible".into(),
            base_url: "https://openrouter.ai/api/v1".into(),
            default_model: "openai/gpt-4o-mini".into(),
            models: vec![
                "openai/gpt-4o-mini".into(),
                "anthropic/claude-sonnet-4".into(),
            ],
            needs_api_key: true,
            notes: String::new(),
        },
        LlmProviderPreset {
            id: "stepfun".into(),
            label: "阶跃星辰 StepFun".into(),
            kind: "openai_compatible".into(),
            base_url: "https://api.stepfun.com/v1".into(),
            default_model: "step-3.7-flash".into(),
            models: vec!["step-3.7-flash".into(), "step-3.7".into()],
            needs_api_key: true,
            notes: String::new(),
        },
        LlmProviderPreset {
            id: "mimo".into(),
            label: "小米 MiMo".into(),
            kind: "openai_compatible".into(),
            base_url: "https://api.xiaomimimo.com/v1".into(),
            default_model: "mimo-v2.5".into(),
            models: vec!["mimo-v2.5".into()],
            needs_api_key: true,
            notes: String::new(),
        },
        LlmProviderPreset {
            id: "openai_compatible".into(),
            label: "自定义 OpenAI 兼容".into(),
            kind: "openai_compatible".into(),
            base_url: "https://api.example.com/v1".into(),
            default_model: String::new(),
            models: vec![],
            needs_api_key: true,
            notes: "任意 /v1/chat/completions 兼容服务".into(),
        },
        LlmProviderPreset {
            id: "none".into(),
            label: "关闭（仅规则预处理）".into(),
            kind: "none".into(),
            base_url: String::new(),
            default_model: String::new(),
            models: vec![],
            needs_api_key: false,
            notes: String::new(),
        },
    ]
}

pub fn llm_preset_by_id(id: &str) -> Option<LlmProviderPreset> {
    llm_presets().into_iter().find(|p| p.id == id)
}

// ── Cloud ASR ────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AsrProviderPreset {
    pub id: String,
    pub label: String,
    /// local | openai_audio | websocket | http_batch
    pub kind: String,
    pub base_url: String,
    pub default_model: String,
    pub models: Vec<String>,
    pub needs_api_key: bool,
    /// wired | config_only（UI 可选，云端实现逐步补齐）
    pub status: String,
    /// Whether this provider has a realtime (streaming) engine wired.
    pub realtime: bool,
    pub notes: String,
}

pub fn asr_presets() -> Vec<AsrProviderPreset> {
    vec![
        AsrProviderPreset {
            id: "local_sensevoice".into(),
            label: "本地 SenseVoice".into(),
            kind: "local".into(),
            base_url: String::new(),
            default_model: "sensevoice-small".into(),
            models: vec!["sensevoice-small".into()],
            needs_api_key: false,
            status: "wired".into(),
            realtime: false,
            notes: "默认；离线 sherpa-onnx".into(),
        },
        AsrProviderPreset {
            id: "local_qwen".into(),
            label: "本地 Qwen3-ASR（高准确率）".into(),
            kind: "local".into(),
            base_url: String::new(),
            default_model: "qwen3-sherpa".into(),
            models: vec!["qwen3-sherpa".into()],
            needs_api_key: false,
            status: "wired".into(),
            realtime: false,
            notes: "本地 sherpa-onnx 高准确率引擎（自动识别语种，无需 Python）；识别后沿用当前文本整理流程。".into(),
        },
        AsrProviderPreset {
            id: "local_whisper".into(),
            label: "本地 Whisper".into(),
            kind: "local".into(),
            base_url: String::new(),
            default_model: "whisper".into(),
            models: vec![],
            needs_api_key: false,
            status: "wired".into(),
            realtime: false,
            notes: "若本机已配置 whisper 目录".into(),
        },
        AsrProviderPreset {
            id: "openai_audio".into(),
            label: "OpenAI Audio / Transcribe".into(),
            kind: "openai_audio".into(),
            base_url: "https://api.openai.com/v1".into(),
            default_model: "gpt-transcribe".into(),
            models: vec![
                "gpt-transcribe".into(),
                "gpt-4o-mini-transcribe".into(),
                "gpt-4o-transcribe".into(),
                "gpt-4o-transcribe-diarize".into(),
                "whisper-1".into(),
            ],
            needs_api_key: true,
            status: "wired".into(),
            realtime: true,
            notes: "POST /audio/transcriptions；推荐新一代 gpt-transcribe（性价比最高）或 gpt-4o-mini-transcribe；gpt-4o-transcribe-diarize 仅适合整文件多说话人批式（单次上限约 23 分钟），App 内听写与云端会议均为逐句短音频，选它时会自动改用 gpt-transcribe".into(),
        },
        AsrProviderPreset {
            id: "aliyun_qwen".into(),
            label: "阿里云 Qwen ASR（流式）".into(),
            kind: "websocket".into(),
            base_url: "wss://dashscope.aliyuncs.com/api-ws/v1/inference".into(),
            default_model: "qwen-audio-4-asr-streaming".into(),
            models: vec!["qwen-audio-4-asr-streaming".into()],
            needs_api_key: true,
            status: "wired".into(),
            realtime: true,
            notes: "Qwen-Audio-4-ASR-Streaming 流式识别（阿里云百炼 / DashScope，北京地域）；即时热词取个人词典，文本润色按下方设置随请求下发。若使用业务空间专属域名，把 Base URL 换成 wss://{WorkspaceId}.cn-beijing.maas.aliyuncs.com/api-ws/v1/inference（新加坡为 ap-southeast-1）。分角色为邀测能力，暂未开放。".into(),
        },
        AsrProviderPreset {
            id: "volcengine".into(),
            label: "火山引擎 / 豆包 ASR".into(),
            kind: "http_batch".into(),
            base_url: "https://openspeech.bytedance.com/api/v3/auc/bigmodel/recognize/flash".into(),
            default_model: String::new(),
            models: vec![],
            needs_api_key: true,
            status: "wired".into(),
            realtime: true,
            notes: "实时听写支持豆包 1.0 和 2.0。批式识别和实时失败回退需要极速版权限（volc.bigasr.auc_turbo）。凭据：Access Token 填在 API Key；旧版控制台还需在 App ID 栏填 App ID，新版控制台只需把 APP Key 填进 API Key。".into(),
        },
        AsrProviderPreset {
            id: "minimax".into(),
            label: "MiniMax ASR".into(),
            kind: "http_batch".into(),
            base_url: "https://api.minimaxi.com/v1/speech_to_text".into(),
            default_model: "asr-1.0".into(),
            models: vec!["asr-1.0".into()],
            needs_api_key: true,
            status: "wired".into(),
            realtime: false,
            notes: "同步 multipart 一句话识别（模型 asr-1.0，单次 ≤500 秒 / 50 MB）。API Key 填 platform.minimaxi.com 的接口密钥；语言留空为混合识别。".into(),
        },
        AsrProviderPreset {
            id: "soniox".into(),
            label: "Soniox".into(),
            kind: "websocket".into(),
            base_url: "wss://stt-rt.soniox.com/transcribe-websocket".into(),
            default_model: "stt-rt-v4".into(),
            models: vec!["stt-rt-v4".into()],
            needs_api_key: true,
            status: "config_only".into(),
            realtime: false,
            notes: "实时 WebSocket；流式客户端待接".into(),
        },
        AsrProviderPreset {
            id: "stepfun".into(),
            label: "阶跃星辰 StepFun ASR".into(),
            kind: "http_batch".into(),
            base_url: "https://api.stepfun.com/v1".into(),
            default_model: "stepaudio-2.5-asr".into(),
            models: vec!["stepaudio-2.5-asr".into()],
            needs_api_key: true,
            status: "config_only".into(),
            realtime: false,
            notes: "批式 HTTP；模型 stepaudio-2.5-asr".into(),
        },
        AsrProviderPreset {
            id: "mimo".into(),
            label: "小米 MiMo ASR".into(),
            kind: "http_batch".into(),
            base_url: "https://api.xiaomimimo.com/v1".into(),
            default_model: "mimo-v2.5-asr".into(),
            models: vec!["mimo-v2.5-asr".into()],
            needs_api_key: true,
            status: "config_only".into(),
            realtime: false,
            notes: "批式；audio/wav".into(),
        },
        AsrProviderPreset {
            id: "custom".into(),
            label: "自定义 ASR".into(),
            kind: "openai_audio".into(),
            base_url: String::new(),
            default_model: String::new(),
            models: vec![],
            needs_api_key: true,
            status: "config_only".into(),
            realtime: false,
            notes: "兼容 OpenAI transcriptions 形状的第三方".into(),
        },
    ]
}

pub fn asr_preset_by_id(id: &str) -> Option<AsrProviderPreset> {
    asr_presets().into_iter().find(|p| p.id == id)
}
