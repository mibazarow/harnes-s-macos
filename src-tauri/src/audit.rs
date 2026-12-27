//! Action/UI journal redaction and append-only log helpers ported from
//! `ActionJournal.swift` and `UIActionJournal.swift`.

use crate::storage::{now_iso8601, parse_iso8601, now_epoch_seconds};
use regex::Regex;
use serde_json::Value;
use std::path::Path;
use std::sync::{LazyLock, Mutex};

const SENSITIVE_KEYS: &[&str] = &[
    "value", "token", "password", "passwd", "secret", "api_key", "apikey", "api-key",
    "authorization", "cookie", "set-cookie", "x-api-key", "access_token",
    "refresh_token", "client_secret", "private_key", "session_token",
];

static LOG_LOCK: Mutex<()> = Mutex::new(());

static FREE_TEXT_RULES: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    [
        (r"(?i)(authorization|cookie|set-cookie|x-api-key)\s*[:=]\s*[^\n,}]+", "$1=<redacted>"),
        (r#"(?i)(api[_-]?key|access_token|refresh_token|client_secret|private_key|password|passwd|secret|token)\s*["']?\s*[:=]\s*["']?[^"',}\s]+"#, "$1=<redacted>"),
        (r"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]{8,}", "Bearer <redacted>"),
        (r"\bsk-[A-Za-z0-9_-]{8,}", "<redacted>"),
        (r"\b[A-Fa-f0-9]{32,}\b", "<redacted>"),
        (r"(?i)\b(password|passwd|token|secret|api[_-]?key|пароль|токен|секрет)\b\s*[:=]?\s+[^\s,;]+", "$1 <redacted>"),
        (r"(?i)(--password[= ]|--token[= ])\S+", "$1<redacted>"),
        (r"(?i)\b([A-Z0-9_]*(?:PASSWORD|TOKEN|SECRET|API_KEY)[A-Z0-9_]*)=\S+", "$1=<redacted>"),
        (r"://[^/\s:@]+:[^/\s@]+@", "://<redacted>@"),
    ]
    .into_iter()
    .filter_map(|(pattern, replacement)| Regex::new(pattern).ok().map(|regex| (regex, replacement)))
    .collect()
});

fn secret_value_re() -> &'static Regex {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)(["']?value["']?\s*[:=]\s*["']?)[^"',}\s]+"#).unwrap()
    });
    &RE
}

pub fn sanitized_arguments(tool: &str, args: &str) -> String {
    let Ok(mut value) = serde_json::from_str::<Value>(args) else { return args.to_string() };
    let Some(object) = value.as_object_mut() else { return args.to_string() };
    let action = object.get("action").and_then(Value::as_str).unwrap_or("").to_lowercase();
    let has_text = object.contains_key("text");
    let replace_text = match tool {
        "keyboard" => action == "type" || has_text,
        "ui" => ["type", "set_value", "press"].contains(&action.as_str()),
        "clipboard" => action == "write" || has_text,
        _ => false,
    };
    let replace_value = tool == "ui" && ["type", "set_value", "press"].contains(&action.as_str());
    let mut changed = false;
    let mut replace = |key: &str| {
        if let Some(text) = object.get(key).and_then(Value::as_str) {
            let length = text.chars().count();
            object.remove(key);
            object.insert("textLength".into(), Value::from(length));
            changed = true;
        }
    };
    if replace_text {
        replace("text");
    }
    if replace_value {
        replace("value");
    }
    if changed {
        serde_json::to_string(&value).unwrap_or_else(|_| args.to_string())
    } else {
        args.to_string()
    }
}

fn redact_json_value(value: &mut Value, tool: &str) {
    match value {
        Value::Object(map) => {
            for (key, entry) in map.iter_mut() {
                let lower = key.to_lowercase();
                if SENSITIVE_KEYS.contains(&lower.as_str()) || (tool == "secret_save" && lower == "value") {
                    *entry = Value::String("<redacted>".into());
                } else {
                    redact_json_value(entry, tool);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_json_value(item, tool);
            }
        }
        _ => {}
    }
}

fn redact_json(text: &str, tool: &str) -> String {
    let Ok(mut value) = serde_json::from_str::<Value>(text) else { return text.to_string() };
    if !value.is_object() && !value.is_array() {
        return text.to_string();
    }
    redact_json_value(&mut value, tool);
    serde_json::to_string(&value).unwrap_or_else(|_| text.to_string())
}

pub fn redact_free_text(text: &str) -> String {
    let mut value = text.to_string();
    for (regex, replacement) in FREE_TEXT_RULES.iter() {
        value = regex.replace_all(&value, *replacement).to_string();
    }
    value
}

pub fn scrub(text: &str, tool: Option<&str>, limit: usize) -> String {
    let mut value = redact_free_text(text);
    if tool == Some("secret_save") {
        value = secret_value_re().replace_all(&value, "${1}<redacted>").to_string();
    }
    value.chars().take(limit).collect()
}

pub fn summary(tool: &str, args: &str) -> String {
    let sanitized = sanitized_arguments(tool, args);
    let mut text = redact_free_text(&redact_json(&sanitized, tool));
    if tool == "secret_save" {
        text = secret_value_re().replace_all(&text, "${1}<redacted>").to_string();
    }
    text = text.replace('\n', " ");
    text.chars().take(200).collect()
}

pub fn append_log(data_dir: &Path, file: &str, line: &str) {
    let directory = data_dir.join("logs");
    if std::fs::create_dir_all(&directory).is_err() {
        return;
    }
    let _guard = LOG_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let path = directory.join(file);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        if let Ok(mut handle) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&path)
        {
            use std::io::Write;
            let _ = writeln!(handle, "{line}");
        }
    }
    #[cfg(not(unix))]
    {
        if let Ok(mut handle) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            use std::io::Write;
            let _ = writeln!(handle, "{line}");
        }
    }
}

pub fn log_latency(data_dir: &Path, line: &str) {
    append_log(data_dir, "latency.log", &format!("{} {line}", now_iso8601()));
}

pub fn log_ui_action(data_dir: &Path, tool: &str, args: &str, is_error: bool, output: &str) {
    let action = serde_json::from_str::<Value>(args).ok()
        .and_then(|value| value.get("action").and_then(Value::as_str).map(str::to_lowercase))
        .unwrap_or_default();
    let head = if tool == "clipboard" {
        format!("буфер: {} символов (текст не журналируется)", output.chars().count())
    } else if (tool == "keyboard" || tool == "ui") && ["type", "set_value", "press"].contains(&action.as_str()) {
        if is_error { scrub(output, Some(tool), 200) } else { "ok".into() }
    } else {
        scrub(output, Some(tool), 200)
    };
    let entry = serde_json::json!({
        "at": now_iso8601(),
        "tool": tool,
        "args": summary(tool, args),
        "result": if is_error { "error" } else { "ok" },
        "head": head,
    });
    if let Ok(line) = serde_json::to_string(&entry) {
        append_log(data_dir, "ui_actions.log", &line);
    }
}

/// Parses ISO8601 or a relative span like `15m`, `2h`, `1d`; returns epoch seconds.
pub fn parse_since(text: &str) -> Option<i64> {
    if let Some(value) = parse_iso8601(text) {
        return Some(value);
    }
    let trimmed = text.trim().to_lowercase();
    let unit = trimmed.chars().last()?;
    let amount: f64 = trimmed[..trimmed.len() - unit.len_utf8()].parse().ok()?;
    let seconds = match unit {
        's' => amount,
        'm' => amount * 60.0,
        'h' => amount * 3_600.0,
        'd' => amount * 86_400.0,
        _ => return None,
    };
    Some(now_epoch_seconds() - seconds as i64)
}

pub fn timestamp_of_line(line: &str) -> i64 {
    let prefix: String = line.chars().take(25).collect();
    let candidate = prefix.split_whitespace().next().unwrap_or("");
    parse_iso8601(candidate).unwrap_or(i64::MIN)
}
