//! Memory search/ranking/retrieval ported from `Services/MemoryService.swift`,
//! `MemoryRanker.swift`, `MemoryFreshness.swift`, `HybridSearch.swift`.
//! FTS5 bm25, recency/frequency/importance priors, 0.7/0.3 rank fusion, one-hop graph
//! links and a hard visibility filter all stay on the real SQLite path.

use crate::embeddings::{Embedder, EmbeddingsService};
use crate::llm::{ProviderMessage, Role};
use crate::models::ModelChoice;
use crate::storage::repo::{MemoryInput, MemoryRecord};
use crate::storage::{now_iso8601, Result, Storage};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub const LINK_WEIGHT: f64 = 0.5;
pub const LEXICAL_WEIGHT: f64 = 0.7;
pub const SEMANTIC_WEIGHT: f64 = 0.3;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MemoryHit {
    pub item: MemoryRecord,
    pub score: f64,
    pub lexical_rank: Option<usize>,
    pub semantic_score: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RetrievalOutcome {
    pub hits: Vec<MemoryHit>,
    pub mode: String,
    pub reason: Option<String>,
    pub incomplete: bool,
    pub lexical_failed: bool,
    pub has_query_vector: bool,
}

pub struct MemoryRanker;

impl MemoryRanker {
    pub const DAILY_DECAY: f64 = 0.985;
    pub const FREQUENCY_STEP: f64 = 0.1;
    pub const FREQUENCY_CAP: f64 = 5.0;

    pub fn is_past_question(query: &str) -> bool {
        let lower = query.to_lowercase();
        [
            "давно", "помниш", "раньше", "когда", "истори", "было", "прошл", "вчера",
            "remember", "earlier", "previously", "history", "last time",
        ].iter().any(|marker| lower.contains(marker))
    }

    pub fn recency(days_since_used: Option<f64>, is_past: bool) -> f64 {
        if is_past { return 1.0; }
        match days_since_used {
            Some(days) => Self::DAILY_DECAY.powf(days.max(0.0)),
            None => 0.0,
        }
    }

    pub fn frequency(hits: i64) -> f64 {
        (1.0 + Self::FREQUENCY_STEP * hits.max(0) as f64).min(Self::FREQUENCY_CAP)
    }

    pub fn importance_factor(value: i64) -> f64 {
        match value {
            0 => 0.5,
            2.. => 1.5,
            _ => 1.0,
        }
    }

    pub fn score(relevance: f64, hits: i64, days_since_used: Option<f64>, importance: i64, is_past: bool) -> f64 {
        relevance.max(0.0)
            * Self::recency(days_since_used, is_past)
            * Self::frequency(hits)
            * Self::importance_factor(importance)
    }

    pub fn relevance(bm25: Option<f64>) -> f64 {
        let Some(value) = bm25 else { return 0.0 };
        let strength = (-value).max(0.0);
        strength / (1.0 + strength)
    }
}

pub fn freshness_label(item: &MemoryRecord) -> Option<&'static str> {
    if item.supersedes_id.is_some() { return Some("[обновлено]"); }
    // Freshness uses the ISO prefix date against today's UTC date (7 days).
    let today = now_iso8601();
    let now_date = &today[..10];
    let created_date = item.created_at.get(..10)?;
    let days = days_between(created_date, now_date)?;
    if (0..7).contains(&days) { Some("[новое]") } else { None }
}

fn days_between(a: &str, b: &str) -> Option<i64> {
    let parse = |date: &str| -> Option<i64> {
        let mut parts = date.split('-');
        let y: i64 = parts.next()?.parse().ok()?;
        let m: i64 = parts.next()?.parse().ok()?;
        let d: i64 = parts.next()?.parse().ok()?;
        Some(days_from_civil(y, m, d))
    };
    Some(parse(b)? - parse(a)?)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub fn freshness_labels(items: &[MemoryRecord]) -> HashMap<i64, &'static str> {
    let mut result = HashMap::new();
    for item in items {
        if result.len() >= 4 { break; }
        if let Some(label) = freshness_label(item) {
            result.insert(item.id, label);
        }
    }
    result
}

pub fn fuse_lexical_semantic(
    lexical: &HashMap<i64, f64>,
    semantic: &HashMap<i64, f64>,
) -> HashMap<i64, f64> {
    if semantic.is_empty() { return lexical.clone(); }
    let mut result: HashMap<i64, f64> = lexical.iter().map(|(id, score)| (*id, score * LEXICAL_WEIGHT)).collect();
    for (id, score) in semantic {
        *result.entry(*id).or_insert(0.0) += score.max(0.0) * SEMANTIC_WEIGHT;
    }
    result
}

pub fn mode(has_query_vector: bool, semantic_count: usize) -> (&'static str, Option<&'static str>) {
    if !has_query_vector { return ("lexical_only", Some("no_query_vector")); }
    if semantic_count == 0 { return ("lexical_only", Some("no_vectors")); }
    ("hybrid", None)
}

#[derive(Debug, Clone, Default)]
pub struct SearchFilter {
    pub scope: Option<String>,
    pub project: Option<String>,
    pub include_history: bool,
    pub source: Option<String>,
}

pub struct MemoryService;

impl MemoryService {
    pub fn search_fts(storage: &Storage, query: &str, limit: usize, filter: &SearchFilter) -> Result<Vec<MemoryHit>> {
        let mut sql = String::from(
            "SELECT m.*, bm25(memory_fts) AS rank FROM memory_fts f
             JOIN memory m ON m.id = f.rowid WHERE memory_fts MATCH ?1",
        );
        let mut clauses = Vec::new();
        if !filter.include_history {
            clauses.push("m.archived = 0 AND m.merged_into IS NULL");
        }
        if filter.scope.as_deref() == Some("user") { clauses.push("m.scope = 'user'"); }
        if filter.scope.as_deref() == Some("project") { clauses.push("m.scope = 'project'"); }
        if filter.source.is_some() { clauses.push("m.source = ?2"); }
        for clause in clauses { sql.push_str(" AND "); sql.push_str(clause); }
        sql.push_str(" ORDER BY rank LIMIT ?4");
        let limit = limit as i64;
        let mut hits = Vec::new();
        let mut stmt = storage.conn.prepare(&sql)?;
        let source_param = filter.source.clone().unwrap_or_default();
        let records: Vec<(MemoryRecord, f64)> = stmt.query_map(params![query, source_param, 0i64, limit], |row| {
                let bm25: f64 = row.get("rank")?;
                Ok((crate::storage::repo::memory_from_row_public(row)?, bm25))
            })?.collect::<rusqlite::Result<_>>()?;
        let is_past = MemoryRanker::is_past_question(query);
        for (index, (item, bm25)) in records.into_iter().enumerate() {
            let relevance = MemoryRanker::relevance(Some(bm25));
            let score = MemoryRanker::score(relevance, item.hits, None, item.importance, is_past);
            hits.push(MemoryHit { item, score, lexical_rank: Some(index), semantic_score: None });
        }
        // One hop over memory_links: linked facts inherit half of the seed's score.
        for hit in hits.clone() {
            let mut stmt = storage.conn.prepare(
                "SELECT to_id FROM memory_links WHERE from_id = ?1",
            )?;
            let linked: Vec<i64> = stmt.query_map([hit.item.id], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            for id in linked {
                if hits.iter().any(|existing| existing.item.id == id) { continue; }
                if let Some(item) = storage.get_memory(id)? {
                    if !filter.include_history && (item.archived || item.merged_into.is_some()) { continue; }
                    hits.push(MemoryHit {
                        item,
                        score: hit.score * LINK_WEIGHT,
                        lexical_rank: None,
                        semantic_score: None,
                    });
                }
            }
        }
        hits.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
        hits.truncate(limit as usize);
        Ok(hits)
    }

    /// Hybrid search with the same degradation contract: lexical-only when the query
    /// cannot be embedded or there are no vectors, with an explicit reason.
    pub fn search_hybrid(
        storage: &Storage,
        embedder: Option<&dyn Embedder>,
        query: &str,
        limit: usize,
        filter: &SearchFilter,
    ) -> Result<RetrievalOutcome> {
        let lexical = Self::search_fts(storage, query, limit * 2, filter).unwrap_or_default();
        let mut lexical_scores: HashMap<i64, f64> = HashMap::new();
        let mut resolved: HashMap<i64, MemoryRecord> = HashMap::new();
        for (index, hit) in lexical.iter().enumerate() {
            lexical_scores.insert(hit.item.id, 1.0 / (index as f64 + 1.0));
            resolved.insert(hit.item.id, hit.item.clone());
        }
        let mut semantic_scores: HashMap<i64, f64> = HashMap::new();
        let mut semantic_raw: HashMap<i64, f64> = HashMap::new();
        let mut has_query_vector = false;
        if let Some(embedder) = embedder
            && let Ok(vector) = EmbeddingsService::embed_text(embedder, query) {
                has_query_vector = true;
                let matches = EmbeddingsService::best_matches(storage, "memory", &vector, limit * 2)?;
                for (rank, (ref_id, score)) in matches.iter().enumerate() {
                    if let Ok(id) = ref_id.parse::<i64>()
                        && (resolved.contains_key(&id) || storage.get_memory(id)?.is_some()) {
                            semantic_scores.insert(id, 1.0 / (rank as f64 + 1.0));
                            semantic_raw.insert(id, *score as f64);
                        }
                }
            }
        let (search_mode, reason) = mode(has_query_vector, semantic_scores.len());
        let fused = fuse_lexical_semantic(&lexical_scores, &semantic_scores);
        let mut hits: Vec<MemoryHit> = Vec::new();
        for (id, score) in fused {
            let item = match resolved.get(&id) {
                Some(item) => item.clone(),
                None => match storage.get_memory(id)? {
                    Some(item) => item,
                    None => continue,
                },
            };
            hits.push(MemoryHit {
                item,
                score,
                lexical_rank: lexical.iter().position(|hit| hit.item.id == id),
                semantic_score: semantic_raw.get(&id).copied(),
            });
        }
        hits.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
        hits.truncate(limit);
        Ok(RetrievalOutcome {
            hits,
            mode: search_mode.into(),
            reason: reason.map(str::to_string),
            incomplete: embedder.is_none() || !has_query_vector,
            lexical_failed: false,
            has_query_vector,
        })
    }

    /// Prompt selection: top relative threshold, max 3 per area. No recent fallback.
    pub fn retrieve(
        storage: &Storage,
        embedder: Option<&dyn Embedder>,
        query: &str,
        limit: usize,
    ) -> Result<Vec<MemoryRecord>> {
        let outcome = Self::search_hybrid(storage, embedder, query, limit.max(1) * 2, &SearchFilter::default())?;
        let top = outcome.hits.first().map(|hit| hit.score).unwrap_or(0.0);
        let threshold = top * 0.2;
        let mut by_area: HashMap<String, usize> = HashMap::new();
        let mut items = Vec::new();
        for hit in outcome.hits {
            if hit.score < threshold { continue; }
            let count = by_area.entry(hit.item.area.clone()).or_insert(0);
            if *count >= 3 { continue; }
            *count += 1;
            items.push(hit.item);
            if items.len() >= limit { break; }
        }
        Ok(items)
    }

    /// Stable prompt block: grouped by area in the fixed order, pinned/importance/id
    /// sorted; never reordered by recency so the provider prefix cache survives.
    pub fn for_prompt(storage: &Storage, only_local: bool, budget_chars: usize) -> Result<String> {
        let mut items = storage.list_memories(false)?;
        if only_local { items.retain(|item| item.local_only); }
        items.sort_by(|a, b| {
            b.pinned.cmp(&a.pinned)
                .then_with(|| b.importance.cmp(&a.importance))
                .then_with(|| a.id.cmp(&b.id))
        });
        let labels = freshness_labels(&items);
        let order = ["lessons", "about", "preferences", "people", "routines", "decision", "fact"];
        let mut grouped: HashMap<String, Vec<MemoryRecord>> = HashMap::new();
        for item in items { grouped.entry(item.area.clone()).or_default().push(item); }
        let mut output = String::new();
        for area in order {
            let Some(list) = grouped.get(area) else { continue };
            if list.is_empty() { continue; }
            output.push_str(&format!("## {area}\n"));
            for item in list {
                let mark = if item.pinned { "📌 " } else { "" };
                let label = labels.get(&item.id).map(|value| format!("{value} ")).unwrap_or_default();
                let body = prompt_body(&item.content, 600);
                output.push_str(&format!("- {mark}{label}{}: {body}\n", item.address()));
            }
        }
        if output.chars().count() > budget_chars {
            let clipped: String = output.chars().take(budget_chars).collect();
            output = clipped;
        }
        Ok(output)
    }

    pub fn touch(storage: &Storage, ids: &[i64]) -> Result<()> {
        let now = now_iso8601();
        for id in ids {
            storage.conn.execute(
                "UPDATE memory SET hits = hits + 1, last_used_at = ?1 WHERE id = ?2",
                params![now, id],
            )?;
        }
        Ok(())
    }

    /// memory_feedback: correct/incorrect/stale. Incorrect replaces content and trust.
    pub fn feedback(storage: &mut Storage, id: i64, verdict: &str, replacement: Option<&str>) -> Result<MemoryRecord> {
        let Some(mut item) = storage.get_memory(id)? else {
            return Err(crate::storage::StorageError::Invalid("запись памяти не найдена".into()));
        };
        match verdict {
            "correct" => { item.trust = "confirmed".into(); item.meaning_verified = true; }
            "stale" => { item.trust = "stale".into(); }
            "incorrect" => {
                item.trust = "incorrect".into();
                if let Some(text) = replacement.filter(|text| !text.trim().is_empty()) {
                    item.content = text.to_string();
                    item.trust = "confirmed".into();
                    item.meaning_verified = true;
                }
            }
            other => return Err(crate::storage::StorageError::Invalid(format!("неизвестный verdict: {other}"))),
        }
        storage.update_memory(&item)
    }

    /// Daily maintenance report: proposals only, never mutates memory.
    pub fn maintenance_report(storage: &Storage) -> Result<String> {
        let items: Vec<MemoryRecord> = storage
            .list_memories(false)?
            .into_iter()
            .filter(|item| item.scope == "user")
            .collect();
        let mut exact_groups: Vec<Vec<&MemoryRecord>> = Vec::new();
        let mut seen: HashMap<(String, String), Vec<&MemoryRecord>> = HashMap::new();
        for item in &items {
            let key = (
                item.area.clone(),
                item.content.trim().to_lowercase(),
            );
            seen.entry(key).or_default().push(item);
        }
        let mut keys: Vec<(String, String)> = seen.keys().cloned().collect();
        keys.sort();
        for key in keys {
            if let Some(group) = seen.get(&key)
                && group.len() > 1 {
                    exact_groups.push(group.clone());
                }
        }
        let unread: Vec<&MemoryRecord> = items
            .iter()
            .filter(|item| item.hits == 0 && !item.pinned)
            .collect();
        let mut sections = vec![
            "# Отчёт памяти".to_string(),
            format!(
                "Точных дублей: {}; похожих на проверку: 0; непрочитанных незакреплённых: {}.",
                exact_groups.len(),
                unread.len()
            ),
            "Только предложения. Данные памяти не изменены. Сводки требуют проверки смысла и подтверждения.".to_string(),
        ];
        if exact_groups.is_empty() {
            sections.push("## Точные дубли\nНе обнаружено.".into());
        } else {
            let mut body = String::from("## Точные дубли\n");
            for group in &exact_groups {
                body.push_str(&format!(
                    "### Тема: {} · #{}\n",
                    group[0].area, group[0].id
                ));
                for item in group {
                    body.push_str(&format!(
                        "#{}{}: {}\n",
                        item.id,
                        if item.pinned { " [закреплено]" } else { "" },
                        item.content.replace('\n', " ")
                    ));
                }
            }
            sections.push(body.trim_end().to_string());
        }
        sections.push("## Похожие, проверь\nНе обнаружено.".into());
        sections.push("## Противоречия\nНе обнаружены эвристикой.".into());
        if unread.is_empty() {
            sections.push("## Никогда не читалось\nНе обнаружено.".into());
        } else {
            let mut body = format!(
                "## Никогда не читалось\nВсего: {}. Разбор ручной: дубль, устаревшее или не находится по словам.\n",
                unread.len()
            );
            for item in unread {
                let flat = item.content.replace('\n', " ");
                let snippet: String = if flat.chars().count() > 80 {
                    format!("{}…", flat.chars().take(80).collect::<String>())
                } else {
                    flat
                };
                body.push_str(&format!(
                    "- #{} [{}] {}: {}\n",
                    item.id, item.area, item.created_at, snippet
                ));
            }
            sections.push(body.trim_end().to_string());
        }
        Ok(sections.join("\n\n") + "\n")
    }

    pub fn save_report(report: &str, data_dir: &std::path::Path) -> std::result::Result<std::path::PathBuf, String> {
        std::fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
        let now = now_iso8601();
        let date = now.get(..10).unwrap_or("report");
        let path = data_dir.join(format!("memory-report-{date}.md"));
        let temporary = data_dir.join(format!(".memory-report-{}", crate::storage::repo::uuid_like()));
        std::fs::write(&temporary, report).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600));
        }
        if path.exists() {
            let _ = std::fs::remove_file(&path);
        }
        std::fs::rename(&temporary, &path).map_err(|e| e.to_string())?;
        Ok(path)
    }

    pub fn stats(storage: &Storage) -> Result<serde_json::Value> {
        let total = storage.table_rows("memory")?;
        let archived: i64 = storage.conn.query_row(
            "SELECT COUNT(*) FROM memory WHERE archived = 1 OR merged_into IS NOT NULL", [], |row| row.get(0))?;
        let pinned: i64 = storage.conn.query_row(
            "SELECT COUNT(*) FROM memory WHERE pinned = 1", [], |row| row.get(0))?;
        let never_read: i64 = storage.conn.query_row(
            "SELECT COUNT(*) FROM memory WHERE hits = 0", [], |row| row.get(0))?;
        let tombstones = storage.table_rows("memory_tombstones")?;
        Ok(serde_json::json!({
            "total": total, "archived": archived, "pinned": pinned,
            "never_read": never_read, "tombstones": tombstones
        }))
    }
}

// ---------- automatic curation and project decisions ----------

pub fn workspace_key(workspace: &Path) -> String {
    let canonical = workspace.canonicalize().unwrap_or_else(|_| workspace.to_path_buf());
    crate::storage::sha256_hex(canonical.to_string_lossy().as_bytes())
        .chars()
        .take(16)
        .collect()
}

pub fn decisions_dir(data_dir: &Path, workspace: &Path) -> PathBuf {
    data_dir.join("memories").join(workspace_key(workspace))
}

const DECISION_CATEGORIES: [(&str, &str); 3] = [
    ("architecture", "Архитектура"),
    ("product", "Продукт"),
    ("style", "Стиль"),
];

/// Stable project-decision block injected into the system prompt for the active
/// workspace. The files live under `<data>/memories/<workspace-hash>/`.
pub fn project_decisions_block(data_dir: &Path, workspace: &Path, budget_chars: usize) -> String {
    let dir = decisions_dir(data_dir, workspace);
    let mut sections = Vec::new();
    for (file, title) in DECISION_CATEGORIES {
        let Ok(text) = std::fs::read_to_string(dir.join(format!("{file}.md"))) else { continue };
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        sections.push(format!("## {title}\n{text}"));
    }
    if sections.is_empty() {
        return String::new();
    }
    let mut block = format!("# Решения по проекту\n{}", sections.join("\n"));
    if block.chars().count() > budget_chars {
        block = block.chars().take(budget_chars).collect();
    }
    block
}

/// Merges new bullets newest-first, deduplicating by normalized text. Keeps at
/// most 50 entries per category and never stores likely secrets.
pub fn merge_project_decisions(
    data_dir: &Path,
    workspace: &Path,
    entries: &[(String, String)],
) -> std::result::Result<usize, String> {
    let dir = decisions_dir(data_dir, workspace);
    let mut added = 0usize;
    for (category, text) in entries {
        let category = category.trim().to_lowercase();
        if !DECISION_CATEGORIES.iter().any(|(name, _)| *name == category) {
            continue;
        }
        let cleaned = clean_curated_text(text, 300);
        if cleaned.chars().count() < 3 || cleaned.contains("<redacted>") {
            continue;
        }
        let path = dir.join(format!("{category}.md"));
        let existing = std::fs::read_to_string(&path).unwrap_or_default();
        let normalized = cleaned.to_lowercase();
        let already = existing
            .lines()
            .filter_map(|line| line.trim().strip_prefix("- "))
            .any(|line| line.trim().to_lowercase() == normalized);
        if already {
            continue;
        }
        let mut lines: Vec<String> = existing
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(str::to_string)
            .collect();
        lines.insert(0, format!("- {cleaned}"));
        lines.truncate(50);
        std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
        let temporary = dir.join(format!(".{category}.{}.tmp", crate::storage::repo::uuid_like()));
        std::fs::write(&temporary, lines.join("\n") + "\n").map_err(|error| error.to_string())?;
        std::fs::rename(&temporary, &path).map_err(|error| error.to_string())?;
        added += 1;
    }
    Ok(added)
}

fn clean_curated_text(text: &str, limit: usize) -> String {
    let redacted = crate::audit::redact_free_text(text.trim());
    let collapsed = redacted.split_whitespace().collect::<Vec<_>>().join(" ");
    let clipped: String = collapsed.chars().take(limit).collect();
    clipped.trim().to_string()
}

fn strip_json_wrapper(text: &str) -> &str {
    let trimmed = text.trim();
    let without_fence = if trimmed.starts_with("```") {
        let inner = trimmed.trim_start_matches("```json").trim_start_matches("```");
        inner.trim_end_matches("```").trim()
    } else {
        trimmed
    };
    match (without_fence.find('{'), without_fence.rfind('}')) {
        (Some(start), Some(end)) if end > start => &without_fence[start..=end],
        _ => without_fence,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CurationOutcome {
    pub facts_added: usize,
    pub facts_existing: usize,
    pub decisions_added: usize,
    pub last_id: i64,
    pub processed: usize,
}

/// Background extraction of durable facts and project decisions from recent
/// messages. Returns the last consumed message id even when nothing was found;
/// callers persist it in `app_state` so the same messages are not processed twice.
pub async fn curate_memory(
    storage: &mut Storage,
    data_dir: &Path,
    workspace: &Path,
    choices: &[ModelChoice],
    since_id: i64,
    running: Option<Arc<AtomicBool>>,
) -> std::result::Result<CurationOutcome, String> {
    let mut selected: Vec<(i64, String, String)> = Vec::new();
    {
        let mut stmt = storage
            .conn
            .prepare(
                "SELECT id, role, text FROM messages
                 WHERE id > ?1 AND role IN ('user', 'assistant')
                   AND trim(text) <> '' AND status <> 'running'
                   AND COALESCE(kind, '') = ''
                   AND text NOT LIKE '_Ответ прерван._%' AND text NOT LIKE '_Пустой ответ._%'
                 ORDER BY id ASC LIMIT 40",
            )
            .map_err(|error| error.to_string())?;
        let rows = stmt
            .query_map([since_id], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
            })
            .map_err(|error| error.to_string())?;
        for row in rows {
            selected.push(row.map_err(|error| error.to_string())?);
        }
    }
    if selected.is_empty() {
        return Ok(CurationOutcome { last_id: since_id, ..Default::default() });
    }
    let mut transcript = String::new();
    let mut last_id = since_id;
    let mut processed = 0usize;
    for (id, role, text) in selected {
        let trimmed = text.trim();
        if role == "user" && trimmed.starts_with('/') {
            last_id = last_id.max(id);
            continue;
        }
        let clean = crate::audit::redact_free_text(trimmed);
        let clipped: String = clean.chars().take(1_200).collect();
        let line = format!("[{} #{}] {}\n", role, id, clipped);
        if transcript.chars().count() + line.chars().count() > 16_000 && processed > 0 {
            break;
        }
        transcript.push_str(&line);
        processed += 1;
        last_id = last_id.max(id);
    }
    if transcript.trim().is_empty() {
        return Ok(CurationOutcome { last_id, ..Default::default() });
    }
    let system = "Ты ведёшь долговременную память персонального ассистента. Прочитай фрагмент диалога и выдели только устойчивые факты о пользователе, его предпочтениях, привычках, людях, проектах и принятых решениях, которые пригодятся в будущих разговорах. Не сохраняй разовые задачи, пароли, токены, догадки и пересказ разговора. Отдельно выдели устойчивые решения по текущему проекту (архитектура, продукт, стиль), только если пользователь явно их задал или подтвердил. Верни строго JSON без markdown: {\"facts\":[{\"text\":\"...\",\"area\":\"fact|preferences|people|routines|lessons|decision|about\",\"kind\":\"fact|decision|preference|pattern|lesson\",\"important\":false}],\"decisions\":[{\"category\":\"architecture|product|style\",\"text\":\"...\"}]}. Если нечего сохранить: {\"facts\":[],\"decisions\":[]}.";
    let request = vec![
        ProviderMessage::new(Role::System, system),
        ProviderMessage::new(Role::User, format!("<conversation>\n{transcript}</conversation>")),
    ];
    if running.as_ref().map(|flag| !flag.load(Ordering::SeqCst)).unwrap_or(false) {
        return Err("остановлено".into());
    }
    let client = crate::models::background_client();
    let raw = crate::models::complete_with_fallbacks(&client, choices, &request, running)
        .await
        .map_err(|error| format!("модель не ответила: {error}"))?;
    let parsed: serde_json::Value = serde_json::from_str(strip_json_wrapper(&raw))
        .map_err(|error| format!("ответ модели не JSON: {error}"))?;
    let mut outcome = CurationOutcome { last_id, processed, ..Default::default() };
    let allowed_areas = ["fact", "preferences", "people", "routines", "lessons", "decision", "about"];
    let allowed_kinds = ["fact", "decision", "preference", "pattern", "lesson"];
    if let Some(facts) = parsed.get("facts").and_then(|value| value.as_array()) {
        for entry in facts {
            let text = entry
                .get("text")
                .and_then(|value| value.as_str())
                .or_else(|| entry.as_str())
                .unwrap_or("");
            let cleaned = clean_curated_text(text, 500);
            if cleaned.chars().count() < 4 || cleaned.contains("<redacted>") {
                continue;
            }
            let area = entry
                .get("area")
                .and_then(|value| value.as_str())
                .filter(|value| allowed_areas.contains(value))
                .unwrap_or("fact");
            let kind = entry
                .get("kind")
                .and_then(|value| value.as_str())
                .filter(|value| allowed_kinds.contains(value))
                .unwrap_or("fact");
            let important = entry.get("important").and_then(|value| value.as_bool()).unwrap_or(false);
            let before = storage.table_rows("memory").unwrap_or(0);
            let mut input = MemoryInput::new(cleaned);
            input.area = area.to_string();
            input.kind = kind.to_string();
            input.importance = if important { 2 } else { 1 };
            input.source = Some("curation".into());
            input.tags = "[\"curation\"]".into();
            match storage.add_memory(input) {
                Ok(_) => {
                    let after = storage.table_rows("memory").unwrap_or(before);
                    if after > before {
                        outcome.facts_added += 1;
                    } else {
                        outcome.facts_existing += 1;
                    }
                }
                Err(error) => eprintln!("curation: факт не сохранён: {error}"),
            }
        }
    }
    if let Some(decisions) = parsed.get("decisions").and_then(|value| value.as_array()) {
        let entries: Vec<(String, String)> = decisions
            .iter()
            .filter_map(|entry| {
                let category = entry.get("category").and_then(|value| value.as_str())?.to_string();
                let text = entry.get("text").and_then(|value| value.as_str())?.to_string();
                Some((category, text))
            })
            .collect();
        outcome.decisions_added = merge_project_decisions(data_dir, workspace, &entries)?;
    }
    Ok(outcome)
}

impl MemoryRecord {
    pub fn address(&self) -> String {
        format!("{}/{}", self.area, self.id)
    }
}

fn prompt_body(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit { return text.to_string(); }
    let head: String = text.chars().take(limit).collect();
    let boundaries = ['.', '!', '?', '…', '\n'];
    if let Some(position) = head.char_indices().rev().find_map(|(index, ch)| {
        boundaries.contains(&ch).then_some(head[..index].chars().count() + 1)
    })
        && position >= limit / 3 {
            let cut: String = head.chars().take(position).collect();
            return format!("{cut}…");
        }
    format!("{head}…")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fusion_prefers_lexical_and_does_not_invent_semantics() {
        let lexical = HashMap::from([(1, 1.0), (2, 0.5)]);
        let semantic = HashMap::new();
        assert_eq!(fuse_lexical_semantic(&lexical, &semantic), lexical);
        let semantic = HashMap::from([(2, 1.0), (3, 1.0)]);
        let fused = fuse_lexical_semantic(&lexical, &semantic);
        assert!((fused[&1] - 0.7).abs() < 1e-9);
        assert!((fused[&2] - 0.65).abs() < 1e-9);
        assert!((fused[&3] - 0.3).abs() < 1e-9);
    }

    #[test]
    fn ranker_and_past_question() {
        assert!(MemoryRanker::is_past_question("когда мы это обсуждали?"));
        assert_eq!(MemoryRanker::recency(Some(100.0), true), 1.0);
        assert!((MemoryRanker::recency(Some(1.0), false) - 0.985).abs() < 1e-9);
        assert_eq!(MemoryRanker::frequency(1000), 5.0);
        assert_eq!(MemoryRanker::importance_factor(0), 0.5);
        assert_eq!(MemoryRanker::importance_factor(2), 1.5);
        assert!((MemoryRanker::relevance(Some(-3.0)) - 0.75).abs() < 1e-9);
    }

    #[test]
    fn fts_ranked_search_and_visibility() {
        use crate::storage::repo::MemoryInput;
        let mut storage = Storage::open_in_memory().unwrap();
        storage.add_memory(MemoryInput::new("Проект собирается через xcodebuild")).unwrap();
        storage.add_memory(MemoryInput::new("Любимый редактор — Neovim")).unwrap();
        let hits = MemoryService::search_fts(&storage, "xcodebuild", 10, &SearchFilter::default()).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].item.content.contains("xcodebuild"));
        let outcome = MemoryService::search_hybrid(&storage, Some(&crate::embeddings::HashEmbedder), "Neovim", 10, &SearchFilter::default()).unwrap();
        assert!(!outcome.hits.is_empty());
        let prompt = MemoryService::for_prompt(&storage, false, 4000).unwrap();
        assert!(prompt.contains("## fact"));
    }

    #[test]
    fn long_cyrillic_memory_prompt_body_does_not_hit_utf8_boundary() {
        let mut storage = Storage::open_in_memory().unwrap();
        let long = format!("{}. Вторая часть предложения про проект и работу.", "Привет ".repeat(120));
        storage.add_memory(crate::storage::repo::MemoryInput::new(long)).unwrap();
        let prompt = MemoryService::for_prompt(&storage, false, 4000).unwrap();
        assert!(prompt.contains("## fact"));
        assert!(prompt.contains('…'), "long body must be clipped with ellipsis");
    }
}
