//! Visible task plan, ported from `Services/TodoStore.swift`.
//!
//! The plan is stored as a normalized JSON array `[{text, status, evidence}]` in
//! `todos.payload` (id = 1). The table schema stays unchanged.

use crate::storage::Storage;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    pub text: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TodoOutcome {
    pub demoted: Vec<String>,
    pub done_without_evidence: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct TodoStore {
    pub items: Vec<TodoItem>,
    /// True when the plan survived from a previous turn.
    pub carried_over: bool,
}

impl TodoStore {
    pub fn load(storage: &Storage) -> Self {
        let raw = storage
            .get_todo()
            .ok()
            .flatten()
            .map(|todo| todo.payload)
            .unwrap_or_else(|| "[]".into());
        let list: Vec<Value> = serde_json::from_str(&raw).unwrap_or_default();
        let items = list
            .into_iter()
            .filter_map(|entry| {
                let text = entry.get("text")?.as_str()?.to_string();
                let status = normalize_status(
                    entry.get("status").and_then(Value::as_str).unwrap_or("pending"),
                )
                .unwrap_or_else(|| "pending".into());
                let evidence = entry
                    .get("evidence")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string);
                Some(TodoItem { text, status, evidence })
            })
            .collect();
        Self { items, carried_over: false }
    }

    pub fn open_items(&self) -> Vec<&TodoItem> {
        self.items
            .iter()
            .filter(|item| item.status == "pending" || item.status == "active")
            .collect()
    }

    pub fn open_count(&self) -> usize {
        self.open_items().len()
    }

    /// How long the loop may go without a plan update before it gets a reminder.
    pub fn nudge_threshold(&self) -> usize {
        (self.open_count() * 2).max(4)
    }

    pub fn summary(&self) -> String {
        if self.items.is_empty() {
            return "План пуст.".into();
        }
        let mut lines = Vec::new();
        if self.carried_over {
            lines.push("(перенесено из прошлого хода)".into());
        }
        for item in &self.items {
            let mark = match item.status.as_str() {
                "done" => "[x]",
                "active" => "[~]",
                "cancelled" => "[-]",
                _ => "[ ]",
            };
            let mut line = format!("{mark} {}", item.text);
            if let Some(evidence) = item.evidence.as_deref().filter(|value| !value.is_empty()) {
                let clipped: String = evidence.chars().take(120).collect();
                line.push_str(&format!(" — {clipped}"));
            }
            lines.push(line);
        }
        lines.join("\n")
    }

    pub fn begin_turn(&mut self) {
        self.carried_over = !self.open_items().is_empty();
    }

    pub fn clear_if_finished(&mut self, storage: &Storage) -> Result<(), String> {
        if self.open_items().is_empty() && !self.items.is_empty() {
            self.items.clear();
            self.carried_over = false;
            self.persist(storage)?;
        }
        Ok(())
    }

    pub fn clear(&mut self, storage: &Storage) -> Result<(), String> {
        self.items.clear();
        self.carried_over = false;
        self.persist(storage)
    }

    fn persist(&self, storage: &Storage) -> Result<(), String> {
        let payload = serde_json::to_string(&self.items).unwrap_or_else(|_| "[]".into());
        storage.set_todo(&payload).map_err(|error| error.to_string())?;
        Ok(())
    }

    pub fn set_json(&mut self, storage: &Storage, json: &Value) -> Result<TodoOutcome, String> {
        if let Some(list) = json.as_array() {
            return self.set_entries(storage, list);
        }
        if let Some(object) = json.as_object()
            && let Some(list) = object
                .get("items")
                .or_else(|| object.get("todos"))
                .or_else(|| object.get("tasks"))
                .and_then(Value::as_array)
        {
            return self.set_entries(storage, list);
        }
        Err("Неизвестный статус «payload» у шага 1. Допустимы: pending, active, done, cancelled.".into())
    }

    pub fn set_entries(&mut self, storage: &Storage, entries: &[Value]) -> Result<TodoOutcome, String> {
        let mut parsed: Vec<TodoItem> = Vec::new();
        for entry in entries {
            if let Some(text) = entry.as_str() {
                let text = text.trim();
                if text.is_empty() {
                    continue;
                }
                parsed.push(TodoItem {
                    text: text.to_string(),
                    status: "pending".into(),
                    evidence: None,
                });
                continue;
            }
            let text = ["text", "content", "title", "task", "description"]
                .iter()
                .find_map(|key| entry.get(*key).and_then(Value::as_str))
                .map(str::to_string);
            let Some(text) = text.filter(|value| !value.trim().is_empty()) else {
                continue;
            };
            let raw_status = ["status", "state"]
                .iter()
                .find_map(|key| entry.get(*key).and_then(Value::as_str))
                .unwrap_or("pending");
            let position = parsed.len() + 1;
            let Some(status) = normalize_status(raw_status) else {
                return Err(format!(
                    "Неизвестный статус «{raw_status}» у шага {position}. Допустимы: pending, active, done, cancelled."
                ));
            };
            let evidence = entry
                .get("evidence")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
            parsed.push(TodoItem { text, status, evidence });
        }
        self.items = parsed;
        self.carried_over = false;
        let outcome = self.normalize();
        self.persist(storage)?;
        Ok(outcome)
    }

    pub fn update(&mut self, storage: &Storage, entries: &[Value]) -> Result<TodoOutcome, String> {
        for entry in entries {
            let raw_index = entry
                .get("index")
                .or_else(|| entry.get("id"))
                .or_else(|| entry.get("position"));
            let index = raw_index.and_then(coerce_int).unwrap_or(0);
            let invalid = || {
                format!(
                    "Нет шага {index}: индексы 1…{} считаются с единицы.",
                    self.items.len().max(1)
                )
            };
            if index < 1 || index as usize > self.items.len() {
                return Err(invalid());
            }
            let position = index as usize - 1;
            if let Some(raw_status) = entry.get("status").and_then(Value::as_str) {
                let Some(status) = normalize_status(raw_status) else {
                    return Err(format!(
                        "Неизвестный статус «{raw_status}» у шага {index}. Допустимы: pending, active, done, cancelled."
                    ));
                };
                self.items[position].status = status;
            }
            if let Some(evidence) = entry.get("evidence").and_then(Value::as_str) {
                let trimmed = evidence.trim();
                self.items[position].evidence = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                };
            }
        }
        let outcome = self.normalize();
        self.persist(storage)?;
        Ok(outcome)
    }

    pub fn complete(&mut self, storage: &Storage, indices: &[Value]) -> Result<TodoOutcome, String> {
        let entries: Vec<Value> = indices
            .iter()
            .map(|value| serde_json::json!({"index": value, "status": "done"}))
            .collect();
        self.update(storage, &entries)
    }

    fn normalize(&mut self) -> TodoOutcome {
        let mut outcome = TodoOutcome::default();
        let mut active_index: Option<usize> = None;
        for index in 0..self.items.len() {
            if self.items[index].status != "active" {
                continue;
            }
            if let Some(previous) = active_index {
                self.items[previous].status = "pending".into();
                outcome.demoted.push(self.items[previous].text.clone());
            }
            active_index = Some(index);
        }
        outcome.done_without_evidence = self
            .items
            .iter()
            .filter(|item| {
                item.status == "done"
                    && item.evidence.as_deref().map(str::trim).unwrap_or("").is_empty()
            })
            .map(|item| item.text.clone())
            .collect();
        outcome
    }

    pub fn nudge(&self, calls_since_update: usize) -> Option<String> {
        if calls_since_update < self.nudge_threshold() {
            return None;
        }
        let open = self.open_items();
        if open.is_empty() {
            return None;
        }
        let active: Vec<&TodoItem> = self
            .items
            .iter()
            .filter(|item| item.status == "active")
            .collect();
        let current = active.first().map(|item| item.text.as_str()).unwrap_or(&open[0].text);
        let mut note = format!(
            "[напоминание: {calls_since_update} вызовов без обновления плана"
        );
        if active.len() > 1 {
            note.push_str(&format!("; активных шагов {} — оставь один", active.len()));
        }
        note.push_str(&format!(
            "; открыт шаг «{current}» — отметь прогресс через todowrite]"
        ));
        Some(note)
    }
}

pub fn normalize_status(raw: &str) -> Option<String> {
    let normalized = raw.trim().to_lowercase();
    let status = match normalized.as_str() {
        "done" | "completed" | "complete" | "finished" | "готово" | "сделано" => "done",
        "active" | "in_progress" | "in-progress" | "doing" | "current" | "в работе" => "active",
        "cancelled" | "canceled" | "skipped" | "abandoned" | "dropped" | "отменено" | "отменён" | "брошено" => "cancelled",
        "pending" | "todo" | "open" | "waiting" | "ожидает" | "в очереди" => "pending",
        _ => return None,
    };
    Some(status.into())
}

fn coerce_int(value: &Value) -> Option<i64> {
    if let Some(number) = value.as_i64() {
        return Some(number);
    }
    if let Some(number) = value.as_u64() {
        return i64::try_from(number).ok();
    }
    if let Some(number) = value.as_f64() {
        return Some(number as i64);
    }
    if let Some(text) = value.as_str() {
        return text.trim().parse::<i64>().ok();
    }
    None
}

/// Tool implementation for `todowrite`: returns the human-readable response and
/// the carried-over flag that the next tool call in this turn should see.
pub fn tool_todowrite(
    storage: &Storage,
    args: &Value,
    carried_over: bool,
) -> Result<(String, bool), String> {
    let mut store = TodoStore::load(storage);
    store.carried_over = carried_over;
    let op = args.get("op").and_then(Value::as_str).unwrap_or("").trim().to_lowercase();
    if op == "view" {
        let summary = if store.items.is_empty() { "План пуст.".into() } else { store.summary() };
        return Ok((summary, carried_over && !store.items.is_empty()));
    }
    let outcome = if op == "append" {
        let raw_items = args
            .get("items")
            .or_else(|| args.get("tasks"))
            .and_then(Value::as_array)
            .ok_or("append: нужен массив items")?;
        if raw_items.is_empty() {
            return Err("append: нужен непустой массив items".into());
        }
        let mut additions: Vec<String> = Vec::new();
        for entry in raw_items {
            let text = entry
                .as_str()
                .or_else(|| entry.get("text").and_then(Value::as_str))
                .or_else(|| entry.get("content").and_then(Value::as_str))
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or("append: у каждого пункта нужен текст")?;
            if store.items.iter().any(|item| item.text.eq_ignore_ascii_case(text))
                || additions.iter().any(|item| item.eq_ignore_ascii_case(text))
            {
                return Err(format!("append: задача «{text}» уже есть в плане"));
            }
            additions.push(text.to_string());
        }
        for text in additions {
            store.items.push(TodoItem { text, status: "pending".into(), evidence: None });
        }
        let outcome = store.normalize();
        store.persist(storage)?;
        outcome
    } else if op == "drop" {
        let evidence = args.get("evidence").or_else(|| args.get("reason")).and_then(Value::as_str);
        let target_indices: Vec<Value> = if let Some(indices) = args.get("indices").and_then(Value::as_array) {
            indices.clone()
        } else if let Some(items) = args.get("items").and_then(Value::as_array) {
            items.clone()
        } else if let Some(complete) = args.get("complete").and_then(Value::as_array) {
            complete.clone()
        } else {
            (1..=store.items.len()).map(|index| serde_json::json!(index)).collect()
        };
        if target_indices.is_empty() {
            return Err("drop: не указаны шаги".into());
        }
        let updates: Vec<Value> = target_indices
            .into_iter()
            .map(|index| serde_json::json!({"index": index, "status": "cancelled", "evidence": evidence}))
            .collect();
        store.update(storage, &updates)?
    } else if let Some(updates) = args
        .get("update")
        .or_else(|| args.get("updates"))
        .and_then(Value::as_array)
    {
        store.update(storage, updates)?
    } else if let Some(complete) = args.get("complete") {
        let indices = complete.as_array().ok_or(
            "complete: нужен массив номеров шагов, считая с единицы",
        )?;
        if indices.is_empty() {
            return Err("complete: нужен массив номеров шагов, считая с единицы".into());
        }
        store.complete(storage, indices)?
    } else {
        let payload = args
            .get("items")
            .or_else(|| args.get("todos"))
            .or_else(|| args.get("tasks"))
            .unwrap_or(args);
        store.set_json(storage, payload)?
    };
    let carried = store.carried_over;
    if store.items.is_empty() {
        return Ok(("План очищен.".into(), false));
    }
    let mut notes = Vec::new();
    if !outcome.demoted.is_empty() {
        notes.push(format!(
            "Активным оставлен последний шаг; в pending переведены: {}",
            outcome.demoted.join(", ")
        ));
    }
    if !outcome.done_without_evidence.is_empty() {
        notes.push(format!(
            "Отмечены done без evidence: {}. Для проверяемых шагов добавь evidence, что именно сделано.",
            outcome.done_without_evidence.join(", ")
        ));
    }
    let suffix = if notes.is_empty() {
        String::new()
    } else {
        format!("\n\n{}", notes.join("\n"))
    };
    Ok((format!("План обновлён:\n{}{}", store.summary(), suffix), carried))
}

pub fn tool_todo_read(storage: &Storage, carried_over: bool) -> Result<String, String> {
    let mut store = TodoStore::load(storage);
    store.carried_over = carried_over && !store.items.is_empty();
    Ok(store.summary())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn store() -> (TodoStore, Storage) {
        (TodoStore::default(), Storage::open_in_memory().unwrap())
    }

    #[test]
    fn unknown_status_is_rejected() {
        let (mut todos, storage) = store();
        let error = todos
            .set_entries(&storage, &[json!({"text": "шаг", "status": "готово-почти"})])
            .unwrap_err();
        assert!(error.contains("готово-почти"), "{error}");
    }

    #[test]
    fn status_aliases_trim_and_lowercase() {
        let (mut todos, storage) = store();
        todos
            .set_entries(
                &storage,
                &[
                    json!({"text": "a", "status": " DONE "}),
                    json!({"text": "b", "status": "готово"}),
                    json!({"text": "c", "status": "In-Progress"}),
                ],
            )
            .unwrap();
        let statuses: Vec<&str> = todos.items.iter().map(|item| item.status.as_str()).collect();
        assert_eq!(statuses, vec!["done", "done", "active"]);
    }

    #[test]
    fn only_one_step_stays_active() {
        let (mut todos, storage) = store();
        let outcome = todos
            .set_entries(
                &storage,
                &[
                    json!({"text": "первый", "status": "active"}),
                    json!({"text": "второй", "status": "active"}),
                ],
            )
            .unwrap();
        let statuses: Vec<&str> = todos.items.iter().map(|item| item.status.as_str()).collect();
        assert_eq!(statuses, vec!["pending", "active"]);
        assert_eq!(outcome.demoted, vec!["первый"]);
    }

    #[test]
    fn point_update_and_complete() {
        let (mut todos, storage) = store();
        let items: Vec<Value> = (1..=3)
            .map(|index| json!({"text": format!("шаг {index}"), "status": "pending"}))
            .collect();
        todos.set_entries(&storage, &items).unwrap();
        todos
            .update(
                &storage,
                &[json!({"index": 2, "status": "done", "evidence": "тест прошёл"})],
            )
            .unwrap();
        assert_eq!(todos.items[1].status, "done");
        assert_eq!(todos.items[1].evidence.as_deref(), Some("тест прошёл"));
        assert!(todos.summary().contains("тест прошёл"), "{}", todos.summary());
        todos.complete(&storage, &[json!(3)]).unwrap();
        let statuses: Vec<&str> = todos.items.iter().map(|item| item.status.as_str()).collect();
        assert_eq!(statuses, vec!["pending", "done", "done"]);
        assert!(
            todos
                .update(&storage, &[json!({"index": 9, "status": "done"})])
                .is_err()
        );
    }

    #[test]
    fn done_without_evidence_is_reported() {
        let (mut todos, storage) = store();
        let outcome = todos
            .set_entries(&storage, &[json!({"text": "шаг", "status": "done"})])
            .unwrap();
        assert_eq!(outcome.done_without_evidence, vec!["шаг"]);
    }

    #[test]
    fn plan_survives_until_everything_is_closed() {
        let (mut todos, storage) = store();
        todos
            .set_entries(
                &storage,
                &[
                    json!({"text": "сделано", "status": "done"}),
                    json!({"text": "осталось", "status": "pending"}),
                ],
            )
            .unwrap();
        todos.clear_if_finished(&storage).unwrap();
        assert_eq!(todos.items.len(), 2, "незакрытый план переживает ход");
        todos.begin_turn();
        assert!(
            todos.summary().contains("перенесено из прошлого хода"),
            "{}",
            todos.summary()
        );
        todos.complete(&storage, &[json!(2)]).unwrap();
        todos.clear_if_finished(&storage).unwrap();
        assert!(todos.items.is_empty(), "закрытый план убирается");
    }

    #[test]
    fn nudge_threshold_depends_on_plan_size() {
        let (mut todos, storage) = store();
        let items: Vec<Value> = (1..=10)
            .map(|index| json!({"text": format!("шаг {index}"), "status": "pending"}))
            .collect();
        todos.set_entries(&storage, &items).unwrap();
        assert_eq!(todos.nudge_threshold(), 20);
        todos
            .set_entries(&storage, &[json!({"text": "один", "status": "pending"})])
            .unwrap();
        assert_eq!(todos.nudge_threshold(), 4);
    }

    #[test]
    fn todowrite_items_roundtrip_through_todo_read() {
        let storage = Storage::open_in_memory().unwrap();
        let (response, _) = tool_todowrite(&storage, &json!({"items": [{"text": "a", "status": "active"}]}), false)
            .unwrap();
        assert!(response.contains("План обновлён"));
        assert!(response.contains("[~] a"));
        assert_eq!(tool_todo_read(&storage, false).unwrap(), "[~] a");
        let (_, _) = tool_todowrite(&storage, &json!({"complete": [1]}), false).unwrap();
        assert_eq!(tool_todo_read(&storage, false).unwrap(), "[x] a");
    }
}
