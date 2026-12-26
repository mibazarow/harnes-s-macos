//! Embeddings storage and cosine search. The storage format is the Swift one:
//! 768-dim L2-normalized float32 little-endian BLOB, model `embeddinggemma-2`.
//! Primary backend is `OllamaEmbedder` (`POST /api/embed`, model `embeddinggemma`) —
//! cross-platform, local, no extra runtime. `HashEmbedder` remains only for tests and
//! offline fallback.

use crate::storage::{now_iso8601, sha256_hex, Result, Storage};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

pub const MODEL: &str = "embeddinggemma-2";
pub const DIM: usize = 768;
pub const DEFAULT_OLLAMA_ENDPOINT: &str = "http://127.0.0.1:11434";
pub const DEFAULT_OLLAMA_MODEL: &str = "embeddinggemma:latest";

pub trait Embedder: Send + Sync {
    /// Also the `model` value stored in the `embeddings` table.
    fn name(&self) -> &'static str;
    fn embed(&self, texts: &[String]) -> std::result::Result<Vec<Vec<f32>>, String>;
}

/// Cross-platform embeddings through a locally running Ollama.
/// Uses plain HTTP on `127.0.0.1:11434` via std::net (no platform-specific runtime).
/// Configure with `HARNESS_OLLAMA_URL` / `HARNESS_OLLAMA_EMBED_MODEL`; defaults match
/// `ollama pull embeddinggemma`.
#[derive(Debug, Clone)]
pub struct OllamaEmbedder {
    pub endpoint: String,
    pub model: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OllamaStatus {
    pub endpoint: String,
    pub model: String,
    pub available: bool,
    pub has_model: bool,
    pub models: Vec<String>,
}

impl OllamaEmbedder {
    pub fn from_env() -> Self {
        let endpoint = std::env::var("HARNESS_OLLAMA_URL")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_OLLAMA_ENDPOINT.to_string());
        let model = std::env::var("HARNESS_OLLAMA_EMBED_MODEL")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_OLLAMA_MODEL.to_string());
        Self { endpoint, model }
    }

    pub fn new(endpoint: impl Into<String>, model: impl Into<String>) -> Self {
        Self { endpoint: endpoint.into(), model: model.into() }
    }

    pub fn status(&self) -> OllamaStatus {
        let mut status = OllamaStatus {
            endpoint: self.endpoint.clone(),
            model: self.model.clone(),
            available: false,
            has_model: false,
            models: Vec::new(),
        };
        let Ok(value) = http_json(&self.endpoint, "GET", "/api/tags", None) else { return status };
        status.available = true;
        status.models = value.get("models").and_then(|v| v.as_array())
            .map(|items| items.iter().filter_map(|item| item.get("name").and_then(|n| n.as_str()).map(str::to_string)).collect())
            .unwrap_or_default();
        let wanted_family = self.model.split(':').next().unwrap_or(&self.model);
        status.has_model = status.models.iter().any(|name| name == &self.model || name.starts_with(&format!("{wanted_family}:")));
        status
    }
}

impl Embedder for OllamaEmbedder {
    fn name(&self) -> &'static str {
        // Same model id as Swift stores in `embeddings.model`, so query vectors and
        // vectors written by the Swift build share one namespace.
        MODEL
    }

    fn embed(&self, texts: &[String]) -> std::result::Result<Vec<Vec<f32>>, String> {
        if texts.is_empty() { return Ok(Vec::new()); }
        let body = serde_json::json!({"model": self.model, "input": texts});
        let value = http_json(&self.endpoint, "POST", "/api/embed", Some(&body.to_string()))?;
        let embeddings = value.get("embeddings").and_then(|v| v.as_array())
            .ok_or_else(|| "Ollama не вернул embeddings".to_string())?;
        if embeddings.len() != texts.len() {
            return Err(format!("Ollama вернул {} векторов на {} текстов", embeddings.len(), texts.len()));
        }
        let mut result = Vec::with_capacity(texts.len());
        for entry in embeddings {
            let mut vector: Vec<f32> = entry.as_array()
                .ok_or_else(|| "Ollama вернул вектор неверного формата".to_string())?
                .iter()
                .filter_map(|value| value.as_f64().map(|number| number as f32))
                .collect();
            if vector.len() != DIM {
                return Err(format!("Ollama вернул вектор размерности {}, ожидалось {DIM}", vector.len()));
            }
            normalize(&mut vector);
            result.push(vector);
        }
        Ok(result)
    }
}

pub fn default_embedder() -> Box<dyn Embedder> {
    Box::new(OllamaEmbedder::from_env())
}

/// Minimal HTTP/1.1 client over std::net for the local Ollama endpoint. Handles both
/// Content-Length and chunked responses; no extra runtime or TLS dependency.
fn http_json(endpoint: &str, method: &str, path: &str, body: Option<&str>) -> std::result::Result<serde_json::Value, String> {
    let trimmed = endpoint.trim().trim_end_matches('/');
    let rest = trimmed.strip_prefix("http://").ok_or_else(|| "Ollama endpoint должен начинаться с http://".to_string())?;
    let (host_port, base_path) = match rest.split_once('/') {
        Some((authority, base)) => (authority, format!("/{}", base.trim_end_matches('/'))),
        None => (rest, String::new()),
    };
    let (host, port) = match host_port.rsplit_once(':') {
        Some((host, port)) => (host, port.parse::<u16>().map_err(|_| "некорректный порт Ollama".to_string())?),
        None => (host_port, 11434u16),
    };
    let mut stream = TcpStream::connect((host, port)).map_err(|error| format!("Ollama недоступна на {host}:{port}: {error}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let payload = body.unwrap_or("");
    let full_path = format!("{base_path}{path}");
    let request = format!(
        "{method} {full_path} HTTP/1.1\r\nHost: {host_port}\r\nAccept: application/json\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    stream.write_all(request.as_bytes()).map_err(|error| format!("Ollama запрос не отправился: {error}"))?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).map_err(|error| format!("Ollama не ответила: {error}"))?;
    let split = raw.windows(4).position(|window| window == b"\r\n\r\n").ok_or_else(|| "Ollama вернула некорректный HTTP-ответ".to_string())?;
    let headers = String::from_utf8_lossy(&raw[..split]).to_string();
    let status_line = headers.lines().next().unwrap_or("");
    let status: u16 = status_line.split_whitespace().nth(1).and_then(|value| value.parse().ok()).unwrap_or(0);
    let mut body_bytes = raw[split + 4..].to_vec();
    let chunked = headers.to_lowercase().contains("transfer-encoding: chunked");
    if chunked {
        body_bytes = decode_chunked(&body_bytes)?;
    }
    let text = String::from_utf8_lossy(&body_bytes).to_string();
    if !(200..300).contains(&status) {
        return Err(format!("Ollama HTTP {status}: {}", text.chars().take(300).collect::<String>()));
    }
    serde_json::from_str(&text).map_err(|error| format!("Ollama вернула не JSON: {error}"))
}

fn decode_chunked(mut data: &[u8]) -> std::result::Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let Some(line_end) = data.windows(2).position(|w| w == b"\r\n") else { break };
        let size_text = String::from_utf8_lossy(&data[..line_end]);
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| "некорректный chunked-ответ Ollama".to_string())?;
        data = &data[line_end + 2..];
        if size == 0 { break; }
        if data.len() < size + 2 { return Err("оборванный chunked-ответ Ollama".into()); }
        out.extend_from_slice(&data[..size]);
        data = &data[size + 2..];
    }
    Ok(out)
}

/// Deterministic hashed character-trigram embedder. It keeps the exact vector shape
/// and L2 normalization contract, so semantic search never silently disappears, while
/// the real model can be supplied through the same trait.
#[derive(Default)]
pub struct HashEmbedder;

impl Embedder for HashEmbedder {
    fn name(&self) -> &'static str {
        "embeddinggemma-2-hash-fallback"
    }

    fn embed(&self, texts: &[String]) -> std::result::Result<Vec<Vec<f32>>, String> {
        Ok(texts.iter().map(|text| hash_vector(text)).collect())
    }
}

pub fn hash_vector(text: &str) -> Vec<f32> {
    let mut vector = vec![0.0f32; DIM];
    let normalized = text.to_lowercase();
    let chars: Vec<char> = normalized.chars().collect();
    if chars.is_empty() { return vector; }
    for window in chars.windows(3) {
        let key: String = window.iter().collect();
        let digest = sha256_hex(key.as_bytes());
        let bucket = usize::from_str_radix(&digest[..8], 16).unwrap_or(0) % DIM;
        let sign = if u8::from_str_radix(&digest[8..10], 16).unwrap_or(0) % 2 == 0 { 1.0 } else { -1.0 };
        vector[bucket] += sign;
    }
    if chars.len() < 3 {
        let digest = sha256_hex(normalized.as_bytes());
        let bucket = usize::from_str_radix(&digest[..8], 16).unwrap_or(0) % DIM;
        vector[bucket] += 1.0;
    }
    normalize(&mut vector);
    vector
}

pub fn normalize(vector: &mut [f32]) {
    let norm = vector.iter().map(|v| v * v).sum::<f32>().sqrt();
    if norm > 0.0 {
        for value in vector.iter_mut() { *value /= norm; }
    }
}

pub fn encode_vector(vector: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(vector.len() * 4);
    for value in vector { bytes.extend_from_slice(&value.to_le_bytes()); }
    bytes
}

pub fn decode_vector(blob: &[u8]) -> Vec<f32> {
    blob.chunks_exact(4)
        .map(|chunk| f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
        .collect()
}

pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() { return 0.0; }
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

pub struct EmbeddingsService;

impl EmbeddingsService {
    pub fn store(
        storage: &Storage,
        ref_kind: &str,
        ref_id: &str,
        vector: &[f32],
        model: &str,
        text_hash: Option<&str>,
    ) -> Result<()> {
        storage.conn.execute(
            r#"INSERT INTO embeddings (ref_kind, ref_id, model, dim, vector, text_hash, updated_at)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                ON CONFLICT(ref_kind, ref_id, model) DO UPDATE SET
                    dim = excluded.dim, vector = excluded.vector,
                    text_hash = excluded.text_hash, updated_at = excluded.updated_at"#,
            params![
                ref_kind, ref_id, model, vector.len() as i64, encode_vector(vector),
                text_hash, now_iso8601()
            ],
        )?;
        Ok(())
    }

    pub fn vector_by_hash(storage: &Storage, ref_kind: &str, hash: &str) -> Result<Option<Vec<f32>>> {
        let blob: Option<Vec<u8>> = storage.conn.query_row(
            "SELECT vector FROM embeddings WHERE ref_kind = ?1 AND text_hash = ?2 LIMIT 1",
            params![ref_kind, hash],
            |row| row.get(0),
        ).optional()?;
        Ok(blob.map(|bytes| decode_vector(&bytes)))
    }

    pub fn embed_text(embedder: &dyn Embedder, text: &str) -> std::result::Result<Vec<f32>, String> {
        embedder.embed(&[text.to_string()])?.into_iter().next().ok_or_else(|| "Пустой эмбеддинг".into())
    }

    pub fn index_memory(storage: &Storage, embedder: &dyn Embedder, memory_id: i64, content: &str) -> Result<()> {
        let hash = sha256_hex(content.as_bytes());
        let vector = EmbeddingsService::embed_text(embedder, content)
            .map_err(crate::storage::StorageError::Invalid)?;
        Self::store(storage, "memory", &memory_id.to_string(), &vector, embedder.name(), Some(&hash))
    }

    /// Top cosine matches of `ref_kind`, optionally restricted to memory rows.
    pub fn best_matches(
        storage: &Storage,
        ref_kind: &str,
        query: &[f32],
        limit: usize,
    ) -> Result<Vec<(String, f32)>> {
        let mut stmt = storage.conn.prepare(
            "SELECT ref_id, vector FROM embeddings WHERE ref_kind = ?1",
        )?;
        let rows = stmt.query_map([ref_kind], |row| {
            let id: String = row.get(0)?;
            let blob: Vec<u8> = row.get(1)?;
            Ok((id, blob))
        })?;
        let mut scored: Vec<(String, f32)> = Vec::new();
        for row in rows {
            let (id, blob) = row?;
            let vector = decode_vector(&blob);
            if vector.len() == query.len() {
                scored.push((id, cosine(query, &vector)));
            }
        }
        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        scored.truncate(limit);
        Ok(scored)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    fn mock_ollama() -> (String, Arc<Mutex<Vec<String>>>, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let shared = requests.clone();
        let handle = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 4096];
                let header_end;
                loop {
                    let read = stream.read(&mut chunk).unwrap_or(0);
                    if read == 0 { return; }
                    buffer.extend_from_slice(&chunk[..read]);
                    if let Some(pos) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = pos + 4;
                        break;
                    }
                }
                let headers = String::from_utf8_lossy(&buffer[..header_end]).to_string();
                let length: usize = headers.lines().find_map(|line| line.to_lowercase().strip_prefix("content-length:").and_then(|v| v.trim().parse().ok())).unwrap_or(0);
                while buffer.len() < header_end + length {
                    let read = stream.read(&mut chunk).unwrap_or(0);
                    if read == 0 { break; }
                    buffer.extend_from_slice(&chunk[..read]);
                }
                let body = String::from_utf8_lossy(&buffer[header_end..(header_end + length).min(buffer.len())]).to_string();
                shared.lock().unwrap().push(format!("{headers}\n{body}"));
                let payload = if headers.starts_with("GET /api/tags") {
                    r#"{"models":[{"name":"embeddinggemma:latest"},{"name":"other:1"}]}"#.to_string()
                } else if headers.starts_with("POST /api/embed") {
                    let mut vector = vec![0.0f32; DIM];
                    vector[0] = 3.0;
                    vector[1] = 4.0;
                    let second = vec![0.5f32; DIM];
                    serde_json::json!({"model":"embeddinggemma:latest","embeddings":[vector, second]}).to_string()
                } else {
                    "{}".to_string()
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    payload.len(), payload
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
        });
        (format!("http://127.0.0.1:{port}"), requests, handle)
    }

    #[test]
    fn ollama_embedder_calls_api_embed_and_normalizes() {
        let (endpoint, requests, handle) = mock_ollama();
        let embedder = OllamaEmbedder::new(endpoint.clone(), "embeddinggemma:latest");
        let status = embedder.status();
        assert!(status.available);
        assert!(status.has_model);
        assert_eq!(status.models.len(), 2);

        let vectors = embedder.embed(&["первый".into(), "второй".into()]).unwrap();
        assert_eq!(vectors.len(), 2);
        assert_eq!(vectors[0].len(), DIM);
        assert!((vectors[0][0] - 0.6).abs() < 1e-6);
        assert!((vectors[0][1] - 0.8).abs() < 1e-6);
        assert!((vectors[0].iter().map(|v| v * v).sum::<f32>() - 1.0).abs() < 1e-5);
        handle.join().unwrap();
        let recorded = requests.lock().unwrap();
        assert!(recorded[0].contains("GET /api/tags"));
        assert!(recorded[1].contains("POST /api/embed"));
        assert!(recorded[1].contains("\"model\":\"embeddinggemma:latest\""));
        assert!(recorded[1].contains("первый"));
    }

    #[test]
    fn embedder_name_matches_swift_model_namespace() {
        let embedder = OllamaEmbedder::new("http://127.0.0.1:1", "embeddinggemma");
        assert_eq!(embedder.name(), "embeddinggemma-2");
    }
}
