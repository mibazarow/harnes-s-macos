//! 88-tool catalog (exact schemas generated from ToolDefinitions.swift) and the
//! registry/dispatcher. Core file, shell, git, memory, secret, schedule, skill and
//! platform tools run on the shared schema; OS-specific ones go through PlatformOps.

pub mod catalog;
pub mod portable;

use crate::context::ToolSchema;
use crate::embeddings::{Embedder, EmbeddingsService};
use crate::llm::ToolCall;
use crate::memory::{MemoryService, SearchFilter};
use crate::platform;
use crate::storage::repo::{Artifact, MemoryInput, NewMessage};
use crate::storage::Storage;
use catalog::{Exposure, DEFINITIONS};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ToolResult {
    pub output: String,
    pub is_error: bool,
}

impl ToolResult {
    pub fn ok(output: impl Into<String>) -> Self { Self { output: output.into(), is_error: false } }
    pub fn err(output: impl Into<String>) -> Self { Self { output: output.into(), is_error: true } }
}

pub struct ToolRegistry {
    pub workspace: PathBuf,
    pub data_dir: PathBuf,
    pub loaded_deferred: HashSet<String>,
    pub embedder: Option<Box<dyn Embedder>>,
    pub browser: portable::BrowserState,
    pub processes: HashMap<String, std::process::Child>,
}

impl ToolRegistry {
    pub fn new(workspace: PathBuf, data_dir: PathBuf) -> Self {
        Self {
            workspace,
            data_dir,
            loaded_deferred: HashSet::new(),
            embedder: Some(crate::embeddings::default_embedder()),
            browser: portable::BrowserState::default(),
            processes: HashMap::new(),
        }
    }

    pub fn definitions() -> &'static [catalog::ToolDef] { DEFINITIONS }

    pub fn find(name: &str) -> Option<&'static catalog::ToolDef> {
        DEFINITIONS.iter().find(|definition| definition.name == name)
    }

    pub fn exposure_counts() -> (usize, usize, usize) {
        let mut core = 0; let mut normal = 0; let mut deferred = 0;
        for definition in DEFINITIONS {
            match definition.exposure {
                Exposure::Core => core += 1,
                Exposure::Normal => normal += 1,
                Exposure::Deferred => deferred += 1,
            }
        }
        (core, normal, deferred)
    }

    pub fn schemas(&self) -> Vec<ToolSchema> {
        DEFINITIONS.iter()
            .filter(|d| d.exposure != Exposure::Deferred || self.loaded_deferred.contains(d.name))
            .map(|definition| ToolSchema {
                name: definition.name.into(),
                description: definition.description.into(),
                parameters: serde_json::from_str(definition.parameters_json).unwrap_or_else(|_| json!({"type":"object","properties":{}})),
            })
            .collect()
    }

    pub fn all_schemas() -> Vec<ToolSchema> {
        DEFINITIONS.iter().map(|definition| ToolSchema {
            name: definition.name.into(),
            description: definition.description.into(),
            parameters: serde_json::from_str(definition.parameters_json).unwrap_or_else(|_| json!({"type":"object","properties":{}})),
        }).collect()
    }

    fn path(&self, args: &Value, key: &str) -> PathBuf {
        let raw = args.get(key).and_then(Value::as_str).unwrap_or(".");
        let path = Path::new(raw);
        if path.is_absolute() { path.to_path_buf() } else { self.workspace.join(path) }
    }

    pub async fn execute(&mut self, storage: &mut Storage, call: &ToolCall) -> ToolResult {
        let args: Value = serde_json::from_str(&call.arguments).unwrap_or_else(|_| json!({}));
        if Self::find(&call.name).is_none() && !call.name.starts_with("mcp__") {
            return ToolResult::err(format!("неизвестный инструмент: {}", call.name));
        }
        let result = self.dispatch(storage, &call.name, &args).await;
        match result {
            Ok(output) => ToolResult::ok(output),
            Err(error) => ToolResult::err(error),
        }
    }

    async fn dispatch(&mut self, storage: &mut Storage, name: &str, args: &Value) -> Result<String, String> {
        let action = args.get("action").and_then(Value::as_str).unwrap_or("");
        match name {
            "tool_load" => {
                let names: Vec<String> = args.get("names").and_then(Value::as_array)
                    .map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).collect())
                    .unwrap_or_default();
                if names.is_empty() { return Err("names обязателен".into()); }
                let mut loaded = Vec::new();
                let mut unknown = Vec::new();
                for item in names {
                    if Self::find(&item).is_some() { self.loaded_deferred.insert(item.clone()); loaded.push(item); }
                    else { unknown.push(item); }
                }
                let mut out = format!("Загружены схемы: {}", loaded.join(", "));
                if !unknown.is_empty() { out.push_str(&format!("\nНеизвестные: {}", unknown.join(", "))); }
                Ok(out)
            }
            "fs_list" => {
                let path = self.path(args, "path");
                let mut entries = Vec::new();
                for entry in std::fs::read_dir(&path).map_err(|e| e.to_string())? {
                    let entry = entry.map_err(|e| e.to_string())?;
                    let meta = entry.metadata().map_err(|e| e.to_string())?;
                    entries.push(format!("{}{} · {} б", entry.file_name().to_string_lossy(), if meta.is_dir() { "/" } else { "" }, meta.len()));
                }
                entries.sort();
                Ok(entries.join("\n"))
            }
            "fs_read" => {
                let path = self.path(args, "path");
                let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
                let lines: Vec<&str> = text.lines().collect();
                let offset = args.get("offset").and_then(Value::as_i64).unwrap_or(1);
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(200).min(20_000) as usize;
                let (start, end) = if offset < 0 {
                    let tail = (-offset) as usize;
                    (lines.len().saturating_sub(tail), lines.len())
                } else {
                    let start = (offset.max(1) as usize).saturating_sub(1);
                    (start, (start + limit).min(lines.len()))
                };
                let mut out = Vec::new();
                for (index, line) in lines[start..end].iter().enumerate() {
                    out.push(format!("{:>4}: {}", start + index + 1, line));
                }
                if end < lines.len() {
                    out.push(format!("[обрезано: показано {end} из {}, продолжение offset={}]", lines.len(), end + 1));
                }
                Ok(out.join("\n"))
            }
            "fs_write" => {
                let path = self.path(args, "path");
                let content = args.get("content").and_then(Value::as_str).unwrap_or("");
                if crate::safety::TruncationGuard::is_placeholder(content) {
                    return Err(crate::safety::TruncationGuard::warning(content));
                }
                if let Some(parent) = path.parent() { std::fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
                std::fs::write(&path, content).map_err(|e| e.to_string())?;
                Ok(format!("записано: {} ({} символов)", path.display(), content.chars().count()))
            }
            "edit_file" => {
                let path = self.path(args, "path");
                let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
                let new_text = args.get("new_text").and_then(Value::as_str).unwrap_or("");
                let replace_all = args.get("replace_all").and_then(Value::as_bool).unwrap_or(false);
                let updated = if let Some(old) = args.get("old_text").and_then(Value::as_str) {
                    if old.is_empty() { return Err("old_text пуст".into()); }
                    if replace_all { text.replace(old, new_text) } else { text.replacen(old, new_text, 1) }
                } else if let Some(pattern) = args.get("pattern").and_then(Value::as_str) {
                    let regex = Regex::new(pattern).map_err(|e| e.to_string())?;
                    if replace_all { regex.replace_all(&text, new_text).to_string() } else { regex.replace(&text, new_text).to_string() }
                } else {
                    let start = args.get("start").and_then(Value::as_i64).ok_or("нужен old_text, pattern или start")? as usize;
                    let end = args.get("end").and_then(Value::as_i64).unwrap_or(start as i64) as usize;
                    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
                    if start == 0 || start > lines.len() || end < start { return Err("некорректный диапазон строк".into()); }
                    lines.splice(start - 1..end.min(lines.len()), new_text.split('\n').map(str::to_string));
                    lines.join("\n")
                };
                std::fs::write(&path, &updated).map_err(|e| e.to_string())?;
                Ok(format!("изменено: {} ({} → {} символов)", path.display(), text.chars().count(), updated.chars().count()))
            }
            "apply_patch" => {
                let path = self.path(args, "path");
                let patch = if let Some(text) = args.get("patch").and_then(Value::as_str) { text.to_string() }
                    else if let Some(file) = args.get("patch_file").and_then(Value::as_str) {
                        std::fs::read_to_string(file).map_err(|e| e.to_string())?
                    } else { return Err("patch или patch_file обязателен".into()); };
                let before = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
                let after = portable::apply_unified_patch(&before, &patch)?;
                std::fs::write(&path, &after).map_err(|e| e.to_string())?;
                Ok(format!("патч применён: {} ({} → {} символов)", path.display(), before.chars().count(), after.chars().count()))
            }
            "read_many" => {
                let paths = args.get("paths").and_then(Value::as_array).ok_or("paths обязателен")?;
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(1000).min(10_000) as usize;
                let mut out = Vec::new();
                for value in paths.iter().take(200) {
                    let Some(raw) = value.as_str() else { continue };
                    let path = if Path::new(raw).is_absolute() { PathBuf::from(raw) } else { self.workspace.join(raw) };
                    match std::fs::read_to_string(&path) {
                        Ok(text) => {
                            let lines: Vec<&str> = text.lines().take(limit).collect();
                            out.push(format!("=== {} ===\n{}", path.display(), lines.join("\n")));
                        }
                        Err(error) => out.push(format!("=== {} ===\nОШИБКА: {error}", path.display())),
                    }
                }
                Ok(out.join("\n\n"))
            }
            "fs_copy" => {
                let from = self.path(args, "from"); let to = self.path(args, "to");
                if to.exists() && args.get("overwrite").and_then(Value::as_bool) != Some(true) {
                    return Err("цель существует; overwrite: true чтобы перезаписать".into());
                }
                if from.is_dir() { copy_dir(&from, &to).map_err(|e| e.to_string())?; }
                else { std::fs::copy(&from, &to).map_err(|e| e.to_string())?; }
                Ok(format!("скопировано: {} → {}", from.display(), to.display()))
            }
            "fs_move" => {
                let from = self.path(args, "from"); let to = self.path(args, "to");
                if to.exists() && args.get("overwrite").and_then(Value::as_bool) != Some(true) {
                    return Err("цель существует; overwrite: true чтобы перезаписать".into());
                }
                std::fs::rename(&from, &to).or_else(|_| { std::fs::copy(&from, &to)?; std::fs::remove_file(&from) }).map_err(|e| e.to_string())?;
                Ok(format!("перемещено: {} → {}", from.display(), to.display()))
            }
            "fs_mkdir" => {
                let path = self.path(args, "path");
                std::fs::create_dir_all(&path).map_err(|e| e.to_string())?;
                Ok(format!("создано: {}", path.display()))
            }
            "fs_grep" => {
                let pattern = args.get("pattern").and_then(Value::as_str).ok_or("pattern обязателен")?;
                let regex = Regex::new(pattern).map_err(|e| e.to_string())?;
                let root = self.path(args, "path");
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(100).min(5000) as usize;
                let mut out = Vec::new();
                for file in collect_files(&root, 8_000) {
                    if let Ok(text) = std::fs::read_to_string(&file) {
                        for (index, line) in text.lines().enumerate() {
                            if regex.is_match(line) {
                                out.push(format!("{}:{}:{}", file.strip_prefix(&self.workspace).unwrap_or(&file).display(), index + 1, line));
                                if out.len() >= limit { return Ok(out.join("\n")); }
                            }
                        }
                    }
                }
                Ok(out.join("\n"))
            }
            "fs_glob" => {
                let pattern = args.get("pattern").and_then(Value::as_str).ok_or("pattern обязателен")?;
                let glob = glob_to_regex(pattern);
                let root = self.path(args, "path");
                let out: Vec<String> = collect_files(&root, 20_000).into_iter()
                    .filter_map(|file| {
                        let rel = file.strip_prefix(&root).ok()?.to_string_lossy().replace('\\', "/");
                        glob.is_match(&rel).then(|| file.display().to_string())
                    }).collect();
                Ok(out.join("\n"))
            }
            "fs_tree" => {
                let root = self.path(args, "path");
                let depth = args.get("depth").and_then(Value::as_u64).unwrap_or(4).min(8) as usize;
                let mut out = Vec::new();
                tree(&root, "", depth, &mut out);
                Ok(out.join("\n"))
            }
            "project_overview" => {
                let root = self.path(args, "path");
                Ok(project_overview(&root))
            }
            "search_code" => {
                let query = args.get("query").and_then(Value::as_str).ok_or("query обязателен")?;
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(8) as usize;
                let regex = Regex::new(&format!("(?i){}", regex::escape(query))).map_err(|e| e.to_string())?;
                let mut hits = Vec::new();
                for file in collect_files(&self.workspace, 4_000) {
                    if let Ok(text) = std::fs::read_to_string(&file) {
                        if regex.is_match(&text) {
                            let line = text.lines().find(|line| regex.is_match(line)).unwrap_or("");
                            hits.push(format!("{}: {}", file.display(), line.trim()));
                            if hits.len() >= limit { break; }
                        }
                    }
                }
                if hits.is_empty() { Ok("совпадений не найдено".into()) } else { Ok(hits.join("\n")) }
            }
            "index_workspace" => {
                let root = self.path(args, "path");
                let files = collect_files(&root, 20_000);
                let mut indexed = 0usize;
                for file in files {
                    let Ok(text) = std::fs::read_to_string(&file) else { continue };
                    let hash = crate::storage::sha256_hex(text.as_bytes());
                    storage.conn.execute(
                        "INSERT INTO indexed_files (path, hash, updated_at) VALUES (?1, ?2, ?3)
                         ON CONFLICT(path) DO UPDATE SET hash = excluded.hash, updated_at = excluded.updated_at",
                        rusqlite::params![file.to_string_lossy(), hash, crate::storage::now_iso8601()],
                    ).map_err(|e| e.to_string())?;
                    indexed += 1;
                }
                Ok(format!("проиндексировано файлов: {indexed}"))
            }
            "bash" => {
                let command = args.get("command").and_then(Value::as_str).ok_or("command обязателен")?;
                let cwd = args.get("cwd").and_then(Value::as_str).map(PathBuf::from).unwrap_or_else(|| self.workspace.clone());
                let timeout_ms = args.get("timeout_ms").and_then(Value::as_u64).unwrap_or(600_000).min(600_000);
                let cap = if args.get("max_output").and_then(Value::as_bool) == Some(true) { 200_000 } else { 20_000 };
                let child = shell_command(command).kill_on_drop(true).current_dir(&cwd)
                    .stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).output();
                let output = tokio::time::timeout(Duration::from_millis(timeout_ms), child).await
                    .map_err(|_| format!("команда превысила таймаут {timeout_ms} мс"))?.map_err(|e| e.to_string())?;
                let mut text = String::from_utf8_lossy(&output.stdout).to_string();
                let err = String::from_utf8_lossy(&output.stderr);
                if !err.is_empty() { text.push_str(&err); }
                if text.chars().count() > cap {
                    let omitted = text.chars().count() - cap;
                    text = text.chars().take(cap).collect::<String>() + &format!("\n[обрезано: ещё {omitted} символов; max_output: true поднимает лимит]");
                }
                Ok(if output.status.success() { text } else { format!("{}\n[exit {}]", text, output.status.code().unwrap_or(-1)) })
            }
            "git" | "git_status" | "git_diff" | "git_log" | "git_commit" | "git_stash" => self.git(storage, name, action, args).await,
            "todowrite" => {
                let payload = serde_json::to_string(args.get("todos").unwrap_or(&json!([]))).unwrap_or_else(|_| "[]".into());
                storage.set_todo(&payload).map_err(|e| e.to_string())?;
                Ok(format!("план сохранён: {payload}"))
            }
            "todo_read" => Ok(storage.get_todo().map_err(|e| e.to_string())?.map(|todo| todo.payload).unwrap_or_else(|| "План пуст.".into())),
            "memory_add" => {
                let text = args.get("text").and_then(Value::as_str).ok_or("text обязателен")?;
                let supersedes: Option<Vec<i64>> = match args.get("supersedes_id") {
                    None | Some(Value::Null) => None,
                    Some(Value::Number(number)) => {
                        let id = number.as_i64().filter(|id| *id > 0)
                            .ok_or("supersedes_id: ожидается положительный целый id или массив id.")?;
                        Some(vec![id])
                    }
                    Some(Value::String(raw)) => {
                        let id = raw.trim().trim_start_matches('#').parse::<i64>().ok().filter(|id| *id > 0)
                            .ok_or("supersedes_id: ожидается положительный целый id или массив id.")?;
                        Some(vec![id])
                    }
                    Some(Value::Array(items)) => {
                        let mut ids = Vec::with_capacity(items.len());
                        for item in items {
                            let id = item.as_i64().filter(|id| *id > 0)
                                .ok_or("supersedes_id: ожидается список целых положительных id.")?;
                            ids.push(id);
                        }
                        ids.sort_unstable();
                        ids.dedup();
                        if ids.len() < 2 {
                            return Err("supersedes_id: для слияния нужны минимум два разных id.".into());
                        }
                        Some(ids)
                    }
                    Some(_) => return Err("supersedes_id: ожидается положительный целый id или массив id.".into()),
                };
                let mut input = MemoryInput::new(text);
                if let Some(kind) = args.get("kind").and_then(Value::as_str) { input.kind = kind.into(); }
                if let Some(area) = args.get("area").and_then(Value::as_str) { input.area = area.into(); }
                if let Some(quote) = args.get("quote").and_then(Value::as_str) { input.quote = Some(quote.into()); }
                input.pinned = args.get("pinned").and_then(Value::as_bool).unwrap_or(false);
                input.importance = if args.get("critical").and_then(Value::as_bool) == Some(true) { 2 } else { 1 };
                input.local_only = args.get("local_only").and_then(Value::as_bool).unwrap_or(false);
                input.source = Some("chat".into());
                let (record, archived_ids) = match supersedes {
                    None => (storage.add_memory(input).map_err(|e| e.to_string())?, Vec::new()),
                    Some(ids) if ids.len() == 1 => {
                        let old_id = ids[0];
                        let record = storage.supersede_memory(old_id, input).map_err(|e| e.to_string())?;
                        (record, vec![old_id])
                    }
                    Some(ids) => {
                        storage.merge_memory_sources(&ids, input).map_err(|e| e.to_string())?
                    }
                };
                if let Some(embedder) = self.embedder.as_deref() {
                    let _ = EmbeddingsService::index_memory(storage, embedder, record.id, &record.content);
                }
                if archived_ids.is_empty() {
                    Ok(format!("память #{} сохранена: {}", record.id, record.content))
                } else {
                    let archived = archived_ids.iter().map(|id| format!("#{id}")).collect::<Vec<_>>().join(", ");
                    Ok(format!("память #{} сохранена: {}; архивировано: {archived}", record.id, record.content))
                }
            }
            "memory_search" => {
                let query = args.get("query").and_then(Value::as_str).unwrap_or("");
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(10) as usize;
                let filter = SearchFilter {
                    scope: args.get("scope").and_then(Value::as_str).map(str::to_string),
                    project: args.get("project").and_then(Value::as_str).map(str::to_string),
                    include_history: args.get("history").and_then(Value::as_bool).unwrap_or(false),
                    source: args.get("source").and_then(Value::as_str).map(str::to_string),
                };
                let hits = if query.trim().is_empty() {
                    storage.list_memories(filter.include_history).map_err(|e| e.to_string())?.into_iter()
                        .take(limit).map(|item| format!("#{} [{}] {}{}", item.id, item.area, if item.pinned { "📌 " } else { "" }, item.content)).collect::<Vec<_>>()
                } else {
                    MemoryService::search_hybrid(storage, self.embedder.as_deref(), query, limit, &filter).map_err(|e| e.to_string())?.hits
                        .into_iter().map(|hit| format!("#{} [{}] ({:.3}) {}", hit.item.id, hit.item.area, hit.score, hit.item.content)).collect()
                };
                MemoryService::touch(storage, &hits.iter().filter_map(|line| line.strip_prefix('#')?.split_whitespace().next()?.parse().ok()).collect::<Vec<i64>>()).ok();
                if hits.is_empty() { Ok("ничего не найдено".into()) } else { Ok(hits.join("\n")) }
            }
            "memory_list" => {
                let include = args.get("history").and_then(Value::as_bool).unwrap_or(false);
                let items = storage.list_memories(include).map_err(|e| e.to_string())?;
                Ok(items.into_iter().map(|item| format!("#{} [{}] {}{}", item.id, item.area, if item.pinned { "📌 " } else { "" }, item.content)).collect::<Vec<_>>().join("\n"))
            }
            "memory_forget" => {
                let raw_query = match args.get("query") {
                    Some(Value::String(text)) => text.trim().to_string(),
                    Some(Value::Number(number)) => number.to_string(),
                    _ => String::new(),
                };
                let numeric_id = args.get("id").and_then(Value::as_i64).or_else(|| {
                    let text = raw_query.trim().trim_start_matches('#');
                    text.parse::<i64>().ok().filter(|id| *id > 0)
                });
                let mode = args.get("mode").and_then(Value::as_str).unwrap_or("forget").to_lowercase();
                if mode != "forget" && mode != "avoid" {
                    return Err("mode: forget | avoid".into());
                }
                let preview = args.get("preview").and_then(Value::as_bool)
                    .or_else(|| args.get("dry_run").and_then(Value::as_bool))
                    .unwrap_or(false);
                let include_history = args.get("history").and_then(Value::as_bool).unwrap_or(false);
                let scope = args.get("scope").and_then(Value::as_str).unwrap_or("current").to_lowercase();
                let project = args.get("project").and_then(Value::as_str);
                let mut targets: Vec<crate::storage::repo::MemoryRecord> = Vec::new();
                if let Some(id) = numeric_id {
                    if let Some(item) = storage.get_memory(id).map_err(|e| e.to_string())? {
                        targets.push(item);
                    }
                } else if raw_query.is_empty() {
                    return Err("query обязателен: id или текст".into());
                } else {
                    let regex = Regex::new(&format!("(?i){}", regex::escape(&raw_query))).map_err(|e| e.to_string())?;
                    for item in storage.list_memories(include_history).map_err(|e| e.to_string())? {
                        if scope == "user" && item.scope != "user" { continue; }
                        if scope == "project" && (
                            item.scope != "project"
                            || project.is_some_and(|root| item.workspace_root.as_deref() != Some(root))
                        ) { continue; }
                        if regex.is_match(&item.content) { targets.push(item); }
                    }
                }
                if targets.is_empty() { return Ok("не нашёл записей для удаления".into()); }
                let ids: Vec<i64> = targets.iter().map(|item| item.id).collect();
                let listing = targets.iter()
                    .map(|item| format!("#{} [{}] {}", item.id, item.area, item.content))
                    .collect::<Vec<_>>().join("\n");
                if preview {
                    let action = if mode == "avoid" { "скрыть (avoid)" } else { "удалить (forget)" };
                    return Ok(format!(
                        "Предпросмотр: {action}. Будут затронуты:\n{listing}\nНичего не изменено."
                    ));
                }
                if mode == "avoid" {
                    for id in &ids {
                        storage.avoid_memory(*id, Some("пользователь: не использовать")).map_err(|e| e.to_string())?;
                    }
                    return Ok(format!(
                        "Помечено «не использовать» (avoid), записи остались в истории:\n{listing}"
                    ));
                }
                for id in &ids {
                    storage.delete_memory(*id, Some("memory_forget")).map_err(|e| e.to_string())?;
                }
                let id_list = ids.iter().map(|id| format!("#{id}")).collect::<Vec<_>>().join(", ");
                Ok(format!("Удалено из памяти: {id_list}\n{listing}"))
            }
            "memory_feedback" => {
                let id = args.get("id").and_then(Value::as_i64).ok_or("id обязателен")?;
                let verdict = args.get("verdict").and_then(Value::as_str).ok_or("verdict обязателен")?;
                let replacement = args.get("replacement").and_then(Value::as_str);
                let record = MemoryService::feedback(storage, id, verdict, replacement).map_err(|e| e.to_string())?;
                Ok(format!("память #{}: trust={} content={}", record.id, record.trust, record.content))
            }
            "memory_stats" => Ok(MemoryService::stats(storage).map_err(|e| e.to_string())?.to_string()),
            "history_search" => {
                let query = args.get("query").and_then(Value::as_str).unwrap_or("");
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(20).min(50) as i64;
                let messages = if query.trim().is_empty() { Vec::new() } else { storage.search_messages(query, limit).map_err(|e| e.to_string())? };
                Ok(messages.into_iter().map(|m| format!("#{} [{}] {}", m.id, m.role, m.text.chars().take(300).collect::<String>())).collect::<Vec<_>>().join("\n"))
            }
            "artifact_read" => {
                let id = args.get("id").and_then(Value::as_str).ok_or("id обязателен")?;
                let artifact = storage.get_artifact(id).map_err(|e| e.to_string())?.ok_or("артефакт не найден")?;
                let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(8000).min(32_000) as usize;
                let text = std::fs::read_to_string(&artifact.stored_path).map_err(|e| e.to_string())?;
                Ok(text.chars().skip(offset).take(limit).collect())
            }
            "secret_save" => {
                let alias = args.get("alias").and_then(Value::as_str).ok_or("alias обязателен")?;
                let value = args.get("value").and_then(Value::as_str).ok_or("value обязателен")?;
                let note = args.get("note").and_then(Value::as_str);
                storage.save_secret(alias, value, note).map_err(|e| e.to_string())?;
                Ok(format!("секрет «{alias}» сохранён (значение не записано в журнал)"))
            }
            "secret_get" => {
                let alias = args.get("alias").and_then(Value::as_str).ok_or("alias обязателен")?;
                let reveal = args.get("reveal").and_then(Value::as_bool).unwrap_or(false);
                if reveal {
                    Ok(storage.get_secret(alias).map_err(|e| e.to_string())?.unwrap_or_else(|| "секрет не найден".into()))
                } else {
                    let masked = storage.list_secrets_masked().map_err(|e| e.to_string())?;
                    Ok(masked.into_iter().find(|item| item.alias.eq_ignore_ascii_case(alias)).map(|item| format!("{} = {}", item.alias, item.masked)).unwrap_or_else(|| "секрет не найден".into()))
                }
            }
            "secret_search" => {
                let query = args.get("query").and_then(Value::as_str).unwrap_or("").to_lowercase();
                let masked = storage.list_secrets_masked().map_err(|e| e.to_string())?;
                let hits: Vec<String> = masked.into_iter()
                    .filter(|item| item.alias.to_lowercase().contains(&query) || item.note.as_deref().unwrap_or("").to_lowercase().contains(&query))
                    .map(|item| format!("{} = {} {}", item.alias, item.masked, item.note.unwrap_or_default())).collect();
                Ok(if hits.is_empty() { "секреты не найдены".into() } else { hits.join("\n") })
            }
            "schedule_add" => {
                let title = args.get("title").and_then(Value::as_str).ok_or("title обязателен")?;
                let prompt = args.get("prompt").and_then(Value::as_str).ok_or("prompt обязателен")?;
                let interval = args.get("interval_minutes").and_then(Value::as_i64).unwrap_or(1440);
                let next = args.get("fires_at").and_then(Value::as_str).map(str::to_string)
                    .unwrap_or_else(|| crate::storage::now_iso8601());
                let schedule = storage.add_schedule(title, prompt, interval, &next).map_err(|e| e.to_string())?;
                Ok(format!("расписание #{} добавлено: {}", schedule.id, schedule.title))
            }
            "schedule_list" => {
                let items = storage.list_schedules().map_err(|e| e.to_string())?;
                Ok(items.into_iter().map(|s| format!("#{} {} · каждые {} мин · next {} · {}", s.id, s.title, s.interval_minutes, s.next_run_at, if s.enabled { "вкл" } else { "выкл" })).collect::<Vec<_>>().join("\n"))
            }
            "schedule_remove" => {
                let id = args.get("id").and_then(Value::as_i64).ok_or("id обязателен")?;
                storage.remove_schedule(id).map_err(|e| e.to_string())?;
                Ok(format!("расписание #{id} удалено"))
            }
            "skill_list" => list_skills(&self.data_dir.join("config/skills")),
            "skill_read" => read_skill(&self.data_dir.join("config/skills"), args),
            "skill_remove" => {
                let name = args.get("name").and_then(Value::as_str).ok_or("name обязателен")?;
                let path = self.data_dir.join("config/skills").join(name);
                if !path.exists() { return Err("скилл не найден".into()); }
                std::fs::remove_dir_all(&path).map_err(|e| e.to_string())?;
                Ok(format!("скилл {name} удалён"))
            }
            "skill_install" => {
                let source = args.get("source").and_then(Value::as_str).ok_or("source обязателен")?;
                let target = self.data_dir.join("config/skills");
                std::fs::create_dir_all(&target).map_err(|e| e.to_string())?;
                if source.starts_with("http://") || source.starts_with("https://") {
                    let text = reqwest::Client::builder().timeout(Duration::from_secs(30)).build().map_err(|e| e.to_string())?
                        .get(source).header("User-Agent", "HARNESS-S-Tauri/0.1").send().await.map_err(|e| e.to_string())?
                        .error_for_status().map_err(|e| e.to_string())?.text().await.map_err(|e| e.to_string())?;
                    if args.get("confirm").and_then(Value::as_bool) != Some(true) {
                        return Ok(format!("Превью скилла с {source} ({} символов):\n{}\n\nДля установки повтори вызов с confirm: true.", text.chars().count(), text.chars().take(1200).collect::<String>()));
                    }
                    let slug = source.trim_end_matches('/').rsplit('/').next().unwrap_or("remote-skill").trim_end_matches(".md").trim_end_matches("SKILL");
                    let name: String = slug.chars().map(|ch| if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' { ch.to_ascii_lowercase() } else { '-' }).collect();
                    let name = if name.is_empty() { "remote-skill".to_string() } else { name };
                    let dir = target.join(&name);
                    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                    std::fs::write(dir.join("SKILL.md"), text).map_err(|e| e.to_string())?;
                    return Ok(format!("скилл установлен из URL: {} ({})", name, dir.display()));
                }
                let src = Path::new(source);
                if src.is_dir() {
                    let name = src.file_name().ok_or("нет имени папки")?;
                    let dest = target.join(name);
                    copy_dir(src, &dest).map_err(|e| e.to_string())?;
                    Ok(format!("скилл установлен: {}", dest.display()))
                } else if src.is_file() {
                    let parent = src.parent().ok_or("нет папки скилла")?;
                    let name = parent.file_name().ok_or("нет имени скилла")?;
                    let dest = target.join(name);
                    copy_dir(parent, &dest).map_err(|e| e.to_string())?;
                    Ok(format!("скилл установлен: {}", dest.display()))
                } else { Err("источник скилла не найден".into()) }
            }
            "skill_learn" => portable::learned_skills(&self.data_dir, storage, args),
            "mcp_list" => {
                let servers = crate::services::mcp_client::servers(&self.data_dir)?;
                if servers.is_empty() { return Ok("MCP-серверы не настроены".into()); }
                Ok(servers.iter().map(|server| {
                    let name = server.get("name").and_then(Value::as_str).unwrap_or("?");
                    let transport = server.get("transport").and_then(Value::as_str).unwrap_or("stdio");
                    let exposure = server.get("exposure").and_then(Value::as_str).unwrap_or("deferred");
                    format!("{name} · {transport} · {exposure}")
                }).collect::<Vec<_>>().join("\n"))
            }
            "mcp_tools" => {
                let servers = crate::services::mcp_client::servers(&self.data_dir)?;
                let server_name = args.get("server").and_then(Value::as_str);
                let tool_name = args.get("tool").and_then(Value::as_str);
                if let Some(server_name) = server_name {
                    let server = crate::services::mcp_client::find(&servers, server_name).ok_or("MCP-сервер не найден")?;
                    let tools = crate::services::mcp_client::list_tools(server).await?;
                    if let Some(tool_name) = tool_name {
                        let tool = tools.iter().find(|tool| tool.get("name").and_then(Value::as_str) == Some(tool_name))
                            .ok_or("MCP-инструмент не найден")?;
                        return Ok(serde_json::to_string_pretty(tool).unwrap_or_default());
                    }
                    return Ok(tools.iter().map(|tool| {
                        format!("{} — {}", tool.get("name").and_then(Value::as_str).unwrap_or("?"),
                            tool.get("description").and_then(Value::as_str).unwrap_or(""))
                    }).collect::<Vec<_>>().join("\n"));
                }
                let mut lines = Vec::new();
                for server in &servers {
                    let name = server.get("name").and_then(Value::as_str).unwrap_or("?");
                    match crate::services::mcp_client::list_tools(server).await {
                        Ok(tools) => {
                            lines.push(format!("[{name}]"));
                            for tool in tools {
                                lines.push(format!("  {} — {}", tool.get("name").and_then(Value::as_str).unwrap_or("?"),
                                    tool.get("description").and_then(Value::as_str).unwrap_or("")));
                            }
                        }
                        Err(error) => lines.push(format!("[{name}] ошибка: {error}")),
                    }
                }
                Ok(lines.join("\n"))
            }
            _ if name.starts_with("mcp__") => {
                let rest = &name["mcp__".len()..];
                let (server_name, tool_name) = rest.split_once("__").ok_or("имя MCP-инструмента: mcp__<server>__<tool>")?;
                let servers = crate::services::mcp_client::servers(&self.data_dir)?;
                let server = crate::services::mcp_client::find(&servers, server_name).ok_or("MCP-сервер не найден")?;
                crate::services::mcp_client::call_tool(server, tool_name, args.clone()).await
            }
            "webfetch" => {
                let url = args.get("url").and_then(Value::as_str).ok_or("url обязателен")?;
                let max = args.get("max_chars").and_then(Value::as_u64).unwrap_or(30_000) as usize;
                let response = reqwest::Client::builder().timeout(Duration::from_secs(30)).build().map_err(|e| e.to_string())?
                    .get(url).header("User-Agent", "HARNESS-S-Tauri/0.1").send().await.map_err(|e| e.to_string())?;
                let status = response.status();
                let text = response.text().await.map_err(|e| e.to_string())?;
                let body: String = text.chars().take(max).collect();
                if status.is_success() { Ok(body) } else { Err(format!("HTTP {}: {}", status.as_u16(), body.chars().take(400).collect::<String>())) }
            }
            "websearch" => {
                let query = args.get("query").and_then(Value::as_str).ok_or("query обязателен")?;
                let url = format!("https://html.duckduckgo.com/html/?q={}", urlencode(query));
                let html = reqwest::Client::builder().timeout(Duration::from_secs(30)).build().map_err(|e| e.to_string())?
                    .get(&url).header("User-Agent", "Mozilla/5.0 HARNESS-S").send().await.map_err(|e| e.to_string())?
                    .text().await.map_err(|e| e.to_string())?;
                let regex = Regex::new(r#"result__a[^>]*href="([^"]+)"[^>]*>(.*?)</a>"#).map_err(|e| e.to_string())?;
                let mut results = Vec::new();
                for capture in regex.captures_iter(&html).take(8) {
                    let link = capture.get(1).map(|m| m.as_str()).unwrap_or("");
                    let title = Regex::new("<[^>]+>").unwrap().replace_all(capture.get(2).map(|m| m.as_str()).unwrap_or(""), "").to_string();
                    results.push(format!("- {title}\n  {link}"));
                }
                Ok(if results.is_empty() { "поиск не вернул результатов".into() } else { results.join("\n") })
            }
            "screenshot" => platform::current().screenshot(args).map_err(|e| e.to_string()),
            "ocr" => platform::current().ocr(args).map_err(|e| e.to_string()),
            "doc_read" => portable::doc_read(&self.path(args, "path"), args),
            "doc_write" => {
                let content = if let Some(inline) = args.get("content").and_then(Value::as_str) {
                    inline.to_string()
                } else if let Some(source) = args.get("source").and_then(Value::as_str) {
                    let source_path = if Path::new(source).is_absolute() { PathBuf::from(source) } else { self.workspace.join(source) };
                    std::fs::read_to_string(source_path).map_err(|e| e.to_string())?
                } else {
                    return Err("Нужен content (markdown) или source (путь к .md)".into());
                };
                if crate::safety::TruncationGuard::is_placeholder(&content) {
                    return Err(crate::safety::TruncationGuard::warning(&content));
                }
                portable::doc_write(&self.path(args, "path"), &content)
            }
            "image_read" => portable::image_read(&self.path(args, "path"), args, &self.data_dir.join("artifacts")),
            "browser" => self.browser.execute(args).await,
            "ui" => platform::current().ui(action, args).map_err(|e| e.to_string()),
            "mouse" => platform::current().mouse(action, args).map_err(|e| e.to_string()),
            "keyboard" => platform::current().keyboard(action, args).map_err(|e| e.to_string()),
            "macro" => Ok(format!("macro: выполни команды по одной через registry: {}", args.get("script").and_then(Value::as_str).unwrap_or(""))),
            "clipboard" => platform::current().clipboard(action, args.get("text").and_then(Value::as_str)).map_err(|e| e.to_string()),
            "apps" => platform::current().apps(action, args).map_err(|e| e.to_string()),
            "windows" => platform::current().windows(action, args).map_err(|e| e.to_string()),
            "display" => platform::current().display(action, args).map_err(|e| e.to_string()),
            "power" => platform::current().power(action, args).map_err(|e| e.to_string()),
            "network" => platform::current().network(action, args).map_err(|e| e.to_string()),
            "notify" => platform::current().notify(
                args.get("title").and_then(Value::as_str).unwrap_or("HARNESS-S"),
                args.get("message").and_then(Value::as_str).unwrap_or(""),
            ).map_err(|e| e.to_string()),
            "spotlight" => platform::current().file_index_search(
                args.get("query").and_then(Value::as_str).unwrap_or(""),
                args.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize,
            ).map_err(|e| e.to_string()),
            "launchd" => platform::current().autostart(action, args).map_err(|e| e.to_string()),
            "app_script" | "shortcut" => {
                let lang = if name == "shortcut" { "applescript" } else { args.get("language").and_then(Value::as_str).unwrap_or("applescript") };
                let source = args.get("source").or_else(|| args.get("name")).and_then(Value::as_str).unwrap_or("");
                platform::current().script(lang, source).map_err(|e| e.to_string())
            }
            "permissions" => platform::current().permissions().map_err(|e| e.to_string()),
            "system" => {
                if args.get("action").and_then(Value::as_str) == Some("report") {
                    platform::current().system_report().map_err(|e| e.to_string())
                } else { platform::current().system_report().map_err(|e| e.to_string()) }
            }
            "workspace" => match action {
                "get" | "" => Ok(self.workspace.display().to_string()),
                "set" => {
                    let raw = args.get("path").and_then(Value::as_str).ok_or("path обязателен")?;
                    self.workspace = PathBuf::from(raw);
                    Ok(format!("рабочая папка: {}", self.workspace.display()))
                }
                other => Err(format!("workspace: действие {other}")),
            },
            "settings" => match action {
                "get" => Ok(storage.get_state("settings").map_err(|e| e.to_string())?.unwrap_or_else(|| "{}".into())),
                "set" => {
                    let key = args.get("key").and_then(Value::as_str).ok_or("key обязателен")?;
                    let value = args.get("value").map(|v| v.to_string()).unwrap_or_default();
                    storage.set_state(&format!("settings.{key}"), &value).map_err(|e| e.to_string())?;
                    Ok(format!("настройка {key} сохранена"))
                }
                other => Err(format!("settings: действие {other}")),
            },
            "process" => {
                let logs_dir = self.data_dir.join("logs/procs");
                std::fs::create_dir_all(&logs_dir).map_err(|e| e.to_string())?;
                match action {
                    "run" => {
                        let command = args.get("command").and_then(Value::as_str).ok_or("command обязателен")?;
                        let cwd = args.get("cwd").and_then(Value::as_str).map(PathBuf::from).unwrap_or_else(|| self.workspace.clone());
                        let pid = std::process::id() as u64 + self.processes.len() as u64 + 1;
                        let id = format!("p{pid}");
                        let log_path = logs_dir.join(format!("{id}.log"));
                        let file = std::fs::File::create(&log_path).map_err(|e| e.to_string())?;
                        let err_file = file.try_clone().map_err(|e| e.to_string())?;
                        let child = shell_std_command(command).current_dir(&cwd)
                            .stdin(std::process::Stdio::null())
                            .stdout(std::process::Stdio::from(file))
                            .stderr(std::process::Stdio::from(err_file))
                            .spawn().map_err(|e| e.to_string())?;
                        let real_pid = child.id();
                        let id = format!("p{real_pid}");
                        let _ = std::fs::rename(logs_dir.join(format!("p{pid}.log")), logs_dir.join(format!("{id}.log")));
                        self.processes.insert(id.clone(), child);
                        Ok(format!("запущен процесс id={id} pid={real_pid}, лог: {}", logs_dir.join(format!("{id}.log")).display()))
                    }
                    "list" => {
                        if self.processes.is_empty() { return Ok("фоновых процессов нет".into()); }
                        let mut lines = Vec::new();
                        for (id, child) in self.processes.iter_mut() {
                            let status = match child.try_wait() {
                                Ok(Some(status)) => format!("завершён ({status})"),
                                Ok(None) => "работает".into(),
                                Err(error) => format!("ошибка: {error}"),
                            };
                            lines.push(format!("{id} pid={} {status}", child.id()));
                        }
                        Ok(lines.join("\n"))
                    }
                    "logs" => {
                        let id = args.get("id").and_then(Value::as_str).ok_or("id обязателен")?;
                        let text = std::fs::read_to_string(logs_dir.join(format!("{id}.log"))).unwrap_or_default();
                        let lines: Vec<&str> = text.lines().collect();
                        let count = args.get("lines").and_then(Value::as_u64).unwrap_or(50) as usize;
                        let filter = args.get("filter").and_then(Value::as_str);
                        let filtered: Vec<&str> = lines.iter().copied().filter(|line| filter.map(|f| line.contains(f)).unwrap_or(true)).collect();
                        let start = filtered.len().saturating_sub(count);
                        Ok(filtered[start..].join("\n"))
                    }
                    "wait" => {
                        let id = args.get("id").and_then(Value::as_str).ok_or("id обязателен")?;
                        let timeout = args.get("timeout_ms").and_then(Value::as_u64).unwrap_or(30_000);
                        let child = self.processes.get_mut(id).ok_or("процесс не найден")?;
                        let start = std::time::Instant::now();
                        loop {
                            if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
                                return Ok(format!("{id} завершён: {status}"));
                            }
                            if start.elapsed().as_millis() as u64 >= timeout { return Ok(format!("{id} ещё работает (таймаут {timeout} мс)")); }
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    }
                    "stop" | "kill_tree" => {
                        let id = args.get("id").and_then(Value::as_str).ok_or("id обязателен")?;
                        if let Some(child) = self.processes.get_mut(id) {
                            let _ = child.kill();
                            let status = child.wait().map_err(|e| e.to_string())?;
                            return Ok(format!("{id} остановлен: {status}"));
                        }
                        if let Some(pid) = args.get("pid").and_then(Value::as_u64) {
                            return portable::kill_pid(pid as u32).map(|_| format!("сигнал отправлен pid={pid}"));
                        }
                        Err("процесс не найден (нужен id из run или pid)".into())
                    }
                    "info" | "signal" => {
                        let id = args.get("id").and_then(Value::as_str);
                        let pid = args.get("pid").and_then(Value::as_u64);
                        if let Some(id) = id {
                            let child = self.processes.get_mut(id).ok_or("процесс не найден")?;
                            let state = match child.try_wait().map_err(|e| e.to_string())? { Some(status) => format!("завершён ({status})"), None => "работает".into() };
                            return Ok(format!("{id} pid={} {state}", child.id()));
                        }
                        if let Some(pid) = pid {
                            if action == "signal" { portable::kill_pid(pid as u32)?; return Ok(format!("сигнал отправлен pid={pid}")); }
                            return Ok(format!("pid={pid} (внешний процесс; доступен signal/kill_tree по pid)"));
                        }
                        Err("нужен id или pid".into())
                    }
                    "ps" => {
                        let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize;
                        let filter = args.get("filter").and_then(Value::as_str).map(str::to_lowercase);
                        #[cfg(windows)]
                        let mut process = { let mut c = tokio::process::Command::new("tasklist"); c.args(["/FO", "CSV"]); c };
                        #[cfg(not(windows))]
                        let mut process = { let mut c = tokio::process::Command::new("ps"); c.args(["-axo", "pid,rss,comm"]); c };
                        let output = process.output().await.map_err(|e| e.to_string())?;
                        let lines = String::from_utf8_lossy(&output.stdout);
                        let rows: Vec<&str> = lines.lines().filter(|line| filter.as_ref().map(|f| line.to_lowercase().contains(f)).unwrap_or(true)).take(limit).collect();
                        Ok(rows.join("\n"))
                    }
                    other => Err(format!("process: неизвестное действие {other}")),
                }
            }
            "watch" => {
                let path = self.path(args, "path");
                let meta = std::fs::metadata(&path).map_err(|e| e.to_string())?;
                Ok(format!("{}: изменён {:?}, размер {} б", path.display(), meta.modified().ok(), meta.len()))
            }
            "app_logs" => {
                let file = self.data_dir.join("logs/latency.log");
                let text = std::fs::read_to_string(file).unwrap_or_default();
                let lines: Vec<&str> = text.lines().collect();
                let count = args.get("limit").and_then(Value::as_u64).unwrap_or(200) as usize;
                Ok(lines[lines.len().saturating_sub(count)..].join("\n"))
            }
            "activity" => {
                let ops = storage.list_actions(50).map_err(|e| e.to_string())?;
                Ok(ops.into_iter().map(|a| format!("#{} {} {} {}", a.id, a.at, a.tool, a.outcome)).collect::<Vec<_>>().join("\n"))
            }
            "observe" => {
                let file = self.data_dir.join("logs/ui_actions.log");
                Ok(std::fs::read_to_string(file).unwrap_or_else(|_| "журнал наблюдений пуст".into()))
            }
            "knowledge_lookup" => {
                let pattern = args.get("query").or_else(|| args.get("url")).and_then(Value::as_str).unwrap_or("").to_lowercase();
                let mut stmt = storage.conn.prepare("SELECT statement, url, retrieved_at FROM knowledge_observations ORDER BY created_at DESC LIMIT 50").map_err(|e| e.to_string())?;
                let rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))).map_err(|e| e.to_string())?;
                let mut out = Vec::new();
                for row in rows.flatten() {
                    if pattern.is_empty() || row.0.to_lowercase().contains(&pattern) || row.1.to_lowercase().contains(&pattern) {
                        out.push(format!("{} — {} ({})", row.0, row.1, row.2));
                    }
                }
                Ok(if out.is_empty() { "наблюдений не найдено".into() } else { out.join("\n") })
            }
            "trash_paths" => {
                let paths = args.get("paths").and_then(Value::as_array).ok_or("paths обязателен")?;
                let mut moved = Vec::new();
                let trash = self.data_dir.join("trash");
                std::fs::create_dir_all(&trash).map_err(|e| e.to_string())?;
                for (index, value) in paths.iter().enumerate() {
                    let Some(raw) = value.as_str() else { continue };
                    let path = if Path::new(raw).is_absolute() { PathBuf::from(raw) } else { self.workspace.join(raw) };
                    let dest = trash.join(format!("{}-{}", crate::storage::now_iso8601().replace(':', "-"), path.file_name().unwrap_or_default().to_string_lossy()));
                    std::fs::rename(&path, &dest).or_else(|_| { std::fs::copy(&path, &dest)?; std::fs::remove_file(&path) }).map_err(|e| e.to_string())?;
                    let _ = storage.add_trash(&path.to_string_lossy(), &dest.to_string_lossy());
                    moved.push(format!("{} → {}", path.display(), dest.display()));
                    let _ = index;
                }
                Ok(moved.join("\n"))
            }
            "undo_list" => {
                let mut stmt = storage.conn.prepare("SELECT id, original_path, stored_path, created_at FROM trash WHERE restored = 0 ORDER BY id DESC LIMIT 50").map_err(|e| e.to_string())?;
                let rows = stmt.query_map([], |row| Ok(format!("#{} {} ({})", row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(3)?))).map_err(|e| e.to_string())?;
                Ok(rows.flatten().collect::<Vec<_>>().join("\n"))
            }
            "restore_trashed" => {
                let id = args.get("id").and_then(Value::as_i64).ok_or("id обязателен")?;
                let row: Option<(String, String)> = storage.conn.query_row("SELECT original_path, stored_path FROM trash WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?))).ok();
                let (original, stored) = row.ok_or("запись корзины не найдена")?;
                if Path::new(&original).exists() { return Err("исходный путь уже занят".into()); }
                std::fs::rename(&stored, &original).map_err(|e| e.to_string())?;
                storage.restore_trash(id).map_err(|e| e.to_string())?;
                Ok(format!("восстановлено: {original}"))
            }
            "file_versions" => {
                let path = args.get("path").and_then(Value::as_str).ok_or("path обязателен")?;
                Ok(storage.list_file_versions(path).map_err(|e| e.to_string())?.into_iter().map(|v| format!("#{} {} {}", v.id, v.stored_at, v.path)).collect::<Vec<_>>().join("\n"))
            }
            "restore_version" => {
                let path = args.get("path").and_then(Value::as_str).ok_or("path обязателен")?;
                let target = PathBuf::from(path);
                let versions = storage.list_file_versions(path).map_err(|e| e.to_string())?;
                let version = versions.into_iter().find(|v| v.stored_at == args.get("version").and_then(Value::as_str).unwrap_or("")).ok_or("версия не найдена")?;
                let snapshot = self.data_dir.join("versions").join(format!("{}.v{}", crate::storage::sha256_hex(path.as_bytes()), version.id));
                std::fs::copy(&snapshot, &target).map_err(|e| e.to_string())?;
                Ok(format!("восстановлено: {}", target.display()))
            }
            "files" => match action {
                "dmg_mount" | "dmg_unmount" | "dmg_eject" => Err(format!("files {action}: требует confirm и отдельного DMG-бэкенда")),
                _ => Ok("files: список томов доступен через `system`".into()),
            },
            "contacts" | "calendar" | "share" => Err(format!("{name}: системный бэкенд macOS/Linux ещё не подключён в этом срезе")),
            _ => Err(format!("инструмент {name} зарегистрирован, но реализация для этой платформы ещё не добавлена")),
        }
    }

    async fn git(&self, storage: &mut Storage, name: &str, action: &str, args: &Value) -> Result<String, String> {
        let root = self.workspace.clone();
        let mut command = tokio::process::Command::new("git");
        command.current_dir(&root);
        match name {
            "git_status" => { command.args(["status", "--short"]); }
            "git_diff" => {
                command.arg("diff");
                if args.get("staged").and_then(Value::as_bool) == Some(true) { command.arg("--cached"); }
            }
            "git_log" => { command.args(["log", "--oneline", &format!("-{}", args.get("limit").and_then(Value::as_u64).unwrap_or(10))]); }
            "git_stash" => {
                match action {
                    "push" | "" => { command.args(["stash", "push"]); }
                    "pop" => { command.args(["stash", "pop"]); }
                    "list" => { command.args(["stash", "list"]); }
                    other => return Err(format!("git_stash: неизвестное действие {other}")),
                }
            }
            "git_commit" => {
                let message = args.get("message").and_then(Value::as_str).ok_or("message обязателен")?;
                // Snapshot files that are about to be committed into file_versions.
                for line in git_output(["status", "--porcelain"]).lines() {
                    let path = line.get(3..).unwrap_or("").trim();
                    if let Ok(content) = std::fs::read(root.join(path)) {
                        if let Ok(version) = storage.add_file_version(path, &crate::storage::now_iso8601()) {
                            let dir = self.data_dir.join("versions");
                            let _ = std::fs::create_dir_all(&dir);
                            let _ = std::fs::write(dir.join(format!("{}.v{}", crate::storage::sha256_hex(path.as_bytes()), version.id)), content);
                        }
                    }
                }
                let mut add = tokio::process::Command::new("git");
                add.current_dir(&root).arg("add");
                if let Some(paths) = args.get("paths").and_then(Value::as_array) {
                    for path in paths { if let Some(path) = path.as_str() { add.arg(path); } }
                    if args.get("paths").and_then(Value::as_array).map(|a| a.is_empty()).unwrap_or(true) { add.arg("-A"); }
                } else { add.arg("-A"); }
                let out = add.output().await.map_err(|e| e.to_string())?;
                if !out.status.success() { return Err(String::from_utf8_lossy(&out.stderr).to_string()); }
                command.args(["commit", "-m", message]);
            }
            "git" => {
                match action {
                    "push" | "merge" | "reset" | "rebase" => return Err(format!("git {action}: необратимое действие вне порта требует отдельного подтверждения")),
                    other => { command.arg(other); }
                }
            }
            _ => {}
        }
        let output = command.output().await.map_err(|e| e.to_string())?;
        let mut text = String::from_utf8_lossy(&output.stdout).to_string();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        if output.status.success() { Ok(text.trim().to_string()) } else { Err(format!("git: {}", text.trim())) }
    }
}

/// Portable shell invocation: cmd.exe on Windows, POSIX sh elsewhere. Core logic never
/// names a macOS-only shell or binary.
fn shell_command(command: &str) -> tokio::process::Command {
    #[cfg(windows)]
    {
        let mut process = tokio::process::Command::new("cmd");
        process.args(["/C", command]);
        process
    }
    #[cfg(not(windows))]
    {
        let mut process = tokio::process::Command::new("sh");
        process.args(["-lc", command]);
        process
    }
}

fn shell_std_command(command: &str) -> std::process::Command {
    #[cfg(windows)]
    {
        let mut process = std::process::Command::new("cmd");
        process.args(["/C", command]);
        process
    }
    #[cfg(not(windows))]
    {
        let mut process = std::process::Command::new("sh");
        process.args(["-lc", command]);
        process
    }
}

fn git_output<const N: usize>(args: [&str; N]) -> String {
    std::process::Command::new("git").args(args).output().map(|o| String::from_utf8_lossy(&o.stdout).to_string()).unwrap_or_default()
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let dest = to.join(entry.file_name());
        if entry.file_type()?.is_dir() { copy_dir(&entry.path(), &dest)?; } else { std::fs::copy(entry.path(), dest)?; }
    }
    Ok(())
}

fn collect_files(root: &Path, cap: usize) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            if out.len() >= cap { return out; }
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if path.is_dir() {
                if [".git", "node_modules", "target", ".build", "dist", "vendor"].contains(&name.as_str()) { continue; }
                stack.push(path);
            } else {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

fn tree(path: &Path, prefix: &str, depth: usize, out: &mut Vec<String>) {
    if depth == 0 { return; }
    let Ok(entries) = std::fs::read_dir(path) else { return };
    let mut list: Vec<_> = entries.flatten().collect();
    list.sort_by_key(|entry| entry.file_name());
    for entry in list {
        let name = entry.file_name().to_string_lossy().to_string();
        if [".git", "node_modules", "target", ".build", "dist"].contains(&name.as_str()) { continue; }
        let is_dir = entry.path().is_dir();
        out.push(format!("{prefix}{name}{}", if is_dir { "/" } else { "" }));
        if is_dir { tree(&entry.path(), &format!("{prefix}  "), depth - 1, out); }
    }
}

fn glob_to_regex(pattern: &str) -> Regex {
    let mut out = String::new();
    for ch in pattern.chars() {
        match ch {
            '*' => out.push_str("[^/]*"),
            '?' => out.push('.'),
            other => out.push_str(&regex::escape(&other.to_string())),
        }
    }
    Regex::new(&format!("^{out}$")).unwrap_or_else(|_| Regex::new("^$").unwrap())
}

fn project_overview(root: &Path) -> String {
    let mut stack = vec!["стек:".to_string()];
    if root.join("Package.swift").exists() { stack.push("- Swift Package".into()); }
    if root.join("project.yml").exists() || root.join("Harness.xcodeproj").exists() { stack.push("- XcodeGen / Xcode".into()); }
    if root.join("Cargo.toml").exists() { stack.push("- Rust / Cargo".into()); }
    if root.join("package.json").exists() { stack.push("- Node / pnpm / npm".into()); }
    if root.join("composer.json").exists() { stack.push("- PHP / Composer".into()); }
    if root.join("pyproject.toml").exists() || root.join("requirements.txt").exists() { stack.push("- Python".into()); }
    let mut commands = vec!["команды:".to_string()];
    if root.join("project.yml").exists() { commands.push("- сборка: xcodegen generate && xcodebuild -project Harness.xcodeproj -scheme Harness build".into()); }
    if root.join("Cargo.toml").exists() { commands.push("- тесты: cargo test".into()); }
    if root.join("package.json").exists() { commands.push("- фронтенд: pnpm build".into()); }
    format!("{}\n{}", stack.join("\n"), commands.join("\n"))
}

fn list_skills(dir: &Path) -> Result<String, String> {
    let mut names = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            if entry.path().join("SKILL.md").exists() { names.push(entry.file_name().to_string_lossy().to_string()); }
        }
    }
    names.sort();
    if names.is_empty() { Ok("скиллы не установлены".into()) } else { Ok(names.join("\n")) }
}

fn read_skill(dir: &Path, args: &Value) -> Result<String, String> {
    let name = args.get("name").and_then(Value::as_str).ok_or("name обязателен")?;
    let file = args.get("file").and_then(Value::as_str).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("SKILL.md"));
    let path = dir.join(name).join(file);
    let canonical_base = dir.join(name).canonicalize().map_err(|_| "скилл не найден")?;
    let canonical = path.canonicalize().map_err(|_| "файл скилла не найден")?;
    if !canonical.starts_with(&canonical_base) { return Err("выход за папку скилла запрещён".into()); }
    let text = std::fs::read_to_string(&canonical).map_err(|e| e.to_string())?;
    let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
    let max = 12_000usize;
    let chars: Vec<char> = text.chars().collect();
    let body: String = chars.iter().skip(offset).take(max).collect();
    if offset + max < chars.len() {
        Ok(format!("{body}\n[обрезано: продолжение offset={}]", offset + max))
    } else { Ok(body) }
}

fn urlencode(text: &str) -> String {
    text.bytes().map(|b| match b {
        b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
        other => format!("%{other:02X}"),
    }).collect()
}

/// Adds the artifact helper used by UI/tests without duplicating SQL.
pub fn record_artifact(storage: &Storage, artifact: Artifact) -> Result<Artifact, String> {
    storage.add_artifact(artifact).map_err(|e| e.to_string())
}

/// Unused import guard for NewMessage (kept for future transcript ingestion tests).
pub fn message_role(role: &str) -> NewMessage {
    NewMessage { role: role.into(), ..Default::default() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_has_exact_exposure_split_and_eightyeight_unique_names() {
        assert_eq!(DEFINITIONS.len(), 88);
        assert_eq!(ToolRegistry::exposure_counts(), (14, 10, 64));
        let mut names: Vec<&str> = DEFINITIONS.iter().map(|d| d.name).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), 88);
        for name in ["fs_list", "bash", "memory_add", "tool_load", "mcp_tools"] {
            assert!(ToolRegistry::find(name).is_some(), "missing {name}");
        }
        let registry = ToolRegistry::new(PathBuf::from("/tmp"), PathBuf::from("/tmp"));
        assert_eq!(registry.schemas().len(), 24, "14 core + 10 normal");
    }

    #[test]
    fn all_schemas_parse_as_json_objects() {
        for schema in ToolRegistry::all_schemas() {
            assert_eq!(schema.parameters["type"], "object", "{}", schema.name);
        }
    }
}
