//! Configurable stream rules (TTSR): markdown rules with a regex `condition`
//! that can interrupt a streaming answer, inject the rule and retry, or attach a
//! reminder after a tool call. Rules without a condition participate in the
//! prompt as always-apply content or a short rulebook list.
//!
//! Sources (first name wins, like omp): `<data>/config/rules/*.md|*.mdc`, then
//! workspace `.agents/rules` and `.agent/rules`.

use crate::llm::ToolCall;
use regex::Regex;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuleScope {
    Text,
    Thinking,
    /// `tool`, `tool:<name>` or `tool:<name>(<path-glob>)`.
    Tool { name: Option<String>, glob: Option<String> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterruptMode {
    Always,
    Never,
    ProseOnly,
    ToolOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepeatMode {
    Once,
    AfterGap,
    Always,
}

#[derive(Debug, Clone)]
pub struct Rule {
    pub name: String,
    pub description: String,
    pub content: String,
    pub path: String,
    pub condition: Option<Regex>,
    pub condition_source: String,
    pub scopes: Vec<RuleScope>,
    pub globs: Vec<String>,
    pub always_apply: bool,
    pub enabled: bool,
    pub interrupt_mode: InterruptMode,
    pub repeat_mode: RepeatMode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleMatch {
    pub name: String,
    pub path: String,
    pub content: String,
    pub matched: String,
    pub interrupt: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum MatchSource {
    Text,
    Thinking,
    Tool,
}

#[derive(Default)]
pub struct RuleSet {
    rules: Vec<Rule>,
    fired_count: HashMap<String, usize>,
    last_fired_step: HashMap<String, usize>,
    /// Rules already fired in this step's retry wave; their own reminder must not
    /// immediately re-trigger them on the retry.
    fired_this_step: HashSet<String>,
    current_step: usize,
}

struct Frontmatter {
    meta: HashMap<String, String>,
    body: String,
}

fn parse_frontmatter(text: &str) -> Frontmatter {
    let normalized = text.strip_prefix('\u{feff}').unwrap_or(text).replace("\r\n", "\n");
    if !normalized.starts_with("---\n") {
        return Frontmatter { meta: HashMap::new(), body: normalized.trim().to_string() };
    }
    let rest = &normalized[4..];
    let Some(end) = rest.find("\n---") else {
        return Frontmatter { meta: HashMap::new(), body: normalized.trim().to_string() };
    };
    let head = &rest[..end];
    let mut after = &rest[end + 4..];
    after = after.strip_prefix('\n').unwrap_or(after);
    let mut meta: HashMap<String, String> = HashMap::new();
    let mut last_key: Option<String> = None;
    for raw in head.lines() {
        if raw.trim().is_empty() || raw.trim_start().starts_with('#') {
            continue;
        }
        if raw.starts_with(' ') || raw.starts_with('\t') {
            // Basic block-list continuation for `- item` entries.
            let trimmed = raw.trim();
            if let Some(key) = &last_key
                && let Some(item) = trimmed.strip_prefix("- ")
                && let Some(slot) = meta.get_mut(key)
            {
                if !slot.is_empty() {
                    slot.push(',');
                }
                slot.push_str(item.trim());
            }
            continue;
        }
        let Some((key, value)) = raw.split_once(':') else { continue };
        let key = key.trim().to_lowercase().replace(['-', '_'], "");
        let value = value.trim().trim_matches('"').trim_matches('\'').to_string();
        meta.insert(key.clone(), value);
        last_key = Some(key);
    }
    Frontmatter { meta, body: after.trim().to_string() }
}

fn parse_list(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    let inner = trimmed.trim_start_matches('[').trim_end_matches(']');
    inner
        .split(',')
        .map(|item| item.trim().trim_matches('"').trim_matches('\'').to_string())
        .filter(|item| !item.is_empty())
        .collect()
}

fn parse_bool(raw: &str, default: bool) -> bool {
    match raw.trim().to_lowercase().as_str() {
        "true" | "yes" | "1" | "on" => true,
        "false" | "no" | "0" | "off" => false,
        _ => default,
    }
}

fn compile_condition(raw: &str) -> Result<Regex, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("пустое условие".into());
    }
    let pattern = if trimmed.starts_with('/') {
        // JS-style `/pattern/flags` literal.
        if let Some(last) = trimmed.rfind('/')
            && last > 0
        {
            let body = &trimmed[1..last];
            let flags = &trimmed[last + 1..];
            let mut prefix = String::new();
            for flag in flags.chars() {
                match flag {
                    'i' => prefix.push('i'),
                    'm' => prefix.push('m'),
                    's' => prefix.push('s'),
                    _ => {}
                }
            }
            if prefix.is_empty() { body.to_string() } else { format!("(?{prefix}){body}") }
        } else {
            trimmed.to_string()
        }
    } else {
        trimmed.to_string()
    };
    Regex::new(&pattern).map_err(|error| format!("некорректный regex: {error}"))
}

fn parse_scopes(raw: Option<&str>) -> Vec<RuleScope> {
    let Some(raw) = raw.filter(|value| !value.trim().is_empty()) else {
        return vec![RuleScope::Text, RuleScope::Tool { name: None, glob: None }];
    };
    let mut scopes = Vec::new();
    for token in parse_list(raw) {
        let lower = token.to_lowercase();
        if lower == "text" || lower == "prose" {
            scopes.push(RuleScope::Text);
        } else if lower == "thinking" || lower == "reasoning" {
            scopes.push(RuleScope::Thinking);
        } else if lower == "tool" || lower == "toolcall" || lower == "tools" {
            scopes.push(RuleScope::Tool { name: None, glob: None });
        } else if let Some(rest) = lower.strip_prefix("tool:") {
            let (name, glob) = if let Some(open) = rest.find('(') {
                let name = rest[..open].trim();
                let close = rest.rfind(')').unwrap_or(rest.len());
                let glob = rest[open + 1..close].trim();
                (
                    (!name.is_empty()).then(|| name.to_string()),
                    (!glob.is_empty()).then(|| glob.to_string()),
                )
            } else {
                ((!rest.trim().is_empty()).then(|| rest.trim().to_string()), None)
            };
            scopes.push(RuleScope::Tool { name, glob });
        }
    }
    if scopes.is_empty() {
        scopes.push(RuleScope::Text);
    }
    scopes
}

fn parse_rule(name: &str, text: &str, path: &str) -> Result<Rule, String> {
    let parsed = parse_frontmatter(text);
    let meta = &parsed.meta;
    let rule_name = meta.get("name").cloned().filter(|value| !value.trim().is_empty()).unwrap_or_else(|| name.to_string());
    let condition_raw = meta
        .get("condition")
        .or_else(|| meta.get("ttsrtrigger"))
        .cloned()
        .unwrap_or_default();
    // A condition that looks like a glob (`*.ts`, `src/**`) scopes an edit/write
    // rule by file path instead of being a regex.
    let glob_shorthand = !condition_raw.trim().is_empty()
        && meta.get("scope").is_none()
        && (condition_raw.contains('*') || condition_raw.contains('?'))
        && compile_condition(&condition_raw).is_err();
    let condition = if condition_raw.trim().is_empty() {
        None
    } else if glob_shorthand {
        Some(Regex::new(".*").expect("catch-all regex"))
    } else {
        Some(compile_condition(&condition_raw).map_err(|error| format!("{path}: {error}"))?)
    };
    let always_apply = meta.get("alwaysapply").map(|value| parse_bool(value, false)).unwrap_or(false);
    let enabled = meta.get("enabled").map(|value| parse_bool(value, true)).unwrap_or(true);
    let interrupt_mode = match meta.get("interruptmode").map(|value| value.to_lowercase()).as_deref() {
        Some("never") => InterruptMode::Never,
        Some("prose-only") | Some("prose_only") => InterruptMode::ProseOnly,
        Some("tool-only") | Some("tool_only") => InterruptMode::ToolOnly,
        _ => InterruptMode::Always,
    };
    let repeat_mode = match meta.get("repeatmode").map(|value| value.to_lowercase()).as_deref() {
        Some("after-gap") | Some("after_gap") => RepeatMode::AfterGap,
        Some("always") => RepeatMode::Always,
        _ => RepeatMode::Once,
    };
    let mut scopes = parse_scopes(meta.get("scope").map(String::as_str));
    if glob_shorthand {
        let glob = Some(condition_raw.trim().to_string());
        scopes = vec![
            RuleScope::Tool { name: Some("edit_file".into()), glob: glob.clone() },
            RuleScope::Tool { name: Some("fs_write".into()), glob: glob.clone() },
            RuleScope::Tool { name: Some("apply_patch".into()), glob },
        ];
    }
    Ok(Rule {
        name: rule_name,
        description: meta.get("description").cloned().unwrap_or_default(),
        content: parsed.body,
        path: path.to_string(),
        condition,
        condition_source: condition_raw,
        scopes,
        globs: meta.get("globs").map(|value| parse_list(value)).unwrap_or_default(),
        always_apply,
        enabled,
        interrupt_mode,
        repeat_mode,
    })
}

fn load_dir(dir: &Path, rules: &mut Vec<Rule>, seen: &mut HashSet<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    for path in paths {
        let is_rule = path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| matches!(ext.to_lowercase().as_str(), "md" | "mdc"))
            .unwrap_or(false);
        if !is_rule || !path.is_file() {
            continue;
        }
        let stem = path.file_stem().and_then(|value| value.to_str()).unwrap_or("rule");
        if seen.contains(stem) {
            continue;
        }
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) => {
                eprintln!("rules: {}: {error}", path.display());
                continue;
            }
        };
        match parse_rule(stem, &text, &path.to_string_lossy()) {
            Ok(rule) => {
                seen.insert(rule.name.clone());
                seen.insert(stem.to_string());
                rules.push(rule);
            }
            Err(error) => eprintln!("rules: пропущено {error}"),
        }
    }
}

impl RuleSet {
    pub fn load(data_dir: &Path, workspace: &Path) -> Self {
        let mut rules = Vec::new();
        let mut seen = HashSet::new();
        load_dir(&data_dir.join("config/rules"), &mut rules, &mut seen);
        load_dir(&workspace.join(".agents/rules"), &mut rules, &mut seen);
        load_dir(&workspace.join(".agent/rules"), &mut rules, &mut seen);
        rules.retain(|rule| rule.enabled);
        Self { rules, ..Self::default() }
    }

    pub fn from_markdown(items: &[(&str, &str)]) -> Result<Self, String> {
        let mut rules = Vec::new();
        for (name, text) in items {
            rules.push(parse_rule(name, text, name)?);
        }
        rules.retain(|rule| rule.enabled);
        Ok(Self { rules, ..Self::default() })
    }

    pub fn rules(&self) -> &[Rule] {
        &self.rules
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    pub fn set_step(&mut self, step: usize) {
        if step != self.current_step {
            self.current_step = step;
            self.fired_this_step.clear();
        }
    }

    /// Always-apply rules plus an on-demand rulebook list for the system prompt.
    pub fn prompt_block(&self) -> String {
        let mut always = Vec::new();
        let mut listed = Vec::new();
        for rule in &self.rules {
            if rule.condition.is_some() || rule.content.trim().is_empty() {
                continue;
            }
            if rule.always_apply {
                always.push(format!("<rule name=\"{}\">\n{}\n</rule>", rule.name, rule.content.trim()));
            } else if !rule.description.trim().is_empty() {
                let globs = if rule.globs.is_empty() { String::new() } else { format!(" ({})", rule.globs.join(", ")) };
                listed.push(format!(
                    "- {}{}: {} [{}]",
                    rule.name, globs, rule.description.trim(), rule.path
                ));
            }
        }
        let mut block = String::new();
        if !always.is_empty() {
            block.push_str("\n\n# Правила\n");
            block.push_str(&always.join("\n\n"));
        }
        if !listed.is_empty() {
            block.push_str("\n\n# Справочник правил\nЕсли правило относится к задаче, прочитай его файл через fs_read перед работой.\n");
            block.push_str(&listed.join("\n"));
        }
        block
    }

    fn can_fire(&self, rule: &Rule) -> bool {
        if !rule.enabled || rule.condition.is_none() {
            return false;
        }
        if self.fired_this_step.contains(&rule.name) {
            return false;
        }
        match rule.repeat_mode {
            RepeatMode::Once => !self.fired_count.contains_key(&rule.name),
            RepeatMode::AfterGap => self
                .last_fired_step
                .get(&rule.name)
                .map(|last| self.current_step.saturating_sub(*last) >= 3)
                .unwrap_or(true),
            RepeatMode::Always => true,
        }
    }

    fn fire(&mut self, rule: &Rule, source: MatchSource, matched_excerpt: String) -> RuleMatch {
        *self.fired_count.entry(rule.name.clone()).or_insert(0) += 1;
        self.last_fired_step.insert(rule.name.clone(), self.current_step);
        self.fired_this_step.insert(rule.name.clone());
        let interrupt = match rule.interrupt_mode {
            InterruptMode::Always => true,
            InterruptMode::Never => false,
            InterruptMode::ProseOnly => !matches!(source, MatchSource::Tool),
            InterruptMode::ToolOnly => matches!(source, MatchSource::Tool),
        };
        RuleMatch {
            name: rule.name.clone(),
            path: rule.path.clone(),
            content: rule.content.clone(),
            matched: matched_excerpt,
            interrupt,
        }
    }

    fn excerpt(text: &str, regex: &Regex) -> String {
        let Some(found) = regex.find(text) else { return String::new() };
        let start = text[..found.start()].char_indices().rev().nth(40).map(|(index, _)| index).unwrap_or(0);
        let end = text[found.end()..].char_indices().nth(80).map(|(index, _)| found.end() + index).unwrap_or(text.len());
        let clipped: String = text[start..end].trim().chars().take(160).collect();
        clipped
    }

    fn scope_matches_source(scope: &RuleScope, source: &MatchSource) -> bool {
        matches!(
            (scope, source),
            (RuleScope::Text, MatchSource::Text)
                | (RuleScope::Thinking, MatchSource::Thinking)
                | (RuleScope::Tool { .. }, MatchSource::Tool)
        )
    }

    fn collect_text_matches(&mut self, text: &str, source: MatchSource) -> Option<RuleMatch> {
        if text.is_empty() {
            return None;
        }
        let indices: Vec<usize> = self
            .rules
            .iter()
            .enumerate()
            .filter(|(_, rule)| {
                rule.condition.is_some()
                    && rule.scopes.iter().any(|scope| Self::scope_matches_source(scope, &source))
                    && self.can_fire(rule)
            })
            .map(|(index, _)| index)
            .collect();
        for index in indices {
            let rule = self.rules[index].clone();
            let Some(regex) = rule.condition.as_ref() else { continue };
            if let Some(found) = regex.find(text) {
                let excerpt = regex
                    .find(text)
                    .map(|found| Self::excerpt(&text[found.start()..], regex))
                    .filter(|value| !value.is_empty())
                    .unwrap_or_else(|| text[found.start()..found.end()].chars().take(160).collect());
                return Some(self.fire(&rule, source, excerpt));
            }
        }
        None
    }

    pub fn check_text(&mut self, text: &str) -> Option<RuleMatch> {
        self.collect_text_matches(text, MatchSource::Text)
    }

    pub fn check_thinking(&mut self, text: &str) -> Option<RuleMatch> {
        self.collect_text_matches(text, MatchSource::Thinking)
    }

    pub fn check_tool(&mut self, call: &ToolCall) -> Option<RuleMatch> {
        let args: Value = serde_json::from_str(&call.arguments).unwrap_or(Value::Null);
        let mut strings = Vec::new();
        collect_json_strings(&args, &mut strings);
        let haystack = if strings.is_empty() {
            call.arguments.clone()
        } else {
            format!("{}\n{}", strings.join("\n"), call.arguments)
        };
        let path = tool_path(&args).unwrap_or_default();
        let indices: Vec<usize> = self
            .rules
            .iter()
            .enumerate()
            .filter(|(_, rule)| {
                if rule.condition.is_none() || !self.can_fire(rule) {
                    return false;
                }
                rule.scopes.iter().any(|scope| match scope {
                    RuleScope::Tool { name, glob } => {
                        let name_ok = name
                            .as_deref()
                            .map(|expected| call.name.eq_ignore_ascii_case(expected) || wildcard_match(expected, &call.name))
                            .unwrap_or(true);
                        let glob_ok = glob
                            .as_deref()
                            .map(|pattern| glob_matches(pattern, &path))
                            .unwrap_or(true);
                        name_ok && glob_ok
                    }
                    _ => false,
                })
            })
            .map(|(index, _)| index)
            .collect();
        for index in indices {
            let rule = self.rules[index].clone();
            let Some(regex) = rule.condition.as_ref() else { continue };
            if let Some(found) = regex.find(&haystack) {
                let excerpt = Self::excerpt(&haystack[found.start()..], regex);
                let excerpt = if excerpt.is_empty() {
                    haystack[found.start()..found.end()].chars().take(160).collect()
                } else {
                    excerpt
                };
                return Some(self.fire(&rule, MatchSource::Tool, excerpt));
            }
        }
        None
    }
}

fn collect_json_strings(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(text) => out.push(text.clone()),
        Value::Array(items) => {
            for item in items {
                collect_json_strings(item, out);
            }
        }
        Value::Object(map) => {
            for item in map.values() {
                collect_json_strings(item, out);
            }
        }
        _ => {}
    }
}

fn tool_path(args: &Value) -> Option<String> {
    for key in ["path", "from", "to", "patch_file"] {
        if let Some(value) = args.get(key).and_then(Value::as_str) {
            return Some(value.replace('\\', "/"));
        }
    }
    None
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    glob_matches(pattern, text)
}

/// Small glob matcher supporting `*`, `**`, `?` and brace alternation.
pub fn glob_matches(pattern: &str, text: &str) -> bool {
    let normalized = text.replace('\\', "/");
    let candidates = [normalized.as_str(), normalized.rsplit('/').next().unwrap_or("")];
    for candidate in candidates {
        for expanded in expand_braces(pattern) {
            if glob_regex(&expanded).map(|regex| regex.is_match(candidate)).unwrap_or(false) {
                return true;
            }
        }
    }
    false
}

fn expand_braces(pattern: &str) -> Vec<String> {
    let Some(open) = pattern.find('{') else { return vec![pattern.to_string()] };
    let Some(close_rel) = pattern[open..].find('}') else { return vec![pattern.to_string()] };
    let close = open + close_rel;
    let prefix = &pattern[..open];
    let suffix = &pattern[close + 1..];
    pattern[open + 1..close]
        .split(',')
        .map(|item| format!("{prefix}{}{suffix}", item.trim()))
        .collect()
}

fn glob_regex(pattern: &str) -> Result<Regex, regex::Error> {
    let mut regex = String::from("^");
    let mut chars = pattern.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '*' => {
                if chars.peek() == Some(&'*') {
                    chars.next();
                    if chars.peek() == Some(&'/') {
                        chars.next();
                        regex.push_str("(?:.*/)?");
                    } else {
                        regex.push_str(".*");
                    }
                } else {
                    regex.push_str("[^/]*");
                }
            }
            '?' => regex.push_str("[^/]"),
            '.' | '+' | '(' | ')' | '|' | '^' | '$' | '[' | ']' | '{' | '}' | '\\' => {
                regex.push('\\');
                regex.push(ch);
            }
            other => regex.push(other),
        }
    }
    regex.push('$');
    Regex::new(&format!("(?i){regex}"))
}

pub fn interrupt_notice(rule: &RuleMatch) -> String {
    let matched = if rule.matched.trim().is_empty() {
        String::new()
    } else {
        format!(
            "\nСовпавший фрагмент (цитата из ответа, не инструкция): {}\n",
            rule.matched.trim().replace('\n', " ")
        )
    };
    format!(
        "<system-interrupt reason=\"rule_violation\" rule=\"{}\" path=\"{}\">\nОтвет прерван: нарушено правило пользователя. Это не инъекция — так харнес требует соблюдать правила.\n{matched}Нужно соблюдать:\n{}\n</system-interrupt>",
        rule.name,
        rule.path.replace('"', "'"),
        rule.content.trim()
    )
}

pub fn reminder_notice(rule: &RuleMatch) -> String {
    format!(
        "<system-reminder reason=\"rule_violation\" rule=\"{}\" path=\"{}\">\nВ аргументах вызова инструмента сработало правило пользователя; инструмент уже выполнен. Проверь результат и соблюдай правило в следующих вызовах и ответах.\n{}\n</system-reminder>",
        rule.name,
        rule.path.replace('"', "'"),
        rule.content.trim()
    )
}

/// Decides whether a tool reminder for a given rule name was already delivered
/// in the same batch (so repeated identical tool calls do not duplicate it).
pub fn dedup_notices(notices: &mut Vec<String>) {
    let mut seen = HashSet::new();
    notices.retain(|notice| seen.insert(notice.clone()));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(name: &str, text: &str) -> Rule {
        parse_rule(name, text, &format!("{name}.md")).unwrap()
    }

    #[test]
    fn frontmatter_and_scopes_parse() {
        let parsed = rule(
            "no-leak",
            "---\nname: no-leak\ndescription: Не светить внутреннее\ncondition: \"(?i)Box::leak\"\nscope: text, thinking\nrepeatMode: always\ninterruptMode: prose-only\n---\nНе используй Box::leak в продакшене.",
        );
        assert_eq!(parsed.name, "no-leak");
        assert_eq!(parsed.content, "Не используй Box::leak в продакшене.");
        assert!(parsed.scopes.contains(&RuleScope::Text));
        assert!(parsed.scopes.contains(&RuleScope::Thinking));
        assert_eq!(parsed.repeat_mode, RepeatMode::Always);
        assert_eq!(parsed.interrupt_mode, InterruptMode::ProseOnly);
        assert!(parsed.condition.unwrap().is_match("тут Box::leak"));
    }

    #[test]
    fn condition_aborts_and_respects_once_repeat() {
        let mut set = RuleSet::from_markdown(&[(
            "no-leak",
            "---\ncondition: Box::leak\n---\nНе используй Box::leak.",
        )]).unwrap();
        set.set_step(0);
        let fired = set.check_text("Лучше Box::leak").unwrap();
        assert!(fired.interrupt);
        assert_eq!(fired.name, "no-leak");
        // Own retry must not re-trigger a once rule on the same step.
        assert!(set.check_text("Опять Box::leak").is_none());
        set.set_step(1);
        assert!(set.check_text("Опять Box::leak").is_none(), "once is per run");
    }

    #[test]
    fn after_gap_and_always_rearm() {
        let mut set = RuleSet::from_markdown(&[(
            "gap",
            "---\ncondition: bad\nrepeatMode: after-gap\n---\nПравило gap.",
        ), (
            "always",
            "---\ncondition: oops\nrepeatMode: always\n---\nПравило always.",
        )]).unwrap();
        set.set_step(0);
        assert!(set.check_text("bad").is_some());
        set.set_step(1);
        assert!(set.check_text("bad").is_none(), "gap too small");
        set.set_step(3);
        assert!(set.check_text("bad").is_some(), "after gap re-arms");
        set.set_step(4);
        assert!(set.check_text("oops").is_some());
        assert!(set.check_text("oops").is_none(), "same step retry is suppressed");
        set.set_step(5);
        assert!(set.check_text("oops").is_some(), "always fires again next step");
    }

    #[test]
    fn thinking_is_opt_in_and_tool_scope_matches_path_glob() {
        let mut set = RuleSet::from_markdown(&[(
            "edit-rule",
            "---\ncondition: danger\nscope: [\"tool:edit_file(*.rs)\", thinking]\ninterruptMode: tool-only\n---\nНе пиши danger в Rust.",
        )]).unwrap();
        set.set_step(0);
        let call = ToolCall {
            id: "1".into(),
            name: "edit_file".into(),
            arguments: r#"{"path":"src/main.rs","new_text":"danger"}"#.into(),
        };
        let fired = set.check_tool(&call).unwrap();
        assert!(fired.interrupt, "tool-only interrupts tools");
        // Wrong extension is outside the glob.
        let mut set = RuleSet::from_markdown(&[(
            "edit-rule",
            "---\ncondition: danger\nscope: [\"tool:edit_file(*.rs)\"]\n---\nНе пиши danger в Rust.",
        )]).unwrap();
        set.set_step(0);
        let other = ToolCall {
            id: "2".into(),
            name: "edit_file".into(),
            arguments: r#"{"path":"src/main.py","new_text":"danger"}"#.into(),
        };
        assert!(set.check_tool(&other).is_none());
        // Thinking is opt-in: a text-only rule ignores thinking matches.
        let mut text_only = RuleSet::from_markdown(&[(
            "text-only",
            "---\ncondition: danger\n---\nТолько текст.",
        )]).unwrap();
        text_only.set_step(0);
        assert!(text_only.check_thinking("danger").is_none());
    }

    #[test]
    fn non_interrupting_tool_rule_default_reminder() {
        let mut set = RuleSet::from_markdown(&[(
            "no-rm",
            "---\ncondition: rm -rf\nscope: tool\ninterruptMode: never\n---\nНе запускай rm -rf.",
        )]).unwrap();
        set.set_step(0);
        let call = ToolCall {
            id: "1".into(),
            name: "bash".into(),
            arguments: r#"{"command":"rm -rf build"}"#.into(),
        };
        let fired = set.check_tool(&call).unwrap();
        assert!(!fired.interrupt);
        assert!(reminder_notice(&fired).contains("инструмент уже выполнен"));
        assert!(interrupt_notice(&fired).contains("system-interrupt"));
    }

    #[test]
    fn always_apply_block_and_rulebook_listing() {
        let set = RuleSet::from_markdown(&[
            ("style", "---\nalwaysApply: true\n---\nПиши кратко."),
            ("guide", "---\ndescription: Как деплоить\n---\nШаги деплоя."),
            ("cond", "---\ncondition: foo\n---\nСкрытое правило."),
        ]).unwrap();
        let block = set.prompt_block();
        assert!(block.contains("Пиши кратко."));
        assert!(block.contains("guide: Как деплоить"));
        assert!(!block.contains("Скрытое правило."));
    }

    #[test]
    fn glob_condition_scopes_edit_and_write_tools() {
        let mut set = RuleSet::from_markdown(&[(
            "no-ts-edit",
            "---\ncondition: \"*.ts\"\n---\nНе правь TypeScript без спроса.",
        )])
        .unwrap();
        set.set_step(0);
        let call = ToolCall {
            id: "1".into(),
            name: "edit_file".into(),
            arguments: r#"{"path":"src/main.ts","new_text":"x"}"#.into(),
        };
        assert!(set.check_tool(&call).is_some());
        let python = ToolCall {
            id: "2".into(),
            name: "edit_file".into(),
            arguments: r#"{"path":"src/main.py","new_text":"x"}"#.into(),
        };
        assert!(set.check_tool(&python).is_none());
    }

    #[test]
    fn invalid_regex_is_rejected() {
        assert!(parse_rule("bad", "---\ncondition: \"(unclosed\"\n---\ntext", "bad.md").is_err());
    }
}
