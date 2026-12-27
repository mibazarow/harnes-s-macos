//! Model roles and fallback candidates (default, smol, slow, plan, vision) over
//! the existing providers table. No schema changes: roles and the fallback chain
//! live in `config/settings.json`.

use crate::llm::{ProviderClient, ProviderMessage};
use crate::storage::repo::Provider;
use crate::AppSettings;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub const ROLE_KEYS: &[&str] = &["default", "smol", "slow", "plan", "vision"];

#[derive(Debug, Clone, PartialEq)]
pub struct ModelChoice {
    pub provider: Provider,
    pub model: String,
}

impl ModelChoice {
    pub fn key(&self) -> String {
        format!("{}\u{1F}{}", self.provider.id, self.model)
    }
    pub fn label(&self) -> String {
        format!("{} · {}", self.provider.name, self.model)
    }
}

fn provider_models(provider: &Provider) -> Vec<String> {
    provider
        .models_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Vec<String>>(raw).ok())
        .unwrap_or_default()
}

pub fn parse_choice(providers: &[Provider], raw: &str) -> Option<ModelChoice> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((provider_id, model)) = trimmed.split_once('\u{1F}') {
        let model = model.trim();
        if model.is_empty() {
            return None;
        }
        let provider = providers.iter().find(|provider| {
            provider.id == provider_id && (provider.enabled || provider.is_default)
        })?;
        return Some(ModelChoice { provider: provider.clone(), model: model.to_string() });
    }
    // Also accept `Provider Name/model` or `provider-id/model` for hand-edited settings.
    for provider in providers {
        for prefix in [format!("{}/", provider.id), format!("{}/", provider.name)] {
            if let Some(model) = trimmed.strip_prefix(&prefix) {
                let model = model.trim();
                if !model.is_empty() {
                    return Some(ModelChoice { provider: provider.clone(), model: model.to_string() });
                }
            }
        }
    }
    // A bare model name resolves on the default/first provider that lists it.
    for provider in providers {
        if provider_models(provider).iter().any(|model| model == trimmed)
            || provider.default_model.as_deref() == Some(trimmed)
        {
            return Some(ModelChoice { provider: provider.clone(), model: trimmed.to_string() });
        }
    }
    None
}

pub fn default_choice(providers: &[Provider], selected_main_model: &str) -> Option<ModelChoice> {
    if let Some(choice) = parse_choice(providers, selected_main_model) {
        return Some(choice);
    }
    let provider = providers
        .iter()
        .find(|provider| provider.is_default && provider.enabled)
        .or_else(|| providers.iter().find(|provider| provider.enabled))
        .or_else(|| providers.iter().find(|provider| provider.is_default))
        .or_else(|| providers.first())?;
    let models = provider_models(provider);
    let model = provider
        .default_model
        .clone()
        .filter(|model| !model.trim().is_empty())
        .or_else(|| models.first().cloned())?;
    if model.trim().is_empty() {
        return None;
    }
    Some(ModelChoice { provider: provider.clone(), model })
}

pub fn resolve_role(providers: &[Provider], settings: &AppSettings, role: &str) -> Option<ModelChoice> {
    if role == "default" || role.is_empty() {
        return default_choice(providers, &settings.selected_main_model);
    }
    if let Some(raw) = settings.model_roles.get(role).filter(|value| !value.trim().is_empty())
        && let Some(choice) = parse_choice(providers, raw)
    {
        return Some(choice);
    }
    if role == "smol"
        && let Some(base) = default_choice(providers, &settings.selected_main_model)
        && let Some(model) = base.provider.cheap_model.clone().filter(|value| !value.trim().is_empty())
    {
        return Some(ModelChoice { provider: base.provider, model });
    }
    default_choice(providers, &settings.selected_main_model)
}

/// Role primary followed by the configured fallback chain, deduplicated.
/// Non-default roles also get the primary default model as a last resort.
pub fn candidates(providers: &[Provider], settings: &AppSettings, role: &str) -> Vec<ModelChoice> {
    let mut out: Vec<ModelChoice> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut push = |choice: ModelChoice| {
        let key = choice.key();
        if !seen.contains(&key) {
            seen.push(key);
            out.push(choice);
        }
    };
    if let Some(primary) = resolve_role(providers, settings, role) {
        push(primary);
    }
    for raw in &settings.fallback_chain {
        if let Some(choice) = parse_choice(providers, raw) {
            push(choice);
        }
    }
    if role != "default"
        && role != "plan"
        && let Some(default) = default_choice(providers, &settings.selected_main_model)
    {
        push(default);
    }
    out
}

pub fn background_client() -> ProviderClient {
    ProviderClient::with_policy(2, 300.0, 3_000.0)
}

/// Single-shot text completion across candidates (reasoning disabled, since
/// summaries/curation do not need hidden chain-of-thought).
pub async fn complete_with_fallbacks(
    client: &ProviderClient,
    candidates: &[ModelChoice],
    messages: &[ProviderMessage],
    running: Option<Arc<AtomicBool>>,
) -> Result<String, String> {
    let mut last_error = "нет доступной модели".to_string();
    for choice in candidates {
        if running.as_ref().map(|flag| !flag.load(Ordering::SeqCst)).unwrap_or(false) {
            return Err("остановлено".into());
        }
        let mut provider = choice.provider.clone();
        provider.reasoning_level = "off".into();
        match client.complete(&provider, &choice.model, messages, running.clone()).await {
            Ok(text) => return Ok(text),
            Err(error) => {
                last_error = format!("{}: {error}", choice.label());
                eprintln!("models: резерв {last_error}");
            }
        }
    }
    Err(last_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(id: &str, name: &str, models: &[&str], default: Option<&str>) -> Provider {
        let mut provider = Provider::new(name, "http://127.0.0.1:9/v1");
        provider.id = id.into();
        provider.models_json = Some(serde_json::to_string(models).unwrap());
        provider.default_model = default.map(str::to_string);
        provider
    }

    #[test]
    fn roles_and_fallback_parse_explicit_and_name_selectors() {
        let mut p1 = provider("p1", "One", &["big", "small"], Some("big"));
        p1.cheap_model = Some("small".into());
        p1.is_default = true;
        let p2 = provider("p2", "Two", &["backup"], Some("backup"));
        let providers = vec![p1, p2];
        let mut settings = AppSettings::default();
        assert_eq!(resolve_role(&providers, &settings, "default").unwrap().model, "big");
        // smol falls back to the provider cheap_model when no explicit role is set.
        assert_eq!(resolve_role(&providers, &settings, "smol").unwrap().model, "small");
        settings.model_roles.insert("plan".into(), "Two/backup".into());
        assert_eq!(resolve_role(&providers, &settings, "plan").unwrap().model, "backup");
        settings.fallback_chain = vec!["p2\u{1F}backup".into(), "p1\u{1F}big".into()];
        let list = candidates(&providers, &settings, "default");
        let models: Vec<&str> = list.iter().map(|choice| choice.model.as_str()).collect();
        assert_eq!(models, vec!["big", "backup"]);
        let plan_list = candidates(&providers, &settings, "plan");
        let plan_models: Vec<&str> = plan_list.iter().map(|choice| choice.model.as_str()).collect();
        assert_eq!(plan_models, vec!["backup", "big"]);
    }
}
