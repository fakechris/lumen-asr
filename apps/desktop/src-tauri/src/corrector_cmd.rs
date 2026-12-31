//! Corrector settings + manual correct IPC (M3).

use crate::config::{AppConfig, CorrectorConfig};
use crate::corrector_svc::{engine_label, run_correct};
use crate::AppState;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, State};

#[derive(Debug, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct LlmProfileStatus {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub base_url: String,
    pub model: String,
}

#[derive(Debug, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct CorrectorStatus {
    pub enabled: bool,
    pub use_captured_context: bool,
    pub provider: String,
    pub base_url: String,
    pub model: String,
    /// api_key is never returned in full; only whether set.
    pub has_api_key: bool,
    pub timeout_secs: u64,
    pub label: String,
    /// none | light | medium | strong
    pub cleanup: String,
    /// qwen | default — identifies which persisted ASR-specific profile is active.
    pub cleanup_profile: String,
    pub app_cleanup: std::collections::BTreeMap<String, String>,
    pub speech_tools: crate::speech_tools::SpeechTools,
    pub selection_rewrite: bool,
    pub disk_capture: bool,
    pub style: String,
    pub casing: String,
    pub punctuation: String,
    pub polish: Vec<String>,
    pub custom_enabled: bool,
    pub custom_instruction: String,
    pub profiles: Vec<LlmProfileStatus>,
    pub active_profile_id: String,
    pub profile_name: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CorrectorConfigInput {
    pub enabled: Option<bool>,
    pub use_captured_context: Option<bool>,
    pub provider: Option<String>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<String>,
    pub timeout_secs: Option<u64>,
    pub cleanup: Option<String>,
    /// qwen | default — reject stale writes if the active ASR profile changed.
    pub cleanup_profile: Option<String>,
    pub app_cleanup: Option<std::collections::BTreeMap<String, String>>,
    pub speech_tools: Option<crate::speech_tools::SpeechTools>,
    pub selection_rewrite: Option<bool>,
    pub disk_capture: Option<bool>,
    pub style: Option<String>,
    pub casing: Option<String>,
    pub punctuation: Option<String>,
    pub polish: Option<Vec<String>>,
    pub custom_enabled: Option<bool>,
    pub custom_instruction: Option<String>,
    /// update (default) | switch | create | delete
    pub profile_action: Option<String>,
    /// Switch/delete target. Create ignores it; the new id is generated.
    pub profile_id: Option<String>,
    pub profile_name: Option<String>,
}

fn validate_cleanup_profile(cfg: &AppConfig, expected_profile: Option<&str>) -> Result<(), String> {
    let expected_profile = expected_profile
        .ok_or_else(|| "cleanup profile is required; refresh settings and retry".to_string())?;
    let active_profile = cfg
        .output
        .cleanup_profile_for_asr_provider(&cfg.asr.provider);
    if expected_profile == active_profile {
        Ok(())
    } else {
        Err(format!(
            "cleanup profile changed from {expected_profile} to {active_profile}; refresh settings and retry"
        ))
    }
}

#[tauri::command]
pub fn list_llm_presets() -> Vec<crate::provider_presets::LlmProviderPreset> {
    crate::provider_presets::llm_presets()
}

#[tauri::command]
pub fn list_asr_presets() -> Vec<crate::provider_presets::AsrProviderPreset> {
    crate::provider_presets::asr_presets()
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AsrServiceStatus {
    pub provider: String,
    /// Legacy Python path for the mlx-whisper worker (formerly the MLX Qwen
    /// runtime); the sherpa-onnx Qwen engine does not use it.
    pub runtime_path: String,
    pub base_url: String,
    pub model: String,
    pub has_api_key: bool,
    /// Volcengine App ID (an account identifier, not a secret; surfaced so
    /// the Settings field can round-trip it like base_url/model).
    pub volcengine_app_id: String,
    pub language: String,
    pub realtime_enabled: bool,
    pub volc_dictation_mode: crate::config::VolcDictationMode,
    /// Qwen-Audio-4 streaming polish level: 0 off, 1–4 smooth_level.
    pub qwen_smooth_level: u8,
    /// Qwen-Audio-4 streaming polish prompt (non-empty overrides level).
    pub qwen_smooth_prompt: String,
    pub timeout_secs: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AsrServiceInput {
    pub provider: Option<String>,
    pub runtime_path: Option<String>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<String>,
    pub volcengine_app_id: Option<String>,
    pub language: Option<String>,
    pub realtime_enabled: Option<bool>,
    pub volc_dictation_mode: Option<crate::config::VolcDictationMode>,
    pub qwen_smooth_level: Option<u8>,
    pub qwen_smooth_prompt: Option<String>,
    pub timeout_secs: Option<u64>,
}

#[tauri::command]
pub fn get_asr_service_config(state: State<'_, AppState>) -> Result<AsrServiceStatus, String> {
    let cfg = state
        .config
        .lock()
        .map_err(|_| "config lock poisoned".to_string())?;
    Ok(AsrServiceStatus {
        provider: crate::dictation::canonical_asr_provider(&cfg.asr.provider),
        runtime_path: cfg.asr.runtime_path.clone(),
        base_url: cfg.asr.base_url.clone(),
        model: cfg.asr.model.clone(),
        has_api_key: cfg.asr.keyed_cloud_key_ready()
            || (!cfg.asr.api_key.is_empty() && !cfg.asr.keyed_cloud_provider()),
        volcengine_app_id: cfg.asr.volcengine_app_id.clone(),
        language: cfg.asr.language.clone(),
        realtime_enabled: cfg.asr.realtime_enabled,
        volc_dictation_mode: cfg.asr.volc_dictation_mode,
        qwen_smooth_level: cfg.asr.qwen_smooth_level,
        qwen_smooth_prompt: cfg.asr.qwen_smooth_prompt.clone(),
        timeout_secs: cfg.asr.timeout_secs,
    })
}

#[tauri::command]
pub fn save_asr_service_config(
    app: AppHandle,
    state: State<'_, AppState>,
    input: AsrServiceInput,
) -> Result<AsrServiceStatus, String> {
    let mut guard = state
        .config
        .lock()
        .map_err(|_| "config lock poisoned".to_string())?;
    if let Some(v) = input.provider {
        let v = crate::dictation::canonical_asr_provider(&v);
        // Apply preset defaults when switching provider (the preset is the
        // authority for the model field, including clearing it for
        // providers that take no model name, e.g. Volcengine).
        guard.apply_asr_preset_defaults(&v);
        // Provider-scoped key slots: park the outgoing provider's key under
        // its own account and load the incoming one, so one vendor's key is
        // never sent to another. An explicit input.api_key below overwrites
        // the swapped-in value and is saved under the new provider's slot.
        guard.switch_asr_provider(&v, crate::secret_store::platform_store());
    }
    if let Some(v) = input.runtime_path {
        guard.asr.runtime_path = v;
    }
    if let Some(v) = input.base_url {
        guard.asr.base_url = v;
    }
    if let Some(v) = input.model {
        guard.asr.model = v;
    }
    if let Some(v) = input.api_key {
        // A key typed in Settings belongs to the provider being saved — it
        // is the current provider's own credential from here on.
        guard.asr.api_key = v;
        guard.asr.api_key_provider = guard.asr.provider.trim().to_ascii_lowercase();
    }
    if let Some(v) = input.volcengine_app_id {
        guard.asr.volcengine_app_id = v;
    }
    if let Some(v) = input.language {
        guard.asr.language = v;
    }
    if let Some(mode) = input.volc_dictation_mode {
        guard.asr.volc_dictation_mode = mode;
    }
    if let Some(level) = input.qwen_smooth_level {
        guard.asr.qwen_smooth_level = level.min(4);
    }
    if let Some(prompt) = input.qwen_smooth_prompt {
        guard.asr.qwen_smooth_prompt = prompt.trim().to_string();
    }
    if let Some(v) = input.realtime_enabled {
        // The toggle is only meaningful for providers with realtime support;
        // enabling it elsewhere is stored but inert (the UI greys it out).
        guard.asr.realtime_enabled = v;
    }
    if let Some(v) = input.timeout_secs {
        guard.asr.timeout_secs = v.max(15);
    }
    guard.save()?;
    let asr_config = guard.asr.clone();
    let status = AsrServiceStatus {
        provider: guard.asr.provider.clone(),
        runtime_path: guard.asr.runtime_path.clone(),
        base_url: guard.asr.base_url.clone(),
        model: guard.asr.model.clone(),
        has_api_key: guard.asr.keyed_cloud_key_ready()
            || (!guard.asr.api_key.is_empty() && !guard.asr.keyed_cloud_provider()),
        volcengine_app_id: guard.asr.volcengine_app_id.clone(),
        language: guard.asr.language.clone(),
        realtime_enabled: guard.asr.realtime_enabled,
        volc_dictation_mode: guard.asr.volc_dictation_mode,
        qwen_smooth_level: guard.asr.qwen_smooth_level,
        qwen_smooth_prompt: guard.asr.qwen_smooth_prompt.clone(),
        timeout_secs: guard.asr.timeout_secs,
    };
    drop(guard);
    crate::dictation::unload_qwen(&state);
    {
        let mut qwen = state
            .qwen
            .lock()
            .map_err(|_| "qwen lock poisoned".to_string())?;
        *qwen = crate::qwen_engine_from_config(&asr_config);
    }
    let selected_local_engine = crate::dictation::engine_kind_for_provider(&asr_config.provider);
    if let Some(engine) = selected_local_engine {
        *state
            .engine
            .lock()
            .map_err(|_| "engine lock poisoned".to_string())? = engine;
    }
    let _ = &app;
    Ok(status)
}

#[tauri::command]
pub fn get_corrector_config(state: State<'_, AppState>) -> Result<CorrectorStatus, String> {
    let cfg = state
        .config
        .lock()
        .map_err(|_| "config lock poisoned".to_string())?
        .clone();
    Ok(status_from(&cfg))
}

#[tauri::command]
pub fn save_corrector_config(
    state: State<'_, AppState>,
    input: CorrectorConfigInput,
) -> Result<CorrectorStatus, String> {
    let mut guard = state
        .config
        .lock()
        .map_err(|_| "config lock poisoned".to_string())?;

    guard.ensure_llm_profiles();
    let action = input
        .profile_action
        .as_deref()
        .unwrap_or("update")
        .trim()
        .to_ascii_lowercase();
    if action == "update" && input.cleanup.is_some() {
        validate_cleanup_profile(&guard, input.cleanup_profile.as_deref())?;
    }
    if let Some(tools) = &input.speech_tools {
        tools.validate()?;
    }
    if let Some(rules) = &input.app_cleanup {
        if rules.len() > 100
            || rules.iter().any(|(key, value)| {
                key.trim().is_empty()
                    || key.len() > 256
                    || key.trim() != key
                    || lumen_prompts::CleanupLevel::parse(value).is_none()
            })
        {
            return Err("应用规则需要有效的应用名称和整理级别，最多 100 条".into());
        }
    }
    apply_corrector_globals(&mut guard, &input);
    match action.as_str() {
        "update" => apply_profile_update(&mut guard, &input),
        "switch" => apply_profile_switch(&mut guard, &input)?,
        "create" => apply_profile_create(&mut guard, &input)?,
        "delete" => apply_profile_delete(&mut guard, &input)?,
        other => return Err(format!("unknown profile action: {other}")),
    }
    if action == "update" {
        apply_output_settings(&mut guard, &input)?;
    }

    guard.save()?;
    Ok(status_from(&guard))
}

fn apply_corrector_globals(guard: &mut AppConfig, input: &CorrectorConfigInput) {
    if let Some(v) = input.enabled {
        guard.corrector.enabled = v;
    }
    if let Some(v) = input.use_captured_context {
        guard.corrector.use_captured_context = v;
    }
    if let Some(v) = input.timeout_secs {
        guard.corrector.timeout_secs = v.max(5);
    }
}

fn endpoint_from(
    current: &crate::config::CorrectorConfig,
    input: &CorrectorConfigInput,
) -> (String, String, String) {
    let mut provider = current.provider.clone();
    let mut base_url = current.base_url.clone();
    let mut model = current.model.clone();
    if let Some(v) = input.provider.clone() {
        if let Some(preset) = crate::provider_presets::llm_preset_by_id(&v) {
            if !preset.base_url.is_empty() {
                base_url = preset.base_url;
            }
            if !preset.default_model.is_empty() {
                model = preset.default_model;
            }
            provider = if preset.kind == "none" {
                "none".into()
            } else if preset.kind == "ollama" {
                "ollama".into()
            } else {
                v
            };
        } else {
            provider = v;
        }
    }
    if let Some(v) = input.base_url.clone() {
        base_url = v;
    }
    if let Some(v) = input.model.clone() {
        model = v;
    }
    (provider, base_url, model)
}

fn apply_profile_update(guard: &mut AppConfig, input: &CorrectorConfigInput) {
    let (provider, base_url, model) = endpoint_from(&guard.corrector, input);
    guard.corrector.provider = provider;
    guard.corrector.base_url = base_url;
    guard.corrector.model = model;
    guard.sync_active_profile_from_fields(input.profile_name.clone());
    if let Some(v) = input.api_key.clone() {
        // Omit the field to keep the saved key; pass "" to clear it.
        guard.corrector.api_key = v;
        guard.corrector.api_key_profile = guard.corrector.active_profile_id.clone();
    }
}

fn apply_profile_switch(guard: &mut AppConfig, input: &CorrectorConfigInput) -> Result<(), String> {
    let target = input
        .profile_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| "要切换的配置没有 id".to_string())?;
    if !guard
        .corrector
        .profiles
        .iter()
        .any(|profile| profile.id == target)
    {
        return Err("没有这份模型配置".into());
    }
    // Park the form on the profile being left, including edits that were not
    // saved yet, then load the selected one.
    apply_profile_update(guard, input);
    guard.switch_llm_profile(target, crate::secret_store::platform_store())
}

fn apply_profile_create(guard: &mut AppConfig, input: &CorrectorConfigInput) -> Result<(), String> {
    let (provider, base_url, model) = endpoint_from(&guard.corrector, input);
    let name = input
        .profile_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| lumen_llm_settings::suggested_name(&provider, &model));
    let same_endpoint =
        provider == guard.corrector.provider && base_url == guard.corrector.base_url;
    let api_key = if let Some(key) = input.api_key.clone() {
        key
    } else if same_endpoint && guard.corrector.key_owned_by_active() {
        guard.corrector.api_key.clone()
    } else {
        String::new()
    };
    let profile = lumen_llm_settings::LlmProfile {
        id: uuid::Uuid::new_v4().to_string(),
        name,
        provider,
        base_url,
        model,
    };
    guard.add_llm_profile(profile, api_key, crate::secret_store::platform_store())
}

fn apply_profile_delete(guard: &mut AppConfig, input: &CorrectorConfigInput) -> Result<(), String> {
    let id = input
        .profile_id
        .clone()
        .filter(|id| !id.trim().is_empty())
        .unwrap_or_else(|| guard.corrector.active_profile_id.clone());
    guard.delete_llm_profile(&id, crate::secret_store::platform_store())
}

fn apply_output_settings(
    guard: &mut AppConfig,
    input: &CorrectorConfigInput,
) -> Result<(), String> {
    if let Some(v) = input.cleanup.clone() {
        let asr_provider = guard.asr.provider.clone();
        guard
            .output
            .set_cleanup_for_asr_provider(&asr_provider, &v)?;
    }
    if let Some(rules) = &input.app_cleanup {
        guard.output.app_cleanup.clone_from(rules);
    }
    if let Some(value) = input.disk_capture {
        guard.output.disk_capture = value;
    }
    if let Some(tools) = &input.speech_tools {
        guard.output.speech_tools.clone_from(tools);
    }
    if let Some(value) = input.selection_rewrite {
        guard.output.selection_rewrite = value;
    }
    if let Some(v) = input.style.clone() {
        if lumen_prompts::Style::parse(&v).is_some() {
            guard.output.style = v.to_ascii_lowercase();
        } else {
            return Err(format!("unknown style: {v}"));
        }
    }
    if let Some(v) = input.casing.clone() {
        if lumen_prompts::Casing::parse(&v).is_some() {
            guard.output.casing = v.to_ascii_lowercase();
        } else {
            return Err(format!("unknown casing: {v}"));
        }
    }
    if let Some(v) = input.punctuation.clone() {
        if lumen_prompts::PunctPolicy::parse(&v).is_some() {
            guard.output.punctuation = v.to_ascii_lowercase();
        } else {
            return Err(format!("unknown punctuation: {v}"));
        }
    }
    if let Some(v) = input.polish.clone() {
        for p in &v {
            if lumen_prompts::PolishRule::parse(p).is_none() {
                return Err(format!("unknown polish rule: {p}"));
            }
        }
        guard.output.polish = v;
    }
    if let Some(v) = input.custom_enabled {
        guard.output.custom_enabled = v;
    }
    if let Some(v) = input.custom_instruction.clone() {
        guard.output.custom_instruction = v;
    }
    Ok(())
}

pub(crate) fn status_from(cfg: &AppConfig) -> CorrectorStatus {
    CorrectorStatus {
        enabled: cfg.corrector.enabled,
        use_captured_context: cfg.corrector.use_captured_context,
        provider: cfg.corrector.provider.clone(),
        base_url: cfg.corrector.base_url.clone(),
        model: cfg.corrector.model.clone(),
        has_api_key: cfg.corrector.has_api_key(),
        timeout_secs: cfg.corrector.timeout_secs,
        label: engine_label(cfg),
        cleanup: cfg
            .output
            .cleanup_level_for_asr_provider(&cfg.asr.provider)
            .as_str()
            .into(),
        cleanup_profile: cfg
            .output
            .cleanup_profile_for_asr_provider(&cfg.asr.provider)
            .into(),
        app_cleanup: cfg.output.app_cleanup.clone(),
        speech_tools: cfg.output.speech_tools.clone(),
        selection_rewrite: cfg.output.selection_rewrite,
        disk_capture: cfg.output.disk_capture,
        style: cfg.output.style().as_str().into(),
        casing: cfg.output.casing().as_str().into(),
        punctuation: cfg.output.punctuation().as_str().into(),
        polish: cfg
            .output
            .polish_rules()
            .iter()
            .map(|r| r.as_str().to_string())
            .collect(),
        custom_enabled: cfg.output.custom_enabled,
        custom_instruction: cfg.output.custom_instruction.clone(),
        profiles: cfg
            .corrector
            .profiles
            .iter()
            .map(|profile| LlmProfileStatus {
                id: profile.id.clone(),
                name: profile.name.clone(),
                provider: profile.provider.clone(),
                base_url: profile.base_url.clone(),
                model: profile.model.clone(),
            })
            .collect(),
        active_profile_id: cfg.corrector.active_profile_id.clone(),
        profile_name: cfg
            .corrector
            .active_profile()
            .map(|profile| profile.name.clone())
            .unwrap_or_default(),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CorrectTextInput {
    pub instruction: Option<String>,
    pub text: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CorrectTextOutcome {
    pub text: String,
    pub model_applied: bool,
    pub corrector_engine: String,
}

#[tauri::command]
pub async fn correct_text(
    state: State<'_, AppState>,
    input: CorrectTextInput,
) -> Result<CorrectTextOutcome, String> {
    let text = input.text;
    if text.trim().is_empty() {
        return Ok(CorrectTextOutcome {
            text,
            model_applied: false,
            corrector_engine: "none".into(),
        });
    }

    let cfg = state
        .config
        .lock()
        .map_err(|_| "config lock poisoned".to_string())?
        .clone();
    let corr = if let Some(instruction) = input.instruction {
        crate::corrector_svc::rewrite_draft(&cfg, &text, &instruction).await?
    } else {
        let entries = {
            let store_guard = state
                .store
                .lock()
                .map_err(|_| "store lock poisoned".to_string())?;
            match store_guard.as_ref() {
                Some(s) => s.list_dictionary().unwrap_or_default(),
                None => vec![],
            }
        };

        run_correct(&cfg, &text, &entries).await
    };
    Ok(CorrectTextOutcome {
        text: corr.text,
        model_applied: corr.model_applied,
        corrector_engine: if corr.model_applied {
            engine_label(&cfg)
        } else {
            format!("{}:fallback", engine_label(&cfg))
        },
    })
}

/// Default config snapshot for UI factory reset.
#[tauri::command]
pub fn default_corrector_config() -> CorrectorConfig {
    CorrectorConfig::default()
}

#[cfg(test)]
mod tests {
    use super::{status_from, validate_cleanup_profile};
    use crate::config::AppConfig;

    #[test]
    fn corrector_status_exposes_the_active_cleanup_profile() {
        let mut config = AppConfig::default();

        config.asr.provider = "local_sensevoice".into();
        let sensevoice = status_from(&config);
        assert_eq!(sensevoice.cleanup, "medium");
        assert_eq!(sensevoice.cleanup_profile, "default");

        config.asr.provider = "local_qwen".into();
        let qwen = status_from(&config);
        assert_eq!(qwen.cleanup, "light");
        assert_eq!(qwen.cleanup_profile, "qwen");
    }

    #[test]
    fn stale_cleanup_profile_is_rejected_before_a_save() {
        let mut config = AppConfig::default();
        config.asr.provider = "local_qwen".into();

        assert!(validate_cleanup_profile(&config, Some("qwen")).is_ok());
        assert!(validate_cleanup_profile(&config, None).is_err());
        assert!(validate_cleanup_profile(&config, Some("default")).is_err());
    }
}
