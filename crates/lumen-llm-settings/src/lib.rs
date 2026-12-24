//! Saved LLM endpoint profiles, plus parsing of a provider's live model list.
//!
//! This crate is the shared piece other Rust apps can reuse. It does not store
//! API keys, talk to the network, or know about a particular product's
//! keychain. Callers keep secrets, perform HTTP, and decide which profile is
//! sent to a model.
//!
//! A hardcoded preset list is a suggestion. [`merge_model_choices`] puts the
//! ids a provider just returned first and appends suggestions that were not in
//! that response. The user's current model is not required to appear in either
//! list; callers leave a free-text model field alone.

use serde::{Deserialize, Serialize};

/// One saved endpoint. The secret for this profile lives outside this crate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LlmProfile {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub base_url: String,
    pub model: String,
}

/// Provider, address, and model copied from a single-slot config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub provider: String,
    pub base_url: String,
    pub model: String,
}

/// The saved profiles and which one is in use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmProfileBook {
    pub profiles: Vec<LlmProfile>,
    pub active_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProfileError {
    #[error("unknown profile")]
    Missing,
    #[error("cannot delete the last profile")]
    LastProfile,
    #[error("invalid profile id")]
    InvalidId,
    #[error("duplicate profile id")]
    DuplicateId,
}

impl LlmProfileBook {
    pub fn active(&self) -> Option<&LlmProfile> {
        self.profiles
            .iter()
            .find(|profile| profile.id == self.active_id)
    }

    /// An empty book becomes one profile copied from `legacy`.
    ///
    /// `migration_id` is the stable id of that first profile so a credential
    /// slot created for it does not change on the next launch. An existing
    /// book keeps its profiles; a missing active id falls back to the first.
    pub fn ensure(
        profiles: Vec<LlmProfile>,
        active_id: String,
        legacy: Endpoint,
        migration_id: &str,
    ) -> Self {
        if profiles.is_empty() {
            let id = if valid_profile_id(migration_id) {
                migration_id.trim().to_string()
            } else {
                "default".to_string()
            };
            return Self {
                active_id: id.clone(),
                profiles: vec![LlmProfile {
                    id,
                    name: suggested_name(&legacy.provider, &legacy.model),
                    provider: legacy.provider,
                    base_url: legacy.base_url,
                    model: legacy.model,
                }],
            };
        }
        let active_id = active_id.trim();
        let active_id = if profiles.iter().any(|profile| profile.id == active_id) {
            active_id.to_string()
        } else {
            profiles[0].id.clone()
        };
        Self {
            profiles,
            active_id,
        }
    }

    /// Copy `endpoint` onto the active profile. A non-empty `name` renames it.
    pub fn write_active(
        &mut self,
        endpoint: Endpoint,
        name: Option<&str>,
    ) -> Result<(), ProfileError> {
        let active_id = self.active_id.clone();
        let profile = self
            .profiles
            .iter_mut()
            .find(|profile| profile.id == active_id)
            .ok_or(ProfileError::Missing)?;
        profile.provider = endpoint.provider;
        profile.base_url = endpoint.base_url;
        profile.model = endpoint.model;
        if let Some(name) = name.map(str::trim).filter(|name| !name.is_empty()) {
            profile.name = name.to_string();
        }
        Ok(())
    }

    /// Make `id` active. The previous profile is left unchanged.
    pub fn activate(&mut self, id: &str) -> Result<&LlmProfile, ProfileError> {
        let id = id.trim();
        if !self.profiles.iter().any(|profile| profile.id == id) {
            return Err(ProfileError::Missing);
        }
        self.active_id = id.to_string();
        self.active().ok_or(ProfileError::Missing)
    }

    /// Append `profile` and make it active. Earlier profiles stay as they were.
    pub fn insert(&mut self, profile: LlmProfile) -> Result<(), ProfileError> {
        if !valid_profile_id(&profile.id) {
            return Err(ProfileError::InvalidId);
        }
        if self
            .profiles
            .iter()
            .any(|existing| existing.id == profile.id)
        {
            return Err(ProfileError::DuplicateId);
        }
        self.active_id = profile.id.clone();
        self.profiles.push(profile);
        Ok(())
    }

    /// Remove `id`. The last remaining profile cannot be removed. When the
    /// active profile is removed, the next one (or the previous, at the end)
    /// becomes active.
    pub fn delete(&mut self, id: &str) -> Result<(), ProfileError> {
        if self.profiles.len() <= 1 {
            return Err(ProfileError::LastProfile);
        }
        let id = id.trim();
        let index = self
            .profiles
            .iter()
            .position(|profile| profile.id == id)
            .ok_or(ProfileError::Missing)?;
        let removed_active = self.profiles[index].id == self.active_id;
        self.profiles.remove(index);
        if removed_active {
            let next = index.min(self.profiles.len() - 1);
            self.active_id = self.profiles[next].id.clone();
        }
        Ok(())
    }
}

/// Ids are keychain-account safe: short, and only letters, digits, `-`, `_`.
pub fn valid_profile_id(id: &str) -> bool {
    let id = id.trim();
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
}

/// Display name for a profile the user has not named yet.
pub fn suggested_name(provider: &str, model: &str) -> String {
    let provider = provider.trim();
    let model = model.trim();
    match (provider.is_empty(), model.is_empty()) {
        (true, true) => "默认配置".to_string(),
        (false, true) => provider.to_string(),
        (true, false) => model.to_string(),
        (false, false) => format!("{provider} · {model}"),
    }
}

/// URLs to try, in order, when asking `base_url` which models it serves.
///
/// OpenAI-compatible roots (`…/v1`) get `{base}/models`. Ollama also gets
/// `{origin}/api/tags`, because a stock Ollama speaks that natively and the
/// OpenAI route only when its compatibility endpoint is enabled.
pub fn model_list_urls(base_url: &str, provider: &str) -> Vec<String> {
    let base = base_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return Vec::new();
    }
    let mut urls = Vec::new();
    if base.ends_with("/models") || base.ends_with("/api/tags") {
        urls.push(base.to_string());
    } else {
        urls.push(format!("{base}/models"));
    }
    let ollama = provider.eq_ignore_ascii_case("ollama") || base.contains(":11434");
    if ollama {
        if let Some(origin) = origin_of(base) {
            let tags = format!("{origin}/api/tags");
            if !urls.iter().any(|url| url == &tags) {
                urls.push(tags);
            }
        }
    }
    urls
}

fn origin_of(url: &str) -> Option<String> {
    let scheme = url.find("://")?;
    let rest = &url[scheme + 3..];
    let end = rest.find('/').unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    Some(url[..scheme + 3 + end].to_string())
}

/// Parse a model catalog body.
///
/// Accepts the OpenAI shape `{"data":[{"id":"…"}]}`, the Ollama shape
/// `{"models":[{"name":"…"}]}` (also `model` when `name` is absent), and a
/// bare JSON array of strings. Blank ids are dropped. Order is kept and
/// duplicates are removed.
pub fn parse_model_catalog(body: &str) -> Result<Vec<String>, String> {
    let value: serde_json::Value =
        serde_json::from_str(body).map_err(|error| format!("model list is not JSON: {error}"))?;
    let mut names = Vec::new();
    match value {
        serde_json::Value::Array(items) => {
            for item in items {
                push_name(&mut names, item.as_str());
            }
        }
        serde_json::Value::Object(map) => {
            if let Some(data) = map.get("data").and_then(|value| value.as_array()) {
                for item in data {
                    let id = item.get("id").and_then(|value| value.as_str());
                    push_name(&mut names, id);
                }
            } else if let Some(models) = map.get("models").and_then(|value| value.as_array()) {
                for item in models {
                    let name = item
                        .get("name")
                        .and_then(|value| value.as_str())
                        .or_else(|| item.get("model").and_then(|value| value.as_str()));
                    push_name(&mut names, name);
                }
            }
        }
        _ => {}
    }
    Ok(names)
}

fn push_name(names: &mut Vec<String>, raw: Option<&str>) {
    let Some(name) = raw.map(str::trim).filter(|name| !name.is_empty()) else {
        return;
    };
    if !names.iter().any(|existing| existing == name) {
        names.push(name.to_string());
    }
}

/// Live ids first, then suggestions the provider did not return.
///
/// The result is a dropdown. It is not a gate: a model the user already typed
/// stays selected even when it is absent here.
pub fn merge_model_choices(live: &[String], suggestions: &[String]) -> Vec<String> {
    let mut merged = Vec::new();
    for name in live.iter().chain(suggestions.iter()) {
        push_name(&mut merged, Some(name));
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint(provider: &str, model: &str) -> Endpoint {
        Endpoint {
            provider: provider.into(),
            base_url: format!("https://{provider}.example/v1"),
            model: model.into(),
        }
    }

    fn book_with(profiles: Vec<(&str, &str, &str)>, active: &str) -> LlmProfileBook {
        LlmProfileBook {
            active_id: active.into(),
            profiles: profiles
                .into_iter()
                .map(|(id, provider, model)| LlmProfile {
                    id: id.into(),
                    name: suggested_name(provider, model),
                    provider: provider.into(),
                    base_url: format!("https://{provider}.example/v1"),
                    model: model.into(),
                })
                .collect(),
        }
    }

    #[test]
    fn empty_book_adopts_the_legacy_endpoint_under_a_stable_id() {
        let book = LlmProfileBook::ensure(
            Vec::new(),
            String::new(),
            endpoint("minimax", "MiniMax-M3"),
            "default",
        );
        assert_eq!(book.active_id, "default");
        let active = book.active().unwrap();
        assert_eq!(active.provider, "minimax");
        assert_eq!(active.model, "MiniMax-M3");
        assert_eq!(active.base_url, "https://minimax.example/v1");
        assert_eq!(active.name, "minimax · MiniMax-M3");
    }

    #[test]
    fn missing_active_id_falls_back_to_the_first_profile() {
        let seeded = book_with(vec![("a", "openai", "gpt-4o-mini")], "a");
        let book = LlmProfileBook::ensure(
            seeded.profiles,
            String::new(),
            endpoint("x", "y"),
            "default",
        );
        assert_eq!(book.active_id, "a");
        assert_eq!(book.profiles.len(), 1);
    }

    #[test]
    fn insert_leaves_the_previous_profile_unchanged() {
        let mut book = book_with(vec![("default", "minimax", "MiniMax-M3")], "default");
        book.insert(LlmProfile {
            id: "other".into(),
            name: "OpenAI".into(),
            provider: "openai".into(),
            base_url: "https://api.openai.com/v1".into(),
            model: "gpt-4o-mini".into(),
        })
        .unwrap();
        assert_eq!(book.active_id, "other");
        assert_eq!(book.profiles[0].model, "MiniMax-M3");
        assert_eq!(book.profiles[0].provider, "minimax");
        assert!(book.insert(book.profiles[1].clone()).is_err());
    }

    #[test]
    fn activate_and_write_only_touch_the_selected_profile() {
        let mut book = book_with(
            vec![
                ("a", "minimax", "MiniMax-M3"),
                ("b", "openai", "gpt-4o-mini"),
            ],
            "a",
        );
        book.activate("b").unwrap();
        book.write_active(endpoint("openai", "gpt-4.1"), Some(" 日常 "))
            .unwrap();
        assert_eq!(book.profiles[0].model, "MiniMax-M3");
        assert_eq!(book.profiles[1].model, "gpt-4.1");
        assert_eq!(book.profiles[1].name, "日常");
        assert!(book.activate("missing").is_err());
    }

    #[test]
    fn delete_keeps_one_profile_and_moves_the_active_selection() {
        let mut book = book_with(
            vec![
                ("a", "minimax", "MiniMax-M3"),
                ("b", "openai", "gpt-4o-mini"),
                ("c", "ollama", "qwen3:8b"),
            ],
            "b",
        );
        book.delete("b").unwrap();
        assert_eq!(book.active_id, "c");
        assert_eq!(book.profiles.len(), 2);
        book.delete("c").unwrap();
        assert_eq!(book.active_id, "a");
        assert_eq!(book.delete("a"), Err(ProfileError::LastProfile));
        assert_eq!(book.profiles.len(), 1);
    }

    #[test]
    fn openai_and_ollama_catalogs_parse_and_keep_order() {
        let openai = r#"{"data":[{"id":"MiniMax-M3.1-Flash"},{"id":" MiniMax-M3 "},{"id":"MiniMax-M3.1-Flash"},{"id":""}]}"#;
        assert_eq!(
            parse_model_catalog(openai).unwrap(),
            vec!["MiniMax-M3.1-Flash".to_string(), "MiniMax-M3".to_string()]
        );
        let ollama = r#"{"models":[{"name":"qwen3:8b"},{"model":"llama3.2"}]}"#;
        assert_eq!(
            parse_model_catalog(ollama).unwrap(),
            vec!["qwen3:8b".to_string(), "llama3.2".to_string()]
        );
        assert_eq!(
            parse_model_catalog(r#"["gpt-4o-mini","gpt-4o-mini"]"#).unwrap(),
            vec!["gpt-4o-mini".to_string()]
        );
        assert!(parse_model_catalog("{}").unwrap().is_empty());
        assert!(parse_model_catalog("not-json").is_err());
    }

    #[test]
    fn merge_puts_the_live_catalog_ahead_of_unseen_suggestions() {
        let live = vec!["MiniMax-M3.1-Flash".to_string()];
        let suggestions = vec![
            "MiniMax-M3".to_string(),
            "MiniMax-M2.7".to_string(),
            "MiniMax-M3.1-Flash".to_string(),
        ];
        assert_eq!(
            merge_model_choices(&live, &suggestions),
            vec![
                "MiniMax-M3.1-Flash".to_string(),
                "MiniMax-M3".to_string(),
                "MiniMax-M2.7".to_string(),
            ]
        );
    }

    #[test]
    fn model_urls_follow_the_base_and_add_ollama_tags() {
        assert_eq!(
            model_list_urls("https://api.minimaxi.com/v1/", "minimax"),
            vec!["https://api.minimaxi.com/v1/models".to_string()]
        );
        assert_eq!(
            model_list_urls("http://127.0.0.1:11434/v1", "ollama"),
            vec![
                "http://127.0.0.1:11434/v1/models".to_string(),
                "http://127.0.0.1:11434/api/tags".to_string(),
            ]
        );
        assert_eq!(
            model_list_urls("http://127.0.0.1:11434/v1/models", "openai_compatible"),
            vec![
                "http://127.0.0.1:11434/v1/models".to_string(),
                "http://127.0.0.1:11434/api/tags".to_string(),
            ]
        );
        assert!(model_list_urls("  ", "openai").is_empty());
    }

    #[test]
    fn profile_ids_reject_path_and_space_characters() {
        assert!(valid_profile_id("default"));
        assert!(valid_profile_id("550e8400-e29b-41d4-a716-446655440000"));
        assert!(!valid_profile_id(""));
        assert!(!valid_profile_id("a/b"));
        assert!(!valid_profile_id("has space"));
    }
}
