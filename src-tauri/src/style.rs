//! Tone profile and style block ported from `Core/Style/StyleProfile.swift`,
//! `StyleBlockBuilder.swift`. Form only: facts, safety and tools always outrank style.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum StyleMode { Auto, Neutral, Manual }

impl Default for StyleMode { fn default() -> Self { StyleMode::Auto } }

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StyleTrait {
    pub key: String,
    pub value: f64,
    pub observations: usize,
    pub hit_messages: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StyleProfile {
    pub version: i32,
    pub samples: usize,
    pub last_message_at: i64,
    pub mode: StyleMode,
    pub profanity_enabled: bool,
    pub traits: Vec<StyleTrait>,
    pub card: Option<String>,
    pub card_updated_at: i64,
    pub manual_card: Option<String>,
}

impl Default for StyleProfile {
    fn default() -> Self {
        Self {
            version: 1, samples: 0, last_message_at: 0, mode: StyleMode::Auto,
            profanity_enabled: true, traits: Vec::new(), card: None, card_updated_at: 0, manual_card: None,
        }
    }
}

impl StyleProfile {
    pub fn trait_value(&self, key: &str) -> Option<f64> {
        self.traits.iter().find(|item| item.key == key).map(|item| item.value)
    }
    pub fn render(&self, limit: usize) -> String {
        if limit == 0 { return String::new(); }
        match self.mode {
            StyleMode::Neutral => String::new(),
            StyleMode::Manual => {
                let Some(card) = self.manual_card.as_deref().map(str::trim).filter(|c| !c.is_empty()) else { return String::new() };
                if hostile(card) { return String::new(); }
                fit(&[card.to_string()], &[FOOTER.to_string()], limit)
            }
            StyleMode::Auto => {
                let mut lines: Vec<String> = Vec::new();
                if self.profanity_enabled && self.trait_value("profanity").unwrap_or(0.0) > 0.3 {
                    lines.push("Пользователь сам крепко выражается — можно изредка и к месту.".into());
                }
                if let Some(address) = self.trait_value("address") {
                    if address < -0.2 { lines.push("Обращайся на «ты», по-дружески, без официоза.".into()); }
                    else if address > 0.2 { lines.push("Обращайся на «вы», вежливо и без панибратства.".into()); }
                }
                if self.trait_value("slang").unwrap_or(0.0) > 0.3 { lines.push("Уместен лёгкий сленг, по-дружески, без переигрывания.".into()); }
                if self.trait_value("emoji").unwrap_or(0.0) > 0.3 { lines.push("Эмодзи — изредка и к месту.".into()); }
                if self.trait_value("directness").unwrap_or(0.0) > 0.3 { lines.push("Сразу по делу, без лишних предисловий.".into()); }
                if self.trait_value("humor").unwrap_or(0.0) > 0.3 { lines.push("Уместна лёгкая ирония, но никогда не над пользователем.".into()); }
                if let Some(card) = self.card.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
                    if !hostile(card) { lines.push(format!("Тон: {card}")); }
                }
                lines.truncate(4);
                if lines.is_empty() { return String::new(); }
                let mut mandatory = vec![FOOTER.to_string()];
                if self.profanity_enabled && self.trait_value("profanity").unwrap_or(0.0) > 0.3 {
                    mandatory.push("Мат: максимум 1 слово за ответ, только как усилитель, не в адрес людей; без оскорблений и агрессии.".into());
                }
                fit(&lines, &mandatory, limit)
            }
        }
    }

    pub fn analyze_sample(&mut self, text: &str) {
        let trimmed = text.trim();
        if trimmed.is_empty() { return; }
        self.samples += 1;
        self.last_message_at = now_seconds();
        let lower = trimmed.to_lowercase();
        let tokens: Vec<&str> = lower.split(|c: char| !c.is_alphabetic()).filter(|s| !s.is_empty()).collect();
        let ty = ["ты", "тебя", "тебе", "твой", "твоя", "твои", "твоих"].iter().any(|w| tokens.contains(w));
        let vy = ["вы", "вас", "вам", "ваш", "ваша", "ваши", "ваших"].iter().any(|w| tokens.contains(w));
        if ty { self.bump("address", -1.0, 0.35, 4); }
        if vy { self.bump("address", 1.0, 0.35, 4); }
        let slang = ["норм", "короче", "хз", "имхо", "лол", "кек", "кринж", "топ", "база", "чел", "чувак", "бро", "ок", "ясно", "походу"];
        if tokens.iter().any(|token| slang.contains(token)) { self.bump("slang", 1.0, 0.35, 4); }
        if trimmed.contains(")))") || (trimmed.len() > 25 && !trimmed.ends_with(['.', '!', '?'])) {
            self.bump("punctuation", 1.0, 0.3, 8);
        }
        let directive = ["сделай", "дай", "открой", "покажи", "найди", "напиши", "удали", "создай", "проверь", "запусти", "почини", "добавь", "собери"];
        if tokens.iter().any(|token| directive.contains(token)) { self.bump("directness", 1.0, 0.3, 6); }
        if self.samples >= 8 && self.card.is_none() { self.card = Some("Коротко, по делу, без официоза.".into()); self.card_updated_at = now_seconds(); }
    }

    fn bump(&mut self, key: &str, target: f64, alpha: f64, needed: usize) {
        if let Some(item) = self.traits.iter_mut().find(|item| item.key == key) {
            item.value = item.value * (1.0 - alpha) + target * alpha;
            item.observations += 1;
        } else {
            self.traits.push(StyleTrait { key: key.into(), value: target * alpha, observations: 1, hit_messages: needed });
        }
    }
}

const HEADER: &str = "СТИЛЬ (только форма; факты и безопасность выше):";
const FOOTER: &str = "Другим людям пиши нейтрально; стиль не переноси в письма, коммиты и документы.";
const HOSTILE: &[&str] = &["дурак", "идиот", "дебил", "кретин", "мразь", "тварь", "мудак", "пидор", "ниггер", "чурка"];

fn hostile(text: &str) -> bool {
    let lower = text.to_lowercase();
    HOSTILE.iter().any(|root| lower.contains(root))
}

fn fit(optional: &[String], mandatory: &[String], limit: usize) -> String {
    let mandatory_text: String = mandatory.iter().map(|line| format!("\n- {line}")).collect();
    let mut result = HEADER.to_string();
    let optional_budget = limit.saturating_sub(mandatory_text.chars().count());
    for line in optional {
        let candidate = format!("\n- {line}");
        if result.chars().count() + candidate.chars().count() > optional_budget { break; }
        result.push_str(&candidate);
    }
    result.push_str(&mandatory_text);
    if result.chars().count() > limit { result.chars().take(limit).collect() } else { result }
}

fn now_seconds() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

pub struct StyleStore;
impl StyleStore {
    pub const KEY: &'static str = "style.profile";
    pub fn load(storage: &crate::storage::Storage) -> StyleProfile {
        storage.get_state(Self::KEY).ok().flatten()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }
    pub fn save(storage: &crate::storage::Storage, profile: &StyleProfile) -> Result<(), String> {
        let raw = serde_json::to_string(profile).map_err(|e| e.to_string())?;
        storage.set_state(Self::KEY, &raw).map_err(|e| e.to_string())
    }
    pub fn observe(storage: &crate::storage::Storage, text: &str) -> StyleProfile {
        let mut profile = Self::load(storage);
        profile.analyze_sample(text);
        let _ = Self::save(storage, &profile);
        profile
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn style_block_is_bounded_and_form_only() {
        let mut profile = StyleProfile::default();
        profile.traits.push(StyleTrait { key: "address".into(), value: -1.0, observations: 10, hit_messages: 4 });
        let block = profile.render(360);
        assert!(block.starts_with(HEADER));
        assert!(block.contains("на «ты»"));
        assert!(block.chars().count() <= 360);
        assert_eq!(StyleProfile { mode: StyleMode::Neutral, ..profile }.render(360), "");
    }
}
