//! Workspace code index and semantic/regex search, ported from
//! `WorkspaceIndexer.swift` / `HybridSearch.swift` onto the existing memory,
//! embeddings and indexed_files tables (no schema changes).

use crate::embeddings::{Embedder, EmbeddingsService};
use crate::storage::{now_iso8601, sha256_hex, Storage};
use regex::Regex;
use rusqlite::params;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

const TEXT_EXTENSIONS: &[&str] = &[
    "swift", "m", "mm", "h", "c", "cpp", "hpp", "js", "jsx", "ts", "tsx",
    "py", "rb", "go", "rs", "php", "java", "kt", "sql", "sh", "zsh",
    "md", "txt", "json", "yml", "yaml", "toml", "ini", "cfg", "css", "scss",
    "html", "xml", "vue", "svelte",
];
const SKIP_DIRECTORIES: &[&str] = &[
    ".git", "node_modules", ".build", "build", "dist", "vendor", ".venv", "venv",
    "Pods", "DerivedData", ".next", "target", "__pycache__",
];
const MAX_FILE_SIZE: u64 = 512 * 1024;
const CHUNK_SIZE: usize = 1_200;
const MAX_FILES: usize = 3_000;

#[derive(Debug, Clone)]
pub struct Chunk {
    pub text: String,
    pub line_start: i64,
    pub line_end: i64,
    pub ordinal: i64,
    pub symbol: Option<String>,
    pub hash: String,
}

fn is_secret_config(name: &str) -> bool {
    let lower = name.to_lowercase();
    if lower == ".env" || lower.starts_with(".env.") || lower.ends_with(".env") {
        return true;
    }
    ["secret", "credential", "password", "passwd", "id_rsa", "id_ed25519", ".pem", ".p12", ".pfx", "token"]
        .iter()
        .any(|needle| lower.contains(needle))
}

pub fn collect_index_files(root: &Path, max_files: usize) -> (Vec<PathBuf>, bool) {
    let mut files = Vec::new();
    let mut limit_hit = false;
    let mut stack = vec![root.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else { continue };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') && !name.starts_with(".env") {
                // Hidden source folders/files are skipped like Swift .skipsHiddenFiles.
                if path.is_dir() {
                    continue;
                }
            }
            if path.is_dir() {
                if SKIP_DIRECTORIES.contains(&name.as_str()) || name.starts_with('.') {
                    continue;
                }
                stack.push(path);
                continue;
            }
            let ext = path.extension().and_then(|value| value.to_str()).unwrap_or("").to_lowercase();
            if !TEXT_EXTENSIONS.contains(&ext.as_str()) || is_secret_config(&name) {
                continue;
            }
            let size = entry.metadata().map(|meta| meta.len()).unwrap_or(0);
            if size > MAX_FILE_SIZE {
                continue;
            }
            files.push(path);
            if files.len() >= max_files {
                limit_hit = true;
                return (files, limit_hit);
            }
        }
    }
    files.sort();
    (files, limit_hit)
}

fn declaration_symbol(line: &str) -> Option<String> {
    static RE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"^\s*(?:pub\s+|async\s+|export\s+|static\s+|private\s+|protected\s+|public\s+)*(func|fn|def|class|struct|enum|trait|impl|interface|type|actor|protocol|extension|namespace|function)\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap()
    });
    static HEADING: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"^\s{0,3}#{1,6}\s+(.+?)\s*$").unwrap()
    });
    if let Some(caps) = RE.captures(line) {
        return Some(format!("{} {}", &caps[1], &caps[2]));
    }
    HEADING.captures(line).map(|caps| caps[1].trim().to_string())
}

pub fn chunk_file(text: &str) -> Vec<Chunk> {
    if text.trim().chars().count() <= 20 {
        return Vec::new();
    }
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        return Vec::new();
    }
    let mut starts: Vec<usize> = vec![0];
    for (index, line) in lines.iter().enumerate() {
        if index > 0 && declaration_symbol(line).is_some() {
            starts.push(index);
        }
    }
    starts.dedup();
    let mut chunks = Vec::new();
    let mut ordinal = 0i64;
    for (position, start) in starts.iter().enumerate() {
        let end = starts.get(position + 1).copied().unwrap_or(lines.len());
        let symbol = declaration_symbol(lines[*start]);
        let mut current_start = *start;
        let mut current_len = 0usize;
        for index in *start..end {
            let line = lines[index];
            let line_len = line.chars().count() + 1;
            if current_len > 0 && current_len + line_len > CHUNK_SIZE {
                push_chunk(&mut chunks, &lines[current_start..index], current_start, symbol.clone(), &mut ordinal);
                current_start = index;
                current_len = 0;
            }
            current_len += line_len;
        }
        if current_start < end {
            push_chunk(&mut chunks, &lines[current_start..end], current_start, symbol.clone(), &mut ordinal);
        }
    }
    chunks
}

fn push_chunk(
    chunks: &mut Vec<Chunk>,
    lines: &[&str],
    start_index: usize,
    symbol: Option<String>,
    ordinal: &mut i64,
) {
    if lines.is_empty() {
        return;
    }
    let text = lines.join("\n");
    let trimmed = text.trim();
    if trimmed.chars().count() <= 20 {
        return;
    }
    if trimmed.chars().count() <= CHUNK_SIZE {
        chunks.push(Chunk {
            hash: sha256_hex(trimmed.as_bytes()),
            text: trimmed.to_string(),
            line_start: start_index as i64 + 1,
            line_end: (start_index + lines.len()) as i64,
            ordinal: *ordinal,
            symbol,
        });
        *ordinal += 1;
        return;
    }
    // A single gigantic line/block: split with overlap while keeping the line range.
    let chars: Vec<char> = trimmed.chars().collect();
    let mut cursor = 0usize;
    while cursor < chars.len() {
        let end = (cursor + CHUNK_SIZE).min(chars.len());
        let piece: String = chars[cursor..end].iter().collect();
        let piece = piece.trim();
        if piece.chars().count() > 20 {
            chunks.push(Chunk {
                hash: sha256_hex(piece.as_bytes()),
                text: piece.to_string(),
                line_start: start_index as i64 + 1,
                line_end: (start_index + lines.len()) as i64,
                ordinal: *ordinal,
                symbol: symbol.clone(),
            });
            *ordinal += 1;
        }
        if end >= chars.len() {
            break;
        }
        cursor = end.saturating_sub(200).max(cursor + 1);
    }
}

fn root_prefix(root: &Path) -> String {
    let text = root.to_string_lossy().to_string();
    text.trim_end_matches('/').to_string()
}

fn existing_sources(storage: &Storage, root: &Path) -> Result<HashSet<String>, String> {
    let prefix = root_prefix(root);
    let mut stmt = storage.conn.prepare(
        "SELECT DISTINCT source FROM memory WHERE scope = 'workspace' AND source IS NOT NULL",
    ).map_err(|error| error.to_string())?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0)).map_err(|error| error.to_string())?;
    let mut out = HashSet::new();
    for source in rows.flatten() {
        if source == prefix || source.starts_with(&format!("{prefix}/")) || source.starts_with(&format!("{prefix}\\")) {
            out.insert(source);
        }
    }
    Ok(out)
}

fn delete_source_chunks(storage: &Storage, source: &str) -> Result<(), String> {
    let mut stmt = storage.conn.prepare(
        "SELECT id FROM memory WHERE scope = 'workspace' AND source = ?1",
    ).map_err(|error| error.to_string())?;
    let ids: Vec<i64> = stmt.query_map([source], |row| row.get(0))
        .map_err(|error| error.to_string())?
        .collect::<rusqlite::Result<_>>()
        .map_err(|error| error.to_string())?;
    for id in &ids {
        storage.conn.execute(
            "DELETE FROM embeddings WHERE ref_kind = 'memory' AND ref_id = ?1",
            [id.to_string()],
        ).map_err(|error| error.to_string())?;
    }
    storage.conn.execute("DELETE FROM memory WHERE scope = 'workspace' AND source = ?1", [source])
        .map_err(|error| error.to_string())?;
    storage.conn.execute("DELETE FROM indexed_files WHERE path = ?1", [source])
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn has_vector(storage: &Storage, hash: &str) -> bool {
    storage.conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM embeddings WHERE ref_kind = 'memory' AND text_hash = ?1)",
        [hash],
        |row| row.get::<_, i64>(0),
    ).map(|value| value != 0).unwrap_or(false)
}

struct IndexStats {
    files_seen: usize,
    files_indexed: usize,
    files_changed: usize,
    files_skipped: usize,
    chunks_indexed: usize,
    vectors_computed: usize,
    files_deleted: usize,
    note: Option<String>,
}

fn sync_file_chunks(
    storage: &mut Storage,
    root: &Path,
    file: &Path,
    chunks: &[Chunk],
    embedder: Option<&dyn Embedder>,
    stats: &mut IndexStats,
) -> Result<Vec<i64>, String> {
    let source = file.to_string_lossy().to_string();
    let existing: Vec<(i64, Option<String>)> = {
        let mut stmt = storage.conn.prepare(
            "SELECT id, content_hash FROM memory WHERE scope = 'workspace' AND source = ?1",
        ).map_err(|error| error.to_string())?;
        let rows = stmt.query_map([&source], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(|error| error.to_string())?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(|error| error.to_string())?
    };
    let hashes: HashSet<&str> = chunks.iter().map(|chunk| chunk.hash.as_str()).collect();
    let mut by_hash: HashMap<String, i64> = HashMap::new();
    let mut stale: Vec<i64> = Vec::new();
    for (id, hash) in existing {
        if let Some(hash) = hash
            && hashes.contains(hash.as_str())
            && !by_hash.contains_key(&hash)
        {
            by_hash.insert(hash, id);
            continue;
        }
        stale.push(id);
    }
    for id in &stale {
        storage.conn.execute("DELETE FROM memory WHERE id = ?1", [id]).map_err(|error| error.to_string())?;
        storage.conn.execute(
            "DELETE FROM embeddings WHERE ref_kind = 'memory' AND ref_id = ?1",
            [id.to_string()],
        ).map_err(|error| error.to_string())?;
    }
    let now = now_iso8601();
    let root_text = root.to_string_lossy().to_string();
    let file_name = file.file_name().map(|value| value.to_string_lossy().to_string()).unwrap_or_default();
    let mut ids = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        if let Some(id) = by_hash.get(&chunk.hash) {
            ids.push(*id);
            continue;
        }
        let tags = serde_json::to_string(&vec![
            file_name.clone(),
            chunk.symbol.clone().unwrap_or_default(),
        ]).unwrap_or_else(|_| "[]".into());
        storage.conn.execute(
            r#"INSERT INTO memory (scope, workspace_root, content, kind, tags, source, pinned,
                content_hash, line_start, line_end, chunk_ordinal, subject, created_at, updated_at)
               VALUES ('workspace', ?1, ?2, 'code', ?3, ?4, 0, ?5, ?6, ?7, ?8, ?9, ?10, ?10)"#,
            params![
                root_text,
                chunk.text,
                tags,
                source,
                chunk.hash,
                chunk.line_start,
                chunk.line_end,
                chunk.ordinal,
                chunk.symbol,
                now,
            ],
        ).map_err(|error| error.to_string())?;
        let id = storage.conn.last_insert_rowid();
        by_hash.insert(chunk.hash.clone(), id);
        ids.push(id);
    }
    if let Some(embedder) = embedder {
        let mut missing: Vec<usize> = Vec::new();
        for (index, chunk) in chunks.iter().enumerate() {
            if !has_vector(storage, &chunk.hash) {
                missing.push(index);
            }
        }
        if !missing.is_empty() {
            let mut computed = Vec::new();
            for batch in missing.chunks(16) {
                let texts: Vec<String> = batch.iter().map(|index| chunks[*index].text.clone()).collect();
                match embedder.embed(&texts) {
                    Ok(vectors) => computed.extend(batch.iter().copied().zip(vectors)),
                    Err(error) => {
                        stats.note = Some(format!("эмбеддинги недоступны — индексирую только текст ({error})"));
                        break;
                    }
                }
            }
            for (index, vector) in computed {
                if let Some(id) = ids.get(index)
                    && let Err(error) = EmbeddingsService::store(
                        storage,
                        "memory",
                        &id.to_string(),
                        &vector,
                        embedder.name(),
                        Some(&chunks[index].hash),
                    )
                {
                    stats.note = Some(format!("вектор не сохранён: {error}"));
                } else {
                    stats.vectors_computed += 1;
                }
            }
        }
    } else if stats.note.is_none() && !chunks.is_empty() {
        stats.note = Some("эмбеддинги недоступны — индексирую только текст".into());
    }
    Ok(ids)
}

pub fn index_workspace(
    storage: &mut Storage,
    embedder: Option<&dyn Embedder>,
    root: &Path,
) -> Result<String, String> {
    let started = Instant::now();
    let (files, limit_hit) = collect_index_files(root, MAX_FILES);
    let existing = existing_sources(storage, root)?;
    let mut seen = HashSet::new();
    let mut stats = IndexStats {
        files_seen: files.len(),
        files_indexed: 0,
        files_changed: 0,
        files_skipped: 0,
        chunks_indexed: 0,
        vectors_computed: 0,
        files_deleted: 0,
        note: None,
    };
    for file in &files {
        let source = file.to_string_lossy().to_string();
        let Ok(text) = std::fs::read_to_string(file) else {
            stats.files_skipped += 1;
            continue;
        };
        let file_hash = sha256_hex(text.as_bytes());
        let unchanged: Option<String> = storage.conn.query_row(
            "SELECT hash FROM indexed_files WHERE path = ?1",
            [&source],
            |row| row.get(0),
        ).ok();
        seen.insert(source.clone());
        if unchanged.as_deref() == Some(file_hash.as_str()) {
            stats.files_skipped += 1;
            continue;
        }
        let chunks = chunk_file(&text);
        if chunks.is_empty() {
            delete_source_chunks(storage, &source)?;
        } else {
            sync_file_chunks(storage, root, file, &chunks, embedder, &mut stats)?;
            stats.chunks_indexed += chunks.len();
        }
        storage.conn.execute(
            "INSERT INTO indexed_files (path, hash, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(path) DO UPDATE SET hash = excluded.hash, updated_at = excluded.updated_at",
            params![source, file_hash, now_iso8601()],
        ).map_err(|error| error.to_string())?;
        stats.files_indexed += 1;
        stats.files_changed += 1;
    }
    if !limit_hit {
        let stale: Vec<String> = existing.into_iter().filter(|source| !seen.contains(source)).collect();
        for source in stale {
            delete_source_chunks(storage, &source)?;
            stats.files_deleted += 1;
        }
    } else if stats.note.is_none() {
        stats.note = Some(format!("лимит {MAX_FILES} файлов: покрытие неполное"));
    }
    let elapsed_ms = started.elapsed().as_millis();
    let note = stats.note.as_ref().map(|value| format!(" Замечание: {value}.")).unwrap_or_default();
    if stats.files_changed == 0 && stats.files_deleted == 0 {
        return Ok(format!(
            "Изменений нет: {} файлов, ничего не менялось. Фрагментов: {}; заняло {} мс.{note}",
            stats.files_seen, stats.chunks_indexed, elapsed_ms
        ));
    }
    Ok(format!(
        "Изменено: {}, удалено: {}, векторов посчитано: {}\nФрагментов: {}, пропущено файлов: {}\nФайлов просмотрено: {}, заняло: {} мс.{note}",
        stats.files_changed,
        stats.files_deleted,
        stats.vectors_computed,
        stats.chunks_indexed,
        stats.files_skipped,
        stats.files_seen,
        elapsed_ms
    ))
}

#[derive(Debug, Clone)]
struct SearchHit {
    path: String,
    line: i64,
    snippet: String,
    score: f64,
}

pub fn search_code(
    storage: &Storage,
    embedder: Option<&dyn Embedder>,
    workspace: &Path,
    query: &str,
    limit: usize,
) -> Result<String, String> {
    let limit = limit.clamp(1, 30);
    let words: Vec<String> = query
        .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
        .filter(|word| word.chars().count() > 2)
        .map(regex::escape)
        .collect();
    let pattern = if words.is_empty() {
        regex::escape(query)
    } else {
        words.join("|")
    };
    let regex = Regex::new(&format!("(?i){pattern}")).map_err(|error| error.to_string())?;
    let mut lexical: Vec<(String, i64, String)> = Vec::new();
    let (files, _) = collect_index_files(workspace, 4_000);
    for file in files {
        let Ok(text) = std::fs::read_to_string(&file) else { continue };
        let path = file.to_string_lossy().to_string();
        for (index, line) in text.lines().enumerate() {
            if regex.is_match(line) {
                lexical.push((path.clone(), index as i64 + 1, line.trim().chars().take(240).collect()));
                if lexical.len() >= limit * 4 {
                    break;
                }
            }
        }
        if lexical.len() >= limit * 4 {
            break;
        }
    }
    let mut semantic: Vec<(String, i64, String)> = Vec::new();
    if let Some(embedder) = embedder
        && let Ok(vector) = EmbeddingsService::embed_text(embedder, query)
        && let Ok(matches) = EmbeddingsService::best_matches(storage, "memory", &vector, limit * 4)
    {
        let prefix = root_prefix(workspace);
        for (id_text, _score) in matches {
            let Ok(id) = id_text.parse::<i64>() else { continue };
            let Ok(Some(item)) = storage.get_memory(id) else { continue };
            if item.kind != "code" || item.scope != "workspace" {
                continue;
            }
            let Some(source) = item.source else { continue };
            if source != prefix && !source.starts_with(&format!("{prefix}/")) && !source.starts_with(&format!("{prefix}\\")) {
                continue;
            }
            let snippet: String = item.content.split_whitespace().collect::<Vec<_>>().join(" ");
            semantic.push((
                source,
                item.line_start.unwrap_or(1),
                snippet.chars().take(240).collect(),
            ));
            if semantic.len() >= limit * 4 {
                break;
            }
        }
    }
    let mut scores: HashMap<(String, i64), f64> = HashMap::new();
    let mut snippets: BTreeMap<(String, i64), String> = BTreeMap::new();
    for (rank, (path, line, snippet)) in lexical.iter().enumerate() {
        scores.entry((path.clone(), *line)).or_insert(0.0);
        *scores.get_mut(&(path.clone(), *line)).unwrap() += 0.7 / (rank as f64 + 1.0);
        snippets.entry((path.clone(), *line)).or_insert_with(|| snippet.clone());
    }
    for (rank, (path, line, snippet)) in semantic.iter().enumerate() {
        scores.entry((path.clone(), *line)).or_insert(0.0);
        *scores.get_mut(&(path.clone(), *line)).unwrap() += 0.3 / (rank as f64 + 1.0);
        snippets.entry((path.clone(), *line)).or_insert_with(|| snippet.clone());
    }
    let mode = if !lexical.is_empty() && !semantic.is_empty() {
        "hybrid"
    } else if !semantic.is_empty() {
        "semantic"
    } else {
        "regex"
    };
    let mut hits: Vec<SearchHit> = scores.into_iter().map(|((path, line), score)| SearchHit {
        snippet: snippets.get(&(path.clone(), line)).cloned().unwrap_or_default(),
        path,
        line,
        score,
    }).collect();
    hits.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
    hits.truncate(limit);
    if hits.is_empty() {
        return Ok(format!("совпадений не найдено (режим: {mode})"));
    }
    let prefix = root_prefix(workspace);
    let mut out = vec![format!("Режим поиска: {mode}")];
    for hit in hits {
        let display = hit.path.strip_prefix(&format!("{prefix}/")).unwrap_or(&hit.path);
        out.push(format!("{display}:{}: {}", hit.line, hit.snippet));
    }
    Ok(out.join("\n"))
}
