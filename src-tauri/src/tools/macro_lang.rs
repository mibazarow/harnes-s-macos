//! One-line command language for macros, ported from `CommandLanguage.swift`.
//! Every parsed line becomes ordinary `ToolCall`s played through the registry.

use crate::llm::ToolCall;
use crate::tools::catalog::DEFINITIONS;
use serde_json::{json, Map, Value};

pub const MACRO_STEP_LIMIT: usize = 20;
pub const MACRO_OUTPUT_LIMIT: usize = 4000;
pub const MACRO_HELP: &str =
    "Строки по одной: click X,Y | dclick X,Y | rclick X,Y | move X,Y | \
     drag X1,Y1 X2,Y2 | scroll DX DY | type \"текст\" | key combo [xN] | wait 0.5 | \
     highlight X,Y,W,H.";

#[derive(Debug, Clone)]
pub struct MacroStep {
    pub line: usize,
    pub call: ToolCall,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacroParseError {
    pub line: usize,
    pub text: String,
}

pub fn parse_script(script: &str) -> Result<Vec<MacroStep>, MacroParseError> {
    let mut calls = Vec::new();
    let mut counter = 0usize;
    for (index, raw) in script.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("//") {
            continue;
        }
        match parse_line(line, &mut counter) {
            Some(parsed) => {
                for call in parsed {
                    calls.push(MacroStep { line: index + 1, call });
                }
            }
            None => {
                return Err(MacroParseError { line: index + 1, text: line.to_string() });
            }
        }
    }
    Ok(calls)
}

pub fn parse_line(line: &str, counter: &mut usize) -> Option<Vec<ToolCall>> {
    let parts: Vec<&str> = line.splitn(2, char::is_whitespace).collect();
    let command = parts.first()?.to_lowercase();
    let rest = parts.get(1).map(|value| value.trim()).unwrap_or("");
    let make = |counter: &mut usize, name: &str, args: Value| -> Option<ToolCall> {
        *counter += 1;
        Some(ToolCall {
            id: format!("cmd-{}", *counter),
            name: name.into(),
            arguments: serde_json::to_string(&args).ok()?,
        })
    };
    match command.as_str() {
        "click" | "dclick" | "rclick" | "move" => {
            let (x, y) = parse_point(rest)?;
            let action = match command.as_str() {
                "dclick" => "double_click",
                "rclick" => "right_click",
                other => other,
            };
            make(counter, "mouse", json!({"action": action, "x": number(x), "y": number(y)})).map(|c| vec![c])
        }
        "drag" => {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.len() != 2 { return None; }
            let (x, y) = parse_point(parts[0])?;
            let (to_x, to_y) = parse_point(parts[1])?;
            make(counter, "mouse", json!({
                "action": "drag", "x": number(x), "y": number(y),
                "to_x": number(to_x), "to_y": number(to_y)
            })).map(|c| vec![c])
        }
        "scroll" => {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.len() != 2 { return None; }
            let dx = parse_number(parts[0])?;
            let dy = parse_number(parts[1])?;
            make(counter, "mouse", json!({"action": "scroll", "dx": number(dx), "dy": number(dy)})).map(|c| vec![c])
        }
        "type" => {
            let text = parse_quoted(rest)?;
            make(counter, "keyboard", json!({"action": "type", "text": text})).map(|c| vec![c])
        }
        "key" => {
            let (combo, repeat) = parse_key(rest)?;
            let mut calls = Vec::with_capacity(repeat);
            for _ in 0..repeat {
                calls.push(make(counter, "keyboard", json!({"action": "combo", "combo": combo}))?);
            }
            Some(calls)
        }
        "wait" => {
            let seconds = parse_number(rest)?;
            if seconds < 0.0 { return None; }
            make(counter, "__wait", json!({"seconds": seconds})).map(|c| vec![c])
        }
        "highlight" => {
            let parts: Vec<&str> = rest.split(',').map(str::trim).collect();
            if parts.len() != 4 { return None; }
            let x = parse_number(parts[0])?;
            let y = parse_number(parts[1])?;
            let w = parse_number(parts[2])?;
            let h = parse_number(parts[3])?;
            if w <= 0.0 || h <= 0.0 { return None; }
            make(counter, "ui", json!({
                "action": "highlight", "x": number(x), "y": number(y),
                "w": number(w), "h": number(h)
            })).map(|c| vec![c])
        }
        _ => {
            if !is_known_tool(&command) {
                return None;
            }
            let args = parse_generic_args(rest)?;
            make(counter, &command, args).map(|c| vec![c])
        }
    }
}

fn is_known_tool(name: &str) -> bool {
    DEFINITIONS.iter().any(|definition| definition.name == name)
        || crate::tools::extra_definitions().iter().any(|definition| definition.name == name)
        || name.starts_with("mcp__")
}

fn parse_generic_args(rest: &str) -> Option<Value> {
    if rest.trim().is_empty() {
        return Some(json!({}));
    }
    if rest.trim_start().starts_with('{') {
        let value: Value = serde_json::from_str(rest).ok()?;
        return value.is_object().then_some(value);
    }
    let tokens = split_tokens(rest)?;
    let mut object = Map::new();
    for token in tokens {
        let (key, raw) = token.split_once('=')?;
        if key.is_empty() {
            return None;
        }
        let value = if raw.starts_with('"') {
            Value::String(parse_quoted(raw)?)
        } else if raw == "true" {
            Value::Bool(true)
        } else if raw == "false" {
            Value::Bool(false)
        } else if let Ok(number) = raw.parse::<i64>() {
            Value::from(number)
        } else if let Ok(number) = raw.parse::<f64>() {
            number_value(number)
        } else {
            Value::String(raw.to_string())
        };
        object.insert(key.to_string(), value);
    }
    Some(Value::Object(object))
}

fn split_tokens(raw: &str) -> Option<Vec<String>> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut chars = raw.chars().peekable();
    let mut quoted = false;
    let mut escaped = false;
    for ch in chars.by_ref() {
        if escaped {
            current.push('\\');
            current.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '"' {
            quoted = !quoted;
            current.push(ch);
            continue;
        }
        if ch.is_whitespace() && !quoted {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }
    if escaped || quoted {
        return None;
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    Some(tokens)
}

fn parse_point(raw: &str) -> Option<(f64, f64)> {
    let parts: Vec<&str> = raw.split(',').map(str::trim).collect();
    if parts.len() != 2 { return None; }
    Some((parse_number(parts[0])?, parse_number(parts[1])?))
}

fn parse_number(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() { return None; }
    let value: f64 = trimmed.parse().ok()?;
    value.is_finite().then_some(value)
}

fn number(value: f64) -> Value {
    if value == value.round() && value.abs() < i64::MAX as f64 {
        Value::from(value as i64)
    } else {
        number_value(value)
    }
}

fn number_value(value: f64) -> Value {
    serde_json::Number::from_f64(value).map(Value::Number).unwrap_or(Value::Null)
}

fn parse_quoted(raw: &str) -> Option<String> {
    if !raw.starts_with('"') || raw.chars().count() < 2 { return None; }
    let mut result = String::new();
    let mut escaped = false;
    let mut closed = false;
    let chars: Vec<char> = raw.chars().collect();
    for (index, ch) in chars.iter().enumerate().skip(1) {
        if escaped {
            match ch {
                'n' => result.push('\n'),
                '"' => result.push('"'),
                '\\' => result.push('\\'),
                _ => return None,
            }
            escaped = false;
            continue;
        }
        if *ch == '\\' {
            escaped = true;
        } else if *ch == '"' {
            closed = true;
            let tail: String = chars[index + 1..].iter().collect();
            if !tail.trim().is_empty() {
                return None;
            }
            break;
        } else {
            result.push(*ch);
        }
    }
    (closed && !escaped).then_some(result)
}

fn parse_key(raw: &str) -> Option<(String, usize)> {
    let parts: Vec<&str> = raw.split_whitespace().collect();
    match parts.len() {
        1 => valid_key_combo(parts[0]).then(|| (parts[0].to_string(), 1)),
        2 => {
            let repeat_part = parts[1];
            let mut chars = repeat_part.chars();
            if !matches!(chars.next(), Some('x' | 'X')) { return None; }
            let count: usize = chars.as_str().parse().ok()?;
            if count == 0 || count > 100 || !valid_key_combo(parts[0]) { return None; }
            Some((parts[0].to_string(), count))
        }
        _ => None,
    }
}

fn valid_key_combo(combo: &str) -> bool {
    if combo.trim().is_empty() { return false; }
    let parts: Vec<&str> = combo.split('+').collect();
    if parts.iter().any(|part| part.is_empty()) { return false; }
    let modifiers = ["cmd", "command", "ctrl", "control", "alt", "opt", "option", "shift", "meta", "super", "win"];
    let Some((key, mods)) = parts.split_last() else { return false; };
    if !mods.iter().all(|part| modifiers.contains(&part.to_lowercase().as_str())) {
        return false;
    }
    let lower = key.to_lowercase();
    if modifiers.contains(&lower.as_str()) {
        return false;
    }
    let named = [
        "return", "enter", "space", "tab", "escape", "esc", "backspace", "delete", "del",
        "up", "down", "left", "right", "home", "end", "pageup", "pagedown", "insert",
        "f1", "f2", "f3", "f4", "f5", "f6", "f7", "f8", "f9", "f10", "f11", "f12",
    ];
    lower.chars().count() == 1 || named.contains(&lower.as_str())
}

pub fn bounded_macro_output(steps: &[String]) -> String {
    let mut kept: Vec<&str> = Vec::new();
    let mut length = 0usize;
    for step in steps.iter().rev() {
        if length + step.chars().count() > MACRO_OUTPUT_LIMIT && !kept.is_empty() {
            break;
        }
        kept.insert(0, step);
        length += step.chars().count() + 1;
    }
    let hidden = steps.len() - kept.len();
    let text = kept.join("\n");
    if hidden > 0 {
        format!("… пропущено первых шагов: {hidden}\n{text}")
    } else {
        text
    }
}
